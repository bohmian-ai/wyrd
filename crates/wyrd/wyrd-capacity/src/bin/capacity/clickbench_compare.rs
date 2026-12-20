//! Native ClickBench report renderer, provenance-verified reference reader,
//! and stage-gated comparison/triage engine.
//!
//! Reuses the single canonical producer types directly (`ClickBenchResultJson`,
//! `ClickBenchRunManifest`, `ClickBenchArtifactProvenance`,
//! `ClickBenchAllocationsArtifact`, `WorkCounts`, `FourMemoryFamiliesReport`,
//! `AllocationWindowSnapshot`) so producer and reader cannot drift.
//!
//! Enforces three invariants structurally:
//! 1. **Exact repetition pairing with independent diagnostic winners:**
//!    observations join strictly by `(run_id, query_id, repetition, trace_id)`.
//!    Each diagnostic artifact selects its own winning warm repetition
//!    (`min(rep2, rep3)`, ties to repetition 2) via [`select_best_hot_rep`];
//!    an official run never inherits counters from another execution.
//! 2. **Optional metrics and complete-only totals:** `Option<T>` distinguishes
//!    an observed `Some(0)` from missing evidence `None`. Phase totals are
//!    emitted only when every repetition in that phase is complete and observed.
//! 3. **Fail-closed stage and provenance validation:** Stage 1 requires
//!    disabled reuse; Stages 2–3 require enabled reuse. Missing or incompatible
//!    workload, resource limits, execution scope, query identity, repetition
//!    count, or measurement mode rejects comparison.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::clickbench::hardware_perf::{
    DerivedHardwareMetrics, HARDWARE_COUNTERS_SCHEMA_VERSION, HardwareComparisonRatios,
    HardwareCounterDelta, HardwareCountersReport, HardwareRepetitionRecord, HardwareStatus,
};
use crate::clickbench::modes::{
    ALLOCATIONS_SCHEMA_VERSION, ClickBenchAllocationsArtifact, ClickBenchArtifactProvenance,
    ClickBenchMode, ClickBenchRunManifest, RUN_MANIFEST_FILENAME, ReuseRegime,
    load_owning_manifest, parse_query_id, sha256_hex, validate_provenance_against_manifest,
    verify_sha256_hex,
};
use crate::clickbench::report::to_gib;
use crate::clickbench::work_diagnostics::{
    EvidenceStatus, TerminalOutcome, WorkCounts, fmt_opt_f64, fmt_opt_u64,
    parse_work_diagnostics_bytes,
};
use crate::clickbench::work_reports::{fmt_bytes_opt, select_best_hot_rep};
use crate::clickbench::{ClickBenchResultJson, TOTAL_QUERIES};

/// Relative regression threshold (%) triggering a triage flag.
pub const REGRESSION_REL_THRESHOLD_PCT: f64 = 10.0;

/// Absolute regression threshold (ms) triggering a triage flag.
pub const REGRESSION_ABS_THRESHOLD_MS: f64 = 10.0;

/// ClickBench evaluation stage determining required cache/reuse regime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComparisonStage {
    /// Stage 1: disabled-reuse / cold-cache comparison.
    #[default]
    Stage1,
    /// Stage 2: enabled-reuse / warm-cache comparison.
    Stage2,
    /// Stage 3: enabled-reuse / sustained warm-cache comparison.
    Stage3,
}

impl ComparisonStage {
    /// Parses a stage selector (`1`, `2`, `3`, `stage1`, `stage2`, `stage3`).
    ///
    /// # Errors
    ///
    /// Returns an error for any value outside Stages 1–3.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "stage1" | "stage-1" => Ok(Self::Stage1),
            "2" | "stage2" | "stage-2" => Ok(Self::Stage2),
            "3" | "stage3" | "stage-3" => Ok(Self::Stage3),
            other => Err(format!("invalid --stage '{other}'; expected 1, 2, or 3")),
        }
    }

    /// Returns the required [`ReuseRegime`] for this stage.
    #[must_use]
    pub const fn required_reuse_regime(self) -> ReuseRegime {
        match self {
            Self::Stage1 => ReuseRegime::Disabled,
            Self::Stage2 | Self::Stage3 => ReuseRegime::Enabled,
        }
    }

    /// Returns the numeric stage label (`1`, `2`, or `3`).
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Stage1 => 1,
            Self::Stage2 => 2,
            Self::Stage3 => 3,
        }
    }
}

impl fmt::Display for ComparisonStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stage-{}", self.number())
    }
}

/// Exact identity key used to pair timing and diagnostic observations without
/// cross-run inheritance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RepetitionKey {
    /// Unique execution identifier.
    pub run_id: String,
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// One-based repetition index (`1` = cold, `2` = warm 1, `3` = warm 2).
    pub repetition: usize,
    /// W3C trace identifier linking the request to its diagnostic observation.
    pub trace_id: String,
}

/// One parsed external reference query entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReferenceQueryEntry {
    /// Query label (`"Q00"`..=`"Q42"`).
    pub query: String,
    /// Per-repetition times in milliseconds (`[cold, warm1, warm2]`).
    #[serde(default)]
    pub times_ms: Vec<Option<f64>>,
    /// Best hot latency in milliseconds (cross-checked against `times_ms`).
    #[serde(default)]
    pub best_hot_ms: Option<f64>,
    /// Observed instructions, when available.
    #[serde(default)]
    pub instructions: Option<u64>,
    /// Observed cache misses, when available.
    #[serde(default)]
    pub cache_misses: Option<u64>,
    /// Optional one-based repetition number (`2` or `3`) that produced the
    /// reference hardware counters. Matched hardware ratios are computed only
    /// when this equals the entry's qualified winning warm repetition.
    #[serde(default)]
    pub counter_repetition: Option<usize>,
}

/// Loaded reference dataset with provenance and SHA-256 checksum.
#[derive(Debug, Clone)]
pub struct LoadedReference {
    /// Source file path.
    pub path: PathBuf,
    /// Computed SHA-256 hex digest of raw file bytes.
    pub sha256: String,
    /// Provenance metadata embedded in the file.
    pub provenance: ClickBenchArtifactProvenance,
    /// Effective resolved reuse regime.
    pub reuse_regime: ReuseRegime,
    /// Parsed reference entries indexed by zero-based query id.
    pub queries: BTreeMap<usize, ReferenceQueryEntry>,
}

/// One paired repetition inside a loaded native `hardware_counters.json`
/// artifact, reusing the canonical [`HardwareRepetitionRecord`] producer type.
#[derive(Debug, Clone)]
pub(crate) struct PairedHardwareRep {
    /// Authoritative elapsed latency in seconds from the owning manifest
    /// (`None` when the request failed/cancelled or counter collection did not
    /// reach [`HardwareStatus::Complete`]).
    pub(crate) elapsed_secs: Option<f64>,
    /// Canonical native hardware repetition record.
    pub(crate) record: HardwareRepetitionRecord,
}

/// Loaded native `hardware_counters.json` artifact with manifest-owned
/// provenance and exact repetition pairing index.
#[derive(Debug, Clone)]
pub(crate) struct LoadedHardware {
    /// Source file path.
    pub(crate) path: PathBuf,
    /// SHA-256 checksum of raw file bytes.
    pub(crate) sha256: String,
    /// Provenance projected from the owning run manifest.
    pub(crate) provenance: ClickBenchArtifactProvenance,
    /// Entries with complete `(run_id, query_id, repetition, trace_id)` identity.
    pub(crate) paired: BTreeMap<RepetitionKey, PairedHardwareRep>,
    /// Historical null-trace records keyed by `(query_id, repetition)`,
    /// preserving full producer status and reason without fabricating traces.
    pub(crate) unpaired: BTreeMap<(usize, usize), HardwareRepetitionRecord>,
}

/// One paired repetition inside a loaded `work_diagnostics.json` artifact,
/// reusing the canonical [`WorkCounts`] and [`EvidenceStatus`] producer types.
#[derive(Debug, Clone)]
pub struct PairedWorkRep {
    /// Typed evidence completeness status.
    pub status: EvidenceStatus,
    /// Whether the underlying request succeeded in both manifest and profile.
    pub request_succeeded: bool,
    /// Authoritative elapsed request latency in seconds (`None` on failed,
    /// cancelled, or untimed requests).
    pub elapsed_secs: Option<f64>,
    /// Canonical typed work counts.
    pub counts: WorkCounts,
}

/// Loaded `work_diagnostics.json` artifact with strict provenance and exact
/// repetition index.
#[derive(Debug, Clone)]
pub struct LoadedWorkArtifact {
    /// Source file path.
    pub path: PathBuf,
    /// SHA-256 checksum of raw file bytes.
    pub sha256: String,
    /// Canonical provenance envelope.
    pub provenance: ClickBenchArtifactProvenance,
    /// Per-repetition work records keyed by exact [`RepetitionKey`].
    pub paired: BTreeMap<RepetitionKey, PairedWorkRep>,
}

/// Selects the winning warm repetition (`min(rep2, rep3)`, ties to rep 2) for
/// `query_id` strictly from entries inside one diagnostic artifact, requiring
/// all 3 paired repetitions with valid finite non-negative durations.
fn select_diagnostic_winner<'a, T>(
    paired: &'a BTreeMap<RepetitionKey, T>,
    query_id: usize,
    expected_run_id: Option<&str>,
    elapsed_secs: impl Fn(&T) -> Option<f64>,
    empty_reason: &'static str,
    incomplete_reason: &'static str,
) -> Result<(RepetitionKey, &'a T), &'static str> {
    let mut by_rep: BTreeMap<usize, (&RepetitionKey, &T)> = BTreeMap::new();
    let mut seen_run_id: Option<&str> = expected_run_id;
    for (key, val) in paired {
        if key.query_id != query_id {
            continue;
        }
        match seen_run_id {
            Some(rid) if rid != key.run_id => return Err("mixed-run-id"),
            None => seen_run_id = Some(&key.run_id),
            _ => {}
        }
        if by_rep.insert(key.repetition, (key, val)).is_some() {
            return Err("duplicate-rep");
        }
    }
    if by_rep.is_empty() {
        return Err(empty_reason);
    }
    let secs = [1, 2, 3].map(|rep| by_rep.get(&rep).and_then(|(_, v)| elapsed_secs(v)));
    let winner = select_qualified_hot_rep(&secs).map_err(|_| incomplete_reason)?;
    let (key, val) = by_rep.get(&winner.repetition).ok_or("missing-winner")?;
    Ok(((*key).clone(), *val))
}

/// Loaded standalone `allocations.json` artifact wrapping the canonical
/// [`ClickBenchAllocationsArtifact`] producer type.
#[derive(Debug, Clone)]
pub struct LoadedAllocations {
    /// Source file path.
    pub path: PathBuf,
    /// SHA-256 checksum of raw file bytes.
    pub sha256: String,
    /// Canonical producer artifact.
    pub artifact: ClickBenchAllocationsArtifact,
}

/// Qualified hot repetition selected from exactly 3 successful repetitions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualifiedHotRep {
    /// One-based winning repetition number (`2` or `3`; ties favor `2`).
    pub repetition: usize,
    /// Winning warm latency in milliseconds.
    pub latency_ms: f64,
    /// Cold latency (repetition 1) in milliseconds.
    pub cold_ms: f64,
    /// Repetition 2 latency in milliseconds.
    pub rep2_ms: f64,
    /// Repetition 3 latency in milliseconds.
    pub rep3_ms: f64,
    /// Observed warm repetition spread `|rep2_ms - rep3_ms|` in milliseconds.
    pub spread_ms: f64,
}

/// Selects the qualified hot repetition from a seconds slice, delegating the
/// tie-breaking selection to the canonical [`select_best_hot_rep`] helper.
///
/// Requires **exactly 3 successful repetitions** (no cold fallback, no missing
/// or failed repetitions, no non-finite or negative durations).
///
/// # Errors
///
/// Returns a concise reason when qualification rules are not met.
pub fn select_qualified_hot_rep(run_secs: &[Option<f64>]) -> Result<QualifiedHotRep, String> {
    if run_secs.len() != 3 {
        return Err(format!(
            "incomplete run: expected 3 repetitions, got {}",
            run_secs.len()
        ));
    }
    let cold_s =
        run_secs[0].ok_or_else(|| "incomplete run: rep 1 (cold) missing or failed".to_owned())?;
    let rep2_s = run_secs[1].ok_or_else(|| {
        "incomplete run: rep 2 missing or failed (cold fallback rejected)".to_owned()
    })?;
    let rep3_s = run_secs[2].ok_or_else(|| {
        "incomplete run: rep 3 missing or failed (cold fallback rejected)".to_owned()
    })?;
    for (idx, val) in [(1, cold_s), (2, rep2_s), (3, rep3_s)] {
        if !val.is_finite() || val < 0.0 {
            return Err(format!(
                "invalid non-finite or negative latency on rep {idx}"
            ));
        }
    }
    let (best_idx, best_s) = select_best_hot_rep(run_secs)
        .ok_or_else(|| "incomplete run: no warm repetition succeeded".to_owned())?;
    let (cold_ms, rep2_ms, rep3_ms) = (cold_s * 1_000.0, rep2_s * 1_000.0, rep3_s * 1_000.0);
    Ok(QualifiedHotRep {
        repetition: best_idx + 1,
        latency_ms: best_s * 1_000.0,
        cold_ms,
        rep2_ms,
        rep3_ms,
        spread_ms: (rep2_ms - rep3_ms).abs(),
    })
}

/// Qualifies a reference entry directly from `times_ms`, cross-checking its
/// optional `best_hot_ms` summary against the computed winner.
///
/// # Errors
///
/// Returns an error if `times_ms` is incomplete or `best_hot_ms` disagrees.
pub fn qualify_reference_entry(entry: &ReferenceQueryEntry) -> Result<QualifiedHotRep, String> {
    let secs: Vec<Option<f64>> = entry
        .times_ms
        .iter()
        .map(|opt| opt.map(|ms| ms / 1_000.0))
        .collect();
    let qualified = select_qualified_hot_rep(&secs)?;
    if let Some(reported) = entry.best_hot_ms
        && (reported - qualified.latency_ms).abs() > 1e-3
    {
        return Err(format!(
            "reference {} best_hot_ms ({reported:.3}) disagrees with qualified times_ms winner ({:.3})",
            entry.query, qualified.latency_ms
        ));
    }
    Ok(qualified)
}

/// Regression classification for a single query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RegressionStatus {
    /// Flagged (`>10%` OR `>10 ms`), exceeds combined spread, and confirmed by
    /// a matched confirmation run for this exact query.
    ConfirmedRegression,
    /// Flagged (`>10%` OR `>10 ms`), exceeds observed spread, awaiting per-query
    /// matched confirmation beyond combined spread.
    FlaggedAwaitingConfirmation,
    /// Flagged (`>10%` OR `>10 ms`), but delta lies within observed spread.
    FlaggedWithinSpread,
    /// Improved beyond threshold (`<-10%` OR `<-10 ms`).
    Improved,
    /// Within threshold.
    WithinThreshold,
    /// Missing candidate or control qualified latency.
    #[default]
    Unavailable,
}

impl RegressionStatus {
    /// Concise status label for triage output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ConfirmedRegression => "CONFIRMED_REGRESSION",
            Self::FlaggedAwaitingConfirmation => "FLAGGED_UNCONFIRMED",
            Self::FlaggedWithinSpread => "FLAGGED_IN_SPREAD",
            Self::Improved => "IMPROVED",
            Self::WithinThreshold => "OK",
            Self::Unavailable => "UNAVAILABLE",
        }
    }

    /// Returns `true` when either regression threshold (`>10%` or `>10 ms`) fired.
    #[must_use]
    pub const fn is_flagged(self) -> bool {
        matches!(
            self,
            Self::ConfirmedRegression
                | Self::FlaggedAwaitingConfirmation
                | Self::FlaggedWithinSpread
        )
    }
}

/// Evaluates regression classification from candidate delta, observed spread,
/// and optional per-query confirmation run delta and spread.
#[must_use]
pub fn classify_regression(
    delta_ms: Option<f64>,
    delta_pct: Option<f64>,
    observed_spread_ms: Option<f64>,
    confirm_delta: Option<(f64, Option<f64>, f64)>,
) -> RegressionStatus {
    let Some(dms) = delta_ms else {
        return RegressionStatus::Unavailable;
    };
    let flagged_rel = delta_pct.is_some_and(|p| p > REGRESSION_REL_THRESHOLD_PCT);
    let flagged_abs = dms > REGRESSION_ABS_THRESHOLD_MS;
    if flagged_rel || flagged_abs {
        let exceeds_spread = observed_spread_ms.is_some_and(|s| dms > s);
        if !exceeds_spread {
            return RegressionStatus::FlaggedWithinSpread;
        }
        if let Some((c_dms, c_pct, c_spread)) = confirm_delta {
            let combined_spread = observed_spread_ms.map_or(c_spread, |s| s.max(c_spread));
            let c_flagged = c_pct.is_some_and(|p| p > REGRESSION_REL_THRESHOLD_PCT)
                || c_dms > REGRESSION_ABS_THRESHOLD_MS;
            if c_flagged && dms > combined_spread && c_dms > combined_spread {
                return RegressionStatus::ConfirmedRegression;
            }
        }
        RegressionStatus::FlaggedAwaitingConfirmation
    } else if delta_pct.is_some_and(|p| p < -REGRESSION_REL_THRESHOLD_PCT)
        || dms < -REGRESSION_ABS_THRESHOLD_MS
    {
        RegressionStatus::Improved
    } else {
        RegressionStatus::WithinThreshold
    }
}

/// Loaded official ClickBench result reusing the canonical
/// [`ClickBenchResultJson`] producer type and optional [`ClickBenchRunManifest`].
#[derive(Debug, Clone)]
pub struct LoadedResult {
    /// Path to `result.json`.
    pub path: PathBuf,
    /// SHA-256 hex digest of raw `result.json` bytes.
    pub sha256: String,
    /// Canonical JSON result document.
    pub doc: ClickBenchResultJson,
    /// Optional sidecar manifest.
    pub manifest: Option<ClickBenchRunManifest>,
    /// Effective reuse regime.
    pub reuse_regime: Option<ReuseRegime>,
    /// Effective run identity.
    pub run_id: Option<String>,
    /// Effective measurement mode.
    pub mode: ClickBenchMode,
}

/// Arguments for [`compare_clickbench`].
#[derive(Debug, Clone, Default)]
pub struct CompareRequest {
    /// Candidate `result.json` path.
    pub candidate: PathBuf,
    /// Frozen control `result.json` path.
    pub control: PathBuf,
    /// Stage-specific reference JSON path.
    pub reference: PathBuf,
    /// Comparison stage (`1`, `2`, or `3`).
    pub stage: ComparisonStage,
    /// Optional separately-identified work diagnostics artifact.
    pub work: Option<PathBuf>,
    /// Optional separately-identified exact-allocation artifact.
    pub allocations: Option<PathBuf>,
    /// Optional separately-identified hardware-counter artifact.
    pub hardware: Option<PathBuf>,
    /// Optional matched confirmation candidate `result.json`.
    pub confirm_candidate: Option<PathBuf>,
    /// Optional explicit candidate manifest path.
    pub candidate_manifest: Option<PathBuf>,
    /// Optional explicit control manifest path.
    pub control_manifest: Option<PathBuf>,
    /// Optional explicit confirmation candidate manifest path.
    pub confirm_candidate_manifest: Option<PathBuf>,
    /// Optional CLI-declared reuse regime for candidate.
    pub candidate_regime: Option<ReuseRegime>,
    /// Optional CLI-declared reuse regime for control.
    pub control_regime: Option<ReuseRegime>,
    /// Optional CLI-declared reuse regime for confirmation candidate.
    pub confirm_candidate_regime: Option<ReuseRegime>,
    /// Optional CLI-declared reuse regime for reference.
    pub reference_regime: Option<ReuseRegime>,
    /// Optional expected raw-file SHA-256 digests.
    pub expected_sha256: ExpectedChecksums,
}

/// Optional expected raw-file SHA-256 checksums for input verification.
#[derive(Debug, Clone, Default)]
pub struct ExpectedChecksums {
    /// Expected SHA-256 for candidate `result.json`.
    pub candidate: Option<String>,
    /// Expected SHA-256 for control `result.json`.
    pub control: Option<String>,
    /// Expected SHA-256 for confirmation candidate `result.json`.
    pub confirm_candidate: Option<String>,
    /// Expected SHA-256 for reference JSON.
    pub reference: Option<String>,
    /// Expected SHA-256 for work diagnostics JSON.
    pub work: Option<String>,
    /// Expected SHA-256 for allocations JSON.
    pub allocations: Option<String>,
    /// Expected SHA-256 for hardware JSON.
    pub hardware: Option<String>,
}

/// Dispatches `capacity compare` CLI arguments, preserving the two-positional
/// experiment comparison form and handling named-flag ClickBench comparison.
pub fn run_compare_cli(args: &[String]) -> u8 {
    let result = if args.len() == 2 && !args[0].starts_with("--") {
        crate::levels::compare(Path::new(&args[0]), Path::new(&args[1]))
    } else {
        parse_compare_args(args).and_then(|req| compare_clickbench(&req))
    };
    match result {
        Ok(comparison) => {
            print!("{comparison}");
            0
        }
        Err(message) => {
            eprintln!("capacity compare: {message}");
            2
        }
    }
}

/// Parses named CLI arguments for ClickBench `capacity compare`.
///
/// # Errors
///
/// Returns a usage error on missing required flags, unknown flags, or invalid values.
pub fn parse_compare_args(arguments: &[String]) -> Result<CompareRequest, String> {
    let mut candidate = None;
    let mut control = None;
    let mut reference = None;
    let mut stage = None;
    let mut work = None;
    let mut allocations = None;
    let mut hardware = None;
    let mut confirm_candidate = None;
    let mut candidate_manifest = None;
    let mut control_manifest = None;
    let mut confirm_candidate_manifest = None;
    let mut candidate_regime = None;
    let mut control_regime = None;
    let mut confirm_candidate_regime = None;
    let mut reference_regime = None;
    let mut expected_sha256 = ExpectedChecksums::default();

    let mut i = 0;
    while i < arguments.len() {
        let flag = arguments[i].as_str();
        let val = arguments
            .get(i + 1)
            .map(String::as_str)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag {
            "--candidate" => candidate = Some(PathBuf::from(val)),
            "--control" => control = Some(PathBuf::from(val)),
            "--reference" => reference = Some(PathBuf::from(val)),
            "--stage" => stage = Some(ComparisonStage::parse(val)?),
            "--work" => work = Some(PathBuf::from(val)),
            "--allocations" => allocations = Some(PathBuf::from(val)),
            "--hardware" => hardware = Some(PathBuf::from(val)),
            "--confirm-candidate" => confirm_candidate = Some(PathBuf::from(val)),
            "--candidate-manifest" => candidate_manifest = Some(PathBuf::from(val)),
            "--control-manifest" => control_manifest = Some(PathBuf::from(val)),
            "--confirm-candidate-manifest" => confirm_candidate_manifest = Some(PathBuf::from(val)),
            "--candidate-regime" => candidate_regime = Some(ReuseRegime::parse(val)?),
            "--control-regime" => control_regime = Some(ReuseRegime::parse(val)?),
            "--confirm-candidate-regime" => {
                confirm_candidate_regime = Some(ReuseRegime::parse(val)?);
            }
            "--reference-regime" => reference_regime = Some(ReuseRegime::parse(val)?),
            "--expected-candidate-sha256" => {
                expected_sha256.candidate = Some(val.to_ascii_lowercase());
            }
            "--expected-control-sha256" => expected_sha256.control = Some(val.to_ascii_lowercase()),
            "--expected-confirm-candidate-sha256" => {
                expected_sha256.confirm_candidate = Some(val.to_ascii_lowercase());
            }
            "--expected-reference-sha256" => {
                expected_sha256.reference = Some(val.to_ascii_lowercase());
            }
            "--expected-work-sha256" => expected_sha256.work = Some(val.to_ascii_lowercase()),
            "--expected-allocations-sha256" => {
                expected_sha256.allocations = Some(val.to_ascii_lowercase());
            }
            "--expected-hardware-sha256" => {
                expected_sha256.hardware = Some(val.to_ascii_lowercase());
            }
            other => return Err(format!("unknown compare flag '{other}'")),
        }
        i += 2;
    }

    Ok(CompareRequest {
        candidate: candidate
            .ok_or_else(|| "missing required --candidate <result.json>".to_owned())?,
        control: control.ok_or_else(|| "missing required --control <result.json>".to_owned())?,
        reference: reference
            .ok_or_else(|| "missing required --reference <reference.json>".to_owned())?,
        stage: stage.ok_or_else(|| "missing required --stage <1|2|3>".to_owned())?,
        work,
        allocations,
        hardware,
        confirm_candidate,
        candidate_manifest,
        control_manifest,
        confirm_candidate_manifest,
        candidate_regime,
        control_regime,
        confirm_candidate_regime,
        reference_regime,
        expected_sha256,
    })
}

/// Recursively sorts JSON object keys into `BTreeMap` order so canonical
/// SHA-256 hashing is invariant to key order even when `serde_json` uses
/// `preserve_order`.
fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<&String, serde_json::Value> =
                map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Computes SHA-256 over the key-sorted canonical JSON serialization of a
/// payload value (excluding any sibling `provenance` block so embedded
/// checksums are never self-referential) and verifies it against `expected`.
fn verify_payload_checksum(
    label: &str,
    payload: &serde_json::Value,
    expected: Option<&str>,
) -> Result<(), String> {
    if let Some(exp) = expected {
        let sorted = canonicalize_json(payload);
        let canonical = serde_json::to_vec(&sorted)
            .map_err(|e| format!("serialize canonical {label} payload: {e}"))?;
        verify_sha256_hex(label, &sha256_hex(&canonical), Some(exp))?;
    }
    Ok(())
}

/// Returns `true` when `path` looks like a ClickBench `result.json` document.
#[must_use]
pub fn is_clickbench_result_json(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    value.is_object()
        && value.get("system").is_some()
        && value.get("result").is_some()
        && value.get("wyrd").is_some()
}

fn read_verified_bytes(
    path: &Path,
    exp: Option<&str>,
    label: &str,
) -> Result<(Vec<u8>, String), String> {
    let bytes = fs::read(path).map_err(|e| format!("read {label} {}: {e}", path.display()))?;
    let sha = sha256_hex(&bytes);
    verify_sha256_hex(label, &sha, exp)?;
    Ok((bytes, sha))
}

fn read_verified_json<T: for<'de> Deserialize<'de>>(
    path: &Path,
    exp: Option<&str>,
    label: &str,
) -> Result<(T, String), String> {
    let (bytes, sha) = read_verified_bytes(path, exp, label)?;
    let doc = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse {label} {}: {e}", path.display()))?;
    Ok((doc, sha))
}

fn require_manifest(path: &Path, label: &str) -> Result<ClickBenchRunManifest, String> {
    load_owning_manifest(path, None, None, label)?.ok_or_else(|| {
        format!(
            "{label} {} missing required {RUN_MANIFEST_FILENAME}",
            path.display()
        )
    })
}

/// Loads an official ClickBench `result.json` and optional sidecar manifest.
///
/// # Errors
///
/// Returns an error on read, parse, checksum, or manifest mismatch.
pub fn load_result(
    path: &Path,
    explicit_manifest: Option<&Path>,
    regime_override: Option<ReuseRegime>,
    expected_sha256: Option<&str>,
    label: &str,
) -> Result<LoadedResult, String> {
    let (doc, sha256): (ClickBenchResultJson, _) =
        read_verified_json(path, expected_sha256, label)?;
    let manifest = load_owning_manifest(path, explicit_manifest, Some(&sha256), label)?;
    let mode = if let Some(m) = &manifest {
        m.mode
    } else if let Some(raw_mode) = doc.wyrd.profile_mode.as_deref() {
        ClickBenchMode::parse_slug(raw_mode)
            .ok_or_else(|| format!("{label} declares unknown measurement mode '{raw_mode}'"))?
    } else {
        ClickBenchMode::Default
    };
    let m_reg = manifest.as_ref().and_then(|m| m.reuse_regime);
    if let (Some(mr), Some(cr)) = (m_reg, regime_override)
        && mr != cr
    {
        return Err(format!(
            "{label} reuse regime mismatch: manifest '{mr}' != CLI '{cr}'"
        ));
    }
    Ok(LoadedResult {
        path: path.to_path_buf(),
        sha256,
        doc,
        run_id: manifest.as_ref().map(|m| m.run_id.clone()),
        manifest,
        reuse_regime: m_reg.or(regime_override),
        mode,
    })
}

/// Loads an external provenance-wrapped reference JSON file, rejecting bare
/// arrays without execution provenance fail-closed.
///
/// # Errors
///
/// Returns an error on read, parse, checksum, duplicate query, or regime failure.
pub fn load_reference(
    path: &Path,
    regime_override: Option<ReuseRegime>,
    expected_sha256: Option<&str>,
) -> Result<LoadedReference, String> {
    #[derive(Deserialize)]
    struct RefEnvelope {
        provenance: ClickBenchArtifactProvenance,
        queries: serde_json::Value,
    }
    let (bytes, sha256) = read_verified_bytes(path, expected_sha256, "reference")?;
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(format!(
            "reference {} must be a provenance-wrapped object (bare arrays lack provenance)",
            path.display()
        ));
    }
    let env: RefEnvelope =
        serde_json::from_slice(&bytes).map_err(|e| format!("parse reference: {e}"))?;
    verify_payload_checksum(
        "reference payload",
        &env.queries,
        env.provenance.sha256.as_deref(),
    )?;
    let entries: Vec<ReferenceQueryEntry> =
        serde_json::from_value(env.queries).map_err(|e| format!("parse reference queries: {e}"))?;
    if let (Some(er), Some(cr)) = (env.provenance.reuse_regime, regime_override)
        && er != cr
    {
        return Err(format!(
            "reference reuse regime mismatch: file '{er}' != CLI '{cr}'"
        ));
    }
    let reuse_regime =
        env.provenance.reuse_regime.or(regime_override).ok_or(
            "reference lacks reuse_regime provenance; declare it or pass --reference-regime",
        )?;
    let mut queries = BTreeMap::new();
    for entry in entries {
        let qid = parse_query_id(&entry.query, TOTAL_QUERIES)?;
        if queries.insert(qid, entry).is_some() {
            return Err(format!("reference contains duplicate query Q{qid:02}"));
        }
    }
    Ok(LoadedReference {
        path: path.to_path_buf(),
        sha256,
        provenance: env.provenance,
        reuse_regime,
        queries,
    })
}

/// Loads a native `hardware_counters.json` artifact via [`HardwareCountersReport`]
/// and pairs repetitions through its owning [`ClickBenchRunManifest`].
///
/// # Errors
///
/// Returns an error on read, parse, schema, checksum, manifest, trace, or duplicate failure.
pub(crate) fn load_hardware(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<LoadedHardware, String> {
    let (report, sha256): (HardwareCountersReport, _) =
        read_verified_json(path, expected_sha256, "hardware")?;
    if report.schema_version != HARDWARE_COUNTERS_SCHEMA_VERSION {
        return Err(format!(
            "unsupported hardware schema_version {}",
            report.schema_version
        ));
    }
    let m = require_manifest(path, "hardware")?;
    let (mut paired, mut unpaired, mut seen) = (BTreeMap::new(), BTreeMap::new(), BTreeSet::new());
    for record in report.repetitions {
        let q = record.query_id;
        let rep = m.repetition_from_run_idx(q, record.run_idx)?;
        if !seen.insert((q, rep)) {
            return Err(format!("hardware duplicate slot Q{q:02} rep {rep}"));
        }
        let Some(tid) = record.trace_id.as_deref() else {
            m.find_repetition(q, rep)?;
            unpaired.insert((q, rep), record);
            continue;
        };
        let (mtid, qual) = m.resolve_repetition(q, rep, Some(tid), None)?;
        let elapsed_secs = (record.succeeded && record.status == HardwareStatus::Complete)
            .then_some(qual)
            .flatten();
        let key = RepetitionKey {
            run_id: m.run_id.clone(),
            query_id: q,
            repetition: rep,
            trace_id: mtid.to_owned(),
        };
        paired.insert(
            key,
            PairedHardwareRep {
                elapsed_secs,
                record,
            },
        );
    }
    Ok(LoadedHardware {
        path: path.to_path_buf(),
        sha256,
        provenance: m.artifact_provenance(),
        paired,
        unpaired,
    })
}

/// Loads a native `work_diagnostics.json` artifact via [`parse_work_diagnostics_bytes`]
/// and resolves every repetition against its owning [`ClickBenchRunManifest`].
///
/// # Errors
///
/// Returns an error on read, parse, checksum, manifest, identity, trace, or duplicate failure.
pub fn load_work_artifact(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<LoadedWorkArtifact, String> {
    let (bytes, sha256) = read_verified_bytes(path, expected_sha256, "work")?;
    let report = parse_work_diagnostics_bytes(&bytes, &path.display().to_string())?;
    let m = require_manifest(path, "work")?;
    if report.run_id.as_deref().is_some_and(|r| r != m.run_id) {
        return Err(format!(
            "work run_id disagrees with manifest '{}'",
            m.run_id
        ));
    }
    if let Some(ep) = &report.execution_provenance {
        validate_provenance_against_manifest("work", &ep.to_artifact_provenance(), &m, false)?;
    }
    let mut paired = BTreeMap::new();
    let mid = &m.run_id;
    for rep in report.repetitions {
        let q = rep.query_id;
        let r = m.repetition_from_run_idx(q, rep.run_idx)?;
        if rep.run_id.as_deref().is_some_and(|id| id != mid)
            || rep.repetition.is_some_and(|n| n != r)
        {
            return Err(format!(
                "work Q{q:02} rep {r} identity disagrees with manifest '{mid}'"
            ));
        }
        let (mtid, qual) = m.resolve_repetition(q, r, rep.trace_id.as_deref(), rep.elapsed_secs)?;
        let ok = qual.is_some()
            && rep
                .terminal_outcome
                .is_none_or(|o| o == TerminalOutcome::Succeeded);
        let val = PairedWorkRep {
            status: rep.status,
            request_succeeded: ok,
            elapsed_secs: ok.then_some(qual).flatten(),
            counts: rep.counts,
        };
        let key = RepetitionKey {
            run_id: mid.clone(),
            query_id: q,
            repetition: r,
            trace_id: mtid.to_owned(),
        };
        if paired.insert(key, val).is_some() {
            return Err(format!("work duplicate key Q{q:02} rep {r}"));
        }
    }
    Ok(LoadedWorkArtifact {
        path: path.to_path_buf(),
        sha256,
        provenance: m.artifact_provenance(),
        paired,
    })
}

/// Loads a standalone `allocations.json` artifact via [`ClickBenchAllocationsArtifact`]
/// and validates it against its owning [`ClickBenchRunManifest`].
///
/// # Errors
///
/// Returns an error on read, parse, checksum, or manifest validation failure.
pub fn load_allocations_artifact(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<LoadedAllocations, String> {
    let (artifact, sha256) =
        read_verified_json::<ClickBenchAllocationsArtifact>(path, expected_sha256, "allocations")?;
    let ver = artifact.schema_version;
    if ver != ALLOCATIONS_SCHEMA_VERSION {
        return Err(format!("unsupported allocations schema_version {ver}"));
    }
    let m = require_manifest(path, "allocations")?;
    validate_provenance_against_manifest("allocations", &artifact.provenance, &m, true)?;
    if artifact.repetitions.is_empty() || artifact.repetitions != m.repetitions {
        return Err(format!(
            "allocations repetitions disagree with manifest '{}'",
            m.run_id
        ));
    }
    Ok(LoadedAllocations {
        path: path.to_path_buf(),
        sha256,
        artifact,
    })
}

#[derive(Clone, Copy)]
struct EnvelopeCheck<'a> {
    label: &'a str,
    allowed_modes: &'a [&'a str],
    require_run_id: bool,
    require_tuned: bool,
}

fn check_regime(
    errors: &mut Vec<String>,
    label: &str,
    regime: Option<ReuseRegime>,
    stage: ComparisonStage,
) {
    let req = stage.required_reuse_regime();
    match regime {
        Some(r) if r == req => {}
        Some(r) => errors.push(format!(
            "{label} reuse regime '{r}' is incompatible with {stage} (requires '{req}')"
        )),
        None => errors.push(format!(
            "{label} missing required reuse_regime provenance for {stage}"
        )),
    }
}

fn validate_provenance(
    errors: &mut Vec<String>,
    e: &ClickBenchArtifactProvenance,
    resolved_regime: Option<ReuseRegime>,
    stage: ComparisonStage,
    c: &ClickBenchRunManifest,
    check: EnvelopeCheck<'_>,
) {
    let label = check.label;
    if check.require_run_id && e.run_id.as_deref().is_none_or(str::is_empty) {
        errors.push(format!("{label} missing required run_id provenance"));
    }
    check_regime(errors, label, resolved_regime, stage);
    if !e
        .mode
        .as_deref()
        .is_some_and(|m| check.allowed_modes.contains(&m))
    {
        errors.push(format!(
            "{label} mode mismatch: expected one of {:?}, got {:?}",
            check.allowed_modes, e.mode
        ));
    }
    let mut chk = |f: &str, ok: bool, exp: &dyn fmt::Display, got: &dyn fmt::Debug| {
        if !ok {
            errors.push(format!("{label} {f} mismatch: expected {exp}, got {got:?}"));
        }
    };
    let (wl, sc, v, g) = (
        e.workload.as_deref(),
        e.execution_scope.as_deref(),
        e.server_vcpus,
        e.server_memory_gib,
    );
    let (cv, cg, cs) = (
        c.server_vcpus,
        c.server_memory_gib,
        c.execution_scope.as_str(),
    );
    chk("workload", wl == Some("clickbench"), &"clickbench", &wl);
    chk("files", e.files == Some(c.files), &c.files, &e.files);
    chk("runs", e.runs == Some(c.runs), &c.runs, &e.runs);
    if check.require_tuned {
        chk("tuned layout", e.tuned == Some(c.tuned), &c.tuned, &e.tuned);
    }
    chk("server_vcpus", v == Some(cv), &cv, &v);
    chk("server_memory_gib", g == Some(cg), &cg, &g);
    chk("execution_scope", sc == Some(cs), &cs, &sc);
    if e.queries != c.queries {
        errors.push(format!(
            "{label} queries subset mismatch: expected {:?}, got {:?}",
            c.queries, e.queries
        ));
    }
}

fn check_result_metadata(
    errors: &mut Vec<String>,
    label: &str,
    res: &LoadedResult,
    stage: ComparisonStage,
) {
    if !res.mode.official_latency_eligible() {
        errors.push(format!(
            "{label} measurement mode '{}' is not official latency eligible",
            res.mode.slug()
        ));
    }
    if let Some(raw_profile_mode) = res.doc.wyrd.profile_mode.as_deref() {
        errors.push(format!(
            "{label} result.json wyrd.profile_mode is '{raw_profile_mode}' (expected absent for official default runs)"
        ));
    }
    check_regime(errors, label, res.reuse_regime, stage);
    let Some(m) = &res.manifest else {
        errors.push(format!("{label} missing required run_manifest.json"));
        return;
    };
    if m.mode != ClickBenchMode::Default || !m.official_latency_eligible {
        errors.push(format!(
            "{label} manifest mode '{}' is not official default eligible",
            m.mode.slug()
        ));
    }
    let w = &res.doc.wyrd;
    if w.files != m.files
        || w.tuned != m.tuned
        || w.server_vcpus != m.server_vcpus
        || w.server_memory_gib != m.server_memory_gib
        || w.commit != m.commit
        || w.dirty != m.dirty
    {
        errors.push(format!(
            "{label} result.json wyrd metadata disagrees with run_manifest.json"
        ));
    }
}

fn manifests_match(a: &ClickBenchRunManifest, b: &ClickBenchRunManifest) -> bool {
    a.workload == b.workload
        && a.files == b.files
        && a.runs == b.runs
        && a.tuned == b.tuned
        && a.server_vcpus == b.server_vcpus
        && a.server_memory_gib == b.server_memory_gib
        && a.execution_scope == b.execution_scope
        && a.queries == b.queries
}

/// Inputs grouped for fail-closed cross-artifact compatibility validation.
pub(crate) struct CompatibilityInputs<'a> {
    /// Comparison stage enforcing reuse regime.
    pub(crate) stage: ComparisonStage,
    /// Official candidate result.
    pub(crate) candidate: &'a LoadedResult,
    /// Frozen official control result.
    pub(crate) control: &'a LoadedResult,
    /// Optional matched confirmation candidate result.
    pub(crate) confirm: Option<&'a LoadedResult>,
    /// Stage-specific reference dataset.
    pub(crate) reference: &'a LoadedReference,
    /// Optional work diagnostics artifact.
    pub(crate) work: Option<&'a LoadedWorkArtifact>,
    /// Optional standalone allocations artifact.
    pub(crate) allocations: Option<&'a LoadedAllocations>,
    /// Optional hardware counter artifact.
    pub(crate) hardware: Option<&'a LoadedHardware>,
}

/// Validates compatibility across all artifacts fail-closed for `inputs.stage`.
///
/// # Errors
///
/// Returns an error listing every missing or incompatible provenance field.
pub(crate) fn validate_compatibility(inputs: &CompatibilityInputs<'_>) -> Result<(), String> {
    let mut errors = Vec::new();
    check_result_metadata(&mut errors, "candidate", inputs.candidate, inputs.stage);
    check_result_metadata(&mut errors, "control", inputs.control, inputs.stage);
    if let Some(cf) = inputs.confirm {
        check_result_metadata(&mut errors, "confirm-candidate", cf, inputs.stage);
    }

    if let Some(cm) = &inputs.candidate.manifest {
        for (role, other) in [
            ("control", inputs.control.manifest.as_ref()),
            (
                "confirm-candidate",
                inputs.confirm.and_then(|c| c.manifest.as_ref()),
            ),
        ] {
            if let Some(om) = other
                && !manifests_match(cm, om)
            {
                errors.push(format!("{role} manifest disagrees with candidate workload, resource limits, scope, runs, or query subset"));
            }
        }
        if inputs
            .confirm
            .and_then(|c| c.manifest.as_ref())
            .is_some_and(|cfm| cfm.run_id == cm.run_id)
        {
            errors.push("confirm-candidate must be a distinct execution (run_id matches candidate; self-confirmation rejected)".to_owned());
        }
        validate_provenance(
            &mut errors,
            &inputs.reference.provenance,
            Some(inputs.reference.reuse_regime),
            inputs.stage,
            cm,
            EnvelopeCheck {
                label: "reference",
                allowed_modes: &["reference", "default"],
                require_run_id: false,
                require_tuned: false,
            },
        );
        let wp = inputs.work.map(|w| &w.provenance);
        let ap = inputs.allocations.map(|a| &a.artifact.provenance);
        let hp = inputs.hardware.map(|h| &h.provenance);
        for (label, prov, allowed_modes) in [
            ("work", wp, &["diagnostics", "profile-cpu"][..]),
            ("allocations", ap, &["allocations"][..]),
            ("hardware", hp, &["hardware"][..]),
        ] {
            if let Some(p) = prov {
                let c = EnvelopeCheck {
                    label,
                    allowed_modes,
                    require_run_id: true,
                    require_tuned: true,
                };
                validate_provenance(&mut errors, p, p.reuse_regime, inputs.stage, cm, c);
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "ClickBench comparison compatibility check failed ({} error(s)):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        ))
    }
}

fn fmt_gib_val(bytes: u64) -> String {
    format!("{:.2} GiB", to_gib(bytes))
}

fn format_complete_sum_by_slot(
    slots: &BTreeMap<(usize, usize), &PairedWorkRep>,
    expected_slots: &BTreeSet<(usize, usize)>,
    duplicate_slots: usize,
    extract: impl Fn(&WorkCounts) -> Option<u64>,
) -> String {
    if duplicate_slots > 0 {
        return format!("invalid ({duplicate_slots} duplicate slot(s))");
    }
    let (mut total, mut complete_obs) = (0_u64, 0_usize);
    for slot in expected_slots {
        if let Some(rep) = slots.get(slot)
            && rep.request_succeeded
            && rep.status == EvidenceStatus::Complete
            && let Some(v) = extract(&rep.counts)
        {
            total = total.saturating_add(v);
            complete_obs += 1;
        }
    }
    if expected_slots.is_empty() {
        "unavailable".to_owned()
    } else if complete_obs == expected_slots.len() {
        total.to_string()
    } else {
        format!("incomplete ({complete_obs}/{})", expected_slots.len())
    }
}

/// Qualifies an official result query across all 3 repetitions, enforcing
/// manifest outcomes and timing parity whenever a sidecar manifest is present.
fn qualify_result_query(res: &LoadedResult, qid: usize) -> Result<QualifiedHotRep, String> {
    let reps = res.doc.result.get(qid).map_or(&[][..], Vec::as_slice);
    let q = select_qualified_hot_rep(reps)?;
    if let Some(m) = &res.manifest {
        for rep in 1..=3 {
            let obs = reps[rep - 1].ok_or_else(|| format!("rep {rep} missing timing"))?;
            m.find_repetition(qid, rep)?.verify_timing(obs)?;
        }
    }
    Ok(q)
}

fn hw_note(r: &HardwareRepetitionRecord) -> String {
    let st = match r.status {
        HardwareStatus::Complete => "complete",
        HardwareStatus::Unavailable => "unavailable",
        HardwareStatus::Failed => "failed",
    };
    match r.reason.as_deref() {
        Some(msg) if r.status != HardwareStatus::Complete => format!("{st}:{msg}"),
        _ => st.to_owned(),
    }
}

fn resolve_hw_row(
    hw: &LoadedHardware,
    qid: usize,
) -> Result<(usize, &HardwareRepetitionRecord), String> {
    let id = hw.provenance.run_id.as_deref();
    let w = select_diagnostic_winner(
        &hw.paired,
        qid,
        id,
        |e| e.elapsed_secs,
        "missing",
        "incomplete-hw-reps",
    );
    match w {
        Ok((k, e)) => Ok((k.repetition, &e.record)),
        Err(reason) => {
            let unp = || {
                hw.unpaired
                    .range((qid, 0)..=(qid, usize::MAX))
                    .map(|(_, r)| r)
            };
            let bad = hw
                .paired
                .iter()
                .filter_map(|(k, e)| (k.query_id == qid).then_some(&e.record))
                .chain(unp())
                .find(|r| r.status != HardwareStatus::Complete);
            if reason == "missing" {
                match bad.or_else(|| unp().next()) {
                    Some(rec) => Err(format!("missing-rep-id/{}", hw_note(rec))),
                    None => Err("missing".to_owned()),
                }
            } else {
                Err(bad.map_or_else(|| reason.to_owned(), |r| format!("{reason}/{}", hw_note(r))))
            }
        }
    }
}

fn latency_ms_to_ns(qid: usize, latency_ms: f64) -> Result<u64, String> {
    let d = std::time::Duration::try_from_secs_f64(latency_ms / 1_000.0)
        .map_err(|e| format!("reference Q{qid:02} unrepresentable latency {latency_ms} ms: {e}"))?;
    u64::try_from(d.as_nanos())
        .map_err(|_| format!("reference Q{qid:02} latency {latency_ms} ms overflows u64 ns"))
}

/// Renders a standalone ClickBench report from `path` with SHA-256 provenance
/// and strict 3-repetition qualification status across Q00–Q42.
///
/// # Errors
///
/// Returns an error if the result JSON or optional manifest cannot be loaded.
pub fn report_file(path: &Path) -> Result<String, String> {
    let loaded = load_result(path, None, None, None, "result")?;
    let mut out = String::new();
    let _ = writeln!(out, "# ClickBench Report\n");
    let _ = writeln!(out, "- **Path:** `{}`", loaded.path.display());
    let _ = writeln!(out, "- **SHA-256:** `{}`", loaded.sha256);
    let _ = writeln!(
        out,
        "- **Mode:** `{}` (official latency eligible: {})",
        loaded.mode.slug(),
        loaded.mode.official_latency_eligible()
    );
    let _ = writeln!(
        out,
        "- **System:** {} ({})",
        loaded.doc.system, loaded.doc.machine
    );
    let _ = writeln!(
        out,
        "- **Reuse regime:** {}",
        loaded
            .reuse_regime
            .map_or("unspecified", ReuseRegime::as_str)
    );
    let _ = writeln!(out, "- **Load time (s):** {:.2}", loaded.doc.load_time);
    let _ = writeln!(
        out,
        "- **Data size:** {}\n",
        fmt_gib_val(loaded.doc.data_size)
    );

    let _ = writeln!(
        out,
        "| Query | Cold (ms) | Rep 2 (ms) | Rep 3 (ms) | Best Hot (ms) | Winner | Spread (ms) | Qualification |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|---:|---|");
    let (mut qualified_count, mut hot_sum_ms) = (0_usize, 0.0_f64);
    for qid in 0..TOTAL_QUERIES {
        let reps = loaded.doc.result.get(qid).map_or(&[][..], Vec::as_slice);
        let ms = |idx: usize| reps.get(idx).copied().flatten().map(|s| s * 1_000.0);
        match qualify_result_query(&loaded, qid) {
            Ok(q) => {
                qualified_count += 1;
                hot_sum_ms += q.latency_ms;
                let _ = writeln!(
                    out,
                    "| Q{qid:02} | {:.2} | {:.2} | {:.2} | {:.2} | {} | {:.2} | QUALIFIED |",
                    q.cold_ms, q.rep2_ms, q.rep3_ms, q.latency_ms, q.repetition, q.spread_ms
                );
            }
            Err(reason) => {
                let _ = writeln!(
                    out,
                    "| Q{qid:02} | {} | {} | {} | - | - | - | REJECTED: {reason} |",
                    fmt_opt_f64(ms(0), 2),
                    fmt_opt_f64(ms(1), 2),
                    fmt_opt_f64(ms(2), 2),
                );
            }
        }
    }
    let _ = writeln!(
        out,
        "\n- **Qualified queries:** {qualified_count}/{TOTAL_QUERIES} (best-hot total: {hot_sum_ms:.2} ms)"
    );
    Ok(out)
}

#[derive(Default)]
struct QueryComparisonRow {
    query_id: usize,
    cold_ms: Option<f64>,
    hot_ms: Option<f64>,
    ref_ms: Option<f64>,
    delta_ms: Option<f64>,
    delta_pct: Option<f64>,
    ins_ratio: Option<f64>,
    cm_ratio: Option<f64>,
    bic: Option<u64>,
    ref_c: Option<u64>,
    ipc: Option<f64>,
    ins_per_row: Option<f64>,
    work_cell: String,
    alloc_cell: String,
    evidence: String,
    spread_ms: Option<f64>,
    status: RegressionStatus,
}

/// Runs provenance verification, fail-closed compatibility checks, strict
/// 3-repetition qualification across expected queries, independent diagnostic
/// winner pairing, per-query confirmation gating, and renders all triage tables.
///
/// # Errors
///
/// Returns an error if any artifact fails loading, checksums, provenance
/// compatibility, or 3-repetition qualification.
pub fn compare_clickbench(request: &CompareRequest) -> Result<String, String> {
    let sha = &request.expected_sha256;
    let candidate = load_result(
        &request.candidate,
        request.candidate_manifest.as_deref(),
        request.candidate_regime,
        sha.candidate.as_deref(),
        "candidate",
    )?;
    let control = load_result(
        &request.control,
        request.control_manifest.as_deref(),
        request.control_regime,
        sha.control.as_deref(),
        "control",
    )?;
    let confirm = request
        .confirm_candidate
        .as_deref()
        .map(|p| {
            load_result(
                p,
                request.confirm_candidate_manifest.as_deref(),
                request.confirm_candidate_regime,
                sha.confirm_candidate.as_deref(),
                "confirm-candidate",
            )
        })
        .transpose()?;
    let reference = load_reference(
        &request.reference,
        request.reference_regime,
        sha.reference.as_deref(),
    )?;
    let work = request
        .work
        .as_deref()
        .map(|p| load_work_artifact(p, sha.work.as_deref()))
        .transpose()?;
    let allocations = request
        .allocations
        .as_deref()
        .map(|p| load_allocations_artifact(p, sha.allocations.as_deref()))
        .transpose()?;
    let hardware = request
        .hardware
        .as_deref()
        .map(|p| load_hardware(p, sha.hardware.as_deref()))
        .transpose()?;

    validate_compatibility(&CompatibilityInputs {
        stage: request.stage,
        candidate: &candidate,
        control: &control,
        confirm: confirm.as_ref(),
        reference: &reference,
        work: work.as_ref(),
        allocations: allocations.as_ref(),
        hardware: hardware.as_ref(),
    })?;

    let expected_queries: BTreeSet<usize> = candidate
        .manifest
        .as_ref()
        .and_then(|m| m.queries.as_ref())
        .map_or_else(
            || (0..TOTAL_QUERIES).collect(),
            |qs| qs.iter().copied().collect(),
        );

    let alloc_cell = allocations.as_ref().map_or("-", |a| {
        match a
            .artifact
            .memory_families
            .exact_requested_allocations
            .effective_status(a.artifact.allocation_window.as_ref())
        {
            EvidenceStatus::Complete => "proc-wide",
            EvidenceStatus::Partial => "partial/invalid",
            EvidenceStatus::Unavailable | EvidenceStatus::NotApplicable => "unavailable",
        }
    });
    let mut rows = Vec::with_capacity(TOTAL_QUERIES);
    let mut qualification_errors = Vec::new();
    for qid in 0..TOTAL_QUERIES {
        if !expected_queries.contains(&qid) {
            rows.push(QueryComparisonRow {
                query_id: qid,
                work_cell: "-".to_owned(),
                alloc_cell: "-".to_owned(),
                evidence: "not-in-subset".to_owned(),
                ..Default::default()
            });
            continue;
        }
        let q_res = |label: &str, r: &LoadedResult| {
            qualify_result_query(r, qid).map_err(|e| format!("{label} Q{qid:02}: {e}"))
        };
        let qual = (|| -> Result<_, String> {
            let (cand_q, ctrl_q) = (q_res("candidate", &candidate)?, q_res("control", &control)?);
            let ref_e = reference
                .queries
                .get(&qid)
                .ok_or_else(|| format!("reference Q{qid:02}: missing query entry"))?;
            let ref_q =
                qualify_reference_entry(ref_e).map_err(|e| format!("reference Q{qid:02}: {e}"))?;
            let ref_ns = latency_ms_to_ns(qid, ref_q.latency_ms)?;
            let conf = match &confirm {
                Some(cf) => {
                    let q = q_res("confirm-candidate", cf)?;
                    let cd = q.latency_ms - ctrl_q.latency_ms;
                    Some((
                        cd,
                        (ctrl_q.latency_ms > 0.0).then(|| cd / ctrl_q.latency_ms * 100.0),
                        q.spread_ms,
                    ))
                }
                None => None,
            };
            Ok((cand_q, ctrl_q, ref_e, ref_q, ref_ns, conf))
        })();
        let (cand_q, ctrl_q, ref_entry, ref_q, ref_ns, confirm_delta) = match qual {
            Ok(v) => v,
            Err(e) => {
                qualification_errors.push(e);
                continue;
            }
        };

        let delta_ms = cand_q.latency_ms - ctrl_q.latency_ms;
        let delta_pct = (ctrl_q.latency_ms > 0.0).then(|| delta_ms / ctrl_q.latency_ms * 100.0);
        let spread_ms = cand_q.spread_ms.max(ctrl_q.spread_ms);
        let status = classify_regression(Some(delta_ms), delta_pct, Some(spread_ms), confirm_delta);

        let mut evidence = vec![format!(
            "timing=cand-r{}/ctrl-r{}",
            cand_q.repetition, ctrl_q.repetition
        )];
        let hw_entry = match hardware.as_ref().map(|hw| resolve_hw_row(hw, qid)) {
            Some(Ok((rep, rec))) => {
                evidence.push(format!("hw=own-winner(r{rep})"));
                Some(rec)
            }
            Some(Err(reason)) => {
                evidence.push(format!("hw=unavailable({reason})"));
                None
            }
            None => {
                evidence.push("hw=unavailable".to_owned());
                None
            }
        };

        let work_cell = match work.as_ref().map(|wk| {
            select_diagnostic_winner(
                &wk.paired,
                qid,
                wk.provenance.run_id.as_deref(),
                |w| w.elapsed_secs,
                "unpaired",
                "incomplete-work-reps",
            )
        }) {
            Some(Ok((k, w))) => {
                evidence.push(format!(
                    "work={}/own-winner(r{})",
                    w.status.as_str(),
                    k.repetition
                ));
                format!(
                    "sc={} f={} b={}",
                    fmt_opt_u64(w.counts.scans_built),
                    fmt_opt_u64(w.counts.files_opened),
                    fmt_opt_u64(w.counts.bytes_read)
                )
            }
            Some(Err(reason)) => {
                evidence.push(format!("work=unavailable({reason})"));
                "unavailable".to_owned()
            }
            None => "-".to_owned(),
        };

        let derived = hw_entry.map(|h| {
            DerivedHardwareMetrics::compute(&h.counters, h.wall_ns, h.matching_physical_input_rows)
        });
        let matched = ref_entry.counter_repetition == Some(ref_q.repetition);
        if !matched && (ref_entry.instructions.is_some() || ref_entry.cache_misses.is_some()) {
            evidence.push("ref-hw=unmatched-rep".to_owned());
        }
        let ratios = hw_entry.filter(|_| matched).map(|h| {
            let ref_d = HardwareCounterDelta {
                instructions: ref_entry.instructions,
                cache_misses: ref_entry.cache_misses,
                ..Default::default()
            };
            HardwareComparisonRatios::compute(&h.counters, h.wall_ns, &ref_d, ref_ns)
        });
        let bic = hw_entry.and_then(|h| h.counters.cache_misses);
        let ref_c = ref_entry.cache_misses;

        rows.push(QueryComparisonRow {
            query_id: qid,
            cold_ms: Some(cand_q.cold_ms),
            hot_ms: Some(cand_q.latency_ms),
            ref_ms: Some(ref_q.latency_ms),
            delta_ms: Some(delta_ms),
            delta_pct,
            ins_ratio: ratios.as_ref().and_then(|r| r.ins_ratio),
            cm_ratio: ratios.as_ref().and_then(|r| r.cm_ratio),
            bic,
            ref_c,
            ipc: derived.as_ref().and_then(|d| d.ipc),
            ins_per_row: derived.as_ref().and_then(|d| d.instructions_per_row),
            work_cell,
            alloc_cell: alloc_cell.to_owned(),
            evidence: evidence.join("; "),
            spread_ms: Some(spread_ms),
            status,
        });
    }

    if !qualification_errors.is_empty() {
        return Err(format!(
            "ClickBench qualification failed ({} error(s)):\n  - {}",
            qualification_errors.len(),
            qualification_errors.join("\n  - ")
        ));
    }

    Ok(render_comparison_markdown(&ComparisonRenderContext {
        stage: request.stage,
        candidate: &candidate,
        control: &control,
        confirm: confirm.as_ref(),
        reference: &reference,
        work: work.as_ref(),
        allocations: allocations.as_ref(),
        hardware: hardware.as_ref(),
        expected_queries: &expected_queries,
        rows: &rows,
    }))
}

struct ComparisonRenderContext<'a> {
    stage: ComparisonStage,
    candidate: &'a LoadedResult,
    control: &'a LoadedResult,
    confirm: Option<&'a LoadedResult>,
    reference: &'a LoadedReference,
    work: Option<&'a LoadedWorkArtifact>,
    allocations: Option<&'a LoadedAllocations>,
    hardware: Option<&'a LoadedHardware>,
    expected_queries: &'a BTreeSet<usize>,
    rows: &'a [QueryComparisonRow],
}

fn render_comparison_markdown(ctx: &ComparisonRenderContext<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# ClickBench Native Comparison ({})\n", ctx.stage);
    let _ = writeln!(
        out,
        "- **Required reuse regime:** `{}`",
        ctx.stage.required_reuse_regime()
    );
    let _ = writeln!(
        out,
        "- **Frozen control preserved:** `{}`",
        ctx.control.path.display()
    );
    let _ = writeln!(
        out,
        "- **Regression rule:** flag when Δ% > {REGRESSION_REL_THRESHOLD_PCT:.0}% OR Δms > {REGRESSION_ABS_THRESHOLD_MS:.0} ms; confirm only per query beyond combined repetition spread with `--confirm-candidate`\n"
    );

    let _ = writeln!(out, "## Provenance & Checksums\n");
    let _ = writeln!(
        out,
        "| Role | Path | SHA-256 | Mode | Reuse Regime | Run ID |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|");
    let mut res_row = |role: &str, r: &LoadedResult| {
        let _ = writeln!(
            out,
            "| {role} | `{}` | `{}` | `{}` | `{}` | run={} |",
            r.path.display(),
            r.sha256,
            r.mode.slug(),
            r.reuse_regime.map_or("unspecified", ReuseRegime::as_str),
            r.run_id.as_deref().unwrap_or("-"),
        );
    };
    res_row("Candidate", ctx.candidate);
    res_row("Control", ctx.control);
    if let Some(cf) = ctx.confirm {
        res_row("Confirm", cf);
    }
    let _ = writeln!(
        out,
        "| Reference | `{}` | `{}` | reference | `{}` | run={} |",
        ctx.reference.path.display(),
        ctx.reference.sha256,
        ctx.reference.reuse_regime,
        ctx.reference.provenance.run_id.as_deref().unwrap_or("-"),
    );
    let mut diag_row = |role: &str, path: &Path, sha: &str, p: &ClickBenchArtifactProvenance| {
        let _ = writeln!(
            out,
            "| {role} | `{}` | `{sha}` | `{}` | `{}` | run={} |",
            path.display(),
            p.mode.as_deref().unwrap_or(role),
            p.reuse_regime.map_or("unspecified", ReuseRegime::as_str),
            p.run_id.as_deref().unwrap_or("-"),
        );
    };
    if let Some(w) = ctx.work {
        diag_row("Work", &w.path, &w.sha256, &w.provenance);
    }
    if let Some(a) = ctx.allocations {
        diag_row("Allocations", &a.path, &a.sha256, &a.artifact.provenance);
    }
    if let Some(h) = ctx.hardware {
        diag_row("Hardware", &h.path, &h.sha256, &h.provenance);
    }

    let _ = writeln!(out, "\n## Per-Query Comparison (Q00–Q42)\n");
    let _ = writeln!(
        out,
        "| Query | Cold | Hot | Ref | Δms | Δ% | InsR | CmR | BiC | RefC | IPC | Instructions/row | Work | Allocation | Evidence |"
    );
    let _ = writeln!(
        out,
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---|---|"
    );
    for r in ctx.rows {
        let _ = writeln!(
            out,
            "| Q{:02} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            r.query_id,
            fmt_opt_f64(r.cold_ms, 2),
            fmt_opt_f64(r.hot_ms, 2),
            fmt_opt_f64(r.ref_ms, 2),
            fmt_opt_f64(r.delta_ms, 2),
            fmt_opt_f64(r.delta_pct, 1),
            fmt_opt_f64(r.ins_ratio, 2),
            fmt_opt_f64(r.cm_ratio, 2),
            fmt_opt_u64(r.bic),
            fmt_opt_u64(r.ref_c),
            fmt_opt_f64(r.ipc, 2),
            fmt_opt_f64(r.ins_per_row, 2),
            r.work_cell,
            r.alloc_cell,
            r.evidence,
        );
    }

    let _ = writeln!(out, "\n## Cold / Warm Work\n");
    let _ = writeln!(
        out,
        "| Phase | Repetitions | Segments scanned | Hashes computed | Dict slices | Unpaired excluded |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|---:|---:|");
    if let Some(w) = ctx.work {
        let runs = ctx.candidate.manifest.as_ref().map_or(3, |m| m.runs);
        for (label, rep_range) in [
            ("Cold (rep 1)", 1_usize..=1_usize),
            ("Warm (reps 2..N)", 2_usize..=runs),
        ] {
            let expected_slots: BTreeSet<(usize, usize)> = ctx
                .expected_queries
                .iter()
                .flat_map(|&q| rep_range.clone().map(move |r| (q, r)))
                .collect();
            let mut by_slot: BTreeMap<(usize, usize), &PairedWorkRep> = BTreeMap::new();
            let mut duplicate_slots = 0_usize;
            for (k, v) in &w.paired {
                if !rep_range.contains(&k.repetition) {
                    continue;
                }
                if by_slot.insert((k.query_id, k.repetition), v).is_some() {
                    duplicate_slots += 1;
                }
            }
            let sum = |f: fn(&WorkCounts) -> Option<u64>| {
                format_complete_sum_by_slot(&by_slot, &expected_slots, duplicate_slots, f)
            };
            let _ = writeln!(
                out,
                "| {label} | {}/{} | {} | {} | {} | 0 |",
                by_slot.len(),
                expected_slots.len(),
                sum(|c| c.segments_scanned),
                sum(|c| c.hashes_computed),
                sum(|c| c.dict_slices_materialized),
            );
        }
    } else {
        let _ = writeln!(
            out,
            "| Cold (rep 1) | 0 | unavailable | unavailable | unavailable | - |"
        );
        let _ = writeln!(
            out,
            "| Warm (reps 2..N) | 0 | unavailable | unavailable | unavailable | - |"
        );
    }

    let fam = ctx.allocations.map(|a| &a.artifact.memory_families);
    let _ = writeln!(out, "\n## Allocation Accounting\n");
    let _ = writeln!(out, "| Metric | Value | Status |");
    let _ = writeln!(out, "|---|---:|---|");
    if let Some(alloc) = ctx.allocations {
        let f3 = &alloc.artifact.memory_families.exact_requested_allocations;
        let st = f3
            .effective_status(alloc.artifact.allocation_window.as_ref())
            .as_str();
        let yn = |b: Option<bool>| b.map_or("-", |v| if v { "true" } else { "false" });
        let (calls, req_b) = (
            fmt_opt_u64(f3.successful_calls),
            fmt_bytes_opt(f3.requested_bytes),
        );
        let (live_b, peak_b) = (
            fmt_bytes_opt(f3.live_balance_bytes),
            fmt_bytes_opt(f3.peak_live_bytes),
        );
        let vo = format!("{} / {}", yn(f3.valid), yn(f3.overflow));
        for (name, val) in [
            ("Successful calls (process-wide)", calls),
            ("Requested bytes (process-wide)", req_b),
            ("Live balance", live_b),
            ("Peak live", peak_b),
            ("Valid / Overflow", vo),
        ] {
            let _ = writeln!(out, "| {name} | {val} | {st} |");
        }
    } else {
        let _ = writeln!(
            out,
            "| Exact requested allocations | unavailable | unavailable |"
        );
    }

    let _ = writeln!(out, "\n## Allocator Commitment\n");
    let _ = writeln!(out, "| Metric | Value | Note |");
    let _ = writeln!(out, "|---|---:|---|");
    let f1 = fam.map(|m| &m.process_residency_and_arenas);
    let peak_rss = ctx
        .candidate
        .doc
        .wyrd
        .server_peak_rss_bytes
        .or_else(|| f1.and_then(|x| x.peak_rss_bytes));
    let curr_rss = ctx
        .candidate
        .doc
        .wyrd
        .server_current_rss_bytes
        .or_else(|| f1.and_then(|x| x.current_rss_bytes));
    let _ = writeln!(
        out,
        "| Peak RSS | {} | process residency |",
        fmt_bytes_opt(peak_rss)
    );
    let _ = writeln!(
        out,
        "| Current RSS | {} | process residency |",
        fmt_bytes_opt(curr_rss)
    );
    let _ = writeln!(
        out,
        "| Peak committed | {} | allocator arena |",
        fmt_bytes_opt(f1.and_then(|x| x.peak_committed_bytes))
    );
    let _ = writeln!(
        out,
        "| Current committed snapshot | {} | snapshot only (never cumulative) |",
        fmt_bytes_opt(f1.and_then(|x| x.current_committed_bytes))
    );
    let _ = writeln!(
        out,
        "| Cumulative committed | {} | {} |",
        fmt_bytes_opt(f1.and_then(|x| x.cumulative_committed_bytes)),
        f1.and_then(|x| x.cumulative_committed_note.as_deref())
            .unwrap_or("unavailable")
    );

    let _ = writeln!(out, "\n## Governed Resources\n");
    let _ = writeln!(out, "| Metric | Value | Status |");
    let _ = writeln!(out, "|---|---:|---|");
    let f2 = fam.map(|m| &m.governed_resources);
    let _ = writeln!(
        out,
        "| Reservation peak | {} | {} |",
        fmt_bytes_opt(f2.and_then(|x| x.reservation_peak_bytes)),
        f2.map_or("unavailable", |x| x.status.as_str())
    );
    let _ = writeln!(
        out,
        "| Retained balance | {} | {} |",
        fmt_bytes_opt(f2.and_then(|x| x.retained_balance_bytes)),
        f2.map_or("unavailable", |x| x.status.as_str())
    );
    let _ = writeln!(
        out,
        "| Shutdown settled bytes | {} | verified_zero={} |",
        fmt_opt_u64(f2.and_then(|x| x.shutdown_settled_bytes)),
        f2.and_then(|x| x.shutdown_verified_zero)
            .map_or("-", |v| if v { "true" } else { "false" })
    );

    let (cw, kw) = (&ctx.candidate.doc.wyrd, &ctx.control.doc.wyrd);
    let _ = writeln!(out, "\n## Storage\n");
    let _ = writeln!(out, "| Metric | Candidate | Control |");
    let _ = writeln!(out, "|---|---:|---:|");
    let _ = writeln!(
        out,
        "| Total disk footprint | {} | {} |",
        fmt_gib_val(ctx.candidate.doc.data_size),
        fmt_gib_val(ctx.control.doc.data_size)
    );
    let _ = writeln!(
        out,
        "| Live data bytes | {} | {} |",
        fmt_gib_val(cw.live_data_bytes),
        fmt_gib_val(kw.live_data_bytes)
    );
    let _ = writeln!(
        out,
        "| Live Vortex bytes | {} | {} |",
        fmt_gib_val(cw.live_vortex_bytes),
        fmt_gib_val(kw.live_vortex_bytes)
    );
    let _ = writeln!(
        out,
        "| Live Parquet bytes | {} | {} |",
        fmt_gib_val(cw.live_parquet_bytes),
        fmt_gib_val(kw.live_parquet_bytes)
    );
    let _ = writeln!(
        out,
        "| Published objects | {} | {} |",
        cw.published_objects, kw.published_objects
    );

    let _ = writeln!(out, "\n## Loading\n");
    let _ = writeln!(out, "| Metric | Candidate | Control |");
    let _ = writeln!(out, "|---|---:|---:|");
    let _ = writeln!(
        out,
        "| Load time (s) | {:.2} | {:.2} |",
        ctx.candidate.doc.load_time, ctx.control.doc.load_time
    );
    let _ = writeln!(
        out,
        "| Rows loaded | {} | {} |",
        cw.rows_loaded, kw.rows_loaded
    );
    let _ = writeln!(
        out,
        "| Throughput (rows/s) | {:.0} | {:.0} |",
        cw.rows_per_sec, kw.rows_per_sec
    );

    let _ = writeln!(out, "\n## Regression Ranking\n");
    let _ = writeln!(out, "| Rank | Query | Δms | Δ% | Spread (ms) | Status |");
    let _ = writeln!(out, "|---:|---|---:|---:|---:|---|");
    let mut ranked: Vec<&QueryComparisonRow> =
        ctx.rows.iter().filter(|r| r.status.is_flagged()).collect();
    ranked.sort_by(|a, b| {
        b.delta_ms
            .unwrap_or(f64::NEG_INFINITY)
            .total_cmp(&a.delta_ms.unwrap_or(f64::NEG_INFINITY))
    });
    if ranked.is_empty() {
        let _ = writeln!(out, "| - | none | - | - | - | NO_FLAGS |");
    } else {
        for (idx, r) in ranked.iter().enumerate() {
            let _ = writeln!(
                out,
                "| {} | Q{:02} | {} | {} | {} | {} |",
                idx + 1,
                r.query_id,
                fmt_opt_f64(r.delta_ms, 2),
                fmt_opt_f64(r.delta_pct, 1),
                fmt_opt_f64(r.spread_ms, 2),
                r.status.as_str(),
            );
        }
    }

    out
}

#[cfg(test)]
#[path = "clickbench_compare_tests.rs"]
mod tests;
