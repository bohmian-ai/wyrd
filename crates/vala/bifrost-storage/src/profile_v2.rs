//! `QueryProfile` schema v2 runtime switch, cache-owner atomic counters, and
//! [`QueryProfileV2`] aggregation envelope.
//!
//! Pure wire types, metric-key constants, and strict checked folding live in
//! `wyrd_spec::vala::profile` and are re-exported here verbatim so every
//! producer and consumer shares one canonical definition.
//!
//! Deterministic work totals contain unsigned counts and byte volumes only —
//! never timestamps or wall-clock durations. Missing observations remain
//! `None` rather than being coerced to `0`. Every counter mutation inside
//! [`CacheOwnerCounters`] checks [`work_diagnostics_enabled`] first so
//! disabled execution pays zero allocations, per-unit mutations, clocks,
//! locks, or emissions.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

pub use wyrd_spec::vala::profile::{
    ALL_WORK_COUNTER_KEYS, ArrowProfile, BYTES_READ_METRIC, CODE_DOMAIN_ROWS_METRIC,
    CURRENT_RSS_BYTES_METRIC, CacheOwner, CacheOwnerProfile, ConditionsProfile, DECODE_NS_METRIC,
    DEFERRED_MATERIALIZATIONS_METRIC, DICT_SLICES_MATERIALIZED_METRIC, DecodeProfile,
    DictionaryProfile, EvidenceCompleteness, ExecutionProfile, FILES_OPENED_METRIC,
    FULL_STRING_FALLBACK_ROWS_METRIC, FUSED_DISTINCT_RIDER_ROWS_METRIC,
    GENERIC_DECODE_SPANS_METRIC, HASHES_COMPUTED_METRIC, HashingProfile, INGEST_NS_METRIC,
    LegacyWorkCounters, MERGE_NS_METRIC, MetadataProfile, ORACLE_WORK_DIAGNOSTICS_ENV,
    PEAK_RSS_BYTES_METRIC, PREPARED_TILES_CONSUMED_METRIC, PayloadProfile, ProfileFoldError,
    QUERY_PROFILE_SCHEMA_VERSION, QueryProfileV2, RecoveryProfile, SCAN_SCHEDULE_NS_METRIC,
    SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC, SourcesProfile, SpillProfile, SubstrateCounters,
    TOPK_PAYLOAD_ROWS_GATHERED_METRIC, TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC,
    TWO_PASS_ELIMINATED_ROWS_METRIC, TerminalOutcome, UNORDERED_LIMIT_LOCKED_GROUPS_METRIC,
    WORK_DIAGNOSTICS_MESSAGE, WorkContribution, fold_add_opt, fold_cache_owner_map,
    merge_cache_owner_map_with, v2_metrics,
};

/// Process-launch opt-in cache for `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
static WORK_DIAGNOSTICS_ENABLED: LazyLock<bool> = LazyLock::new(|| {
    std::env::var_os(ORACLE_WORK_DIAGNOSTICS_ENV).is_some_and(|value| value == "1")
});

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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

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

    /// Verifies a full `QueryProfileV2` serialized as JSON round-trips through
    /// the canonical `wyrd_spec::vala::profile::WorkContribution` contract
    /// with zero loss on `ArrowProfile.rows`, `CacheOwnerProfile.evidence`,
    /// `TerminalOutcome`, explicit zeros, and absent fields.
    #[test]
    fn query_profile_v2_round_trips_through_canonical_work_contribution() {
        let mut profile = QueryProfileV2::new(Some("trace-rt".to_owned()));
        let mut contrib = WorkContribution {
            evidence_status: EvidenceCompleteness::Complete,
            terminal_outcome: TerminalOutcome::Failed,
            ..Default::default()
        };
        contrib.arrow = ArrowProfile {
            cast_batches: Some(3),
            rows: Some(4096),
            physical_input_bytes: Some(0),
            physical_output_bytes: None,
        };
        contrib.caches.insert(
            CacheOwner::Range,
            CacheOwnerProfile {
                evidence: EvidenceCompleteness::Partial,
                lookups: Some(5),
                hits: Some(0),
                misses: Some(5),
                admissions: None,
                refusals: Some(1),
                rebuilds: Some(0),
                evictions: None,
                retained_start_bytes: Some(0),
                retained_end_bytes: Some(2048),
                peak_retained_bytes: Some(4096),
            },
        );
        contrib.caches.insert(
            CacheOwner::Footer,
            CacheOwnerProfile {
                evidence: EvidenceCompleteness::Complete,
                lookups: Some(3),
                hits: Some(3),
                misses: Some(0),
                admissions: Some(0),
                refusals: Some(0),
                rebuilds: Some(0),
                evictions: Some(0),
                retained_start_bytes: Some(128),
                retained_end_bytes: Some(128),
                peak_retained_bytes: Some(128),
            },
        );
        profile
            .fold_contribution("rt-0", &contrib)
            .expect("fold round-trip contribution");

        assert_eq!(
            profile.caches.get(&CacheOwner::Footer).map(|c| c.evidence),
            Some(EvidenceCompleteness::Complete),
            "first Complete cache observation must stay Complete (never downgraded to Partial)"
        );
        let wire = serde_json::to_string(&profile).expect("serialize QueryProfileV2");
        let decoded: WorkContribution =
            serde_json::from_str(&wire).expect("deserialize WorkContribution");
        assert_eq!(decoded.evidence_status, EvidenceCompleteness::Complete);
        assert_eq!(decoded.terminal_outcome, TerminalOutcome::Failed);
        assert_eq!(decoded.arrow.cast_batches, Some(3));
        assert_eq!(decoded.arrow.rows, Some(4096));
        assert_eq!(decoded.arrow.physical_input_bytes, Some(0));
        assert_eq!(decoded.arrow.physical_output_bytes, None);
        let range = decoded.caches.get(&CacheOwner::Range).expect("range cache");
        assert_eq!(range.evidence, EvidenceCompleteness::Partial);
        assert_eq!(range.hits, Some(0));
        assert_eq!(range.admissions, None);
        assert_eq!(range.peak_retained_bytes, Some(4096));
        let footer = decoded
            .caches
            .get(&CacheOwner::Footer)
            .expect("footer cache");
        assert_eq!(footer.evidence, EvidenceCompleteness::Complete);
        assert_eq!(footer.misses, Some(0));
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

    /// Verifies all 12 cache owners are enumerated uniquely.
    #[test]
    fn cache_owner_all_lists_all_twelve_owners() {
        let mut seen = BTreeSet::new();
        for owner in CacheOwner::ALL {
            assert!(seen.insert(owner.as_str()));
        }
        assert_eq!(seen.len(), 12);
    }

    /// Verifies `ImmutableFileCache::owner_profile_snapshot` exposes
    /// `CacheOwner::UnwrappedSegment` hits, admissions, peak, and live
    /// retained bytes, reconciling to zero on clear.
    #[tokio::test]
    async fn owner_profile_snapshot_exposes_unwrapped_segment_accounting() {
        use crate::storage::file_cache::{
            ImmutableFileCache, ObjectIdentity, UnwrappedSegment, UnwrappedSegmentKey,
        };

        let _guard = enable_work_diagnostics_for_test().await;
        let cache = ImmutableFileCache::new(1 << 20, None);
        let key = UnwrappedSegmentKey {
            tenant_id: wyrd_spec::DataTenantId::new_v7(),
            object: ObjectIdentity::from_path("tenant/part-0.vortex", None),
            segment_id: 7,
        };
        let payload = vec![42_u8; 4096];
        let outcome = cache
            .try_get_or_insert_unwrapped_segment_cancellable(
                key,
                payload.len(),
                &tokio_util::sync::CancellationToken::new(),
                || -> Result<UnwrappedSegment, std::convert::Infallible> {
                    Ok(UnwrappedSegment {
                        bytes: vortex::buffer::ByteBuffer::from(payload.clone()),
                    })
                },
            )
            .expect("admit unwrapped segment");
        assert!(matches!(
            outcome,
            crate::storage::file_cache::CacheAdmissionOutcome::Cached(_)
        ));
        let hit = cache.get_unwrapped_segment(&key).expect("warm hit");
        let snap = cache
            .owner_profile_snapshot(CacheOwner::UnwrappedSegment)
            .expect("unwrapped segment snapshot");
        assert_eq!(snap.admissions, 1);
        assert_eq!(snap.hits, 1);
        assert!(snap.retained_bytes >= 4096);
        assert_eq!(snap.peak_retained_bytes, snap.retained_bytes);

        drop(hit);
        drop(outcome);
        cache.clear();
        let after = cache
            .owner_profile_snapshot(CacheOwner::UnwrappedSegment)
            .expect("after clear");
        assert_eq!(after.retained_bytes, 0);
    }
}
