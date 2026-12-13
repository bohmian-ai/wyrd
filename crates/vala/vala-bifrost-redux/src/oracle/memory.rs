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
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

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

/// Process-wide [`RegionDepot`] shared across Oracle queries so consecutive
/// executions reuse already-faulted resident scratch and radix buffers instead
/// of returning pages to the OS between queries.
#[must_use]
pub fn oracle_region_depot() -> &'static RegionDepot {
    static DEPOT: OnceLock<RegionDepot> = OnceLock::new();
    DEPOT.get_or_init(RegionDepot::new)
}

/// Mutex-protected internal queues, depot pool reservation, and monotonic LRU
/// clock for [`RegionDepot`].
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
    /// Alignment- and size-class-indexed compatible backing pools shared across
    /// distinct `TypeId`s (`align_bucket ∈ 0..ALIGN_BUCKETS`, `class ∈ 0..REGION_CLASSES`).
    aligned_buckets: [[VecDeque<(u64, ParkedAlignedBuf)>; REGION_CLASSES]; ALIGN_BUCKETS],
    /// Count of entries parked across `aligned_buckets` so byte-only paths skip
    /// scanning all `ALIGN_BUCKETS * REGION_CLASSES` queues.
    aligned_entries: usize,
    /// Fallback size-classed typed `Vec<T>` buckets for exotic alignments/sizes.
    typed_buckets: HashMap<(TypeId, usize), VecDeque<(u64, TypedParkedBuf)>>,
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
            aligned_entries: 0,
            typed_buckets: HashMap::new(),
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

impl MemoryPool for ReclaimingMemoryPool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn grow(&self, reservation: &MemoryReservation, additional: usize) {
        self.inner.grow(reservation, additional);
        if let Some(depot) = self.depot.upgrade() {
            depot.record_pool_reserved(self.inner.reserved());
        }
    }

    fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(&self, reservation: &MemoryReservation, additional: usize) -> DataFusionResult<()> {
        if let MemoryLimit::Finite(limit) = self.inner.memory_limit() {
            let needed = self.inner.reserved().saturating_add(additional);
            if needed > limit {
                if let Some(depot) = self.depot.upgrade() {
                    let parked = depot.parked_bytes();
                    if parked > 0 {
                        let deficit = needed.saturating_sub(limit).max(1);
                        let _ = depot.trim_to(parked.saturating_sub(deficit));
                    }
                }
                if self.inner.reserved().saturating_add(additional) > limit {
                    return Err(DataFusionError::ResourcesExhausted(String::new()));
                }
            }
        }
        let result = match self.inner.try_grow(reservation, additional) {
            Ok(()) => Ok(()),
            Err(DataFusionError::ResourcesExhausted(msg)) => {
                if let Some(depot) = self.depot.upgrade() {
                    let parked = depot.parked_bytes();
                    if parked > 0 {
                        let deficit = match self.inner.memory_limit() {
                            MemoryLimit::Finite(limit) => self
                                .inner
                                .reserved()
                                .saturating_add(additional)
                                .saturating_sub(limit)
                                .max(1),
                            MemoryLimit::Infinite | MemoryLimit::Unknown => additional,
                        };
                        let freed = depot.trim_to(parked.saturating_sub(deficit));
                        if freed > 0 {
                            let retry = self.inner.try_grow(reservation, additional);
                            if retry.is_ok() {
                                depot.record_pool_reserved(self.inner.reserved());
                            }
                            return retry;
                        }
                    }
                }
                Err(DataFusionError::ResourcesExhausted(msg))
            }
            Err(other) => Err(other),
        };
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

/// Process-wide or pool-governed size-classed pool of already-faulted resident
/// buffers with global oldest-first LRU eviction and pressure-driven reclaim.
///
/// Buffers below [`REGION_MIN`] (`4 KiB`) are never parked. [`Self::take`] pops
/// the most recently parked near-fit (`<= 1/8` slack) or smallest covering
/// (`<= 4x` ask) buffer from neighboring power-of-two classes and clears its
/// length without deallocating capacity. When bound to a [`MemoryPool`] via
/// [`Self::for_pool`], parked buffers remain charged against that pool, obey
/// the half-pool parking budget (`held - beside <= C / 2`) and soft retention
/// (`C / 6`, preserving a sole newest entry under budget), and trim under
/// admission or allocation pressure before OOM refusal.
pub struct RegionDepot {
    /// Soft cap on parked bytes when ungoverned, or `UNSET_CAPACITY_DEPOT_BYTES`
    /// when governed by an infinite pool.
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
    /// Count of parked buffers evicted by global LRU or trim.
    evictions: AtomicU64,
    /// Count of [`Self::trim_to`] / [`Self::trim`] calls.
    trims: AtomicU64,
    /// High-water mark of governed pool `reserved()` bytes observed through
    /// the paired reclaiming pool handle.
    peak_reserved: AtomicUsize,
    /// Protected size-class deques, depot reservation, and monotonic LRU clock.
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

impl Default for RegionDepot {
    fn default() -> Self {
        Self::new()
    }
}

impl RegionDepot {
    /// Creates a new [`RegionDepot`] bounded by [`UNSET_CAPACITY_DEPOT_BYTES`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_max_bytes(UNSET_CAPACITY_DEPOT_BYTES)
    }

    /// Creates a new standalone [`RegionDepot`] bounded by `max_bytes`.
    #[must_use]
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            pool: None,
            beside_bytes: AtomicUsize::new(0),
            parked_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            takes: AtomicU64::new(0),
            allocs: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            trims: AtomicU64::new(0),
            peak_reserved: AtomicUsize::new(0),
            state: Mutex::new(RegionDepotState::new(None)),
        }
    }

    /// Creates a pool-governed [`RegionDepot`] paired with a reclaiming
    /// [`MemoryPool`] handle.
    ///
    /// Parked buffers are charged against `pool` while retained, respect the
    /// half-pool parking budget (`held - beside <= C / 2`) and soft retention
    /// (`C / 6`, or [`UNSET_CAPACITY_DEPOT_BYTES`] when `pool` is infinite),
    /// and automatically trim on allocation or admission pressure through the
    /// returned pool handle before returning OOM.
    #[must_use]
    pub fn for_pool(pool: Arc<dyn MemoryPool>) -> (Arc<Self>, Arc<dyn MemoryPool>) {
        let soft_cap = match pool.memory_limit() {
            MemoryLimit::Finite(limit) => limit / 6,
            MemoryLimit::Infinite => UNSET_CAPACITY_DEPOT_BYTES,
            MemoryLimit::Unknown => UNKNOWN_POOL_FALLBACK_GRANT_BYTES / 6,
        };
        let reservation = MemoryConsumer::new("Oracle::RegionDepot").register(&pool);
        let depot = Arc::new(Self {
            max_bytes: soft_cap,
            pool: Some(Arc::clone(&pool)),
            beside_bytes: AtomicUsize::new(0),
            parked_bytes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            takes: AtomicU64::new(0),
            allocs: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            trims: AtomicU64::new(0),
            peak_reserved: AtomicUsize::new(0),
            state: Mutex::new(RegionDepotState::new(Some(reservation))),
        });
        let reclaiming: Arc<dyn MemoryPool> = Arc::new(ReclaimingMemoryPool {
            inner: pool,
            depot: Arc::downgrade(&depot),
        });
        (depot, reclaiming)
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

    /// Returns the soft retention byte limit (`C / 6` when governed with finite
    /// capacity, or `self.max_bytes` otherwise).
    #[inline]
    fn soft_retention_bytes(&self) -> usize {
        let cap = self.governed_capacity();
        if cap != 0 { cap / 6 } else { self.max_bytes }
    }

    /// Returns the configured hard/soft cap on parked bytes.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn max_bytes(&self) -> usize {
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

    /// Returns the number of [`Self::trim_to`] / [`Self::trim`] operations.
    #[inline]
    #[must_use]
    pub fn trims(&self) -> u64 {
        self.trims.load(AtomicOrdering::Relaxed)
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
    pub(crate) const fn pooled_vec_capacity_bytes<T>(min_elems: usize) -> usize {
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

    /// Computes the floor power-of-two size-class index for [`Self::put_vec`]
    /// when `elem_size > 0` and `cap_bytes >= REGION_MIN`.
    #[inline]
    #[must_use]
    const fn park_typed_class_of<T>(cap_bytes: usize) -> Option<usize> {
        if size_of::<T>() == 0 || cap_bytes < REGION_MIN {
            return None;
        }
        Some(Self::park_class_of(cap_bytes))
    }

    /// Returns `true` when a parked buffer of `cap` bytes is a near-fit for
    /// `min_bytes` (`cap >= min_bytes` and excess over page-rounded `want` is
    /// at most `want / 8`).
    #[inline]
    const fn is_near_fit(cap: usize, min_bytes: usize, want: usize) -> bool {
        cap >= min_bytes && cap.saturating_sub(want) <= want / 8
    }

    /// Returns `true` when a parked buffer of `cap` bytes covers `min_bytes`
    /// within the `4x` covering-region fallback ceiling.
    #[inline]
    const fn is_covering_fit(cap: usize, min_bytes: usize, want: usize) -> bool {
        cap >= min_bytes && cap <= want.saturating_mul(4)
    }

    /// Pops a parked `Vec<u8>` matching `min_bytes` without releasing the
    /// depot's pool reservation yet, returning `(buf, charged_bytes)` so
    /// callers can admit `buf.capacity()` into a query reservation before
    /// calling [`Self::release_checkout_charge`].
    fn pop_parked_bytes_deferred(
        &self,
        min_bytes: usize,
        release_immediately: bool,
    ) -> Option<(Vec<u8>, usize)> {
        if min_bytes == 0 {
            return None;
        }
        let want = Self::region_bytes(min_bytes);
        let c = Self::take_class_of(want);
        let (lo, hi) = (c.saturating_sub(1), (c + 1).min(REGION_CLASSES - 1));
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        let taken = {
            let mut state = self.state.lock().ok()?;
            let near = (lo..=hi).find_map(|k| {
                if (state.byte_nonempty_mask & (1u32 << k)) == 0 {
                    return None;
                }
                let pos = state.buckets[k]
                    .iter()
                    .rposition(|(_, b, _)| Self::is_near_fit(b.capacity(), min_bytes, want))?;
                let (_, b, charged) = state.buckets[k].remove(pos)?;
                if state.buckets[k].is_empty() {
                    state.byte_nonempty_mask &= !(1u32 << k);
                }
                Some((b, charged))
            });
            let taken = near.or_else(|| {
                let mut best: Option<(usize, usize, usize)> = None;
                for k in lo..=hi {
                    if (state.byte_nonempty_mask & (1u32 << k)) == 0 {
                        continue;
                    }
                    for (i, (_, b, _)) in state.buckets[k].iter().enumerate() {
                        let cap = b.capacity();
                        if Self::is_covering_fit(cap, min_bytes, want)
                            && best.is_none_or(|prev| cap < prev.0)
                        {
                            best = Some((cap, k, i));
                        }
                    }
                }
                let (_, k, i) = best?;
                let (_, b, charged) = state.buckets[k].remove(i)?;
                if state.buckets[k].is_empty() {
                    state.byte_nonempty_mask &= !(1u32 << k);
                }
                Some((b, charged))
            });
            if let Some((_, charged)) = taken {
                self.parked_bytes
                    .fetch_sub(charged, AtomicOrdering::Relaxed);
                self.entries.fetch_sub(1, AtomicOrdering::Release);
                if release_immediately {
                    state.shrink_reservation(charged);
                }
            }
            taken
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
            && let Ok(mut state) = self.state.lock()
        {
            state.shrink_reservation(charged);
        }
    }

    /// Pops a resident parked `Vec<u8>` with `capacity >= min_bytes` (and
    /// `len == 0`) using nearby-class near-fit (`<= 1/8` slack) then smallest
    /// covering region (`<= 4x` ask) across `c.saturating_sub(1)..=(c + 1)`.
    ///
    /// Returns `None` on miss without allocating.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn take_parked(&self, min_bytes: usize) -> Option<Vec<u8>> {
        let (buf, _) = self.pop_parked_bytes_deferred(min_bytes, true)?;
        Some(buf)
    }

    /// Pops a resident `Vec<u8>` with `capacity >= min_bytes` (and `len == 0`)
    /// using nearby-class near-fit (`<= 1/8` slack) then smallest covering
    /// region (`<= 4x` ask) across `c.saturating_sub(1)..=(c + 1)`, or
    /// allocates a fresh page-rounded buffer of [`Self::region_bytes(min_bytes)`]
    /// on miss.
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
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(want)
    }

    /// Pops a resident `Vec<u8>` with `min_bytes <= capacity <= max_bytes`,
    /// shrinking or dropping any oversized covering buffer BEFORE releasing the
    /// depot's reservation so callers that pre-admitted `max_bytes` never have
    /// an uncharged gap.
    #[must_use]
    pub(crate) fn take_bounded(&self, min_bytes: usize, max_bytes: usize) -> Vec<u8> {
        if min_bytes == 0 {
            return Vec::new();
        }
        let want = Self::region_bytes(min_bytes);
        if min_bytes < REGION_MIN || want > max_bytes {
            return Vec::with_capacity(min_bytes);
        }
        if let Some((mut buf, charged)) = self.pop_parked_bytes_deferred(min_bytes, false) {
            if buf.capacity() > max_bytes {
                buf.shrink_to(want);
            }
            if buf.capacity() > max_bytes {
                drop(buf);
                self.release_checkout_charge(charged);
                self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
                return Vec::with_capacity(min_bytes);
            }
            self.release_checkout_charge(charged);
            return buf;
        }
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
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
        if let Some((buf, charged)) = self.pop_parked_bytes_deferred(min_bytes, false) {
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
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Vec::with_capacity(want))
    }

    /// Checks governed half-pool budget and charges `incoming_bytes` to the
    /// depot's reservation under lock, evicting oldest entries if needed.
    ///
    /// Returns `false` if the incoming buffer cannot be parked (unrecoverably
    /// over half the governed pool, exceeds ungoverned `max_bytes`, or the
    /// depot reservation refuses the charge).
    fn admit_park_locked(
        &self,
        state: &mut RegionDepotState,
        incoming_bytes: usize,
        evicted: &mut EvictedBuffers,
    ) -> bool {
        let cap = self.governed_capacity();
        if cap != 0 {
            let Some(pool) = self.pool.as_ref() else {
                return false;
            };
            let half = cap / 2;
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
            if let Some(res) = &mut state.reservation
                && res.try_grow(incoming_bytes).is_err()
            {
                return false;
            }
            true
        } else {
            if incoming_bytes > self.max_bytes {
                return false;
            }
            self.evict_to_fit_locked(state, incoming_bytes, evicted);
            true
        }
    }

    /// Enforces the governed soft retention cap (`C / 6`) after inserting a
    /// newcomer, keeping a sole newest entry when it fits under the half-pool
    /// budget.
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
    pub fn put_fitted(&self, mut buf: Vec<u8>, fitted_bytes: usize) {
        let cap = buf.capacity();
        if cap < REGION_MIN || fitted_bytes < REGION_MIN {
            return;
        }
        if cap > fitted_bytes {
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
            return;
        }
        let class = Self::park_class_of(cap);
        buf.clear();
        let mut evicted = EvictedBuffers::default();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        let parked = if let Ok(mut state) = self.state.lock()
            && self.admit_park_locked(&mut state, cap, &mut evicted)
        {
            state.clock = state.clock.wrapping_add(1);
            let stamp = state.clock;
            state.buckets[class].push_back((stamp, buf, cap));
            state.byte_nonempty_mask |= 1u32 << class;
            self.parked_bytes.fetch_add(cap, AtomicOrdering::Relaxed);
            self.entries.fetch_add(1, AtomicOrdering::Release);
            self.enforce_soft_cap_locked(&mut state, &mut evicted);
            true
        } else {
            false
        };
        if !parked {
            self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
        }
        drop(evicted);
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
            #[cfg(test)]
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

    /// Clears every parked entry from this depot in one pass without
    /// heap-allocating or incrementing [`Self::trims`] / [`Self::evictions`],
    /// freeing buffers immediately so peak live bytes stay bounded under
    /// concurrent load.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clear(&self) {
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            let mut freed = 0usize;
            let mut removed = 0usize;
            let mut mask = state.byte_nonempty_mask;
            while mask != 0 {
                let k = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let queue = &mut state.buckets[k];
                for &(_, _, charged) in queue.iter() {
                    freed = freed.saturating_add(charged);
                    removed += 1;
                }
                queue.clear();
            }
            state.byte_nonempty_mask = 0;
            if state.aligned_entries > 0 {
                for classes in &mut state.aligned_buckets {
                    for queue in classes {
                        if !queue.is_empty() {
                            for (_, buf) in queue.iter() {
                                freed = freed.saturating_add(buf.capacity_bytes());
                                removed += 1;
                            }
                            queue.clear();
                        }
                    }
                }
                state.aligned_entries = 0;
            }
            if !state.typed_buckets.is_empty() {
                for queue in state.typed_buckets.values() {
                    for (_, entry) in queue {
                        freed = freed.saturating_add(entry.bytes);
                        removed += 1;
                    }
                }
                state.typed_buckets.clear();
            }
            if freed > 0 {
                self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
                state.shrink_reservation(freed);
            }
            if removed > 0 {
                self.entries.fetch_sub(removed, AtomicOrdering::Release);
            }
        }
    }

    /// Pops a parked `Vec<T>` matching `min_elems` without releasing the
    /// depot's pool reservation yet, returning `(vec, charged_bytes)`.
    fn pop_parked_vec_deferred<T: Send + 'static>(
        &self,
        min_elems: usize,
    ) -> Option<(Vec<T>, usize)> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return None;
        }
        let min_bytes = min_elems.saturating_mul(elem_size);
        if min_bytes < REGION_MIN {
            return None;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let (buf, charged) = self.pop_parked_bytes_deferred(min_bytes, false)?;
            let mut slot = Some(buf);
            let vec = (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<Vec<T>>>()
                .expect("TypeId matched u8")
                .take()
                .expect("slot populated");
            return Some((vec, charged));
        }
        let want = Self::region_bytes(min_bytes);
        let c = Self::take_class_of(want);
        let (lo, hi) = (c.saturating_sub(1), (c + 1).min(REGION_CLASSES - 1));
        if ParkedAlignedBuf::supports_type::<T>()
            && let Some(ab) = ParkedAlignedBuf::align_bucket(align_of::<T>())
        {
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            let popped = self.state.lock().ok().and_then(|mut state| {
                let near = (lo..=hi).find_map(|k| {
                    state.aligned_buckets[ab][k]
                        .iter()
                        .rposition(|(_, b)| {
                            b.compatible_with::<T>()
                                && Self::is_near_fit(b.capacity_bytes(), min_bytes, want)
                        })
                        .and_then(|i| state.aligned_buckets[ab][k].remove(i))
                        .map(|(_, b)| b)
                });
                let taken = near.or_else(|| {
                    let mut best: Option<(usize, usize, usize)> = None;
                    for k in lo..=hi {
                        for (i, (_, b)) in state.aligned_buckets[ab][k].iter().enumerate() {
                            let cap = b.capacity_bytes();
                            if b.compatible_with::<T>()
                                && Self::is_covering_fit(cap, min_bytes, want)
                                && best.is_none_or(|prev| cap < prev.0)
                            {
                                best = Some((cap, k, i));
                            }
                        }
                    }
                    best.and_then(|(_, k, i)| state.aligned_buckets[ab][k].remove(i))
                        .map(|(_, b)| b)
                });
                if let Some(b) = taken {
                    let charged = b.capacity_bytes();
                    state.aligned_entries = state.aligned_entries.saturating_sub(1);
                    self.parked_bytes
                        .fetch_sub(charged, AtomicOrdering::Relaxed);
                    self.entries.fetch_sub(1, AtomicOrdering::Release);
                    self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                    return Some((b, charged));
                }
                None
            });
            if let Some((carrier, charged)) = popped {
                let mut vec: Vec<T> = carrier.into_vec();
                vec.clear();
                return Some((vec, charged));
            }
        } else {
            let type_id = TypeId::of::<T>();
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            let popped = self.state.lock().ok().and_then(|mut state| {
                let near = (lo..=hi).find_map(|k| {
                    let key = (type_id, k);
                    let pos = state
                        .typed_buckets
                        .get(&key)?
                        .iter()
                        .rposition(|(_, e)| Self::is_near_fit(e.bytes, min_bytes, want))?;
                    let entry = state.typed_buckets.get_mut(&key)?.remove(pos)?;
                    if state
                        .typed_buckets
                        .get(&key)
                        .is_some_and(VecDeque::is_empty)
                    {
                        state.typed_buckets.remove(&key);
                    }
                    Some(entry.1)
                });
                let taken = near.or_else(|| {
                    let mut best: Option<(usize, usize, usize)> = None;
                    for k in lo..=hi {
                        if let Some(queue) = state.typed_buckets.get(&(type_id, k)) {
                            for (i, (_, e)) in queue.iter().enumerate() {
                                if Self::is_covering_fit(e.bytes, min_bytes, want)
                                    && best.is_none_or(|prev| e.bytes < prev.0)
                                {
                                    best = Some((e.bytes, k, i));
                                }
                            }
                        }
                    }
                    let (_, k, i) = best?;
                    let key = (type_id, k);
                    let entry = state.typed_buckets.get_mut(&key)?.remove(i)?;
                    if state
                        .typed_buckets
                        .get(&key)
                        .is_some_and(VecDeque::is_empty)
                    {
                        state.typed_buckets.remove(&key);
                    }
                    Some(entry.1)
                });
                if let Some(entry) = taken {
                    let charged = entry.bytes;
                    self.parked_bytes
                        .fetch_sub(charged, AtomicOrdering::Relaxed);
                    self.entries.fetch_sub(1, AtomicOrdering::Relaxed);
                    self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                    return Some((entry.buf, charged));
                }
                None
            });
            if let Some((boxed, charged)) = popped {
                if let Ok(mut vec) = boxed.downcast::<Vec<T>>() {
                    vec.clear();
                    return Some((*vec, charged));
                }
                self.release_checkout_charge(charged);
            }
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
    pub(crate) fn try_take_vec_admitting<T: Send + 'static>(
        &self,
        min_elems: usize,
        reservation: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<T>> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            reservation.sync_exact(0)?;
            return Ok(Vec::new());
        }
        let min_bytes = min_elems.saturating_mul(elem_size);
        if min_bytes < REGION_MIN {
            reservation.sync_exact(min_bytes)?;
            return Ok(Vec::with_capacity(min_elems));
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((mut vec, charged)) = self.pop_parked_vec_deferred::<T>(min_elems) {
            // Fit oversized covering buffers down to `target_elems` while the
            // depot's pool reservation still covers `charged`, then admit the
            // exact live capacity into `reservation` before releasing `charged`.
            if vec.capacity() > target_elems {
                vec.shrink_to(target_elems);
            }
            let actual = vec.capacity().saturating_mul(elem_size);
            if let Err(err) = reservation.sync_exact(actual) {
                drop(vec);
                self.release_checkout_charge(charged);
                return Err(err);
            }
            self.release_checkout_charge(charged);
            return Ok(vec);
        }
        let target_bytes = target_elems.saturating_mul(elem_size);
        reservation.sync_exact(target_bytes)?;
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(Vec::with_capacity(target_elems))
    }

    /// Pops a resident `Vec<T>` with `capacity >= min_elems` (and `len == 0`)
    /// when `min_elems * size_of::<T>() >= REGION_MIN`, searching nearby size
    /// classes across compatible alignment-matched storage (reusing backing
    /// allocations across distinct key types with zero allocation) via near-fit
    /// (`<= 1/8` slack) then smallest covering region (`<= 4x` ask), or
    /// allocates a fresh page-rounded `Vec<T>` on miss.
    #[must_use]
    pub(crate) fn take_vec<T: Send + 'static>(&self, min_elems: usize) -> Vec<T> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return Vec::new();
        }
        let min_bytes = min_elems.saturating_mul(elem_size);
        if min_bytes < REGION_MIN {
            return Vec::with_capacity(min_elems);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((mut vec, charged)) = self.pop_parked_vec_deferred::<T>(min_elems) {
            if !Self::is_near_fit(vec.capacity().saturating_mul(elem_size), min_bytes, want) {
                vec.shrink_to(target_elems);
            }
            self.release_checkout_charge(charged);
            return vec;
        }
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(target_elems)
    }

    /// Pops a resident `Vec<T>` with `capacity >= min_elems` and
    /// `capacity * size_of::<T>() <= max_bytes`, checking and shrinking BEFORE
    /// releasing the depot's reservation so callers that pre-admitted
    /// `max_bytes` never have an uncharged gap.
    #[must_use]
    pub(crate) fn take_vec_bounded<T: Send + 'static>(
        &self,
        min_elems: usize,
        max_bytes: usize,
    ) -> Vec<T> {
        let elem_size = size_of::<T>();
        if min_elems == 0 || elem_size == 0 {
            return Vec::new();
        }
        let min_bytes = min_elems.saturating_mul(elem_size);
        if min_bytes < REGION_MIN || Self::pooled_vec_capacity_bytes::<T>(min_elems) > max_bytes {
            return Vec::with_capacity(min_elems);
        }
        let want = Self::region_bytes(min_bytes);
        let target_elems = want.div_ceil(elem_size).max(min_elems);
        if let Some((mut vec, charged)) = self.pop_parked_vec_deferred::<T>(min_elems) {
            if vec.capacity().saturating_mul(elem_size) > max_bytes {
                vec.shrink_to(target_elems);
            }
            if vec.capacity().saturating_mul(elem_size) > max_bytes {
                drop(vec);
                self.release_checkout_charge(charged);
                self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
                return Vec::with_capacity(min_elems);
            }
            self.release_checkout_charge(charged);
            return vec;
        }
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(target_elems)
    }

    /// Clears `vec` (dropping all elements immediately) and parks its backing
    /// allocation in its floor size-class alignment bucket (or fallback typed
    /// bucket) when `cap_bytes` lies in `[REGION_MIN, self.max_bytes]`,
    /// evicting oldest parked buffers across all classes to stay within budget.
    pub(crate) fn put_vec<T: Send + 'static>(&self, mut vec: Vec<T>) {
        let elem_size = size_of::<T>();
        if elem_size == 0 {
            return;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let mut slot = Some(vec);
            let buf = (&mut slot as &mut dyn Any)
                .downcast_mut::<Option<Vec<u8>>>()
                .expect("TypeId matched u8")
                .take()
                .expect("slot populated");
            self.put(buf);
            return;
        }
        let cap_bytes = vec.capacity().saturating_mul(elem_size);
        if cap_bytes < REGION_MIN {
            return;
        }
        let Some(class) = Self::park_typed_class_of::<T>(cap_bytes) else {
            return;
        };
        vec.clear();
        let mut evicted = EvictedBuffers::default();
        match ParkedAlignedBuf::try_from_empty_vec(vec) {
            Ok(carrier) => {
                let ab = ParkedAlignedBuf::align_bucket(align_of::<T>())
                    .expect("canonical carrier has valid alignment bucket");
                let actual_bytes = carrier.capacity_bytes();
                if actual_bytes < REGION_MIN {
                    return;
                }
                #[cfg(test)]
                reservation_counters::note_lock_acquire();
                if let Ok(mut state) = self.state.lock()
                    && self.admit_park_locked(&mut state, actual_bytes, &mut evicted)
                {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state.aligned_buckets[ab][class].push_back((stamp, carrier));
                    state.aligned_entries += 1;
                    self.parked_bytes
                        .fetch_add(actual_bytes, AtomicOrdering::Relaxed);
                    self.entries.fetch_add(1, AtomicOrdering::Release);
                    self.enforce_soft_cap_locked(&mut state, &mut evicted);
                }
            }
            Err(vec) => {
                let key = (TypeId::of::<T>(), class);
                let entry = TypedParkedBuf {
                    bytes: cap_bytes,
                    buf: Box::new(vec),
                };
                #[cfg(test)]
                reservation_counters::note_lock_acquire();
                if let Ok(mut state) = self.state.lock()
                    && self.admit_park_locked(&mut state, cap_bytes, &mut evicted)
                {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state
                        .typed_buckets
                        .entry(key)
                        .or_default()
                        .push_back((stamp, entry));
                    self.parked_bytes
                        .fetch_add(cap_bytes, AtomicOrdering::Relaxed);
                    self.entries.fetch_add(1, AtomicOrdering::Relaxed);
                    self.enforce_soft_cap_locked(&mut state, &mut evicted);
                }
            }
        }
        drop(evicted);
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
    pub(crate) fn put_vecs<T: Send + 'static>(&self, vecs: impl IntoIterator<Item = Vec<T>>) {
        let elem_size = size_of::<T>();
        if elem_size == 0 {
            return;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let mut staged: Vec<(usize, Vec<u8>)> = Vec::new();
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
                let class = Self::park_class_of(cap);
                buf.clear();
                staged.push((class, buf));
            }
            if staged.is_empty() {
                return;
            }
            let mut evicted = EvictedBuffers::default();
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock() {
                for (class, buf) in staged {
                    let cap = buf.capacity();
                    if self.admit_park_locked(&mut state, cap, &mut evicted) {
                        state.clock = state.clock.wrapping_add(1);
                        let stamp = state.clock;
                        state.buckets[class].push_back((stamp, buf, cap));
                        state.byte_nonempty_mask |= 1u32 << class;
                        self.parked_bytes.fetch_add(cap, AtomicOrdering::Relaxed);
                        self.entries.fetch_add(1, AtomicOrdering::Release);
                        self.enforce_soft_cap_locked(&mut state, &mut evicted);
                    } else {
                        evicted.push_bytes(buf);
                    }
                }
            }
            drop(evicted);
            return;
        }

        let mut staged_aligned: Vec<(usize, usize, ParkedAlignedBuf)> = Vec::new();
        let mut staged_typed: Vec<(usize, TypedParkedBuf)> = Vec::new();
        for mut vec in vecs {
            let cap_bytes = vec.capacity().saturating_mul(elem_size);
            if cap_bytes < REGION_MIN {
                continue;
            }
            let Some(class) = Self::park_typed_class_of::<T>(cap_bytes) else {
                continue;
            };
            vec.clear();
            match ParkedAlignedBuf::try_from_empty_vec(vec) {
                Ok(carrier) => {
                    let ab = ParkedAlignedBuf::align_bucket(align_of::<T>())
                        .expect("canonical carrier has valid alignment bucket");
                    if carrier.capacity_bytes() < REGION_MIN {
                        continue;
                    }
                    staged_aligned.push((ab, class, carrier));
                }
                Err(vec) => {
                    staged_typed.push((
                        class,
                        TypedParkedBuf {
                            bytes: cap_bytes,
                            buf: Box::new(vec),
                        },
                    ));
                }
            }
        }
        if staged_aligned.is_empty() && staged_typed.is_empty() {
            return;
        }

        let type_id = TypeId::of::<T>();
        let mut evicted = EvictedBuffers::default();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            for (ab, class, carrier) in staged_aligned {
                let actual_bytes = carrier.capacity_bytes();
                if self.admit_park_locked(&mut state, actual_bytes, &mut evicted) {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state.aligned_buckets[ab][class].push_back((stamp, carrier));
                    state.aligned_entries += 1;
                    self.parked_bytes
                        .fetch_add(actual_bytes, AtomicOrdering::Relaxed);
                    self.entries.fetch_add(1, AtomicOrdering::Release);
                    self.enforce_soft_cap_locked(&mut state, &mut evicted);
                } else {
                    evicted.push_aligned(carrier);
                }
            }
            for (class, entry) in staged_typed {
                let cap_bytes = entry.bytes;
                if self.admit_park_locked(&mut state, cap_bytes, &mut evicted) {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state
                        .typed_buckets
                        .entry((type_id, class))
                        .or_default()
                        .push_back((stamp, entry));
                    self.parked_bytes
                        .fetch_add(cap_bytes, AtomicOrdering::Relaxed);
                    self.entries.fetch_add(1, AtomicOrdering::Relaxed);
                    self.enforce_soft_cap_locked(&mut state, &mut evicted);
                } else {
                    evicted.push_typed(entry.buf);
                }
            }
        }
        drop(evicted);
    }

    /// Pops the single globally oldest parked entry across all queues,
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
            /// Oldest entry lives in an alignment-bucketed class queue.
            Aligned(usize, usize, u64),
            /// Oldest entry lives in a fallback typed `Vec<T>` class queue.
            Typed((TypeId, usize), u64),
        }

        let mut oldest: Option<OldestEntry> = None;
        let stamp_of = |e: &OldestEntry| match *e {
            OldestEntry::Bytes(_, s) | OldestEntry::Aligned(_, _, s) | OldestEntry::Typed(_, s) => {
                s
            }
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
        if state.aligned_entries > 0 {
            for (ab, classes) in state.aligned_buckets.iter().enumerate() {
                for (class, queue) in classes.iter().enumerate() {
                    if let Some(&(stamp, _)) = queue.front()
                        && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
                    {
                        oldest = Some(OldestEntry::Aligned(ab, class, stamp));
                    }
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
        let freed = match oldest? {
            OldestEntry::Bytes(class, _) => {
                let (_, buf, charged) = state.buckets[class].pop_front()?;
                if state.buckets[class].is_empty() {
                    state.byte_nonempty_mask &= !(1u32 << class);
                }
                evicted.push_bytes(buf);
                charged
            }
            OldestEntry::Aligned(ab, class, _) => {
                let (_, buf) = state.aligned_buckets[ab][class].pop_front()?;
                state.aligned_entries = state.aligned_entries.saturating_sub(1);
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

/// RAII byte buffer leased from a [`RegionDepot`] and governed by a query-owned
/// [`TrackedReservation`].
///
/// Alias for [`PooledVec<'a, u8>`] backed directly by [`RegionDepot`]'s
/// size-classed `Vec<u8>` buckets.
#[cfg(test)]
pub(crate) type PooledBytes<'a> = PooledVec<'a, u8>;

/// RAII typed `Vec<T>` leased from a [`RegionDepot`] and governed by a
/// query-owned [`TrackedReservation`].
///
/// The full allocated byte capacity (`capacity * size_of::<T>()`) is charged
/// against the query's [`MemoryPool`] while in use. Dropping releases the
/// [`TrackedReservation`] **before** returning the cleared backing allocation
/// to [`RegionDepot`], guaranteeing `pool.reserved() == 0` on normal
/// completion, OOM, and cancellation.
pub struct PooledVec<'a, T: Send + 'static> {
    /// Backing typed vector returned to [`Self::depot`] on drop.
    vec: Vec<T>,
    /// Query-owned reservation dropped before returning [`Self::vec`].
    reservation: Option<TrackedReservation>,
    /// Target depot receiving [`Self::vec`] on drop.
    depot: &'a RegionDepot,
}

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

    /// Appends all items from `iter` into this vector when the caller has
    /// already pre-sized capacity for them.
    #[inline]
    pub(crate) fn extend_within_capacity(&mut self, iter: impl IntoIterator<Item = T>) {
        self.vec.extend(iter);
    }

    /// Transfers ownership of the backing `Vec<T>` and its live
    /// [`TrackedReservation`] out of this guard without returning the buffer to
    /// [`RegionDepot`] or releasing the reservation.
    #[must_use]
    pub(crate) fn into_parts(mut self) -> (Vec<T>, Option<TrackedReservation>) {
        let vec = std::mem::take(&mut self.vec);
        let res = self.reservation.take();
        (vec, res)
    }

    /// Returns the number of bytes currently reserved for this vector.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reservation
            .as_ref()
            .map_or(0, TrackedReservation::reserved)
    }

    /// Returns the allocated element capacity of this vector.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn capacity(&self) -> usize {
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
            let next_buf = if let Some((buf, charged)) =
                self.depot.pop_parked_bytes_deferred(next_target, false)
            {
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

impl<T: Send + 'static> Deref for PooledVec<'_, T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.vec
    }
}

impl<T: Send + 'static> DerefMut for PooledVec<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.vec
    }
}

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
/// Compiled only under `cfg(test)`, so production reservations carry no
/// counter fields, branches, or atomics.
#[cfg(test)]
pub(crate) use stream::reservation_counters;
#[cfg(test)]
pub(crate) use stream::reservation_counters::{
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
pub(crate) const UNKNOWN_POOL_FALLBACK_GRANT_BYTES: usize = 64 * 1024 * 1024;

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
    bytes: usize,
    /// Total active concurrent owners sharing the parent phase budget.
    owner_count: usize,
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
    #[inline]
    #[must_use]
    pub const fn sub_share(&self, inner_owners: usize) -> Self {
        let inner = if inner_owners == 0 { 1 } else { inner_owners };
        Self {
            bytes: (self.bytes / inner) & !7,
            owner_count: self.owner_count.saturating_mul(inner),
        }
    }

    /// Leaves the aligned working region available after fixed owner allocations.
    pub(crate) fn remaining(self, used: usize) -> Self {
        Self {
            bytes: self.bytes.saturating_sub(used) & !7,
            ..self
        }
    }

    /// Computes an immutable per-owner working-set ceiling from `pool`'s
    /// remaining headroom without mutating or reserving against `pool`.
    ///
    /// Used when planning partition fanout before ingest. Merge execution uses the admitted grant.
    #[must_use]
    pub(crate) fn from_pool_headroom(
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

/// Phase-owned memory grant governing one merge phase across all active
/// concurrent owners (outer and nested inner parallelism).
///
/// [`MergePhaseGrant::acquire`] computes active owner concurrency once,
/// deducts retained source backing, routing descriptors, destination
/// reservations, and outstanding output ownership (`retained_bytes`), and
/// admits the phase working set once against the query [`MemoryPool`]:
///
/// - For [`MemoryLimit::Finite`], remaining headroom is reserved once up front
///   so concurrent owners share the pre-admitted working set through
///   [`Self::try_charge_within_grant`] without double-charging the pool or
///   raising exhausted headroom above zero.
/// - For [`MemoryLimit::Infinite`], per-owner shares are capped at
///   [`MAX_OWNER_REGION_BYTES`] (or `requested_working_bytes`), while actual
///   charges are tracked on the phase [`TrackedReservation`].
/// - For [`MemoryLimit::Unknown`], capacity is never treated as a free
///   multi-GiB grant; admission is bounded to `requested_working_bytes` or
///   [`UNKNOWN_POOL_FALLBACK_GRANT_BYTES`] (minus reserved and retained bytes)
///   and verified against the pool reservation.
///
/// Dropping [`MergePhaseGrant`] (on success, error, or cancellation) or
/// calling [`Self::release_grant`] releases 100% of reserved bytes back to the
/// query [`MemoryPool`].
pub struct MergePhaseGrant {
    /// Single phase-owned pool reservation released on [`Self::release_grant`]
    /// or drop.
    reservation: Mutex<TrackedReservation>,
    /// Total working-set bytes admitted for this merge phase across all
    /// [`Self::active_owners`].
    admitted_bytes: usize,
    /// 8-byte-aligned working-set bytes assigned to each active owner.
    per_owner_bytes: usize,
    /// Active owner concurrency computed once at admission (`>= 1`).
    active_owners: usize,
    /// Retained bytes deducted from pool headroom at admission.
    retained_bytes: usize,
    /// Bytes currently charged by owners against this phase grant.
    charged_bytes: AtomicUsize,
    /// Whether [`Self::admitted_bytes`] was pre-reserved up front on
    /// [`Self::reservation`] (`true` for `Finite` and `Unknown`; `false` for
    /// `Infinite`, which tracks actual usage on demand).
    pre_reserved: bool,
}

impl Debug for MergePhaseGrant {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("MergePhaseGrant")
            .field("admitted_bytes", &self.admitted_bytes)
            .field("per_owner_bytes", &self.per_owner_bytes)
            .field("active_owners", &self.active_owners)
            .field("retained_bytes", &self.retained_bytes)
            .field("charged_bytes", &self.charged_bytes())
            .field("reserved_bytes", &self.reserved_bytes())
            .field("pre_reserved", &self.pre_reserved)
            .finish_non_exhaustive()
    }
}

impl MergePhaseGrant {
    /// Acquires and pre-admits a stable [`MergePhaseGrant`] for one merge
    /// phase against `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// reservation.
    pub fn acquire(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        active_owners: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
    ) -> DataFusionResult<Self> {
        Self::acquire_with_floor(
            pool,
            name,
            active_owners,
            retained_bytes,
            requested_working_bytes,
            0,
        )
    }

    /// Acquires and pre-admits a [`MergePhaseGrant`] enforcing an optional
    /// minimum `floor_bytes`.
    ///
    /// Always deducts `retained_bytes` before probing or admitting working
    /// bytes on a finite pool so retained allocations are never starved.
    /// Aligns per-owner shares to [`REGION_MIN`] when `>= REGION_MIN` so
    /// page-rounded owner regions always fit inside [`Self::admitted_bytes`].
    /// When `floor_bytes > 0`, halves an oversized request down to
    /// `floor_bytes` to fit available headroom and refuses with
    /// [`DataFusionError::ResourcesExhausted`] if headroom falls below
    /// `floor_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// reservation or available headroom is below `floor_bytes`.
    pub fn acquire_with_floor(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        active_owners: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
        floor_bytes: usize,
    ) -> DataFusionResult<Self> {
        #[inline]
        const fn align_owner_share(raw: usize) -> usize {
            let capped = if raw > MAX_OWNER_REGION_BYTES {
                MAX_OWNER_REGION_BYTES
            } else {
                raw
            };
            if capped >= REGION_MIN {
                capped & !(REGION_MIN - 1)
            } else {
                capped & !7
            }
        }

        let owners = active_owners.max(1);
        let max_phase_bytes = owners.saturating_mul(MAX_OWNER_REGION_BYTES);

        match pool.memory_limit() {
            MemoryLimit::Finite(limit) => {
                let raw_avail = limit.saturating_sub(retained_bytes);
                if floor_bytes > 0 && raw_avail.saturating_sub(pool.reserved()) < floor_bytes {
                    return Err(DataFusionError::ResourcesExhausted(String::new()));
                }
                let mut reservation = TrackedReservation::new(name, pool);
                let mut attempts = 0usize;
                loop {
                    let headroom = raw_avail.saturating_sub(pool.reserved());
                    // Probe only within `limit - retained_bytes`: pass
                    // `req_admitted + retained_bytes` to trigger reclaiming of
                    // parked depot buffers without ever admitting working bytes
                    // that would starve `retained_bytes`.
                    if let Some(req) = requested_working_bytes {
                        let req_capped = req.min(max_phase_bytes).min(raw_avail);
                        let req_per_owner = align_owner_share(req_capped / owners);
                        let req_admitted = req_per_owner.saturating_mul(owners);
                        if req_admitted > headroom
                            && req_admitted > 0
                            && let Some(probe_total) = req_admitted.checked_add(retained_bytes)
                            && reservation.try_grow_to(probe_total).is_ok()
                        {
                            if retained_bytes > 0 {
                                reservation.sync_exact(req_admitted)?;
                            }
                            return Ok(Self {
                                reservation: Mutex::new(reservation),
                                admitted_bytes: req_admitted,
                                per_owner_bytes: req_per_owner,
                                active_owners: owners,
                                retained_bytes,
                                charged_bytes: AtomicUsize::new(0),
                                pre_reserved: true,
                            });
                        }
                    }
                    let headroom = raw_avail.saturating_sub(pool.reserved());
                    let desired = if floor_bytes > 0 {
                        if headroom < floor_bytes {
                            return Err(DataFusionError::ResourcesExhausted(String::new()));
                        }
                        let mut target = requested_working_bytes
                            .map_or(headroom, |req| req.min(max_phase_bytes).min(raw_avail));
                        while target > headroom && target / 2 >= floor_bytes {
                            target /= 2;
                        }
                        let fitted = target.min(headroom);
                        if fitted < floor_bytes {
                            return Err(DataFusionError::ResourcesExhausted(String::new()));
                        }
                        fitted
                    } else {
                        requested_working_bytes
                            .map_or(headroom, |req| req.min(headroom))
                            .min(max_phase_bytes)
                    };
                    let per_owner_bytes = align_owner_share(desired / owners);
                    let admitted_bytes = per_owner_bytes.saturating_mul(owners);
                    if admitted_bytes == 0 {
                        if floor_bytes > 0 {
                            return Err(DataFusionError::ResourcesExhausted(String::new()));
                        }
                        return Ok(Self {
                            reservation: Mutex::new(reservation),
                            admitted_bytes: 0,
                            per_owner_bytes: 0,
                            active_owners: owners,
                            retained_bytes,
                            charged_bytes: AtomicUsize::new(0),
                            pre_reserved: true,
                        });
                    }
                    match reservation.try_grow_to(admitted_bytes) {
                        Ok(()) => {
                            return Ok(Self {
                                reservation: Mutex::new(reservation),
                                admitted_bytes,
                                per_owner_bytes,
                                active_owners: owners,
                                retained_bytes,
                                charged_bytes: AtomicUsize::new(0),
                                pre_reserved: true,
                            });
                        }
                        Err(DataFusionError::ResourcesExhausted(_))
                            if attempts + 1 < MAX_FINITE_ADMISSION_ATTEMPTS =>
                        {
                            attempts += 1;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
            MemoryLimit::Infinite => {
                let reservation = TrackedReservation::new(name, pool);
                let per_owner_bytes = match requested_working_bytes {
                    Some(req) => {
                        (req.min(max_phase_bytes) / owners).min(MAX_OWNER_REGION_BYTES) & !7
                    }
                    None => MAX_OWNER_REGION_BYTES,
                };
                let admitted_bytes = per_owner_bytes.saturating_mul(owners);
                Ok(Self {
                    reservation: Mutex::new(reservation),
                    admitted_bytes,
                    per_owner_bytes,
                    active_owners: owners,
                    retained_bytes,
                    charged_bytes: AtomicUsize::new(0),
                    pre_reserved: false,
                })
            }
            MemoryLimit::Unknown => {
                let mut reservation = TrackedReservation::new(name, pool);
                let desired = match requested_working_bytes {
                    Some(req) => req.min(max_phase_bytes),
                    None => UNKNOWN_POOL_FALLBACK_GRANT_BYTES
                        .saturating_sub(pool.reserved())
                        .saturating_sub(retained_bytes)
                        .min(max_phase_bytes),
                };
                let mut per_owner_bytes = (desired / owners).min(MAX_OWNER_REGION_BYTES) & !7;
                loop {
                    let admitted_bytes = per_owner_bytes.saturating_mul(owners);
                    if admitted_bytes == 0 {
                        return Ok(Self {
                            reservation: Mutex::new(reservation),
                            admitted_bytes: 0,
                            per_owner_bytes: 0,
                            active_owners: owners,
                            retained_bytes,
                            charged_bytes: AtomicUsize::new(0),
                            pre_reserved: true,
                        });
                    }
                    match reservation.try_grow_to(admitted_bytes) {
                        Ok(()) => {
                            return Ok(Self {
                                reservation: Mutex::new(reservation),
                                admitted_bytes,
                                per_owner_bytes,
                                active_owners: owners,
                                retained_bytes,
                                charged_bytes: AtomicUsize::new(0),
                                pre_reserved: true,
                            });
                        }
                        Err(DataFusionError::ResourcesExhausted(_)) => {
                            per_owner_bytes = (per_owner_bytes / 2) & !7;
                        }
                        Err(err) => return Err(err),
                    }
                }
            }
        }
    }

    /// Returns the immutable per-owner working-set share derived from this
    /// phase grant.
    #[inline]
    #[must_use]
    pub const fn owner_share(&self) -> OwnerRegionShare {
        OwnerRegionShare {
            bytes: self.per_owner_bytes,
            owner_count: self.active_owners,
        }
    }

    /// Returns the total admitted working-set bytes across all active owners.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn admitted_bytes(&self) -> usize {
        self.admitted_bytes
    }

    /// Returns the active owner concurrency computed once at admission.
    #[inline]
    #[must_use]
    pub(crate) const fn active_owners(&self) -> usize {
        self.active_owners
    }

    /// Returns the retained bytes deducted from headroom at admission.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    /// Returns the working-set bytes currently charged against this grant.
    #[inline]
    #[must_use]
    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the bytes currently reserved against the underlying
    /// [`MemoryPool`] by this grant's [`TrackedReservation`].
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.reservation
            .lock()
            .map_or(0, |guard| guard.reserved_bytes())
    }

    /// Returns unspent pre-reserved headroom still available inside this phase
    /// grant (`reserved_bytes.saturating_sub(charged_bytes)`).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unspent_bytes(&self) -> usize {
        self.reserved_bytes().saturating_sub(self.charged_bytes())
    }

    /// Charges `bytes` of working-set usage against this phase grant without
    /// double-charging the underlying [`MemoryPool`].
    ///
    /// For pre-reserved grants ([`MemoryLimit::Finite`] and
    /// [`MemoryLimit::Unknown`]), bytes within [`Self::admitted_bytes`] are
    /// accounted atomically with zero additional pool calls. For
    /// [`MemoryLimit::Infinite`] grants, actual usage is tracked on the phase
    /// [`TrackedReservation`] up to [`Self::admitted_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if charging `bytes`
    /// would exceed [`Self::admitted_bytes`], or
    /// [`DataFusionError::Execution`] if the internal reservation mutex is
    /// poisoned on an unbounded-pool grant.
    pub fn try_charge_within_grant(&self, bytes: usize) -> DataFusionResult<()> {
        if bytes == 0 {
            return Ok(());
        }
        if self.pre_reserved {
            let mut current = self.charged_bytes.load(AtomicOrdering::Acquire);
            loop {
                let next = current
                    .checked_add(bytes)
                    .filter(|&total| total <= self.admitted_bytes)
                    .ok_or_else(|| {
                        DataFusionError::ResourcesExhausted(format!(
                            "merge phase grant exhausted: requested {bytes} bytes with {current} charged of {} admitted",
                            self.admitted_bytes
                        ))
                    })?;
                match self.charged_bytes.compare_exchange_weak(
                    current,
                    next,
                    AtomicOrdering::AcqRel,
                    AtomicOrdering::Acquire,
                ) {
                    Ok(_) => return Ok(()),
                    Err(observed) => current = observed,
                }
            }
        }

        let mut guard = self.reservation.lock().map_err(|_| {
            DataFusionError::Execution("merge phase grant reservation lock poisoned".to_string())
        })?;
        let current = self.charged_bytes.load(AtomicOrdering::Acquire);
        let next = current
            .checked_add(bytes)
            .filter(|&total| total <= self.admitted_bytes)
            .ok_or_else(|| {
                DataFusionError::ResourcesExhausted(format!(
                    "merge phase grant exhausted: requested {bytes} bytes with {current} charged of {} admitted",
                    self.admitted_bytes
                ))
            })?;
        guard.sync_exact(next)?;
        self.charged_bytes.store(next, AtomicOrdering::Release);
        Ok(())
    }

    /// Releases `bytes` of previously charged working-set usage back into this
    /// phase grant for reuse by sibling or subsequent owners in the same
    /// phase.
    ///
    /// For pre-reserved grants, the underlying pool reservation remains held
    /// until [`Self::release_grant`] or drop. For [`MemoryLimit::Infinite`]
    /// grants, the phase [`TrackedReservation`] is shrunk to match remaining
    /// charged bytes.
    pub fn release_within_grant(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        if self.pre_reserved {
            let _ = self.charged_bytes.try_update(
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
                |current| Some(current.saturating_sub(bytes)),
            );
            return;
        }
        if let Ok(mut guard) = self.reservation.lock() {
            let current = self.charged_bytes.load(AtomicOrdering::Acquire);
            let next = current.saturating_sub(bytes);
            let _ = guard.sync_exact(next);
            self.charged_bytes.store(next, AtomicOrdering::Release);
        }
    }

    /// Explicitly releases 100% of this phase grant's reserved bytes back to
    /// the query [`MemoryPool`] and zeroes its admitted and charged counters.
    ///
    /// Dropping [`MergePhaseGrant`] also releases 100% of reserved bytes
    /// automatically on success, error, or cancellation.
    #[cfg(test)]
    pub(crate) fn release_grant(&mut self) {
        self.admitted_bytes = 0;
        self.per_owner_bytes = 0;
        self.charged_bytes.store(0, AtomicOrdering::Release);
        let reservation = self
            .reservation
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = reservation.sync_exact(0);
    }
}

#[path = "memory_stream.rs"]
mod stream;
pub use stream::TrackedReservation;
use stream::{ALIGN_BUCKETS, EvictedBuffers, ParkedAlignedBuf, TypedParkedBuf};
pub(crate) use stream::{
    CancelOnDropGuard, IngestReservationPool, RetainedBatchStream, RetainedBatches,
    abort_and_drain_join_set, estimate_flat_tag_table_bytes, flat_tag_table_next_growth_peak,
    vec_growth_bytes_for,
};
#[cfg(feature = "test-support")]
pub use stream::{GovernedMemoryPool, reclaim_target_bytes};

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;
