//! Per-query execution profile: the Oracle's analog of `ClickHouse`
//! `ProfileEvents`.
//!
//! One [`QueryProfile`] follows one SQL attempt from its catalog pin to its
//! stream's terminal. The Oracle's own steps are timed into zero-allocation
//! inline atomic accumulators, and the executed physical root's operator
//! metrics are folded in once the query's admission guard releases that root
//! (see [`QueryProfile::fold_root`]). The profile is emitted exactly once,
//! when its last owner drops, as [`ProfileFamily::ORACLE_QUERY`].
//!
//! When neither `DEBUG` tracing nor a global `metrics` recorder is active,
//! [`QueryProfile::new_if_enabled`] returns `None` (with
//! [`QueryProfile::disabled_shared`] supplying a shared no-op instance) so
//! warm query execution pays zero clock reads, zero mutex locks, and zero heap
//! allocations.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Instant;

use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::metrics::MetricValue;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::profile::{ProfileFamily, ProfileValue};

/// Prefix naming the Oracle's own steps among the operator events.
const ORACLE_EVENT: &str = "Oracle";

/// Pinned work-diagnostic counter name for `<=1,024`-value prepared tiles
/// consumed by `oracle/fused/` scalar execution.
pub(crate) const PREPARED_TILES_CONSUMED_METRIC: &str = "prepared_tiles_consumed";

/// Pinned work-diagnostic counter name for fallback/generic decoded spans on
/// unsupported encodings or old editions.
pub(crate) const GENERIC_DECODE_SPANS_METRIC: &str = "generic_decode_spans";

/// Pinned work-diagnostic counter name for selected rows processed in the
/// dictionary code domain without per-row full-string decoding.
pub(crate) const CODE_DOMAIN_ROWS_METRIC: &str = "code_domain_rows";

/// Pinned work-diagnostic counter name for deferred dictionary-entry
/// materializations (live-code transforms and deferred `MIN`/`MAX` output).
pub(crate) const DEFERRED_MATERIALIZATIONS_METRIC: &str = "deferred_materializations";

/// Pinned work-diagnostic counter name for selected rows that fell back to
/// full-string processing on non-dictionary or ineligible inputs.
pub(crate) const FULL_STRING_FALLBACK_ROWS_METRIC: &str = "full_string_fallback_rows";

/// Pinned work-diagnostic counter name for rows processed by fused
/// `COUNT(DISTINCT)` riders alongside an aggregate scan.
pub(crate) const FUSED_DISTINCT_RIDER_ROWS_METRIC: &str = "fused_distinct_rider_rows";

/// Pinned work-diagnostic counter name for group keys admitted by pass 1 of
/// two-pass Top-K grouped admission.
pub(crate) const TWO_PASS_ADMITTED_KEYS_METRIC: &str = "two_pass_admitted_keys";

/// Pinned work-diagnostic counter name for rows eliminated in pass 2 of
/// two-pass Top-K grouped admission before payload accumulation.
pub(crate) const TWO_PASS_ELIMINATED_ROWS_METRIC: &str = "two_pass_eliminated_rows";

/// Pinned work-diagnostic counter name for two-pass Top-K admission attempts
/// declined because selectivity or key-cardinality criteria were not met.
pub(crate) const TWO_PASS_DECLINED_METRIC: &str = "two_pass_declined";

/// Pinned work-diagnostic counter name for payload rows gathered after ordered
/// Top-K row-index selection.
pub(crate) const TOPK_PAYLOAD_ROWS_GATHERED_METRIC: &str = "topk_payload_rows_gathered";

/// Pinned work-diagnostic counter name for groups locked early under unordered
/// grouped `LIMIT` execution.
pub(crate) const UNORDERED_LIMIT_LOCKED_GROUPS_METRIC: &str = "unordered_limit_locked_groups";

/// Pinned substrate-diagnostic counter name for physical scans built during a
/// query.
pub(crate) const SCANS_BUILT_METRIC: &str = "scans_built";

/// Pinned substrate-diagnostic counter name for storage files opened during a
/// query.
pub(crate) const FILES_OPENED_METRIC: &str = "files_opened";

/// Pinned substrate-diagnostic counter name for column segments scanned during
/// a query.
pub(crate) const SEGMENTS_SCANNED_METRIC: &str = "segments_scanned";

/// Pinned substrate-diagnostic counter name for encoded bytes read during a
/// query.
pub(crate) const BYTES_READ_METRIC: &str = "bytes_read";

/// Pinned substrate-diagnostic counter name for group/distinct hashes computed
/// during a query.
pub(crate) const HASHES_COMPUTED_METRIC: &str = "hashes_computed";

/// Pinned substrate-diagnostic counter name for dictionary slices materialized
/// during a query.
pub(crate) const DICT_SLICES_MATERIALIZED_METRIC: &str = "dict_slices_materialized";

/// Pinned substrate-diagnostic timing name for nanoseconds spent scheduling
/// scan work.
pub(crate) const SCAN_SCHEDULE_NS_METRIC: &str = "scan_schedule_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent decoding
/// storage segments.
pub(crate) const DECODE_NS_METRIC: &str = "decode_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent ingesting
/// decoded rows into operators.
pub(crate) const INGEST_NS_METRIC: &str = "ingest_ns";

/// Pinned substrate-diagnostic timing name for nanoseconds spent merging
/// partial operator states.
pub(crate) const MERGE_NS_METRIC: &str = "merge_ns";

/// Pinned process-memory diagnostic name for current resident set size in bytes
/// sampled at query settlement.
pub(crate) const CURRENT_RSS_BYTES_METRIC: &str = "current_rss_bytes";

/// Pinned process-memory diagnostic name for process peak resident set size
/// (high-water mark) in bytes sampled at query settlement.
pub(crate) const PEAK_RSS_BYTES_METRIC: &str = "peak_rss_bytes";

/// Portable point-in-time snapshot of process resident memory and peak resident
/// memory high-water mark, in bytes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessRssSnapshot {
    /// Current process resident set size in bytes.
    pub(crate) current_rss_bytes: u64,
    /// Monotonic process peak resident set size (high-water mark) in bytes.
    pub(crate) peak_rss_bytes: u64,
}

/// Optional host-registered portable OS peak-RSS (high-water mark) sampler
/// returning `peak_rss_bytes` (for example, backed by `mi_process_info` in
/// `wyrd-server`).
static PROCESS_PEAK_RSS_SAMPLER: OnceLock<fn() -> u64> = OnceLock::new();

/// Process-wide monotonic peak resident memory observed across all
/// [`sample_process_rss`] calls so `peak_rss_bytes` never decreases.
static OBSERVED_PEAK_RSS_BYTES: AtomicU64 = AtomicU64::new(0);

/// Registers a host-provided portable `peak_rss_bytes` (OS high-water mark)
/// sampler used by opt-in [`QueryProfile`] work diagnostics alongside
/// `sysinfo`'s current resident memory reading.
///
/// The first registration wins; subsequent calls are ignored so concurrent
/// startup paths remain idempotent.
pub fn register_process_rss_sampler(sampler: fn() -> u64) {
    let _ = PROCESS_PEAK_RSS_SAMPLER.set(sampler);
}

/// Samples current and peak process resident memory portably.
///
/// Reads genuine current resident memory (`current_rss_bytes`) for the current
/// PID through `sysinfo`, combines it with the host-registered OS peak RSS
/// sampler when installed (such as `mi_process_info`'s `peak_rss` on
/// `wyrd-server`), and updates [`OBSERVED_PEAK_RSS_BYTES`] so the returned
/// `peak_rss_bytes` is always monotonically non-decreasing and at least
/// `current_rss_bytes`.
#[must_use]
pub(crate) fn sample_process_rss() -> ProcessRssSnapshot {
    let pid = Pid::from_u32(std::process::id());
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_memory(),
    );
    let current = system.process(pid).map_or(0, sysinfo::Process::memory);
    let os_peak = PROCESS_PEAK_RSS_SAMPLER
        .get()
        .map_or(current, |sampler| sampler());
    let candidate_peak = os_peak.max(current);
    let peak = OBSERVED_PEAK_RSS_BYTES
        .fetch_max(candidate_peak, Ordering::Relaxed)
        .max(candidate_peak);
    ProcessRssSnapshot {
        current_rss_bytes: current,
        peak_rss_bytes: peak,
    }
}

/// Execution stage whose elapsed nanoseconds are tracked on [`QueryProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubstrateStage {
    /// Scan scheduling and partition dispatch stage.
    ScanSchedule,
    /// Columnar segment decode stage.
    Decode,
    /// Operator row/tile ingest stage.
    Ingest,
    /// Cross-partition state merge stage.
    Merge,
}

/// Point-in-time snapshot of substrate counters and per-stage nanosecond
/// timings accumulated on one [`QueryProfile`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubstrateDiagnosticsSnapshot {
    /// Total physical scans built.
    pub(crate) scans_built: u64,
    /// Total storage files opened.
    pub(crate) files_opened: u64,
    /// Total column segments scanned.
    pub(crate) segments_scanned: u64,
    /// Total encoded bytes read.
    pub(crate) bytes_read: u64,
    /// Total hashes computed.
    pub(crate) hashes_computed: u64,
    /// Total dictionary slices materialized.
    pub(crate) dict_slices_materialized: u64,
    /// Total nanoseconds spent scheduling scans.
    pub(crate) scan_schedule_ns: u64,
    /// Total nanoseconds spent decoding segments.
    pub(crate) decode_ns: u64,
    /// Total nanoseconds spent ingesting rows/tiles.
    pub(crate) ingest_ns: u64,
    /// Total nanoseconds spent merging partial states.
    pub(crate) merge_ns: u64,
}

/// Process-launch environment variable that opts into Oracle query work
/// diagnostics capture.
const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Process-launch opt-in cache for `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
///
/// Read once per process so hot-path [`QueryProfile::new_if_enabled`] checks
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
/// Installing an ordinary `metrics` recorder enables [`QueryProfile`] but
/// never enables work-diagnostic counter allocation, folding, or emission.
#[inline]
#[must_use]
pub(crate) fn work_diagnostics_enabled() -> bool {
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

/// Returns `true` when `name` is one of the opt-in REQ-011 query work
/// diagnostic counter names.
#[inline]
fn is_work_diagnostic_metric(name: &str) -> bool {
    matches!(
        name,
        PREPARED_TILES_CONSUMED_METRIC
            | GENERIC_DECODE_SPANS_METRIC
            | CODE_DOMAIN_ROWS_METRIC
            | DEFERRED_MATERIALIZATIONS_METRIC
            | FULL_STRING_FALLBACK_ROWS_METRIC
            | FUSED_DISTINCT_RIDER_ROWS_METRIC
            | TWO_PASS_ADMITTED_KEYS_METRIC
            | TWO_PASS_ELIMINATED_ROWS_METRIC
            | TWO_PASS_DECLINED_METRIC
            | TOPK_PAYLOAD_ROWS_GATHERED_METRIC
            | UNORDERED_LIMIT_LOCKED_GROUPS_METRIC
    )
}

/// Returns `true` when `operator_name` is an execution-plan operator expected
/// to emit REQ-011 work-diagnostic counters whenever
/// [`work_diagnostics_enabled`] is `true` on the executing node.
#[inline]
fn is_work_diagnostic_operator(operator_name: &str) -> bool {
    matches!(
        operator_name,
        "FusedScalarAggregateExec"
            | "FusedDictGroupExec"
            | "FusedDistinctRidersExec"
            | "FusedTwoPassTopKExec"
            | "TwoPassDeclinedMarkerExec"
            | "VortexTopKScanExec"
            | "FusedUnorderedLimitExec"
    ) || (cfg!(test) && operator_name == "SyntheticWorkPlan")
}

/// Completeness status emitted on settled REQ-011 work-diagnostic records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkEvidenceStatus {
    /// Every participating work-diagnostic operator/partition reported counters.
    Complete,
    /// At least one participating work-diagnostic operator/partition reported
    /// counters, while at least one other lacked work-diagnostic counters.
    Partial,
    /// No participating work-diagnostic operator reported counters (for
    /// example, remote workers ran without capture or no root was folded).
    Unavailable,
}

impl WorkEvidenceStatus {
    /// Returns the canonical lowercase status string emitted to logs and spans.
    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Returns `true` when an operator-qualified profile event key
/// (`<operator>.<metric>`) belongs to an opt-in query work diagnostic counter.
#[inline]
fn is_work_diagnostic_event(event: &str) -> bool {
    event
        .rsplit_once('.')
        .is_some_and(|(_, metric)| is_work_diagnostic_metric(metric))
}

/// Returns `true` when `name` is one of the pinned substrate counter or
/// per-stage nanosecond metric names folded directly into [`QueryProfile`].
#[inline]
fn is_substrate_diagnostic_metric(name: &str) -> bool {
    matches!(
        name,
        SCANS_BUILT_METRIC
            | FILES_OPENED_METRIC
            | SEGMENTS_SCANNED_METRIC
            | BYTES_READ_METRIC
            | HASHES_COMPUTED_METRIC
            | DICT_SLICES_MATERIALIZED_METRIC
            | SCAN_SCHEDULE_NS_METRIC
            | DECODE_NS_METRIC
            | INGEST_NS_METRIC
            | MERGE_NS_METRIC
    )
}

/// Returns `true` when an operator-qualified profile event key
/// (`<operator>.<metric>`) belongs to a substrate diagnostic counter or stage
/// timing emitted under `Oracle.<metric>`.
#[inline]
fn is_substrate_diagnostic_event(event: &str) -> bool {
    event
        .rsplit_once('.')
        .is_some_and(|(_, metric)| is_substrate_diagnostic_metric(metric))
}

/// Reads the active W3C trace identifier from the current span, preferring a
/// continued caller trace when present.
fn current_trace_id() -> Option<String> {
    wyrd_telemetry::continued_context()
        .or_else(wyrd_telemetry::current_context)
        .map(|context| context.trace_id)
}

/// Opt-in per-query work-diagnostic accumulators and trace identity.
///
/// Allocated behind `Option<Box<WorkDiagnostics>>` on [`QueryProfile`] only
/// when [`work_diagnostics_enabled`] is `true`, so disabled execution
/// allocates no work-diagnostic counter state or trace strings.
#[derive(Debug)]
struct WorkDiagnostics {
    /// Caller or span trace identifier captured for leader profile joins.
    trace_id: Option<String>,
    /// Total `prepared_tiles_consumed` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    prepared_tiles_consumed: AtomicU64,
    /// Total `generic_decode_spans` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    generic_decode_spans: AtomicU64,
    /// Total `code_domain_rows` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    code_domain_rows: AtomicU64,
    /// Total `deferred_materializations` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    deferred_materializations: AtomicU64,
    /// Total `full_string_fallback_rows` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    full_string_fallback_rows: AtomicU64,
    /// Total `fused_distinct_rider_rows` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    fused_distinct_rider_rows: AtomicU64,
    /// Total `two_pass_admitted_keys` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    two_pass_admitted_keys: AtomicU64,
    /// Total `two_pass_eliminated_rows` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    two_pass_eliminated_rows: AtomicU64,
    /// Total `two_pass_declined` folded from the executed physical plan,
    /// including remote stages folded once on the leader.
    two_pass_declined: AtomicU64,
    /// Total `topk_payload_rows_gathered` folded from the executed physical
    /// plan, including remote stages folded once on the leader.
    topk_payload_rows_gathered: AtomicU64,
    /// Total `unordered_limit_locked_groups` folded from the executed physical
    /// plan, including remote stages folded once on the leader.
    unordered_limit_locked_groups: AtomicU64,
    /// Number of participating work-diagnostic operator/partition contributions
    /// that reported at least one REQ-011 work-diagnostic counter.
    observed_work_contributions: AtomicU64,
    /// Number of participating work-diagnostic operator/partition contributions
    /// that executed without reporting any REQ-011 work-diagnostic counter.
    missing_work_contributions: AtomicU64,
    /// Whether [`QueryProfile::fold_root`] folded an executed plan into this
    /// record (`false` distinguishes an unfolded/abandoned profile from a
    /// folded plan that executed zero fused diagnostic operators).
    folded: std::sync::atomic::AtomicBool,
}

impl WorkDiagnostics {
    /// Allocates fresh zero-initialized work-diagnostic accumulators carrying
    /// the caller's explicit request trace identity when present (normalized to
    /// lowercase ASCII and ignoring empty/whitespace values, falling back to
    /// the active tracing span's trace identity at creation time).
    fn new(trace_id: Option<&str>) -> Self {
        Self {
            trace_id: trace_id
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_ascii_lowercase)
                .or_else(current_trace_id),
            prepared_tiles_consumed: AtomicU64::new(0),
            generic_decode_spans: AtomicU64::new(0),
            code_domain_rows: AtomicU64::new(0),
            deferred_materializations: AtomicU64::new(0),
            full_string_fallback_rows: AtomicU64::new(0),
            fused_distinct_rider_rows: AtomicU64::new(0),
            two_pass_admitted_keys: AtomicU64::new(0),
            two_pass_eliminated_rows: AtomicU64::new(0),
            two_pass_declined: AtomicU64::new(0),
            topk_payload_rows_gathered: AtomicU64::new(0),
            unordered_limit_locked_groups: AtomicU64::new(0),
            observed_work_contributions: AtomicU64::new(0),
            missing_work_contributions: AtomicU64::new(0),
            folded: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Adds one executed-plan `prepared_tiles_consumed` count.
    #[inline]
    fn add_prepared_tiles(&self, amount: u64) {
        self.prepared_tiles_consumed
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `generic_decode_spans` count.
    #[inline]
    fn add_generic_decode_spans(&self, amount: u64) {
        self.generic_decode_spans
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `code_domain_rows` count.
    #[inline]
    fn add_code_domain_rows(&self, amount: u64) {
        self.code_domain_rows.fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `deferred_materializations` count.
    #[inline]
    fn add_deferred_materializations(&self, amount: u64) {
        self.deferred_materializations
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `full_string_fallback_rows` count.
    #[inline]
    fn add_full_string_fallback_rows(&self, amount: u64) {
        self.full_string_fallback_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `fused_distinct_rider_rows` count.
    #[inline]
    fn add_fused_distinct_rider_rows(&self, amount: u64) {
        self.fused_distinct_rider_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_admitted_keys` count.
    #[inline]
    fn add_two_pass_admitted_keys(&self, amount: u64) {
        self.two_pass_admitted_keys
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_eliminated_rows` count.
    #[inline]
    fn add_two_pass_eliminated_rows(&self, amount: u64) {
        self.two_pass_eliminated_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_declined` count.
    #[inline]
    fn add_two_pass_declined(&self, amount: u64) {
        self.two_pass_declined.fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `topk_payload_rows_gathered` count.
    #[inline]
    fn add_topk_payload_rows_gathered(&self, amount: u64) {
        self.topk_payload_rows_gathered
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `unordered_limit_locked_groups` count.
    #[inline]
    fn add_unordered_limit_locked_groups(&self, amount: u64) {
        self.unordered_limit_locked_groups
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Returns the folded `prepared_tiles_consumed` total.
    #[inline]
    fn prepared_tiles(&self) -> u64 {
        self.prepared_tiles_consumed.load(Ordering::Relaxed)
    }

    /// Returns the folded `generic_decode_spans` total.
    #[inline]
    fn generic_spans(&self) -> u64 {
        self.generic_decode_spans.load(Ordering::Relaxed)
    }

    /// Returns the folded `code_domain_rows` total.
    #[inline]
    fn code_domain_rows(&self) -> u64 {
        self.code_domain_rows.load(Ordering::Relaxed)
    }

    /// Returns the folded `deferred_materializations` total.
    #[inline]
    fn deferred_materializations(&self) -> u64 {
        self.deferred_materializations.load(Ordering::Relaxed)
    }

    /// Returns the folded `full_string_fallback_rows` total.
    #[inline]
    fn full_string_fallback_rows(&self) -> u64 {
        self.full_string_fallback_rows.load(Ordering::Relaxed)
    }

    /// Returns the folded `fused_distinct_rider_rows` total.
    #[inline]
    fn fused_distinct_rider_rows(&self) -> u64 {
        self.fused_distinct_rider_rows.load(Ordering::Relaxed)
    }

    /// Returns the folded `two_pass_admitted_keys` total.
    #[inline]
    fn two_pass_admitted_keys(&self) -> u64 {
        self.two_pass_admitted_keys.load(Ordering::Relaxed)
    }

    /// Returns the folded `two_pass_eliminated_rows` total.
    #[inline]
    fn two_pass_eliminated_rows(&self) -> u64 {
        self.two_pass_eliminated_rows.load(Ordering::Relaxed)
    }

    /// Returns the folded `two_pass_declined` total.
    #[inline]
    fn two_pass_declined(&self) -> u64 {
        self.two_pass_declined.load(Ordering::Relaxed)
    }

    /// Returns the folded `topk_payload_rows_gathered` total.
    #[inline]
    fn topk_payload_rows_gathered(&self) -> u64 {
        self.topk_payload_rows_gathered.load(Ordering::Relaxed)
    }

    /// Returns the folded `unordered_limit_locked_groups` total.
    #[inline]
    fn unordered_limit_locked_groups(&self) -> u64 {
        self.unordered_limit_locked_groups.load(Ordering::Relaxed)
    }

    /// Records observed and missing work-diagnostic operator/partition
    /// contributions discovered while folding one executed plan node.
    #[inline]
    fn record_work_observations(&self, observed: u64, missing: u64) {
        if observed > 0 {
            self.observed_work_contributions
                .fetch_add(observed, Ordering::Relaxed);
        }
        if missing > 0 {
            self.missing_work_contributions
                .fetch_add(missing, Ordering::Relaxed);
        }
    }

    /// Derives the settled evidence completeness status from observed versus
    /// missing work-diagnostic contributions.
    #[inline]
    fn evidence_status(&self) -> WorkEvidenceStatus {
        let observed = self.observed_work_contributions.load(Ordering::Relaxed);
        let missing = self.missing_work_contributions.load(Ordering::Relaxed);
        if !self.folded.load(Ordering::Relaxed) || (observed == 0 && missing > 0) {
            WorkEvidenceStatus::Unavailable
        } else if missing > 0 {
            WorkEvidenceStatus::Partial
        } else {
            WorkEvidenceStatus::Complete
        }
    }
}

/// Zero-allocation atomic nanosecond accumulator for one Oracle step.
#[derive(Debug)]
pub(crate) struct StepTime {
    /// Accumulated nanoseconds across all completed timers for this step.
    nanos: AtomicU64,
    /// Whether timing is enabled on the owning [`QueryProfile`].
    enabled: bool,
}

impl StepTime {
    /// Creates a new accumulator gated by `enabled`.
    const fn new(enabled: bool) -> Self {
        Self {
            nanos: AtomicU64::new(0),
            enabled,
        }
    }

    /// Starts a scoped timer for this step; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn timer(&self) -> StepTimer<'_> {
        StepTimer {
            target: self,
            started: self.enabled.then(Instant::now),
        }
    }

    /// Returns the total accumulated nanoseconds.
    #[inline]
    fn value(&self) -> u64 {
        self.nanos.load(Ordering::Relaxed)
    }
}

/// Scoped timer guard that adds elapsed nanoseconds into its [`StepTime`] on
/// [`Self::done`] or [`Drop`].
pub(crate) struct StepTimer<'a> {
    target: &'a StepTime,
    started: Option<Instant>,
}

impl StepTimer<'_> {
    /// Stops the timer and records elapsed nanoseconds.
    #[inline]
    pub(crate) fn done(mut self) {
        self.record();
    }

    /// Records elapsed nanoseconds into the parent [`StepTime`] exactly once.
    ///
    /// Consumes `self.started` via [`Option::take`] so calling [`Self::done`]
    /// followed by [`Drop::drop`] is idempotent and never double-counts.
    /// Saturates at [`u64::MAX`] if elapsed nanoseconds overflow 64 bits.
    /// No-op when profiling was disabled at timer creation (`started` is `None`).
    #[inline]
    fn record(&mut self) {
        if let Some(started) = self.started.take() {
            let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.target.nanos.fetch_add(nanos, Ordering::Relaxed);
        }
    }
}

impl Drop for StepTimer<'_> {
    #[inline]
    fn drop(&mut self) {
        self.record();
    }
}

/// Zero-allocation atomic counter for one Oracle event.
#[derive(Debug)]
pub(crate) struct StepCount {
    count: AtomicU64,
}

impl StepCount {
    /// Creates a zero-initialized counter.
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
        }
    }

    /// Adds `n` to this counter.
    #[inline]
    pub(crate) fn add(&self, n: usize) {
        self.count.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// Returns the current count.
    #[inline]
    fn value(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }
}

/// Accumulated time and counts for one query, emitted when the last owner drops.
///
/// Shared by the attempt's planned cut and its returned stream. The stream is
/// the last owner on every successful path, and drops it only after every
/// descendant of the query has settled, so the emitted profile includes every
/// operator's final metrics.
#[derive(Debug)]
pub(crate) struct QueryProfile {
    /// Whether profiling is active for this attempt (gated at construction on
    /// `DEBUG` tracing or an installed `metrics` recorder).
    enabled: bool,
    /// The read-only tenant-scoped statement that returns every pointer.
    pub(crate) cut_read: StepTime,
    /// Reading every acquired table's metadata and manifests.
    pub(crate) cut_materialize: StepTime,
    /// Listing live Scribe streams on the frozen roster.
    pub(crate) scribe_listing: StepTime,
    /// Registering the pinned cut's table providers.
    pub(crate) provider_setup: StepTime,
    /// Planning the one physical root from SQL.
    pub(crate) physical_planning: StepTime,
    /// Estimating the bytes the plan scans and sizing its partitions.
    pub(crate) scan_sizing: StepTime,
    /// Acquiring query admission, queueing included.
    pub(crate) admission: StepTime,
    /// Staging the read decision and binding sources to the retained root.
    pub(crate) audit_bind: StepTime,
    /// Selections discarded because a captured Scribe reported a publication
    /// revision above the cut's, each followed by a fresh pin under the same
    /// profile.
    pub(crate) selection_retries: StepCount,
    /// Substrate counter: physical scans built for this query.
    scans_built: AtomicU64,
    /// Substrate counter: storage files opened for this query.
    files_opened: AtomicU64,
    /// Substrate counter: column segments scanned for this query.
    segments_scanned: AtomicU64,
    /// Substrate counter: encoded bytes read for this query.
    bytes_read: AtomicU64,
    /// Substrate counter: group/distinct hashes computed for this query.
    hashes_computed: AtomicU64,
    /// Substrate counter: dictionary slices materialized for this query.
    dict_slices_materialized: AtomicU64,
    /// Per-stage timing: nanoseconds spent scheduling scans.
    scan_schedule_ns: AtomicU64,
    /// Per-stage timing: nanoseconds spent decoding segments.
    decode_ns: AtomicU64,
    /// Per-stage timing: nanoseconds spent ingesting rows/tiles.
    ingest_ns: AtomicU64,
    /// Per-stage timing: nanoseconds spent merging partial states.
    merge_ns: AtomicU64,
    /// Operator metrics folded from the executed root when its owner released
    /// it.
    operators: Mutex<BTreeMap<String, ProfileValue>>,
    /// Opt-in work-diagnostic state; `None` whenever
    /// [`work_diagnostics_enabled`] is `false` so disabled execution allocates
    /// no counter state or trace strings.
    work_diagnostics: Option<Box<WorkDiagnostics>>,
}

/// Returns `true` when a non-noop `metrics` recorder is active on this thread
/// or globally.
///
/// `metrics::with_recorder` falls back to its crate-private
/// `static NOOP_RECORDER: NoopRecorder` (zero-sized static symbol whose
/// address is not `dangling()`). Real stateful recorders (such as Prometheus)
/// have `size_of_val > 0`, and global ZST recorders installed via
/// `set_global_recorder` (`Box::leak`) carry the dangling ZST address.
#[inline]
fn metrics_recorder_installed() -> bool {
    metrics::with_recorder(|recorder| {
        std::mem::size_of_val(recorder) > 0
            || std::ptr::eq(
                std::ptr::from_ref(recorder).cast::<()>(),
                std::ptr::dangling::<()>(),
            )
    })
}

/// Process-wide shared disabled [`QueryProfile`] reused when profiling is
/// inactive so warm queries avoid per-query `Arc<QueryProfile>` heap
/// allocations.
static DISABLED_QUERY_PROFILE: LazyLock<Arc<QueryProfile>> =
    LazyLock::new(|| Arc::new(QueryProfile::with_enabled(false)));

impl QueryProfile {
    /// Creates a fresh profile, gated on whether `DEBUG` tracing, a global
    /// `metrics` recorder, or explicit work diagnostics
    /// (`WYRD_ORACLE_WORK_DIAGNOSTICS=1`) is active.
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        let work_diag = work_diagnostics_enabled();
        let enabled =
            work_diag || tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        Self::with_options(enabled, work_diag)
    }

    /// Allocates a new [`QueryProfile`] only when profiling is enabled
    /// (`DEBUG` tracing, a non-noop `metrics` recorder, or explicit
    /// `WYRD_ORACLE_WORK_DIAGNOSTICS=1`); returns `None` when disabled so warm
    /// queries pay zero heap allocation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_if_enabled() -> Option<Arc<Self>> {
        Self::new_if_enabled_with_trace(None)
    }

    /// Allocates a new [`QueryProfile`] pinned to `trace_id` when profiling is
    /// enabled (`DEBUG` tracing, a non-noop `metrics` recorder, or explicit
    /// `WYRD_ORACLE_WORK_DIAGNOSTICS=1`).
    ///
    /// Retaining the request's explicit `trace_id` prevents asynchronous stream
    /// settlement or Drop-time context switches from emitting an unrelated
    /// ambient trace identity.
    #[must_use]
    pub(crate) fn new_if_enabled_with_trace(trace_id: Option<&str>) -> Option<Arc<Self>> {
        let work_diag = work_diagnostics_enabled();
        let enabled =
            work_diag || tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        enabled.then(|| Arc::new(Self::with_options_and_trace(true, work_diag, trace_id)))
    }

    /// Returns a cheap clone of the process-wide disabled [`QueryProfile`],
    /// avoiding per-query heap allocation on interfaces that require an
    /// `Arc<QueryProfile>`.
    #[must_use]
    pub(crate) fn disabled_shared() -> Arc<Self> {
        Arc::clone(&DISABLED_QUERY_PROFILE)
    }

    /// Returns whether profiling is active on this profile instance.
    #[inline]
    #[must_use]
    pub(crate) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Records `count` physical scans built; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn record_scan_built(&self, count: u64) {
        if self.enabled && count > 0 {
            self.scans_built.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `count` storage files opened; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn record_file_opened(&self, count: u64) {
        if self.enabled && count > 0 {
            self.files_opened.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `count` column segments scanned; no-op when profiling is
    /// disabled.
    #[inline]
    pub(crate) fn record_segments_scanned(&self, count: u64) {
        if self.enabled && count > 0 {
            self.segments_scanned.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `bytes` of encoded storage read; no-op when profiling is
    /// disabled.
    #[inline]
    pub(crate) fn record_bytes_read(&self, bytes: u64) {
        if self.enabled && bytes > 0 {
            self.bytes_read.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Records `count` hashes computed; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn record_hashes_computed(&self, count: u64) {
        if self.enabled && count > 0 {
            self.hashes_computed.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `count` dictionary slices materialized; no-op when profiling is
    /// disabled.
    #[inline]
    pub(crate) fn record_dict_slice_materialized(&self, count: u64) {
        if self.enabled && count > 0 {
            self.dict_slices_materialized
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Records `nanos` elapsed in `stage`; no-op when profiling is disabled.
    #[inline]
    pub(crate) fn record_stage_ns(&self, stage: SubstrateStage, nanos: u64) {
        if !self.enabled || nanos == 0 {
            return;
        }
        let target = match stage {
            SubstrateStage::ScanSchedule => &self.scan_schedule_ns,
            SubstrateStage::Decode => &self.decode_ns,
            SubstrateStage::Ingest => &self.ingest_ns,
            SubstrateStage::Merge => &self.merge_ns,
        };
        target.fetch_add(nanos, Ordering::Relaxed);
    }

    /// Returns a point-in-time snapshot of all substrate counters and per-stage
    /// nanosecond totals recorded on this profile.
    #[inline]
    #[must_use]
    pub(crate) fn substrate_snapshot(&self) -> SubstrateDiagnosticsSnapshot {
        SubstrateDiagnosticsSnapshot {
            scans_built: self.scans_built.load(Ordering::Relaxed),
            files_opened: self.files_opened.load(Ordering::Relaxed),
            segments_scanned: self.segments_scanned.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            hashes_computed: self.hashes_computed.load(Ordering::Relaxed),
            dict_slices_materialized: self.dict_slices_materialized.load(Ordering::Relaxed),
            scan_schedule_ns: self.scan_schedule_ns.load(Ordering::Relaxed),
            decode_ns: self.decode_ns.load(Ordering::Relaxed),
            ingest_ns: self.ingest_ns.load(Ordering::Relaxed),
            merge_ns: self.merge_ns.load(Ordering::Relaxed),
        }
    }

    /// Returns a test-only snapshot of key folded REQ-011 work-diagnostic
    /// counters (`(generic_decode_spans, full_string_fallback_rows,
    /// topk_payload_rows_gathered, code_domain_rows)`).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn work_diagnostic_counts(&self) -> (u64, u64, u64, u64) {
        self.work_diagnostics.as_deref().map_or((0, 0, 0, 0), |d| {
            (
                d.generic_spans(),
                d.full_string_fallback_rows(),
                d.topk_payload_rows_gathered(),
                d.code_domain_rows(),
            )
        })
    }

    /// Creates a profile with explicit `enabled` state and work diagnostics
    /// disabled (used by [`DISABLED_QUERY_PROFILE`] and unit tests that
    /// inspect [`Self::events`] directly).
    const fn with_enabled(enabled: bool) -> Self {
        Self {
            enabled,
            cut_read: StepTime::new(enabled),
            cut_materialize: StepTime::new(enabled),
            scribe_listing: StepTime::new(enabled),
            provider_setup: StepTime::new(enabled),
            physical_planning: StepTime::new(enabled),
            scan_sizing: StepTime::new(enabled),
            admission: StepTime::new(enabled),
            audit_bind: StepTime::new(enabled),
            selection_retries: StepCount::new(),
            scans_built: AtomicU64::new(0),
            files_opened: AtomicU64::new(0),
            segments_scanned: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            hashes_computed: AtomicU64::new(0),
            dict_slices_materialized: AtomicU64::new(0),
            scan_schedule_ns: AtomicU64::new(0),
            decode_ns: AtomicU64::new(0),
            ingest_ns: AtomicU64::new(0),
            merge_ns: AtomicU64::new(0),
            operators: Mutex::new(BTreeMap::new()),
            work_diagnostics: None,
        }
    }

    /// Creates a profile with explicit `enabled` and `work_diag` states,
    /// allocating [`WorkDiagnostics`] only when both are `true`.
    #[cfg(test)]
    fn with_options(enabled: bool, work_diag: bool) -> Self {
        Self::with_options_and_trace(enabled, work_diag, None)
    }

    /// Creates a profile with explicit `enabled`, `work_diag`, and `trace_id`
    /// states, allocating [`WorkDiagnostics`] only when both booleans are
    /// `true`.
    fn with_options_and_trace(enabled: bool, work_diag: bool, trace_id: Option<&str>) -> Self {
        let mut profile = Self::with_enabled(enabled);
        if enabled && work_diag {
            profile.work_diagnostics = Some(Box::new(WorkDiagnostics::new(trace_id)));
        }
        profile
    }

    /// Folds the executed root's operator metrics into this profile.
    pub(crate) fn fold_root(&self, root: &dyn ExecutionPlan) {
        if !self.enabled {
            return;
        }
        let mut operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let work_diag = self.work_diagnostics.as_deref();
        if let Some(diag) = work_diag {
            diag.folded.store(true, Ordering::Relaxed);
        }
        self.fold_plan(root, &mut operators, work_diag);
        operators.retain(|event, _| {
            !is_substrate_diagnostic_event(event)
                && (work_diag.is_some() || !is_work_diagnostic_event(event))
        });
    }

    /// Collects every event: the Oracle's steps, substrate counters/timings,
    /// and each operator's metrics.
    fn events(&self) -> BTreeMap<String, ProfileValue> {
        let mut events = BTreeMap::new();
        let substrate = self.substrate_snapshot();
        for (name, val) in [
            ("cut_read", self.cut_read.value()),
            ("cut_materialize", self.cut_materialize.value()),
            ("scribe_listing", self.scribe_listing.value()),
            ("provider_setup", self.provider_setup.value()),
            ("physical_planning", self.physical_planning.value()),
            ("scan_sizing", self.scan_sizing.value()),
            ("admission", self.admission.value()),
            ("audit_bind", self.audit_bind.value()),
            (SCAN_SCHEDULE_NS_METRIC, substrate.scan_schedule_ns),
            (DECODE_NS_METRIC, substrate.decode_ns),
            (INGEST_NS_METRIC, substrate.ingest_ns),
            (MERGE_NS_METRIC, substrate.merge_ns),
        ] {
            events.insert(
                format!("{ORACLE_EVENT}.{name}"),
                ProfileValue::Nanoseconds(val),
            );
        }
        for (name, val) in [
            ("selection_retries", self.selection_retries.value()),
            (SCANS_BUILT_METRIC, substrate.scans_built),
            (FILES_OPENED_METRIC, substrate.files_opened),
            (SEGMENTS_SCANNED_METRIC, substrate.segments_scanned),
            (BYTES_READ_METRIC, substrate.bytes_read),
            (HASHES_COMPUTED_METRIC, substrate.hashes_computed),
            (
                DICT_SLICES_MATERIALIZED_METRIC,
                substrate.dict_slices_materialized,
            ),
        ] {
            events.insert(format!("{ORACLE_EVENT}.{name}"), ProfileValue::Count(val));
        }
        events.extend(
            self.operators
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(event, value)| (event.clone(), *value)),
        );
        events
    }

    /// Folds one operator's metrics and then its children's.
    ///
    /// Substrate counters and per-stage nanosecond metrics emitted by operators
    /// are folded directly into [`QueryProfile`]'s inline atomic accumulators.
    /// When `work_diagnostics` is `Some`, also sums all 11 opt-in REQ-011
    /// work-diagnostic counters across the executed plan tree (including
    /// remote stages folded once on the leader).
    /// When `work_diagnostics` is `None`, omits work-diagnostic metric keys so
    /// installing an ordinary `metrics` recorder alone never emits them.
    fn fold_plan(
        &self,
        plan: &dyn ExecutionPlan,
        events: &mut BTreeMap<String, ProfileValue>,
        work_diagnostics: Option<&WorkDiagnostics>,
    ) {
        if let Some(metrics) = plan.metrics() {
            ProfileValue::fold(plan.name(), &metrics, events);
            for metric in metrics.iter() {
                match metric.value() {
                    MetricValue::Count { name, count } => {
                        let amount = u64::try_from(count.value()).unwrap_or(u64::MAX);
                        match name.as_ref() {
                            SCANS_BUILT_METRIC => self.record_scan_built(amount),
                            FILES_OPENED_METRIC => self.record_file_opened(amount),
                            SEGMENTS_SCANNED_METRIC => self.record_segments_scanned(amount),
                            BYTES_READ_METRIC => self.record_bytes_read(amount),
                            HASHES_COMPUTED_METRIC => self.record_hashes_computed(amount),
                            DICT_SLICES_MATERIALIZED_METRIC => {
                                self.record_dict_slice_materialized(amount);
                            }
                            SCAN_SCHEDULE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::ScanSchedule, amount);
                            }
                            DECODE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Decode, amount);
                            }
                            INGEST_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Ingest, amount);
                            }
                            MERGE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Merge, amount);
                            }
                            _ => {}
                        }
                    }
                    MetricValue::Time { name, time } => {
                        let amount = u64::try_from(time.value()).unwrap_or(u64::MAX);
                        match name.as_ref() {
                            SCAN_SCHEDULE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::ScanSchedule, amount);
                            }
                            DECODE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Decode, amount);
                            }
                            INGEST_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Ingest, amount);
                            }
                            MERGE_NS_METRIC => {
                                self.record_stage_ns(SubstrateStage::Merge, amount);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            if let Some(diag) = work_diagnostics {
                let mut executed_partitions = BTreeSet::new();
                let mut observed_partitions = BTreeSet::new();
                let mut has_global_work_metric = false;
                for metric in metrics.iter() {
                    if let Some(partition) = metric.partition() {
                        executed_partitions.insert(partition);
                    }
                    if let MetricValue::Count { name, count } = metric.value() {
                        let amount = u64::try_from(count.value()).unwrap_or(u64::MAX);
                        let matched = match name.as_ref() {
                            PREPARED_TILES_CONSUMED_METRIC => {
                                diag.add_prepared_tiles(amount);
                                true
                            }
                            GENERIC_DECODE_SPANS_METRIC => {
                                diag.add_generic_decode_spans(amount);
                                true
                            }
                            CODE_DOMAIN_ROWS_METRIC => {
                                diag.add_code_domain_rows(amount);
                                true
                            }
                            DEFERRED_MATERIALIZATIONS_METRIC => {
                                diag.add_deferred_materializations(amount);
                                true
                            }
                            FULL_STRING_FALLBACK_ROWS_METRIC => {
                                diag.add_full_string_fallback_rows(amount);
                                true
                            }
                            FUSED_DISTINCT_RIDER_ROWS_METRIC => {
                                diag.add_fused_distinct_rider_rows(amount);
                                true
                            }
                            TWO_PASS_ADMITTED_KEYS_METRIC => {
                                diag.add_two_pass_admitted_keys(amount);
                                true
                            }
                            TWO_PASS_ELIMINATED_ROWS_METRIC => {
                                diag.add_two_pass_eliminated_rows(amount);
                                true
                            }
                            TWO_PASS_DECLINED_METRIC => {
                                diag.add_two_pass_declined(amount);
                                true
                            }
                            TOPK_PAYLOAD_ROWS_GATHERED_METRIC => {
                                diag.add_topk_payload_rows_gathered(amount);
                                true
                            }
                            UNORDERED_LIMIT_LOCKED_GROUPS_METRIC => {
                                diag.add_unordered_limit_locked_groups(amount);
                                true
                            }
                            _ => false,
                        };
                        if matched {
                            if let Some(partition) = metric.partition() {
                                observed_partitions.insert(partition);
                            } else {
                                has_global_work_metric = true;
                            }
                        }
                    }
                }
                if !observed_partitions.is_empty() || has_global_work_metric {
                    let observed = if observed_partitions.is_empty() {
                        1
                    } else {
                        u64::try_from(observed_partitions.len()).unwrap_or(u64::MAX)
                    };
                    let missing = if has_global_work_metric {
                        0
                    } else {
                        u64::try_from(executed_partitions.difference(&observed_partitions).count())
                            .unwrap_or(u64::MAX)
                    };
                    diag.record_work_observations(observed, missing);
                } else if is_work_diagnostic_operator(plan.name()) {
                    let missing =
                        u64::try_from(executed_partitions.len().max(1)).unwrap_or(u64::MAX);
                    diag.record_work_observations(0, missing);
                }
            }
        } else if let Some(diag) = work_diagnostics
            && is_work_diagnostic_operator(plan.name())
        {
            diag.record_work_observations(0, 1);
        }
        for child in plan.children() {
            self.fold_plan(child.as_ref(), events, work_diagnostics);
        }
    }
}

impl Drop for QueryProfile {
    /// Emits the profile once as [`ProfileFamily::ORACLE_QUERY`] when enabled.
    ///
    /// When opt-in work diagnostics are active, also records all 11 folded
    /// REQ-011 work-diagnostic totals on the active leader
    /// `bifrost.oracle.stream` span and emits one structured `INFO`
    /// work-diagnostics record keyed by `trace_id`.
    fn drop(&mut self) {
        if !self.enabled {
            return;
        }
        let substrate = self.substrate_snapshot();
        if let Some(diag) = self.work_diagnostics.as_deref() {
            let evidence_status = diag.evidence_status();
            let rss = sample_process_rss();
            let span = tracing::Span::current();
            span.record("evidence_status", evidence_status.as_str());
            let trace_id = diag.trace_id.as_deref().unwrap_or_default();
            if evidence_status == WorkEvidenceStatus::Unavailable {
                tracing::info!(
                    target: "vala_bifrost_redux::oracle::profile",
                    trace_id = %trace_id,
                    evidence_status = %evidence_status.as_str(),
                    "Oracle query work diagnostics"
                );
            } else {
                let prepared_tiles = diag.prepared_tiles();
                let generic_spans = diag.generic_spans();
                let code_domain_rows = diag.code_domain_rows();
                let deferred_materializations = diag.deferred_materializations();
                let full_string_fallback_rows = diag.full_string_fallback_rows();
                let fused_distinct_rider_rows = diag.fused_distinct_rider_rows();
                let two_pass_admitted_keys = diag.two_pass_admitted_keys();
                let two_pass_eliminated_rows = diag.two_pass_eliminated_rows();
                let two_pass_declined = diag.two_pass_declined();
                let topk_payload_rows_gathered = diag.topk_payload_rows_gathered();
                let unordered_limit_locked_groups = diag.unordered_limit_locked_groups();
                span.record(PREPARED_TILES_CONSUMED_METRIC, prepared_tiles);
                span.record(GENERIC_DECODE_SPANS_METRIC, generic_spans);
                span.record(CODE_DOMAIN_ROWS_METRIC, code_domain_rows);
                span.record(DEFERRED_MATERIALIZATIONS_METRIC, deferred_materializations);
                span.record(FULL_STRING_FALLBACK_ROWS_METRIC, full_string_fallback_rows);
                span.record(FUSED_DISTINCT_RIDER_ROWS_METRIC, fused_distinct_rider_rows);
                span.record(TWO_PASS_ADMITTED_KEYS_METRIC, two_pass_admitted_keys);
                span.record(TWO_PASS_ELIMINATED_ROWS_METRIC, two_pass_eliminated_rows);
                span.record(TWO_PASS_DECLINED_METRIC, two_pass_declined);
                span.record(
                    TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
                    topk_payload_rows_gathered,
                );
                span.record(
                    UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
                    unordered_limit_locked_groups,
                );
                span.record(SCANS_BUILT_METRIC, substrate.scans_built);
                span.record(FILES_OPENED_METRIC, substrate.files_opened);
                span.record(SEGMENTS_SCANNED_METRIC, substrate.segments_scanned);
                span.record(BYTES_READ_METRIC, substrate.bytes_read);
                span.record(HASHES_COMPUTED_METRIC, substrate.hashes_computed);
                span.record(
                    DICT_SLICES_MATERIALIZED_METRIC,
                    substrate.dict_slices_materialized,
                );
                span.record(SCAN_SCHEDULE_NS_METRIC, substrate.scan_schedule_ns);
                span.record(DECODE_NS_METRIC, substrate.decode_ns);
                span.record(INGEST_NS_METRIC, substrate.ingest_ns);
                span.record(MERGE_NS_METRIC, substrate.merge_ns);
                span.record(CURRENT_RSS_BYTES_METRIC, rss.current_rss_bytes);
                span.record(PEAK_RSS_BYTES_METRIC, rss.peak_rss_bytes);
                tracing::info!(
                    target: "vala_bifrost_redux::oracle::profile",
                    trace_id = %trace_id,
                    evidence_status = %evidence_status.as_str(),
                    prepared_tiles_consumed = prepared_tiles,
                    generic_decode_spans = generic_spans,
                    code_domain_rows = code_domain_rows,
                    deferred_materializations = deferred_materializations,
                    full_string_fallback_rows = full_string_fallback_rows,
                    fused_distinct_rider_rows = fused_distinct_rider_rows,
                    two_pass_admitted_keys = two_pass_admitted_keys,
                    two_pass_eliminated_rows = two_pass_eliminated_rows,
                    two_pass_declined = two_pass_declined,
                    topk_payload_rows_gathered = topk_payload_rows_gathered,
                    unordered_limit_locked_groups = unordered_limit_locked_groups,
                    scans_built = substrate.scans_built,
                    files_opened = substrate.files_opened,
                    segments_scanned = substrate.segments_scanned,
                    bytes_read = substrate.bytes_read,
                    hashes_computed = substrate.hashes_computed,
                    dict_slices_materialized = substrate.dict_slices_materialized,
                    scan_schedule_ns = substrate.scan_schedule_ns,
                    decode_ns = substrate.decode_ns,
                    ingest_ns = substrate.ingest_ns,
                    merge_ns = substrate.merge_ns,
                    current_rss_bytes = rss.current_rss_bytes,
                    peak_rss_bytes = rss.peak_rss_bytes,
                    "Oracle query work diagnostics"
                );
            }
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            ProfileFamily::ORACLE_QUERY.emit(&self.events());
            return;
        }
        // Fast path when DEBUG is off: emit static Oracle step, substrate, and
        // stage counters without allocating a BTreeMap or formatted Strings.
        for (event, val) in [
            ("Oracle.cut_read", self.cut_read.value()),
            ("Oracle.cut_materialize", self.cut_materialize.value()),
            ("Oracle.scribe_listing", self.scribe_listing.value()),
            ("Oracle.provider_setup", self.provider_setup.value()),
            ("Oracle.physical_planning", self.physical_planning.value()),
            ("Oracle.scan_sizing", self.scan_sizing.value()),
            ("Oracle.admission", self.admission.value()),
            ("Oracle.audit_bind", self.audit_bind.value()),
            ("Oracle.scan_schedule_ns", substrate.scan_schedule_ns),
            ("Oracle.decode_ns", substrate.decode_ns),
            ("Oracle.ingest_ns", substrate.ingest_ns),
            ("Oracle.merge_ns", substrate.merge_ns),
        ] {
            metrics::counter!("oracle_query_profile_nanoseconds_total", "event" => event)
                .increment(val);
        }
        for (event, val) in [
            ("Oracle.selection_retries", self.selection_retries.value()),
            ("Oracle.scans_built", substrate.scans_built),
            ("Oracle.files_opened", substrate.files_opened),
            ("Oracle.segments_scanned", substrate.segments_scanned),
            ("Oracle.bytes_read", substrate.bytes_read),
            ("Oracle.hashes_computed", substrate.hashes_computed),
            (
                "Oracle.dict_slices_materialized",
                substrate.dict_slices_materialized,
            ),
        ] {
            metrics::counter!("oracle_query_profile_count_total", "event" => event).increment(val);
        }
        let operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (event, value) in operators.iter() {
            match *value {
                ProfileValue::Nanoseconds(amount) => {
                    metrics::counter!(
                        "oracle_query_profile_nanoseconds_total",
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
                ProfileValue::Count(amount) => {
                    metrics::counter!(
                        "oracle_query_profile_count_total",
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
            }
        }
        metrics::counter!("oracle_query_profiles_total").increment(1);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::TaskContext;
    use datafusion::physical_expr::expressions::lit;
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion::physical_plan::filter::FilterExec;
    use datafusion::physical_plan::{ExecutionPlan, collect};

    use super::QueryProfile;
    use crate::profile::ProfileValue;

    /// A timed Oracle step and the executed root's operators both appear,
    /// keyed by operator and metric name.
    #[tokio::test]
    async fn profile_folds_oracle_steps_and_executed_operators() {
        let profile = QueryProfile::with_enabled(true);
        let step = profile.cut_read.timer();
        step.done();

        let empty = Arc::new(EmptyExec::new(Arc::new(Schema::new(vec![Field::new(
            "a",
            DataType::Int64,
            false,
        )]))));
        let root: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(lit(true), empty).expect("filter plan"));
        let batches = collect(Arc::clone(&root), Arc::new(TaskContext::default()))
            .await
            .expect("empty filter executes");
        assert!(batches.is_empty());

        profile.fold_root(root.as_ref());
        let events = profile.events();

        assert!(
            matches!(
                events.get("Oracle.cut_read"),
                Some(ProfileValue::Nanoseconds(_))
            ),
            "Oracle step missing: {events:?}"
        );
        assert!(
            matches!(
                events.get("FilterExec.elapsed_compute"),
                Some(ProfileValue::Nanoseconds(_))
            ),
            "operator compute time missing: {events:?}"
        );
        assert_eq!(
            events.get("FilterExec.output_rows"),
            Some(&ProfileValue::Count(0)),
            "operator row count missing: {events:?}"
        );
    }

    /// Recording `metrics::Recorder` used to prove enabled `QueryProfile`
    /// emission without mutating the process-global recorder.
    struct RecordingMetrics {
        /// Shared map accumulating increments by formatted metric key.
        counts: Arc<std::sync::Mutex<BTreeMap<String, u64>>>,
    }

    impl RecordingMetrics {
        /// Creates a fresh [`RecordingMetrics`] recorder and its shared counter map.
        fn new() -> (Self, Arc<std::sync::Mutex<BTreeMap<String, u64>>>) {
            let counts = Arc::new(std::sync::Mutex::new(BTreeMap::new()));
            (
                Self {
                    counts: Arc::clone(&counts),
                },
                counts,
            )
        }
    }

    /// Per-key counter handle backed by [`RecordingMetrics::counts`].
    struct RecordingCounter {
        /// Formatted metric name and sorted labels for this counter.
        key: String,
        /// Shared map updated on [`Self::increment`] and [`Self::absolute`].
        counts: Arc<std::sync::Mutex<BTreeMap<String, u64>>>,
    }

    impl metrics::CounterFn for RecordingCounter {
        /// Adds `value` to this counter's recorded total.
        ///
        /// # Panics
        ///
        /// Panics if the shared counts mutex is poisoned.
        fn increment(&self, value: u64) {
            let mut guard = self.counts.lock().expect("counts lock");
            *guard.entry(self.key.clone()).or_insert(0) += value;
        }

        /// Sets this counter's recorded value to `value`.
        ///
        /// # Panics
        ///
        /// Panics if the shared counts mutex is poisoned.
        fn absolute(&self, value: u64) {
            let mut guard = self.counts.lock().expect("counts lock");
            guard.insert(self.key.clone(), value);
        }
    }

    impl metrics::Recorder for RecordingMetrics {
        /// Ignores counter descriptions in this test recorder.
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        /// Ignores gauge descriptions in this test recorder.
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        /// Ignores histogram descriptions in this test recorder.
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        /// Registers a [`RecordingCounter`] writing into [`Self::counts`].
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let label = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect::<Vec<_>>()
                .join(",");
            let full = if label.is_empty() {
                key.name().to_owned()
            } else {
                format!("{}[{label}]", key.name())
            };
            metrics::Counter::from_arc(Arc::new(RecordingCounter {
                key: full,
                counts: Arc::clone(&self.counts),
            }))
        }
        /// Returns a noop gauge handle.
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        /// Returns a noop histogram handle.
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    /// Disabled profiling avoids per-query allocation, timing, and operator
    /// folding; an installed recorder allocates an enabled profile and emits it
    /// once only after its last descendant owner drops.
    ///
    /// # Panics
    ///
    /// Panics when disabled queries allocate distinct profiles or fold metrics,
    /// when an enabled profile emits before its last descendant drops, or when
    /// expected profile counters are missing after settlement.
    #[tokio::test]
    async fn s10_disabled_profile_avoids_allocation_and_enabled_emits_once_after_settlement() {
        // 1. Disabled path: no local/global metrics recorder and no DEBUG subscriber.
        let disabled_a =
            QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
        let disabled_b =
            QueryProfile::new_if_enabled().unwrap_or_else(QueryProfile::disabled_shared);
        assert!(!disabled_a.is_enabled());
        assert!(
            Arc::ptr_eq(&disabled_a, &disabled_b),
            "disabled queries must reuse the shared profile without per-query allocation"
        );
        let empty = Arc::new(EmptyExec::new(Arc::new(Schema::new(vec![Field::new(
            "a",
            DataType::Int64,
            false,
        )]))));
        let root: Arc<dyn ExecutionPlan> =
            Arc::new(FilterExec::try_new(lit(true), empty).expect("filter plan"));
        let batches = collect(Arc::clone(&root), Arc::new(TaskContext::default()))
            .await
            .expect("empty filter executes");
        assert!(batches.is_empty());

        disabled_a.cut_read.timer().done();
        disabled_a.fold_root(root.as_ref());
        assert_eq!(disabled_a.cut_read.value(), 0);
        assert!(
            disabled_a
                .operators
                .lock()
                .expect("operators lock")
                .is_empty(),
            "disabled profile must skip operator metric folding"
        );

        // 2. Enabled path: installed metrics recorder allocates a distinct
        //    profile and emits exactly once when the last descendant drops.
        let (recorder, counts) = RecordingMetrics::new();
        metrics::with_local_recorder(&recorder, || {
            let enabled = QueryProfile::new_if_enabled()
                .expect("installed metrics recorder must enable QueryProfile");
            assert!(enabled.is_enabled());
            assert!(!Arc::ptr_eq(&enabled, &disabled_a));

            enabled.cut_read.timer().done();
            let descendant = Arc::clone(&enabled);
            drop(enabled);
            assert_eq!(
                counts
                    .lock()
                    .expect("counts lock")
                    .get("oracle_query_profiles_total")
                    .copied()
                    .unwrap_or(0),
                0,
                "profile must not emit before descendants settle"
            );

            descendant.fold_root(root.as_ref());
            drop(descendant);
        });

        let emitted = counts.lock().expect("counts lock");
        assert_eq!(
            emitted.get("oracle_query_profiles_total").copied(),
            Some(1),
            "enabled profile must emit exactly once after last owner drops: {emitted:?}"
        );
        assert!(
            emitted.contains_key("oracle_query_profile_nanoseconds_total[event=Oracle.cut_read]"),
            "Oracle step metric missing from enabled emission: {emitted:?}"
        );
        assert!(
            emitted.contains_key("oracle_query_profile_count_total[event=FilterExec.output_rows]"),
            "folded operator metric missing from enabled emission: {emitted:?}"
        );
    }

    /// Synthetic REQ-011 work-diagnostic counter values attached to one
    /// [`SyntheticWorkPlan`] node.
    #[derive(Debug, Default, Clone, Copy)]
    struct SyntheticWorkCounts {
        /// `prepared_tiles_consumed` count.
        prepared_tiles: usize,
        /// `generic_decode_spans` count.
        generic_spans: usize,
        /// `code_domain_rows` count.
        code_domain_rows: usize,
        /// `deferred_materializations` count.
        deferred_materializations: usize,
        /// `full_string_fallback_rows` count.
        full_string_fallback_rows: usize,
        /// `fused_distinct_rider_rows` count.
        fused_distinct_rider_rows: usize,
        /// `two_pass_admitted_keys` count.
        two_pass_admitted_keys: usize,
        /// `two_pass_eliminated_rows` count.
        two_pass_eliminated_rows: usize,
        /// `two_pass_declined` count.
        two_pass_declined: usize,
        /// `topk_payload_rows_gathered` count.
        topk_payload_rows_gathered: usize,
        /// `unordered_limit_locked_groups` count.
        unordered_limit_locked_groups: usize,
    }

    /// Minimal `ExecutionPlan` emitting synthetic REQ-011 work-diagnostic
    /// counters and `output_rows` for unit testing [`QueryProfile::fold_root`]
    /// across multi-node trees.
    #[derive(Debug)]
    struct SyntheticWorkPlan {
        /// Plan schema (unused at runtime; this plan is never executed).
        schema: Arc<Schema>,
        /// Pre-computed plan properties.
        properties: Arc<datafusion::physical_plan::PlanProperties>,
        /// Metrics reported by [`ExecutionPlan::metrics`].
        metrics: datafusion::physical_plan::metrics::ExecutionPlanMetricsSet,
        /// Child plans folded recursively.
        children: Vec<Arc<dyn ExecutionPlan>>,
    }

    impl SyntheticWorkPlan {
        /// Builds a synthetic plan node with all 11 work-diagnostic counts
        /// and optional children.
        fn new(counts: SyntheticWorkCounts, children: Vec<Arc<dyn ExecutionPlan>>) -> Arc<Self> {
            use datafusion::physical_expr::EquivalenceProperties;
            use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
            use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
            use datafusion::physical_plan::{Partitioning, PlanProperties};

            let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
            let properties = Arc::new(PlanProperties::new(
                EquivalenceProperties::new(Arc::clone(&schema)),
                Partitioning::UnknownPartitioning(1),
                EmissionType::Final,
                Boundedness::Bounded,
            ));
            let metrics = ExecutionPlanMetricsSet::new();
            for (name, value) in [
                (super::PREPARED_TILES_CONSUMED_METRIC, counts.prepared_tiles),
                (super::GENERIC_DECODE_SPANS_METRIC, counts.generic_spans),
                (super::CODE_DOMAIN_ROWS_METRIC, counts.code_domain_rows),
                (
                    super::DEFERRED_MATERIALIZATIONS_METRIC,
                    counts.deferred_materializations,
                ),
                (
                    super::FULL_STRING_FALLBACK_ROWS_METRIC,
                    counts.full_string_fallback_rows,
                ),
                (
                    super::FUSED_DISTINCT_RIDER_ROWS_METRIC,
                    counts.fused_distinct_rider_rows,
                ),
                (
                    super::TWO_PASS_ADMITTED_KEYS_METRIC,
                    counts.two_pass_admitted_keys,
                ),
                (
                    super::TWO_PASS_ELIMINATED_ROWS_METRIC,
                    counts.two_pass_eliminated_rows,
                ),
                (super::TWO_PASS_DECLINED_METRIC, counts.two_pass_declined),
                (
                    super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
                    counts.topk_payload_rows_gathered,
                ),
                (
                    super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
                    counts.unordered_limit_locked_groups,
                ),
            ] {
                let counter = MetricBuilder::new(&metrics).counter(name, 0);
                counter.add(value);
            }
            let rows = MetricBuilder::new(&metrics).output_rows(0);
            rows.add(1);
            Arc::new(Self {
                schema,
                properties,
                metrics,
                children,
            })
        }

        /// Builds a synthetic plan node simulating a worker that executed with
        /// work-diagnostic capture disabled (baseline `output_rows` only, zero
        /// work-diagnostic counters).
        fn without_work_metrics(children: Vec<Arc<dyn ExecutionPlan>>) -> Arc<Self> {
            use datafusion::physical_expr::EquivalenceProperties;
            use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
            use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
            use datafusion::physical_plan::{Partitioning, PlanProperties};

            let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
            let properties = Arc::new(PlanProperties::new(
                EquivalenceProperties::new(Arc::clone(&schema)),
                Partitioning::UnknownPartitioning(1),
                EmissionType::Final,
                Boundedness::Bounded,
            ));
            let metrics = ExecutionPlanMetricsSet::new();
            let rows = MetricBuilder::new(&metrics).output_rows(0);
            rows.add(1);
            Arc::new(Self {
                schema,
                properties,
                metrics,
                children,
            })
        }

        /// Builds a two-partition synthetic plan node simulating a distributed
        /// stage where partition 0 executed with work-diagnostic capture
        /// enabled and partition 1 executed on a remote worker without capture.
        fn with_mixed_worker_partitions(captured_counts: SyntheticWorkCounts) -> Arc<Self> {
            use datafusion::physical_expr::EquivalenceProperties;
            use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
            use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
            use datafusion::physical_plan::{Partitioning, PlanProperties};

            let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
            let properties = Arc::new(PlanProperties::new(
                EquivalenceProperties::new(Arc::clone(&schema)),
                Partitioning::UnknownPartitioning(2),
                EmissionType::Final,
                Boundedness::Bounded,
            ));
            let metrics = ExecutionPlanMetricsSet::new();
            // Partition 0: capture enabled.
            MetricBuilder::new(&metrics)
                .counter(super::PREPARED_TILES_CONSUMED_METRIC, 0)
                .add(captured_counts.prepared_tiles);
            MetricBuilder::new(&metrics)
                .counter(super::GENERIC_DECODE_SPANS_METRIC, 0)
                .add(captured_counts.generic_spans);
            MetricBuilder::new(&metrics).output_rows(0).add(10);
            // Partition 1: capture disabled (baseline metrics only).
            MetricBuilder::new(&metrics).output_rows(1).add(10);
            Arc::new(Self {
                schema,
                properties,
                metrics,
                children: Vec::new(),
            })
        }
    }

    impl datafusion::physical_plan::DisplayAs for SyntheticWorkPlan {
        fn fmt_as(
            &self,
            _t: datafusion::physical_plan::DisplayFormatType,
            f: &mut std::fmt::Formatter<'_>,
        ) -> std::fmt::Result {
            f.write_str("SyntheticWorkPlan")
        }
    }

    impl ExecutionPlan for SyntheticWorkPlan {
        fn name(&self) -> &'static str {
            "SyntheticWorkPlan"
        }

        fn properties(&self) -> &Arc<datafusion::physical_plan::PlanProperties> {
            &self.properties
        }

        fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
            self.children.iter().collect()
        }

        fn with_new_children(
            self: Arc<Self>,
            children: Vec<Arc<dyn ExecutionPlan>>,
        ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
            Ok(Arc::new(Self {
                schema: Arc::clone(&self.schema),
                properties: Arc::clone(&self.properties),
                metrics: self.metrics.clone(),
                children,
            }))
        }

        fn apply_expressions(
            &self,
            _f: &mut dyn FnMut(
                &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
            ) -> datafusion::error::Result<
                datafusion::common::tree_node::TreeNodeRecursion,
            >,
        ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion> {
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        }

        fn execute(
            &self,
            _partition: usize,
            _context: Arc<TaskContext>,
        ) -> datafusion::error::Result<datafusion::physical_plan::SendableRecordBatchStream>
        {
            Err(datafusion::error::DataFusionError::NotImplemented(
                "SyntheticWorkPlan is a metrics-only test fixture".to_owned(),
            ))
        }

        fn metrics(&self) -> Option<datafusion::physical_plan::metrics::MetricsSet> {
            Some(self.metrics.clone_inner())
        }
    }

    /// Installing an ordinary `metrics` recorder without
    /// `WYRD_ORACLE_WORK_DIAGNOSTICS=1` allocates no work-diagnostic state and
    /// suppresses all 11 REQ-011 work-diagnostic counters while still emitting
    /// normal `QueryProfile` metrics.
    ///
    /// # Panics
    ///
    /// Panics if work-diagnostic state is allocated or any work-diagnostic
    /// counter is emitted when work diagnostics are disabled.
    #[test]
    fn ordinary_metrics_recorder_does_not_enable_work_diagnostics() {
        let _off_guard = super::lock_work_diagnostics_off_for_test();
        assert!(
            !super::work_diagnostics_enabled(),
            "unit test expects WYRD_ORACLE_WORK_DIAGNOSTICS != 1"
        );
        let plan = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 3,
                generic_spans: 2,
                code_domain_rows: 11,
                deferred_materializations: 4,
                full_string_fallback_rows: 5,
                fused_distinct_rider_rows: 6,
                two_pass_admitted_keys: 7,
                two_pass_eliminated_rows: 8,
                two_pass_declined: 1,
                topk_payload_rows_gathered: 9,
                unordered_limit_locked_groups: 10,
            },
            Vec::new(),
        );
        let (recorder, counts) = RecordingMetrics::new();
        metrics::with_local_recorder(&recorder, || {
            let profile = QueryProfile::new_if_enabled()
                .expect("ordinary metrics recorder enables QueryProfile");
            assert!(
                profile.work_diagnostics.is_none(),
                "ordinary metrics recorder must not allocate WorkDiagnostics"
            );
            profile.fold_root(plan.as_ref());
            drop(profile);
        });

        let emitted = counts.lock().expect("counts lock");
        assert_eq!(emitted.get("oracle_query_profiles_total").copied(), Some(1));
        assert_eq!(
            emitted
                .get("oracle_query_profile_count_total[event=SyntheticWorkPlan.output_rows]")
                .copied(),
            Some(1),
            "ordinary operator metrics must still emit: {emitted:?}"
        );
        let all_work_metrics = [
            super::PREPARED_TILES_CONSUMED_METRIC,
            super::GENERIC_DECODE_SPANS_METRIC,
            super::CODE_DOMAIN_ROWS_METRIC,
            super::DEFERRED_MATERIALIZATIONS_METRIC,
            super::FULL_STRING_FALLBACK_ROWS_METRIC,
            super::FUSED_DISTINCT_RIDER_ROWS_METRIC,
            super::TWO_PASS_ADMITTED_KEYS_METRIC,
            super::TWO_PASS_ELIMINATED_ROWS_METRIC,
            super::TWO_PASS_DECLINED_METRIC,
            super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
            super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
        ];
        assert!(
            !emitted
                .keys()
                .any(|k| all_work_metrics.iter().any(|metric| k.contains(metric))),
            "work-diagnostic counters must not emit without explicit opt-in: {emitted:?}"
        );
    }

    /// Enabled work diagnostics fold all 11 REQ-011 counters across a
    /// multi-node tree once without double-counting, emit them as profile
    /// counters, and record them on the active leader span.
    ///
    /// # Panics
    ///
    /// Panics if folded totals or emitted counters disagree with the plan tree.
    #[test]
    fn enabled_work_diagnostics_folds_tree_once_and_emits_counts() {
        let leaf_a: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 2,
                generic_spans: 0,
                code_domain_rows: 100,
                deferred_materializations: 3,
                full_string_fallback_rows: 4,
                fused_distinct_rider_rows: 12,
                two_pass_admitted_keys: 5,
                two_pass_eliminated_rows: 40,
                two_pass_declined: 0,
                topk_payload_rows_gathered: 2,
                unordered_limit_locked_groups: 6,
            },
            Vec::new(),
        );
        let leaf_b: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 5,
                generic_spans: 1,
                code_domain_rows: 250,
                deferred_materializations: 7,
                full_string_fallback_rows: 2,
                fused_distinct_rider_rows: 18,
                two_pass_admitted_keys: 9,
                two_pass_eliminated_rows: 60,
                two_pass_declined: 1,
                topk_payload_rows_gathered: 3,
                unordered_limit_locked_groups: 4,
            },
            Vec::new(),
        );
        let root = SyntheticWorkPlan::new(SyntheticWorkCounts::default(), vec![leaf_a, leaf_b]);

        let (recorder, counts) = RecordingMetrics::new();
        metrics::with_local_recorder(&recorder, || {
            let span = tracing::info_span!(
                "bifrost.oracle.stream",
                prepared_tiles_consumed = tracing::field::Empty,
                generic_decode_spans = tracing::field::Empty,
                code_domain_rows = tracing::field::Empty,
                deferred_materializations = tracing::field::Empty,
                full_string_fallback_rows = tracing::field::Empty,
                fused_distinct_rider_rows = tracing::field::Empty,
                two_pass_admitted_keys = tracing::field::Empty,
                two_pass_eliminated_rows = tracing::field::Empty,
                two_pass_declined = tracing::field::Empty,
                topk_payload_rows_gathered = tracing::field::Empty,
                unordered_limit_locked_groups = tracing::field::Empty,
            );
            let _entered = span.enter();
            let profile = QueryProfile::with_options(true, true);
            profile.fold_root(root.as_ref());
            let diag = profile
                .work_diagnostics
                .as_deref()
                .expect("work diagnostics allocated when enabled");
            assert_eq!(diag.prepared_tiles(), 7);
            assert_eq!(diag.generic_spans(), 1);
            assert_eq!(diag.code_domain_rows(), 350);
            assert_eq!(diag.deferred_materializations(), 10);
            assert_eq!(diag.full_string_fallback_rows(), 6);
            assert_eq!(diag.fused_distinct_rider_rows(), 30);
            assert_eq!(diag.two_pass_admitted_keys(), 14);
            assert_eq!(diag.two_pass_eliminated_rows(), 100);
            assert_eq!(diag.two_pass_declined(), 1);
            assert_eq!(diag.topk_payload_rows_gathered(), 5);
            assert_eq!(diag.unordered_limit_locked_groups(), 10);
            drop(profile);
        });

        let emitted = counts.lock().expect("counts lock");
        assert_eq!(emitted.get("oracle_query_profiles_total").copied(), Some(1));
        for (metric, expected) in [
            (super::PREPARED_TILES_CONSUMED_METRIC, 7),
            (super::GENERIC_DECODE_SPANS_METRIC, 1),
            (super::CODE_DOMAIN_ROWS_METRIC, 350),
            (super::DEFERRED_MATERIALIZATIONS_METRIC, 10),
            (super::FULL_STRING_FALLBACK_ROWS_METRIC, 6),
            (super::FUSED_DISTINCT_RIDER_ROWS_METRIC, 30),
            (super::TWO_PASS_ADMITTED_KEYS_METRIC, 14),
            (super::TWO_PASS_ELIMINATED_ROWS_METRIC, 100),
            (super::TWO_PASS_DECLINED_METRIC, 1),
            (super::TOPK_PAYLOAD_ROWS_GATHERED_METRIC, 5),
            (super::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, 10),
        ] {
            let key = format!("oracle_query_profile_count_total[event=SyntheticWorkPlan.{metric}]");
            assert_eq!(
                emitted.get(&key).copied(),
                Some(expected),
                "{metric} must be summed across children once: {emitted:?}"
            );
        }
    }

    /// Captured `INFO "Oracle query work diagnostics"` event fields emitted by
    /// [`QueryProfile::drop`].
    #[derive(Debug, Default, Clone)]
    struct CapturedWorkEvent {
        /// Event target (`vala_bifrost_redux::oracle::profile`).
        target: String,
        /// Event message (`Oracle query work diagnostics`).
        message: String,
        /// Captured string fields (`trace_id`, `evidence_status`).
        strings: BTreeMap<String, String>,
        /// Captured `u64` work counter fields.
        counts: BTreeMap<String, u64>,
    }

    /// Field visitor collecting string and `u64` fields from one tracing event.
    struct WorkEventVisitor<'a> {
        /// Destination record being populated.
        event: &'a mut CapturedWorkEvent,
    }

    impl tracing::field::Visit for WorkEventVisitor<'_> {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            self.event.counts.insert(field.name().to_owned(), value);
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.event.message = value.to_owned();
            } else {
                self.event
                    .strings
                    .insert(field.name().to_owned(), value.to_owned());
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let formatted = format!("{value:?}");
            let trimmed = formatted.trim_matches('"').to_owned();
            if field.name() == "message" {
                self.event.message = trimmed;
            } else {
                self.event.strings.insert(field.name().to_owned(), trimmed);
            }
        }
    }

    /// Minimal thread-local [`tracing::Subscriber`] capturing `INFO` work
    /// diagnostic events emitted by [`QueryProfile::drop`] without modifying
    /// global subscriber state.
    struct WorkEventCaptureSubscriber {
        /// Captured events in emission order.
        events: Arc<std::sync::Mutex<Vec<CapturedWorkEvent>>>,
        /// Monotonic span ID generator.
        next_id: std::sync::atomic::AtomicU64,
    }

    impl WorkEventCaptureSubscriber {
        /// Creates a new capture subscriber and returns its shared event log.
        fn new() -> (Self, Arc<std::sync::Mutex<Vec<CapturedWorkEvent>>>) {
            let events = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    events: Arc::clone(&events),
                    next_id: std::sync::atomic::AtomicU64::new(1),
                },
                events,
            )
        }
    }

    impl tracing::Subscriber for WorkEventCaptureSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::INFO
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::span::Id::from_u64(id)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut captured = CapturedWorkEvent {
                target: event.metadata().target().to_owned(),
                ..CapturedWorkEvent::default()
            };
            let mut visitor = WorkEventVisitor {
                event: &mut captured,
            };
            event.record(&mut visitor);
            if captured.target == "vala_bifrost_redux::oracle::profile"
                && captured.message == "Oracle query work diagnostics"
            {
                self.events.lock().expect("events lock").push(captured);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// When a remote worker lacks work-diagnostic capture (either as a missing
    /// child stage or as an uncaptured partition on a distributed stage),
    /// [`QueryProfile`] emits `evidence_status = "partial"` instead of
    /// `"complete"`. When no worker reports work counters or no root was
    /// folded, [`QueryProfile`] emits `evidence_status = "unavailable"` without
    /// zero-initialized numeric totals.
    ///
    /// # Panics
    ///
    /// Panics if `evidence_status` is misclassified as `"complete"` or if
    /// unavailable emissions include zero-initialized counter fields.
    #[test]
    fn work_diagnostics_emits_partial_and_unavailable_when_remote_workers_lack_capture() {
        let (subscriber, captured) = WorkEventCaptureSubscriber::new();
        tracing::subscriber::with_default(subscriber, || {
            // 1. Partial across child stages: worker A captured, worker B lacked capture.
            let captured_stage: Arc<dyn ExecutionPlan> = SyntheticWorkPlan::new(
                SyntheticWorkCounts {
                    prepared_tiles: 4,
                    generic_spans: 1,
                    ..SyntheticWorkCounts::default()
                },
                Vec::new(),
            );
            let uncaptured_stage: Arc<dyn ExecutionPlan> =
                SyntheticWorkPlan::without_work_metrics(Vec::new());
            let partial_root = SyntheticWorkPlan::new(
                SyntheticWorkCounts::default(),
                vec![captured_stage, uncaptured_stage],
            );
            let mut partial_profile = QueryProfile::with_options(true, true);
            partial_profile
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics allocated")
                .trace_id = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned());
            partial_profile.fold_root(partial_root.as_ref());
            assert_eq!(
                partial_profile
                    .work_diagnostics
                    .as_deref()
                    .expect("work diagnostics")
                    .evidence_status(),
                super::WorkEvidenceStatus::Partial
            );
            drop(partial_profile);

            // 2. Partial across partitions within one distributed operator:
            //    partition 0 captured, partition 1 lacked capture.
            let mixed_partition_root =
                SyntheticWorkPlan::with_mixed_worker_partitions(SyntheticWorkCounts {
                    prepared_tiles: 3,
                    generic_spans: 0,
                    ..SyntheticWorkCounts::default()
                });
            let mut mixed_profile = QueryProfile::with_options(true, true);
            mixed_profile
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics allocated")
                .trace_id = Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned());
            mixed_profile.fold_root(mixed_partition_root.as_ref());
            assert_eq!(
                mixed_profile
                    .work_diagnostics
                    .as_deref()
                    .expect("work diagnostics")
                    .evidence_status(),
                super::WorkEvidenceStatus::Partial
            );
            drop(mixed_profile);

            // 3. Unavailable: no worker had capture enabled.
            let no_capture_root = SyntheticWorkPlan::without_work_metrics(Vec::new());
            let mut unavailable_profile = QueryProfile::with_options(true, true);
            unavailable_profile
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics allocated")
                .trace_id = Some("cccccccccccccccccccccccccccccccc".to_owned());
            unavailable_profile.fold_root(no_capture_root.as_ref());
            assert_eq!(
                unavailable_profile
                    .work_diagnostics
                    .as_deref()
                    .expect("work diagnostics")
                    .evidence_status(),
                super::WorkEvidenceStatus::Unavailable
            );
            drop(unavailable_profile);

            // 4. Unavailable: profile dropped without folding any executed root.
            let mut unfolded_profile = QueryProfile::with_options(true, true);
            unfolded_profile
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics allocated")
                .trace_id = Some("dddddddddddddddddddddddddddddddd".to_owned());
            drop(unfolded_profile);
        });

        let events = captured.lock().expect("events lock");
        assert_eq!(
            events.len(),
            4,
            "expected 4 work-diagnostic events: {events:?}"
        );

        assert_eq!(
            events[0].strings.get("trace_id").map(String::as_str),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(
            events[0].strings.get("evidence_status").map(String::as_str),
            Some("partial")
        );
        assert_eq!(
            events[0].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(&4)
        );
        assert_eq!(
            events[0].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
            Some(&1)
        );

        assert_eq!(
            events[1].strings.get("trace_id").map(String::as_str),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(
            events[1].strings.get("evidence_status").map(String::as_str),
            Some("partial")
        );
        assert_eq!(
            events[1].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(&3)
        );
        assert_eq!(
            events[1].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
            Some(&0)
        );

        for (idx, expected_trace) in [
            (2, "cccccccccccccccccccccccccccccccc"),
            (3, "dddddddddddddddddddddddddddddddd"),
        ] {
            assert_eq!(
                events[idx].strings.get("trace_id").map(String::as_str),
                Some(expected_trace)
            );
            assert_eq!(
                events[idx]
                    .strings
                    .get("evidence_status")
                    .map(String::as_str),
                Some("unavailable")
            );
            assert!(
                events[idx].counts.is_empty(),
                "unavailable work-diagnostic emission must omit zero-initialized counters: {:?}",
                events[idx]
            );
        }
    }

    /// Two traced [`QueryProfile`] instances with distinct `trace_id`s and
    /// distinct known work counts settled in reversed order emit distinct
    /// `INFO "Oracle query work diagnostics"` events carrying exact
    /// `trace_id`, `evidence_status = "complete"`, and per-execution totals.
    ///
    /// # Panics
    ///
    /// Panics if either emission loses its `trace_id`, misattributes work
    /// counts, or omits `evidence_status = "complete"`.
    #[test]
    fn work_diagnostics_emits_distinct_trace_ids_out_of_order_on_drop() {
        let (subscriber, captured) = WorkEventCaptureSubscriber::new();
        tracing::subscriber::with_default(subscriber, || {
            let plan_run_0 = SyntheticWorkPlan::new(
                SyntheticWorkCounts {
                    prepared_tiles: 2,
                    generic_spans: 1,
                    code_domain_rows: 110,
                    ..SyntheticWorkCounts::default()
                },
                Vec::new(),
            );
            let plan_run_1 = SyntheticWorkPlan::new(
                SyntheticWorkCounts {
                    prepared_tiles: 7,
                    generic_spans: 0,
                    code_domain_rows: 420,
                    ..SyntheticWorkCounts::default()
                },
                Vec::new(),
            );

            let mut profile_0 = QueryProfile::with_options(true, true);
            profile_0
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics")
                .trace_id = Some("00000000000000000000000000000001".to_owned());
            profile_0.fold_root(plan_run_0.as_ref());

            let mut profile_1 = QueryProfile::with_options(true, true);
            profile_1
                .work_diagnostics
                .as_deref_mut()
                .expect("work diagnostics")
                .trace_id = Some("00000000000000000000000000000002".to_owned());
            profile_1.fold_root(plan_run_1.as_ref());

            // Settle in REVERSED order: run 1 settles before run 0.
            drop(profile_1);
            drop(profile_0);
        });

        let events = captured.lock().expect("events lock");
        assert_eq!(events.len(), 2, "expected 2 settled events: {events:?}");

        // First emitted event is run 1.
        assert_eq!(
            events[0].strings.get("trace_id").map(String::as_str),
            Some("00000000000000000000000000000002")
        );
        assert_eq!(
            events[0].strings.get("evidence_status").map(String::as_str),
            Some("complete")
        );
        assert_eq!(
            events[0].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(&7)
        );
        assert_eq!(
            events[0].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
            Some(&0)
        );
        assert_eq!(
            events[0].counts.get(super::CODE_DOMAIN_ROWS_METRIC),
            Some(&420)
        );

        // Second emitted event is run 0.
        assert_eq!(
            events[1].strings.get("trace_id").map(String::as_str),
            Some("00000000000000000000000000000001")
        );
        assert_eq!(
            events[1].strings.get("evidence_status").map(String::as_str),
            Some("complete")
        );
        assert_eq!(
            events[1].counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
            Some(&2)
        );
        assert_eq!(
            events[1].counts.get(super::GENERIC_DECODE_SPANS_METRIC),
            Some(&1)
        );
        assert_eq!(
            events[1].counts.get(super::CODE_DOMAIN_ROWS_METRIC),
            Some(&110)
        );
    }

    /// Disabled [`QueryProfile`] ignores all substrate counter and per-stage
    /// nanosecond recording calls, leaving [`QueryProfile::substrate_snapshot`]
    /// at all zeros.
    #[test]
    fn disabled_profile_ignores_substrate_and_stage_recordings() {
        let profile = QueryProfile::with_enabled(false);
        profile.record_scan_built(3);
        profile.record_file_opened(5);
        profile.record_segments_scanned(11);
        profile.record_bytes_read(4096);
        profile.record_hashes_computed(128);
        profile.record_dict_slice_materialized(7);
        profile.record_stage_ns(super::SubstrateStage::ScanSchedule, 100);
        profile.record_stage_ns(super::SubstrateStage::Decode, 200);
        profile.record_stage_ns(super::SubstrateStage::Ingest, 300);
        profile.record_stage_ns(super::SubstrateStage::Merge, 400);

        assert_eq!(
            profile.substrate_snapshot(),
            super::SubstrateDiagnosticsSnapshot::default(),
            "disabled profile must remain zeroed after all substrate recordings"
        );
    }

    /// Enabled [`QueryProfile`] accumulates direct substrate/stage recordings
    /// and folded operator metrics without double-counting, emits them in
    /// `ProfileFamily::ORACLE_QUERY` (`events()` and `DEBUG`-off counters),
    /// and includes them in `INFO "Oracle query work diagnostics"` records.
    ///
    /// # Panics
    ///
    /// Panics if any substrate counter or stage nanosecond total is missing or
    /// double-counted across snapshot, profile events, metrics, or work logs.
    #[test]
    fn enabled_profile_records_folds_and_emits_substrate_and_stage_metrics() {
        use datafusion::physical_plan::metrics::MetricBuilder;

        let plan = SyntheticWorkPlan::new(
            SyntheticWorkCounts {
                prepared_tiles: 4,
                generic_spans: 1,
                ..SyntheticWorkCounts::default()
            },
            Vec::new(),
        );
        MetricBuilder::new(&plan.metrics)
            .counter(super::SCANS_BUILT_METRIC, 0)
            .add(2);
        MetricBuilder::new(&plan.metrics)
            .counter(super::BYTES_READ_METRIC, 0)
            .add(1024);
        MetricBuilder::new(&plan.metrics)
            .subset_time(super::DECODE_NS_METRIC, 0)
            .add_duration(std::time::Duration::from_nanos(250));

        let (recorder, counts) = RecordingMetrics::new();
        let (subscriber, captured) = WorkEventCaptureSubscriber::new();
        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let mut profile = QueryProfile::with_options(true, true);
                profile
                    .work_diagnostics
                    .as_deref_mut()
                    .expect("work diagnostics")
                    .trace_id = Some("1234567890abcdef1234567890abcdef".to_owned());

                profile.record_scan_built(1);
                profile.record_file_opened(4);
                profile.record_segments_scanned(16);
                profile.record_bytes_read(2048);
                profile.record_hashes_computed(512);
                profile.record_dict_slice_materialized(9);
                profile.record_stage_ns(super::SubstrateStage::ScanSchedule, 100);
                profile.record_stage_ns(super::SubstrateStage::Decode, 750);
                profile.record_stage_ns(super::SubstrateStage::Ingest, 300);
                profile.record_stage_ns(super::SubstrateStage::Merge, 400);

                profile.fold_root(plan.as_ref());

                let snap = profile.substrate_snapshot();
                assert_eq!(
                    snap,
                    super::SubstrateDiagnosticsSnapshot {
                        scans_built: 3,
                        files_opened: 4,
                        segments_scanned: 16,
                        bytes_read: 3072,
                        hashes_computed: 512,
                        dict_slices_materialized: 9,
                        scan_schedule_ns: 100,
                        decode_ns: 1000,
                        ingest_ns: 300,
                        merge_ns: 400,
                    }
                );

                let events = profile.events();
                assert_eq!(
                    events.get("Oracle.scans_built"),
                    Some(&ProfileValue::Count(3))
                );
                assert_eq!(
                    events.get("Oracle.files_opened"),
                    Some(&ProfileValue::Count(4))
                );
                assert_eq!(
                    events.get("Oracle.segments_scanned"),
                    Some(&ProfileValue::Count(16))
                );
                assert_eq!(
                    events.get("Oracle.bytes_read"),
                    Some(&ProfileValue::Count(3072))
                );
                assert_eq!(
                    events.get("Oracle.hashes_computed"),
                    Some(&ProfileValue::Count(512))
                );
                assert_eq!(
                    events.get("Oracle.dict_slices_materialized"),
                    Some(&ProfileValue::Count(9))
                );
                assert_eq!(
                    events.get("Oracle.scan_schedule_ns"),
                    Some(&ProfileValue::Nanoseconds(100))
                );
                assert_eq!(
                    events.get("Oracle.decode_ns"),
                    Some(&ProfileValue::Nanoseconds(1000))
                );
                assert_eq!(
                    events.get("Oracle.ingest_ns"),
                    Some(&ProfileValue::Nanoseconds(300))
                );
                assert_eq!(
                    events.get("Oracle.merge_ns"),
                    Some(&ProfileValue::Nanoseconds(400))
                );
                assert!(
                    !events.contains_key("SyntheticWorkPlan.scans_built"),
                    "substrate metrics must be folded under Oracle.* without duplicate operator keys: {events:?}"
                );
                assert!(
                    !events.contains_key("SyntheticWorkPlan.decode_ns"),
                    "stage metrics must be folded under Oracle.* without duplicate operator keys: {events:?}"
                );

                drop(profile);
            });
        });

        let emitted = counts.lock().expect("counts lock");
        for (metric, expected) in [
            ("Oracle.scans_built", 3),
            ("Oracle.files_opened", 4),
            ("Oracle.segments_scanned", 16),
            ("Oracle.bytes_read", 3072),
            ("Oracle.hashes_computed", 512),
            ("Oracle.dict_slices_materialized", 9),
        ] {
            let key = format!("oracle_query_profile_count_total[event={metric}]");
            assert_eq!(
                emitted.get(&key).copied(),
                Some(expected),
                "missing or wrong emitted substrate counter {key}: {emitted:?}"
            );
        }
        for (metric, expected) in [
            ("Oracle.scan_schedule_ns", 100),
            ("Oracle.decode_ns", 1000),
            ("Oracle.ingest_ns", 300),
            ("Oracle.merge_ns", 400),
        ] {
            let key = format!("oracle_query_profile_nanoseconds_total[event={metric}]");
            assert_eq!(
                emitted.get(&key).copied(),
                Some(expected),
                "missing or wrong emitted stage timing {key}: {emitted:?}"
            );
        }

        let work_events = captured.lock().expect("events lock");
        assert_eq!(work_events.len(), 1);
        let ev = &work_events[0];
        assert_eq!(
            ev.strings.get("evidence_status").map(String::as_str),
            Some("complete")
        );
        assert_eq!(ev.counts.get(super::SCANS_BUILT_METRIC), Some(&3));
        assert_eq!(ev.counts.get(super::FILES_OPENED_METRIC), Some(&4));
        assert_eq!(ev.counts.get(super::SEGMENTS_SCANNED_METRIC), Some(&16));
        assert_eq!(ev.counts.get(super::BYTES_READ_METRIC), Some(&3072));
        assert_eq!(ev.counts.get(super::HASHES_COMPUTED_METRIC), Some(&512));
        assert_eq!(
            ev.counts.get(super::DICT_SLICES_MATERIALIZED_METRIC),
            Some(&9)
        );
        assert_eq!(ev.counts.get(super::SCAN_SCHEDULE_NS_METRIC), Some(&100));
        assert_eq!(ev.counts.get(super::DECODE_NS_METRIC), Some(&1000));
        assert_eq!(ev.counts.get(super::INGEST_NS_METRIC), Some(&300));
        assert_eq!(ev.counts.get(super::MERGE_NS_METRIC), Some(&400));
        assert!(
            ev.counts
                .get(super::CURRENT_RSS_BYTES_METRIC)
                .is_some_and(|&v| v > 0),
            "work diagnostics must emit positive current_rss_bytes: {:?}",
            ev.counts
        );
        assert!(
            ev.counts
                .get(super::PEAK_RSS_BYTES_METRIC)
                .is_some_and(|&v| v >= ev.counts[super::CURRENT_RSS_BYTES_METRIC]),
            "work diagnostics must emit peak_rss_bytes >= current_rss_bytes: {:?}",
            ev.counts
        );
    }

    /// Verifies that 129 rapid sequential and concurrent settled
    /// [`QueryProfile`] records (43 queries x 3 repetitions, including
    /// out-of-order settlement and uppercase/whitespace trace IDs) all emit
    /// exact normalized `trace_id`s with zero dropped or unmatched records and
    /// monotonic portable `current_rss_bytes`/`peak_rss_bytes`.
    ///
    /// # Panics
    ///
    /// Panics if any settled profile is dropped, emits a wrong or unnormalized
    /// `trace_id`, mismatches its per-query counters, or reports invalid RSS
    /// metrics.
    #[test]
    fn work_diagnostics_matches_all_settled_query_records() {
        use std::collections::HashMap;

        let (subscriber, captured) = WorkEventCaptureSubscriber::new();

        let total_records: usize = 43 * 3;
        let expected_traces: Vec<(String, u64)> = (0..total_records)
            .map(|idx| {
                let canonical = format!("{:032x}", idx + 1);
                (canonical, (idx as u64) + 1)
            })
            .collect();

        let dispatch = tracing::Dispatch::new(subscriber);
        tracing::dispatcher::with_default(&dispatch, || {
            // Sequential wave (first 60 records) with mixed casing/whitespace.
            for (idx, (canonical, tiles)) in expected_traces.iter().take(60).enumerate() {
                let raw_trace = if idx % 3 == 0 {
                    format!("  {}  ", canonical.to_ascii_uppercase())
                } else {
                    canonical.clone()
                };
                let profile = QueryProfile::with_options_and_trace(true, true, Some(&raw_trace));
                let plan = SyntheticWorkPlan::new(
                    SyntheticWorkCounts {
                        prepared_tiles: usize::try_from(*tiles).unwrap_or(usize::MAX),
                        ..SyntheticWorkCounts::default()
                    },
                    Vec::new(),
                );
                profile.record_scan_built(1);
                profile.fold_root(plan.as_ref());
                drop(profile);
            }

            // Concurrent out-of-order wave (remaining 69 records) across 4 threads.
            let remaining = &expected_traces[60..];
            std::thread::scope(|scope| {
                for chunk in remaining.chunks(18) {
                    let dispatch = dispatch.clone();
                    scope.spawn(move || {
                        tracing::dispatcher::with_default(&dispatch, || {
                            let mut held = Vec::with_capacity(chunk.len());
                            for (canonical, tiles) in chunk {
                                let profile = QueryProfile::with_options_and_trace(
                                    true,
                                    true,
                                    Some(canonical),
                                );
                                let plan = SyntheticWorkPlan::new(
                                    SyntheticWorkCounts {
                                        prepared_tiles: usize::try_from(*tiles)
                                            .unwrap_or(usize::MAX),
                                        ..SyntheticWorkCounts::default()
                                    },
                                    Vec::new(),
                                );
                                profile.record_scan_built(1);
                                profile.fold_root(plan.as_ref());
                                held.push(profile);
                            }
                            // Drop in reverse order to simulate out-of-order async settlement.
                            while let Some(profile) = held.pop() {
                                drop(profile);
                            }
                        });
                    });
                }
            });
        });

        let events = captured.lock().expect("events lock");
        assert_eq!(
            events.len(),
            total_records,
            "every settled QueryProfile must emit exactly one diagnostic record"
        );

        let mut observed_by_trace: HashMap<String, &CapturedWorkEvent> =
            HashMap::with_capacity(events.len());
        for ev in events.iter() {
            let trace_id = ev
                .strings
                .get("trace_id")
                .expect("trace_id field present")
                .clone();
            assert!(
                observed_by_trace.insert(trace_id.clone(), ev).is_none(),
                "duplicate settled record for trace_id {trace_id}"
            );
            let current_rss = ev
                .counts
                .get(super::CURRENT_RSS_BYTES_METRIC)
                .copied()
                .expect("current_rss_bytes present");
            let peak_rss = ev
                .counts
                .get(super::PEAK_RSS_BYTES_METRIC)
                .copied()
                .expect("peak_rss_bytes present");
            assert!(current_rss > 0, "current_rss_bytes must be positive");
            assert!(
                peak_rss >= current_rss,
                "peak_rss_bytes ({peak_rss}) must be >= current_rss_bytes ({current_rss})"
            );
        }

        let mut unmatched = 0_usize;
        for (canonical, expected_tiles) in &expected_traces {
            let Some(ev) = observed_by_trace.remove(canonical) else {
                panic!("missing settled QueryProfile record for trace_id {canonical}");
            };
            assert_eq!(
                ev.strings.get("evidence_status").map(String::as_str),
                Some("complete")
            );
            assert_eq!(
                ev.counts.get(super::PREPARED_TILES_CONSUMED_METRIC),
                Some(expected_tiles)
            );
            assert_eq!(ev.counts.get(super::SCANS_BUILT_METRIC), Some(&1));
        }
        unmatched += observed_by_trace.len();
        assert_eq!(unmatched, 0, "expected 0 unmatched settled profile records");
    }
}
