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
//! - **Profitability separation:** [`TwoPassAdmission::is_profitable`] decides
//!   only whether pass-2 elimination skips at least one row; profitability
//!   never narrows or drops an admitted candidate.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::mem::size_of;
use std::sync::Arc;

use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::MemoryPool;

use super::memory::FusedReservation;
use super::spec::AggregateOutputMode;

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

/// Per-slot overhead bytes charged to [`FusedReservation`] alongside
/// `size_of::<K>() + size_of::<u64>()` to account for hash-table control bytes
/// and alignment padding.
const HASH_SLOT_OVERHEAD_BYTES: usize = 16;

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

/// Reports extra heap bytes owned by a pass-1 scalar key beyond `size_of::<K>()`
/// so [`TwoPassAdmissionState`] charges [`FusedReservation`] accurately for
/// both fixed-width primitives and heap-allocated string/binary keys.
pub(crate) trait AdmissionKeySize {
    /// Returns the number of heap-allocated bytes owned by `self`.
    fn heap_bytes(&self) -> usize;
}

macro_rules! impl_inline_key_size {
    ($($ty:ty),* $(,)?) => {
        $(
            impl AdmissionKeySize for $ty {
                #[inline]
                fn heap_bytes(&self) -> usize {
                    0
                }
            }
        )*
    };
}

impl_inline_key_size!(i8, i16, i32, i64, u8, u16, u32, u64, bool);

impl AdmissionKeySize for String {
    #[inline]
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}

impl AdmissionKeySize for Vec<u8> {
    #[inline]
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}

/// Finalized pass-1 candidate superset consumed by pass-2 grouped aggregation.
///
/// Guarantees that every repeated scalar key (`count >= 2`), the top
/// `N = limit + offset` singleton scalar keys in the applicable
/// [`SecondaryScalarOrder`], and `NULL` (whenever `null_count > 0`) are
/// admitted. Pass 2 must aggregate **all** selected rows whose scalar key
/// satisfies [`Self::is_admitted`].
///
/// Owns its [`FusedReservation`] sized to the admitted candidate set so
/// governed memory remains charged until Pass 2 drops the candidate set.
pub(crate) struct TwoPassAdmission<K: Eq + Hash> {
    admitted_keys: HashSet<K>,
    admit_null: bool,
    #[cfg(test)]
    repeated_key_count: usize,
    #[cfg(test)]
    admitted_singleton_count: usize,
    #[cfg(test)]
    admitted_rows: u64,
    eliminated_rows: u64,
    _reservation: FusedReservation,
}

impl<K: Eq + Hash + fmt::Debug> fmt::Debug for TwoPassAdmission<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoPassAdmission")
            .field("admitted_keys", &self.admitted_keys)
            .field("admit_null", &self.admit_null)
            .field("eliminated_rows", &self.eliminated_rows)
            .finish_non_exhaustive()
    }
}

impl<K: Eq + Hash> TwoPassAdmission<K> {
    /// Returns `true` when pass 2 must retain rows with scalar key `key`
    /// (`None` represents SQL `NULL`).
    #[inline]
    #[must_use]
    pub(crate) fn is_admitted(&self, key: Option<&K>) -> bool {
        match key {
            Some(value) => self.admitted_keys.contains(value),
            None => self.admit_null,
        }
    }

    /// Returns `true` when pass-2 candidate filtering eliminates at least one
    /// selected row (`eliminated_rows > 0`).
    ///
    /// Profitability only chooses whether pass-2 elimination pays; it never
    /// narrows or drops an admitted candidate.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn is_profitable(&self) -> bool {
        self.eliminated_rows > 0
    }

    /// Returns whether SQL `NULL` is conservatively admitted into pass 2.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn admit_null(&self) -> bool {
        self.admit_null
    }

    /// Returns the total number of admitted scalar keys, including `NULL` when
    /// `admit_null` is `true`.
    #[inline]
    #[must_use]
    pub(crate) fn admitted_key_count(&self) -> usize {
        self.admitted_keys.len() + usize::from(self.admit_null)
    }

    /// Returns the number of admitted repeated non-null scalar keys (`count >= 2`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn repeated_key_count(&self) -> usize {
        self.repeated_key_count
    }

    /// Returns the number of admitted singleton non-null scalar keys (`count == 1`).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn admitted_singleton_count(&self) -> usize {
        self.admitted_singleton_count
    }

    /// Returns total selected rows belonging to admitted keys (including `NULL`s).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn admitted_rows(&self) -> u64 {
        self.admitted_rows
    }

    /// Returns total selected rows eliminated before pass 2.
    #[inline]
    #[must_use]
    pub(crate) const fn eliminated_rows(&self) -> u64 {
        self.eliminated_rows
    }
}

/// Memory-governed pass-1 accumulator tracking exact global selected-row counts
/// per scalar key plus `null_count`.
///
/// Every distinct-key insertion reserves memory through [`FusedReservation`]
/// against the query's [`MemoryPool`] before growing internal state. Dropping
/// [`TwoPassAdmissionState`] on cancellation, OOM, or completion immediately
/// settles all reserved bytes back to zero.
pub(crate) struct TwoPassAdmissionState<K: Eq + Hash + Ord + Clone + AdmissionKeySize> {
    counts: HashMap<K, u64>,
    null_count: u64,
    total_rows: u64,
    key_heap_bytes: usize,
    reservation: FusedReservation,
}

impl<K: Eq + Hash + Ord + Clone + AdmissionKeySize> TwoPassAdmissionState<K> {
    /// Creates an empty pass-1 admission state governed by `pool` under `name`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            counts: HashMap::new(),
            null_count: 0,
            total_rows: 0,
            key_heap_bytes: 0,
            reservation: FusedReservation::new(name, pool),
        }
    }

    /// Records one selected non-null scalar key observation in pass 1.
    ///
    /// Repeated observations of an already-tracked key increment its counter in
    /// place without allocating or contacting the memory pool. Inserting a new
    /// distinct key reserves the projected hash-table and key heap bytes before
    /// modifying [`Self::counts`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query [`MemoryPool`] cannot admit the new distinct key.
    pub(crate) fn record_key(&mut self, key: K) -> DataFusionResult<()> {
        if let Some(count) = self.counts.get_mut(&key) {
            *count = count.saturating_add(1);
            self.total_rows = self.total_rows.saturating_add(1);
            return Ok(());
        }

        let extra_bytes = key.heap_bytes();
        let projected_capacity = if self.counts.len() == self.counts.capacity() {
            self.counts.capacity().saturating_mul(2).max(4)
        } else {
            self.counts.capacity()
        };
        let entry_bytes = size_of::<K>()
            .saturating_add(size_of::<u64>())
            .saturating_add(HASH_SLOT_OVERHEAD_BYTES);
        let projected_bytes = projected_capacity
            .saturating_mul(entry_bytes)
            .saturating_add(self.key_heap_bytes)
            .saturating_add(extra_bytes);

        self.reservation.sync_exact(projected_bytes)?;

        self.counts.insert(key, 1);
        self.key_heap_bytes = self.key_heap_bytes.saturating_add(extra_bytes);
        self.total_rows = self.total_rows.saturating_add(1);
        Ok(())
    }

    /// Records one optional scalar key observation (`None` increments
    /// [`Self::null_count`]).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// inserting a new non-null distinct key exceeds the query [`MemoryPool`].
    #[cfg(test)]
    pub(crate) fn record_opt_key(&mut self, key: Option<K>) -> DataFusionResult<()> {
        if let Some(value) = key {
            self.record_key(value)
        } else {
            self.record_null();
            Ok(())
        }
    }

    /// Records one selected `NULL` scalar key observation.
    #[inline]
    pub(crate) fn record_null(&mut self) {
        self.null_count = self.null_count.saturating_add(1);
        self.total_rows = self.total_rows.saturating_add(1);
    }

    /// Records `count` selected `NULL` scalar key observations.
    #[cfg(test)]
    #[inline]
    pub(crate) fn record_nulls(&mut self, count: u64) {
        self.null_count = self.null_count.saturating_add(count);
        self.total_rows = self.total_rows.saturating_add(count);
    }

    /// Returns the number of distinct non-null scalar keys observed so far.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn distinct_non_null_keys(&self) -> usize {
        self.counts.len()
    }

    /// Returns the exact count of selected `NULL` scalar keys observed so far.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn null_count(&self) -> u64 {
        self.null_count
    }

    /// Returns total selected rows observed so far (including `NULL`s).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn total_rows(&self) -> u64 {
        self.total_rows
    }

    /// Drops all accumulated counts and shrinks the underlying
    /// [`FusedReservation`] back to zero bytes.
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.counts.clear();
        self.counts.shrink_to_fit();
        self.null_count = 0;
        self.total_rows = 0;
        self.key_heap_bytes = 0;
        let _ = self.reservation.sync_exact(0);
    }

    /// Returns the live byte footprint of [`Self::counts`] and its owned key
    /// heap allocations.
    fn current_counts_bytes(&self) -> usize {
        let entry_bytes = size_of::<K>()
            .saturating_add(size_of::<u64>())
            .saturating_add(HASH_SLOT_OVERHEAD_BYTES);
        self.counts
            .capacity()
            .saturating_mul(entry_bytes)
            .saturating_add(self.key_heap_bytes)
    }

    /// Selects the exact candidate superset for `spec`, fallibly reserving
    /// memory for the singleton selection heap and admitted candidate set before
    /// allocating them.
    ///
    /// The returned [`TwoPassAdmission`] retains ownership of the underlying
    /// [`FusedReservation`] sized to the admitted candidate set until Pass 2
    /// drops it.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query [`MemoryPool`] cannot admit the singleton selection heap or
    /// candidate set.
    pub(crate) fn select_candidates_for_spec(
        self,
        spec: &TwoPassAdmissionSpec,
    ) -> DataFusionResult<TwoPassAdmission<K>> {
        self.select_candidates(spec.limit(), spec.offset(), spec.secondary_order())
    }

    /// Selects the exact pass-2 candidate superset for `limit`, `offset`, and
    /// `secondary_order`, fallibly reserving memory for the singleton selection
    /// heap (`min(limit + offset, singleton_count)`) and admitted candidate set
    /// before allocating them.
    ///
    /// Retains:
    /// - **All** repeated scalar keys (`count >= 2`).
    /// - At least `N = limit + offset` singleton scalar keys (`count == 1`) in
    ///   the exact `secondary_order` (`Asc`, `Desc`, or deterministic
    ///   `Unspecified`), independent of input or hash-table visit order.
    /// - `NULL` conservatively whenever `null_count > 0`.
    ///
    /// Once the candidate set is built, Pass 1's count map and temporary
    /// selection heap are dropped and the owned [`FusedReservation`] is shrunk
    /// to the admitted candidate set's live byte footprint and transferred into
    /// the returned [`TwoPassAdmission`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query [`MemoryPool`] cannot admit the singleton selection heap or
    /// candidate set.
    pub(crate) fn select_candidates(
        mut self,
        limit: usize,
        offset: usize,
        secondary_order: SecondaryScalarOrder,
    ) -> DataFusionResult<TwoPassAdmission<K>> {
        let retention_bound = limit.saturating_add(offset);

        let mut repeated_key_count = 0usize;
        let mut singleton_count = 0usize;
        let mut repeated_heap_bytes = 0usize;
        let mut repeated_rows = 0u64;
        for (key, &count) in &self.counts {
            if count >= 2 {
                repeated_key_count = repeated_key_count.saturating_add(1);
                repeated_heap_bytes = repeated_heap_bytes.saturating_add(key.heap_bytes());
                repeated_rows = repeated_rows.saturating_add(count);
            } else {
                singleton_count = singleton_count.saturating_add(1);
            }
        }

        let counts_bytes = self.current_counts_bytes();
        let heap_cap = retention_bound.min(singleton_count);
        let heap_bytes = heap_cap.saturating_mul(size_of::<&K>());
        let base_bytes = counts_bytes.saturating_add(heap_bytes);

        // Fallibly reserve the singleton selection heap BEFORE allocating it.
        self.reservation.sync_exact(base_bytes)?;

        let (admitted_keys, admitted_singleton_count, admitted_key_heap_bytes) =
            match secondary_order {
                SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => {
                    // Max-heap keeps the `heap_cap` smallest singleton keys.
                    let mut smallest: BinaryHeap<&K> = BinaryHeap::with_capacity(heap_cap);
                    if heap_cap > 0 {
                        for (key, &count) in &self.counts {
                            if count < 2 {
                                if smallest.len() < heap_cap {
                                    smallest.push(key);
                                } else if let Some(&worst) = smallest.peek()
                                    && key < worst
                                {
                                    let _ = smallest.pop();
                                    smallest.push(key);
                                }
                            }
                        }
                    }
                    let singleton_heap_bytes: usize = smallest.iter().map(|k| k.heap_bytes()).sum();
                    Self::allocate_admitted_set(
                        &self.counts,
                        &mut self.reservation,
                        base_bytes,
                        repeated_key_count,
                        repeated_heap_bytes.saturating_add(singleton_heap_bytes),
                        smallest.into_iter(),
                    )?
                }
                SecondaryScalarOrder::Desc { .. } => {
                    // Min-heap (via `Reverse`) keeps the `heap_cap` largest singleton keys.
                    let mut largest: BinaryHeap<Reverse<&K>> = BinaryHeap::with_capacity(heap_cap);
                    if heap_cap > 0 {
                        for (key, &count) in &self.counts {
                            if count < 2 {
                                if largest.len() < heap_cap {
                                    largest.push(Reverse(key));
                                } else if let Some(&Reverse(worst)) = largest.peek()
                                    && key > worst
                                {
                                    let _ = largest.pop();
                                    largest.push(Reverse(key));
                                }
                            }
                        }
                    }
                    let singleton_heap_bytes: usize =
                        largest.iter().map(|Reverse(k)| k.heap_bytes()).sum();
                    Self::allocate_admitted_set(
                        &self.counts,
                        &mut self.reservation,
                        base_bytes,
                        repeated_key_count,
                        repeated_heap_bytes.saturating_add(singleton_heap_bytes),
                        largest.into_iter().map(|Reverse(k)| k),
                    )?
                }
            };

        // Pass-1 count map and temporary heap are no longer needed; release
        // their backing storage and shrink the reservation to the live
        // candidate set before transferring ownership into `TwoPassAdmission`.
        drop(self.counts);
        let set_slot_bytes = size_of::<K>().saturating_add(HASH_SLOT_OVERHEAD_BYTES);
        let actual_admitted_bytes = admitted_keys
            .capacity()
            .saturating_mul(set_slot_bytes)
            .saturating_add(admitted_key_heap_bytes);
        self.reservation.sync_exact(actual_admitted_bytes)?;

        let admit_null = self.null_count > 0;
        let admitted_rows = repeated_rows.saturating_add(admitted_singleton_count as u64);
        let total_admitted_rows = if admit_null {
            admitted_rows.saturating_add(self.null_count)
        } else {
            admitted_rows
        };
        let eliminated_rows = self.total_rows.saturating_sub(total_admitted_rows);

        #[cfg(not(test))]
        let _ = (
            repeated_key_count,
            admitted_singleton_count,
            total_admitted_rows,
        );

        Ok(TwoPassAdmission {
            admitted_keys,
            admit_null,
            #[cfg(test)]
            repeated_key_count,
            #[cfg(test)]
            admitted_singleton_count,
            #[cfg(test)]
            admitted_rows: total_admitted_rows,
            eliminated_rows,
            _reservation: self.reservation,
        })
    }

    /// Fallibly reserves and populates the admitted candidate `HashSet` from
    /// all repeated keys in `counts` plus the selected `singletons`.
    fn allocate_admitted_set<'a>(
        counts: &HashMap<K, u64>,
        reservation: &mut FusedReservation,
        base_bytes: usize,
        repeated_key_count: usize,
        admitted_key_heap_bytes: usize,
        singletons: impl ExactSizeIterator<Item = &'a K>,
    ) -> DataFusionResult<(HashSet<K>, usize, usize)>
    where
        K: 'a,
    {
        let admitted_singleton_count = singletons.len();
        let total_admitted = repeated_key_count.saturating_add(admitted_singleton_count);
        let projected_set_bytes =
            Self::projected_set_bytes(total_admitted, admitted_key_heap_bytes);

        // Fallibly reserve the candidate HashSet BEFORE allocating it.
        reservation.sync_exact(base_bytes.saturating_add(projected_set_bytes))?;

        let mut admitted_keys = HashSet::with_capacity(total_admitted);
        for (key, &count) in counts {
            if count >= 2 {
                admitted_keys.insert(key.clone());
            }
        }
        for key in singletons {
            admitted_keys.insert(key.clone());
        }
        Ok((
            admitted_keys,
            admitted_singleton_count,
            admitted_key_heap_bytes,
        ))
    }

    /// Computes projected byte usage for a `HashSet<K>` holding `len` keys with
    /// `key_heap_bytes` of owned heap data.
    fn projected_set_bytes(len: usize, key_heap_bytes: usize) -> usize {
        let slot_bytes = size_of::<K>().saturating_add(HASH_SLOT_OVERHEAD_BYTES);
        let projected_cap = if len == 0 {
            0
        } else {
            len.saturating_mul(8).div_ceil(7).next_power_of_two().max(4)
        };
        projected_cap
            .saturating_mul(slot_bytes)
            .saturating_add(key_heap_bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool, UnboundedMemoryPool};

    use super::*;

    fn unbounded_pool() -> Arc<dyn MemoryPool> {
        Arc::new(UnboundedMemoryPool::default())
    }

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

    /// Simulates pass-2 composite grouped Top-K over `rows` filtered by
    /// `admission`, returning `(scalar, composite, count)` rows after
    /// `ORDER BY COUNT(*) DESC, scalar ASC|DESC LIMIT limit OFFSET offset`.
    fn run_pass_two_top_k(
        rows: &[(Option<String>, &str)],
        admission: &TwoPassAdmission<String>,
        spec: &TwoPassAdmissionSpec,
    ) -> Vec<(Option<String>, String, u64)> {
        let mut groups: HashMap<(Option<String>, String), u64> = HashMap::new();
        for (scalar, composite) in rows {
            if admission.is_admitted(scalar.as_ref()) {
                *groups
                    .entry((scalar.clone(), (*composite).to_string()))
                    .or_insert(0) += 1;
            }
        }
        let mut sorted: Vec<(Option<String>, String, u64)> = groups
            .into_iter()
            .map(|((scalar, composite), count)| (scalar, composite, count))
            .collect();
        sorted.sort_by(|a, b| {
            b.2.cmp(&a.2).then_with(|| match spec.secondary_order() {
                SecondaryScalarOrder::Asc { nulls_first } => {
                    cmp_opt_str(a.0.as_deref(), b.0.as_deref(), true, nulls_first)
                }
                SecondaryScalarOrder::Desc { nulls_first } => {
                    cmp_opt_str(a.0.as_deref(), b.0.as_deref(), false, nulls_first)
                }
                SecondaryScalarOrder::Unspecified => {
                    cmp_opt_str(a.0.as_deref(), b.0.as_deref(), true, false)
                }
            })
        });
        sorted
            .into_iter()
            .skip(spec.offset())
            .take(spec.limit())
            .collect()
    }

    fn cmp_opt_str(
        a: Option<&str>,
        b: Option<&str>,
        ascending: bool,
        nulls_first: bool,
    ) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (a, b) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(lhs), Some(rhs)) => {
                if ascending {
                    lhs.cmp(rhs)
                } else {
                    rhs.cmp(lhs)
                }
            }
        }
    }

    #[test]
    fn acceptance_3_5_complete_domain_admits_x_and_eliminates_singleton_losers() {
        let spec = TwoPassAdmissionSpec::try_new(eligible_input(1, 0))
            .expect("complete-domain Single plan must be eligible");

        // File 1: (X,p), (A,p); File 2: (X,p), (B,p); plus 200 singleton losers.
        let mut rows: Vec<(Option<String>, &str)> = vec![
            (Some("X".to_string()), "p"),
            (Some("A".to_string()), "p"),
            (Some("X".to_string()), "p"),
            (Some("B".to_string()), "p"),
        ];
        for i in 0..200 {
            rows.push((Some(format!("L{i:03}")), "p"));
        }

        let pool = unbounded_pool();
        let mut state = TwoPassAdmissionState::new("admission_3_5", &pool);
        for (scalar, _) in &rows {
            state
                .record_opt_key(scalar.clone())
                .expect("unbounded pool admits all pass-1 keys");
        }

        let admission = state
            .select_candidates_for_spec(&spec)
            .expect("unbounded pool admits candidate set");
        assert!(admission.is_profitable());
        assert!(admission.is_admitted(Some(&"X".to_string())));
        assert!(admission.is_admitted(Some(&"A".to_string())));
        assert!(!admission.is_admitted(Some(&"B".to_string())));
        assert!(!admission.is_admitted(Some(&"L000".to_string())));
        assert_eq!(admission.repeated_key_count(), 1);
        assert_eq!(admission.admitted_singleton_count(), 1);
        assert_eq!(admission.admitted_key_count(), 2);
        assert_eq!(admission.admitted_rows(), 3);
        assert_eq!(admission.eliminated_rows(), 201);

        let top = run_pass_two_top_k(&rows, &admission, &spec);
        assert_eq!(top, vec![(Some("X".to_string()), "p".to_string(), 2)]);
    }

    #[test]
    fn acceptance_3_5_singleton_tie_with_offset_is_independent_of_reverse_visit_order() {
        let spec = TwoPassAdmissionSpec::try_new(eligible_input(1, 1))
            .expect("complete-domain LIMIT 1 OFFSET 1 must be eligible");
        assert_eq!(spec.retention_bound(), 2);

        // Reverse file visit order: (C,p), (B,p), (A,p).
        let rows: Vec<(Option<String>, &str)> = vec![
            (Some("C".to_string()), "p"),
            (Some("B".to_string()), "p"),
            (Some("A".to_string()), "p"),
        ];

        let pool = unbounded_pool();
        let mut state = TwoPassAdmissionState::new("singleton_tie_offset", &pool);
        for (scalar, _) in &rows {
            state
                .record_opt_key(scalar.clone())
                .expect("unbounded pool admits keys");
        }

        let admission = state
            .select_candidates_for_spec(&spec)
            .expect("unbounded pool admits candidate set");
        assert!(admission.is_profitable());
        assert!(admission.is_admitted(Some(&"A".to_string())));
        assert!(admission.is_admitted(Some(&"B".to_string())));
        assert!(!admission.is_admitted(Some(&"C".to_string())));
        assert_eq!(admission.eliminated_rows(), 1);

        let top = run_pass_two_top_k(&rows, &admission, &spec);
        assert_eq!(top, vec![(Some("B".to_string()), "p".to_string(), 1)]);
    }

    #[test]
    fn all_singleton_boundary_ties_desc_order_and_null_conservative_admission() {
        let mut input = eligible_input(2, 1);
        input.output_mode = AggregateOutputMode::Final;
        input.secondary_scalar_order = Some(SecondaryScalarOrder::Desc { nulls_first: true });
        let spec = TwoPassAdmissionSpec::try_new(input)
            .expect("complete-domain Final DESC plan must be eligible");
        assert_eq!(
            spec.domain_proof().output_mode(),
            AggregateOutputMode::Final
        );
        assert_eq!(spec.retention_bound(), 3);

        // Visit in ascending order while requiring DESC top-3 singletons + NULL.
        let rows: Vec<(Option<String>, &str)> = vec![
            (Some("A".to_string()), "p"),
            (Some("B".to_string()), "p"),
            (Some("C".to_string()), "p"),
            (Some("D".to_string()), "p"),
            (Some("E".to_string()), "p"),
            (None, "p"),
        ];

        let pool = unbounded_pool();
        let mut state = TwoPassAdmissionState::new("desc_nulls", &pool);
        for (scalar, _) in &rows {
            state
                .record_opt_key(scalar.clone())
                .expect("unbounded pool admits keys");
        }
        assert_eq!(state.null_count(), 1);
        assert_eq!(state.distinct_non_null_keys(), 5);
        assert_eq!(state.total_rows(), 6);

        let admission = state
            .select_candidates_for_spec(&spec)
            .expect("unbounded pool admits candidate set");
        assert!(admission.is_profitable());
        assert!(admission.admit_null());
        assert!(admission.is_admitted(None));
        assert!(admission.is_admitted(Some(&"E".to_string())));
        assert!(admission.is_admitted(Some(&"D".to_string())));
        assert!(admission.is_admitted(Some(&"C".to_string())));
        assert!(!admission.is_admitted(Some(&"B".to_string())));
        assert!(!admission.is_admitted(Some(&"A".to_string())));
        assert_eq!(admission.admitted_key_count(), 4);
        assert_eq!(admission.eliminated_rows(), 2);

        // ORDER BY COUNT(*) DESC, scalar DESC NULLS FIRST LIMIT 2 OFFSET 1:
        // Sorted order is NULL(1), E(1), D(1), C(1) -> skip NULL, take E and D.
        let top = run_pass_two_top_k(&rows, &admission, &spec);
        assert_eq!(
            top,
            vec![
                (Some("E".to_string()), "p".to_string(), 1),
                (Some("D".to_string()), "p".to_string(), 1),
            ]
        );
    }

    #[test]
    fn unprofitable_admission_retains_every_candidate_without_dropping_winners() {
        let pool = unbounded_pool();
        let mut state = TwoPassAdmissionState::new("unprofitable", &pool);
        for key in [10_i64, 20, 30] {
            state.record_key(key).expect("unbounded pool admits keys");
        }

        let admission = state
            .select_candidates(5, 0, SecondaryScalarOrder::Unspecified)
            .expect("unbounded pool admits candidate set");
        assert!(!admission.is_profitable());
        assert_eq!(admission.eliminated_rows(), 0);
        assert!(!admission.admit_null());
        assert!(!admission.is_admitted(None));
        for key in [10_i64, 20, 30] {
            assert!(admission.is_admitted(Some(&key)));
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
    fn greedy_memory_pool_oom_returns_typed_error_and_releases_all_bytes_on_drop() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256));
        {
            let mut state = TwoPassAdmissionState::<i64>::new("oom_admission", &pool);
            let mut oom_error = None;
            for key in 0..10_000_i64 {
                if let Err(err) = state.record_key(key) {
                    oom_error = Some(err);
                    break;
                }
            }
            assert!(
                matches!(oom_error, Some(DataFusionError::ResourcesExhausted(_))),
                "expected ResourcesExhausted from GreedyMemoryPool, got {oom_error:?}"
            );
            assert!(
                pool.reserved() > 0,
                "active state must hold governed memory before drop"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "dropping TwoPassAdmissionState must release all reserved bytes"
        );
    }

    #[test]
    fn clear_and_metric_constants_preserve_contract() {
        assert_eq!(TWO_PASS_ADMITTED_KEYS_METRIC, "two_pass_admitted_keys");
        assert_eq!(TWO_PASS_ELIMINATED_ROWS_METRIC, "two_pass_eliminated_rows");
        assert_eq!(TWO_PASS_DECLINED_METRIC, "two_pass_declined");

        let pool = unbounded_pool();
        let mut state = TwoPassAdmissionState::<i64>::new("clear_admission", &pool);
        state.record_key(1).expect("admits key 1");
        state.record_nulls(3);
        assert!(pool.reserved() > 0);

        state.clear();
        assert_eq!(pool.reserved(), 0);
        assert_eq!(state.distinct_non_null_keys(), 0);
        assert_eq!(state.null_count(), 0);
        assert_eq!(state.total_rows(), 0);
    }

    #[test]
    fn tight_greedy_pool_refuses_large_limit_offset_candidate_selection_and_releases_on_drop() {
        // Measure the exact Pass-1 footprint for 200 distinct singleton keys.
        let measure_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut measure_state =
            TwoPassAdmissionState::<String>::new("measure_pass1", &measure_pool);
        for i in 0..200_usize {
            measure_state
                .record_key(format!("singleton_key_{i:04}"))
                .expect("1 MiB pool admits 200 pass-1 keys");
        }
        let pass1_bytes = measure_pool.reserved();
        assert!(pass1_bytes > 0, "pass-1 state must reserve memory");
        drop(measure_state);
        assert_eq!(measure_pool.reserved(), 0);

        // Give the tight pool just enough headroom for Pass 1 (`pass1_bytes + 64`),
        // which cannot fit the singleton selection heap + candidate HashSet for
        // a large LIMIT + OFFSET (150 + 150 = 300 >= 200 singletons).
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(pass1_bytes + 64));
        {
            let mut state = TwoPassAdmissionState::<String>::new("tight_select", &tight_pool);
            for i in 0..200_usize {
                state
                    .record_key(format!("singleton_key_{i:04}"))
                    .expect("tight pool admits pass-1 counts");
            }
            let err = state
                .select_candidates(150, 150, SecondaryScalarOrder::Asc { nulls_first: false })
                .expect_err("tight pool must refuse large LIMIT + OFFSET candidate selection");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
        }
        assert_eq!(
            tight_pool.reserved(),
            0,
            "refused select_candidates must release all reserved bytes on drop"
        );
    }

    #[test]
    fn admission_holds_candidate_reservation_until_drop() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut state = TwoPassAdmissionState::<String>::new("live_candidates", &pool);
        for i in 0..64_usize {
            state
                .record_key(format!("key_{i:03}"))
                .expect("pool admits pass-1 keys");
        }
        state
            .record_key("key_000".to_owned())
            .expect("repeated key does not allocate");
        let pass1_reserved = pool.reserved();
        assert!(pass1_reserved > 0);

        let admission = state
            .select_candidates(4, 2, SecondaryScalarOrder::Asc { nulls_first: false })
            .expect("pool admits candidate set");
        let candidate_reserved = pool.reserved();
        assert!(
            candidate_reserved > 0,
            "live TwoPassAdmission must retain governed memory reservation"
        );
        assert!(
            candidate_reserved < pass1_reserved,
            "dropping Pass-1 counts must shrink reservation to admitted candidate set"
        );

        drop(admission);
        assert_eq!(
            pool.reserved(),
            0,
            "dropping TwoPassAdmission must settle reserved bytes to zero"
        );
    }
}
