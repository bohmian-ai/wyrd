//! Prepared-tile fused physical execution engine for Vortex-backed Oracle plans.
//!
//! This module replaces the legacy `vortex_engine` execution path incrementally
//! across Journeys 3.2–3.6. Journey 3.2 owns scalar zero-group-key
//! `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` execution over [`vortex::encodings::fastlanes::PreparedPrimitive`]
//! tiles with reusable `<=1,024`-value scratch buffers and zero per-tile heap
//! allocations.

pub(crate) mod aggregate;
pub(crate) mod aggregate_exec;
pub(crate) mod keys;
pub(crate) mod memory;
pub(crate) mod planner;
pub(crate) mod scan;
pub(crate) mod spec;

pub(crate) use self::aggregate_exec::FusedScalarAggregateExec;
pub(crate) use self::planner::{fuse_vortex_plans, fuse_worker_vortex_plans};

/// Pinned DataFusion `MetricValue::Count` name for `<=1,024`-value prepared
/// tiles consumed by `oracle/fused/` execution when work diagnostics are
/// explicitly enabled.
pub(crate) const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned DataFusion `MetricValue::Count` name for generic/fallback decoded
/// spans on unsupported encodings or legacy editions when work diagnostics are
/// explicitly enabled.
pub(crate) const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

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
