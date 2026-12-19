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

/// Current default schema version for `work_diagnostics.json`.
pub const WORK_DIAGNOSTICS_SCHEMA_VERSION: u32 = 1;

/// Schema v2 version for `work_diagnostics.json` carrying physical observation
/// families (`WorkCountsV2`) alongside preserved v1 counters.
pub const WORK_DIAGNOSTICS_SCHEMA_VERSION_V2: u32 = 2;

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
    #[serde(alias = "inapplicable")]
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

/// Per-cache-owner schema v2 observation counters.
///
/// Every counter stays `Option<u64>` so omitted fields remain distinct from
/// explicit zero observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheOwnerWorkCounts {
    /// Total cache lookups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookups: Option<u64>,
    /// Cache hits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hits: Option<u64>,
    /// Cache misses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misses: Option<u64>,
    /// Cache admissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admissions: Option<u64>,
    /// Cache admission refusals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusals: Option<u64>,
    /// Entry rebuilds triggered after miss or eviction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilds: Option<u64>,
    /// Evictions performed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evictions: Option<u64>,
    /// Retained bytes at query/window start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_start_bytes: Option<u64>,
    /// Retained bytes at query/window end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_end_bytes: Option<u64>,
    /// Peak retained bytes observed during query/window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_retained_bytes: Option<u64>,
}

impl CacheOwnerWorkCounts {
    /// Returns `true` when at least one cache observation is present.
    #[must_use]
    pub const fn has_any(&self) -> bool {
        self.lookups.is_some()
            || self.hits.is_some()
            || self.misses.is_some()
            || self.admissions.is_some()
            || self.refusals.is_some()
            || self.rebuilds.is_some()
            || self.evictions.is_some()
            || self.retained_start_bytes.is_some()
            || self.retained_end_bytes.is_some()
            || self.peak_retained_bytes.is_some()
    }

    /// Merges `incoming` cache counters into `self`, flagging `conflict` when
    /// both records report differing additive values and taking the maximum
    /// for `peak_retained_bytes`.
    fn merge_from(&mut self, incoming: &Self, conflict: &mut bool) {
        merge_counter_field(&mut self.lookups, incoming.lookups, conflict);
        merge_counter_field(&mut self.hits, incoming.hits, conflict);
        merge_counter_field(&mut self.misses, incoming.misses, conflict);
        merge_counter_field(&mut self.admissions, incoming.admissions, conflict);
        merge_counter_field(&mut self.refusals, incoming.refusals, conflict);
        merge_counter_field(&mut self.rebuilds, incoming.rebuilds, conflict);
        merge_counter_field(&mut self.evictions, incoming.evictions, conflict);
        merge_counter_field(
            &mut self.retained_start_bytes,
            incoming.retained_start_bytes,
            conflict,
        );
        merge_counter_field(
            &mut self.retained_end_bytes,
            incoming.retained_end_bytes,
            conflict,
        );
        merge_max_field(&mut self.peak_retained_bytes, incoming.peak_retained_bytes);
    }
}

/// Source-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcesWorkCounts {
    /// Source acquisitions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquisitions: Option<u64>,
    /// Source rebinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebinds: Option<u64>,
    /// Stream builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_builds: Option<u64>,
    /// Stream reopens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_reopens: Option<u64>,
    /// Cursor resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_resets: Option<u64>,
}

/// Decode-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeWorkCounts {
    /// Restart-block resolutions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_resolutions: Option<u64>,
    /// Restart-block revisits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_revisits: Option<u64>,
    /// Decoded values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_values: Option<u64>,
    /// Decompressed bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decompressed_bytes: Option<u64>,
    /// Fallback rows decoded outside fast paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_rows: Option<u64>,
}

/// Dictionary-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictionaryWorkCounts {
    /// Dictionary entries evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_entries: Option<u64>,
    /// Dictionary expansions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expansions: Option<u64>,
    /// Materialized dictionary bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialized_bytes: Option<u64>,
    /// Dictionary code lookups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_lookups: Option<u64>,
    /// Dictionary reconstructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconstructions: Option<u64>,
}

/// Payload-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadWorkCounts {
    /// Payload rows requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_rows: Option<u64>,
    /// Payload rows gathered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gathered_rows: Option<u64>,
    /// Payload bytes materialized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub materialized_bytes: Option<u64>,
    /// Winning rows retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winners: Option<u64>,
    /// Gather batches executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gather_batches: Option<u64>,
}

/// Spill-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillWorkCounts {
    /// Spill events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<u64>,
    /// Bytes written to spill storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    /// Bytes read from spill storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    /// Spill partitions created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partitions: Option<u64>,
}

/// Recovery-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryWorkCounts {
    /// Rows replayed during recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_rows: Option<u64>,
    /// Bytes replayed during recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_bytes: Option<u64>,
    /// Subdivisions triggered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdivisions: Option<u64>,
    /// Execution retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_retries: Option<u64>,
    /// Admission retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_retries: Option<u64>,
}

/// Hashing-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HashingWorkCounts {
    /// Hash lookups performed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookups: Option<u64>,
    /// Probe steps traversed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_steps: Option<u64>,
    /// Maximum probe chain length observed (maximum fold).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chain: Option<u64>,
    /// Routing collisions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_collisions: Option<u64>,
    /// Key-image comparisons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_image_comparisons: Option<u64>,
    /// Rows rehashed during resize.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rehash_rows: Option<u64>,
}

/// Arrow conversion-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArrowWorkCounts {
    /// Cast batches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast_batches: Option<u64>,
    /// Cast rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast_rows: Option<u64>,
    /// Physical input bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_input_bytes: Option<u64>,
    /// Physical output bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_output_bytes: Option<u64>,
}

/// Metadata-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataWorkCounts {
    /// Granules answered directly from metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_granules: Option<u64>,
    /// Granules declined by metadata answering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declined_granules: Option<u64>,
    /// Rows answered directly from metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_rows: Option<u64>,
    /// Residual rows scanned after metadata pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_scanned_rows: Option<u64>,
}

/// Condition-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionsWorkCounts {
    /// Known-none condition evaluations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_none: Option<u64>,
    /// Known-all condition evaluations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_all: Option<u64>,
    /// Known-mixed condition evaluations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_mixed: Option<u64>,
    /// Unknown condition evaluations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<u64>,
    /// Rows reusing cached condition evaluations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_rows: Option<u64>,
}

/// Execution-owner schema v2 physical observations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionWorkCounts {
    /// Physical input rows entering execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_input_rows: Option<u64>,
    /// Rows passing selection predicates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_rows: Option<u64>,
    /// Rows emitted by execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_rows: Option<u64>,
    /// Peak active workers observed (maximum fold).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_workers: Option<u64>,
    /// Useful worker overlap observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub useful_overlap: Option<u64>,
}

/// Terminal execution outcome emitted on a settled profile record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    /// Query completed and settled successfully.
    Succeeded,
    /// Query settled with an execution error.
    Failed,
    /// Query settled due to cancellation.
    Cancelled,
    /// Profile was dropped before explicit settlement.
    Abandoned,
    /// Terminal outcome was not observed.
    #[default]
    Unavailable,
}

/// Execution provenance recorded on a [`WorkDiagnosticsReport`] so control
/// comparisons validate equivalent workload parameters before emitting deltas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionProvenance {
    /// Workload identifier (for example `"clickbench"`).
    pub workload: String,
    /// Number of dataset partitions selected (`1..=100`).
    pub files: usize,
    /// Optional explicit query subset; `None` means all queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<usize>>,
    /// Configured repetition count per query (cold + warm runs).
    pub runs: usize,
    /// Whether the tuned physical layout and compaction mode was enabled.
    pub tuned: bool,
    /// Capture mode label (for example `"diagnostics"`, `"profile:cpu"`).
    pub capture_mode: String,
    /// Verified dataset row count, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_rows: Option<u64>,
    /// Optional git commit SHA for the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the working tree had uncommitted modifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
}

/// Schema v2 physical observation families parsed alongside v1 counters.
///
/// Missing families and fields remain `None` so unobserved work is never
/// coerced to `0`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCountsV2 {
    /// Terminal execution outcome carried by the v2 profile payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_outcome: Option<TerminalOutcome>,
    /// Schema v2 source observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<SourcesWorkCounts>,
    /// Schema v2 decode observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode: Option<DecodeWorkCounts>,
    /// Schema v2 dictionary observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dictionary: Option<DictionaryWorkCounts>,
    /// Schema v2 payload observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<PayloadWorkCounts>,
    /// Schema v2 spill observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill: Option<SpillWorkCounts>,
    /// Schema v2 recovery observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryWorkCounts>,
    /// Schema v2 hashing observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hashing: Option<HashingWorkCounts>,
    /// Schema v2 Arrow conversion observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrow: Option<ArrowWorkCounts>,
    /// Schema v2 metadata observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<MetadataWorkCounts>,
    /// Schema v2 condition observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<ConditionsWorkCounts>,
    /// Schema v2 execution observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionWorkCounts>,
    /// Per-cache-owner schema v2 observations keyed by canonical owner name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub caches: BTreeMap<String, CacheOwnerWorkCounts>,
}

impl WorkCountsV2 {
    /// Returns every observed or declared dotted scalar counter in stable order
    /// for work-delta comparisons.
    #[must_use]
    pub fn named_counters(&self) -> Vec<(String, Option<u64>)> {
        let mut out = Vec::new();
        self.push_scalar_families(&mut out);
        for (owner, cache) in &self.caches {
            for (name, val) in [
                ("lookups", cache.lookups),
                ("hits", cache.hits),
                ("misses", cache.misses),
                ("admissions", cache.admissions),
                ("refusals", cache.refusals),
                ("rebuilds", cache.rebuilds),
                ("evictions", cache.evictions),
                ("retained_start_bytes", cache.retained_start_bytes),
                ("retained_end_bytes", cache.retained_end_bytes),
                ("peak_retained_bytes", cache.peak_retained_bytes),
            ] {
                if val.is_some() {
                    out.push((format!("caches.{owner}.{name}"), val));
                }
            }
        }
        out
    }

    /// Pushes all non-`None` scalar v2 family fields in deterministic order.
    fn push_scalar_families(&self, out: &mut Vec<(String, Option<u64>)>) {
        self.push_scalar_families_a(out);
        self.push_scalar_families_b(out);
    }

    /// Pushes `sources`, `decode`, `dictionary`, `payload`, `spill`, and
    /// `recovery` v2 counters.
    fn push_scalar_families_a(&self, out: &mut Vec<(String, Option<u64>)>) {
        if let Some(s) = &self.sources {
            push_v2_fields(
                out,
                "sources",
                &[
                    ("acquisitions", s.acquisitions),
                    ("rebinds", s.rebinds),
                    ("stream_builds", s.stream_builds),
                    ("stream_reopens", s.stream_reopens),
                    ("cursor_resets", s.cursor_resets),
                ],
            );
        }
        if let Some(d) = &self.decode {
            push_v2_fields(
                out,
                "decode",
                &[
                    ("restart_resolutions", d.restart_resolutions),
                    ("restart_revisits", d.restart_revisits),
                    ("decoded_values", d.decoded_values),
                    ("decompressed_bytes", d.decompressed_bytes),
                    ("fallback_rows", d.fallback_rows),
                ],
            );
        }
        if let Some(d) = &self.dictionary {
            push_v2_fields(
                out,
                "dictionary",
                &[
                    ("evaluated_entries", d.evaluated_entries),
                    ("expansions", d.expansions),
                    ("materialized_bytes", d.materialized_bytes),
                    ("code_lookups", d.code_lookups),
                    ("reconstructions", d.reconstructions),
                ],
            );
        }
        if let Some(p) = &self.payload {
            push_v2_fields(
                out,
                "payload",
                &[
                    ("requested_rows", p.requested_rows),
                    ("gathered_rows", p.gathered_rows),
                    ("materialized_bytes", p.materialized_bytes),
                    ("winners", p.winners),
                    ("gather_batches", p.gather_batches),
                ],
            );
        }
        if let Some(s) = &self.spill {
            push_v2_fields(
                out,
                "spill",
                &[
                    ("events", s.events),
                    ("bytes_written", s.bytes_written),
                    ("bytes_read", s.bytes_read),
                    ("partitions", s.partitions),
                ],
            );
        }
        if let Some(r) = &self.recovery {
            push_v2_fields(
                out,
                "recovery",
                &[
                    ("replay_rows", r.replay_rows),
                    ("replay_bytes", r.replay_bytes),
                    ("subdivisions", r.subdivisions),
                    ("execution_retries", r.execution_retries),
                    ("admission_retries", r.admission_retries),
                ],
            );
        }
    }

    /// Pushes `hashing`, `arrow`, `metadata`, `conditions`, and `execution` v2
    /// counters.
    fn push_scalar_families_b(&self, out: &mut Vec<(String, Option<u64>)>) {
        if let Some(h) = &self.hashing {
            push_v2_fields(
                out,
                "hashing",
                &[
                    ("lookups", h.lookups),
                    ("probe_steps", h.probe_steps),
                    ("max_chain", h.max_chain),
                    ("routing_collisions", h.routing_collisions),
                    ("key_image_comparisons", h.key_image_comparisons),
                    ("rehash_rows", h.rehash_rows),
                ],
            );
        }
        if let Some(a) = &self.arrow {
            push_v2_fields(
                out,
                "arrow",
                &[
                    ("cast_batches", a.cast_batches),
                    ("cast_rows", a.cast_rows),
                    ("physical_input_bytes", a.physical_input_bytes),
                    ("physical_output_bytes", a.physical_output_bytes),
                ],
            );
        }
        if let Some(m) = &self.metadata {
            push_v2_fields(
                out,
                "metadata",
                &[
                    ("answered_granules", m.answered_granules),
                    ("declined_granules", m.declined_granules),
                    ("answered_rows", m.answered_rows),
                    ("residual_scanned_rows", m.residual_scanned_rows),
                ],
            );
        }
        if let Some(c) = &self.conditions {
            push_v2_fields(
                out,
                "conditions",
                &[
                    ("known_none", c.known_none),
                    ("known_all", c.known_all),
                    ("known_mixed", c.known_mixed),
                    ("unknown", c.unknown),
                    ("reused_rows", c.reused_rows),
                ],
            );
        }
        if let Some(e) = &self.execution {
            push_v2_fields(
                out,
                "execution",
                &[
                    ("physical_input_rows", e.physical_input_rows),
                    ("selected_rows", e.selected_rows),
                    ("emitted_rows", e.emitted_rows),
                    ("active_workers", e.active_workers),
                    ("useful_overlap", e.useful_overlap),
                ],
            );
        }
    }

    /// Returns `true` when at least one v2 observation field is `Some(_)`.
    #[must_use]
    pub fn has_any_counter(&self) -> bool {
        !self.named_counters().is_empty() || self.caches.values().any(CacheOwnerWorkCounts::has_any)
    }

    /// Merges `incoming` v2 observations into `self`, flagging `conflict` when
    /// both records explicitly report differing values for an additive counter.
    fn merge_from(&mut self, incoming: &Self, conflict: &mut bool) {
        self.terminal_outcome =
            merge_terminal_outcome(self.terminal_outcome, incoming.terminal_outcome);
        self.merge_sources_decode_dict(incoming, conflict);
        self.merge_payload_spill_recovery_hash(incoming, conflict);
        self.merge_arrow_meta_cond_exec(incoming, conflict);
        for (owner, inc_cache) in &incoming.caches {
            self.caches
                .entry(owner.clone())
                .or_default()
                .merge_from(inc_cache, conflict);
        }
    }

    /// Merges `sources`, `decode`, and `dictionary` families from `incoming`.
    fn merge_sources_decode_dict(&mut self, incoming: &Self, conflict: &mut bool) {
        if let Some(inc) = &incoming.sources {
            let t = self.sources.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.acquisitions, inc.acquisitions, conflict);
            merge_counter_field(&mut t.rebinds, inc.rebinds, conflict);
            merge_counter_field(&mut t.stream_builds, inc.stream_builds, conflict);
            merge_counter_field(&mut t.stream_reopens, inc.stream_reopens, conflict);
            merge_counter_field(&mut t.cursor_resets, inc.cursor_resets, conflict);
        }
        if let Some(inc) = &incoming.decode {
            let t = self.decode.get_or_insert_with(Default::default);
            merge_counter_field(
                &mut t.restart_resolutions,
                inc.restart_resolutions,
                conflict,
            );
            merge_counter_field(&mut t.restart_revisits, inc.restart_revisits, conflict);
            merge_counter_field(&mut t.decoded_values, inc.decoded_values, conflict);
            merge_counter_field(&mut t.decompressed_bytes, inc.decompressed_bytes, conflict);
            merge_counter_field(&mut t.fallback_rows, inc.fallback_rows, conflict);
        }
        if let Some(inc) = &incoming.dictionary {
            let t = self.dictionary.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.evaluated_entries, inc.evaluated_entries, conflict);
            merge_counter_field(&mut t.expansions, inc.expansions, conflict);
            merge_counter_field(&mut t.materialized_bytes, inc.materialized_bytes, conflict);
            merge_counter_field(&mut t.code_lookups, inc.code_lookups, conflict);
            merge_counter_field(&mut t.reconstructions, inc.reconstructions, conflict);
        }
    }

    /// Merges `payload`, `spill`, `recovery`, and `hashing` families from `incoming`.
    fn merge_payload_spill_recovery_hash(&mut self, incoming: &Self, conflict: &mut bool) {
        if let Some(inc) = &incoming.payload {
            let t = self.payload.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.requested_rows, inc.requested_rows, conflict);
            merge_counter_field(&mut t.gathered_rows, inc.gathered_rows, conflict);
            merge_counter_field(&mut t.materialized_bytes, inc.materialized_bytes, conflict);
            merge_counter_field(&mut t.winners, inc.winners, conflict);
            merge_counter_field(&mut t.gather_batches, inc.gather_batches, conflict);
        }
        if let Some(inc) = &incoming.spill {
            let t = self.spill.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.events, inc.events, conflict);
            merge_counter_field(&mut t.bytes_written, inc.bytes_written, conflict);
            merge_counter_field(&mut t.bytes_read, inc.bytes_read, conflict);
            merge_counter_field(&mut t.partitions, inc.partitions, conflict);
        }
        if let Some(inc) = &incoming.recovery {
            let t = self.recovery.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.replay_rows, inc.replay_rows, conflict);
            merge_counter_field(&mut t.replay_bytes, inc.replay_bytes, conflict);
            merge_counter_field(&mut t.subdivisions, inc.subdivisions, conflict);
            merge_counter_field(&mut t.execution_retries, inc.execution_retries, conflict);
            merge_counter_field(&mut t.admission_retries, inc.admission_retries, conflict);
        }
        if let Some(inc) = &incoming.hashing {
            let t = self.hashing.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.lookups, inc.lookups, conflict);
            merge_counter_field(&mut t.probe_steps, inc.probe_steps, conflict);
            merge_max_field(&mut t.max_chain, inc.max_chain);
            merge_counter_field(&mut t.routing_collisions, inc.routing_collisions, conflict);
            merge_counter_field(
                &mut t.key_image_comparisons,
                inc.key_image_comparisons,
                conflict,
            );
            merge_counter_field(&mut t.rehash_rows, inc.rehash_rows, conflict);
        }
    }

    /// Merges `arrow`, `metadata`, `conditions`, and `execution` families from `incoming`.
    fn merge_arrow_meta_cond_exec(&mut self, incoming: &Self, conflict: &mut bool) {
        if let Some(inc) = &incoming.arrow {
            let t = self.arrow.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.cast_batches, inc.cast_batches, conflict);
            merge_counter_field(&mut t.cast_rows, inc.cast_rows, conflict);
            merge_counter_field(
                &mut t.physical_input_bytes,
                inc.physical_input_bytes,
                conflict,
            );
            merge_counter_field(
                &mut t.physical_output_bytes,
                inc.physical_output_bytes,
                conflict,
            );
        }
        if let Some(inc) = &incoming.metadata {
            let t = self.metadata.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.answered_granules, inc.answered_granules, conflict);
            merge_counter_field(&mut t.declined_granules, inc.declined_granules, conflict);
            merge_counter_field(&mut t.answered_rows, inc.answered_rows, conflict);
            merge_counter_field(
                &mut t.residual_scanned_rows,
                inc.residual_scanned_rows,
                conflict,
            );
        }
        if let Some(inc) = &incoming.conditions {
            let t = self.conditions.get_or_insert_with(Default::default);
            merge_counter_field(&mut t.known_none, inc.known_none, conflict);
            merge_counter_field(&mut t.known_all, inc.known_all, conflict);
            merge_counter_field(&mut t.known_mixed, inc.known_mixed, conflict);
            merge_counter_field(&mut t.unknown, inc.unknown, conflict);
            merge_counter_field(&mut t.reused_rows, inc.reused_rows, conflict);
        }
        if let Some(inc) = &incoming.execution {
            let t = self.execution.get_or_insert_with(Default::default);
            merge_counter_field(
                &mut t.physical_input_rows,
                inc.physical_input_rows,
                conflict,
            );
            merge_counter_field(&mut t.selected_rows, inc.selected_rows, conflict);
            merge_counter_field(&mut t.emitted_rows, inc.emitted_rows, conflict);
            merge_max_field(&mut t.active_workers, inc.active_workers);
            merge_counter_field(&mut t.useful_overlap, inc.useful_overlap, conflict);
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
    #[serde(default)]
    pub prepared_tiles_consumed: Option<u64>,
    /// Fallback/generic decoded spans on unsupported encodings or old editions.
    #[serde(default)]
    pub generic_decode_spans: Option<u64>,
    /// Selected rows processed in the dictionary code domain without per-row
    /// full-string decoding.
    #[serde(default)]
    pub code_domain_rows: Option<u64>,
    /// Deferred dictionary-entry materializations (live-code transforms and
    /// deferred `MIN`/`MAX` output).
    #[serde(default)]
    pub deferred_materializations: Option<u64>,
    /// Selected rows that fell back to full-string processing on
    /// non-dictionary or ineligible inputs.
    #[serde(default)]
    pub full_string_fallback_rows: Option<u64>,
    /// Rows processed by fused `COUNT(DISTINCT)` riders alongside an aggregate
    /// scan.
    #[serde(default)]
    pub fused_distinct_rider_rows: Option<u64>,
    /// Group keys admitted by pass 1 of two-pass Top-K grouped admission.
    #[serde(default)]
    pub two_pass_admitted_keys: Option<u64>,
    /// Rows eliminated in pass 2 of two-pass Top-K grouped admission before
    /// payload accumulation.
    #[serde(default)]
    pub two_pass_eliminated_rows: Option<u64>,
    /// Two-pass Top-K admission attempts declined because selectivity or
    /// key-cardinality criteria were not met.
    #[serde(default)]
    pub two_pass_declined: Option<u64>,
    /// Payload rows gathered after ordered Top-K row-index selection.
    #[serde(default)]
    pub topk_payload_rows_gathered: Option<u64>,
    /// Groups locked early under unordered grouped `LIMIT` execution.
    #[serde(default)]
    pub unordered_limit_locked_groups: Option<u64>,
    /// Physical scans built during query execution.
    #[serde(default)]
    pub scans_built: Option<u64>,
    /// Storage files opened during query execution.
    #[serde(default)]
    pub files_opened: Option<u64>,
    /// Column segments scanned during query execution.
    #[serde(default)]
    pub segments_scanned: Option<u64>,
    /// Encoded bytes read during query execution.
    #[serde(default)]
    pub bytes_read: Option<u64>,
    /// Group/distinct hashes computed during query execution.
    #[serde(default)]
    pub hashes_computed: Option<u64>,
    /// Dictionary slices materialized during query execution.
    #[serde(default)]
    pub dict_slices_materialized: Option<u64>,
    /// Nanoseconds spent scheduling scan work.
    #[serde(default)]
    pub scan_schedule_ns: Option<u64>,
    /// Nanoseconds spent decoding storage segments.
    #[serde(default)]
    pub decode_ns: Option<u64>,
    /// Nanoseconds spent ingesting rows/tiles into operators.
    #[serde(default)]
    pub ingest_ns: Option<u64>,
    /// Nanoseconds spent merging partial operator states.
    #[serde(default)]
    pub merge_ns: Option<u64>,
    /// Server process current resident set size in bytes at query settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_rss_bytes: Option<u64>,
    /// Server process peak resident set size (high-water mark) in bytes at
    /// query settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_rss_bytes: Option<u64>,
    /// Optional schema v2 physical observation families.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<WorkCountsV2>,
    /// Additional phase-specific work counters folded from the settled profile.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, u64>,
}

impl WorkCounts {
    /// Returns the 21 additive producer counters (11 execution work counters,
    /// six substrate counters, four stage timings) in
    /// [`ALL_WORK_COUNTER_KEYS`] order; process RSS is excluded.
    fn producer_counters(&self) -> [(&'static str, Option<u64>); 21] {
        [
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
            (SCANS_BUILT_KEY, self.scans_built),
            (FILES_OPENED_KEY, self.files_opened),
            (SEGMENTS_SCANNED_KEY, self.segments_scanned),
            (BYTES_READ_KEY, self.bytes_read),
            (HASHES_COMPUTED_KEY, self.hashes_computed),
            (DICT_SLICES_MATERIALIZED_KEY, self.dict_slices_materialized),
            (SCAN_SCHEDULE_NS_KEY, self.scan_schedule_ns),
            (DECODE_NS_KEY, self.decode_ns),
            (INGEST_NS_KEY, self.ingest_ns),
            (MERGE_NS_KEY, self.merge_ns),
        ]
    }

    /// Returns the slot of the additive producer counter named `key`, or
    /// `None` for process RSS and unknown names.
    fn producer_counter_mut(&mut self, key: &str) -> Option<&mut Option<u64>> {
        Some(match key {
            PREPARED_TILES_CONSUMED_KEY => &mut self.prepared_tiles_consumed,
            GENERIC_DECODE_SPANS_KEY => &mut self.generic_decode_spans,
            CODE_DOMAIN_ROWS_KEY => &mut self.code_domain_rows,
            DEFERRED_MATERIALIZATIONS_KEY => &mut self.deferred_materializations,
            FULL_STRING_FALLBACK_ROWS_KEY => &mut self.full_string_fallback_rows,
            FUSED_DISTINCT_RIDER_ROWS_KEY => &mut self.fused_distinct_rider_rows,
            TWO_PASS_ADMITTED_KEYS_KEY => &mut self.two_pass_admitted_keys,
            TWO_PASS_ELIMINATED_ROWS_KEY => &mut self.two_pass_eliminated_rows,
            TWO_PASS_DECLINED_KEY => &mut self.two_pass_declined,
            TOPK_PAYLOAD_ROWS_GATHERED_KEY => &mut self.topk_payload_rows_gathered,
            UNORDERED_LIMIT_LOCKED_GROUPS_KEY => &mut self.unordered_limit_locked_groups,
            SCANS_BUILT_KEY => &mut self.scans_built,
            FILES_OPENED_KEY => &mut self.files_opened,
            SEGMENTS_SCANNED_KEY => &mut self.segments_scanned,
            BYTES_READ_KEY => &mut self.bytes_read,
            HASHES_COMPUTED_KEY => &mut self.hashes_computed,
            DICT_SLICES_MATERIALIZED_KEY => &mut self.dict_slices_materialized,
            SCAN_SCHEDULE_NS_KEY => &mut self.scan_schedule_ns,
            DECODE_NS_KEY => &mut self.decode_ns,
            INGEST_NS_KEY => &mut self.ingest_ns,
            MERGE_NS_KEY => &mut self.merge_ns,
            _ => return None,
        })
    }

    /// Returns the mandatory producer counters this observation lacks. The
    /// settled work-diagnostics record always carries all 21; process RSS is
    /// optional.
    fn missing_mandatory(&self) -> Vec<&'static str> {
        self.producer_counters()
            .into_iter()
            .filter_map(|(key, value)| value.is_none().then_some(key))
            .collect()
    }

    /// Returns `true` if at least one producer counter (including an explicit
    /// `0`), schema v2 counter, or extra counter was observed on the settled profile.
    #[must_use]
    pub fn has_any_counter(&self) -> bool {
        self.producer_counters()
            .iter()
            .any(|(_, value)| value.is_some())
            || self.v2.as_ref().is_some_and(WorkCountsV2::has_any_counter)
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
    /// Terminal execution outcome reported by the settled profile, if present.
    pub terminal_outcome: Option<TerminalOutcome>,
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
    /// Terminal execution outcome reported for this repetition, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_outcome: Option<TerminalOutcome>,
    /// Typed work counts (`None` fields when unobserved).
    pub counts: WorkCounts,
    /// Optional explanation when `status` is not [`EvidenceStatus::Complete`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional source provenance describing the log or artifact origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_provenance: Option<String>,
}

/// Typed ClickBench work-diagnostic artifact written beside CPU profiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDiagnosticsReport {
    /// Forward-compatible schema version (`1` or `2`).
    pub schema_version: u32,
    /// Per-repetition work evidence ordered by registration `(query_id, run_idx)`.
    pub repetitions: Vec<RepetitionWorkEvidence>,
    /// Number of settled profile records whose `trace_id` matched no registered
    /// repetition.
    pub unmatched_profile_records: usize,
    /// Optional source provenance describing where this artifact originated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_provenance: Option<String>,
    /// Execution provenance used to verify control compatibility before deltas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_provenance: Option<ExecutionProvenance>,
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
    Unavailable {
        terminal_outcome: Option<TerminalOutcome>,
        detail: Option<String>,
    },
    /// Settled profile observed counter evidence (complete or partial).
    Observed {
        counts: Box<WorkCounts>,
        terminal_outcome: Option<TerminalOutcome>,
        partial: bool,
        conflict: bool,
        detail: Option<String>,
    },
}

impl SettledState {
    /// Builds an initial [`SettledState`] from a normalized
    /// [`SettledProfileEvidence`] payload.
    fn from_evidence(
        evidence: SettledProfileEvidence,
        terminal_outcome: Option<TerminalOutcome>,
    ) -> Self {
        match evidence {
            SettledProfileEvidence::Unavailable { detail } => Self::Unavailable {
                terminal_outcome,
                detail,
            },
            SettledProfileEvidence::Observed {
                counts,
                partial,
                detail,
            } => Self::Observed {
                counts,
                terminal_outcome,
                partial,
                conflict: false,
                detail,
            },
        }
    }

    /// Merges an additional [`SettledProfileEvidence`] sharing the same
    /// `trace_id` monotonically, never upgrading `Unavailable` or `Partial`
    /// to `Complete`.
    fn merge(&mut self, incoming: SettledProfileEvidence, inc_outcome: Option<TerminalOutcome>) {
        match incoming {
            SettledProfileEvidence::Unavailable { detail: inc_detail } => {
                let (merged_outcome, detail) = match self {
                    Self::Unavailable {
                        terminal_outcome,
                        detail,
                    }
                    | Self::Observed {
                        terminal_outcome,
                        detail,
                        ..
                    } => (
                        merge_terminal_outcome(*terminal_outcome, inc_outcome),
                        detail.take(),
                    ),
                };
                *self = Self::Unavailable {
                    terminal_outcome: merged_outcome,
                    detail: detail.or(inc_detail),
                };
            }
            SettledProfileEvidence::Observed {
                counts: inc_counts,
                partial: inc_partial,
                detail: inc_detail,
            } => {
                let (merged_outcome, existing_counts, partial, conflict, detail) = match self {
                    Self::Unavailable {
                        terminal_outcome, ..
                    } => {
                        *terminal_outcome = merge_terminal_outcome(*terminal_outcome, inc_outcome);
                        return;
                    }
                    Self::Observed {
                        counts,
                        terminal_outcome,
                        partial,
                        conflict,
                        detail,
                    } => (terminal_outcome, counts, partial, conflict, detail),
                };
                *merged_outcome = merge_terminal_outcome(*merged_outcome, inc_outcome);
                *partial |= inc_partial;
                if detail.is_none() {
                    *detail = inc_detail;
                }
                merge_work_counts(existing_counts, *inc_counts, conflict);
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
                self.settled_by_trace_id.insert(
                    trace_id,
                    SettledState::from_evidence(record.evidence, record.terminal_outcome),
                );
            }
            Some(existing) => existing.merge(record.evidence, record.terminal_outcome),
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
                    let matched_outcome = trace_id.as_deref().and_then(|id| {
                        matched_trace_ids.insert(id);
                        self.settled_by_trace_id.get(id).and_then(|entry| {
                            let shared = shared_trace_ids.contains(id);
                            self.classify(id, entry, shared).1
                        })
                    });
                    repetitions.push(RepetitionWorkEvidence {
                        query_id: *query_id,
                        run_idx: *run_idx,
                        trace_id: trace_id.clone(),
                        status: EvidenceStatus::NotApplicable,
                        terminal_outcome: matched_outcome,
                        counts: WorkCounts::default(),
                        reason: Some(reason.clone()),
                        source_provenance: None,
                    });
                }
                RegisteredRepetition::Tagged {
                    query_id,
                    run_idx,
                    trace_id,
                } => {
                    let (status, terminal_outcome, counts, reason) =
                        if let Some(entry) = self.settled_by_trace_id.get(trace_id.as_str()) {
                            matched_trace_ids.insert(trace_id.as_str());
                            let shared = shared_trace_ids.contains(trace_id.as_str());
                            self.classify(trace_id, entry, shared)
                        } else {
                            (
                                EvidenceStatus::Unavailable,
                                None,
                                WorkCounts::default(),
                                Some("no settled QueryProfile record matched trace_id".to_owned()),
                            )
                        };
                    repetitions.push(RepetitionWorkEvidence {
                        query_id: *query_id,
                        run_idx: *run_idx,
                        trace_id: Some(trace_id.clone()),
                        status,
                        terminal_outcome,
                        counts,
                        reason,
                        source_provenance: None,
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
            source_provenance: None,
            execution_provenance: None,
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
    ) -> (
        EvidenceStatus,
        Option<TerminalOutcome>,
        WorkCounts,
        Option<String>,
    ) {
        let (counts, terminal_outcome, partial, detail) = match entry {
            SettledState::Unavailable {
                terminal_outcome,
                detail,
            } => {
                return (
                    EvidenceStatus::Unavailable,
                    *terminal_outcome,
                    WorkCounts::default(),
                    detail.clone(),
                );
            }
            SettledState::Observed {
                counts,
                terminal_outcome,
                partial,
                conflict,
                detail,
            } => (counts, *terminal_outcome, *partial || *conflict, detail),
        };
        let partial_because = |reason: Option<String>| {
            (
                EvidenceStatus::Partial,
                terminal_outcome,
                (**counts).clone(),
                reason,
            )
        };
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
        if !counts.has_any_counter() {
            let reason = detail.clone().unwrap_or_else(|| {
                "matched settled profile carried no work-diagnostic counters".to_owned()
            });
            return (
                EvidenceStatus::Unavailable,
                terminal_outcome,
                WorkCounts::default(),
                Some(reason),
            );
        }
        let missing = counts.missing_mandatory();
        if !missing.is_empty() {
            return partial_because(Some(format!(
                "settled profile omitted mandatory producer counters: {}",
                missing.join(", ")
            )));
        }
        (
            EvidenceStatus::Complete,
            terminal_outcome,
            (**counts).clone(),
            None,
        )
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

pub(crate) fn fmt_opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| v.to_string())
}

/// Reads a `work_diagnostics.json` artifact accepting both schema v1 and v2.
///
/// # Errors
///
/// Returns an error if the file cannot be read, fails JSON deserialization, or
/// carries an unsupported `schema_version`.
pub fn load_work_diagnostics_json(path: &Path) -> Result<WorkDiagnosticsReport, String> {
    let raw = fs::read_to_string(path)
        .map_err(|error| format!("read work diagnostics artifact {}: {error}", path.display()))?;
    let mut report: WorkDiagnosticsReport = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "parse work diagnostics artifact {}: {error}",
            path.display()
        )
    })?;
    if report.schema_version != WORK_DIAGNOSTICS_SCHEMA_VERSION
        && report.schema_version != WORK_DIAGNOSTICS_SCHEMA_VERSION_V2
    {
        return Err(format!(
            "unsupported work diagnostics schema_version {} in {}; expected {WORK_DIAGNOSTICS_SCHEMA_VERSION} or {WORK_DIAGNOSTICS_SCHEMA_VERSION_V2}",
            report.schema_version,
            path.display()
        ));
    }
    if report.source_provenance.is_none() {
        report.source_provenance = Some(path.display().to_string());
    }
    Ok(report)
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
    } else if value.eq_ignore_ascii_case("not_applicable")
        || value.eq_ignore_ascii_case("inapplicable")
    {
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
fn merge_work_counts(target: &mut WorkCounts, incoming: WorkCounts, conflict: &mut bool) {
    for (key, value) in incoming.producer_counters() {
        if let Some(slot) = target.producer_counter_mut(key) {
            merge_counter_field(slot, value, conflict);
        }
    }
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
    if let Some(inc_v2) = incoming.v2 {
        target
            .v2
            .get_or_insert_with(WorkCountsV2::default)
            .merge_from(&inc_v2, conflict);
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

/// Parses a `terminal_outcome` string (snake_case or Debug variant name) into
/// [`TerminalOutcome`].
fn parse_terminal_outcome(value: &str) -> Option<TerminalOutcome> {
    if value.eq_ignore_ascii_case("succeeded") {
        Some(TerminalOutcome::Succeeded)
    } else if value.eq_ignore_ascii_case("failed") {
        Some(TerminalOutcome::Failed)
    } else if value.eq_ignore_ascii_case("cancelled") {
        Some(TerminalOutcome::Cancelled)
    } else if value.eq_ignore_ascii_case("abandoned") {
        Some(TerminalOutcome::Abandoned)
    } else if value.eq_ignore_ascii_case("unavailable") {
        Some(TerminalOutcome::Unavailable)
    } else {
        None
    }
}

/// Folds two optional [`TerminalOutcome`] values monotonically so non-success
/// terminal outcomes override `Succeeded` and observed outcomes override
/// `Unavailable`.
const fn merge_terminal_outcome(
    existing: Option<TerminalOutcome>,
    incoming: Option<TerminalOutcome>,
) -> Option<TerminalOutcome> {
    match (existing, incoming) {
        (None, other) | (other, None) => other,
        (Some(TerminalOutcome::Unavailable), Some(next)) => Some(next),
        (Some(prev), Some(TerminalOutcome::Unavailable)) => Some(prev),
        (Some(TerminalOutcome::Succeeded), Some(next)) => Some(next),
        (Some(prev), _) => Some(prev),
    }
}

/// Normalizes parsed log-line fields into a [`SettledProfileRecord`] once at
/// the parser boundary so `Unavailable` records cannot carry counts and
/// `Partial` records carry consistent status and fallback detail.
fn build_settled_profile_record(
    trace_id: String,
    counts: WorkCounts,
    evidence_status: Option<EvidenceStatus>,
    terminal_outcome: Option<TerminalOutcome>,
    remote_contribution_missing: bool,
    detail: Option<String>,
) -> SettledProfileRecord {
    let terminal_outcome = merge_terminal_outcome(
        terminal_outcome,
        counts.v2.as_ref().and_then(|v2| v2.terminal_outcome),
    );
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
    SettledProfileRecord {
        trace_id,
        evidence,
        terminal_outcome,
        settled: false,
    }
}

/// Appends every `Some` `(prefix.name, value)` pair to `out`.
fn push_v2_fields(
    out: &mut Vec<(String, Option<u64>)>,
    prefix: &str,
    items: &[(&str, Option<u64>)],
) {
    for &(name, val) in items {
        if val.is_some() {
            out.push((format!("{prefix}.{name}"), val));
        }
    }
}

/// Merges one optional maximum-valued counter from a secondary record sharing
/// the same `trace_id`, retaining the larger observed value.
fn merge_max_field(target: &mut Option<u64>, incoming: Option<u64>) {
    if let Some(next) = incoming {
        *target = Some(target.map_or(next, |prev| prev.max(next)));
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
        || lookup_json_field(obj, fields, "profile_v2").is_some()
        || lookup_json_field(obj, fields, "evidence_status").is_some()
        || lookup_json_field(obj, fields, "evidence_completeness").is_some()
        || lookup_json_field(obj, fields, "terminal_outcome").is_some();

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
    if let Some(v2_val) = lookup_json_field(obj, fields, "profile_v2") {
        counts.v2 = parse_profile_v2_value(v2_val);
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
    let evidence_status = lookup_json_str(obj, fields, "evidence_status")
        .or_else(|| lookup_json_str(obj, fields, "evidence_completeness"))
        .and_then(|s| parse_evidence_status(&s));
    let terminal_outcome =
        lookup_json_str(obj, fields, "terminal_outcome").and_then(|s| parse_terminal_outcome(&s));

    let mut record = build_settled_profile_record(
        trace_id,
        counts,
        evidence_status,
        terminal_outcome,
        remote_missing,
        detail,
    );
    record.settled = message.contains(WORK_DIAGNOSTICS_MESSAGE);
    Some(record)
}

/// Parses an embedded JSON `profile_v2` object or JSON string into
/// [`WorkCountsV2`], leaving omitted fields as `None`.
fn parse_profile_v2_value(value: &serde_json::Value) -> Option<WorkCountsV2> {
    if value.is_object() {
        return serde_json::from_value::<WorkCountsV2>(value.clone()).ok();
    }
    if let Some(raw) = value.as_str() {
        return serde_json::from_str::<WorkCountsV2>(raw).ok();
    }
    None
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
            || *k == "evidence_completeness"
            || *k == "terminal_outcome"
            || *k == "profile"
            || *k == "profile_v2"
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
    let mut evidence_status: Option<EvidenceStatus> = None;
    let mut terminal_outcome: Option<TerminalOutcome> = None;
    let mut remote_missing = false;
    let mut detail: Option<String> = None;

    for (key, value) in &kvs {
        match *key {
            "profile" => apply_profile_events_blob(value, &mut counts),
            "profile_v2" => {
                if let Ok(parsed) =
                    serde_json::from_str::<WorkCountsV2>(&value.replace("\\\"", "\""))
                {
                    counts.v2 = Some(parsed);
                }
            }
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
                    set_named_counter(key, parsed, &mut counts);
                }
            }
            "remote_contribution_missing" | "remote_missing" | "remote_fold_incomplete" => {
                if *value == "true" || *value == "1" {
                    remote_missing = true;
                }
            }
            "evidence_status" | "evidence_completeness" => {
                evidence_status =
                    merge_evidence_status(evidence_status, parse_evidence_status(value));
            }
            "terminal_outcome" => {
                terminal_outcome =
                    merge_terminal_outcome(terminal_outcome, parse_terminal_outcome(value));
            }
            "detail" | "reason" if !value.is_empty() => {
                detail = Some((*value).to_owned());
            }
            other => {
                apply_named_counter(other, value, &mut counts);
            }
        }
    }

    let mut record = build_settled_profile_record(
        trace_id,
        counts,
        evidence_status,
        terminal_outcome,
        remote_missing,
        detail,
    );
    record.settled = line.contains(WORK_DIAGNOSTICS_MESSAGE);
    Some(record)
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

/// Sets a single top-level pinned work-diagnostic, substrate counter,
/// per-stage timing, or process RSS value on `counts`.
fn set_named_counter(key: &str, value: u64, counts: &mut WorkCounts) {
    if let Some(slot) = counts.producer_counter_mut(key) {
        *slot = Some(value);
        return;
    }
    match key {
        CURRENT_RSS_BYTES_KEY => counts.current_rss_bytes = Some(value),
        PEAK_RSS_BYTES_KEY => counts.peak_rss_bytes = Some(value),
        _ => {}
    }
}

/// Accumulates a single `key=value` counter or stage timing into `counts` when
/// `key` matches one of the pinned diagnostic metric names (bare or
/// `<Operator>.<name>`), summing per-operator contributions.
fn apply_named_counter(key: &str, value: &str, counts: &mut WorkCounts) {
    let metric_name = key.rsplit_once('.').map_or(key, |(_, suffix)| suffix);
    let Some(parsed) = parse_u64_or_ns(value) else {
        return;
    };
    if let Some(slot) = counts.producer_counter_mut(metric_name) {
        *slot = Some(slot.unwrap_or(0).saturating_add(parsed));
        return;
    }
    match metric_name {
        CURRENT_RSS_BYTES_KEY => counts.current_rss_bytes = Some(parsed),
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
