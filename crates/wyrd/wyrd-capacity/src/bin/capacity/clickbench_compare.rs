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

use crate::clickbench::modes::{
    ClickBenchAllocationsArtifact, ClickBenchArtifactProvenance, ClickBenchMode,
    ClickBenchRunManifest, RUN_MANIFEST_FILENAME, ReuseRegime, sha256_hex, workload_slug,
};
use crate::clickbench::report::to_gib;
use crate::clickbench::work_diagnostics::{WorkCounts, fmt_opt_u64};
use crate::clickbench::work_reports::{fmt_bytes_opt, select_best_hot_rep};
use crate::clickbench::{ClickBenchResultJson, TOTAL_QUERIES};

/// Relative regression threshold (%) triggering a triage flag.
pub const REGRESSION_REL_THRESHOLD_PCT: f64 = 10.0;

/// Absolute regression threshold (ms) triggering a triage flag.
pub const REGRESSION_ABS_THRESHOLD_MS: f64 = 10.0;

/// ClickBench evaluation stage determining required cache/reuse regime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComparisonStage {
    /// Stage 1: disabled-reuse / cold-cache comparison.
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

/// One parsed hardware-counter entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HardwareQueryEntry {
    /// Query label (`"Q00"`..=`"Q42"`).
    pub query: String,
    /// Execution identity for exact timing-repetition pairing.
    #[serde(default)]
    pub run_id: Option<String>,
    /// One-based repetition index for exact pairing.
    #[serde(default)]
    pub repetition: Option<usize>,
    /// W3C trace ID for exact pairing.
    #[serde(default)]
    pub trace_id: Option<String>,
    /// Wall time in milliseconds for independent winner selection.
    #[serde(default)]
    pub wall_ms: Option<f64>,
    /// Rows processed (used for `instructions / row`).
    #[serde(default)]
    pub rows: Option<u64>,
    /// Retired instructions.
    #[serde(default)]
    pub instructions: Option<u64>,
    /// Instructions per cycle.
    #[serde(default)]
    pub ipc: Option<f64>,
    /// Last-level cache misses.
    #[serde(default)]
    pub cache_misses: Option<u64>,
}

/// Loaded hardware-counter artifact with provenance and pairing index.
#[derive(Debug, Clone)]
pub struct LoadedHardware {
    /// Source file path.
    pub path: PathBuf,
    /// SHA-256 checksum of raw file bytes.
    pub sha256: String,
    /// Embedded provenance envelope.
    pub provenance: ClickBenchArtifactProvenance,
    /// Entries with complete `(run_id, query_id, repetition, trace_id)` identity.
    pub paired: BTreeMap<RepetitionKey, HardwareQueryEntry>,
    /// Entries missing full timing-repetition identity.
    pub unpaired_queries: BTreeSet<usize>,
}

/// One paired repetition inside a loaded `work_diagnostics.json` artifact,
/// reusing the canonical [`WorkCounts`] producer type directly.
#[derive(Debug, Clone)]
pub struct PairedWorkRep {
    /// Evidence completeness status string (`complete`, `partial`, `unavailable`, `not_applicable`).
    pub status: String,
    /// Elapsed request latency in seconds for independent winner selection.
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
    /// Count of repetitions lacking `run_id` or `trace_id`.
    pub unpaired_count: usize,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone)]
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

fn verify_checksum(label: &str, actual: &str, expected: Option<&str>) -> Result<(), String> {
    if let Some(exp) = expected {
        let norm = exp.trim().to_ascii_lowercase();
        if actual != norm {
            return Err(format!(
                "{label} SHA-256 checksum mismatch: expected {norm}, got {actual}"
            ));
        }
    }
    Ok(())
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
        verify_checksum(label, &sha256_hex(&canonical), Some(exp))?;
    }
    Ok(())
}

fn parse_query_id(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim().trim_start_matches(['q', 'Q']);
    let id: usize = trimmed
        .parse()
        .map_err(|_| format!("invalid query id '{raw}'"))?;
    if id >= TOTAL_QUERIES {
        return Err(format!(
            "query id {id} out of range 0..{}",
            TOTAL_QUERIES - 1
        ));
    }
    Ok(id)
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
    let bytes = fs::read(path).map_err(|e| format!("read {label} {}: {e}", path.display()))?;
    let sha256 = sha256_hex(&bytes);
    verify_checksum(label, &sha256, expected_sha256)?;
    let doc: ClickBenchResultJson = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse {label} {}: {e}", path.display()))?;

    let manifest_path = explicit_manifest.map(Path::to_path_buf).or_else(|| {
        let sibling = path.parent()?.join(RUN_MANIFEST_FILENAME);
        sibling.exists().then_some(sibling)
    });
    let manifest = match manifest_path {
        Some(mp) => {
            let mbytes = fs::read(&mp)
                .map_err(|e| format!("read {label} manifest {}: {e}", mp.display()))?;
            let m: ClickBenchRunManifest = serde_json::from_slice(&mbytes)
                .map_err(|e| format!("parse {label} manifest {}: {e}", mp.display()))?;
            verify_checksum(
                &format!("{label} manifest result"),
                &sha256,
                Some(&m.result_sha256),
            )?;
            Some(m)
        }
        None => None,
    };

    let mode = if let Some(m) = &manifest {
        m.mode
    } else if let Some(raw_mode) = doc.wyrd.profile_mode.as_deref() {
        ClickBenchMode::parse_slug(raw_mode)
            .ok_or_else(|| format!("{label} declares unknown measurement mode '{raw_mode}'"))?
    } else {
        ClickBenchMode::Default
    };
    let reuse_regime = manifest
        .as_ref()
        .and_then(|m| m.reuse_regime)
        .or(regime_override);
    if let (Some(m_reg), Some(cli_reg)) = (
        manifest.as_ref().and_then(|m| m.reuse_regime),
        regime_override,
    ) && m_reg != cli_reg
    {
        return Err(format!(
            "{label} reuse regime mismatch: manifest declares '{m_reg}', CLI declared '{cli_reg}'"
        ));
    }

    Ok(LoadedResult {
        path: path.to_path_buf(),
        sha256,
        doc,
        run_id: manifest.as_ref().map(|m| m.run_id.clone()),
        manifest,
        reuse_regime,
        mode,
    })
}

fn load_envelope_and_queries<T: for<'de> Deserialize<'de>>(
    path: &Path,
    expected_raw_sha256: Option<&str>,
    label: &str,
) -> Result<(String, ClickBenchArtifactProvenance, Vec<T>), String> {
    let bytes = fs::read(path).map_err(|e| format!("read {label} {}: {e}", path.display()))?;
    let sha256 = sha256_hex(&bytes);
    verify_checksum(label, &sha256, expected_raw_sha256)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse {label} {}: {e}", path.display()))?;

    let (provenance, queries_val): (ClickBenchArtifactProvenance, serde_json::Value) =
        if value.is_array() {
            (ClickBenchArtifactProvenance::default(), value)
        } else if value.is_object() {
            let prov = value
                .get("provenance")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("parse {label} provenance {}: {e}", path.display()))?
                .unwrap_or_default();
            let list = value.get("queries").cloned().ok_or_else(|| {
                format!("{label} object {} missing 'queries' array", path.display())
            })?;
            (prov, list)
        } else {
            return Err(format!(
                "{label} {} must be a JSON array or provenance-wrapped object",
                path.display()
            ));
        };

    verify_payload_checksum(
        &format!("{label} payload"),
        &queries_val,
        provenance.sha256.as_deref(),
    )?;
    let entries: Vec<T> = serde_json::from_value(queries_val)
        .map_err(|e| format!("parse {label} queries {}: {e}", path.display()))?;
    Ok((sha256, provenance, entries))
}

/// Loads a reference JSON file (array or provenance-wrapped object).
///
/// # Errors
///
/// Returns an error if reading, parsing, checksum verification, query id
/// validation, or reuse-regime resolution fails.
pub fn load_reference(
    path: &Path,
    regime_override: Option<ReuseRegime>,
    expected_sha256: Option<&str>,
) -> Result<LoadedReference, String> {
    let (sha256, provenance, entries): (
        String,
        ClickBenchArtifactProvenance,
        Vec<ReferenceQueryEntry>,
    ) = load_envelope_and_queries(path, expected_sha256, "reference")?;
    if let (Some(er), Some(cr)) = (provenance.reuse_regime, regime_override)
        && er != cr
    {
        return Err(format!(
            "reference reuse regime mismatch: file declares '{er}', CLI declared '{cr}'"
        ));
    }
    let reuse_regime = provenance.reuse_regime.or(regime_override).ok_or_else(|| {
        "reference lacks reuse_regime provenance; declare it in the envelope or pass --reference-regime <disabled|enabled>".to_owned()
    })?;
    let mut queries = BTreeMap::new();
    for entry in entries {
        let qid = parse_query_id(&entry.query)?;
        if queries.insert(qid, entry).is_some() {
            return Err(format!("reference contains duplicate query Q{qid:02}"));
        }
    }
    Ok(LoadedReference {
        path: path.to_path_buf(),
        sha256,
        provenance,
        reuse_regime,
        queries,
    })
}

/// Loads a hardware-counter JSON artifact, verifying raw and payload checksums
/// and rejecting duplicate repetition keys.
///
/// # Errors
///
/// Returns an error on read, parse, checksum, or duplicate-key failure.
pub fn load_hardware(path: &Path, expected_sha256: Option<&str>) -> Result<LoadedHardware, String> {
    let (sha256, provenance, entries): (
        String,
        ClickBenchArtifactProvenance,
        Vec<HardwareQueryEntry>,
    ) = load_envelope_and_queries(path, expected_sha256, "hardware")?;
    let mut paired = BTreeMap::new();
    let mut unpaired_queries = BTreeSet::new();
    for entry in entries {
        let qid = parse_query_id(&entry.query)?;
        let run_id = entry.run_id.clone().or_else(|| provenance.run_id.clone());
        match (run_id, entry.repetition, entry.trace_id.clone()) {
            (Some(rid), Some(rep), Some(tid)) if !rid.is_empty() && !tid.is_empty() && rep >= 1 => {
                let key = RepetitionKey {
                    run_id: rid,
                    query_id: qid,
                    repetition: rep,
                    trace_id: tid,
                };
                if paired.insert(key, entry).is_some() {
                    return Err(format!(
                        "hardware artifact contains duplicate repetition key for Q{qid:02}"
                    ));
                }
            }
            _ => {
                unpaired_queries.insert(qid);
            }
        }
    }
    Ok(LoadedHardware {
        path: path.to_path_buf(),
        sha256,
        provenance,
        paired,
        unpaired_queries,
    })
}

/// Loads a `work_diagnostics.json` artifact reusing the canonical [`WorkCounts`]
/// type and rejecting duplicate `(run_id, query_id, repetition, trace_id)` keys.
///
/// # Errors
///
/// Returns an error on read, parse, checksum, or duplicate-key failure.
pub fn load_work_artifact(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<LoadedWorkArtifact, String> {
    let bytes = fs::read(path).map_err(|e| format!("read work {}: {e}", path.display()))?;
    let sha256 = sha256_hex(&bytes);
    verify_checksum("work", &sha256, expected_sha256)?;
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse work {}: {e}", path.display()))?;

    let ep = value.get("execution_provenance");
    let mut provenance: ClickBenchArtifactProvenance = ep
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("parse work provenance {}: {e}", path.display()))?
        .unwrap_or_default();
    if provenance.run_id.is_none() {
        provenance.run_id = value
            .get("run_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
    }
    if provenance.mode.is_none() {
        provenance.mode = ep
            .and_then(|p| p.get("capture_mode"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
    }

    let mut paired = BTreeMap::new();
    let mut unpaired_count = 0_usize;
    if let Some(reps) = value
        .get("repetitions")
        .and_then(serde_json::Value::as_array)
    {
        for rep in reps {
            let rep_run_id = rep
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| provenance.run_id.clone());
            let qid = rep
                .get("query_id")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| usize::try_from(v).ok());
            let repetition = rep
                .get("repetition")
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .or_else(|| {
                    rep.get("run_idx")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok())
                        .map(|idx| idx + 1)
                });
            let trace_id = rep
                .get("trace_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let elapsed_secs = rep.get("elapsed_secs").and_then(serde_json::Value::as_f64);
            let status = rep
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unavailable")
                .to_owned();
            let counts: WorkCounts = rep
                .get("counts")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("parse work counts {}: {e}", path.display()))?
                .unwrap_or_default();
            match (rep_run_id, qid, repetition, trace_id) {
                (Some(rid), Some(q), Some(r), Some(tid))
                    if !rid.is_empty() && !tid.is_empty() && r >= 1 =>
                {
                    let key = RepetitionKey {
                        run_id: rid,
                        query_id: q,
                        repetition: r,
                        trace_id: tid,
                    };
                    if paired
                        .insert(
                            key,
                            PairedWorkRep {
                                status,
                                elapsed_secs,
                                counts,
                            },
                        )
                        .is_some()
                    {
                        return Err(format!(
                            "work artifact contains duplicate repetition key for Q{q:02} rep {r}"
                        ));
                    }
                }
                _ => unpaired_count += 1,
            }
        }
    }

    Ok(LoadedWorkArtifact {
        path: path.to_path_buf(),
        sha256,
        provenance,
        paired,
        unpaired_count,
    })
}

/// Loads a standalone `allocations.json` artifact by deserializing the single
/// canonical [`ClickBenchAllocationsArtifact`] producer type directly.
///
/// # Errors
///
/// Returns an error on read, parse, or checksum failure.
pub fn load_allocations_artifact(
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<LoadedAllocations, String> {
    let bytes = fs::read(path).map_err(|e| format!("read allocations {}: {e}", path.display()))?;
    let sha256 = sha256_hex(&bytes);
    verify_checksum("allocations", &sha256, expected_sha256)?;
    let artifact: ClickBenchAllocationsArtifact = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse allocations {}: {e}", path.display()))?;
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

fn validate_provenance(
    errors: &mut Vec<String>,
    env: &ClickBenchArtifactProvenance,
    resolved_regime: Option<ReuseRegime>,
    stage: ComparisonStage,
    cm: &ClickBenchRunManifest,
    check: EnvelopeCheck<'_>,
) {
    let label = check.label;
    let required_regime = stage.required_reuse_regime();
    if check.require_run_id && env.run_id.as_deref().is_none_or(str::is_empty) {
        errors.push(format!("{label} missing required run_id provenance"));
    }
    match resolved_regime {
        Some(r) if r == required_regime => {}
        Some(r) => errors.push(format!(
            "{label} reuse regime '{r}' is incompatible with {stage} (requires '{required_regime}')"
        )),
        None => errors.push(format!(
            "{label} missing required reuse_regime provenance for {stage}"
        )),
    }
    if env.workload.as_deref() != Some("clickbench") {
        errors.push(format!(
            "{label} workload mismatch: expected 'clickbench', got {:?}",
            env.workload
        ));
    }
    if !env
        .mode
        .as_deref()
        .is_some_and(|m| check.allowed_modes.contains(&m))
    {
        errors.push(format!(
            "{label} mode mismatch: expected one of {:?}, got {:?}",
            check.allowed_modes, env.mode
        ));
    }
    if env.files != Some(cm.files) {
        errors.push(format!(
            "{label} files mismatch: expected {}, got {:?}",
            cm.files, env.files
        ));
    }
    if env.runs != Some(cm.runs) {
        errors.push(format!(
            "{label} runs mismatch: expected {}, got {:?}",
            cm.runs, env.runs
        ));
    }
    if check.require_tuned && env.tuned != Some(cm.tuned) {
        errors.push(format!(
            "{label} tuned layout mismatch: expected {}, got {:?}",
            cm.tuned, env.tuned
        ));
    }
    if env.server_vcpus != Some(cm.server_vcpus) {
        errors.push(format!(
            "{label} server_vcpus mismatch: expected {}, got {:?}",
            cm.server_vcpus, env.server_vcpus
        ));
    }
    if env.server_memory_gib != Some(cm.server_memory_gib) {
        errors.push(format!(
            "{label} server_memory_gib mismatch: expected {}, got {:?}",
            cm.server_memory_gib, env.server_memory_gib
        ));
    }
    if env.execution_scope.as_deref() != Some(cm.execution_scope.as_str()) {
        errors.push(format!(
            "{label} execution_scope mismatch: expected '{}', got {:?}",
            cm.execution_scope, env.execution_scope
        ));
    }
    if env.queries != cm.queries {
        errors.push(format!(
            "{label} queries subset mismatch: expected {:?}, got {:?}",
            cm.queries, env.queries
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
    match res.reuse_regime {
        Some(r) if r == stage.required_reuse_regime() => {}
        Some(r) => errors.push(format!(
            "{label} reuse regime '{r}' is incompatible with {stage} (requires '{}')",
            stage.required_reuse_regime()
        )),
        None => errors.push(format!(
            "{label} missing required reuse_regime provenance for {stage}"
        )),
    }
    let Some(m) = &res.manifest else {
        errors.push(format!("{label} missing required run_manifest.json"));
        return;
    };
    if m.mode != ClickBenchMode::Default {
        errors.push(format!(
            "{label} manifest mode '{}' disagrees with official default requirement",
            m.mode.slug()
        ));
    }
    let expected_result_profile_mode = (!m.mode.official_latency_eligible()).then(|| m.mode.slug());
    if res.doc.wyrd.profile_mode.as_deref() != expected_result_profile_mode {
        errors.push(format!(
            "{label} result.json wyrd.profile_mode ({:?}) disagrees with manifest mode '{}'",
            res.doc.wyrd.profile_mode,
            m.mode.slug()
        ));
    }
    if !m.official_latency_eligible {
        errors.push(format!(
            "{label} manifest marks official_latency_eligible=false"
        ));
    }
    if m.run_id.trim().is_empty() {
        errors.push(format!("{label} manifest missing required run_id"));
    }
    let canonical_workload = workload_slug(m.files, m.runs, m.tuned, m.queries.as_deref());
    if m.workload != canonical_workload {
        errors.push(format!(
            "{label} manifest workload '{}' disagrees with canonical workload slug '{canonical_workload}'",
            m.workload
        ));
    }
    let w = &res.doc.wyrd;
    if w.files != m.files
        || w.tuned != m.tuned
        || w.server_vcpus != m.server_vcpus
        || w.server_memory_gib != m.server_memory_gib
    {
        errors.push(format!(
            "{label} result.json wyrd metadata disagrees with run_manifest.json"
        ));
    }
    if let Some(qs) = &m.queries {
        if qs.is_empty() {
            errors.push(format!("{label} manifest query subset cannot be empty"));
        } else if qs.iter().any(|&q| q >= TOTAL_QUERIES) {
            errors.push(format!(
                "{label} manifest query subset contains out-of-range query id (expected 0..{})",
                TOTAL_QUERIES - 1
            ));
        }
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
pub struct CompatibilityInputs<'a> {
    /// Comparison stage enforcing reuse regime.
    pub stage: ComparisonStage,
    /// Official candidate result.
    pub candidate: &'a LoadedResult,
    /// Frozen official control result.
    pub control: &'a LoadedResult,
    /// Optional matched confirmation candidate result.
    pub confirm: Option<&'a LoadedResult>,
    /// Stage-specific reference dataset.
    pub reference: &'a LoadedReference,
    /// Optional work diagnostics artifact.
    pub work: Option<&'a LoadedWorkArtifact>,
    /// Optional standalone allocations artifact.
    pub allocations: Option<&'a LoadedAllocations>,
    /// Optional hardware counter artifact.
    pub hardware: Option<&'a LoadedHardware>,
}

/// Validates compatibility across all artifacts fail-closed for `inputs.stage`.
///
/// # Errors
///
/// Returns an error listing every missing or incompatible provenance field.
pub fn validate_compatibility(inputs: &CompatibilityInputs<'_>) -> Result<(), String> {
    let mut errors = Vec::new();
    check_result_metadata(&mut errors, "candidate", inputs.candidate, inputs.stage);
    check_result_metadata(&mut errors, "control", inputs.control, inputs.stage);
    if let Some(cf) = inputs.confirm {
        check_result_metadata(&mut errors, "confirm-candidate", cf, inputs.stage);
    }

    if let Some(cm) = &inputs.candidate.manifest {
        if let Some(km) = &inputs.control.manifest
            && !manifests_match(cm, km)
        {
            errors.push("control manifest disagrees with candidate workload, resource limits, scope, runs, or query subset".to_owned());
        }
        if let Some(cf) = inputs.confirm
            && let Some(cfm) = &cf.manifest
        {
            if !manifests_match(cm, cfm) {
                errors.push("confirm-candidate manifest disagrees with candidate workload, resource limits, scope, runs, or query subset".to_owned());
            }
            if cfm.run_id == cm.run_id {
                errors.push("confirm-candidate must be a distinct execution (run_id matches candidate; self-confirmation rejected)".to_owned());
            }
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
        if let Some(w) = inputs.work {
            validate_provenance(
                &mut errors,
                &w.provenance,
                w.provenance.reuse_regime,
                inputs.stage,
                cm,
                EnvelopeCheck {
                    label: "work",
                    allowed_modes: &["diagnostics", "profile-cpu"],
                    require_run_id: true,
                    require_tuned: true,
                },
            );
        }
        if let Some(a) = inputs.allocations {
            validate_provenance(
                &mut errors,
                &a.artifact.provenance,
                a.artifact.provenance.reuse_regime,
                inputs.stage,
                cm,
                EnvelopeCheck {
                    label: "allocations",
                    allowed_modes: &["allocations"],
                    require_run_id: true,
                    require_tuned: true,
                },
            );
        }
        if let Some(h) = inputs.hardware {
            validate_provenance(
                &mut errors,
                &h.provenance,
                h.provenance.reuse_regime,
                inputs.stage,
                cm,
                EnvelopeCheck {
                    label: "hardware",
                    allowed_modes: &["hardware"],
                    require_run_id: true,
                    require_tuned: true,
                },
            );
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

fn fmt_opt_f64(value: Option<f64>, decimals: usize) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.decimals$}"))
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
            && rep.status == "complete"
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
        match select_qualified_hot_rep(reps) {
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
    let candidate = load_result(
        &request.candidate,
        request.candidate_manifest.as_deref(),
        request.candidate_regime,
        request.expected_sha256.candidate.as_deref(),
        "candidate",
    )?;
    let control = load_result(
        &request.control,
        request.control_manifest.as_deref(),
        request.control_regime,
        request.expected_sha256.control.as_deref(),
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
                request.expected_sha256.confirm_candidate.as_deref(),
                "confirm-candidate",
            )
        })
        .transpose()?;
    let reference = load_reference(
        &request.reference,
        request.reference_regime,
        request.expected_sha256.reference.as_deref(),
    )?;
    let work = request
        .work
        .as_deref()
        .map(|p| load_work_artifact(p, request.expected_sha256.work.as_deref()))
        .transpose()?;
    let allocations = request
        .allocations
        .as_deref()
        .map(|p| load_allocations_artifact(p, request.expected_sha256.allocations.as_deref()))
        .transpose()?;
    let hardware = request
        .hardware
        .as_deref()
        .map(|p| load_hardware(p, request.expected_sha256.hardware.as_deref()))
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
    if expected_queries.is_empty() || expected_queries.iter().any(|&q| q >= TOTAL_QUERIES) {
        return Err("ClickBench comparison query subset is empty or out of range".to_owned());
    }

    let mut rows = Vec::with_capacity(TOTAL_QUERIES);
    let mut qualification_errors = Vec::new();
    for qid in 0..TOTAL_QUERIES {
        if !expected_queries.contains(&qid) {
            rows.push(QueryComparisonRow {
                query_id: qid,
                cold_ms: None,
                hot_ms: None,
                ref_ms: None,
                delta_ms: None,
                delta_pct: None,
                ins_ratio: None,
                cm_ratio: None,
                bic: None,
                ref_c: None,
                ipc: None,
                ins_per_row: None,
                work_cell: "-".to_owned(),
                alloc_cell: "-".to_owned(),
                evidence: "not-in-subset".to_owned(),
                spread_ms: None,
                status: RegressionStatus::Unavailable,
            });
            continue;
        }
        let cand_q = match select_qualified_hot_rep(
            candidate.doc.result.get(qid).map_or(&[][..], Vec::as_slice),
        ) {
            Ok(q) => q,
            Err(e) => {
                qualification_errors.push(format!("candidate Q{qid:02}: {e}"));
                continue;
            }
        };
        let ctrl_q = match select_qualified_hot_rep(
            control.doc.result.get(qid).map_or(&[][..], Vec::as_slice),
        ) {
            Ok(q) => q,
            Err(e) => {
                qualification_errors.push(format!("control Q{qid:02}: {e}"));
                continue;
            }
        };
        let Some(ref_entry) = reference.queries.get(&qid) else {
            qualification_errors.push(format!("reference Q{qid:02}: missing query entry"));
            continue;
        };
        let ref_q = match qualify_reference_entry(ref_entry) {
            Ok(q) => q,
            Err(e) => {
                qualification_errors.push(format!("reference Q{qid:02}: {e}"));
                continue;
            }
        };
        let confirm_delta = match &confirm {
            Some(cf) => match select_qualified_hot_rep(
                cf.doc.result.get(qid).map_or(&[][..], Vec::as_slice),
            ) {
                Ok(cf_q) => {
                    let cd = cf_q.latency_ms - ctrl_q.latency_ms;
                    let cp = (ctrl_q.latency_ms > 0.0).then(|| cd / ctrl_q.latency_ms * 100.0);
                    Some((cd, cp, cf_q.spread_ms))
                }
                Err(e) => {
                    qualification_errors.push(format!("confirm-candidate Q{qid:02}: {e}"));
                    continue;
                }
            },
            None => None,
        };

        let delta_ms = cand_q.latency_ms - ctrl_q.latency_ms;
        let delta_pct = (ctrl_q.latency_ms > 0.0).then(|| delta_ms / ctrl_q.latency_ms * 100.0);
        let spread_ms = cand_q.spread_ms.max(ctrl_q.spread_ms);
        let status = classify_regression(Some(delta_ms), delta_pct, Some(spread_ms), confirm_delta);

        let mut evidence = vec![format!(
            "timing=cand-r{}/ctrl-r{}",
            cand_q.repetition, ctrl_q.repetition
        )];
        let hw_entry = match hardware.as_ref().map(|hw| {
            let empty = if hw.unpaired_queries.contains(&qid) {
                "missing-rep-id"
            } else {
                "missing"
            };
            select_diagnostic_winner(
                &hw.paired,
                qid,
                hw.provenance.run_id.as_deref(),
                |e| e.wall_ms.map(|ms| ms / 1_000.0),
                empty,
                "incomplete-hw-reps",
            )
        }) {
            Some(Ok((k, e))) => {
                evidence.push(format!("hw=own-winner(r{})", k.repetition));
                Some(e)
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
                evidence.push(format!("work={}/own-winner(r{})", w.status, k.repetition));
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

        let alloc_cell = allocations.as_ref().map_or_else(
            || "-".to_owned(),
            |a| {
                if a.artifact
                    .memory_families
                    .exact_requested_allocations
                    .requested_bytes
                    .is_some()
                {
                    "proc-wide".to_owned()
                } else {
                    "unavailable".to_owned()
                }
            },
        );

        let bic = hw_entry.and_then(|h| h.cache_misses);
        let ref_c = ref_entry.cache_misses;
        let ins_ratio = match (
            hw_entry.and_then(|h| h.instructions),
            ref_entry.instructions,
        ) {
            (Some(ci), Some(ri)) if ri > 0 => Some(ci as f64 / ri as f64),
            _ => None,
        };
        let cm_ratio = match (bic, ref_c) {
            (Some(bc), Some(rc)) if rc > 0 => Some(bc as f64 / rc as f64),
            _ => None,
        };
        let ins_per_row = hw_entry.and_then(|h| match (h.instructions, h.rows) {
            (Some(ins), Some(r)) if r > 0 => Some(ins as f64 / r as f64),
            _ => None,
        });

        rows.push(QueryComparisonRow {
            query_id: qid,
            cold_ms: Some(cand_q.cold_ms),
            hot_ms: Some(cand_q.latency_ms),
            ref_ms: Some(ref_q.latency_ms),
            delta_ms: Some(delta_ms),
            delta_pct,
            ins_ratio,
            cm_ratio,
            bic,
            ref_c,
            ipc: hw_entry.and_then(|h| h.ipc),
            ins_per_row,
            work_cell,
            alloc_cell,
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
            let _ = writeln!(
                out,
                "| {label} | {}/{} | {} | {} | {} | {} |",
                by_slot.len(),
                expected_slots.len(),
                format_complete_sum_by_slot(&by_slot, &expected_slots, duplicate_slots, |c| {
                    c.segments_scanned
                }),
                format_complete_sum_by_slot(&by_slot, &expected_slots, duplicate_slots, |c| {
                    c.hashes_computed
                }),
                format_complete_sum_by_slot(&by_slot, &expected_slots, duplicate_slots, |c| {
                    c.dict_slices_materialized
                }),
                w.unpaired_count,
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
    if let Some(f3) = fam.map(|m| &m.exact_requested_allocations) {
        let st = f3.status.as_str();
        let _ = writeln!(
            out,
            "| Successful calls (process-wide) | {} | {st} |",
            fmt_opt_u64(f3.successful_calls)
        );
        let _ = writeln!(
            out,
            "| Requested bytes (process-wide) | {} | {st} |",
            fmt_bytes_opt(f3.requested_bytes)
        );
        let _ = writeln!(
            out,
            "| Live balance | {} | {st} |",
            fmt_bytes_opt(f3.live_balance_bytes)
        );
        let _ = writeln!(
            out,
            "| Peak live | {} | {st} |",
            fmt_bytes_opt(f3.peak_live_bytes)
        );
        let _ = writeln!(
            out,
            "| Valid / Overflow | {} / {} | {st} |",
            f3.valid.map_or("-", |v| if v { "true" } else { "false" }),
            f3.overflow
                .map_or("-", |v| if v { "true" } else { "false" }),
        );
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
