//! Work-diagnostic counter names and the process-wide diagnostics switch the
//! physical operators consult.
//!
//! Operators register a work-diagnostic counter only when
//! [`work_diagnostics_enabled`] is `true`; when it is `false` they allocate,
//! mutate, time, lock, and emit nothing for diagnostics. Oracle owns the
//! per-query `QueryProfile` that folds these counters and settles them; this
//! module owns only the names both sides agree on and the switch.

use std::sync::LazyLock;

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

/// Process-launch environment variable that opts into Oracle query work
/// diagnostics capture.
const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Process-launch opt-in cache for `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
///
/// Read once per process so hot-path [`work_diagnostics_enabled`] checks
/// never lock or scan the process environment or allocate an `OsString`.
static WORK_DIAGNOSTICS_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os(WORK_DIAGNOSTICS_ENV).is_some_and(|value| value == "1"));

#[cfg(any(test, feature = "test-support"))]
static TEST_WORK_DIAGNOSTICS_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(test, feature = "test-support"))]
static TEST_WORK_DIAGNOSTICS_LOCK: LazyLock<tokio::sync::RwLock<()>> =
    LazyLock::new(|| tokio::sync::RwLock::new(()));

/// Scoped RAII guard that opts in-process tests into REQ-011 query work
/// diagnostics while coordinating with default-off tests via a reader/writer
/// lock so concurrent `cargo test` runs never cross-contaminate.
///
/// Compiled only under `#[cfg(any(test, feature = "test-support"))]`, leaving
/// production and benchmark builds with zero extra checks or state.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct ScopedWorkDiagnosticsGuard {
    _read_lock: tokio::sync::RwLockReadGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ScopedWorkDiagnosticsGuard {
    fn drop(&mut self) {
        TEST_WORK_DIAGNOSTICS_GUARDS.fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// Scoped RAII guard for default-off invariant tests, holding an exclusive
/// write lock so no concurrent test can enable work diagnostics in the same
/// process while the default-off assertion runs.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct ScopedWorkDiagnosticsOffGuard {
    _write_lock: tokio::sync::RwLockWriteGuard<'static, ()>,
}

/// Enables REQ-011 query work diagnostics for the lifetime of the returned
/// [`ScopedWorkDiagnosticsGuard`] in scoped async tests.
#[cfg(any(test, feature = "test-support"))]
pub async fn enable_work_diagnostics_for_test() -> ScopedWorkDiagnosticsGuard {
    let read_lock = TEST_WORK_DIAGNOSTICS_LOCK.read().await;
    TEST_WORK_DIAGNOSTICS_GUARDS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    ScopedWorkDiagnosticsGuard {
        _read_lock: read_lock,
    }
}

/// Acquires exclusive default-off isolation for synchronous tests verifying
/// that work diagnostics remain disabled without explicit opt-in.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn lock_work_diagnostics_off_for_test() -> ScopedWorkDiagnosticsOffGuard {
    let write_lock = TEST_WORK_DIAGNOSTICS_LOCK.blocking_write();
    ScopedWorkDiagnosticsOffGuard {
        _write_lock: write_lock,
    }
}

/// Returns `true` only when explicit process-launch opt-in
/// (`WYRD_ORACLE_WORK_DIAGNOSTICS=1`) or a scoped test guard is active.
///
/// Installing an ordinary `metrics` recorder enables the query profile but
/// never enables work-diagnostic counter allocation, folding, or emission.
#[inline]
#[must_use]
pub fn work_diagnostics_enabled() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        *WORK_DIAGNOSTICS_ENABLED
            || TEST_WORK_DIAGNOSTICS_GUARDS.load(std::sync::atomic::Ordering::Acquire) > 0
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *WORK_DIAGNOSTICS_ENABLED
    }
}
