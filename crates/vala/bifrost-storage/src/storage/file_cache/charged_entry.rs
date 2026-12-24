//! Borrower-pinned charged cache entries and lazy secondary table admission.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use tokio_util::sync::CancellationToken;
use vortex::array::ArrayRef as VortexArrayRef;

use super::clock_state::{
    CACHE_KIND_COUNT, CacheStats, MAX_POOL_EVICTION_ROUNDS, UnifiedCacheKey, UnifiedCacheState,
};
use super::flat_dict::{
    ColumnDict, FlatDict, FlatDictFp128Table, Fp128TableReservation, NullableFlatDict,
    build_flat_dict_fp128_vec, fp128_table_bytes,
};
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::single_flight::SingleFlightGate;

/// Monotonic entry identity counter so secondary table admission and rollback
/// always match the exact [`ChargedEntryCore`] instance rather than key alone.
static NEXT_CACHE_ENTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Lazily validated zero-copy `VarBinArray` views cached on a [`ChargedEntry`].
#[derive(Debug, Default)]
pub(super) struct FlatDictVarBinViews {
    /// Pre-validated non-nullable `VarBinArray` (`Utf8` or `Binary`).
    pub(super) non_nullable: OnceLock<VortexArrayRef>,
    /// Pre-validated nullable `VarBinArray` (`Utf8?` or `Binary?`).
    pub(super) nullable: OnceLock<VortexArrayRef>,
}

/// Shared handle allowing lazily-built secondary tables (such as `Fp128`) on a
/// cached [`ChargedEntry`] to charge [`ImmutableFileCache`]'s unified byte
/// ceiling, trigger CLOCK eviction when needed, and reserve from
/// [`OracleMetadataResources`] without creating any `Arc` reference cycle.
pub(super) struct SecondaryCacheOwner {
    /// Unified CLOCK cache state shared with [`ImmutableFileCache`].
    pub(super) state: Arc<RwLock<UnifiedCacheState>>,
    /// Single shared byte budget across all entry classes.
    pub(super) budget_bytes: usize,
    /// Shared Oracle memory pool issuer (strictly fallible `try_reserve_metadata`).
    pub(super) resources: Option<OracleMetadataResources>,
    /// Per-class telemetry counters shared with [`ImmutableFileCache`].
    pub(super) stats: Arc<[CacheStats; CACHE_KIND_COUNT]>,
    /// Optional test-only per-class capacity overrides shared with [`ImmutableFileCache`].
    #[cfg(any(test, feature = "test-support"))]
    pub(super) kind_cap_override_bytes: Arc<[std::sync::atomic::AtomicUsize; CACHE_KIND_COUNT]>,
}

impl std::fmt::Debug for SecondaryCacheOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecondaryCacheOwner")
            .field("budget_bytes", &self.budget_bytes)
            .finish_non_exhaustive()
    }
}

/// RAII rollback guard for secondary bytes added to a resident cache entry
/// before the secondary table finishes constructing.
struct SecondaryBytesGuard<'a> {
    /// Owning cache accounting handle.
    owner: &'a SecondaryCacheOwner,
    /// Resident entry key whose `retained_bytes` was incremented.
    key: UnifiedCacheKey,
    /// Unique monotonic identity of the resident entry that was charged.
    entry_id: u64,
    /// Bytes added to `resident_bytes` / `kind_resident_bytes` / `entry.retained_bytes`.
    added_bytes: usize,
    /// Whether the secondary table build succeeded and committed.
    committed: bool,
}

impl SecondaryBytesGuard<'_> {
    /// Marks the secondary byte addition permanently attached to the entry.
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for SecondaryBytesGuard<'_> {
    fn drop(&mut self) {
        if !self.committed && self.added_bytes > 0 {
            let mut state = self
                .owner
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(&self.key)
                && entry.entry_id == self.entry_id
            {
                let rollback = self.added_bytes.min(entry.retained_bytes);
                entry.retained_bytes = entry.retained_bytes.saturating_sub(rollback);
                state.resident_bytes = state.resident_bytes.saturating_sub(rollback);
                let kind_idx = self.key.kind().index();
                state.kind_resident_bytes[kind_idx] =
                    state.kind_resident_bytes[kind_idx].saturating_sub(rollback);
            }
        }
    }
}

impl SecondaryCacheOwner {
    /// Evicts cold entries other than `skip_key` via the CLOCK hand until at
    /// least `target_bytes` are reclaimed, dropping evicted values outside the
    /// write lock.
    fn evict_bytes_except(&self, skip_key: UnifiedCacheKey, target_bytes: usize) -> usize {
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
                let Some((kind, bytes, value)) = state.pop_coldest_except(skip_key) else {
                    break;
                };
                self.stats[kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                freed = freed.saturating_add(bytes);
                evicted_batch.push(value);
            }
        }
        drop(evicted_batch);
        freed
    }

    /// Enforces [`ImmutableFileCache`]'s unified ceiling and test per-kind cap
    /// for `secondary_bytes` under the state write lock, evicting cold entries
    /// other than `key` when needed, and returns the resident bytes added.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if eviction cannot free
    /// enough room within the unified budget or per-kind cap.
    fn reserve_secondary_budget(
        &self,
        key: UnifiedCacheKey,
        entry_id: u64,
        secondary_bytes: usize,
    ) -> DataFusionResult<usize> {
        let kind = key.kind();
        let kind_idx = kind.index();
        #[cfg(any(test, feature = "test-support"))]
        let kind_override = {
            let cap = self.kind_cap_override_bytes[kind_idx].load(Ordering::Acquire);
            (cap != usize::MAX).then_some(cap)
        };
        let mut evicted_batch = Vec::new();
        let added_bytes = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let is_resident = state
                .entries
                .get(&key)
                .is_some_and(|entry| entry.entry_id == entry_id);
            if !is_resident {
                return Ok(0);
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(cap) = kind_override {
                while state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(secondary_bytes)
                    > cap
                {
                    let Some((ev_kind, _, evicted)) = state.pop_coldest_of_kind_except(kind, key)
                    else {
                        break;
                    };
                    self.stats[ev_kind.index()]
                        .evictions
                        .fetch_add(1, Ordering::Relaxed);
                    evicted_batch.push(evicted);
                }
            }
            while state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(secondary_bytes)
                > self.budget_bytes
            {
                let Some((ev_kind, _, evicted)) = state.pop_coldest_except(key) else {
                    break;
                };
                self.stats[ev_kind.index()]
                    .evictions
                    .fetch_add(1, Ordering::Relaxed);
                evicted_batch.push(evicted);
            }

            let fits_total = state
                .resident_bytes
                .saturating_add(state.in_flight_bytes)
                .saturating_add(secondary_bytes)
                <= self.budget_bytes;
            #[cfg(any(test, feature = "test-support"))]
            let fits_kind = kind_override.is_none_or(|cap| {
                state.kind_resident_bytes[kind_idx]
                    .saturating_add(state.kind_in_flight_bytes[kind_idx])
                    .saturating_add(secondary_bytes)
                    <= cap
            });
            #[cfg(not(any(test, feature = "test-support")))]
            let fits_kind = true;

            if !fits_total || !fits_kind {
                drop(state);
                drop(evicted_batch);
                self.stats[kind_idx]
                    .refusals
                    .fetch_add(1, Ordering::Relaxed);
                return Err(DataFusionError::ResourcesExhausted(format!(
                    "dictionary fp128 cache ceiling refused ({secondary_bytes} bytes)"
                )));
            }
            if let Some(entry) = state.entries.get_mut(&key)
                && entry.entry_id == entry_id
            {
                entry.retained_bytes = entry.retained_bytes.saturating_add(secondary_bytes);
                state.resident_bytes = state.resident_bytes.saturating_add(secondary_bytes);
                state.kind_resident_bytes[kind_idx] =
                    state.kind_resident_bytes[kind_idx].saturating_add(secondary_bytes);
                secondary_bytes
            } else {
                0
            }
        };
        drop(evicted_batch);
        Ok(added_bytes)
    }

    /// Acquires a [`MetadataReservation`] for `secondary_bytes` when metadata
    /// resources are attached, retrying with CLOCK eviction on pool pressure.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool reservation
    /// remains refused after bounded eviction rounds.
    fn reserve_secondary_metadata(
        &self,
        key: UnifiedCacheKey,
        secondary_bytes: usize,
    ) -> DataFusionResult<Option<MetadataReservation>> {
        let Some(res) = &self.resources else {
            return Ok(None);
        };
        if let Ok(r) = res.try_reserve_metadata(secondary_bytes) {
            return Ok(Some(r));
        }
        for _ in 0..MAX_POOL_EVICTION_ROUNDS {
            if self.evict_bytes_except(key, secondary_bytes) == 0 {
                break;
            }
            if let Ok(r) = res.try_reserve_metadata(secondary_bytes) {
                return Ok(Some(r));
            }
        }
        self.stats[key.kind().index()]
            .refusals
            .fetch_add(1, Ordering::Relaxed);
        Err(DataFusionError::ResourcesExhausted(format!(
            "dictionary fp128 metadata reservation refused ({secondary_bytes} bytes)"
        )))
    }

    /// Admits `secondary_bytes` for a secondary table attached to `key`:
    /// enforces the unified `budget_bytes` (and any test per-kind override)
    /// with CLOCK eviction, increments resident weight when `key` is still
    /// resident, and acquires a [`MetadataReservation`] (retrying with CLOCK
    /// eviction on pool pressure).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the cache ceiling or
    /// metadata pool cannot cover `secondary_bytes`, leaving cache weight and
    /// pool reservations unchanged.
    fn admit_secondary_bytes(
        &self,
        key: UnifiedCacheKey,
        entry_id: u64,
        secondary_bytes: usize,
    ) -> DataFusionResult<(Option<MetadataReservation>, SecondaryBytesGuard<'_>)> {
        let kind_idx = key.kind().index();
        #[cfg(any(test, feature = "test-support"))]
        let exceeds_kind = {
            let cap = self.kind_cap_override_bytes[kind_idx].load(Ordering::Acquire);
            cap != usize::MAX && (cap == 0 || secondary_bytes > cap)
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let exceeds_kind = false;

        if self.budget_bytes == 0 || secondary_bytes > self.budget_bytes || exceeds_kind {
            self.stats[kind_idx]
                .refusals
                .fetch_add(1, Ordering::Relaxed);
            return Err(DataFusionError::ResourcesExhausted(format!(
                "dictionary fp128 cache ceiling refused ({secondary_bytes} bytes > {} budget)",
                self.budget_bytes
            )));
        }

        let added_bytes = self.reserve_secondary_budget(key, entry_id, secondary_bytes)?;
        let guard = SecondaryBytesGuard {
            owner: self,
            key,
            entry_id,
            added_bytes,
            committed: false,
        };
        let reservation = match self.reserve_secondary_metadata(key, secondary_bytes) {
            Ok(reservation) => reservation,
            Err(err) => {
                drop(guard);
                return Err(err);
            }
        };
        Ok((reservation, guard))
    }
}

/// Mutable single-flight coordination state inside [`LazyFp128Slot`].
#[derive(Default)]
struct Fp128SlotState {
    /// Populated cached `Fp128` table (which owns its own reservation inside
    /// the `Arc`).
    cached: Option<Arc<FlatDictFp128Table>>,
    /// Active single-flight leader gate while the table is being built.
    in_flight: Option<Arc<SingleFlightGate>>,
}

/// Drop guard clearing [`Fp128SlotState::in_flight`] and waking all waiting
/// followers even if the leader errors, cancels, or panics.
struct Fp128SlotFlightGuard<'a> {
    /// Owning slot mutex.
    state: &'a std::sync::Mutex<Fp128SlotState>,
    /// Completion gate signalled on drop.
    gate: Arc<SingleFlightGate>,
}

impl Drop for Fp128SlotFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_flight = None;
        }
        self.gate.resolve(());
    }
}

/// Lazily initialized, single-flight, memory-governed `Fp128` table slot owned
/// by a [`ChargedEntryCore`].
///
/// Warm hits read [`Self::ready`] lock-free with a single `Arc::clone`; cold
/// misses coalesce concurrent workers onto one leader without holding any lock
/// across CPU hashing, admit exact bytes against [`ImmutableFileCache`]'s
/// unified ceiling + CLOCK eviction and [`OracleMetadataResources`] before
/// allocating, and couple the [`MetadataReservation`] directly inside the
/// returned `Arc<FlatDictFp128Table>` so no caller can ever outlive its
/// reservation.
#[derive(Default)]
struct LazyFp128Slot {
    /// Lock-free warm-hit cache once populated.
    ready: OnceLock<Arc<FlatDictFp128Table>>,
    /// Single-flight leader state.
    state: std::sync::Mutex<Fp128SlotState>,
}

impl std::fmt::Debug for LazyFp128Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyFp128Slot")
            .field("initialized", &self.ready.get().is_some())
            .field("cached_bytes", &self.cached_bytes())
            .finish_non_exhaustive()
    }
}

impl LazyFp128Slot {
    /// Returns the cached [`FlatDictFp128Table`] for `flat`, building and
    /// charging it once under single-flight coordination on first access.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot
    /// mutex is poisoned.
    fn get_or_init(
        &self,
        flat: &FlatDict,
        cache_owner: Option<&Weak<SecondaryCacheOwner>>,
        cache_key: Option<UnifiedCacheKey>,
        entry_id: u64,
        resources: Option<&OracleMetadataResources>,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        if let Some(fps) = self.ready.get() {
            return Ok(Arc::clone(fps));
        }
        loop {
            /// Single-flight coordination role for lazy `Fp128` table
            /// construction on one cache entry.
            enum FlightRole {
                /// Table is already initialized and ready for immediate reuse.
                Hit(Arc<FlatDictFp128Table>),
                /// Another thread is building the table; wait on its gate.
                Wait(Arc<SingleFlightGate>),
                /// This thread leads the build and resolves the gate on drop.
                Lead(Arc<SingleFlightGate>),
            }
            let role = {
                let mut guard = self.state.lock().map_err(|_| {
                    DataFusionError::Execution("FlatDict Fp128 slot lock poisoned".to_owned())
                })?;
                if let Some(existing) = &guard.cached {
                    FlightRole::Hit(Arc::clone(existing))
                } else if let Some(existing_gate) = &guard.in_flight {
                    FlightRole::Wait(Arc::clone(existing_gate))
                } else {
                    if cancellation.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        ));
                    }
                    let gate = Arc::new(SingleFlightGate::new());
                    guard.in_flight = Some(Arc::clone(&gate));
                    FlightRole::Lead(gate)
                }
            };
            match role {
                FlightRole::Hit(fps) => return Ok(fps),
                FlightRole::Wait(gate) => {
                    gate.wait(cancellation).map_err(|_| {
                        DataFusionError::Execution(
                            "dictionary fp128 computation cancelled".to_owned(),
                        )
                    })?;
                }
                FlightRole::Lead(gate) => {
                    let _guard = Fp128SlotFlightGuard {
                        state: &self.state,
                        gate,
                    };
                    let fp_bytes = fp128_table_bytes(flat.len())?;
                    let upgraded_owner = cache_owner.and_then(Weak::upgrade);
                    let (reservation, secondary_guard) = if let (Some(owner), Some(key)) =
                        (upgraded_owner.as_ref(), cache_key)
                    {
                        let (res, guard) = owner.admit_secondary_bytes(key, entry_id, fp_bytes)?;
                        (res, Some(guard))
                    } else {
                        let res = match resources {
                                Some(r) => Some(r.try_reserve_metadata(fp_bytes).map_err(
                                    |err| {
                                        DataFusionError::ResourcesExhausted(format!(
                                            "dictionary fp128 metadata reservation refused ({fp_bytes} bytes): {err}"
                                        ))
                                    },
                                )?),
                                None => None,
                            };
                        (res, None)
                    };
                    let fps_vec = build_flat_dict_fp128_vec(flat, cancellation)?;
                    let table = Arc::new(FlatDictFp128Table {
                        fps: fps_vec,
                        charged_bytes: fp_bytes,
                        _reservation: match reservation {
                            Some(res) => Fp128TableReservation::Metadata { _reservation: res },
                            None => Fp128TableReservation::None,
                        },
                    });
                    let mut guard = self.state.lock().map_err(|_| {
                        DataFusionError::Execution("FlatDict Fp128 slot lock poisoned".to_owned())
                    })?;
                    if let Some(existing) = &guard.cached {
                        return Ok(Arc::clone(existing));
                    }
                    let _ = self.ready.set(Arc::clone(&table));
                    guard.cached = Some(Arc::clone(&table));
                    if let Some(sec_guard) = secondary_guard {
                        sec_guard.commit();
                    }
                    return Ok(table);
                }
            }
        }
    }

    /// Returns the heap bytes currently retained by the initialized `Fp128`
    /// table (`0` before first access).
    #[inline]
    #[must_use]
    fn cached_bytes(&self) -> usize {
        self.ready.get().map_or(0, |table| table.charged_bytes())
    }
}

/// Immutable payload and borrower-held [`MetadataReservation`] shared between
/// a [`ChargedEntry`] and any zero-copy cached views derived from it.
#[derive(Debug)]
pub(super) struct ChargedEntryCore<V> {
    /// Immutable cached value.
    pub(super) value: V,
    /// Exact bytes charged to the cache budget and memory reservation.
    retained_bytes: usize,
    /// Pool reservation released only when the final `Arc` drops.
    reservation: Option<MetadataReservation>,
    /// Shared Oracle metadata-memory issuer fallback when `cache_owner` is dropped.
    pub(super) resources: Option<OracleMetadataResources>,
    /// Weak reference back to the owning [`ImmutableFileCache`] accounting
    /// handle so lazily-built secondary tables charge the cache ceiling and
    /// trigger CLOCK eviction without forming a reference cycle.
    cache_owner: Option<Weak<SecondaryCacheOwner>>,
    /// Cache key of this entry in the owning [`ImmutableFileCache`].
    cache_key: Option<UnifiedCacheKey>,
    /// Unique monotonic identity of this cache entry instance.
    entry_id: u64,
    /// Lazily computed per-entry 64-bit hashes for [`FlatDict`] entries,
    /// shared across all borrowers and zero-copy leaf views.
    entry_hashes: OnceLock<Box<[u64]>>,
    /// Lazily computed, single-flight, memory-governed per-entry keyed 128-bit
    /// fingerprint table for [`FlatDict`] and [`NullableFlatDict`] entries,
    /// shared across queries until this entry is evicted or cleared.
    entry_fp128: LazyFp128Slot,
}

/// Cached payload coupled with its borrower-held [`MetadataReservation`].
///
/// Evicting an entry from the cache drops only the cache's `Arc`; the
/// underlying [`MetadataReservation`] remains charged to the Oracle memory
/// root until every active borrower (including any zero-copy `VarBinArray` or
/// Arrow buffer view) drops its handle.
#[derive(Debug)]
pub struct ChargedEntry<V> {
    /// Shared immutable value and pool reservation.
    pub(super) core: Arc<ChargedEntryCore<V>>,
    /// Lazily populated zero-copy validated `VarBinArray` views for
    /// [`FlatDict`] entries.
    ///
    /// Views hold a leaf `Arc<ChargedEntry<V>>` with an empty `flat_dict_views`
    /// pointing to `core`, forming a strict DAG with zero reference cycles.
    pub(super) flat_dict_views: FlatDictVarBinViews,
}

impl<V> ChargedEntry<V> {
    /// Creates a new [`ChargedEntry`] owning `value`, its optional
    /// [`MetadataReservation`], its optional [`OracleMetadataResources`]
    /// issuer, and a weak handle to its owning cache for secondary table
    /// accounting.
    pub(super) fn new(
        value: V,
        retained_bytes: usize,
        reservation: Option<MetadataReservation>,
        resources: Option<OracleMetadataResources>,
        cache_owner: Option<Weak<SecondaryCacheOwner>>,
        cache_key: Option<UnifiedCacheKey>,
    ) -> Self {
        Self {
            core: Arc::new(ChargedEntryCore {
                value,
                retained_bytes,
                reservation,
                resources,
                cache_owner,
                cache_key,
                entry_id: NEXT_CACHE_ENTRY_ID.fetch_add(1, Ordering::Relaxed),
                entry_hashes: OnceLock::new(),
                entry_fp128: LazyFp128Slot::default(),
            }),
            flat_dict_views: FlatDictVarBinViews::default(),
        }
    }

    /// Returns a shared reference to the cached payload.
    #[must_use]
    pub fn value(&self) -> &V {
        &self.core.value
    }

    /// Returns the retained byte charge owned by this entry.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.core.retained_bytes
    }

    /// Returns the unique monotonic identity of this cache entry instance.
    #[must_use]
    pub(super) fn entry_id(&self) -> u64 {
        self.core.entry_id
    }

    /// Returns whether this entry holds an active pool reservation.
    #[must_use]
    pub fn is_reserved(&self) -> bool {
        self.core.reservation.is_some()
    }
}

impl ChargedEntry<FlatDict> {
    /// Returns the lazily computed per-entry 64-bit hashes for this cached
    /// [`FlatDict`], initializing them once per cache entry using
    /// [`FlatDict::compute_entry_hashes`].
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> &[u64] {
        self.core
            .entry_hashes
            .get_or_init(|| self.core.value.compute_entry_hashes())
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_hashes`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_hashes_bytes(&self) -> usize {
        self.core
            .entry_hashes
            .get()
            .map_or(0, |h| h.len().saturating_mul(size_of::<u64>()))
    }

    /// Returns the lazily cached, single-flight, memory-governed per-entry
    /// keyed 128-bit fingerprint table (`Arc<FlatDictFp128Table>`) for this
    /// [`FlatDict`], charging [`ImmutableFileCache`] (unified ceiling + CLOCK
    /// eviction) and [`OracleMetadataResources`] once on first access and
    /// reusing the table across queries until eviction or clear.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot lock
    /// is poisoned.
    #[inline]
    pub fn entry_fp128(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        self.core.entry_fp128.get_or_init(
            &self.core.value,
            self.core.cache_owner.as_ref(),
            self.core.cache_key,
            self.core.entry_id,
            self.core.resources.as_ref(),
            cancellation,
        )
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_fp128`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        self.core.entry_fp128.cached_bytes()
    }
}

impl ChargedEntry<ColumnDict> {
    /// Returns the single-flight, memory-governed keyed 128-bit fingerprint of
    /// every distinct value of this [`ColumnDict`], hashed on first access and
    /// reused until the entry is evicted or cleared.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot lock
    /// is poisoned.
    #[inline]
    pub fn entry_fp128(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        self.core.entry_fp128.get_or_init(
            &self.core.value.flat,
            self.core.cache_owner.as_ref(),
            self.core.cache_key,
            self.core.entry_id,
            self.core.resources.as_ref(),
            cancellation,
        )
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_fp128`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        self.core.entry_fp128.cached_bytes()
    }
}

impl ChargedEntry<NullableFlatDict> {
    /// Returns the lazily computed per-entry 64-bit hashes for this cached
    /// [`NullableFlatDict`], initializing them once per cache entry using
    /// [`NullableFlatDict::compute_entry_hashes`] (storing `STR_NULL_HASH` for
    /// NULL entries without dereferencing payload bytes).
    #[inline]
    #[must_use]
    pub fn entry_hashes(&self) -> &[u64] {
        self.core
            .entry_hashes
            .get_or_init(|| self.core.value.compute_entry_hashes())
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_hashes`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_hashes_bytes(&self) -> usize {
        self.core
            .entry_hashes
            .get()
            .map_or(0, |h| h.len().saturating_mul(size_of::<u64>()))
    }

    /// Returns the lazily cached, single-flight, memory-governed per-entry
    /// keyed 128-bit fingerprint table (`Arc<FlatDictFp128Table>`) for this
    /// [`NullableFlatDict`], charging [`ImmutableFileCache`] (unified ceiling
    /// and CLOCK eviction) and [`OracleMetadataResources`] once on first access
    /// and reusing the table across queries until eviction or clear.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if cache ceiling,
    /// metadata reservation, or `try_reserve_exact` fails, or
    /// [`DataFusionError::Execution`] if `cancellation` fires or the slot lock
    /// is poisoned.
    #[inline]
    pub fn entry_fp128(
        &self,
        cancellation: Option<&CancellationToken>,
    ) -> DataFusionResult<Arc<FlatDictFp128Table>> {
        self.core.entry_fp128.get_or_init(
            &self.core.value.flat,
            self.core.cache_owner.as_ref(),
            self.core.cache_key,
            self.core.entry_id,
            self.core.resources.as_ref(),
            cancellation,
        )
    }

    /// Returns the heap bytes currently retained by the initialized
    /// [`Self::entry_fp128`] table (`0` before first access).
    #[inline]
    #[must_use]
    pub fn entry_fp128_bytes(&self) -> usize {
        self.core.entry_fp128.cached_bytes()
    }
}
