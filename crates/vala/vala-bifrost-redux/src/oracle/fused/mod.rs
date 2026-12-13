//! Prepared-tile fused physical execution engine for Vortex-backed Oracle plans.
//!
//! This module replaces the legacy `vortex_engine` execution path incrementally
//! across Journeys 3.2–3.6. Journey 3.2 owns scalar zero-group-key
//! `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` execution over [`vortex::encodings::fastlanes::PreparedPrimitive`]
//! tiles with reusable `<=1,024`-value scratch buffers and zero per-tile heap
//! allocations.

pub(crate) mod admission;
pub mod aggregate;
pub(crate) mod aggregate_exec;
#[cfg(test)]
mod contract_tests;
#[cfg(test)]
mod cost_contracts;
pub mod dictionary;
pub mod distinct;
pub(crate) mod distinct_exec;
pub(crate) mod grouped_exec;
pub(crate) mod keys;
pub(crate) mod memory;
pub mod merge;
pub(crate) mod planner;
pub(crate) mod scan;
pub mod spec;
#[cfg(test)]
pub(crate) mod test_support;
pub mod top_k;
pub mod top_k_scan;
pub(crate) mod two_pass_exec;
pub(crate) mod unordered_limit;
pub(crate) mod unordered_limit_exec;

pub(crate) use self::aggregate_exec::FusedScalarAggregateExec;
pub(crate) use self::distinct_exec::FusedDistinctRidersExec;
#[cfg(feature = "test-support")]
pub use self::distinct_exec::{
    CompositeDistinctObservation, TopKMultiRunMergeObservation, observe_composite_distinct_topk,
    observe_top_k_multi_run_merge, observe_top_k_scan_plan_admission,
    warm_composite_distinct_fixtures,
};
pub(crate) use self::grouped_exec::FusedDictGroupExec;
pub(crate) use self::planner::{fuse_vortex_plans, fuse_worker_vortex_plans};
pub(crate) use self::top_k_scan::VortexTopKScanExec;
pub(crate) use self::two_pass_exec::FusedTwoPassTopKExec;
pub(crate) use self::unordered_limit_exec::FusedUnorderedLimitExec;

/// Pinned DataFusion `MetricValue::Count` name for `<=1,024`-value prepared
/// tiles consumed by `oracle/fused/` execution when work diagnostics are
/// explicitly enabled.
pub(crate) const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned DataFusion `MetricValue::Count` name for generic/fallback decoded
/// spans on unsupported encodings or legacy editions when work diagnostics are
/// explicitly enabled.
pub(crate) const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Pinned DataFusion `MetricValue::Count` name for selected rows processed in
/// the dictionary code domain when work diagnostics are explicitly enabled.
pub(crate) const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned DataFusion `MetricValue::Count` name for deferred dictionary-entry
/// materializations when work diagnostics are explicitly enabled.
pub(crate) const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned DataFusion `MetricValue::Count` name for selected rows that fell back
/// to full-string processing when work diagnostics are explicitly enabled.
pub(crate) const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

/// Returns `true` when Oracle query work diagnostics are explicitly opted in
/// via `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
///
/// Ordinary `metrics` recorders or `DEBUG` tracing alone must leave this off
/// so steady-state execution allocates zero diagnostic counter state.
#[inline]
#[must_use]
pub(crate) fn work_diagnostics_enabled() -> bool {
    super::profile::work_diagnostics_enabled()
}

#[cfg(test)]
mod distinct_topk_contract_tests;
