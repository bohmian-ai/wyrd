//! Unified CLOCK cache state, single-flight guards, outcomes, and telemetry counters.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Condvar, Mutex};

#[cfg(any(test, feature = "test-support"))]
use tokio::sync::Notify;

use super::charged_entry::ChargedEntry;
use super::entries::{
    FieldMetadataKey, PreparedColumnGranules, PreparedColumnKey, PreparedFileIndex,
    PreparedIndexKey, RetainedBytes, UnwrappedSegment, UnwrappedSegmentKey,
};
use super::flat_dict::{ColumnDict, ColumnDictKey, FlatDict, FlatDictKey, NullableFlatDict};
use crate::resources::MetadataReservation;
use crate::storage::single_flight::SingleFlightGate;

/// Maximum eviction rounds attempted when retrying `MemoryPool::try_reserve_metadata`
/// against an exhausted shared pool.
pub(super) const MAX_POOL_EVICTION_ROUNDS: usize = 4;

/// Number of logical entry classes tracked in [`ImmutableFileCache`].
pub(super) const CACHE_KIND_COUNT: usize = 3;

/// Outcome of a single-flight cache lookup/admission.
#[derive(Debug)]
pub enum CacheOutcome<V> {
    /// Served from cache (hit or newly admitted under pool reservation).
    Cached(Arc<ChargedEntry<V>>),
    /// Pool or budget refused reservation; caller runs with uncached payload.
    Uncached(V),
}

impl<V> CacheOutcome<V> {
    /// Returns a reference to the underlying value regardless of admission.
    #[must_use]
    pub fn value(&self) -> &V {
        match self {
            Self::Cached(entry) => entry.value(),
            Self::Uncached(value) => value,
        }
    }

    /// Returns `true` when the value was served from or admitted to the cache.
    #[must_use]
    pub const fn is_cached(&self) -> bool {
        matches!(self, Self::Cached(_))
    }
}

/// Outcome of a pre-allocation cache lookup or admission that returns
/// [`Self::Refused`] **before** invoking its own `build` when cache admission is
/// denied.
///
/// Consumers with an execution `MemoryPool` (such as Layer-1 segment unwrap
/// and front-coded dictionary expansion) reserve execution memory on
/// [`Self::Refused`] prior to running any codec or expansion allocation.
#[derive(Debug)]
pub enum CacheAdmissionOutcome<V> {
    /// Served from cache (hit or newly admitted under pool reservation).
    Cached(Arc<ChargedEntry<V>>),
    /// Built after pre-allocation admission, then refused during post-build
    /// size reconciliation; caller must account `V` against its execution pool.
    Uncached(V),
    /// Unified cache budget or shared metadata pool refused admission
    /// **before** this caller's `build` ran, or refused what a leader built
    /// while this caller waited; caller must obtain execution admission before
    /// running any allocation.
    Refused,
}

/// Counters tracking cache hits, misses, coalesced single-flight waits,
/// evictions, and pool refusals.
#[derive(Debug, Default)]
pub struct CacheStats {
    /// Direct cache hits.
    pub(super) hits: AtomicU64,
    /// Leader misses that executed the builder.
    pub(super) misses: AtomicU64,
    /// Concurrent misses coalesced onto an in-flight leader.
    pub(super) coalesced: AtomicU64,
    /// Entries evicted by CLOCK pressure or explicit `evict_bytes`.
    pub(super) evictions: AtomicU64,
    /// Admissions refused by budget or `MemoryPool::try_grow` (fell back uncached).
    pub(super) refusals: AtomicU64,
}

/// Point-in-time snapshot of [`CacheStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStatsSnapshot {
    /// Direct cache hits.
    pub hits: u64,
    /// Leader misses that executed the builder.
    pub misses: u64,
    /// Concurrent misses coalesced onto an in-flight leader.
    pub coalesced: u64,
    /// Entries evicted by CLOCK pressure or explicit `evict_bytes`.
    pub evictions: u64,
    /// Admissions refused by budget or `MemoryPool::try_grow` (fell back uncached).
    pub refusals: u64,
}

impl CacheStats {
    /// Returns a relaxed snapshot of all counters.
    #[must_use]
    pub fn snapshot(&self) -> CacheStatsSnapshot {
        CacheStatsSnapshot {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            coalesced: self.coalesced.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            refusals: self.refusals.load(Ordering::Relaxed),
        }
    }
}

/// Lightweight atomic counters tracking hot-path dictionary build, fallback,
/// direct-decode byte, staging, fingerprint-only, and prefix-scan activity on
/// [`ImmutableFileCache`].
#[derive(Debug, Default)]
pub(super) struct DictHotPathStats {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    pub(super) flat_dict_builds: AtomicU64,
    /// Total cold dictionary builds executed on cache misses.
    pub(super) cold_dictionary_builds: AtomicU64,
    /// Total unexpected warm dictionary rebuilds for already-resident identities.
    pub(super) warm_dictionary_builds: AtomicU64,
    /// Cumulative expanded payload bytes written directly by single-pass
    /// front-coded decoding into final [`FlatDict::bytes`] buffers.
    pub(super) direct_decode_payload_bytes: AtomicU64,
    /// Cumulative offset bytes (`(entries + 1) * size_of::<u32>()`) written
    /// directly by front-coded decoding into final [`FlatDict::offsets`] buffers.
    pub(super) direct_decode_offset_bytes: AtomicU64,
    /// Total canonical `VarBinViewArray` staging copies materialized for
    /// compressed front-coded leaves.
    pub(super) staged_varbinview_copies: AtomicU64,
    /// Total compact [`DictFingerprintTable`] builds performed directly from
    /// front-coded bytes without expanding full string payloads.
    pub(super) fingerprint_only_builds: AtomicU64,
    /// Total fallbacks to legacy `VarBinView` decoding.
    pub(super) dict_fallbacks: AtomicU64,
    /// Total front-coded dictionary prefix scans performed for payload estimation.
    pub(super) prefix_scans: AtomicU64,
    /// Distinct [`FlatDictKey`] identities previously built in this cache
    /// (test-only so production retains zero unbounded telemetry state).
    #[cfg(any(test, feature = "test-support"))]
    pub(super) seen_dict_keys: std::sync::Mutex<std::collections::HashSet<FlatDictKey>>,
}

/// Point-in-time snapshot of hot-path dictionary telemetry on
/// [`ImmutableFileCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DictHotPathStatsSnapshot {
    /// Total [`FlatDict`] constructions executed (front-coded or `VarBinView`).
    pub flat_dict_builds: u64,
    /// Total cold dictionary builds executed on cache misses.
    pub cold_dictionary_builds: u64,
    /// Total unexpected warm dictionary rebuilds for already-resident identities.
    pub warm_dictionary_builds: u64,
    /// Cumulative expanded payload bytes written directly by front-coded
    /// decoding into final [`FlatDict::bytes`] buffers.
    pub direct_decode_payload_bytes: u64,
    /// Cumulative offset bytes (`(entries + 1) * size_of::<u32>()`) written
    /// directly by front-coded decoding into final [`FlatDict::offsets`] buffers.
    pub direct_decode_offset_bytes: u64,
    /// Total canonical `VarBinViewArray` staging copies materialized for
    /// compressed front-coded leaves.
    pub staged_varbinview_copies: u64,
    /// Total compact [`DictFingerprintTable`] builds performed directly from
    /// front-coded bytes without expanding full string payloads.
    pub fingerprint_only_builds: u64,
    /// Total [`FlatDict`] cache hits served from the unified cache.
    pub flat_dict_hits: u64,
    /// Total fallbacks to legacy `VarBinView` decoding (NULLs, `>4 GiB`, or
    /// missing `SegmentIdentity`).
    pub dict_fallbacks: u64,
    /// Total O(N) front-coded dictionary prefix scans performed for payload
    /// estimation.
    pub prefix_scans: u64,
}

/// Error returned by a cancellation-aware [`ImmutableFileCache`] lookup/admission.
#[derive(Debug, PartialEq, Eq)]
pub enum CacheAdmissionError<E> {
    /// The caller's [`CancellationToken`] fired before the single-flight leader
    /// settled or before the builder ran.
    Cancelled,
    /// The leader builder returned an error.
    Build(E),
}

/// Discriminant identifying which logical entry class a [`UnifiedCacheKey`]
/// or [`UnifiedCacheValue`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(super) enum CacheKind {
    /// Layer-1 post-Zstd-unwrap logically-encoded Vortex segment.
    UnwrappedSegment = 0,
    /// Per-file facts, one field's granule statistics, or an in-flight
    /// metadata segment read.
    PreparedIndex = 1,
    /// Contiguous decoded string/binary dictionary slice, or the whole-column
    /// table of a column stored without one.
    FlatDict = 2,
}

impl CacheKind {
    /// Returns the `[0..CACHE_KIND_COUNT)` stats/accounting array index for this entry class.
    pub(super) const fn index(self) -> usize {
        self as usize
    }
}

/// Unified tenant-scoped key across all immutable-file entry classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum UnifiedCacheKey {
    /// Layer-1 unwrapped segment key.
    UnwrappedSegment(UnwrappedSegmentKey),
    /// Per-file facts key.
    PreparedIndex(PreparedIndexKey),
    /// One field's granule statistics key.
    PreparedColumn(PreparedColumnKey),
    /// One metadata segment read, only ever in flight: the segment's bytes
    /// belong to the range cache.
    FieldMetadata(FieldMetadataKey),
    /// Contiguous flat dictionary key.
    FlatDict(FlatDictKey),
    /// Whole-column code table key.
    ColumnDict(ColumnDictKey),
}

impl UnifiedCacheKey {
    /// Returns the [`CacheKind`] of this key.
    pub(super) const fn kind(self) -> CacheKind {
        match self {
            Self::UnwrappedSegment(_) => CacheKind::UnwrappedSegment,
            Self::PreparedIndex(_) | Self::PreparedColumn(_) | Self::FieldMetadata(_) => {
                CacheKind::PreparedIndex
            }
            Self::FlatDict(_) | Self::ColumnDict(_) => CacheKind::FlatDict,
        }
    }
}

/// Unified type-safe resident value stored inside [`ImmutableFileCache`].
#[derive(Debug, Clone)]
pub(super) enum UnifiedCacheValue {
    /// Layer-1 unwrapped segment entry.
    UnwrappedSegment(Arc<ChargedEntry<UnwrappedSegment>>),
    /// Per-file facts entry.
    PreparedIndex(Arc<ChargedEntry<PreparedFileIndex>>),
    /// One field's granule statistics entry.
    PreparedColumn(Arc<ChargedEntry<PreparedColumnGranules>>),
    /// Bytes of one metadata segment, handed to the followers of its read and
    /// never resident here.
    FieldMetadata(vortex::buffer::ByteBuffer),
    /// Contiguous all-valid flat dictionary entry.
    FlatDict(Arc<ChargedEntry<FlatDict>>),
    /// Contiguous nullable flat dictionary entry with validity bitmask.
    NullableFlatDict(Arc<ChargedEntry<NullableFlatDict>>),
    /// Whole-column code table entry.
    ColumnDict(Arc<ChargedEntry<ColumnDict>>),
}

/// Internal trait mapping each strongly-typed cached value to its
/// [`UnifiedCacheKey`] and [`UnifiedCacheValue`] variants.
pub(super) trait CacheEntryValue: RetainedBytes + Sized {
    /// Strongly-typed key for this value class.
    type Key: Copy + Eq + Hash;
    /// Logical entry class discriminant.
    const KIND: CacheKind;

    /// Wraps a typed key into [`UnifiedCacheKey`].
    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey;

    /// Wraps a charged entry into [`UnifiedCacheValue`].
    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue;

    /// Extracts a typed charged entry from [`UnifiedCacheValue`].
    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>>;
}

impl CacheEntryValue for UnwrappedSegment {
    type Key = UnwrappedSegmentKey;
    const KIND: CacheKind = CacheKind::UnwrappedSegment;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::UnwrappedSegment(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::UnwrappedSegment(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::UnwrappedSegment(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for PreparedFileIndex {
    type Key = PreparedIndexKey;
    const KIND: CacheKind = CacheKind::PreparedIndex;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::PreparedIndex(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::PreparedIndex(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::PreparedIndex(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for PreparedColumnGranules {
    type Key = PreparedColumnKey;
    const KIND: CacheKind = CacheKind::PreparedIndex;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::PreparedColumn(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::PreparedColumn(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::PreparedColumn(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for FlatDict {
    type Key = FlatDictKey;
    const KIND: CacheKind = CacheKind::FlatDict;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::FlatDict(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::FlatDict(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::FlatDict(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for NullableFlatDict {
    type Key = FlatDictKey;
    const KIND: CacheKind = CacheKind::FlatDict;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::FlatDict(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::NullableFlatDict(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::NullableFlatDict(entry) => Some(entry),
            _ => None,
        }
    }
}

impl CacheEntryValue for ColumnDict {
    type Key = ColumnDictKey;
    const KIND: CacheKind = CacheKind::FlatDict;

    fn into_unified_key(key: Self::Key) -> UnifiedCacheKey {
        UnifiedCacheKey::ColumnDict(key)
    }

    fn into_unified_value(entry: Arc<ChargedEntry<Self>>) -> UnifiedCacheValue {
        UnifiedCacheValue::ColumnDict(entry)
    }

    fn from_unified_value(value: UnifiedCacheValue) -> Option<Arc<ChargedEntry<Self>>> {
        match value {
            UnifiedCacheValue::ColumnDict(entry) => Some(entry),
            _ => None,
        }
    }
}

/// How a single-flight leader ended, as its followers see it.
#[derive(Clone)]
pub(super) enum FlightEnd {
    /// The leader finished with a value every follower shares.
    Shared(UnifiedCacheValue),
    /// The leader built a value the cache then refused to keep, so building it
    /// again would be refused again.
    Refused,
    /// The leader aborted, failed, or was refused before building.
    Abandoned,
}

/// Shared synchronization slot for single-flight coalescing of one key.
pub(super) type InFlightSlot = SingleFlightGate<FlightEnd>;

/// RAII drop guard ensuring an in-flight key and its reserved `in_flight_bytes`
/// are always removed from the unified cache and waiters are always woken, even
/// if the leader returns `Err`, is cancelled, or panics.
pub(super) struct InFlightGuard<'a> {
    /// Unified cache state lock.
    pub(super) state: &'a RwLock<UnifiedCacheState>,
    /// Key owned by this single-flight leader.
    pub(super) key: UnifiedCacheKey,
    /// Shared synchronization slot for followers.
    pub(super) slot: Arc<InFlightSlot>,
    /// Pre-build byte reservation currently counted in `in_flight_bytes`.
    pub(super) reserved_in_flight_bytes: usize,
    /// What followers learn when this guard drops.
    pub(super) end: FlightEnd,
}

impl InFlightGuard<'_> {
    /// Releases any `reserved_in_flight_bytes` back to the cache immediately.
    pub(super) fn release_in_flight_bytes(&mut self) {
        if self.reserved_in_flight_bytes > 0 {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let kind_idx = self.key.kind().index();
            state.in_flight_bytes = state
                .in_flight_bytes
                .saturating_sub(self.reserved_in_flight_bytes);
            state.kind_in_flight_bytes[kind_idx] =
                state.kind_in_flight_bytes[kind_idx].saturating_sub(self.reserved_in_flight_bytes);
            self.reserved_in_flight_bytes = 0;
        }
    }

    /// Ends the flight, clearing `in_flight`, releasing any remaining
    /// `reserved_in_flight_bytes`, and handing `end` to every follower.
    pub(super) fn settle(mut self, end: FlightEnd) {
        self.end = end;
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.in_flight.remove(&self.key);
            if self.reserved_in_flight_bytes > 0 {
                let kind_idx = self.key.kind().index();
                state.in_flight_bytes = state
                    .in_flight_bytes
                    .saturating_sub(self.reserved_in_flight_bytes);
                state.kind_in_flight_bytes[kind_idx] = state.kind_in_flight_bytes[kind_idx]
                    .saturating_sub(self.reserved_in_flight_bytes);
                self.reserved_in_flight_bytes = 0;
            }
        }
        self.slot
            .resolve(std::mem::replace(&mut self.end, FlightEnd::Abandoned));
    }
}

/// One resident entry in the unified CLOCK cache.
pub(super) struct UnifiedResidentEntry {
    /// Typed `Arc<ChargedEntry<T>>` payload.
    pub(super) value: UnifiedCacheValue,
    /// Unique monotonic identity of the resident [`ChargedEntryCore`] instance.
    pub(super) entry_id: u64,
    /// Exact retained byte charge accounted in `resident_bytes`.
    pub(super) retained_bytes: usize,
    /// CLOCK second-chance reference bit set atomically on shared-read hits.
    pub(super) referenced: AtomicBool,
    /// Current index in [`UnifiedCacheState::ring`] for O(1) swap-remove.
    pub(super) ring_index: usize,
}

/// Mutable state of the unified single-budget CLOCK cache.
#[derive(Default)]
pub(super) struct UnifiedCacheState {
    /// Resident entries across all classes, keyed by tenant-scoped key.
    pub(super) entries: HashMap<UnifiedCacheKey, UnifiedResidentEntry>,
    /// Compact CLOCK ring of resident keys (`ring.len() == entries.len()`).
    pub(super) ring: Vec<UnifiedCacheKey>,
    /// Current CLOCK hand cursor into `ring`.
    pub(super) clock_hand: usize,
    /// Total resident bytes across all entry classes.
    pub(super) resident_bytes: usize,
    /// Total bytes reserved by active single-flight leaders across all classes.
    pub(super) in_flight_bytes: usize,
    /// Per-kind resident bytes (`[segments, indexes, flat_dicts, filters, conditions]`).
    pub(super) kind_resident_bytes: [usize; CACHE_KIND_COUNT],
    /// Per-kind in-flight bytes (`[segments, indexes, flat_dicts, filters, conditions]`).
    pub(super) kind_in_flight_bytes: [usize; CACHE_KIND_COUNT],
    /// Active single-flight computations keyed by [`UnifiedCacheKey`].
    pub(super) in_flight: HashMap<UnifiedCacheKey, Arc<InFlightSlot>>,
    /// Set once by `ImmutableFileCache::retire`; admission checks it under
    /// the write lock, so a build that outlives retirement returns uncached.
    pub(super) retired: bool,
}

impl UnifiedCacheState {
    /// Removes the entry at `ring_idx` in O(1) using swap-remove and returns
    /// `(kind, retained_bytes, value)`.
    fn remove_at_ring_index(
        &mut self,
        ring_idx: usize,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        if ring_idx >= self.ring.len() {
            return None;
        }
        let removed_key = self.ring.swap_remove(ring_idx);
        if ring_idx < self.ring.len() {
            let moved_key = self.ring[ring_idx];
            if let Some(moved) = self.entries.get_mut(&moved_key) {
                moved.ring_index = ring_idx;
            }
        }
        if self.clock_hand >= self.ring.len() {
            self.clock_hand = 0;
        }
        let removed = self.entries.remove(&removed_key)?;
        let kind = removed_key.kind();
        let kind_idx = kind.index();
        self.resident_bytes = self.resident_bytes.saturating_sub(removed.retained_bytes);
        self.kind_resident_bytes[kind_idx] =
            self.kind_resident_bytes[kind_idx].saturating_sub(removed.retained_bytes);
        Some((kind, removed.retained_bytes, removed.value))
    }

    /// Removes `key` from the resident map and CLOCK ring in O(1), returning
    /// `(kind, retained_bytes, value)` so the caller can drop the entry outside
    /// the write lock.
    pub(super) fn remove_key(
        &mut self,
        key: &UnifiedCacheKey,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let ring_idx = self.entries.get(key)?.ring_index;
        self.remove_at_ring_index(ring_idx)
    }

    /// Evicts one cold entry via the CLOCK second-chance sweep, returning its
    /// `(kind, retained_bytes, value)` so the caller can drop the `Arc` outside
    /// the write lock.
    pub(super) fn pop_coldest(&mut self) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        // At most `2 * len` steps: pass 1 clears all `referenced = true` bits,
        // pass 2 evicts the first unreferenced entry.
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        self.remove_at_ring_index(0)
    }

    /// Evicts one cold entry other than `skip_key` via the CLOCK second-chance
    /// sweep so secondary table admission never evicts the entry being grown.
    pub(super) fn pop_coldest_except(
        &mut self,
        skip_key: UnifiedCacheKey,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key == skip_key {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Test-only helper evicting one cold entry of `target_kind` other than
    /// `skip_key`.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn pop_coldest_of_kind_except(
        &mut self,
        target_kind: CacheKind,
        skip_key: UnifiedCacheKey,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key.kind() != target_kind || key == skip_key {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Test-only helper evicting one cold entry belonging to `target_kind`
    /// when a per-kind test cap override is active.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn pop_coldest_of_kind(
        &mut self,
        target_kind: CacheKind,
    ) -> Option<(CacheKind, usize, UnifiedCacheValue)> {
        let len = self.ring.len();
        if len == 0 {
            return None;
        }
        for _ in 0..len.saturating_mul(2) {
            if self.clock_hand >= self.ring.len() {
                self.clock_hand = 0;
            }
            let key = self.ring[self.clock_hand];
            if key.kind() != target_kind {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
                continue;
            }
            let was_referenced = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.referenced.swap(false, Ordering::Relaxed));
            if was_referenced {
                self.clock_hand += 1;
                if self.clock_hand >= self.ring.len() {
                    self.clock_hand = 0;
                }
            } else {
                let victim_idx = self.clock_hand;
                return self.remove_at_ring_index(victim_idx);
            }
        }
        None
    }

    /// Inserts or replaces `key` with `value` and updates resident byte
    /// accounting, returning any replaced previous entry to drop outside the
    /// lock.
    pub(super) fn insert_entry(
        &mut self,
        key: UnifiedCacheKey,
        value: UnifiedCacheValue,
        entry_id: u64,
        retained_bytes: usize,
    ) -> Option<UnifiedCacheValue> {
        let kind_idx = key.kind().index();
        if let Some(existing) = self.entries.get_mut(&key) {
            let old_bytes = existing.retained_bytes;
            let old_value = std::mem::replace(&mut existing.value, value);
            existing.entry_id = entry_id;
            existing.retained_bytes = retained_bytes;
            existing.referenced.store(true, Ordering::Relaxed);
            self.resident_bytes = self
                .resident_bytes
                .saturating_sub(old_bytes)
                .saturating_add(retained_bytes);
            self.kind_resident_bytes[kind_idx] = self.kind_resident_bytes[kind_idx]
                .saturating_sub(old_bytes)
                .saturating_add(retained_bytes);
            Some(old_value)
        } else {
            let ring_index = self.ring.len();
            self.ring.push(key);
            self.entries.insert(
                key,
                UnifiedResidentEntry {
                    value,
                    entry_id,
                    retained_bytes,
                    referenced: AtomicBool::new(true),
                    ring_index,
                },
            );
            self.resident_bytes = self.resident_bytes.saturating_add(retained_bytes);
            self.kind_resident_bytes[kind_idx] =
                self.kind_resident_bytes[kind_idx].saturating_add(retained_bytes);
            None
        }
    }
}

/// Deterministic test-only synchronization fixture pausing a single-flight
/// leader inside `ImmutableFileCache` and observing waiter entry.
#[cfg(any(test, feature = "test-support"))]
pub struct TestFlightPause {
    /// Notified when the first leader enters the paused build window.
    leader_entered: Notify,
    /// Async release signal for async leaders.
    release_async: Notify,
    /// Sync release condition variable for blocking leaders.
    release_sync: Condvar,
    /// Release flag guarded by `release_flag`.
    release_flag: Mutex<bool>,
    /// Notified when any follower enters a wait on an in-flight slot.
    waiter_entered: Notify,
    /// Total waiters that have entered a wait on an in-flight slot.
    waiters: std::sync::atomic::AtomicUsize,
    /// Whether the leader pause has already been claimed by one leader.
    leader_claimed: AtomicBool,
}

#[cfg(any(test, feature = "test-support"))]
impl TestFlightPause {
    /// Creates a new armed pause fixture.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            leader_entered: Notify::new(),
            release_async: Notify::new(),
            release_sync: Condvar::new(),
            release_flag: Mutex::new(false),
            waiter_entered: Notify::new(),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            leader_claimed: AtomicBool::new(false),
        })
    }

    /// Blocks a synchronous leader until [`Self::release`] is called.
    pub(super) fn pause_leader_sync(&self) {
        if self
            .leader_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.leader_entered.notify_waiters();
        let mut released = self
            .release_flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*released {
            released = self
                .release_sync
                .wait(released)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Suspends an async leader until [`Self::release`] is called.
    pub(super) async fn pause_leader_async(&self) {
        if self
            .leader_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.leader_entered.notify_waiters();
        loop {
            let notified = self.release_async.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if *self
                .release_flag
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                return;
            }
            notified.await;
        }
    }

    /// Waits until the leader has entered its paused window.
    pub async fn wait_leader_entered(&self) {
        loop {
            let notified = self.leader_entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.leader_claimed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Records a follower entering a single-flight wait.
    pub(super) fn record_waiter(&self) {
        self.waiters.fetch_add(1, Ordering::AcqRel);
        self.waiter_entered.notify_waiters();
    }

    /// Waits until at least `target` followers have entered single-flight waits.
    pub async fn wait_for_waiters(&self, target: usize) {
        loop {
            let notified = self.waiter_entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.waiters.load(Ordering::Acquire) >= target {
                return;
            }
            notified.await;
        }
    }

    /// Releases the paused leader.
    pub fn release(&self) {
        *self
            .release_flag
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.release_sync.notify_all();
        self.release_async.notify_waiters();
    }
}

/// What an async caller holds after a lookup: the entry, its refusal, or its
/// build.
pub(super) enum AsyncFlight<'a, V> {
    /// The entry was resident or a leader admitted it while this caller waited.
    Hit(Arc<ChargedEntry<V>>),
    /// The cache refused the entry a leader built while this caller waited.
    Refused,
    /// This caller builds the entry; dropping the guard passes the build on.
    Lead(InFlightGuard<'a>),
}

/// Result of reserving cache + pool headroom before allocating a cached value.
pub(super) enum ReserveOutcome {
    /// Admission approved (with pool reservation when a pool is attached).
    Admitted(Option<MetadataReservation>),
    /// Admission refused by budget or pool cap; caller falls back uncached.
    Refused,
}
