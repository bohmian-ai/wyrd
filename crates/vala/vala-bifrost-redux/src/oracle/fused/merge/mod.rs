//! Cache-aware radix merge stage, memory-tracked reservations, and shared
//! group-key / rider-accumulator types for `oracle/fused/` grouped
//! `COUNT(DISTINCT)` + ordinary aggregate execution.
//!
//! Each radix partition `p ∈ 0..NUM_PARTITIONS` holds both rider rows and
//! co-routed `COUNT(DISTINCT)` pair chunks keyed by the same group hash.
//! Small partitions (`<= MERGE_DIRECT_THRESHOLD` rows) probe directly into one
//! L2-resident [`table::MergeTable`]; larger partitions scatter into
//! power-of-two L2-resident radix sub-buckets via [`radix`] while stream-freeing
//! drained ingest chunks so peak memory stays bounded under [`TrackedReservation`].

pub(crate) mod radix;
pub(crate) mod table;

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use arrow::datatypes::DataType;
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryPool, MemoryReservation};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use tokio_util::sync::CancellationToken;

use crate::oracle::fused::distinct::{
    DISTINCT_PARALLEL_THRESHOLD, DISTINCT_PARTITIONS, DedupContext, DistinctPartitionChunks,
    DistinctScalar,
};
use crate::oracle::fused::memory::MEMORY_SYNC_GRANULARITY;
use crate::oracle::fused::spec::AggregateOutputMode;

use self::radix::scatter_partition_into_buckets;
use self::table::MergeTable;

/// Number of ingest radix partitions shared by rider rows and `COUNT(DISTINCT)`
/// pair streams.
pub(crate) const NUM_PARTITIONS: usize = DISTINCT_PARTITIONS;

/// Maximum total rows in a merge partition for direct probing before splitting
/// into L2-resident radix sub-buckets.
pub(crate) const MERGE_DIRECT_THRESHOLD: usize = 32_768;

/// Sub-bucket fanout for narrow rider payloads (`<= 2` riders).
pub(crate) const MERGE_SUB_BUCKETS_NARROW: usize = 64;

/// Sub-bucket fanout for wider rider payloads (`> 2` riders).
pub(crate) const MERGE_SUB_BUCKETS_WIDE: usize = 32;

/// Bit shift past ingest's `NUM_PARTITIONS` radix bits (`log2(32) = 5`).
pub(crate) const MERGE_RADIX_SHIFT: u32 = NUM_PARTITIONS.trailing_zeros();

/// Maximum recursive radix split depth beyond the initial 32-way ingest
/// partition (`64^4 = 16,777,216` sub-buckets per partition), bounding
/// recursion on skewed/single-key partitions while keeping every uniform
/// [`table::MergeTable`] L2-resident.
const MAX_RADIX_SPLIT_DEPTH: u8 = 4;

/// Exclusive upper bit bound on hash bits consumed by ingest partitioning
/// (`0..5`) and recursive radix splits (`5..29`). Keeping all radix split bits
/// strictly below bit `33` guarantees [`table_hash`] (`h.rotate_left(24)`)
/// maps every radix bit into `th[24..57]`, leaving `FlatTagTable`'s low H1
/// bucket-index bits `th[0..24]` and 7-bit H2 tag `th[57..64]` completely
/// independent.
const MAX_RADIX_HASH_BIT_END: u32 = 33;

/// Left-rotation applied by [`table_hash`] before probing [`FlatTagTable`].
const TABLE_HASH_ROTATE_LEFT: u32 = 24;

const _: () = {
    const FLAT_TAG_TABLE_H1_BIT_END: u32 = 16;
    const FLAT_TAG_TABLE_H2_BIT_START: u32 = 57;

    assert!(NUM_PARTITIONS.is_power_of_two());
    assert!(MERGE_SUB_BUCKETS_NARROW.is_power_of_two());
    assert!(MERGE_SUB_BUCKETS_WIDE.is_power_of_two());

    let max_fanout_bits =
        if MERGE_SUB_BUCKETS_NARROW.trailing_zeros() > MERGE_SUB_BUCKETS_WIDE.trailing_zeros() {
            MERGE_SUB_BUCKETS_NARROW.trailing_zeros()
        } else {
            MERGE_SUB_BUCKETS_WIDE.trailing_zeros()
        };
    let max_radix_bit_end = MERGE_RADIX_SHIFT + (MAX_RADIX_SPLIT_DEPTH as u32) * max_fanout_bits;
    assert!(max_radix_bit_end <= MAX_RADIX_HASH_BIT_END);

    // After `table_hash(h) = h.rotate_left(TABLE_HASH_ROTATE_LEFT)`, radix bits
    // `0..MAX_RADIX_HASH_BIT_END` land in
    // `TABLE_HASH_ROTATE_LEFT..(TABLE_HASH_ROTATE_LEFT + MAX_RADIX_HASH_BIT_END)`,
    // strictly disjoint from FlatTagTable H1 (`0..16`) and H2 (`57..64`).
    assert!(TABLE_HASH_ROTATE_LEFT >= FLAT_TAG_TABLE_H1_BIT_END);
    assert!(TABLE_HASH_ROTATE_LEFT + MAX_RADIX_HASH_BIT_END <= FLAT_TAG_TABLE_H2_BIT_START);
};

/// Fixed seed shared across hashers so identical keys always route to the same
/// radix partition and sub-bucket.
pub(crate) const BYTE_HASHER_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fixed 64-bit hash sentinel for SQL `NULL` keys.
pub(crate) const NULL_KEY_HASH: u64 = 0x243f_6a88_85a3_08d3;

/// SplitMix64 avalanche finalizer for fast, well-distributed integer hashing.
#[inline]
#[must_use]
pub(crate) const fn mix_u64(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Rotates a 64-bit key/pair hash left by 24 bits before probing
/// [`datafusion::physical_expr_common::binary_view_map::FlatTagTable`].
///
/// Ingest partitioning (`h[0..5]`), level-1 sub-bucketing (`h[5..11]`), and
/// recursive radix splits up to depth 4 (`h[11..29]`) stay strictly inside
/// `h[0..33]`. Rotating left by 24 maps `h[0..33]` into `th[24..57]`, leaving
/// `FlatTagTable`'s 24 low H1 bucket-index bits (`th[0..24] = h[40..64]`) and
/// full 7-bit H2 SIMD tag (`th[57..64] = h[33..40]`) completely independent of
/// all partition and sub-bucket bits.
#[inline]
#[must_use]
pub(crate) const fn table_hash(h: u64) -> u64 {
    h.rotate_left(TABLE_HASH_ROTATE_LEFT)
}

/// Computes the exact heap byte size allocated by
/// [`FlatTagTable::<u32>::with_capacity(cap)`](FlatTagTable::with_capacity),
/// delegated to [`crate::oracle::fused::memory::estimate_flat_tag_table_bytes`].
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) const fn flat_tag_table_allocation_bytes(cap: usize) -> usize {
    crate::oracle::fused::memory::estimate_flat_tag_table_bytes(cap)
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

/// Tracks partition or operator heap usage and syncs against a DataFusion
/// [`MemoryReservation`] at [`MEMORY_SYNC_GRANULARITY`], releasing all bytes
/// automatically on drop.
pub(crate) struct TrackedReservation {
    /// Underlying DataFusion pool reservation released on drop.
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
        if current_bytes > self.reserved {
            let delta = current_bytes - self.reserved;
            self.reservation.try_grow(delta)?;
            self.reserved = current_bytes;
        } else if self.reserved - current_bytes >= MEMORY_SYNC_GRANULARITY {
            let delta = self.reserved - current_bytes;
            self.reservation.shrink(delta);
            self.reserved = current_bytes;
        }
        Ok(())
    }

    /// Forces an exact sync to `current_bytes` (used at stage boundaries and
    /// cleanup).
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the query memory pool cannot admit `current_bytes`.
    pub(crate) fn sync_exact(&mut self, current_bytes: usize) -> DataFusionResult<()> {
        if current_bytes > self.reserved {
            self.reservation.try_grow(current_bytes - self.reserved)?;
            self.reserved = current_bytes;
        } else if current_bytes < self.reserved {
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
        if needed_bytes > self.reserved {
            self.reservation.try_grow(needed_bytes - self.reserved)?;
            self.reserved = needed_bytes;
        }
        Ok(())
    }

    /// Shrinks up to `bytes` from this reservation, returning the actual number
    /// of bytes shrunk.
    pub(crate) fn shrink_up_to(&mut self, bytes: usize) -> usize {
        let delta = self.reserved.min(bytes);
        if delta > 0 {
            self.reservation.shrink(delta);
            self.reserved -= delta;
        }
        delta
    }
}

/// Thread-safe holder for ingest [`TrackedReservation`]s that shrinks
/// incrementally as the merge stage drains and drops ingest chunks.
pub(crate) struct IngestReservationPool {
    /// Per-worker ingest reservations awaiting release.
    reservations: Mutex<Vec<TrackedReservation>>,
}

impl IngestReservationPool {
    /// Creates a new [`IngestReservationPool`] owning all ingest reservations.
    #[must_use]
    pub(crate) fn new(reservations: Vec<TrackedReservation>) -> Self {
        Self {
            reservations: Mutex::new(reservations),
        }
    }

    /// Releases up to `bytes` from the remaining ingest reservations as the
    /// merge stage stream-frees drained chunks.
    pub(crate) fn release(&self, mut bytes: usize) {
        if bytes == 0 {
            return;
        }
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
        if let Ok(mut guard) = self.reservations.lock() {
            guard.push(res);
        }
    }
}

/// Borrowed reservation provenance for radix repartitioning.
///
/// Releases drained ingest chunks against [`Self::ingest_res`] when present, or
/// subtracts local retained bytes from [`Self::base_bytes`] otherwise.
pub(crate) struct ScatterAccounting<'a> {
    /// Live merge-stage reservation receiving bucket growth/shrink syncs.
    pub(crate) tracked: &'a mut TrackedReservation,
    /// Retained local bytes held outside the destination buckets being built.
    pub(crate) base_bytes: usize,
    /// Optional ingest reservation pool drained as ingest chunks are freed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
}

impl ScatterAccounting<'_> {
    /// Accounts for `freed` bytes from a drained input chunk.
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

/// Power-of-two radix bit-slice specification shared by merge sub-bucketing and
/// `COUNT(DISTINCT)` repartitioning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RadixSplitSpec {
    /// Number of destination buckets (must be a power of two).
    pub(crate) num_buckets: usize,
    /// Right-shift applied to the 64-bit group hash before masking.
    pub(crate) shift: u32,
}

impl RadixSplitSpec {
    /// Computes the destination bucket index `0..self.num_buckets` for `hash`.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `self.num_buckets` is not a power of two.
    #[inline]
    #[must_use]
    pub(crate) fn bucket_for_hash(self, hash: u64) -> usize {
        debug_assert!(self.num_buckets.is_power_of_two());
        let mask = (self.num_buckets - 1) as u64;
        usize::try_from((hash >> self.shift) & mask).expect("bucket index fits in usize")
    }
}

/// Compact copyable byte-slice reference stored inside a [`ByteArena`]
/// with its owning worker `arena_id`, 64-bit byte offset, and precomputed
/// 64-bit hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArenaStr {
    /// 64-bit byte offset into the owning worker buffer of [`ByteArena`],
    /// avoiding any 4 GiB per-worker arena ceiling.
    pub(crate) offset: u64,
    /// Precomputed 64-bit hash of the byte slice.
    pub(crate) hash: u64,
    /// Byte length inside the owning worker buffer of [`ByteArena`].
    pub(crate) len: u32,
    /// Worker buffer index within a combined [`ByteArena`].
    pub(crate) arena_id: u32,
}

impl ArenaStr {
    /// Zero placeholder value for safe stack-buffer initialization.
    pub(crate) const ZERO: Self = Self {
        offset: 0,
        hash: 0,
        len: 0,
        arena_id: 0,
    };
}

/// Contiguous, safe, append-only byte arena backing [`ArenaStr`] group keys and
/// string/binary `COUNT(DISTINCT)` values across single- or multi-worker scans.
#[derive(Debug)]
pub(crate) struct ByteArena {
    /// Starting arena id owned by `buffers[0]` (`worker_idx` during parallel
    /// ingest, `0` after [`Self::combine`]).
    base_id: u32,
    /// Contiguous byte buffers (`len == 1` per worker during ingest, `len == W`
    /// after zero-copy [`Self::combine`]).
    buffers: Vec<Vec<u8>>,
}

impl Default for ByteArena {
    fn default() -> Self {
        Self::new()
    }
}

impl ByteArena {
    /// Creates an empty single-worker [`ByteArena`] with `arena_id = 0`.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::for_worker(0)
    }

    /// Creates an empty worker-local [`ByteArena`] tagging every interned
    /// [`ArenaStr`] with `worker_id` so multiple worker arenas can be combined
    /// in `O(W)` with zero byte copies.
    #[must_use]
    pub(crate) fn for_worker(worker_id: u32) -> Self {
        Self {
            base_id: worker_id,
            buffers: vec![Vec::new()],
        }
    }

    /// Combines multiple worker-local [`ByteArena`]s into one read-only multi-
    /// buffer arena in `O(W)` time with zero byte copies.
    ///
    /// # Panics
    ///
    /// Panics if a worker `base_id` cannot fit in `usize` on the target platform.
    #[must_use]
    pub(crate) fn combine(arenas: Vec<Self>) -> Self {
        if arenas.is_empty() {
            return Self::new();
        }
        let max_id = arenas
            .iter()
            .map(|a| usize::try_from(a.base_id).expect("arena base_id fits in usize"))
            .max()
            .unwrap_or(0);
        let mut buffers = vec![Vec::new(); max_id.saturating_add(1)];
        for arena in arenas {
            let slot = usize::try_from(arena.base_id).expect("arena base_id fits in usize");
            if let Some(buf) = arena.buffers.into_iter().next() {
                buffers[slot] = buf;
            }
        }
        Self {
            base_id: 0,
            buffers,
        }
    }

    /// Returns the additional capacity bytes required if `slice_len` bytes are
    /// appended to the active buffer, or `0` when existing capacity suffices.
    #[inline]
    #[must_use]
    pub(crate) fn growth_bytes_for(&self, slice_len: usize) -> usize {
        let buf = &self.buffers[0];
        let needed_len = buf.len().saturating_add(slice_len);
        if needed_len <= buf.capacity() {
            return 0;
        }
        let doubled = buf.capacity().saturating_mul(2).max(64);
        doubled.max(needed_len).saturating_sub(buf.capacity())
    }

    /// Appends `slice` into the active buffer using a precomputed 64-bit `hash`
    /// and returns its compact [`ArenaStr`] handle.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the full append extent overflows `usize`/`u64` or if a single slice
    /// length exceeds `u32::MAX`.
    pub(crate) fn push_bytes_with_hash(
        &mut self,
        slice: &[u8],
        hash: u64,
    ) -> DataFusionResult<ArenaStr> {
        let buf = &mut self.buffers[0];
        let end = buf.len().checked_add(slice.len()).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena extent exceeded usize::MAX".to_owned(),
            )
        })?;
        let offset = u64::try_from(buf.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena offset exceeded u64::MAX".to_owned(),
            )
        })?;
        let _ = u64::try_from(end).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte arena extent exceeded u64::MAX".to_owned(),
            )
        })?;
        let len = u32::try_from(slice.len()).map_err(|_| {
            DataFusionError::ResourcesExhausted(
                "fused distinct byte slice length exceeded u32::MAX".to_owned(),
            )
        })?;
        buf.extend_from_slice(slice);
        Ok(ArenaStr {
            offset,
            hash,
            len,
            arena_id: self.base_id,
        })
    }

    /// Appends `slice` into the active buffer and returns its compact
    /// [`ArenaStr`] handle with a precomputed 64-bit hash.
    ///
    /// # Errors
    ///
    /// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if
    /// the full append extent overflows `usize`/`u64` or if a single slice
    /// length exceeds `u32::MAX`.
    pub(crate) fn push_bytes(
        &mut self,
        slice: &[u8],
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<ArenaStr> {
        let hash = hasher.hash_bytes(slice);
        self.push_bytes_with_hash(slice, hash)
    }

    /// Returns the borrowed byte slice referenced by `handle`.
    ///
    /// # Panics
    ///
    /// Panics if `handle.offset` cannot fit in `usize` on the target platform.
    #[inline]
    #[must_use]
    pub(crate) fn as_bytes(&self, handle: ArenaStr) -> &[u8] {
        let buf_idx = handle.arena_id.wrapping_sub(self.base_id) as usize;
        let start = usize::try_from(handle.offset).expect("arena offset fits in usize");
        let end = start + handle.len as usize;
        &self.buffers[buf_idx][start..end]
    }

    /// Returns `true` when `a` and `b` reference identical byte sequences.
    #[inline]
    #[must_use]
    pub(crate) fn eq_str(&self, a: ArenaStr, b: ArenaStr) -> bool {
        a.hash == b.hash && a.len == b.len && self.as_bytes(a) == self.as_bytes(b)
    }

    /// Returns total heap bytes allocated by this arena across all buffers.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.buffers.iter().map(Vec::capacity).sum()
    }

    /// Returns total used byte length across all buffers.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn len_bytes(&self) -> usize {
        self.buffers.iter().map(Vec::len).sum()
    }
}

/// Compares two optional values with SQL `(descending, nulls_first)` semantics.
#[inline]
#[must_use]
pub(crate) fn cmp_option_sql<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_some: impl FnOnce(T, T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(va), Some(vb)) => {
            let ord = cmp_some(va, vb);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Group-key contract shared by `oracle/fused/distinct.rs` and
/// `oracle/fused/merge/`.
pub(crate) trait MergeGroupKey: Copy + Send + Sync + 'static {
    /// Whether hash tables should store a side `u64` hash for `Self`.
    const STORES_HASH: bool = false;

    /// Zero placeholder value for safe stack-buffer initialization.
    const ZERO: Self;

    /// Computes the 64-bit hash of `self` consistently with `hasher`.
    fn hash_key(self, arena: &ByteArena, hasher: &LocalByteHasher) -> u64;

    /// Returns `true` when `self` and `other` represent the same SQL group key
    /// (treating `NULL == NULL` for grouping).
    fn eq_key(self, other: Self, arena: &ByteArena) -> bool;

    /// Orders `self` against `other` using SQL `(descending, nulls_first)`
    /// semantics for deterministic Top-K tie-breaking.
    fn cmp_key(
        self,
        other: Self,
        arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering;
}

impl MergeGroupKey for () {
    const ZERO: Self = ();

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        0
    }

    #[inline]
    fn eq_key(self, _other: Self, _arena: &ByteArena) -> bool {
        true
    }

    #[inline]
    fn cmp_key(
        self,
        _other: Self,
        _arena: &ByteArena,
        _descending: bool,
        _nulls_first: bool,
    ) -> Ordering {
        Ordering::Equal
    }
}

/// Compact specialized signed 64-bit integer group key (`None` = SQL `NULL`)
/// eliminating [`FusedGroupKey`] enum tag dispatch and shrinking per-pair
/// distinct buffers for `Int8`/`Int16`/`Int32`/`Int64`/`UInt8`/`UInt16`/
/// `UInt32`/`Date32`/`Date64`/`Timestamp` group columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Int64GroupKey(pub(crate) Option<i64>);

impl From<Int64GroupKey> for FusedGroupKey {
    #[inline]
    fn from(k: Int64GroupKey) -> Self {
        Self::Int64(k.0)
    }
}

impl MergeGroupKey for Int64GroupKey {
    const STORES_HASH: bool = false;
    const ZERO: Self = Self(None);

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        match self.0 {
            Some(v) => mix_u64(v.cast_unsigned()),
            None => NULL_KEY_HASH,
        }
    }

    #[inline]
    fn eq_key(self, other: Self, _arena: &ByteArena) -> bool {
        self.0 == other.0
    }

    #[inline]
    fn cmp_key(
        self,
        other: Self,
        _arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        cmp_option_sql(self.0, other.0, descending, nulls_first, |a, b| a.cmp(&b))
    }
}

/// Typed copyable group key supporting global (`Empty`), signed/unsigned
/// integer, and arena-backed string/binary group columns (including SQL `NULL`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum FusedGroupKey {
    /// Global zero-group-key aggregate.
    Empty,
    /// Signed 64-bit integer group key (`None` = SQL `NULL`).
    Int64(Option<i64>),
    /// Unsigned 64-bit integer group key (`None` = SQL `NULL`).
    UInt64(Option<u64>),
    /// Arena-backed UTF-8 or binary group key (`None` = SQL `NULL`).
    Str(Option<ArenaStr>),
}

impl MergeGroupKey for FusedGroupKey {
    const STORES_HASH: bool = true;
    const ZERO: Self = Self::Empty;

    #[inline]
    fn hash_key(self, _arena: &ByteArena, _hasher: &LocalByteHasher) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Int64(Some(v)) => mix_u64(v.cast_unsigned()),
            Self::UInt64(Some(v)) => mix_u64(v),
            Self::Str(Some(s)) => s.hash,
            Self::Int64(None) | Self::UInt64(None) | Self::Str(None) => NULL_KEY_HASH,
        }
    }

    #[inline]
    fn eq_key(self, other: Self, arena: &ByteArena) -> bool {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => a == b,
            (Self::UInt64(a), Self::UInt64(b)) => a == b,
            (Self::Str(Some(a)), Self::Str(Some(b))) => arena.eq_str(a, b),
            (Self::Empty, Self::Empty) | (Self::Str(None), Self::Str(None)) => true,
            _ => false,
        }
    }

    #[inline]
    fn cmp_key(
        self,
        other: Self,
        arena: &ByteArena,
        descending: bool,
        nulls_first: bool,
    ) -> Ordering {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| x.cmp(&y))
            }
            (Self::UInt64(a), Self::UInt64(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| x.cmp(&y))
            }
            (Self::Str(a), Self::Str(b)) => {
                cmp_option_sql(a, b, descending, nulls_first, |x, y| {
                    arena.as_bytes(x).cmp(arena.as_bytes(y))
                })
            }
            _ => Ordering::Equal,
        }
    }
}

/// Ordinary aggregate rider descriptor co-occurring with `COUNT(DISTINCT)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RiderKind {
    /// `COUNT(*)` counting every selected row in the group.
    CountStar,
    /// `COUNT(col)` counting non-null values of `col`.
    Count {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `SUM(col)` accumulating into `Int64`, `UInt64`, or `Float64`.
    Sum {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
        /// Output Arrow data type (`Int64`, `UInt64`, or `Float64`).
        output_type: DataType,
    },
    /// `AVG(col)` accumulating `(count: u64, sum: f64)` in both `Single` and
    /// `Partial -> Final` modes.
    Avg {
        /// Logical Arrow data type of the input column.
        input_type: DataType,
    },
    /// `MIN(col)` over numeric, date, or timestamp types.
    Min {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
    /// `MAX(col)` over numeric, date, or timestamp types.
    Max {
        /// Input and output Arrow data type.
        data_type: DataType,
    },
}

/// Per-group accumulator state for one ordinary rider aggregate (`SUM`, `COUNT`,
/// `AVG`, `MIN`, `MAX`).
#[derive(Debug, Clone)]
pub(crate) enum RiderState {
    /// Non-null row count for `COUNT(*)` or `COUNT(col)`.
    Count(i64),
    /// Signed 64-bit integer sum with explicit non-empty flag.
    SumI64 {
        /// Running wrapping sum of non-null values.
        sum: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit integer sum with explicit non-empty flag.
    SumU64 {
        /// Running wrapping sum of non-null values.
        sum: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Double-precision floating-point sum with explicit non-empty flag.
    SumF64 {
        /// Running sum of non-null values.
        sum: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Average accumulator storing `(sum: f64, count: u64)` matching
    /// DataFusion's `AvgAccumulator` intermediate state.
    Avg {
        /// Running sum of non-null values cast to `f64`.
        sum: f64,
        /// Count of non-null values accumulated.
        count: u64,
    },
    /// Signed 64-bit `MIN` accumulator.
    MinI64 {
        /// Minimum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Signed 64-bit `MAX` accumulator.
    MaxI64 {
        /// Maximum value observed so far.
        value: i64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MIN` accumulator.
    MinU64 {
        /// Minimum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Unsigned 64-bit `MAX` accumulator.
    MaxU64 {
        /// Maximum value observed so far.
        value: u64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MIN` accumulator using `f64::total_cmp`.
    MinF64 {
        /// Minimum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
    /// Floating-point `MAX` accumulator using `f64::total_cmp`.
    MaxF64 {
        /// Maximum value observed so far.
        value: f64,
        /// Whether at least one non-null value has been accumulated.
        has_value: bool,
    },
}

impl RiderState {
    /// Creates an initial empty accumulator state for `kind`.
    #[must_use]
    pub(crate) fn for_kind(kind: &RiderKind) -> Self {
        match kind {
            RiderKind::CountStar | RiderKind::Count { .. } => Self::Count(0),
            RiderKind::Sum { output_type, .. } => match output_type {
                DataType::UInt64 => Self::SumU64 {
                    sum: 0,
                    has_value: false,
                },
                DataType::Float64 => Self::SumF64 {
                    sum: 0.0,
                    has_value: false,
                },
                _ => Self::SumI64 {
                    sum: 0,
                    has_value: false,
                },
            },
            RiderKind::Avg { .. } => Self::Avg { sum: 0.0, count: 0 },
            RiderKind::Min { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MinU64 {
                        value: u64::MAX,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MinF64 {
                    value: f64::INFINITY,
                    has_value: false,
                },
                _ => Self::MinI64 {
                    value: i64::MAX,
                    has_value: false,
                },
            },
            RiderKind::Max { data_type } => match data_type {
                DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                    Self::MaxU64 {
                        value: 0,
                        has_value: false,
                    }
                }
                DataType::Float32 | DataType::Float64 => Self::MaxF64 {
                    value: f64::NEG_INFINITY,
                    has_value: false,
                },
                _ => Self::MaxI64 {
                    value: i64::MIN,
                    has_value: false,
                },
            },
        }
    }

    /// Merges `other` into `self` for combining per-row, per-partition, or
    /// `Partial -> Final` rider states.
    pub(crate) fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(dst), Self::Count(src)) => {
                *dst = dst.wrapping_add(*src);
            }
            (
                Self::SumI64 { sum, has_value },
                Self::SumI64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumU64 { sum, has_value },
                Self::SumU64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum = sum.wrapping_add(*s_sum);
                    *has_value = true;
                }
            }
            (
                Self::SumF64 { sum, has_value },
                Self::SumF64 {
                    sum: s_sum,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    *sum += *s_sum;
                    *has_value = true;
                }
            }
            (
                Self::Avg { sum, count },
                Self::Avg {
                    sum: s_sum,
                    count: s_count,
                },
            ) => {
                if *s_count > 0 {
                    *sum += *s_sum;
                    *count = count.saturating_add(*s_count);
                }
            }
            (
                Self::MinI64 { value, has_value },
                Self::MinI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val < *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxI64 { value, has_value },
                Self::MaxI64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val > *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MinU64 { value, has_value },
                Self::MinU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val < *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxU64 { value, has_value },
                Self::MaxU64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || *s_val > *value {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MinF64 { value, has_value },
                Self::MinF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) => {
                if *s_has {
                    if !*has_value || s_val.total_cmp(value) == Ordering::Less {
                        *value = *s_val;
                    }
                    *has_value = true;
                }
            }
            (
                Self::MaxF64 { value, has_value },
                Self::MaxF64 {
                    value: s_val,
                    has_value: s_has,
                },
            ) if *s_has => {
                if !*has_value || s_val.total_cmp(value) == Ordering::Greater {
                    *value = *s_val;
                }
                *has_value = true;
            }
            _ => {}
        }
    }
}

/// Chunk of pre-tagged `(key, rider_states)` rows routed to one radix partition.
///
/// Every selected row—including repeated `(group, distinct_key)` pairs and rows
/// with `NULL` distinct keys—appears here so ordinary riders preserve exact SQL
/// multiplicity and groups with only `NULL` distinct keys are never lost.
pub(crate) struct RiderChunk<K: MergeGroupKey> {
    /// Group keys, one per row.
    pub(crate) keys: Vec<K>,
    /// Flat row-major rider states (`keys.len() * num_riders`).
    pub(crate) riders: Vec<RiderState>,
    /// Number of rider aggregates per row.
    pub(crate) num_riders: usize,
}

impl<K: MergeGroupKey> RiderChunk<K> {
    /// Creates an empty [`RiderChunk`] for `num_riders` rider aggregates.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new(num_riders: usize) -> Self {
        Self {
            keys: Vec::new(),
            riders: Vec::new(),
            num_riders,
        }
    }

    /// Creates an empty [`RiderChunk`] pre-sized for `cap` rows.
    #[must_use]
    pub(crate) fn with_capacity(cap: usize, num_riders: usize) -> Self {
        Self {
            keys: Vec::with_capacity(cap),
            riders: Vec::with_capacity(cap.saturating_mul(num_riders)),
            num_riders,
        }
    }

    /// Appends one row's key and `self.num_riders` rider states.
    #[inline]
    pub(crate) fn push_row(&mut self, key: K, row_riders: &[RiderState]) {
        debug_assert_eq!(row_riders.len(), self.num_riders);
        self.keys.push(key);
        self.riders.extend_from_slice(row_riders);
    }

    /// Returns `true` when this chunk contains no rows.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Returns the number of rows in this chunk.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Estimates heap bytes retained by this chunk in `O(1)` (`RiderState`
    /// owns no heap buffers).
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<K>())
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

/// One merged group produced by [`merge_partition`] containing its exact
/// `COUNT(DISTINCT)` counts (or deduplicated values in `Partial` mode) and
/// merged rider accumulator states.
#[derive(Debug, Clone)]
pub(crate) struct MergedGroup<K: MergeGroupKey> {
    /// Group key.
    pub(crate) key: K,
    /// Exact per-distinct-aggregate unique counts (`Single`/`Final` mode).
    pub(crate) distinct_counts: Vec<u64>,
    /// Deduplicated per-distinct-aggregate non-null values (`Partial` mode).
    pub(crate) distinct_values: Vec<Vec<DistinctScalar>>,
    /// Merged rider accumulator states matching `rider_kinds`.
    pub(crate) riders: Vec<RiderState>,
}

impl<K: MergeGroupKey> MergedGroup<K> {
    /// Estimates heap bytes retained by this merged group (including
    /// deduplicated partial distinct scalars and variable-length byte riders).
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let distinct_val_bytes: usize = self
            .distinct_values
            .iter()
            .map(|vals| {
                vals.capacity()
                    .saturating_mul(size_of::<DistinctScalar>())
                    .saturating_add(
                        vals.iter()
                            .map(DistinctScalar::extra_heap_bytes)
                            .sum::<usize>(),
                    )
            })
            .sum();
        size_of::<Self>()
            .saturating_add(
                self.distinct_counts
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.distinct_values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(distinct_val_bytes)
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

/// Estimates total heap bytes retained by a [`Vec`] of [`MergedGroup`]s,
/// including unused outer [`Vec::capacity`] slack.
#[must_use]
pub(crate) fn merged_groups_bytes<K: MergeGroupKey>(groups: &Vec<MergedGroup<K>>) -> usize {
    let items_bytes: usize = groups.iter().map(MergedGroup::allocated_bytes).sum();
    let slack_bytes = groups
        .capacity()
        .saturating_sub(groups.len())
        .saturating_mul(size_of::<MergedGroup<K>>());
    items_bytes.saturating_add(slack_bytes)
}

/// Test-only radix split diagnostics recorded during
/// [`merge_partition_with_threshold`] to verify pair-count guards and recursive
/// sub-bucket splitting without affecting production code paths.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeSplitDiagnostics {
    /// Total radix scatter splits executed (level-1 + recursive splits).
    pub(crate) radix_splits: usize,
    /// Maximum split depth reached (`0` = direct leaf, `1` = level-1 split,
    /// `>= 2` = recursive split).
    pub(crate) max_split_depth: u8,
    /// Maximum leaf [`MergeTable`] allocated key capacity observed across all
    /// leaf merges in this partition.
    pub(crate) max_leaf_table_cap: usize,
    /// `true` when the parallel sub-bucket merge worker pool ran.
    pub(crate) used_parallel: bool,
    /// Minimum `base_bytes` passed to leaf admission across all radix leaf
    /// merges (`None` when no radix leaf merge ran).
    pub(crate) min_leaf_base_bytes: Option<usize>,
}

#[cfg(test)]
impl MergeSplitDiagnostics {
    /// Combines another worker's split diagnostics into `self`.
    fn merge_from(&mut self, other: Self) {
        self.radix_splits = self.radix_splits.saturating_add(other.radix_splits);
        self.max_split_depth = self.max_split_depth.max(other.max_split_depth);
        self.max_leaf_table_cap = self.max_leaf_table_cap.max(other.max_leaf_table_cap);
        self.used_parallel |= other.used_parallel;
        self.min_leaf_base_bytes = match (self.min_leaf_base_bytes, other.min_leaf_base_bytes) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

/// Merged partition output paired with its live [`TrackedReservation`]s,
/// ensuring returned groups remain governed by the query memory pool until
/// consumed or dropped with zero release/reacquire gap.
pub(crate) struct MergedPartition<K: MergeGroupKey> {
    /// Merged groups produced for this partition.
    pub(crate) groups: Vec<MergedGroup<K>>,
    /// Live query-pool reservations covering [`Self::groups`] until drop.
    reservations: Vec<TrackedReservation>,
    /// Test-only radix split diagnostics.
    #[cfg(test)]
    split_diag: MergeSplitDiagnostics,
}

impl<K: MergeGroupKey> std::fmt::Debug for MergedPartition<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reserved: usize = self
            .reservations
            .iter()
            .map(TrackedReservation::reserved_bytes)
            .sum();
        let mut ds = f.debug_struct("MergedPartition");
        ds.field("groups_len", &self.groups.len())
            .field("reserved_bytes", &reserved);
        #[cfg(test)]
        ds.field("split_diag", &self.split_diag);
        ds.finish()
    }
}

impl<K: MergeGroupKey> MergedPartition<K> {
    /// Splits this merged partition into its groups and live reservations so
    /// callers can retain memory governance through final output emission.
    #[must_use]
    pub(crate) fn into_parts(self) -> (Vec<MergedGroup<K>>, Vec<TrackedReservation>) {
        (self.groups, self.reservations)
    }

    /// Returns bytes currently reserved for this partition's live groups.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn reserved_bytes(&self) -> usize {
        self.reservations
            .iter()
            .map(TrackedReservation::reserved_bytes)
            .sum()
    }

    /// Returns the test-only radix split diagnostics recorded for this partition.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn split_diagnostics(&self) -> MergeSplitDiagnostics {
        self.split_diag
    }
}

/// Target aggregate column driving primary ordering in [`DistinctTopKSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DistinctTopKOrderBy {
    /// Order by `distinct_counts[idx]` (`COUNT(DISTINCT col)`).
    DistinctCount(usize),
    /// Order by finalized `riders[idx]` (`COUNT(*)`, `COUNT(col)`, `SUM`, `AVG`, `MIN`, `MAX`).
    Rider(usize),
}

/// Bounded Top-K ordering specification pushed into fused `COUNT(DISTINCT)` +
/// rider merge (`Single`/`Final` mode only; never applied in `Partial` mode).
///
/// Feeds each completed radix partition's folded groups directly into a bounded
/// per-partition Top-K heap of capacity `limit + offset`, immediately drops the
/// full partition's group vector and reservation, merges the bounded
/// per-partition heaps, and emits only the winning `<= limit` rows in exact SQL
/// order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DistinctTopKSpec {
    /// Maximum number of winning rows to emit (`LIMIT K`).
    pub(crate) limit: usize,
    /// Number of leading winning rows to skip (`OFFSET O`).
    pub(crate) offset: usize,
    /// Primary sort column (distinct count or ordinary rider aggregate).
    pub(crate) order_by: DistinctTopKOrderBy,
    /// Primary sort direction (`true` = `DESC`, `false` = `ASC`).
    pub(crate) descending: bool,
    /// Primary sort `NULLS FIRST` (`true`) vs `NULLS LAST` (`false`).
    pub(crate) nulls_first: bool,
    /// Optional secondary group-key tie-break `(descending, nulls_first)`.
    /// `None` uses deterministic `(false, false)` (`key ASC NULLS LAST`).
    pub(crate) key_tie_break: Option<(bool, bool)>,
}

impl DistinctTopKSpec {
    /// Returns the total heap retention count `limit + offset` (saturated).
    #[inline]
    #[must_use]
    pub(crate) const fn keep_count(self) -> usize {
        self.limit.saturating_add(self.offset)
    }
}

/// Compares two [`RiderState`] values using finalized SQL semantics with
/// `(descending, nulls_first)` ordering.
#[inline]
fn cmp_rider_state_sql(
    a: &RiderState,
    b: &RiderState,
    descending: bool,
    nulls_first: bool,
) -> Ordering {
    match (a, b) {
        (RiderState::Count(va), RiderState::Count(vb)) => {
            let ord = va.cmp(vb);
            if descending { ord.reverse() } else { ord }
        }
        (
            RiderState::SumI64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumI64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumU64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumU64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::SumF64 {
                sum: sa,
                has_value: ha,
            },
            RiderState::SumF64 {
                sum: sb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        (RiderState::Avg { sum: sa, count: ca }, RiderState::Avg { sum: sb, count: cb }) => {
            cmp_option_sql(
                (*ca > 0).then(|| *sa / (*ca as f64)),
                (*cb > 0).then(|| *sb / (*cb as f64)),
                descending,
                nulls_first,
                |x, y| x.total_cmp(&y),
            )
        }
        (
            RiderState::MinI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinI64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxI64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxI64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinU64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxU64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxU64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.cmp(&y),
        ),
        (
            RiderState::MinF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MinF64 {
                value: vb,
                has_value: hb,
            },
        )
        | (
            RiderState::MaxF64 {
                value: va,
                has_value: ha,
            },
            RiderState::MaxF64 {
                value: vb,
                has_value: hb,
            },
        ) => cmp_option_sql(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        _ => Ordering::Equal,
    }
}

/// Compares two [`MergedGroup`]s according to `spec` (`Ordering::Less` means
/// `a` ranks earlier / better in the final SQL output than `b`).
#[inline]
#[must_use]
pub(crate) fn cmp_merged_group<K: MergeGroupKey>(
    a: &MergedGroup<K>,
    b: &MergedGroup<K>,
    spec: DistinctTopKSpec,
    arena: &ByteArena,
) -> Ordering {
    let primary = match spec.order_by {
        DistinctTopKOrderBy::DistinctCount(idx) => {
            let ca = a.distinct_counts.get(idx).copied().unwrap_or(0);
            let cb = b.distinct_counts.get(idx).copied().unwrap_or(0);
            let ord = ca.cmp(&cb);
            if spec.descending { ord.reverse() } else { ord }
        }
        DistinctTopKOrderBy::Rider(idx) => match (a.riders.get(idx), b.riders.get(idx)) {
            (Some(ra), Some(rb)) => cmp_rider_state_sql(ra, rb, spec.descending, spec.nulls_first),
            _ => Ordering::Equal,
        },
    };
    if primary != Ordering::Equal {
        return primary;
    }
    let (key_desc, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));
    a.key.cmp_key(b.key, arena, key_desc, key_nulls_first)
}

/// Heap element wrapping one [`MergedGroup<K>`] ordered so the WORST current
/// winner sits at the top of a max-[`BinaryHeap`] (`a < b` means `a` ranks
/// earlier / better in SQL output order).
struct TopKHeapEntry<'a, K: MergeGroupKey> {
    /// Candidate merged group.
    group: MergedGroup<K>,
    /// Ordering specification shared across entries in the heap.
    spec: DistinctTopKSpec,
    /// Shared byte arena for string/binary group-key tie-breaking.
    arena: &'a ByteArena,
}

impl<K: MergeGroupKey> PartialEq for TopKHeapEntry<'_, K> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<K: MergeGroupKey> Eq for TopKHeapEntry<'_, K> {}

impl<K: MergeGroupKey> PartialOrd for TopKHeapEntry<'_, K> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: MergeGroupKey> Ord for TopKHeapEntry<'_, K> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_merged_group(&self.group, &other.group, self.spec, self.arena)
    }
}

/// Bounded Top-K max-heap retaining at most `spec.keep_count()` (`limit + offset`)
/// winning [`MergedGroup<K>`]s while tracking exact retained heap bytes in `O(1)`.
pub(crate) struct BoundedTopKHeap<'a, K: MergeGroupKey> {
    /// Ordering specification (`limit`, `offset`, primary key, tie-break).
    spec: DistinctTopKSpec,
    /// Maximum number of winning groups retained (`limit + offset`).
    keep: usize,
    /// Shared byte arena for string/binary group-key tie-breaking.
    arena: &'a ByteArena,
    /// Max-heap whose top is the worst retained winner.
    heap: BinaryHeap<TopKHeapEntry<'a, K>>,
    /// Running sum of `MergedGroup::allocated_bytes` for all entries in `heap`.
    group_bytes: usize,
}

impl<'a, K: MergeGroupKey> BoundedTopKHeap<'a, K> {
    /// Estimates upfront heap container bytes required by [`Self::new`] so
    /// callers can pre-admit the container allocation BEFORE constructing the
    /// heap.
    #[inline]
    #[must_use]
    pub(crate) fn initial_container_bytes(spec: DistinctTopKSpec) -> usize {
        spec.keep_count()
            .min(4_096)
            .saturating_mul(size_of::<TopKHeapEntry<'a, K>>())
    }

    /// Creates an empty [`BoundedTopKHeap`] bounded to `spec.keep_count()`.
    #[must_use]
    pub(crate) fn new(spec: DistinctTopKSpec, arena: &'a ByteArena) -> Self {
        let keep = spec.keep_count();
        Self {
            spec,
            keep,
            arena,
            heap: BinaryHeap::with_capacity(keep.min(4_096)),
            group_bytes: 0,
        }
    }

    /// Offers `group` to this bounded heap, strictly pre-admitting any heap
    /// container growth (including growth past 4,096 entries) and retained
    /// group payload delta against `tracked` BEFORE mutating `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the heap
    /// container or retained group exceeds the query memory pool.
    #[inline]
    pub(crate) fn try_offer(
        &mut self,
        group: MergedGroup<K>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.keep == 0 {
            return Ok(());
        }
        if self.heap.len() < self.keep {
            let new_group_bytes = group.allocated_bytes();
            let extra_container = if self.heap.len() == self.heap.capacity() {
                let next_cap = self.heap.capacity().saturating_mul(2).max(4);
                next_cap
                    .saturating_sub(self.heap.capacity())
                    .saturating_mul(size_of::<TopKHeapEntry<'a, K>>())
            } else {
                0
            };
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(extra_container)
                    .saturating_add(new_group_bytes),
            )?;
            self.group_bytes = self.group_bytes.saturating_add(new_group_bytes);
            self.heap.push(TopKHeapEntry {
                group,
                spec: self.spec,
                arena: self.arena,
            });
            return Ok(());
        }
        let cur_alloc = self.allocated_bytes();
        if let Some(mut worst) = self.heap.peek_mut()
            && cmp_merged_group(&group, &worst.group, self.spec, self.arena) == Ordering::Less
        {
            let old_bytes = worst.group.allocated_bytes();
            let new_bytes = group.allocated_bytes();
            if new_bytes > old_bytes {
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(cur_alloc)
                        .saturating_add(new_bytes - old_bytes),
                )?;
            }
            self.group_bytes = self
                .group_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            worst.group = group;
        }
        Ok(())
    }

    /// Offers every group in `groups` into this bounded heap, strictly
    /// pre-admitting growth against `tracked` and polling `cancel` every
    /// 4,096 groups.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(crate) fn try_offer_all(
        &mut self,
        groups: impl IntoIterator<Item = MergedGroup<K>>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        for (i, g) in groups.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            self.try_offer(g, tracked, base_bytes)?;
        }
        Ok(())
    }

    /// Estimates heap bytes currently retained by this bounded Top-K heap.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.group_bytes.saturating_add(
            self.heap
                .capacity()
                .saturating_mul(size_of::<TopKHeapEntry<'a, K>>()),
        )
    }

    /// Consumes this heap and returns all retained `<= limit + offset` groups
    /// in exact SQL output order, polling `cancel` every 4,096 pops and swaps.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    pub(crate) fn try_into_sorted_groups(
        mut self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        let mut out = Vec::with_capacity(self.heap.len());
        let mut i = 0usize;
        while let Some(entry) = self.heap.pop() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            out.push(entry.group);
            i += 1;
        }
        // `BinaryHeap` pops worst-to-best; reverse in-place with bounded
        // cancellation polling into exact SQL output order.
        let len = out.len();
        let half = len / 2;
        for s in 0..half {
            if s.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            out.swap(s, len - 1 - s);
        }
        Ok(out)
    }

    /// Consumes this heap, sorts retained winners into exact SQL output order
    /// while polling `cancel` every 4,096 extractions, skips `spec.offset`, and
    /// returns at most `spec.limit` winning groups.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    pub(crate) fn try_into_final_groups(
        self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<MergedGroup<K>>> {
        let offset = self.spec.offset;
        let limit = self.spec.limit;
        let sorted = self.try_into_sorted_groups(cancel)?;
        let out_len = sorted.len().saturating_sub(offset).min(limit);
        let mut out = Vec::with_capacity(out_len);
        let end = offset.saturating_add(limit);
        for (i, g) in sorted.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            if i >= offset && i < end {
                out.push(g);
            }
        }
        Ok(out)
    }
}

/// Shared immutable context for merging one radix partition.
pub(crate) struct PartitionMergeContext<'a> {
    /// Ordinary rider aggregate kinds.
    pub(crate) rider_kinds: &'a [RiderKind],
    /// Number of `COUNT(DISTINCT)` aggregates.
    pub(crate) num_distincts: usize,
    /// Output emission mode (`Single`, `Partial`, or `Final`).
    pub(crate) mode: AggregateOutputMode,
    /// Shared byte arena backing string/binary keys and distinct values.
    pub(crate) arena: &'a ByteArena,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Query-owned DataFusion memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Optional ingest reservation pool drained as chunks are consumed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
    /// Maximum worker threads permitted for parallel large-bucket dedup /
    /// sub-bucket merging (`1` disables nested thread fanout).
    pub(crate) max_dedup_threads: usize,
    /// Optional query cancellation token checked across merge and dedup granules.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Optional Top-K ordering contract applied during `Single`/`Final` merge
    /// so each completed sub-bucket/partition retains at most `limit + offset`
    /// winning groups. Ignored in `Partial` mode.
    pub(crate) top_k: Option<DistinctTopKSpec>,
}

/// Merges one radix partition's rider chunks and co-routed `COUNT(DISTINCT)`
/// pair chunks using [`MERGE_DIRECT_THRESHOLD`] to choose between direct
/// probing and L2-resident radix sub-bucketing.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
pub(crate) fn merge_partition<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
) -> DataFusionResult<MergedPartition<K>> {
    merge_partition_with_threshold(rider_chunks, distinct_chunks, ctx, MERGE_DIRECT_THRESHOLD)
}

/// Merges one radix partition with an explicit `direct_threshold` so unit tests
/// can deterministically exercise the radix sub-bucket path.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
pub(crate) fn merge_partition_with_threshold<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    merge_partition_impl(
        rider_chunks,
        distinct_chunks,
        ctx,
        direct_threshold,
        DISTINCT_PARALLEL_THRESHOLD,
    )
}

/// Test-only entry point allowing unit tests to override both
/// `direct_threshold` and `parallel_threshold` so the parallel radix sub-bucket
/// merge path can be exercised deterministically without allocating 512K pairs.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
#[cfg(test)]
pub(crate) fn merge_partition_with_thresholds<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
    parallel_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    merge_partition_impl(
        rider_chunks,
        distinct_chunks,
        ctx,
        direct_threshold,
        parallel_threshold,
    )
}

/// Shared partition merge implementation parameterized by `direct_threshold`
/// and `parallel_threshold`.
///
/// # Errors
///
/// Returns [`datafusion::error::DataFusionError::ResourcesExhausted`] if any
/// table, scatter bucket, or dedup allocation exceeds `ctx.memory_pool`.
fn merge_partition_impl<K: MergeGroupKey>(
    rider_chunks: Vec<RiderChunk<K>>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    direct_threshold: usize,
    parallel_threshold: usize,
) -> DataFusionResult<MergedPartition<K>> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_rows: usize = rider_chunks.iter().map(RiderChunk::len).sum();
    let total_pairs: usize = distinct_chunks.iter().map(|(_, c)| c.total_pairs()).sum();
    let mut tracked = TrackedReservation::new("FusedDistinct::merge_partition", ctx.memory_pool);
    if total_rows == 0 && total_pairs == 0 {
        return Ok(MergedPartition {
            groups: Vec::new(),
            reservations: vec![tracked],
            #[cfg(test)]
            split_diag: MergeSplitDiagnostics::default(),
        });
    }

    let collect_values = ctx.mode.is_partial();
    let effective_top_k = if collect_values { None } else { ctx.top_k };
    if let Some(tk) = effective_top_k
        && tk.limit == 0
    {
        // Drain ingest reservations for skipped chunks and return empty.
        let freed: usize = rider_chunks
            .iter()
            .map(RiderChunk::allocated_bytes)
            .sum::<usize>()
            .saturating_add(
                distinct_chunks
                    .iter()
                    .map(|(_, c)| c.allocated_bytes())
                    .sum(),
            );
        drop(rider_chunks);
        drop(distinct_chunks);
        if let Some(ingest) = ctx.ingest_res {
            ingest.release(freed);
        }
        return Ok(MergedPartition {
            groups: Vec::new(),
            reservations: vec![tracked],
            #[cfg(test)]
            split_diag: MergeSplitDiagnostics::default(),
        });
    }

    if total_rows.max(total_pairs) <= direct_threshold {
        let init_cap = total_rows.max(total_pairs).min(16_384);
        let est_bytes = MergeTable::<K>::estimate_capacity_bytes(
            init_cap,
            ctx.rider_kinds.len(),
            ctx.num_distincts,
            collect_values,
        );
        tracked.sync_exact(est_bytes)?;

        let mut table =
            MergeTable::with_capacity(init_cap, ctx.rider_kinds, ctx.num_distincts, collect_values);
        let mut prev_alloc = table.allocated_bytes();
        tracked.sync_exact(prev_alloc)?;

        for chunk in rider_chunks {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let freed = chunk.allocated_bytes();
            table.merge_rider_chunk(&chunk, ctx, &mut tracked, 0, &mut prev_alloc)?;
            drop(chunk);
            if let Some(ingest) = ctx.ingest_res {
                ingest.release(freed);
            }
        }

        apply_distinct_chunks(&mut table, distinct_chunks, ctx, &mut tracked, 0)?;
        #[cfg(test)]
        let direct_diag = MergeSplitDiagnostics {
            radix_splits: 0,
            max_split_depth: 0,
            max_leaf_table_cap: table.keys_capacity(),
            used_parallel: false,
            min_leaf_base_bytes: None,
        };
        let out = table.try_drain_groups(&mut tracked, 0, ctx.cancel)?;
        drop(table);
        let final_groups = if let Some(tk) = effective_top_k {
            let out_bytes = merged_groups_bytes(&out);
            tracked.try_grow_to(
                out_bytes.saturating_add(BoundedTopKHeap::<K>::initial_container_bytes(tk)),
            )?;
            let mut heap = BoundedTopKHeap::new(tk, ctx.arena);
            heap.try_offer_all(out, &mut tracked, out_bytes, ctx.cancel)?;
            heap.try_into_sorted_groups(ctx.cancel)?
        } else {
            out
        };
        tracked.sync_exact(merged_groups_bytes(&final_groups))?;
        return Ok(MergedPartition {
            groups: final_groups,
            reservations: vec![tracked],
            #[cfg(test)]
            split_diag: direct_diag,
        });
    }

    // High-cardinality path: scatter rider rows and co-routed distinct pairs
    // into L2-resident radix sub-buckets by the next group-hash bits.
    let num_buckets = if ctx.rider_kinds.len() <= 2 {
        MERGE_SUB_BUCKETS_NARROW
    } else {
        MERGE_SUB_BUCKETS_WIDE
    };
    let spec = RadixSplitSpec {
        num_buckets,
        shift: MERGE_RADIX_SHIFT,
    };
    let mut accounting = ScatterAccounting {
        tracked: &mut tracked,
        base_bytes: 0,
        ingest_res: ctx.ingest_res,
    };
    let mut buckets = scatter_partition_into_buckets(
        rider_chunks,
        distinct_chunks,
        ctx.rider_kinds.len(),
        spec,
        ctx.arena,
        ctx.hasher,
        &mut accounting,
        ctx.cancel,
    )?;

    let mut remaining_bucket_bytes: usize = buckets
        .iter()
        .map(radix::RadixBucket::allocated_bytes)
        .sum();
    tracked.sync_exact(remaining_bucket_bytes)?;

    let next_split_cfg = RecursiveSplitConfig {
        direct_threshold,
        num_buckets,
        shift: MERGE_RADIX_SHIFT.saturating_add(num_buckets.trailing_zeros()),
        depth: 1,
    };
    #[cfg(test)]
    let mut split_diag = MergeSplitDiagnostics {
        radix_splits: 1,
        max_split_depth: 1,
        max_leaf_table_cap: 0,
        used_parallel: false,
        min_leaf_base_bytes: None,
    };

    if buckets.len() > 1
        && ctx.max_dedup_threads > 1
        && total_rows.saturating_add(total_pairs) >= parallel_threshold
    {
        #[cfg(test)]
        {
            split_diag.used_parallel = true;
        }
        let num_threads = ctx.max_dedup_threads.min(buckets.len());
        let bucket_slots: Vec<Mutex<Option<radix::RadixBucket<K>>>> =
            buckets.into_iter().map(|b| Mutex::new(Some(b))).collect();
        let sb_tracked = Mutex::new((tracked, remaining_bucket_bytes));
        let next_idx = AtomicUsize::new(0);
        // Child token cancels sibling sub-bucket threads immediately on first error.
        let local_cancel = match ctx.cancel {
            Some(parent) => parent.child_token(),
            None => CancellationToken::new(),
        };
        // Scattered buckets are owned by `sb_tracked`, never `ctx.ingest_res`
        // (which already released the original ingest chunks during scatter).
        let sub_ctx = PartitionMergeContext {
            rider_kinds: ctx.rider_kinds,
            num_distincts: ctx.num_distincts,
            mode: ctx.mode,
            arena: ctx.arena,
            hasher: ctx.hasher,
            memory_pool: ctx.memory_pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: Some(&local_cancel),
            top_k: effective_top_k,
        };
        let worker_results: Vec<DataFusionResult<ParallelSubBucketOut<K>>> =
            std::thread::scope(|s| {
                let handles: Vec<_> = (0..num_threads)
                    .map(|w_idx| {
                        let bucket_slots = &bucket_slots;
                        let sb_tracked = &sb_tracked;
                        let next_idx = &next_idx;
                        let sub_ctx = &sub_ctx;
                        let local_cancel = &local_cancel;
                        s.spawn(move || {
                            let res = (|| -> DataFusionResult<ParallelSubBucketOut<K>> {
                                let mut w_tracked = TrackedReservation::new(
                                    format!("FusedDistinct::merge_sub_bucket[{w_idx}]"),
                                    sub_ctx.memory_pool,
                                );
                                let mut table = MergeTable::new(
                                    sub_ctx.rider_kinds,
                                    sub_ctx.num_distincts,
                                    collect_values,
                                );
                                let mut local_heap = match effective_top_k {
                                    Some(tk) => {
                                        w_tracked.try_grow_to(
                                            BoundedTopKHeap::<K>::initial_container_bytes(tk),
                                        )?;
                                        Some(BoundedTopKHeap::new(tk, sub_ctx.arena))
                                    }
                                    None => None,
                                };
                                let mut local_groups = Vec::new();
                                let mut local_groups_bytes = local_heap
                                    .as_ref()
                                    .map_or(0, BoundedTopKHeap::allocated_bytes);
                                #[cfg(test)]
                                let mut w_diag = MergeSplitDiagnostics::default();
                                loop {
                                    if sub_ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                                        return Err(DataFusionError::Execution(
                                            "query cancelled".to_owned(),
                                        ));
                                    }
                                    let idx = next_idx.fetch_add(1, AtomicOrdering::Relaxed);
                                    if idx >= bucket_slots.len() {
                                        break;
                                    }
                                    let bucket_opt = {
                                        let mut guard = bucket_slots[idx].lock().map_err(|_| {
                                            DataFusionError::Execution(
                                                "merge sub-bucket lock poisoned".to_owned(),
                                            )
                                        })?;
                                        guard.take()
                                    };
                                    let Some(bucket) = bucket_opt else {
                                        continue;
                                    };
                                    let bucket_bytes = bucket.allocated_bytes();
                                    if bucket.is_empty() {
                                        drop(bucket);
                                    } else {
                                        let mut sink = BucketMergeSink {
                                            table: &mut table,
                                            heap: local_heap.as_mut(),
                                            groups: &mut local_groups,
                                            groups_bytes: &mut local_groups_bytes,
                                            tracked: &mut w_tracked,
                                            #[cfg(test)]
                                            split_diag: &mut w_diag,
                                        };
                                        merge_radix_bucket_recursive(
                                            bucket,
                                            sub_ctx,
                                            next_split_cfg,
                                            0,
                                            &mut sink,
                                        )?;
                                    }
                                    if bucket_bytes > 0 {
                                        let mut guard = sb_tracked.lock().map_err(|_| {
                                            DataFusionError::Execution(
                                                "merge sub-bucket reservation lock poisoned"
                                                    .to_owned(),
                                            )
                                        })?;
                                        guard.1 = guard.1.saturating_sub(bucket_bytes);
                                        let rem = guard.1;
                                        guard.0.sync(rem)?;
                                    }
                                }
                                drop(table);
                                if let Some(heap) = local_heap {
                                    local_groups = heap.try_into_sorted_groups(sub_ctx.cancel)?;
                                }
                                w_tracked.sync_exact(merged_groups_bytes(&local_groups))?;
                                #[cfg(test)]
                                {
                                    Ok((local_groups, w_tracked, w_diag))
                                }
                                #[cfg(not(test))]
                                {
                                    Ok((local_groups, w_tracked))
                                }
                            })();
                            if res.is_err() {
                                local_cancel.cancel();
                            }
                            res
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join().map_err(|_| {
                            DataFusionError::Execution(
                                "merge sub-bucket worker panicked".to_owned(),
                            )
                        })?
                    })
                    .collect()
            });

        let (mut tracked, _) = sb_tracked.into_inner().map_err(|_| {
            DataFusionError::Execution("merge sub-bucket reservation lock poisoned".to_owned())
        })?;
        tracked.sync_exact(0)?;

        let mut completed = Vec::with_capacity(worker_results.len());
        let mut first_err: Option<DataFusionError> = None;
        let parent_cancelled = ctx.cancel.is_some_and(CancellationToken::is_cancelled);
        for res in worker_results {
            match res {
                Ok(out) => {
                    #[cfg(test)]
                    {
                        let (groups, w_res, w_diag) = out;
                        split_diag.merge_from(w_diag);
                        completed.push((groups, w_res));
                    }
                    #[cfg(not(test))]
                    {
                        completed.push(out);
                    }
                }
                Err(err) => {
                    // Prefer the root-cause error (e.g. `ResourcesExhausted`)
                    // over a sibling worker's synthetic `"query cancelled"`
                    // triggered by `local_cancel.cancel()`.
                    let is_synthetic_cancel = !parent_cancelled
                        && matches!(&err, DataFusionError::Execution(msg) if msg == "query cancelled");
                    let prev_is_synthetic_cancel = !parent_cancelled
                        && matches!(
                            &first_err,
                            Some(DataFusionError::Execution(msg)) if msg == "query cancelled"
                        );
                    if first_err.is_none() || (!is_synthetic_cancel && prev_is_synthetic_cancel) {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }

        if let Some(tk) = effective_top_k {
            tracked.try_grow_to(BoundedTopKHeap::<K>::initial_container_bytes(tk))?;
            let mut merged_heap = BoundedTopKHeap::new(tk, ctx.arena);
            let mut worker_reservations = Vec::with_capacity(completed.len());
            for (groups, w_res) in completed {
                merged_heap.try_offer_all(groups, &mut tracked, 0, ctx.cancel)?;
                if w_res.reserved_bytes() > 0 {
                    worker_reservations.push(w_res);
                }
            }
            let out_groups = merged_heap.try_into_sorted_groups(ctx.cancel)?;
            tracked.sync_exact(merged_groups_bytes(&out_groups))?;
            drop(worker_reservations);
            return Ok(MergedPartition {
                groups: out_groups,
                reservations: vec![tracked],
                #[cfg(test)]
                split_diag,
            });
        }

        let total_groups: usize = completed.iter().map(|(g, _)| g.len()).sum();
        tracked.try_grow_to(total_groups.saturating_mul(size_of::<MergedGroup<K>>()))?;
        let mut all_groups = Vec::with_capacity(total_groups);
        let mut worker_reservations = Vec::with_capacity(completed.len().saturating_add(1));
        for (groups, mut w_res) in completed {
            let dropped_spine = groups
                .capacity()
                .saturating_mul(size_of::<MergedGroup<K>>());
            all_groups.extend(groups);
            w_res.sync_exact(w_res.reserved_bytes().saturating_sub(dropped_spine))?;
            if w_res.reserved_bytes() > 0 {
                worker_reservations.push(w_res);
            }
        }
        tracked.sync_exact(
            all_groups
                .capacity()
                .saturating_mul(size_of::<MergedGroup<K>>()),
        )?;
        if tracked.reserved_bytes() > 0 {
            worker_reservations.push(tracked);
        }
        return Ok(MergedPartition {
            groups: all_groups,
            reservations: worker_reservations,
            #[cfg(test)]
            split_diag,
        });
    }

    // Scattered buckets are charged to `tracked` via `remaining_bucket_bytes`,
    // never `ctx.ingest_res` (whose original ingest chunks were already released
    // during `scatter_partition_into_buckets`).
    let scattered_ctx = PartitionMergeContext {
        rider_kinds: ctx.rider_kinds,
        num_distincts: ctx.num_distincts,
        mode: ctx.mode,
        arena: ctx.arena,
        hasher: ctx.hasher,
        memory_pool: ctx.memory_pool,
        ingest_res: None,
        max_dedup_threads: ctx.max_dedup_threads,
        cancel: ctx.cancel,
        top_k: effective_top_k,
    };

    let mut table = MergeTable::new(ctx.rider_kinds, ctx.num_distincts, collect_values);
    let mut serial_heap = match effective_top_k {
        Some(tk) => {
            tracked.try_grow_to(
                remaining_bucket_bytes
                    .saturating_add(BoundedTopKHeap::<K>::initial_container_bytes(tk)),
            )?;
            Some(BoundedTopKHeap::new(tk, ctx.arena))
        }
        None => None,
    };
    let mut all_groups = Vec::new();
    let mut all_groups_bytes = serial_heap
        .as_ref()
        .map_or(0, BoundedTopKHeap::allocated_bytes);
    for bucket in buckets.drain(..) {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let bucket_bytes = bucket.allocated_bytes();
        if bucket.is_empty() {
            drop(bucket);
            remaining_bucket_bytes = remaining_bucket_bytes.saturating_sub(bucket_bytes);
            tracked.sync(
                remaining_bucket_bytes
                    .saturating_add(all_groups_bytes)
                    .saturating_add(table.allocated_bytes()),
            )?;
            continue;
        }
        let mut sink = BucketMergeSink {
            table: &mut table,
            heap: serial_heap.as_mut(),
            groups: &mut all_groups,
            groups_bytes: &mut all_groups_bytes,
            tracked: &mut tracked,
            #[cfg(test)]
            split_diag: &mut split_diag,
        };
        merge_radix_bucket_recursive(
            bucket,
            &scattered_ctx,
            next_split_cfg,
            remaining_bucket_bytes,
            &mut sink,
        )?;
        remaining_bucket_bytes = remaining_bucket_bytes.saturating_sub(bucket_bytes);
        tracked.sync(
            remaining_bucket_bytes
                .saturating_add(all_groups_bytes)
                .saturating_add(table.allocated_bytes()),
        )?;
    }
    drop(table);
    if let Some(heap) = serial_heap {
        all_groups = heap.try_into_sorted_groups(scattered_ctx.cancel)?;
    }
    tracked.sync_exact(merged_groups_bytes(&all_groups))?;
    Ok(MergedPartition {
        groups: all_groups,
        reservations: vec![tracked],
        #[cfg(test)]
        split_diag,
    })
}

/// Output returned by one parallel sub-bucket merge worker.
#[cfg(test)]
type ParallelSubBucketOut<K> = (
    Vec<MergedGroup<K>>,
    TrackedReservation,
    MergeSplitDiagnostics,
);

/// Output returned by one parallel sub-bucket merge worker.
#[cfg(not(test))]
type ParallelSubBucketOut<K> = (Vec<MergedGroup<K>>, TrackedReservation);

/// Configuration for bounded recursive radix splitting of oversized
/// [`radix::RadixBucket`]s.
#[derive(Clone, Copy)]
struct RecursiveSplitConfig {
    /// Maximum `rows.max(pairs)` allowed in one leaf [`MergeTable`].
    direct_threshold: usize,
    /// Power-of-two sub-bucket fanout per split level.
    num_buckets: usize,
    /// Next hash bit-slice right-shift to apply when splitting an oversized bucket.
    shift: u32,
    /// Current recursion depth (`1` for level-1 sub-buckets).
    depth: u8,
}

/// Mutable merge sink threaded through [`merge_radix_bucket_recursive`] so
/// parallel and serial sub-bucket loops share one bounded merge implementation.
struct BucketMergeSink<'a, 'arena, K: MergeGroupKey> {
    /// Reusable leaf merge table.
    table: &'a mut MergeTable<K>,
    /// Optional bounded Top-K heap retaining `<= limit + offset` winners.
    heap: Option<&'a mut BoundedTopKHeap<'arena, K>>,
    /// Unbounded group accumulator used when `heap` is `None`.
    groups: &'a mut Vec<MergedGroup<K>>,
    /// Running heap byte total for `heap` (if `Some`) or `groups` (if `None`).
    groups_bytes: &'a mut usize,
    /// Live query-pool reservation governing `table`, `heap`/`groups`, and any
    /// recursively split child buckets.
    tracked: &'a mut TrackedReservation,
    /// Test-only split diagnostics accumulated across recursive splits and leaf
    /// merges.
    #[cfg(test)]
    split_diag: &'a mut MergeSplitDiagnostics,
}

/// Merges one [`radix::RadixBucket`] into `sink`, recursively splitting
/// oversized buckets (`rows.max(pairs) > split_cfg.direct_threshold`) along
/// subsequent hash bit-slices up to [`MAX_RADIX_SPLIT_DEPTH`] so high-distinct-
/// pair or skewed inputs cannot bypass the bounded [`MergeTable`] split guard.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if any table, scatter
/// bucket, or dedup allocation exceeds `ctx.memory_pool`, or
/// [`DataFusionError::Execution`] on cancellation.
fn merge_radix_bucket_recursive<'arena, K: MergeGroupKey>(
    bucket: radix::RadixBucket<K>,
    ctx: &PartitionMergeContext<'arena>,
    split_cfg: RecursiveSplitConfig,
    outer_base_bytes: usize,
    sink: &mut BucketMergeSink<'_, 'arena, K>,
) -> DataFusionResult<()> {
    let bucket_pairs: usize = bucket.distinct.iter().map(|(_, _, p)| *p).sum();
    let bucket_work = bucket.riders.len().max(bucket_pairs);
    let fanout_bits = split_cfg.num_buckets.trailing_zeros();

    if bucket_work > split_cfg.direct_threshold
        && split_cfg.depth < MAX_RADIX_SPLIT_DEPTH
        && split_cfg.shift.saturating_add(fanout_bits) <= MAX_RADIX_HASH_BIT_END
    {
        let rider_chunks = if bucket.riders.is_empty() {
            Vec::new()
        } else {
            vec![bucket.riders]
        };
        let distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)> = bucket
            .distinct
            .into_iter()
            .map(|(agg_idx, chunks, _)| (agg_idx, chunks))
            .collect();
        let child_spec = RadixSplitSpec {
            num_buckets: split_cfg.num_buckets,
            shift: split_cfg.shift,
        };
        let scatter_base = outer_base_bytes
            .saturating_add(*sink.groups_bytes)
            .saturating_add(sink.table.allocated_bytes());
        let mut accounting = ScatterAccounting {
            tracked: sink.tracked,
            base_bytes: scatter_base,
            ingest_res: None,
        };
        let mut child_buckets = scatter_partition_into_buckets(
            rider_chunks,
            distinct_chunks,
            ctx.rider_kinds.len(),
            child_spec,
            ctx.arena,
            ctx.hasher,
            &mut accounting,
            ctx.cancel,
        )?;
        let mut child_remaining_bytes: usize = child_buckets
            .iter()
            .map(radix::RadixBucket::allocated_bytes)
            .sum();
        let next_cfg = RecursiveSplitConfig {
            direct_threshold: split_cfg.direct_threshold,
            num_buckets: split_cfg.num_buckets,
            shift: split_cfg.shift.saturating_add(fanout_bits),
            depth: split_cfg.depth.saturating_add(1),
        };
        #[cfg(test)]
        {
            sink.split_diag.radix_splits = sink.split_diag.radix_splits.saturating_add(1);
            sink.split_diag.max_split_depth = sink.split_diag.max_split_depth.max(next_cfg.depth);
        }
        for child in child_buckets.drain(..) {
            if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let child_bytes = child.allocated_bytes();
            if child.is_empty() {
                drop(child);
                child_remaining_bytes = child_remaining_bytes.saturating_sub(child_bytes);
                continue;
            }
            merge_radix_bucket_recursive(
                child,
                ctx,
                next_cfg,
                outer_base_bytes.saturating_add(child_remaining_bytes),
                sink,
            )?;
            child_remaining_bytes = child_remaining_bytes.saturating_sub(child_bytes);
            sink.tracked.sync(
                outer_base_bytes
                    .saturating_add(child_remaining_bytes)
                    .saturating_add(*sink.groups_bytes)
                    .saturating_add(sink.table.allocated_bytes()),
            )?;
        }
        return Ok(());
    }

    sink.table.clear();
    let mut prev_alloc = sink.table.allocated_bytes();
    let base_bytes = outer_base_bytes.saturating_add(*sink.groups_bytes);
    sink.tracked.sync(base_bytes.saturating_add(prev_alloc))?;

    sink.table.merge_rider_chunk(
        &bucket.riders,
        ctx,
        sink.tracked,
        base_bytes,
        &mut prev_alloc,
    )?;
    let bucket_distincts: Vec<(usize, DistinctPartitionChunks<K>)> = bucket
        .distinct
        .into_iter()
        .map(|(agg_idx, chunks, _)| (agg_idx, chunks))
        .collect();
    apply_distinct_chunks(sink.table, bucket_distincts, ctx, sink.tracked, base_bytes)?;
    #[cfg(test)]
    {
        sink.split_diag.max_leaf_table_cap = sink
            .split_diag
            .max_leaf_table_cap
            .max(sink.table.keys_capacity());
        sink.split_diag.min_leaf_base_bytes = Some(
            sink.split_diag
                .min_leaf_base_bytes
                .map_or(base_bytes, |prev| prev.min(base_bytes)),
        );
    }
    let drained = sink
        .table
        .try_drain_groups(sink.tracked, base_bytes, ctx.cancel)?;
    if let Some(heap) = sink.heap.as_deref_mut() {
        let drained_bytes = merged_groups_bytes(&drained);
        let base = outer_base_bytes
            .saturating_add(drained_bytes)
            .saturating_add(sink.table.allocated_bytes());
        heap.try_offer_all(drained, sink.tracked, base, ctx.cancel)?;
        *sink.groups_bytes = heap.allocated_bytes();
    } else {
        let drained_items_bytes: usize = drained.iter().map(MergedGroup::allocated_bytes).sum();
        let drained_spine_bytes = drained
            .capacity()
            .saturating_mul(size_of::<MergedGroup<K>>());
        let drained_inner_bytes = drained_items_bytes
            .saturating_sub(drained.len().saturating_mul(size_of::<MergedGroup<K>>()));
        let spine_growth = vec_growth_bytes_for(sink.groups, drained.len());
        if spine_growth > 0 {
            sink.tracked.try_grow_to(
                outer_base_bytes
                    .saturating_add(*sink.groups_bytes)
                    .saturating_add(sink.table.allocated_bytes())
                    .saturating_add(drained_inner_bytes)
                    .saturating_add(drained_spine_bytes)
                    .saturating_add(spine_growth),
            )?;
        }
        let cap_before = sink.groups.capacity();
        sink.groups.extend(drained);
        let cap_delta = sink.groups.capacity().saturating_sub(cap_before);
        *sink.groups_bytes = sink
            .groups_bytes
            .saturating_add(drained_inner_bytes)
            .saturating_add(cap_delta.saturating_mul(size_of::<MergedGroup<K>>()));
    }
    Ok(())
}

/// Deduplicates each distinct aggregate's chunks and records either exact counts
/// (`Single`/`Final`) or unique values (`Partial`) into `table`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or
/// [`DataFusionError::ResourcesExhausted`] if table or dedup memory exceeds
/// `ctx.memory_pool`.
fn apply_distinct_chunks<K: MergeGroupKey>(
    table: &mut MergeTable<K>,
    distinct_chunks: Vec<(usize, DistinctPartitionChunks<K>)>,
    ctx: &PartitionMergeContext<'_>,
    tracked: &mut TrackedReservation,
    base_bytes: usize,
) -> DataFusionResult<()> {
    let dedup_ctx = DedupContext {
        arena: ctx.arena,
        hasher: ctx.hasher,
        memory_pool: ctx.memory_pool,
        ingest_res: ctx.ingest_res,
        max_dedup_threads: ctx.max_dedup_threads,
        cancel: ctx.cancel,
        #[cfg(test)]
        workers_probe: None,
    };
    for (distinct_idx, chunks) in distinct_chunks {
        if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if ctx.mode.is_partial() {
            chunks.dedup_values(&dedup_ctx, |group_key, val| {
                let h = group_key.hash_key(ctx.arena, ctx.hasher);
                let (slot, _) = table.try_probe_or_insert(
                    group_key,
                    h,
                    ctx.rider_kinds,
                    ctx.arena,
                    ctx.hasher,
                    tracked,
                    base_bytes,
                )?;
                table.try_add_distinct_value(slot, distinct_idx, val, tracked, base_bytes)
            })?;
        } else {
            chunks.dedup_counts(&dedup_ctx, |group_key, delta| {
                let h = group_key.hash_key(ctx.arena, ctx.hasher);
                let (slot, _) = table.try_probe_or_insert(
                    group_key,
                    h,
                    ctx.rider_kinds,
                    ctx.arena,
                    ctx.hasher,
                    tracked,
                    base_bytes,
                )?;
                table.add_distinct_count(slot, distinct_idx, delta);
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use datafusion::common::hash_utils::LocalByteHasher;
    use datafusion::error::DataFusionError;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

    use crate::oracle::fused::distinct::{
        DistinctPartitionChunks, DistinctSwwcStage, DistinctWorkerStream,
    };
    use crate::oracle::fused::spec::AggregateOutputMode;

    use super::{
        BYTE_HASHER_SEED, ByteArena, Int64GroupKey, MergeGroupKey, PartitionMergeContext,
        TrackedReservation, merge_partition_with_threshold, merge_partition_with_thresholds,
    };

    /// Proves [`TrackedReservation::sync`] admits any positive growth delta
    /// immediately (never deferring sub-1 MiB growth) and rejects growth beyond
    /// a tight pool limit right away.
    #[test]
    fn tracked_reservation_sync_admits_positive_growth_immediately() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512));
        let mut res = TrackedReservation::new("test_sync_immediate", &pool);

        res.sync(64).expect("initial 64 B fits");
        assert_eq!(res.reserved_bytes(), 64);
        assert_eq!(pool.reserved(), 64);

        // Positive delta of 64 B (< MEMORY_SYNC_GRANULARITY = 1 MiB) must be
        // admitted immediately, never deferred.
        res.sync(128).expect("128 B fits");
        assert_eq!(res.reserved_bytes(), 128);
        assert_eq!(pool.reserved(), 128);

        res.sync(512).expect("512 B fits");
        assert_eq!(res.reserved_bytes(), 512);
        assert_eq!(pool.reserved(), 512);

        // Growing by 1 byte past the 512 B pool must fail immediately.
        let err = res
            .sync(513)
            .expect_err("513 B must immediately fail with ResourcesExhausted");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(res.reserved_bytes(), 512);
        drop(res);
        assert_eq!(pool.reserved(), 0);
    }

    /// Proves `merge_partition_with_threshold` checks `total_rows.max(total_pairs)`
    /// (so rider-less high-distinct-pair inputs with `total_rows == 0` cannot
    /// bypass the split guard) and recursively splits oversized sub-buckets
    /// cleanly while settling all reservations to 0.
    #[test]
    fn high_distinct_pairs_with_zero_rider_rows_triggers_recursive_radix_split() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // Build one partition's distinct stream with ZERO rider rows and
        // 4,096 distinct pairs across 256 groups (16 unique values per group).
        // With `direct_threshold = 32` and 64 sub-buckets (~64 pairs/bucket),
        // BOTH the initial partition AND level-1 sub-buckets exceed the
        // threshold, exercising recursive radix splitting.
        let mut stream: DistinctWorkerStream<Int64GroupKey, i64> = DistinctWorkerStream::new(false);
        let mut stage = DistinctSwwcStage::new();
        let mut expected: HashMap<i64, u64> = HashMap::new();
        let mut group_id = 0_i64;
        let mut emitted_groups = 0usize;
        while emitted_groups < 256 {
            let gk = Int64GroupKey(Some(group_id));
            let gh = gk.hash_key(&arena, &hasher);
            // Route all test groups into partition 0 so one partition owns all pairs.
            if gh.trailing_zeros() >= 5 {
                for v in 0..16_i64 {
                    let vh = super::mix_u64(v.cast_unsigned());
                    stage.push(gk, gh, v, vh, &arena, &mut stream);
                    // Duplicate pair to verify exact dedup across recursive splits.
                    if v % 4 == 0 {
                        stage.push(gk, gh, v, vh, &arena, &mut stream);
                    }
                }
                expected.insert(group_id, 16);
                emitted_groups += 1;
            }
            group_id += 1;
        }
        stage.flush(&mut stream);
        let mut parts = stream.finish();
        let part0 = std::mem::take(&mut parts[0]);
        assert!(!part0.is_empty());
        let distinct_chunks = vec![(0usize, DistinctPartitionChunks::I64(part0))];

        let ctx = PartitionMergeContext {
            rider_kinds: &[],
            num_distincts: 1,
            mode: AggregateOutputMode::Single,
            arena: &arena,
            hasher: &hasher,
            memory_pool: &pool,
            ingest_res: None,
            max_dedup_threads: 1,
            cancel: None,
            top_k: None,
        };

        // Zero rider rows (`rider_chunks = vec![]`), `direct_threshold = 32`.
        let merged = merge_partition_with_threshold(Vec::new(), distinct_chunks, &ctx, 32)
            .expect("recursive radix split merge must succeed");
        let diag = merged.split_diagnostics();
        assert!(
            diag.radix_splits > 1 && diag.max_split_depth >= 2,
            "expected level-1 + recursive radix split with zero rider rows, got {diag:?}"
        );
        assert!(
            diag.max_leaf_table_cap <= 32,
            "leaf MergeTable capacity must stay bounded after recursive split, got {diag:?}"
        );
        let (groups, reservations) = merged.into_parts();
        assert_eq!(groups.len(), 256);
        for g in &groups {
            let key = g.key.0.expect("non-null group key");
            assert_eq!(g.distinct_counts, vec![expected[&key]]);
        }
        drop(reservations);
        assert_eq!(pool.reserved(), 0);
    }

    /// Proves [`table_hash`] preserves full 7-bit `FlatTagTable` H2 SIMD tag
    /// entropy (`th >> 57`) and low H1 bucket-index uniformity (`th & mask`)
    /// across partition bits (`0..5`), depth-1 sub-buckets (`5..11`), and
    /// depth-2..4 recursive splits (`11..29`).
    #[test]
    fn table_hash_preserves_full_h2_entropy_and_h1_uniformity_across_radix_splits() {
        use super::{
            MAX_RADIX_HASH_BIT_END, MAX_RADIX_SPLIT_DEPTH, MERGE_RADIX_SHIFT,
            MERGE_SUB_BUCKETS_NARROW, RadixSplitSpec, table_hash,
        };

        let fanout_bits = MERGE_SUB_BUCKETS_NARROW.trailing_zeros();
        let max_used_bit = MERGE_RADIX_SHIFT + u32::from(MAX_RADIX_SPLIT_DEPTH) * fanout_bits;
        assert!(
            max_used_bit <= MAX_RADIX_HASH_BIT_END,
            "all radix split bits 0..{max_used_bit} must stay below MAX_RADIX_HASH_BIT_END={MAX_RADIX_HASH_BIT_END}"
        );

        let depth1_spec = RadixSplitSpec {
            num_buckets: MERGE_SUB_BUCKETS_NARROW,
            shift: MERGE_RADIX_SHIFT,
        };
        let depth2_spec = RadixSplitSpec {
            num_buckets: MERGE_SUB_BUCKETS_NARROW,
            shift: MERGE_RADIX_SHIFT + fanout_bits,
        };

        // Fix ingest partition + depth-1 + depth-2 sub-bucket bits, then sweep
        // H2 source bits (`33..40`) and low H1 source bits (`40..50`) and prove
        // all 128 H2 tags and all 1,024 H1 buckets are hit without perturbing
        // the partition or sub-bucket routing.
        for &(part, d1, d2) in &[(0_u64, 0_u64, 0_u64), (17, 42, 63), (31, 63, 19)] {
            let fixed_radix =
                part | (d1 << MERGE_RADIX_SHIFT) | (d2 << (MERGE_RADIX_SHIFT + fanout_bits));

            let mut seen_h2 = [false; 128];
            for h2_src in 0_u64..128 {
                let h = fixed_radix | (h2_src << 33) | (0x000A_BCDE_u64 << 40);
                assert_eq!(h & 31, part);
                assert_eq!(
                    depth1_spec.bucket_for_hash(h),
                    usize::try_from(d1).expect("d1 fits")
                );
                assert_eq!(
                    depth2_spec.bucket_for_hash(h),
                    usize::try_from(d2).expect("d2 fits")
                );
                let th = table_hash(h);
                seen_h2[usize::try_from(th >> 57).expect("h2 fits")] = true;
            }
            assert!(
                seen_h2.iter().all(|&s| s),
                "all 128 FlatTagTable H2 tags must remain reachable within (part={part}, d1={d1}, d2={d2})"
            );

            let mut seen_h1 = [false; 1_024];
            for h1_src in 0_u64..1_024 {
                let h = fixed_radix | (0x55_u64 << 33) | (h1_src << 40);
                assert_eq!(h & 31, part);
                assert_eq!(
                    depth1_spec.bucket_for_hash(h),
                    usize::try_from(d1).expect("d1 fits")
                );
                assert_eq!(
                    depth2_spec.bucket_for_hash(h),
                    usize::try_from(d2).expect("d2 fits")
                );
                let th = table_hash(h);
                seen_h1[usize::try_from(th & 1_023).expect("h1 fits")] = true;
            }
            assert!(
                seen_h1.iter().all(|&s| s),
                "all 1,024 low FlatTagTable H1 buckets must remain reachable within (part={part}, d1={d1}, d2={d2})"
            );
        }
    }

    /// Proves [`flat_tag_table_allocation_bytes`] and
    /// [`MergeTable::estimate_capacity_bytes`] match actual
    /// `FlatTagTable::<u32>::with_capacity(cap).allocation_size()` and
    /// `MergeTable::with_capacity` at power-of-two and load-factor boundaries.
    #[test]
    fn flat_tag_table_and_merge_table_capacity_estimates_match_exact_boundaries() {
        use arrow::datatypes::DataType;
        use datafusion::physical_expr_common::binary_view_map::FlatTagTable;

        use super::table::MergeTable;
        use super::{RiderKind, flat_tag_table_allocation_bytes};

        let riders = [
            RiderKind::Sum {
                input_type: DataType::Int64,
                output_type: DataType::Int64,
            },
            RiderKind::CountStar,
        ];
        for cap in [0_usize, 1, 13, 12_289, 16_384] {
            let actual_table = FlatTagTable::<u32>::with_capacity(cap).allocation_size();
            assert_eq!(
                flat_tag_table_allocation_bytes(cap),
                actual_table,
                "flat_tag_table_allocation_bytes({cap}) must match FlatTagTable::with_capacity({cap}).allocation_size()"
            );

            for collect_values in [false, true] {
                let estimated = MergeTable::<Int64GroupKey>::estimate_capacity_bytes(
                    cap,
                    riders.len(),
                    2,
                    collect_values,
                );
                let actual =
                    MergeTable::<Int64GroupKey>::with_capacity(cap, &riders, 2, collect_values)
                        .allocated_bytes();
                assert_eq!(
                    estimated, actual,
                    "MergeTable::estimate_capacity_bytes({cap}, collect_values={collect_values}) must match actual allocated_bytes"
                );
            }
        }
    }

    /// Tight-pool regression test combining recursive radix splitting
    /// (`radix_splits > 0`) with [`DistinctTopKSpec`] Top-K across both serial
    /// and parallel radix-merge paths.
    ///
    /// Verifies that leaf admission includes the live [`BoundedTopKHeap`]'s
    /// allocated bytes from the very first bucket (never initialized to `0`),
    /// returning `ResourcesExhausted` with 0 residual reservation when the pool
    /// cannot fit both the live Top-K heap and leaf merge structures.
    #[test]
    fn radix_split_with_top_k_includes_heap_bytes_in_leaf_admission_under_tight_pool() {
        use crate::oracle::fused::test_support::PeakTrackingPool;

        use super::{BoundedTopKHeap, DistinctTopKOrderBy, DistinctTopKSpec};

        let arena = ByteArena::new();
        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);

        // Build 256 groups in partition 0 with distinct counts 1..=256 so Top-K
        // order is strictly deterministic and `direct_threshold = 32` triggers
        // radix splitting (`radix_splits > 0`).
        let build_part0 = || {
            let mut stream: DistinctWorkerStream<Int64GroupKey, i64> =
                DistinctWorkerStream::new(false);
            let mut stage = DistinctSwwcStage::new();
            let mut expected: Vec<(i64, u64)> = Vec::new();
            let mut group_id = 0_i64;
            let mut emitted_groups = 0usize;
            while emitted_groups < 256 {
                let gk = Int64GroupKey(Some(group_id));
                let gh = gk.hash_key(&arena, &hasher);
                if gh.trailing_zeros() >= 5 {
                    let uniq = (emitted_groups % 32) + 1;
                    for v in 0..uniq {
                        let v_i64 = i64::try_from(v).expect("fits");
                        let vh = super::mix_u64(v_i64.cast_unsigned());
                        stage.push(gk, gh, v_i64, vh, &arena, &mut stream);
                    }
                    expected.push((group_id, u64::try_from(uniq).expect("fits")));
                    emitted_groups += 1;
                }
                group_id += 1;
            }
            stage.flush(&mut stream);
            let mut parts = stream.finish();
            let part0 = std::mem::take(&mut parts[0]);
            assert!(!part0.is_empty());
            (
                vec![(0usize, DistinctPartitionChunks::I64(part0))],
                expected,
            )
        };

        // Large-enough Top-K limit so `BoundedTopKHeap::initial_container_bytes`
        // is a meaningful fraction of the merge peak (~20+ KiB).
        let top_k = DistinctTopKSpec {
            limit: 128,
            offset: 0,
            order_by: DistinctTopKOrderBy::DistinctCount(0),
            descending: true,
            nulls_first: false,
            key_tie_break: None,
        };
        let heap_init_bytes = BoundedTopKHeap::<Int64GroupKey>::initial_container_bytes(top_k);
        assert!(
            heap_init_bytes > 0,
            "Top-K heap initial container bytes must be non-zero"
        );

        // 1. Generous pool: both serial (`max_dedup_threads = 1`) and parallel
        //    (`max_dedup_threads = 2`) radix-merge paths must trigger
        //    `radix_splits > 0`, return exact Top-K winners, and settle to 0.
        let mut serial_peak = 0usize;
        for &threads in &[1usize, 2usize] {
            let tracker = Arc::new(PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(
                64 * 1024 * 1024,
            ))));
            let pool: Arc<dyn MemoryPool> = tracker.clone();
            let (distinct_chunks, mut expected) = build_part0();
            expected.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            expected.truncate(top_k.limit);

            let ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &pool,
                ingest_res: None,
                max_dedup_threads: threads,
                cancel: None,
                top_k: Some(top_k),
            };
            let merged = merge_partition_with_thresholds(Vec::new(), distinct_chunks, &ctx, 32, 32)
                .expect("radix split + Top-K merge must succeed on generous pool");
            let diag = merged.split_diagnostics();
            assert!(
                diag.radix_splits > 0,
                "threads={threads}: expected radix_splits > 0, got {diag:?}"
            );
            assert_eq!(
                diag.used_parallel,
                threads > 1,
                "threads={threads}: expected used_parallel={}, got {diag:?}",
                threads > 1
            );
            assert!(
                diag.min_leaf_base_bytes
                    .is_some_and(|b| b >= heap_init_bytes),
                "threads={threads}: every leaf admission must include live Top-K heap bytes ({heap_init_bytes}), got {:?}",
                diag.min_leaf_base_bytes
            );
            let (groups, reservations) = merged.into_parts();
            assert_eq!(groups.len(), top_k.limit);
            let actual: Vec<(i64, u64)> = groups
                .iter()
                .map(|g| (g.key.0.expect("non-null key"), g.distinct_counts[0]))
                .collect();
            assert_eq!(actual, expected, "threads={threads}: Top-K output mismatch");
            if threads == 1 {
                serial_peak = tracker.peak_reserved();
            }
            drop(reservations);
            assert_eq!(pool.reserved(), 0);
        }

        // 2. Tight pool strictly below `serial_peak` (specifically by half of
        //    `heap_init_bytes`, so omitting the live heap from leaf admission
        //    would falsely slip under the limit): BOTH serial and parallel
        //    radix-merge paths must refuse with `ResourcesExhausted` and settle
        //    to 0.
        assert!(
            serial_peak > heap_init_bytes,
            "serial_peak ({serial_peak}) must exceed heap_init_bytes ({heap_init_bytes})"
        );
        let tight_limit = serial_peak.saturating_sub(heap_init_bytes / 2);
        for &threads in &[1usize, 2usize] {
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(tight_limit));
            let (distinct_chunks, _) = build_part0();
            let ctx = PartitionMergeContext {
                rider_kinds: &[],
                num_distincts: 1,
                mode: AggregateOutputMode::Single,
                arena: &arena,
                hasher: &hasher,
                memory_pool: &tight_pool,
                ingest_res: None,
                max_dedup_threads: threads,
                cancel: None,
                top_k: Some(top_k),
            };
            let err = merge_partition_with_thresholds(Vec::new(), distinct_chunks, &ctx, 32, 32)
                .expect_err(
                    "tight pool below heap + leaf merge peak must return ResourcesExhausted",
                );
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "threads={threads}: expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                tight_pool.reserved(),
                0,
                "threads={threads}: all reservations must settle to 0 after tight-pool OOM"
            );
        }
    }
}
