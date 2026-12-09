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

use std::collections::{BTreeMap, HashSet};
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

/// All 11 pinned Phase 3 REQ-011 work-diagnostic counter keys.
const ALL_WORK_COUNTER_KEYS: [&str; 11] = [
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
];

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
    /// Additional phase-specific work counters folded from the settled profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, u64>,
}

impl WorkCounts {
    /// Returns `true` if at least one REQ-011 work counter or extra counter was
    /// observed on the settled profile.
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
        query_id: usize,
        run_idx: usize,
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
                partial,
                detail,
            } => Self::Observed {
                counts,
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
                partial: inc_partial,
                detail: inc_detail,
            } => {
                let Self::Observed {
                    counts,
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
                merge_work_counts(counts, *inc_counts, conflict);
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
    repetitions: Vec<RegisteredRepetition>,
    settled_by_trace_id: BTreeMap<String, SettledState>,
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
            trace_id: trace_id.to_ascii_lowercase(),
        });
    }

    /// Registers a repetition for which work diagnostics are not applicable.
    pub fn register_not_applicable(
        &mut self,
        query_id: usize,
        run_idx: usize,
        reason: impl Into<String>,
    ) {
        self.repetitions.push(RegisteredRepetition::NotApplicable {
            query_id,
            run_idx,
            reason: reason.into(),
        });
    }

    /// Ingests one parsed [`SettledProfileRecord`], keyed strictly by
    /// `record.trace_id` (never arrival order).
    ///
    /// If multiple log lines share the same `trace_id` (for example, both a
    /// `bifrost.oracle.stream` span event and an `Oracle query profile` event),
    /// missing counter fields are filled from the richer record without
    /// double-counting; conflicting values for the same counter mark the entry
    /// partial with a conflict detail.
    pub fn ingest_settled_record(&mut self, record: SettledProfileRecord) {
        let trace_id = record.trace_id.to_ascii_lowercase();
        if trace_id.is_empty() {
            return;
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
    #[must_use]
    pub fn finalize(&self) -> WorkDiagnosticsReport {
        let mut matched_trace_ids: HashSet<&str> = HashSet::new();
        let mut repetitions = Vec::with_capacity(self.repetitions.len());

        for registration in &self.repetitions {
            match registration {
                RegisteredRepetition::NotApplicable {
                    query_id,
                    run_idx,
                    reason,
                } => {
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
                    let Some(entry) = self.settled_by_trace_id.get(trace_id.as_str()) else {
                        repetitions.push(RepetitionWorkEvidence {
                            query_id: *query_id,
                            run_idx: *run_idx,
                            trace_id: Some(trace_id.clone()),
                            status: EvidenceStatus::Unavailable,
                            counts: WorkCounts::default(),
                            reason: Some(
                                "no settled QueryProfile record matched trace_id".to_owned(),
                            ),
                        });
                        continue;
                    };
                    matched_trace_ids.insert(trace_id.as_str());

                    let (status, counts, reason) = match entry {
                        SettledState::Unavailable { detail } => (
                            EvidenceStatus::Unavailable,
                            WorkCounts::default(),
                            detail.clone(),
                        ),
                        SettledState::Observed {
                            counts,
                            partial,
                            conflict,
                            detail,
                        } => {
                            let has_prepared = counts.prepared_tiles_consumed.is_some();
                            let has_generic = counts.generic_decode_spans.is_some();
                            if *conflict || *partial {
                                (EvidenceStatus::Partial, (**counts).clone(), detail.clone())
                            } else if !counts.has_any_counter() {
                                (
                                    EvidenceStatus::Unavailable,
                                    WorkCounts::default(),
                                    detail.clone().or_else(|| {
                                        Some(
                                            "matched settled profile carried no work-diagnostic counters"
                                                .to_owned(),
                                        )
                                    }),
                                )
                            } else if !has_prepared || !has_generic {
                                (
                                    EvidenceStatus::Partial,
                                    (**counts).clone(),
                                    detail.clone().or_else(|| {
                                        Some(
                                            "settled profile omitted one or more expected work counters"
                                                .to_owned(),
                                        )
                                    }),
                                )
                            } else {
                                (EvidenceStatus::Complete, (**counts).clone(), None)
                            }
                        }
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
            .filter(|trace_id| !matched_trace_ids.contains(trace_id.as_str()))
            .count();

        WorkDiagnosticsReport {
            schema_version: WORK_DIAGNOSTICS_SCHEMA_VERSION,
            repetitions,
            unmatched_profile_records,
        }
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
/// flagging `conflict` when both records provide differing values for the same
/// counter.
fn merge_work_counts(target: &mut WorkCounts, incoming: WorkCounts, conflict: &mut bool) {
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
            partial,
            detail,
        }
    };
    SettledProfileRecord { trace_id, evidence }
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
    if let Some(profile_str) = lookup_json_str(obj, fields, "profile") {
        apply_profile_events_blob(&profile_str, &mut counts);
    }
    for key in ALL_WORK_COUNTER_KEYS {
        if let Some(v) = lookup_json_u64(obj, fields, key) {
            set_named_counter(key, v, &mut counts);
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

    Some(build_settled_profile_record(
        trace_id,
        counts,
        evidence_status,
        remote_missing,
        detail,
    ))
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

/// Extracts an unsigned integer from a JSON tracing field (numeric or string).
fn lookup_json_u64(
    obj: &serde_json::Map<String, serde_json::Value>,
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<u64> {
    let val = lookup_json_field(obj, fields, key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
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

/// Parses a plain `tracing_subscriber::fmt` key-value log line into a
/// [`SettledProfileRecord`].
fn parse_text_profile_record(line: &str) -> Option<SettledProfileRecord> {
    if !is_oracle_profile_marker(line) {
        return None;
    }

    let kvs = extract_key_values(line);
    let trace_id = kvs
        .iter()
        .find_map(|(k, v)| (*k == "trace_id" && !v.is_empty()).then_some(*v))?
        .to_ascii_lowercase();

    let mut counts = WorkCounts::default();
    let mut evidence_status: Option<EvidenceStatus> = None;
    let mut remote_missing = false;
    let mut detail: Option<String> = None;

    for (key, value) in &kvs {
        match *key {
            "profile" => apply_profile_events_blob(value, &mut counts),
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
            | UNORDERED_LIMIT_LOCKED_GROUPS_KEY => {
                if let Ok(parsed) = value.parse::<u64>() {
                    set_named_counter(key, parsed, &mut counts);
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
                apply_named_counter(other, value, &mut counts);
            }
        }
    }

    Some(build_settled_profile_record(
        trace_id,
        counts,
        evidence_status,
        remote_missing,
        detail,
    ))
}

/// Parses a `ProfileFamily::emit` `profile="..."` whitespace-separated event
/// blob (`Operator.metric=123` or `metric=123`) into `counts`.
fn apply_profile_events_blob(blob: &str, counts: &mut WorkCounts) {
    for token in blob.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            apply_named_counter(key, value, counts);
        }
    }
}

/// Sets a single top-level pinned work-diagnostic counter on `counts`.
fn set_named_counter(key: &str, value: u64, counts: &mut WorkCounts) {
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
        _ => {}
    }
}

/// Accumulates a single `key=value` counter into `counts` when `key` matches
/// one of the pinned work-diagnostic counter names (bare or `<Operator>.<name>`).
fn apply_named_counter(key: &str, value: &str, counts: &mut WorkCounts) {
    let metric_name = key.rsplit_once('.').map_or(key, |(_, suffix)| suffix);
    let Ok(parsed) = value.parse::<u64>() else {
        return;
    };
    let slot = match metric_name {
        PREPARED_TILES_CONSUMED_KEY => &mut counts.prepared_tiles_consumed,
        GENERIC_DECODE_SPANS_KEY => &mut counts.generic_decode_spans,
        CODE_DOMAIN_ROWS_KEY => &mut counts.code_domain_rows,
        DEFERRED_MATERIALIZATIONS_KEY => &mut counts.deferred_materializations,
        FULL_STRING_FALLBACK_ROWS_KEY => &mut counts.full_string_fallback_rows,
        FUSED_DISTINCT_RIDER_ROWS_KEY => &mut counts.fused_distinct_rider_rows,
        TWO_PASS_ADMITTED_KEYS_KEY => &mut counts.two_pass_admitted_keys,
        TWO_PASS_ELIMINATED_ROWS_KEY => &mut counts.two_pass_eliminated_rows,
        TWO_PASS_DECLINED_KEY => &mut counts.two_pass_declined,
        TOPK_PAYLOAD_ROWS_GATHERED_KEY => &mut counts.topk_payload_rows_gathered,
        UNORDERED_LIMIT_LOCKED_GROUPS_KEY => &mut counts.unordered_limit_locked_groups,
        _ => return,
    };
    *slot = Some(slot.unwrap_or(0).saturating_add(parsed));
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
