//! Shared DataFusion memory-pool reservation, growth-estimation, cancellation,
//! and retained-batch streaming owners for `oracle/`.
//!
//! All fused and Vortex-engine operators reserve scratch, hash-table,
//! accumulator, Top-K, and retained output-batch bytes through
//! [`TrackedReservation`] (also re-exported as `FusedReservation` under
//! `oracle/fused/memory.rs`). Positive memory growth is always admitted
//! immediately against the query's [`MemoryPool`] before allocation/mutation so
//! tight memory limits fail cleanly with [`DataFusionError::ResourcesExhausted`],
//! while shrinking is batched at [`MEMORY_SYNC_GRANULARITY`] to avoid pool lock
//! contention in steady-state hot loops. Dropping any reservation immediately
//! settles all governed bytes back to zero.

use std::any::{Any, TypeId};
use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use arrow::array::RecordBatch;
use arrow::datatypes::SchemaRef;
use datafusion::error::Result as DataFusionResult;
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::RecordBatchStream;
use futures_util::Stream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Sync granularity (`1 MiB`) used for batched shrink updates so hot loops
/// avoid global pool lock contention while positive growth is always admitted
/// immediately.
pub(crate) const MEMORY_SYNC_GRANULARITY: usize = 1024 * 1024;

/// Minimum log2 shift for resident buffers pooled in [`RegionDepot`] (`4 KiB`).
pub(crate) const REGION_MIN_SHIFT: u32 = 12;

/// Minimum buffer capacity (`4 KiB`) eligible for pooling in [`RegionDepot`].
pub(crate) const REGION_MIN: usize = 1 << REGION_MIN_SHIFT;

/// Number of power-of-two size classes managed by [`RegionDepot`]
/// (`4 KiB` through `1 GiB`, inclusive).
pub(crate) const REGION_CLASSES: usize = 19;

/// Maximum power-of-two size class (`1 GiB`) pooled by [`RegionDepot`].
pub(crate) const REGION_MAX: usize = REGION_MIN << (REGION_CLASSES - 1);

/// Default process-wide byte cap (`256 MiB`) for resident buffers parked in
/// [`oracle_region_depot`].
pub(crate) const DEFAULT_REGION_DEPOT_BYTES: usize = 256 * 1024 * 1024;

/// Returns the process-wide [`RegionDepot`] shared across Oracle queries so
/// consecutive executions reuse already-faulted resident scratch and radix
/// buffers instead of returning pages to the OS between queries.
#[must_use]
pub(crate) fn oracle_region_depot() -> &'static RegionDepot {
    static DEPOT: OnceLock<RegionDepot> = OnceLock::new();
    DEPOT.get_or_init(RegionDepot::new)
}

/// Type-erased parked `Vec<T>` allocation (`len == 0`) stored alongside its
/// exact backing byte capacity for global LRU accounting.
struct TypedParkedBuf {
    /// Backing capacity in bytes (`vec.capacity() * size_of::<T>()`).
    bytes: usize,
    /// Cleared `Vec<T>` boxed as `Any + Send` so it is always dropped or
    /// reclaimed with its exact original allocator layout.
    buf: Box<dyn Any + Send>,
}

/// Mutex-protected internal queues and monotonic LRU clock for [`RegionDepot`].
struct RegionDepotState {
    /// Monotonic logical timestamp incremented on each park operation for
    /// global oldest-first LRU eviction across all classes.
    clock: u64,
    /// Size-classed byte-buffer buckets (`REGION_MIN << class`).
    buckets: [VecDeque<(u64, Vec<u8>)>; REGION_CLASSES],
    /// Size-classed typed `Vec<T>` buckets keyed by `(TypeId::of::<T>(), class)`.
    typed_buckets: HashMap<(TypeId, usize), VecDeque<(u64, TypedParkedBuf)>>,
}

impl RegionDepotState {
    /// Creates an empty depot state with zero parked buffers.
    fn new() -> Self {
        Self {
            clock: 0,
            buckets: std::array::from_fn(|_| VecDeque::new()),
            typed_buckets: HashMap::new(),
        }
    }
}

/// Process-wide size-classed pool of already-faulted resident buffers bounded
/// by a hard byte cap with global oldest-first LRU eviction.
///
/// Buffers below [`REGION_MIN`] (`4 KiB`) or individually exceeding
/// [`Self::max_bytes`] are never parked. [`Self::take`] pops the most recently
/// parked (cache-warm) buffer from the exact matching power-of-two size class
/// and clears its length without deallocating capacity; [`Self::put`] parks
/// returned buffers at the back of their floor-power-of-two class and evicts
/// the oldest parked buffers across all classes whenever parking would exceed
/// [`Self::max_bytes`].
///
/// Query-level memory governance stays strictly in [`TrackedReservation`]:
/// callers use [`PooledBytes`] / [`PooledVec`] or explicit reservation syncs so
/// every leased buffer's full capacity is charged against the query's
/// [`MemoryPool`] while in use and settled to zero before returning the buffer
/// to the depot.
pub(crate) struct RegionDepot {
    /// Maximum total parked capacity in bytes across all size classes.
    max_bytes: usize,
    /// Atomic total capacity in bytes currently parked in [`Self::state`].
    parked_bytes: AtomicUsize,
    /// Count of [`Self::take`] / [`Self::take_vec`] hits served from parked buffers.
    takes: AtomicU64,
    /// Count of [`Self::take`] / [`Self::take_vec`] misses that allocated fresh memory.
    allocs: AtomicU64,
    /// Count of parked buffers evicted by global LRU to stay within [`Self::max_bytes`].
    evictions: AtomicU64,
    /// Protected size-class deques and monotonic LRU clock.
    state: Mutex<RegionDepotState>,
}

impl Debug for RegionDepot {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionDepot")
            .field("max_bytes", &self.max_bytes)
            .field("parked_bytes", &self.parked_bytes())
            .field("takes", &self.takes())
            .field("allocs", &self.allocs())
            .field("evictions", &self.evictions())
            .finish_non_exhaustive()
    }
}

impl Default for RegionDepot {
    fn default() -> Self {
        Self::new()
    }
}

impl RegionDepot {
    /// Creates a new [`RegionDepot`] bounded by [`DEFAULT_REGION_DEPOT_BYTES`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_max_bytes(DEFAULT_REGION_DEPOT_BYTES)
    }

    /// Creates a new [`RegionDepot`] bounded by `max_bytes`.
    #[must_use]
    pub(crate) fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            parked_bytes: AtomicUsize::new(0),
            takes: AtomicU64::new(0),
            allocs: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            state: Mutex::new(RegionDepotState::new()),
        }
    }

    /// Returns the configured hard cap on parked bytes.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns total capacity in bytes currently parked in this depot.
    #[inline]
    #[must_use]
    pub(crate) fn parked_bytes(&self) -> usize {
        self.parked_bytes.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of resident buffer hits served by [`Self::take`] and
    /// [`Self::take_vec`].
    #[inline]
    #[must_use]
    pub(crate) fn takes(&self) -> u64 {
        self.takes.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of fresh allocations performed on depot misses.
    #[inline]
    #[must_use]
    pub(crate) fn allocs(&self) -> u64 {
        self.allocs.load(AtomicOrdering::Relaxed)
    }

    /// Returns the number of parked buffers evicted by global LRU.
    #[inline]
    #[must_use]
    pub(crate) fn evictions(&self) -> u64 {
        self.evictions.load(AtomicOrdering::Relaxed)
    }

    /// Rounds `min_bytes` up to the allocation size used by [`Self::take`]:
    /// `0` for zero, power-of-two in `[REGION_MIN, REGION_MAX]`, or page-rounded
    /// multiple of [`REGION_MIN`] above [`REGION_MAX`].
    #[inline]
    #[must_use]
    pub(crate) const fn region_bytes(min_bytes: usize) -> usize {
        if min_bytes == 0 {
            return 0;
        }
        let needed = if min_bytes < REGION_MIN {
            REGION_MIN
        } else {
            min_bytes
        };
        if let Some(pow2) = needed.checked_next_power_of_two()
            && pow2 <= REGION_MAX
        {
            return pow2;
        }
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

    /// Computes the size-class index for [`Self::take`] such that every buffer
    /// parked in that class has `capacity >= min_bytes`, or `None` for `0` or
    /// sizes exceeding [`REGION_MAX`].
    #[inline]
    #[must_use]
    pub(crate) const fn take_class_of(min_bytes: usize) -> Option<usize> {
        if min_bytes == 0 {
            return None;
        }
        let needed = if min_bytes < REGION_MIN {
            REGION_MIN
        } else {
            min_bytes
        };
        let Some(pow2) = needed.checked_next_power_of_two() else {
            return None;
        };
        if pow2 > REGION_MAX {
            return None;
        }
        Some((pow2.trailing_zeros() - REGION_MIN_SHIFT) as usize)
    }

    /// Returns the exact byte capacity for typed class `class` storing `T`:
    /// `(REGION_MIN << class)` rounded up to a whole multiple of `size_of::<T>()`.
    #[inline]
    #[must_use]
    const fn typed_class_bytes<T>(class: usize) -> usize {
        let elem_size = size_of::<T>();
        if elem_size == 0 {
            return 0;
        }
        let class_bytes = REGION_MIN << class;
        class_bytes.div_ceil(elem_size).saturating_mul(elem_size)
    }

    /// Computes the size-class index for [`Self::put`] when `cap` matches an
    /// exact power-of-two size class in `[REGION_MIN, REGION_MAX]`.
    ///
    /// Restricting parked byte buffers to exact class sizes guarantees that
    /// every buffer popped from class `c` has `capacity == (REGION_MIN << c)`,
    /// so pre-admitting [`Self::region_bytes`] always covers 100% of the
    /// checked-out buffer with zero gap.
    #[inline]
    #[must_use]
    pub(crate) const fn park_class_of(cap: usize) -> Option<usize> {
        if cap < REGION_MIN || cap > REGION_MAX || !cap.is_power_of_two() {
            return None;
        }
        let class = (cap.trailing_zeros() - REGION_MIN_SHIFT) as usize;
        if class < REGION_CLASSES {
            Some(class)
        } else {
            None
        }
    }

    /// Computes the size-class index for [`Self::put_vec`] when `cap_bytes`
    /// matches [`Self::typed_class_bytes::<T>(class)`] for some valid class.
    #[inline]
    #[must_use]
    const fn park_typed_class_of<T>(cap_bytes: usize) -> Option<usize> {
        if cap_bytes < REGION_MIN {
            return None;
        }
        let class = (cap_bytes.ilog2() - REGION_MIN_SHIFT) as usize;
        if class < REGION_CLASSES && cap_bytes == Self::typed_class_bytes::<T>(class) {
            Some(class)
        } else {
            None
        }
    }

    /// Pops a resident `Vec<u8>` with `capacity >= min_bytes` (and `len == 0`)
    /// from the matching size class, or allocates a fresh buffer of capacity
    /// [`Self::region_bytes(min_bytes)`] on miss.
    #[must_use]
    pub(crate) fn take(&self, min_bytes: usize) -> Vec<u8> {
        if min_bytes == 0 {
            return Vec::new();
        }
        if let Some(class) = Self::take_class_of(min_bytes) {
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock()
                && let Some((_, mut buf)) = state.buckets[class].pop_back()
            {
                buf.clear();
                self.parked_bytes
                    .fetch_sub(buf.capacity(), AtomicOrdering::Relaxed);
                self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                return buf;
            }
        }
        let cap = Self::region_bytes(min_bytes);
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(cap)
    }

    /// Returns `buf` to its [`Self::park_class_of`] bucket when
    /// `REGION_MIN <= buf.capacity() <= self.max_bytes`, evicting oldest parked
    /// buffers across all classes until `parked_bytes <= max_bytes`.
    ///
    /// Evicted buffers are dropped after releasing the internal depot lock.
    pub(crate) fn put(&self, mut buf: Vec<u8>) {
        let cap = buf.capacity();
        if cap < REGION_MIN || cap > self.max_bytes {
            return;
        }
        let Some(class) = Self::park_class_of(cap) else {
            return;
        };
        buf.clear();
        let mut evicted_bytes = Vec::new();
        let mut evicted_typed = Vec::new();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            self.evict_to_fit_locked(&mut state, cap, &mut evicted_bytes, &mut evicted_typed);
            state.clock = state.clock.wrapping_add(1);
            let stamp = state.clock;
            state.buckets[class].push_back((stamp, buf));
            self.parked_bytes.fetch_add(cap, AtomicOrdering::Relaxed);
        }
        drop(evicted_bytes);
        drop(evicted_typed);
    }

    /// Pops a resident `Vec<T>` with `capacity >= min_elems` (and `len == 0`)
    /// when `min_elems * size_of::<T>() >= REGION_MIN`, or allocates a fresh
    /// `Vec<T>` on miss (unrounded below [`REGION_MIN`]).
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
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let buf = self.take(min_bytes);
            let any: Box<dyn Any> = Box::new(buf);
            return *any.downcast::<Vec<T>>().expect("TypeId matched u8");
        }
        if let Some(class) = Self::take_class_of(min_bytes) {
            let key = (TypeId::of::<T>(), class);
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            let popped = self.state.lock().ok().and_then(|mut state| {
                let entry = state.typed_buckets.get_mut(&key)?.pop_back()?;
                if state
                    .typed_buckets
                    .get(&key)
                    .is_some_and(VecDeque::is_empty)
                {
                    state.typed_buckets.remove(&key);
                }
                self.parked_bytes
                    .fetch_sub(entry.1.bytes, AtomicOrdering::Relaxed);
                self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                Some(entry.1.buf)
            });
            if let Some(boxed) = popped
                && let Ok(mut vec) = boxed.downcast::<Vec<T>>()
            {
                vec.clear();
                return *vec;
            }
        }
        let target_bytes = Self::region_bytes(min_bytes);
        let target_elems = target_bytes.div_ceil(elem_size).max(min_elems);
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(target_elems)
    }

    /// Pops a resident `Vec<T>` with `capacity >= min_elems` and
    /// `capacity * size_of::<T>() <= max_bytes`, or allocates an exact
    /// `Vec::with_capacity(min_elems)` on miss so callers that pre-admitted
    /// `max_bytes` never over-allocate.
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
        self.take_vec(min_elems)
    }

    /// Clears `vec` (dropping all elements immediately) and parks its backing
    /// allocation when `cap_bytes` matches an exact typed size class in
    /// `[REGION_MIN, self.max_bytes]`, evicting oldest parked buffers across
    /// all classes to stay within budget.
    pub(crate) fn put_vec<T: Send + 'static>(&self, mut vec: Vec<T>) {
        let elem_size = size_of::<T>();
        if elem_size == 0 {
            return;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let any: Box<dyn Any> = Box::new(vec);
            let buf = *any.downcast::<Vec<u8>>().expect("TypeId matched u8");
            self.put(buf);
            return;
        }
        let cap_bytes = vec.capacity().saturating_mul(elem_size);
        if cap_bytes < REGION_MIN || cap_bytes > self.max_bytes {
            return;
        }
        let Some(class) = Self::park_typed_class_of::<T>(cap_bytes) else {
            return;
        };
        vec.clear();
        let key = (TypeId::of::<T>(), class);
        let entry = TypedParkedBuf {
            bytes: cap_bytes,
            buf: Box::new(vec),
        };
        let mut evicted_bytes = Vec::new();
        let mut evicted_typed = Vec::new();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            self.evict_to_fit_locked(
                &mut state,
                cap_bytes,
                &mut evicted_bytes,
                &mut evicted_typed,
            );
            state.clock = state.clock.wrapping_add(1);
            let stamp = state.clock;
            state
                .typed_buckets
                .entry(key)
                .or_default()
                .push_back((stamp, entry));
            self.parked_bytes
                .fetch_add(cap_bytes, AtomicOrdering::Relaxed);
        }
        drop(evicted_bytes);
        drop(evicted_typed);
    }

    /// Clears and parks a batch of `Vec<T>` buffers whose byte capacities match
    /// exact size classes in `[REGION_MIN, self.max_bytes]`, acquiring the
    /// internal depot lock **once** for the entire batch.
    ///
    /// Buffers that do not match an exact size class, exceed `self.max_bytes`,
    /// or would push the batch itself above `self.max_bytes` are dropped outside
    /// the lock without contention. Evicted previously-parked buffers are also
    /// dropped after releasing the lock.
    ///
    /// # Panics
    ///
    /// Panics only if an internal type-id or peeked-iterator invariant is
    /// violated (unreachable under valid Rust type identity).
    pub(crate) fn put_vecs<T: Send + 'static>(&self, vecs: impl IntoIterator<Item = Vec<T>>) {
        let elem_size = size_of::<T>();
        if elem_size == 0 || self.max_bytes < REGION_MIN {
            return;
        }
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let mut staged: Vec<(usize, Vec<u8>)> = Vec::new();
            let mut accepted_bytes = 0usize;
            for vec in vecs {
                let any: Box<dyn Any> = Box::new(vec);
                let mut buf = *any.downcast::<Vec<u8>>().expect("TypeId matched u8");
                let cap = buf.capacity();
                if cap < REGION_MIN || cap > self.max_bytes {
                    continue;
                }
                let Some(class) = Self::park_class_of(cap) else {
                    continue;
                };
                if accepted_bytes.saturating_add(cap) > self.max_bytes {
                    continue;
                }
                buf.clear();
                accepted_bytes = accepted_bytes.saturating_add(cap);
                staged.push((class, buf));
            }
            if staged.is_empty() {
                return;
            }
            let mut evicted_bytes = Vec::new();
            let mut evicted_typed = Vec::new();
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock() {
                self.evict_to_fit_locked(
                    &mut state,
                    accepted_bytes,
                    &mut evicted_bytes,
                    &mut evicted_typed,
                );
                for (class, buf) in staged {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state.buckets[class].push_back((stamp, buf));
                }
                self.parked_bytes
                    .fetch_add(accepted_bytes, AtomicOrdering::Relaxed);
            }
            drop(evicted_bytes);
            drop(evicted_typed);
            return;
        }

        let mut staged: Vec<(usize, TypedParkedBuf)> = Vec::new();
        let mut accepted_bytes = 0usize;
        for mut vec in vecs {
            let cap_bytes = vec.capacity().saturating_mul(elem_size);
            if cap_bytes < REGION_MIN || cap_bytes > self.max_bytes {
                continue;
            }
            let Some(class) = Self::park_typed_class_of::<T>(cap_bytes) else {
                continue;
            };
            if accepted_bytes.saturating_add(cap_bytes) > self.max_bytes {
                continue;
            }
            vec.clear();
            accepted_bytes = accepted_bytes.saturating_add(cap_bytes);
            staged.push((
                class,
                TypedParkedBuf {
                    bytes: cap_bytes,
                    buf: Box::new(vec),
                },
            ));
        }
        if staged.is_empty() {
            return;
        }

        let type_id = TypeId::of::<T>();
        let mut evicted_bytes = Vec::new();
        let mut evicted_typed = Vec::new();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            self.evict_to_fit_locked(
                &mut state,
                accepted_bytes,
                &mut evicted_bytes,
                &mut evicted_typed,
            );
            let mut clock = state.clock;
            let mut iter = staged.into_iter().peekable();
            while let Some((class, first_entry)) = iter.next() {
                let queue = state.typed_buckets.entry((type_id, class)).or_default();
                clock = clock.wrapping_add(1);
                queue.push_back((clock, first_entry));
                while let Some(&(next_class, _)) = iter.peek() {
                    if next_class != class {
                        break;
                    }
                    let (_, entry) = iter.next().expect("peeked Some");
                    clock = clock.wrapping_add(1);
                    queue.push_back((clock, entry));
                }
            }
            state.clock = clock;
            self.parked_bytes
                .fetch_add(accepted_bytes, AtomicOrdering::Relaxed);
        }
        drop(evicted_bytes);
        drop(evicted_typed);
    }

    /// Evicts oldest parked entries across all byte and typed size classes
    /// until `parked_bytes + incoming_bytes <= self.max_bytes`, collecting
    /// evicted buffers so callers drop them outside the lock.
    fn evict_to_fit_locked(
        &self,
        state: &mut RegionDepotState,
        incoming_bytes: usize,
        evicted_bytes: &mut Vec<Vec<u8>>,
        evicted_typed: &mut Vec<Box<dyn Any + Send>>,
    ) {
        /// Identifies the globally oldest parked entry across all queues.
        enum OldestEntry {
            /// Oldest entry lives in a byte-buffer class queue.
            Bytes(usize, u64),
            /// Oldest entry lives in a typed `Vec<T>` class queue.
            Typed((TypeId, usize), u64),
        }

        let mut cur_parked = self.parked_bytes.load(AtomicOrdering::Relaxed);
        while cur_parked.saturating_add(incoming_bytes) > self.max_bytes {
            let mut oldest: Option<OldestEntry> = None;
            for (class, queue) in state.buckets.iter().enumerate() {
                if let Some(&(stamp, _)) = queue.front() {
                    let is_older = match oldest {
                        None => true,
                        Some(OldestEntry::Bytes(_, prev) | OldestEntry::Typed(_, prev)) => {
                            stamp < prev
                        }
                    };
                    if is_older {
                        oldest = Some(OldestEntry::Bytes(class, stamp));
                    }
                }
            }
            for (&key, queue) in &state.typed_buckets {
                if let Some(&(stamp, _)) = queue.front() {
                    let is_older = match oldest {
                        None => true,
                        Some(OldestEntry::Bytes(_, prev) | OldestEntry::Typed(_, prev)) => {
                            stamp < prev
                        }
                    };
                    if is_older {
                        oldest = Some(OldestEntry::Typed(key, stamp));
                    }
                }
            }
            match oldest {
                Some(OldestEntry::Bytes(class, _)) => {
                    if let Some((_, buf)) = state.buckets[class].pop_front() {
                        let freed = buf.capacity();
                        cur_parked = cur_parked.saturating_sub(freed);
                        self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
                        self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                        evicted_bytes.push(buf);
                    }
                }
                Some(OldestEntry::Typed(key, _)) => {
                    if let Some(queue) = state.typed_buckets.get_mut(&key)
                        && let Some((_, entry)) = queue.pop_front()
                    {
                        let freed = entry.bytes;
                        cur_parked = cur_parked.saturating_sub(freed);
                        self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
                        self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                        evicted_typed.push(entry.buf);
                        if queue.is_empty() {
                            state.typed_buckets.remove(&key);
                        }
                    }
                }
                None => break,
            }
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
pub(crate) struct PooledVec<'a, T: Send + 'static> {
    /// Backing typed vector returned to [`Self::depot`] on drop.
    vec: Vec<T>,
    /// Query-owned reservation dropped before returning [`Self::vec`].
    reservation: Option<TrackedReservation>,
    /// Target depot receiving [`Self::vec`] on drop.
    depot: &'a RegionDepot,
}

impl<'a, T: Send + 'static> PooledVec<'a, T> {
    /// Leases a `Vec<T>` with capacity for at least `min_elems` elements from
    /// `depot`, admitting its full byte capacity against `pool` under `name`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// `pool` cannot admit the vector's byte capacity (releasing the
    /// reservation before returning any popped buffer to `depot`).
    pub(crate) fn try_take(
        depot: &'a RegionDepot,
        min_elems: usize,
        name: impl Into<String>,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let est_bytes = RegionDepot::pooled_vec_capacity_bytes::<T>(min_elems);
        let mut reservation = TrackedReservation::new(name, pool);
        reservation.sync_exact(est_bytes)?;
        let vec = depot.take_vec::<T>(min_elems);
        let actual_bytes = vec.capacity().saturating_mul(size_of::<T>());
        if actual_bytes != reservation.reserved()
            && let Err(err) = reservation.sync_exact(actual_bytes)
        {
            drop(reservation);
            depot.put_vec(vec);
            return Err(err);
        }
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
    pub(crate) fn reserved_bytes(&self) -> usize {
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
            let overlap_peak = old_cap.saturating_add(next_target);
            if let Some(res) = self.reservation.as_mut() {
                res.try_grow_to(overlap_peak)?;
            }
            let mut next_buf = self.depot.take(next_target);
            let actual_overlap = old_cap.saturating_add(next_buf.capacity());
            if actual_overlap > overlap_peak
                && let Some(res) = self.reservation.as_mut()
                && let Err(err) = res.try_grow_to(actual_overlap)
            {
                self.depot.put(next_buf);
                let _ = res.sync_exact(old_cap);
                return Err(err);
            }
            next_buf.extend_from_slice(&self.vec);
            let old = std::mem::replace(&mut self.vec, next_buf);
            self.depot.put(old);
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
        // Release the query's `TrackedReservation` BEFORE parking the empty
        // backing allocation so `pool.reserved()` settles to 0 immediately.
        let _ = self.reservation.take();
        let vec = std::mem::take(&mut self.vec);
        self.depot.put_vec(vec);
    }
}

/// Computes the exact heap byte allocation of DataFusion's
/// `FlatTagTable<u32>::with_capacity(expected_groups)`:
/// `5 * expected_groups.saturating_mul(4).div_ceil(3).max(16).next_power_of_two() + 16`,
/// or `0` when `expected_groups == 0`.
///
/// DataFusion's `FlatTagTable<u32>` sizes its bucket count to
/// `buckets = max(16, ceil(4 * expected_groups / 3)).next_power_of_two()`,
/// allocating `buckets + 16` control bytes (`u8`) and `buckets` slot indices
/// (`u32`), totaling `5 * buckets + 16` bytes.
#[inline]
#[must_use]
pub(crate) const fn estimate_flat_tag_table_bytes(expected_groups: usize) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    if expected_groups == 0 {
        return 0;
    }
    let scaled = expected_groups.saturating_mul(4).div_ceil(3);
    let min_buckets = if scaled < GROUP_WIDTH {
        GROUP_WIDTH
    } else {
        scaled
    };
    let buckets = match min_buckets.checked_next_power_of_two() {
        Some(b) => b,
        None => usize::MAX / BYTES_PER_SLOT,
    };
    buckets
        .saturating_mul(BYTES_PER_SLOT)
        .saturating_add(GROUP_WIDTH)
}

/// Computes the peak additional heap bytes [`FlatTagTable<u32>`] will allocate
/// if one more entry is inserted and triggers its 75% (`cap - cap / 4`)
/// load-factor resize (`allocation_size = cap * 5 + 16`), or `0` if no resize
/// will occur.
///
/// During `FlatTagTable::grow`, the new control+slot allocation (`next_bytes`)
/// is allocated while the old allocation remains live, so callers must admit
/// the full `next_bytes` peak before insertion and reconcile after the old
/// allocation is dropped.
#[inline]
#[must_use]
pub(crate) fn flat_tag_table_next_growth_peak(table: &FlatTagTable<u32>) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let cur_bytes = table.allocation_size();
    let cap = cur_bytes.saturating_sub(GROUP_WIDTH) / BYTES_PER_SLOT;
    let growth_limit = cap.saturating_sub(cap >> 2);
    if cap == 0 || table.len() >= growth_limit {
        let next_cap = cap.saturating_mul(2).max(GROUP_WIDTH);
        next_cap
            .saturating_mul(BYTES_PER_SLOT)
            .saturating_add(GROUP_WIDTH)
    } else {
        0
    }
}

/// Computes the additional heap bytes required if `add` elements are pushed
/// into `vec`, independently of any sibling vectors, or `0` if existing
/// capacity suffices.
#[inline]
#[must_use]
pub(crate) fn vec_growth_bytes_for<T>(vec: &Vec<T>, add: usize) -> usize {
    if add == 0 {
        return 0;
    }
    let needed = vec.len().saturating_add(add);
    if needed <= vec.capacity() {
        return 0;
    }
    let min_cap = if size_of::<T>() == 1 {
        8
    } else if size_of::<T>() <= 1_024 {
        4
    } else {
        1
    };
    let next_cap = vec.capacity().saturating_mul(2).max(min_cap).max(needed);
    next_cap
        .saturating_sub(vec.capacity())
        .saturating_mul(size_of::<T>())
}

/// RAII cancellation guard that cancels a child [`CancellationToken`] on drop
/// when a stream or task is aborted early.
///
/// Every operator attaches this guard to its child worker token so dropping an
/// active stream immediately stops in-flight workers without relying on an
/// external parent token.
pub(crate) struct CancelOnDropGuard(pub(crate) CancellationToken);

impl Drop for CancelOnDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Aborts every remaining task in `join_set` and drains their handles so all
/// worker-owned [`TrackedReservation`]s drop before returning to the caller.
pub(crate) async fn abort_and_drain_join_set<T: 'static>(join_set: &mut JoinSet<T>) {
    join_set.abort_all();
    while join_set.join_next().await.is_some() {}
}

/// Test-only per-thread and cross-thread counters for [`TrackedReservation`]
/// pool traffic.
///
/// Compiled only under `cfg(test)`, so production reservations carry no
/// counter fields, branches, or atomics.
#[cfg(test)]
mod reservation_counters {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Pool-traffic and mutex-acquisition totals observed through
    /// [`TrackedReservation`], [`IngestReservationPool`], and [`RegionDepot`].
    ///
    /// [`TrackedReservation`]: super::TrackedReservation
    /// [`IngestReservationPool`]: super::IngestReservationPool
    /// [`RegionDepot`]: super::RegionDepot
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct ReservationCounts {
        /// Calls to any [`TrackedReservation`] growth/shrink entry point,
        /// including attempts that resolve to a no-op without calling the pool.
        pub(crate) reservation_attempts: usize,
        /// Calls that reached the underlying DataFusion `MemoryReservation`
        /// (`try_grow` or `shrink`).
        pub(crate) pool_growth_calls: usize,
        /// Actual `std::sync::Mutex::lock()` acquisitions on
        /// [`IngestReservationPool`] and [`RegionDepot`].
        pub(crate) reservation_lock_acquires: usize,
    }

    thread_local! {
        /// Running totals for the current thread.
        static COUNTS: Cell<ReservationCounts> = const {
            Cell::new(ReservationCounts {
                reservation_attempts: 0,
                pool_growth_calls: 0,
                reservation_lock_acquires: 0,
            })
        };
    }

    /// Whether a [`ReservationScope`] is actively observing cross-thread
    /// reservation traffic.
    static SCOPE_ACTIVE: AtomicBool = AtomicBool::new(false);
    /// Cross-thread reservation attempts accumulated inside [`ReservationScope`].
    static SCOPE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    /// Cross-thread pool growth/shrink calls accumulated inside [`ReservationScope`].
    static SCOPE_POOL_CALLS: AtomicUsize = AtomicUsize::new(0);
    /// Cross-thread mutex lock acquisitions accumulated inside [`ReservationScope`].
    static SCOPE_LOCKS: AtomicUsize = AtomicUsize::new(0);
    /// Serializes [`ReservationScope`] owners so concurrent async tests never
    /// interleave cross-thread counts.
    static SCOPE_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Records one [`TrackedReservation`] entry-point call.
    #[inline]
    pub(super) fn note_attempt() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.reservation_attempts = v.reservation_attempts.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one call that reached the underlying DataFusion
    /// `MemoryReservation` (`try_grow` or `shrink`).
    #[inline]
    pub(super) fn note_pool_call() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.pool_growth_calls = v.pool_growth_calls.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_POOL_CALLS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one actual `Mutex::lock()` acquisition on
    /// [`IngestReservationPool`] or [`RegionDepot`].
    #[inline]
    pub(super) fn note_lock_acquire() {
        COUNTS.with(|c| {
            let mut v = c.get();
            v.reservation_lock_acquires = v.reservation_lock_acquires.saturating_add(1);
            c.set(v);
        });
        if SCOPE_ACTIVE.load(Ordering::Relaxed) {
            SCOPE_LOCKS.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Runs `f` and returns `(result, delta)` with the reservation traffic
    /// generated on this thread while `f` ran.
    pub(crate) fn count_reservation_work<R>(f: impl FnOnce() -> R) -> (R, ReservationCounts) {
        let before = COUNTS.with(Cell::get);
        let result = f();
        let after = COUNTS.with(Cell::get);
        (
            result,
            ReservationCounts {
                reservation_attempts: after.reservation_attempts - before.reservation_attempts,
                pool_growth_calls: after.pool_growth_calls - before.pool_growth_calls,
                reservation_lock_acquires: after.reservation_lock_acquires
                    - before.reservation_lock_acquires,
            },
        )
    }

    /// Scoped cross-thread observer aggregating [`TrackedReservation`] traffic
    /// across spawned worker threads.
    ///
    /// Serialized across tests via [`SCOPE_MUTEX`] and automatically disabled
    /// on drop.
    pub(crate) struct ReservationScope {
        /// Exclusive guard preventing concurrent tests from overlapping scopes.
        _lock: tokio::sync::MutexGuard<'static, ()>,
    }

    impl ReservationScope {
        /// Acquires exclusive ownership of the cross-thread observer, resets
        /// counters to zero, and activates recording.
        pub(crate) async fn enter() -> Self {
            let lock = SCOPE_MUTEX.lock().await;
            SCOPE_ATTEMPTS.store(0, Ordering::SeqCst);
            SCOPE_POOL_CALLS.store(0, Ordering::SeqCst);
            SCOPE_LOCKS.store(0, Ordering::SeqCst);
            SCOPE_ACTIVE.store(true, Ordering::SeqCst);
            Self { _lock: lock }
        }

        /// Returns the aggregated reservation counts observed across all
        /// threads since this scope was entered.
        #[must_use]
        pub(crate) fn snapshot(&self) -> ReservationCounts {
            ReservationCounts {
                reservation_attempts: SCOPE_ATTEMPTS.load(Ordering::SeqCst),
                pool_growth_calls: SCOPE_POOL_CALLS.load(Ordering::SeqCst),
                reservation_lock_acquires: SCOPE_LOCKS.load(Ordering::SeqCst),
            }
        }
    }

    impl Drop for ReservationScope {
        fn drop(&mut self) {
            SCOPE_ACTIVE.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
pub(crate) use self::reservation_counters::{
    ReservationCounts, ReservationScope, count_reservation_work,
};

/// Query-owned DataFusion memory-pool reservation tracking scratch, hash-table,
/// accumulator, and retained output bytes for one Oracle operator execution.
///
/// Positive growth above [`Self::reserved`] is admitted immediately against the
/// pool; shrinking is batched at [`MEMORY_SYNC_GRANULARITY`] unless exact
/// reconciliation is requested via [`Self::sync_exact`]. Dropping releases all
/// governed bytes automatically.
pub(crate) struct TrackedReservation {
    /// Underlying DataFusion pool reservation released automatically on drop.
    reservation: MemoryReservation,
    /// Bytes currently reserved against [`Self::reservation`].
    reserved: usize,
}

impl TrackedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            reservation: MemoryConsumer::new(name.into()).register(pool),
            reserved: 0,
        }
    }

    /// Returns the number of bytes currently reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
        self.reserved
    }

    /// Alias for [`Self::reserved`] returning the number of bytes currently
    /// reserved against the pool.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Admits any positive growth above [`Self::reserved`] immediately against
    /// the memory pool, and shrinks when freed bytes reach
    /// [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// Positive growth is never deferred so retained operator state cannot
    /// exceed admitted memory before reconciliation.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.try_grow(delta)?;
            self.reserved = current_bytes;
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at stage boundaries,
    /// initial scratch reservations, and cleanup).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `current_bytes`.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if current_bytes > self.reserved {
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.shrink(self.reserved - current_bytes);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Pre-admits growth so at least `needed_bytes` are reserved without
    /// shrinking existing headroom when `needed_bytes <= self.reserved`.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit the growth delta.
    pub(crate) fn try_grow_to(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if needed_bytes > self.reserved {
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.try_grow(needed_bytes - self.reserved)?;
            self.reserved = needed_bytes;
        }
        Ok(())
    }

    /// Wraps an existing [`MemoryReservation`] in a [`TrackedReservation`]
    /// without altering its pool accounting.
    #[inline]
    #[must_use]
    pub(crate) fn from_reservation(reservation: MemoryReservation) -> Self {
        let reserved = reservation.size();
        Self {
            reservation,
            reserved,
        }
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        #[cfg(test)]
        reservation_counters::note_attempt();
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            #[cfg(test)]
            reservation_counters::note_pool_call();
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for ingest worker [`TrackedReservation`]s that shrinks
/// incrementally as output-partition merging drains and drops ingest chunks.
///
/// If the internal mutex is ever poisoned, release methods conservatively leave
/// charges intact until the pool drops rather than under-accounting.
pub(crate) struct IngestReservationPool {
    /// Per-worker ingest reservations awaiting release.
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl IngestReservationPool {
    /// Creates a new [`IngestReservationPool`] owning all workers' ingest
    /// reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained worker chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut guard) = self.reservations.lock() {
            for res in guard.iter_mut() {
                if bytes == 0 {
                    break;
                }
                bytes -= res.shrink_up_to(bytes);
            }
        }
    }

    /// Shrinks excess reserved bytes down to `target_bytes` while keeping at
    /// least `target_bytes` continuously charged with zero release/reacquire gap.
    pub(crate) fn shrink_to(&self, target_bytes: usize) {
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut guard) = self.reservations.lock() {
            let total: usize = guard.iter().map(TrackedReservation::reserved_bytes).sum();
            let mut excess = total.saturating_sub(target_bytes);
            for res in guard.iter_mut() {
                if excess == 0 {
                    break;
                }
                excess -= res.shrink_up_to(excess);
            }
        }
    }

    /// Appends a live [`TrackedReservation`] into this pool so handoff buffers
    /// remain continuously governed until consumed by merge partitions.
    pub(crate) fn push_reservation(&self, res: TrackedReservation) {
        if res.reserved_bytes() == 0 {
            return;
        }
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut guard) = self.reservations.lock() {
            guard.push(res);
        }
    }
}

/// Borrowed reservation provenance for radix repartitioning.
///
/// Distinguishes releasing drained ingest chunks against
/// [`IngestReservationPool`] from subtracting local retained bytes from
/// [`Self::base_bytes`] when repartitioning merge-owned sub-buckets.
pub(crate) struct ScatterAccounting<'a> {
    /// Live merge-stage reservation receiving bucket growth/shrink syncs.
    pub(crate) tracked: &'a mut TrackedReservation,
    /// Retained local bytes held outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// Optional ingest reservation pool drained as ingest chunks are freed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
}

impl ScatterAccounting<'_> {
    /// Accounts for `freed` bytes from a drained input chunk by either releasing
    /// from [`Self::ingest_res`] or subtracting from [`Self::base_bytes`].
    #[inline]
    pub(crate) fn release_drained(&mut self, freed: usize) {
        if let Some(ingest) = self.ingest_res {
            ingest.release(freed);
        } else {
            self.base_bytes = self.base_bytes.saturating_sub(freed);
        }
    }

    /// Syncs `self.base_bytes + active_bytes` against [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync(self.base_bytes.saturating_add(active_bytes))
    }

    /// Forces an exact sync of `self.base_bytes + active_bytes` against
    /// [`Self::tracked`].
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn sync_exact_with(&mut self, active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .sync_exact(self.base_bytes.saturating_add(active_bytes))
    }

    /// Pre-admits growth so at least `self.base_bytes + needed_active_bytes`
    /// are reserved against [`Self::tracked`] before mutating scatter buffers.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(crate) fn try_grow_with(&mut self, needed_active_bytes: usize) -> DataFusionResult<()> {
        self.tracked
            .try_grow_to(self.base_bytes.saturating_add(needed_active_bytes))
    }
}

/// Emitted output [`RecordBatch`]es paired with the query-owned
/// [`TrackedReservation`]s keeping their bytes charged while buffered or yielded.
///
/// Each yielded batch's byte charge stays live until the next [`Self::pop_next`]
/// poll (when the previously yielded batch's bytes are released), stream EOF
/// (`None`), or `drop`.
pub(crate) struct RetainedBatches {
    /// Unemitted output batches queued for stream emission.
    batches: VecDeque<RecordBatch>,
    /// Query-owned memory reservations backing [`Self::batches`] and the most
    /// recently yielded batch.
    reservations: VecDeque<TrackedReservation>,
    /// Byte size of the previously yielded batch, released on the next
    /// [`Self::pop_next`] call (or on stream completion / drop).
    pending_release_bytes: usize,
}

impl Debug for RetainedBatches {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let reserved: usize = self
            .reservations
            .iter()
            .map(TrackedReservation::reserved)
            .sum();
        f.debug_struct("RetainedBatches")
            .field("batches", &self.batches.len())
            .field("reserved_bytes", &reserved)
            .field("pending_release_bytes", &self.pending_release_bytes)
            .finish()
    }
}

impl RetainedBatches {
    /// Constructs a single empty [`RecordBatch`] queue with zero reserved bytes.
    #[must_use]
    pub(crate) fn empty(schema: SchemaRef) -> Self {
        let mut batches = VecDeque::with_capacity(1);
        batches.push_back(RecordBatch::new_empty(schema));
        Self {
            batches,
            reservations: VecDeque::new(),
            pending_release_bytes: 0,
        }
    }

    /// Wraps a single pre-admitted [`RecordBatch`] and its
    /// [`TrackedReservation`].
    #[must_use]
    pub(crate) fn single(batch: RecordBatch, reservation: TrackedReservation) -> Self {
        Self::single_optional(batch, Some(reservation))
    }

    /// Wraps a single [`RecordBatch`] and an optional [`TrackedReservation`].
    #[must_use]
    pub(crate) fn single_optional(
        batch: RecordBatch,
        reservation: Option<TrackedReservation>,
    ) -> Self {
        let mut batches = VecDeque::with_capacity(1);
        batches.push_back(batch);
        let mut reservations = VecDeque::with_capacity(1);
        if let Some(res) = reservation
            && res.reserved() > 0
        {
            reservations.push_back(res);
        }
        Self {
            batches,
            reservations,
            pending_release_bytes: 0,
        }
    }

    /// Wraps multiple pre-admitted [`RecordBatch`]es and their backing
    /// [`TrackedReservation`]s.
    #[must_use]
    pub(crate) fn from_parts(
        batches: Vec<RecordBatch>,
        reservations: Vec<TrackedReservation>,
    ) -> Self {
        Self {
            batches: VecDeque::from(batches),
            reservations: reservations
                .into_iter()
                .filter(|r| r.reserved() > 0)
                .collect(),
            pending_release_bytes: 0,
        }
    }

    /// Returns the total number of rows across all queued batches.
    #[must_use]
    pub(crate) fn total_rows(&self) -> usize {
        self.batches.iter().map(RecordBatch::num_rows).sum()
    }

    /// Releases `to_release` bytes from the front of [`Self::reservations`].
    fn release_bytes(&mut self, mut to_release: usize) {
        while to_release > 0 {
            let Some(front) = self.reservations.front_mut() else {
                break;
            };
            let cur = front.reserved();
            if to_release >= cur {
                to_release -= cur;
                let _ = self.reservations.pop_front();
            } else {
                let _ = front.sync_exact(cur - to_release);
                to_release = 0;
            }
        }
    }

    /// Releases the previously yielded batch's reservation (if any), then pops
    /// the next batch while retaining its reservation until the subsequent poll,
    /// stream completion (`None`), or drop.
    pub(crate) fn pop_next(&mut self) -> Option<RecordBatch> {
        let prev_release = std::mem::take(&mut self.pending_release_bytes);
        if prev_release > 0 {
            self.release_bytes(prev_release);
        }
        let Some(batch) = self.batches.pop_front() else {
            self.reservations.clear();
            return None;
        };
        self.pending_release_bytes = batch.get_array_memory_size();
        Some(batch)
    }

    /// Consumes the retained batches into a plain `Vec<RecordBatch>` for tests,
    /// releasing all backing reservations.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_batches(self) -> Vec<RecordBatch> {
        self.batches.into_iter().collect()
    }
}

/// Internal state machine for [`RetainedBatchStream`].
enum RetainedBatchStreamState {
    /// Producer future has not yet completed.
    Pending(Pin<Box<dyn Future<Output = DataFusionResult<RetainedBatches>> + Send>>),
    /// Producer completed; yielding retained batches while keeping each yielded
    /// batch's [`TrackedReservation`] live until the next poll, EOF, or drop.
    Streaming(RetainedBatches),
    /// Terminal state after EOF or error emission.
    Done,
}

/// Shared [`RecordBatchStream`] for Oracle operators that guarantees by
/// construction that every yielded [`RecordBatch`]'s [`TrackedReservation`]
/// stays live across `Some(Ok(batch))` until the next stream poll, EOF (`None`),
/// or `drop(stream)`.
pub(crate) struct RetainedBatchStream {
    /// Output schema reported by [`RecordBatchStream::schema`].
    schema: SchemaRef,
    /// Current stream phase.
    state: RetainedBatchStreamState,
}

impl RetainedBatchStream {
    /// Creates a [`RetainedBatchStream`] driven by an async producer future
    /// yielding [`RetainedBatches`].
    #[must_use]
    pub(crate) fn new<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<RetainedBatches>> + Send + 'static,
    {
        Self {
            schema,
            state: RetainedBatchStreamState::Pending(Box::pin(fut)),
        }
    }

    /// Creates a [`RetainedBatchStream`] from an async producer future yielding
    /// a single `(RecordBatch, TrackedReservation)`.
    #[must_use]
    pub(crate) fn from_single<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, TrackedReservation)>> + Send + 'static,
    {
        Self::new(schema, async move {
            let (batch, reservation) = fut.await?;
            Ok(RetainedBatches::single(batch, reservation))
        })
    }

    /// Creates a [`RetainedBatchStream`] from an async producer future yielding
    /// a single `(RecordBatch, Option<TrackedReservation>)`.
    #[must_use]
    pub(crate) fn from_single_optional<F>(schema: SchemaRef, fut: F) -> Self
    where
        F: Future<Output = DataFusionResult<(RecordBatch, Option<TrackedReservation>)>>
            + Send
            + 'static,
    {
        Self::new(schema, async move {
            let (batch, reservation) = fut.await?;
            Ok(RetainedBatches::single_optional(batch, reservation))
        })
    }

    /// Creates a [`RetainedBatchStream`] that yields one empty [`RecordBatch`]
    /// for `schema` with zero reserved bytes.
    #[must_use]
    pub(crate) fn empty(schema: SchemaRef) -> Self {
        let retained = RetainedBatches::empty(Arc::clone(&schema));
        Self {
            schema,
            state: RetainedBatchStreamState::Streaming(retained),
        }
    }
}

impl Stream for RetainedBatchStream {
    type Item = DataFusionResult<RecordBatch>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                RetainedBatchStreamState::Pending(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(retained)) => {
                        this.state = RetainedBatchStreamState::Streaming(retained);
                    }
                    Poll::Ready(Err(err)) => {
                        this.state = RetainedBatchStreamState::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                RetainedBatchStreamState::Streaming(retained) => {
                    return if let Some(batch) = retained.pop_next() {
                        Poll::Ready(Some(Ok(batch)))
                    } else {
                        this.state = RetainedBatchStreamState::Done;
                        Poll::Ready(None)
                    };
                }
                RetainedBatchStreamState::Done => return Poll::Ready(None),
            }
        }
    }
}

impl RecordBatchStream for RetainedBatchStream {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
    use futures_util::StreamExt as _;

    use super::{
        MEMORY_SYNC_GRANULARITY, PooledBytes, PooledVec, REGION_MIN, RegionDepot,
        RetainedBatchStream, RetainedBatches, TrackedReservation, estimate_flat_tag_table_bytes,
    };

    /// Verifies [`RegionDepot`] reuses the exact resident backing allocation
    /// across `take`/`put` cycles, enforces oldest-first global LRU eviction
    /// across size classes within its byte cap, drops oversized returns without
    /// evicting resident buffers, and settles [`TrackedReservation`] to zero on
    /// drop and OOM through [`PooledBytes`] and [`PooledVec`].
    #[test]
    fn region_depot_reuses_resident_buffers_and_respects_budget_eviction() {
        let depot = RegionDepot::with_max_bytes(24 * 1024);

        // 1. First take allocates (miss), put parks, second take reuses exact pointer.
        let mut first = depot.take(8 * 1024);
        assert_eq!(first.capacity(), 8 * 1024);
        assert_eq!(depot.allocs(), 1);
        assert_eq!(depot.takes(), 0);
        first.extend_from_slice(&[0xAB; 64]);
        let first_ptr = first.as_ptr();
        depot.put(first);
        assert_eq!(depot.parked_bytes(), 8 * 1024);

        let second = depot.take(8 * 1024);
        assert_eq!(second.len(), 0, "reused buffer must have length cleared");
        assert_eq!(
            second.as_ptr(),
            first_ptr,
            "second identical take after put must reuse the exact resident pointer"
        );
        assert_eq!(depot.takes(), 1);
        assert_eq!(depot.allocs(), 1);
        assert_eq!(depot.parked_bytes(), 0);
        depot.put(second);

        // 2. Global oldest-first LRU eviction across size classes under 24 KiB cap.
        // Currently parked: [8 KiB @ t=2].
        // Park 4 KiB (@ t=3) -> total 12 KiB.
        let b4 = depot.take(REGION_MIN);
        let b4_ptr = b4.as_ptr();
        depot.put(b4);
        assert_eq!(depot.parked_bytes(), 12 * 1024);

        // Park 16 KiB (@ t=4) -> 12 + 16 = 28 KiB > 24 KiB cap:
        // must evict the oldest buffer (8 KiB @ t=2), leaving 4 KiB + 16 KiB = 20 KiB.
        let b16 = depot.take(16 * 1024);
        let b16_ptr = b16.as_ptr();
        depot.put(b16);
        assert!(
            depot.parked_bytes() <= depot.max_bytes(),
            "parked_bytes must never exceed depot cap"
        );
        assert_eq!(depot.parked_bytes(), 20 * 1024);
        assert_eq!(depot.evictions(), 1);

        // Verify the newer 4 KiB and 16 KiB buffers survived while the oldest 8 KiB was evicted.
        let reused_4 = depot.take(REGION_MIN);
        assert_eq!(reused_4.as_ptr(), b4_ptr, "newer 4 KiB buffer must survive");
        let reused_16 = depot.take(16 * 1024);
        assert_eq!(
            reused_16.as_ptr(),
            b16_ptr,
            "newly parked 16 KiB buffer must survive"
        );
        assert_eq!(depot.parked_bytes(), 0);

        // Returning a buffer larger than max_bytes drops it without evicting parked entries.
        depot.put(reused_4);
        let oversized = depot.take(32 * 1024);
        assert_eq!(oversized.capacity(), 32 * 1024);
        let evictions_before = depot.evictions();
        depot.put(oversized);
        assert_eq!(depot.parked_bytes(), REGION_MIN);
        assert_eq!(depot.evictions(), evictions_before);
        depot.put(reused_16);

        // 3. RAII PooledBytes & PooledVec charge TrackedReservation while live and
        // settle pool.reserved() to 0 on drop and OOM.
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
        {
            let mut guarded = PooledBytes::try_take(&depot, 8 * 1024, "test_pooled_bytes", &pool)
                .expect("8 KiB lease fits in 16 KiB pool");
            assert_eq!(guarded.reserved_bytes(), 8 * 1024);
            assert_eq!(pool.reserved(), 8 * 1024);
            guarded
                .try_extend_from_slice(&[1, 2, 3, 4])
                .expect("write within capacity succeeds");
            assert_eq!(&*guarded, &[1, 2, 3, 4]);
        }
        assert_eq!(
            pool.reserved(),
            0,
            "dropping PooledBytes must release TrackedReservation to 0"
        );

        // OOM on PooledBytes::try_take must fail with ResourcesExhausted and leave pool at 0.
        let err = PooledBytes::try_take(&depot, 32 * 1024, "test_oom_bytes", &pool)
            .err()
            .expect("32 KiB lease must fail against 16 KiB pool");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(pool.reserved(), 0, "OOM must leave pool.reserved() == 0");

        // Typed PooledVec<u64> charges exact capacity and reuses resident buffer on next lease.
        let vec_ptr = {
            let v = PooledVec::<u64>::try_take(&depot, 512, "test_pooled_vec", &pool)
                .expect("4 KiB u64 vec fits in 16 KiB pool");
            assert_eq!(v.capacity(), 512);
            assert_eq!(v.reserved_bytes(), 4 * 1024);
            assert_eq!(pool.reserved(), 4 * 1024);
            v.as_ptr()
        };
        assert_eq!(
            pool.reserved(),
            0,
            "dropping PooledVec must release TrackedReservation to 0"
        );
        {
            let v2 = PooledVec::<u64>::try_take(&depot, 512, "test_pooled_vec_reuse", &pool)
                .expect("second 4 KiB u64 vec fits");
            assert_eq!(
                v2.as_ptr(),
                vec_ptr,
                "second PooledVec lease must reuse parked resident allocation"
            );
            assert_eq!(pool.reserved(), 4 * 1024);
        }
        assert_eq!(pool.reserved(), 0);

        // 4. Non-power-of-two buffers are never parked in a smaller class, so
        // an exact-class lease is never handed an oversized buffer.
        let exact_depot = RegionDepot::with_max_bytes(64 * 1024);
        let non_pow2 = Vec::<u8>::with_capacity(6 * 1024);
        exact_depot.put(non_pow2);
        assert_eq!(
            exact_depot.parked_bytes(),
            0,
            "non-power-of-two byte buffer must not park in a smaller class"
        );
        let tight_4k_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(REGION_MIN));
        {
            let leased =
                PooledBytes::try_take(&exact_depot, REGION_MIN, "exact_4k", &tight_4k_pool)
                    .expect("exact 4 KiB lease must fit in 4 KiB pool");
            assert_eq!(leased.capacity(), REGION_MIN);
            assert_eq!(tight_4k_pool.reserved(), REGION_MIN);
        }
        assert_eq!(tight_4k_pool.reserved(), 0);

        // 5. Replacement growth pre-admits simultaneous old + new overlap peak
        // (4 KiB + 8 KiB = 12 KiB) and reconciles back down to 8 KiB after parking old.
        let no_overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
        {
            let mut pb =
                PooledBytes::try_take(&exact_depot, REGION_MIN, "overlap_oom", &no_overlap_pool)
                    .expect("initial 4 KiB fits in 8 KiB pool");
            pb.try_extend_from_slice(&[0x11; REGION_MIN])
                .expect("fill 4 KiB");
            let err = pb
                .try_extend_from_slice(&[0x22])
                .expect_err("4 KiB + 8 KiB overlap (12 KiB) must fail in 8 KiB pool");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert_eq!(no_overlap_pool.reserved(), REGION_MIN);
        }
        assert_eq!(no_overlap_pool.reserved(), 0);

        let overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(12 * 1024));
        {
            let mut pb =
                PooledBytes::try_take(&exact_depot, REGION_MIN, "overlap_ok", &overlap_pool)
                    .expect("initial 4 KiB fits in 12 KiB pool");
            pb.try_extend_from_slice(&[0x11; REGION_MIN])
                .expect("fill 4 KiB");
            pb.try_extend_from_slice(&[0x22])
                .expect("4 KiB + 8 KiB overlap fits in 12 KiB pool");
            assert_eq!(pb.capacity(), 8 * 1024);
            assert_eq!(
                overlap_pool.reserved(),
                8 * 1024,
                "reservation must reconcile down to new_cap after old buffer is parked"
            );
        }
        assert_eq!(overlap_pool.reserved(), 0);
    }

    /// Verifies [`estimate_flat_tag_table_bytes`] matches
    /// `FlatTagTable::<u32>::with_capacity(n).allocation_size()` across boundary
    /// capacities including `0`.
    #[test]
    fn estimate_flat_tag_table_bytes_matches_flat_tag_table_exactly() {
        for n in [
            0, 1, 11, 12, 13, 15, 16, 24, 25, 48, 49, 96, 97, 192, 193, 1_000, 16_384, 65_536,
        ] {
            let expected = FlatTagTable::<u32>::with_capacity(n).allocation_size();
            assert_eq!(
                estimate_flat_tag_table_bytes(n),
                expected,
                "estimate_flat_tag_table_bytes({n}) must equal FlatTagTable::with_capacity({n}).allocation_size()"
            );
        }
    }

    /// Verifies [`TrackedReservation::sync`] admits positive deltas strictly
    /// smaller than [`MEMORY_SYNC_GRANULARITY`] (`1 MiB`) immediately against
    /// the pool without deferral, rejects over-limit sub-1-MiB growth with
    /// `ResourcesExhausted`, batches shrinking until `>= 1 MiB`, and reconciles
    /// exactly on [`TrackedReservation::sync_exact`] and drop.
    #[test]
    fn tracked_reservation_admits_sub_1mib_positive_deltas_immediately() {
        let limit = 1024;
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
        let mut res = TrackedReservation::new("sub_mib_test", &pool);

        // Initial small allocation (< 1 MiB).
        res.sync(256).expect("admit initial 256 B");
        assert_eq!(res.reserved(), 256);
        assert_eq!(pool.reserved(), 256);

        // Second small positive delta (< 1 MiB) MUST be admitted immediately.
        res.sync(256 + 512).expect("admit +512 B immediately");
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);

        // Sub-1-MiB positive delta exceeding pool limit MUST fail immediately.
        let err = res
            .sync(768 + 512)
            .expect_err("sub-1-MiB growth above limit must fail immediately");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);

        // Small shrink (< 1 MiB) is batched; sync_exact reconciles immediately.
        res.sync(512).expect("small shrink is batched");
        assert_eq!(res.reserved(), 768);
        assert_eq!(pool.reserved(), 768);
        res.sync_exact(512).expect("exact shrink reconciles");
        assert_eq!(res.reserved(), 512);
        assert_eq!(pool.reserved(), 512);

        drop(res);
        assert_eq!(pool.reserved(), 0);

        // Verify batched shrink triggers once freed bytes reach MEMORY_SYNC_GRANULARITY.
        let big_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(4 * MEMORY_SYNC_GRANULARITY));
        let mut big = TrackedReservation::new("batched_shrink", &big_pool);
        big.sync(2 * MEMORY_SYNC_GRANULARITY).expect("admit 2 MiB");
        assert_eq!(big_pool.reserved(), 2 * MEMORY_SYNC_GRANULARITY);
        big.sync(MEMORY_SYNC_GRANULARITY)
            .expect("shrink by 1 MiB triggers pool release");
        assert_eq!(big.reserved(), MEMORY_SYNC_GRANULARITY);
        assert_eq!(big_pool.reserved(), MEMORY_SYNC_GRANULARITY);
        drop(big);
        assert_eq!(big_pool.reserved(), 0);
    }

    /// Verifies [`RetainedBatchStream`] keeps each yielded batch's
    /// [`TrackedReservation`] live across `Some(Ok(batch))`, releases previous
    /// batch bytes on the next poll, and settles to `0` on EOF or early drop.
    #[tokio::test]
    async fn retained_batch_stream_holds_reservation_until_next_poll_eof_or_drop() {
        let schema = Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)]));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));

        let b1 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64; 128]))],
        )
        .expect("batch 1");
        let b2 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![2_i64; 256]))],
        )
        .expect("batch 2");
        let sz1 = b1.get_array_memory_size();
        let sz2 = b2.get_array_memory_size();

        let mut r1 = TrackedReservation::new("b1", &pool);
        r1.sync_exact(sz1).expect("reserve b1");
        let mut r2 = TrackedReservation::new("b2", &pool);
        r2.sync_exact(sz2).expect("reserve b2");

        let mut stream = RetainedBatchStream::new(Arc::clone(&schema), async move {
            Ok(RetainedBatches::from_parts(vec![b1, b2], vec![r1, r2]))
        });

        // Poll 1: b1 yielded; both b1 and b2 remain reserved.
        let out1 = stream.next().await.expect("batch 1").expect("batch 1 ok");
        assert_eq!(out1.num_rows(), 128);
        assert_eq!(pool.reserved(), sz1 + sz2);

        // Poll 2: b1 released, b2 yielded and still reserved.
        let out2 = stream.next().await.expect("batch 2").expect("batch 2 ok");
        assert_eq!(out2.num_rows(), 256);
        assert_eq!(pool.reserved(), sz2);

        // Poll 3 (EOF): b2 released, pool settled to 0.
        assert!(stream.next().await.is_none());
        assert_eq!(pool.reserved(), 0);

        // Early drop after single-batch yield immediately settles to 0.
        let b3 = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![3_i64; 64]))],
        )
        .expect("batch 3");
        let sz3 = b3.get_array_memory_size();
        let mut r3 = TrackedReservation::new("b3", &pool);
        r3.sync_exact(sz3).expect("reserve b3");

        let mut single_stream =
            RetainedBatchStream::from_single(Arc::clone(&schema), async move { Ok((b3, r3)) });
        let out3 = single_stream
            .next()
            .await
            .expect("batch 3")
            .expect("batch 3 ok");
        assert_eq!(out3.num_rows(), 64);
        assert_eq!(pool.reserved(), sz3);
        drop(single_stream);
        assert_eq!(pool.reserved(), 0);
    }
}
