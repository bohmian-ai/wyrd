//! Cold/warm query work tables, four independent memory measurement families,
//! matched diagnostic work deltas, and explicit evidence provenance reporting.
//!
//! Keeps all missing observations as `Option<u64>` (distinct from `Some(0)`),
//! breaks best-hot ties deterministically in favor of the earliest warm
//! repetition (repetition 2 / `run_idx == 1` first), never substitutes a
//! current committed-byte snapshot for cumulative allocator commitment, and
//! renders exact requested-allocation parity unavailable whenever matched
//! instrumentation was not collected.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wyrd_benchmark::allocation::{
    AllocationWindowSnapshot, CLOSE_PATH as ALLOC_CLOSE_PATH, PATH as ALLOC_PATH,
};
use wyrd_benchmark::{BenchmarkSnapshot, MetricValue};
use wyrd_capacity::profile::ProfileNote;
use wyrd_capacity::release_server::{LocalServer, metrics_port};

use super::QueryTiming;
use super::work_diagnostics::{
    EvidenceStatus, RepetitionWorkEvidence, TerminalOutcome, WorkCounts, WorkDiagnosticsReport,
};

/// Filename written beside `work_diagnostics.json` in the profiles directory.
pub const WORK_AND_MEMORY_REPORT_FILENAME: &str = "work_and_memory_report.json";

/// Schema version for [`ClickBenchWorkAndMemoryReport`].
pub const WORK_AND_MEMORY_REPORT_SCHEMA_VERSION: u32 = 2;

/// Default note emitted when cumulative allocator commitment is not exposed by
/// the runtime's allocator statistics.
pub const CUMULATIVE_COMMITTED_UNAVAILABLE_NOTE: &str = "unavailable: cumulative arena commitment statistic not exposed (current committed snapshot is never substituted)";

/// Default reason emitted when exact requested-allocation instrumentation was
/// not collected for the run or reference.
pub const EXACT_ALLOC_UNAVAILABLE_REASON: &str =
    "exact requested-allocation instrumentation not collected (matched reference unavailable)";

/// Provenance metadata recorded on a Cold/Warm work and memory report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportProvenance {
    /// Source descriptor for the candidate work-diagnostic artifact or log.
    pub candidate_source: String,
    /// Work-diagnostics schema version observed (`1` or `2`).
    pub work_schema_version: u32,
    /// Optional git commit SHA for the candidate run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the candidate workspace was dirty, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    /// Capture mode label (for example `diagnostics`, `profile:cpu`, `profile:both`).
    pub capture_mode: String,
    /// Optional matched diagnostic control artifact path or identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_source: Option<String>,
}

/// Completeness summary counting every repetition status observed in a report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletenessSummary {
    /// Number of repetitions with [`EvidenceStatus::Complete`].
    pub complete: usize,
    /// Number of repetitions with [`EvidenceStatus::Partial`].
    pub partial: usize,
    /// Number of repetitions with [`EvidenceStatus::Unavailable`].
    pub unavailable: usize,
    /// Number of repetitions with [`EvidenceStatus::NotApplicable`].
    pub not_applicable: usize,
    /// Settled profile records whose `trace_id` matched no registered repetition.
    pub unmatched_profile_records: usize,
}

impl CompletenessSummary {
    /// Computes completeness counts from `report`.
    #[must_use]
    pub fn from_diagnostics(report: &WorkDiagnosticsReport) -> Self {
        let mut summary = Self {
            unmatched_profile_records: report.unmatched_profile_records,
            ..Self::default()
        };
        for rep in &report.repetitions {
            match rep.status {
                EvidenceStatus::Complete => summary.complete += 1,
                EvidenceStatus::Partial => summary.partial += 1,
                EvidenceStatus::Unavailable => summary.unavailable += 1,
                EvidenceStatus::NotApplicable => summary.not_applicable += 1,
            }
        }
        summary
    }
}

/// Cold repetition (`run_idx == 0`, displayed as repetition `1`) for one query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColdQueryWorkRow {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Zero-based repetition index (always `0` for cold).
    pub run_idx: usize,
    /// Cold latency in milliseconds, when that run succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// Evidence completeness for repetition 1.
    pub status: EvidenceStatus,
    /// Observed work counts (`None` fields remain unobserved, distinct from `0`).
    pub counts: WorkCounts,
    /// Source provenance label for this observation.
    pub source_provenance: String,
    /// Optional reason when `status` is not [`EvidenceStatus::Complete`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One warm repetition (`run_idx >= 1`, displayed as repetition `2..=N`) for one query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmRepetitionRow {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Zero-based repetition index (`>= 1` for warm runs).
    pub run_idx: usize,
    /// Repetition latency in milliseconds, when that run succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    /// Evidence completeness for this warm repetition.
    pub status: EvidenceStatus,
    /// Observed work counts (`None` fields remain unobserved, distinct from `0`).
    pub counts: WorkCounts,
    /// Source provenance label for this observation.
    pub source_provenance: String,
    /// Optional reason when `status` is not [`EvidenceStatus::Complete`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Declared reductions across warm repetitions (`2..=N`) for one query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmReductions {
    /// Total warm repetitions (`2..=N`) present for this query.
    pub warm_rep_count: usize,
    /// Number of warm repetitions that recorded a successful latency.
    pub succeeded_warm_count: usize,
    /// Zero-based index of the fastest warm repetition (`>= 1`), breaking ties
    /// deterministically in favor of the earliest repetition (rep 2 / `run_idx == 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_hot_run_idx: Option<usize>,
    /// Latency in milliseconds of [`Self::best_hot_run_idx`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_hot_latency_ms: Option<f64>,
    /// Median latency in milliseconds across succeeding warm repetitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub median_hot_latency_ms: Option<f64>,
    /// Arithmetic mean latency in milliseconds across succeeding warm repetitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_hot_latency_ms: Option<f64>,
    /// Aggregate evidence completeness across all warm repetitions for this query.
    pub status: EvidenceStatus,
    /// Evidence completeness specifically for the winning best-hot repetition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_hot_status: Option<EvidenceStatus>,
    /// Exact work counts from [`Self::best_hot_run_idx`] (never substituted from
    /// another repetition or cold run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_hot_counts: Option<WorkCounts>,
    /// Median across warm repetitions for each observed scalar v1 counter.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub median_counts: BTreeMap<String, f64>,
    /// Arithmetic mean across warm repetitions for each observed scalar v1 counter.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mean_counts: BTreeMap<String, f64>,
}

/// Warm repetitions (`2..=N`) and their declared reductions for one query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmQueryWorkGroup {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Individual warm repetitions ordered by ascending `run_idx`.
    pub repetitions: Vec<WarmRepetitionRow>,
    /// Declared reductions computed over `repetitions`.
    pub reductions: WarmReductions,
}

/// Family 1: process residency and allocator arena statistics.
///
/// Enforces structurally that a current committed-byte snapshot cannot be
/// stored as cumulative arena commitment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessResidencyFamily {
    /// Completeness status for this measurement family.
    pub status: EvidenceStatus,
    /// Source provenance (for example `mimalloc mi_process_info`).
    pub source_provenance: String,
    /// Process peak resident set size (high-water mark) in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_bytes: Option<u64>,
    /// Process current resident set size in bytes at snapshot time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_rss_bytes: Option<u64>,
    /// Allocator peak committed bytes across the measurement scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_committed_bytes: Option<u64>,
    /// Allocator current committed bytes snapshot (distinct from cumulative).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_committed_bytes: Option<u64>,
    /// Cumulative arena commitment bytes from an equivalent-scope allocator
    /// statistic. Remains `None` unless that cumulative statistic is exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative_committed_bytes: Option<u64>,
    /// Explanation when `cumulative_committed_bytes` is unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative_committed_note: Option<String>,
}

impl ProcessResidencyFamily {
    /// Builds Family 1 from distinct process residency and allocator inputs.
    ///
    /// Never populates `cumulative_committed_bytes` from
    /// `current_committed_bytes` or `peak_committed_bytes`.
    #[must_use]
    pub fn from_measurements(
        source_provenance: impl Into<String>,
        peak_rss_bytes: Option<u64>,
        current_rss_bytes: Option<u64>,
        peak_committed_bytes: Option<u64>,
        current_committed_bytes: Option<u64>,
        cumulative_committed_bytes: Option<u64>,
    ) -> Self {
        let has_any = peak_rss_bytes.is_some()
            || current_rss_bytes.is_some()
            || peak_committed_bytes.is_some()
            || current_committed_bytes.is_some()
            || cumulative_committed_bytes.is_some();
        let status = if !has_any {
            EvidenceStatus::Unavailable
        } else if peak_rss_bytes.is_some()
            && peak_committed_bytes.is_some()
            && cumulative_committed_bytes.is_some()
        {
            EvidenceStatus::Complete
        } else {
            EvidenceStatus::Partial
        };
        let cumulative_committed_note = if cumulative_committed_bytes.is_none() {
            Some(CUMULATIVE_COMMITTED_UNAVAILABLE_NOTE.to_owned())
        } else {
            None
        };
        Self {
            status,
            source_provenance: source_provenance.into(),
            peak_rss_bytes,
            current_rss_bytes,
            peak_committed_bytes,
            current_committed_bytes,
            cumulative_committed_bytes,
            cumulative_committed_note,
        }
    }
}

/// Family 2: governed resource reservation peaks, retained balances, and
/// explicit shutdown settlement verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernedResourcesFamily {
    /// Completeness status for governed resource accounting.
    pub status: EvidenceStatus,
    /// Source provenance (for example `memory pool & shutdown settlement`).
    pub source_provenance: String,
    /// Peak governed reservation bytes observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation_peak_bytes: Option<u64>,
    /// Retained governed balance in bytes at end of query phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_balance_bytes: Option<u64>,
    /// Residual governed balance observed after explicit shutdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_settled_bytes: Option<u64>,
    /// `Some(true)` iff `shutdown_settled_bytes == Some(0)`, `Some(false)` when
    /// non-zero, and `None` when settlement was not observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_verified_zero: Option<bool>,
    /// Optional detail or unavailability reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl GovernedResourcesFamily {
    /// Returns an explicitly unavailable governed-resources entry.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: EvidenceStatus::Unavailable,
            source_provenance: "governed memory pool (not collected)".to_owned(),
            reservation_peak_bytes: None,
            retained_balance_bytes: None,
            shutdown_settled_bytes: None,
            shutdown_verified_zero: None,
            detail: Some(reason.into()),
        }
    }

    /// Builds Family 2 from observed reservation, balance, and shutdown fields.
    #[must_use]
    pub fn from_measurements(
        source_provenance: impl Into<String>,
        reservation_peak_bytes: Option<u64>,
        retained_balance_bytes: Option<u64>,
        shutdown_settled_bytes: Option<u64>,
        detail: Option<String>,
    ) -> Self {
        let shutdown_verified_zero = shutdown_settled_bytes.map(|b| b == 0);
        let status = match (
            reservation_peak_bytes,
            retained_balance_bytes,
            shutdown_settled_bytes,
        ) {
            (None, None, None) => EvidenceStatus::Unavailable,
            (Some(_), Some(_), Some(_)) => EvidenceStatus::Complete,
            _ => EvidenceStatus::Partial,
        };
        Self {
            status,
            source_provenance: source_provenance.into(),
            reservation_peak_bytes,
            retained_balance_bytes,
            shutdown_settled_bytes,
            shutdown_verified_zero,
            detail,
        }
    }
}

/// Family 3: exact process-wide requested allocations (`CountingMiMalloc`
/// window collector).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactRequestedAllocationsFamily {
    /// Completeness status (`Unavailable` when uncollected).
    pub status: EvidenceStatus,
    /// Attribution scope (`"process_wide"` when collected; never per-query).
    pub attribution: String,
    /// Source provenance label.
    pub source_provenance: String,
    /// Successful allocation/resize call count in the measurement window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successful_calls: Option<u64>,
    /// Total requested bytes across successful allocations/resizes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_bytes: Option<u64>,
    /// Continuous process-wide live balance in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_balance_bytes: Option<u64>,
    /// Peak process-wide live balance in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_live_bytes: Option<u64>,
    /// Whether the collector reported a valid (non-overflowed) snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    /// Whether counter overflow occurred during collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow: Option<bool>,
    /// Reason this family is unavailable or invalid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl ExactRequestedAllocationsFamily {
    /// Builds an explicitly unavailable Family 3 record with all numeric fields
    /// cleared to `None`.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: EvidenceStatus::Unavailable,
            attribution: "process_wide".to_owned(),
            source_provenance: "exact requested-allocation collector (not collected)".to_owned(),
            successful_calls: None,
            requested_bytes: None,
            live_balance_bytes: None,
            peak_live_bytes: None,
            valid: None,
            overflow: None,
            unavailable_reason: Some(reason.into()),
        }
    }

    /// Builds Family 3 from a collected process-wide allocation window snapshot.
    ///
    /// Invalid or overflowed snapshots stay [`EvidenceStatus::Partial`] and
    /// preserve their error flag rather than claiming [`EvidenceStatus::Complete`].
    #[must_use]
    pub fn from_snapshot(
        source_provenance: impl Into<String>,
        successful_calls: Option<u64>,
        requested_bytes: Option<u64>,
        live_balance_bytes: Option<u64>,
        peak_live_bytes: Option<u64>,
        valid: bool,
        overflow: bool,
    ) -> Self {
        let all_present = successful_calls.is_some()
            && requested_bytes.is_some()
            && live_balance_bytes.is_some()
            && peak_live_bytes.is_some();
        let (status, unavailable_reason) = if overflow || !valid {
            (
                EvidenceStatus::Partial,
                Some(
                    "allocation collector reported overflow or invalid window snapshot".to_owned(),
                ),
            )
        } else if all_present {
            (EvidenceStatus::Complete, None)
        } else {
            (
                EvidenceStatus::Partial,
                Some("one or more exact allocation fields omitted".to_owned()),
            )
        };
        Self {
            status,
            attribution: "process_wide".to_owned(),
            source_provenance: source_provenance.into(),
            successful_calls,
            requested_bytes,
            live_balance_bytes,
            peak_live_bytes,
            valid: Some(valid),
            overflow: Some(overflow),
            unavailable_reason,
        }
    }
}

/// Family 4: sampled heap profile (attribution summary only, never used for
/// exact byte counts or acceptance parity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SampledHeapFamily {
    /// Completeness status for sampled heap capture.
    pub status: EvidenceStatus,
    /// Fixed acceptance usage label: `"attribution_only"`.
    pub usage: String,
    /// Source provenance label.
    pub source_provenance: String,
    /// Path or label of the sampled heap profile artifact, when captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_artifact: Option<String>,
    /// Concise attribution summary (never an exact byte total).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution_summary: Option<String>,
    /// Number of stack samples collected, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_count: Option<u64>,
    /// Top sampled allocation sites for qualitative attribution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_sites: Vec<String>,
}

impl SampledHeapFamily {
    /// Builds an unavailable sampled-heap attribution record.
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: EvidenceStatus::Unavailable,
            usage: "attribution_only".to_owned(),
            source_provenance: "sampled heap profiler (not enabled)".to_owned(),
            profile_artifact: None,
            attribution_summary: Some(reason.into()),
            sample_count: None,
            top_sites: Vec::new(),
        }
    }

    /// Builds an attribution-only sampled-heap record from captured metadata.
    #[must_use]
    pub fn captured(
        source_provenance: impl Into<String>,
        profile_artifact: Option<String>,
        attribution_summary: impl Into<String>,
        sample_count: Option<u64>,
        top_sites: Vec<String>,
    ) -> Self {
        Self {
            status: EvidenceStatus::Complete,
            usage: "attribution_only".to_owned(),
            source_provenance: source_provenance.into(),
            profile_artifact,
            attribution_summary: Some(attribution_summary.into()),
            sample_count,
            top_sites,
        }
    }
}

/// The four independent memory measurement families.
///
/// Intentionally carries no combined/summed total field because each family
/// measures a distinct scope and cannot be added to or substituted for another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FourMemoryFamiliesReport {
    /// Family 1: process residency and allocator arena statistics.
    pub process_residency_and_arenas: ProcessResidencyFamily,
    /// Family 2: governed resource reservation peaks, balances, and shutdown settlement.
    pub governed_resources: GovernedResourcesFamily,
    /// Family 3: exact process-wide requested allocations.
    pub exact_requested_allocations: ExactRequestedAllocationsFamily,
    /// Family 4: sampled heap (attribution only).
    pub sampled_heap: SampledHeapFamily,
}

/// Timeout for loopback benchmark telemetry requests.
const BENCH_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Runtime memory telemetry collected around the ClickBench query phase.
#[derive(Debug, Default)]
pub struct RuntimeMemoryCapture {
    /// Final `/benchmark/snapshot` fetched right before server shutdown.
    pub snapshot: Option<BenchmarkSnapshot>,
    /// Closed exact requested-allocation window snapshot or failure reason.
    pub allocation_window: Option<Result<AllocationWindowSnapshot, String>>,
    /// Whether heap sampling was requested for this run.
    pub heap_enabled: bool,
    /// Optional profile note recorded by the CPU/heap profilers.
    pub profile_note: Option<ProfileNote>,
}

/// Opens the server's process-wide exact allocation window over loopback.
///
/// # Errors
///
/// Returns an error if the loopback request fails or the server rejects window
/// creation (for example, non-`bench` build or an already-active window).
pub async fn open_allocation_window() -> Result<(), String> {
    let url = format!("http://127.0.0.1:{}{ALLOC_PATH}", metrics_port());
    let client = reqwest::Client::builder()
        .timeout(BENCH_HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("build allocation window client: {error}"))?;
    let resp = client
        .post(&url)
        .send()
        .await
        .map_err(|error| format!("open allocation window at {url}: {error}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "open allocation window at {url} returned HTTP {}",
            resp.status()
        ));
    }
    Ok(())
}

/// Closes the server's active exact allocation window and returns its snapshot.
///
/// # Errors
///
/// Returns an error if the loopback request fails, the server returns a
/// non-success HTTP status, or the snapshot body cannot be deserialized.
pub async fn close_allocation_window() -> Result<AllocationWindowSnapshot, String> {
    let url = format!("http://127.0.0.1:{}{ALLOC_CLOSE_PATH}", metrics_port());
    let client = reqwest::Client::builder()
        .timeout(BENCH_HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("build allocation window client: {error}"))?;
    let resp = client
        .post(&url)
        .send()
        .await
        .map_err(|error| format!("close allocation window at {url}: {error}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "close allocation window at {url} returned HTTP {}",
            resp.status()
        ));
    }
    resp.json::<AllocationWindowSnapshot>()
        .await
        .map_err(|error| format!("decode allocation window snapshot from {url}: {error}"))
}

/// Collects end-of-query-phase exact allocation window and benchmark snapshot
/// from the running `server` before shutdown.
pub async fn finalize_runtime_memory_capture(
    server: &LocalServer,
    alloc_open: Option<Result<(), String>>,
    heap_enabled: bool,
    profile_note: ProfileNote,
) -> RuntimeMemoryCapture {
    let allocation_window = match alloc_open {
        Some(Ok(())) => Some(close_allocation_window().await),
        Some(Err(reason)) => Some(Err(reason)),
        None => None,
    };
    let snapshot = server.timings().await.ok();
    RuntimeMemoryCapture {
        snapshot,
        allocation_window,
        heap_enabled,
        profile_note: Some(profile_note),
    }
}

/// Parsed Oracle shutdown settlement evidence from `server.log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownSettlementObservation {
    /// Residual governed bytes reported at shutdown (`Some(0)` only on explicit
    /// positive zero-byte confirmation).
    pub settled_bytes: Option<u64>,
    /// Snapshot of mimalloc `allocator_committed_bytes` logged during clean
    /// settlement, if present.
    pub allocator_committed_bytes: Option<u64>,
    /// Snapshot of `root_reserved_bytes` logged during clean settlement, if present.
    pub root_reserved_bytes: Option<u64>,
    /// Human-readable source detail describing the matched shutdown log line.
    pub detail: String,
}

/// Parses a `u64` field named `key` from a JSON log object or plain `fmt` line.
fn extract_log_u64(line: &str, key: &str) -> Option<u64> {
    if line.trim_start().starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
    {
        let fields = val.get("fields").and_then(serde_json::Value::as_object);
        if let Some(v) = fields
            .and_then(|f| f.get(key))
            .or_else(|| val.get(key))
            .and_then(serde_json::Value::as_u64)
        {
            return Some(v);
        }
    }
    for sep in ['=', ':'] {
        let needle = format!("{key}{sep}");
        let mut rest = line;
        while let Some(pos) = rest.find(&needle) {
            let valid_prefix = pos == 0
                || !rest.as_bytes()[pos - 1].is_ascii_alphanumeric()
                    && rest.as_bytes()[pos - 1] != b'_';
            let after = rest[pos + needle.len()..].trim_start();
            if valid_prefix {
                let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
                if let Ok(parsed) = digits.parse::<u64>() {
                    return Some(parsed);
                }
            }
            rest = &rest[pos + needle.len()..];
        }
    }
    None
}

/// Extracts the latest explicit Oracle shutdown settlement observation from
/// `server_log_text`, returning `None` when no settlement record was logged.
///
/// Absence of warnings never produces `Some(0)`; only an explicit
/// `"Oracle shutdown settlement released every byte"` line with
/// `remaining_bytes = 0` reports verified zero.
#[must_use]
pub fn parse_shutdown_settlement_log(
    server_log_text: &str,
) -> Option<ShutdownSettlementObservation> {
    let mut latest: Option<ShutdownSettlementObservation> = None;
    for line in server_log_text.lines() {
        if line.contains("Oracle shutdown settlement released every byte") {
            let remaining = extract_log_u64(line, "remaining_bytes");
            let committed = extract_log_u64(line, "allocator_committed_bytes");
            let root_reserved = extract_log_u64(line, "root_reserved_bytes");
            let detail = if remaining == Some(0) {
                "server.log confirmed explicit 0 B shutdown settlement".to_owned()
            } else {
                "server.log emitted clean settlement line without parseable remaining_bytes=0"
                    .to_owned()
            };
            latest = Some(ShutdownSettlementObservation {
                settled_bytes: remaining,
                allocator_committed_bytes: committed,
                root_reserved_bytes: root_reserved,
                detail,
            });
        } else if line.contains("Oracle shutdown settlement retained bytes") {
            let after_slice = line
                .split_once("after=")
                .or_else(|| line.split_once("\"after\""))
                .map_or(line, |(_, tail)| tail);
            let root = extract_log_u64(after_slice, "root_reserved_bytes");
            let cached = extract_log_u64(after_slice, "cached_bytes");
            let pinned = extract_log_u64(after_slice, "pinned_bytes");
            let committed = extract_log_u64(after_slice, "allocator_committed_bytes");
            let settled_bytes = match (root, cached, pinned, committed) {
                (Some(r), Some(c), Some(p), Some(a)) => {
                    Some(r.saturating_add(c).saturating_add(p).saturating_add(a))
                }
                _ => extract_log_u64(line, "remaining_bytes"),
            };
            let detail = match settled_bytes {
                Some(b) => format!("server.log reported shutdown settlement residual ({b} B)"),
                None => "server.log reported shutdown settlement residual (byte count unparsed)"
                    .to_owned(),
            };
            latest = Some(ShutdownSettlementObservation {
                settled_bytes,
                allocator_committed_bytes: committed,
                root_reserved_bytes: root,
                detail,
            });
        } else if line.contains("Oracle shutdown retained admission, resource, or peer state") {
            let reserved = extract_log_u64(line, "reserved_memory_bytes");
            let detail = match reserved {
                Some(b) => format!("server.log reported fatal shutdown residual ({b} B reserved)"),
                None => "server.log reported fatal shutdown residual state".to_owned(),
            };
            // Never report `Some(0)` settled bytes on a fatal shutdown residual
            // (e.g. retained peers or admissions with 0 B reserved), so
            // `shutdown_settled_zero_verified` stays false.
            latest = Some(ShutdownSettlementObservation {
                settled_bytes: reserved.filter(|&b| b > 0),
                allocator_committed_bytes: None,
                root_reserved_bytes: reserved,
                detail,
            });
        }
    }
    latest
}

/// Looks up `(current_value, peak_value)` in bytes for a
/// `bifrost_oracle_local_bytes{kind="<kind>"}` gauge series in `snapshot`.
fn gauge_bytes(snapshot: &BenchmarkSnapshot, kind: &str) -> Option<(u64, u64)> {
    let series = snapshot
        .metrics
        .iter()
        .find(|m| m.matches("bifrost_oracle_local_bytes", &[("kind", kind)]))?;
    let MetricValue::Gauge { value, peak } = series.value else {
        return None;
    };
    let to_u64 = |v: f64| {
        if !v.is_finite() || v < 0.0 {
            None
        } else {
            num_traits::ToPrimitive::to_u64(&v.round()).or(Some(u64::MAX))
        }
    };
    Some((to_u64(value)?, to_u64(peak)?))
}

impl FourMemoryFamiliesReport {
    /// Builds the default report for a ClickBench run that captured RSS via
    /// settled work diagnostics without cumulative arena stats, governed
    /// settlement telemetry, or exact requested-allocation snapshots.
    #[must_use]
    pub fn from_work_diagnostics(report: &WorkDiagnosticsReport) -> Self {
        Self::from_runtime_evidence(report, &[], None, None)
    }

    /// Populates all four independent memory families from real runtime
    /// evidence captured during a ClickBench run without fabricating missing
    /// fields or substituting current committed snapshots for cumulative
    /// commitment.
    #[must_use]
    pub fn from_runtime_evidence(
        report: &WorkDiagnosticsReport,
        timings: &[QueryTiming],
        capture: Option<&RuntimeMemoryCapture>,
        server_log_text: Option<&str>,
    ) -> Self {
        let mut current_rss: Option<u64> = None;
        let mut peak_rss: Option<u64> = None;
        for rep in &report.repetitions {
            if let Some(curr) = rep.counts.current_rss_bytes {
                current_rss = Some(curr);
                peak_rss = Some(peak_rss.map_or(curr, |prev| prev.max(curr)));
            }
            if let Some(peak) = rep.counts.peak_rss_bytes {
                peak_rss = Some(peak_rss.map_or(peak, |prev| prev.max(peak)));
            }
        }
        for timing in timings {
            if let Some(rss) = &timing.rss {
                if let Some(curr) = rss.current_rss_bytes {
                    current_rss = Some(curr);
                    peak_rss = Some(peak_rss.map_or(curr, |prev| prev.max(curr)));
                }
                if let Some(peak) = rss.peak_rss_bytes {
                    peak_rss = Some(peak_rss.map_or(peak, |prev| prev.max(peak)));
                }
            }
        }

        let snapshot = capture.and_then(|c| c.snapshot.as_ref());
        let settlement = server_log_text.and_then(parse_shutdown_settlement_log);

        let snap_committed = snapshot.and_then(|s| gauge_bytes(s, "allocator_committed"));
        let current_committed = snap_committed.map(|(curr, _)| curr).or_else(|| {
            settlement
                .as_ref()
                .and_then(|s| s.allocator_committed_bytes)
        });
        let peak_committed = snap_committed.map(|(_, peak)| peak);
        let f1_prov = if snap_committed.is_some() {
            "mimalloc mi_process_info + /benchmark/snapshot allocator_committed"
        } else {
            "mimalloc mi_process_info (settled work diagnostics)"
        };

        let reservation_peak = snapshot
            .and_then(|s| gauge_bytes(s, "root_reserved").or_else(|| gauge_bytes(s, "memory_used")))
            .map(|(_, peak)| peak)
            .or_else(|| settlement.as_ref().and_then(|s| s.root_reserved_bytes));
        let retained_balance = snapshot.and_then(|s| {
            let parts = ["query_used", "parked", "cached", "pinned"]
                .into_iter()
                .filter_map(|k| gauge_bytes(s, k).map(|(curr, _)| curr))
                .collect::<Vec<_>>();
            if parts.is_empty() {
                gauge_bytes(s, "memory_used").map(|(curr, _)| curr)
            } else {
                Some(parts.into_iter().fold(0_u64, u64::saturating_add))
            }
        });
        let shutdown_settled = settlement.as_ref().and_then(|s| s.settled_bytes);
        let f2_detail = settlement.as_ref().map(|s| s.detail.clone()).or_else(|| {
            Some("no explicit shutdown settlement line observed in server.log".to_owned())
        });
        let f2 = match (reservation_peak, retained_balance, shutdown_settled) {
            (None, None, None) if settlement.is_none() => GovernedResourcesFamily::unavailable(
                "governed resource gauges and shutdown settlement not observed",
            ),
            _ => GovernedResourcesFamily::from_measurements(
                "bifrost_oracle_local_bytes + server.log shutdown settlement",
                reservation_peak,
                retained_balance,
                shutdown_settled,
                f2_detail,
            ),
        };

        let f3 = match capture.and_then(|c| c.allocation_window.as_ref()) {
            Some(Ok(win)) => ExactRequestedAllocationsFamily::from_snapshot(
                "CountingMiMalloc (/benchmark/allocations)",
                Some(
                    win.alloc_calls
                        .saturating_add(win.alloc_zeroed_calls)
                        .saturating_add(win.realloc_calls),
                ),
                Some(win.requested_bytes),
                Some(win.end_live_bytes),
                Some(win.peak_live_bytes),
                win.valid && win.underflow_calls == 0,
                win.overflow,
            ),
            Some(Err(reason)) => ExactRequestedAllocationsFamily::unavailable(reason.clone()),
            None => ExactRequestedAllocationsFamily::unavailable(EXACT_ALLOC_UNAVAILABLE_REASON),
        };

        let f4 = match capture {
            Some(cap) => {
                let artifact = cap.profile_note.as_ref().and_then(|note| {
                    note.captures
                        .iter()
                        .find(|p| p.contains("heap-server-"))
                        .or_else(|| {
                            note.captures.iter().find(|p| {
                                p.ends_with(".pb.gz")
                                    || Path::new(p)
                                        .extension()
                                        .is_some_and(|ext| ext.eq_ignore_ascii_case("pb"))
                            })
                        })
                        .cloned()
                });
                if let Some(path) = artifact {
                    SampledHeapFamily::captured(
                        "wyrd-benchmark heap sampler (/benchmark/heap)",
                        Some(path),
                        "sampled heap profile captured (attribution only; never used for exact byte parity)",
                        None,
                        Vec::new(),
                    )
                } else if cap.heap_enabled {
                    let reason = cap
                        .profile_note
                        .as_ref()
                        .filter(|n| !n.notes.is_empty())
                        .map_or_else(
                            || {
                                "heap sampling enabled but no server heap profile was captured"
                                    .to_owned()
                            },
                            |n| n.notes.join("; "),
                        );
                    SampledHeapFamily::unavailable(reason)
                } else {
                    SampledHeapFamily::unavailable("heap sampling not requested for this run")
                }
            }
            None => SampledHeapFamily::unavailable("heap sampling not attached for this run"),
        };

        Self {
            process_residency_and_arenas: ProcessResidencyFamily::from_measurements(
                f1_prov,
                peak_rss,
                current_rss,
                peak_committed,
                current_committed,
                None,
            ),
            governed_resources: f2,
            exact_requested_allocations: f3,
            sampled_heap: f4,
        }
    }
}

/// Phase compared in a [`QueryWorkDelta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkPhase {
    /// Cold repetition (repetition 1 / `run_idx == 0`).
    Cold,
    /// Winning warm repetition (`best_hot`, tie-broken toward repetition 2).
    WarmBestHot,
}

impl WorkPhase {
    /// Canonical lowercase label for Markdown output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cold => "cold",
            Self::WarmBestHot => "warm_best_hot",
        }
    }
}

/// Exact comparison of one counter between a matched control and candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterDelta {
    /// Control value (`None` when missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<u64>,
    /// Candidate value (`None` when missing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<u64>,
    /// Exact signed difference `candidate - control`, computed only when both
    /// sides are `Some(_)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<i128>,
    /// Ratio `candidate / control`, computed only when both are `Some(_)` and
    /// `control > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
}

impl CounterDelta {
    /// Computes the exact delta between optional control and candidate values
    /// without coercing missing observations to `0`.
    #[must_use]
    pub fn between(control: Option<u64>, candidate: Option<u64>) -> Self {
        let (delta, ratio) = match (control, candidate) {
            (Some(c), Some(n)) => {
                let d = i128::from(n) - i128::from(c);
                let r = (c > 0).then(|| n as f64 / c as f64);
                (Some(d), r)
            }
            _ => (None, None),
        };
        Self {
            control,
            candidate,
            delta,
            ratio,
        }
    }
}

/// Per-query, per-phase work deltas against a matched diagnostic control.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryWorkDelta {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Compared phase (`Cold` or `WarmBestHot`).
    pub phase: WorkPhase,
    /// Matched control repetition index, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_run_idx: Option<usize>,
    /// Candidate repetition index, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_run_idx: Option<usize>,
    /// Control evidence status.
    pub control_status: EvidenceStatus,
    /// Candidate evidence status.
    pub candidate_status: EvidenceStatus,
    /// Combined delta completeness status.
    pub completeness: EvidenceStatus,
    /// Counter deltas keyed by canonical v1 or dotted v2 counter name.
    pub counters: BTreeMap<String, CounterDelta>,
}

/// Provenance compatibility verdict between a candidate and control artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlCompatibility {
    /// Workload, partition count, query subset, repetition count, layout mode,
    /// and dataset row count (when recorded) match.
    Compatible,
    /// One or more execution provenance fields differ; deltas are withheld.
    Incompatible {
        /// Human-readable mismatch descriptions.
        reasons: Vec<String>,
    },
    /// At least one artifact lacked execution provenance; deltas are withheld.
    Unverified {
        /// Explanation naming which artifact lacked provenance.
        reason: String,
    },
}

/// Validates that `candidate` and `control` executed equivalent workloads
/// before permitting numeric work-delta comparisons.
#[must_use]
pub fn validate_control_provenance(
    candidate: &WorkDiagnosticsReport,
    control: &WorkDiagnosticsReport,
) -> ControlCompatibility {
    let (Some(cand), Some(ctrl)) = (
        candidate.execution_provenance.as_ref(),
        control.execution_provenance.as_ref(),
    ) else {
        let missing = match (
            candidate.execution_provenance.is_some(),
            control.execution_provenance.is_some(),
        ) {
            (false, false) => "both candidate and control lack execution_provenance",
            (false, true) => "candidate lacks execution_provenance",
            (true, false) => "control lacks execution_provenance",
            (true, true) => unreachable!(),
        };
        return ControlCompatibility::Unverified {
            reason: missing.to_owned(),
        };
    };

    let mut reasons = Vec::new();
    if cand.workload != ctrl.workload {
        reasons.push(format!(
            "workload mismatch: candidate={} vs control={}",
            cand.workload, ctrl.workload
        ));
    }
    if cand.files != ctrl.files {
        reasons.push(format!(
            "files mismatch: candidate={} vs control={}",
            cand.files, ctrl.files
        ));
    }
    if cand.tuned != ctrl.tuned {
        reasons.push(format!(
            "mode (tuned) mismatch: candidate={} vs control={}",
            cand.tuned, ctrl.tuned
        ));
    }
    if cand.runs != ctrl.runs {
        reasons.push(format!(
            "runs mismatch: candidate={} vs control={}",
            cand.runs, ctrl.runs
        ));
    }
    if cand.queries != ctrl.queries {
        reasons.push(format!(
            "queries mismatch: candidate={:?} vs control={:?}",
            cand.queries, ctrl.queries
        ));
    }
    match (cand.dataset_rows, ctrl.dataset_rows) {
        (Some(c), Some(r)) if c != r => reasons.push(format!(
            "dataset_rows mismatch: candidate={c} vs control={r}"
        )),
        (Some(_), None) | (None, Some(_)) => reasons.push(format!(
            "dataset_rows mismatch: candidate={:?} vs control={:?}",
            cand.dataset_rows, ctrl.dataset_rows
        )),
        _ => {}
    }
    if reasons.is_empty() {
        ControlCompatibility::Compatible
    } else {
        ControlCompatibility::Incompatible { reasons }
    }
}

/// Work-delta report comparing a candidate against a matched control artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkDeltaReport {
    /// Provenance label for the matched control artifact.
    pub control_provenance: String,
    /// Provenance label for the candidate artifact.
    pub candidate_provenance: String,
    /// Control provenance compatibility check result.
    pub compatibility: ControlCompatibility,
    /// Per-query cold and warm-best-hot deltas ordered by `(query_id, phase)`.
    /// Empty whenever `compatibility` is not [`ControlCompatibility::Compatible`].
    pub deltas: Vec<QueryWorkDelta>,
}

/// Combined ClickBench work and four-family memory report artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClickBenchWorkAndMemoryReport {
    /// Schema version ([`WORK_AND_MEMORY_REPORT_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Source provenance and capture metadata.
    pub provenance: ReportProvenance,
    /// Repetition completeness summary.
    pub completeness: CompletenessSummary,
    /// Cold work rows (repetition 1 individually per query).
    pub cold: Vec<ColdQueryWorkRow>,
    /// Warm work groups (repetitions 2..=N individually plus declared reductions).
    pub warm: Vec<WarmQueryWorkGroup>,
    /// Four independent memory measurement families.
    pub memory_families: FourMemoryFamiliesReport,
    /// Optional work deltas against a matched diagnostic control artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_deltas: Option<WorkDeltaReport>,
}

/// Selects the winning warm repetition (`run_idx >= 1`) with minimum latency,
/// breaking ties deterministically in favor of the earliest repetition
/// (repetition 2 / `run_idx == 1` wins over later equal latencies).
#[must_use]
pub fn select_best_hot_rep(run_secs: &[Option<f64>]) -> Option<(usize, f64)> {
    run_secs
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(idx, &opt)| opt.map(|secs| (idx, secs)))
        .min_by(|(idx_a, secs_a), (idx_b, secs_b)| {
            secs_a.total_cmp(secs_b).then_with(|| idx_a.cmp(idx_b))
        })
}

/// Computes the standard median of a slice of finite values (average of the
/// two middle elements for even length); returns `None` for empty input.
#[must_use]
pub fn compute_median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some(f64::midpoint(sorted[mid - 1], sorted[mid]))
    }
}

/// Computes the arithmetic mean of `values`; returns `None` for empty input.
#[must_use]
pub fn compute_mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

/// Computes aggregate [`EvidenceStatus`] across a group of warm repetitions.
fn aggregate_status(statuses: &[EvidenceStatus]) -> EvidenceStatus {
    if statuses.is_empty() {
        return EvidenceStatus::Unavailable;
    }
    if statuses.iter().all(|&s| s == EvidenceStatus::Complete) {
        return EvidenceStatus::Complete;
    }
    if statuses.iter().all(|&s| s == EvidenceStatus::NotApplicable) {
        return EvidenceStatus::NotApplicable;
    }
    if statuses.iter().all(|&s| {
        matches!(
            s,
            EvidenceStatus::Unavailable | EvidenceStatus::NotApplicable
        )
    }) {
        return EvidenceStatus::Unavailable;
    }
    EvidenceStatus::Partial
}

/// Combines control and candidate completeness for a delta comparison.
const fn combine_delta_status(
    control: EvidenceStatus,
    candidate: EvidenceStatus,
) -> EvidenceStatus {
    match (control, candidate) {
        (EvidenceStatus::Complete, EvidenceStatus::Complete) => EvidenceStatus::Complete,
        (EvidenceStatus::NotApplicable, _) | (_, EvidenceStatus::NotApplicable) => {
            EvidenceStatus::NotApplicable
        }
        (EvidenceStatus::Unavailable, _) | (_, EvidenceStatus::Unavailable) => {
            EvidenceStatus::Unavailable
        }
        _ => EvidenceStatus::Partial,
    }
}

/// Extracts all 21 scalar v1 producer counters as `(key, Option<u64>)` pairs.
fn scalar_v1_counters(counts: &WorkCounts) -> [(&'static str, Option<u64>); 21] {
    [
        ("prepared_tiles_consumed", counts.prepared_tiles_consumed),
        ("generic_decode_spans", counts.generic_decode_spans),
        ("code_domain_rows", counts.code_domain_rows),
        (
            "deferred_materializations",
            counts.deferred_materializations,
        ),
        (
            "full_string_fallback_rows",
            counts.full_string_fallback_rows,
        ),
        (
            "fused_distinct_rider_rows",
            counts.fused_distinct_rider_rows,
        ),
        ("two_pass_admitted_keys", counts.two_pass_admitted_keys),
        ("two_pass_eliminated_rows", counts.two_pass_eliminated_rows),
        ("two_pass_declined", counts.two_pass_declined),
        (
            "topk_payload_rows_gathered",
            counts.topk_payload_rows_gathered,
        ),
        (
            "unordered_limit_locked_groups",
            counts.unordered_limit_locked_groups,
        ),
        ("scans_built", counts.scans_built),
        ("files_opened", counts.files_opened),
        ("segments_scanned", counts.segments_scanned),
        ("bytes_read", counts.bytes_read),
        ("hashes_computed", counts.hashes_computed),
        ("dict_slices_materialized", counts.dict_slices_materialized),
        ("scan_schedule_ns", counts.scan_schedule_ns),
        ("decode_ns", counts.decode_ns),
        ("ingest_ns", counts.ingest_ns),
        ("merge_ns", counts.merge_ns),
    ]
}

/// Builds a map of all v1 and observed v2 counter names to optional values.
fn counter_map(counts: &WorkCounts) -> BTreeMap<String, Option<u64>> {
    let mut map = BTreeMap::new();
    for (name, val) in scalar_v1_counters(counts) {
        map.insert(name.to_owned(), val);
    }
    if let Some(v2) = &counts.v2 {
        for (name, val) in v2.named_counters() {
            map.insert(name, val);
        }
    }
    map
}

/// Computes `(median_counts, mean_counts)` over warm repetitions for every v1
/// counter that had at least one observed `Some(_)` value.
fn compute_warm_counter_reductions(
    reps: &[WarmRepetitionRow],
) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let mut median_map = BTreeMap::new();
    let mut mean_map = BTreeMap::new();
    if reps.is_empty() {
        return (median_map, mean_map);
    }
    let keys: [&'static str; 21] = scalar_v1_counters(&reps[0].counts).map(|(k, _)| k);
    for (idx, key) in keys.iter().enumerate() {
        let observed: Vec<f64> = reps
            .iter()
            .filter_map(|rep| scalar_v1_counters(&rep.counts)[idx].1.map(|v| v as f64))
            .collect();
        if let Some(med) = compute_median(&observed) {
            median_map.insert((*key).to_owned(), med);
        }
        if let Some(mean) = compute_mean(&observed) {
            mean_map.insert((*key).to_owned(), mean);
        }
    }
    (median_map, mean_map)
}

/// Resolves the latency in ms for `(query_id, run_idx)` from `timings`.
fn timing_latency_ms(timings: &[QueryTiming], query_id: usize, run_idx: usize) -> Option<f64> {
    timings
        .iter()
        .find(|t| t.query_id == query_id)
        .and_then(|t| t.run_secs.get(run_idx).copied().flatten())
        .map(|secs| secs * 1_000.0)
}

/// Builds a [`QueryWorkDelta`] comparing one optional control and candidate repetition.
fn build_phase_delta(
    query_id: usize,
    phase: WorkPhase,
    control_rep: Option<&RepetitionWorkEvidence>,
    candidate_rep: Option<&RepetitionWorkEvidence>,
) -> QueryWorkDelta {
    let control_status = control_rep.map_or(EvidenceStatus::Unavailable, |r| r.status);
    let candidate_status = candidate_rep.map_or(EvidenceStatus::Unavailable, |r| r.status);
    let ctrl_map = control_rep
        .map(|r| counter_map(&r.counts))
        .unwrap_or_default();
    let cand_map = candidate_rep
        .map(|r| counter_map(&r.counts))
        .unwrap_or_default();
    let mut keys: Vec<String> = ctrl_map.keys().chain(cand_map.keys()).cloned().collect();
    keys.sort();
    keys.dedup();
    if keys.is_empty() {
        for (name, _) in scalar_v1_counters(&WorkCounts::default()) {
            keys.push(name.to_owned());
        }
    }
    let mut counters = BTreeMap::new();
    for key in keys {
        let ctrl_val = ctrl_map.get(&key).copied().flatten();
        let cand_val = cand_map.get(&key).copied().flatten();
        counters.insert(key, CounterDelta::between(ctrl_val, cand_val));
    }
    QueryWorkDelta {
        query_id,
        phase,
        control_run_idx: control_rep.map(|r| r.run_idx),
        candidate_run_idx: candidate_rep.map(|r| r.run_idx),
        control_status,
        candidate_status,
        completeness: combine_delta_status(control_status, candidate_status),
        counters,
    }
}

/// Computes cold and warm-best-hot work deltas between `candidate` and a
/// matched diagnostic `control` artifact.
///
/// Validates [`ExecutionProvenance`](super::work_diagnostics::ExecutionProvenance)
/// first and fails closed (returning empty `deltas` with an `Incompatible` or
/// `Unverified` verdict) whenever provenance is missing or mismatched.
///
/// Cold compares repetition 1 (`run_idx == 0`) against repetition 1. Warm
/// compares the candidate's winning warm repetition (tie-broken toward
/// repetition 2) against the control's winning warm repetition when
/// `control_timings` is provided, or against the exact same `run_idx`
/// otherwise. When timings are present for a query and every warm repetition
/// failed, no warm comparison winner is selected.
#[must_use]
pub fn compute_work_deltas(
    candidate: &WorkDiagnosticsReport,
    control: &WorkDiagnosticsReport,
    candidate_timings: &[QueryTiming],
    control_timings: Option<&[QueryTiming]>,
    candidate_provenance: &str,
    control_provenance: &str,
) -> WorkDeltaReport {
    let compatibility = validate_control_provenance(candidate, control);
    if compatibility != ControlCompatibility::Compatible {
        return WorkDeltaReport {
            control_provenance: control_provenance.to_owned(),
            candidate_provenance: candidate_provenance.to_owned(),
            compatibility,
            deltas: Vec::new(),
        };
    }

    let mut query_ids: Vec<usize> = candidate
        .repetitions
        .iter()
        .chain(control.repetitions.iter())
        .map(|r| r.query_id)
        .collect();
    query_ids.sort_unstable();
    query_ids.dedup();

    let mut deltas = Vec::with_capacity(query_ids.len() * 2);
    for query_id in query_ids {
        let cold_ctrl = control.repetition_for_query(query_id, 0);
        let cold_cand = candidate.repetition_for_query(query_id, 0);
        deltas.push(build_phase_delta(
            query_id,
            WorkPhase::Cold,
            cold_ctrl,
            cold_cand,
        ));

        let rep_is_eligible_warm = |rep: &RepetitionWorkEvidence| {
            rep.status != EvidenceStatus::NotApplicable
                && rep
                    .terminal_outcome
                    .is_none_or(|outcome| outcome == TerminalOutcome::Succeeded)
        };
        let select_eligible_best_hot = |report: &WorkDiagnosticsReport,
                                        timing: Option<&QueryTiming>|
         -> Option<usize> {
            if let Some(t) = timing {
                t.run_secs
                    .iter()
                    .enumerate()
                    .skip(1)
                    .filter_map(|(idx, &opt)| {
                        let secs = opt?;
                        let eligible = report
                            .repetition_for_query(query_id, idx)
                            .is_none_or(rep_is_eligible_warm);
                        eligible.then_some((idx, secs))
                    })
                    .min_by(|(idx_a, secs_a), (idx_b, secs_b)| {
                        secs_a.total_cmp(secs_b).then_with(|| idx_a.cmp(idx_b))
                    })
                    .map(|(idx, _)| idx)
            } else {
                report
                    .repetitions
                    .iter()
                    .filter(|r| r.query_id == query_id && r.run_idx >= 1 && rep_is_eligible_warm(r))
                    .map(|r| r.run_idx)
                    .min()
            }
        };

        let cand_timing = candidate_timings.iter().find(|t| t.query_id == query_id);
        let cand_best_idx = select_eligible_best_hot(candidate, cand_timing);
        let ctrl_timing = control_timings.and_then(|ts| ts.iter().find(|t| t.query_id == query_id));
        let ctrl_best_idx = if let Some(t) = ctrl_timing {
            select_eligible_best_hot(control, Some(t))
        } else {
            cand_best_idx.filter(|&idx| {
                control
                    .repetition_for_query(query_id, idx)
                    .is_none_or(rep_is_eligible_warm)
            })
        };

        let cand_all_warm_failed = (cand_timing.is_some() && cand_best_idx.is_none())
            || (cand_timing.is_none()
                && candidate
                    .repetitions
                    .iter()
                    .any(|r| r.query_id == query_id && r.run_idx >= 1)
                && cand_best_idx.is_none());
        let ctrl_all_warm_failed = (ctrl_timing.is_some() && ctrl_best_idx.is_none())
            || (ctrl_timing.is_none()
                && control
                    .repetitions
                    .iter()
                    .any(|r| r.query_id == query_id && r.run_idx >= 1)
                && ctrl_best_idx.is_none());
        if cand_all_warm_failed || ctrl_all_warm_failed {
            continue;
        }

        let warm_ctrl = ctrl_best_idx.and_then(|idx| control.repetition_for_query(query_id, idx));
        let warm_cand = cand_best_idx.and_then(|idx| candidate.repetition_for_query(query_id, idx));
        if warm_ctrl.is_some() || warm_cand.is_some() {
            deltas.push(build_phase_delta(
                query_id,
                WorkPhase::WarmBestHot,
                warm_ctrl,
                warm_cand,
            ));
        }
    }

    WorkDeltaReport {
        control_provenance: control_provenance.to_owned(),
        candidate_provenance: candidate_provenance.to_owned(),
        compatibility,
        deltas,
    }
}

/// Builds a [`ColdQueryWorkRow`] for repetition 1 of `query_id`.
fn build_cold_row(
    query_id: usize,
    rep: Option<&RepetitionWorkEvidence>,
    timings: &[QueryTiming],
    default_provenance: &str,
) -> ColdQueryWorkRow {
    let latency_ms = timing_latency_ms(timings, query_id, 0);
    let Some(rep) = rep else {
        return ColdQueryWorkRow {
            query_id,
            run_idx: 0,
            latency_ms,
            status: EvidenceStatus::Unavailable,
            counts: WorkCounts::default(),
            source_provenance: default_provenance.to_owned(),
            reason: Some("repetition 1 missing from work diagnostics".to_owned()),
        };
    };
    ColdQueryWorkRow {
        query_id,
        run_idx: 0,
        latency_ms,
        status: rep.status,
        counts: rep.counts.clone(),
        source_provenance: rep
            .source_provenance
            .clone()
            .unwrap_or_else(|| default_provenance.to_owned()),
        reason: rep.reason.clone(),
    }
}

/// Builds the warm group (`2..=N` individually plus declared reductions) for `query_id`.
fn build_warm_group(
    query_id: usize,
    warm_reps: &[&RepetitionWorkEvidence],
    timings: &[QueryTiming],
    default_provenance: &str,
) -> WarmQueryWorkGroup {
    let mut rows: Vec<WarmRepetitionRow> = warm_reps
        .iter()
        .map(|rep| WarmRepetitionRow {
            query_id,
            run_idx: rep.run_idx,
            latency_ms: timing_latency_ms(timings, query_id, rep.run_idx),
            status: rep.status,
            counts: rep.counts.clone(),
            source_provenance: rep
                .source_provenance
                .clone()
                .unwrap_or_else(|| default_provenance.to_owned()),
            reason: rep.reason.clone(),
        })
        .collect();
    rows.sort_by_key(|r| r.run_idx);

    let timing_best = timings
        .iter()
        .find(|t| t.query_id == query_id)
        .and_then(|t| select_best_hot_rep(&t.run_secs));
    let succeeding_ms: Vec<f64> = timings
        .iter()
        .find(|t| t.query_id == query_id)
        .map(|t| {
            t.run_secs
                .iter()
                .skip(1)
                .filter_map(|opt| opt.map(|s| s * 1_000.0))
                .collect()
        })
        .unwrap_or_default();

    let (best_hot_run_idx, best_hot_latency_ms) = match timing_best {
        Some((idx, secs)) => (Some(idx), Some(secs * 1_000.0)),
        None => (None, None),
    };
    let best_rep = best_hot_run_idx.and_then(|idx| rows.iter().find(|r| r.run_idx == idx));
    let best_hot_status = best_rep.map(|r| r.status);
    let best_hot_counts = best_rep.map(|r| r.counts.clone());
    let statuses: Vec<EvidenceStatus> = rows.iter().map(|r| r.status).collect();
    let (median_counts, mean_counts) = compute_warm_counter_reductions(&rows);

    WarmQueryWorkGroup {
        query_id,
        repetitions: rows,
        reductions: WarmReductions {
            warm_rep_count: warm_reps.len(),
            succeeded_warm_count: succeeding_ms.len(),
            best_hot_run_idx,
            best_hot_latency_ms,
            median_hot_latency_ms: compute_median(&succeeding_ms),
            mean_hot_latency_ms: compute_mean(&succeeding_ms),
            status: aggregate_status(&statuses),
            best_hot_status,
            best_hot_counts,
            median_counts,
            mean_counts,
        },
    }
}

/// Builds a complete [`ClickBenchWorkAndMemoryReport`] separating Cold
/// (rep 1), Warm (reps 2..=N + declared reductions), four independent memory
/// families, optional matched control deltas, and provenance.
#[must_use]
pub fn build_work_and_memory_report(
    timings: &[QueryTiming],
    diagnostics: &WorkDiagnosticsReport,
    memory_families: FourMemoryFamiliesReport,
    provenance: ReportProvenance,
    control: Option<(&WorkDiagnosticsReport, &str)>,
) -> ClickBenchWorkAndMemoryReport {
    let mut query_ids: Vec<usize> = timings
        .iter()
        .map(|t| t.query_id)
        .chain(diagnostics.repetitions.iter().map(|r| r.query_id))
        .collect();
    query_ids.sort_unstable();
    query_ids.dedup();

    let default_prov = diagnostics
        .source_provenance
        .as_deref()
        .unwrap_or(provenance.candidate_source.as_str());
    let mut cold = Vec::with_capacity(query_ids.len());
    let mut warm = Vec::with_capacity(query_ids.len());
    for query_id in query_ids {
        let cold_rep = diagnostics.repetition_for_query(query_id, 0);
        cold.push(build_cold_row(query_id, cold_rep, timings, default_prov));

        let warm_reps: Vec<&RepetitionWorkEvidence> = diagnostics
            .repetitions
            .iter()
            .filter(|r| r.query_id == query_id && r.run_idx >= 1)
            .collect();
        if !warm_reps.is_empty() {
            warm.push(build_warm_group(
                query_id,
                &warm_reps,
                timings,
                default_prov,
            ));
        }
    }

    let work_deltas = control.map(|(ctrl_report, ctrl_prov)| {
        compute_work_deltas(
            diagnostics,
            ctrl_report,
            timings,
            None,
            default_prov,
            ctrl_prov,
        )
    });

    ClickBenchWorkAndMemoryReport {
        schema_version: WORK_AND_MEMORY_REPORT_SCHEMA_VERSION,
        provenance,
        completeness: CompletenessSummary::from_diagnostics(diagnostics),
        cold,
        warm,
        memory_families,
        work_deltas,
    }
}

/// Writes `report` as pretty-printed JSON to
/// `<profiles_dir>/work_and_memory_report.json`.
///
/// # Errors
///
/// Returns an error if `profiles_dir` cannot be created, serialization fails,
/// or the file cannot be written.
pub fn write_work_and_memory_json(
    profiles_dir: &Path,
    report: &ClickBenchWorkAndMemoryReport,
) -> Result<PathBuf, String> {
    fs::create_dir_all(profiles_dir).map_err(|error| {
        format!(
            "create profiles dir {} for work and memory report: {error}",
            profiles_dir.display()
        )
    })?;
    let path = profiles_dir.join(WORK_AND_MEMORY_REPORT_FILENAME);
    let payload = serde_json::to_string_pretty(report)
        .map_err(|error| format!("serialize {}: {error}", path.display()))?;
    fs::write(&path, payload).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

/// Formats an optional byte count with MiB/GiB readability or `"unavailable"`.
fn fmt_bytes_opt(bytes: Option<u64>) -> String {
    match bytes {
        None => "unavailable".to_owned(),
        Some(0) => "0 B".to_owned(),
        Some(b) if b >= (1 << 30) => format!("{:.2} GiB ({b} B)", b as f64 / (1_u64 << 30) as f64),
        Some(b) if b >= (1 << 20) => format!("{:.2} MiB ({b} B)", b as f64 / (1_u64 << 20) as f64),
        Some(b) => format!("{b} B"),
    }
}

/// Formats an optional counter without coercing `None` to `0`.
fn fmt_opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// Formats an optional latency in ms with one decimal place.
fn fmt_opt_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.1}"))
}

/// Formats an optional nanosecond duration as milliseconds with two decimals.
fn fmt_opt_ns_as_ms(value: Option<u64>) -> String {
    value.map_or_else(
        || "-".to_owned(),
        |ns| format!("{:.2}", ns as f64 / 1_000_000.0),
    )
}

/// Formats an optional signed delta explicitly distinguishing `+`, `-`, `0`,
/// and missing (`-`).
fn fmt_opt_delta(value: Option<i128>) -> String {
    match value {
        None => "-".to_owned(),
        Some(0) => "0".to_owned(),
        Some(d) if d > 0 => format!("+{d}"),
        Some(d) => format!("{d}"),
    }
}

/// Renders the Cold (rep 1) table into `out`.
fn render_cold_table(out: &mut String, cold: &[ColdQueryWorkRow]) {
    let _ = writeln!(out, "\n### Cold Work (Repetition 1)");
    if cold.is_empty() {
        let _ = writeln!(out, "- **Status:** `unavailable` (no cold repetitions)");
        return;
    }
    let _ = writeln!(
        out,
        "\n| Query | Rep | Status | Latency (ms) | Prepared Tiles | Generic Spans | Scans | Files | Segments | Bytes Read | Decode (ms) | Provenance |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );
    for row in cold {
        let c = &row.counts;
        let _ = writeln!(
            out,
            "| Q{:02} | {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.query_id,
            row.run_idx + 1,
            row.status.as_str(),
            fmt_opt_ms(row.latency_ms),
            fmt_opt_u64(c.prepared_tiles_consumed),
            fmt_opt_u64(c.generic_decode_spans),
            fmt_opt_u64(c.scans_built),
            fmt_opt_u64(c.files_opened),
            fmt_opt_u64(c.segments_scanned),
            fmt_opt_u64(c.bytes_read),
            fmt_opt_ns_as_ms(c.decode_ns),
            row.source_provenance,
        );
    }
}

/// Renders the Warm (reps 2..=N individually plus declared reductions) tables.
fn render_warm_tables(out: &mut String, warm: &[WarmQueryWorkGroup]) {
    let _ = writeln!(out, "\n### Warm Work (Repetitions 2..N)");
    if warm.is_empty() {
        let _ = writeln!(out, "- **Status:** `unavailable` (no warm repetitions)");
        return;
    }
    let _ = writeln!(
        out,
        "\n| Query | Rep | Status | Latency (ms) | Prepared Tiles | Generic Spans | Scans | Files | Segments | Bytes Read | Decode (ms) | Provenance |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---|"
    );
    for group in warm {
        for row in &group.repetitions {
            let c = &row.counts;
            let _ = writeln!(
                out,
                "| Q{:02} | {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                row.query_id,
                row.run_idx + 1,
                row.status.as_str(),
                fmt_opt_ms(row.latency_ms),
                fmt_opt_u64(c.prepared_tiles_consumed),
                fmt_opt_u64(c.generic_decode_spans),
                fmt_opt_u64(c.scans_built),
                fmt_opt_u64(c.files_opened),
                fmt_opt_u64(c.segments_scanned),
                fmt_opt_u64(c.bytes_read),
                fmt_opt_ns_as_ms(c.decode_ns),
                row.source_provenance,
            );
        }
    }

    let _ = writeln!(out, "\n#### Warm Reductions");
    let _ = writeln!(
        out,
        "\n| Query | Best Hot Rep | Best Hot (ms) | Median (ms) | Mean (ms) | Status | Best-Hot Tiles | Best-Hot Generic | Best-Hot Scans | Best-Hot Bytes | Best-Hot Decode (ms) |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|"
    );
    for group in warm {
        let r = &group.reductions;
        let best_rep = r
            .best_hot_run_idx
            .map_or_else(|| "-".to_owned(), |idx| (idx + 1).to_string());
        let best_c = r.best_hot_counts.as_ref();
        let _ = writeln!(
            out,
            "| Q{:02} | {} | {} | {} | {} | `{}` | {} | {} | {} | {} | {} |",
            group.query_id,
            best_rep,
            fmt_opt_ms(r.best_hot_latency_ms),
            fmt_opt_ms(r.median_hot_latency_ms),
            fmt_opt_ms(r.mean_hot_latency_ms),
            r.status.as_str(),
            fmt_opt_u64(best_c.and_then(|c| c.prepared_tiles_consumed)),
            fmt_opt_u64(best_c.and_then(|c| c.generic_decode_spans)),
            fmt_opt_u64(best_c.and_then(|c| c.scans_built)),
            fmt_opt_u64(best_c.and_then(|c| c.bytes_read)),
            fmt_opt_ns_as_ms(best_c.and_then(|c| c.decode_ns)),
        );
    }
}

/// Renders the four independent memory measurement families table into `out`.
fn render_memory_families_table(out: &mut String, mem: &FourMemoryFamiliesReport) {
    let f1 = &mem.process_residency_and_arenas;
    let f2 = &mem.governed_resources;
    let f3 = &mem.exact_requested_allocations;
    let f4 = &mem.sampled_heap;

    let _ = writeln!(out, "\n### Memory Measurement Families");
    let _ = writeln!(
        out,
        "\nEach family measures an independent quantity; values are never summed or substituted across families.\n"
    );
    let _ = writeln!(
        out,
        "| Family | Status | Measurements | Scope / Acceptance Use | Source Provenance |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|");

    let f1_detail = format!(
        "peak RSS: {}; peak committed: {}; cumulative committed: {}{}",
        fmt_bytes_opt(f1.peak_rss_bytes),
        fmt_bytes_opt(f1.peak_committed_bytes),
        fmt_bytes_opt(f1.cumulative_committed_bytes),
        f1.current_committed_bytes.map_or_else(String::new, |b| {
            format!(" (current committed snapshot: {})", fmt_bytes_opt(Some(b)))
        }),
    );
    let _ = writeln!(
        out,
        "| Process residency & allocator arenas | `{}` | {} | RSS and commitment parity | {} |",
        f1.status.as_str(),
        f1_detail,
        f1.source_provenance,
    );

    let settlement = match (f2.shutdown_settled_bytes, f2.shutdown_verified_zero) {
        (Some(0), Some(true)) => "0 B (verified zero)".to_owned(),
        (Some(b), _) => format!("{} (non-zero)", fmt_bytes_opt(Some(b))),
        (None, _) => "unavailable".to_owned(),
    };
    let f2_detail = format!(
        "reservation peak: {}; retained balance: {}; shutdown settlement: {}",
        fmt_bytes_opt(f2.reservation_peak_bytes),
        fmt_bytes_opt(f2.retained_balance_bytes),
        settlement,
    );
    let _ = writeln!(
        out,
        "| Governed resources | `{}` | {} | Admission and teardown correctness | {} |",
        f2.status.as_str(),
        f2_detail,
        f2.source_provenance,
    );

    let f3_detail = if f3.status == EvidenceStatus::Unavailable {
        format!(
            "unavailable ({})",
            f3.unavailable_reason
                .as_deref()
                .unwrap_or(EXACT_ALLOC_UNAVAILABLE_REASON)
        )
    } else {
        format!(
            "successful calls: {}; requested bytes: {}; live balance: {}; peak live: {}{}",
            fmt_opt_u64(f3.successful_calls),
            fmt_bytes_opt(f3.requested_bytes),
            fmt_bytes_opt(f3.live_balance_bytes),
            fmt_bytes_opt(f3.peak_live_bytes),
            if f3.overflow == Some(true) {
                " [OVERFLOW / INVALID]"
            } else {
                ""
            },
        )
    };
    let _ = writeln!(
        out,
        "| Exact requested allocations | `{}` | {} | Matched allocation work ({}) | {} |",
        f3.status.as_str(),
        f3_detail,
        f3.attribution,
        f3.source_provenance,
    );

    let f4_detail = f4.attribution_summary.as_deref().unwrap_or("unavailable");
    let _ = writeln!(
        out,
        "| Sampled heap | `{}` | {} | Attribution only | {} |",
        f4.status.as_str(),
        f4_detail,
        f4.source_provenance,
    );
}

/// Renders the optional work-delta table against a matched diagnostic control.
fn render_work_deltas_table(out: &mut String, deltas: &WorkDeltaReport) {
    let _ = writeln!(out, "\n### Work Deltas (vs Matched Control)");
    let _ = writeln!(
        out,
        "- **Control:** `{}` | **Candidate:** `{}`",
        deltas.control_provenance, deltas.candidate_provenance
    );
    match &deltas.compatibility {
        ControlCompatibility::Compatible => {}
        ControlCompatibility::Incompatible { reasons } => {
            let _ = writeln!(
                out,
                "- **Compatibility:** `incompatible` — deltas withheld ({})",
                reasons.join("; ")
            );
            return;
        }
        ControlCompatibility::Unverified { reason } => {
            let _ = writeln!(
                out,
                "- **Compatibility:** `unverified` — deltas withheld ({reason})"
            );
            return;
        }
    }
    if deltas.deltas.is_empty() {
        let _ = writeln!(out, "- No overlapping queries to compare.");
        return;
    }
    let _ = writeln!(
        out,
        "\n| Query | Phase | Status | Δ Prepared Tiles | Δ Generic Spans | Δ Scans | Δ Files | Δ Segments | Δ Bytes Read | Δ Decode (ns) |"
    );
    let _ = writeln!(out, "|---|---|---|---:|---:|---:|---:|---:|---:|---:|");
    for row in &deltas.deltas {
        let delta = |key: &str| fmt_opt_delta(row.counters.get(key).and_then(|c| c.delta));
        let _ = writeln!(
            out,
            "| Q{:02} | `{}` | `{}` | {} | {} | {} | {} | {} | {} | {} |",
            row.query_id,
            row.phase.as_str(),
            row.completeness.as_str(),
            delta("prepared_tiles_consumed"),
            delta("generic_decode_spans"),
            delta("scans_built"),
            delta("files_opened"),
            delta("segments_scanned"),
            delta("bytes_read"),
            delta("decode_ns"),
        );
    }
}

/// Renders the complete work and memory Markdown report sections (Cold, Warm +
/// Reductions, four independent memory families, optional matched control
/// deltas, and explicit evidence completeness & source provenance).
#[must_use]
pub fn render_work_and_memory_markdown(report: &ClickBenchWorkAndMemoryReport) -> String {
    let mut out = String::new();
    render_cold_table(&mut out, &report.cold);
    render_warm_tables(&mut out, &report.warm);
    render_memory_families_table(&mut out, &report.memory_families);
    if let Some(deltas) = &report.work_deltas {
        render_work_deltas_table(&mut out, deltas);
    }
    let _ = writeln!(out, "\n### Evidence Completeness & Source Provenance");
    let _ = writeln!(
        out,
        "- **Candidate source:** `{}` (schema v{}, mode: `{}`)",
        report.provenance.candidate_source,
        report.provenance.work_schema_version,
        report.provenance.capture_mode
    );
    if let Some(ctrl) = &report.provenance.control_source {
        let _ = writeln!(out, "- **Control source:** `{ctrl}`");
    }
    let c = &report.completeness;
    let _ = writeln!(
        out,
        "- **Repetitions:** complete={}, partial={}, unavailable={}, not_applicable={}, unmatched={}",
        c.complete, c.partial, c.unavailable, c.not_applicable, c.unmatched_profile_records
    );
    out
}
