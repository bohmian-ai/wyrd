//! `QueryProfile` schema v2 contract, cache-owner telemetry, and the shared
//! process-wide work-diagnostics switch.
//!
//! Defines the deterministic physical work-observation structs, cache-owner
//! snapshot shapes, evidence completeness status, terminal outcome markers,
//! and strict checked folding semantics shared by storage caches, physical
//! execution operators, and the Oracle query profile.
//!
//! Deterministic work totals contain unsigned counts and byte volumes only —
//! never timestamps or wall-clock durations. Missing observations remain
//! `None` rather than being coerced to `0`. Every counter mutation inside
//! [`CacheOwnerCounters`] checks [`work_diagnostics_enabled`] first so
//! disabled execution pays zero allocations, per-unit mutations, clocks,
//! locks, or emissions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Current serialized schema version for [`QueryProfileV2`].
pub const QUERY_PROFILE_SCHEMA_VERSION: u32 = 2;

/// Process-launch environment variable opting into Oracle query work
/// diagnostics capture.
const WORK_DIAGNOSTICS_ENV: &str = "WYRD_ORACLE_WORK_DIAGNOSTICS";

/// Process-launch opt-in cache for `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
static WORK_DIAGNOSTICS_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var_os(WORK_DIAGNOSTICS_ENV).is_some_and(|value| value == "1"));

#[cfg(any(test, feature = "test-support"))]
static TEST_WORK_DIAGNOSTICS_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(test, feature = "test-support"))]
static TEST_WORK_DIAGNOSTICS_LOCK: LazyLock<tokio::sync::RwLock<()>> =
    LazyLock::new(|| tokio::sync::RwLock::new(()));

/// Scoped RAII guard enabling query work diagnostics for async tests while
/// coordinating with default-off tests via a shared reader/writer lock.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct ScopedWorkDiagnosticsGuard {
    _read_lock: tokio::sync::RwLockReadGuard<'static, ()>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for ScopedWorkDiagnosticsGuard {
    fn drop(&mut self) {
        TEST_WORK_DIAGNOSTICS_GUARDS.fetch_sub(1, Ordering::Release);
    }
}

/// Scoped RAII guard ensuring query work diagnostics remain exclusively off
/// for synchronous default-off invariant tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct ScopedWorkDiagnosticsOffGuard {
    _write_lock: tokio::sync::RwLockWriteGuard<'static, ()>,
}

/// Enables query work diagnostics for the lifetime of the returned guard.
#[cfg(any(test, feature = "test-support"))]
pub async fn enable_work_diagnostics_for_test() -> ScopedWorkDiagnosticsGuard {
    let read_lock = TEST_WORK_DIAGNOSTICS_LOCK.read().await;
    TEST_WORK_DIAGNOSTICS_GUARDS.fetch_add(1, Ordering::AcqRel);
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
/// Installing an ordinary `metrics` recorder enables the legacy query profile
/// but never enables work-diagnostic allocation, per-unit mutation, or
/// emission.
#[inline]
#[must_use]
pub fn work_diagnostics_enabled() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        *WORK_DIAGNOSTICS_ENABLED || TEST_WORK_DIAGNOSTICS_GUARDS.load(Ordering::Acquire) > 0
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        *WORK_DIAGNOSTICS_ENABLED
    }
}

/// Pinned `DataFusion` metric names for v2 physical work observations shared
/// between execution operators and `QueryProfile::fold_plan`.
pub mod v2_metrics {
    /// Sources: source acquisitions.
    pub const SOURCE_ACQUISITIONS: &str = "wp_source_acquisitions";
    /// Sources: source rebinds.
    pub const SOURCE_REBINDS: &str = "wp_source_rebinds";
    /// Sources: stream builds.
    pub const SOURCE_STREAM_BUILDS: &str = "wp_source_stream_builds";
    /// Sources: stream reopens.
    pub const SOURCE_STREAM_REOPENS: &str = "wp_source_stream_reopens";
    /// Sources: cursor resets.
    pub const SOURCE_CURSOR_RESETS: &str = "wp_source_cursor_resets";

    /// Decode: restart-block resolutions.
    pub const DECODE_RESTART_RESOLUTIONS: &str = "wp_decode_restart_resolutions";
    /// Decode: restart-block revisits.
    pub const DECODE_RESTART_REVISITS: &str = "wp_decode_restart_revisits";
    /// Decode: decoded values.
    pub const DECODE_VALUES: &str = "wp_decode_values";
    /// Decode: decompressed bytes.
    pub const DECODE_DECOMPRESSED_BYTES: &str = "wp_decode_decompressed_bytes";
    /// Decode: fallback rows.
    pub const DECODE_FALLBACK_ROWS: &str = "wp_decode_fallback_rows";

    /// Dictionary: evaluated entries.
    pub const DICT_EVALUATED_ENTRIES: &str = "wp_dict_evaluated_entries";
    /// Dictionary: dictionary expansions.
    pub const DICT_EXPANSIONS: &str = "wp_dict_expansions";
    /// Dictionary: materialized bytes.
    pub const DICT_MATERIALIZED_BYTES: &str = "wp_dict_materialized_bytes";
    /// Dictionary: code lookups.
    pub const DICT_CODE_LOOKUPS: &str = "wp_dict_code_lookups";
    /// Dictionary: reconstructions.
    pub const DICT_RECONSTRUCTIONS: &str = "wp_dict_reconstructions";

    /// Payload: requested rows.
    pub const PAYLOAD_REQUESTED_ROWS: &str = "wp_payload_requested_rows";
    /// Payload: gathered rows.
    pub const PAYLOAD_GATHERED_ROWS: &str = "wp_payload_gathered_rows";
    /// Payload: materialized bytes.
    pub const PAYLOAD_MATERIALIZED_BYTES: &str = "wp_payload_materialized_bytes";
    /// Payload: winners selected.
    pub const PAYLOAD_WINNERS: &str = "wp_payload_winners";
    /// Payload: gather batches issued.
    pub const PAYLOAD_GATHER_BATCHES: &str = "wp_payload_gather_batches";

    /// Spill: spill events.
    pub const SPILL_EVENTS: &str = "wp_spill_events";
    /// Spill: bytes written.
    pub const SPILL_BYTES_WRITTEN: &str = "wp_spill_bytes_written";
    /// Spill: bytes read.
    pub const SPILL_BYTES_READ: &str = "wp_spill_bytes_read";
    /// Spill: partitions spilled.
    pub const SPILL_PARTITIONS: &str = "wp_spill_partitions";

    /// Recovery: replayed rows.
    pub const RECOVERY_REPLAY_ROWS: &str = "wp_recovery_replay_rows";
    /// Recovery: replayed bytes.
    pub const RECOVERY_REPLAY_BYTES: &str = "wp_recovery_replay_bytes";
    /// Recovery: work subdivisions.
    pub const RECOVERY_SUBDIVISIONS: &str = "wp_recovery_subdivisions";
    /// Recovery: execution retries.
    pub const RECOVERY_EXECUTION_RETRIES: &str = "wp_recovery_execution_retries";
    /// Recovery: admission retries.
    pub const RECOVERY_ADMISSION_RETRIES: &str = "wp_recovery_admission_retries";

    /// Hashing: hash-table lookups.
    pub const HASH_LOOKUPS: &str = "wp_hash_lookups";
    /// Hashing: probe steps traversed.
    pub const HASH_PROBE_STEPS: &str = "wp_hash_probe_steps";
    /// Hashing: maximum probe chain length (folded by maximum).
    pub const HASH_MAX_CHAIN: &str = "wp_hash_max_chain";
    /// Hashing: routing collisions.
    pub const HASH_ROUTING_COLLISIONS: &str = "wp_hash_routing_collisions";
    /// Hashing: key-image comparisons.
    pub const HASH_KEY_IMAGE_COMPARISONS: &str = "wp_hash_key_image_comparisons";
    /// Hashing: rows rehashed.
    pub const HASH_REHASH_ROWS: &str = "wp_hash_rehash_rows";

    /// Arrow: cast batches executed.
    pub const ARROW_CAST_BATCHES: &str = "wp_arrow_cast_batches";
    /// Arrow: rows cast.
    pub const ARROW_CAST_ROWS: &str = "wp_arrow_cast_rows";
    /// Arrow: physical input bytes cast.
    pub const ARROW_PHYSICAL_INPUT_BYTES: &str = "wp_arrow_physical_input_bytes";
    /// Arrow: physical output bytes produced by casts.
    pub const ARROW_PHYSICAL_OUTPUT_BYTES: &str = "wp_arrow_physical_output_bytes";

    /// Metadata: granules answered by metadata alone.
    pub const METADATA_ANSWERED_GRANULES: &str = "wp_metadata_answered_granules";
    /// Metadata: granules declined for metadata answering.
    pub const METADATA_DECLINED_GRANULES: &str = "wp_metadata_declined_granules";
    /// Metadata: rows answered by metadata alone.
    pub const METADATA_ANSWERED_ROWS: &str = "wp_metadata_answered_rows";
    /// Metadata: residual rows scanned.
    pub const METADATA_RESIDUAL_SCANNED_ROWS: &str = "wp_metadata_residual_scanned_rows";

    /// Conditions: known-none granules.
    pub const CONDITION_KNOWN_NONE: &str = "wp_condition_known_none";
    /// Conditions: known-all granules.
    pub const CONDITION_KNOWN_ALL: &str = "wp_condition_known_all";
    /// Conditions: known-mixed granules.
    pub const CONDITION_KNOWN_MIXED: &str = "wp_condition_known_mixed";
    /// Conditions: unknown granules.
    pub const CONDITION_UNKNOWN: &str = "wp_condition_unknown";
    /// Conditions: reused rows across condition evaluations.
    pub const CONDITION_REUSED_ROWS: &str = "wp_condition_reused_rows";

    /// Execution: physical input rows.
    pub const EXEC_PHYSICAL_INPUT_ROWS: &str = "wp_exec_physical_input_rows";
    /// Execution: selected rows surviving filters.
    pub const EXEC_SELECTED_ROWS: &str = "wp_exec_selected_rows";
    /// Execution: emitted output rows.
    pub const EXEC_EMITTED_ROWS: &str = "wp_exec_emitted_rows";
    /// Execution: peak active workers (folded by maximum).
    pub const EXEC_ACTIVE_WORKERS: &str = "wp_exec_active_workers";
    /// Execution: useful overlap count.
    pub const EXEC_USEFUL_OVERLAP: &str = "wp_exec_useful_overlap";
}

/// Evidence completeness status for a profile or individual cache owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCompleteness {
    /// Every expected participating owner/partition reported counters.
    Complete,
    /// At least one owner/partition reported counters while another did not.
    Partial,
    /// No usable evidence was captured.
    #[default]
    Unavailable,
    /// The observation family does not apply to the executed plan.
    Inapplicable,
}

impl EvidenceCompleteness {
    /// Returns the canonical lowercase status string emitted to logs and spans.
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
            Self::Inapplicable => "inapplicable",
        }
    }

    /// Combines two completeness statuses conservatively.
    #[inline]
    #[must_use]
    pub const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Inapplicable, x) | (x, Self::Inapplicable) => x,
            (Self::Complete, Self::Complete) => Self::Complete,
            (Self::Unavailable, Self::Unavailable) => Self::Unavailable,
            _ => Self::Partial,
        }
    }
}

/// Terminal execution outcome preserved distinctly in [`QueryProfileV2`].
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

/// Errors produced when validating or folding [`QueryProfileV2`] records.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProfileFoldError {
    /// A local or remote contribution identifier was already folded.
    #[error("profile contribution '{contribution_id}' was already folded")]
    DoubleFold {
        /// Identifier of the duplicated contribution.
        contribution_id: String,
    },
    /// Summing an additive unsigned counter would overflow `u64`.
    #[error("counter overflow on '{field}': {current} + {delta} exceeds u64::MAX")]
    CounterOverflow {
        /// Name of the overflowing field.
        field: &'static str,
        /// Existing accumulated value.
        current: u64,
        /// Attempted additive delta.
        delta: u64,
    },
    /// Acceptance validation rejected non-complete evidence.
    #[error("profile evidence is incomplete: {status:?}")]
    IncompleteEvidence {
        /// Observed completeness status.
        status: EvidenceCompleteness,
    },
    /// Deserialized profile carried an unexpected schema version.
    #[error("invalid QueryProfile schema version: expected {expected}, found {found}")]
    InvalidSchemaVersion {
        /// Required schema version.
        expected: u32,
        /// Found schema version.
        found: u32,
    },
}

/// Canonical identifier for every cache owner reported in [`QueryProfileV2`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOwner {
    /// Warehouse byte-range / Vortex segment cache (`RangeCache`).
    Range,
    /// Parquet footer metadata cache (`FooterCache`).
    Footer,
    /// Opened `VortexFile` cache (`OpenedVortexFileCache`).
    OpenedFile,
    /// Prepared file and granule stats index (`ImmutableFileCache`).
    PreparedIndex,
    /// Flat string/binary dictionary cache (`ImmutableFileCache`).
    FlatDictionary,
    /// Compressed `OnPair` dictionary cache (`DecodedOnPairCache`).
    DecodedOnPair,
    /// Canonical decoded `VarBinView` dictionary cache (`DecodedOnPairCache`).
    DecodedView,
    /// Front-coded dictionary backing cache (`FrontCodedFingerprintsStore`).
    FrontCoded,
    /// Compact dictionary fingerprint table cache (`FrontCodedFingerprintsStore`).
    Fingerprint,
    /// Dictionary-expression evaluation bitmap/transform cache (`ImmutableFileCache`).
    DictionaryExpression,
    /// Per-file granule condition mask cache (`ImmutableFileCache`).
    Condition,
}

impl CacheOwner {
    /// Every cache owner required by schema v2 in canonical order.
    pub const ALL: [Self; 11] = [
        Self::Range,
        Self::Footer,
        Self::OpenedFile,
        Self::PreparedIndex,
        Self::FlatDictionary,
        Self::DecodedOnPair,
        Self::DecodedView,
        Self::FrontCoded,
        Self::Fingerprint,
        Self::DictionaryExpression,
        Self::Condition,
    ];

    /// Canonical snake_case name of this cache owner.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Range => "range",
            Self::Footer => "footer",
            Self::OpenedFile => "opened_file",
            Self::PreparedIndex => "prepared_index",
            Self::FlatDictionary => "flat_dictionary",
            Self::DecodedOnPair => "decoded_onpair",
            Self::DecodedView => "decoded_view",
            Self::FrontCoded => "front_coded",
            Self::Fingerprint => "fingerprint",
            Self::DictionaryExpression => "dictionary_expression",
            Self::Condition => "condition",
        }
    }
}

/// Checked addition over `Option<u64>` preserving `None` for absent fields.
///
/// # Errors
///
/// Returns [`ProfileFoldError::CounterOverflow`] when `target` and `delta`
/// are both `Some` and their sum overflows `u64`.
fn fold_add_opt(
    target: &mut Option<u64>,
    delta: Option<u64>,
    field: &'static str,
) -> Result<(), ProfileFoldError> {
    let Some(add) = delta else {
        return Ok(());
    };
    let next = match *target {
        None => add,
        Some(current) => current
            .checked_add(add)
            .ok_or(ProfileFoldError::CounterOverflow {
                field,
                current,
                delta: add,
            })?,
    };
    *target = Some(next);
    Ok(())
}

/// Maximum merge over `Option<u64>` preserving `None` when both are absent.
const fn fold_max_opt(target: &mut Option<u64>, candidate: Option<u64>) {
    if let Some(value) = candidate {
        *target = match *target {
            None => Some(value),
            Some(current) if value > current => Some(value),
            Some(current) => Some(current),
        };
    }
}

/// Per-owner cache profile with absent fields represented as `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheOwnerProfile {
    /// Completeness status for this cache owner's observations.
    pub evidence: EvidenceCompleteness,
    /// Total lookups attempted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookups: Option<u64>,
    /// Lookups served from cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hits: Option<u64>,
    /// Lookups that missed the cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub misses: Option<u64>,
    /// Entries admitted into the cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admissions: Option<u64>,
    /// Admissions refused by budget or pool policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusals: Option<u64>,
    /// Entries rebuilt for an identity previously seen or resident.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuilds: Option<u64>,
    /// Entries evicted from the cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evictions: Option<u64>,
    /// Retained bytes observed at the start of the window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_start_bytes: Option<u64>,
    /// Retained bytes observed at the end of the window.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retained_end_bytes: Option<u64>,
    /// Peak retained bytes observed during the window (folded by maximum).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak_retained_bytes: Option<u64>,
}

impl CacheOwnerProfile {
    /// Returns an explicitly unavailable cache owner profile with all counts absent.
    #[must_use]
    pub const fn unavailable() -> Self {
        Self {
            evidence: EvidenceCompleteness::Unavailable,
            lookups: None,
            hits: None,
            misses: None,
            admissions: None,
            refusals: None,
            rebuilds: None,
            evictions: None,
            retained_start_bytes: None,
            retained_end_bytes: None,
            peak_retained_bytes: None,
        }
    }

    /// Folds `other` into `self`, summing additive counters with overflow
    /// checking and taking the maximum of `peak_retained_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] if any additive counter
    /// overflows `u64`.
    pub fn fold_from(&mut self, other: &Self, owner: CacheOwner) -> Result<(), ProfileFoldError> {
        let prefix = owner.as_str();
        self.evidence = self.evidence.merge(other.evidence);
        fold_add_opt(&mut self.lookups, other.lookups, prefix)?;
        fold_add_opt(&mut self.hits, other.hits, prefix)?;
        fold_add_opt(&mut self.misses, other.misses, prefix)?;
        fold_add_opt(&mut self.admissions, other.admissions, prefix)?;
        fold_add_opt(&mut self.refusals, other.refusals, prefix)?;
        fold_add_opt(&mut self.rebuilds, other.rebuilds, prefix)?;
        fold_add_opt(&mut self.evictions, other.evictions, prefix)?;
        if self.retained_start_bytes.is_none() {
            self.retained_start_bytes = other.retained_start_bytes;
        }
        if other.retained_end_bytes.is_some() {
            self.retained_end_bytes = other.retained_end_bytes;
        }
        fold_max_opt(&mut self.peak_retained_bytes, other.peak_retained_bytes);
        Ok(())
    }
}

/// Raw cumulative snapshot captured from a live [`CacheOwnerCounters`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheOwnerCounterSnapshot {
    /// Cumulative lookups.
    pub lookups: u64,
    /// Cumulative hits.
    pub hits: u64,
    /// Cumulative misses.
    pub misses: u64,
    /// Cumulative admissions.
    pub admissions: u64,
    /// Cumulative refusals.
    pub refusals: u64,
    /// Cumulative rebuilds.
    pub rebuilds: u64,
    /// Cumulative evictions.
    pub evictions: u64,
    /// Current retained bytes.
    pub retained_bytes: u64,
    /// Peak retained bytes observed while diagnostics were active.
    pub peak_retained_bytes: u64,
}

/// Lock-free atomic counters owned by each cache instance.
///
/// Every mutation checks [`work_diagnostics_enabled`] first so disabled
/// execution performs zero atomic writes or peak updates.
#[derive(Debug, Default)]
pub struct CacheOwnerCounters {
    lookups: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    admissions: AtomicU64,
    refusals: AtomicU64,
    rebuilds: AtomicU64,
    evictions: AtomicU64,
    peak_retained_bytes: AtomicU64,
}

impl CacheOwnerCounters {
    /// Creates zero-initialized counters.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            lookups: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            admissions: AtomicU64::new(0),
            refusals: AtomicU64::new(0),
            rebuilds: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            peak_retained_bytes: AtomicU64::new(0),
        }
    }

    /// Records one cache hit (and corresponding lookup) when diagnostics are active.
    #[inline]
    pub fn record_hit(&self) {
        if work_diagnostics_enabled() {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one cache miss (and corresponding lookup) when diagnostics are active.
    #[inline]
    pub fn record_miss(&self) {
        if work_diagnostics_enabled() {
            self.lookups.fetch_add(1, Ordering::Relaxed);
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one cache admission when diagnostics are active.
    #[inline]
    pub fn record_admission(&self) {
        if work_diagnostics_enabled() {
            self.admissions.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one cache admission refusal when diagnostics are active.
    #[inline]
    pub fn record_refusal(&self) {
        if work_diagnostics_enabled() {
            self.refusals.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one rebuild for an already-seen identity when diagnostics are active.
    #[inline]
    pub fn record_rebuild(&self) {
        if work_diagnostics_enabled() {
            self.rebuilds.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records `count` evicted entries when diagnostics are active.
    #[inline]
    pub fn record_eviction(&self, count: u64) {
        if work_diagnostics_enabled() && count > 0 {
            self.evictions.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Updates peak retained bytes when diagnostics are active.
    #[inline]
    pub fn observe_retained_bytes(&self, bytes: u64) {
        if work_diagnostics_enabled() {
            self.peak_retained_bytes.fetch_max(bytes, Ordering::Relaxed);
        }
    }

    /// Captures a raw cumulative snapshot paired with current `retained_bytes`.
    #[must_use]
    pub fn snapshot(&self, retained_bytes: u64) -> CacheOwnerCounterSnapshot {
        let peak = self
            .peak_retained_bytes
            .load(Ordering::Relaxed)
            .max(retained_bytes);
        CacheOwnerCounterSnapshot {
            lookups: self.lookups.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            admissions: self.admissions.load(Ordering::Relaxed),
            refusals: self.refusals.load(Ordering::Relaxed),
            rebuilds: self.rebuilds.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            retained_bytes,
            peak_retained_bytes: peak,
        }
    }

    /// Computes a complete [`CacheOwnerProfile`] delta between `start` and
    /// `end` snapshots.
    #[must_use]
    pub fn delta_profile(
        start: CacheOwnerCounterSnapshot,
        end: CacheOwnerCounterSnapshot,
    ) -> CacheOwnerProfile {
        CacheOwnerProfile {
            evidence: EvidenceCompleteness::Complete,
            lookups: Some(end.lookups.saturating_sub(start.lookups)),
            hits: Some(end.hits.saturating_sub(start.hits)),
            misses: Some(end.misses.saturating_sub(start.misses)),
            admissions: Some(end.admissions.saturating_sub(start.admissions)),
            refusals: Some(end.refusals.saturating_sub(start.refusals)),
            rebuilds: Some(end.rebuilds.saturating_sub(start.rebuilds)),
            evictions: Some(end.evictions.saturating_sub(start.evictions)),
            retained_start_bytes: Some(start.retained_bytes),
            retained_end_bytes: Some(end.retained_bytes),
            peak_retained_bytes: Some(end.peak_retained_bytes.max(start.peak_retained_bytes)),
        }
    }

    /// Converts a cumulative snapshot directly into a [`CacheOwnerProfile`].
    #[must_use]
    pub const fn to_profile(snap: CacheOwnerCounterSnapshot) -> CacheOwnerProfile {
        CacheOwnerProfile {
            evidence: EvidenceCompleteness::Complete,
            lookups: Some(snap.lookups),
            hits: Some(snap.hits),
            misses: Some(snap.misses),
            admissions: Some(snap.admissions),
            refusals: Some(snap.refusals),
            rebuilds: Some(snap.rebuilds),
            evictions: Some(snap.evictions),
            retained_start_bytes: None,
            retained_end_bytes: Some(snap.retained_bytes),
            peak_retained_bytes: Some(snap.peak_retained_bytes),
        }
    }
}

/// Source lifecycle physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourcesProfile {
    /// Source acquisitions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acquisitions: Option<u64>,
    /// Source rebinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebinds: Option<u64>,
    /// Stream builds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_builds: Option<u64>,
    /// Stream reopens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_reopens: Option<u64>,
    /// Cursor resets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_resets: Option<u64>,
}

impl SourcesProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.acquisitions,
            other.acquisitions,
            "sources.acquisitions",
        )?;
        fold_add_opt(&mut self.rebinds, other.rebinds, "sources.rebinds")?;
        fold_add_opt(
            &mut self.stream_builds,
            other.stream_builds,
            "sources.stream_builds",
        )?;
        fold_add_opt(
            &mut self.stream_reopens,
            other.stream_reopens,
            "sources.stream_reopens",
        )?;
        fold_add_opt(
            &mut self.cursor_resets,
            other.cursor_resets,
            "sources.cursor_resets",
        )
    }
}

/// Columnar decode physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DecodeProfile {
    /// Restart-block resolutions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_resolutions: Option<u64>,
    /// Restart-block revisits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_revisits: Option<u64>,
    /// Decoded values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decoded_values: Option<u64>,
    /// Decompressed bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decompressed_bytes: Option<u64>,
    /// Fallback rows decoded outside specialized fast paths.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_rows: Option<u64>,
}

impl DecodeProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.restart_resolutions,
            other.restart_resolutions,
            "decode.restart_resolutions",
        )?;
        fold_add_opt(
            &mut self.restart_revisits,
            other.restart_revisits,
            "decode.restart_revisits",
        )?;
        fold_add_opt(
            &mut self.decoded_values,
            other.decoded_values,
            "decode.decoded_values",
        )?;
        fold_add_opt(
            &mut self.decompressed_bytes,
            other.decompressed_bytes,
            "decode.decompressed_bytes",
        )?;
        fold_add_opt(
            &mut self.fallback_rows,
            other.fallback_rows,
            "decode.fallback_rows",
        )
    }
}

/// Dictionary physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DictionaryProfile {
    /// Dictionary entries evaluated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluated_entries: Option<u64>,
    /// Dictionary expansions performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expansions: Option<u64>,
    /// Dictionary bytes materialized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub materialized_bytes: Option<u64>,
    /// Dictionary code lookups performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_lookups: Option<u64>,
    /// Dictionary entry reconstructions performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconstructions: Option<u64>,
}

impl DictionaryProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.evaluated_entries,
            other.evaluated_entries,
            "dictionary.evaluated_entries",
        )?;
        fold_add_opt(
            &mut self.expansions,
            other.expansions,
            "dictionary.expansions",
        )?;
        fold_add_opt(
            &mut self.materialized_bytes,
            other.materialized_bytes,
            "dictionary.materialized_bytes",
        )?;
        fold_add_opt(
            &mut self.code_lookups,
            other.code_lookups,
            "dictionary.code_lookups",
        )?;
        fold_add_opt(
            &mut self.reconstructions,
            other.reconstructions,
            "dictionary.reconstructions",
        )
    }
}

/// Payload gather physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PayloadProfile {
    /// Payload rows requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_rows: Option<u64>,
    /// Payload rows gathered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gathered_rows: Option<u64>,
    /// Payload bytes materialized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub materialized_bytes: Option<u64>,
    /// Surviving winner rows selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winners: Option<u64>,
    /// Gather batches executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gather_batches: Option<u64>,
}

impl PayloadProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.requested_rows,
            other.requested_rows,
            "payload.requested_rows",
        )?;
        fold_add_opt(
            &mut self.gathered_rows,
            other.gathered_rows,
            "payload.gathered_rows",
        )?;
        fold_add_opt(
            &mut self.materialized_bytes,
            other.materialized_bytes,
            "payload.materialized_bytes",
        )?;
        fold_add_opt(&mut self.winners, other.winners, "payload.winners")?;
        fold_add_opt(
            &mut self.gather_batches,
            other.gather_batches,
            "payload.gather_batches",
        )
    }
}

/// Spill physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpillProfile {
    /// Spill events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<u64>,
    /// Bytes written to spill storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    /// Bytes read back from spill storage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    /// Partitions spilled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partitions: Option<u64>,
}

impl SpillProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(&mut self.events, other.events, "spill.events")?;
        fold_add_opt(
            &mut self.bytes_written,
            other.bytes_written,
            "spill.bytes_written",
        )?;
        fold_add_opt(&mut self.bytes_read, other.bytes_read, "spill.bytes_read")?;
        fold_add_opt(&mut self.partitions, other.partitions, "spill.partitions")
    }
}

/// Recovery and retry physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RecoveryProfile {
    /// Rows replayed during recovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_rows: Option<u64>,
    /// Bytes replayed during recovery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_bytes: Option<u64>,
    /// Work subdivisions performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subdivisions: Option<u64>,
    /// Execution retries performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_retries: Option<u64>,
    /// Admission retries performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_retries: Option<u64>,
}

impl RecoveryProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.replay_rows,
            other.replay_rows,
            "recovery.replay_rows",
        )?;
        fold_add_opt(
            &mut self.replay_bytes,
            other.replay_bytes,
            "recovery.replay_bytes",
        )?;
        fold_add_opt(
            &mut self.subdivisions,
            other.subdivisions,
            "recovery.subdivisions",
        )?;
        fold_add_opt(
            &mut self.execution_retries,
            other.execution_retries,
            "recovery.execution_retries",
        )?;
        fold_add_opt(
            &mut self.admission_retries,
            other.admission_retries,
            "recovery.admission_retries",
        )
    }
}

/// Hash-table physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HashingProfile {
    /// Hash-table lookups.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookups: Option<u64>,
    /// Probe steps traversed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe_steps: Option<u64>,
    /// Maximum probe chain length (folded by maximum).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chain: Option<u64>,
    /// Routing collisions encountered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routing_collisions: Option<u64>,
    /// Key-image comparisons performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_image_comparisons: Option<u64>,
    /// Rows rehashed across table growth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rehash_rows: Option<u64>,
}

impl HashingProfile {
    /// Folds `other` into `self`, summing additive counters and taking the
    /// maximum of `max_chain`.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(&mut self.lookups, other.lookups, "hashing.lookups")?;
        fold_add_opt(
            &mut self.probe_steps,
            other.probe_steps,
            "hashing.probe_steps",
        )?;
        fold_max_opt(&mut self.max_chain, other.max_chain);
        fold_add_opt(
            &mut self.routing_collisions,
            other.routing_collisions,
            "hashing.routing_collisions",
        )?;
        fold_add_opt(
            &mut self.key_image_comparisons,
            other.key_image_comparisons,
            "hashing.key_image_comparisons",
        )?;
        fold_add_opt(
            &mut self.rehash_rows,
            other.rehash_rows,
            "hashing.rehash_rows",
        )
    }
}

/// Arrow cast/conversion physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ArrowProfile {
    /// Cast batches executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cast_batches: Option<u64>,
    /// Rows cast.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<u64>,
    /// Physical input bytes fed to casts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physical_input_bytes: Option<u64>,
    /// Physical output bytes emitted by casts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physical_output_bytes: Option<u64>,
}

impl ArrowProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.cast_batches,
            other.cast_batches,
            "arrow.cast_batches",
        )?;
        fold_add_opt(&mut self.rows, other.rows, "arrow.rows")?;
        fold_add_opt(
            &mut self.physical_input_bytes,
            other.physical_input_bytes,
            "arrow.physical_input_bytes",
        )?;
        fold_add_opt(
            &mut self.physical_output_bytes,
            other.physical_output_bytes,
            "arrow.physical_output_bytes",
        )
    }
}

/// Metadata pruning/answering physical work observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MetadataProfile {
    /// Granules answered directly from metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_granules: Option<u64>,
    /// Granules declined for metadata answering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declined_granules: Option<u64>,
    /// Rows answered directly from metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_rows: Option<u64>,
    /// Residual rows scanned after metadata pruning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub residual_scanned_rows: Option<u64>,
}

impl MetadataProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.answered_granules,
            other.answered_granules,
            "metadata.answered_granules",
        )?;
        fold_add_opt(
            &mut self.declined_granules,
            other.declined_granules,
            "metadata.declined_granules",
        )?;
        fold_add_opt(
            &mut self.answered_rows,
            other.answered_rows,
            "metadata.answered_rows",
        )?;
        fold_add_opt(
            &mut self.residual_scanned_rows,
            other.residual_scanned_rows,
            "metadata.residual_scanned_rows",
        )
    }
}

/// Granule condition classification observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConditionsProfile {
    /// Granules classified as known-none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_none: Option<u64>,
    /// Granules classified as known-all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_all: Option<u64>,
    /// Granules classified as known-mixed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_mixed: Option<u64>,
    /// Granules with unknown classification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown: Option<u64>,
    /// Rows reused from cached condition evaluations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reused_rows: Option<u64>,
}

impl ConditionsProfile {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.known_none,
            other.known_none,
            "conditions.known_none",
        )?;
        fold_add_opt(&mut self.known_all, other.known_all, "conditions.known_all")?;
        fold_add_opt(
            &mut self.known_mixed,
            other.known_mixed,
            "conditions.known_mixed",
        )?;
        fold_add_opt(&mut self.unknown, other.unknown, "conditions.unknown")?;
        fold_add_opt(
            &mut self.reused_rows,
            other.reused_rows,
            "conditions.reused_rows",
        )
    }
}

/// Operator execution throughput and parallelism observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExecutionProfile {
    /// Physical input rows consumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub physical_input_rows: Option<u64>,
    /// Selected rows surviving filters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_rows: Option<u64>,
    /// Output rows emitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emitted_rows: Option<u64>,
    /// Peak active workers observed (folded by maximum).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_workers: Option<u64>,
    /// Useful concurrent overlap count.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub useful_overlap: Option<u64>,
}

impl ExecutionProfile {
    /// Folds `other` into `self`, summing additive counters and taking the
    /// maximum of `active_workers`.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.physical_input_rows,
            other.physical_input_rows,
            "execution.physical_input_rows",
        )?;
        fold_add_opt(
            &mut self.selected_rows,
            other.selected_rows,
            "execution.selected_rows",
        )?;
        fold_add_opt(
            &mut self.emitted_rows,
            other.emitted_rows,
            "execution.emitted_rows",
        )?;
        fold_max_opt(&mut self.active_workers, other.active_workers);
        fold_add_opt(
            &mut self.useful_overlap,
            other.useful_overlap,
            "execution.useful_overlap",
        )
    }
}

/// Existing v1 work-diagnostic counters preserved verbatim in v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LegacyWorkCounters {
    /// Prepared `<=1,024`-value tiles consumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prepared_tiles_consumed: Option<u64>,
    /// Fallback/generic decoded spans.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generic_decode_spans: Option<u64>,
    /// Selected rows processed in the dictionary code domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_domain_rows: Option<u64>,
    /// Deferred dictionary-entry materializations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_materializations: Option<u64>,
    /// Selected rows falling back to full-string processing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_string_fallback_rows: Option<u64>,
    /// Rows processed by fused `COUNT(DISTINCT)` riders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fused_distinct_rider_rows: Option<u64>,
    /// Group keys admitted by pass 1 of two-pass Top-K execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub two_pass_admitted_keys: Option<u64>,
    /// Rows eliminated by pass 2 of two-pass Top-K execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub two_pass_eliminated_rows: Option<u64>,
    /// Two-pass Top-K attempts declined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub two_pass_declined: Option<u64>,
    /// Payload rows gathered after Top-K selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topk_payload_rows_gathered: Option<u64>,
    /// Groups locked early under unordered grouped `LIMIT`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unordered_limit_locked_groups: Option<u64>,
}

impl LegacyWorkCounters {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.prepared_tiles_consumed,
            other.prepared_tiles_consumed,
            "legacy_work.prepared_tiles_consumed",
        )?;
        fold_add_opt(
            &mut self.generic_decode_spans,
            other.generic_decode_spans,
            "legacy_work.generic_decode_spans",
        )?;
        fold_add_opt(
            &mut self.code_domain_rows,
            other.code_domain_rows,
            "legacy_work.code_domain_rows",
        )?;
        fold_add_opt(
            &mut self.deferred_materializations,
            other.deferred_materializations,
            "legacy_work.deferred_materializations",
        )?;
        fold_add_opt(
            &mut self.full_string_fallback_rows,
            other.full_string_fallback_rows,
            "legacy_work.full_string_fallback_rows",
        )?;
        fold_add_opt(
            &mut self.fused_distinct_rider_rows,
            other.fused_distinct_rider_rows,
            "legacy_work.fused_distinct_rider_rows",
        )?;
        fold_add_opt(
            &mut self.two_pass_admitted_keys,
            other.two_pass_admitted_keys,
            "legacy_work.two_pass_admitted_keys",
        )?;
        fold_add_opt(
            &mut self.two_pass_eliminated_rows,
            other.two_pass_eliminated_rows,
            "legacy_work.two_pass_eliminated_rows",
        )?;
        fold_add_opt(
            &mut self.two_pass_declined,
            other.two_pass_declined,
            "legacy_work.two_pass_declined",
        )?;
        fold_add_opt(
            &mut self.topk_payload_rows_gathered,
            other.topk_payload_rows_gathered,
            "legacy_work.topk_payload_rows_gathered",
        )?;
        fold_add_opt(
            &mut self.unordered_limit_locked_groups,
            other.unordered_limit_locked_groups,
            "legacy_work.unordered_limit_locked_groups",
        )
    }
}

/// Deterministic additive substrate counters (excluding wall-clock timings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SubstrateCounters {
    /// Physical scans built.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scans_built: Option<u64>,
    /// Storage files opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_opened: Option<u64>,
    /// Column segments scanned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segments_scanned: Option<u64>,
    /// Encoded bytes read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    /// Group/distinct hashes computed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hashes_computed: Option<u64>,
    /// Dictionary slices materialized.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dict_slices_materialized: Option<u64>,
}

impl SubstrateCounters {
    /// Sums `other` into `self` with overflow checking.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] on `u64` overflow.
    pub fn fold_from(&mut self, other: &Self) -> Result<(), ProfileFoldError> {
        fold_add_opt(
            &mut self.scans_built,
            other.scans_built,
            "substrate.scans_built",
        )?;
        fold_add_opt(
            &mut self.files_opened,
            other.files_opened,
            "substrate.files_opened",
        )?;
        fold_add_opt(
            &mut self.segments_scanned,
            other.segments_scanned,
            "substrate.segments_scanned",
        )?;
        fold_add_opt(
            &mut self.bytes_read,
            other.bytes_read,
            "substrate.bytes_read",
        )?;
        fold_add_opt(
            &mut self.hashes_computed,
            other.hashes_computed,
            "substrate.hashes_computed",
        )?;
        fold_add_opt(
            &mut self.dict_slices_materialized,
            other.dict_slices_materialized,
            "substrate.dict_slices_materialized",
        )
    }
}

/// One settled local or remote partition contribution folded into
/// [`QueryProfileV2`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkContribution {
    /// Completeness status of this contribution.
    pub evidence_status: EvidenceCompleteness,
    /// Terminal outcome of the contributing execution.
    pub terminal_outcome: TerminalOutcome,
    /// Preserved v1 work-diagnostic counters.
    pub legacy_work: LegacyWorkCounters,
    /// Additive substrate counters.
    pub substrate: SubstrateCounters,
    /// Source lifecycle counters.
    pub sources: SourcesProfile,
    /// Decode counters.
    pub decode: DecodeProfile,
    /// Dictionary counters.
    pub dictionary: DictionaryProfile,
    /// Payload gather counters.
    pub payload: PayloadProfile,
    /// Spill counters.
    pub spill: SpillProfile,
    /// Recovery and retry counters.
    pub recovery: RecoveryProfile,
    /// Hash-table counters.
    pub hashing: HashingProfile,
    /// Arrow cast counters.
    pub arrow: ArrowProfile,
    /// Metadata answering/pruning counters.
    pub metadata: MetadataProfile,
    /// Condition classification counters.
    pub conditions: ConditionsProfile,
    /// Execution throughput/parallelism counters.
    pub execution: ExecutionProfile,
    /// Per-owner cache observations.
    #[serde(default)]
    pub caches: BTreeMap<CacheOwner, CacheOwnerProfile>,
}

/// Complete schema v2 query work profile containing deterministic physical
/// work totals and cache-owner observations with no timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryProfileV2 {
    /// Pinned schema version (always [`QUERY_PROFILE_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Optional request trace identifier for leader/remote correlation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Overall evidence completeness status.
    pub evidence_status: EvidenceCompleteness,
    /// Terminal execution outcome preserved distinctly from success.
    pub terminal_outcome: TerminalOutcome,
    /// Preserved v1 work-diagnostic counters.
    pub legacy_work: LegacyWorkCounters,
    /// Additive substrate counters.
    pub substrate: SubstrateCounters,
    /// Source lifecycle counters.
    pub sources: SourcesProfile,
    /// Decode counters.
    pub decode: DecodeProfile,
    /// Dictionary counters.
    pub dictionary: DictionaryProfile,
    /// Payload gather counters.
    pub payload: PayloadProfile,
    /// Spill counters.
    pub spill: SpillProfile,
    /// Recovery and retry counters.
    pub recovery: RecoveryProfile,
    /// Hash-table counters.
    pub hashing: HashingProfile,
    /// Arrow cast counters.
    pub arrow: ArrowProfile,
    /// Metadata answering/pruning counters.
    pub metadata: MetadataProfile,
    /// Condition classification counters.
    pub conditions: ConditionsProfile,
    /// Execution throughput/parallelism counters.
    pub execution: ExecutionProfile,
    /// Per-owner cache observations keyed by [`CacheOwner`].
    #[serde(default)]
    pub caches: BTreeMap<CacheOwner, CacheOwnerProfile>,
    /// Settled contribution identifiers already folded (rejects double folding).
    #[serde(skip)]
    folded_contributions: BTreeSet<String>,
}

impl Default for QueryProfileV2 {
    fn default() -> Self {
        Self::new(None)
    }
}

impl QueryProfileV2 {
    /// Creates an empty v2 profile marked [`EvidenceCompleteness::Unavailable`]
    /// until real contributions are folded.
    #[must_use]
    pub fn new(trace_id: Option<String>) -> Self {
        Self {
            schema_version: QUERY_PROFILE_SCHEMA_VERSION,
            trace_id,
            evidence_status: EvidenceCompleteness::Unavailable,
            terminal_outcome: TerminalOutcome::Unavailable,
            legacy_work: LegacyWorkCounters::default(),
            substrate: SubstrateCounters::default(),
            sources: SourcesProfile::default(),
            decode: DecodeProfile::default(),
            dictionary: DictionaryProfile::default(),
            payload: PayloadProfile::default(),
            spill: SpillProfile::default(),
            recovery: RecoveryProfile::default(),
            hashing: HashingProfile::default(),
            arrow: ArrowProfile::default(),
            metadata: MetadataProfile::default(),
            conditions: ConditionsProfile::default(),
            execution: ExecutionProfile::default(),
            caches: BTreeMap::new(),
            folded_contributions: BTreeSet::new(),
        }
    }

    /// Folds one named local or remote contribution exactly once, atomically
    /// leaving `self` unchanged if double folding or overflow occurs.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::DoubleFold`] if `contribution_id` was
    /// already folded, or [`ProfileFoldError::CounterOverflow`] if any additive
    /// counter would overflow `u64`.
    pub fn fold_contribution(
        &mut self,
        contribution_id: &str,
        contribution: &WorkContribution,
    ) -> Result<(), ProfileFoldError> {
        if self.folded_contributions.contains(contribution_id) {
            return Err(ProfileFoldError::DoubleFold {
                contribution_id: contribution_id.to_owned(),
            });
        }
        let mut next = self.clone();
        next.evidence_status = if next.folded_contributions.is_empty() {
            contribution.evidence_status
        } else {
            next.evidence_status.merge(contribution.evidence_status)
        };
        if next.terminal_outcome == TerminalOutcome::Unavailable
            || contribution.terminal_outcome != TerminalOutcome::Succeeded
        {
            next.terminal_outcome = contribution.terminal_outcome;
        }
        next.legacy_work.fold_from(&contribution.legacy_work)?;
        next.substrate.fold_from(&contribution.substrate)?;
        next.sources.fold_from(&contribution.sources)?;
        next.decode.fold_from(&contribution.decode)?;
        next.dictionary.fold_from(&contribution.dictionary)?;
        next.payload.fold_from(&contribution.payload)?;
        next.spill.fold_from(&contribution.spill)?;
        next.recovery.fold_from(&contribution.recovery)?;
        next.hashing.fold_from(&contribution.hashing)?;
        next.arrow.fold_from(&contribution.arrow)?;
        next.metadata.fold_from(&contribution.metadata)?;
        next.conditions.fold_from(&contribution.conditions)?;
        next.execution.fold_from(&contribution.execution)?;
        for (&owner, cache) in &contribution.caches {
            next.caches
                .entry(owner)
                .or_insert_with(CacheOwnerProfile::unavailable)
                .fold_from(cache, owner)?;
        }
        next.folded_contributions.insert(contribution_id.to_owned());
        *self = next;
        Ok(())
    }

    /// Ensures the profile carries schema version 2 and complete evidence.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::InvalidSchemaVersion`] when
    /// `schema_version != 2` or [`ProfileFoldError::IncompleteEvidence`] when
    /// `evidence_status` is neither `Complete` nor `Inapplicable`.
    pub const fn validate_for_acceptance(&self) -> Result<(), ProfileFoldError> {
        if self.schema_version != QUERY_PROFILE_SCHEMA_VERSION {
            return Err(ProfileFoldError::InvalidSchemaVersion {
                expected: QUERY_PROFILE_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        match self.evidence_status {
            EvidenceCompleteness::Complete | EvidenceCompleteness::Inapplicable => Ok(()),
            status => Err(ProfileFoldError::IncompleteEvidence { status }),
        }
    }

    /// Validates deserialized schema version on an owned profile.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::InvalidSchemaVersion`] when
    /// `schema_version != 2`.
    pub const fn validate_schema_version(&self) -> Result<(), ProfileFoldError> {
        if self.schema_version != QUERY_PROFILE_SCHEMA_VERSION {
            return Err(ProfileFoldError::InvalidSchemaVersion {
                expected: QUERY_PROFILE_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        Ok(())
    }

    /// Dispatches one named v2 physical observation metric into `self`.
    ///
    /// Returns `Ok(true)` if `name` matched a known v2 metric, `Ok(false)` if
    /// unrecognized, or `Err(ProfileFoldError::CounterOverflow)` on overflow.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileFoldError::CounterOverflow`] if summing an additive
    /// metric would overflow `u64`.
    pub fn record_metric(&mut self, name: &str, amount: u64) -> Result<bool, ProfileFoldError> {
        if self.record_front_metric(name, amount)? {
            return Ok(true);
        }
        self.record_back_metric(name, amount)
    }

    /// Records sources, decode, dictionary, payload, spill, and recovery metrics.
    fn record_front_metric(&mut self, name: &str, amount: u64) -> Result<bool, ProfileFoldError> {
        let Some(target) = self.front_metric_slot(name) else {
            return Ok(false);
        };
        fold_add_opt(target, Some(amount), "v2_metric")?;
        Ok(true)
    }

    /// Resolves a mutable additive slot for the first six observation families.
    fn front_metric_slot(&mut self, name: &str) -> Option<&mut Option<u64>> {
        use v2_metrics as m;
        match name {
            m::SOURCE_ACQUISITIONS => Some(&mut self.sources.acquisitions),
            m::SOURCE_REBINDS => Some(&mut self.sources.rebinds),
            m::SOURCE_STREAM_BUILDS => Some(&mut self.sources.stream_builds),
            m::SOURCE_STREAM_REOPENS => Some(&mut self.sources.stream_reopens),
            m::SOURCE_CURSOR_RESETS => Some(&mut self.sources.cursor_resets),
            m::DECODE_RESTART_RESOLUTIONS => Some(&mut self.decode.restart_resolutions),
            m::DECODE_RESTART_REVISITS => Some(&mut self.decode.restart_revisits),
            m::DECODE_VALUES => Some(&mut self.decode.decoded_values),
            m::DECODE_DECOMPRESSED_BYTES => Some(&mut self.decode.decompressed_bytes),
            m::DECODE_FALLBACK_ROWS => Some(&mut self.decode.fallback_rows),
            m::DICT_EVALUATED_ENTRIES => Some(&mut self.dictionary.evaluated_entries),
            m::DICT_EXPANSIONS => Some(&mut self.dictionary.expansions),
            m::DICT_MATERIALIZED_BYTES => Some(&mut self.dictionary.materialized_bytes),
            m::DICT_CODE_LOOKUPS => Some(&mut self.dictionary.code_lookups),
            m::DICT_RECONSTRUCTIONS => Some(&mut self.dictionary.reconstructions),
            m::PAYLOAD_REQUESTED_ROWS => Some(&mut self.payload.requested_rows),
            m::PAYLOAD_GATHERED_ROWS => Some(&mut self.payload.gathered_rows),
            m::PAYLOAD_MATERIALIZED_BYTES => Some(&mut self.payload.materialized_bytes),
            m::PAYLOAD_WINNERS => Some(&mut self.payload.winners),
            m::PAYLOAD_GATHER_BATCHES => Some(&mut self.payload.gather_batches),
            m::SPILL_EVENTS => Some(&mut self.spill.events),
            m::SPILL_BYTES_WRITTEN => Some(&mut self.spill.bytes_written),
            m::SPILL_BYTES_READ => Some(&mut self.spill.bytes_read),
            m::SPILL_PARTITIONS => Some(&mut self.spill.partitions),
            m::RECOVERY_REPLAY_ROWS => Some(&mut self.recovery.replay_rows),
            m::RECOVERY_REPLAY_BYTES => Some(&mut self.recovery.replay_bytes),
            m::RECOVERY_SUBDIVISIONS => Some(&mut self.recovery.subdivisions),
            m::RECOVERY_EXECUTION_RETRIES => Some(&mut self.recovery.execution_retries),
            m::RECOVERY_ADMISSION_RETRIES => Some(&mut self.recovery.admission_retries),
            _ => None,
        }
    }

    /// Records hashing, Arrow, metadata, conditions, and execution metrics.
    fn record_back_metric(&mut self, name: &str, amount: u64) -> Result<bool, ProfileFoldError> {
        use v2_metrics as m;
        match name {
            m::HASH_MAX_CHAIN => {
                fold_max_opt(&mut self.hashing.max_chain, Some(amount));
                return Ok(true);
            }
            m::EXEC_ACTIVE_WORKERS => {
                fold_max_opt(&mut self.execution.active_workers, Some(amount));
                return Ok(true);
            }
            _ => {}
        }
        let Some(target) = self.back_metric_slot(name) else {
            return Ok(false);
        };
        fold_add_opt(target, Some(amount), "v2_metric")?;
        Ok(true)
    }

    /// Resolves a mutable additive slot for the last five observation families.
    fn back_metric_slot(&mut self, name: &str) -> Option<&mut Option<u64>> {
        use v2_metrics as m;
        match name {
            m::HASH_LOOKUPS => Some(&mut self.hashing.lookups),
            m::HASH_PROBE_STEPS => Some(&mut self.hashing.probe_steps),
            m::HASH_ROUTING_COLLISIONS => Some(&mut self.hashing.routing_collisions),
            m::HASH_KEY_IMAGE_COMPARISONS => Some(&mut self.hashing.key_image_comparisons),
            m::HASH_REHASH_ROWS => Some(&mut self.hashing.rehash_rows),
            m::ARROW_CAST_BATCHES => Some(&mut self.arrow.cast_batches),
            m::ARROW_CAST_ROWS => Some(&mut self.arrow.rows),
            m::ARROW_PHYSICAL_INPUT_BYTES => Some(&mut self.arrow.physical_input_bytes),
            m::ARROW_PHYSICAL_OUTPUT_BYTES => Some(&mut self.arrow.physical_output_bytes),
            m::METADATA_ANSWERED_GRANULES => Some(&mut self.metadata.answered_granules),
            m::METADATA_DECLINED_GRANULES => Some(&mut self.metadata.declined_granules),
            m::METADATA_ANSWERED_ROWS => Some(&mut self.metadata.answered_rows),
            m::METADATA_RESIDUAL_SCANNED_ROWS => Some(&mut self.metadata.residual_scanned_rows),
            m::CONDITION_KNOWN_NONE => Some(&mut self.conditions.known_none),
            m::CONDITION_KNOWN_ALL => Some(&mut self.conditions.known_all),
            m::CONDITION_KNOWN_MIXED => Some(&mut self.conditions.known_mixed),
            m::CONDITION_UNKNOWN => Some(&mut self.conditions.unknown),
            m::CONDITION_REUSED_ROWS => Some(&mut self.conditions.reused_rows),
            m::EXEC_PHYSICAL_INPUT_ROWS => Some(&mut self.execution.physical_input_rows),
            m::EXEC_SELECTED_ROWS => Some(&mut self.execution.selected_rows),
            m::EXEC_EMITTED_ROWS => Some(&mut self.execution.emitted_rows),
            m::EXEC_USEFUL_OVERLAP => Some(&mut self.execution.useful_overlap),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies double folding is rejected without mutating existing totals.
    #[test]
    fn fold_rejects_double_fold_and_preserves_state() {
        let mut profile = QueryProfileV2::new(Some("trace-1".to_owned()));
        let mut contrib = WorkContribution {
            evidence_status: EvidenceCompleteness::Complete,
            terminal_outcome: TerminalOutcome::Succeeded,
            ..Default::default()
        };
        contrib.decode.decoded_values = Some(100);
        contrib.hashing.max_chain = Some(3);

        profile
            .fold_contribution("part-0", &contrib)
            .expect("first fold succeeds");
        let err = profile
            .fold_contribution("part-0", &contrib)
            .expect_err("duplicate fold must fail");
        assert_eq!(
            err,
            ProfileFoldError::DoubleFold {
                contribution_id: "part-0".to_owned()
            }
        );
        assert_eq!(profile.decode.decoded_values, Some(100));
        assert_eq!(profile.hashing.max_chain, Some(3));
    }

    /// Verifies additive overflow is rejected atomically and maxima take max.
    #[test]
    fn fold_rejects_overflow_and_takes_maxima() {
        let mut profile = QueryProfileV2::new(None);
        let mut first = WorkContribution {
            evidence_status: EvidenceCompleteness::Complete,
            terminal_outcome: TerminalOutcome::Succeeded,
            ..Default::default()
        };
        first.decode.decompressed_bytes = Some(u64::MAX - 4);
        first.hashing.max_chain = Some(7);
        first.execution.active_workers = Some(4);
        profile
            .fold_contribution("local", &first)
            .expect("initial fold succeeds");

        let mut overflow = WorkContribution {
            evidence_status: EvidenceCompleteness::Complete,
            terminal_outcome: TerminalOutcome::Failed,
            ..Default::default()
        };
        overflow.decode.decompressed_bytes = Some(10);
        overflow.hashing.max_chain = Some(12);
        let err = profile
            .fold_contribution("remote-0", &overflow)
            .expect_err("overflow must fail");
        assert!(matches!(err, ProfileFoldError::CounterOverflow { .. }));
        assert_eq!(profile.decode.decompressed_bytes, Some(u64::MAX - 4));
        assert_eq!(profile.hashing.max_chain, Some(7));
        assert_eq!(profile.terminal_outcome, TerminalOutcome::Succeeded);

        overflow.decode.decompressed_bytes = Some(4);
        profile
            .fold_contribution("remote-0", &overflow)
            .expect("exact u64::MAX succeeds");
        assert_eq!(profile.decode.decompressed_bytes, Some(u64::MAX));
        assert_eq!(profile.hashing.max_chain, Some(12));
        assert_eq!(profile.execution.active_workers, Some(4));
        assert_eq!(profile.terminal_outcome, TerminalOutcome::Failed);
    }

    /// Verifies complete, partial, unavailable, and inapplicable serialization
    /// leaves missing fields absent (never coerced to 0).
    #[test]
    fn serialization_preserves_absent_fields_and_statuses() {
        let unavailable = QueryProfileV2::new(None);
        let json = serde_json::to_value(&unavailable).expect("serialize unavailable");
        assert_eq!(json["schema_version"], 2);
        assert_eq!(json["evidence_status"], "unavailable");
        assert_eq!(json["terminal_outcome"], "unavailable");
        assert!(json["decode"].get("decoded_values").is_none());
        assert!(json.get("timestamp").is_none());
        assert!(unavailable.validate_for_acceptance().is_err());

        let mut partial = QueryProfileV2::new(Some("abc".to_owned()));
        let mut c = WorkContribution {
            evidence_status: EvidenceCompleteness::Partial,
            terminal_outcome: TerminalOutcome::Cancelled,
            ..Default::default()
        };
        c.caches.insert(
            CacheOwner::Range,
            CacheOwnerProfile {
                evidence: EvidenceCompleteness::Complete,
                lookups: Some(10),
                hits: Some(8),
                misses: Some(2),
                admissions: Some(2),
                refusals: Some(0),
                rebuilds: Some(0),
                evictions: Some(1),
                retained_start_bytes: Some(4096),
                retained_end_bytes: Some(8192),
                peak_retained_bytes: Some(12288),
            },
        );
        partial.fold_contribution("p0", &c).expect("fold partial");
        let pjson = serde_json::to_value(&partial).expect("serialize partial");
        assert_eq!(pjson["evidence_status"], "partial");
        assert_eq!(pjson["terminal_outcome"], "cancelled");
        assert_eq!(pjson["caches"]["range"]["peak_retained_bytes"], 12288);
        assert!(partial.validate_for_acceptance().is_err());

        let mut inapplicable = QueryProfileV2::new(None);
        inapplicable.evidence_status = EvidenceCompleteness::Inapplicable;
        assert!(inapplicable.validate_for_acceptance().is_ok());
    }

    /// Verifies disabled execution performs zero mutations on CacheOwnerCounters.
    #[test]
    fn disabled_cache_owner_counters_do_not_mutate() {
        let _off = lock_work_diagnostics_off_for_test();
        let counters = CacheOwnerCounters::new();
        counters.record_hit();
        counters.record_miss();
        counters.record_admission();
        counters.record_refusal();
        counters.record_rebuild();
        counters.record_eviction(5);
        counters.observe_retained_bytes(1024);
        let snap = counters.snapshot(0);
        assert_eq!(snap.lookups, 0);
        assert_eq!(snap.hits, 0);
        assert_eq!(snap.misses, 0);
        assert_eq!(snap.admissions, 0);
        assert_eq!(snap.refusals, 0);
        assert_eq!(snap.rebuilds, 0);
        assert_eq!(snap.evictions, 0);
        assert_eq!(snap.peak_retained_bytes, 0);
    }

    /// Verifies all 11 cache owners are enumerated uniquely.
    #[test]
    fn cache_owner_all_lists_all_eleven_owners() {
        let mut seen = BTreeSet::new();
        for owner in CacheOwner::ALL {
            assert!(seen.insert(owner.as_str()));
        }
        assert_eq!(seen.len(), 11);
    }
}
