//! Exclusive ClickBench measurement mode selection, immutable run artifact
//! pathing, and execution-mode manifest persistence.
//!
//! Enforces structurally that a single ClickBench invocation runs in exactly
//! one measurement mode so official latency runs remain unprofiled and
//! diagnostic runs can never overwrite official results.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use wyrd_capacity::profile::ProfileMode;

/// Filename of the mode/provenance manifest written beside `result.json`
/// without altering the official ClickBench `result.json` schema.
pub const RUN_MANIFEST_FILENAME: &str = "run_manifest.json";

/// Schema version for [`ClickBenchRunManifest`].
pub const RUN_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Mutually-exclusive measurement mode for a single ClickBench invocation.
///
/// Only [`Self::Default`] is eligible for official latency qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClickBenchMode {
    /// Unprofiled measurement (official latency eligible).
    #[default]
    Default,
    /// Physical work diagnostics (`--diagnostics`).
    Diagnostics,
    /// CPU attribution and existing work diagnostics (`--profile cpu`).
    ProfileCpu,
    /// Sampled heap allocation attribution (`--profile heap`).
    ProfileHeap,
    /// Exact requested allocation windows (`--allocations`).
    Allocations,
    /// Server-process hardware counters (`--hardware`).
    Hardware,
}

impl ClickBenchMode {
    /// Canonical path-safe slug for this mode.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Diagnostics => "diagnostics",
            Self::ProfileCpu => "profile-cpu",
            Self::ProfileHeap => "profile-heap",
            Self::Allocations => "allocations",
            Self::Hardware => "hardware",
        }
    }

    /// Parses a mode slug produced by [`Self::slug`].
    #[must_use]
    pub fn parse_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "diagnostics" => Some(Self::Diagnostics),
            "profile-cpu" | "profile:cpu" | "cpu" => Some(Self::ProfileCpu),
            "profile-heap" | "profile:heap" | "heap" => Some(Self::ProfileHeap),
            "allocations" => Some(Self::Allocations),
            "hardware" => Some(Self::Hardware),
            _ => None,
        }
    }

    /// Returns `true` only for unprofiled [`Self::Default`] runs eligible for
    /// official latency qualification.
    #[must_use]
    pub const fn official_latency_eligible(self) -> bool {
        matches!(self, Self::Default)
    }

    /// Returns the profiler mode attached by this ClickBench mode, if any.
    #[must_use]
    pub const fn profile_mode(self) -> Option<ProfileMode> {
        match self {
            Self::ProfileCpu => Some(ProfileMode::Cpu),
            Self::ProfileHeap => Some(ProfileMode::Heap),
            Self::Default | Self::Diagnostics | Self::Allocations | Self::Hardware => None,
        }
    }

    /// Returns `true` when Oracle query work diagnostics are enabled
    /// (`--diagnostics` or `--profile cpu`).
    #[must_use]
    pub const fn work_diagnostics_enabled(self) -> bool {
        matches!(self, Self::Diagnostics | Self::ProfileCpu)
    }

    /// Returns `true` when exact process-wide requested allocation windows are
    /// enabled (`--allocations`).
    #[must_use]
    pub const fn exact_allocations_enabled(self) -> bool {
        matches!(self, Self::Allocations)
    }

    /// Returns `true` when server-process hardware performance counters are
    /// requested (`--hardware`).
    #[must_use]
    pub const fn hardware_perf_enabled(self) -> bool {
        matches!(self, Self::Hardware)
    }

    /// Returns `true` when sampled heap profiling is requested (`--profile heap`).
    #[must_use]
    pub const fn heap_profile_enabled(self) -> bool {
        matches!(self, Self::ProfileHeap)
    }
}

impl fmt::Display for ClickBenchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

/// Validates and records a requested exclusive mode transition.
///
/// # Errors
///
/// Returns an error if a different (or duplicate) measurement mode flag was
/// already selected for the same invocation.
pub fn select_exclusive_mode(
    selected: &mut Option<ClickBenchMode>,
    incoming: ClickBenchMode,
    flag: &str,
) -> Result<(), String> {
    if let Some(existing) = *selected {
        return Err(format!(
            "conflicting ClickBench measurement modes: '{}' cannot be combined with mode '{}'; select exactly one of default, --diagnostics, --profile cpu, --profile heap, --allocations, or --hardware",
            flag,
            existing.slug()
        ));
    }
    *selected = Some(incoming);
    Ok(())
}

/// Parses `--profile <value>` strictly for ClickBench, rejecting `both` and
/// bare `--profile`.
///
/// # Errors
///
/// Returns an error when the value is missing, `both`, or unknown.
pub fn parse_clickbench_profile_mode(value: Option<&str>) -> Result<ClickBenchMode, String> {
    match value {
        Some(raw) if !raw.starts_with("--") => match raw.trim().to_ascii_lowercase().as_str() {
            "cpu" => Ok(ClickBenchMode::ProfileCpu),
            "heap" => Ok(ClickBenchMode::ProfileHeap),
            "both" => Err(
                "--profile both is not permitted for ClickBench; choose either --profile cpu or --profile heap as a separate invocation"
                    .to_owned(),
            ),
            other => Err(format!(
                "unknown --profile mode '{other}' for ClickBench; expected cpu or heap"
            )),
        },
        _ => Err(
            "--profile requires an explicit mode (cpu or heap) for ClickBench; bare --profile (both) is not permitted"
                .to_owned(),
        ),
    }
}

/// Declared cache/reuse regime for a ClickBench execution or reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReuseRegime {
    /// Disabled reuse / cold-cache regime (Stage 1).
    Disabled,
    /// Enabled reuse / warm-cache regime (Stages 2–3).
    Enabled,
}

impl ReuseRegime {
    /// Canonical lowercase label for CLI, JSON, and Markdown rendering.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enabled => "enabled",
        }
    }

    /// Parses a reuse regime label (`disabled`/`no_cache`/`nocache`/`no-cache`
    /// or `enabled`/`full_cache`/`fullcache`/`full-cache`).
    ///
    /// # Errors
    ///
    /// Returns a fail-closed error for unrecognized regime values.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "no_cache" | "nocache" | "no-cache" => Ok(Self::Disabled),
            "enabled" | "full_cache" | "fullcache" | "full-cache" => Ok(Self::Enabled),
            other => Err(format!(
                "unknown reuse regime '{other}'; expected 'disabled' or 'enabled'"
            )),
        }
    }
}

impl fmt::Display for ReuseRegime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validates a caller-supplied `--run-id` so it is safe as a single path
/// component with no traversal characters.
///
/// # Errors
///
/// Returns an error if `raw` is empty, `.` / `..`, or contains characters
/// outside ASCII alphanumeric, `-`, `_`, or `.`.
pub fn validate_run_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(format!(
            "invalid --run-id '{raw}': cannot be empty or '.'/'..'"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(format!(
            "invalid --run-id '{raw}': only ASCII alphanumeric, '-', '_', and '.' are allowed"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Generates a unique UTC-timestamped run identity for one invocation so
/// repeated runs never collide or overwrite immutable artifacts.
#[must_use]
pub fn default_run_id() -> String {
    let stamp = Utc::now().format("%Y%m%dt%H%M%S%6fz");
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    format!("{stamp}-{suffix}")
}

/// Builds a deterministic workload slug from dataset size, repetition count,
/// tuning flag, and optional query subset.
#[must_use]
pub fn workload_slug(files: usize, runs: usize, tuned: bool, queries: Option<&[usize]>) -> String {
    let layout = if tuned { "tuned" } else { "default" };
    let query_part = match queries {
        None => "all".to_owned(),
        Some(ids) => {
            let mut hasher = Sha256::new();
            for id in ids {
                hasher.update(id.to_le_bytes());
            }
            let digest = hex::encode(hasher.finalize());
            format!("subset-{}-{}", ids.len(), &digest[..8])
        }
    };
    format!("hits-f{files}-r{runs}-{layout}-{query_part}")
}

/// Builds the immutable artifact directory keyed by run identity, revision,
/// workload, and measurement mode.
#[must_use]
pub fn immutable_run_dir(
    root: &Path,
    run_id: &str,
    commit: &str,
    dirty: bool,
    workload: &str,
    mode: ClickBenchMode,
) -> PathBuf {
    let revision = if dirty {
        format!("{commit}-dirty")
    } else {
        commit.to_owned()
    };
    root.join("target/benchmarks/clickbench")
        .join(run_id)
        .join(revision)
        .join(workload)
        .join(mode.slug())
}

/// Atomically creates `dir` for an immutable run artifact, refusing to reuse
/// or overwrite an existing run directory.
///
/// # Errors
///
/// Returns an error if parent directories cannot be created or if `dir`
/// already exists.
pub fn create_immutable_run_dir(dir: &Path) -> Result<(), String> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create artifact parent dir {}: {error}", parent.display()))?;
    }
    match fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
            "immutable artifact directory already exists (refusing to overwrite): {}",
            dir.display()
        )),
        Err(error) => Err(format!(
            "create immutable artifact dir {}: {error}",
            dir.display()
        )),
    }
}

/// Computes the lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Computes the lowercase hex SHA-256 digest of the file at `path`.
///
/// # Errors
///
/// Returns an error if `path` cannot be read.
pub fn file_sha256_hex(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("read {} for sha256: {error}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// Verifies `actual` lowercase hex SHA-256 digest against `expected` when supplied.
///
/// # Errors
///
/// Returns an error when `expected` is `Some` and differs from `actual`.
pub fn verify_sha256_hex(label: &str, actual: &str, expected: Option<&str>) -> Result<(), String> {
    let Some(exp) = expected else {
        return Ok(());
    };
    let norm = exp.trim().to_ascii_lowercase();
    (actual == norm)
        .then_some(())
        .ok_or_else(|| format!("{label} SHA-256 mismatch: expected {norm}, got {actual}"))
}

/// Per-repetition execution identity and outcome stored inside
/// [`ClickBenchRunManifest`] for exact `(run_id, query_id, repetition, trace_id)`
/// pairing without changing the official `result.json` schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepetitionManifestEntry {
    /// Zero-based ClickBench query index (`0..=42`).
    pub query_id: usize,
    /// One-based repetition number (`1` = cold, `2` = first warm, `3` = second warm).
    pub repetition: usize,
    /// Optional W3C trace ID attached to this repetition request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Elapsed request latency in seconds captured immediately after the
    /// awaited request returned (`None` on error or cancellation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<f64>,
    /// Whether this repetition was cancelled before completion.
    #[serde(default)]
    pub cancelled: bool,
    /// Optional error message when the repetition did not succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RepetitionManifestEntry {
    /// Validates slot bounds, trace non-emptiness, and outcome consistency.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid bounds, empty `trace_id`, or inconsistent `elapsed_secs`.
    pub fn validate(&self, total_queries: usize, max_runs: usize) -> Result<(), String> {
        let (q, r) = (self.query_id, self.repetition);
        if q >= total_queries || r == 0 || (max_runs > 0 && r > max_runs) {
            return Err(format!("manifest slot Q{q:02} rep {r} out of range"));
        }
        if self
            .trace_id
            .as_deref()
            .is_some_and(|t| t.trim().is_empty())
        {
            return Err(format!("manifest Q{q:02} rep {r} has empty trace_id"));
        }
        let bad = |s: f64| !s.is_finite() || s < 0.0 || self.cancelled || self.error.is_some();
        if self.elapsed_secs.is_some_and(bad) {
            return Err(format!(
                "manifest Q{q:02} rep {r} inconsistent elapsed_secs"
            ));
        }
        Ok(())
    }

    /// Returns finite non-negative elapsed seconds only when the request succeeded.
    #[must_use]
    pub fn qualified_elapsed_secs(&self) -> Option<f64> {
        (!self.cancelled && self.error.is_none())
            .then_some(self.elapsed_secs)
            .flatten()
            .filter(|s| s.is_finite() && *s >= 0.0)
    }

    /// Verifies `observed_secs` matches this entry's qualified elapsed latency.
    ///
    /// # Errors
    ///
    /// Returns an error when the slot is failed/cancelled/untimed or timing disagrees.
    pub fn verify_timing(&self, observed_secs: f64) -> Result<f64, String> {
        let (q, r) = (self.query_id, self.repetition);
        let exp = self.qualified_elapsed_secs().ok_or_else(|| {
            format!("Q{q:02} rep {r} supplies timing for failed/cancelled/untimed manifest slot")
        })?;
        if !observed_secs.is_finite() || observed_secs < 0.0 || (observed_secs - exp).abs() > 1e-6 {
            return Err(format!(
                "timing mismatch Q{q:02} rep {r}: {observed_secs:.6}s != {exp:.6}s"
            ));
        }
        Ok(exp)
    }
}

/// Sidecar manifest recording run identity, exclusive measurement mode, reuse
/// regime, workload scope, result checksum, and per-repetition trace identity.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClickBenchRunManifest {
    /// Schema version ([`RUN_MANIFEST_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Unique run identity.
    pub run_id: String,
    /// Git commit SHA.
    pub commit: String,
    /// Whether the working tree had uncommitted changes.
    pub dirty: bool,
    /// Deterministic workload slug.
    pub workload: String,
    /// Exclusive measurement mode.
    pub mode: ClickBenchMode,
    /// Whether this run is eligible for official latency qualification.
    pub official_latency_eligible: bool,
    /// Optional declared reuse regime (`disabled` or `enabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_regime: Option<ReuseRegime>,
    /// Number of ClickBench partition files (`1..=100`).
    pub files: usize,
    /// Configured repetition count per query.
    pub runs: usize,
    /// Explicit query subset if not all 43 queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<usize>>,
    /// Execution scope (`"full"` for all 43 queries across 100 files, else `"subset"`).
    pub execution_scope: String,
    /// Whether the tuned physical layout was used.
    pub tuned: bool,
    /// Configured server pod vCPU budget.
    pub server_vcpus: usize,
    /// Configured server pod memory budget in GiB.
    pub server_memory_gib: u64,
    /// SHA-256 checksum of the sibling `result.json` file.
    pub result_sha256: String,
    /// Per-repetition execution identity and status records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repetitions: Vec<RepetitionManifestEntry>,
}

impl ClickBenchRunManifest {
    /// Projects shared artifact provenance once from this manifest.
    #[must_use]
    pub fn artifact_provenance(&self) -> ClickBenchArtifactProvenance {
        ClickBenchArtifactProvenance {
            workload: Some("clickbench".to_owned()),
            run_id: Some(self.run_id.clone()),
            mode: Some(self.mode.slug().to_owned()),
            reuse_regime: self.reuse_regime,
            files: Some(self.files),
            runs: Some(self.runs),
            queries: self.queries.clone(),
            execution_scope: Some(self.execution_scope.clone()),
            tuned: Some(self.tuned),
            server_vcpus: Some(self.server_vcpus),
            server_memory_gib: Some(self.server_memory_gib),
            commit: Some(self.commit.clone()),
            dirty: Some(self.dirty),
            sha256: None,
        }
    }

    /// Converts a zero-based `run_idx` into a checked one-based repetition
    /// number within `1..=self.runs`, rejecting overflow without panicking.
    ///
    /// # Errors
    ///
    /// Returns an error if `run_idx` overflows or exceeds `self.runs`.
    pub fn repetition_from_run_idx(&self, q: usize, run_idx: usize) -> Result<usize, String> {
        run_idx
            .checked_add(1)
            .filter(|&r| r <= self.runs)
            .ok_or_else(|| format!("invalid run_idx {run_idx} for Q{q:02} (runs={})", self.runs))
    }

    /// Validates schema version, run identity, workload slug, query subset,
    /// duplicate slots, bounds, and outcome consistency.
    ///
    /// # Errors
    ///
    /// Returns an error if schema version, identity, workload, query subset,
    /// or any repetition entry is invalid or duplicated.
    pub fn validate(&self, total_queries: usize) -> Result<(), String> {
        let id = &self.run_id;
        let (v, wl) = (self.schema_version, &self.workload);
        if v != RUN_MANIFEST_SCHEMA_VERSION {
            return Err(format!("unsupported manifest schema_version {v}"));
        }
        if id.trim().is_empty() || self.runs == 0 {
            return Err("run manifest missing non-empty run_id or runs=0".to_owned());
        }
        let exp_wl = workload_slug(self.files, self.runs, self.tuned, self.queries.as_deref());
        if *wl != exp_wl {
            return Err(format!("manifest '{id}' workload '{wl}' != '{exp_wl}'"));
        }
        let mut allowed_q = None;
        if let Some(qs) = &self.queries {
            let mut qset = std::collections::BTreeSet::new();
            if qs.is_empty() || qs.iter().any(|&q| q >= total_queries || !qset.insert(q)) {
                return Err(format!(
                    "manifest '{id}' has invalid or duplicate query subset"
                ));
            }
            allowed_q = Some(qset);
        }
        let mut seen = std::collections::BTreeSet::new();
        for e in &self.repetitions {
            let (q, r) = (e.query_id, e.repetition);
            e.validate(total_queries, self.runs)?;
            if allowed_q.as_ref().is_some_and(|s| !s.contains(&q)) {
                return Err(format!("manifest '{id}' slot Q{q:02} outside query subset"));
            }
            if !seen.insert((q, r)) {
                return Err(format!(
                    "manifest '{id}' has duplicate slot Q{q:02} rep {r}"
                ));
            }
        }
        Ok(())
    }

    /// Looks up the entry for `(query_id, repetition)` on a validated manifest.
    ///
    /// # Errors
    ///
    /// Returns an error if the slot is absent.
    pub fn find_repetition(
        &self,
        q: usize,
        rep: usize,
    ) -> Result<&RepetitionManifestEntry, String> {
        self.repetitions
            .iter()
            .find(|e| (e.query_id, e.repetition) == (q, rep))
            .ok_or_else(|| format!("manifest '{}' missing slot Q{q:02} rep {rep}", self.run_id))
    }

    /// Resolves `(q, rep, trace_id)` returning `(trace_id, qualified_elapsed_secs)`
    /// after requiring a non-empty matching trace and consistent timing.
    ///
    /// # Errors
    ///
    /// Returns an error on missing slot, missing/mismatched trace, or contradictory timing.
    pub fn resolve_repetition(
        &self,
        q: usize,
        rep: usize,
        trace_id: Option<&str>,
        observed_secs: Option<f64>,
    ) -> Result<(&str, Option<f64>), String> {
        fn clean(s: Option<&str>) -> Option<&str> {
            s.map(str::trim).filter(|t| !t.is_empty())
        }
        let entry = self.find_repetition(q, rep)?;
        let tid = clean(trace_id).ok_or_else(|| format!("Q{q:02} rep {rep} missing trace_id"))?;
        let mtid = clean(entry.trace_id.as_deref()).ok_or_else(|| {
            format!(
                "manifest '{}' Q{q:02} rep {rep} lacks trace_id",
                self.run_id
            )
        })?;
        if tid != mtid {
            return Err(format!(
                "trace_id mismatch Q{q:02} rep {rep}: '{tid}' != '{mtid}'"
            ));
        }
        if let Some(obs) = observed_secs {
            entry.verify_timing(obs)?;
        }
        Ok((mtid, entry.qualified_elapsed_secs()))
    }
}

/// Filename of the standalone exact-allocation artifact written under
/// `profiles/` when running in `--allocations` mode.
pub const ALLOCATIONS_FILENAME: &str = "allocations.json";

/// Schema version for [`ClickBenchAllocationsArtifact`].
pub const ALLOCATIONS_SCHEMA_VERSION: u32 = 1;

/// Shared workload, resource, mode, and reuse-regime provenance embedded into
/// work-diagnostic, exact-allocation, reference, and hardware artifacts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClickBenchArtifactProvenance {
    /// Workload identifier (`"clickbench"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workload: Option<String>,
    /// Unique execution identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Exclusive measurement mode slug (`default`, `diagnostics`, `profile-cpu`,
    /// `profile-heap`, `allocations`, `hardware`, or `reference`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Declared reuse regime (`disabled` or `enabled`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reuse_regime: Option<ReuseRegime>,
    /// Partition count (`1..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
    /// Configured repetition count per query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs: Option<usize>,
    /// Explicit query subset if not all 43 queries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<Vec<usize>>,
    /// Execution scope (`"full"` or `"subset"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_scope: Option<String>,
    /// Whether the tuned physical layout was enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuned: Option<bool>,
    /// Configured server pod vCPU limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_vcpus: Option<usize>,
    /// Configured server pod memory limit in GiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_memory_gib: Option<u64>,
    /// Git commit SHA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Whether the working tree was dirty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<bool>,
    /// Optional SHA-256 digest of the canonical `queries` payload (never
    /// self-referential over the surrounding `provenance` block).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Standalone artifact persisted under `profiles/allocations.json` for
/// `--allocations` runs, reusing the canonical [`FourMemoryFamiliesReport`]
/// and [`wyrd_benchmark::allocation::AllocationWindowSnapshot`] types.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickBenchAllocationsArtifact {
    /// Schema version ([`ALLOCATIONS_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Provenance metadata used by the native comparator for fail-closed validation.
    pub provenance: ClickBenchArtifactProvenance,
    /// Closed process-wide exact allocation window snapshot, if valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation_window: Option<wyrd_benchmark::allocation::AllocationWindowSnapshot>,
    /// Error reason if opening or closing the allocation window failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation_error: Option<String>,
    /// Four independent memory measurement families captured for this run.
    pub memory_families: super::work_reports::FourMemoryFamiliesReport,
    /// Per-repetition timing records from this allocations run.
    pub repetitions: Vec<RepetitionManifestEntry>,
}

use std::time::Instant;

/// Result of timing one awaited request before diagnostic registration or
/// result post-processing runs.
pub enum TimedOutcome<T> {
    /// Request completed (success or error) with elapsed duration captured
    /// immediately upon return from the future.
    Completed {
        /// Seconds elapsed while awaiting the request.
        elapsed_secs: f64,
        /// Raw request result.
        result: T,
    },
    /// Cancellation token fired before the request finished.
    Cancelled,
}

/// Awaits `op`, captures elapsed latency immediately upon return, and only
/// then invokes `after_timing` (used for diagnostic trace registration on
/// successful responses).
pub async fn time_request_before_processing<T, E, Fut, F, R>(
    cancel: &tokio_util::sync::CancellationToken,
    op: F,
    after_timing: R,
) -> TimedOutcome<Result<T, E>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    R: FnOnce(),
{
    let started = Instant::now();
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => return TimedOutcome::Cancelled,
        res = op() => res,
    };
    let elapsed_secs = started.elapsed().as_secs_f64();
    if result.is_ok() {
        after_timing();
    }
    TimedOutcome::Completed {
        elapsed_secs,
        result,
    }
}

/// Executes `queries` sequentially, checking `cancel` before each query so
/// between-query cancellation stops immediately without running subsequent
/// queries and returns an explicit cancellation error.
///
/// # Errors
///
/// Returns an error if `cancel` triggers before or between queries, or if
/// `run_one` returns an error.
pub async fn run_queries_with_cancel<S, F>(
    queries: &[usize],
    cancel: &tokio_util::sync::CancellationToken,
    state: &mut S,
    mut run_one: F,
) -> Result<(), String>
where
    F: for<'a> FnMut(
        &'a mut S,
        usize,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), String>> + 'a>,
    >,
{
    for &query_id in queries {
        if cancel.is_cancelled() {
            return Err(format!(
                "clickbench query loop cancelled before Q{query_id:02}; partial timings are not qualifying"
            ));
        }
        run_one(state, query_id).await?;
    }
    if cancel.is_cancelled() {
        return Err(
            "clickbench query loop cancelled; partial timings are not qualifying".to_owned(),
        );
    }
    Ok(())
}

/// Executes `body` with a [`tokio_util::sync::CancellationToken`] cancelled on
/// Ctrl-C.
pub async fn run_with_ctrl_c_token<F, Fut, T>(body: F) -> T
where
    F: FnOnce(tokio_util::sync::CancellationToken) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let cancel = tokio_util::sync::CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("[clickbench] received Ctrl-C; cancelling in-flight queries");
            signal_cancel.cancel();
        }
    });
    let result = body(cancel).await;
    signal_task.abort();
    result
}

/// Writes `manifest` to `out_dir/run_manifest.json` using fail-closed creation.
///
/// # Errors
///
/// Returns an error if serialization fails or the manifest cannot be written.
pub fn write_run_manifest(
    out_dir: &Path,
    manifest: &ClickBenchRunManifest,
) -> Result<PathBuf, String> {
    let path = out_dir.join(RUN_MANIFEST_FILENAME);
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|error| format!("serialize {RUN_MANIFEST_FILENAME}: {error}"))?;
    fs::write(&path, json).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

/// Writes a standalone [`ClickBenchAllocationsArtifact`] to
/// `profiles_dir/allocations.json`.
///
/// # Errors
///
/// Returns an error if `profiles_dir` cannot be created, serialization fails,
/// or the artifact cannot be written.
pub fn write_allocations_artifact(
    profiles_dir: &Path,
    artifact: &ClickBenchAllocationsArtifact,
) -> Result<PathBuf, String> {
    fs::create_dir_all(profiles_dir)
        .map_err(|error| format!("create profiles dir {}: {error}", profiles_dir.display()))?;
    let path = profiles_dir.join(ALLOCATIONS_FILENAME);
    let json = serde_json::to_string_pretty(artifact)
        .map_err(|error| format!("serialize {ALLOCATIONS_FILENAME}: {error}"))?;
    fs::write(&path, json).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}

/// Loads, validates, and verifies the owning [`ClickBenchRunManifest`] strictly
/// across the two canonical layouts (`<run>/result.json` → `<run>/run_manifest.json`
/// and `<run>/profiles/{work_diagnostics,hardware_counters,allocations}.json` →
/// `<run>/run_manifest.json`) or an explicit manifest override, rejecting
/// shadow `profiles/run_manifest.json` files and verifying the owning
/// `result.json` SHA-256 once.
///
/// # Errors
///
/// Returns an error on shadow manifests, read/parse failure, structural
/// validation failure, or owning `result.json` checksum mismatch.
pub fn load_owning_manifest(
    artifact_path: &Path,
    explicit: Option<&Path>,
    known_sha: Option<&str>,
    label: &str,
) -> Result<Option<ClickBenchRunManifest>, String> {
    let mp = if let Some(p) = explicit {
        p.to_path_buf()
    } else {
        let dir = artifact_path.parent();
        let name = artifact_path.file_name().and_then(std::ffi::OsStr::to_str);
        let (Some(dir), Some(name)) = (dir, name) else {
            return Ok(None);
        };
        let base = match (name, dir.file_name().and_then(std::ffi::OsStr::to_str)) {
            (super::RESULT_FILENAME, _) => dir,
            (
                super::work_diagnostics::WORK_DIAGNOSTICS_FILENAME
                | super::hardware_perf::HARDWARE_COUNTERS_FILENAME
                | ALLOCATIONS_FILENAME,
                Some("profiles"),
            ) => {
                if dir.join(RUN_MANIFEST_FILENAME).exists() {
                    return Err(format!(
                        "{label} {} has disallowed shadow {RUN_MANIFEST_FILENAME}",
                        artifact_path.display()
                    ));
                }
                let Some(up) = dir.parent() else {
                    return Ok(None);
                };
                up
            }
            _ => return Ok(None),
        };
        let cand = base.join(RUN_MANIFEST_FILENAME);
        if !cand.exists() {
            return Ok(None);
        }
        cand
    };
    let raw = fs::read(&mp).map_err(|e| format!("read {label} manifest {}: {e}", mp.display()))?;
    let m: ClickBenchRunManifest =
        serde_json::from_slice(&raw).map_err(|e| format!("parse {label} manifest: {e}"))?;
    m.validate(super::TOTAL_QUERIES)?;
    let res_dir = mp.parent().ok_or("manifest has no parent")?;
    let res = res_dir.join(super::RESULT_FILENAME);
    let sha = known_sha.map_or_else(|| file_sha256_hex(&res), |s| Ok(s.to_owned()))?;
    let msg = format!("{label} manifest result");
    verify_sha256_hex(&msg, &sha, Some(&m.result_sha256))?;
    Ok(Some(m))
}

/// Cross-checks every populated field in `p` (including `commit` and `dirty`)
/// against `m`, optionally requiring a matching `run_id`.
///
/// # Errors
///
/// Returns an error if `require_run_id` is set and `p.run_id` is absent, or if
/// any populated field disagrees with `m`.
pub fn validate_provenance_against_manifest(
    label: &str,
    p: &ClickBenchArtifactProvenance,
    m: &ClickBenchRunManifest,
    require_run_id: bool,
) -> Result<(), String> {
    fn opt_eq<T: PartialEq>(a: Option<&T>, b: Option<&T>) -> bool {
        a.is_none() || a == b
    }
    if require_run_id && p.run_id.as_deref().is_none_or(|r| r.trim().is_empty()) {
        return Err(format!("{label} missing required embedded run_id"));
    }
    let mp = m.artifact_provenance();
    let ok = p
        .mode
        .as_deref()
        .is_none_or(|s| ClickBenchMode::parse_slug(s) == Some(m.mode))
        && p.reuse_regime
            .is_none_or(|r| mp.reuse_regime.is_none_or(|mr| mr == r))
        && opt_eq(p.run_id.as_ref(), mp.run_id.as_ref())
        && opt_eq(p.workload.as_ref(), mp.workload.as_ref())
        && opt_eq(p.files.as_ref(), mp.files.as_ref())
        && opt_eq(p.runs.as_ref(), mp.runs.as_ref())
        && opt_eq(p.queries.as_ref(), mp.queries.as_ref())
        && opt_eq(p.execution_scope.as_ref(), mp.execution_scope.as_ref())
        && opt_eq(p.tuned.as_ref(), mp.tuned.as_ref())
        && opt_eq(p.server_vcpus.as_ref(), mp.server_vcpus.as_ref())
        && opt_eq(p.server_memory_gib.as_ref(), mp.server_memory_gib.as_ref())
        && opt_eq(p.commit.as_ref(), mp.commit.as_ref())
        && opt_eq(p.dirty.as_ref(), mp.dirty.as_ref());
    ok.then_some(())
        .ok_or_else(|| format!("{label} provenance disagrees with manifest '{}'", m.run_id))
}

/// Parses one query token (`"0"`, `"Q00"`, `"q42"`) into a validated index in
/// `0..total_queries`.
///
/// # Errors
///
/// Returns an error if `raw` is not an integer or is outside `0..total_queries`.
pub(crate) fn parse_query_id(raw: &str, total_queries: usize) -> Result<usize, String> {
    let s = raw.trim();
    let digits = s
        .strip_prefix('q')
        .or_else(|| s.strip_prefix('Q'))
        .unwrap_or(s);
    let id: usize = digits
        .parse()
        .map_err(|_| format!("invalid query id '{raw}'"))?;
    (id < total_queries)
        .then_some(id)
        .ok_or_else(|| format!("query id {id} out of range 0..{}", total_queries - 1))
}

/// Parses a comma-separated `--queries` selector into unique validated
/// `0..total_queries` indices.
///
/// # Errors
///
/// Returns an error if any token is not a valid query index in
/// `0..total_queries`, is duplicated, or the list is empty.
pub(crate) fn parse_query_list(value: &str, total_queries: usize) -> Result<Vec<usize>, String> {
    let mut selected = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for part in value.split(',') {
        let id = parse_query_id(part, total_queries)?;
        if !seen.insert(id) {
            return Err(format!("duplicate query id {id} in --queries"));
        }
        selected.push(id);
    }
    if selected.is_empty() {
        return Err("--queries list cannot be empty".to_owned());
    }
    Ok(selected)
}
