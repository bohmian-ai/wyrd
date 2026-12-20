//! Shared DataFusion memory-pool reservation, growth-estimation, cancellation,
//! and retained-batch streaming owners for `oracle/`.
//!
//! All fused and Vortex-engine operators reserve scratch, hash-table,
//! accumulator, Top-K, and retained output-batch bytes through
//! [`TrackedReservation`] (also re-exported as `FusedReservation` under
//! `oracle/fused/memory.rs`). Positive memory growth is always admitted
//! immediately against the query's [`MemoryPool`] before allocation/mutation so
//! tight memory limits fail cleanly with [`DataFusionError::ResourcesExhausted`],
//! and releases reconcile immediately at ownership boundaries. Dropping any
//! reservation immediately settles all governed bytes back to zero.

use std::any::{Any, TypeId};
use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Debug, Formatter};
#[cfg(any(test, feature = "test-support"))]
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};

/// Minimum log2 shift for resident buffers pooled in [`RegionDepot`] (`4 KiB`).
pub(crate) const REGION_MIN_SHIFT: u32 = 12;

/// Minimum buffer capacity (`4 KiB`) eligible for pooling in [`RegionDepot`].
pub const REGION_MIN: usize = 1 << REGION_MIN_SHIFT;

/// Number of power-of-two size classes managed by [`RegionDepot`]
/// (`40 - REGION_MIN_SHIFT = 28`, saturating at `2^39` bytes).
pub const REGION_CLASSES: usize = 40 - REGION_MIN_SHIFT as usize;

/// Lower bound of the final saturating size class (`REGION_MIN << (REGION_CLASSES - 1)`,
/// `512 GiB`). Class lookup saturates at this final class rather than rejecting
/// larger sizes.
#[cfg(any(test, feature = "test-support"))]
pub const REGION_MAX: usize = REGION_MIN << (REGION_CLASSES - 1);

/// Soft retention cap (`4 GiB`) when the owning memory pool has unset or
/// infinite capacity.
pub(crate) const UNSET_CAPACITY_DEPOT_BYTES: usize = 4usize << 30;

/// Mutex-protected internal size-class queues, depot pool reservation, and
/// monotonic LRU clock for [`RegionDepot`].
struct RegionDepotState {
    /// Monotonic logical timestamp incremented on each park operation for
    /// global oldest-first LRU eviction across all classes.
    clock: u64,
    /// Optional reservation charging parked depot bytes against the owning
    /// [`MemoryPool`] so parked buffers stay governed and settle to zero on
    /// trim or drop.
    reservation: Option<MemoryReservation>,
    /// Size-classed byte-buffer buckets (`(stamp, buf, charged_bytes)`).
    buckets: [VecDeque<(u64, Vec<u8>, usize)>; REGION_CLASSES],
    /// Bitmask of non-empty byte-buffer buckets (`bit k` set iff `!buckets[k].is_empty()`).
    byte_nonempty_mask: u32,
    /// Carrier-kind- and size-class-indexed compatible backing pools shared
    /// across distinct `TypeId`s (`kind ∈ 0..ALIGNED_CARRIER_KINDS`, `class ∈ 0..REGION_CLASSES`).
    aligned_buckets: [[VecDeque<(u64, ParkedAlignedBuf)>; REGION_CLASSES]; ALIGNED_CARRIER_KINDS],
    /// Per-carrier bitmask of non-empty size classes (`bit k` set iff `!aligned_buckets[kind][k].is_empty()`).
    aligned_nonempty_mask: [u32; ALIGNED_CARRIER_KINDS],
    /// Bitmask of non-empty canonical carriers (`bit kind` set iff `aligned_nonempty_mask[kind] != 0`).
    aligned_kind_mask: u16,
    /// Fallback size-classed typed `Vec<T>` buckets for exotic alignments/sizes.
    typed_buckets: HashMap<(TypeId, usize), VecDeque<(u64, TypedParkedBuf)>>,
    /// Size-classed initialized `Vec<u64>` buckets preserving `len` across
    /// checkouts so callers that overwrite active words skip full-buffer zeroing.
    initialized_u64: [VecDeque<(u64, Vec<u64>)>; REGION_CLASSES],
    /// Bitmask of non-empty initialized-`u64` buckets (`bit k` set iff
    /// `!initialized_u64[k].is_empty()`).
    initialized_u64_mask: u32,
    /// Set once by [`RegionDepot::retire`]; a retired depot parks nothing,
    /// so a late borrower's buffer frees directly instead of re-charging.
    retired: bool,
}

impl RegionDepotState {
    /// Creates an empty depot state with zero parked buffers.
    fn new(reservation: Option<MemoryReservation>) -> Self {
        Self {
            clock: 0,
            reservation,
            buckets: std::array::from_fn(|_| VecDeque::new()),
            byte_nonempty_mask: 0,
            aligned_buckets: std::array::from_fn(|_| std::array::from_fn(|_| VecDeque::new())),
            aligned_nonempty_mask: [0; ALIGNED_CARRIER_KINDS],
            aligned_kind_mask: 0,
            typed_buckets: HashMap::new(),
            initialized_u64: std::array::from_fn(|_| VecDeque::new()),
            initialized_u64_mask: 0,
            retired: false,
        }
    }

    /// Shrinks the depot's owning pool reservation by `freed` bytes when governed.
    #[inline]
    fn shrink_reservation(&mut self, freed: usize) {
        if freed > 0
            && let Some(res) = &mut self.reservation
        {
            res.shrink(freed.min(res.size()));
        }
    }

    /// Advances and returns the next monotonic park timestamp.
    #[inline]
    fn next_stamp(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Parks a cleared `Vec<u8>` in floor class `class` and marks it non-empty.
    #[inline]
    fn push_byte_buf(&mut self, class: usize, buf: Vec<u8>, cap: usize) {
        let stamp = self.next_stamp();
        self.buckets[class].push_back((stamp, buf, cap));
        self.byte_nonempty_mask |= 1u32 << class;
    }

    /// Parks a canonical alignment carrier in `(kind, class)` and updates
    /// carrier and class non-empty bitmasks.
    #[inline]
    fn push_aligned_buf(&mut self, kind: usize, class: usize, carrier: ParkedAlignedBuf) {
        let stamp = self.next_stamp();
        self.aligned_buckets[kind][class].push_back((stamp, carrier));
        self.aligned_nonempty_mask[kind] |= 1u32 << class;
        self.aligned_kind_mask |= 1u16 << kind;
    }

    /// Clears empty class/carrier bits for `aligned_buckets[kind][class]`.
    #[inline]
    fn sync_aligned_empty(&mut self, kind: usize, class: usize) {
        if self.aligned_buckets[kind][class].is_empty() {
            self.aligned_nonempty_mask[kind] &= !(1u32 << class);
            if self.aligned_nonempty_mask[kind] == 0 {
                self.aligned_kind_mask &= !(1u16 << kind);
            }
        }
    }

    /// Parks an initialized `Vec<u64>` in floor class `class` preserving `len`.
    #[inline]
    fn push_initialized_u64(&mut self, class: usize, buf: Vec<u64>) {
        let stamp = self.next_stamp();
        self.initialized_u64[class].push_back((stamp, buf));
        self.initialized_u64_mask |= 1u32 << class;
    }

    /// Clears the non-empty bit for `initialized_u64[class]` when empty.
    #[inline]
    fn sync_initialized_u64_empty(&mut self, class: usize) {
        if self.initialized_u64[class].is_empty() {
            self.initialized_u64_mask &= !(1u32 << class);
        }
    }
}

/// RAII guard restoring [`RegionDepot::beside_bytes`] on normal return or
/// unwind.
struct ParkingBesideGuard<'a> {
    /// Target depot whose excluded headroom counter is restored on drop.
    depot: &'a RegionDepot,
    /// Unspent reservation bytes excluded for this scope.
    room_bytes: usize,
}

impl Drop for ParkingBesideGuard<'_> {
    fn drop(&mut self) {
        if self.room_bytes > 0 {
            self.depot
                .beside_bytes
                .fetch_sub(self.room_bytes, AtomicOrdering::Release);
        }
    }
}

/// [`MemoryPool`] wrapper that trims parked [`RegionDepot`] buffers on
/// allocation pressure before refusing with [`DataFusionError::ResourcesExhausted`].
#[derive(Debug)]
struct ReclaimingMemoryPool {
    /// Underlying governed memory pool.
    inner: Arc<dyn MemoryPool>,
    /// Weak reference to the governed depot so dropping the depot never leaks.
    depot: Weak<RegionDepot>,
}

impl fmt::Display for ReclaimingMemoryPool {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "ReclaimingMemoryPool({})", self.inner)
    }
}

impl ReclaimingMemoryPool {
    /// Trims parked buffers by the deficit needed to admit `additional` bytes.
    fn trim_for(&self, additional: usize) -> usize {
        let Some(depot) = self.depot.upgrade() else {
            return 0;
        };
        let parked = depot.parked_bytes();
        if parked == 0 {
            return 0;
        }
        let deficit = match self.inner.memory_limit() {
            MemoryLimit::Finite(limit) => self
                .inner
                .reserved()
                .saturating_add(additional)
                .saturating_sub(limit)
                .max(1),
            MemoryLimit::Infinite | MemoryLimit::Unknown => additional,
        };
        depot.trim_to(parked.saturating_sub(deficit))
    }
}

impl MemoryPool for ReclaimingMemoryPool {
    fn register(&self, consumer: &MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(depot) = self.depot.upgrade() {
            depot.record_pool_reserved(self.inner.reserved());
        }
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        let result = match self.inner.try_grow(reservation, additional) {
            Ok(()) => Ok(()),
            Err(DataFusionError::ResourcesExhausted(_)) if self.trim_for(additional) > 0 => {
                self.inner.try_grow(reservation, additional)
            }
            Err(other) => Err(other),
        };
        #[cfg(any(test, feature = "test-support"))]
        if result.is_ok()
            && let Some(depot) = self.depot.upgrade()
        {
            depot.record_pool_reserved(self.inner.reserved());
        }
        result
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> MemoryLimit {
        self.inner.memory_limit()
    }
}

/// Point-in-time observability counters for [`RegionDepot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionDepotStats {
    /// Total resident buffer checkouts served from parked entries.
    pub hits: u64,
    /// Total depot misses that allocated fresh backing memory.
    pub misses: u64,
    /// Total checkout requests that bypassed depot lookup.
    pub bypasses: u64,
    /// Per-size-class count of depot misses.
    pub misses_by_class: [u64; REGION_CLASSES],
    /// Cumulative backing capacity bytes returned and retained in the depot.
    pub returned_bytes: u64,
    /// Total parked buffers evicted by LRU or trim, plus returns refused
    /// because the depot is retired or the buffer exceeds an ungoverned cap.
    pub evictions: u64,
    /// Total returns refused by governed pool pressure: the half-pool budget
    /// or the depot reservation declined their charge.
    pub pressure_rejections: u64,
    /// Total [`RegionDepot::trim_to`] / [`RegionDepot::trim`] calls.
    pub trims: u64,
    /// Cumulative bytes admitted onto the depot's governed reservation.
    pub reservation_growth_bytes: u64,
    /// Backing capacity bytes currently parked in the depot.
    pub parked_bytes: usize,
    /// Number of entries currently parked in the depot.
    pub entries: usize,
}

/// Search-bound policy for [`RegionDepot::pop_parked_bytes_deferred`].
///
/// Separates raw byte-region checkout (which retains the nearby-class `<= 4x`
/// covering ceiling) from typed `Vec<u8>` checkout (which follows
/// [`RegionDepot::checkout_bounds`] so `usize::MAX` searches all larger
/// classes without a `4x` cap).
#[derive(Clone, Copy, Debug)]
enum ByteCheckoutPolicy {
    /// Raw-byte covering policy: searches `c.saturating_sub(1)..=c + 1` with
    /// an upper capacity cap of `4 * region_bytes(min_bytes)`.
    #[cfg(any(test, feature = "test-support"))]
    RawCovering,
    /// Explicit byte ceiling routed through [`RegionDepot::checkout_bounds`];
    /// `usize::MAX` permits unbounded cross-class typed reuse.
    MaxBytes(usize),
}

/// Pool-governed size-classed pool of already-faulted resident buffers with
/// global oldest-first LRU eviction and pressure-driven reclaim.
///
/// Buffers below [`REGION_MIN`] (`4 KiB`) are never parked. [`Self::take`] pops
/// the most recently parked near-fit (`<= 1/8` slack) or smallest covering
/// (`<= 4x` ask) buffer from neighboring power-of-two classes and clears its
/// length without deallocating capacity. When bound to a [`MemoryPool`] via
/// [`Self::for_pool`], parked buffers remain charged against that pool, obey
/// the half-pool parking budget (`held - beside <= C / 2`) and soft retention
/// (`C / 6` for general `for_pool` depots, `C / 8` for `GovernedMemoryRoot`,
/// preserving a sole newest entry under budget), and trim under admission or
/// allocation pressure before OOM refusal.
pub struct RegionDepot {
    /// Configured soft retention cap in bytes (`C / 6` for general `for_pool`
    /// depots, `C / 8` for `GovernedMemoryRoot`, or `UNSET_CAPACITY_DEPOT_BYTES`
    /// when governed by an infinite pool).
    max_bytes: usize,
    /// Optional governing [`MemoryPool`] that owns parked buffer charges and
    /// supplies total capacity `C` for half-pool and soft-retention checks.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Unspent reservation headroom `U` temporarily excluded during
    /// [`Self::parking_beside`].
    beside_bytes: AtomicUsize,
    /// Atomic total capacity in bytes currently parked in [`Self::state`].
    parked_bytes: AtomicUsize,
    /// Atomic count of parked entries currently retained in [`Self::state`].
    entries: AtomicUsize,
    /// Count of [`Self::take`] / [`Self::take_vec`] hits served from parked buffers.
    takes: AtomicU64,
    /// Count of [`Self::take`] / [`Self::take_vec`] misses that allocated fresh memory.
    allocs: AtomicU64,
    /// Count of requests that bypassed depot lookup (below [`REGION_MIN`] or
    /// incompatible with `max_bytes`).
    bypasses: AtomicU64,
    /// Per-size-class count of depot misses that allocated fresh backing.
    misses_by_class: [AtomicU64; REGION_CLASSES],
    /// Cumulative capacity bytes returned to and retained by this depot.
    returned_bytes: AtomicU64,
    /// Cumulative bytes admitted onto the depot's governed pool reservation.
    reservation_growth_bytes: AtomicU64,
    /// Count of parked buffers evicted by global LRU or trim, plus returns
    /// refused by retirement or an ungoverned cap.
    evictions: AtomicU64,
    /// Count of returns refused by governed pool pressure.
    pressure_rejections: AtomicU64,
    /// Count of [`Self::trim_to`] / [`Self::trim`] calls.
    trims: AtomicU64,
    /// High-water mark of governed pool `reserved()` bytes observed through
    /// the paired reclaiming pool handle.
    #[cfg(any(test, feature = "test-support"))]
    peak_reserved: AtomicUsize,
    /// Test-only counter of exact-capacity bin probes performed during
    /// checkouts to verify bounded lookup complexity.
    #[cfg(any(test, feature = "test-support"))]
    lookup_probes: AtomicU64,
    /// Protected exact-capacity bins, depot reservation, and monotonic LRU clock.
    state: Mutex<RegionDepotState>,
}

impl Debug for RegionDepot {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionDepot")
            .field("max_bytes", &self.max_bytes)
            .field("parked_bytes", &self.parked_bytes())
            .field("entries", &self.entries())
            .field("takes", &self.takes())
            .field("allocs", &self.allocs())
            .field("evictions", &self.evictions())
            .field("trims", &self.trims())
            .finish_non_exhaustive()
    }
}

impl RegionDepot {
    /// Creates a new standalone ungoverned [`RegionDepot`] bounded by
    /// `max_bytes`; production parking always goes through [`Self::governing`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self::with_owner(max_bytes, None)
    }

    /// Creates an empty depot with soft cap `max_bytes`, optionally governed
    /// by `pool` through a depot reservation registered against it.
    fn with_owner(max_bytes: usize, pool: Option<Arc<dyn MemoryPool>>) -> Self {
        let reservation = pool
            .as_ref()
            .map(|pool| MemoryConsumer::new("Oracle::RegionDepot").register(pool));
        Self {
            max_bytes,
            pool,
            beside_bytes: AtomicUsize::new(0),
            parked_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            takes: AtomicU64::new(0),
            allocs: AtomicU64::new(0),
            bypasses: AtomicU64::new(0),
            misses_by_class: std::array::from_fn(|_| AtomicU64::new(0)),
            returned_bytes: AtomicU64::new(0),
            reservation_growth_bytes: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            pressure_rejections: AtomicU64::new(0),
            trims: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            peak_reserved: AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            lookup_probes: AtomicU64::new(0),
            state: Mutex::new(RegionDepotState::new(reservation)),
        }
    }

    /// Creates a pool-governed [`RegionDepot`] paired with a reclaiming
    /// [`MemoryPool`] handle.
    ///
    /// Parked buffers are charged against `pool` while retained, respect the
    /// half-pool parking budget (`held - beside <= C / 2`) and general soft
    /// retention (`C / 6`, or [`UNSET_CAPACITY_DEPOT_BYTES`] when `pool` is
    /// infinite), and automatically trim on allocation or admission pressure
    /// through the returned pool handle before returning OOM.
    #[must_use]
    pub fn for_pool(pool: Arc<dyn MemoryPool>) -> (Arc<Self>, Arc<dyn MemoryPool>) {
        let soft_cap_bytes = match pool.memory_limit() {
            MemoryLimit::Finite(limit) => limit / 6,
            MemoryLimit::Infinite => UNSET_CAPACITY_DEPOT_BYTES,
            MemoryLimit::Unknown => UNKNOWN_POOL_FALLBACK_GRANT_BYTES / 6,
        };
        let depot = Self::governed_by(Arc::clone(&pool), soft_cap_bytes);
        let reclaiming = depot.attach_pool(pool);
        (depot, reclaiming)
    }

    /// Creates a depot charging parked bytes to `pool` with half-pool budget
    /// and caller-selected `soft_cap_bytes` retention (`C / 6` for
    /// [`Self::for_pool`], `C / 8` for `GovernedMemoryRoot`); the owner of
    /// `pool` trims it under pressure.
    #[must_use]
    pub(crate) fn governed_by(pool: Arc<dyn MemoryPool>, soft_cap_bytes: usize) -> Arc<Self> {
        Arc::new(Self::with_owner(soft_cap_bytes, Some(pool)))
    }

    /// Wraps `inner` so [`Self::governing`] resolves to `self` without cycles.
    #[must_use]
    pub(crate) fn attach_pool(self: &Arc<Self>, inner: Arc<dyn MemoryPool>) -> Arc<dyn MemoryPool> {
        Arc::new(ReclaimingMemoryPool {
            inner,
            depot: Arc::downgrade(self),
        })
    }

    /// Returns the innermost governing [`RegionDepot`] attached to `pool`, or
    /// an empty depot that admits no park so unbound buffers are freed.
    #[must_use]
    pub fn governing(pool: &Arc<dyn MemoryPool>) -> Arc<Self> {
        let (mut cur, mut found) = (pool, None);
        while let Some(r) = cur.as_ref().downcast_ref::<ReclaimingMemoryPool>() {
            found = r.depot.upgrade().or(found);
            cur = &r.inner;
        }
        found.unwrap_or_else(|| Arc::new(Self::with_owner(0, None)))
    }

    /// Returns the governed pool capacity `C` (`0` when unset or infinite).
    #[inline]
    fn governed_capacity(&self) -> usize {
        match self.pool.as_ref().map(|p| p.memory_limit()) {
            Some(MemoryLimit::Finite(limit)) => limit,
            Some(MemoryLimit::Unknown) => UNKNOWN_POOL_FALLBACK_GRANT_BYTES,
            Some(MemoryLimit::Infinite) | None => 0,
        }
    }

    /// Updates the governed pool high-water mark with `reserved`.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    fn record_pool_reserved(&self, reserved: usize) {
        self.peak_reserved
            .fetch_max(reserved, AtomicOrdering::Relaxed);
    }

    /// Returns the peak governed pool `reserved()` bytes observed since
    /// construction or the last [`Self::reset_peak_reserved`].
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn peak_reserved(&self) -> usize {
        self.peak_reserved.load(AtomicOrdering::Relaxed)
    }

    /// Resets [`Self::peak_reserved`] to the pool's current `reserved()` bytes.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    pub fn reset_peak_reserved(&self) {
        let cur = self.pool.as_ref().map_or(0, |p| p.reserved());
        self.peak_reserved.store(cur, AtomicOrdering::Relaxed);
    }

    /// Returns the configured soft retention byte limit (`self.max_bytes`).
    #[inline]
    const fn soft_retention_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns the configured hard/soft cap on parked bytes.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns total capacity in bytes currently parked in this depot.
    #[inline]
    #[must_use]
    pub fn parked_bytes(&self) -> usize {
        self.parked_bytes.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of entries currently parked in this depot.
    #[inline]
    #[must_use]
    pub fn entries(&self) -> usize {
        self.entries.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of resident buffer hits served by [`Self::take`],
    /// [`Self::take_parked`], and [`Self::take_vec`].
    #[inline]
    #[must_use]
    pub fn takes(&self) -> u64 {
        self.takes.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of fresh allocations performed on depot misses.
    #[inline]
    #[must_use]
    pub fn allocs(&self) -> u64 {
        self.allocs.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of parked buffers evicted by global LRU or trim.
    #[inline]
    #[must_use]
    pub fn evictions(&self) -> u64 {
        self.evictions.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of returns refused by governed pool pressure.
    #[must_use]
    pub fn pressure_rejections(&self) -> u64 {
        self.pressure_rejections.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of [`Self::trim_to`] / [`Self::trim`] operations.
    #[inline]
    #[must_use]
    pub fn trims(&self) -> u64 {
        self.trims.load(AtomicOrdering::Relaxed)
    }

    /// Returns cumulative exact-capacity bin probes performed across checkouts.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn lookup_probes(&self) -> u64 {
        self.lookup_probes.load(AtomicOrdering::Relaxed)
    }

    /// Records one bin probe during a test checkout.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    fn record_lookup_probe(&self) {
        self.lookup_probes.fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Returns the number of checkout requests that bypassed depot lookup
    /// (requests below [`REGION_MIN`] or exceeding `max_bytes`).
    #[inline]
    #[must_use]
    pub fn bypasses(&self) -> u64 {
        self.bypasses.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of depot misses recorded in size class `class`.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn misses_in_class(&self, class: usize) -> u64 {
        self.misses_by_class
            .get(class)
            .map_or(0, |c| c.load(AtomicOrdering::Relaxed))
    }

    /// Returns cumulative backing capacity bytes returned and parked in this
    /// depot.
    #[inline]
    #[must_use]
    pub fn returned_bytes(&self) -> u64 {
        self.returned_bytes.load(AtomicOrdering::Relaxed)
    }

    /// Returns cumulative bytes admitted onto this depot's governed memory-pool
    /// reservation.
    #[inline]
    #[must_use]
    pub fn reservation_growth_bytes(&self) -> u64 {
        self.reservation_growth_bytes.load(AtomicOrdering::Relaxed)
    }

    /// Records a depot miss in the requested size class corresponding to `want`
    /// bytes.
    #[inline]
    fn record_miss(&self, want_bytes: usize) {
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        let class = Self::take_class_of(want_bytes);
        self.misses_by_class[class].fetch_add(1, AtomicOrdering::Relaxed);
    }

    /// Returns a point-in-time snapshot of all reuse, bypass, miss-by-class,
    /// return, eviction, and reservation-growth counters on this depot.
    #[must_use]
    pub fn stats(&self) -> RegionDepotStats {
        RegionDepotStats {
            hits: self.takes(),
            misses: self.allocs(),
            bypasses: self.bypasses(),
            misses_by_class: std::array::from_fn(|i| {
                self.misses_by_class[i].load(AtomicOrdering::Relaxed)
            }),
            returned_bytes: self.returned_bytes(),
            evictions: self.evictions(),
            pressure_rejections: self.pressure_rejections(),
            trims: self.trims(),
            reservation_growth_bytes: self.reservation_growth_bytes(),
            parked_bytes: self.parked_bytes(),
            entries: self.entries(),
        }
    }

    /// Temporarily excludes `room_bytes` of provably unspent reservation
    /// headroom from the half-pool parking budget while executing `f`.
    ///
    /// Restores the excluded headroom even if `f` unwinds.
    pub fn parking_beside<R>(&self, room_bytes: usize, f: impl FnOnce() -> R) -> R {
        if room_bytes > 0 {
            self.beside_bytes
                .fetch_add(room_bytes, AtomicOrdering::AcqRel);
        }
        let _guard = ParkingBesideGuard {
            depot: self,
            room_bytes,
        };
        f()
    }

    /// Rounds `min_bytes` up to the page-rounded allocation size used by
    /// [`Self::take`]: the smallest multiple of [`REGION_MIN`] (`4 KiB`)
    /// covering `min_bytes.max(REGION_MIN)`.
    #[inline]
    #[must_use]
    pub const fn region_bytes(min_bytes: usize) -> usize {
        let needed = if min_bytes < REGION_MIN {
            REGION_MIN
        } else {
            min_bytes
        };
        needed.div_ceil(REGION_MIN).saturating_mul(REGION_MIN)
    }

    /// Returns the exact byte capacity that [`Self::take_vec`] will allocate
    /// for `min_elems` elements of `T` (unrounded below [`REGION_MIN`],
    /// class-rounded at or above [`REGION_MIN`]).
    #[inline]
    #[must_use]
    pub const fn pooled_vec_capacity_bytes<T>(min_elems: usize) -> usize {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return 0;
        }
        let min_bytes = min_elems.saturating_mul(elem_size);
        if min_bytes < REGION_MIN {
            return min_bytes;
        }
        let target_bytes = Self::region_bytes(min_bytes);
        target_bytes.div_ceil(elem_size).saturating_mul(elem_size)
    }

    /// Computes the saturating ceiling power-of-two size-class index for
    /// [`Self::take`] (`min(ceil_log2(max(min_bytes, REGION_MIN)) - REGION_MIN_SHIFT, REGION_CLASSES - 1)`).
    #[inline]
    #[must_use]
    pub const fn take_class_of(min_bytes: usize) -> usize {
        let needed = if min_bytes < REGION_MIN {
            REGION_MIN
        } else {
            min_bytes
        };
        let class = match needed.checked_next_power_of_two() {
            Some(pow2) => (pow2.trailing_zeros() - REGION_MIN_SHIFT) as usize,
            None => REGION_CLASSES - 1,
        };
        if class < REGION_CLASSES {
            class
        } else {
            REGION_CLASSES - 1
        }
    }

    /// Computes the saturating floor power-of-two size-class index for
    /// [`Self::put`] (`min(floor_log2(max(cap, REGION_MIN)) - REGION_MIN_SHIFT, REGION_CLASSES - 1)`).
    #[inline]
    #[must_use]
    pub const fn park_class_of(cap: usize) -> usize {
        let clamped = if cap < REGION_MIN { REGION_MIN } else { cap };
        let class = (clamped.ilog2() - REGION_MIN_SHIFT) as usize;
        if class < REGION_CLASSES {
            class
        } else {
            REGION_CLASSES - 1
        }
    }

    /// Returns the inclusive minimum byte capacity belonging to floor size
    /// class `class`.
    #[inline]
    const fn class_min_bytes(class: usize) -> usize {
        REGION_MIN << class
    }

    /// Computes `(lo, hi, upper_bytes)` class search bounds for a checkout
    /// requiring at least `min_bytes` and at most `max_bytes` bytes.
    #[inline]
    const fn checkout_bounds(min_bytes: usize, max_bytes: usize) -> (usize, usize, usize) {
        let lo = Self::park_class_of(min_bytes);
        if max_bytes == usize::MAX {
            (lo, REGION_CLASSES - 1, usize::MAX)
        } else {
            let hi = Self::park_class_of(max_bytes);
            (lo, hi, max_bytes)
        }
    }

    /// Pops entry `idx` from `queue` in `O(1)` when `idx` is at the back,
    /// falling back to `VecDeque::remove` for interior indices.
    #[inline]
    fn pop_deque_at<T>(queue: &mut VecDeque<T>, idx: usize) -> Option<T> {
        if idx + 1 == queue.len() {
            queue.pop_back()
        } else {
            queue.remove(idx)
        }
    }

    /// Pops the smallest parked `Vec<u8>` satisfying `min_bytes` and `policy`
    /// (breaking equal-capacity ties LIFO and short-circuiting immediately on
    /// an exact floor-capacity match or non-empty lower class) without
    /// releasing the depot's pool reservation yet (unless `release_immediately`),
    /// filtering before removal so oversized entries stay parked for larger
    /// future requests.
    fn pop_parked_bytes_deferred(
        &self,
        min_bytes: usize,
        policy: ByteCheckoutPolicy,
        release_immediately: bool,
    ) -> Option<(Vec<u8>, usize)> {
        if min_bytes == 0 || self.entries.load(AtomicOrdering::Acquire) == 0 {
            return None;
        }
        let (lo, hi, upper) = match policy {
            #[cfg(any(test, feature = "test-support"))]
            ByteCheckoutPolicy::RawCovering => {
                let want = Self::region_bytes(min_bytes);
                let c = Self::take_class_of(want);
                (
                    Self::park_class_of(min_bytes),
                    (c + 1).min(REGION_CLASSES - 1),
                    want.saturating_mul(4),
                )
            }
            ByteCheckoutPolicy::MaxBytes(max_bytes) => {
                if min_bytes > max_bytes {
                    return None;
                }
                Self::checkout_bounds(min_bytes, max_bytes)
            }
        };
        #[cfg(any(test, feature = "test-support"))]
        reservation_counters::note_lock_acquire();
        let taken = {
            let mut state = self.state.lock().ok()?;
            let mut best: Option<(usize, usize, usize)> = None;
            'search: for k in lo..=hi {
                if (state.byte_nonempty_mask & (1u32 << k)) == 0 {
                    continue;
                }
                let floor_cap = min_bytes.max(Self::class_min_bytes(k));
                for (i, (_, b, _)) in state.buckets[k].iter().enumerate().rev() {
                    #[cfg(any(test, feature = "test-support"))]
                    self.record_lookup_probe();
                    let cap = b.capacity();
                    if cap >= min_bytes && cap <= upper && best.is_none_or(|prev| cap < prev.0) {
                        best = Some((cap, k, i));
                        if cap == floor_cap {
                            break 'search;
                        }
                    }
                }
                if best.is_some() {
                    break;
                }
            }
            let (_, k, i) = best?;
            let (_, b, charged) = Self::pop_deque_at(&mut state.buckets[k], i)?;
            if state.buckets[k].is_empty() {
                state.byte_nonempty_mask &= !(1u32 << k);
            }
            self.parked_bytes
                .fetch_sub(charged, AtomicOrdering::Relaxed);
            self.entries.fetch_sub(1, AtomicOrdering::Release);
            if release_immediately {
                state.shrink_reservation(charged);
            }
            Some((b, charged))
        };
        if let Some((mut buf, charged)) = taken {
            buf.clear();
            self.takes.fetch_add(1, AtomicOrdering::Relaxed);
            return Some((buf, charged));
        }
        None
    }

    /// Releases `charged` bytes from the depot's pool reservation after
    /// ownership of a checked-out buffer has transferred to a query
    /// reservation (or after the buffer has been dropped on admission failure).
    #[inline]
    fn release_checkout_charge(&self, charged: usize) {
        if charged > 0
            && self.pool.is_some()
            && let Ok(mut state) = self.state.lock()
        {
            state.shrink_reservation(charged);
        }
    }

    /// Pops a resident parked `Vec<u8>` with `capacity >= min_bytes` (and
    /// `len == 0`) selecting the smallest compatible parked allocation.
    ///
    /// Returns `None` on miss without allocating.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn take_parked(&self, min_bytes: usize) -> Option<Vec<u8>> {
        let (buf, _) =
            self.pop_parked_bytes_deferred(min_bytes, ByteCheckoutPolicy::RawCovering, true)?;
        Some(buf)
    }

    /// Pops a resident `Vec<u8>` with `capacity >= min_bytes` (and `len == 0`)
    /// selecting the smallest compatible parked allocation, or allocates a
    /// fresh page-rounded buffer of [`Self::region_bytes(min_bytes)`] on miss.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn take(&self, min_bytes: usize) -> Vec<u8> {
        if min_bytes == 0 {
            return Vec::new();
        }
        if let Some(buf) = self.take_parked(min_bytes) {
            return buf;
        }
        let want = Self::region_bytes(min_bytes);
        self.record_miss(want);
        Vec::with_capacity(want)
    }

    /// Pops the smallest resident `Vec<u8>` satisfying
    /// `min_bytes <= capacity <= max_bytes`, filtering oversized entries before
    /// removal and never calling `shrink_to` on a reusable hit.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn take_bounded(&self, min_bytes: usize, max_bytes: usize) -> Vec<u8> {
        if min_bytes == 0 {
            return Vec::new();
        }
        let want = Self::region_bytes(min_bytes);
        if min_bytes < REGION_MIN || want > max_bytes {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Vec::with_capacity(min_bytes);
        }
        let policy = if max_bytes == usize::MAX {
            ByteCheckoutPolicy::RawCovering
        } else {
            ByteCheckoutPolicy::MaxBytes(max_bytes)
        };
        if let Some((buf, _)) = self.pop_parked_bytes_deferred(min_bytes, policy, true) {
            return buf;
        }
        self.record_miss(want);
        Vec::with_capacity(want)
    }

    /// Checks out a `Vec<u8>` with `capacity >= min_bytes`, admitting the
    /// actual backing capacity into `reservation` BEFORE releasing the depot's
    /// reservation (on hit) or BEFORE allocating (on miss) so ownership never
    /// has an uncharged gap.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` cannot
    /// admit the backing capacity.
    #[cfg(any(test, feature = "test-support"))]
    pub fn try_take_admitting(
        &self,
        min_bytes: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<u8>> {
        if min_bytes == 0 {
            reservation.sync_exact(0)?;
            return Ok(Vec::new());
        }
        if let Some((buf, charged)) =
            self.pop_parked_bytes_deferred(min_bytes, ByteCheckoutPolicy::RawCovering, false)
        {
            let actual = buf.capacity();
            if let Err(err) = reservation.sync_exact(actual) {
                drop(buf);
                self.release_checkout_charge(charged);
                return Err(err);
            }
            self.release_checkout_charge(charged);
            return Ok(buf);
        }
        let want = Self::region_bytes(min_bytes);
        reservation.sync_exact(want)?;
        self.record_miss(want);
        Ok(Vec::with_capacity(want))
    }

    /// Admits `incoming_bytes` for parking under lock, evicting oldest
    /// entries if needed, and counts a refusal exactly once: a governed
    /// budget or charge refusal as a pressure rejection, a retired depot or
    /// an over-cap ungoverned return as an eviction.
    ///
    /// Returns `false` if the incoming buffer cannot be parked.
    fn admit_park_locked(
        &self,
        state: &mut RegionDepotState,
        incoming_bytes: usize,
        evicted: &mut EvictedBuffers,
    ) -> bool {
        let governed = self.governed_capacity() != 0;
        if state.retired || (!governed && incoming_bytes > self.max_bytes) {
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
            false
        } else if !governed {
            self.evict_to_fit_locked(state, incoming_bytes, evicted);
            true
        } else if self.admit_governed_locked(state, incoming_bytes, evicted) {
            true
        } else {
            self.pressure_rejections
                .fetch_add(1, AtomicOrdering::Relaxed);
            false
        }
    }

    /// Checks the governed half-pool budget and charges `incoming_bytes` to
    /// the depot's reservation, evicting oldest entries if needed.
    ///
    /// Returns `false` if the buffer stays unrecoverably over half the
    /// governed pool or the depot reservation refuses the charge.
    fn admit_governed_locked(
        &self,
        state: &mut RegionDepotState,
        incoming_bytes: usize,
        evicted: &mut EvictedBuffers,
    ) -> bool {
        let Some(pool) = self.pool.as_ref() else {
            return false;
        };
        let half = self.governed_capacity() / 2;
        let beside = self.beside_bytes.load(AtomicOrdering::Acquire);
        let mut cur_parked = self.parked_bytes.load(AtomicOrdering::Relaxed);
        let mut held_after = pool.reserved().saturating_add(incoming_bytes);
        if held_after.saturating_sub(cur_parked.saturating_add(beside)) > half {
            return false;
        }
        while held_after.saturating_sub(beside) > half {
            let Some(freed) = self.evict_oldest_one_locked(state, evicted, true) else {
                break;
            };
            cur_parked = cur_parked.saturating_sub(freed);
            held_after = pool.reserved().saturating_add(incoming_bytes);
        }
        if held_after.saturating_sub(beside) > half {
            return false;
        }
        if let Some(res) = &mut state.reservation {
            if res.try_grow(incoming_bytes).is_err() {
                return false;
            }
            self.reservation_growth_bytes.fetch_add(
                u64::try_from(incoming_bytes).unwrap_or(u64::MAX),
                AtomicOrdering::Relaxed,
            );
        }
        true
    }

    /// Enforces the depot's configured governed soft retention cap (`C / 6`
    /// for general `for_pool` depots, `C / 8` for `GovernedMemoryRoot`) after
    /// inserting a newcomer, keeping a sole newest entry when it fits under the
    /// half-pool budget.
    fn enforce_soft_cap_locked(&self, state: &mut RegionDepotState, evicted: &mut EvictedBuffers) {
        let cap = self.governed_capacity();
        if cap == 0 {
            return;
        }
        let soft = self.soft_retention_bytes();
        while self.parked_bytes.load(AtomicOrdering::Relaxed) > soft
            && self.entries.load(AtomicOrdering::Relaxed) > 1
        {
            if self.evict_oldest_one_locked(state, evicted, true).is_none() {
                break;
            }
        }
    }

    /// Returns `buf` to its [`Self::park_class_of`] bucket when
    /// `buf.capacity() >= REGION_MIN` and the governed half-pool or soft-cap
    /// budget permits parking, evicting oldest parked buffers across all
    /// classes as needed.
    ///
    /// Evicted buffers are dropped after releasing the internal depot lock.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put(&self, buf: Vec<u8>) {
        let cap = buf.capacity();
        self.put_fitted(buf, cap);
    }

    /// Returns `buf` to its [`Self::park_class_of`] bucket while charging its
    /// actual backing capacity against the depot's governed reservation.
    ///
    /// Never undercharges a retained `Vec<u8>`: if `buf.capacity() > fitted_bytes`,
    /// the oversized allocation is dropped immediately (counting one eviction)
    /// rather than parked under a smaller charge.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put_fitted(&self, buf: Vec<u8>, fitted_bytes: usize) {
        let cap = buf.capacity();
        if cap < REGION_MIN || fitted_bytes < REGION_MIN {
            return;
        }
        if cap > fitted_bytes {
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
            return;
        }
        self.put_byte_vecs(std::iter::once(buf));
    }

    /// Evicts oldest parked entries across all classes until
    /// `parked_bytes <= target_bytes` (including removing the sole remaining
    /// entry when `target_bytes == 0`), releasing governed charges and dropping
    /// evicted allocations outside the lock.
    ///
    /// Returns the total capacity in bytes freed.
    pub fn trim_to(&self, target_bytes: usize) -> usize {
        self.trims.fetch_add(1, AtomicOrdering::Relaxed);
        let mut freed_total = 0usize;
        loop {
            let mut evicted = EvictedBuffers::default();
            let mut progress = false;
            #[cfg(any(test, feature = "test-support"))]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock() {
                for _ in 0..4 {
                    if self.parked_bytes.load(AtomicOrdering::Relaxed) <= target_bytes {
                        break;
                    }
                    let Some(freed) = self.evict_oldest_one_locked(&mut state, &mut evicted, true)
                    else {
                        break;
                    };
                    freed_total = freed_total.saturating_add(freed);
                    progress = true;
                }
            }
            drop(evicted);
            if !progress || self.parked_bytes.load(AtomicOrdering::Relaxed) <= target_bytes {
                break;
            }
        }
        freed_total
    }

    /// Evicts every parked entry from this depot, releasing all governed
    /// charges and returning total freed bytes.
    #[cfg(any(test, feature = "test-support"))]
    pub fn trim(&self) -> usize {
        self.trim_to(0)
    }

    /// Scans compatible carrier queues across classes `lo..=hi` (ordered by
    /// ascending size class, then ascending carrier `elem_size`, then LIFO)
    /// and returns `(capacity_bytes, kind, class, idx)` for the smallest
    /// compatible entry, short-circuiting immediately on an exact floor match
    /// or after the lowest non-empty matching class.
    fn find_smallest_aligned_locked(
        &self,
        state: &RegionDepotState,
        kinds: &[usize],
        (lo, hi): (usize, usize),
        (min_bytes, upper): (usize, usize),
    ) -> Option<(usize, usize, usize, usize)> {
        let mut best: Option<(usize, usize, usize, usize)> = None;
        'search: for k in lo..=hi {
            let bit = 1u32 << k;
            let floor_cap = min_bytes.max(Self::class_min_bytes(k));
            for &kind in kinds {
                if (state.aligned_nonempty_mask[kind] & bit) == 0 {
                    continue;
                }
                for (i, (_, b)) in state.aligned_buckets[kind][k].iter().enumerate().rev() {
                    #[cfg(any(test, feature = "test-support"))]
                    self.record_lookup_probe();
                    let cap = b.capacity_bytes();
                    if cap >= min_bytes && cap <= upper && best.is_none_or(|prev| cap < prev.0) {
                        best = Some((cap, kind, k, i));
                        if cap == floor_cap {
                            break 'search;
                        }
                    }
                }
            }
            if best.is_some() {
                break;
            }
        }
        best
    }

    /// Pops the smallest compatible aligned buffer across `kinds` and `lo..=hi`
    /// satisfying `min_bytes <= capacity_bytes <= upper`, preferring the
    /// smallest `(capacity_bytes, elem_size)` rank with LIFO tie-breaking and
    /// `O(1)` exact-floor short-circuiting.
    fn pop_aligned_vec_locked(
        &self,
        state: &mut RegionDepotState,
        kinds: &[usize],
        classes: (usize, usize),
        bounds: (usize, usize),
        release_immediately: bool,
    ) -> Option<(ParkedAlignedBuf, usize)> {
        if state.aligned_kind_mask == 0 {
            return None;
        }
        let (_, kind, k, i) = self.find_smallest_aligned_locked(state, kinds, classes, bounds)?;
        let (_, buf) = Self::pop_deque_at(&mut state.aligned_buckets[kind][k], i)?;
        state.sync_aligned_empty(kind, k);
        let charged = buf.capacity_bytes();
        self.parked_bytes
            .fetch_sub(charged, AtomicOrdering::Relaxed);
        self.entries.fetch_sub(1, AtomicOrdering::Release);
        if release_immediately {
            state.shrink_reservation(charged);
        }
        self.takes.fetch_add(1, AtomicOrdering::Relaxed);
        Some((buf, charged))
    }

    /// Pops the smallest compatible typed fallback buffer from
    /// `state.typed_buckets` across `lo..=hi` satisfying
    /// `min_bytes <= entry.bytes <= upper`, filtering before removal with LIFO
    /// tie-breaking and exact-floor short-circuiting.
    fn pop_typed_vec_locked(
        &self,
        state: &mut RegionDepotState,
        type_id: TypeId,
        (lo, hi): (usize, usize),
        (min_bytes, upper): (usize, usize),
        release_immediately: bool,
    ) -> Option<(Box<dyn Any + Send>, usize)> {
        let mut best: Option<(usize, usize, usize)> = None;
        'search: for k in lo..=hi {
            if let Some(queue) = state.typed_buckets.get(&(type_id, k)) {
                let floor_cap = min_bytes.max(Self::class_min_bytes(k));
                for (i, (_, e)) in queue.iter().enumerate().rev() {
                    #[cfg(any(test, feature = "test-support"))]
                    self.record_lookup_probe();
                    if e.bytes >= min_bytes
                        && e.bytes <= upper
                        && best.is_none_or(|prev| e.bytes < prev.0)
                    {
                        best = Some((e.bytes, k, i));
                        if e.bytes == floor_cap {
                            break 'search;
                        }
                    }
                }
                if best.is_some() {
                    break;
                }
            }
        }
        let (_, k, i) = best?;
        let key = (type_id, k);
        let (_, entry) = Self::pop_deque_at(state.typed_buckets.get_mut(&key)?, i)?;
        if state
            .typed_buckets
            .get(&key)
            .is_some_and(VecDeque::is_empty)
        {
            state.typed_buckets.remove(&key);
        }
        let charged = entry.bytes;
        self.parked_bytes
            .fetch_sub(charged, AtomicOrdering::Relaxed);
        self.entries.fetch_sub(1, AtomicOrdering::Release);
        if release_immediately {
            state.shrink_reservation(charged);
        }
        self.takes.fetch_add(1, AtomicOrdering::Relaxed);
        Some((entry.buf, charged))
    }

    /// Pops the smallest parked `Vec<T>` satisfying `capacity >= min_elems`
    /// and `capacity * size_of::<T>() <= max_bytes`, releasing the depot's
    /// pool reservation immediately when `release_immediately` is `true` or
    /// deferring release until [`Self::release_checkout_charge`] otherwise.
    ///
    /// Oversized allocations are filtered out before removal so they remain
    /// parked for future requests. `Vec<u64>` requests fall back to parked
    /// initialized buffers (cleared in O(1)) so every `u64` consumer reuses them.
    fn pop_parked_vec_deferred<T: Send + 'static>(
        &self,
        min_elems: usize,
        max_bytes: usize,
        release_immediately: bool,
    ) -> Option<(Vec<T>, usize)> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 || self.entries.load(AtomicOrdering::Acquire) == 0 {
            return None;
        }
        let min_bytes = min_elems.checked_mul(elem_size)?;
        if min_bytes < REGION_MIN || min_bytes > max_bytes {
            return None;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let (buf, charged) = self.pop_parked_bytes_deferred(
                min_bytes,
                ByteCheckoutPolicy::MaxBytes(max_bytes),
                release_immediately,
            )?;
            let mut slot = Some(buf);
            let vec = (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<Vec<T>>>()
                .expect("TypeId matched u8")
                .take()
                .expect("slot populated");
            return Some((vec, charged));
        }
        let (lo, hi, upper) = Self::checkout_bounds(min_bytes, max_bytes);
        if let Some(kinds) = ParkedAlignedBuf::compatible_kinds::<T>() {
            #[cfg(any(test, feature = "test-support"))]
            reservation_counters::note_lock_acquire();
            let popped = self.state.lock().ok().and_then(|mut s| {
                self.pop_aligned_vec_locked(
                    &mut s,
                    kinds,
                    (lo, hi),
                    (min_bytes, upper),
                    release_immediately,
                )
            });
            if let Some((carrier, charged)) = popped {
                let mut vec: Vec<T> = carrier.into_vec();
                vec.clear();
                return Some((vec, charged));
            }
        } else {
            let type_id = TypeId::of::<T>();
            #[cfg(any(test, feature = "test-support"))]
            reservation_counters::note_lock_acquire();
            let popped = self.state.lock().ok().and_then(|mut s| {
                self.pop_typed_vec_locked(
                    &mut s,
                    type_id,
                    (lo, hi),
                    (min_bytes, upper),
                    release_immediately,
                )
            });
            if let Some((boxed, charged)) = popped {
                if let Ok(mut vec) = boxed.downcast::<Vec<T>>() {
                    vec.clear();
                    return Some((*vec, charged));
                }
                if !release_immediately {
                    self.release_checkout_charge(charged);
                }
            }
        }
        if TypeId::of::<T>() == TypeId::of::<u64>()
            && let Some((mut buf, charged)) =
                self.pop_initialized_u64_deferred(min_elems, max_bytes, release_immediately)
        {
            buf.clear();
            let mut slot = Some(buf);
            let typed = (&mut slot as &mut dyn Any).downcast_mut::<Option<Vec<T>>>();
            return Some((
                typed.and_then(Option::take).expect("TypeId matched u64"),
                charged,
            ));
        }
        None
    }

    /// Checks out a `Vec<T>` with `capacity >= min_elems`, admitting the
    /// actual checked-out backing capacity into `reservation` BEFORE releasing
    /// the depot's reservation (on hit) or BEFORE allocating (on miss) so
    /// ownership has zero uncharged gap.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` cannot
    /// admit the backing capacity.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn try_take_vec_admitting<T: Send + 'static>(
        &self,
        min_elems: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<T>> {
        self.try_take_vec_covering(min_elems, 1, reservation)
    }

    /// [`Self::try_take_vec_admitting`] that, when `cover > 1`, also reuses a
    /// parked buffer up to `cover` times the requested bytes, so a caller
    /// that uses the whole capacity (an append-only chunk) adopts an already
    /// faulted larger buffer instead of allocating. A covering hit is
    /// admitted before the depot's charge is released and retried once after
    /// the release; a hit still refused is freed and the request falls back
    /// to the exact-size miss path. With `cover <= 1` the depot keeps its
    /// charge until the hit is admitted, so ownership is never uncharged,
    /// and a refused hit is an error.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` cannot
    /// admit an exact-fit hit (`cover <= 1`) or the page-rounded request.
    pub fn try_take_vec_covering<T: Send + 'static>(
        &self,
        min_elems: usize,
        cover: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<T>> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            reservation.sync_exact(0)?;
            return Ok(Vec::new());
        }
        let min_bytes = min_elems.checked_mul(elem_size).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("depot vec byte capacity overflow".to_owned())
        })?;
        if min_bytes < REGION_MIN {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            reservation.sync_exact(min_bytes)?;
            return Ok(Vec::with_capacity(min_elems));
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        let target_bytes = target_elems.saturating_mul(elem_size);
        // `target_bytes < min_bytes + REGION_MIN <= 2 * min_bytes`, so a
        // covering cap never falls below the exact-fit cap.
        let max_bytes = if cover > 1 {
            min_bytes.saturating_mul(cover)
        } else {
            target_bytes
        };
        if let Some((vec, charged)) = self.pop_parked_vec_deferred::<T>(min_elems, max_bytes, false)
        {
            if cover > 1 {
                if let Some(vec) = self.admit_checkout(vec, charged, reservation) {
                    return Ok(vec);
                }
            } else {
                let actual = vec.capacity().saturating_mul(elem_size);
                if let Err(err) = reservation.sync_exact(actual) {
                    drop(vec);
                    self.release_checkout_charge(charged);
                    return Err(err);
                }
                self.release_checkout_charge(charged);
                return Ok(vec);
            }
        }
        reservation.sync_exact(target_bytes)?;
        self.record_miss(want);
        Ok(Vec::with_capacity(target_elems))
    }

    /// Moves a popped parked `vec`, charged `charged` bytes to this depot,
    /// into `reservation`: admits its actual capacity, releases the depot's
    /// charge, and retries the admission once so an exact fit is never
    /// refused for the overlap. Returns `None` after freeing a hit that is
    /// still refused.
    fn admit_checkout<T>(
        &self,
        vec: Vec<T>,
        charged: usize,
        reservation: &mut TrackedReservation,
    ) -> Option<Vec<T>> {
        let actual = vec.capacity().saturating_mul(size_of::<T>());
        let admitted = reservation.sync_exact(actual).is_ok();
        self.release_checkout_charge(charged);
        (admitted || reservation.sync_exact(actual).is_ok()).then_some(vec)
    }

    /// Ensures `vec.len() >= len` without truncating larger initialized prefixes
    /// or re-zeroing already-initialized elements (`0..vec.len()`).
    #[inline]
    fn ensure_u64_len(mut vec: Vec<u64>, len: usize) -> Vec<u64> {
        if vec.len() < len {
            vec.resize(len, 0);
        }
        vec
    }

    fn alloc_initialized_u64(cap_elems: usize, len: usize) -> DataFusionResult<Vec<u64>> {
        let mut vec = Vec::new();
        vec.try_reserve_exact(cap_elems).map_err(|e| {
            DataFusionError::ResourcesExhausted(format!("depot u64 alloc failed: {e}"))
        })?;
        vec.resize(len, 0);
        Ok(vec)
    }

    /// Pops the smallest parked initialized `Vec<u64>` satisfying
    /// `capacity * 8 in [min_bytes, max_bytes]` without clearing `len`.
    fn pop_initialized_u64_deferred(
        &self,
        min_elems: usize,
        max_bytes: usize,
        release_immediately: bool,
    ) -> Option<(Vec<u64>, usize)> {
        let elem_size = size_of::<u64>();
        if min_elems == 0 || self.entries.load(AtomicOrdering::Acquire) == 0 {
            return None;
        }
        let min_bytes = min_elems.checked_mul(elem_size)?;
        if min_bytes < REGION_MIN || min_bytes > max_bytes {
            return None;
        }
        let (lo, hi, upper) = Self::checkout_bounds(min_bytes, max_bytes);
        #[cfg(any(test, feature = "test-support"))]
        reservation_counters::note_lock_acquire();
        let mut state = self.state.lock().ok()?;
        let mut best: Option<(usize, usize, usize)> = None;
        'search: for k in lo..=hi {
            if (state.initialized_u64_mask & (1u32 << k)) == 0 {
                continue;
            }
            let floor_cap = min_bytes.max(Self::class_min_bytes(k));
            for (i, (_, b)) in state.initialized_u64[k].iter().enumerate().rev() {
                #[cfg(any(test, feature = "test-support"))]
                self.record_lookup_probe();
                let cap = b.capacity().saturating_mul(elem_size);
                if cap >= min_bytes && cap <= upper && best.is_none_or(|prev| cap < prev.0) {
                    best = Some((cap, k, i));
                    if cap == floor_cap {
                        break 'search;
                    }
                }
            }
            if best.is_some() {
                break;
            }
        }
        let (_, k, i) = best?;
        let (_, buf) = Self::pop_deque_at(&mut state.initialized_u64[k], i)?;
        state.sync_initialized_u64_empty(k);
        let charged = buf.capacity().saturating_mul(elem_size);
        self.parked_bytes
            .fetch_sub(charged, AtomicOrdering::Relaxed);
        self.entries.fetch_sub(1, AtomicOrdering::Release);
        if release_immediately {
            state.shrink_reservation(charged);
        }
        self.takes.fetch_add(1, AtomicOrdering::Relaxed);
        Some((buf, charged))
    }

    /// Attempts to admit a parked initialized or aligned `Vec<u64>` matching
    /// `[min_elems * 8, cover_max]` into `reservation` before releasing the
    /// depot's charge. A refused hit releases that charge and retries once, so
    /// an exact fit is not refused for the overlap; a hit still refused is
    /// freed, and an oversized one moves on to the aligned buckets.
    ///
    /// Returns `None` when nothing parked is admitted.
    fn try_admit_parked_u64(
        &self,
        min_elems: usize,
        target_bytes: usize,
        cover_max: usize,
        reservation: &mut TrackedReservation,
    ) -> Option<Vec<u64>> {
        let elem_size = size_of::<u64>();
        for from_init in [true, false] {
            let popped = if from_init {
                self.pop_initialized_u64_deferred(min_elems, cover_max, false)
            } else {
                self.pop_parked_vec_deferred::<u64>(min_elems, cover_max, false)
            };
            let Some((vec, charged)) = popped else {
                continue;
            };
            let actual = vec.capacity().saturating_mul(elem_size);
            if let Some(vec) = self.admit_checkout(vec, charged, reservation) {
                return Some(Self::ensure_u64_len(vec, min_elems));
            }
            if actual <= target_bytes {
                return None;
            }
        }
        None
    }

    /// Checks out an initialized `Vec<u64>` with `len() >= min_words` (reusing
    /// parked initialized `u64` buffers up to `2x` covering capacity without
    /// full-buffer zeroing, then parked aligned `u64` buffers), admitting full
    /// `capacity() * 8` into `reservation` before releasing depot charge or
    /// allocating. A miss whose page-rounded size is refused allocates exactly
    /// `min_words`. Callers slice `&mut buf[..min_words]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admission or
    /// allocation fails.
    pub fn try_take_initialized_u64_vec(
        &self,
        min_words: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<u64>> {
        let elem_size = size_of::<u64>();
        if min_words == 0 {
            reservation.sync_exact(0)?;
            return Ok(Vec::new());
        }
        let min_bytes = min_words.checked_mul(elem_size).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("depot u64 byte capacity overflow".to_owned())
        })?;
        if min_bytes < REGION_MIN {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            reservation.sync_exact(min_bytes)?;
            return Self::alloc_initialized_u64(min_words, min_words);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_words);
        let target_bytes = target_elems.saturating_mul(elem_size);
        let cover_max = target_bytes.saturating_mul(2).max(target_bytes);
        if let Some(vec) =
            self.try_admit_parked_u64(min_words, target_bytes, cover_max, reservation)
        {
            return Ok(vec);
        }
        let alloc_elems = if reservation.sync_exact(target_bytes).is_ok() {
            target_elems
        } else {
            reservation.sync_exact(min_bytes)?;
            min_words
        };
        self.record_miss(want);
        let vec = Self::alloc_initialized_u64(alloc_elems, min_words)?;
        let actual = vec.capacity().saturating_mul(elem_size);
        if actual > reservation.reserved() {
            reservation.sync_exact(actual)?;
        }
        Ok(vec)
    }

    /// Checks out one empty `Vec<u64>` with `capacity >= words[i]` per entry
    /// (`0` stays unallocated), reusing parked buffers up to `2x` their
    /// page-rounded size, then admits `kept_bytes` plus the combined actual
    /// capacity into `reservation` with one exact sync before releasing the
    /// depot's charge. A refused covering hit is dropped and the exact
    /// capacity retried once before declining; allocator slack beyond the
    /// requested capacity is admitted before returning.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if exact admission is
    /// refused or allocation fails.
    pub fn try_take_u64_vecs_admitting<const N: usize>(
        &self,
        words: [usize; N],
        kept_bytes: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<[Vec<u64>; N]> {
        let mut charged = 0;
        let mut vecs = words.map(|w| {
            let cover = Self::region_bytes(w.saturating_mul(8)).saturating_mul(2);
            self.pop_parked_vec_deferred::<u64>(w, cover, false)
                .map_or_else(Vec::new, |(v, c)| {
                    charged += c;
                    v
                })
        });
        let admit = |vecs: &[Vec<u64>; N], res: &mut TrackedReservation| {
            let zipped = vecs.iter().zip(words);
            let total = zipped.fold(0, |acc: usize, (v, w)| {
                acc.saturating_add(v.capacity().max(w))
            });
            res.sync_exact(kept_bytes.saturating_add(total.saturating_mul(8)))
        };
        let mut admitted = admit(&vecs, reservation);
        if admitted.is_err() && charged > 0 {
            vecs = std::array::from_fn(|_| Vec::new());
            self.release_checkout_charge(core::mem::take(&mut charged));
            admitted = admit(&vecs, reservation);
        }
        self.release_checkout_charge(charged);
        admitted?;
        for (vec, w) in vecs
            .iter_mut()
            .zip(words)
            .filter(|(v, w)| v.capacity() < *w)
        {
            if w.saturating_mul(8) < REGION_MIN {
                self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            } else {
                self.record_miss(w.saturating_mul(8));
            }
            vec.try_reserve_exact(w).map_err(|e| {
                DataFusionError::ResourcesExhausted(format!("depot u64 alloc failed: {e}"))
            })?;
        }
        admit(&vecs, reservation)?;
        Ok(vecs)
    }

    /// Checks out an initialized `Vec<u64>` of length `>= min_elems` within
    /// `max_bytes` for callers whose outer `TrackedReservation` pre-admitted it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if allocation fails.
    pub fn try_take_initialized_u64_bounded(
        &self,
        min_elems: usize,
        max_bytes: usize,
    ) -> DataFusionResult<Vec<u64>> {
        let elem_size = size_of::<u64>();
        if min_elems == 0 {
            return Ok(Vec::new());
        }
        let min_bytes = min_elems.checked_mul(elem_size).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("depot u64 byte capacity overflow".to_owned())
        })?;
        if min_bytes < REGION_MIN || Self::pooled_vec_capacity_bytes::<u64>(min_elems) > max_bytes {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Self::alloc_initialized_u64(min_elems, min_elems);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((vec, _)) = self
            .pop_initialized_u64_deferred(min_elems, max_bytes, true)
            .or_else(|| self.pop_parked_vec_deferred::<u64>(min_elems, max_bytes, true))
        {
            return Ok(Self::ensure_u64_len(vec, min_elems));
        }
        self.record_miss(want);
        Self::alloc_initialized_u64(target_elems, min_elems)
    }

    /// Parks an initialized `Vec<u64>` without clearing `len` so subsequent
    /// checkouts reuse faulted pages and avoid redundant full-buffer zeroing.
    pub fn put_initialized_u64_vec(&self, buf: Vec<u64>) {
        self.put_initialized_u64s(std::iter::once(buf));
    }

    /// Parks a batch of initialized `Vec<u64>` buffers without clearing `len`
    /// under at most one depot lock acquisition taken on the first parkable
    /// buffer, staging nothing on the heap and dropping evicted or rejected
    /// buffers outside the lock.
    pub fn put_initialized_u64s(&self, vecs: impl IntoIterator<Item = Vec<u64>>) {
        let mut evicted = EvictedBuffers::default();
        let mut guard = None;
        for mut buf in vecs {
            let cap_bytes = buf.capacity().saturating_mul(size_of::<u64>());
            if cap_bytes < REGION_MIN {
                continue;
            }
            let Some(state) = guard.get_or_insert_with(|| self.lock_state()) else {
                break;
            };
            if self.admit_park_locked(state, cap_bytes, &mut evicted) {
                state.push_initialized_u64(Self::park_class_of(cap_bytes), buf);
                self.note_parked_locked(state, cap_bytes, &mut evicted);
            } else {
                buf.clear();
                evicted.push_aligned(ParkedAlignedBuf::U64(buf));
            }
        }
        drop(guard);
        drop(evicted);
    }

    /// Pops the smallest compatible resident `Vec<T>` with
    /// `capacity >= min_elems` (and `len == 0`) when
    /// `min_elems * size_of::<T>() >= REGION_MIN`, or allocates a fresh
    /// page-rounded `Vec<T>` on miss. Never performs `shrink_to` on a reusable
    /// hit.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn take_vec<T: Send + 'static>(&self, min_elems: usize) -> Vec<T> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return Vec::new();
        }
        let Some(min_bytes) = min_elems.checked_mul(elem_size) else {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Vec::with_capacity(min_elems);
        };
        if min_bytes < REGION_MIN {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Vec::with_capacity(min_elems);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((vec, _)) = self.pop_parked_vec_deferred::<T>(min_elems, usize::MAX, true) {
            return vec;
        }
        self.record_miss(want);
        Vec::with_capacity(target_elems)
    }

    /// Pops the smallest compatible resident `Vec<T>` satisfying
    /// `capacity >= min_elems` and `capacity * size_of::<T>() <= max_bytes`,
    /// filtering oversized buffers before removal and never calling `shrink_to`
    /// on a reusable hit.
    #[must_use]
    pub fn take_vec_bounded<T: Send + 'static>(
        &self,
        min_elems: usize,
        max_bytes: usize,
    ) -> Vec<T> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return Vec::new();
        }
        let Some(min_bytes) = min_elems.checked_mul(elem_size) else {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Vec::with_capacity(min_elems);
        };
        if min_bytes < REGION_MIN || Self::pooled_vec_capacity_bytes::<T>(min_elems) > max_bytes {
            self.bypasses.fetch_add(1, AtomicOrdering::Relaxed);
            return Vec::with_capacity(min_elems);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((vec, _)) = self.pop_parked_vec_deferred::<T>(min_elems, max_bytes, true) {
            return vec;
        }
        self.record_miss(want);
        Vec::with_capacity(target_elems)
    }

    /// Clears `vec` (dropping all elements immediately) and parks its backing
    /// allocation exactly as a one-buffer [`Self::put_vecs`] batch.
    pub fn put_vec<T: Send + 'static>(&self, vec: Vec<T>) {
        self.put_vecs(std::iter::once(vec));
    }

    /// Clears and parks a batch of `Vec<T>` buffers whose byte capacities are
    /// at least [`REGION_MIN`], acquiring the internal depot lock **once** for
    /// the entire batch while preserving ordered latest-entry retention.
    ///
    /// Evicted and rejected buffers are dropped outside the lock.
    ///
    /// # Panics
    ///
    /// Panics only if an internal type-id invariant is violated (unreachable
    /// under valid Rust type identity).
    pub fn put_vecs<T: Send + 'static>(&self, vecs: impl IntoIterator<Item = Vec<T>>) {
        let elem_size = size_of::<T>();
        if elem_size == 0 {
            return;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            self.put_byte_vecs(vecs);
        } else {
            self.put_non_byte_vecs(elem_size, vecs);
        }
    }

    /// Clears and parks a batch of `Vec<u8>` buffers under at most one depot
    /// lock acquisition, staging nothing on the heap and dropping evicted and
    /// rejected buffers outside the lock.
    fn put_byte_vecs<T: Send + 'static>(&self, vecs: impl IntoIterator<Item = Vec<T>>) {
        let mut evicted = EvictedBuffers::default();
        let mut guard = None;
        for vec in vecs {
            let mut slot = Some(vec);
            let mut buf = (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<Vec<u8>>>()
                .expect("TypeId matched u8")
                .take()
                .expect("slot populated");
            let cap = buf.capacity();
            if cap < REGION_MIN {
                continue;
            }
            buf.clear();
            let Some(state) = guard.get_or_insert_with(|| self.lock_state()) else {
                break;
            };
            if self.admit_park_locked(state, cap, &mut evicted) {
                state.push_byte_buf(Self::park_class_of(cap), buf, cap);
                self.note_parked_locked(state, cap, &mut evicted);
            } else {
                evicted.push_bytes(buf);
            }
        }
        drop(guard);
        drop(evicted);
    }

    /// Clears and parks a batch of non-byte `Vec<T>` buffers into alignment or
    /// typed buckets, staging nothing on the heap. Elements are always dropped
    /// outside the depot lock, so the lock is taken once per batch for
    /// trivially droppable `T` and once per buffer otherwise.
    fn put_non_byte_vecs<T: Send + 'static>(
        &self,
        elem_size: usize,
        vecs: impl IntoIterator<Item = Vec<T>>,
    ) {
        let mut evicted = EvictedBuffers::default();
        let mut guard = None;
        for mut vec in vecs {
            if vec.capacity().saturating_mul(elem_size) < REGION_MIN {
                continue;
            }
            vec.clear();
            let Some(state) = guard.get_or_insert_with(|| self.lock_state()) else {
                break;
            };
            match ParkedAlignedBuf::try_from_empty_vec(vec) {
                Ok(carrier) => self.park_aligned_locked(state, carrier, &mut evicted),
                Err(vec) => self.park_typed_locked(state, vec, &mut evicted),
            }
            if std::mem::needs_drop::<T>() {
                // Release before the next iterator step or destructor can re-enter this depot.
                guard = None;
            }
        }
        drop(guard);
        drop(evicted);
    }

    /// Parks one canonical-alignment carrier under the held depot lock, or
    /// hands it to `evicted` when too small or refused.
    fn park_aligned_locked(
        &self,
        state: &mut RegionDepotState,
        carrier: ParkedAlignedBuf,
        evicted: &mut EvictedBuffers,
    ) {
        let bytes = carrier.capacity_bytes();
        if bytes >= REGION_MIN && self.admit_park_locked(state, bytes, evicted) {
            let kind = carrier.kind_index();
            state.push_aligned_buf(kind, Self::park_class_of(bytes), carrier);
            self.note_parked_locked(state, bytes, evicted);
        } else {
            evicted.push_aligned(carrier);
        }
    }

    /// Parks one fallback typed `Vec<T>` under the held depot lock, or hands
    /// it to `evicted` when refused.
    fn park_typed_locked<T: Send + 'static>(
        &self,
        state: &mut RegionDepotState,
        vec: Vec<T>,
        evicted: &mut EvictedBuffers,
    ) {
        let bytes = vec.capacity().saturating_mul(size_of::<T>());
        if self.admit_park_locked(state, bytes, evicted) {
            let stamp = state.next_stamp();
            let key = (TypeId::of::<T>(), Self::park_class_of(bytes));
            let entry = TypedParkedBuf {
                bytes,
                buf: Box::new(vec),
            };
            state
                .typed_buckets
                .entry(key)
                .or_default()
                .push_back((stamp, entry));
            self.note_parked_locked(state, bytes, evicted);
        } else {
            evicted.push_typed(Box::new(vec));
        }
    }

    /// Accounts `bytes` just parked in `state`, then enforces soft retention.
    fn note_parked_locked(
        &self,
        state: &mut RegionDepotState,
        bytes: usize,
        evicted: &mut EvictedBuffers,
    ) {
        self.parked_bytes.fetch_add(bytes, AtomicOrdering::Relaxed);
        self.returned_bytes.fetch_add(
            u64::try_from(bytes).unwrap_or(u64::MAX),
            AtomicOrdering::Relaxed,
        );
        self.entries.fetch_add(1, AtomicOrdering::Release);
        self.enforce_soft_cap_locked(state, evicted);
    }

    /// Locks the parked state, noting the acquisition in tests; `None` when
    /// the lock is poisoned.
    fn lock_state(&self) -> Option<MutexGuard<'_, RegionDepotState>> {
        #[cfg(any(test, feature = "test-support"))]
        reservation_counters::note_lock_acquire();
        self.state.lock().ok()
    }

    /// Pops the single globally oldest parked entry across all non-empty queues,
    /// updating `parked_bytes`, `entries`, and the depot's pool reservation.
    fn evict_oldest_one_locked(
        &self,
        state: &mut RegionDepotState,
        evicted: &mut EvictedBuffers,
        count_eviction: bool,
    ) -> Option<usize> {
        /// Identifies the globally oldest parked entry across all queues.
        enum OldestEntry {
            /// Oldest entry lives in a byte-buffer class queue.
            Bytes(usize, u64),
            /// Oldest entry lives in a carrier-kind aligned class queue.
            Aligned(usize, usize, u64),
            /// Oldest entry lives in a fallback typed `Vec<T>` class queue.
            Typed((TypeId, usize), u64),
            /// Oldest entry lives in an initialized `Vec<u64>` class queue.
            InitializedU64(usize, u64),
        }

        let mut oldest: Option<OldestEntry> = None;
        let stamp_of = |e: &OldestEntry| match *e {
            OldestEntry::Bytes(_, s)
            | OldestEntry::Aligned(_, _, s)
            | OldestEntry::Typed(_, s)
            | OldestEntry::InitializedU64(_, s) => s,
        };
        let mut mask = state.byte_nonempty_mask;
        while mask != 0 {
            let class = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(&(stamp, _, _)) = state.buckets[class].front()
                && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
            {
                oldest = Some(OldestEntry::Bytes(class, stamp));
            }
        }
        let mut kind_mask = state.aligned_kind_mask;
        while kind_mask != 0 {
            let kind = kind_mask.trailing_zeros() as usize;
            kind_mask &= kind_mask - 1;
            let mut class_mask = state.aligned_nonempty_mask[kind];
            while class_mask != 0 {
                let class = class_mask.trailing_zeros() as usize;
                class_mask &= class_mask - 1;
                if let Some(&(stamp, _)) = state.aligned_buckets[kind][class].front()
                    && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
                {
                    oldest = Some(OldestEntry::Aligned(kind, class, stamp));
                }
            }
        }
        for (&key, queue) in &state.typed_buckets {
            if let Some(&(stamp, _)) = queue.front()
                && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
            {
                oldest = Some(OldestEntry::Typed(key, stamp));
            }
        }
        let mut init_mask = state.initialized_u64_mask;
        while init_mask != 0 {
            let class = init_mask.trailing_zeros() as usize;
            init_mask &= init_mask - 1;
            if let Some(&(stamp, _)) = state.initialized_u64[class].front()
                && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
            {
                oldest = Some(OldestEntry::InitializedU64(class, stamp));
            }
        }
        let freed = match oldest? {
            OldestEntry::Bytes(class, _) => {
                let (_, buf, charged) = state.buckets[class].pop_front()?;
                if state.buckets[class].is_empty() {
                    state.byte_nonempty_mask &= !(1u32 << class);
                }
                evicted.push_bytes(buf);
                charged
            }
            OldestEntry::Aligned(kind, class, _) => {
                let (_, buf) = state.aligned_buckets[kind][class].pop_front()?;
                state.sync_aligned_empty(kind, class);
                let freed = buf.capacity_bytes();
                evicted.push_aligned(buf);
                freed
            }
            OldestEntry::Typed(key, _) => {
                let queue = state.typed_buckets.get_mut(&key)?;
                let (_, entry) = queue.pop_front()?;
                let freed = entry.bytes;
                evicted.push_typed(entry.buf);
                if queue.is_empty() {
                    state.typed_buckets.remove(&key);
                }
                freed
            }
            OldestEntry::InitializedU64(class, _) => {
                let (_, mut buf) = state.initialized_u64[class].pop_front()?;
                state.sync_initialized_u64_empty(class);
                let freed = buf.capacity().saturating_mul(size_of::<u64>());
                buf.clear();
                evicted.push_aligned(ParkedAlignedBuf::U64(buf));
                freed
            }
        };
        self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
        self.entries.fetch_sub(1, AtomicOrdering::Release);
        state.shrink_reservation(freed);
        if count_eviction {
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
        }
        Some(freed)
    }

    /// Evicts oldest parked entries across all byte, aligned, and fallback
    /// typed size classes until `parked_bytes + incoming_bytes <= self.max_bytes`,
    /// collecting evicted buffers so callers drop them outside the lock.
    fn evict_to_fit_locked(
        &self,
        state: &mut RegionDepotState,
        incoming_bytes: usize,
        evicted: &mut EvictedBuffers,
    ) {
        let mut cur_parked = self.parked_bytes.load(AtomicOrdering::Relaxed);
        while cur_parked.saturating_add(incoming_bytes) > self.max_bytes {
            let Some(freed) = self.evict_oldest_one_locked(state, evicted, true) else {
                break;
            };
            cur_parked = cur_parked.saturating_sub(freed);
        }
    }
}

/// RAII initialized `Vec<u64>` leased from a [`RegionDepot`] and governed by
/// [`TrackedReservation`], parking initialized pages back in that depot
/// before releasing the reservation on drop.
#[cfg(any(test, feature = "test-support"))]
pub struct PooledInitializedU64 {
    /// Backing initialized `u64` buffer returned without clearing on drop.
    pub buf: Vec<u64>,
    /// Depot the lease came from and parks back into.
    region: Arc<RegionDepot>,
    /// Query-owned reservation dropped after parking [`Self::buf`].
    res: TrackedReservation,
}

#[cfg(any(test, feature = "test-support"))]
impl PooledInitializedU64 {
    /// Leases an initialized `Vec<u64>` with `len() >= min_words` from
    /// `region` (production passes [`RegionDepot::governing`] of `pool`),
    /// charging `pool` its class-rounded capacity first and never reusing a
    /// larger parked buffer, so concurrent leases sized by one plan stay
    /// within the bytes it budgeted.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admission or
    /// allocation fails; nothing stays charged on refusal.
    pub fn try_take(
        region: Arc<RegionDepot>,
        min_words: usize,
        name: impl Into<String>,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let max_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(min_words);
        let mut res = TrackedReservation::new(name, pool);
        res.sync_exact(max_bytes)?;
        let buf = region.try_take_initialized_u64_bounded(min_words, max_bytes)?;
        Ok(Self { buf, region, res })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for PooledInitializedU64 {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.buf);
        if !std::thread::panicking() && buf.capacity() > 0 {
            self.region.put_initialized_u64_vec(buf);
        }
        let _ = &self.res;
    }
}

/// RAII [`PooledVec<'a, u8>`] byte buffer over [`RegionDepot`]'s size-classed
/// `Vec<u8>` buckets, governed by a query-owned [`TrackedReservation`].
#[cfg(any(test, feature = "test-support"))]
pub type PooledBytes<'a> = PooledVec<'a, u8>;

/// RAII typed `Vec<T>` leased from a [`RegionDepot`] and governed by a
/// query-owned [`TrackedReservation`].
///
/// The full allocated byte capacity (`capacity * size_of::<T>()`) is charged
/// against the query's [`MemoryPool`] while in use. Dropping releases the
/// [`TrackedReservation`] **before** returning the cleared backing allocation
/// to [`RegionDepot`], guaranteeing `pool.reserved() == 0` on normal
/// completion, OOM, and cancellation.
#[cfg(any(test, feature = "test-support"))]
pub struct PooledVec<'a, T: Send + 'static> {
    /// Backing typed vector returned to [`Self::depot`] on drop.
    vec: Vec<T>,
    /// Query-owned reservation dropped before returning [`Self::vec`].
    reservation: Option<TrackedReservation>,
    /// Target depot receiving [`Self::vec`] on drop.
    depot: &'a RegionDepot,
}

#[cfg(any(test, feature = "test-support"))]
impl<'a, T: Send + 'static> PooledVec<'a, T> {
    /// Leases a `Vec<T>` with capacity for at least `min_elems` elements from
    /// `depot`, admitting its full byte capacity against `pool` under `name`
    /// with continuous reservation ownership (target reservation is grown
    /// before any depot charge is released).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `pool` cannot admit the vector's byte capacity.
    pub fn try_take(
        depot: &'a RegionDepot,
        min_elems: usize,
        name: impl Into<String>,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let reservation = TrackedReservation::new(name, pool);
        Self::try_take_with_reservation(depot, min_elems, reservation)
    }

    /// Leases a `Vec<T>` with capacity for at least `min_elems` elements from
    /// `depot`, charging its full byte capacity against a live
    /// [`MergePhaseGrant`] with continuous reservation ownership.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `grant` cannot admit the vector's byte capacity.
    #[cfg(any(test, feature = "test-support"))]
    pub fn try_take_in_grant(
        depot: &'a RegionDepot,
        min_elems: usize,
        grant: &Arc<MergePhaseGrant>,
    ) -> DataFusionResult<Self> {
        let reservation = TrackedReservation::within_grant(Arc::clone(grant));
        Self::try_take_with_reservation(depot, min_elems, reservation)
    }

    /// Internal shared checkout path that admits the actual checked-out
    /// backing capacity into `reservation` before releasing the depot's charge
    /// (on hit) or before allocating (on miss) so ownership is never uncharged.
    fn try_take_with_reservation(
        depot: &'a RegionDepot,
        min_elems: usize,
        mut reservation: TrackedReservation,
    ) -> DataFusionResult<Self> {
        let vec = depot.try_take_vec_admitting::<T>(min_elems, &mut reservation)?;
        Ok(Self {
            vec,
            reservation: Some(reservation),
            depot,
        })
    }

    /// Returns the number of bytes currently reserved for this vector.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, TrackedReservation::reserved)
    }

    /// Returns the allocated element capacity of this vector.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.vec.capacity()
    }
}

#[cfg(test)]
impl PooledBytes<'_> {
    /// Appends `slice` to this byte buffer, pre-admitting any capacity growth
    /// against the query's [`TrackedReservation`] before mutating.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// growing the backing buffer exceeds the query memory pool.
    pub(crate) fn try_extend_from_slice(&mut self, slice: &[u8]) -> DataFusionResult<()> {
        let needed = self.vec.len().saturating_add(slice.len());
        if needed > self.vec.capacity() {
            let old_cap = self.vec.capacity();
            let next_target = RegionDepot::region_bytes(old_cap.saturating_mul(2).max(needed));
            let next_buf = if let Some((buf, charged)) = self.depot.pop_parked_bytes_deferred(
                next_target,
                ByteCheckoutPolicy::MaxBytes(next_target),
                false,
            ) {
                let actual_overlap = old_cap.saturating_add(buf.capacity());
                if let Some(res) = self.reservation.as_mut()
                    && let Err(err) = res.try_grow_to(actual_overlap)
                {
                    drop(buf);
                    self.depot.release_checkout_charge(charged);
                    return Err(err);
                }
                self.depot.release_checkout_charge(charged);
                buf
            } else {
                let overlap_peak = old_cap.saturating_add(next_target);
                if let Some(res) = self.reservation.as_mut() {
                    res.try_grow_to(overlap_peak)?;
                }
                self.depot.allocs.fetch_add(1, AtomicOrdering::Relaxed);
                Vec::with_capacity(next_target)
            };
            let mut next_buf = next_buf;
            next_buf.extend_from_slice(&self.vec);
            let old = std::mem::replace(&mut self.vec, next_buf);
            let held = self
                .reservation
                .as_ref()
                .map_or(0, TrackedReservation::reserved);
            self.depot.parking_beside(held, || self.depot.put(old));
            if let Some(res) = self.reservation.as_mut() {
                res.sync_exact(self.vec.capacity())?;
            }
        }
        self.vec.extend_from_slice(slice);
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<T: Send + 'static> Deref for PooledVec<'_, T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.vec
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<T: Send + 'static> DerefMut for PooledVec<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.vec
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<T: Send + 'static> Drop for PooledVec<'_, T> {
    fn drop(&mut self) {
        // Drop all `T` elements (and any inner heap allocations they own)
        // while the query's `TrackedReservation` is still live.
        self.vec.clear();
        let vec = std::mem::take(&mut self.vec);
        if std::thread::panicking() {
            // During unwind, free the backing allocation immediately while
            // `self.reservation` is still live, then release the reservation.
            drop(vec);
            let _ = self.reservation.take();
            return;
        }
        // Transfer ownership continuously: park (and charge the depot's
        // reservation, or drop immediately if rejected) WHILE `self.reservation`
        // is still live, then release `self.reservation`.
        let held = self
            .reservation
            .as_ref()
            .map_or(0, TrackedReservation::reserved);
        self.depot.parking_beside(held, || self.depot.put_vec(vec));
        let _ = self.reservation.take();
    }
}

/// Test-only per-thread and cross-thread counters for [`TrackedReservation`]
/// pool traffic.
///
/// Compiled only under `cfg(test)` or the `test-support` feature, so
/// production reservations carry no counter fields, branches, or atomics.
#[cfg(any(test, feature = "test-support"))]
pub use stream::reservation_counters;
#[cfg(any(test, feature = "test-support"))]
pub use stream::reservation_counters::{
    ReservationCounts, ReservationScope, count_reservation_work,
};

/// Maximum single-owner region byte budget (`u32::MAX & !7`, 8-byte aligned),
/// bounding region sizing only by addressable 32-bit offsets when the query
/// [`MemoryPool`] has no finite ceiling.
pub(crate) const MAX_OWNER_REGION_BYTES: usize = (u32::MAX as usize) & !7;

/// Conservative total working-set fallback (`64 MiB`) used by
/// [`MergePhaseGrant::acquire`] when the query [`MemoryPool`] reports
/// [`MemoryLimit::Unknown`] and the caller does not specify an explicit
/// `requested_working_bytes`.
///
/// Prevents treating an unknown memory limit as a free multi-GiB grant while
/// still permitting bounded merge progress when the underlying pool admits it.
pub const UNKNOWN_POOL_FALLBACK_GRANT_BYTES: usize = 64 * 1024 * 1024;

/// Maximum admission retries when a sibling thread concurrently consumes
/// headroom from a finite [`MemoryPool`] between sampling and reservation.
const MAX_FINITE_ADMISSION_ATTEMPTS: usize = 4;

/// Immutable, `Copy` per-owner working-set share derived once from a
/// [`MergePhaseGrant`].
///
/// Passed down into outer and nested inner merge helpers so concurrent owners
/// divide the pre-admitted phase budget cleanly without re-sampling
/// `MemoryPool::reserved()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnerRegionShare {
    /// 8-byte-aligned working-set byte budget assigned to one active owner,
    /// capped at [`MAX_OWNER_REGION_BYTES`].
    pub(super) bytes: usize,
    /// Total active concurrent owners sharing the parent phase budget.
    pub(super) owner_count: usize,
}

impl OwnerRegionShare {
    /// Returns this owner's 8-byte-aligned working-set byte budget.
    #[inline]
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Returns the total active owner concurrency represented by this share.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn owner_count(&self) -> usize {
        self.owner_count
    }

    /// Divides this owner share evenly across `inner_owners` nested parallel
    /// owners without re-sampling the query [`MemoryPool`].
    ///
    /// The resulting byte budget is 8-byte aligned (`& !7`) and preserves
    /// `sub.bytes() * sub.owner_count() <= self.bytes() * self.owner_count()`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub const fn sub_share(&self, inner_owners: usize) -> Self {
        let inner = if inner_owners == 0 { 1 } else { inner_owners };
        Self {
            bytes: (self.bytes / inner) & !7,
            owner_count: self.owner_count.saturating_mul(inner),
        }
    }

    /// Computes an immutable per-owner working-set ceiling from `pool`'s
    /// remaining headroom without mutating or reserving against `pool`.
    ///
    /// Used when planning partition fanout before ingest. Merge execution uses the admitted grant.
    #[must_use]
    pub fn from_pool_headroom(
        pool: &Arc<dyn MemoryPool>,
        active_owners: usize,
        retained_bytes: usize,
    ) -> Self {
        let owners = active_owners.max(1);
        let bytes = match pool.memory_limit() {
            MemoryLimit::Finite(limit) => {
                let avail = limit
                    .saturating_sub(pool.reserved())
                    .saturating_sub(retained_bytes);
                let working = avail / 2;
                (working / owners).min(MAX_OWNER_REGION_BYTES) & !7
            }
            MemoryLimit::Infinite => MAX_OWNER_REGION_BYTES,
            MemoryLimit::Unknown => {
                let avail = UNKNOWN_POOL_FALLBACK_GRANT_BYTES
                    .saturating_sub(pool.reserved())
                    .saturating_sub(retained_bytes);
                (avail / owners).min(MAX_OWNER_REGION_BYTES) & !7
            }
        };
        Self {
            bytes,
            owner_count: owners,
        }
    }
}

#[path = "memory_depot_reclaim.rs"]
mod depot_reclaim;

#[path = "memory_phase_grant.rs"]
mod phase_grant;
pub use phase_grant::MergePhaseGrant;

#[path = "memory_stream.rs"]
mod stream;
pub use stream::TrackedReservation;
#[cfg(any(test, feature = "test-support"))]
pub use stream::try_estimate_flat_tag_table_bytes;
use stream::{ALIGNED_CARRIER_KINDS, EvictedBuffers, ParkedAlignedBuf, TypedParkedBuf};
pub use stream::{
    CancelOnDropGuard, IngestReservationPool, RetainedBatchStream, RetainedBatches,
    abort_and_drain_join_set, estimate_flat_tag_table_bytes, flat_tag_table_next_growth_peak,
    pool_available_bytes, vec_growth_bytes_for,
};
#[cfg(any(test, feature = "test-support"))]
pub use stream::{GovernedMemoryPool, reclaim_target_bytes};

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;

/// Covering checkout bounds, kept beside `memory_tests` (at its file-size
/// limit).
#[cfg(test)]
mod covering_tests {
    use std::sync::Arc;

    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use super::{RegionDepot, TrackedReservation};

    /// Covering checkout of 600 words (4,800 B, page-rounded to 1,024 words)
    /// at twice the request adopts a parked 1,152-word buffer but never the
    /// parked 2,048-word one, which exceeds twice the requested 4,800 B.
    ///
    /// # Panics
    ///
    /// Panics if a checkout fails, reuses a buffer above twice the request,
    /// or charges other than its capacity.
    #[test]
    fn covering_checkout_caps_reuse_at_twice_the_requested_bytes() {
        let raw: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
        let (depot, pool) = RegionDepot::for_pool(raw);
        depot.put_vec(Vec::<u64>::with_capacity(1_152));
        depot.put_vec(Vec::<u64>::with_capacity(2_048));
        let mut res = TrackedReservation::new("cover_hit", &pool);
        let hit = depot
            .try_take_vec_covering::<u64>(600, 2, &mut res)
            .expect("hit");
        assert_eq!((hit.capacity(), res.reserved()), (1_152, 1_152 * 8));
        let mut res = TrackedReservation::new("cover_miss", &pool);
        let miss = depot
            .try_take_vec_covering::<u64>(600, 2, &mut res)
            .expect("miss");
        assert_eq!((miss.capacity(), res.reserved()), (1_024, 1_024 * 8));
        assert_eq!(depot.parked_bytes(), 2_048 * 8, "oversized stays parked");
    }
}
