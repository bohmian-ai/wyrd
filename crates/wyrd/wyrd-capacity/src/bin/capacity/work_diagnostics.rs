//! ClickBench CPU diagnostic query-work capture and trace-ID correlation.
//!
//! When ClickBench runs in CPU profile mode (`ProfileMode::Cpu` or
//! `ProfileMode::Both`), the runner opts the launched `wyrd-server` into
//! `WYRD_ORACLE_WORK_DIAGNOSTICS=1`, tags each `(query_id, run_idx)` request
//! with a unique W3C [`TraceContext`] via
//! `wyrd_client::transport::trace::with_caller_trace`, and after server
//! shutdown parses settled `QueryProfile` / `bifrost.oracle.stream` log records
//! from `server.log`.
//!
//! Settled records are joined strictly by `trace_id` (never arrival order),
//! preserving out-of-order and post-response settlements. Missing records,
//! unmatched trace identities, or incomplete remote folds stay explicitly
//! [`EvidenceStatus::Unavailable`] or [`EvidenceStatus::Partial`] with `None`
//! counts — never coerced to `0`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wyrd_spec::trace::TraceContext;

/// Environment variable that opts a launched `wyrd-server` into Oracle
/// query-work diagnostic collection during CPU-profiled ClickBench runs.
pub const ORACLE_WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Current schema version for `work_diagnostics.json`.
pub const WORK_DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;

/// Pinned metric name for `<=1,024`-value prepared tiles consumed by fused
/// scalar execution.
pub const PREPARED_TILES_CONSUMED_KEY: &str = "prepared_tiles_consumed";

/// Pinned metric name for fallback/generic decoded spans on unsupported
/// encodings or old editions.
pub const GENERIC_DECODE_SPANS_KEY: &str = "generic_decode_spans";

/// Pinned metric name for selected rows processed in the dictionary code domain
/// without per-row full-string decoding.
pub const CODE_DOMAIN_ROWS_KEY: &str = "code_domain_rows";

/// Pinned metric name for deferred dictionary-entry materializations (live-code
/// transforms and deferred `MIN`/`MAX` output).
pub const DEFERRED_MATERIALIZATIONS_KEY: &str = "deferred_materializations";

/// Pinned metric name for selected rows that fell back to full-string
/// processing on non-dictionary or ineligible inputs.
pub const FULL_STRING_FALLBACK_ROWS_KEY: &str = "full_string_fallback_rows";

/// Pinned metric name for rows processed by fused `COUNT(DISTINCT)` riders
/// alongside an aggregate scan.
pub const FUSED_DISTINCT_RIDER_ROWS_KEY: &str = "fused_distinct_rider_rows";

/// Pinned metric name for group keys admitted by pass 1 of two-pass Top-K
/// grouped admission.
pub const TWO_PASS_ADMITTED_KEYS_KEY: &str = "two_pass_admitted_keys";

/// Pinned metric name for rows eliminated in pass 2 of two-pass Top-K grouped
/// admission before payload accumulation.
pub const TWO_PASS_ELIMINATED_ROWS_KEY: &str = "two_pass_eliminated_rows";

/// Pinned metric name for two-pass Top-K admission attempts declined because
/// selectivity or key-cardinality criteria were not met.
pub const TWO_PASS_DECLINED_KEY: &str = "two_pass_declined";

/// Pinned metric name for payload rows gathered after ordered Top-K row-index
/// selection.
pub const TOPK_PAYLOAD_ROWS_GATHERED_KEY: &str = "topk_payload_rows_gathered";

/// Pinned metric name for groups locked early under unordered grouped `LIMIT`
/// execution.
pub const UNORDERED_LIMIT_LOCKED_GROUPS_KEY: &str = "unordered_limit_locked_groups";

/// Pinned substrate counter name for physical scans built.
pub const SCANS_BUILT_KEY: &str = "scans_built";

/// Pinned substrate counter name for storage files opened.
pub const FILES_OPENED_KEY: &str = "files_opened";

/// Pinned substrate counter name for column segments scanned.
pub const SEGMENTS_SCANNED_KEY: &str = "segments_scanned";

/// Pinned substrate counter name for encoded bytes read.
pub const BYTES_READ_KEY: &str = "bytes_read";

/// Pinned substrate counter name for hashes computed.
pub const HASHES_COMPUTED_KEY: &str = "hashes_computed";

/// Pinned substrate counter name for dictionary slices materialized.
pub const DICT_SLICES_MATERIALIZED_KEY: &str = "dict_slices_materialized";

/// Pinned per-stage timing name for scan scheduling nanoseconds.
pub const SCAN_SCHEDULE_NS_KEY: &str = "scan_schedule_ns";

/// Pinned per-stage timing name for decode nanoseconds.
pub const DECODE_NS_KEY: &str = "decode_ns";

/// Pinned per-stage timing name for ingest nanoseconds.
pub const INGEST_NS_KEY: &str = "ingest_ns";

/// Pinned per-stage timing name for merge nanoseconds.
pub const MERGE_NS_KEY: &str = "merge_ns";

/// Pinned process-memory diagnostic name for current server RSS in bytes at
/// query settlement.
pub const CURRENT_RSS_BYTES_KEY: &str = "current_rss_bytes";

/// Pinned process-memory diagnostic name for server peak RSS (high-water mark)
/// in bytes at query settlement.
pub const PEAK_RSS_BYTES_KEY: &str = "peak_rss_bytes";

/// All 23 pinned work-diagnostic, substrate counter, per-stage timing, and
/// process-memory keys.
const ALL_WORK_COUNTER_KEYS: [&str; 23] = [
    PREPARED_TILES_CONSUMED_KEY,
    GENERIC_DECODE_SPANS_KEY,
    CODE_DOMAIN_ROWS_KEY,
    DEFERRED_MATERIALIZATIONS_KEY,
    FULL_STRING_FALLBACK_ROWS_KEY,
    FUSED_DISTINCT_RIDER_ROWS_KEY,
    TWO_PASS_ADMITTED_KEYS_KEY,
    TWO_PASS_ELIMINATED_ROWS_KEY,
    TWO_PASS_DECLINED_KEY,
    TOPK_PAYLOAD_ROWS_GATHERED_KEY,
    UNORDERED_LIMIT_LOCKED_GROUPS_KEY,
    SCANS_BUILT_KEY,
    FILES_OPENED_KEY,
    SEGMENTS_SCANNED_KEY,
    BYTES_READ_KEY,
    HASHES_COMPUTED_KEY,
    DICT_SLICES_MATERIALIZED_KEY,
    SCAN_SCHEDULE_NS_KEY,
    DECODE_NS_KEY,
    INGEST_NS_KEY,
    MERGE_NS_KEY,
    CURRENT_RSS_BYTES_KEY,
    PEAK_RSS_BYTES_KEY,
];

/// Bitmask flag for explicit observation of [`SCANS_BUILT_KEY`].
const BIT_SCANS_BUILT: u16 = 1 << 0;
/// Bitmask flag for explicit observation of [`FILES_OPENED_KEY`].
const BIT_FILES_OPENED: u16 = 1 << 1;
/// Bitmask flag for explicit observation of [`SEGMENTS_SCANNED_KEY`].
const BIT_SEGMENTS_SCANNED: u16 = 1 << 2;
/// Bitmask flag for explicit observation of [`BYTES_READ_KEY`].
const BIT_BYTES_READ: u16 = 1 << 3;
/// Bitmask flag for explicit observation of [`HASHES_COMPUTED_KEY`].
const BIT_HASHES_COMPUTED: u16 = 1 << 4;
/// Bitmask flag for explicit observation of [`DICT_SLICES_MATERIALIZED_KEY`].
const BIT_DICT_SLICES_MATERIALIZED: u16 = 1 << 5;
/// Bitmask flag for explicit observation of [`SCAN_SCHEDULE_NS_KEY`].
const BIT_SCAN_SCHEDULE_NS: u16 = 1 << 6;
/// Bitmask flag for explicit observation of [`DECODE_NS_KEY`].
const BIT_DECODE_NS: u16 = 1 << 7;
/// Bitmask flag for explicit observation of [`INGEST_NS_KEY`].
const BIT_INGEST_NS: u16 = 1 << 8;
/// Bitmask flag for explicit observation of [`MERGE_NS_KEY`].
const BIT_MERGE_NS: u16 = 1 << 9;

/// Message of the one settled work-diagnostics record a query emits.
const WORK_DIAGNOSTICS_MESSAGE: &str = "Oracle query work diagnostics";

/// File name written beside CPU profile artifacts inside the profiles directory.
pub const WORK_DIAGNOSTICS_FILENAME: &str = "work_diagnostics.json";

/// Completeness status for one repetition's query-work diagnostic evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    /// Completed observation from a matched settled profile with all expected
    /// contributions present.
    Complete,
    /// Matched settled profile exists, but one or more remote contributions,
    /// folded counters, or expected fields are missing or conflicting.
    Partial,
    /// No settled profile matched the repetition's trace ID, or the matched
    /// profile carried no work-diagnostic counters.
    Unavailable,
    /// Query-work diagnostics were not applicable for this repetition (for
    /// example, non-CPU profile mode or a query that failed before execution).
    NotApplicable,
}

impl EvidenceStatus {
    /// Returns the canonical lowercase label for Markdown and log output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
            Self::NotApplicable => "not_applicable",
        }
    }
}

/// Typed work-volume counters captured from one settled `QueryProfile`.
///
/// Each counter is `Option<u64>` so a missing observation cannot silently
/// become `0`; `Some(0)` represents a completed observation of zero work.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCounts {
    /// Prepared `<=1,024`-value tiles consumed by `oracle/fused/` execution.
    pub prepared_tiles_consumed: Option<u64>,
    /// Fallback/generic decoded spans on unsupported encodings or old editions.
    pub generic_decode_spans: Option<u64>,
    /// Selected rows processed in the dictionary code domain without per-row
    /// full-string decoding.
    pub code_domain_rows: Option<u64>,
    /// Deferred dictionary-entry materializations (live-code transforms and
    /// deferred `MIN`/`MAX` output).
    pub deferred_materializations: Option<u64>,
    /// Selected rows that fell back to full-string processing on
    /// non-dictionary or ineligible inputs.
    pub full_string_fallback_rows: Option<u64>,
    /// Rows processed by fused `COUNT(DISTINCT)` riders alongside an aggregate
    /// scan.
    pub fused_distinct_rider_rows: Option<u64>,
    /// Group keys admitted by pass 1 of two-pass Top-K grouped admission.
    pub two_pass_admitted_keys: Option<u64>,
    /// Rows eliminated in pass 2 of two-pass Top-K grouped admission before
    /// payload accumulation.
    pub two_pass_eliminated_rows: Option<u64>,
    /// Two-pass Top-K admission attempts declined because selectivity or
    /// key-cardinality criteria were not met.
    pub two_pass_declined: Option<u64>,
    /// Payload rows gathered after ordered Top-K row-index selection.
    pub topk_payload_rows_gathered: Option<u64>,
    /// Groups locked early under unordered grouped `LIMIT` execution.
    pub unordered_limit_locked_groups: Option<u64>,
    /// Physical scans built during query execution.
    #[serde(default)]
    pub scans_built: u64,
    /// Storage files opened during query execution.
    #[serde(default)]
    pub files_opened: u64,
    /// Column segments scanned during query execution.
    #[serde(default)]
    pub segments_scanned: u64,
    /// Encoded bytes read during query execution.
    #[serde(default)]
    pub bytes_read: u64,
    /// Group/distinct hashes computed during query execution.
    #[serde(default)]
    pub hashes_computed: u64,
    /// Dictionary slices materialized during query execution.
    #[serde(default)]
    pub dict_slices_materialized: u64,
    /// Nanoseconds spent scheduling scan work.
    #[serde(default)]
    pub scan_schedule_ns: u64,
    /// Nanoseconds spent decoding storage segments.
    #[serde(default)]
    pub decode_ns: u64,
    /// Nanoseconds spent ingesting rows/tiles into operators.
    #[serde(default)]
    pub ingest_ns: u64,
    /// Nanoseconds spent merging partial operator states.
    #[serde(default)]
    pub merge_ns: u64,
    /// Server process current resident set size in bytes at query settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_rss_bytes: Option<u64>,
    /// Server process peak resident set size (high-water mark) in bytes at
    /// query settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_bytes: Option<u64>,
    /// Additional phase-specific work counters folded from the settled profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, u64>,
}

impl WorkCounts {
    /// Returns the mandatory producer counters this observation lacks: every
    /// REQ-011 work counter, then every substrate and stage field whose
    /// `substrate_present` bit is clear. The settled work-diagnostics record
    /// always carries all of them; process RSS is optional.
    fn missing_mandatory(&self, substrate_present: u16) -> Vec<&'static str> {
        let work = [
            (PREPARED_TILES_CONSUMED_KEY, self.prepared_tiles_consumed),
            (GENERIC_DECODE_SPANS_KEY, self.generic_decode_spans),
            (CODE_DOMAIN_ROWS_KEY, self.code_domain_rows),
            (
                DEFERRED_MATERIALIZATIONS_KEY,
                self.deferred_materializations,
            ),
            (
                FULL_STRING_FALLBACK_ROWS_KEY,
                self.full_string_fallback_rows,
            ),
            (
                FUSED_DISTINCT_RIDER_ROWS_KEY,
                self.fused_distinct_rider_rows,
            ),
            (TWO_PASS_ADMITTED_KEYS_KEY, self.two_pass_admitted_keys),
            (TWO_PASS_ELIMINATED_ROWS_KEY, self.two_pass_eliminated_rows),
            (TWO_PASS_DECLINED_KEY, self.two_pass_declined),
            (
                TOPK_PAYLOAD_ROWS_GATHERED_KEY,
                self.topk_payload_rows_gathered,
            ),
            (
                UNORDERED_LIMIT_LOCKED_GROUPS_KEY,
                self.unordered_limit_locked_groups,
            ),
        ];
        let substrate = [
            (SCANS_BUILT_KEY, BIT_SCANS_BUILT),
            (FILES_OPENED_KEY, BIT_FILES_OPENED),
            (SEGMENTS_SCANNED_KEY, BIT_SEGMENTS_SCANNED),
            (BYTES_READ_KEY, BIT_BYTES_READ),
            (HASHES_COMPUTED_KEY, BIT_HASHES_COMPUTED),
            (DICT_SLICES_MATERIALIZED_KEY, BIT_DICT_SLICES_MATERIALIZED),
            (SCAN_SCHEDULE_NS_KEY, BIT_SCAN_SCHEDULE_NS),
            (DECODE_NS_KEY, BIT_DECODE_NS),
            (INGEST_NS_KEY, BIT_INGEST_NS),
            (MERGE_NS_KEY, BIT_MERGE_NS),
        ];
        let work = work.into_iter().filter(|(_, value)| value.is_none());
        let substrate = substrate
            .into_iter()
            .filter(|&(_, bit)| substrate_present & bit == 0);
        work.map(|(key, _)| key)
            .chain(substrate.map(|(key, _)| key))
            .collect()
    }

    /// Returns `true` if at least one REQ-011 work counter, substrate counter,
    /// per-stage timing, or extra counter was observed on the settled profile.
    #[must_use]
    fn has_any_counter(&self) -> bool {
        self.prepared_tiles_consumed.is_some()
            || self.generic_decode_spans.is_some()
            || self.code_domain_rows.is_some()
            || self.deferred_materializations.is_some()
            || self.full_string_fallback_rows.is_some()
            || self.fused_distinct_rider_rows.is_some()
            || self.two_pass_admitted_keys.is_some()
            || self.two_pass_eliminated_rows.is_some()
            || self.two_pass_declined.is_some()
            || self.topk_payload_rows_gathered.is_some()
            || self.unordered_limit_locked_groups.is_some()
            || self.scans_built > 0
            || self.files_opened > 0
            || self.segments_scanned > 0
            || self.bytes_read > 0
            || self.hashes_computed > 0
            || self.dict_slices_materialized > 0
            || self.scan_schedule_ns > 0
            || self.decode_ns > 0
            || self.ingest_ns > 0
            || self.merge_ns > 0
            || !self.extra.is_empty()
    }
}

/// Normalized evidence payload parsed from one settled profile log line.
///
/// Enforces structurally that an explicitly `Unavailable` settled record cannot
/// retain numeric work counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettledProfileEvidence {
    /// Settled profile explicitly reported unavailable work diagnostics.
    Unavailable {
        /// Optional human-readable detail explaining why evidence is unavailable.
        detail: Option<String>,
    },
    /// Settled profile carried counter observations (either complete or partial).
    Observed {
        /// Typed work counts extracted from the settled profile record.
        counts: Box<WorkCounts>,
        /// Bitmask of substrate/stage fields explicitly observed on this record
        /// (distinguishing an explicit `0` from an omitted field during merge).
        substrate_present: u16,
        /// True when the settled record reported `partial` status or a missing
        /// remote contribution / incomplete distributed fold.
        partial: bool,
        /// Optional human-readable detail explaining partial state.
        detail: Option<String>,
    },
}

/// One settled `QueryProfile` or `bifrost.oracle.stream` record parsed from
/// server diagnostic logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledProfileRecord {
    /// 32-character lowercase hex W3C trace ID carried by the settled profile.
    pub trace_id: String,
    /// Normalized evidence payload for this settled profile record.
    pub evidence: SettledProfileEvidence,
    /// True for the query's one settled [`WORK_DIAGNOSTICS_MESSAGE`]
    /// observation; false for supplementary profile lines that only fill
    /// counters.
    pub settled: bool,
}

/// Per-repetition work-diagnostic evidence written to `work_diagnostics.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepetitionWorkEvidence {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// Zero-based repetition index (`0` = cold, `1..` = hot).
    pub run_idx: usize,
    /// W3C trace ID attached to this repetition's outbound query request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Explicit evidence completeness status.
    pub status: EvidenceStatus,
    /// Typed work counts (`None` fields when unobserved).
    pub counts: WorkCounts,
    /// Optional explanation when `status` is not [`EvidenceStatus::Complete`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Typed ClickBench work-diagnostic artifact written beside CPU profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDiagnosticsReport {
    /// Forward-compatible schema version (`1`).
    pub schema_version: u32,
    /// Per-repetition work evidence ordered by registration `(query_id, run_idx)`.
    pub repetitions: Vec<RepetitionWorkEvidence>,
    /// Number of settled profile records whose `trace_id` matched no registered
    /// repetition.
    pub unmatched_profile_records: usize,
}

impl WorkDiagnosticsReport {
    /// Returns why this report cannot qualify a run: how many repetitions
    /// lack complete evidence and the first one's reason, or `None` when
    /// every repetition is complete or not applicable.
    #[must_use]
    pub fn incomplete(&self) -> Option<String> {
        let mut lacking = self.repetitions.iter().filter(|r| {
            matches!(
                r.status,
                EvidenceStatus::Partial | EvidenceStatus::Unavailable
            )
        });
        let first = lacking.next()?;
        Some(format!(
            "{} of {} repetitions lack complete work diagnostics; first Q{} run {}: {}",
            1 + lacking.count(),
            self.repetitions.len(),
            first.query_id,
            first.run_idx,
            first.reason.as_deref().unwrap_or(first.status.as_str()),
        ))
    }

    /// Returns the repetition evidence matching exact `(query_id, run_idx)`.
    #[must_use]
    pub fn repetition_for_query(
        &self,
        query_id: usize,
        run_idx: usize,
    ) -> Option<&RepetitionWorkEvidence> {
        self.repetitions
            .iter()
            .find(|r| r.query_id == query_id && r.run_idx == run_idx)
    }
}

/// Registered expectation for one ClickBench repetition.
#[derive(Debug, Clone)]
enum RegisteredRepetition {
    /// Repetition executed under a tagged `trace_id`.
    Tagged {
        query_id: usize,
        run_idx: usize,
        trace_id: String,
    },
    /// Repetition for which diagnostics are explicitly not applicable.
    NotApplicable {
        /// Zero-based ClickBench query index (`0..=42`).
        query_id: usize,
        /// Zero-based repetition index (`0` = cold, `1..` = hot).
        run_idx: usize,
        /// Optional outbound `trace_id` sent on a failed query attempt so any
        /// settled server profile for that attempt is accounted for rather than
        /// reported as unmatched.
        trace_id: Option<String>,
        /// Human-readable reason why diagnostics are not applicable.
        reason: String,
    },
}

/// Accumulated settled state for one `trace_id`, enforcing structurally that
/// an explicit `Unavailable` record cannot retain counter values.
#[derive(Debug, Clone)]
enum SettledState {
    /// Settled profile explicitly reported `unavailable` evidence.
    Unavailable { detail: Option<String> },
    /// Settled profile observed counter evidence (complete or partial).
    Observed {
        counts: Box<WorkCounts>,
        substrate_present: u16,
        partial: bool,
        conflict: bool,
        detail: Option<String>,
    },
}

impl SettledState {
    /// Builds an initial [`SettledState`] from a normalized
    /// [`SettledProfileEvidence`] payload.
    fn from_evidence(evidence: SettledProfileEvidence) -> Self {
        match evidence {
            SettledProfileEvidence::Unavailable { detail } => Self::Unavailable { detail },
            SettledProfileEvidence::Observed {
                counts,
                substrate_present,
                partial,
                detail,
            } => Self::Observed {
                counts,
                substrate_present,
                partial,
                conflict: false,
                detail,
            },
        }
    }

    /// Merges an additional [`SettledProfileEvidence`] sharing the same
    /// `trace_id` monotonically, never upgrading `Unavailable` or `Partial`
    /// to `Complete`.
    fn merge(&mut self, incoming: SettledProfileEvidence) {
        match incoming {
            SettledProfileEvidence::Unavailable { detail: inc_detail } => {
                let detail = match self {
                    Self::Unavailable { detail } | Self::Observed { detail, .. } => detail.take(),
                }
                .or(inc_detail);
                *self = Self::Unavailable { detail };
            }
            SettledProfileEvidence::Observed {
                counts: inc_counts,
                substrate_present: inc_present,
                partial: inc_partial,
                detail: inc_detail,
            } => {
                let Self::Observed {
                    counts,
                    substrate_present,
                    partial,
                    conflict,
                    detail,
                } = self
                else {
                    return;
                };
                *partial |= inc_partial;
                if detail.is_none() {
                    *detail = inc_detail;
                }
                merge_work_counts(
                    counts,
                    substrate_present,
                    *inc_counts,
                    inc_present,
                    conflict,
                );
                if *conflict && detail.is_none() {
                    *detail = Some(
                        "conflicting settled profile records observed for trace_id".to_owned(),
                    );
                }
            }
        }
    }
}

/// Collector that correlates per-repetition outbound `trace_id`s with settled
/// `QueryProfile` / `bifrost.oracle.stream` log records strictly by `trace_id`.
#[derive(Debug, Default)]
pub struct WorkDiagnosticsCollector {
    /// Registered ClickBench repetition expectations in registration order.
    repetitions: Vec<RegisteredRepetition>,
    /// Settled server profile states indexed by lowercase W3C `trace_id`.
    settled_by_trace_id: BTreeMap<String, SettledState>,
    /// Lowercase W3C `trace_id`s of non-benchmark harness probes (such as
    /// post-query row verification) excluded from `unmatched_profile_records`.
    ignored_trace_ids: HashSet<String>,
    /// Settled work-diagnostics observations per lowercase W3C `trace_id`.
    /// A query settles exactly once, so more than one is duplicate evidence
    /// and that repetition can never be complete.
    settled_counts: HashMap<String, u32>,
}

impl WorkDiagnosticsCollector {
    /// Creates an empty collector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an explicit `(query_id, run_idx) -> trace_id` expectation.
    pub fn register_repetition(&mut self, query_id: usize, run_idx: usize, trace_id: String) {
        self.repetitions.push(RegisteredRepetition::Tagged {
            query_id,
            run_idx,
            trace_id: trace_id.trim().to_ascii_lowercase(),
        });
    }

    /// Registers a repetition for which work diagnostics are not applicable.
    #[cfg(test)]
    pub fn register_not_applicable(
        &mut self,
        query_id: usize,
        run_idx: usize,
        reason: impl Into<String>,
    ) {
        self.register_not_applicable_with_trace(query_id, run_idx, None, reason);
    }

    /// Registers a repetition for which work diagnostics are not applicable,
    /// retaining any outbound `trace_id` sent to the server so a settled
    /// profile from a failed attempt is accounted for rather than reported as
    /// unmatched.
    pub fn register_not_applicable_with_trace(
        &mut self,
        query_id: usize,
        run_idx: usize,
        trace_id: Option<String>,
        reason: impl Into<String>,
    ) {
        self.repetitions.push(RegisteredRepetition::NotApplicable {
            query_id,
            run_idx,
            trace_id: trace_id
                .map(|id| id.trim().to_ascii_lowercase())
                .filter(|id| !id.is_empty()),
            reason: reason.into(),
        });
    }

    /// Registers a non-benchmark probe `trace_id` (such as post-query row
    /// verification) so its settled server profile is explicitly accounted for
    /// and never counted in [`WorkDiagnosticsReport::unmatched_profile_records`].
    pub fn register_ignored_trace_id(&mut self, trace_id: String) {
        let normalized = trace_id.trim().to_ascii_lowercase();
        if !normalized.is_empty() {
            self.ignored_trace_ids.insert(normalized);
        }
    }

    /// Ingests one parsed [`SettledProfileRecord`], keyed strictly by
    /// `record.trace_id` (never arrival order).
    ///
    /// Supplementary profile lines sharing the `trace_id` fill missing
    /// counters without double-counting; conflicting values carry a conflict
    /// detail. Settled observations are counted: a repetition completes only
    /// with exactly one, so supplementary lines alone or a repeated
    /// observation keep it from completing.
    pub fn ingest_settled_record(&mut self, record: SettledProfileRecord) {
        let trace_id = record.trace_id.to_ascii_lowercase();
        if trace_id.is_empty() {
            return;
        }
        if record.settled {
            *self.settled_counts.entry(trace_id.clone()).or_default() += 1;
        }
        match self.settled_by_trace_id.get_mut(&trace_id) {
            None => {
                self.settled_by_trace_id
                    .insert(trace_id, SettledState::from_evidence(record.evidence));
            }
            Some(existing) => existing.merge(record.evidence),
        }
    }

    /// Parses and ingests settled profile records from an iterator of log lines.
    pub fn ingest_log_lines<'a>(&mut self, lines: impl IntoIterator<Item = &'a str>) {
        for line in lines {
            if let Some(record) = parse_settled_profile_line(line) {
                self.ingest_settled_record(record);
            }
        }
    }

    /// Reads `server_log_path` after server shutdown and ingests all settled
    /// profile records found in it.
    ///
    /// # Errors
    ///
    /// Returns an error if `server_log_path` cannot be read.
    pub fn ingest_log_file(&mut self, server_log_path: &Path) -> Result<(), String> {
        let content = fs::read_to_string(server_log_path).map_err(|error| {
            format!(
                "read server log {} for work diagnostics: {error}",
                server_log_path.display()
            )
        })?;
        self.ingest_log_lines(content.lines());
        Ok(())
    }

    /// Joins every registered repetition against ingested settled profiles by
    /// `trace_id` and builds the final [`WorkDiagnosticsReport`].
    ///
    /// A repetition is complete only when its `trace_id` matched evidence,
    /// settled exactly once, was registered by no other repetition, and
    /// reports the whole mandatory producer counter set. Missing evidence is
    /// `unavailable`; duplicate, shared, or truncated evidence is at best
    /// `partial`.
    #[must_use]
    pub fn finalize(&self) -> WorkDiagnosticsReport {
        let mut matched_trace_ids: HashSet<&str> = HashSet::new();
        let mut repetitions = Vec::with_capacity(self.repetitions.len());
        let mut registered_trace_ids: HashSet<&str> = HashSet::new();
        let shared_trace_ids: HashSet<&str> = self
            .repetitions
            .iter()
            .filter_map(|registration| match registration {
                RegisteredRepetition::Tagged { trace_id, .. } => Some(trace_id.as_str()),
                RegisteredRepetition::NotApplicable { trace_id, .. } => trace_id.as_deref(),
            })
            .filter(|trace_id| !registered_trace_ids.insert(trace_id))
            .collect();

        for registration in &self.repetitions {
            match registration {
                RegisteredRepetition::NotApplicable {
                    query_id,
                    run_idx,
                    trace_id,
                    reason,
                } => {
                    if let Some(id) = trace_id.as_deref() {
                        matched_trace_ids.insert(id);
                    }
                    repetitions.push(RepetitionWorkEvidence {
                        query_id: *query_id,
                        run_idx: *run_idx,
                        trace_id: None,
                        status: EvidenceStatus::NotApplicable,
                        counts: WorkCounts::default(),
                        reason: Some(reason.clone()),
                    });
                }
                RegisteredRepetition::Tagged {
                    query_id,
                    run_idx,
                    trace_id,
                } => {
                    let (status, counts, reason) =
                        if let Some(entry) = self.settled_by_trace_id.get(trace_id.as_str()) {
                            matched_trace_ids.insert(trace_id.as_str());
                            let shared = shared_trace_ids.contains(trace_id.as_str());
                            self.classify(trace_id, entry, shared)
                        } else {
                            (
                                EvidenceStatus::Unavailable,
                                WorkCounts::default(),
                                Some("no settled QueryProfile record matched trace_id".to_owned()),
                            )
                        };
                    repetitions.push(RepetitionWorkEvidence {
                        query_id: *query_id,
                        run_idx: *run_idx,
                        trace_id: Some(trace_id.clone()),
                        status,
                        counts,
                        reason,
                    });
                }
            }
        }

        let unmatched_profile_records = self
            .settled_by_trace_id
            .keys()
            .filter(|trace_id| {
                !matched_trace_ids.contains(trace_id.as_str())
                    && !self.ignored_trace_ids.contains(trace_id.as_str())
            })
            .count();

        WorkDiagnosticsReport {
            schema_version: WORK_DIAGNOSTICS_SCHEMA_VERSION,
            repetitions,
            unmatched_profile_records,
        }
    }
}

impl WorkDiagnosticsCollector {
    /// Classifies the settled evidence `entry` matched for `trace_id`,
    /// registered by more than one repetition when `shared`.
    ///
    /// Partial, conflicting, duplicate, or shared evidence is `partial`; an
    /// observation without any counter is `unavailable`; an observation
    /// missing part of the mandatory producer counter set is `partial` and
    /// names the missing counters, whose counts stay unobserved.
    fn classify(
        &self,
        trace_id: &str,
        entry: &SettledState,
        shared: bool,
    ) -> (EvidenceStatus, WorkCounts, Option<String>) {
        let (counts, substrate_present, partial, detail) = match entry {
            SettledState::Unavailable { detail } => {
                return (
                    EvidenceStatus::Unavailable,
                    WorkCounts::default(),
                    detail.clone(),
                );
            }
            SettledState::Observed {
                counts,
                substrate_present,
                partial,
                conflict,
                detail,
            } => (counts, *substrate_present, *partial || *conflict, detail),
        };
        let partial_because =
            |reason: Option<String>| (EvidenceStatus::Partial, (**counts).clone(), reason);
        if partial {
            return partial_because(detail.clone());
        }
        let settled = self.settled_counts.get(trace_id).copied().unwrap_or(0);
        if let Some(defect) = settled_record_defect(settled) {
            return partial_because(Some(defect.to_owned()));
        }
        if shared {
            return partial_because(Some(
                "trace_id registered for more than one repetition".to_owned(),
            ));
        }
        if !counts.has_any_counter() && substrate_present == 0 {
            let reason = detail.clone().unwrap_or_else(|| {
                "matched settled profile carried no work-diagnostic counters".to_owned()
            });
            return (
                EvidenceStatus::Unavailable,
                WorkCounts::default(),
                Some(reason),
            );
        }
        let missing = counts.missing_mandatory(substrate_present);
        if !missing.is_empty() {
            return partial_because(Some(format!(
                "settled profile omitted mandatory producer counters: {}",
                missing.join(", ")
            )));
        }
        (EvidenceStatus::Complete, (**counts).clone(), None)
    }
}

/// Generates a fresh W3C [`TraceContext`] with valid non-zero 32-hex `trace_id`
/// and 16-hex `span_id`.
#[must_use]
pub fn generate_trace_context() -> TraceContext {
    let trace_id = Uuid::new_v4().simple().to_string();
    let span_hex = Uuid::new_v4().simple().to_string();
    let span_id = span_hex[..16].to_owned();
    TraceContext {
        trace_id,
        span_id,
        trace_flags: 1,
        trace_state: String::new(),
    }
}

/// Parses one line from `server.log` into a [`SettledProfileRecord`] if it
/// represents a settled `QueryProfile` or `bifrost.oracle.stream` diagnostic
/// emission carrying a non-empty `trace_id`.
///
/// Supports both JSON-formatted tracing lines and standard
/// `tracing_subscriber::fmt` key-value lines (including `profile="..."`
/// payloads emitted by `ProfileFamily::ORACLE_QUERY`).
#[must_use]
pub fn parse_settled_profile_line(line: &str) -> Option<SettledProfileRecord> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return parse_json_profile_record(&value);
    }
    parse_text_profile_record(trimmed)
}

/// Writes `report` as pretty-printed JSON to `<profiles_dir>/work_diagnostics.json`.
///
/// # Errors
///
/// Returns an error if `profiles_dir` cannot be created, serialization fails,
/// or the file cannot be written.
pub fn write_work_diagnostics_json(
    profiles_dir: &Path,
    report: &WorkDiagnosticsReport,
) -> Result<PathBuf, String> {
    fs::create_dir_all(profiles_dir).map_err(|error| {
        format!(
            "create profiles dir {} for work diagnostics: {error}",
            profiles_dir.display()
        )
    })?;
    let path = profiles_dir.join(WORK_DIAGNOSTICS_FILENAME);
    let payload = serde_json::to_string_pretty(report)
        .map_err(|error| format!("serialize {}: {error}", path.display()))?;
    fs::write(&path, payload).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

/// Renders the concise `### Work Diagnostics` Markdown section for `summary.md`.
///
/// Callers invoke this only when CPU diagnostic profiling is active. Missing
/// counts render as `-` rather than `0`.
#[must_use]
pub fn render_work_diagnostics_markdown(report: Option<&WorkDiagnosticsReport>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n### Work Diagnostics");

    let Some(report) = report else {
        let _ = writeln!(
            out,
            "- **Status:** `unavailable` (no settled query work-diagnostic records captured)"
        );
        return out;
    };

    if report.repetitions.is_empty() {
        let _ = writeln!(
            out,
            "- **Status:** `unavailable` (no ClickBench repetitions registered for work capture)"
        );
        return out;
    }

    let _ = writeln!(
        out,
        "\n| Query | Run | Status | Prepared Tiles | Generic Decode Spans | Code Domain Rows | Deferred Mat. | Full-String Fallback | Fused Distinct Riders | Two-Pass Admitted | Two-Pass Eliminated | Two-Pass Declined | Top-K Payload Gathered | Unordered Limit Locked |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    );
    for rep in &report.repetitions {
        let c = &rep.counts;
        let _ = writeln!(
            out,
            "| Q{:02} | {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            rep.query_id,
            rep.run_idx + 1,
            rep.status.as_str(),
            fmt_opt_u64(c.prepared_tiles_consumed),
            fmt_opt_u64(c.generic_decode_spans),
            fmt_opt_u64(c.code_domain_rows),
            fmt_opt_u64(c.deferred_materializations),
            fmt_opt_u64(c.full_string_fallback_rows),
            fmt_opt_u64(c.fused_distinct_rider_rows),
            fmt_opt_u64(c.two_pass_admitted_keys),
            fmt_opt_u64(c.two_pass_eliminated_rows),
            fmt_opt_u64(c.two_pass_declined),
            fmt_opt_u64(c.topk_payload_rows_gathered),
            fmt_opt_u64(c.unordered_limit_locked_groups),
        );
    }
    if report.unmatched_profile_records > 0 {
        let _ = writeln!(
            out,
            "\n- **Unmatched settled profile records:** {}",
            report.unmatched_profile_records
        );
    }
    out
}

/// Formats an optional counter for Markdown tables, rendering `None` as `-`
/// rather than `0`.
/// Names why `settled` settled work-diagnostics records for one trace
/// cannot complete its repetition, or `None` for exactly one.
///
/// Supplementary profile counters alone are not a settled observation, and
/// a second one means two producers claimed the same trace.
const fn settled_record_defect(settled: u32) -> Option<&'static str> {
    match settled {
        1 => None,
        0 => Some("no settled work-diagnostics record for trace_id"),
        _ => Some("duplicate settled work-diagnostics records for trace_id"),
    }
}

fn fmt_opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// Parses an explicit `evidence_status` string emitted on a settled profile
/// log line into [`EvidenceStatus`].
fn parse_evidence_status(value: &str) -> Option<EvidenceStatus> {
    if value.eq_ignore_ascii_case("complete") {
        Some(EvidenceStatus::Complete)
    } else if value.eq_ignore_ascii_case("partial") {
        Some(EvidenceStatus::Partial)
    } else if value.eq_ignore_ascii_case("unavailable") {
        Some(EvidenceStatus::Unavailable)
    } else if value.eq_ignore_ascii_case("not_applicable") {
        Some(EvidenceStatus::NotApplicable)
    } else {
        None
    }
}

/// Combines explicit `evidence_status` labels across multiple settled records
/// sharing one `trace_id` monotonically, never upgrading `Unavailable` or
/// `Partial` to `Complete`.
fn merge_evidence_status(
    existing: Option<EvidenceStatus>,
    incoming: Option<EvidenceStatus>,
) -> Option<EvidenceStatus> {
    match (existing, incoming) {
        (Some(EvidenceStatus::Unavailable), _) | (_, Some(EvidenceStatus::Unavailable)) => {
            Some(EvidenceStatus::Unavailable)
        }
        (Some(EvidenceStatus::Partial), _) | (_, Some(EvidenceStatus::Partial)) => {
            Some(EvidenceStatus::Partial)
        }
        (Some(EvidenceStatus::NotApplicable), _) | (_, Some(EvidenceStatus::NotApplicable)) => {
            Some(EvidenceStatus::NotApplicable)
        }
        (Some(EvidenceStatus::Complete), _) | (_, Some(EvidenceStatus::Complete)) => {
            Some(EvidenceStatus::Complete)
        }
        (None, None) => None,
    }
}

/// Merges all work-diagnostic counter fields from `incoming` into `target`,
/// flagging `conflict` when both records explicitly provide differing values
/// for the same counter (including `0` vs non-zero).
fn merge_work_counts(
    target: &mut WorkCounts,
    target_present: &mut u16,
    incoming: WorkCounts,
    incoming_present: u16,
    conflict: &mut bool,
) {
    merge_counter_field(
        &mut target.prepared_tiles_consumed,
        incoming.prepared_tiles_consumed,
        conflict,
    );
    merge_counter_field(
        &mut target.generic_decode_spans,
        incoming.generic_decode_spans,
        conflict,
    );
    merge_counter_field(
        &mut target.code_domain_rows,
        incoming.code_domain_rows,
        conflict,
    );
    merge_counter_field(
        &mut target.deferred_materializations,
        incoming.deferred_materializations,
        conflict,
    );
    merge_counter_field(
        &mut target.full_string_fallback_rows,
        incoming.full_string_fallback_rows,
        conflict,
    );
    merge_counter_field(
        &mut target.fused_distinct_rider_rows,
        incoming.fused_distinct_rider_rows,
        conflict,
    );
    merge_counter_field(
        &mut target.two_pass_admitted_keys,
        incoming.two_pass_admitted_keys,
        conflict,
    );
    merge_counter_field(
        &mut target.two_pass_eliminated_rows,
        incoming.two_pass_eliminated_rows,
        conflict,
    );
    merge_counter_field(
        &mut target.two_pass_declined,
        incoming.two_pass_declined,
        conflict,
    );
    merge_counter_field(
        &mut target.topk_payload_rows_gathered,
        incoming.topk_payload_rows_gathered,
        conflict,
    );
    merge_counter_field(
        &mut target.unordered_limit_locked_groups,
        incoming.unordered_limit_locked_groups,
        conflict,
    );
    merge_u64_field(
        &mut target.scans_built,
        target_present,
        incoming.scans_built,
        incoming_present,
        BIT_SCANS_BUILT,
        conflict,
    );
    merge_u64_field(
        &mut target.files_opened,
        target_present,
        incoming.files_opened,
        incoming_present,
        BIT_FILES_OPENED,
        conflict,
    );
    merge_u64_field(
        &mut target.segments_scanned,
        target_present,
        incoming.segments_scanned,
        incoming_present,
        BIT_SEGMENTS_SCANNED,
        conflict,
    );
    merge_u64_field(
        &mut target.bytes_read,
        target_present,
        incoming.bytes_read,
        incoming_present,
        BIT_BYTES_READ,
        conflict,
    );
    merge_u64_field(
        &mut target.hashes_computed,
        target_present,
        incoming.hashes_computed,
        incoming_present,
        BIT_HASHES_COMPUTED,
        conflict,
    );
    merge_u64_field(
        &mut target.dict_slices_materialized,
        target_present,
        incoming.dict_slices_materialized,
        incoming_present,
        BIT_DICT_SLICES_MATERIALIZED,
        conflict,
    );
    merge_u64_field(
        &mut target.scan_schedule_ns,
        target_present,
        incoming.scan_schedule_ns,
        incoming_present,
        BIT_SCAN_SCHEDULE_NS,
        conflict,
    );
    merge_u64_field(
        &mut target.decode_ns,
        target_present,
        incoming.decode_ns,
        incoming_present,
        BIT_DECODE_NS,
        conflict,
    );
    merge_u64_field(
        &mut target.ingest_ns,
        target_present,
        incoming.ingest_ns,
        incoming_present,
        BIT_INGEST_NS,
        conflict,
    );
    merge_u64_field(
        &mut target.merge_ns,
        target_present,
        incoming.merge_ns,
        incoming_present,
        BIT_MERGE_NS,
        conflict,
    );
    if target.current_rss_bytes.is_none() {
        target.current_rss_bytes = incoming.current_rss_bytes;
    }
    if let Some(incoming_peak) = incoming.peak_rss_bytes {
        target.peak_rss_bytes = Some(
            target
                .peak_rss_bytes
                .map_or(incoming_peak, |prev| prev.max(incoming_peak)),
        );
    }
    for (key, value) in incoming.extra {
        match target.extra.get(&key) {
            None => {
                target.extra.insert(key, value);
            }
            Some(&prev) if prev == value => {}
            Some(_) => *conflict = true,
        }
    }
}

/// Normalizes parsed log-line fields into a [`SettledProfileRecord`] once at
/// the parser boundary so `Unavailable` records cannot carry counts and
/// `Partial` records carry consistent status and fallback detail.
fn build_settled_profile_record(
    trace_id: String,
    counts: WorkCounts,
    substrate_present: u16,
    evidence_status: Option<EvidenceStatus>,
    remote_contribution_missing: bool,
    detail: Option<String>,
) -> SettledProfileRecord {
    let evidence = if evidence_status == Some(EvidenceStatus::Unavailable) {
        SettledProfileEvidence::Unavailable {
            detail: detail.or_else(|| {
                Some("settled profile reported unavailable evidence_status".to_owned())
            }),
        }
    } else {
        let partial =
            remote_contribution_missing || evidence_status == Some(EvidenceStatus::Partial);
        let detail = detail.or_else(|| {
            if evidence_status == Some(EvidenceStatus::Partial) {
                Some("settled profile reported partial evidence_status".to_owned())
            } else if remote_contribution_missing {
                Some("missing remote worker contribution or incomplete fold".to_owned())
            } else {
                None
            }
        });
        SettledProfileEvidence::Observed {
            counts: Box::new(counts),
            substrate_present,
            partial,
            detail,
        }
    };
    SettledProfileRecord {
        trace_id,
        evidence,
        settled: false,
    }
}

/// Merges one optional counter from a secondary record sharing the same
/// `trace_id`, flagging `conflict` when both records provide differing values.
fn merge_counter_field(target: &mut Option<u64>, incoming: Option<u64>, conflict: &mut bool) {
    match (*target, incoming) {
        (None, Some(v)) => *target = Some(v),
        (Some(prev), Some(next)) if prev != next => *conflict = true,
        _ => {}
    }
}

/// Merges one substrate counter or stage timing using explicit presence bits
/// so an omitted field fills in while two explicitly reported differing values
/// (including `0` vs non-zero) flag `conflict`.
fn merge_u64_field(
    target: &mut u64,
    target_present: &mut u16,
    incoming: u64,
    incoming_present: u16,
    bit: u16,
    conflict: &mut bool,
) {
    if incoming_present & bit == 0 {
        return;
    }
    if *target_present & bit == 0 {
        *target = incoming;
        *target_present |= bit;
    } else if *target != incoming {
        *conflict = true;
    }
}

/// Parses an unsigned integer that may carry a trailing `"ns"` unit suffix
/// (as emitted by `ProfileFamily::ORACLE_QUERY` for nanosecond timings).
fn parse_u64_or_ns(raw: &str) -> Option<u64> {
    raw.strip_suffix("ns").unwrap_or(raw).parse::<u64>().ok()
}

/// Returns `true` if `text` identifies an Oracle query-profile or stream
/// diagnostic log line.
fn is_oracle_profile_marker(text: &str) -> bool {
    text.contains("Oracle query work diagnostics")
        || text.contains("Oracle query profile")
        || text.contains("bifrost.oracle.stream")
        || text.contains("oracle_query_profile")
        || ALL_WORK_COUNTER_KEYS.iter().any(|key| text.contains(key))
}

/// Parses a JSON-encoded tracing log line into a [`SettledProfileRecord`].
fn parse_json_profile_record(value: &serde_json::Value) -> Option<SettledProfileRecord> {
    let obj = value.as_object()?;
    let fields = obj.get("fields").and_then(serde_json::Value::as_object);

    let message = fields
        .and_then(|f| f.get("message"))
        .or_else(|| obj.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let target = obj
        .get("target")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let span_name = obj
        .get("span")
        .and_then(serde_json::Value::as_object)
        .and_then(|s| s.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");

    let has_work_fields = ALL_WORK_COUNTER_KEYS
        .iter()
        .any(|key| lookup_json_field(obj, fields, key).is_some())
        || lookup_json_field(obj, fields, "profile").is_some()
        || lookup_json_field(obj, fields, "evidence_status").is_some();

    if !has_work_fields
        && !is_oracle_profile_marker(message)
        && !is_oracle_profile_marker(target)
        && !is_oracle_profile_marker(span_name)
    {
        return None;
    }

    let trace_id = lookup_json_str(obj, fields, "trace_id")
        .filter(|s| !s.is_empty())?
        .to_ascii_lowercase();

    let mut counts = WorkCounts::default();
    let mut substrate_present = 0_u16;
    if let Some(profile_str) = lookup_json_str(obj, fields, "profile") {
        apply_profile_events_blob(&profile_str, &mut counts, &mut substrate_present);
    }
    for key in ALL_WORK_COUNTER_KEYS {
        if let Some(v) = lookup_json_u64(obj, fields, key) {
            set_named_counter(key, v, &mut counts, &mut substrate_present);
        }
    }

    let remote_missing = lookup_json_bool(obj, fields, "remote_contribution_missing")
        .or_else(|| lookup_json_bool(obj, fields, "remote_missing"))
        .or_else(|| lookup_json_bool(obj, fields, "remote_fold_incomplete"))
        .unwrap_or(false);
    let detail =
        lookup_json_str(obj, fields, "detail").or_else(|| lookup_json_str(obj, fields, "reason"));
    let evidence_status =
        lookup_json_str(obj, fields, "evidence_status").and_then(|s| parse_evidence_status(&s));

    let mut record = build_settled_profile_record(
        trace_id,
        counts,
        substrate_present,
        evidence_status,
        remote_missing,
        detail,
    );
    record.settled = message.contains(WORK_DIAGNOSTICS_MESSAGE);
    Some(record)
}

/// Looks up a field in `fields`, top-level `obj`, `obj.span`, or `obj.spans`.
fn lookup_json_field<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    fields: Option<&'a serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    if let Some(v) = fields.and_then(|f| f.get(key)) {
        return Some(v);
    }
    if let Some(v) = obj.get(key) {
        return Some(v);
    }
    if let Some(v) = obj
        .get("span")
        .and_then(serde_json::Value::as_object)
        .and_then(|s| s.get(key))
    {
        return Some(v);
    }
    obj.get("spans")
        .and_then(serde_json::Value::as_array)
        .and_then(|spans| {
            spans
                .iter()
                .rev()
                .filter_map(serde_json::Value::as_object)
                .find_map(|s| s.get(key))
        })
}

/// Extracts a string value from a JSON tracing field.
fn lookup_json_str(
    obj: &serde_json::Map<String, serde_json::Value>,
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<String> {
    lookup_json_field(obj, fields, key)
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

/// Extracts an unsigned integer from a JSON tracing field (numeric or string,
/// stripping an optional trailing `"ns"` suffix).
fn lookup_json_u64(
    obj: &serde_json::Map<String, serde_json::Value>,
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<u64> {
    let val = lookup_json_field(obj, fields, key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(parse_u64_or_ns))
}

/// Extracts a boolean from a JSON tracing field (boolean or string).
fn lookup_json_bool(
    obj: &serde_json::Map<String, serde_json::Value>,
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<bool> {
    let val = lookup_json_field(obj, fields, key)?;
    val.as_bool().or_else(|| {
        val.as_str().and_then(|s| match s {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        })
    })
}

/// Strips ANSI CSI escape sequences (such as `\x1b[32m` / `\x1b[0m`) from a
/// log line so key/value extraction and `trace_id` correlation remain exact
/// even when tracing output was formatted with terminal color enabled.
fn strip_ansi_codes(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.as_bytes().contains(&0x1b) {
        return std::borrow::Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    std::borrow::Cow::Owned(out)
}

/// Parses a plain `tracing_subscriber::fmt` key-value log line into a
/// [`SettledProfileRecord`].
fn parse_text_profile_record(line: &str) -> Option<SettledProfileRecord> {
    let cleaned = strip_ansi_codes(line);
    let line = cleaned.as_ref();
    if !is_oracle_profile_marker(line) {
        return None;
    }

    let kvs = extract_key_values(line);
    let has_explicit_event_marker = line.contains("Oracle query work diagnostics")
        || line.contains("Oracle query profile")
        || line.contains("oracle_query_profile");
    let has_diagnostic_kv = kvs.iter().any(|(k, _)| {
        *k == "evidence_status"
            || *k == "profile"
            || ALL_WORK_COUNTER_KEYS
                .iter()
                .any(|key| *k == *key || k.rsplit_once('.').is_some_and(|(_, s)| s == *key))
    });
    if !has_explicit_event_marker && !has_diagnostic_kv {
        return None;
    }

    let trace_id = kvs
        .iter()
        .rev()
        .find_map(|(k, v)| (*k == "trace_id" && !v.is_empty()).then_some(*v))?
        .to_ascii_lowercase();

    let mut counts = WorkCounts::default();
    let mut substrate_present = 0_u16;
    let mut evidence_status: Option<EvidenceStatus> = None;
    let mut remote_missing = false;
    let mut detail: Option<String> = None;

    for (key, value) in &kvs {
        match *key {
            "profile" => apply_profile_events_blob(value, &mut counts, &mut substrate_present),
            PREPARED_TILES_CONSUMED_KEY
            | GENERIC_DECODE_SPANS_KEY
            | CODE_DOMAIN_ROWS_KEY
            | DEFERRED_MATERIALIZATIONS_KEY
            | FULL_STRING_FALLBACK_ROWS_KEY
            | FUSED_DISTINCT_RIDER_ROWS_KEY
            | TWO_PASS_ADMITTED_KEYS_KEY
            | TWO_PASS_ELIMINATED_ROWS_KEY
            | TWO_PASS_DECLINED_KEY
            | TOPK_PAYLOAD_ROWS_GATHERED_KEY
            | UNORDERED_LIMIT_LOCKED_GROUPS_KEY
            | SCANS_BUILT_KEY
            | FILES_OPENED_KEY
            | SEGMENTS_SCANNED_KEY
            | BYTES_READ_KEY
            | HASHES_COMPUTED_KEY
            | DICT_SLICES_MATERIALIZED_KEY
            | SCAN_SCHEDULE_NS_KEY
            | DECODE_NS_KEY
            | INGEST_NS_KEY
            | MERGE_NS_KEY
            | CURRENT_RSS_BYTES_KEY
            | PEAK_RSS_BYTES_KEY => {
                if let Some(parsed) = parse_u64_or_ns(value) {
                    set_named_counter(key, parsed, &mut counts, &mut substrate_present);
                }
            }
            "remote_contribution_missing" | "remote_missing" | "remote_fold_incomplete" => {
                if *value == "true" || *value == "1" {
                    remote_missing = true;
                }
            }
            "evidence_status" => {
                evidence_status =
                    merge_evidence_status(evidence_status, parse_evidence_status(value));
            }
            "detail" | "reason" if !value.is_empty() => {
                detail = Some((*value).to_owned());
            }
            other => {
                apply_named_counter(other, value, &mut counts, &mut substrate_present);
            }
        }
    }

    let mut record = build_settled_profile_record(
        trace_id,
        counts,
        substrate_present,
        evidence_status,
        remote_missing,
        detail,
    );
    record.settled = line.contains(WORK_DIAGNOSTICS_MESSAGE);
    Some(record)
}

/// Parses a `ProfileFamily::emit` `profile="..."` whitespace-separated event
/// blob (`Operator.metric=123` or `metric=123`) into `counts`.
fn apply_profile_events_blob(blob: &str, counts: &mut WorkCounts, substrate_present: &mut u16) {
    for token in blob.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            apply_named_counter(key, value, counts, substrate_present);
        }
    }
}

/// Sets a single top-level pinned work-diagnostic, substrate counter, or
/// per-stage timing on `counts`, recording its explicit presence bit.
fn set_named_counter(key: &str, value: u64, counts: &mut WorkCounts, substrate_present: &mut u16) {
    match key {
        PREPARED_TILES_CONSUMED_KEY => counts.prepared_tiles_consumed = Some(value),
        GENERIC_DECODE_SPANS_KEY => counts.generic_decode_spans = Some(value),
        CODE_DOMAIN_ROWS_KEY => counts.code_domain_rows = Some(value),
        DEFERRED_MATERIALIZATIONS_KEY => counts.deferred_materializations = Some(value),
        FULL_STRING_FALLBACK_ROWS_KEY => counts.full_string_fallback_rows = Some(value),
        FUSED_DISTINCT_RIDER_ROWS_KEY => counts.fused_distinct_rider_rows = Some(value),
        TWO_PASS_ADMITTED_KEYS_KEY => counts.two_pass_admitted_keys = Some(value),
        TWO_PASS_ELIMINATED_ROWS_KEY => counts.two_pass_eliminated_rows = Some(value),
        TWO_PASS_DECLINED_KEY => counts.two_pass_declined = Some(value),
        TOPK_PAYLOAD_ROWS_GATHERED_KEY => counts.topk_payload_rows_gathered = Some(value),
        UNORDERED_LIMIT_LOCKED_GROUPS_KEY => counts.unordered_limit_locked_groups = Some(value),
        SCANS_BUILT_KEY => {
            counts.scans_built = value;
            *substrate_present |= BIT_SCANS_BUILT;
        }
        FILES_OPENED_KEY => {
            counts.files_opened = value;
            *substrate_present |= BIT_FILES_OPENED;
        }
        SEGMENTS_SCANNED_KEY => {
            counts.segments_scanned = value;
            *substrate_present |= BIT_SEGMENTS_SCANNED;
        }
        BYTES_READ_KEY => {
            counts.bytes_read = value;
            *substrate_present |= BIT_BYTES_READ;
        }
        HASHES_COMPUTED_KEY => {
            counts.hashes_computed = value;
            *substrate_present |= BIT_HASHES_COMPUTED;
        }
        DICT_SLICES_MATERIALIZED_KEY => {
            counts.dict_slices_materialized = value;
            *substrate_present |= BIT_DICT_SLICES_MATERIALIZED;
        }
        SCAN_SCHEDULE_NS_KEY => {
            counts.scan_schedule_ns = value;
            *substrate_present |= BIT_SCAN_SCHEDULE_NS;
        }
        DECODE_NS_KEY => {
            counts.decode_ns = value;
            *substrate_present |= BIT_DECODE_NS;
        }
        INGEST_NS_KEY => {
            counts.ingest_ns = value;
            *substrate_present |= BIT_INGEST_NS;
        }
        MERGE_NS_KEY => {
            counts.merge_ns = value;
            *substrate_present |= BIT_MERGE_NS;
        }
        CURRENT_RSS_BYTES_KEY => counts.current_rss_bytes = Some(value),
        PEAK_RSS_BYTES_KEY => counts.peak_rss_bytes = Some(value),
        _ => {}
    }
}

/// Accumulates a single `key=value` counter or stage timing into `counts` when
/// `key` matches one of the pinned diagnostic metric names (bare or
/// `<Operator>.<name>`), recording its explicit presence bit.
fn apply_named_counter(
    key: &str,
    value: &str,
    counts: &mut WorkCounts,
    substrate_present: &mut u16,
) {
    let metric_name = key.rsplit_once('.').map_or(key, |(_, suffix)| suffix);
    let Some(parsed) = parse_u64_or_ns(value) else {
        return;
    };
    match metric_name {
        PREPARED_TILES_CONSUMED_KEY => {
            counts.prepared_tiles_consumed = Some(
                counts
                    .prepared_tiles_consumed
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        GENERIC_DECODE_SPANS_KEY => {
            counts.generic_decode_spans = Some(
                counts
                    .generic_decode_spans
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        CODE_DOMAIN_ROWS_KEY => {
            counts.code_domain_rows =
                Some(counts.code_domain_rows.unwrap_or(0).saturating_add(parsed));
        }
        DEFERRED_MATERIALIZATIONS_KEY => {
            counts.deferred_materializations = Some(
                counts
                    .deferred_materializations
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        FULL_STRING_FALLBACK_ROWS_KEY => {
            counts.full_string_fallback_rows = Some(
                counts
                    .full_string_fallback_rows
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        FUSED_DISTINCT_RIDER_ROWS_KEY => {
            counts.fused_distinct_rider_rows = Some(
                counts
                    .fused_distinct_rider_rows
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        TWO_PASS_ADMITTED_KEYS_KEY => {
            counts.two_pass_admitted_keys = Some(
                counts
                    .two_pass_admitted_keys
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        TWO_PASS_ELIMINATED_ROWS_KEY => {
            counts.two_pass_eliminated_rows = Some(
                counts
                    .two_pass_eliminated_rows
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        TWO_PASS_DECLINED_KEY => {
            counts.two_pass_declined =
                Some(counts.two_pass_declined.unwrap_or(0).saturating_add(parsed));
        }
        TOPK_PAYLOAD_ROWS_GATHERED_KEY => {
            counts.topk_payload_rows_gathered = Some(
                counts
                    .topk_payload_rows_gathered
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        UNORDERED_LIMIT_LOCKED_GROUPS_KEY => {
            counts.unordered_limit_locked_groups = Some(
                counts
                    .unordered_limit_locked_groups
                    .unwrap_or(0)
                    .saturating_add(parsed),
            );
        }
        SCANS_BUILT_KEY => {
            counts.scans_built = counts.scans_built.saturating_add(parsed);
            *substrate_present |= BIT_SCANS_BUILT;
        }
        FILES_OPENED_KEY => {
            counts.files_opened = counts.files_opened.saturating_add(parsed);
            *substrate_present |= BIT_FILES_OPENED;
        }
        SEGMENTS_SCANNED_KEY => {
            counts.segments_scanned = counts.segments_scanned.saturating_add(parsed);
            *substrate_present |= BIT_SEGMENTS_SCANNED;
        }
        BYTES_READ_KEY => {
            counts.bytes_read = counts.bytes_read.saturating_add(parsed);
            *substrate_present |= BIT_BYTES_READ;
        }
        HASHES_COMPUTED_KEY => {
            counts.hashes_computed = counts.hashes_computed.saturating_add(parsed);
            *substrate_present |= BIT_HASHES_COMPUTED;
        }
        DICT_SLICES_MATERIALIZED_KEY => {
            counts.dict_slices_materialized =
                counts.dict_slices_materialized.saturating_add(parsed);
            *substrate_present |= BIT_DICT_SLICES_MATERIALIZED;
        }
        SCAN_SCHEDULE_NS_KEY => {
            counts.scan_schedule_ns = counts.scan_schedule_ns.saturating_add(parsed);
            *substrate_present |= BIT_SCAN_SCHEDULE_NS;
        }
        DECODE_NS_KEY => {
            counts.decode_ns = counts.decode_ns.saturating_add(parsed);
            *substrate_present |= BIT_DECODE_NS;
        }
        INGEST_NS_KEY => {
            counts.ingest_ns = counts.ingest_ns.saturating_add(parsed);
            *substrate_present |= BIT_INGEST_NS;
        }
        MERGE_NS_KEY => {
            counts.merge_ns = counts.merge_ns.saturating_add(parsed);
            *substrate_present |= BIT_MERGE_NS;
        }
        CURRENT_RSS_BYTES_KEY => {
            counts.current_rss_bytes = Some(parsed);
        }
        PEAK_RSS_BYTES_KEY => {
            counts.peak_rss_bytes = Some(
                counts
                    .peak_rss_bytes
                    .map_or(parsed, |prev| prev.max(parsed)),
            );
        }
        _ => {}
    }
}

/// Extracts `key=value` and `key="quoted value"` pairs from a plain
/// `tracing_subscriber::fmt` log line, including fields inside `{...}` span
/// blocks.
fn extract_key_values(line: &str) -> Vec<(&str, &str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0;

    while i < len {
        // Skip separators outside tokens.
        while i < len
            && matches!(
                bytes[i],
                b' ' | b'\t' | b',' | b'{' | b'}' | b';' | b':' | b'(' | b')'
            )
        {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Scan key until '=', whitespace, or structural delimiter.
        let key_start = i;
        while i < len
            && !matches!(
                bytes[i],
                b'=' | b' ' | b'\t' | b',' | b'{' | b'}' | b';' | b'"'
            )
        {
            i += 1;
        }
        let key_end = i;
        if i >= len || bytes[i] != b'=' || key_start == key_end {
            // Not a key=value token; advance past delimiter or quoted string.
            if i < len && bytes[i] == b'"' {
                i += 1;
                while i < len && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < len {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if i < len {
                    i += 1;
                }
            } else if i < len {
                i += 1;
            }
            continue;
        }
        // Consume '='.
        i += 1;
        let key = &line[key_start..key_end];
        if i >= len {
            break;
        }

        let value = if bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let val_end = i;
            if i < len {
                i += 1;
            }
            &line[val_start..val_end]
        } else {
            let val_start = i;
            while i < len && !matches!(bytes[i], b' ' | b'\t' | b',' | b'}' | b';' | b')') {
                i += 1;
            }
            &line[val_start..i]
        };

        out.push((key, value));
    }

    out
}
