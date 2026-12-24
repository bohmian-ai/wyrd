//! Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
//! warehouse files ([`ImmutableFileCache`]).
//!
//! Every cached entry is keyed by [`DataTenantId`] and [`ObjectIdentity`] so
//! two tenants never share or observe one another's cached segments, prepared
//! indexes, flat dictionaries, dictionary filter bitmaps, or granule condition
//! masks.
//!
//! # Memory and Concurrency Guarantees
//!
//! - **Single unified CLOCK cache:** All immutable-file entry classes
//!   share one byte budget (`managed_memory_bytes / 2` by default) with zero
//!   static percentage splits and zero per-shard byte walls, so large `68 MiB`
//!   dictionaries, `30 MiB` prepared indexes, and `100 KiB` unwrapped segments
//!   share the full ceiling seamlessly. Warm hits take a shared `RwLock` read
//!   lock and flip an atomic reference bit without write-lock contention.
//! - **Reserve before allocate:** Admission acquires a fallible
//!   [`MetadataReservation`] from [`OracleMetadataResources::try_reserve_metadata`]
//!   *before* allocating the cached payload (never an infallible `grow`). On
//!   refusal after cold eviction, callers fall back cleanly to uncached
//!   execution.
//! - **Borrower-held reservations:** Every cached value lives inside
//!   `Arc<ChargedEntry<V>>` together with its [`MetadataReservation`]. Cache
//!   eviction drops only the cache's `Arc`, so the pool charge stays accounted
//!   until the last active borrower (including any zero-copy `VarBinArray` or
//!   Arrow buffer view) drops its handle.
//! - **Single-flight coalescing:** Concurrent misses for the same key share
//!   one in-flight computation without holding any cache lock across IO or CPU
//!   work, and a drop guard guarantees waiters wake even if the leader fails
//!   or panics.

mod charged_entry;
mod clock_state;
mod entries;
mod flat_dict;
#[cfg(test)]
mod tests;

use std::future::Future;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use tokio_util::sync::CancellationToken;
use vortex::buffer::ByteBuffer;

use crate::catalog::PrimingLease;
use crate::profile_v2::{CacheOwner, CacheOwnerCounterSnapshot, CacheOwnerCounters};
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::single_flight::SingleFlightCancelled;
pub use charged_entry::ChargedEntry;
use charged_entry::{FlatDictVarBinViews, SecondaryCacheOwner};
#[cfg(any(test, feature = "test-support"))]
pub use clock_state::TestFlightPause;
use clock_state::{
    AsyncFlight, CACHE_KIND_COUNT, CacheEntryValue, CacheKind, DictHotPathStats, FlightEnd,
    InFlightGuard, InFlightSlot, MAX_POOL_EVICTION_ROUNDS, ReserveOutcome, UnifiedCacheKey,
    UnifiedCacheState, UnifiedCacheValue,
};
pub use clock_state::{
    CacheAdmissionError, CacheAdmissionOutcome, CacheOutcome, CacheStats, CacheStatsSnapshot,
    DictHotPathStatsSnapshot,
};
pub use entries::{
    DemandedGranules, FieldMetadataKey, GranuleStats, MetadataKind, ObjectIdentity,
    PreparedColumnGranules, PreparedColumnKey, PreparedColumnStats, PreparedFileIndex,
    PreparedIndexKey, StatScalar, UnwrappedSegment, UnwrappedSegmentKey,
};
#[cfg(any(test, feature = "test-support"))]
pub use flat_dict::flat_dict_fp128_builds;
pub use flat_dict::{
    ColumnDict, ColumnDictKey, DictFingerprintTable, DictSliceCoordEntry, DictSliceCoords,
    DictSliceSegmentKey, FlatDict, FlatDictBytesOwner, FlatDictFp128Table, FlatDictKey,
    FlatDictKeyKind, NullableFlatDict, RetainedFlatDict, UncachedFlatDictReservation,
    UncachedNullableFlatDictReservation, extract_retained_flat_dict,
    extract_retained_flat_dict_any, path_hash_of, varbin_array_from_retained_flat_dict,
};

/// Unified tenant-isolated, `MemoryPool`-bounded cache owner for immutable
/// warehouse files.
///
/// Stores all immutable-file entry classes inside one shared CLOCK table
/// governed by one unified byte ceiling (`budget_bytes`) and one optional
/// [`OracleMetadataResources`] pool issuer — with zero static percentage splits
/// and zero per-shard byte caps:
/// 1. Layer-1 unwrapped Vortex segments ([`UnwrappedSegment`])
/// 2. Per-file facts ([`PreparedFileIndex`]) and, separately per demanded
///    field, granule statistics ([`PreparedColumnGranules`])
/// 3. Contiguous flat string/binary dictionaries ([`FlatDict`])
pub struct ImmutableFileCache {
    /// Unified CLOCK cache state (`RwLock` allows concurrent lock-free warm hits).
    state: Arc<RwLock<UnifiedCacheState>>,
    /// Single shared byte budget across all entry classes.
    budget_bytes: usize,
    /// Shared Oracle memory pool issuer (strictly fallible `try_reserve_metadata`).
    resources: Option<OracleMetadataResources>,
    /// Per-class telemetry counters (`[segments, indexes, flat_dicts, filters, conditions]`).
    stats: Arc<[CacheStats; CACHE_KIND_COUNT]>,
    /// Opt-in v2 cache-owner telemetry counters per class (no-op when disabled).
    owner_profile: [CacheOwnerCounters; CACHE_KIND_COUNT],
    /// Shared accounting handle referenced weakly by cached entries for
    /// secondary table admission (e.g. lazy `Fp128` tables).
    secondary_owner: Arc<SecondaryCacheOwner>,
    /// Atomic counters tracking hot-path dictionary build, fallback, and prefix-scan activity.
    dict_hot_path_stats: DictHotPathStats,
    /// Per-owner ledger-governed cross-query store of 16-byte-per-code
    /// front-coded dictionary fingerprint tables and their runs, bounded
    /// independently by `budget_bytes` combined.
    front_coded_fingerprints: crate::storage::dictionary::cache::FrontCodedFingerprintsStore,
    /// Optional test-only per-class pause hooks for deterministic single-flight tests.
    #[cfg(any(test, feature = "test-support"))]
    flight_pause: [Mutex<Option<Arc<TestFlightPause>>>; CACHE_KIND_COUNT],
    /// Optional test-only per-class capacity overrides (`usize::MAX` means inactive).
    #[cfg(any(test, feature = "test-support"))]
    kind_cap_override_bytes: Arc<[std::sync::atomic::AtomicUsize; CACHE_KIND_COUNT]>,
    /// Test-only ordered log of Layer-1 [`UnwrappedSegmentKey`]s actually
    /// present and evicted via [`Self::remove_unwrapped_segment`].
    #[cfg(any(test, feature = "test-support"))]
    removed_unwrapped_keys: Mutex<Vec<UnwrappedSegmentKey>>,
}

impl std::fmt::Debug for ImmutableFileCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImmutableFileCache")
            .field("budget_bytes", &self.budget_bytes)
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl ImmutableFileCache {
    /// Builds a unified [`ImmutableFileCache`] bounded by a single shared
    /// `budget_bytes` ceiling and an optional [`OracleMetadataResources`] pool
    /// issuer.
    #[must_use]
    pub fn new(budget_bytes: usize, resources: Option<OracleMetadataResources>) -> Self {
        let state = Arc::new(RwLock::new(UnifiedCacheState::default()));
        let stats = Arc::new(std::array::from_fn(|_| CacheStats::default()));
        let owner_profile = std::array::from_fn(|_| CacheOwnerCounters::new());
        #[cfg(any(test, feature = "test-support"))]
        let kind_cap_override_bytes = Arc::new(std::array::from_fn(|_| {
            std::sync::atomic::AtomicUsize::new(usize::MAX)
        }));
        let secondary_owner = Arc::new(SecondaryCacheOwner {
            state: Arc::clone(&state),
            budget_bytes,
            resources: resources.clone(),
            stats: Arc::clone(&stats),
            #[cfg(any(test, feature = "test-support"))]
            kind_cap_override_bytes: Arc::clone(&kind_cap_override_bytes),
        });
        Self {
            state,
            budget_bytes,
            resources,
            stats,
            owner_profile,
            secondary_owner,
            dict_hot_path_stats: DictHotPathStats::default(),
            front_coded_fingerprints:
                crate::storage::dictionary::cache::FrontCodedFingerprintsStore::with_limit(
                    budget_bytes,
                ),
            #[cfg(any(test, feature = "test-support"))]
            flight_pause: std::array::from_fn(|_| Mutex::new(None)),
            #[cfg(any(test, feature = "test-support"))]
            kind_cap_override_bytes,
            #[cfg(any(test, feature = "test-support"))]
            removed_unwrapped_keys: Mutex::new(Vec::new()),
        }
    }

    /// Returns the unified byte ceiling configured for this cache.
    #[must_use]
    pub const fn limit_bytes(&self) -> usize {
        self.budget_bytes
    }

    /// Captures a cumulative v2 profile snapshot for one of the classes owned
    /// by this unified cache (`UnwrappedSegment`, `PreparedIndex`, or
    /// `FlatDictionary`).
    #[must_use]
    pub fn owner_profile_snapshot(&self, owner: CacheOwner) -> Option<CacheOwnerCounterSnapshot> {
        let kind = match owner {
            CacheOwner::UnwrappedSegment => CacheKind::UnwrappedSegment,
            CacheOwner::PreparedIndex => CacheKind::PreparedIndex,
            CacheOwner::FlatDictionary => CacheKind::FlatDict,
            _ => return None,
        };
        let retained = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .kind_resident_bytes[kind.index()];
        Some(self.owner_profile[kind.index()].snapshot(u64::try_from(retained).unwrap_or(u64::MAX)))
    }

    /// Captures cumulative v2 profile snapshots for [`CacheOwner::FrontCoded`]
    /// and [`CacheOwner::Fingerprint`] from this cache's resident store.
    #[must_use]
    pub fn front_coded_profile_snapshots(
        &self,
    ) -> (CacheOwnerCounterSnapshot, CacheOwnerCounterSnapshot) {
        self.front_coded_fingerprints.profile_snapshots()
    }

    /// Evicts cold entries via the unified CLOCK hand until at least
    /// `target_bytes` have been reclaimed (or the cache is empty), dropping
    /// evicted entries outside the write lock, and returns the exact byte count
    /// evicted.
    pub fn evict_bytes(&self, target_bytes: usize) -> usize {
        if target_bytes == 0 {
            return 0;
        }
        let mut evicted_batch = Vec::new();
        let mut freed = 0_usize;
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while freed < target_bytes {
                let Some((kind, bytes, value)) = state.pop_coldest() else {
                    break;
                };
                self.stats[kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                self.owner_profile[kind.index()].record_eviction(1);
                freed = freed.saturating_add(bytes);
                evicted_batch.push(value);
            }
        }
        drop(evicted_batch);
        freed
    }

    /// Returns the test-only per-class capacity override for `kind`, if active.
    #[cfg(any(test, feature = "test-support"))]
    fn kind_cap_override(&self, kind: CacheKind) -> Option<usize> {
        let cap = self.kind_cap_override_bytes[kind.index()].load(Ordering::Acquire);
        (cap != usize::MAX).then_some(cap)
    }

    /// Returns the test-only [`TestFlightPause`] hook for `kind`, if installed.
    #[cfg(any(test, feature = "test-support"))]
    fn flight_pause(&self, kind: CacheKind) -> Option<Arc<TestFlightPause>> {
        self.flight_pause[kind.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Looks up a strongly-typed key using a shared read lock without
    /// triggering computation.
    fn get_typed<V: CacheEntryValue>(&self, key: V::Key) -> Option<Arc<ChargedEntry<V>>> {
        let unified_key = V::into_unified_key(key);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resident = state.entries.get(&unified_key)?;
        let typed = V::from_unified_value(resident.value.clone())?;
        if !resident.referenced.load(Ordering::Relaxed) {
            resident.referenced.store(true, Ordering::Relaxed);
        }
        self.stats[V::KIND.index()]
            .hits
            .fetch_add(1, Ordering::Relaxed);
        self.owner_profile[V::KIND.index()].record_hit();
        Some(typed)
    }

    /// Attempts to reserve `bytes` from the shared pool, evicting cold entries
    /// from the unified CLOCK ring if needed to free pool headroom.
    fn try_reserve_pool_with_eviction(&self, bytes: usize) -> ReserveOutcome {
        let Some(resources) = &self.resources else {
            return ReserveOutcome::Admitted(None);
        };
        if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
            return ReserveOutcome::Admitted(Some(reservation));
        }
        for _ in 0..MAX_POOL_EVICTION_ROUNDS {
            let freed = self.evict_bytes(bytes);
            if freed == 0 {
                break;
            }
            if let Ok(reservation) = resources.try_reserve_metadata(bytes) {
                return ReserveOutcome::Admitted(Some(reservation));
            }
        }
        ReserveOutcome::Refused
    }

    /// Attempts to reserve `bytes` against the unified budget
    /// (`resident_bytes + in_flight_bytes <= budget_bytes`) and shared
    /// `MemoryPool` before allocation, evicting cold CLOCK entries if needed.
    fn try_reserve_before_alloc(
        &self,
        kind: CacheKind,
        bytes: usize,
        guard: &mut InFlightGuard<'_>,
    ) -> ReserveOutcome {
        if self.budget_bytes == 0 || bytes > self.budget_bytes {
            return ReserveOutcome::Refused;
        }
        #[cfg(any(test, feature = "test-support"))]
        let kind_override = self.kind_cap_override(kind);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(cap) = kind_override
            && (cap == 0 || bytes > cap)
        {
            return ReserveOutcome::Refused;
        }

        let mut evicted_batch = Vec::new();
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let kind_idx = kind.index();

            #[cfg(any(test, feature = "test-support"))]
            if let Some(cap) = kind_override {
                while state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(bytes)
                    > cap
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_of_kind(kind) else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }
                if state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(bytes)
                    > cap
                {
                    drop(state);
                    drop(evicted_batch);
                    return ReserveOutcome::Refused;
                }
            }

            while state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > self.budget_bytes
            {
                let Some((ev_kind, _, evicted)) = state.pop_coldest() else {
                    break;
                };
                self.stats[ev_kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                evicted_batch.push(evicted);
            }
            if state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(bytes)
                > self.budget_bytes
            {
                drop(state);
                drop(evicted_batch);
                return ReserveOutcome::Refused;
            }
            state.in_flight_bytes = state.in_flight_bytes.saturating_add(bytes);
            state.kind_in_flight_bytes[kind_idx] =
                state.kind_in_flight_bytes[kind_idx].saturating_add(bytes);
            guard.reserved_in_flight_bytes = bytes;
        }
        drop(evicted_batch);

        match self.try_reserve_pool_with_eviction(bytes) {
            ReserveOutcome::Admitted(res) => ReserveOutcome::Admitted(res),
            ReserveOutcome::Refused => {
                guard.release_in_flight_bytes();
                ReserveOutcome::Refused
            }
        }
    }

    /// Admits `unified_value` into the unified CLOCK table under the state write
    /// lock, releasing `guard`'s in-flight byte reservation and evicting cold
    /// entries when needed. Returns `true` when admitted.
    fn admit_entry_under_lock(
        &self,
        key: UnifiedCacheKey,
        kind: CacheKind,
        entry_id: u64,
        actual_bytes: usize,
        unified_value: &UnifiedCacheValue,
        guard: &mut InFlightGuard<'_>,
    ) -> bool {
        let kind_idx = kind.index();
        #[cfg(any(test, feature = "test-support"))]
        let kind_override = self.kind_cap_override(kind);
        let mut evicted_batch = Vec::new();
        let admitted = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.reserved_in_flight_bytes > 0 {
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(guard.reserved_in_flight_bytes);
                state.kind_in_flight_bytes[kind_idx] = state.kind_in_flight_bytes[kind_idx]
                    .saturating_sub(guard.reserved_in_flight_bytes);
                guard.reserved_in_flight_bytes = 0;
            }
            if state.retired {
                return false;
            }

            #[cfg(any(test, feature = "test-support"))]
            if let Some(cap) = kind_override {
                let existing_bytes = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
                while state.kind_resident_bytes[kind_idx]
                    .saturating_sub(existing_bytes)
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(actual_bytes)
                    > cap
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_of_kind(kind) else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }
            }

            let existing_bytes = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
            while state
                .resident_bytes
                .saturating_sub(existing_bytes)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                > self.budget_bytes
            {
                let Some((ev_kind, _, evicted)) = state.pop_coldest() else {
                    break;
                };
                self.stats[ev_kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                evicted_batch.push(evicted);
            }

            let existing_after = state.entries.get(&key).map_or(0, |e| e.retained_bytes);
            let fits_total = state
                .resident_bytes
                .saturating_sub(existing_after)
                .saturating_add(state.in_flight_bytes)
                .saturating_add(actual_bytes)
                <= self.budget_bytes;
            #[cfg(any(test, feature = "test-support"))]
            let fits_kind = kind_override.is_none_or(|cap| {
                state.kind_resident_bytes[kind_idx]
                    .saturating_sub(existing_after)
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(actual_bytes)
                    <= cap
            });
            #[cfg(not(any(test, feature = "test-support")))]
            let fits_kind = true;

            if fits_total && fits_kind {
                if let Some(replaced) =
                    state.insert_entry(key, unified_value.clone(), entry_id, actual_bytes)
                {
                    self.stats[kind_idx]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(replaced);
                }
                true
            } else {
                false
            }
        };
        drop(evicted_batch);
        admitted
    }

    /// Unwraps a refused `Arc<ChargedEntry<V>>` back into [`CacheOutcome::Uncached`]
    /// when uniquely owned, releasing its reservation cleanly.
    fn unwrap_refused_entry<V>(entry: Arc<ChargedEntry<V>>) -> CacheOutcome<V> {
        match Arc::try_unwrap(entry) {
            Ok(charged) => match Arc::try_unwrap(charged.core) {
                Ok(core) => CacheOutcome::Uncached(core.value),
                Err(core) => CacheOutcome::Cached(Arc::new(ChargedEntry {
                    core,
                    flat_dict_views: FlatDictVarBinViews::default(),
                })),
            },
            Err(shared) => CacheOutcome::Cached(shared),
        }
    }

    /// Reconciles `value`'s actual retained bytes against both the unified
    /// budget and the shared `MemoryPool`, admitting the entry on success or
    /// falling back to [`CacheOutcome::Uncached`] on refusal.
    ///
    /// Under boot priming's `lease` only the final insert runs inside it, and
    /// charges it the bytes this entry retains. A follower of a refused primed
    /// build leads one of its own, since the refusal may be the lease's alone.
    fn commit_entry<V: CacheEntryValue>(
        &self,
        key: UnifiedCacheKey,
        estimated_charge: usize,
        mut reservation: Option<MetadataReservation>,
        value: V,
        mut guard: InFlightGuard<'_>,
        lease: Option<&PrimingLease>,
    ) -> CacheOutcome<V> {
        let refused = || match lease {
            Some(_) => FlightEnd::Abandoned,
            None => FlightEnd::Refused,
        };
        let kind = V::KIND;
        let kind_idx = kind.index();
        let actual_bytes = value.retained_bytes().max(1);
        #[cfg(any(test, feature = "test-support"))]
        let kind_override = self.kind_cap_override(kind);
        #[cfg(any(test, feature = "test-support"))]
        let kind_exceeds = kind_override.is_some_and(|cap| cap == 0 || actual_bytes > cap);
        #[cfg(not(any(test, feature = "test-support")))]
        let kind_exceeds = false;

        if self.budget_bytes == 0 || actual_bytes > self.budget_bytes || kind_exceeds {
            drop(reservation);
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            self.owner_profile[kind_idx].record_refusal();
            guard.settle(refused());
            return CacheOutcome::Uncached(value);
        }

        if actual_bytes != estimated_charge && self.resources.is_some() {
            drop(reservation.take());
            match self.try_reserve_pool_with_eviction(actual_bytes) {
                ReserveOutcome::Admitted(exact_res) => reservation = exact_res,
                ReserveOutcome::Refused => {
                    self.stats[kind_idx]
                        .refusals
                        .fetch_add(1, Ordering::Relaxed);
                    self.owner_profile[kind_idx].record_refusal();
                    guard.settle(refused());
                    return CacheOutcome::Uncached(value);
                }
            }
        }

        let entry = Arc::new(ChargedEntry::new(
            value,
            actual_bytes,
            reservation,
            self.resources.clone(),
            Some(Arc::downgrade(&self.secondary_owner)),
            Some(key),
        ));
        let unified_value = V::into_unified_value(Arc::clone(&entry));
        let admitted = PrimingLease::publish_through(lease, actual_bytes, || {
            self.admit_entry_under_lock(
                key,
                kind,
                entry.entry_id(),
                actual_bytes,
                &unified_value,
                &mut guard,
            )
            .then_some(())
        })
        .is_some();

        if admitted {
            self.owner_profile[kind_idx].record_admission();
            if crate::profile_v2::work_diagnostics_enabled() {
                let retained = self
                    .state
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .kind_resident_bytes[kind_idx];
                self.owner_profile[kind_idx]
                    .observe_retained_bytes(u64::try_from(retained).unwrap_or(u64::MAX));
            }
            guard.settle(FlightEnd::Shared(unified_value));
            CacheOutcome::Cached(entry)
        } else {
            drop(unified_value);
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            self.owner_profile[kind_idx].record_refusal();
            guard.settle(refused());
            Self::unwrap_refused_entry(entry)
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support, returning
    /// [`CacheAdmissionOutcome::Refused`] **before** invoking `build` when
    /// pre-allocation admission fails.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn try_get_or_insert_cancellable<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>> {
        let unified_key = V::into_unified_key(key);
        let kind = V::KIND;
        let kind_idx = kind.index();

        let mut guard = loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(CacheAdmissionError::Cancelled);
            }
            // Fast path: shared read lock for warm hits.
            if let Some(hit) = self.get_typed::<V>(key) {
                return Ok(CacheAdmissionOutcome::Cached(hit));
            }
            let wait_slot = {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(resident) = state.entries.get(&unified_key)
                    && let Some(typed) = V::from_unified_value(resident.value.clone())
                {
                    if !resident.referenced.load(Ordering::Relaxed) {
                        resident.referenced.store(true, Ordering::Relaxed);
                    }
                    self.stats[kind_idx].hits.fetch_add(1, Ordering::Relaxed);
                    self.owner_profile[kind_idx].record_hit();
                    return Ok(CacheAdmissionOutcome::Cached(typed));
                }
                if let Some(slot) = state.in_flight.get(&unified_key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(unified_key, Arc::clone(&slot));
                    break InFlightGuard {
                        state: &self.state,
                        key: unified_key,
                        slot,
                        reserved_in_flight_bytes: 0,
                        end: FlightEnd::Abandoned,
                    };
                }
            };
            if let Some(slot) = wait_slot {
                self.stats[kind_idx]
                    .coalesced
                    .fetch_add(1, Ordering::Relaxed);
                #[cfg(any(test, feature = "test-support"))]
                if let Some(hook) = self.flight_pause(kind) {
                    hook.record_waiter();
                }
                match slot.wait(cancel) {
                    Ok(FlightEnd::Shared(val)) => {
                        if let Some(typed) = V::from_unified_value(val) {
                            return Ok(CacheAdmissionOutcome::Cached(typed));
                        }
                    }
                    Ok(FlightEnd::Refused | FlightEnd::Abandoned) => {}
                    Err(SingleFlightCancelled) => {
                        return Err(CacheAdmissionError::Cancelled);
                    }
                }
            }
        };

        self.stats[kind_idx].misses.fetch_add(1, Ordering::Relaxed);
        self.owner_profile[kind_idx].record_miss();
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) =
            self.try_reserve_before_alloc(kind, charge, &mut guard)
        else {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            self.owner_profile[kind_idx].record_refusal();
            drop(guard);
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = self.flight_pause(kind) {
            hook.pause_leader_sync();
        }
        let value = build().map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(unified_key, charge, reservation, value, guard, None) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Looks up `key` or coalesces concurrent misses onto a single leader with
    /// optional cancellation support, falling back to `build` uncached on
    /// pre-allocation refusal.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before running `build`, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    fn get_or_try_insert_cancellable<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheOutcome<V>, CacheAdmissionError<E>> {
        let mut build_opt = Some(build);
        match self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, || {
            let f = build_opt
                .take()
                .expect("build closure invoked at most once");
            f()
        })? {
            CacheAdmissionOutcome::Cached(entry) => Ok(CacheOutcome::Cached(entry)),
            CacheAdmissionOutcome::Uncached(val) => Ok(CacheOutcome::Uncached(val)),
            CacheAdmissionOutcome::Refused => {
                let f = build_opt
                    .take()
                    .expect("build closure unused on pre-allocation refusal");
                let value = f().map_err(CacheAdmissionError::Build)?;
                Ok(CacheOutcome::Uncached(value))
            }
        }
    }

    /// Returns the resident entry under `key`, or this caller's leadership of
    /// its build once no other leader is running. Followers wait on the leader,
    /// share the entry it admits, stop when the cache refused what it built, and
    /// re-elect when it settles without building.
    ///
    /// # Errors
    ///
    /// Returns [`SingleFlightCancelled`] when `cancel` fires before the entry
    /// or the leadership is obtained.
    async fn hit_or_lead_async<V: CacheEntryValue>(
        &self,
        key: V::Key,
        cancel: Option<&CancellationToken>,
    ) -> Result<AsyncFlight<'_, V>, SingleFlightCancelled> {
        let unified_key = V::into_unified_key(key);
        let kind = V::KIND;
        let kind_idx = kind.index();
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(SingleFlightCancelled);
            }
            if let Some(hit) = self.get_typed::<V>(key) {
                return Ok(AsyncFlight::Hit(hit));
            }
            let slot = {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(resident) = state.entries.get(&unified_key)
                    && let Some(typed) = V::from_unified_value(resident.value.clone())
                {
                    if !resident.referenced.load(Ordering::Relaxed) {
                        resident.referenced.store(true, Ordering::Relaxed);
                    }
                    self.stats[kind_idx].hits.fetch_add(1, Ordering::Relaxed);
                    self.owner_profile[kind_idx].record_hit();
                    return Ok(AsyncFlight::Hit(typed));
                }
                if let Some(slot) = state.in_flight.get(&unified_key) {
                    Arc::clone(slot)
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(unified_key, Arc::clone(&slot));
                    return Ok(AsyncFlight::Lead(InFlightGuard {
                        state: &self.state,
                        key: unified_key,
                        slot,
                        reserved_in_flight_bytes: 0,
                        end: FlightEnd::Abandoned,
                    }));
                }
            };
            self.stats[kind_idx]
                .coalesced
                .fetch_add(1, Ordering::Relaxed);
            #[cfg(any(test, feature = "test-support"))]
            if let Some(hook) = self.flight_pause(kind) {
                hook.record_waiter();
            }
            match slot.wait_async(cancel).await? {
                FlightEnd::Shared(val) => {
                    if let Some(typed) = V::from_unified_value(val) {
                        return Ok(AsyncFlight::Hit(typed));
                    }
                }
                FlightEnd::Refused => return Ok(AsyncFlight::Refused),
                FlightEnd::Abandoned => {}
            }
        }
    }

    /// Reserves `charge` for the leader holding `guard` before it allocates,
    /// counting its miss and any refusal.
    fn reserve_led_build(&self, charge: usize, guard: &mut InFlightGuard<'_>) -> ReserveOutcome {
        let kind = guard.key.kind();
        let kind_idx = kind.index();
        self.stats[kind_idx].misses.fetch_add(1, Ordering::Relaxed);
        self.owner_profile[kind_idx].record_miss();
        let outcome = self.try_reserve_before_alloc(kind, charge, guard);
        if matches!(outcome, ReserveOutcome::Refused) {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            self.owner_profile[kind_idx].record_refusal();
        }
        outcome
    }

    /// Async counterpart to [`Self::try_get_or_insert_cancellable`] using
    /// [`tokio::sync::Notify`] + `tokio::select!`.
    ///
    /// A leader whose `cancel` fires abandons its build without publishing and
    /// hands the flight to a waiting follower.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] if `cancel` fires while
    /// waiting on a leader or before `build` finishes, or
    /// [`CacheAdmissionError::Build`] if `build` fails.
    async fn try_get_or_insert_async<V: CacheEntryValue, E, Fut>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<V>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<V, E>>,
    {
        let unified_key = V::into_unified_key(key);
        let mut guard = match self.hit_or_lead_async::<V>(key, cancel).await {
            Ok(AsyncFlight::Hit(entry)) => return Ok(CacheAdmissionOutcome::Cached(entry)),
            Ok(AsyncFlight::Refused) => return Ok(CacheAdmissionOutcome::Refused),
            Ok(AsyncFlight::Lead(guard)) => guard,
            Err(SingleFlightCancelled) => return Err(CacheAdmissionError::Cancelled),
        };
        let charge = estimated_bytes.max(1);
        let ReserveOutcome::Admitted(reservation) = self.reserve_led_build(charge, &mut guard)
        else {
            return Ok(CacheAdmissionOutcome::Refused);
        };

        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = self.flight_pause(V::KIND) {
            hook.pause_leader_async().await;
        }
        let value = match cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => return Err(CacheAdmissionError::Cancelled),
                value = build() => value,
            },
            None => build().await,
        }
        .map_err(CacheAdmissionError::Build)?;
        match self.commit_entry(unified_key, charge, reservation, value, guard, None) {
            CacheOutcome::Cached(entry) => Ok(CacheAdmissionOutcome::Cached(entry)),
            CacheOutcome::Uncached(val) => Ok(CacheAdmissionOutcome::Uncached(val)),
        }
    }

    /// Convenience non-cancellable synchronous lookup/admission wrapper.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    fn get_or_try_insert<V: CacheEntryValue, E>(
        &self,
        key: V::Key,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<V, E>,
    ) -> Result<CacheOutcome<V>, E> {
        match self.get_or_try_insert_cancellable(key, estimated_bytes, None, build) {
            Ok(outcome) => Ok(outcome),
            Err(CacheAdmissionError::Build(err)) => Err(err),
            Err(CacheAdmissionError::Cancelled) => {
                unreachable!("None cancellation token never yields Cancelled")
            }
        }
    }

    /// Looks up a Layer-1 unwrapped segment if resident.
    #[must_use]
    pub fn get_unwrapped_segment(
        &self,
        key: &UnwrappedSegmentKey,
    ) -> Option<Arc<ChargedEntry<UnwrappedSegment>>> {
        self.get_typed::<UnwrappedSegment>(*key)
    }

    /// Reports whether `key` is currently resident in the Layer-1 unwrapped
    /// segment cache without mutating hit/miss telemetry or clock recency.
    #[must_use]
    pub fn contains_unwrapped_segment(&self, key: &UnwrappedSegmentKey) -> bool {
        let unified_key = UnwrappedSegment::into_unified_key(*key);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.contains_key(&unified_key)
    }

    /// Removes a superseded Layer-1 unwrapped segment (for example, a raw
    /// front-coded dictionary segment once its expanded [`FlatDict`] is
    /// resident), dropping the removed handle outside the write lock.
    ///
    /// Active borrowers retain their zero-copy backing and metadata reservation
    /// until their last reference drops. Returns `true` when an entry was
    /// removed.
    pub fn remove_unwrapped_segment(&self, key: &UnwrappedSegmentKey) -> bool {
        let unified_key = UnwrappedSegment::into_unified_key(*key);
        let removed = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.remove_key(&unified_key)
        };
        let existed = removed.is_some();
        drop(removed);
        #[cfg(any(test, feature = "test-support"))]
        if existed {
            self.removed_unwrapped_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(*key);
        }
        existed
    }

    /// Returns every [`UnwrappedSegmentKey`] that was positively resident and
    /// removed by [`Self::remove_unwrapped_segment`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn removed_unwrapped_keys_for_test(&self) -> Vec<UnwrappedSegmentKey> {
        self.removed_unwrapped_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Looks up or admits a Layer-1 unwrapped segment, reserving
    /// `estimated_bytes` before calling `build` and coalescing concurrent
    /// misses for `key`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_unwrapped_segment<E>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<UnwrappedSegment, E>,
    ) -> Result<CacheOutcome<UnwrappedSegment>, E> {
        self.get_or_try_insert(key, estimated_bytes, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when cache pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_unwrapped_segment_cancellable<E>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: &CancellationToken,
        build: impl FnOnce() -> Result<UnwrappedSegment, E>,
    ) -> Result<CacheAdmissionOutcome<UnwrappedSegment>, CacheAdmissionError<E>> {
        self.try_get_or_insert_cancellable(key, estimated_bytes, Some(cancel), build)
    }

    /// Cancellation-aware async lookup/admission for a Layer-1 unwrapped
    /// segment that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when cache pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_unwrapped_segment_async<E, Fut>(
        &self,
        key: UnwrappedSegmentKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<UnwrappedSegment>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<UnwrappedSegment, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up a prepared file/granule stats index if resident.
    #[must_use]
    pub fn get_prepared_index(
        &self,
        key: &PreparedIndexKey,
    ) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
        self.get_typed::<PreparedFileIndex>(*key)
    }

    /// Looks up or admits a prepared file/granule stats index.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_prepared_index<E>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<PreparedFileIndex, E>,
    ) -> Result<CacheOutcome<PreparedFileIndex>, E> {
        self.get_or_try_insert(key, estimated_bytes, build)
    }

    /// Cancellation-aware async lookup/admission for a prepared file/granule
    /// stats index that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when pre-allocation admission is denied.
    ///
    /// Callers that discard uncached prepared indexes must use this method so
    /// refusal never triggers wasted metadata segment reads or CPU work.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_prepared_index_async<E, Fut>(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<PreparedFileIndex>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<PreparedFileIndex, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Returns the resident facts of one file, or builds and admits them while
    /// boot priming's `lease` holds and can pay for them.
    ///
    /// Waiting for another builder and reserving memory both happen before the
    /// lease is entered, and dropping the future abandons either. `build` runs
    /// only for this call's own reserved miss, never on a hit or a refusal.
    /// The lease is charged exactly what the inserted entry retains, and
    /// nothing for a hit. `estimated_bytes` must not exceed that.
    pub async fn prime_prepared_index(
        &self,
        key: PreparedIndexKey,
        estimated_bytes: usize,
        lease: &PrimingLease,
        build: impl FnOnce() -> PreparedFileIndex,
    ) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
        let mut guard = match self.hit_or_lead_async::<PreparedFileIndex>(key, None).await {
            Ok(AsyncFlight::Hit(entry)) => return Some(entry),
            Ok(AsyncFlight::Lead(guard)) => guard,
            Ok(AsyncFlight::Refused) | Err(SingleFlightCancelled) => return None,
        };
        let charge = estimated_bytes.max(1);
        if !lease.admits(charge) {
            return None;
        }
        let ReserveOutcome::Admitted(reservation) = self.reserve_led_build(charge, &mut guard)
        else {
            return None;
        };
        let key = PreparedFileIndex::into_unified_key(key);
        match self.commit_entry(key, charge, reservation, build(), guard, Some(lease)) {
            CacheOutcome::Cached(entry) => Some(entry),
            CacheOutcome::Uncached(_) => None,
        }
    }

    /// Looks up or admits one field's granule statistics, coalescing concurrent
    /// misses per `(tenant, object, field)` and reserving before `build` reads.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error;
    /// neither publishes an entry.
    pub async fn try_get_or_insert_prepared_column_async<E, Fut>(
        &self,
        key: PreparedColumnKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<PreparedColumnGranules>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<PreparedColumnGranules, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Reads one metadata segment at most once across concurrent misses for
    /// `key`, reserving `bytes` before `read` runs.
    ///
    /// `resident` looks the segment up in the byte cache that owns it, and
    /// `read` fetches it and offers it there. The leader hands the bytes it read
    /// to every follower, so they share one read even when the byte cache
    /// declines to keep them. When the leader fails, is dropped, or is refused,
    /// one follower takes over. Returns `None` when the reservation is refused,
    /// having read nothing.
    ///
    /// # Errors
    ///
    /// Returns the error of `read` to the leader that ran it.
    pub async fn read_field_metadata<E, Fut>(
        &self,
        key: FieldMetadataKey,
        bytes: usize,
        resident: impl Fn() -> Option<ByteBuffer>,
        read: impl FnOnce() -> Fut,
    ) -> Result<Option<ByteBuffer>, E>
    where
        Fut: Future<Output = Result<ByteBuffer, E>>,
    {
        let key = UnifiedCacheKey::FieldMetadata(key);
        let kind = key.kind();
        let mut guard = loop {
            if let Some(hit) = resident() {
                return Ok(Some(hit));
            }
            let slot = {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(slot) = state.in_flight.get(&key) {
                    Arc::clone(slot)
                } else {
                    let slot = Arc::new(InFlightSlot::new());
                    state.in_flight.insert(key, Arc::clone(&slot));
                    break InFlightGuard {
                        state: &self.state,
                        key,
                        slot,
                        reserved_in_flight_bytes: 0,
                        end: FlightEnd::Abandoned,
                    };
                }
            };
            self.stats[kind.index()]
                .coalesced
                .fetch_add(1, Ordering::Relaxed);
            #[cfg(any(test, feature = "test-support"))]
            if let Some(hook) = self.flight_pause(kind) {
                hook.record_waiter();
            }
            // Without a token the wait ends only when the leader settles.
            if let Ok(FlightEnd::Shared(UnifiedCacheValue::FieldMetadata(shared))) =
                slot.wait_async(None).await
            {
                return Ok(Some(shared));
            }
        };
        // A leader may have settled between the lookup above and this flight.
        if let Some(hit) = resident() {
            return Ok(Some(hit));
        }
        let ReserveOutcome::Admitted(_reservation) =
            self.reserve_led_build(bytes.max(1), &mut guard)
        else {
            return Ok(None);
        };
        let acquired = read().await?;
        guard.settle(FlightEnd::Shared(UnifiedCacheValue::FieldMetadata(
            acquired.clone(),
        )));
        Ok(Some(acquired))
    }

    /// Looks up a contiguous all-valid [`FlatDict`] if resident.
    #[must_use]
    pub fn get_flat_dict(&self, key: &FlatDictKey) -> Option<Arc<ChargedEntry<FlatDict>>> {
        self.get_typed::<FlatDict>(*key)
    }

    /// Looks up either an all-valid [`FlatDict`] or a [`NullableFlatDict`]
    /// resident under `key`.
    #[must_use]
    pub fn get_flat_dict_any(&self, key: &FlatDictKey) -> Option<RetainedFlatDict> {
        let unified_key = UnifiedCacheKey::FlatDict(*key);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resident = state.entries.get(&unified_key)?;
        let retained = match &resident.value {
            UnifiedCacheValue::FlatDict(entry) => RetainedFlatDict::Cached(Arc::clone(entry)),
            UnifiedCacheValue::NullableFlatDict(entry) => {
                RetainedFlatDict::CachedNullable(Arc::clone(entry))
            }
            _ => return None,
        };
        if !resident.referenced.load(Ordering::Relaxed) {
            resident.referenced.store(true, Ordering::Relaxed);
        }
        self.stats[CacheKind::FlatDict.index()]
            .hits
            .fetch_add(1, Ordering::Relaxed);
        #[cfg(any(test, feature = "test-support"))]
        {
            let id = match &retained {
                RetainedFlatDict::Cached(e) => Arc::as_ptr(e).addr(),
                RetainedFlatDict::CachedNullable(e) => Arc::as_ptr(e).addr(),
                RetainedFlatDict::Column(e) => Arc::as_ptr(e).addr(),
                RetainedFlatDict::Uncached(e) => Arc::as_ptr(e).addr(),
                RetainedFlatDict::UncachedNullable(e) => Arc::as_ptr(e).addr(),
            };
            crate::storage::dictionary::diagnostics::record_warm_resident_reuse(id);
        }
        Some(retained)
    }

    /// Looks up the whole-column [`ColumnDict`] resident under `key`.
    #[must_use]
    pub fn get_column_dict(&self, key: &ColumnDictKey) -> Option<Arc<ChargedEntry<ColumnDict>>> {
        self.get_typed::<ColumnDict>(*key)
    }

    /// Looks up the whole-column [`ColumnDict`] under `key`, or builds it on
    /// one leader while concurrent callers wait.
    ///
    /// The retained size is unknown until the column is decoded, so `prepare`
    /// runs first on memory the caller charges and yields the exact
    /// [`ColumnDict::bytes_for`] with the closure that fills the table. The
    /// cache reserves those bytes before the closure runs. A leader that
    /// fails, is refused, or is dropped releases every reservation and wakes
    /// its waiters, and one of them leads the next build.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// or while waiting on a leader, or [`CacheAdmissionError::Build`] with
    /// the error of `prepare` or its closure.
    pub async fn try_get_or_build_column_dict_async<E, Fut, Fill>(
        &self,
        key: ColumnDictKey,
        cancel: Option<&CancellationToken>,
        prepare: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<ColumnDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<(usize, Fill), E>>,
        Fill: FnOnce() -> Result<ColumnDict, E>,
    {
        let mut guard = match self.hit_or_lead_async::<ColumnDict>(key, cancel).await {
            Ok(AsyncFlight::Hit(entry)) => return Ok(CacheAdmissionOutcome::Cached(entry)),
            Ok(AsyncFlight::Refused) => return Ok(CacheAdmissionOutcome::Refused),
            Ok(AsyncFlight::Lead(guard)) => guard,
            Err(SingleFlightCancelled) => return Err(CacheAdmissionError::Cancelled),
        };
        #[cfg(any(test, feature = "test-support"))]
        if let Some(hook) = self.flight_pause(ColumnDict::KIND) {
            hook.pause_leader_async().await;
        }
        let (bytes, fill) = prepare().await.map_err(CacheAdmissionError::Build)?;
        let charge = bytes.max(1);
        let ReserveOutcome::Admitted(reservation) = self.reserve_led_build(charge, &mut guard)
        else {
            return Ok(CacheAdmissionOutcome::Refused);
        };
        let value = fill().map_err(CacheAdmissionError::Build)?;
        let key = ColumnDict::into_unified_key(key);
        Ok(
            match self.commit_entry(key, charge, reservation, value, guard, None) {
                CacheOutcome::Cached(entry) => CacheAdmissionOutcome::Cached(entry),
                CacheOutcome::Uncached(value) => CacheAdmissionOutcome::Uncached(value),
            },
        )
    }

    /// Looks up or admits a contiguous [`NullableFlatDict`], cancelling a
    /// waiting follower promptly if `cancel` fires while a leader is computing.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build` or returns
    /// [`CacheAdmissionError::Cancelled`] when `cancel` fires.
    pub fn get_or_insert_nullable_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<NullableFlatDict, E>,
    ) -> Result<CacheOutcome<NullableFlatDict>, CacheAdmissionError<E>> {
        self.get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a contiguous
    /// [`NullableFlatDict`] that returns [`CacheAdmissionOutcome::Refused`]
    /// **before** invoking `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_nullable_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<NullableFlatDict, E>,
    ) -> Result<CacheAdmissionOutcome<NullableFlatDict>, CacheAdmissionError<E>> {
        self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware async lookup/admission for a contiguous
    /// [`NullableFlatDict`] that returns [`CacheAdmissionOutcome::Refused`]
    /// **before** invoking `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_nullable_flat_dict_async<E, Fut>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<NullableFlatDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<NullableFlatDict, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Looks up or admits a contiguous [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_flat_dict<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheOutcome<FlatDict>, E> {
        self.get_or_try_insert(key, estimated_bytes, build)
    }

    /// Looks up or admits a contiguous [`FlatDict`], cancelling a waiting
    /// follower promptly if `cancel` fires while a leader is computing.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `build`.
    pub fn get_or_insert_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheOutcome<FlatDict>, CacheAdmissionError<E>> {
        self.get_or_try_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware synchronous lookup/admission for a contiguous
    /// [`FlatDict`] that returns [`CacheAdmissionOutcome::Refused`] **before**
    /// invoking `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub fn try_get_or_insert_flat_dict_cancellable<E>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Result<FlatDict, E>,
    ) -> Result<CacheAdmissionOutcome<FlatDict>, CacheAdmissionError<E>> {
        self.try_get_or_insert_cancellable(key, estimated_bytes, cancel, build)
    }

    /// Cancellation-aware async lookup/admission for a contiguous [`FlatDict`]
    /// that returns [`CacheAdmissionOutcome::Refused`] **before** invoking
    /// `build` when pre-allocation admission is denied.
    ///
    /// # Errors
    ///
    /// Returns [`CacheAdmissionError::Cancelled`] when `cancel` fires before
    /// the entry is ready, or [`CacheAdmissionError::Build`] on builder error.
    pub async fn try_get_or_insert_flat_dict_async<E, Fut>(
        &self,
        key: FlatDictKey,
        estimated_bytes: usize,
        cancel: Option<&CancellationToken>,
        build: impl FnOnce() -> Fut,
    ) -> Result<CacheAdmissionOutcome<FlatDict>, CacheAdmissionError<E>>
    where
        Fut: Future<Output = Result<FlatDict, E>>,
    {
        self.try_get_or_insert_async(key, estimated_bytes, cancel, build)
            .await
    }

    /// Returns telemetry snapshots for `(segments, indexes, flat_dicts)`.
    #[must_use]
    pub fn stats(&self) -> [CacheStatsSnapshot; CACHE_KIND_COUNT] {
        std::array::from_fn(|idx| self.stats[idx].snapshot())
    }

    /// Records one [`FlatDict`] construction (front-coded or `VarBinView`).
    pub fn record_flat_dict_build(&self) {
        self.dict_hot_path_stats
            .flat_dict_builds
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one dictionary build for `key`, incrementing
    /// `cold_dictionary_builds` on the first build of `key` and (under
    /// `cfg(test)`) `warm_dictionary_builds` if `key` is rebuilt after
    /// eviction or refusal.
    pub fn record_dictionary_build_for_key(&self, key: FlatDictKey) {
        #[cfg(any(test, feature = "test-support"))]
        {
            let is_first = self
                .dict_hot_path_stats
                .seen_dict_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key);
            if is_first {
                self.dict_hot_path_stats
                    .cold_dictionary_builds
                    .fetch_add(1, Ordering::Relaxed);
            } else {
                self.dict_hot_path_stats
                    .warm_dictionary_builds
                    .fetch_add(1, Ordering::Relaxed);
                self.owner_profile[CacheKind::FlatDict.index()].record_rebuild();
            }
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            let _ = key;
            self.dict_hot_path_stats
                .cold_dictionary_builds
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records exact expanded payload and offset bytes written directly into
    /// final [`FlatDict`] buffers by front-coded decoding.
    pub fn record_direct_decode_bytes(&self, payload_bytes: usize, offset_bytes: usize) {
        self.dict_hot_path_stats
            .direct_decode_payload_bytes
            .fetch_add(
                u64::try_from(payload_bytes).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        self.dict_hot_path_stats
            .direct_decode_offset_bytes
            .fetch_add(
                u64::try_from(offset_bytes).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
    }

    /// Records one canonical `VarBinViewArray` staging copy materialized from
    /// a compressed front-coded leaf.
    pub fn record_staged_varbinview_copy(&self) {
        self.dict_hot_path_stats
            .staged_varbinview_copies
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one compact [`DictFingerprintTable`] build performed directly
    /// from front-coded bytes without expanding full string payloads.
    pub fn record_fingerprint_only_build(&self) {
        self.dict_hot_path_stats
            .fingerprint_only_builds
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one fallback from [`FlatDict`] caching to legacy `VarBinView`
    /// decoding.
    pub fn record_dict_fallback(&self) {
        self.dict_hot_path_stats
            .dict_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Records one O(N) front-coded dictionary prefix scan performed for
    /// payload size estimation.
    pub fn record_prefix_scan(&self) {
        self.dict_hot_path_stats
            .prefix_scans
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Returns a relaxed snapshot of hot-path dictionary telemetry counters.
    #[must_use]
    pub fn dict_hot_path_stats(&self) -> DictHotPathStatsSnapshot {
        DictHotPathStatsSnapshot {
            flat_dict_builds: self
                .dict_hot_path_stats
                .flat_dict_builds
                .load(Ordering::Relaxed),
            cold_dictionary_builds: self
                .dict_hot_path_stats
                .cold_dictionary_builds
                .load(Ordering::Relaxed),
            warm_dictionary_builds: self
                .dict_hot_path_stats
                .warm_dictionary_builds
                .load(Ordering::Relaxed),
            direct_decode_payload_bytes: self
                .dict_hot_path_stats
                .direct_decode_payload_bytes
                .load(Ordering::Relaxed),
            direct_decode_offset_bytes: self
                .dict_hot_path_stats
                .direct_decode_offset_bytes
                .load(Ordering::Relaxed),
            staged_varbinview_copies: self
                .dict_hot_path_stats
                .staged_varbinview_copies
                .load(Ordering::Relaxed),
            fingerprint_only_builds: self
                .dict_hot_path_stats
                .fingerprint_only_builds
                .load(Ordering::Relaxed),
            flat_dict_hits: self.stats[CacheKind::FlatDict.index()].snapshot().hits,
            dict_fallbacks: self
                .dict_hot_path_stats
                .dict_fallbacks
                .load(Ordering::Relaxed),
            prefix_scans: self
                .dict_hot_path_stats
                .prefix_scans
                .load(Ordering::Relaxed),
        }
    }

    /// Drops every cached entry across all entry classes.
    pub fn clear(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.dict_hot_path_stats
            .seen_dict_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let drained: Vec<UnifiedCacheValue> = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.ring.clear();
            state.clock_hand = 0;
            state.resident_bytes = 0;
            state.kind_resident_bytes = [0; CACHE_KIND_COUNT];
            state
                .entries
                .drain()
                .map(|(_, resident)| resident.value)
                .collect()
        };
        drop(drained);
        self.front_coded_fingerprints.clear();
    }

    /// Retires this cache for a retiring Oracle owner: fences admission,
    /// then empties it as [`Self::clear`] does. Never undone.
    ///
    /// The fence is set under the state write lock, and admission checks it
    /// under that lock, so a build still running when its Oracle retires
    /// either publishes before the clear drains it or returns uncached and
    /// releases its charge with its last borrower. The fingerprint store is
    /// fenced permanently the same way, so a fingerprint preparation that
    /// begins after retirement never publishes.
    pub fn retire(&self) {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retired = true;
        self.front_coded_fingerprints.retire();
        self.clear();
    }

    /// Retires the resident front-coded fingerprint tables and fingerprint
    /// runs of every dictionary `dead` selects, such as the slices of a
    /// retired object or every dead part a sweep finds, and fences their
    /// in-flight builds from publishing.
    pub fn retire_fingerprints_where(&self, dead: impl FnMut(&FlatDictKey) -> bool) {
        self.front_coded_fingerprints.retire_where(dead);
    }

    /// Returns this cache's ledger-governed cross-query store of
    /// 16-byte-per-code front-coded dictionary fingerprint tables.
    #[must_use]
    pub const fn front_coded_fingerprints(
        &self,
    ) -> &crate::storage::dictionary::cache::FrontCodedFingerprintsStore {
        &self.front_coded_fingerprints
    }

    /// Returns the number of resident front-coded fingerprint entries cached.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resident_fingerprint_count(&self) -> usize {
        self.front_coded_fingerprints.resident_count()
    }

    /// Installs a test-only [`TestFlightPause`] hook for `UnwrappedSegment`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_unwrapped_segment_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::UnwrappedSegment.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Installs a test-only [`TestFlightPause`] hook for `PreparedFileIndex`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_prepared_index_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::PreparedIndex.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Installs a test-only [`TestFlightPause`] hook for `FlatDict`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_flat_dict_pause(&self, hook: Option<Arc<TestFlightPause>>) {
        *self.flight_pause[CacheKind::FlatDict.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// Returns `(total_resident_bytes, total_in_flight_bytes)` across all
    /// entry classes for test assertions.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.resident_bytes, state.in_flight_bytes)
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted for
    /// `UnwrappedSegment` entries for test assertions.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unwrapped_segments_accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = CacheKind::UnwrappedSegment.index();
        (
            state.kind_resident_bytes[idx],
            state.kind_in_flight_bytes[idx],
        )
    }

    /// Returns `(resident_bytes, in_flight_bytes)` accounted for `FlatDict`
    /// entries for test assertions.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn flat_dicts_accounted_bytes(&self) -> (usize, usize) {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = CacheKind::FlatDict.index();
        (
            state.kind_resident_bytes[idx],
            state.kind_in_flight_bytes[idx],
        )
    }

    /// Overrides the `UnwrappedSegment` admission ceiling for targeted refusal
    /// tests (`None` restores the unified ceiling).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_unwrapped_segments_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::UnwrappedSegment.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Overrides the `PreparedFileIndex` admission ceiling for targeted refusal
    /// tests (`None` restores the unified ceiling).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_prepared_indexes_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::PreparedIndex.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }

    /// Overrides the `FlatDict` admission ceiling for targeted refusal tests
    /// (`None` restores the unified ceiling).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_flat_dicts_cap_for_test(&self, cap: Option<usize>) {
        self.kind_cap_override_bytes[CacheKind::FlatDict.index()]
            .store(cap.unwrap_or(usize::MAX), Ordering::Release);
    }
}
