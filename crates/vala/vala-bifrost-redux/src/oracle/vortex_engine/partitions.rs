//! Typed ingest-to-merge partition chunks and stage handoff containers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::oracle::memory::{RegionDepot, oracle_region_depot, vec_growth_bytes_for};

use super::agg_state::{AccSlot, ScatterSpec, TypedScatterCol};
use super::german_str::{HashedGermanStr, SharedBorrowedDicts};
use super::key_layout::{
    CompactFixed64StrKey, FixedKeySchema, FixedPlusStrSchema, GroupKey, KeyLayout,
    RowBytesKeySchema, StrKeySchema,
};
use super::memory::IngestReservationPool;
use super::unordered_limit::LockedKeys;

/// Number of ingest L1/TLB-resident radix partitions.
pub(crate) const NUM_PARTITIONS: usize = 32;

/// Fixed block capacity for zero-realloc ingest chunked scatter buffers.
pub(crate) const SCATTER_BLOCK_CAP: usize = 8_192;

/// SWWC stack-staging burst width for narrow keys (`size_of::<K>() <= 16 B`)
/// at `<= 64` buckets: `64 × 8 × 16 B = 8 KiB` on stack.
pub(crate) const SWWC_BURST_NARROW: usize = 8;

/// SWWC stack-staging burst width for wide keys (`size_of::<K>() > 16 B`, e.g.
/// `(u128, HashedGermanStr)`) at `<= 64` buckets: `64 × 4 × 32 B = 8 KiB` on stack.
pub(crate) const SWWC_BURST_WIDE: usize = 4;

/// Maximum 1-pass radix sub-bucket fanout, strictly within L1 DTLB capacity
/// (64 entries) and supported by 8/4-burst stack-allocated SWWC staging.
pub(crate) const SWWC_MAX_BUCKETS: usize = 64;

/// Power-of-two radix bit-slice specification shared by merge sub-bucketing
/// and `COUNT(DISTINCT)` repartitioning across `vortex_engine` and `fused`.
#[derive(Clone, Copy, Debug)]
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

/// Shared stack-staged software write-combining (SWWC) scatter loop over
/// `keys` with concrete aligned payload `P` (e.g. `u16` for RLE run lengths,
/// `usize` for row indices, or `()` for key-only scatter).
///
/// Optional `sb_indices` recording is dispatched strictly outside the row loop.
/// `check_cancel` is polled every 4,096 rows; callers using infallible error
/// type `std::convert::Infallible` with `|| Ok(())` incur zero branch overhead
/// in the inner loop.
///
/// # Errors
///
/// Propagates any error returned by `check_cancel` or `flush_bucket`.
///
/// # Panics
///
/// Panics if `keys` is empty or `spec.num_buckets > MAX_BUCKETS`.
#[inline]
pub(crate) fn scatter_swwc_staged<
    K: Copy,
    P: Copy,
    E,
    const MAX_BUCKETS: usize,
    const BURST: usize,
>(
    keys: &[K],
    spec: RadixSplitSpec,
    sb_indices: Option<&mut Vec<u8>>,
    hash_key: impl Fn(K) -> u64,
    payload_at: impl Fn(usize) -> P,
    mut check_cancel: impl FnMut() -> Result<(), E>,
    mut flush_bucket: impl FnMut(usize, &[K], &[P]) -> Result<(), E>,
) -> Result<(), E> {
    debug_assert!(!keys.is_empty());
    debug_assert!(spec.num_buckets <= MAX_BUCKETS);
    let init_k = keys[0];
    let init_p = payload_at(0);
    let mut stage_k = [[init_k; BURST]; MAX_BUCKETS];
    let mut stage_p = [[init_p; BURST]; MAX_BUCKETS];
    let mut stage_len = [0u8; MAX_BUCKETS];
    if let Some(indices) = sb_indices {
        let mask = (spec.num_buckets - 1) as u64;
        for (i, &k) in keys.iter().enumerate() {
            if i.is_multiple_of(4_096) {
                check_cancel()?;
            }
            let h = hash_key(k);
            let sb_u8 = u8::try_from((h >> spec.shift) & mask).expect("bucket fits in u8");
            indices.push(sb_u8);
            let sb = usize::from(sb_u8);
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            stage_p[sb][cur] = payload_at(i);
            if cur + 1 == BURST {
                flush_bucket(sb, &stage_k[sb], &stage_p[sb])?;
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    } else {
        for (i, &k) in keys.iter().enumerate() {
            if i.is_multiple_of(4_096) {
                check_cancel()?;
            }
            let h = hash_key(k);
            let sb = spec.bucket_for_hash(h);
            let cur = usize::from(stage_len[sb]);
            stage_k[sb][cur] = k;
            stage_p[sb][cur] = payload_at(i);
            if cur + 1 == BURST {
                flush_bucket(sb, &stage_k[sb], &stage_p[sb])?;
                stage_len[sb] = 0;
            } else {
                stage_len[sb] = u8::try_from(cur + 1).expect("burst fits in u8");
            }
        }
    }
    for (sb, &cnt) in stage_len.iter().enumerate().take(spec.num_buckets) {
        let n = usize::from(cnt);
        if n > 0 {
            flush_bucket(sb, &stage_k[sb][..n], &stage_p[sb][..n])?;
        }
    }
    Ok(())
}

/// Per-partition mutex slot for one key type `K` handed from ingest to merge.
pub(crate) type PartitionSlot<K> = Mutex<Option<PartitionInput<K>>>;

/// Pre-aggregated `(keys, accs)` chunk flushed from a worker's L2 table.
pub(crate) struct FlushedPart<K: GroupKey> {
    /// Distinct group keys in this chunk.
    pub(crate) keys: Vec<K>,
    /// Flat row-major accumulator slots (`keys.len() * num_aggs`).
    pub(crate) accs: Vec<AccSlot>,
}

impl<K: GroupKey> FlushedPart<K> {
    /// Clears buffered keys and accumulators while retaining vector capacities.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.accs.clear();
    }

    /// Estimates heap bytes retained by this flushed chunk.
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.keys.capacity() * size_of::<K>() + self.accs.capacity() * size_of::<AccSlot>()
    }
}

impl<K: GroupKey> Drop for FlushedPart<K> {
    /// Returns resident `keys` and `accs` backing buffers to
    /// [`oracle_region_depot`] for cross-query reuse.
    fn drop(&mut self) {
        let depot = oracle_region_depot();
        depot.put_vec(std::mem::take(&mut self.keys));
        depot.put_vec(std::mem::take(&mut self.accs));
    }
}

/// Estimates additional heap bytes needed by [`reserve_empty_vec_pooled`] to
/// grow `vec` to at least `min_elems` elements, accounting for
/// [`RegionDepot`] size-class rounding at or above `4 KiB` so callers can
/// pre-admit the full post-checkout capacity with zero gap.
#[inline]
#[must_use]
pub(crate) fn pooled_empty_vec_growth_bytes<T>(vec: &Vec<T>, min_elems: usize) -> usize {
    if vec.capacity() >= min_elems {
        return 0;
    }
    if vec.is_empty() {
        let target_bytes = RegionDepot::pooled_vec_capacity_bytes::<T>(min_elems);
        let cur_bytes = vec.capacity().saturating_mul(size_of::<T>());
        target_bytes.saturating_sub(cur_bytes)
    } else {
        vec_growth_bytes_for(vec, min_elems)
    }
}

/// Ensures `vec` has capacity for at least `min_elems` elements, leasing from
/// [`oracle_region_depot`] when `vec` is empty (returning any smaller previous
/// backing allocation before checkout so old and new buffers never overlap).
#[inline]
pub(crate) fn reserve_empty_vec_pooled<T: Send + 'static>(vec: &mut Vec<T>, min_elems: usize) {
    if vec.capacity() >= min_elems {
        return;
    }
    if vec.is_empty() {
        let depot = oracle_region_depot();
        let old = std::mem::take(vec);
        depot.put_vec(old);
        *vec = depot.take_vec(min_elems);
    } else {
        vec.reserve(min_elems);
    }
}

/// Raw scattered partition stream from one worker (NO 8 B hash — recomputed during merge).
pub(crate) struct PartitionScatter<K: GroupKey> {
    /// Scattered group keys.
    pub(crate) keys: Vec<K>,
    /// Optional RLE run lengths (used when `cols.is_empty()` and consecutive keys repeat).
    pub(crate) run_lens: Vec<u16>,
    /// Deduplicated native-width SoA input columns (`empty` for `COUNT(*)` / `DISTINCT`).
    pub(crate) cols: Vec<TypedScatterCol>,
}

impl<K: GroupKey> PartitionScatter<K> {
    /// Creates an empty [`PartitionScatter`] matching `spec`.
    pub(crate) fn new(spec: &ScatterSpec) -> Self {
        Self {
            keys: Vec::new(),
            run_lens: Vec::new(),
            cols: spec.new_empty_cols(),
        }
    }

    /// Estimates the exact heap bytes allocated by [`Self::with_capacity_like`]
    /// for `cap` rows, including [`RegionDepot`] size-class rounding at or above
    /// `4 KiB` and matching payload-column capacity so `roll_scatter_block`
    /// pre-admits 100% of the checked-out block with zero gap.
    #[must_use]
    pub(crate) fn estimate_capacity_bytes(template: &Self, cap: usize, with_rle: bool) -> usize {
        let key_bytes = RegionDepot::pooled_vec_capacity_bytes::<K>(cap);
        let effective_cap = key_bytes
            .checked_div(size_of::<K>())
            .map_or(cap, |n| n.max(cap));
        let run_len_bytes = if with_rle && template.cols.is_empty() {
            RegionDepot::pooled_vec_capacity_bytes::<u16>(effective_cap)
        } else {
            0
        };
        let col_bytes: usize = template
            .cols
            .iter()
            .map(|c| c.estimated_reserve_bytes(effective_cap))
            .sum();
        key_bytes
            .saturating_add(run_len_bytes)
            .saturating_add(col_bytes)
    }

    /// Creates a pre-allocated [`PartitionScatter`] with capacity at least `cap`
    /// matching `template`'s column schema (zero doubling reallocations during
    /// ingest), leasing large `keys` and `run_lens` buffers (`>= 4 KiB`) from
    /// [`oracle_region_depot`] and sizing `cols` to match `keys.capacity()`.
    ///
    /// Allocates `run_lens` only when `with_rle && template.cols.is_empty()` so
    /// inline-payload `u128` scatter blocks pay zero `run_lens` overhead.
    pub(crate) fn with_capacity_like(template: &Self, cap: usize, with_rle: bool) -> Self {
        let depot = oracle_region_depot();
        let keys: Vec<K> = depot.take_vec(cap);
        let effective_cap = keys.capacity().max(cap);
        let mut cols = Vec::with_capacity(template.cols.len());
        for col in &template.cols {
            let mut c = col.new_empty_like();
            c.reserve(effective_cap);
            cols.push(c);
        }
        Self {
            keys,
            run_lens: if with_rle && template.cols.is_empty() {
                depot.take_vec(effective_cap)
            } else {
                Vec::new()
            },
            cols,
        }
    }

    /// Clears buffered keys, run lengths, and columns while retaining capacities
    /// for cross-partition reuse during merge.
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.run_lens.clear();
        for c in &mut self.cols {
            c.clear();
        }
    }

    /// Estimates heap bytes retained by this scatter buffer.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let col_bytes: usize = self.cols.iter().map(TypedScatterCol::allocated_bytes).sum();
        self.keys.capacity() * size_of::<K>()
            + self.run_lens.capacity() * size_of::<u16>()
            + col_bytes
    }

    /// Tags all arena-backed [`super::german_str::GermanStr`]s in `keys` and
    /// `cols` with `worker_idx`.
    pub(crate) fn tag_arena_id(&mut self, worker_idx: u16) {
        for k in &mut self.keys {
            *k = k.tag_arena_id(worker_idx);
        }
        for c in &mut self.cols {
            c.tag_arena_id(worker_idx);
        }
    }
}

impl<K: GroupKey> Drop for PartitionScatter<K> {
    /// Returns resident `keys` and `run_lens` backing buffers to
    /// [`oracle_region_depot`] for cross-query reuse.
    fn drop(&mut self) {
        let depot = oracle_region_depot();
        depot.put_vec(std::mem::take(&mut self.keys));
        depot.put_vec(std::mem::take(&mut self.run_lens));
    }
}

/// All ingest chunks belonging to one partition `p ∈ 0..NUM_PARTITIONS` for key type `K`.
pub(crate) struct PartitionInput<K: GroupKey> {
    /// Pre-aggregated chunks from workers' L2 tables.
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Raw scattered chunks from workers that overflowed L2.
    pub(crate) scattered: Vec<PartitionScatter<K>>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed
    /// keys (`FixedU32`/`FixedU64`), populated only on partition `0`.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
}

impl<K: GroupKey> Default for PartitionInput<K> {
    fn default() -> Self {
        Self {
            flushed: Vec::new(),
            scattered: Vec::new(),
            null_acc: None,
        }
    }
}

/// Snapshot of resettable per-phase merge/scatter work counters covering
/// worker threads without per-row atomic contention.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MergeScatterMetricsSnapshot {
    /// Total string bytes rehashed during merge scatter or merge-table probing/rehashing.
    pub(crate) merge_string_bytes_hashed: u64,
    /// Total logical source-hash scratch bytes staged during Pass 1 of flat-slab scatter.
    pub(crate) source_hash_scratch_bytes: u64,
    /// Total calls to [`super::german_str::StrStore::eq`].
    pub(crate) str_store_eq_calls: u64,
    /// Total bytes copied into [`super::german_str::StrArena`].
    pub(crate) string_arena_bytes_copied: u64,
    /// Total input records visited during Pass 1 (histogram) of flat-slab scatter.
    pub(crate) scatter_histogram_record_visits: u64,
    /// Total input records visited during Pass 2 (copy/SWWC) of flat-slab scatter.
    pub(crate) scatter_copy_record_visits: u64,
    /// Total output records emitted into destination flat-slab / flushed buckets.
    pub(crate) scatter_output_records: u64,
    /// Total logical destination key + carried side-hash bytes written during flat-slab scatter.
    pub(crate) destination_key_and_hash_bytes: u64,
}

/// Process-wide resettable atomic counters for merge/scatter phase telemetry.
struct MergeScatterCounters {
    /// String bytes rehashed during merge scatter or merge-table probing/rehashing.
    #[cfg(test)]
    merge_string_bytes_hashed: AtomicU64,
    /// Calls to [`super::german_str::StrStore::eq`].
    #[cfg(test)]
    str_store_eq_calls: AtomicU64,
    /// Bytes copied into [`super::german_str::StrArena`].
    #[cfg(test)]
    string_arena_bytes_copied: AtomicU64,
    /// Logical source-hash scratch bytes staged during Pass 1 of flat-slab scatter.
    source_hash_scratch_bytes: AtomicU64,
    /// Input records visited during Pass 1 (histogram) of flat-slab scatter.
    scatter_histogram_record_visits: AtomicU64,
    /// Input records visited during Pass 2 (copy/SWWC) of flat-slab scatter.
    scatter_copy_record_visits: AtomicU64,
    /// Output records emitted into destination flat-slab / flushed buckets.
    scatter_output_records: AtomicU64,
    /// Logical destination key + carried side-hash bytes written during flat-slab scatter.
    destination_key_and_hash_bytes: AtomicU64,
}

impl MergeScatterCounters {
    /// Creates zero-initialized atomic merge/scatter counters.
    const fn new() -> Self {
        Self {
            #[cfg(test)]
            merge_string_bytes_hashed: AtomicU64::new(0),
            #[cfg(test)]
            str_store_eq_calls: AtomicU64::new(0),
            #[cfg(test)]
            string_arena_bytes_copied: AtomicU64::new(0),
            source_hash_scratch_bytes: AtomicU64::new(0),
            scatter_histogram_record_visits: AtomicU64::new(0),
            scatter_copy_record_visits: AtomicU64::new(0),
            scatter_output_records: AtomicU64::new(0),
            destination_key_and_hash_bytes: AtomicU64::new(0),
        }
    }
}

/// Shared atomic merge/scatter counters updated once per pass/chunk.
static MERGE_SCATTER_COUNTERS: MergeScatterCounters = MergeScatterCounters::new();

/// Resets all merge/scatter phase counters to zero.
#[cfg(test)]
pub(crate) fn reset_merge_scatter_metrics() {
    MERGE_SCATTER_COUNTERS
        .merge_string_bytes_hashed
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .str_store_eq_calls
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .string_arena_bytes_copied
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .source_hash_scratch_bytes
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .scatter_histogram_record_visits
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .scatter_copy_record_visits
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .scatter_output_records
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .destination_key_and_hash_bytes
        .store(0, Ordering::Relaxed);
}

/// Returns a point-in-time snapshot of all merge/scatter phase counters.
#[cfg(test)]
#[must_use]
pub(crate) fn merge_scatter_metrics_snapshot() -> MergeScatterMetricsSnapshot {
    MergeScatterMetricsSnapshot {
        merge_string_bytes_hashed: MERGE_SCATTER_COUNTERS
            .merge_string_bytes_hashed
            .load(Ordering::Relaxed),
        source_hash_scratch_bytes: MERGE_SCATTER_COUNTERS
            .source_hash_scratch_bytes
            .load(Ordering::Relaxed),
        str_store_eq_calls: MERGE_SCATTER_COUNTERS
            .str_store_eq_calls
            .load(Ordering::Relaxed),
        string_arena_bytes_copied: MERGE_SCATTER_COUNTERS
            .string_arena_bytes_copied
            .load(Ordering::Relaxed),
        scatter_histogram_record_visits: MERGE_SCATTER_COUNTERS
            .scatter_histogram_record_visits
            .load(Ordering::Relaxed),
        scatter_copy_record_visits: MERGE_SCATTER_COUNTERS
            .scatter_copy_record_visits
            .load(Ordering::Relaxed),
        scatter_output_records: MERGE_SCATTER_COUNTERS
            .scatter_output_records
            .load(Ordering::Relaxed),
        destination_key_and_hash_bytes: MERGE_SCATTER_COUNTERS
            .destination_key_and_hash_bytes
            .load(Ordering::Relaxed),
    }
}

/// Records string bytes hashed through [`super::german_str::StrStore::hash_with`].
#[cfg(test)]
#[inline]
pub(crate) fn record_merge_string_bytes_hashed(bytes: usize) {
    if bytes > 0 {
        MERGE_SCATTER_COUNTERS
            .merge_string_bytes_hashed
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// Records one call to [`super::german_str::StrStore::eq`].
#[cfg(test)]
#[inline]
pub(crate) fn record_str_store_eq_call() {
    MERGE_SCATTER_COUNTERS
        .str_store_eq_calls
        .fetch_add(1, Ordering::Relaxed);
}

/// Records bytes copied into [`super::german_str::StrArena`].
#[cfg(test)]
#[inline]
pub(crate) fn record_string_arena_bytes_copied(bytes: usize) {
    if bytes > 0 {
        MERGE_SCATTER_COUNTERS
            .string_arena_bytes_copied
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// Records one flat-slab scatter pass's batch telemetry without per-row atomic traffic.
#[inline]
pub(crate) fn record_flat_slab_scatter_pass(
    source_hash_scratch_bytes: usize,
    histogram_visits: usize,
    copy_visits: usize,
    output_records: usize,
    destination_key_and_hash_bytes: usize,
) {
    if source_hash_scratch_bytes > 0 {
        MERGE_SCATTER_COUNTERS
            .source_hash_scratch_bytes
            .fetch_add(source_hash_scratch_bytes as u64, Ordering::Relaxed);
    }
    if histogram_visits > 0 {
        MERGE_SCATTER_COUNTERS
            .scatter_histogram_record_visits
            .fetch_add(histogram_visits as u64, Ordering::Relaxed);
    }
    if copy_visits > 0 {
        MERGE_SCATTER_COUNTERS
            .scatter_copy_record_visits
            .fetch_add(copy_visits as u64, Ordering::Relaxed);
    }
    if output_records > 0 {
        MERGE_SCATTER_COUNTERS
            .scatter_output_records
            .fetch_add(output_records as u64, Ordering::Relaxed);
    }
    if destination_key_and_hash_bytes > 0 {
        MERGE_SCATTER_COUNTERS
            .destination_key_and_hash_bytes
            .fetch_add(destination_key_and_hash_bytes as u64, Ordering::Relaxed);
    }
}

/// Narrow 64-bit (32-byte carried-hash [`CompactFixed64StrKey`] + 8-byte `u64`)
/// or wide 128-bit (48-byte `(u128, HashedGermanStr)` + 16-byte `u128`) ingest
/// partition slots for `FixedPlusStr`.
pub(crate) enum FixedPlusStrPartitions {
    /// Compact 64-bit fixed-key lane (`total_bits <= 64`).
    U64 {
        /// Non-empty and `NULL` string key partitions (32 bytes per key, hash carried inline).
        main: Box<[PartitionSlot<CompactFixed64StrKey>; NUM_PARTITIONS]>,
        /// Lazily populated non-null `""` side partitions (8 bytes per key).
        empty_str: Box<[PartitionSlot<u64>; NUM_PARTITIONS]>,
    },
    /// Wide 128-bit fixed-key lane (`total_bits > 64`).
    U128 {
        /// Non-empty and `NULL` string key partitions (48 bytes per key).
        main: Box<[PartitionSlot<(u128, HashedGermanStr)>; NUM_PARTITIONS]>,
        /// Lazily populated non-null `""` side partitions (16 bytes per key).
        empty_str: Box<[PartitionSlot<u128>; NUM_PARTITIONS]>,
    },
}

/// Completed ingest output shared immutably across all merge output partitions.
///
/// Retains every worker's [`super::memory::TrackedReservation`] inside
/// [`Self::ingest_reservations`] so ingest heap buffers stay charged against
/// the [`datafusion::execution::memory_pool::MemoryPool`] until the merge stage
/// drains them or drops `IngestOutput`.
pub(crate) struct IngestOutput {
    /// Frozen shared borrowed dictionaries (retaining its single `MemoryReservation`).
    pub(crate) borrowed_dicts: Arc<SharedBorrowedDicts>,
    /// Per-worker immutable string arenas indexed by `worker_idx`.
    pub(crate) worker_arenas: Vec<Vec<u8>>,
    /// Layout-specific partitioned ingest data (each partition wrapped in `Mutex<Option<...>>`
    /// so merge takes ownership and stream-frees chunks without cloning).
    pub(crate) data: IngestPartitions,
    /// Total input rows scanned across all workers (used for `Empty` key empty-table semantics).
    pub(crate) total_rows: u64,
    /// Worker ingest memory reservations shrunk incrementally as merge drains
    /// chunks and released completely when `IngestOutput` drops.
    pub(crate) ingest_reservations: IngestReservationPool,
}

/// Layout-specific partitioned ingest handoff data, pairing each typed
/// partition array with its owning key schema so merge dispatch cannot
/// encounter a layout/data mismatch.
pub(crate) enum IngestPartitions {
    /// Global aggregation (`Empty` key): merged accumulator slots.
    Empty {
        /// Merged accumulator slots across all workers.
        accs: Vec<AccSlot>,
    },
    /// `NUM_PARTITIONS` partitions of `u32` keys.
    FixedU32 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: [PartitionSlot<u32>; NUM_PARTITIONS],
    },
    /// `NUM_PARTITIONS` partitions of `u64` keys.
    FixedU64 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: [PartitionSlot<u64>; NUM_PARTITIONS],
    },
    /// `NUM_PARTITIONS` partitions of `u128` keys.
    FixedU128 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: [PartitionSlot<u128>; NUM_PARTITIONS],
    },
    /// `NUM_PARTITIONS` partitions of single-column [`HashedGermanStr`] keys.
    GermanStr {
        /// String key schema.
        schema: StrKeySchema,
        /// Per-partition ingest slots.
        parts: [PartitionSlot<HashedGermanStr>; NUM_PARTITIONS],
    },
    /// `NUM_PARTITIONS` partitions of `RowBytes`-encoded [`HashedGermanStr`] keys.
    RowBytes {
        /// Multi-column `RowBytes` key schema.
        schema: RowBytesKeySchema,
        /// Per-partition ingest slots.
        parts: [PartitionSlot<HashedGermanStr>; NUM_PARTITIONS],
    },
    /// `NUM_PARTITIONS` partitions of `FixedPlusStr` on either the compact
    /// 64-bit or wide 128-bit lane (`main` + lazy `empty_str`).
    FixedPlusStr {
        /// Combined fixed + string key schema.
        schema: FixedPlusStrSchema,
        /// Narrow 64-bit or wide 128-bit partition slots.
        lanes: FixedPlusStrPartitions,
    },
    /// Locked-keys unordered-LIMIT results already merged across all workers.
    Locked {
        /// Shared locked keys.
        locked: Arc<LockedKeys>,
        /// Key layout matching [`Self::Locked::locked`].
        layout: KeyLayout,
        /// Merged accumulator slots (`K * num_aggs`).
        accs: Vec<AccSlot>,
        /// Per-key presence flags.
        seen: Vec<bool>,
    },
}

impl IngestPartitions {
    /// Returns the number of GROUP BY output key columns for this partition set.
    #[inline]
    pub(crate) fn num_key_cols(&self) -> usize {
        match self {
            Self::Empty { .. } => 0,
            Self::FixedU32 { schema, .. }
            | Self::FixedU64 { schema, .. }
            | Self::FixedU128 { schema, .. } => schema.cols.len(),
            Self::GermanStr { .. } => 1,
            Self::RowBytes { schema, .. } => schema.proj_cols.len(),
            Self::FixedPlusStr { schema, .. } => schema.output_order.len(),
            Self::Locked { layout, .. } => layout.num_key_cols(),
        }
    }
}
