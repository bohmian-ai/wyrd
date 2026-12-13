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
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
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

/// Converts an empty `Vec<A>` into `Vec<B>` in safe Rust.
///
/// When `align_of::<A>() == align_of::<B>()` and `size_of::<A>()` is a
/// non-zero multiple of `size_of::<B>()`, Rust's standard library in-place
/// `FromIterator` specialization reuses the exact backing allocation with zero
/// heap allocation.
#[inline]
fn reuse_empty_vec_in_place<A, B>(mut src: Vec<A>) -> Vec<B> {
    src.clear();
    src.into_iter()
        .map(|_| unreachable!("cleared Vec yields zero elements"))
        .collect()
}

/// Alignment-bucketed empty backing allocation enabling safe-Rust cross-type
/// storage reuse across distinct `TypeId`s that share alignment and compatible
/// element-size multiples.
enum ParkedAlignedBuf {
    /// 1-byte aligned storage (`u8`).
    U8(Vec<u8>),
    /// 2-byte aligned storage (`u16`).
    U16(Vec<u16>),
    /// 4-byte aligned storage (`u32`).
    U32(Vec<u32>),
    /// 8-byte aligned storage, 8-byte elements (`u64`, `i64`, `f64`).
    U64(Vec<u64>),
    /// 8-byte aligned storage, 16-byte elements (`AccSlot`, `Int64GroupKey`, `ArenaStr`).
    U64x2(Vec<[u64; 2]>),
    /// 8-byte aligned storage, 24-byte elements (`HashedGermanStr`, `DistinctPair<Int64GroupKey, i64>`).
    U64x3(Vec<[u64; 3]>),
    /// 8-byte aligned storage, 32-byte elements (`CompactFixed64StrKey`).
    U64x4(Vec<[u64; 4]>),
    /// 16-byte aligned storage, 16-byte elements (`u128`, `i128`).
    U128(Vec<u128>),
    /// 16-byte aligned storage, 32-byte elements.
    U128x2(Vec<[u128; 2]>),
    /// 16-byte aligned storage, 48-byte elements (`(u128, HashedGermanStr)`).
    U128x3(Vec<[u128; 3]>),
    /// 16-byte aligned storage, 64-byte elements.
    U128x4(Vec<[u128; 4]>),
}

impl ParkedAlignedBuf {
    /// Returns `true` when `(align_of::<T>(), size_of::<T>())` is backed by a
    /// canonical alignment-bucketed [`ParkedAlignedBuf`] carrier.
    ///
    /// Both [`RegionDepot::put_vec`] / [`RegionDepot::put_vecs`] and
    /// [`RegionDepot::take_vec`] use this exact predicate so types without a
    /// canonical carrier (for example `[u64; 5]`, 40 bytes, align 8) always
    /// park in and recover from the same fallback `typed_buckets` table.
    #[inline]
    const fn supports_type<T>() -> bool {
        matches!(
            (align_of::<T>(), size_of::<T>()),
            (1, 1) | (2, 2) | (4, 4) | (8, 8 | 16 | 24 | 32) | (16, 16 | 32 | 48 | 64)
        )
    }

    /// Returns the alignment bucket index (`0..5`) for `align` (`1, 2, 4, 8, 16`),
    /// or `None` for exotic alignments.
    #[inline]
    const fn align_bucket(align: usize) -> Option<usize> {
        match align {
            1 => Some(0),
            2 => Some(1),
            4 => Some(2),
            8 => Some(3),
            16 => Some(4),
            _ => None,
        }
    }

    /// Attempts to erase an empty `Vec<T>` into a canonical alignment-bucketed
    /// [`ParkedAlignedBuf`] without allocating, returning `Err(vec)` when
    /// `(align_of::<T>(), size_of::<T>())` has no canonical carrier.
    fn try_from_empty_vec<T>(vec: Vec<T>) -> Result<Self, Vec<T>> {
        match (align_of::<T>(), size_of::<T>()) {
            (1, 1) => Ok(Self::U8(reuse_empty_vec_in_place(vec))),
            (2, 2) => Ok(Self::U16(reuse_empty_vec_in_place(vec))),
            (4, 4) => Ok(Self::U32(reuse_empty_vec_in_place(vec))),
            (8, 8) => Ok(Self::U64(reuse_empty_vec_in_place(vec))),
            (8, 16) => Ok(Self::U64x2(reuse_empty_vec_in_place(vec))),
            (8, 24) => Ok(Self::U64x3(reuse_empty_vec_in_place(vec))),
            (8, 32) => Ok(Self::U64x4(reuse_empty_vec_in_place(vec))),
            (16, 16) => Ok(Self::U128(reuse_empty_vec_in_place(vec))),
            (16, 32) => Ok(Self::U128x2(reuse_empty_vec_in_place(vec))),
            (16, 48) => Ok(Self::U128x3(reuse_empty_vec_in_place(vec))),
            (16, 64) => Ok(Self::U128x4(reuse_empty_vec_in_place(vec))),
            _ => Err(vec),
        }
    }

    /// Returns the carrier's element size in bytes.
    #[inline]
    const fn elem_size(&self) -> usize {
        match self {
            Self::U8(_) => 1,
            Self::U16(_) => 2,
            Self::U32(_) => 4,
            Self::U64(_) => 8,
            Self::U64x2(_) | Self::U128(_) => 16,
            Self::U64x3(_) => 24,
            Self::U64x4(_) | Self::U128x2(_) => 32,
            Self::U128x3(_) => 48,
            Self::U128x4(_) => 64,
        }
    }

    /// Returns the exact backing capacity in bytes.
    #[inline]
    fn capacity_bytes(&self) -> usize {
        match self {
            Self::U8(v) => v.capacity(),
            Self::U16(v) => v.capacity().saturating_mul(2),
            Self::U32(v) => v.capacity().saturating_mul(4),
            Self::U64(v) => v.capacity().saturating_mul(8),
            Self::U64x2(v) => v.capacity().saturating_mul(16),
            Self::U64x3(v) => v.capacity().saturating_mul(24),
            Self::U64x4(v) => v.capacity().saturating_mul(32),
            Self::U128(v) => v.capacity().saturating_mul(16),
            Self::U128x2(v) => v.capacity().saturating_mul(32),
            Self::U128x3(v) => v.capacity().saturating_mul(48),
            Self::U128x4(v) => v.capacity().saturating_mul(64),
        }
    }

    /// Returns `true` when this carrier can be converted into `Vec<T>` in-place
    /// with zero allocation (same alignment and `carrier_elem_size` is a
    /// non-zero multiple of `size_of::<T>()`).
    #[inline]
    const fn compatible_with<T>(&self) -> bool {
        let target_size = size_of::<T>();
        if target_size == 0 {
            return false;
        }
        let src_size = self.elem_size();
        src_size >= target_size && src_size.is_multiple_of(target_size)
    }

    /// Converts this carrier into an empty `Vec<T>` reusing its backing
    /// allocation in place.
    fn into_vec<T>(self) -> Vec<T> {
        match self {
            Self::U8(v) => reuse_empty_vec_in_place(v),
            Self::U16(v) => reuse_empty_vec_in_place(v),
            Self::U32(v) => reuse_empty_vec_in_place(v),
            Self::U64(v) => reuse_empty_vec_in_place(v),
            Self::U64x2(v) => reuse_empty_vec_in_place(v),
            Self::U64x3(v) => reuse_empty_vec_in_place(v),
            Self::U64x4(v) => reuse_empty_vec_in_place(v),
            Self::U128(v) => reuse_empty_vec_in_place(v),
            Self::U128x2(v) => reuse_empty_vec_in_place(v),
            Self::U128x3(v) => reuse_empty_vec_in_place(v),
            Self::U128x4(v) => reuse_empty_vec_in_place(v),
        }
    }
}

/// Number of canonical alignment buckets (`1, 2, 4, 8, 16`).
const ALIGN_BUCKETS: usize = 5;

/// Type-erased parked `Vec<T>` allocation (`len == 0`) for exotic alignments or
/// element sizes not covered by [`ParkedAlignedBuf`].
struct TypedParkedBuf {
    /// Backing capacity in bytes (`vec.capacity() * size_of::<T>()`).
    bytes: usize,
    /// Cleared `Vec<T>` boxed as `Any + Send` so it is always dropped or
    /// reclaimed with its exact original allocator layout.
    buf: Box<dyn Any + Send>,
}

/// Evicted parked buffers collected under [`RegionDepot::state`] so they are
/// dropped after releasing the depot lock.
#[derive(Default)]
struct EvictedBuffers {
    /// Evicted `Vec<u8>` byte buffers.
    bytes: Vec<Vec<u8>>,
    /// Evicted canonical alignment-bucketed buffers.
    aligned: Vec<ParkedAlignedBuf>,
    /// Evicted fallback type-erased buffers.
    typed: Vec<Box<dyn Any + Send>>,
}

/// Mutex-protected internal queues and monotonic LRU clock for [`RegionDepot`].
struct RegionDepotState {
    /// Monotonic logical timestamp incremented on each park operation for
    /// global oldest-first LRU eviction across all classes.
    clock: u64,
    /// Size-classed byte-buffer buckets (`REGION_MIN << class`).
    buckets: [VecDeque<(u64, Vec<u8>)>; REGION_CLASSES],
    /// Alignment- and size-class-indexed compatible backing pools shared across
    /// distinct `TypeId`s (`align_bucket ∈ 0..ALIGN_BUCKETS`, `class ∈ 0..REGION_CLASSES`).
    aligned_buckets: [[VecDeque<(u64, ParkedAlignedBuf)>; REGION_CLASSES]; ALIGN_BUCKETS],
    /// Fallback size-classed typed `Vec<T>` buckets for exotic alignments/sizes.
    typed_buckets: HashMap<(TypeId, usize), VecDeque<(u64, TypedParkedBuf)>>,
}

impl RegionDepotState {
    /// Creates an empty depot state with zero parked buffers.
    fn new() -> Self {
        Self {
            clock: 0,
            buckets: std::array::from_fn(|_| VecDeque::new()),
            aligned_buckets: std::array::from_fn(|_| std::array::from_fn(|_| VecDeque::new())),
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

    /// Rounds `min_bytes` up to the page-rounded allocation size used by
    /// [`Self::take`]: `0` for zero, or the smallest multiple of [`REGION_MIN`]
    /// (`4 KiB`) covering `min_bytes`.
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

    /// Computes the floor power-of-two size-class index for [`Self::put`] when
    /// `cap` is a page-rounded multiple of [`REGION_MIN`] in
    /// `[REGION_MIN, REGION_MAX]`.
    #[inline]
    #[must_use]
    pub(crate) const fn park_class_of(cap: usize) -> Option<usize> {
        if cap < REGION_MIN || cap > REGION_MAX || !cap.is_multiple_of(REGION_MIN) {
            return None;
        }
        let class = (cap.ilog2() - REGION_MIN_SHIFT) as usize;
        if class < REGION_CLASSES {
            Some(class)
        } else {
            None
        }
    }

    /// Computes the floor power-of-two size-class index for [`Self::put_vec`]
    /// when `cap_bytes` lies in `[REGION_MIN, REGION_MAX]`.
    #[inline]
    #[must_use]
    const fn park_typed_class_of<T>(cap_bytes: usize) -> Option<usize> {
        let elem_size = size_of::<T>();
        if elem_size == 0 || cap_bytes < REGION_MIN || cap_bytes > REGION_MAX {
            return None;
        }
        let class = (cap_bytes.ilog2() - REGION_MIN_SHIFT) as usize;
        if class < REGION_CLASSES {
            Some(class)
        } else {
            None
        }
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

    /// Pops a resident `Vec<u8>` with `capacity >= min_bytes` (and `len == 0`)
    /// using nearby-class near-fit (`<= 1/8` slack) then smallest covering
    /// region (`<= 4x` ask) across `c.saturating_sub(1)..=(c + 1)`, or
    /// allocates a fresh page-rounded buffer of [`Self::region_bytes(min_bytes)`]
    /// on miss.
    #[must_use]
    pub(crate) fn take(&self, min_bytes: usize) -> Vec<u8> {
        if min_bytes == 0 {
            return Vec::new();
        }
        let want = Self::region_bytes(min_bytes);
        if let Some(c) = Self::take_class_of(want) {
            let (lo, hi) = (c.saturating_sub(1), (c + 1).min(REGION_CLASSES - 1));
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock() {
                let near = (lo..=hi).find_map(|k| {
                    state.buckets[k]
                        .iter()
                        .rposition(|(_, b)| Self::is_near_fit(b.capacity(), min_bytes, want))
                        .and_then(|i| state.buckets[k].remove(i))
                        .map(|(_, b)| b)
                });
                let taken = near.or_else(|| {
                    let mut best: Option<(usize, usize, usize)> = None;
                    for k in lo..=hi {
                        for (i, (_, b)) in state.buckets[k].iter().enumerate() {
                            let cap = b.capacity();
                            if Self::is_covering_fit(cap, min_bytes, want)
                                && best.is_none_or(|prev| cap < prev.0)
                            {
                                best = Some((cap, k, i));
                            }
                        }
                    }
                    best.and_then(|(_, k, i)| state.buckets[k].remove(i))
                        .map(|(_, b)| b)
                });
                if let Some(mut buf) = taken {
                    buf.clear();
                    self.parked_bytes
                        .fetch_sub(buf.capacity(), AtomicOrdering::Relaxed);
                    self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                    return buf;
                }
            }
        }
        self.allocs.fetch_add(1, AtomicOrdering::Relaxed);
        Vec::with_capacity(want)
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
        let mut evicted = EvictedBuffers::default();
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        if let Ok(mut state) = self.state.lock() {
            self.evict_to_fit_locked(&mut state, cap, &mut evicted);
            state.clock = state.clock.wrapping_add(1);
            let stamp = state.clock;
            state.buckets[class].push_back((stamp, buf));
            self.parked_bytes.fetch_add(cap, AtomicOrdering::Relaxed);
        }
        drop(evicted);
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
        if TypeId::of::<T>() == TypeId::of::<u8>() {
            let want = Self::region_bytes(min_bytes);
            let mut buf = self.take(min_bytes);
            if !Self::is_near_fit(buf.capacity(), min_bytes, want) {
                buf.shrink_to(want);
            }
            let any: Box<dyn Any> = Box::new(buf);
            return *any.downcast::<Vec<T>>().expect("TypeId matched u8");
        }
        let want = Self::region_bytes(min_bytes);
        if let Some(c) = Self::take_class_of(want) {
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
                    if let Some(ref b) = taken {
                        self.parked_bytes
                            .fetch_sub(b.capacity_bytes(), AtomicOrdering::Relaxed);
                        self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                    }
                    taken
                });
                if let Some(carrier) = popped {
                    let mut vec: Vec<T> = carrier.into_vec();
                    vec.clear();
                    let target_elems = want.div_ceil(elem_size).max(min_elems);
                    if !Self::is_near_fit(vec.capacity().saturating_mul(elem_size), min_bytes, want)
                    {
                        vec.shrink_to(target_elems);
                    }
                    return vec;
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
                        self.parked_bytes
                            .fetch_sub(entry.bytes, AtomicOrdering::Relaxed);
                        self.takes.fetch_add(1, AtomicOrdering::Relaxed);
                        return Some(entry.buf);
                    }
                    None
                });
                if let Some(boxed) = popped
                    && let Ok(mut vec) = boxed.downcast::<Vec<T>>()
                {
                    vec.clear();
                    let target_elems = want.div_ceil(elem_size).max(min_elems);
                    if !Self::is_near_fit(vec.capacity().saturating_mul(elem_size), min_bytes, want)
                    {
                        vec.shrink_to(target_elems);
                    }
                    return *vec;
                }
            }
        }
        let target_elems = want.div_ceil(elem_size).max(min_elems);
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
        let vec = self.take_vec::<T>(min_elems);
        if vec.capacity().saturating_mul(elem_size) > max_bytes {
            self.put_vec(vec);
            return Vec::with_capacity(min_elems);
        }
        vec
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
        let mut evicted = EvictedBuffers::default();
        match ParkedAlignedBuf::try_from_empty_vec(vec) {
            Ok(carrier) => {
                let ab = ParkedAlignedBuf::align_bucket(align_of::<T>())
                    .expect("canonical carrier has valid alignment bucket");
                let actual_bytes = carrier.capacity_bytes();
                if actual_bytes < REGION_MIN || actual_bytes > self.max_bytes {
                    return;
                }
                #[cfg(test)]
                reservation_counters::note_lock_acquire();
                if let Ok(mut state) = self.state.lock() {
                    self.evict_to_fit_locked(&mut state, actual_bytes, &mut evicted);
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state.aligned_buckets[ab][class].push_back((stamp, carrier));
                    self.parked_bytes
                        .fetch_add(actual_bytes, AtomicOrdering::Relaxed);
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
                if let Ok(mut state) = self.state.lock() {
                    self.evict_to_fit_locked(&mut state, cap_bytes, &mut evicted);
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
            }
        }
        drop(evicted);
    }

    /// Clears and parks a batch of `Vec<T>` buffers whose byte capacities lie
    /// in `[REGION_MIN, self.max_bytes]`, acquiring the internal depot lock
    /// **once** for the entire batch.
    ///
    /// Buffers that do not match an eligible class, exceed `self.max_bytes`,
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
            let mut evicted = EvictedBuffers::default();
            #[cfg(test)]
            reservation_counters::note_lock_acquire();
            if let Ok(mut state) = self.state.lock() {
                self.evict_to_fit_locked(&mut state, accepted_bytes, &mut evicted);
                for (class, buf) in staged {
                    state.clock = state.clock.wrapping_add(1);
                    let stamp = state.clock;
                    state.buckets[class].push_back((stamp, buf));
                }
                self.parked_bytes
                    .fetch_add(accepted_bytes, AtomicOrdering::Relaxed);
            }
            drop(evicted);
            return;
        }

        let mut staged_aligned: Vec<(usize, usize, ParkedAlignedBuf)> = Vec::new();
        let mut staged_typed: Vec<(usize, TypedParkedBuf)> = Vec::new();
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
            match ParkedAlignedBuf::try_from_empty_vec(vec) {
                Ok(carrier) => {
                    let ab = ParkedAlignedBuf::align_bucket(align_of::<T>())
                        .expect("canonical carrier has valid alignment bucket");
                    let actual_bytes = carrier.capacity_bytes();
                    if actual_bytes < REGION_MIN
                        || accepted_bytes.saturating_add(actual_bytes) > self.max_bytes
                    {
                        continue;
                    }
                    accepted_bytes = accepted_bytes.saturating_add(actual_bytes);
                    staged_aligned.push((ab, class, carrier));
                }
                Err(vec) => {
                    accepted_bytes = accepted_bytes.saturating_add(cap_bytes);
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
            self.evict_to_fit_locked(&mut state, accepted_bytes, &mut evicted);
            let mut clock = state.clock;
            for (ab, class, carrier) in staged_aligned {
                clock = clock.wrapping_add(1);
                state.aligned_buckets[ab][class].push_back((clock, carrier));
            }
            let mut iter = staged_typed.into_iter().peekable();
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
        drop(evicted);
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
        /// Identifies the globally oldest parked entry across all queues.
        enum OldestEntry {
            /// Oldest entry lives in a byte-buffer class queue.
            Bytes(usize, u64),
            /// Oldest entry lives in an alignment-bucketed class queue.
            Aligned(usize, usize, u64),
            /// Oldest entry lives in a fallback typed `Vec<T>` class queue.
            Typed((TypeId, usize), u64),
        }

        let mut cur_parked = self.parked_bytes.load(AtomicOrdering::Relaxed);
        while cur_parked.saturating_add(incoming_bytes) > self.max_bytes {
            let mut oldest: Option<OldestEntry> = None;
            let stamp_of = |e: &OldestEntry| match *e {
                OldestEntry::Bytes(_, s)
                | OldestEntry::Aligned(_, _, s)
                | OldestEntry::Typed(_, s) => s,
            };
            for (class, queue) in state.buckets.iter().enumerate() {
                if let Some(&(stamp, _)) = queue.front()
                    && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
                {
                    oldest = Some(OldestEntry::Bytes(class, stamp));
                }
            }
            for (ab, classes) in state.aligned_buckets.iter().enumerate() {
                for (class, queue) in classes.iter().enumerate() {
                    if let Some(&(stamp, _)) = queue.front()
                        && oldest.as_ref().is_none_or(|prev| stamp < stamp_of(prev))
                    {
                        oldest = Some(OldestEntry::Aligned(ab, class, stamp));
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
            match oldest {
                Some(OldestEntry::Bytes(class, _)) => {
                    if let Some((_, buf)) = state.buckets[class].pop_front() {
                        let freed = buf.capacity();
                        cur_parked = cur_parked.saturating_sub(freed);
                        self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
                        self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                        evicted.bytes.push(buf);
                    }
                }
                Some(OldestEntry::Aligned(ab, class, _)) => {
                    if let Some((_, buf)) = state.aligned_buckets[ab][class].pop_front() {
                        let freed = buf.capacity_bytes();
                        cur_parked = cur_parked.saturating_sub(freed);
                        self.parked_bytes.fetch_sub(freed, AtomicOrdering::Relaxed);
                        self.evictions.fetch_add(1, AtomicOrdering::Relaxed);
                        evicted.aligned.push(buf);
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
                        evicted.typed.push(entry.buf);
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
        let mut vec = depot.take_vec::<T>(min_elems);
        let elem_size = size_of::<T>();
        if elem_size > 0 {
            let target_elems = est_bytes.div_ceil(elem_size).max(min_elems);
            if vec.capacity() > target_elems {
                // Fit covering region down to the page-rounded ask before
                // transferring reservation ownership so callers are charged the
                // fitted ask rather than oversized covering capacity.
                vec.shrink_to(target_elems);
            }
        }
        let actual_bytes = vec.capacity().saturating_mul(elem_size);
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
pub(crate) struct OwnerRegionShare {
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
    pub(crate) const fn bytes(&self) -> usize {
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
    pub(crate) const fn sub_share(&self, inner_owners: usize) -> Self {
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
pub(crate) struct MergePhaseGrant {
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
    /// `active_owners` is clamped to at least `1`. `retained_bytes` accounts
    /// for retained source backing, routing descriptors, destination
    /// reservations, and outstanding output ownership that remain live during
    /// the merge phase and is deducted before reserving working-set bytes.
    /// When `requested_working_bytes` is `Some(req)`, total admitted working
    /// bytes are capped at `req` (as well as pool headroom and
    /// `active_owners * MAX_OWNER_REGION_BYTES`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` rejects the
    /// reservation (for example, an explicit `requested_working_bytes` on a
    /// [`MemoryLimit::Unknown`] pool that exceeds its internal limit, or
    /// sustained contention on a finite pool).
    pub(crate) fn acquire(
        pool: &Arc<dyn MemoryPool>,
        name: impl Into<String>,
        active_owners: usize,
        retained_bytes: usize,
        requested_working_bytes: Option<usize>,
    ) -> DataFusionResult<Self> {
        let owners = active_owners.max(1);
        let max_phase_bytes = owners.saturating_mul(MAX_OWNER_REGION_BYTES);
        let mut reservation = TrackedReservation::new(name, pool);

        match pool.memory_limit() {
            MemoryLimit::Finite(limit) => {
                let mut attempts = 0usize;
                loop {
                    let headroom = limit
                        .saturating_sub(pool.reserved())
                        .saturating_sub(retained_bytes);
                    let desired = requested_working_bytes
                        .map_or(headroom, |req| req.min(headroom))
                        .min(max_phase_bytes);
                    let per_owner_bytes = (desired / owners).min(MAX_OWNER_REGION_BYTES) & !7;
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
    pub(crate) const fn owner_share(&self) -> OwnerRegionShare {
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
    pub(crate) fn charged_bytes(&self) -> usize {
        self.charged_bytes.load(AtomicOrdering::Acquire)
    }

    /// Returns the bytes currently reserved against the underlying
    /// [`MemoryPool`] by this grant's [`TrackedReservation`].
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservation
            .lock()
            .map_or(0, |guard| guard.reserved_bytes())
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
    pub(crate) fn try_charge_within_grant(&self, bytes: usize) -> DataFusionResult<()> {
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
    pub(crate) fn release_within_grant(&self, bytes: usize) {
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

/// Backing authority for a [`TrackedReservation`]: either a direct DataFusion
/// [`MemoryReservation`] against the query pool or a slice charged against a
/// live phase-owned [`MergePhaseGrant`] without double-charging the pool.
enum ReservationBacking {
    /// Direct DataFusion pool reservation released automatically on drop.
    Pool(MemoryReservation),
    /// Live phase-owned merge grant charged via
    /// [`MergePhaseGrant::try_charge_within_grant`] and released on drop via
    /// [`MergePhaseGrant::release_within_grant`].
    Grant(Arc<MergePhaseGrant>),
}

/// Query-owned DataFusion memory-pool reservation tracking scratch, hash-table,
/// accumulator, and retained output bytes for one Oracle operator execution.
///
/// Positive growth above [`Self::reserved`] is admitted immediately against the
/// backing pool or live [`MergePhaseGrant`]; shrinking is batched at
/// [`MEMORY_SYNC_GRANULARITY`] unless exact reconciliation is requested via
/// [`Self::sync_exact`]. Dropping releases all governed bytes automatically.
pub(crate) struct TrackedReservation {
    /// Underlying pool or phase-grant backing released automatically on drop.
    backing: ReservationBacking,
    /// Bytes currently reserved against [`Self::backing`].
    reserved: usize,
}

impl Drop for TrackedReservation {
    fn drop(&mut self) {
        if let ReservationBacking::Grant(grant) = &self.backing
            && self.reserved > 0
        {
            grant.release_within_grant(self.reserved);
            self.reserved = 0;
        }
    }
}

impl TrackedReservation {
    /// Registers a new zero-byte reservation named `name` against `pool`.
    #[must_use]
    pub(crate) fn new(name: impl Into<String>, pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            backing: ReservationBacking::Pool(MemoryConsumer::new(name.into()).register(pool)),
            reserved: 0,
        }
    }

    /// Creates a new zero-byte working-set reservation charged against a live
    /// [`MergePhaseGrant`] without double-charging the underlying
    /// [`MemoryPool`].
    ///
    /// Dropping this reservation returns its charged bytes to `grant` so
    /// sibling or subsequent owners in the same merge phase can reuse them.
    #[must_use]
    pub(crate) fn within_grant(grant: Arc<MergePhaseGrant>) -> Self {
        Self {
            backing: ReservationBacking::Grant(grant),
            reserved: 0,
        }
    }

    /// Creates a working-set reservation charged against `grant` when present,
    /// or directly against `pool` under `name` otherwise.
    #[must_use]
    pub(crate) fn for_merge_work(
        name: impl Into<String>,
        pool: &Arc<dyn MemoryPool>,
        grant: Option<&Arc<MergePhaseGrant>>,
    ) -> Self {
        match grant {
            Some(g) => Self::within_grant(Arc::clone(g)),
            None => Self::new(name, pool),
        }
    }

    /// Transfers an admitted allocation to a new owner without returning any
    /// credits to the pool or phase grant between owners.
    ///
    /// # Panics
    /// Panics if the allocation exceeds the source reservation.
    pub(crate) fn split(&mut self, bytes: usize) -> Self {
        assert!(
            bytes <= self.reserved,
            "leaf backing must already be admitted"
        );
        let backing = match &self.backing {
            ReservationBacking::Pool(res) => ReservationBacking::Pool(res.split(bytes)),
            ReservationBacking::Grant(grant) => ReservationBacking::Grant(Arc::clone(grant)),
        };
        self.reserved -= bytes;
        Self {
            backing,
            reserved: bytes,
        }
    }

    /// Moves live output from a phase grant to the query pool. The old
    /// backing stays charged through admission, including on refusal.
    ///
    /// # Errors
    /// Returns pool exhaustion without changing the working reservation.
    pub(crate) fn transfer_retained_groups(
        &mut self,
        out_bytes: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<()> {
        if matches!(self.backing, ReservationBacking::Pool(_)) {
            return self.sync_exact(out_bytes);
        }
        let mut retained = Self::new("FusedDistinct::merge_partition_retained", pool);
        retained.sync_exact(out_bytes)?;
        *self = retained;
        Ok(())
    }

    /// Returns the number of bytes currently reserved against the backing pool
    /// or phase grant.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved(&self) -> usize {
        self.reserved
    }

    /// Alias for [`Self::reserved`] returning the number of bytes currently
    /// reserved against the backing pool or phase grant.
    #[inline]
    #[must_use]
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.reserved
    }

    /// Admits any positive growth above [`Self::reserved`] immediately against
    /// the backing pool or phase grant, and shrinks when freed bytes reach
    /// [`MEMORY_SYNC_GRANULARITY`].
    ///
    /// Positive growth is never deferred so retained operator state cannot
    /// exceed admitted memory before reconciliation.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the backing pool or phase grant cannot admit the growth delta.
    pub(crate) fn sync(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.try_grow(delta)?;
                }
                ReservationBacking::Grant(grant) => {
                    grant.try_charge_within_grant(delta)?;
                }
            }
            self.reserved = current_bytes;
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.shrink(delta);
                }
                ReservationBacking::Grant(grant) => {
                    grant.release_within_grant(delta);
                }
            }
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
    /// the backing pool or phase grant cannot admit `current_bytes`.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.try_grow(delta)?;
                }
                ReservationBacking::Grant(grant) => {
                    grant.try_charge_within_grant(delta)?;
                }
            }
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
            let delta = self.reserved - current_bytes;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.shrink(delta);
                }
                ReservationBacking::Grant(grant) => {
                    grant.release_within_grant(delta);
                }
            }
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
    /// the backing pool or phase grant cannot admit the growth delta.
    pub(crate) fn try_grow_to(&mut self, needed_bytes: usize) -> DataFusionResult<()> {
        #[cfg(test)]
        reservation_counters::note_attempt();
        if needed_bytes > self.reserved {
            let delta = needed_bytes - self.reserved;
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.try_grow(delta)?;
                }
                ReservationBacking::Grant(grant) => {
                    grant.try_charge_within_grant(delta)?;
                }
            }
            self.reserved = needed_bytes;
        }
        Ok(())
    }

    /// Admits one Top-K entry while both heap buffers can coexist. The caller
    /// supplies all non-container bytes, including the incoming payload.
    ///
    /// # Errors
    /// Refusal leaves the heap and its retained entries unchanged.
    pub(crate) fn reserve_heap_entry<T: Ord>(
        &mut self,
        heap: &mut std::collections::BinaryHeap<T>,
        payload: usize,
    ) -> DataFusionResult<()> {
        let cap = heap.capacity();
        let live = payload.saturating_add(cap.saturating_mul(size_of::<T>()));
        if heap.len() < cap {
            return self.try_grow_to(live);
        }
        let replacement = cap.saturating_mul(2).max(4).saturating_mul(size_of::<T>());
        self.try_grow_to(live.saturating_add(replacement))?;
        heap.reserve(1);
        self.sync_exact(payload.saturating_add(heap.capacity().saturating_mul(size_of::<T>())))
    }

    /// Admits a block list's replacement while its old backing is live.
    ///
    /// # Errors
    /// Refusal leaves the list untouched.
    pub(crate) fn reserve_list<T>(
        &mut self,
        list: &mut Vec<T>,
        additional: usize,
    ) -> DataFusionResult<()> {
        let growth = vec_growth_bytes_for(list, additional);
        if growth != 0 {
            let old = list.capacity() * size_of::<T>();
            let before = self.reserved;
            self.try_grow_to(before.saturating_add(old).saturating_add(growth))?;
            list.reserve(additional);
            let actual = list.capacity() * size_of::<T>();
            self.sync_exact(before.saturating_add(actual - old))?;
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
            backing: ReservationBacking::Pool(reservation),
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
            match &mut self.backing {
                ReservationBacking::Pool(res) => {
                    #[cfg(test)]
                    reservation_counters::note_pool_call();
                    res.shrink(delta);
                }
                ReservationBacking::Grant(grant) => {
                    grant.release_within_grant(delta);
                }
            }
            self.reserved -= delta;
        }
        delta
    }
}

/// Payload credits may shrink to zero while their slots remain allocated.
#[derive(Default)]
struct IngestDirectory {
    /// Worker, scatter and handoff credits in release order.
    entries: Vec<TrackedReservation>,
    /// An empty pool acquires backing from its first incoming reservation.
    backing: Option<TrackedReservation>,
}

/// Thread-safe holder for ingest worker [`TrackedReservation`]s that shrinks
/// incrementally as output-partition merging drains and drops ingest chunks.
///
/// If the internal mutex is ever poisoned, release methods conservatively leave
/// charges intact until the pool drops rather than under-accounting.
#[derive(Default)]
pub(crate) struct IngestReservationPool {
    /// One lock protects both the directory and its independent charge.
    reservations: Mutex<IngestDirectory>,
}

impl IngestReservationPool {
    /// Admits the worker slots before collecting any worker results.
    ///
    /// # Errors
    /// Returns the pool refusal before allocating the directory.
    pub(crate) fn with_capacity(
        pool: &Arc<dyn MemoryPool>,
        workers: usize,
    ) -> DataFusionResult<Self> {
        let mut backing = TrackedReservation::new("Oracle::ingest reservations", pool);
        backing.try_grow_to(workers.saturating_mul(size_of::<TrackedReservation>()))?;
        Ok(Self {
            reservations: Mutex::new(IngestDirectory {
                entries: Vec::with_capacity(workers),
                backing: Some(backing),
            }),
        })
    }

    /// Fills a pre-admitted worker slot before the pool is shared.
    ///
    /// # Panics
    /// Panics if more workers report than were scheduled.
    pub(crate) fn push_worker(&mut self, worker: TrackedReservation) {
        let entries = &mut self
            .reservations
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries;
        assert!(
            entries.len() < entries.capacity(),
            "each scheduled worker owns one slot"
        );
        entries.push(worker);
    }

    /// Dirty dictionary replay needs one credit per worker, including empty workers.
    pub(crate) fn workers_mut(&mut self) -> &mut [TrackedReservation] {
        &mut self
            .reservations
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
    }

    /// Reports retained slots independently of the payload for emission checks.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.reservations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .capacity()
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
            for res in &mut guard.entries {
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
            let total: usize = guard
                .entries
                .iter()
                .map(TrackedReservation::reserved_bytes)
                .sum();
            let mut excess = total.saturating_sub(target_bytes);
            for res in &mut guard.entries {
                if excess == 0 {
                    break;
                }
                excess -= res.shrink_up_to(excess);
            }
        }
    }

    /// Appends a live [`TrackedReservation`] into this pool so handoff buffers
    /// remain continuously governed until consumed by merge partitions.
    ///
    /// # Errors
    /// Returns a lock error or a pool refusal before growing the directory.
    pub(crate) fn push_reservation(&self, mut res: TrackedReservation) -> DataFusionResult<()> {
        if res.reserved() == 0 {
            return Ok(());
        }
        #[cfg(test)]
        reservation_counters::note_lock_acquire();
        let mut guard = self
            .reservations
            .lock()
            .map_err(|_| DataFusionError::Execution("ingest reservation lock poisoned".into()))?;
        let IngestDirectory { entries, backing } = &mut *guard;
        backing
            .get_or_insert_with(|| res.split(0))
            .reserve_list(entries, 1)?;
        entries.push(res);
        Ok(())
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
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::error::{DataFusionError, Result as DataFusionResult};
    use datafusion::execution::memory_pool::{
        GreedyMemoryPool, MemoryLimit, MemoryPool, MemoryReservation,
    };
    use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
    use futures_util::StreamExt as _;

    use super::{
        MAX_OWNER_REGION_BYTES, MEMORY_SYNC_GRANULARITY, PooledBytes, PooledVec, REGION_MIN,
        RegionDepot, RetainedBatchStream, RetainedBatches, TrackedReservation,
        UNKNOWN_POOL_FALLBACK_GRANT_BYTES, count_reservation_work, estimate_flat_tag_table_bytes,
    };
    use crate::oracle::fused::memory::{MergePhaseGrant, OwnerRegionShare};

    /// Worker and scatter credits stay distinct from the directory holding them.
    #[test]
    fn ingest_directory_growth() {
        for (workers, entries) in [(2, 6), (4, 9)] {
            let old = workers * 2;
            let slot = size_of::<TrackedReservation>();
            let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(workers * slot - 1));
            assert!(matches!(
                super::IngestReservationPool::with_capacity(&tight, workers),
                Err(DataFusionError::ResourcesExhausted(_))
            ));
            assert_eq!(tight.reserved(), 0);
            let peak = (old + old * 2) * slot + old + 1;
            for limit in [peak - 1, peak] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut ingest = super::IngestReservationPool::with_capacity(&pool, workers)
                    .expect("worker slots");
                for index in 0..entries {
                    let mut charge = TrackedReservation::new("payload", &pool);
                    charge.sync_exact(1).expect("payload");
                    if index < workers {
                        ingest.push_worker(charge);
                        continue;
                    }
                    let result = ingest.push_reservation(charge);
                    if index == old && limit < peak {
                        assert!(matches!(
                            result,
                            Err(DataFusionError::ResourcesExhausted(_))
                        ));
                        assert_eq!(ingest.capacity(), old);
                        assert_eq!(pool.reserved(), old * slot + old);
                        break;
                    }
                    result.expect("admitted slot");
                }
                let slots = if limit == peak { old * 2 } else { old };
                assert_eq!(ingest.capacity(), slots);
                ingest.shrink_to(1);
                assert_eq!(pool.reserved(), slots * slot + 1);
                ingest.release(usize::MAX);
                assert_eq!(pool.reserved(), slots * slot);
                drop(ingest);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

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
        let b4 = Vec::<u8>::with_capacity(REGION_MIN);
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
        let pool_depot = RegionDepot::with_max_bytes(24 * 1024);
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024));
        {
            let mut guarded =
                PooledBytes::try_take(&pool_depot, 8 * 1024, "test_pooled_bytes", &pool)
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
        let err = PooledBytes::try_take(&pool_depot, 32 * 1024, "test_oom_bytes", &pool)
            .err()
            .expect("32 KiB lease must fail against 16 KiB pool");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(pool.reserved(), 0, "OOM must leave pool.reserved() == 0");

        // Typed PooledVec<u64> charges exact capacity and reuses resident buffer on next lease.
        let vec_ptr = {
            let v = PooledVec::<u64>::try_take(&pool_depot, 512, "test_pooled_vec", &pool)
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
            let v2 = PooledVec::<u64>::try_take(&pool_depot, 512, "test_pooled_vec_reuse", &pool)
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

    /// Verifies [`RegionDepot`] reuses compatible backing storage across
    /// distinct key types (same `(align, size)` and larger-multiple-to-smaller
    /// with matching alignment), enforces nearby-class near-fit (`<= 1/8`
    /// slack) and covering-region (`<= 4x`) boundaries, respects alignment
    /// isolation, evicts oldest entries under pressure, accounts for live
    /// overlap on replacement growth, and transfers reservations cleanly
    /// (falling back to exact allocation when a tight pool cannot cover a
    /// larger parked region).
    #[test]
    fn region_depot_reuses_compatible_storage_across_key_types() {
        let depot = RegionDepot::with_max_bytes(256 * 1024);

        // 1. Cross-type reuse for same (align=8, size=8): u64 -> i64.
        let v_u64 = depot.take_vec::<u64>(1_024); // 8 KiB
        assert_eq!(v_u64.capacity() * size_of::<u64>(), 8 * 1024);
        let u64_ptr = v_u64.as_ptr() as usize;
        let allocs_after_u64 = depot.allocs();
        depot.put_vec(v_u64);

        let v_i64 = depot.take_vec::<i64>(1_024);
        assert_eq!(
            v_i64.as_ptr() as usize,
            u64_ptr,
            "i64 must reuse parked u64 backing pointer with zero allocation"
        );
        assert_eq!(depot.allocs(), allocs_after_u64);
        depot.put_vec(v_i64);

        // 2. Cross-size reuse with matching alignment: [u128; 3] (48 B, align 16)
        //    -> u128 (16 B, align 16), and alignment isolation (align-16 never
        //    handed to align-8 u64).
        let v_wide = depot.take_vec::<[u128; 3]>(1_024); // 48 KiB
        let wide_ptr = v_wide.as_ptr() as usize;
        let wide_bytes = v_wide.capacity() * size_of::<[u128; 3]>();
        assert_eq!(wide_bytes, 48 * 1024);
        depot.put_vec(v_wide);

        // Requesting 48 KiB of u64 (align 8) must NOT steal the align-16 slab.
        let v_align8 = depot.take_vec::<u64>(6 * 1024);
        assert_ne!(
            v_align8.as_ptr() as usize,
            wide_ptr,
            "align-8 request must never reuse align-16 storage"
        );
        drop(v_align8);

        // Requesting 48 KiB of u128 (align 16) MUST reuse the parked [u128; 3] slab.
        let allocs_before_u128 = depot.allocs();
        let v_u128 = depot.take_vec::<u128>(3 * 1024);
        assert_eq!(
            v_u128.as_ptr() as usize,
            wide_ptr,
            "u128 must reuse compatible align-16 [u128; 3] backing pointer"
        );
        assert_eq!(depot.allocs(), allocs_before_u128);
        drop(v_u128);

        // 3. Nearby-class (`c.saturating_sub(1)..=(c + 1)`) near-fit (<= 1/8)
        //    and covering-region (<= 4x within `c + 1`) boundaries, plus
        //    rejection beyond `c + 1`.
        let fit_depot = RegionDepot::with_max_bytes(256 * 1024);
        // Park a 12 KiB u8 slab (class 1 = 8 KiB..16 KiB - 1).
        let b12 = fit_depot.take(12 * 1024);
        assert_eq!(b12.capacity(), 12 * 1024);
        let b12_ptr = b12.as_ptr() as usize;
        fit_depot.put(b12);

        // 4 KiB ask (class 0 -> searches 0..=1): 12 KiB is in class 1 and <= 4x -> MUST cover.
        let allocs_before_cover = fit_depot.allocs();
        let cover_4k = fit_depot.take(4 * 1024);
        assert_eq!(
            cover_4k.as_ptr() as usize,
            b12_ptr,
            "4 KiB ask must reuse 12 KiB covering region in class c + 1"
        );
        assert_eq!(fit_depot.allocs(), allocs_before_cover);
        fit_depot.put(cover_4k);

        // Park a 16 KiB slab (class 2) and ask for 4 KiB (class 0 -> searches 0..=1):
        // class 2 is past c + 1 -> MUST NOT reuse 16 KiB.
        let cap_depot = RegionDepot::with_max_bytes(256 * 1024);
        let b16 = cap_depot.take(16 * 1024);
        let b16_ptr = b16.as_ptr() as usize;
        cap_depot.put(b16);
        let fresh_4k = cap_depot.take(4 * 1024);
        assert_ne!(
            fresh_4k.as_ptr() as usize,
            b16_ptr,
            "4 KiB ask must not search beyond class c + 1"
        );
        assert_eq!(fresh_4k.capacity(), 4 * 1024);

        // 4. Fallback `typed_buckets` recovery for unsupported carrier sizes
        //    (e.g. `[u64; 5]`, 40 bytes, align 8): park and recover exact pointer.
        let fb_depot = RegionDepot::with_max_bytes(256 * 1024);
        let fb1 = fb_depot.take_vec::<[u64; 5]>(128); // 5,120 B -> page-rounded 8 KiB
        let fb1_ptr = fb1.as_ptr() as usize;
        let fb_allocs = fb_depot.allocs();
        fb_depot.put_vec(fb1);
        assert!(fb_depot.parked_bytes() >= 5_120);
        let fb2 = fb_depot.take_vec::<[u64; 5]>(128);
        assert_eq!(
            fb2.as_ptr() as usize,
            fb1_ptr,
            "non-carrier type `[u64; 5]` must recover its parked backing from typed_buckets"
        );
        assert_eq!(fb_depot.allocs(), fb_allocs);
        drop(fb2);

        // 5. Fit-before-recharge under PooledVec + replacement live overlap:
        //    - Taking a 4 KiB lease when a 12 KiB covering slab is parked fits
        //      the slab down to 4 KiB before charging a tight 4 KiB pool.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024));
        {
            let leased = PooledVec::<u8>::try_take(&fit_depot, 4 * 1024, "fit_4k", &tight_pool)
                .expect("fitted covering region must fit inside 4 KiB pool");
            assert_eq!(leased.capacity(), 4 * 1024);
            assert_eq!(leased.reserved_bytes(), 4 * 1024);
            assert_eq!(tight_pool.reserved(), 4 * 1024);
        }
        assert_eq!(tight_pool.reserved(), 0);

        //    - Replacement growth pre-admits `old + next` live overlap (4 + 8 = 12 KiB)
        //      and fails cleanly in an 8 KiB pool while succeeding in a 12 KiB pool.
        let overlap_depot = RegionDepot::with_max_bytes(256 * 1024);
        let no_overlap_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024));
        {
            let mut pb =
                PooledBytes::try_take(&overlap_depot, REGION_MIN, "ov_oom", &no_overlap_pool)
                    .expect("4 KiB initial");
            pb.try_extend_from_slice(&[0x5A; REGION_MIN])
                .expect("fill 4 KiB");
            let err = pb
                .try_extend_from_slice(&[0x5B])
                .expect_err("4 + 8 = 12 KiB live overlap must fail in 8 KiB pool");
            assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
            assert_eq!(no_overlap_pool.reserved(), REGION_MIN);
        }
        assert_eq!(no_overlap_pool.reserved(), 0);

        // 6. Pressure eviction across aligned buckets stays within max_bytes.
        let lru_depot = RegionDepot::with_max_bytes(24 * 1024);
        let a = lru_depot.take_vec::<u64>(1_024); // 8 KiB
        lru_depot.put_vec(a);
        let b = lru_depot.take_vec::<u128>(512); // 8 KiB
        lru_depot.put_vec(b);
        let c = lru_depot.take_vec::<[u64; 2]>(1_024); // 16 KiB -> forces eviction of oldest 8 KiB
        lru_depot.put_vec(c);
        assert!(lru_depot.parked_bytes() <= lru_depot.max_bytes());
        assert!(lru_depot.evictions() >= 1);
    }

    /// Reported [`MemoryLimit`] mode for [`CustomLimitPool`].
    #[derive(Clone, Copy, Debug)]
    enum CustomLimitKind {
        /// Reports [`MemoryLimit::Unknown`].
        Unknown,
        /// Reports [`MemoryLimit::Infinite`].
        Infinite,
    }

    /// Test-only [`MemoryPool`] reporting a caller-chosen [`MemoryLimit`]
    /// (`Unknown` or `Infinite`) while tracking exact reserved bytes and
    /// optionally enforcing a hidden byte ceiling.
    #[derive(Debug)]
    struct CustomLimitPool {
        /// Reported [`MemoryLimit`] kind returned by [`MemoryPool::memory_limit`].
        reported_limit: CustomLimitKind,
        /// Optional internal byte cap enforced by `try_grow`.
        hidden_cap: Option<usize>,
        /// Bytes currently reserved across all consumers.
        reserved: AtomicUsize,
    }

    impl CustomLimitPool {
        /// Creates a test pool reporting `reported_limit` with an optional
        /// internal `hidden_cap`.
        fn shared(
            reported_limit: CustomLimitKind,
            hidden_cap: Option<usize>,
        ) -> Arc<dyn MemoryPool> {
            Arc::new(Self {
                reported_limit,
                hidden_cap,
                reserved: AtomicUsize::new(0),
            })
        }
    }

    impl std::fmt::Display for CustomLimitPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "CustomLimitPool(limit={:?}, reserved={})",
                self.reported_limit,
                self.reserved.load(AtomicOrdering::Relaxed)
            )
        }
    }

    impl MemoryPool for CustomLimitPool {
        fn name(&self) -> &'static str {
            "CustomLimitPool"
        }

        fn grow(&self, _reservation: &MemoryReservation, additional: usize) {
            self.reserved.fetch_add(additional, AtomicOrdering::AcqRel);
        }

        fn shrink(&self, _reservation: &MemoryReservation, shrink: usize) {
            self.reserved.fetch_sub(shrink, AtomicOrdering::AcqRel);
        }

        fn try_grow(
            &self,
            _reservation: &MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            let mut current = self.reserved.load(AtomicOrdering::Acquire);
            loop {
                let next = current.saturating_add(additional);
                if let Some(cap) = self.hidden_cap
                    && next > cap
                {
                    return Err(DataFusionError::ResourcesExhausted(format!(
                        "custom pool hidden cap {cap} exceeded by {next}"
                    )));
                }
                match self.reserved.compare_exchange_weak(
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

        fn reserved(&self) -> usize {
            self.reserved.load(AtomicOrdering::Acquire)
        }

        fn memory_limit(&self) -> MemoryLimit {
            match self.reported_limit {
                CustomLimitKind::Unknown => MemoryLimit::Unknown,
                CustomLimitKind::Infinite => MemoryLimit::Infinite,
            }
        }
    }

    /// Verifies [`MergePhaseGrant`] admits once for a finite pool, divides
    /// cleanly across active outer and nested inner owners via
    /// [`OwnerRegionShare::sub_share`] without re-sampling `pool.reserved()`,
    /// and enforces 8-byte alignment.
    #[test]
    fn merge_phase_grant_divides_once_across_outer_and_inner_owners() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(100_005));
        let (grant_res, counts) = count_reservation_work(|| {
            MergePhaseGrant::acquire(&pool, "merge_outer_inner", 4, 0, None)
        });
        let grant = grant_res.expect("finite pool grant must succeed");
        assert_eq!(
            counts.pool_growth_calls, 1,
            "phase grant must admit working set with a single pool reservation call"
        );
        assert_eq!(grant.active_owners(), 4);

        // 100_005 / 4 = 25_001 -> 8-byte aligned = 25_000; 25_000 * 4 = 100_000.
        let outer: OwnerRegionShare = grant.owner_share();
        assert_eq!(outer.owner_count(), 4);
        assert_eq!(outer.bytes(), 25_000);
        assert_eq!(outer.bytes() & 7, 0);
        assert_eq!(grant.admitted_bytes(), 100_000);
        assert_eq!(grant.reserved_bytes(), 100_000);
        assert_eq!(pool.reserved(), 100_000);

        // Nested inner parallelism divides the existing share cleanly without
        // re-sampling the pool (zero reservation work, invariant holds).
        let (inner, inner_counts) = count_reservation_work(|| outer.sub_share(3));
        assert_eq!(inner_counts.pool_growth_calls, 0);
        assert_eq!(inner_counts.reservation_attempts, 0);
        assert_eq!(inner.owner_count(), 12);
        // 25_000 / 3 = 8_333 -> 8-byte aligned = 8_328.
        assert_eq!(inner.bytes(), 8_328);
        assert_eq!(inner.bytes() & 7, 0);
        assert!(inner.bytes() * inner.owner_count() <= grant.admitted_bytes());

        // Zero inner_owners clamps safely to 1.
        assert_eq!(outer.sub_share(0), outer);

        drop(grant);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies retained bytes (source backing, routing descriptors,
    /// destination reservations, outstanding output ownership) are deducted
    /// before reserving the merge-phase working set so the pool is never
    /// oversubscribed.
    #[test]
    fn merge_phase_grant_deducts_retained_bytes_to_prevent_oversubscription() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));
        // Simulate 16 KiB already reserved by an ingest/source owner.
        let mut existing = TrackedReservation::new("ingest_retained", &pool);
        existing.sync_exact(16 * 1024).expect("reserve 16 KiB");

        // Reserve another 24 KiB for retained routing + output descriptors.
        let retained = 24 * 1024;
        let grant = MergePhaseGrant::acquire(&pool, "merge_retained", 2, retained, None)
            .expect("grant with retained deduction must succeed");
        assert_eq!(grant.retained_bytes(), retained);

        // Remaining headroom: 64 KiB - 16 KiB - 24 KiB = 24 KiB -> 12 KiB per owner.
        assert_eq!(grant.admitted_bytes(), 24 * 1024);
        assert_eq!(grant.owner_share().bytes(), 12 * 1024);
        assert_eq!(grant.owner_share().owner_count(), 2);
        assert_eq!(pool.reserved(), 16 * 1024 + 24 * 1024);

        // The 24 KiB headroom left for retained structures is actually available.
        let mut dest = TrackedReservation::new("dest_output", &pool);
        dest.sync_exact(retained)
            .expect("deducted retained headroom must remain available in pool");
        assert_eq!(pool.reserved(), 64 * 1024);

        drop(dest);
        drop(grant);
        assert_eq!(pool.reserved(), 16 * 1024);

        // When retained_bytes exceeds remaining headroom, admitted bytes is 0.
        let zero_grant =
            MergePhaseGrant::acquire(&pool, "merge_retained_exceeds", 2, 60 * 1024, None)
                .expect("oversubscribed retained deduction must yield 0, not error");
        assert_eq!(zero_grant.admitted_bytes(), 0);
        assert_eq!(zero_grant.owner_share().bytes(), 0);
        assert_eq!(zero_grant.reserved_bytes(), 0);
        assert_eq!(pool.reserved(), 16 * 1024);

        drop(zero_grant);
        drop(existing);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies an exhausted finite pool yields `0` admitted bytes with no
    /// artificial upward floor and refuses in-grant charges cleanly.
    #[test]
    fn merge_phase_grant_exhausted_finite_pool_yields_zero_admitted_bytes() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024));
        let mut holder = TrackedReservation::new("exhaust_pool", &pool);
        holder.sync_exact(32 * 1024).expect("fill pool");

        let grant = MergePhaseGrant::acquire(&pool, "merge_exhausted", 4, 0, Some(16 * 1024))
            .expect("exhausted pool must yield 0-byte grant");
        assert_eq!(grant.admitted_bytes(), 0);
        assert_eq!(grant.owner_share().bytes(), 0);
        assert_eq!(grant.owner_share().owner_count(), 4);
        assert_eq!(grant.reserved_bytes(), 0);
        assert_eq!(pool.reserved(), 32 * 1024);

        // Zero-byte charge succeeds; any non-zero charge fails cleanly.
        grant
            .try_charge_within_grant(0)
            .expect("zero-byte charge succeeds");
        let err = grant
            .try_charge_within_grant(8)
            .expect_err("non-zero charge on 0-byte grant must fail");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(grant.charged_bytes(), 0);
        assert_eq!(pool.reserved(), 32 * 1024);

        drop(grant);
        drop(holder);
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies [`MemoryLimit::Unknown`] never grants multi-GiB headroom,
    /// honors explicit `requested_working_bytes`, backs off cleanly against a
    /// hidden cap when `requested_working_bytes` is `None`, and settles to 0.
    #[test]
    fn merge_phase_grant_unknown_limit_bounds_conservatively_without_multi_gib_grant() {
        // 1. Unknown limit with no hidden cap and no explicit request:
        //    bounded by UNKNOWN_POOL_FALLBACK_GRANT_BYTES (64 MiB), never ~4 GiB.
        let unknown_pool = CustomLimitPool::shared(CustomLimitKind::Unknown, None);
        let grant = MergePhaseGrant::acquire(&unknown_pool, "merge_unknown_default", 4, 0, None)
            .expect("unknown pool default fallback must succeed");
        assert_eq!(grant.admitted_bytes(), UNKNOWN_POOL_FALLBACK_GRANT_BYTES);
        assert!(
            grant.owner_share().bytes() < MAX_OWNER_REGION_BYTES / 16,
            "unknown pool must never pretend ~4 GiB is free"
        );
        assert_eq!(
            grant.owner_share().bytes(),
            (UNKNOWN_POOL_FALLBACK_GRANT_BYTES / 4) & !7
        );
        assert_eq!(unknown_pool.reserved(), grant.admitted_bytes());
        drop(grant);
        assert_eq!(unknown_pool.reserved(), 0);

        // 2. Unknown limit with explicit requested_working_bytes honors request.
        let bounded_grant = MergePhaseGrant::acquire(
            &unknown_pool,
            "merge_unknown_requested",
            2,
            0,
            Some(512 * 1024),
        )
        .expect("unknown pool with explicit request must succeed");
        assert_eq!(bounded_grant.admitted_bytes(), 512 * 1024);
        assert_eq!(bounded_grant.owner_share().bytes(), 256 * 1024);
        assert_eq!(unknown_pool.reserved(), 512 * 1024);
        drop(bounded_grant);
        assert_eq!(unknown_pool.reserved(), 0);

        // 3. Unknown limit with a hidden 1 MiB ceiling:
        //    - None request backs off cleanly into <= 1 MiB.
        //    - Explicit 2 MiB request fails cleanly with ResourcesExhausted.
        let capped_unknown = CustomLimitPool::shared(CustomLimitKind::Unknown, Some(1024 * 1024));
        let backoff_grant =
            MergePhaseGrant::acquire(&capped_unknown, "merge_unknown_backoff", 4, 0, None)
                .expect("unknown pool with hidden cap must back off cleanly");
        assert!(backoff_grant.admitted_bytes() > 0);
        assert!(backoff_grant.admitted_bytes() <= 1024 * 1024);
        assert_eq!(capped_unknown.reserved(), backoff_grant.admitted_bytes());
        drop(backoff_grant);
        assert_eq!(capped_unknown.reserved(), 0);

        let capped_req_grant = MergePhaseGrant::acquire(
            &capped_unknown,
            "merge_unknown_over_cap",
            2,
            0,
            Some(2 * 1024 * 1024),
        )
        .expect("explicit request above hidden unknown cap must back off into available headroom");
        assert!(capped_req_grant.admitted_bytes() > 0);
        assert!(capped_req_grant.admitted_bytes() <= 1024 * 1024);
        assert_eq!(capped_unknown.reserved(), capped_req_grant.admitted_bytes());
        drop(capped_req_grant);
        assert_eq!(capped_unknown.reserved(), 0);
    }

    /// Verifies [`MemoryLimit::Infinite`] caps per-owner share at
    /// [`MAX_OWNER_REGION_BYTES`] (or `requested_working_bytes`), tracks actual
    /// usage on the phase reservation without fabricating multi-GiB upfront
    /// reservations, and releases 100% on `release_grant` / drop.
    #[test]
    fn merge_phase_grant_infinite_limit_caps_share_and_tracks_actual_usage() {
        let inf_pool = CustomLimitPool::shared(CustomLimitKind::Infinite, None);
        let mut grant = MergePhaseGrant::acquire(&inf_pool, "merge_infinite", 2, 0, None)
            .expect("infinite pool grant must succeed");
        assert_eq!(grant.owner_share().bytes(), MAX_OWNER_REGION_BYTES);
        assert_eq!(grant.owner_share().owner_count(), 2);
        assert_eq!(
            inf_pool.reserved(),
            0,
            "infinite pool must not fabricate multi-GiB upfront reservation"
        );

        grant
            .try_charge_within_grant(128 * 1024)
            .expect("track actual usage on infinite grant");
        assert_eq!(grant.charged_bytes(), 128 * 1024);
        assert_eq!(grant.reserved_bytes(), 128 * 1024);
        assert_eq!(inf_pool.reserved(), 128 * 1024);

        grant.release_within_grant(64 * 1024);
        assert_eq!(grant.charged_bytes(), 64 * 1024);
        assert_eq!(inf_pool.reserved(), 64 * 1024);

        grant.release_grant();
        assert_eq!(grant.charged_bytes(), 0);
        assert_eq!(grant.reserved_bytes(), 0);
        assert_eq!(grant.admitted_bytes(), 0);
        assert_eq!(inf_pool.reserved(), 0);

        // Requested working bytes caps the infinite share.
        let req_grant = MergePhaseGrant::acquire(&inf_pool, "merge_infinite_req", 4, 0, Some(4096))
            .expect("infinite pool with requested cap must succeed");
        assert_eq!(req_grant.owner_share().bytes(), 1024);
        assert_eq!(req_grant.admitted_bytes(), 4096);
        req_grant
            .try_charge_within_grant(4096)
            .expect("charge up to requested cap");
        assert_eq!(inf_pool.reserved(), 4096);
        let over = req_grant
            .try_charge_within_grant(8)
            .expect_err("charge past infinite grant cap must fail");
        assert!(matches!(over, DataFusionError::ResourcesExhausted(_)));
        drop(req_grant);
        assert_eq!(inf_pool.reserved(), 0);
    }

    /// Verifies peak reserved bytes stay within the admitted phase grant with
    /// zero double-charging across concurrent owners, and settle to `0` on
    /// explicit `release_grant`, normal drop, error return, and async
    /// cancellation.
    #[tokio::test]
    async fn merge_phase_grant_no_double_charge_and_settles_on_drop_error_and_cancel() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024));

        // 1. No double-charging: concurrent charges within admitted grant make
        //    zero additional pool calls and keep pool.reserved() == admitted.
        {
            let mut grant =
                MergePhaseGrant::acquire(&pool, "merge_no_double_charge", 4, 0, Some(32 * 1024))
                    .expect("admit 32 KiB");
            assert_eq!(pool.reserved(), 32 * 1024);

            let ((), counts) = count_reservation_work(|| {
                for _ in 0..4 {
                    grant
                        .try_charge_within_grant(8 * 1024)
                        .expect("each owner charges its 8 KiB share");
                }
            });
            assert_eq!(
                counts.pool_growth_calls, 0,
                "in-grant charges must not double-charge the MemoryPool"
            );
            assert_eq!(grant.charged_bytes(), 32 * 1024);
            assert_eq!(pool.reserved(), 32 * 1024);

            let over = grant
                .try_charge_within_grant(8)
                .expect_err("exceeding phase grant must fail cleanly");
            assert!(matches!(over, DataFusionError::ResourcesExhausted(_)));
            assert_eq!(pool.reserved(), 32 * 1024);

            grant.release_within_grant(16 * 1024);
            assert_eq!(grant.charged_bytes(), 16 * 1024);
            assert_eq!(pool.reserved(), 32 * 1024);

            grant.release_grant();
            assert_eq!(pool.reserved(), 0);
        }
        assert_eq!(pool.reserved(), 0);

        // 2. Error propagation settles reserved bytes to 0.
        let err_run = || -> DataFusionResult<()> {
            let grant = MergePhaseGrant::acquire(&pool, "merge_error_path", 2, 0, Some(16 * 1024))?;
            assert_eq!(pool.reserved(), 16 * 1024);
            grant.try_charge_within_grant(16 * 1024)?;
            // Exceeding the grant returns Err via `?`, dropping `grant`.
            grant.try_charge_within_grant(8)?;
            Ok(())
        };
        assert!(matches!(
            err_run(),
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(
            pool.reserved(),
            0,
            "error return must settle phase grant reservation to 0"
        );

        // 3. Async cancellation drops the phase grant and settles to 0.
        let pool_cancel = Arc::clone(&pool);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let grant =
                MergePhaseGrant::acquire(&pool_cancel, "merge_cancel_path", 2, 0, Some(24 * 1024))
                    .expect("admit 24 KiB");
            grant
                .try_charge_within_grant(12 * 1024)
                .expect("charge 12 KiB");
            let _ = tx.send(());
            std::future::pending::<()>().await;
            drop(grant);
        });
        rx.await.expect("task acquired grant");
        assert_eq!(pool.reserved(), 24 * 1024);
        handle.abort();
        let _ = handle.await;
        assert_eq!(
            pool.reserved(),
            0,
            "cancelled task must release 100% of phase grant bytes"
        );
    }
}
