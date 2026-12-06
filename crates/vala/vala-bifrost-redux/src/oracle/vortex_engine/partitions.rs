//! Typed ingest-to-merge partition chunks and stage handoff containers.

use std::sync::{Arc, Mutex};

use super::agg_state::{AccSlot, ScatterSpec, TypedScatterCol};
use super::count_distinct::{DISTINCT_PARTITIONS, DistinctPartitionChunks};
use super::german_str::{HashedGermanStr, SharedBorrowedDicts};
use super::key_layout::{
    FixedKeySchema, FixedPlusStrSchema, GroupKey, KeyLayout, RowBytesKeySchema, StrKeySchema,
};
use super::memory::IngestReservationPool;
use super::unordered_limit::LockedKeys;

/// Number of ingest L1/TLB-resident radix partitions.
pub(crate) const NUM_PARTITIONS: usize = DISTINCT_PARTITIONS;

/// Fixed block capacity for zero-realloc ingest chunked scatter buffers.
pub(crate) const SCATTER_BLOCK_CAP: usize = 8_192;

/// Power-of-two radix bit-slice specification shared by merge sub-bucketing
/// and `COUNT(DISTINCT)` repartitioning.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RadixSplitSpec {
    /// Number of destination buckets (must be a power of two).
    pub(crate) num_buckets: usize,
    /// Right-shift applied to the 64-bit group hash before masking.
    pub(crate) shift: u32,
}

impl RadixSplitSpec {
    /// Computes the destination bucket index `0..self.num_buckets` for `hash`.
    #[inline]
    pub(crate) fn bucket_for_hash(self, hash: u64) -> usize {
        debug_assert!(self.num_buckets.is_power_of_two());
        let mask = (self.num_buckets - 1) as u64;
        usize::try_from((hash >> self.shift) & mask).expect("bucket index fits in usize")
    }
}

/// Per-partition mutex slot for one key type `K` handed from ingest to merge.
pub(crate) type PartitionSlot<K> = Mutex<Option<PartitionInput<K>>>;

/// Global `COUNT(DISTINCT)` partition slot handed from ingest to merge.
pub(crate) type GlobalDistinctSlot = Mutex<Option<Vec<(usize, DistinctPartitionChunks<()>)>>>;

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

    /// Creates a pre-allocated [`PartitionScatter`] with capacity `cap` matching
    /// `template`'s column schema (zero doubling reallocations during ingest).
    ///
    /// Allocates `run_lens` only when `with_rle && template.cols.is_empty()` so
    /// inline-payload `u128` scatter blocks pay zero `run_lens` overhead.
    pub(crate) fn with_capacity_like(template: &Self, cap: usize, with_rle: bool) -> Self {
        let mut cols = Vec::with_capacity(template.cols.len());
        for col in &template.cols {
            let mut c = col.new_empty_like();
            c.reserve(cap);
            cols.push(c);
        }
        Self {
            keys: Vec::with_capacity(cap),
            run_lens: if with_rle && template.cols.is_empty() {
                Vec::with_capacity(cap)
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

/// All ingest chunks belonging to one partition `p ∈ 0..NUM_PARTITIONS` for key type `K`.
pub(crate) struct PartitionInput<K: GroupKey> {
    /// Pre-aggregated chunks from workers' L2 tables.
    pub(crate) flushed: Vec<FlushedPart<K>>,
    /// Raw scattered chunks from workers that overflowed L2.
    pub(crate) scattered: Vec<PartitionScatter<K>>,
    /// Grouped `COUNT(DISTINCT)` chunks routed to this partition by
    /// `group_hash & (NUM_PARTITIONS - 1)`, paired with
    /// `(agg_idx, chunks, total_pairs_across_all_parts)`.
    pub(crate) distinct: Vec<(usize, DistinctPartitionChunks<K>, usize)>,
    /// Optional 1-slot `NULL` side accumulator for single-column nullable fixed
    /// keys (`FixedU32`/`FixedU64`), populated only on partition `0`.
    pub(crate) null_acc: Option<Vec<AccSlot>>,
    /// Optional `COUNT(DISTINCT)` chunks for the single-column `NULL` side group,
    /// populated only on partition `0`.
    pub(crate) null_distinct: Vec<(usize, DistinctPartitionChunks<()>)>,
}

impl<K: GroupKey> Default for PartitionInput<K> {
    fn default() -> Self {
        Self {
            flushed: Vec::new(),
            scattered: Vec::new(),
            distinct: Vec::new(),
            null_acc: None,
            null_distinct: Vec::new(),
        }
    }
}

/// Narrow `u64` or wide `u128` ingest partition slots for `FixedPlusStr`'s
/// empty-string (`""`) side.
pub(crate) enum EmptyStrPartitions {
    /// 64-bit empty-string side partitions (`total_bits <= 64`).
    U64(Box<[PartitionSlot<u64>; NUM_PARTITIONS]>),
    /// 128-bit empty-string side partitions (`total_bits > 64`).
    U128(Box<[PartitionSlot<u128>; NUM_PARTITIONS]>),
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
    /// Global aggregation (`Empty` key): merged non-distinct slots +
    /// `NUM_PARTITIONS` global distinct partitions.
    Empty {
        /// Merged non-distinct accumulator slots across all workers.
        accs: Vec<AccSlot>,
        /// Per-partition global `COUNT(DISTINCT)` chunks.
        distinct_parts: [GlobalDistinctSlot; NUM_PARTITIONS],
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
    /// `NUM_PARTITIONS` partitions of `FixedPlusStr` (`main` + lazy `empty_str`
    /// narrow `u64` or wide `u128` partitions).
    FixedPlusStr {
        /// Combined fixed + string key schema.
        schema: FixedPlusStrSchema,
        /// Non-empty and `NULL` string key partitions.
        main: [PartitionSlot<(u128, HashedGermanStr)>; NUM_PARTITIONS],
        /// Lazily populated non-null `""` side partitions (`u64` when `total_bits <= 64`).
        empty_str: EmptyStrPartitions,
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
