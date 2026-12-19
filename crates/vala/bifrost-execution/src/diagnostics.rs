//! Work-diagnostic counter names and re-exports of the shared process-wide
//! diagnostics switch owned by `bifrost_storage::profile_v2`.
//!
//! Operators register a work-diagnostic counter only when
//! [`work_diagnostics_enabled`] is `true`; when it is `false` they allocate,
//! mutate, time, lock, and emit nothing for diagnostics. Oracle owns the
//! per-query `QueryProfile` that folds these counters and settles them; this
//! module owns only the legacy names both sides agree on and re-exports the
//! v2 names and switch.

#[cfg(any(test, feature = "test-support"))]
pub use bifrost_storage::profile_v2::{
    ScopedWorkDiagnosticsGuard, ScopedWorkDiagnosticsOffGuard, enable_work_diagnostics_for_test,
    lock_work_diagnostics_off_for_test,
};
pub use bifrost_storage::profile_v2::{v2_metrics, work_diagnostics_enabled};

/// Pinned work-diagnostic counter name for `<=1,024`-value prepared tiles
/// consumed by `oracle/fused/` scalar execution.
pub const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned work-diagnostic counter name for fallback/generic decoded spans on
/// unsupported encodings or old editions.
pub const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Pinned work-diagnostic counter name for selected rows processed in the
/// dictionary code domain without per-row full-string decoding.
pub const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned work-diagnostic counter name for deferred dictionary-entry
/// materializations (live-code transforms and deferred `MIN`/`MAX` output).
pub const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned work-diagnostic counter name for selected rows that fell back to
/// full-string processing on non-dictionary or ineligible inputs.
pub const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

/// Pinned work-diagnostic counter name for rows processed by fused
/// `COUNT(DISTINCT)` riders alongside an aggregate scan.
pub const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Pinned work-diagnostic counter name for group keys admitted by pass 1 of
/// two-pass Top-K grouped admission.
pub const TWO_PASS_ADMITTED_KEYS_METRIC: &str = "two_pass_admitted_keys";

/// Pinned work-diagnostic counter name for rows eliminated in pass 2 of
/// two-pass Top-K grouped admission before payload accumulation.
pub const TWO_PASS_ELIMINATED_ROWS_METRIC: &str = "two_pass_eliminated_rows";

/// Pinned work-diagnostic counter name for two-pass Top-K admission attempts
/// declined because selectivity or key-cardinality criteria were not met.
pub const TWO_PASS_DECLINED_METRIC: &str = "two_pass_declined";

/// Pinned work-diagnostic counter name for payload rows gathered after ordered
/// Top-K row-index selection.
pub const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// Pinned work-diagnostic counter name for groups locked early under unordered
/// grouped `LIMIT` execution.
pub const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Pinned substrate-diagnostic counter name for physical scans built during a
/// query.
pub const SCANS_BUILT_METRIC: &str = "scans_built";

/// Pinned substrate-diagnostic counter name for storage files opened during a
/// query.
pub const FILES_OPENED_METRIC: &str = "files_opened";

/// Pinned substrate-diagnostic counter name for column segments scanned during
/// a query.
pub const SEGMENTS_SCANNED_METRIC: &str = "segments_scanned";

/// Pinned substrate-diagnostic counter name for encoded bytes read during a
/// query.
pub const BYTES_READ_METRIC: &str = "bytes_read";

/// Pinned substrate-diagnostic counter name for group/distinct hashes computed
/// during a query.
pub const HASHES_COMPUTED_METRIC: &str = "hashes_computed";

/// Pinned substrate-diagnostic counter name for dictionary slices materialized
/// during a query.
pub const DICT_SLICES_MATERIALIZED_METRIC: &str = "dict_slices_materialized";

/// Pinned substrate-diagnostic timing name for nanoseconds spent scheduling
/// scan work.
pub const SCAN_SCHEDULE_NS_METRIC: &str = "scan_schedule_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent decoding
/// storage segments.
pub const DECODE_NS_METRIC: &str = "decode_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent ingesting
/// decoded rows into operators.
pub const INGEST_NS_METRIC: &str = "ingest_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent merging
/// partial operator states.
pub const MERGE_NS_METRIC: &str = "merge_ns";
