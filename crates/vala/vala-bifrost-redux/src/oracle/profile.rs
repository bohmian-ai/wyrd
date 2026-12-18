//! Per-query execution profile: the Oracle's analog of `ClickHouse`
//! `ProfileEvents`.
//!
//! One [`QueryProfile`] follows one SQL attempt from its catalog pin to its
//! stream's terminal. The Oracle's own steps are timed into zero-allocation
//! inline atomic accumulators, and the executed physical root's operator
//! metrics are folded in once the query's admission guard releases that root
//! (see [`QueryProfile::fold_root`]). The profile is emitted exactly once as
//! [`ProfileFamily::ORACLE_QUERY`]: when the query stream settles it (see
//! [`QueryProfile::settle`]), or on its last drop if it was never settled.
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

/// Profiles the query stream explicitly finalized with
/// [`QueryProfile::settle`], process-wide; emitted profiles minus these were
/// emitted by the `Drop` fallback.
static FINALIZED_PROFILES: AtomicU64 = AtomicU64::new(0);

/// Profile records emitted, by settlement or the `Drop` fallback,
/// process-wide; never more than one per profile.
static EMITTED_PROFILES: AtomicU64 = AtomicU64::new(0);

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

/// Accumulated time and counts for one query, emitted once at settlement.
///
/// Shared by the attempt's planned cut and its returned stream. The stream
/// settles it once, only after every descendant of the query has settled, so
/// the emitted profile includes every operator's final metrics; a profile
/// dropped unsettled emits on its last drop instead.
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
    /// Set by the first emission, so [`Self::settle`] and the `Drop`
    /// fallback emit this profile at most once between them.
    emitted: std::sync::atomic::AtomicBool,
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
            emitted: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Reports whether this profile has been emitted, for tests that hold
    /// a lingering owner across settlement.
    #[cfg(test)]
    pub(crate) fn is_emitted(&self) -> bool {
        self.emitted.load(Ordering::Acquire)
    }

    /// Creates a profile with explicit `enabled` and `work_diag` states,
    /// allocating [`WorkDiagnostics`] only when both are `true`.
    #[cfg(test)]
    pub(crate) fn with_options(enabled: bool, work_diag: bool) -> Self {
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
            self.fold_substrate_metrics(&metrics);
            if let Some(diag) = work_diagnostics {
                Self::fold_work_diagnostics(plan.name(), &metrics, diag);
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

    /// Folds substrate counters and per-stage nanosecond timings from one
    /// operator's [`datafusion::physical_plan::metrics::MetricsSet`] into this
    /// profile's inline atomic accumulators.
    fn fold_substrate_metrics(&self, metrics: &datafusion::physical_plan::metrics::MetricsSet) {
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
                        DECODE_NS_METRIC => self.record_stage_ns(SubstrateStage::Decode, amount),
                        INGEST_NS_METRIC => self.record_stage_ns(SubstrateStage::Ingest, amount),
                        MERGE_NS_METRIC => self.record_stage_ns(SubstrateStage::Merge, amount),
                        _ => {}
                    }
                }
                MetricValue::Time { name, time } => {
                    let amount = u64::try_from(time.value()).unwrap_or(u64::MAX);
                    match name.as_ref() {
                        SCAN_SCHEDULE_NS_METRIC => {
                            self.record_stage_ns(SubstrateStage::ScanSchedule, amount);
                        }
                        DECODE_NS_METRIC => self.record_stage_ns(SubstrateStage::Decode, amount),
                        INGEST_NS_METRIC => self.record_stage_ns(SubstrateStage::Ingest, amount),
                        MERGE_NS_METRIC => self.record_stage_ns(SubstrateStage::Merge, amount),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    /// Accumulates one operator's opt-in REQ-011 work-diagnostic counters and
    /// partition observation coverage into `diag`.
    fn fold_work_diagnostics(
        plan_name: &str,
        metrics: &datafusion::physical_plan::metrics::MetricsSet,
        diag: &WorkDiagnostics,
    ) {
        let mut executed_partitions = BTreeSet::new();
        let mut observed_partitions = BTreeSet::new();
        let mut has_global_work_metric = false;
        for metric in metrics.iter() {
            if let Some(partition) = metric.partition() {
                executed_partitions.insert(partition);
            }
            if let MetricValue::Count { name, count } = metric.value() {
                let amount = u64::try_from(count.value()).unwrap_or(u64::MAX);
                if Self::record_work_diagnostic_counter(diag, name.as_ref(), amount) {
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
        } else if is_work_diagnostic_operator(plan_name) {
            let missing = u64::try_from(executed_partitions.len().max(1)).unwrap_or(u64::MAX);
            diag.record_work_observations(0, missing);
        }
    }

    /// Dispatches one named work-diagnostic count into `diag`, returning `true`
    /// when `name` is one of the 11 pinned REQ-011 work-diagnostic counters.
    fn record_work_diagnostic_counter(diag: &WorkDiagnostics, name: &str, amount: u64) -> bool {
        match name {
            PREPARED_TILES_CONSUMED_METRIC => diag.add_prepared_tiles(amount),
            GENERIC_DECODE_SPANS_METRIC => diag.add_generic_decode_spans(amount),
            CODE_DOMAIN_ROWS_METRIC => diag.add_code_domain_rows(amount),
            DEFERRED_MATERIALIZATIONS_METRIC => diag.add_deferred_materializations(amount),
            FULL_STRING_FALLBACK_ROWS_METRIC => diag.add_full_string_fallback_rows(amount),
            FUSED_DISTINCT_RIDER_ROWS_METRIC => diag.add_fused_distinct_rider_rows(amount),
            TWO_PASS_ADMITTED_KEYS_METRIC => diag.add_two_pass_admitted_keys(amount),
            TWO_PASS_ELIMINATED_ROWS_METRIC => diag.add_two_pass_eliminated_rows(amount),
            TWO_PASS_DECLINED_METRIC => diag.add_two_pass_declined(amount),
            TOPK_PAYLOAD_ROWS_GATHERED_METRIC => diag.add_topk_payload_rows_gathered(amount),
            UNORDERED_LIMIT_LOCKED_GROUPS_METRIC => {
                diag.add_unordered_limit_locked_groups(amount);
            }
            _ => return false,
        }
        true
    }

    /// Records active work diagnostics on the current `bifrost.oracle.stream`
    /// span and emits the structured `INFO` work-diagnostics record; a record
    /// with evidence also carries the process-wide finalized and emitted
    /// profile counts, so duplicate or Drop-fallback records are visible.
    fn emit_work_diagnostics(diag: &WorkDiagnostics, substrate: SubstrateDiagnosticsSnapshot) {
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
            return;
        }
        Self::record_work_diagnostics_span(&span, diag, substrate, rss);
        tracing::info!(
            target: "vala_bifrost_redux::oracle::profile",
            trace_id = %trace_id,
            evidence_status = %evidence_status.as_str(),
            finalized_profiles = FINALIZED_PROFILES.load(Ordering::Relaxed),
            emitted_profiles = EMITTED_PROFILES.load(Ordering::Relaxed),
            prepared_tiles_consumed = diag.prepared_tiles(),
            generic_decode_spans = diag.generic_spans(),
            code_domain_rows = diag.code_domain_rows(),
            deferred_materializations = diag.deferred_materializations(),
            full_string_fallback_rows = diag.full_string_fallback_rows(),
            fused_distinct_rider_rows = diag.fused_distinct_rider_rows(),
            two_pass_admitted_keys = diag.two_pass_admitted_keys(),
            two_pass_eliminated_rows = diag.two_pass_eliminated_rows(),
            two_pass_declined = diag.two_pass_declined(),
            topk_payload_rows_gathered = diag.topk_payload_rows_gathered(),
            unordered_limit_locked_groups = diag.unordered_limit_locked_groups(),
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

    /// Populates all folded work-diagnostic, substrate, and RSS fields on the
    /// active leader tracing span.
    fn record_work_diagnostics_span(
        span: &tracing::Span,
        diag: &WorkDiagnostics,
        substrate: SubstrateDiagnosticsSnapshot,
        rss: ProcessRssSnapshot,
    ) {
        span.record(PREPARED_TILES_CONSUMED_METRIC, diag.prepared_tiles());
        span.record(GENERIC_DECODE_SPANS_METRIC, diag.generic_spans());
        span.record(CODE_DOMAIN_ROWS_METRIC, diag.code_domain_rows());
        span.record(
            DEFERRED_MATERIALIZATIONS_METRIC,
            diag.deferred_materializations(),
        );
        span.record(
            FULL_STRING_FALLBACK_ROWS_METRIC,
            diag.full_string_fallback_rows(),
        );
        span.record(
            FUSED_DISTINCT_RIDER_ROWS_METRIC,
            diag.fused_distinct_rider_rows(),
        );
        span.record(TWO_PASS_ADMITTED_KEYS_METRIC, diag.two_pass_admitted_keys());
        span.record(
            TWO_PASS_ELIMINATED_ROWS_METRIC,
            diag.two_pass_eliminated_rows(),
        );
        span.record(TWO_PASS_DECLINED_METRIC, diag.two_pass_declined());
        span.record(
            TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
            diag.topk_payload_rows_gathered(),
        );
        span.record(
            UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
            diag.unordered_limit_locked_groups(),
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
    }

    /// Emits this settled profile now, once, whoever else still holds it.
    ///
    /// The stream calls this after the executed root is folded and every
    /// descendant has settled, so emission never waits on the last `Arc`
    /// drop, which a lingering owner can postpone indefinitely. A later call
    /// or the `Drop` fallback emits nothing more.
    pub(crate) fn settle(&self) {
        self.emit_once(true);
    }

    /// Emits the profile as [`ProfileFamily::ORACLE_QUERY`] unless profiling
    /// is disabled or it was already emitted, counting the record in
    /// [`EMITTED_PROFILES`] and, when `settled`, in [`FINALIZED_PROFILES`].
    ///
    /// When opt-in work diagnostics are active, also records all 11 folded
    /// REQ-011 work-diagnostic totals on the active leader
    /// `bifrost.oracle.stream` span and emits one structured `INFO`
    /// work-diagnostics record keyed by `trace_id`, carrying both counts.
    fn emit_once(&self, settled: bool) {
        if !self.enabled || self.emitted.swap(true, Ordering::AcqRel) {
            return;
        }
        if settled {
            FINALIZED_PROFILES.fetch_add(1, Ordering::Relaxed);
        }
        EMITTED_PROFILES.fetch_add(1, Ordering::Relaxed);
        let substrate = self.substrate_snapshot();
        if let Some(diag) = self.work_diagnostics.as_deref() {
            Self::emit_work_diagnostics(diag, substrate);
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            ProfileFamily::ORACLE_QUERY.emit(&self.events());
            return;
        }
        self.emit_fast_path_metrics(substrate);
    }

    /// Emits static Oracle step, substrate, stage, and operator counters
    /// directly without allocating a `BTreeMap` or formatted keys when `DEBUG`
    /// tracing is disabled.
    fn emit_fast_path_metrics(&self, substrate: SubstrateDiagnosticsSnapshot) {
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

impl Drop for QueryProfile {
    /// Emits the profile if [`QueryProfile::settle`] never did, so an attempt
    /// abandoned before settlement still reports what it folded.
    fn drop(&mut self) {
        self.emit_once(false);
    }
}

#[cfg(test)]
mod tests;
