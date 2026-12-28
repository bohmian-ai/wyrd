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
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::Instant;

use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::metrics::MetricValue;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::profile::{ProfileFamily, ProfileValue};
pub(crate) use bifrost_execution::diagnostics::{
    BYTES_READ_METRIC, CODE_DOMAIN_ROWS_METRIC, DECODE_NS_METRIC, DEFERRED_MATERIALIZATIONS_METRIC,
    DICT_SLICES_MATERIALIZED_METRIC, FILES_OPENED_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    FUSED_DISTINCT_RIDER_ROWS_METRIC, GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC,
    INGEST_NS_METRIC, MERGE_NS_METRIC, PREPARED_TILES_CONSUMED_METRIC, SCAN_SCHEDULE_NS_METRIC,
    SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC, TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
    TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC, TWO_PASS_ELIMINATED_ROWS_METRIC,
    UNORDERED_LIMIT_LOCKED_GROUPS_METRIC, work_diagnostics_enabled,
};
#[cfg(any(test, feature = "test-support"))]
pub use bifrost_execution::diagnostics::{
    ScopedWorkDiagnosticsGuard, ScopedWorkDiagnosticsOffGuard, enable_work_diagnostics_for_test,
    lock_work_diagnostics_off_for_test,
};
pub use bifrost_storage::profile_v2::{
    CURRENT_RSS_BYTES_METRIC, CacheOwner, CacheOwnerCounterSnapshot, CacheOwnerCounters,
    EvidenceCompleteness, LegacyWorkCounters, PEAK_RSS_BYTES_METRIC, ProfileFoldError,
    QUERY_PROFILE_SCHEMA_VERSION, QueryProfileV2, SubstrateCounters, TerminalOutcome,
    WORK_DIAGNOSTICS_MESSAGE, WorkContribution, fold_cache_owner_map,
};
use bifrost_storage::storage::BifrostStorage;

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

/// Maps a pinned substrate stage-timing metric name to its [`SubstrateStage`].
fn substrate_stage_for_metric(name: &str) -> Option<SubstrateStage> {
    match name {
        SCAN_SCHEDULE_NS_METRIC => Some(SubstrateStage::ScanSchedule),
        DECODE_NS_METRIC => Some(SubstrateStage::Decode),
        INGEST_NS_METRIC => Some(SubstrateStage::Ingest),
        MERGE_NS_METRIC => Some(SubstrateStage::Merge),
        _ => None,
    }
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

/// Returns `true` when `name` is one of the opt-in query work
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
/// to emit work-diagnostic counters whenever
/// [`work_diagnostics_enabled`] is `true` on the executing node.
#[inline]
fn is_work_diagnostic_operator(operator_name: &str) -> bool {
    !expected_work_metrics(operator_name).is_empty()
        || (cfg!(test) && operator_name == "SyntheticWorkPlan")
}

/// Returns the work-diagnostic counter names every executed partition of
/// `operator_name` is expected to emit whenever [`work_diagnostics_enabled`]
/// is `true`.
#[inline]
fn expected_work_metrics(operator_name: &str) -> &'static [&'static str] {
    match operator_name {
        "FusedScalarAggregateExec" => {
            &[PREPARED_TILES_CONSUMED_METRIC, GENERIC_DECODE_SPANS_METRIC]
        }
        "FusedDictGroupExec" => &[
            CODE_DOMAIN_ROWS_METRIC,
            DEFERRED_MATERIALIZATIONS_METRIC,
            FULL_STRING_FALLBACK_ROWS_METRIC,
            GENERIC_DECODE_SPANS_METRIC,
        ],
        "FusedDistinctRidersExec" => &[
            FUSED_DISTINCT_RIDER_ROWS_METRIC,
            PREPARED_TILES_CONSUMED_METRIC,
            GENERIC_DECODE_SPANS_METRIC,
            FULL_STRING_FALLBACK_ROWS_METRIC,
        ],
        "FusedTwoPassTopKExec" => &[
            TWO_PASS_ADMITTED_KEYS_METRIC,
            TWO_PASS_ELIMINATED_ROWS_METRIC,
            GENERIC_DECODE_SPANS_METRIC,
            FULL_STRING_FALLBACK_ROWS_METRIC,
        ],
        "TwoPassDeclinedMarkerExec" => &[TWO_PASS_DECLINED_METRIC],
        "VortexTopKScanExec" => &[
            TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
            PREPARED_TILES_CONSUMED_METRIC,
            GENERIC_DECODE_SPANS_METRIC,
        ],
        "FusedUnorderedLimitExec" => &[GENERIC_DECODE_SPANS_METRIC],
        _ => &[],
    }
}

/// Observation bit indices for the 11 legacy work-diagnostic counters.
const LEGACY_BIT_PREPARED_TILES: u16 = 1 << 0;
const LEGACY_BIT_GENERIC_SPANS: u16 = 1 << 1;
const LEGACY_BIT_CODE_DOMAIN_ROWS: u16 = 1 << 2;
const LEGACY_BIT_DEFERRED_MAT: u16 = 1 << 3;
const LEGACY_BIT_FULL_STRING_FALLBACK: u16 = 1 << 4;
const LEGACY_BIT_FUSED_DISTINCT_RIDER: u16 = 1 << 5;
const LEGACY_BIT_TWO_PASS_ADMITTED: u16 = 1 << 6;
const LEGACY_BIT_TWO_PASS_ELIMINATED: u16 = 1 << 7;
const LEGACY_BIT_TWO_PASS_DECLINED: u16 = 1 << 8;
const LEGACY_BIT_TOPK_PAYLOAD: u16 = 1 << 9;
const LEGACY_BIT_UNORDERED_LIMIT_LOCKED: u16 = 1 << 10;

/// Observation bit indices for the 6 additive substrate counters.
const SUBSTRATE_BIT_SCANS_BUILT: u8 = 1 << 0;
const SUBSTRATE_BIT_FILES_OPENED: u8 = 1 << 1;
const SUBSTRATE_BIT_SEGMENTS_SCANNED: u8 = 1 << 2;
const SUBSTRATE_BIT_BYTES_READ: u8 = 1 << 3;
const SUBSTRATE_BIT_HASHES_COMPUTED: u8 = 1 << 4;
const SUBSTRATE_BIT_DICT_SLICES_MAT: u8 = 1 << 5;

/// Computes `(observed_partitions, missing_partitions)` for one operator node.
///
/// A partition is credited as observed only when every metric expected for
/// `plan_name` and every partition-scoped recognized metric reported by any
/// sibling partition is present on that partition or globally.
fn partition_completeness(
    plan_name: &str,
    executed_partitions: &BTreeSet<usize>,
    observed_by_partition: &BTreeMap<usize, BTreeSet<&str>>,
    required_partition_metrics: &BTreeSet<&str>,
    global_observed: &BTreeSet<&str>,
) -> (u64, u64) {
    let expected = expected_work_metrics(plan_name);
    let has_partition_work = !required_partition_metrics.is_empty();
    let has_global_work = !global_observed.is_empty();
    if executed_partitions.is_empty() {
        if !expected.is_empty() {
            let all_present = expected.iter().all(|name| global_observed.contains(name));
            return if all_present { (1, 0) } else { (0, 1) };
        }
        return if has_global_work {
            (1, 0)
        } else if is_work_diagnostic_operator(plan_name) {
            (0, 1)
        } else {
            (0, 0)
        };
    }
    if expected.is_empty() && !has_partition_work {
        return if has_global_work {
            (1, 0)
        } else if is_work_diagnostic_operator(plan_name) {
            (
                0,
                u64::try_from(executed_partitions.len()).unwrap_or(u64::MAX),
            )
        } else {
            (0, 0)
        };
    }
    let mut observed = 0_u64;
    let mut missing = 0_u64;
    for partition in executed_partitions {
        let present = observed_by_partition.get(partition);
        let has_metric = |name: &str| {
            global_observed.contains(name) || present.is_some_and(|set| set.contains(name))
        };
        let all_expected = expected.iter().all(|name| has_metric(name));
        let all_sibling = required_partition_metrics
            .iter()
            .all(|name| has_metric(name));
        if all_expected && all_sibling {
            observed = observed.saturating_add(1);
        } else {
            missing = missing.saturating_add(1);
        }
    }
    (observed, missing)
}

/// Fixed contribution identifier used when folding distributed follower stages
/// through [`QueryProfile::fold_remote_contribution`].
const DISTRIBUTED_CONTRIBUTION_ID: &str = "distributed-stages";

/// Completeness status alias reusing [`EvidenceCompleteness`].
type WorkEvidenceStatus = EvidenceCompleteness;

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
    /// Bitmask of legacy work-diagnostic counters actually observed locally.
    observed_legacy_mask: AtomicU16,
    /// Bitmask of additive substrate counters actually observed locally.
    observed_substrate_mask: AtomicU8,
    /// Number of participating work-diagnostic operator/partition contributions
    /// that reported complete expected work-diagnostic counters.
    observed_work_contributions: AtomicU64,
    /// Number of participating work-diagnostic operator/partition contributions
    /// that executed without reporting complete expected work-diagnostic counters.
    missing_work_contributions: AtomicU64,
    /// Whether [`QueryProfile::fold_root`] folded an executed plan into this
    /// record (`false` distinguishes an unfolded/abandoned profile from a
    /// folded plan that executed zero fused diagnostic operators).
    folded: std::sync::atomic::AtomicBool,
    /// Schema v2 deterministic work profile (allocated only when diagnostics are enabled).
    profile_v2: Mutex<QueryProfileV2>,
    /// First folding error (double fold or overflow) observed on this profile.
    fold_error: Mutex<Option<ProfileFoldError>>,
    /// Weak handle to the node storage used to snapshot cache-owner counters at
    /// settlement without extending storage lifetime.
    storage: Option<Weak<BifrostStorage>>,
    /// Cache-owner snapshots captured at query start when `storage` was attached.
    cache_start: BTreeMap<CacheOwner, CacheOwnerCounterSnapshot>,
}

impl WorkDiagnostics {
    /// Allocates fresh zero-initialized work-diagnostic accumulators carrying
    /// the caller's explicit request trace identity when present (normalized to
    /// lowercase ASCII and ignoring empty/whitespace values, falling back to
    /// the active tracing span's trace identity at creation time).
    fn new(trace_id: Option<&str>, storage: Option<&Arc<BifrostStorage>>) -> Self {
        let normalized_trace = trace_id
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_ascii_lowercase)
            .or_else(current_trace_id);
        let cache_start = storage
            .map(|s| s.cache_profile_snapshots())
            .unwrap_or_default();
        Self {
            profile_v2: Mutex::new(QueryProfileV2::new(normalized_trace.clone())),
            fold_error: Mutex::new(None),
            storage: storage.map(Arc::downgrade),
            cache_start,
            trace_id: normalized_trace,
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
            observed_legacy_mask: AtomicU16::new(0),
            observed_substrate_mask: AtomicU8::new(0),
            observed_work_contributions: AtomicU64::new(0),
            missing_work_contributions: AtomicU64::new(0),
            folded: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Marks one legacy work-diagnostic counter bit as observed locally.
    #[inline]
    fn mark_legacy_observed(&self, bit: u16) {
        self.observed_legacy_mask.fetch_or(bit, Ordering::Relaxed);
    }

    /// Marks one additive substrate counter bit as observed locally.
    #[inline]
    fn mark_substrate_observed(&self, bit: u8) {
        self.observed_substrate_mask
            .fetch_or(bit, Ordering::Relaxed);
    }

    /// Adds one executed-plan `prepared_tiles_consumed` count.
    #[inline]
    fn add_prepared_tiles(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_PREPARED_TILES);
        self.prepared_tiles_consumed
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `generic_decode_spans` count.
    #[inline]
    fn add_generic_decode_spans(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_GENERIC_SPANS);
        self.generic_decode_spans
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `code_domain_rows` count.
    #[inline]
    fn add_code_domain_rows(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_CODE_DOMAIN_ROWS);
        self.code_domain_rows.fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `deferred_materializations` count.
    #[inline]
    fn add_deferred_materializations(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_DEFERRED_MAT);
        self.deferred_materializations
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `full_string_fallback_rows` count.
    #[inline]
    fn add_full_string_fallback_rows(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_FULL_STRING_FALLBACK);
        self.full_string_fallback_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `fused_distinct_rider_rows` count.
    #[inline]
    fn add_fused_distinct_rider_rows(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_FUSED_DISTINCT_RIDER);
        self.fused_distinct_rider_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_admitted_keys` count.
    #[inline]
    fn add_two_pass_admitted_keys(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_TWO_PASS_ADMITTED);
        self.two_pass_admitted_keys
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_eliminated_rows` count.
    #[inline]
    fn add_two_pass_eliminated_rows(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_TWO_PASS_ELIMINATED);
        self.two_pass_eliminated_rows
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `two_pass_declined` count.
    #[inline]
    fn add_two_pass_declined(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_TWO_PASS_DECLINED);
        self.two_pass_declined.fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `topk_payload_rows_gathered` count.
    #[inline]
    fn add_topk_payload_rows_gathered(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_TOPK_PAYLOAD);
        self.topk_payload_rows_gathered
            .fetch_add(amount, Ordering::Relaxed);
    }

    /// Adds one executed-plan `unordered_limit_locked_groups` count.
    #[inline]
    fn add_unordered_limit_locked_groups(&self, amount: u64) {
        self.mark_legacy_observed(LEGACY_BIT_UNORDERED_LIMIT_LOCKED);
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
    /// missing work-diagnostic contributions and any fold error.
    #[inline]
    fn evidence_status(&self) -> WorkEvidenceStatus {
        let has_error = self
            .fold_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        if has_error {
            return WorkEvidenceStatus::Partial;
        }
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

    /// Records the first [`ProfileFoldError`] observed while folding local or
    /// remote work diagnostics so completeness degrades to `partial`.
    fn record_fold_error(&self, err: ProfileFoldError) {
        let mut slot = self
            .fold_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(err);
        }
    }

    /// Synchronizes only actually observed local legacy/substrate counters,
    /// cache-owner deltas, evidence status, and terminal outcome into a fresh
    /// [`QueryProfileV2`] snapshot without coercing unobserved counters to `0`.
    fn snapshot_v2(
        &self,
        substrate: SubstrateDiagnosticsSnapshot,
        outcome: TerminalOutcome,
    ) -> QueryProfileV2 {
        let mut v2 = self
            .profile_v2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        v2.evidence_status = self.evidence_status();
        if v2.terminal_outcome == TerminalOutcome::Unavailable
            || outcome != TerminalOutcome::Succeeded
        {
            v2.terminal_outcome = outcome;
        }
        let legacy_mask = self.observed_legacy_mask.load(Ordering::Relaxed);
        let opt_legacy = |bit: u16, val: u64| (legacy_mask & bit != 0).then_some(val);
        let local_legacy = LegacyWorkCounters {
            prepared_tiles_consumed: opt_legacy(LEGACY_BIT_PREPARED_TILES, self.prepared_tiles()),
            generic_decode_spans: opt_legacy(LEGACY_BIT_GENERIC_SPANS, self.generic_spans()),
            code_domain_rows: opt_legacy(LEGACY_BIT_CODE_DOMAIN_ROWS, self.code_domain_rows()),
            deferred_materializations: opt_legacy(
                LEGACY_BIT_DEFERRED_MAT,
                self.deferred_materializations(),
            ),
            full_string_fallback_rows: opt_legacy(
                LEGACY_BIT_FULL_STRING_FALLBACK,
                self.full_string_fallback_rows(),
            ),
            fused_distinct_rider_rows: opt_legacy(
                LEGACY_BIT_FUSED_DISTINCT_RIDER,
                self.fused_distinct_rider_rows(),
            ),
            two_pass_admitted_keys: opt_legacy(
                LEGACY_BIT_TWO_PASS_ADMITTED,
                self.two_pass_admitted_keys(),
            ),
            two_pass_eliminated_rows: opt_legacy(
                LEGACY_BIT_TWO_PASS_ELIMINATED,
                self.two_pass_eliminated_rows(),
            ),
            two_pass_declined: opt_legacy(LEGACY_BIT_TWO_PASS_DECLINED, self.two_pass_declined()),
            topk_payload_rows_gathered: opt_legacy(
                LEGACY_BIT_TOPK_PAYLOAD,
                self.topk_payload_rows_gathered(),
            ),
            unordered_limit_locked_groups: opt_legacy(
                LEGACY_BIT_UNORDERED_LIMIT_LOCKED,
                self.unordered_limit_locked_groups(),
            ),
        };
        if v2.legacy_work.fold_from(&local_legacy).is_err() {
            v2.evidence_status = WorkEvidenceStatus::Partial;
        }
        let substrate_mask = self.observed_substrate_mask.load(Ordering::Relaxed);
        let opt_sub = |bit: u8, val: u64| (substrate_mask & bit != 0).then_some(val);
        let local_substrate = SubstrateCounters {
            scans_built: opt_sub(SUBSTRATE_BIT_SCANS_BUILT, substrate.scans_built),
            files_opened: opt_sub(SUBSTRATE_BIT_FILES_OPENED, substrate.files_opened),
            segments_scanned: opt_sub(SUBSTRATE_BIT_SEGMENTS_SCANNED, substrate.segments_scanned),
            bytes_read: opt_sub(SUBSTRATE_BIT_BYTES_READ, substrate.bytes_read),
            hashes_computed: opt_sub(SUBSTRATE_BIT_HASHES_COMPUTED, substrate.hashes_computed),
            dict_slices_materialized: opt_sub(
                SUBSTRATE_BIT_DICT_SLICES_MAT,
                substrate.dict_slices_materialized,
            ),
        };
        if v2.substrate.fold_from(&local_substrate).is_err() {
            v2.evidence_status = WorkEvidenceStatus::Partial;
        }
        if let Some(storage) = self.storage.as_ref().and_then(Weak::upgrade) {
            for (owner, end) in storage.cache_profile_snapshots() {
                let delta = self.cache_start.get(&owner).copied().map_or_else(
                    || CacheOwnerCounters::to_profile(end),
                    |start| CacheOwnerCounters::delta_profile(start, end),
                );
                if fold_cache_owner_map(&mut v2.caches, owner, &delta).is_err() {
                    v2.evidence_status = WorkEvidenceStatus::Partial;
                }
            }
        }
        v2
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

    /// Accumulates `elapsed` in nanoseconds when profiling is enabled.
    #[inline]
    pub(crate) fn record_duration(&self, elapsed: std::time::Duration) {
        if self.enabled {
            let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            self.nanos.fetch_add(nanos, Ordering::Relaxed);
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
            self.target.record_duration(started.elapsed());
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

mod document;
pub use document::QueryProfileRecorder;
use document::RequestedProfileState;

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
    /// Per-query execution profile document state; `None` when the caller did
    /// not opt into profiling.
    requested_doc: Option<Box<RequestedProfileState>>,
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
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_if_enabled_with_trace(trace_id: Option<&str>) -> Option<Arc<Self>> {
        let work_diag = work_diagnostics_enabled();
        let enabled =
            work_diag || tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        enabled.then(|| {
            Arc::new(Self::with_options_and_trace(
                true, work_diag, trace_id, None,
            ))
        })
    }

    /// Creates a profile that also snapshots a per-node execution document
    /// when `requested` carries the caller's request identity.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn requested(requested: Option<wyrd_spec::request_id::RequestId>) -> Self {
        let work_diag = work_diagnostics_enabled();
        let enabled = requested.is_some()
            || work_diag
            || tracing::enabled!(tracing::Level::DEBUG)
            || metrics_recorder_installed();
        let mut profile = Self::with_options_and_trace(enabled, work_diag, None, None);
        if let Some(request_id) = requested {
            profile.requested_doc = Some(Box::new(RequestedProfileState::new(request_id)));
        }
        profile
    }

    /// Allocates a [`QueryProfile`] for one attempt, reusing the shared
    /// disabled instance when neither caller profiling nor diagnostics/metrics
    /// are active.
    #[must_use]
    pub(crate) fn for_attempt(
        requested: Option<wyrd_spec::request_id::RequestId>,
        recorder: QueryProfileRecorder,
        tenant: wyrd_spec::DataTenantId,
        attribution: wyrd_spec::auth::Attribution,
        trace_id: Option<&str>,
        storage: &Arc<BifrostStorage>,
    ) -> Arc<Self> {
        let work_diag = work_diagnostics_enabled();
        let enabled = requested.is_some()
            || work_diag
            || tracing::enabled!(tracing::Level::DEBUG)
            || metrics_recorder_installed();
        if !enabled {
            return Self::disabled_shared();
        }
        let mut profile =
            Self::with_options_and_trace(true, work_diag, trace_id, work_diag.then_some(storage));
        if let Some(request_id) = requested {
            let mut state = RequestedProfileState::new(request_id);
            state.set_recording(recorder, tenant, attribution);
            profile.requested_doc = Some(Box::new(state));
        }
        Arc::new(profile)
    }

    /// Notes the derived query class for unopened-failure reporting.
    pub(crate) fn classified(&self, class: wyrd_spec::vala::api::QueryClass) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.classified(class);
        }
    }

    /// Records the permissions the pinned cut's resolved tables were read
    /// under, and what of the published executions as `access`.
    pub(crate) fn record_sources(
        &self,
        context: &super::AuthorizedQueryContext,
        resolved: &[(crate::catalog::TenantTableBinding, crate::catalog::TableUid)],
        access: Option<super::verification::ExecutionAccess>,
    ) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.record_sources(context, resolved, access);
        }
    }

    /// Records that the planned query reaches gateway payload columns.
    pub(crate) fn record_payload_read(&self) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.record_payload_read();
        }
    }

    /// Keeps the attempt's operators out of a requested profile when some rows
    /// it reads are hidden from its reader, replacing what an earlier pin said.
    pub(crate) fn withhold_operators(&self, withhold: bool) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.withhold_operators(withhold);
        }
    }

    /// Snapshots a distributed root whose stage metrics never returned.
    pub(crate) fn snapshot_unfolded(&self, root: &dyn ExecutionPlan) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.snapshot(root, true);
        }
    }

    /// Produces and optionally records the finished profile document once.
    pub(crate) fn finish(
        &self,
        outcome: wyrd_spec::vala::api::QueryTerminalOutcome,
        query_class: wyrd_spec::vala::api::QueryClass,
    ) -> Option<wyrd_spec::vala::query_profile::QueryExecutionProfile> {
        self.requested_doc
            .as_deref()
            .and_then(|doc| doc.finish(self, outcome, query_class))
    }

    /// Finishes a classified execution that failed before its stream opened.
    pub(crate) fn finish_unopened(&self) {
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.finish_unopened(self);
        }
    }

    /// Allocates a new [`QueryProfile`] pinned to `trace_id` and `storage` when
    /// profiling is enabled.
    ///
    /// `storage` is only snapshotted and weakly retained when
    /// [`work_diagnostics_enabled`] is `true`, so disabled execution pays zero
    /// snapshot work and zero storage references.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_if_enabled_with_trace_and_storage(
        trace_id: Option<&str>,
        storage: &Arc<BifrostStorage>,
    ) -> Option<Arc<Self>> {
        let work_diag = work_diagnostics_enabled();
        let enabled =
            work_diag || tracing::enabled!(tracing::Level::DEBUG) || metrics_recorder_installed();
        enabled.then(|| {
            Arc::new(Self::with_options_and_trace(
                true,
                work_diag,
                trace_id,
                work_diag.then_some(storage),
            ))
        })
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

    /// Folds one named local or remote [`WorkContribution`] into this
    /// profile's schema v2 state exactly once.
    ///
    /// Returns `Ok(())` as a no-op when work diagnostics are disabled.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::DoubleFold`] if `contribution_id` was
    /// already folded, or [`ProfileFoldError::CounterOverflow`] if any additive
    /// counter overflows `u64`.
    pub(crate) fn fold_remote_contribution(
        &self,
        contribution_id: &str,
        contribution: &WorkContribution,
    ) -> Result<(), ProfileFoldError> {
        let Some(diag) = self.work_diagnostics.as_deref() else {
            return Ok(());
        };
        let mut v2 = diag
            .profile_v2
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = v2.fold_contribution(contribution_id, contribution);
        if let Err(ref err) = result {
            diag.record_fold_error(err.clone());
        }
        result
    }

    /// Folds one rewritten distributed metric-carrier plan into this profile.
    ///
    /// Legacy operator metrics populate [`Self::operators`] and substrate
    /// timings as usual; when work diagnostics are active, all observed remote
    /// follower physical work metrics are extracted into a [`WorkContribution`]
    /// (preserving `None` for every unobserved counter) and folded exactly once
    /// through [`Self::fold_remote_contribution`].
    pub(crate) fn fold_distributed_root(&self, root: &dyn ExecutionPlan) {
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
        let mut remote_contrib = work_diag.map(|_| WorkContribution {
            evidence_status: WorkEvidenceStatus::Unavailable,
            terminal_outcome: TerminalOutcome::Unavailable,
            ..WorkContribution::default()
        });
        let mut observed_total = 0_u64;
        let mut missing_total = 0_u64;
        let mut first_fold_error = None;
        self.fold_distributed_plan(
            root,
            &mut operators,
            remote_contrib.as_mut(),
            &mut observed_total,
            &mut missing_total,
            &mut first_fold_error,
        );
        operators.retain(|event, _| {
            !is_substrate_diagnostic_event(event)
                && (work_diag.is_some() || !is_work_diagnostic_event(event))
        });
        drop(operators);
        if let (Some(diag), Some(mut contrib)) = (work_diag, remote_contrib) {
            if let Some(err) = first_fold_error {
                diag.record_fold_error(err);
            }
            diag.record_work_observations(observed_total, missing_total);
            contrib.evidence_status = if observed_total == 0 && missing_total > 0 {
                WorkEvidenceStatus::Unavailable
            } else if missing_total > 0 {
                WorkEvidenceStatus::Partial
            } else {
                WorkEvidenceStatus::Complete
            };
            let _ = self.fold_remote_contribution(DISTRIBUTED_CONTRIBUTION_ID, &contrib);
        }
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.snapshot(root, false);
        }
    }

    /// Returns a snapshot of the schema v2 deterministic work profile when
    /// work diagnostics are enabled, or `None` when disabled.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn profile_v2_snapshot(&self, outcome: TerminalOutcome) -> Option<QueryProfileV2> {
        let diag = self.work_diagnostics.as_deref()?;
        Some(diag.snapshot_v2(self.substrate_snapshot(), outcome))
    }

    /// Returns a test-only snapshot of key folded work-diagnostic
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
            requested_doc: None,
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
        Self::with_options_and_trace(enabled, work_diag, None, None)
    }

    /// Creates a profile with explicit `enabled`, `work_diag`, `trace_id`, and
    /// optional `storage` states, allocating [`WorkDiagnostics`] only when both
    /// booleans are `true`.
    fn with_options_and_trace(
        enabled: bool,
        work_diag: bool,
        trace_id: Option<&str>,
        storage: Option<&Arc<BifrostStorage>>,
    ) -> Self {
        let mut profile = Self::with_enabled(enabled);
        if enabled && work_diag {
            profile.work_diagnostics = Some(Box::new(WorkDiagnostics::new(trace_id, storage)));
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
        drop(operators);
        if let Some(doc) = self.requested_doc.as_deref() {
            doc.snapshot(root, false);
        }
    }

    /// Returns static `(event_name, nanoseconds)` pairs for all Oracle step
    /// and substrate stage timings.
    fn nanosecond_oracle_events(
        &self,
        substrate: SubstrateDiagnosticsSnapshot,
    ) -> [(&'static str, u64); 12] {
        [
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
        ]
    }

    /// Returns static `(event_name, count)` pairs for Oracle retries and
    /// additive substrate counters.
    fn count_oracle_events(
        &self,
        substrate: SubstrateDiagnosticsSnapshot,
    ) -> [(&'static str, u64); 7] {
        [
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
        ]
    }

    /// Collects every event: the Oracle's steps, substrate counters/timings,
    /// and each operator's metrics.
    fn events(&self) -> BTreeMap<String, ProfileValue> {
        let mut events = BTreeMap::new();
        let substrate = self.substrate_snapshot();
        for (name, val) in self.nanosecond_oracle_events(substrate) {
            events.insert(name.to_owned(), ProfileValue::Nanoseconds(val));
        }
        for (name, val) in self.count_oracle_events(substrate) {
            events.insert(name.to_owned(), ProfileValue::Count(val));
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
    /// When `work_diagnostics` is `Some`, also sums all 11 opt-in
    /// work-diagnostic counters across the executed plan tree.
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
            self.fold_substrate_metrics(&metrics, work_diagnostics);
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

    /// Walks a distributed metric-carrier plan, accumulating observed remote
    /// follower work metrics into `contrib` for folding through
    /// [`Self::fold_remote_contribution`].
    fn fold_distributed_plan(
        &self,
        plan: &dyn ExecutionPlan,
        events: &mut BTreeMap<String, ProfileValue>,
        mut contrib: Option<&mut WorkContribution>,
        observed_total: &mut u64,
        missing_total: &mut u64,
        first_fold_error: &mut Option<ProfileFoldError>,
    ) {
        if let Some(metrics) = plan.metrics() {
            ProfileValue::fold(plan.name(), &metrics, events);
            self.fold_substrate_metrics(&metrics, None);
            if let Some(target) = contrib.as_deref_mut() {
                match Self::collect_remote_metrics(plan.name(), &metrics, target) {
                    Ok((obs, miss)) => {
                        *observed_total = observed_total.saturating_add(obs);
                        *missing_total = missing_total.saturating_add(miss);
                    }
                    Err(err) => {
                        if first_fold_error.is_none() {
                            *first_fold_error = Some(err);
                        }
                    }
                }
            }
        } else if contrib.is_some() && is_work_diagnostic_operator(plan.name()) {
            *missing_total = missing_total.saturating_add(1);
        }
        for child in plan.children() {
            self.fold_distributed_plan(
                child.as_ref(),
                events,
                contrib.as_deref_mut(),
                observed_total,
                missing_total,
                first_fold_error,
            );
        }
    }

    /// Iterates `metrics` once, invoking `record_count` for each `Count`
    /// metric and tracking per-partition and global observation coverage.
    ///
    /// # Errors
    ///
    /// Propagates any [`ProfileFoldError`] returned by `record_count`.
    fn collect_plan_metric_observations<F>(
        plan_name: &str,
        metrics: &datafusion::physical_plan::metrics::MetricsSet,
        mut record_count: F,
    ) -> Result<(u64, u64), ProfileFoldError>
    where
        F: FnMut(&str, u64) -> Result<bool, ProfileFoldError>,
    {
        let mut executed_partitions = BTreeSet::new();
        let mut observed_by_partition: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
        let mut required_partition_metrics: BTreeSet<&str> = BTreeSet::new();
        let mut global_observed: BTreeSet<&str> = BTreeSet::new();
        for metric in metrics.iter() {
            if let Some(partition) = metric.partition() {
                executed_partitions.insert(partition);
            }
            if let MetricValue::Count { name, count } = metric.value() {
                let metric_name = name.as_ref();
                let amount = u64::try_from(count.value()).unwrap_or(u64::MAX);
                if record_count(metric_name, amount)? {
                    if let Some(partition) = metric.partition() {
                        observed_by_partition
                            .entry(partition)
                            .or_default()
                            .insert(metric_name);
                        required_partition_metrics.insert(metric_name);
                    } else {
                        global_observed.insert(metric_name);
                    }
                }
            }
        }
        Ok(partition_completeness(
            plan_name,
            &executed_partitions,
            &observed_by_partition,
            &required_partition_metrics,
            &global_observed,
        ))
    }

    /// Extracts observed legacy, substrate, and v2 work metrics from one remote
    /// operator node into `contrib` without fabricating `Some(0)` for absent
    /// counters, returning `(observed_partitions, missing_partitions)`.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] if summing any additive
    /// counter would overflow `u64`.
    fn collect_remote_metrics(
        plan_name: &str,
        metrics: &datafusion::physical_plan::metrics::MetricsSet,
        contrib: &mut WorkContribution,
    ) -> Result<(u64, u64), ProfileFoldError> {
        let mut tmp_v2 = QueryProfileV2::new(None);
        let completeness =
            Self::collect_plan_metric_observations(plan_name, metrics, |metric_name, amount| {
                if Self::record_legacy_into(&mut contrib.legacy_work, metric_name, amount)
                    || Self::record_substrate_into(&mut contrib.substrate, metric_name, amount)
                {
                    Ok(is_work_diagnostic_metric(metric_name))
                } else {
                    tmp_v2.record_metric(metric_name, amount)
                }
            })?;
        contrib.fold_families_from(&tmp_v2.to_contribution())?;
        Ok(completeness)
    }

    /// Folds substrate counters and per-stage nanosecond timings from one
    /// operator's [`datafusion::physical_plan::metrics::MetricsSet`] into this
    /// profile's inline atomic accumulators, marking observed additive counters
    /// on `work_diagnostics` when active.
    fn fold_substrate_metrics(
        &self,
        metrics: &datafusion::physical_plan::metrics::MetricsSet,
        work_diagnostics: Option<&WorkDiagnostics>,
    ) {
        for metric in metrics.iter() {
            match metric.value() {
                MetricValue::Count { name, count } => {
                    let amount = u64::try_from(count.value()).unwrap_or(u64::MAX);
                    match name.as_ref() {
                        SCANS_BUILT_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_SCANS_BUILT);
                            }
                            self.record_scan_built(amount);
                        }
                        FILES_OPENED_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_FILES_OPENED);
                            }
                            self.record_file_opened(amount);
                        }
                        SEGMENTS_SCANNED_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_SEGMENTS_SCANNED);
                            }
                            self.record_segments_scanned(amount);
                        }
                        BYTES_READ_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_BYTES_READ);
                            }
                            self.record_bytes_read(amount);
                        }
                        HASHES_COMPUTED_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_HASHES_COMPUTED);
                            }
                            self.record_hashes_computed(amount);
                        }
                        DICT_SLICES_MATERIALIZED_METRIC => {
                            if let Some(diag) = work_diagnostics {
                                diag.mark_substrate_observed(SUBSTRATE_BIT_DICT_SLICES_MAT);
                            }
                            self.record_dict_slice_materialized(amount);
                        }
                        _ => {
                            if let Some(stage) = substrate_stage_for_metric(name.as_ref()) {
                                self.record_stage_ns(stage, amount);
                            }
                        }
                    }
                }
                MetricValue::Time { name, time } => {
                    let amount = u64::try_from(time.value()).unwrap_or(u64::MAX);
                    if let Some(stage) = substrate_stage_for_metric(name.as_ref()) {
                        self.record_stage_ns(stage, amount);
                    }
                }
                _ => {}
            }
        }
    }

    /// Accumulates one operator's opt-in work-diagnostic counters and
    /// partition observation coverage into `diag`.
    fn fold_work_diagnostics(
        plan_name: &str,
        metrics: &datafusion::physical_plan::metrics::MetricsSet,
        diag: &WorkDiagnostics,
    ) {
        let Ok((observed, missing)) =
            Self::collect_plan_metric_observations(plan_name, metrics, |metric_name, amount| {
                if Self::record_work_diagnostic_counter(diag, metric_name, amount) {
                    Ok(true)
                } else {
                    let record_res = diag
                        .profile_v2
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .record_metric(metric_name, amount);
                    match record_res {
                        Ok(matched) => Ok(matched),
                        Err(err) => {
                            diag.record_fold_error(err);
                            Ok(false)
                        }
                    }
                }
            })
        else {
            return;
        };
        if observed > 0 || missing > 0 {
            diag.record_work_observations(observed, missing);
        }
    }

    /// Dispatches one named legacy counter into a [`LegacyWorkCounters`] struct.
    fn record_legacy_into(target: &mut LegacyWorkCounters, name: &str, amount: u64) -> bool {
        let slot = match name {
            PREPARED_TILES_CONSUMED_METRIC => &mut target.prepared_tiles_consumed,
            GENERIC_DECODE_SPANS_METRIC => &mut target.generic_decode_spans,
            CODE_DOMAIN_ROWS_METRIC => &mut target.code_domain_rows,
            DEFERRED_MATERIALIZATIONS_METRIC => &mut target.deferred_materializations,
            FULL_STRING_FALLBACK_ROWS_METRIC => &mut target.full_string_fallback_rows,
            FUSED_DISTINCT_RIDER_ROWS_METRIC => &mut target.fused_distinct_rider_rows,
            TWO_PASS_ADMITTED_KEYS_METRIC => &mut target.two_pass_admitted_keys,
            TWO_PASS_ELIMINATED_ROWS_METRIC => &mut target.two_pass_eliminated_rows,
            TWO_PASS_DECLINED_METRIC => &mut target.two_pass_declined,
            TOPK_PAYLOAD_ROWS_GATHERED_METRIC => &mut target.topk_payload_rows_gathered,
            UNORDERED_LIMIT_LOCKED_GROUPS_METRIC => &mut target.unordered_limit_locked_groups,
            _ => return false,
        };
        *slot = Some(slot.unwrap_or(0).saturating_add(amount));
        true
    }

    /// Dispatches one named additive substrate counter into a [`SubstrateCounters`] struct.
    fn record_substrate_into(target: &mut SubstrateCounters, name: &str, amount: u64) -> bool {
        let slot = match name {
            SCANS_BUILT_METRIC => &mut target.scans_built,
            FILES_OPENED_METRIC => &mut target.files_opened,
            SEGMENTS_SCANNED_METRIC => &mut target.segments_scanned,
            BYTES_READ_METRIC => &mut target.bytes_read,
            HASHES_COMPUTED_METRIC => &mut target.hashes_computed,
            DICT_SLICES_MATERIALIZED_METRIC => &mut target.dict_slices_materialized,
            _ => return false,
        };
        *slot = Some(slot.unwrap_or(0).saturating_add(amount));
        true
    }

    /// Dispatches one named work-diagnostic count into `diag`, returning `true`
    /// when `name` is one of the 11 pinned work-diagnostic counters.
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

    /// Records active work diagnostics on `bifrost.oracle.stream` and emits the
    /// structured `INFO` work-diagnostics record (with process-wide finalized
    /// and emitted counts when evidence exists). When `settled` and the depot
    /// observer is bound, also emits one `INFO` depot snapshot event carrying
    /// `managed_capacity_bytes`, `parked_bytes`, `root_reserved_bytes`,
    /// `depot_stats`, `current_rss_bytes`, and `peak_rss_bytes`.
    fn emit_work_diagnostics(
        diag: &WorkDiagnostics,
        substrate: SubstrateDiagnosticsSnapshot,
        settled: bool,
        outcome: TerminalOutcome,
    ) {
        let evidence_status = diag.evidence_status();
        let rss = sample_process_rss();
        let span = tracing::Span::current();
        span.record("evidence_status", evidence_status.as_str());
        let trace_id = diag.trace_id.as_deref().unwrap_or_default();
        if settled
            && let Some((managed_capacity_bytes, root_reserved_bytes, depot_stats)) = diag
                .storage
                .as_ref()
                .and_then(Weak::upgrade)
                .and_then(|s| s.metadata_resources()?.region_depot_diagnostic_snapshot())
        {
            tracing::info!(
                target: "bifrost_oracle::oracle::profile",
                trace_id = %trace_id,
                managed_capacity_bytes, parked_bytes = depot_stats.parked_bytes,
                root_reserved_bytes, depot_stats = ?depot_stats,
                current_rss_bytes = rss.current_rss_bytes, peak_rss_bytes = rss.peak_rss_bytes,
                "Oracle query region depot diagnostics"
            );
        }
        let profile_v2 = diag.snapshot_v2(substrate, outcome);
        let profile_v2_json = serde_json::to_string(&profile_v2).unwrap_or_default();
        if evidence_status == WorkEvidenceStatus::Unavailable {
            tracing::info!(
                target: "bifrost_oracle::oracle::profile",
                trace_id = %trace_id,
                evidence_status = %evidence_status.as_str(),
                terminal_outcome = ?profile_v2.terminal_outcome,
                profile_v2 = %profile_v2_json,
                "{WORK_DIAGNOSTICS_MESSAGE}"
            );
            return;
        }
        let legacy = &profile_v2.legacy_work;
        Self::record_work_diagnostics_span(&span, legacy, substrate, rss);
        tracing::info!(
            target: "bifrost_oracle::oracle::profile",
            schema_version = QUERY_PROFILE_SCHEMA_VERSION,
            trace_id = %trace_id,
            evidence_status = %evidence_status.as_str(),
            terminal_outcome = ?profile_v2.terminal_outcome,
            finalized_profiles = FINALIZED_PROFILES.load(Ordering::Relaxed),
            emitted_profiles = EMITTED_PROFILES.load(Ordering::Relaxed),
            prepared_tiles_consumed = legacy.prepared_tiles_consumed.unwrap_or(0),
            generic_decode_spans = legacy.generic_decode_spans.unwrap_or(0),
            code_domain_rows = legacy.code_domain_rows.unwrap_or(0),
            deferred_materializations = legacy.deferred_materializations.unwrap_or(0),
            full_string_fallback_rows = legacy.full_string_fallback_rows.unwrap_or(0),
            fused_distinct_rider_rows = legacy.fused_distinct_rider_rows.unwrap_or(0),
            two_pass_admitted_keys = legacy.two_pass_admitted_keys.unwrap_or(0),
            two_pass_eliminated_rows = legacy.two_pass_eliminated_rows.unwrap_or(0),
            two_pass_declined = legacy.two_pass_declined.unwrap_or(0),
            topk_payload_rows_gathered = legacy.topk_payload_rows_gathered.unwrap_or(0),
            unordered_limit_locked_groups = legacy.unordered_limit_locked_groups.unwrap_or(0),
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
            profile_v2 = %profile_v2_json,
            "{WORK_DIAGNOSTICS_MESSAGE}"
        );
    }

    /// Populates all folded work-diagnostic, substrate, and RSS fields on the
    /// active leader tracing span.
    fn record_work_diagnostics_span(
        span: &tracing::Span,
        legacy: &LegacyWorkCounters,
        substrate: SubstrateDiagnosticsSnapshot,
        rss: ProcessRssSnapshot,
    ) {
        span.record(
            PREPARED_TILES_CONSUMED_METRIC,
            legacy.prepared_tiles_consumed.unwrap_or(0),
        );
        span.record(
            GENERIC_DECODE_SPANS_METRIC,
            legacy.generic_decode_spans.unwrap_or(0),
        );
        span.record(
            CODE_DOMAIN_ROWS_METRIC,
            legacy.code_domain_rows.unwrap_or(0),
        );
        span.record(
            DEFERRED_MATERIALIZATIONS_METRIC,
            legacy.deferred_materializations.unwrap_or(0),
        );
        span.record(
            FULL_STRING_FALLBACK_ROWS_METRIC,
            legacy.full_string_fallback_rows.unwrap_or(0),
        );
        span.record(
            FUSED_DISTINCT_RIDER_ROWS_METRIC,
            legacy.fused_distinct_rider_rows.unwrap_or(0),
        );
        span.record(
            TWO_PASS_ADMITTED_KEYS_METRIC,
            legacy.two_pass_admitted_keys.unwrap_or(0),
        );
        span.record(
            TWO_PASS_ELIMINATED_ROWS_METRIC,
            legacy.two_pass_eliminated_rows.unwrap_or(0),
        );
        span.record(
            TWO_PASS_DECLINED_METRIC,
            legacy.two_pass_declined.unwrap_or(0),
        );
        span.record(
            TOPK_PAYLOAD_ROWS_GATHERED_METRIC,
            legacy.topk_payload_rows_gathered.unwrap_or(0),
        );
        span.record(
            UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
            legacy.unordered_limit_locked_groups.unwrap_or(0),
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
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.settle_with_outcome(TerminalOutcome::Succeeded);
    }

    /// Emits this settled profile now, once, preserving the terminal outcome
    /// distinctly (succeeded, failed, cancelled, or abandoned).
    pub(crate) fn settle_with_outcome(&self, outcome: TerminalOutcome) {
        self.emit_once(true, outcome);
    }

    /// Emits the profile as [`ProfileFamily::ORACLE_QUERY`] unless profiling
    /// is disabled or it was already emitted, counting the record in
    /// [`EMITTED_PROFILES`] and, when `settled`, in [`FINALIZED_PROFILES`].
    ///
    /// When opt-in work diagnostics are active, also records all 11 folded
    /// work-diagnostic totals on the active leader
    /// `bifrost.oracle.stream` span and emits one structured `INFO`
    /// work-diagnostics record keyed by `trace_id`, carrying both counts and
    /// the serialized schema v2 profile.
    fn emit_once(&self, settled: bool, outcome: TerminalOutcome) {
        if !self.enabled || self.emitted.swap(true, Ordering::AcqRel) {
            return;
        }
        if settled {
            FINALIZED_PROFILES.fetch_add(1, Ordering::Relaxed);
        }
        EMITTED_PROFILES.fetch_add(1, Ordering::Relaxed);
        let substrate = self.substrate_snapshot();
        if let Some(diag) = self.work_diagnostics.as_deref() {
            Self::emit_work_diagnostics(diag, substrate, settled, outcome);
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
        for (event, val) in self.nanosecond_oracle_events(substrate) {
            metrics::counter!(ProfileFamily::ORACLE_QUERY.nanoseconds_metric(), "event" => event)
                .increment(val);
        }
        for (event, val) in self.count_oracle_events(substrate) {
            metrics::counter!(ProfileFamily::ORACLE_QUERY.counts_metric(), "event" => event)
                .increment(val);
        }
        let operators = self
            .operators
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (event, value) in operators.iter() {
            match *value {
                ProfileValue::Nanoseconds(amount) => {
                    metrics::counter!(
                        ProfileFamily::ORACLE_QUERY.nanoseconds_metric(),
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
                ProfileValue::Count(amount) => {
                    metrics::counter!(
                        ProfileFamily::ORACLE_QUERY.counts_metric(),
                        "event" => event.clone()
                    )
                    .increment(amount);
                }
            }
        }
        metrics::counter!(ProfileFamily::ORACLE_QUERY.profiles_metric()).increment(1);
    }
}

impl Drop for QueryProfile {
    /// Emits the profile if [`QueryProfile::settle`] never did, so an attempt
    /// abandoned before settlement still reports what it folded.
    fn drop(&mut self) {
        self.emit_once(false, TerminalOutcome::Abandoned);
    }
}

#[cfg(test)]
mod tests;
