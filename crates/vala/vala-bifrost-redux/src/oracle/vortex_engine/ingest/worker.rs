//! Worker-local L2 pre-aggregation table and runtime-partitioned scatter
//! lifecycle for generic [`GroupKey`] types.

use std::sync::Arc;

use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::memory_pool::{
    MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use tokio_util::sync::CancellationToken;

use crate::oracle::hash_partition::{PartitionPlan, t1_open_bytes};
use crate::oracle::memory::{
    REGION_MIN, RegionDepot, estimate_flat_tag_table_bytes, vec_growth_bytes_for,
};

use super::super::agg_state::{
    AccSlot, AggKind, PreResolvedDictAgg, ResolvedSegment, RowSelection, ScatterSpec,
};
use super::super::german_str::{
    BorrowedDict, HashedGermanStr, StrArena, StrStore, mix_u64, mix_u128, table_hash,
};
use super::super::key_layout::GroupKey;
use super::super::memory::TrackedReservation;
use super::super::partitions::{FlushedPart, PartitionScatter};
use super::super::vector::WorkerScratch;
use super::composite::{
    CompositeIngestStats, CompositeLayout, CompositeProbe, CompositeRows, FixedIngestPlan,
};
use super::dictionary::RedecodeCtx;
use super::spill::{FRAME_INDEX_INIT_CAP, SPILL_IO_BUF_BYTES, SpillStore, spill_store_base_bytes};
use super::swwc::{
    INGEST_SWWC_BURST, IngestRleSwwcStage, IngestSwwcRunStage, IngestSwwcStage, SwwcHeapScratch,
};
use super::{FinishedWorkerParts, SegmentWorkBufs, l2_max_entries_for_budget};

/// Outcome of probing a worker's L2 pre-aggregation table.
enum L2Probe {
    /// Key matched an existing L2 slot.
    Hit(usize),
    /// Key was absent from L2.
    Miss,
    /// Front-coded resolution failed and was recorded on the worker.
    Error,
}

/// Fixed-width integer [`GroupKey`] supporting static extraction from packed
/// `u128` words and register-only hashing.
pub trait FixedIntKey: GroupKey + Eq {
    /// Extracts `Self` from a packed `u128` key word.
    fn from_u128_word(word: u128) -> Self;

    /// Computes the 64-bit hash of `self` without touching string storage.
    fn hash_fixed(self) -> u64;
}

impl FixedIntKey for u32 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU32 key fits in u32")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(u64::from(self))
    }
}

impl FixedIntKey for u64 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        Self::try_from(word).expect("FixedU64 key fits in u64")
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u64(self)
    }
}

impl FixedIntKey for u128 {
    #[inline]
    fn from_u128_word(word: u128) -> Self {
        word
    }

    #[inline]
    fn hash_fixed(self) -> u64 {
        mix_u128(self)
    }
}

/// Reuses one destination index across source blocks, draining only touched slots.
pub(super) struct RedecodeStage<T> {
    /// At most one output block per destination for the current source.
    slots: Vec<Option<T>>,
    /// Occupied indices in first-visit order.
    touched: Vec<usize>,
}

impl<T> RedecodeStage<T> {
    /// Includes the original run lengths that keep appended blocks out of the scan.
    fn directory_bytes(parts: usize) -> usize {
        parts * (size_of::<Option<T>>() + 2 * size_of::<usize>())
    }

    /// Allocates the index once for this reconciliation.
    fn new(parts: usize) -> Self {
        #[cfg(test)]
        ACCOUNTING_VISITS.update(|n| n + parts);
        Self {
            slots: (0..parts).map(|_| None).collect(),
            touched: Vec::with_capacity(parts),
        }
    }

    /// Reports whether the next row needs a fresh payload directory.
    pub(super) fn is_vacant(&self, part: usize) -> bool {
        self.slots[part].is_none()
    }

    /// Creates a block only on its first incoming row.
    pub(super) fn destination(&mut self, part: usize, create: impl FnOnce() -> T) -> &mut T {
        self.slots[part].get_or_insert_with(|| {
            self.touched.push(part);
            create()
        })
    }

    /// Transfers each populated block and resets its slot.
    ///
    /// # Panics
    /// A touched index must still own its block.
    pub(super) fn drain(&mut self) -> impl Iterator<Item = (usize, T)> {
        self.touched
            .drain(..)
            .map(|p| (p, self.slots[p].take().expect("touched destination")))
    }
}

/// Worker-local ingest state for a generic [`GroupKey`] `K`.
///
/// Begins in L2 pre-aggregation mode (bounded by layout-aware fitting capacity
/// derived from the worker's byte budget) with a 1-register consecutive-key
/// RLE cache. On overflow, transitions once through [`Self::enter_scatter_mode`]
/// into runtime-partitioned chunked scatter streams sized by [`PartitionPlan`].
pub struct WorkerKeyState<K: GroupKey> {
    /// Open-addressed L2 pre-aggregation table mapping `table_hash(h)` to slot index.
    l2_table: FlatTagTable<u32>,
    /// Distinct keys stored in the L2 pre-aggregation table.
    l2_keys: Vec<K>,
    /// Precomputed 64-bit hashes aligned with [`Self::l2_keys`].
    l2_hashes: Vec<u64>,
    /// Flat row-major L2 accumulator slots (`l2_keys.len() * num_aggs`).
    l2_accs: Vec<AccSlot>,
    /// 1-register consecutive-key RLE cache `(last_key, last_l2_slot)`.
    rle_last: Option<(K, usize)>,
    /// `true` once the L2 table overflowed and this worker switched to scatter mode.
    scattered_mode: bool,
    /// Runtime hash-partitioning plan governing partition fanout and block sizing.
    partition_plan: PartitionPlan,
    /// Logical plain and RLE block limits, independent of pooled buffer rounding.
    block_records: [usize; 2],
    /// Pre-aggregated chunks flushed from L2 per radix partition.
    flushed_parts: Vec<Vec<FlushedPart<K>>>,
    /// Completed byte-sized scatter blocks per radix partition.
    completed_scatter_parts: Vec<Vec<PartitionScatter<K>>>,
    /// Active scatter block per radix partition.
    scatter_parts: Vec<PartitionScatter<K>>,
    /// Lazily allocated reusable heap SWWC staging when `num_partitions > 64`.
    swwc_heap: Option<SwwcHeapScratch<K>>,
    /// Dedicated 1-slot `NULL` side accumulator for single-column nullable fixed keys.
    null_acc: Option<Vec<AccSlot>>,
    /// Number of aggregate expressions per group (`aggs.len()`).
    num_aggs: usize,
    /// Maximum distinct entries retained in the worker-local L2 hash table
    /// before flushing and transitioning to radix scatter mode.
    l2_max_entries: usize,
    /// Byte budget governing worker-local L2 and dense pre-aggregation.
    l2_budget_bytes: usize,
    /// Optional byte ceiling for in-memory L2 compaction before scatter (`0` disables).
    compact_in_memory_budget: usize,
    /// Bytes currently charged in [`Self::scatter_res`] for pre-admitted L2
    /// table/vector capacity, released when L2 storage is dropped on flush.
    l2_reserved_bytes: usize,
    /// Optional pool-backed reclaiming [`RegionDepot`] governing partition
    /// buffer recycling for this worker.
    depot: Option<Arc<RegionDepot>>,
    /// Optional query [`MemoryPool`] backing this worker's reservations.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Optional query-governed [`DiskManager`] routing spills through the
    /// process scratch ledger and per-query spill cap.
    disk_manager: Option<Arc<DiskManager>>,
    /// Optional cooperative [`CancellationToken`] checked during spill and refill.
    cancel: Option<CancellationToken>,
    /// Lazily opened disk-backed spill run writer populated when
    /// constrained-grant scatter spills completed blocks to disk and frees RAM.
    spill_store: Option<SpillStore<K>>,
    /// Optional per-worker pre-admission reservation charged BEFORE checking
    /// out new scatter blocks and released once reconciled.
    scatter_res: Option<MemoryReservation>,
    /// Deferred `ResourcesExhausted` or cancellation error recorded when
    /// spill or scatter admission fails inside an infallible inner row loop.
    oom_err: Option<DataFusionError>,
    /// Reusable left/right front-coded comparison scratch shared across probes.
    pub(super) cmp_scratch: super::super::german_str::StrComparisonScratch,
}

impl<K: GroupKey> WorkerKeyState<K> {
    /// Creates a new [`WorkerKeyState`] for `aggs` and `scatter_spec` using
    /// [`PartitionPlan::default_plan`].
    #[cfg(test)]
    pub(crate) fn new(aggs: &[AggKind], scatter_spec: &ScatterSpec) -> Self {
        Self::new_with_plan(aggs, scatter_spec, None, PartitionPlan::default_plan())
            .expect("test worker directories fit")
    }

    /// Creates a new [`WorkerKeyState`] for `aggs` and `scatter_spec` with an
    /// optional [`MemoryPool`] using [`PartitionPlan::default_plan`].
    #[cfg(test)]
    pub(crate) fn new_with_pool(
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&std::sync::Arc<dyn MemoryPool>>,
    ) -> Self {
        Self::new_with_plan(aggs, scatter_spec, pool, PartitionPlan::default_plan())
            .expect("test worker directories fit")
    }

    /// Creates a new [`WorkerKeyState`] for `aggs`, `scatter_spec`, optional
    /// `pool`, and explicit runtime `partition_plan`. When `pool` is `Some`,
    /// automatically attaches a pool-backed [`RegionDepot::for_pool`].
    ///
    /// # Errors
    /// Returns a pool refusal before allocating the partition directories.
    pub fn new_with_plan(
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&Arc<dyn MemoryPool>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        let (depot, reclaiming) = match pool {
            Some(p) => {
                let (d, r) = RegionDepot::for_pool(Arc::clone(p));
                (Some(d), Some(r))
            }
            None => (None, None),
        };
        Self::new_with_plan_and_depot(
            aggs,
            scatter_spec,
            reclaiming.as_ref(),
            depot,
            partition_plan,
        )
    }

    /// Creates a new [`WorkerKeyState`] wired to a query-owned pool-backed
    /// reclaiming [`RegionDepot`].
    ///
    /// # Errors
    /// Returns a pool refusal before allocating the partition directories.
    pub fn new_with_plan_and_depot(
        aggs: &[AggKind],
        scatter_spec: &ScatterSpec,
        pool: Option<&Arc<dyn MemoryPool>>,
        depot: Option<Arc<RegionDepot>>,
        partition_plan: PartitionPlan,
    ) -> DataFusionResult<Self> {
        let num_parts = partition_plan.num_partitions();
        let dir_bytes = Self::directory_bytes(num_parts, scatter_spec.cols.len());
        if let Some(p) = pool
            && let MemoryLimit::Finite(limit) = p.memory_limit()
            && p.reserved().saturating_add(dir_bytes) > limit
        {
            if let Some(d) = depot.as_ref()
                && d.parked_bytes() > 0
            {
                let deficit = p.reserved().saturating_add(dir_bytes).saturating_sub(limit);
                let _ = d.trim_to(d.parked_bytes().saturating_sub(deficit));
            }
            if p.reserved().saturating_add(dir_bytes) > limit {
                return Err(DataFusionError::ResourcesExhausted(String::new()));
            }
        }
        let mut scatter_res =
            pool.map(|p| MemoryConsumer::new("VortexAggregateExec[scatter_preadmit]").register(p));
        if let Some(res) = &mut scatter_res {
            res.try_grow(dir_bytes)?;
        }
        let scatter_parts: Vec<_> = (0..num_parts)
            .map(|_| PartitionScatter::<K>::new(scatter_spec))
            .collect();
        let avail_after_dir = match pool.map(|p| p.memory_limit()) {
            Some(MemoryLimit::Finite(limit)) => {
                Some(limit.saturating_sub(pool.map_or(0, |p| p.reserved())))
            }
            _ => None,
        };
        let block_records = [false, true].map(|rle| {
            let row_w = PartitionScatter::row_width_bytes(&scatter_parts[0], rle);
            let planned = partition_plan.block_records(row_w);
            if let Some(avail) = avail_after_dir
                && num_parts > 0
                && scatter_spec.cols.is_empty()
            {
                let avail_for_blocks = avail.saturating_sub(spill_store_base_bytes(num_parts));
                let per_part_cap =
                    avail_for_blocks / num_parts.saturating_add(num_parts / 4).max(1);
                let num_vecs = 1 + usize::from(rle);
                let mut per_vec = per_part_cap / num_vecs;
                if depot.is_some() && per_vec >= REGION_MIN {
                    per_vec = (per_vec / REGION_MIN) * REGION_MIN;
                }
                let effective_cap = per_vec.saturating_mul(num_vecs);
                if effective_cap < planned.saturating_mul(row_w) && effective_cap >= row_w {
                    return (effective_cap / row_w).max(1).min(planned);
                }
            }
            planned
        });
        let record_bytes = size_of::<K>()
            .saturating_add(aggs.len().saturating_mul(size_of::<AccSlot>()))
            .max(1) as u64;
        let estimated_groups = (num_parts as u64)
            .saturating_mul(block_records[0] as u64)
            .max(1);
        let l2_working_budget =
            usize::try_from(t1_open_bytes(estimated_groups, record_bytes)).unwrap_or(usize::MAX);
        let scatter_reserve = num_parts.saturating_mul(8 * 1024);
        let l2_budget = match avail_after_dir {
            Some(avail) => l2_working_budget.min(avail.saturating_sub(scatter_reserve)),
            None => l2_working_budget,
        };
        let l2_max_entries =
            l2_max_entries_for_budget(size_of::<K>(), aggs.len(), num_parts, l2_budget);
        Ok(Self {
            l2_table: FlatTagTable::new(),
            l2_keys: Vec::new(),
            l2_hashes: Vec::new(),
            l2_accs: Vec::new(),
            rle_last: None,
            scattered_mode: l2_max_entries == 0,
            partition_plan,
            flushed_parts: (0..num_parts).map(|_| Vec::new()).collect(),
            completed_scatter_parts: (0..num_parts).map(|_| Vec::new()).collect(),
            block_records,
            scatter_parts,
            swwc_heap: None,
            null_acc: None,
            num_aggs: aggs.len(),
            l2_max_entries,
            l2_budget_bytes: l2_budget,
            compact_in_memory_budget: 0,
            l2_reserved_bytes: 0,
            depot,
            pool: pool.cloned(),
            disk_manager: None,
            cancel: None,
            spill_store: None,
            scatter_res,
            oom_err: None,
            cmp_scratch: super::super::german_str::StrComparisonScratch::default(),
        })
    }

    /// Attaches the query-governed [`DiskManager`] used for spill files.
    #[must_use]
    pub fn with_disk_manager(mut self, disk_manager: Arc<DiskManager>) -> Self {
        self.disk_manager = Some(disk_manager);
        self
    }

    /// Attaches a cooperative [`CancellationToken`] checked during spill and refill.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Sizes this worker's L2 opening budget directly from `estimated_groups`
    /// via [`t1_open_bytes`] (clamped by available pool headroom when finite).
    #[must_use]
    pub fn with_estimated_groups(mut self, estimated_groups: u64) -> Self {
        let num_parts = self.partition_plan.num_partitions();
        let record_bytes = size_of::<K>()
            .saturating_add(self.num_aggs.saturating_mul(size_of::<AccSlot>()))
            .max(1) as u64;
        let working =
            usize::try_from(t1_open_bytes(estimated_groups, record_bytes)).unwrap_or(usize::MAX);
        let scatter_reserve = num_parts.saturating_mul(8 * 1024);
        let budget = match self.pool.as_ref().map(|p| p.memory_limit()) {
            Some(MemoryLimit::Finite(limit)) => {
                let avail = limit.saturating_sub(self.pool.as_ref().map_or(0, |p| p.reserved()));
                working.min(avail.saturating_sub(scatter_reserve))
            }
            _ => working,
        };
        self.l2_budget_bytes = budget;
        self.l2_max_entries =
            l2_max_entries_for_budget(size_of::<K>(), self.num_aggs, num_parts, budget);
        self.scattered_mode = self.l2_max_entries == 0;
        self
    }

    /// Returns the working byte budget governing grant-bounded dense `u32`
    /// initialization for this worker.
    #[inline]
    #[must_use]
    pub(crate) const fn dense_grant_bytes(&self) -> usize {
        self.l2_budget_bytes
    }

    /// Returns this worker's governing [`MemoryPool`], if configured.
    #[inline]
    #[must_use]
    pub(crate) const fn memory_pool(&self) -> Option<&Arc<dyn MemoryPool>> {
        self.pool.as_ref()
    }

    /// Includes the active column descriptors owned by each directory entry.
    pub(super) fn directory_bytes(parts: usize, columns: usize) -> usize {
        parts
            * (size_of::<Vec<FlushedPart<K>>>()
                + size_of::<Vec<PartitionScatter<K>>>()
                + size_of::<PartitionScatter<K>>()
                + columns * size_of::<super::super::agg_state::TypedScatterCol>())
    }

    /// Creates the optional empty-string lane only after successful admission.
    ///
    /// # Errors
    /// Propagates refusal without publishing a partially allocated lane.
    pub(super) fn empty_lane<'a>(
        lane: &'a mut Option<Box<Self>>,
        aggs: &[AggKind],
        spec: &ScatterSpec,
        pool: Option<&std::sync::Arc<dyn MemoryPool>>,
        plan: PartitionPlan,
    ) -> DataFusionResult<&'a mut Self> {
        Ok(match lane {
            Some(state) => state,
            None => lane.insert(Box::new(Self::new_with_plan(aggs, spec, pool, plan)?)),
        })
    }

    /// Returns the runtime [`PartitionPlan`] governing this worker's partitions.
    #[inline]
    #[must_use]
    pub(crate) const fn partition_plan(&self) -> PartitionPlan {
        self.partition_plan
    }

    /// Borrows or lazily allocates reusable heap SWWC staging for high-fanout
    /// plans (`num_partitions > SWWC_MAX_BUCKETS`), pre-admitting its capacity
    /// against [`Self::scatter_res`] when present.
    ///
    /// On admission refusal, restores any previously valid [`Self::swwc_heap`],
    /// records the error in [`Self::oom_err`], and returns `None` without
    /// resizing or allocating heap buffers.
    pub(super) fn take_or_alloc_swwc_heap(&mut self, with_rle: bool) -> Option<SwwcHeapScratch<K>> {
        let num_parts = self.partition_plan.num_partitions();
        if let Some(mut scratch) = self.swwc_heap.take() {
            if with_rle && scratch.rle_lens.len() < num_parts {
                let extra = num_parts.saturating_mul(size_of::<[u16; INGEST_SWWC_BURST]>());
                if let Some(res) = self.scatter_res.as_mut()
                    && let Err(err) = res.try_grow(extra)
                {
                    self.oom_err = Some(err);
                    self.swwc_heap = Some(scratch);
                    return None;
                }
                scratch.rle_lens.resize(num_parts, [0; INGEST_SWWC_BURST]);
            }
            return Some(scratch);
        }
        let need = SwwcHeapScratch::<K>::required_bytes(num_parts, with_rle);
        if let Some(res) = self.scatter_res.as_mut()
            && let Err(err) = res.try_grow(need)
        {
            self.oom_err = Some(err);
            return None;
        }
        Some(SwwcHeapScratch::new(num_parts, with_rle))
    }

    /// Returns a reusable heap SWWC staging buffer to this worker state.
    #[inline]
    pub(super) fn return_swwc_heap(&mut self, scratch: SwwcHeapScratch<K>) {
        self.swwc_heap = Some(scratch);
    }

    /// Pre-allocates L2 hash-table, key, hash, and accumulator capacity for up
    /// to `entries.min(self.l2_max_entries)` distinct groups, admitting the
    /// exact L2 capacity delta against [`Self::scatter_res`] BEFORE allocating.
    pub fn reserve_l2(&mut self, entries: usize) {
        if self.oom_err.is_some() {
            return;
        }
        let cap = entries.min(self.l2_max_entries);
        if cap == 0 {
            return;
        }
        let need_table = self.l2_table.is_empty() && self.l2_table.allocation_size() == 0;
        let table_bytes = if need_table {
            estimate_flat_tag_table_bytes(cap)
        } else {
            0
        };
        let keys_add = cap.saturating_sub(self.l2_keys.len());
        let hashes_add = cap.saturating_sub(self.l2_hashes.len());
        let acc_cap = cap.saturating_mul(self.num_aggs);
        let accs_add = acc_cap.saturating_sub(self.l2_accs.len());
        let est_delta = table_bytes
            .saturating_add(vec_growth_bytes_for(&self.l2_keys, keys_add))
            .saturating_add(vec_growth_bytes_for(&self.l2_hashes, hashes_add))
            .saturating_add(vec_growth_bytes_for(&self.l2_accs, accs_add));
        let before = self.l2_table.allocation_size()
            + self.l2_keys.capacity().saturating_mul(size_of::<K>())
            + self.l2_hashes.capacity().saturating_mul(size_of::<u64>())
            + self.l2_accs.capacity().saturating_mul(size_of::<AccSlot>());
        if est_delta > 0
            && let Some(res) = self.scatter_res.as_mut()
            && let Err(err) = res.try_grow(est_delta)
        {
            self.oom_err = Some(err);
            return;
        }
        if need_table {
            self.l2_table = FlatTagTable::with_capacity(cap);
        }
        self.l2_keys.reserve(keys_add);
        self.l2_hashes.reserve(hashes_add);
        self.l2_accs.reserve(accs_add);
        let after = self.l2_table.allocation_size()
            + self.l2_keys.capacity().saturating_mul(size_of::<K>())
            + self.l2_hashes.capacity().saturating_mul(size_of::<u64>())
            + self.l2_accs.capacity().saturating_mul(size_of::<AccSlot>());
        let actual_delta = after.saturating_sub(before);
        if let Some(res) = self.scatter_res.as_mut() {
            if actual_delta > est_delta {
                if let Err(err) = res.try_grow(actual_delta - est_delta) {
                    self.oom_err = Some(err);
                    self.l2_reserved_bytes = self.l2_reserved_bytes.saturating_add(est_delta);
                } else {
                    self.l2_reserved_bytes = self.l2_reserved_bytes.saturating_add(actual_delta);
                }
            } else {
                if est_delta > actual_delta {
                    let excess = est_delta - actual_delta;
                    res.shrink(excess.min(res.size()));
                }
                self.l2_reserved_bytes = self.l2_reserved_bytes.saturating_add(actual_delta);
            }
        }
    }

    /// Returns `true` if a deferred `ResourcesExhausted` error has been
    /// recorded during L2 or scatter memory pre-admission.
    #[inline]
    #[must_use]
    pub(crate) fn has_oom_err(&self) -> bool {
        self.oom_err.is_some()
    }

    /// Returns a mutable slice over the worker's flat row-major L2 accumulator
    /// slots (`l2_keys.len() * num_aggs`).
    #[inline]
    pub(crate) fn l2_accs_mut(&mut self) -> &mut [AccSlot] {
        &mut self.l2_accs
    }

    /// Returns the number of aggregate expressions per group (`aggs.len()`).
    #[inline]
    #[must_use]
    pub(crate) fn num_aggs(&self) -> usize {
        self.num_aggs
    }

    /// Returns the number of scatter pre-admission bytes currently held in
    /// [`Self::scatter_res`].
    #[inline]
    #[must_use]
    pub(crate) fn scatter_preadmit_bytes(&self) -> usize {
        self.scatter_res.as_ref().map_or(0, MemoryReservation::size)
    }

    /// Shrinks up to `bytes` from [`Self::scatter_res`], returning the actual
    /// number of bytes released.
    #[inline]
    pub(crate) fn shrink_scatter_preadmit(&mut self, bytes: usize) -> usize {
        let Some(res) = &mut self.scatter_res else {
            return 0;
        };
        let to_shrink = bytes.min(res.size());
        if to_shrink > 0 {
            res.shrink(to_shrink);
        }
        to_shrink
    }

    /// Retires staging and splits block and list storage from the outer directories when the worker holds
    /// non-zero bytes so [`super::super::memory::IngestReservationPool`] retains
    /// ownership through Phase 2 merge with zero transfer peak or gap.
    #[inline]
    pub(crate) fn take_scatter_reservation(&mut self) -> Option<TrackedReservation> {
        let res = self.scatter_res.as_ref()?;
        if let Some(scratch) = self.swwc_heap.take() {
            let bytes = scratch.allocated_bytes();
            drop(scratch);
            res.shrink(bytes);
        }
        let columns = self.scatter_parts[0].cols.len();
        let mut directories = Self::directory_bytes(self.scatter_parts.len(), columns);
        if columns != 0 {
            // A populated block takes its column descriptors into merge.
            for block in &self.scatter_parts {
                if !block.keys.is_empty() {
                    directories -= size_of_val(block.cols.as_slice());
                }
            }
        }
        let payload = res.size().saturating_sub(directories);
        (payload > 0).then(|| TrackedReservation::from_reservation(res.split(payload)))
    }

    /// Keeps the remaining directory charge live while assembly consumes
    /// the worker's outer vectors after the payload has been transferred.
    pub(in crate::oracle::vortex_engine) fn take_directory_reservation(
        &mut self,
    ) -> Option<MemoryReservation> {
        self.scatter_res.take()
    }

    /// Charges replacement capacity to the shared segment scratch before
    /// allocation. The old buffer stays covered until reallocation completes.
    ///
    /// # Errors
    ///
    /// Leaves the vector unchanged if the query pool refuses growth.
    #[inline]
    pub(super) fn try_reserve_scratch_vec<T>(
        &self,
        scratch: &mut Option<MemoryReservation>,
        vec: &mut Vec<T>,
        needed: usize,
    ) -> DataFusionResult<()> {
        if vec.capacity() >= needed {
            vec.clear();
            return Ok(());
        }
        let cur_bytes = vec.capacity().saturating_mul(size_of::<T>());
        let target_cap = needed.max(vec.capacity().saturating_mul(2));
        let new_bytes = target_cap.saturating_mul(size_of::<T>());
        if let Some(res) = &self.scatter_res {
            scratch
                .get_or_insert_with(|| res.new_empty())
                .try_grow(new_bytes)?;
        }
        vec.clear();
        vec.reserve_exact(target_cap);
        if let Some(res) = scratch
            && cur_bytes > 0
        {
            res.shrink(cur_bytes);
        }
        Ok(())
    }

    /// Takes and propagates any deferred `ResourcesExhausted` or cancellation
    /// error recorded during L2 flush, spill, or scatter block admission.
    ///
    /// # Errors
    ///
    /// Returns the recorded [`DataFusionError`] if a flush directory, spill
    /// write, cancellation check, or scatter block failed.
    #[inline]
    pub(crate) fn take_oom_err(&mut self) -> DataFusionResult<()> {
        if let Some(err) = self.oom_err.take() {
            return Err(err);
        }
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        Ok(())
    }

    /// Returns `true` when this worker has transitioned out of L2 pre-aggregation
    /// into partitioned scatter mode.
    #[inline]
    pub(crate) fn is_scattered(&self) -> bool {
        self.scattered_mode
    }

    /// Returns the maximum number of aggregate payload columns across all
    /// active and completed scatter blocks (always `0` for count-only scatter).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_scatter_payload_cols(&self) -> usize {
        self.scatter_parts
            .iter()
            .chain(self.completed_scatter_parts.iter().flatten())
            .map(|sp| sp.cols.len())
            .max()
            .unwrap_or(0)
    }

    /// Returns total scattered key entries across all active and completed
    /// scatter blocks.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_scattered_entries(&self) -> usize {
        self.scatter_parts
            .iter()
            .chain(self.completed_scatter_parts.iter().flatten())
            .map(|sp| sp.keys.len())
            .sum()
    }

    /// Counts routes before allocating either the temporary directory or its
    /// destinations. Existing lists stay charged until their replacements land.
    pub(super) fn flush_directory(
        &mut self,
        hashes: impl Iterator<Item = u64>,
    ) -> Option<(Option<MemoryReservation>, Vec<FlushedPart<K>>)> {
        if self.oom_err.is_some() {
            return None;
        }
        if self.l2_keys.is_empty() && self.l2_max_entries > 64 && self.l2_keys.capacity() == 0 {
            self.reserve_l2(self.l2_max_entries.min(512));
        }
        let parts = self.partition_plan.num_partitions();
        let mut counts = [0usize; 1 << crate::oracle::hash_partition::PARTITION_MAX_BITS];
        let counts = &mut counts[..parts];
        for hash in hashes {
            counts[self.partition_plan.partition_for_hash(hash)] += 1;
        }
        let directory = parts * size_of::<FlushedPart<K>>();
        let row_bytes = size_of::<K>() + self.num_aggs * size_of::<AccSlot>();
        let mut peak = directory;
        for (&count, list) in counts.iter().zip(&self.flushed_parts) {
            peak = peak.saturating_add(count.saturating_mul(row_bytes));
            if count != 0 && list.len() == list.capacity() {
                peak = peak.saturating_add(
                    list.len().saturating_mul(2).max(1) * size_of::<FlushedPart<K>>(),
                );
            }
        }
        let charge = if let Some(res) = &self.scatter_res {
            if let Err(err) = res.try_grow(peak) {
                self.oom_err = Some(err);
                return None;
            }
            Some(res.split(directory))
        } else {
            None
        };
        let mut by_part = Vec::with_capacity(parts);
        for (&count, list) in counts.iter().zip(&mut self.flushed_parts) {
            if count != 0 && list.len() == list.capacity() {
                let old = list.capacity() * size_of::<FlushedPart<K>>();
                list.reserve_exact(list.len().max(1));
                if let Some(res) = &self.scatter_res {
                    res.shrink(old);
                }
            }
            by_part.push(FlushedPart::new(
                Vec::with_capacity(count),
                Vec::with_capacity(count * self.num_aggs),
                self.depot.clone(),
            ));
        }
        Some((charge, by_part))
    }

    /// Appends pre-partitioned [`FlushedPart`] chunks (e.g. flushed from a
    /// `DenseU32Table`) into this worker's `flushed_parts`.
    pub(crate) fn push_flushed_parts(&mut self, by_part: Vec<FlushedPart<K>>) {
        for (p, chunk) in by_part.into_iter().enumerate() {
            if !chunk.keys.is_empty() {
                self.flushed_parts[p].push(chunk);
            }
        }
    }

    /// Records a deferred worker error without overwriting an earlier failure.
    #[inline]
    pub(super) fn record_err(&mut self, err: DataFusionError) {
        if self.oom_err.is_none() {
            self.oom_err = Some(err);
        }
    }

    /// Compares two keys using [`Self::cmp_scratch`], recording any front-coded
    /// resolution error into [`Self::oom_err`] and returning `None` on failure.
    #[inline]
    fn eq_key_or_record(&mut self, a: K, b: K, store: &StrStore<'_>) -> Option<bool> {
        match a.try_eq_key(b, store, &mut self.cmp_scratch) {
            Ok(eq) => Some(eq),
            Err(err) => {
                self.record_err(err);
                None
            }
        }
    }

    /// Probes L2 (RLE cache then hash table) for `(key, hash)`, recording any
    /// front-coded resolution error into [`Self::oom_err`].
    #[inline]
    fn probe_l2_or_record(&mut self, key: K, hash: u64, store: &StrStore<'_>) -> L2Probe {
        if let Some((last_k, last_slot)) = self.rle_last {
            match self.eq_key_or_record(last_k, key, store) {
                Some(true) => return L2Probe::Hit(last_slot),
                Some(false) => {}
                None => return L2Probe::Error,
            }
        }
        match super::super::key_layout::try_find_group_key(
            &self.l2_table,
            table_hash(hash),
            key,
            &self.l2_keys,
            Some((&self.l2_hashes, hash)),
            store,
            &mut self.cmp_scratch,
        ) {
            Ok(Some(slot)) => L2Probe::Hit(slot),
            Ok(None) => L2Probe::Miss,
            Err(err) => {
                self.record_err(err);
                L2Probe::Error
            }
        }
    }

    /// Compacts L2 into each partition's reusable [`FlushedPart`] while within budget.
    fn try_compact_l2_in_memory(&mut self, store: &StrStore<'_>) -> bool {
        match super::try_flush_and_compact_l2_count_only(
            &mut self.flushed_parts,
            (&self.l2_keys, &self.l2_hashes, &self.l2_accs),
            self.num_aggs,
            self.compact_in_memory_budget,
            &self.partition_plan,
            self.depot.as_ref(),
            (store, &mut self.cmp_scratch),
        ) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(err) => {
                self.record_err(err);
                return false;
            }
        }
        self.l2_table.clear();
        self.l2_keys.clear();
        self.l2_hashes.clear();
        self.l2_accs.clear();
        self.rle_last = None;
        true
    }

    /// Flushes the L2 table into per-partition [`FlushedPart`] chunks and
    /// transitions this worker into partitioned scatter mode.
    ///
    /// This is the single authoritative L2→scatter transition point, guaranteeing
    /// L2 entries are always flushed and L2 buffers released before scatter begins.
    #[inline]
    pub(crate) fn enter_scatter_mode(&mut self) {
        self.flush_l2_to_parts(false);
        self.scattered_mode = !self.has_oom_err();
    }

    /// Scatters one count-only row (`scattered_mode == true`, `cols.is_empty()`)
    /// directly into the runtime-partitioned RLE scatter buffers, rolling blocks
    /// at the logical record limit even if the depot returned a larger buffer.
    #[inline]
    pub(crate) fn scatter_count_only_row(&mut self, key: K, hash: u64, store: &StrStore<'_>) {
        let p = self.partition_plan.partition_for_hash(hash);
        if let Some(&last_k) = self.scatter_parts[p].keys.last()
            && !self.scatter_parts[p].run_lens.is_empty()
        {
            let Some(eq) = self.eq_key_or_record(last_k, key, store) else {
                return;
            };
            if eq {
                let last_rl = self.scatter_parts[p]
                    .run_lens
                    .last_mut()
                    .expect("non-empty run_lens");
                if *last_rl < u16::MAX {
                    *last_rl += 1;
                    return;
                }
            }
        }
        let part = &self.scatter_parts[p];
        if (part.keys.len() == self.block_records[1].min(part.keys.capacity())
            || (!part.keys.is_empty() && part.run_lens.is_empty()))
            && !self.roll_scatter_block(p, 1, true)
        {
            return;
        }
        let part = &mut self.scatter_parts[p];
        part.keys.push(key);
        part.run_lens.push(1);
    }

    /// Appends a non-RLE burst of `keys` to partition `p`, rolling the active
    /// scatter block if needed (or if the active block holds RLE `run_lens`)
    /// without allocating `run_lens`.
    #[inline]
    pub(crate) fn push_scatter_keys_burst(&mut self, p: usize, keys: &[K]) {
        self.push_scatter_burst(p, keys, None);
    }

    /// Appends an RLE burst of `(keys, run_lens)` to partition `p`, rolling
    /// the active scatter block if needed (or if the active block is non-RLE).
    #[inline]
    pub(crate) fn push_scatter_rle_burst(&mut self, p: usize, keys: &[K], run_lens: &[u16]) {
        self.push_scatter_burst(p, keys, Some(run_lens));
    }

    /// Fills the current block before rolling, keeping runs aligned with their keys
    /// even when a burst straddles a logical block boundary.
    #[inline]
    fn push_scatter_burst(&mut self, p: usize, keys: &[K], runs: Option<&[u16]>) {
        let records = self.block_records[usize::from(runs.is_some())];
        let mut start = 0;
        while start < keys.len() {
            if !self.roll_scatter_block(p, 1, runs.is_some()) {
                return;
            }
            let part = &mut self.scatter_parts[p];
            let end = keys.len().min(start + (records - part.keys.len()));
            part.keys.extend_from_slice(&keys[start..end]);
            if let Some(lengths) = runs {
                part.run_lens.extend_from_slice(&lengths[start..end]);
            }
            start = end;
        }
    }

    /// Ingests one count-only row (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`)
    /// into L2 or the runtime `PartitionPlan` RLE scatter buffers.
    ///
    /// Existing groups remain updatable when L2 is at capacity
    /// (`l2_keys.len() == l2_max_entries`); only a missing key that would
    /// exceed `l2_max_entries` flushes L2 and transitions into scatter mode.
    #[inline]
    pub fn ingest_count_only_row(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if !self.scattered_mode {
            if self.l2_keys.len() >= self.l2_max_entries {
                if self.oom_err.is_some() {
                    return;
                }
                let store = StrStore::single(local_dicts, arena.as_slice());
                match self.probe_l2_or_record(key, hash, &store) {
                    L2Probe::Error => return,
                    L2Probe::Hit(slot_idx) => {
                        self.rle_last = Some((key, slot_idx));
                        if self.num_aggs > 0 {
                            let base = slot_idx * self.num_aggs;
                            for ai in 0..self.num_aggs {
                                self.l2_accs[base + ai].add_count(1);
                            }
                        }
                        return;
                    }
                    L2Probe::Miss => {}
                }
                if self.compact_in_memory_budget > 0 && self.try_compact_l2_in_memory(&store) {
                    if let Some(slot_idx) =
                        self.l2_get_or_insert(key, hash, aggs, local_dicts, arena)
                        && self.num_aggs > 0
                    {
                        let base = slot_idx * self.num_aggs;
                        for ai in 0..self.num_aggs {
                            self.l2_accs[base + ai].add_count(1);
                        }
                    }
                    return;
                }
                self.enter_scatter_mode();
                self.scatter_count_only_row(key, hash, &store);
                return;
            }
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(1);
                }
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        self.scatter_count_only_row(key, hash, &store);
    }

    /// Ingests a compacted run of `run_len` identical count-only rows
    /// (`scatter_spec.cols.is_empty()`, no `COUNT(DISTINCT)`) into L2 or the
    /// runtime `PartitionPlan` RLE scatter buffers.
    ///
    /// In L2 mode this performs a single probe/insert and adds `run_len` to
    /// each count slot (transitioning to scatter mode via
    /// [`Self::enter_scatter_mode`] if `l2_max_entries` is reached). In scatter
    /// mode it coalesces into the partition's active RLE tail entry when
    /// possible and otherwise emits `u16::MAX`-bounded RLE entries while
    /// preserving [`Self::scatter_res`] pre-admission accounting.
    ///
    /// # Panics
    ///
    /// Panics only if an internal partition-index, `u16` clamping, or
    /// non-empty `run_lens` invariant is violated (unreachable for valid
    /// [`WorkerKeyState`] instances).
    #[inline]
    pub(crate) fn ingest_count_only_run(
        &mut self,
        key: K,
        hash: u64,
        mut run_len: u64,
        aggs: &[AggKind],
        local_dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if run_len == 0 {
            return;
        }
        if !self.scattered_mode {
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, local_dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(run_len);
                }
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
            }
            return;
        }
        let store = StrStore::single(local_dicts, arena.as_slice());
        let p = self.partition_plan.partition_for_hash(hash);
        if let Some(&last_k) = self.scatter_parts[p].keys.last()
            && !self.scatter_parts[p].run_lens.is_empty()
        {
            let Some(eq) = self.eq_key_or_record(last_k, key, &store) else {
                return;
            };
            if eq {
                let last_rl = self.scatter_parts[p]
                    .run_lens
                    .last_mut()
                    .expect("non-empty run_lens");
                let room = u64::from(u16::MAX - *last_rl);
                let absorb = run_len.min(room);
                if absorb > 0 {
                    *last_rl += u16::try_from(absorb).expect("clamped to u16");
                    run_len -= absorb;
                }
            }
        }
        while run_len > 0 {
            let chunk = u16::try_from(run_len.min(u64::from(u16::MAX))).expect("clamped to u16");
            let part = &self.scatter_parts[p];
            if (part.keys.len() == self.block_records[1].min(part.keys.capacity())
                || (!part.keys.is_empty() && part.run_lens.is_empty()))
                && !self.roll_scatter_block(p, 1, true)
            {
                return;
            }
            let part = &mut self.scatter_parts[p];
            part.keys.push(key);
            part.run_lens.push(chunk);
            run_len -= u64::from(chunk);
        }
    }

    /// Admits validity with the block before publishing keys. A nullable segment
    /// funds the entire logical block so later appends cannot grow its bitmap.
    fn roll_payload_block(&mut self, p: usize, rows: usize, resolved: ResolvedSegment<'_>) -> bool {
        use super::super::agg_state::validity_bytes;
        use arrow::{array::NullBufferBuilder, buffer::MutableBuffer};
        let cap = self.block_records[0];
        let block = &mut self.scatter_parts[p];
        let fresh = block.keys.len() + rows > cap.min(block.keys.capacity());
        let bytes = validity_bytes(cap);
        let needed = block
            .cols
            .iter_mut()
            .zip(resolved.cols)
            .filter_map(|(col, input)| {
                if input.needs_validity() && (fresh || col.validity_mut()?.is_none()) {
                    Some(bytes)
                } else {
                    None
                }
            })
            .sum::<usize>();
        if needed == 0 {
            return self.roll_scatter_block(p, rows, false);
        }
        if let Some(res) = &self.scatter_res
            && let Err(err) = res.try_grow(needed)
        {
            self.oom_err = Some(err);
            return false;
        }
        if !self.roll_scatter_block(p, rows, false) {
            if let Some(res) = &self.scatter_res {
                res.shrink(needed);
            }
            return false;
        }
        let block = &mut self.scatter_parts[p];
        let mut actual = 0;
        for (col, input) in block.cols.iter_mut().zip(resolved.cols) {
            if input.needs_validity()
                && let Some(slot @ None) = col.validity_mut()
            {
                let mut bitmap = NullBufferBuilder::new_from_buffer(MutableBuffer::new(bytes), 0);
                bitmap.append_n_non_nulls(block.keys.len());
                actual += bitmap.allocated_size();
                *slot = Some(bitmap);
            }
        }
        if actual < needed
            && let Some(res) = &self.scatter_res
        {
            res.shrink(needed - actual);
        }
        true
    }

    /// Pre-admits [`SPILL_IO_BUF_BYTES`] and opens [`Self::spill_store`] lazily
    /// through [`Self::disk_manager`] on first spill, recording [`Self::oom_err`]
    /// and returning `false` on cancellation, missing disk manager, admission
    /// refusal, or file creation error.
    fn ensure_spill_store(&mut self) -> bool {
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            self.oom_err = Some(DataFusionError::Execution("query cancelled".to_owned()));
            return false;
        }
        if self.spill_store.is_some() {
            return true;
        }
        let Some(disk_manager) = self.disk_manager.as_ref() else {
            self.oom_err = Some(DataFusionError::ResourcesExhausted(
                "spill requires a query DiskManager".to_owned(),
            ));
            return false;
        };
        if let Some(res) = self.scatter_res.as_mut()
            && let Err(err) = res.try_grow(SPILL_IO_BUF_BYTES)
        {
            self.oom_err = Some(err);
            return false;
        }
        match SpillStore::new(
            disk_manager,
            self.partition_plan.num_partitions(),
            self.scatter_res.as_mut(),
        ) {
            Ok(store) => {
                self.spill_store = Some(store);
                true
            }
            Err(err) => {
                if let Some(res) = self.scatter_res.as_mut() {
                    res.shrink(SPILL_IO_BUF_BYTES.min(res.size()));
                }
                self.oom_err = Some(err);
                false
            }
        }
    }

    /// Spills completed flushed and scattered chunks to the query-governed
    /// spill file and immediately drops their in-memory allocations so RAM is
    /// freed and [`Self::scatter_res`] shrinks back under the query memory pool.
    fn spill_completed_blocks(&mut self) -> usize {
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            self.oom_err = Some(DataFusionError::Execution("query cancelled".to_owned()));
            return 0;
        }
        let num_parts = self.partition_plan.num_partitions();
        let has_work = (0..num_parts).any(|p| {
            !self.flushed_parts[p].is_empty() || !self.completed_scatter_parts[p].is_empty()
        });
        if !has_work {
            return 0;
        }
        let num_aggs = self.num_aggs;
        if !self.ensure_spill_store() {
            return 0;
        }
        let cancel = self.cancel.as_ref();
        let mut freed = 0usize;
        for p in 0..num_parts {
            for mut chunk in self.flushed_parts[p].drain(..) {
                let bytes = chunk.allocated_bytes();
                if let Some(store) = self.spill_store.as_mut()
                    && let Err(err) =
                        store.write_flushed(p, &chunk, num_aggs, cancel, self.scatter_res.as_mut())
                {
                    self.oom_err = Some(err);
                    return freed;
                }
                chunk.depot = None;
                drop(chunk);
                if let Some(res) = self.scatter_res.as_mut()
                    && bytes > 0
                {
                    res.shrink(bytes.min(res.size()));
                }
                freed = freed.saturating_add(bytes);
            }
            for mut block in self.completed_scatter_parts[p].drain(..) {
                let bytes = block
                    .allocated_bytes()
                    .saturating_add(size_of_val(block.cols.as_slice()));
                if let Some(store) = self.spill_store.as_mut()
                    && let Err(err) =
                        store.write_scatter(p, &block, cancel, self.scatter_res.as_mut())
                {
                    self.oom_err = Some(err);
                    return freed;
                }
                block.depot = None;
                drop(block);
                if let Some(res) = self.scatter_res.as_mut()
                    && bytes > 0
                {
                    res.shrink(bytes.min(res.size()));
                }
                freed = freed.saturating_add(bytes);
            }
        }
        freed
    }

    /// Rolls the active scatter block for partition `p`, archiving the previous
    /// block into `completed_scatter_parts[p]` when full or switching between
    /// RLE and non-RLE scatter.
    ///
    /// Pre-admits the new block's exact byte capacity against [`Self::scatter_res`]
    /// (when configured) before checking out buffers from the pool-backed depot.
    /// Under constrained grants, spills completed blocks to disk (and spills
    /// and recycles the full active block in place for both RLE and non-RLE
    /// burst blocks) before returning OOM.
    #[inline]
    fn roll_scatter_block(&mut self, p: usize, needed: usize, with_rle: bool) -> bool {
        if self.oom_err.is_some() {
            return false;
        }
        let cur_empty = self.scatter_parts[p].keys.is_empty();
        let mode_mismatch = !cur_empty && (self.scatter_parts[p].run_lens.is_empty() == with_rle);
        let cap = self.block_records[usize::from(with_rle)];
        let cur_len = self.scatter_parts[p].keys.len();
        let cur_cap = self.scatter_parts[p].keys.capacity();
        if mode_mismatch || cur_len.saturating_add(needed) > cap.min(cur_cap) {
            if let Some(cancel) = self.cancel.as_ref() {
                #[cfg(any(test, feature = "test-support"))]
                SCATTER_CANCEL_POLLS.with(|polls| polls.set(polls.get() + 1));
                if cancel.is_cancelled() {
                    self.oom_err = Some(DataFusionError::Execution("query cancelled".to_owned()));
                    return false;
                }
            }
            let additional = 1 + usize::from(!cur_empty);
            let growth = vec_growth_bytes_for(&self.completed_scatter_parts[p], additional);
            let overlap = if growth > 0 {
                self.completed_scatter_parts[p].capacity() * size_of::<PartitionScatter<K>>()
            } else {
                0
            };
            let descriptors = if cur_empty {
                0
            } else {
                size_of_val(self.scatter_parts[p].cols.as_slice())
            };
            let need = PartitionScatter::<K>::estimate_capacity_bytes_in(
                &self.scatter_parts[p],
                cap,
                with_rle,
                self.depot.is_some(),
            );
            let total_need = need + descriptors + growth + overlap;
            let spill_headroom = if self.disk_manager.is_some() {
                if let Some(store) = self.spill_store.as_ref() {
                    store.next_offset_growth_bytes(p)
                } else {
                    spill_store_base_bytes(self.partition_plan.num_partitions())
                        .saturating_add(FRAME_INDEX_INIT_CAP * size_of::<(u64, u32)>())
                }
            } else {
                0
            };
            let admitted = if let Some(res) = self.scatter_res.as_mut() {
                let res_try = res.try_grow(total_need + spill_headroom);
                if res_try.is_ok() && spill_headroom > 0 {
                    res.shrink(spill_headroom);
                }
                res_try
            } else {
                Ok(())
            };
            if let Err(err) = admitted {
                let freed = self.spill_completed_blocks();
                if self.oom_err.is_some() {
                    return false;
                }
                if !cur_empty && !mode_mismatch && self.scatter_parts[p].cols.is_empty() {
                    if !self.ensure_spill_store() {
                        return false;
                    }
                    let cancel = self.cancel.as_ref();
                    let cur = &mut self.scatter_parts[p];
                    let write_res = if let Some(store) = self.spill_store.as_mut() {
                        if cur.run_lens.is_empty() {
                            store.write_scatter_keys(
                                p,
                                &cur.keys,
                                cancel,
                                self.scatter_res.as_mut(),
                            )
                        } else {
                            store.write_scatter_rle(
                                p,
                                &cur.keys,
                                &cur.run_lens,
                                cancel,
                                self.scatter_res.as_mut(),
                            )
                        }
                    } else {
                        Ok(())
                    };
                    if let Err(io_err) = write_res {
                        self.oom_err = Some(io_err);
                        return false;
                    }
                    cur.keys.clear();
                    cur.run_lens.clear();
                    return true;
                }
                if freed == 0 {
                    self.oom_err = Some(err);
                    return false;
                }
                if let Some(res) = self.scatter_res.as_mut()
                    && let Err(err2) = res.try_grow(total_need)
                {
                    self.oom_err = Some(err2);
                    return false;
                }
            }
            self.completed_scatter_parts[p].reserve(additional);
            if overlap > 0
                && let Some(res) = self.scatter_res.as_mut()
            {
                res.shrink(overlap);
            }
            let depot = self.depot.clone();
            let cur = &mut self.scatter_parts[p];
            if cur.keys.is_empty() {
                cur.allocate_buffers_in(cap, with_rle, depot);
            } else {
                let fresh = PartitionScatter::with_capacity_like_in(cur, cap, with_rle, depot);
                self.completed_scatter_parts[p].push(std::mem::replace(cur, fresh));
            }
        }
        true
    }

    /// Estimates heap bytes currently held by this worker state.
    pub(crate) fn allocated_bytes(&self) -> usize {
        #[cfg(test)]
        ACCOUNTING_VISITS.update(|n| n + self.scatter_parts.len());
        let l2 = self.l2_table.allocation_size()
            + self.l2_keys.capacity() * size_of::<K>()
            + self.l2_hashes.capacity() * size_of::<u64>()
            + self.l2_accs.capacity() * size_of::<AccSlot>();
        let flushed: usize = self
            .flushed_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<FlushedPart<K>>()
                    + v.iter().map(FlushedPart::allocated_bytes).sum::<usize>()
            })
            .sum();
        let completed_scatter: usize = self
            .completed_scatter_parts
            .iter()
            .map(|v| {
                v.capacity() * size_of::<PartitionScatter<K>>()
                    + v.iter()
                        .map(|block| block.allocated_bytes() + size_of_val(block.cols.as_slice()))
                        .sum::<usize>()
            })
            .sum();
        let active_scatter: usize = self
            .scatter_parts
            .iter()
            .map(PartitionScatter::allocated_bytes)
            .sum();
        let swwc_heap_bytes = self
            .swwc_heap
            .as_ref()
            .map_or(0, SwwcHeapScratch::allocated_bytes);
        let null_side: usize = self
            .null_acc
            .as_ref()
            .map_or(0, |v| v.capacity() * size_of::<AccSlot>());
        l2.saturating_add(Self::directory_bytes(
            self.scatter_parts.capacity(),
            self.scatter_parts[0].cols.len(),
        ))
        .saturating_add(flushed)
        .saturating_add(completed_scatter)
        .saturating_add(active_scatter)
        .saturating_add(swwc_heap_bytes)
        .saturating_add(null_side)
    }

    /// Runs Phase 1 L2 pre-aggregation over `keys_and_hashes`, returning the
    /// first row index `start_pos` that must be scattered (or
    /// `keys_and_hashes.len()` when all rows were consumed in L2).
    pub(crate) fn ingest_segment_l2(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) -> usize {
        if keys_and_hashes.is_empty() {
            return 0;
        }
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            if self.num_aggs > 1 {
                work.l2_slot_indices.clear();
                work.l2_slot_indices.reserve(keys_and_hashes.len());
                let mut overflowed = false;
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let Some(slot_idx) =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena)
                    else {
                        return keys_and_hashes.len();
                    };
                    work.l2_slot_indices
                        .push(u32::try_from(slot_idx).expect("L2 slot fits in u32"));
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= self.l2_max_entries {
                        overflowed = true;
                        break;
                    }
                }
                let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                AccSlot::update_l2_from_resolved(
                    &mut self.l2_accs,
                    aggs,
                    resolved,
                    &work.l2_slot_indices,
                    selection.prefix_slice(start_pos),
                    &store,
                );
                if overflowed {
                    self.enter_scatter_mode();
                }
            } else {
                for (pos, &(key, hash)) in keys_and_hashes.iter().enumerate() {
                    let Some(slot_idx) =
                        self.l2_get_or_insert(key, hash, aggs, scratch.local_dicts, scratch.arena)
                    else {
                        return keys_and_hashes.len();
                    };
                    if self.num_aggs > 0 {
                        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
                        let col = resolved.col_for_agg(0);
                        self.l2_accs[slot_idx].update_from_resolved(
                            &aggs[0],
                            col,
                            selection.row_at(pos),
                            &store,
                        );
                    }
                    start_pos = pos + 1;
                    if self.l2_keys.len() >= self.l2_max_entries {
                        self.enter_scatter_mode();
                        break;
                    }
                }
            }
            if !self.scattered_mode || start_pos >= keys_and_hashes.len() {
                return keys_and_hashes.len();
            }
        }
        start_pos
    }

    /// Unified segment ingestion core parameterized by [`RowSelection`] (dense
    /// `0..len` or filtered `&[u32]`), receiving an already-borrowed
    /// [`ResolvedSegment`] view.
    ///
    /// Preserves specialized contiguous vs selected scatter column operations
    /// and uses stack-resident [`IngestRleSwwcStage`] for count-only RLE scatter.
    pub(crate) fn ingest_segment_selection(
        &mut self,
        keys_and_hashes: &[(K, u64)],
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        let start_pos =
            self.ingest_segment_l2(keys_and_hashes, selection, resolved, aggs, scratch, work);
        if start_pos >= keys_and_hashes.len() {
            return;
        }

        self.scatter_tail(
            &keys_and_hashes[start_pos..],
            start_pos,
            selection,
            resolved,
            (scratch.local_dicts, scratch.arena),
            work,
        );
    }

    /// Admits every routing buffer before a block can publish keys or payloads.
    fn prepare_scatter_routes(&mut self, work: &mut SegmentWorkBufs, rows: usize) -> bool {
        if self.has_oom_err() {
            return false;
        }
        let parts = self.partition_plan.num_partitions();
        let result = (|| -> DataFusionResult<()> {
            self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.part_counts, parts)?;
            self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.part_indices, rows)?;
            if parts > 256 {
                self.try_reserve_scratch_vec(
                    &mut work.scratch_res,
                    &mut work.part_indices_u16,
                    rows,
                )?;
                self.try_reserve_scratch_vec(&mut work.scratch_res, &mut work.bank_rows, rows)?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            self.oom_err = Some(err);
            return false;
        }
        work.part_counts.resize(parts, 0);
        true
    }

    /// Scatters rows `start_pos..` (rows not consumed by L2) into the radix
    /// partition buffers: stack-staged count-only RLE or hoisted SoA column scatter.
    ///
    /// `tail_khs` holds the keys of exactly the unconsumed rows `start_pos..`.
    pub(crate) fn scatter_tail(
        &mut self,
        tail_khs: &[(K, u64)],
        start_pos: usize,
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        (dicts, arena): (&[BorrowedDict], &StrArena),
        work: &mut SegmentWorkBufs,
    ) {
        if resolved.cols.is_empty() {
            let store = StrStore::single(dicts, arena.as_slice());
            let Some(mut stage) = IngestRleSwwcStage::<K>::from_state(self) else {
                return;
            };
            for &(key, hash) in tail_khs {
                stage.push(key, hash, &store, self);
            }
            stage.flush(self);
        } else {
            let records = self.block_records[0];
            for (idx, tail_khs) in tail_khs.chunks(records).enumerate() {
                let start_pos = start_pos + idx * records;
                let num_parts = self.partition_plan.num_partitions();
                if !self.prepare_scatter_routes(work, tail_khs.len()) {
                    return;
                }
                if num_parts <= 256 {
                    for &(_, hash) in tail_khs {
                        let p = self.partition_plan.partition_for_hash(hash);
                        work.part_indices
                            .push(u8::try_from(p).expect("partition index fits in u8"));
                        work.part_counts[p] += 1;
                    }
                    for (p, &cnt) in work.part_counts.iter().enumerate() {
                        if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                            return;
                        }
                    }
                    for (&(key, _), &p) in tail_khs.iter().zip(work.part_indices.iter()) {
                        self.scatter_parts[usize::from(p)].keys.push(key);
                    }
                    match selection {
                        RowSelection::Dense => {
                            resolved.scatter_contiguous(
                                start_pos,
                                &work.part_indices,
                                &mut self.scatter_parts,
                            );
                        }
                        RowSelection::Selected(row_indices) => {
                            resolved.scatter_selected(
                                &row_indices[start_pos..start_pos + tail_khs.len()],
                                &work.part_indices,
                                &mut self.scatter_parts,
                            );
                        }
                    }
                } else {
                    for &(_, hash) in tail_khs {
                        let p = self.partition_plan.partition_for_hash(hash);
                        work.part_indices_u16
                            .push(u16::try_from(p).expect("partition index fits in u16"));
                        work.part_counts[p] += 1;
                    }
                    for (p, &cnt) in work.part_counts.iter().enumerate() {
                        if cnt > 0 && !self.roll_payload_block(p, cnt, resolved) {
                            return;
                        }
                    }
                    for (&(key, _), &p) in tail_khs.iter().zip(work.part_indices_u16.iter()) {
                        self.scatter_parts[usize::from(p)].keys.push(key);
                    }
                    self.scatter_cols_wide_banks(start_pos, selection, resolved, work);
                }
            }
        }
    }

    /// Scatters resolved payload columns across `256`-partition banks when
    /// `num_partitions > 256` (`512..=2,048`), reusing pre-allocated
    /// [`SegmentWorkBufs`] vectors with zero per-row heap allocation.
    fn scatter_cols_wide_banks(
        &mut self,
        start_pos: usize,
        selection: RowSelection<'_>,
        resolved: ResolvedSegment<'_>,
        work: &mut SegmentWorkBufs,
    ) {
        let num_parts = self.partition_plan.num_partitions();
        let num_banks = num_parts.div_ceil(256);
        for bank in 0..num_banks {
            let bank_start = bank * 256;
            let bank_end = (bank_start + 256).min(num_parts);
            let bank_has_rows = work.part_counts[bank_start..bank_end]
                .iter()
                .any(|&c| c > 0);
            if !bank_has_rows {
                continue;
            }
            work.bank_rows.clear();
            work.part_indices.clear();
            let bank_u16 = u16::try_from(bank).expect("bank index fits in u16");
            for (pos, &p16) in work.part_indices_u16.iter().enumerate() {
                if (p16 >> 8) == bank_u16 {
                    let row = match selection {
                        RowSelection::Dense => {
                            u32::try_from(start_pos + pos).expect("segment row fits in u32")
                        }
                        RowSelection::Selected(row_indices) => row_indices[start_pos + pos],
                    };
                    work.bank_rows.push(row);
                    work.part_indices.push((p16 & 0xFF) as u8);
                }
            }
            resolved.scatter_selected(
                &work.bank_rows,
                &work.part_indices,
                &mut self.scatter_parts[bank_start..bank_end],
            );
        }
    }

    /// Accumulates `NULL`-key rows for single-column nullable fixed keys into the
    /// dedicated 1-slot `null_acc` using the borrowed [`ResolvedSegment`] view.
    pub(crate) fn ingest_null_rows(
        &mut self,
        null_rows: &[u32],
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        scratch: &WorkerScratch<'_>,
    ) {
        if null_rows.is_empty() {
            return;
        }
        if self.null_acc.is_none() {
            self.null_acc = Some(aggs.iter().map(AccSlot::init).collect());
        }
        let accs = self.null_acc.as_mut().expect("null_acc initialized");
        let store = StrStore::single(scratch.local_dicts, scratch.arena.as_slice());
        for &r in null_rows {
            let r = r as usize;
            for (ai, kind) in aggs.iter().enumerate() {
                let col = resolved.col_for_agg(ai);
                accs[ai].update_from_resolved(kind, col, r, &store);
            }
        }
    }

    /// Ingests one pre-aggregated dictionary code run `(key, hash)` with
    /// `(active_idx, count)` into the worker's L2 table (reusing L2 allocations
    /// on flush), updating every aggregate slot from `pre_resolved` with zero
    /// per-code dictionary lookups.
    pub(crate) fn ingest_pre_resolved_dict_run(
        &mut self,
        key_hash: (K, u64),
        run: (Option<usize>, u64),
        aggs: &[AggKind],
        pre_resolved: &[PreResolvedDictAgg],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let (key, hash) = key_hash;
        let (active_idx, count) = run;
        if count == 0 {
            return;
        }
        let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
            return;
        };
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            if let Some(aidx) = active_idx {
                let store = StrStore::single(dicts, arena.as_slice());
                for (ai, pre) in pre_resolved.iter().enumerate() {
                    self.l2_accs[base + ai].update_from_pre_resolved_dict(pre, aidx, count, &store);
                }
            } else {
                // Null dictionary code: only CountStar increments; all other aggs ignore NULL.
                for (ai, kind) in aggs.iter().enumerate() {
                    if matches!(kind, AggKind::CountStar) {
                        self.l2_accs[base + ai].add_count(count);
                    }
                }
            }
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            self.flush_l2_to_parts(true);
        }
    }

    /// Merges one pre-folded compacted group `(key, hash, folded)` into the
    /// worker's L2 table (flushing L2 if full), avoiding redundant hashing and
    /// L2 probes across raw dictionary codes that share the same evaluated key.
    pub(crate) fn ingest_pre_folded_accs(
        &mut self,
        key: K,
        hash: u64,
        folded: &[AccSlot],
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
            return;
        };
        if self.num_aggs > 0 {
            let base = slot_idx * self.num_aggs;
            let store = StrStore::single(dicts, arena.as_slice());
            for (ai, kind) in aggs.iter().enumerate() {
                self.l2_accs[base + ai].merge(kind, folded[ai], &store);
            }
        }
        if self.l2_keys.len() >= self.l2_max_entries {
            self.flush_l2_to_parts(true);
        }
    }

    /// Ingests a pre-aggregated run `(key, hash, count)` for count-star / empty
    /// aggregates (used by L1 single-column dictionary code pre-aggregation).
    #[inline]
    pub(crate) fn ingest_count_run(
        &mut self,
        key: K,
        hash: u64,
        mut count: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) {
        if count == 0 {
            return;
        }
        if !self.scattered_mode {
            let Some(slot_idx) = self.l2_get_or_insert(key, hash, aggs, dicts, arena) else {
                return;
            };
            if self.num_aggs > 0 {
                let base = slot_idx * self.num_aggs;
                for ai in 0..self.num_aggs {
                    self.l2_accs[base + ai].add_count(count);
                }
            }
            if self.l2_keys.len() >= self.l2_max_entries {
                self.enter_scatter_mode();
            }
            return;
        }
        let p = self.partition_plan.partition_for_hash(hash);
        while count > 0 {
            let chunk = u16::try_from(count.min(u64::from(u16::MAX))).expect("clamped to u16");
            if self.scatter_parts[p].keys.len()
                == self.block_records[1].min(self.scatter_parts[p].keys.capacity())
                && !self.roll_scatter_block(p, 1, true)
            {
                return;
            }
            let part = &mut self.scatter_parts[p];
            part.keys.push(key);
            part.run_lens.push(chunk);
            count -= u64::from(chunk);
        }
    }

    /// Probes or inserts `(key, hash)` in the worker's L2 pre-aggregation table,
    /// using the RLE cache first. A pending refusal prevents even cached updates.
    #[inline]
    fn l2_get_or_insert(
        &mut self,
        key: K,
        hash: u64,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &StrArena,
    ) -> Option<usize> {
        if self.oom_err.is_some() {
            return None;
        }
        if self.l2_keys.is_empty() && self.l2_max_entries > 64 && self.l2_keys.capacity() == 0 {
            self.reserve_l2(self.l2_max_entries.min(512));
        }
        let store = StrStore::single(dicts, arena.as_slice());
        match self.probe_l2_or_record(key, hash, &store) {
            L2Probe::Error => return None,
            L2Probe::Hit(slot) => {
                self.rle_last = Some((key, slot));
                return Some(slot);
            }
            L2Probe::Miss => {}
        }
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let hashes_ref: &[u64] = &self.l2_hashes;
        let _ = self.l2_table.get_or_insert_with(
            th,
            |_| false,
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        self.l2_keys.push(key);
        self.l2_hashes.push(hash);
        if self.num_aggs > 0
            && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
        {
            self.l2_accs.reserve(self.num_aggs);
        }
        for kind in aggs {
            self.l2_accs.push(AccSlot::init(kind));
        }
        let slot = next_idx as usize;
        self.rle_last = Some((key, slot));
        Some(slot)
    }

    /// Flushes the worker's L2 table into per-partition [`FlushedPart`] chunks.
    ///
    /// When `keep_alloc` is `true`, retains the L2 table and vector capacities
    /// via `.clear()` so repeated L2 flushes avoid reallocation churn.
    pub(crate) fn flush_l2_to_parts(&mut self, keep_alloc: bool) {
        if self.l2_keys.is_empty() {
            return;
        }
        let hashes = std::mem::take(&mut self.l2_hashes);
        let directory = self.flush_directory(hashes.iter().copied());
        self.l2_hashes = hashes;
        let Some((_charge, mut by_part)) = directory else {
            return;
        };
        for (i, (&k, &h)) in self.l2_keys.iter().zip(&self.l2_hashes).enumerate() {
            let p = self.partition_plan.partition_for_hash(h);
            by_part[p].keys.push(k);
            if self.num_aggs > 0 {
                let base = i * self.num_aggs;
                by_part[p]
                    .accs
                    .extend_from_slice(&self.l2_accs[base..base + self.num_aggs]);
            }
        }
        self.push_flushed_parts(by_part);
        if keep_alloc {
            self.l2_table.clear();
            self.l2_keys.clear();
            self.l2_hashes.clear();
            self.l2_accs.clear();
        } else {
            self.l2_table = FlatTagTable::new();
            self.l2_keys = Vec::new();
            self.l2_hashes = Vec::new();
            self.l2_accs = Vec::new();
            let l2_freed = std::mem::take(&mut self.l2_reserved_bytes);
            if l2_freed > 0
                && let Some(res) = self.scatter_res.as_mut()
            {
                res.shrink(l2_freed.min(res.size()));
            }
        }
        self.rle_last = None;
    }

    /// Decodes any compressed `OnPair` [`super::super::german_str::GermanStr`]
    /// keys or distinct values inside this worker's already-flushed state into
    /// `ctx.arena` (tagged with `ctx.arena_id`) and re-routes moved rows to
    /// their true UTF-8 radix partition `0..plan.num_partitions`, adding
    /// `extra_base_bytes` to every reservation sync.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if `OnPair` decompression
    /// or memory reservation fails.
    pub(crate) fn redecode_compressed(
        &mut self,
        ctx: &mut RedecodeCtx<'_, '_>,
        tracked: &mut TrackedReservation,
        extra_base_bytes: usize,
    ) -> DataFusionResult<()> {
        let num_aggs = self.num_aggs;
        let plan = self.partition_plan;
        let num_parts = plan.num_partitions();
        let mut retained = self.allocated_bytes().saturating_add(extra_base_bytes);
        let stage_bytes = RedecodeStage::<FlushedPart<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            retained + ctx.arena.unreserved_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        // Append directly to final lists. Only the original prefix needs decoding.
        let original: Vec<_> = self.flushed_parts.iter().map(Vec::len).collect();
        for (p, count) in original.into_iter().enumerate() {
            for i in 0..count {
                let chunk = &mut self.flushed_parts[p][i];
                let before = chunk.allocated_bytes();
                let mut any_moved = false;
                let mut kept_keys = Vec::new();
                let mut kept_accs = Vec::new();
                for i in 0..chunk.keys.len() {
                    let k = chunk.keys[i];
                    let (new_k, new_h, changed) = k.redecode_compressed(
                        ctx.store,
                        ctx.decoder,
                        ctx.arena,
                        ctx.arena_id,
                        ctx.hasher,
                    )?;
                    let dst_p = if changed {
                        plan.partition_for_hash(new_h)
                    } else {
                        p
                    };
                    if dst_p != p {
                        if !any_moved {
                            tracked.reserve_list(&mut kept_keys, chunk.keys.len())?;
                            tracked.reserve_list(&mut kept_accs, chunk.accs.len())?;
                            kept_keys.extend_from_slice(&chunk.keys[..i]);
                            if num_aggs > 0 {
                                kept_accs.extend_from_slice(&chunk.accs[..i * num_aggs]);
                            }
                            any_moved = true;
                        }
                        let dest = stage.destination(dst_p, || {
                            FlushedPart::new(Vec::new(), Vec::new(), self.depot.clone())
                        });
                        tracked.reserve_list(&mut dest.keys, 1)?;
                        tracked.reserve_list(&mut dest.accs, num_aggs)?;
                        dest.keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            dest.accs
                                .extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if any_moved {
                        kept_keys.push(new_k);
                        if num_aggs > 0 {
                            let base = i * num_aggs;
                            kept_accs.extend_from_slice(&chunk.accs[base..base + num_aggs]);
                        }
                    } else if changed {
                        chunk.keys[i] = new_k;
                    }
                }
                if any_moved {
                    chunk.keys = kept_keys;
                    chunk.accs = kept_accs;
                    retained = retained - before + chunk.allocated_bytes();
                    for (dst_p, fp) in stage.drain() {
                        retained += fp.allocated_bytes();
                        let dst = &mut self.flushed_parts[dst_p];
                        retained += vec_growth_bytes_for(dst, 1);
                        tracked.reserve_list(dst, 1)?;
                        dst.push(fp);
                    }
                }
                self.sync_redecode_bytes(
                    tracked,
                    retained + ctx.arena.unreserved_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        drop(stage);
        let stage_bytes = RedecodeStage::<PartitionScatter<K>>::directory_bytes(num_parts);
        self.sync_redecode_bytes(
            tracked,
            retained + ctx.arena.unreserved_bytes() + stage_bytes,
            false,
        )?;
        let mut stage = RedecodeStage::new(num_parts);
        let original: Vec<_> = self.completed_scatter_parts.iter().map(Vec::len).collect();
        for (p, completed) in original.into_iter().enumerate() {
            for index in 0..=completed {
                let block = if index == completed {
                    &mut self.scatter_parts[p]
                } else {
                    &mut self.completed_scatter_parts[p][index]
                };
                if block.keys.is_empty() {
                    continue;
                }
                let before = block.allocated_bytes();
                ctx.redecode_scatter_block(p, plan, block, &mut stage, tracked)?;
                retained = retained - before + block.allocated_bytes();
                for (dst, moved) in stage.drain() {
                    retained += moved.allocated_bytes() + size_of_val(moved.cols.as_slice());
                    let list = &mut self.completed_scatter_parts[dst];
                    let additional = 1 + usize::from(!self.scatter_parts[dst].keys.is_empty());
                    retained += vec_growth_bytes_for(list, additional);
                    tracked.reserve_list(list, additional)?;
                    list.push(moved);
                }
                self.sync_redecode_bytes(
                    tracked,
                    retained + ctx.arena.unreserved_bytes() + stage_bytes,
                    false,
                )?;
            }
        }
        drop(stage);
        self.sync_redecode_bytes(tracked, retained + ctx.arena.unreserved_bytes(), true)
    }

    /// Reconciles `tracked` alongside [`Self::scatter_res`] during
    /// mixed-dictionary redecoding so `tracked.reserved() + scatter_res.size() == target_bytes`
    /// with zero double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing `tracked`
    /// exceeds the query memory pool.
    fn sync_redecode_bytes(
        &mut self,
        tracked: &mut TrackedReservation,
        target_bytes: usize,
        exact: bool,
    ) -> DataFusionResult<()> {
        let pre = self.scatter_preadmit_bytes();
        let remaining_pre = if pre > target_bytes {
            let shrunk = self.shrink_scatter_preadmit(pre - target_bytes);
            pre.saturating_sub(shrunk)
        } else {
            pre
        };
        let tracked_target = target_bytes.saturating_sub(remaining_pre);
        if exact {
            tracked.sync_exact(tracked_target)
        } else {
            tracked.sync(tracked_target)
        }
    }

    /// Flushes any remaining L2 entries, seals any active disk spill run into a
    /// read-only [`super::SealedSpillRun`] without materializing spilled frames
    /// in RAM, tags all arena-backed [`super::super::german_str::GermanStr`]s
    /// with `worker_idx`, and returns the runtime-planned partition chunks for
    /// merge handoff.
    ///
    /// # Errors
    ///
    /// Propagates any deferred OOM, cancellation, or spill flush/finish error.
    pub fn finish(
        mut self,
        worker_idx: u16,
        aggs: &[AggKind],
    ) -> DataFusionResult<FinishedWorkerParts<K>> {
        self.take_oom_err()?;
        self.flush_l2_to_parts(false);
        self.take_oom_err()?;
        let spill = if let Some(spill) = self.spill_store.take() {
            let sealed = spill.finish_writing(
                worker_idx,
                self.cancel.as_ref(),
                self.scatter_res.as_mut(),
            )?;
            if let Some(res) = self.scatter_res.as_mut() {
                res.shrink(SPILL_IO_BUF_BYTES.min(res.size()));
            }
            Some(Arc::new(sealed))
        } else {
            None
        };
        for part_chunks in &mut self.flushed_parts {
            for chunk in part_chunks.iter_mut() {
                for k in &mut chunk.keys {
                    *k = k.tag_arena_id(worker_idx);
                }
                if self.num_aggs > 0 {
                    for g in 0..chunk.keys.len() {
                        let base = g * self.num_aggs;
                        for (ai, kind) in aggs.iter().enumerate() {
                            chunk.accs[base + ai].tag_arena_id(kind, worker_idx);
                        }
                    }
                }
            }
        }
        for (p, mut active) in self.scatter_parts.into_iter().enumerate() {
            for sp in &mut self.completed_scatter_parts[p] {
                sp.tag_arena_id(worker_idx);
            }
            if !active.keys.is_empty() {
                active.tag_arena_id(worker_idx);
                self.completed_scatter_parts[p].push(active);
            }
        }
        if let Some(accs) = self.null_acc.as_mut() {
            for (ai, kind) in aggs.iter().enumerate() {
                accs[ai].tag_arena_id(kind, worker_idx);
            }
        }
        Ok(FinishedWorkerParts {
            flushed: self.flushed_parts,
            scattered: self.completed_scatter_parts,
            spill,
            null_acc: self.null_acc,
        })
    }
}

mod fixed;

impl WorkerKeyState<HashedGermanStr> {
    /// Ingests one dense composite segment directly from resolved fixed words
    /// and dictionary handles.
    ///
    /// Each row is probed once against the L2 table by `(hash, exact
    /// cross-dictionary equality)`; adjacent identical rows reuse the previous
    /// hash and slot. An owned arena record is allocated only when a probe
    /// misses and inserts a new group. Supported aggregate states (`Empty`,
    /// `CountStar`, `FixedOps`) are updated directly inside the single-probe
    /// loop without staging slot indices; unsupported layouts (`MinBytes` /
    /// `MaxBytes`) retain the exact columnar fallback. When the L2 table
    /// overflows (high-cardinality input), the remaining rows bypass L2 into the
    /// radix scatter buffers carrying their hashes.
    ///
    /// `tail_khs` is reusable scratch for the scattered tail keys.
    #[allow(
        clippy::too_many_arguments,
        reason = "composite ingest threads the resolved rows, layout, ingest plan, key words, aggregate view, scratch, and counters of one segment"
    )]
    pub(crate) fn ingest_composite_segment(
        &mut self,
        rows: &CompositeRows,
        layout: CompositeLayout,
        plan: &FixedIngestPlan,
        fixed_keys: &[u128],
        resolved: ResolvedSegment<'_>,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &mut StrArena,
        work: &mut SegmentWorkBufs,
        tail_khs: &mut Vec<(HashedGermanStr, u64)>,
        stats: &mut CompositeIngestStats,
    ) {
        let n = rows.len();
        stats.rows = stats.rows.saturating_add(n);
        if n == 0 {
            return;
        }
        let mut start_pos = 0usize;
        if !self.scattered_mode {
            let mut overflowed = false;
            let mut prev_slot = 0usize;
            match plan {
                FixedIngestPlan::Empty => {
                    for r in 0..n {
                        if !rows.same_as_prev(fixed_keys, r) {
                            if self.l2_keys.len() >= self.l2_max_entries {
                                overflowed = true;
                                break;
                            }
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            prev_slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                        }
                        let _ = prev_slot;
                        start_pos = r + 1;
                    }
                }
                FixedIngestPlan::CountStar => {
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            if self.l2_keys.len() >= self.l2_max_entries {
                                overflowed = true;
                                break;
                            }
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        self.l2_accs[slot].lo = self.l2_accs[slot].lo.wrapping_add(1);
                        start_pos = r + 1;
                    }
                }
                FixedIngestPlan::FixedOps(ops) => {
                    let num_aggs = self.num_aggs;
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            if self.l2_keys.len() >= self.l2_max_entries {
                                overflowed = true;
                                break;
                            }
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        let base = slot * num_aggs;
                        let group_accs = &mut self.l2_accs[base..base + num_aggs];
                        for &op in ops {
                            op.update_row(group_accs, resolved, r);
                        }
                        start_pos = r + 1;
                    }
                }
                FixedIngestPlan::Generic => {
                    work.l2_slot_indices.clear();
                    work.l2_slot_indices.reserve(n);
                    for r in 0..n {
                        let slot = if rows.same_as_prev(fixed_keys, r) {
                            prev_slot
                        } else {
                            if self.l2_keys.len() >= self.l2_max_entries {
                                overflowed = true;
                                break;
                            }
                            let probe = rows.probe_at(fixed_keys, r);
                            stats.hashes = stats.hashes.saturating_add(1);
                            stats.probes = stats.probes.saturating_add(1);
                            let slot = self.l2_probe_composite(
                                rows, layout, probe, r, aggs, dicts, arena, stats,
                            );
                            prev_slot = slot;
                            slot
                        };
                        work.l2_slot_indices
                            .push(u32::try_from(slot).expect("L2 slot fits in u32"));
                        start_pos = r + 1;
                    }
                    let store = StrStore::single(dicts, arena.as_slice());
                    AccSlot::update_l2_from_resolved(
                        &mut self.l2_accs,
                        aggs,
                        resolved,
                        &work.l2_slot_indices,
                        RowSelection::Dense.prefix_slice(start_pos),
                        &store,
                    );
                }
            }
            if overflowed {
                self.enter_scatter_mode();
            }
            if start_pos >= n {
                return;
            }
        }
        rows.materialize_tail(layout, fixed_keys, start_pos, arena, stats, tail_khs);
        self.scatter_tail(
            tail_khs,
            start_pos,
            RowSelection::Dense,
            resolved,
            (dicts, arena),
            work,
        );
    }

    /// Probes the L2 table for composite row `r` and returns its slot, building
    /// the owned arena record only when the probe misses.
    #[inline]
    #[allow(
        clippy::too_many_arguments,
        reason = "one probe threads rows, layout, identity, row index, aggregates, scratch, and counters"
    )]
    fn l2_probe_composite(
        &mut self,
        rows: &CompositeRows,
        layout: CompositeLayout,
        probe: CompositeProbe,
        r: usize,
        aggs: &[AggKind],
        dicts: &[BorrowedDict],
        arena: &mut StrArena,
        stats: &mut CompositeIngestStats,
    ) -> usize {
        let hash = probe.hash();
        let th = table_hash(hash);
        let next_idx = u32::try_from(self.l2_keys.len()).expect("L2 keys fit in u32");
        let (idx, inserted) = {
            let store = StrStore::single(dicts, arena.as_slice());
            let keys_ref: &[HashedGermanStr] = &self.l2_keys;
            let hashes_ref: &[u64] = &self.l2_hashes;
            let (&mut idx, inserted) = self.l2_table.get_or_insert_with(
                th,
                |&slot| {
                    let s = slot as usize;
                    hashes_ref[s] == hash
                        && rows.eq_stored(layout, probe, r, keys_ref[s].str, &store)
                },
                |&slot| table_hash(hashes_ref[slot as usize]),
                || next_idx,
            );
            (idx, inserted)
        };
        if inserted {
            let key = rows.materialize(layout, probe, r, arena);
            stats.arena_records = stats.arena_records.saturating_add(1);
            self.l2_keys.push(key);
            self.l2_hashes.push(hash);
            if self.num_aggs > 0
                && self.l2_accs.len().saturating_add(self.num_aggs) > self.l2_accs.capacity()
            {
                self.l2_accs.reserve(self.num_aggs);
            }
            for kind in aggs {
                self.l2_accs.push(AccSlot::init(kind));
            }
        }
        idx as usize
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<K: GroupKey> WorkerKeyState<K> {
    /// Enables in-memory L2 compaction up to `budget_bytes` before scattering.
    #[must_use]
    pub fn with_compact_in_memory_budget(mut self, budget_bytes: usize) -> Self {
        self.compact_in_memory_budget = budget_bytes;
        self
    }

    /// Overrides the worker-local L2 hash table entry bound, allowing sparse
    /// fixed-width numeric keys to stay in direct bounded-hash L2 mode within
    /// the per-worker dense memory budget before transitioning to radix
    /// scatter. When `max_entries == 0`, transitions immediately to scatter
    /// mode so even a single oversized group is never forced into L2.
    #[inline]
    #[must_use]
    pub fn with_l2_max_entries(mut self, max_entries: usize) -> Self {
        self.l2_max_entries = max_entries;
        self.scattered_mode = max_entries == 0;
        self
    }

    /// Recomputes the worker's L2 distinct-entry threshold from an explicit
    /// admitted byte budget `budget_bytes` using [`l2_max_entries_for_budget`].
    #[inline]
    #[must_use]
    pub fn with_l2_budget_bytes(mut self, budget_bytes: usize) -> Self {
        let cap = l2_max_entries_for_budget(
            size_of::<K>(),
            self.num_aggs,
            self.partition_plan.num_partitions(),
            budget_bytes,
        );
        self.l2_max_entries = cap;
        self.scattered_mode = cap == 0;
        self
    }

    /// Returns the currently configured L2 distinct-entry capacity.
    #[inline]
    #[must_use]
    pub const fn l2_max_entries(&self) -> usize {
        self.l2_max_entries
    }
}

#[cfg(test)]
thread_local! {
    /// Directory entries initialized for staging or revisited by full worker accounting.
    static ACCOUNTING_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Cancellation-token polls evaluated at scatter block rollover boundaries.
    static SCATTER_CANCEL_POLLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(feature = "test-support")]
mod test_support_entry;
#[cfg(feature = "test-support")]
pub use test_support_entry::{ScatterCancellationObservation, observe_scatter_cancellation};

#[cfg(test)]
mod tests;
