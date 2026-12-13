//! Typed ingest-to-merge partition chunks and stage handoff containers.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::merge::MergeAdmission;
use crate::oracle::hash_partition::PartitionPlan;
pub(crate) use crate::oracle::hash_partition::SubSplitFilter;
use crate::oracle::memory::{RegionDepot, oracle_region_depot};

use super::agg_state::{AccSlot, ScatterSpec, TypedScatterCol};
use super::german_str::{HashedGermanStr, SharedBorrowedDicts};
use super::key_layout::{
    CompactFixed64StrKey, FixedKeySchema, FixedPlusStrSchema, GroupKey, KeyLayout,
    RowBytesKeySchema, StrKeySchema,
};
use super::memory::IngestReservationPool;
use super::unordered_limit::LockedKeys;

/// Stack-staging bucket threshold (`<= 64` buckets fits L1 DTLB and 8 KiB
/// stack-allocated SWWC staging); higher fanout (`> 64`, up to `2,048`) uses
/// pre-admitted heap staging or direct scatter.
pub(crate) const SWWC_MAX_BUCKETS: usize = 64;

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

    /// Estimates the logical per-row byte width of a scattered record matching
    /// `template` (key bytes + optional `u16` RLE run length + payload column
    /// element bytes), always returning at least `1`.
    #[inline]
    #[must_use]
    pub(crate) fn row_width_bytes(template: &Self, with_rle: bool) -> usize {
        let rle_bytes = if with_rle && template.cols.is_empty() {
            size_of::<u16>()
        } else {
            0
        };
        let col_bytes: usize = template
            .cols
            .iter()
            .map(|c| c.estimated_reserve_bytes(1))
            .sum();
        size_of::<K>()
            .saturating_add(rle_bytes)
            .saturating_add(col_bytes)
            .max(1)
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
        let mut block = Self {
            keys: Vec::new(),
            run_lens: Vec::new(),
            cols: template
                .cols
                .iter()
                .map(TypedScatterCol::new_empty_like)
                .collect(),
        };
        block.allocate_buffers(cap, with_rle);
        block
    }

    /// Populates an empty block in place so its directory-owned descriptors
    /// remain the only copy until the first block is archived.
    pub(super) fn allocate_buffers(&mut self, cap: usize, with_rle: bool) {
        let depot = oracle_region_depot();
        self.keys = depot.take_vec_bounded(cap, RegionDepot::pooled_vec_capacity_bytes::<K>(cap));
        let effective_cap = self.keys.capacity().max(cap);
        for col in &mut self.cols {
            col.reserve(effective_cap);
        }
        if with_rle && self.cols.is_empty() {
            self.run_lens = depot.take_vec_bounded(
                effective_cap,
                RegionDepot::pooled_vec_capacity_bytes::<u16>(effective_cap),
            );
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

/// All ingest chunks belonging to one runtime partition `p ∈ 0..num_partitions` for key type `K`.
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

/// Snapshot of resettable per-phase merge work counters covering
/// worker threads without per-row atomic contention.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MergeScatterMetricsSnapshot {
    /// Total string bytes rehashed during merge-table probing/rehashing.
    pub(crate) merge_string_bytes_hashed: u64,
    /// Total calls to [`super::german_str::StrStore::eq`].
    pub(crate) str_store_eq_calls: u64,
    /// Total bytes copied into [`super::german_str::StrArena`].
    pub(crate) string_arena_bytes_copied: u64,
    /// Total completed direct source-run fold passes without destination slabs.
    pub(crate) direct_source_fold_passes: u64,
    /// Total 8-way split subdivisions triggered during direct source-run folding.
    pub(crate) direct_source_fold_subdivisions: u64,
}

/// Process-wide resettable atomic counters for merge phase telemetry.
struct MergeScatterCounters {
    /// String bytes rehashed during merge-table probing/rehashing.
    #[cfg(test)]
    merge_string_bytes_hashed: AtomicU64,
    /// Calls to [`super::german_str::StrStore::eq`].
    #[cfg(test)]
    str_store_eq_calls: AtomicU64,
    /// Bytes copied into [`super::german_str::StrArena`].
    #[cfg(test)]
    string_arena_bytes_copied: AtomicU64,
    /// Completed direct source-run fold passes without destination slabs.
    direct_source_fold_passes: AtomicU64,
    /// 8-way split subdivisions triggered during direct source-run folding.
    direct_source_fold_subdivisions: AtomicU64,
}

impl MergeScatterCounters {
    /// Creates zero-initialized atomic merge counters.
    const fn new() -> Self {
        Self {
            #[cfg(test)]
            merge_string_bytes_hashed: AtomicU64::new(0),
            #[cfg(test)]
            str_store_eq_calls: AtomicU64::new(0),
            #[cfg(test)]
            string_arena_bytes_copied: AtomicU64::new(0),
            direct_source_fold_passes: AtomicU64::new(0),
            direct_source_fold_subdivisions: AtomicU64::new(0),
        }
    }
}

/// Shared atomic merge counters updated once per pass/chunk.
static MERGE_SCATTER_COUNTERS: MergeScatterCounters = MergeScatterCounters::new();

/// Resets all merge phase counters to zero.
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
        .direct_source_fold_passes
        .store(0, Ordering::Relaxed);
    MERGE_SCATTER_COUNTERS
        .direct_source_fold_subdivisions
        .store(0, Ordering::Relaxed);
}

/// Returns a point-in-time snapshot of all merge phase counters.
#[cfg(test)]
#[must_use]
pub(crate) fn merge_scatter_metrics_snapshot() -> MergeScatterMetricsSnapshot {
    MergeScatterMetricsSnapshot {
        merge_string_bytes_hashed: MERGE_SCATTER_COUNTERS
            .merge_string_bytes_hashed
            .load(Ordering::Relaxed),
        str_store_eq_calls: MERGE_SCATTER_COUNTERS
            .str_store_eq_calls
            .load(Ordering::Relaxed),
        string_arena_bytes_copied: MERGE_SCATTER_COUNTERS
            .string_arena_bytes_copied
            .load(Ordering::Relaxed),
        direct_source_fold_passes: MERGE_SCATTER_COUNTERS
            .direct_source_fold_passes
            .load(Ordering::Relaxed),
        direct_source_fold_subdivisions: MERGE_SCATTER_COUNTERS
            .direct_source_fold_subdivisions
            .load(Ordering::Relaxed),
    }
}

/// Records one direct source-run fold pass or 8-way overflow subdivision
/// without per-row atomic traffic.
#[inline]
pub(crate) fn record_direct_source_fold_pass(subdivided: bool) {
    if subdivided {
        MERGE_SCATTER_COUNTERS
            .direct_source_fold_subdivisions
            .fetch_add(1, Ordering::Relaxed);
    } else {
        MERGE_SCATTER_COUNTERS
            .direct_source_fold_passes
            .fetch_add(1, Ordering::Relaxed);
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

/// Narrow 64-bit (32-byte carried-hash [`CompactFixed64StrKey`] + 8-byte `u64`)
/// or wide 128-bit (48-byte `(u128, HashedGermanStr)` + 16-byte `u128`) ingest
/// partition slots for `FixedPlusStr`, sized at runtime by [`PartitionPlan`].
pub(crate) enum FixedPlusStrPartitions {
    /// Compact 64-bit fixed-key lane (`total_bits <= 64`).
    U64 {
        /// Non-empty and `NULL` string key partitions (32 bytes per key, hash carried inline).
        main: Box<[PartitionSlot<CompactFixed64StrKey>]>,
        /// Lazily populated non-null `""` side partitions (8 bytes per key).
        empty_str: Box<[PartitionSlot<u64>]>,
    },
    /// Wide 128-bit fixed-key lane (`total_bits > 64`).
    U128 {
        /// Non-empty and `NULL` string key partitions (48 bytes per key).
        main: Box<[PartitionSlot<(u128, HashedGermanStr)>]>,
        /// Lazily populated non-null `""` side partitions (16 bytes per key).
        empty_str: Box<[PartitionSlot<u128>]>,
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
    /// Runtime hash-partitioning plan used by ingest and consumed by merge.
    pub(crate) partition_plan: PartitionPlan,
    /// Layout-specific partitioned ingest data (each partition wrapped in `Mutex<Option<...>>`
    /// so merge takes ownership and stream-frees chunks without cloning).
    pub(crate) data: IngestPartitions,
    /// Total input rows scanned across all workers (used for `Empty` key empty-table semantics).
    pub(crate) total_rows: u64,
    /// Worker ingest memory reservations shrunk incrementally as merge drains
    /// chunks and released completely when `IngestOutput` drops.
    pub(crate) ingest_reservations: IngestReservationPool,
    /// Shared admission handed off once to each active merge worker.
    pub(super) merge_grant: MergeAdmission,
}

/// Layout-specific partitioned ingest handoff data, pairing each typed
/// runtime-sized partition slice with its owning key schema so merge dispatch
/// cannot encounter a layout/data mismatch.
pub(crate) enum IngestPartitions {
    /// Global aggregation (`Empty` key): merged accumulator slots.
    Empty {
        /// Merged accumulator slots across all workers.
        accs: Vec<AccSlot>,
    },
    /// Runtime-sized partitions of `u32` keys.
    FixedU32 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: Box<[PartitionSlot<u32>]>,
    },
    /// Runtime-sized partitions of `u64` keys.
    FixedU64 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: Box<[PartitionSlot<u64>]>,
    },
    /// Runtime-sized partitions of `u128` keys.
    FixedU128 {
        /// Packed fixed-width key schema.
        schema: FixedKeySchema,
        /// Per-partition ingest slots.
        parts: Box<[PartitionSlot<u128>]>,
    },
    /// Runtime-sized partitions of single-column [`HashedGermanStr`] keys.
    GermanStr {
        /// String key schema.
        schema: StrKeySchema,
        /// Per-partition ingest slots.
        parts: Box<[PartitionSlot<HashedGermanStr>]>,
    },
    /// Runtime-sized partitions of `RowBytes`-encoded [`HashedGermanStr`] keys.
    RowBytes {
        /// Multi-column `RowBytes` key schema.
        schema: RowBytesKeySchema,
        /// Per-partition ingest slots.
        parts: Box<[PartitionSlot<HashedGermanStr>]>,
    },
    /// Runtime-sized partitions of `FixedPlusStr` on either the compact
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiny blocks must fit their admission even below amortized vector growth.
    #[test]
    fn two_record_payload_fits_exact_admission() {
        let mut template = PartitionScatter::<u64>::new(&ScatterSpec::build(&[]));
        template.cols.push(TypedScatterCol::new(
            super::super::agg_state::ScatterColKind::I64,
        ));
        let admitted = PartitionScatter::estimate_capacity_bytes(&template, 2, false);
        let block = PartitionScatter::with_capacity_like(&template, 2, false);
        assert_eq!(admitted, 32);
        assert!(block.allocated_bytes() <= admitted);
    }

    /// Small runtime blocks admit the exact payload or leave the worker unchanged.
    #[test]
    fn tiny_boolean_and_string_blocks_obey_admission() {
        use super::super::{
            agg_state::ScatterColKind, german_str::GermanStr, ingest::WorkerKeyState,
        };
        use crate::oracle::hash_partition::T1_DEFAULT_BYTES;
        use datafusion::error::DataFusionError;
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};

        let mut spec = ScatterSpec::build(&[]);
        spec.cols = vec![
            (0, ScatterColKind::Bool),
            (1, ScatterColKind::Str),
            (2, ScatterColKind::Str),
        ];
        for (share, rows) in [(1536 << 10, 2), (3 << 20, 6)] {
            let plan = PartitionPlan::for_estimate(100_000_000, 72, 1, share, T1_DEFAULT_BYTES);
            let template = PartitionScatter::<HashedGermanStr>::new(&spec);
            assert_eq!(
                plan.block_records(PartitionScatter::row_width_bytes(&template, false)),
                rows
            );
            let payload = PartitionScatter::estimate_capacity_bytes(&template, rows, false);
            assert_eq!(payload, 57 * rows);
            let base = WorkerKeyState::<HashedGermanStr>::new_with_plan(&[], &spec, None, plan)
                .expect("directories")
                .allocated_bytes();
            let exact = base + 4 * size_of::<PartitionScatter<HashedGermanStr>>() + payload;
            for limit in [exact - 1, exact] {
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(limit));
                let mut worker =
                    WorkerKeyState::<HashedGermanStr>::new_with_plan(&[], &spec, Some(&pool), plan)
                        .expect("directories");
                worker.push_scatter_keys_burst(0, &[HashedGermanStr::new(GermanStr::EMPTY, 0)]);
                if limit == exact {
                    worker.take_oom_err().expect("exact fit");
                    assert_eq!(worker.allocated_bytes(), exact);
                } else {
                    assert!(matches!(
                        worker.take_oom_err(),
                        Err(DataFusionError::ResourcesExhausted(_))
                    ));
                    assert_eq!(worker.allocated_bytes(), base);
                }
                assert_eq!(pool.reserved(), worker.allocated_bytes());
                drop(worker);
                assert_eq!(pool.reserved(), 0);
            }
        }
    }

    /// A parked near fit must stay within the exact scatter reservation.
    #[test]
    fn recycled_scatter_respects_admission() {
        let template = PartitionScatter::<u64>::new(&ScatterSpec::build(&[]));
        let depot = oracle_region_depot();
        depot.put_vec(Vec::<u64>::with_capacity(36_864 / 8));
        let admission = PartitionScatter::estimate_capacity_bytes(&template, 4096, false);
        assert_eq!(admission, 32_768);
        let block = PartitionScatter::with_capacity_like(&template, 4096, false);
        assert_eq!(block.allocated_bytes(), admission);
    }
}
