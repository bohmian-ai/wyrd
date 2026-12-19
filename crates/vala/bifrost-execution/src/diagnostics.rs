//! Work-diagnostic counter names and re-exports of the shared process-wide
//! diagnostics switch owned by `bifrost_storage::profile_v2`.
//!
//! Operators register a work-diagnostic counter only when
//! [`work_diagnostics_enabled`] is `true`; when it is `false` they allocate,
//! mutate, time, lock, and emit nothing for diagnostics. Oracle owns the
//! per-query `QueryProfile` that folds these counters and settles them; this
//! module re-exports the canonical metric names from `wyrd_spec::vala::profile`
//! (via `bifrost_storage::profile_v2`) and the runtime switch.

pub use bifrost_storage::profile_v2::{
    BYTES_READ_METRIC, CODE_DOMAIN_ROWS_METRIC, DECODE_NS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC,
    DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    FUSED_DISTINCT_RIDER_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, PREPARED_TILES_CONSUMED_METRIC, SCAN_SCHEDULE_NS_METRIC,
    SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC, TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
    TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC, TWO_PASS_ELIMINATED_ROWS_METRIC,
    UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, v2_metrics, work_diagnostics_enabled,
};
#[cfg(any(test, feature = "test-support"))]
pub use bifrost_storage::profile_v2::{
    ScopedWorkDiagnosticsGuard, ScopedWorkDiagnosticsOffGuard, enable_work_diagnostics_for_test,
    lock_work_diagnostics_off_for_test,
};
