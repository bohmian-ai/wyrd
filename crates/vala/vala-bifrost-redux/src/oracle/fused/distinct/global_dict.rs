use super::{
    Arc, ArenaStr, BoundedPairInsert, ByteArena, CancellationToken, DISTINCT_SWWC_BURST,
    DataFusionError, DataFusionResult, DedupContext, DictCodeRef, DictComparisonScratch,
    DictOwnerRuns, DictRegistry, DistinctPair, DistinctPairBuckets, FlatTagTable, HashSet,
    IngestBudget, IngestReservationPool, InlineOrHeap, LOCAL_DEDUP_BYPASS_MISS_STREAK,
    LOCAL_DEDUP_DIRECT_SLOTS, LOCAL_DEDUP_REPROBE_INTERVAL, LOCAL_DEDUP_REPROBE_WINDOW,
    OWNER_RUN_PARTITIONS, OWNER_RUN_SUB_BUCKETS, OwnerRunKey, PairScratch, PartitionPlan,
    SWWC_STACK_PARTITIONS, SubSplitFilter, TrackedReservation, estimate_flat_tag_table_bytes,
    flat_tag_table_insert_headroom, max_fitting_owner_entries, table_hash, vec_growth_bytes_for,
    vec_realloc_peak_bytes_for,
};
#[cfg(test)]
use super::{
    AtomicUsize, OWNER_REGION_DISTINCT_FOLDS, OWNER_REGION_DISTINCT_SUBDIVISIONS,
    OWNER_TABLE_GROWTH_EVENTS, Ordering, SCRATCH_BUILDS, flat_tag_table_next_growth_peak,
    observe_source_slice,
};

/// Compact 16-byte global `COUNT(DISTINCT str)` dictionary entry scattered into
/// radix partitions with zero [`ByteArena`] byte copying.
#[derive(Clone, Copy, Debug)]
pub(super) struct GlobalDictEntry {
    /// Precomputed 64-bit hash of the dictionary entry's bytes.
    pub(super) val_hash: u64,
    /// Immutable `(dict_id, code)` reference resolved only on hash match.
    pub(super) code_ref: DictCodeRef,
}

const _: () = assert!(size_of::<GlobalDictEntry>() == 16);

impl GlobalDictEntry {
    /// Zero placeholder used to initialize stack SWWC staging slots.
    pub(super) const ZERO: Self = Self {
        val_hash: 0,
        code_ref: DictCodeRef::NULL,
    };
}

/// Adaptive direct-mapped dedup front for 16-byte [`GlobalDictEntry`] streams.
/// Absorbs cross-slice duplicates in `O(1)` before scatter and enters adaptive
/// bypass mode on high-cardinality unique streams after
/// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive misses.
pub(super) struct GlobalDictDedupFront {
    /// Lazily allocated direct-mapped slots (`val_hash == 0` means empty).
    pub(super) slots: Vec<GlobalDictEntry>,
    /// Consecutive misses since last hit.
    miss_streak: u32,
    /// Remaining entries to skip probing while in adaptive bypass mode.
    bypass_remaining: u32,
    /// Reusable left/right front-coded comparison scratch.
    cmp_scratch: DictComparisonScratch,
    /// Duplicates absorbed before SWWC scatter.
    #[cfg(test)]
    pub(super) hits: usize,
    /// Distinct slots populated at least once.
    #[cfg(test)]
    pub(super) occupied: usize,
    /// Slot overwrites on collision.
    #[cfg(test)]
    pub(super) evictions: usize,
    /// Entries that skipped probing due to adaptive bypass mode.
    #[cfg(test)]
    pub(super) probes_skipped: usize,
}

impl GlobalDictDedupFront {
    /// Creates an empty [`GlobalDictDedupFront`] with zero upfront allocation.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            cmp_scratch: DictComparisonScratch::new(),
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            occupied: 0,
            #[cfg(test)]
            evictions: 0,
            #[cfg(test)]
            probes_skipped: 0,
        }
    }

    /// Fast warm-path probe/update once `self.slots` is already initialized.
    ///
    /// # Errors
    ///
    /// Propagates front-coded dictionary comparison errors from
    /// [`DictRegistry::try_eq_ref`].
    #[inline]
    fn try_absorb_warm(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
    ) -> DataFusionResult<bool> {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return Ok(false);
        }
        let nz_hash = if entry.val_hash == 0 {
            1
        } else {
            entry.val_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let slot = &mut self.slots[slot_idx];
        if slot.val_hash == nz_hash
            && dicts.try_eq_ref(slot.code_ref, entry.code_ref, &mut self.cmp_scratch)?
        {
            self.miss_streak = 0;
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(true);
        }
        #[cfg(test)]
        {
            if slot.val_hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = GlobalDictEntry {
            val_hash: nz_hash,
            code_ref: entry.code_ref,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        Ok(false)
    }

    /// Probes or updates the direct-mapped slot for `entry`, resolving bytes
    /// from `dicts` only on hash match.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy table allocation
    /// exceeds `budget`.
    #[inline]
    fn try_absorb(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if !self.slots.is_empty() {
            return self.try_absorb_warm(entry, dicts);
        }
        let nz_hash = if entry.val_hash == 0 {
            1
        } else {
            entry.val_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let front_bytes = LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<GlobalDictEntry>());
        if pending_block_bytes > 0 {
            budget.reservation.try_grow_to(
                budget
                    .accounted
                    .saturating_add(front_bytes)
                    .saturating_add(pending_block_bytes),
            )?;
        }
        budget.pre_admit(front_bytes)?;
        self.slots = vec![GlobalDictEntry::ZERO; LOCAL_DEDUP_DIRECT_SLOTS];
        self.slots[slot_idx] = GlobalDictEntry {
            val_hash: nz_hash,
            code_ref: entry.code_ref,
        };
        self.miss_streak = 1;
        #[cfg(test)]
        {
            self.occupied = 1;
        }
        Ok(false)
    }

    /// Releases the direct-mapped table before merge begins.
    fn release(&mut self) {
        self.slots = Vec::new();
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Returns heap bytes currently retained by this dedup front.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>())
    }
}

/// Exact heap bytes of `Arc<Vec<OwnerRunRef>>` inner allocation
/// (`strong + weak` counts plus `Vec<OwnerRunRef>` header).
pub(super) const ARC_OWNER_RUN_VEC_INNER_BYTES: usize =
    size_of::<Vec<OwnerRunRef>>() + 2 * size_of::<usize>();

/// Estimates actual `hashbrown` backing bytes for a `HashSet<OwnerRunKey>` of
/// logical capacity `cap`:
/// `(cap * 8 / 7).next_power_of_two() * (size_of::<OwnerRunKey>() + 1) + 16`.
#[inline]
#[must_use]
pub(super) fn hashset_owner_run_key_bytes(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap.saturating_mul(8).div_ceil(7).max(4).next_power_of_two();
    buckets
        .saturating_mul(size_of::<OwnerRunKey>().saturating_add(1))
        .saturating_add(16)
}

/// Pair of a registered [`DictRegistry`] `dict_id` and its immutable prepared
/// [`DictOwnerRuns`].
pub(super) type OwnerRunRef = (u32, Arc<DictOwnerRuns>);

/// Output of [`GlobalDictStream::finish`]: dynamic per-partition blocks plus
/// `O(1)`-admitted immutable owner runs.
type GlobalDictFinishParts = (Vec<Vec<Vec<GlobalDictEntry>>>, Vec<OwnerRunRef>);

/// Optional callback invoked for each unique deduplicated byte slice in
/// `Partial` mode.
type UniqueBytesCallback<'a> = &'a mut dyn FnMut(&[u8]) -> DataFusionResult<()>;

/// Worker-local runtime-partitioned stream of compact 16-byte
/// [`GlobalDictEntry`] items plus `O(1)`-admitted immutable [`DictOwnerRuns`]
/// for zero-copy global `COUNT(DISTINCT str)` full-dictionary domains.
pub(super) struct GlobalDictStream {
    /// Runtime hash-partitioning plan shared across ingest and merge.
    pub(super) plan: PartitionPlan,
    /// Wide staging reused across tiles.
    bursts: Vec<[GlobalDictEntry; DISTINCT_SWWC_BURST]>,
    /// Valid entries per burst.
    lengths: Vec<u8>,
    /// At least one full domain used this physical stream.
    pub(super) admitted: bool,
    /// Adaptive dedup front absorbing cross-slice duplicates before scatter.
    pub(super) dedup_front: GlobalDictDedupFront,
    /// Completed blocks per radix partition.
    pub(super) completed_parts: Vec<Vec<Vec<GlobalDictEntry>>>,
    /// Active block per radix partition.
    pub(super) active_parts: Vec<Vec<GlobalDictEntry>>,
    /// Pre-bucketed immutable dictionary-owner runs paired with their
    /// registered `dict_id` in [`DictRegistry`].
    pub(super) owner_runs: Vec<(u32, Arc<DictOwnerRuns>)>,
    /// `O(1)` deduplication set of admitted [`OwnerRunKey`]s (deduplicates even
    /// across evicted-and-rebuilt runs of the same dictionary).
    owner_run_keys: HashSet<OwnerRunKey>,
    /// Running total of heap bytes in `completed_parts`.
    completed_bytes: usize,
    /// Running total of heap bytes in `active_parts` for `O(1)` accounting.
    active_bytes: usize,
    /// Total entries scattered into partition blocks.
    #[cfg(test)]
    pub(super) scattered_entries: usize,
}

/// Transfers blocks without copying payloads. Only the source index expires.
///
/// # Errors
/// Returns a refusal before growing the destination list.
pub(super) fn append_blocks<T>(
    dst: &mut Vec<Vec<T>>,
    src: Vec<Vec<T>>,
    charge: &mut TrackedReservation,
    ingest: &IngestReservationPool,
) -> DataFusionResult<()> {
    let backing = src.capacity() * size_of::<Vec<T>>();
    charge.reserve_list(dst, src.len())?;
    dst.extend(src);
    ingest.release(backing);
    Ok(())
}

/// Reserve a descriptor for every new block, including the active tail.
/// Finalization can then transfer the tail without allocating.
///
/// # Errors
/// Refuses the payload and descriptor peak before changing either buffer.
pub(super) fn admit_blocks<T>(
    list: &mut Vec<Vec<T>>,
    count: usize,
    bytes: usize,
    budget: Option<&mut IngestBudget<'_>>,
) -> DataFusionResult<usize> {
    let old = list
        .capacity()
        .checked_mul(size_of::<Vec<T>>())
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter descriptor capacity overflow".to_owned())
        })?;
    let peak = vec_realloc_peak_bytes_for(list, count);
    let total = bytes.checked_add(peak).ok_or_else(|| {
        DataFusionError::ResourcesExhausted("scatter admission byte count overflow".to_owned())
    })?;
    if let Some(budget) = budget {
        budget.pre_admit(total)?;
        list.reserve(count);
        if peak != 0 {
            budget.release_transient(old);
        }
    } else {
        list.reserve(count);
    }
    Ok(list.capacity() * size_of::<Vec<T>>() - old)
}

#[cfg(test)]
/// Physical writes to partition payloads across all ingest and merge threads.
pub(super) static BLOCK_WRITES: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
thread_local! {
    /// Per-thread physical writes to partition payloads.
    static THREAD_BLOCK_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Per-thread global allocator stats observed at scatter payload slab allocation sites.
    static THREAD_SCATTER_PAYLOAD_ALLOCS: std::cell::Cell<crate::oracle::fused::test_support::AllocStats> =
        const { std::cell::Cell::new(crate::oracle::fused::test_support::AllocStats::ZERO) };
}

/// Resets per-thread scatter payload allocation and write counters.
#[cfg(test)]
pub(super) fn reset_thread_scatter_metrics() {
    THREAD_BLOCK_WRITES.with(|c| c.set(0));
    THREAD_SCATTER_PAYLOAD_ALLOCS
        .with(|c| c.set(crate::oracle::fused::test_support::AllocStats::ZERO));
}

/// Returns `(physical_writes, payload_alloc_stats)` recorded on the current thread.
#[cfg(test)]
pub(super) fn snapshot_thread_scatter_metrics()
-> (usize, crate::oracle::fused::test_support::AllocStats) {
    (
        THREAD_BLOCK_WRITES.with(std::cell::Cell::get),
        THREAD_SCATTER_PAYLOAD_ALLOCS.with(std::cell::Cell::get),
    )
}

thread_local! {
    /// Nesting depth of active merge-phase execution on the current thread.
    static MERGE_RESCATTER_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of pairs physically written through [`write_block`] (including
    /// [`append_scatter_burst`]) while a merge-phase scope is active on this
    /// thread.
    static MERGE_RESCATTER_WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// RAII scope marking the current thread as executing merge-phase work so
/// every physical destination write through [`write_block`] or
/// [`append_scatter_burst`] is counted as a merge-side rescatter write.
pub(in crate::oracle::fused) struct MergeRescatterScope {
    /// Previous nesting depth restored on drop.
    prev_depth: usize,
    /// Previous accumulated count preserved across nested scopes.
    prev_writes: u64,
}

impl MergeRescatterScope {
    /// Enters a merge-phase rescatter tracking scope on the current thread.
    pub(in crate::oracle::fused) fn enter() -> Self {
        let prev_depth = MERGE_RESCATTER_DEPTH.with(|d| {
            let prev = d.get();
            d.set(prev.saturating_add(1));
            prev
        });
        let prev_writes = MERGE_RESCATTER_WRITES.with(|c| c.replace(0));
        Self {
            prev_depth,
            prev_writes,
        }
    }

    /// Drains merge-side physical pair writes recorded on this thread since
    /// entering this scope or the last drain.
    pub(super) fn drain(&self) -> u64 {
        MERGE_RESCATTER_WRITES.with(|c| c.replace(0))
    }

    /// Runs `f` inside a [`MergeRescatterScope`] and folds any merge-side
    /// destination writes observed on this thread into the returned telemetry.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `f`.
    pub(super) fn run_telemetry(
        f: impl FnOnce() -> DataFusionResult<super::metrics::OwnerFoldTelemetry>,
    ) -> DataFusionResult<super::metrics::OwnerFoldTelemetry> {
        let scope = Self::enter();
        let mut res = f();
        if let Ok(ref mut telemetry) = res {
            telemetry.rescattered_pairs = telemetry.rescattered_pairs.saturating_add(scope.drain());
        }
        res
    }
}

impl Drop for MergeRescatterScope {
    fn drop(&mut self) {
        let remaining = MERGE_RESCATTER_WRITES.with(|c| c.replace(self.prev_writes));
        if self.prev_depth > 0 && remaining > 0 {
            MERGE_RESCATTER_WRITES.with(|c| c.set(c.get().saturating_add(remaining)));
        }
        MERGE_RESCATTER_DEPTH.with(|d| d.set(self.prev_depth));
    }
}

/// Drains any merge-side destination writes recorded on the current thread
/// while a [`MergeRescatterScope`] is active.
#[inline]
pub(super) fn drain_thread_merge_rescatter_writes() -> u64 {
    MERGE_RESCATTER_DEPTH.with(|d| {
        if d.get() > 0 {
            MERGE_RESCATTER_WRITES.with(|c| c.replace(0))
        } else {
            0
        }
    })
}

/// The only payload write for a partition block.
pub(super) fn write_block<T: Copy>(block: &mut Vec<T>, entries: &[T]) {
    #[cfg(test)]
    {
        BLOCK_WRITES.fetch_add(entries.len(), Ordering::Relaxed);
        THREAD_BLOCK_WRITES.with(|c| c.set(c.get().saturating_add(entries.len())));
    }
    MERGE_RESCATTER_DEPTH.with(|d| {
        if d.get() > 0 {
            let count = u64::try_from(entries.len()).unwrap_or(u64::MAX);
            MERGE_RESCATTER_WRITES.with(|c| c.set(c.get().saturating_add(count)));
        }
    });
    block.extend_from_slice(entries);
}

/// Target opening block bytes (`4 KiB`) for wide-fanout (`> 64` partitions)
/// progressive scatter slabs so sparse `(worker, partition)` tails do not pin
/// full `32 KiB` blocks.
const PROGRESSIVE_SCATTER_INIT_BYTES: usize = 4 << 10;

/// Scatter block sizing policy derived from a runtime [`PartitionPlan`].
#[derive(Clone, Copy)]
pub(super) struct ScatterBlockPolicy {
    /// Record count for the first block opened in an empty partition.
    initial_records: usize,
    /// Full single-block record count once a partition warms past small blocks.
    full_records: usize,
    /// When `true`, continuing slabs double geometrically (`4 -> 8 -> 16 -> 32
    /// -> 64 -> 128 -> 256 KiB`) rather than jumping immediately to 8 full
    /// blocks on the second allocation.
    progressive: bool,
}

impl ScatterBlockPolicy {
    /// Builds a fixed-size policy matching exact `records` blocks with 8-block
    /// headroom amortization.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) const fn fixed(records: usize) -> Self {
        Self {
            initial_records: records,
            full_records: records,
            progressive: false,
        }
    }

    /// Builds a scatter block policy for record type `T` under `plan`.
    ///
    /// Small partition fans (`<= 64`) open at `plan.block_records(width)` and
    /// amortize continuing slabs up to 8 blocks; wide fans (`> 64`, up to
    /// 2,048 partitions per worker) ramp geometrically (`4 -> 8 -> 16 -> 32 ->
    /// 64 -> 128 -> 256 KiB`) so sparse and medium partitions avoid large
    /// unused slab tails while hot skewed partitions still reach 256 KiB slabs.
    #[inline]
    #[must_use]
    pub(super) fn for_plan<T>(plan: PartitionPlan) -> Self {
        let width = size_of::<T>().max(1);
        let full_records = plan.block_records(width);
        let progressive = plan.num_partitions() > 64;
        let initial_records = if progressive {
            (PROGRESSIVE_SCATTER_INIT_BYTES / width)
                .min(full_records)
                .max(1)
        } else {
            full_records
        };
        Self {
            initial_records,
            full_records,
            progressive,
        }
    }

    /// Returns the next base block's record count given the partition's current
    /// `active_cap`, before optional headroom amortization.
    #[inline]
    #[must_use]
    pub(super) fn next_base_records(self, active_cap: usize) -> usize {
        if active_cap == 0 {
            return self.initial_records;
        }
        if self.progressive && active_cap < self.full_records {
            return active_cap
                .saturating_mul(2)
                .min(self.full_records)
                .max(self.initial_records);
        }
        self.full_records
    }

    /// Returns pending first-block bytes needed if appending `pending` records
    /// into a partition with `(active_len, active_cap)` would roll a new block.
    #[inline]
    #[must_use]
    pub(super) fn pending_block_bytes<T>(
        self,
        active_len: usize,
        active_cap: usize,
        pending: usize,
    ) -> usize {
        if active_len.saturating_add(pending) > active_cap {
            self.next_base_records(active_cap)
                .max(pending)
                .saturating_mul(size_of::<T>())
        } else {
            0
        }
    }
}

/// Computes `(required_blocks, required_payload_bytes)` for appending
/// `remaining` overflow records under `policy`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on arithmetic overflow.
fn plan_required_scatter_admission<T>(
    active_cap: usize,
    remaining: usize,
    policy: ScatterBlockPolicy,
) -> DataFusionResult<(usize, usize)> {
    let width = size_of::<T>();
    if !policy.progressive {
        let block_bytes = policy.full_records.checked_mul(width).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter block byte size overflow".to_owned())
        })?;
        let required_blocks = remaining.div_ceil(policy.full_records);
        let required_payload = required_blocks.checked_mul(block_bytes).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter burst byte size overflow".to_owned())
        })?;
        return Ok((required_blocks, required_payload));
    }
    let mut sim_cap = active_cap;
    let mut rem = remaining;
    let mut blocks = 0usize;
    let mut payload = 0usize;
    while rem > 0 {
        let step_records = policy.next_base_records(sim_cap);
        let step_bytes = step_records.checked_mul(width).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter block byte size overflow".to_owned())
        })?;
        blocks = blocks.checked_add(1).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter descriptor count overflow".to_owned())
        })?;
        payload = payload.checked_add(step_bytes).ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter burst byte size overflow".to_owned())
        })?;
        rem = rem.saturating_sub(step_records.max(1));
        sim_cap = step_records;
    }
    Ok((blocks, payload))
}

/// Allocates one exact-capacity scatter slab while recording test allocation
/// metrics when built under `cfg(test)`.
fn allocate_scatter_slab<T>(slab_records: usize) -> Vec<T> {
    #[cfg(test)]
    {
        let (v, stats) = crate::oracle::fused::test_support::count_thread_allocation_stats(|| {
            Vec::with_capacity(slab_records)
        });
        THREAD_SCATTER_PAYLOAD_ALLOCS.with(|c| c.set(c.get().saturating_add(stats)));
        v
    }
    #[cfg(not(test))]
    Vec::with_capacity(slab_records)
}

/// Selects the next slab record count for a continuing scatter block,
/// ramping geometrically up to `8 * full_records` using already-reserved
/// [`IngestBudget`] headroom when available.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if admitting headroom slab
/// growth overflows or fails.
fn select_scatter_slab_records<T>(
    active_cap: usize,
    burst_len: usize,
    policy: ScatterBlockPolicy,
    budget: Option<&mut IngestBudget<'_>>,
) -> DataFusionResult<usize> {
    if active_cap == 0 || (policy.progressive && active_cap < policy.full_records) {
        return Ok(policy.next_base_records(active_cap));
    }
    let width = size_of::<T>();
    let records = policy.full_records;
    let block_bytes = records.checked_mul(width).ok_or_else(|| {
        DataFusionError::ResourcesExhausted("scatter block byte size overflow".to_owned())
    })?;
    let max_blocks = if policy.progressive {
        let cur_blocks = (active_cap / records).max(1);
        cur_blocks.saturating_mul(2).clamp(1, 8)
    } else {
        8
    };
    let base = burst_len.div_ceil(records).min(max_blocks);
    let max_extra = max_blocks - base;
    let extra = if max_extra > 0 && block_bytes > 0 {
        if let Some(b) = budget {
            let headroom_blocks =
                (b.reservation.reserved().saturating_sub(b.accounted) / block_bytes).min(max_extra);
            if headroom_blocks > 0 {
                let extra_bytes = headroom_blocks.checked_mul(block_bytes).ok_or_else(|| {
                    DataFusionError::ResourcesExhausted(
                        "scatter headroom byte size overflow".to_owned(),
                    )
                })?;
                b.pre_admit(extra_bytes)?;
            }
            headroom_blocks
        } else {
            0
        }
    } else {
        0
    };
    (base + extra).checked_mul(records).ok_or_else(|| {
        DataFusionError::ResourcesExhausted("scatter slab capacity overflow".to_owned())
    })
}

/// Appends a staged burst across aligned blocks under `policy`, admitting every
/// required allocation before modifying the chain. Returns the bytes archived.
///
/// # Errors
///
/// Returns a resource error if the new blocks cannot be admitted.
pub(super) fn append_scatter_burst_with_policy<T: Copy>(
    active: &mut Vec<T>,
    completed: &mut Vec<Vec<T>>,
    policy: ScatterBlockPolicy,
    mut burst: &[T],
    mut budget: Option<&mut IngestBudget<'_>>,
) -> DataFusionResult<usize> {
    if burst.is_empty() {
        return Ok(0);
    }
    let available = active.capacity() - active.len();
    if burst.len() <= available {
        write_block(active, burst);
        return Ok(0);
    }
    let width = size_of::<T>();
    let remaining = burst.len() - available;
    let (required_blocks, required_payload) =
        plan_required_scatter_admission::<T>(active.capacity(), remaining, policy)?;
    let descriptor_slots = required_blocks
        .checked_add(usize::from(active.capacity() != 0))
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted("scatter descriptor count overflow".to_owned())
        })?;
    let mut archived = admit_blocks(
        completed,
        descriptor_slots,
        required_payload,
        budget.as_deref_mut(),
    )?;
    if available > 0 {
        write_block(active, &burst[..available]);
        burst = &burst[available..];
    }
    while !burst.is_empty() {
        let slab_records = select_scatter_slab_records::<T>(
            active.capacity(),
            burst.len(),
            policy,
            budget.as_deref_mut(),
        )?;
        let fresh = allocate_scatter_slab::<T>(slab_records);
        let prev = std::mem::replace(active, fresh);
        if !prev.is_empty() {
            archived = archived.saturating_add(prev.capacity().saturating_mul(width));
            completed.push(prev);
        }
        let take = burst.len().min(active.capacity());
        write_block(active, &burst[..take]);
        burst = &burst[take..];
    }
    Ok(archived)
}

/// Appends a staged burst across aligned blocks, admitting every required
/// allocation before modifying the chain. Returns the bytes archived.
///
/// # Errors
///
/// Returns a resource error if the new blocks cannot be admitted.
#[cfg(test)]
pub(in crate::oracle::fused) fn append_scatter_burst<T: Copy>(
    active: &mut Vec<T>,
    completed: &mut Vec<Vec<T>>,
    records: usize,
    burst: &[T],
    budget: Option<&mut IngestBudget<'_>>,
) -> DataFusionResult<usize> {
    append_scatter_burst_with_policy(
        active,
        completed,
        ScatterBlockPolicy::fixed(records),
        burst,
        budget,
    )
}

impl GlobalDictStream {
    /// Creates an empty [`GlobalDictStream`] sized for `plan`.
    #[must_use]
    pub(super) fn new(plan: PartitionPlan) -> Self {
        Self {
            plan,
            bursts: Vec::new(),
            lengths: Vec::new(),
            admitted: false,
            dedup_front: GlobalDictDedupFront::new(),
            completed_parts: Vec::new(),
            active_parts: Vec::new(),
            owner_runs: Vec::new(),
            owner_run_keys: HashSet::new(),
            completed_bytes: 0,
            active_bytes: 0,
            #[cfg(test)]
            scattered_entries: 0,
        }
    }

    /// Admits reusable staging for the next tile.
    ///
    /// # Errors
    /// Propagates wide staging refusal before any input is consumed.
    pub(super) fn prepare_stage(
        &mut self,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<&mut Self> {
        budget.prepare_stage(
            self.plan.num_partitions(),
            &mut self.completed_parts,
            &mut self.active_parts,
            &mut self.bursts,
            &mut self.lengths,
            [GlobalDictEntry::ZERO; DISTINCT_SWWC_BURST],
        )?;
        Ok(self)
    }

    /// Releases the worker-local dedup front before merge starts.
    pub(super) fn release_dedup_front(&mut self) {
        self.dedup_front.release();
        self.bursts = Vec::new();
        self.lengths = Vec::new();
    }

    /// Admits one prepared [`DictOwnerRuns`] handle in `O(1)` without
    /// per-entry iteration or partition scatter, deduplicating by immutable
    /// [`OwnerRunKey`] in `O(1)` and pre-admitting handle-vector and key-set
    /// growth via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing the handle
    /// list or key set exceeds `budget`.
    pub(super) fn try_push_owner_run(
        &mut self,
        dict_id: u32,
        run: Arc<DictOwnerRuns>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let key = run.key();
        if self.owner_run_keys.contains(&key) {
            return Ok(());
        }
        let vec_growth = vec_growth_bytes_for(&self.owner_runs, 1);
        // Pre-admit full 2x replacement peak during hashbrown rehash so
        // simultaneous old + new tables are strictly covered.
        let set_peak = if self.owner_run_keys.len() == self.owner_run_keys.capacity() {
            let next_cap = self.owner_run_keys.capacity().saturating_mul(2).max(8);
            hashset_owner_run_key_bytes(next_cap)
        } else {
            0
        };
        let total_growth = vec_growth.saturating_add(set_peak);
        if total_growth > 0 {
            budget.pre_admit(total_growth)?;
        }
        self.owner_run_keys.insert(key);
        self.owner_runs.push((dict_id, run));
        Ok(())
    }

    /// Appends a burst of 16-byte [`GlobalDictEntry`] items to partition
    /// `part_idx`, pre-admitting any newly rolled block via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_push_burst(
        &mut self,
        part_idx: usize,
        entries: &[GlobalDictEntry],
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let before_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        let res = append_scatter_burst_with_policy(
            &mut self.active_parts[part_idx],
            &mut self.completed_parts[part_idx],
            ScatterBlockPolicy::for_plan::<GlobalDictEntry>(self.plan),
            entries,
            Some(budget),
        );
        let after_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<GlobalDictEntry>());
        self.active_bytes = self
            .active_bytes
            .saturating_sub(before_active)
            .saturating_add(after_active);
        self.completed_bytes += res?;
        #[cfg(test)]
        {
            self.scattered_entries = self.scattered_entries.saturating_add(entries.len());
        }
        Ok(())
    }

    /// Returns heap bytes currently retained across all partition blocks,
    /// owner-run handle list, key deduplication set, and the dedup front in `O(1)`.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        #[cfg(test)]
        debug_assert_eq!(
            self.active_bytes,
            self.active_parts
                .iter()
                .map(|b| b.capacity().saturating_mul(size_of::<GlobalDictEntry>()))
                .sum::<usize>()
        );
        let run_handles = self
            .owner_runs
            .capacity()
            .saturating_mul(size_of::<OwnerRunRef>());
        let key_set_bytes = hashset_owner_run_key_bytes(self.owner_run_keys.capacity());
        self.completed_bytes
            .saturating_add(size_of_val(self.completed_parts.as_slice()))
            .saturating_add(size_of_val(self.active_parts.as_slice()))
            .saturating_add(self.active_bytes)
            .saturating_add(run_handles)
            .saturating_add(key_set_bytes)
            .saturating_add(
                self.bursts.capacity() * size_of::<[GlobalDictEntry; DISTINCT_SWWC_BURST]>()
                    + self.lengths.capacity(),
            )
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Returns bytes currently retained by the worker-local owner-run handle
    /// list and deduplication key set (released upon cross-worker combination).
    #[inline]
    #[must_use]
    pub(super) fn owner_run_tracking_bytes(&self) -> usize {
        self.owner_runs
            .capacity()
            .saturating_mul(size_of::<OwnerRunRef>())
            .saturating_add(hashset_owner_run_key_bytes(self.owner_run_keys.capacity()))
    }

    /// Finalizes all partitions and returns their dynamic block lists plus
    /// admitted immutable [`DictOwnerRuns`] handles for merge handoff.
    pub(super) fn finish(mut self) -> GlobalDictFinishParts {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        (self.completed_parts, self.owner_runs)
    }
}

/// Runtime-partitioned SWWC burst stage for [`GlobalDictStream`].
pub(super) struct GlobalDictSwwcStage {
    /// Runtime hash-partitioning plan shared with [`GlobalDictStream`].
    plan: PartitionPlan,
    /// Per-partition staged entries (`num_partitions × DISTINCT_SWWC_BURST`).
    buf: InlineOrHeap<[GlobalDictEntry; DISTINCT_SWWC_BURST], SWWC_STACK_PARTITIONS>,
    /// Number of staged entries per partition.
    lens: InlineOrHeap<u8, SWWC_STACK_PARTITIONS>,
}

impl GlobalDictSwwcStage {
    /// Creates an empty [`GlobalDictSwwcStage`] sized for `plan`.
    #[inline]
    pub(super) fn from_stream(stream: &mut GlobalDictStream) -> Self {
        let n = stream.plan.num_partitions();
        let buf = InlineOrHeap::take(
            &mut stream.bursts,
            n,
            [GlobalDictEntry::ZERO; DISTINCT_SWWC_BURST],
        );
        let lens = InlineOrHeap::take(&mut stream.lengths, n, 0);
        Self {
            plan: stream.plan,
            buf,
            lens,
        }
    }

    /// Probes the stream's dedup front and stages surviving 16-byte entries
    /// into partition `self.plan.partition_for_hash(entry.val_hash)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_push(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        stream: &mut GlobalDictStream,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        if stream.dedup_front.slots.is_empty() {
            let part_idx = self.plan.partition_for_hash(entry.val_hash);
            let cur = usize::from(self.lens[part_idx]);
            let active = &stream.active_parts[part_idx];
            let pending_block_bytes = ScatterBlockPolicy::for_plan::<GlobalDictEntry>(self.plan)
                .pending_block_bytes::<GlobalDictEntry>(
                active.len(),
                active.capacity(),
                cur + 1,
            );
            if stream
                .dedup_front
                .try_absorb(entry, dicts, budget, pending_block_bytes)?
            {
                return Ok(());
            }
        } else if stream.dedup_front.try_absorb_warm(entry, dicts)? {
            return Ok(());
        }
        let part_idx = self.plan.partition_for_hash(entry.val_hash);
        let cur = usize::from(self.lens[part_idx]);
        self.buf[part_idx][cur] = entry;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], budget)?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Flushes all remaining staged bursts into `stream`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(super) fn try_flush(
        self,
        stream: &mut GlobalDictStream,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for part_idx in 0..self.plan.num_partitions() {
            let len = usize::from(self.lens[part_idx]);
            if len > 0 {
                stream.try_push_burst(part_idx, &self.buf[part_idx][..len], budget)?;
            }
        }
        self.buf.recycle(&mut stream.bursts);
        self.lens.recycle(&mut stream.lengths);
        stream.lengths.fill(0);
        Ok(())
    }
}

/// Reusable scratch table deduplicating compact 16-byte [`GlobalDictEntry`]
/// items by `(val_hash, bytes)` resolving bytes from [`DictRegistry`] only on
/// hash match.
pub(super) struct GlobalDictDedupScratch {
    /// Open-addressed fingerprint hash table mapping `val_hash -> seen index`.
    table: FlatTagTable<u32>,
    /// Unique entries retained for collision verification.
    seen: Vec<GlobalDictEntry>,
    /// Remaining insertions guaranteed not to grow `table`.
    headroom: usize,
    /// Reusable left/right front-coded comparison scratch.
    cmp_scratch: DictComparisonScratch,
}

impl GlobalDictDedupScratch {
    /// Estimates heap bytes required by [`Self::with_capacity`].
    pub(super) fn estimate_capacity_bytes(init_cap: usize) -> usize {
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<GlobalDictEntry>()))
    }

    /// Creates a [`GlobalDictDedupScratch`] pre-sized for `init_cap` entries.
    pub(super) fn with_capacity(init_cap: usize) -> Self {
        #[cfg(test)]
        SCRATCH_BUILDS.set(SCRATCH_BUILDS.get() + 1);
        let table = FlatTagTable::with_capacity(init_cap);
        let headroom = flat_tag_table_insert_headroom(&table);
        Self {
            table,
            seen: Vec::with_capacity(init_cap),
            headroom,
            cmp_scratch: DictComparisonScratch::new(),
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
    }

    /// Estimates heap bytes currently retained by this scratch owner.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<GlobalDictEntry>()),
        )
    }

    /// Probes `self.table` for `entry` using fallible dictionary equality,
    /// returning any front-coded resolution error before mutation.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors from [`DictRegistry::try_eq_ref`].
    #[inline]
    fn try_contains(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
    ) -> DataFusionResult<bool> {
        let h = entry.val_hash;
        let th = table_hash(h);
        let seen_ref = &self.seen;
        let cmp_scratch = &mut self.cmp_scratch;
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let existing = seen_ref[idx as usize];
            if existing.val_hash != h {
                return false;
            }
            match dicts.try_eq_ref(existing.code_ref, entry.code_ref, cmp_scratch) {
                Ok(equal) => equal,
                Err(err) => {
                    eq_err = Some(err);
                    false
                }
            }
        });
        if let Some(err) = eq_err {
            return Err(err);
        }
        Ok(found.is_some())
    }

    /// Probes or inserts `entry`, pre-admitting any table or vector growth via
    /// `tracked` before mutating state, with an `O(1)` headroom fast path and
    /// exact byte equality verification via `dicts.try_eq_ref`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or propagates
    /// front-coded resolution errors.
    #[cfg(test)]
    #[inline]
    pub(super) fn try_insert(
        &mut self,
        entry: GlobalDictEntry,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        if self.try_contains(entry, dicts)? {
            return Ok(false);
        }
        let h = entry.val_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let _ = self.table.get_or_insert_with(
                th,
                |_| false,
                |&idx| table_hash(seen_ref[idx as usize].val_hash),
                || next_idx,
            );
            self.seen.push(entry);
            self.headroom -= 1;
            return Ok(true);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_growth = vec_growth_bytes_for(&self.seen, 1);
        let total_peak = table_peak.saturating_add(vec_growth);
        let mut old_table_bytes = 0usize;
        if total_peak > 0 {
            old_table_bytes = self.table.allocation_size();
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }

        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref = &self.seen;
        let _ = self.table.get_or_insert_with(
            th,
            |_| false,
            |&idx| table_hash(seen_ref[idx as usize].val_hash),
            || next_idx,
        );
        self.seen.push(entry);
        if table_peak > 0 && old_table_bytes > 0 {
            tracked.sync(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        self.headroom = flat_tag_table_insert_headroom(&self.table);
        Ok(true)
    }

    /// Probes or inserts `entry` without exceeding `max_entries`, returning
    /// [`BoundedPairInsert::Duplicate`] if already present (even at capacity)
    /// and [`BoundedPairInsert::Overflow`] before mutation if inserting a new
    /// entry would exceed `max_entries`.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors from [`DictRegistry::try_eq_ref`].
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct entries exceeds `u32::MAX`.
    #[inline]
    fn try_insert_bounded(
        &mut self,
        entry: GlobalDictEntry,
        max_entries: usize,
        dicts: &DictRegistry,
    ) -> DataFusionResult<BoundedPairInsert> {
        if self.try_contains(entry, dicts)? {
            return Ok(BoundedPairInsert::Duplicate);
        }
        if self.seen.len() >= max_entries {
            return Ok(BoundedPairInsert::Overflow);
        }
        debug_assert!(self.headroom > 0 && self.seen.len() < self.seen.capacity());
        let th = table_hash(entry.val_hash);
        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref = &self.seen;
        let _ = self.table.get_or_insert_with(
            th,
            |_| false,
            |&idx| table_hash(seen_ref[idx as usize].val_hash),
            || next_idx,
        );
        self.seen.push(entry);
        self.headroom = self.headroom.saturating_sub(1);
        Ok(BoundedPairInsert::Inserted)
    }
}

/// Computes the largest [`GlobalDictDedupScratch`] entry capacity fitting
/// inside `region_bytes`, or `None` when even a single entry cannot fit.
#[inline]
#[must_use]
fn split_global_dict_owner_region_cap(region_bytes: usize) -> Option<usize> {
    let hi = region_bytes / size_of::<GlobalDictEntry>().max(1);
    max_fitting_owner_entries(
        region_bytes,
        hi,
        GlobalDictDedupScratch::estimate_capacity_bytes,
    )
}

/// Counts total entries across `owner_runs` matching runtime partition
/// `part_idx` under `plan`.
///
/// When `plan.num_partitions() > OWNER_RUN_PARTITIONS` (fanout `64..=2,048`),
/// counts only the exact indexed sub-buckets `(run_p, sb)` matching the extra
/// routing bits `5..plan.opened_bits()` rather than summing the whole base
/// partition.
#[must_use]
pub(super) fn count_owner_run_entries_for_partition(
    part_idx: usize,
    plan: PartitionPlan,
    owner_runs: &[OwnerRunRef],
) -> usize {
    let num_parts = plan.num_partitions();
    let mut total = 0usize;
    match num_parts.cmp(&OWNER_RUN_PARTITIONS) {
        std::cmp::Ordering::Equal => {
            for (_, run) in owner_runs {
                total = total.saturating_add(run.partition(part_idx).len());
            }
        }
        std::cmp::Ordering::Less => {
            for (_, run) in owner_runs {
                let mut run_p = part_idx;
                while run_p < OWNER_RUN_PARTITIONS {
                    total = total.saturating_add(run.partition(run_p).len());
                    run_p += num_parts;
                }
            }
        }
        std::cmp::Ordering::Greater => {
            let base_bits = OWNER_RUN_PARTITIONS.trailing_zeros();
            let sub_bits = OWNER_RUN_SUB_BUCKETS.trailing_zeros();
            let run_p = part_idx & (OWNER_RUN_PARTITIONS - 1);
            let extra_bits = u32::from(plan.opened_bits).saturating_sub(base_bits);
            let sb_prefix = (part_idx >> base_bits) & (OWNER_RUN_SUB_BUCKETS - 1);
            let sb_step = 1usize << extra_bits.min(sub_bits);
            for (_, run) in owner_runs {
                let mut sb = sb_prefix;
                while sb < OWNER_RUN_SUB_BUCKETS {
                    let (lo, hi) = run.bucket_bounds(run_p, sb);
                    total = total.saturating_add(hi.saturating_sub(lo));
                    sb += sb_step;
                }
            }
        }
    }
    total
}

/// Test-only counter recording total raw `OwnerRunEntry` items scanned by
/// [`visit_owner_run_entries_for_partition`] across cached `DictOwnerRuns`.
#[cfg(test)]
static OWNER_RUN_RAW_VISITS: AtomicUsize = AtomicUsize::new(0);

/// Resets [`OWNER_RUN_RAW_VISITS`] to zero before a test measurement.
#[cfg(test)]
pub(crate) fn reset_owner_run_raw_visits() {
    OWNER_RUN_RAW_VISITS.store(0, Ordering::SeqCst);
}

/// Returns total raw `OwnerRunEntry` items scanned by
/// [`visit_owner_run_entries_for_partition`] since the last reset.
#[cfg(test)]
#[must_use]
pub(crate) fn owner_run_raw_visits() -> usize {
    OWNER_RUN_RAW_VISITS.load(Ordering::SeqCst)
}

/// Visits one contiguous `slice` of cached owner-run entries, applying an
/// optional `(plan, part_idx)` extra-bit filter and polling `cancel` every
/// 4,096 entries.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// error from `on_entry`.
fn visit_owner_run_slice(
    dict_id: u32,
    slice: &[crate::oracle::fused::merge::owner_runs::OwnerRunEntry],
    extra_filter: Option<(PartitionPlan, usize)>,
    visited: &mut usize,
    cancel: Option<&CancellationToken>,
    on_entry: &mut impl FnMut(GlobalDictEntry) -> DataFusionResult<std::ops::ControlFlow<()>>,
) -> DataFusionResult<std::ops::ControlFlow<()>> {
    #[cfg(test)]
    {
        observe_source_slice(slice);
        OWNER_RUN_RAW_VISITS.fetch_add(slice.len(), Ordering::Relaxed);
    }
    for &run_entry in slice {
        if (*visited).is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        *visited = visited.wrapping_add(1);
        if let Some((plan, part_idx)) = extra_filter
            && plan.partition_for_hash(run_entry.val_hash) != part_idx
        {
            continue;
        }
        let entry = GlobalDictEntry {
            val_hash: run_entry.val_hash,
            code_ref: DictCodeRef::new(dict_id, run_entry.code),
        };
        if on_entry(entry)?.is_break() {
            return Ok(std::ops::ControlFlow::Break(()));
        }
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

/// Visits every [`GlobalDictEntry`] in `owner_runs` belonging to runtime
/// partition `part_idx` under `plan`, invoking `on_entry` and polling `cancel`
/// every 4,096 entries.
///
/// When `plan.num_partitions() > OWNER_RUN_PARTITIONS` (fanout `64..=2,048`),
/// visits only the exact indexed sub-buckets `(run_p, sb)` matching the extra
/// routing bits `5..plan.opened_bits()`, so each cached run entry is visited
/// once across the full partition set.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or propagates any
/// error from `on_entry`.
pub(super) fn visit_owner_run_entries_for_partition(
    part_idx: usize,
    plan: PartitionPlan,
    owner_runs: &[OwnerRunRef],
    cancel: Option<&CancellationToken>,
    mut on_entry: impl FnMut(GlobalDictEntry) -> DataFusionResult<std::ops::ControlFlow<()>>,
) -> DataFusionResult<std::ops::ControlFlow<()>> {
    let num_parts = plan.num_partitions();
    let mut visited = 0usize;
    for (dict_id, run) in owner_runs {
        match num_parts.cmp(&OWNER_RUN_PARTITIONS) {
            std::cmp::Ordering::Equal => {
                for sb in 0..OWNER_RUN_SUB_BUCKETS {
                    let (lo, hi) = run.bucket_bounds(part_idx, sb);
                    if hi <= lo {
                        continue;
                    }
                    if visit_owner_run_slice(
                        *dict_id,
                        run.slice(lo, hi),
                        None,
                        &mut visited,
                        cancel,
                        &mut on_entry,
                    )?
                    .is_break()
                    {
                        return Ok(std::ops::ControlFlow::Break(()));
                    }
                }
            }
            std::cmp::Ordering::Less => {
                let mut run_p = part_idx;
                while run_p < OWNER_RUN_PARTITIONS {
                    if visit_owner_run_slice(
                        *dict_id,
                        run.partition(run_p),
                        None,
                        &mut visited,
                        cancel,
                        &mut on_entry,
                    )?
                    .is_break()
                    {
                        return Ok(std::ops::ControlFlow::Break(()));
                    }
                    run_p += num_parts;
                }
            }
            std::cmp::Ordering::Greater => {
                let base_bits = OWNER_RUN_PARTITIONS.trailing_zeros();
                let sub_bits = OWNER_RUN_SUB_BUCKETS.trailing_zeros();
                let run_p = part_idx & (OWNER_RUN_PARTITIONS - 1);
                let extra_bits = u32::from(plan.opened_bits).saturating_sub(base_bits);
                let sb_prefix = (part_idx >> base_bits) & (OWNER_RUN_SUB_BUCKETS - 1);
                let sb_step = 1usize << extra_bits.min(sub_bits);
                let extra_filter = (extra_bits > sub_bits).then_some((plan, part_idx));
                let mut sb = sb_prefix;
                while sb < OWNER_RUN_SUB_BUCKETS {
                    let (lo, hi) = run.bucket_bounds(run_p, sb);
                    if hi > lo
                        && visit_owner_run_slice(
                            *dict_id,
                            run.slice(lo, hi),
                            extra_filter,
                            &mut visited,
                            cancel,
                            &mut on_entry,
                        )?
                        .is_break()
                    {
                        return Ok(std::ops::ControlFlow::Break(()));
                    }
                    sb += sb_step;
                }
            }
        }
    }
    Ok(std::ops::ControlFlow::Continue(()))
}

/// Counts the live descriptor allocation, including spare slots, and all payloads.
pub(super) fn block_list_bytes<T>(blocks: &Vec<Vec<T>>) -> usize {
    blocks.capacity() * size_of::<Vec<T>>()
        + blocks
            .iter()
            .map(|block| block.capacity() * size_of::<T>())
            .sum::<usize>()
}

/// Retires a destination list only after its descriptors and payloads are gone.
pub(super) fn release_blocks<T>(blocks: Vec<Vec<T>>, ingest: Option<&IngestReservationPool>) {
    let bytes = block_list_bytes(&blocks);
    drop(blocks);
    if let Some(pool) = ingest {
        pool.release(bytes);
    }
}

/// Immutable source inputs for [`fold_global_dict_owner_region_subsplit`].
struct GlobalDictFoldInput<'a> {
    /// Runtime partition index owned by this fold.
    part_idx: usize,
    /// Pre-bucketed immutable dictionary owner runs.
    owner_runs: &'a [OwnerRunRef],
    /// Dynamic dictionary entry chunks for uncached dictionaries.
    dict_chunks: &'a [Vec<GlobalDictEntry>],
    /// Maximum distinct entries fitting inside the pre-sized scratch table.
    max_entries: usize,
    /// Shared dictionary registry for byte equality verification.
    dicts: &'a DictRegistry,
    /// Shared dedup execution context carrying plan, share, and cancellation.
    ctx: &'a DedupContext<'a>,
}

/// Recursively folds [`DictOwnerRuns`] and dynamic [`GlobalDictEntry`] chunks
/// matching `filter` into one pre-sized reusable [`GlobalDictDedupScratch`]
/// without re-scattering source runs, refining 8-way on overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if route bits are exhausted
/// or all colliding entries share the same hash, or [`DataFusionError::Execution`]
/// on cancellation.
fn fold_global_dict_owner_region_subsplit(
    input: &GlobalDictFoldInput<'_>,
    filter: SubSplitFilter,
    dedup: &mut GlobalDictDedupScratch,
    count: &mut u64,
    on_unique_bytes: &mut Option<UniqueBytesCallback<'_>>,
) -> DataFusionResult<()> {
    if input
        .ctx
        .cancel
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    dedup.reset();
    let mut overflow_hash: Option<u64> = None;

    let run_flow = visit_owner_run_entries_for_partition(
        input.part_idx,
        input.ctx.partition_plan,
        input.owner_runs,
        input.ctx.cancel,
        |entry| {
            if !filter.matches(entry.val_hash) {
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            match dedup.try_insert_bounded(entry, input.max_entries, input.dicts)? {
                BoundedPairInsert::Duplicate | BoundedPairInsert::Inserted => {
                    Ok(std::ops::ControlFlow::Continue(()))
                }
                BoundedPairInsert::Overflow => {
                    overflow_hash = Some(entry.val_hash);
                    Ok(std::ops::ControlFlow::Break(()))
                }
            }
        },
    )?;

    if run_flow.is_continue() {
        let mut seen_checked = 0usize;
        'chunk_scan: for chunk in input.dict_chunks {
            for &entry in chunk {
                if seen_checked.is_multiple_of(4_096)
                    && input
                        .ctx
                        .cancel
                        .is_some_and(CancellationToken::is_cancelled)
                {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                seen_checked = seen_checked.wrapping_add(1);
                if !filter.matches(entry.val_hash) {
                    continue;
                }
                match dedup.try_insert_bounded(entry, input.max_entries, input.dicts)? {
                    BoundedPairInsert::Duplicate | BoundedPairInsert::Inserted => {}
                    BoundedPairInsert::Overflow => {
                        overflow_hash = Some(entry.val_hash);
                        break 'chunk_scan;
                    }
                }
            }
        }
    }

    if let Some(ov_hash) = overflow_hash {
        let all_same_hash =
            !dedup.seen.is_empty() && dedup.seen.iter().all(|e| e.val_hash == ov_hash);
        if !filter.can_refine() || all_same_hash {
            return Err(DataFusionError::ResourcesExhausted(
                "global dict owner-region split exhausted hash bits within bounded capacity"
                    .to_owned(),
            ));
        }
        #[cfg(test)]
        OWNER_REGION_DISTINCT_SUBDIVISIONS.fetch_add(1, Ordering::Relaxed);
        for sub in 0..8u64 {
            fold_global_dict_owner_region_subsplit(
                input,
                filter.refine_child(sub),
                dedup,
                count,
                on_unique_bytes,
            )?;
        }
        return Ok(());
    }

    if !dedup.seen.is_empty() {
        #[cfg(test)]
        OWNER_REGION_DISTINCT_FOLDS.fetch_add(1, Ordering::Relaxed);
        *count = count.saturating_add(dedup.seen.len() as u64);
        if let Some(cb) = on_unique_bytes.as_deref_mut() {
            for &entry in &dedup.seen {
                cb(input.dicts.get_bytes(entry.code_ref))?;
            }
        }
    }
    Ok(())
}

/// Tagged byte-slice reference used only when a single global
/// `COUNT(DISTINCT bytes)` partition receives both zero-copy dictionary entries
/// and [`ByteArena`]-backed non-dictionary entries.
#[derive(Clone, Copy)]
enum MixedGlobalByteEntry {
    /// Dictionary-backed entry resolved from [`DictRegistry`].
    Dict(GlobalDictEntry),
    /// Arena-backed entry resolved from [`ByteArena`].
    Arena(ArenaStr),
}

impl MixedGlobalByteEntry {
    /// Returns the precomputed 64-bit hash of this entry.
    #[inline]
    const fn val_hash(self) -> u64 {
        match self {
            Self::Dict(d) => d.val_hash,
            Self::Arena(a) => a.hash,
        }
    }

    /// Resolves the raw bytes from `dicts` or `arena`.
    #[inline]
    fn as_bytes<'a>(self, arena: &'a ByteArena, dicts: &'a DictRegistry) -> &'a [u8] {
        match self {
            Self::Dict(d) => dicts.get_bytes(d.code_ref),
            Self::Arena(a) => arena.as_bytes(a),
        }
    }
}

/// Pre-sized reusable deduplication scratch for mixed dictionary + arena global
/// byte distinct partitions.
pub(super) struct MixedGlobalDedupScratch {
    /// Open-addressed hash table mapping `table_hash(val_hash)` to `seen` index.
    table: FlatTagTable<u32>,
    /// Unique mixed entries retained for collision verification.
    seen: Vec<MixedGlobalByteEntry>,
    /// Remaining insertions guaranteed not to grow `table`.
    headroom: usize,
}

impl MixedGlobalDedupScratch {
    /// Estimates heap bytes required by [`Self::with_capacity`].
    fn estimate_capacity_bytes(init_cap: usize) -> usize {
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<MixedGlobalByteEntry>()))
    }

    /// Creates a [`MixedGlobalDedupScratch`] pre-sized for `init_cap` entries.
    fn with_capacity(init_cap: usize) -> Self {
        #[cfg(test)]
        SCRATCH_BUILDS.set(SCRATCH_BUILDS.get() + 1);
        let table = FlatTagTable::with_capacity(init_cap);
        let headroom = flat_tag_table_insert_headroom(&table);
        Self {
            table,
            seen: Vec::with_capacity(init_cap),
            headroom,
        }
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
    }

    /// Probes or inserts `entry` without exceeding `max_entries`, distinguishing
    /// duplicates at capacity from overflow before mutation.
    #[inline]
    fn try_insert_bounded(
        &mut self,
        entry: MixedGlobalByteEntry,
        max_entries: usize,
        arena: &ByteArena,
        dicts: &DictRegistry,
    ) -> BoundedPairInsert {
        let h = entry.val_hash();
        let th = table_hash(h);
        let bytes = entry.as_bytes(arena, dicts);
        if self.seen.len() >= max_entries {
            let seen_ref = &self.seen;
            if self
                .table
                .find(th, |&idx| {
                    let existing = seen_ref[idx as usize];
                    existing.val_hash() == h && existing.as_bytes(arena, dicts) == bytes
                })
                .is_some()
            {
                return BoundedPairInsert::Duplicate;
            }
            return BoundedPairInsert::Overflow;
        }
        debug_assert!(self.headroom > 0 && self.seen.len() < self.seen.capacity());
        let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
        let seen_ref = &self.seen;
        let (_, inserted) = self.table.get_or_insert_with(
            th,
            |&idx| {
                let existing = seen_ref[idx as usize];
                existing.val_hash() == h && existing.as_bytes(arena, dicts) == bytes
            },
            |&idx| table_hash(seen_ref[idx as usize].val_hash()),
            || next_idx,
        );
        if inserted {
            self.seen.push(entry);
            self.headroom = self.headroom.saturating_sub(1);
            BoundedPairInsert::Inserted
        } else {
            BoundedPairInsert::Duplicate
        }
    }
}

/// Computes the largest [`MixedGlobalDedupScratch`] entry capacity fitting
/// inside `region_bytes`, or `None` when even a single entry cannot fit.
#[inline]
#[must_use]
fn split_mixed_global_owner_region_cap(region_bytes: usize) -> Option<usize> {
    let hi = region_bytes / size_of::<MixedGlobalByteEntry>().max(1);
    max_fitting_owner_entries(
        region_bytes,
        hi,
        MixedGlobalDedupScratch::estimate_capacity_bytes,
    )
}

/// Deduplicates one partition `part_idx` of pre-bucketed immutable
/// [`DictOwnerRuns`] (optionally combined with dynamic [`GlobalDictEntry`]
/// chunks from uncached dictionaries) directly against `dicts` using bounded
/// source-run owner folding with one pre-sized reusable scratch table and
/// 8-way [`SubSplitFilter`] refinement on overflow.
///
/// When `on_unique_bytes` is `Some`, invokes it for each unique survivor
/// (`Partial` mode); always returns the exact unique count for `part_idx`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or route exhaustion,
/// or [`DataFusionError::Execution`] on cancellation.
pub(super) fn dedup_global_dict_with_owner_runs(
    part_idx: usize,
    owner_runs: &[OwnerRunRef],
    dict_chunks: Vec<Vec<GlobalDictEntry>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    scratch: &mut PairScratch<GlobalDictDedupScratch>,
    mut on_unique_bytes: Option<UniqueBytesCallback<'_>>,
) -> DataFusionResult<u64> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let dyn_entries: usize = dict_chunks.iter().map(Vec::len).sum();
    let run_entries =
        count_owner_run_entries_for_partition(part_idx, ctx.partition_plan, owner_runs);
    let total_entries = dyn_entries.saturating_add(run_entries);
    if total_entries == 0 {
        release_blocks(dict_chunks, ctx.ingest_res);
        return Ok(0);
    }

    let owner_region_bytes = scratch.budget;
    let max_entries = split_global_dict_owner_region_cap(owner_region_bytes).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!(
            "global dict owner region ({owner_region_bytes} bytes) cannot fit a single entry"
        ))
    })?;
    if scratch.storage.is_none() {
        let init_cap = scratch.expected.min(max_entries);
        let mut tracked = TrackedReservation::for_merge_work(
            "FusedDistinct::global_dict_owner_runs",
            ctx.memory_pool,
            ctx.phase_grant,
        );
        tracked.sync_exact(GlobalDictDedupScratch::estimate_capacity_bytes(init_cap))?;
        let dedup = GlobalDictDedupScratch::with_capacity(init_cap);
        let alloc_after_init = dedup.allocated_bytes();
        tracked.sync_exact(alloc_after_init)?;

        scratch.storage = Some((dedup, tracked));
    }
    let (dedup, _) = scratch.storage.as_mut().expect("scratch initialized above");
    let init_cap = dedup.seen.capacity();
    #[cfg(test)]
    let alloc_after_init = dedup.allocated_bytes();

    let mut count = 0u64;
    let fold_input = GlobalDictFoldInput {
        part_idx,
        owner_runs,
        dict_chunks: &dict_chunks,
        max_entries: init_cap,
        dicts,
        ctx,
    };
    let res = fold_global_dict_owner_region_subsplit(
        &fold_input,
        ctx.partition_plan.root_sub_split(),
        dedup,
        &mut count,
        &mut on_unique_bytes,
    );
    #[cfg(test)]
    if dedup.allocated_bytes() > alloc_after_init {
        OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    release_blocks(dict_chunks, ctx.ingest_res);
    res?;
    Ok(count)
}

/// Immutable source inputs for [`fold_global_mixed_bytes_subsplit`].
struct MixedGlobalFoldInput<'a> {
    /// Runtime partition index owned by this fold.
    part_idx: usize,
    /// Pre-bucketed immutable dictionary owner runs.
    owner_runs: &'a [OwnerRunRef],
    /// Dynamic dictionary entry chunks for uncached dictionaries.
    dict_chunks: &'a [Vec<GlobalDictEntry>],
    /// Arena-backed byte distinct pair chunks.
    arena_chunks: &'a [Vec<DistinctPair<(), ArenaStr>>],
    /// Maximum distinct entries fitting inside the pre-sized scratch table.
    max_entries: usize,
    /// Shared dictionary registry for byte equality verification.
    dicts: &'a DictRegistry,
    /// Shared dedup execution context carrying plan, share, and cancellation.
    ctx: &'a DedupContext<'a>,
}

/// Scans chunked mixed global byte entries matching `filter` into `dedup`,
/// returning `Some(val_hash)` on bounded capacity overflow or `None` when all
/// chunks complete.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn scan_mixed_global_chunks<T: Copy>(
    chunks: &[Vec<T>],
    filter: SubSplitFilter,
    input: &MixedGlobalFoldInput<'_>,
    dedup: &mut MixedGlobalDedupScratch,
    project: impl Fn(T) -> (u64, MixedGlobalByteEntry),
) -> DataFusionResult<Option<u64>> {
    let mut seen_checked = 0usize;
    for chunk in chunks {
        for &item in chunk {
            if seen_checked.is_multiple_of(4_096)
                && input
                    .ctx
                    .cancel
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            seen_checked = seen_checked.wrapping_add(1);
            let (hash, entry) = project(item);
            if !filter.matches(hash) {
                continue;
            }
            match dedup.try_insert_bounded(entry, input.max_entries, input.ctx.arena, input.dicts) {
                BoundedPairInsert::Duplicate | BoundedPairInsert::Inserted => {}
                BoundedPairInsert::Overflow => return Ok(Some(hash)),
            }
        }
    }
    Ok(None)
}

/// Scans cached owner runs, dictionary chunks, and arena chunks matching
/// `filter` into `dedup`, returning `Some(overflow_hash)` on capacity overflow.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation.
fn scan_global_mixed_bytes_leaf(
    input: &MixedGlobalFoldInput<'_>,
    filter: SubSplitFilter,
    dedup: &mut MixedGlobalDedupScratch,
) -> DataFusionResult<Option<u64>> {
    let mut overflow_hash: Option<u64> = None;
    let run_flow = visit_owner_run_entries_for_partition(
        input.part_idx,
        input.ctx.partition_plan,
        input.owner_runs,
        input.ctx.cancel,
        |entry| {
            if !filter.matches(entry.val_hash) {
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            match dedup.try_insert_bounded(
                MixedGlobalByteEntry::Dict(entry),
                input.max_entries,
                input.ctx.arena,
                input.dicts,
            ) {
                BoundedPairInsert::Duplicate | BoundedPairInsert::Inserted => {
                    Ok(std::ops::ControlFlow::Continue(()))
                }
                BoundedPairInsert::Overflow => {
                    overflow_hash = Some(entry.val_hash);
                    Ok(std::ops::ControlFlow::Break(()))
                }
            }
        },
    )?;
    if run_flow.is_break() {
        return Ok(overflow_hash);
    }
    if let Some(hash) = scan_mixed_global_chunks(input.dict_chunks, filter, input, dedup, |d| {
        (d.val_hash, MixedGlobalByteEntry::Dict(d))
    })? {
        return Ok(Some(hash));
    }
    scan_mixed_global_chunks(input.arena_chunks, filter, input, dedup, |p| {
        (p.val.hash, MixedGlobalByteEntry::Arena(p.val))
    })
}

/// Recursively folds mixed dictionary + arena global byte chunks matching
/// `filter` into one pre-sized reusable [`MixedGlobalDedupScratch`], refining
/// 8-way on overflow without re-scattering source runs.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if route bits are exhausted
/// or all colliding entries share the same hash, or [`DataFusionError::Execution`]
/// on cancellation.
fn fold_global_mixed_bytes_subsplit(
    input: &MixedGlobalFoldInput<'_>,
    filter: SubSplitFilter,
    dedup: &mut MixedGlobalDedupScratch,
    count: &mut u64,
    on_unique_bytes: &mut impl FnMut(&[u8]) -> DataFusionResult<()>,
) -> DataFusionResult<()> {
    if input
        .ctx
        .cancel
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    dedup.reset();
    let overflow_hash = scan_global_mixed_bytes_leaf(input, filter, dedup)?;

    if let Some(ov_hash) = overflow_hash {
        let all_same_hash =
            !dedup.seen.is_empty() && dedup.seen.iter().all(|e| e.val_hash() == ov_hash);
        if !filter.can_refine() || all_same_hash {
            return Err(DataFusionError::ResourcesExhausted(
                "mixed global byte owner-region split exhausted hash bits within bounded capacity"
                    .to_owned(),
            ));
        }
        #[cfg(test)]
        OWNER_REGION_DISTINCT_SUBDIVISIONS.fetch_add(1, Ordering::Relaxed);
        for sub in 0..8u64 {
            fold_global_mixed_bytes_subsplit(
                input,
                filter.refine_child(sub),
                dedup,
                count,
                on_unique_bytes,
            )?;
        }
        return Ok(());
    }

    if !dedup.seen.is_empty() {
        #[cfg(test)]
        OWNER_REGION_DISTINCT_FOLDS.fetch_add(1, Ordering::Relaxed);
        *count = count.saturating_add(dedup.seen.len() as u64);
        for &entry in &dedup.seen {
            on_unique_bytes(entry.as_bytes(input.ctx.arena, input.dicts))?;
        }
    }
    Ok(())
}

/// Deduplicates a rare mixed global `COUNT(DISTINCT bytes)` partition holding
/// dictionary-backed [`GlobalDictEntry`] chunks, prepared [`DictOwnerRuns`],
/// and arena-backed [`DistinctPair<(), ArenaStr>`] chunks using bounded
/// source-run owner folding.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or route exhaustion,
/// or [`DataFusionError::Execution`] on cancellation.
pub(super) fn dedup_global_mixed_bytes(
    part_idx: usize,
    owner_runs: &[(u32, Arc<DictOwnerRuns>)],
    (dict_chunks, arena_chunks): (Vec<Vec<GlobalDictEntry>>, DistinctPairBuckets<(), ArenaStr>),
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    scratch: &mut PairScratch<MixedGlobalDedupScratch>,
    mut on_unique_bytes: impl FnMut(&[u8]) -> DataFusionResult<()>,
) -> DataFusionResult<u64> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let owner_run_total =
        count_owner_run_entries_for_partition(part_idx, ctx.partition_plan, owner_runs);
    let total = owner_run_total
        .saturating_add(dict_chunks.iter().map(Vec::len).sum::<usize>())
        .saturating_add(arena_chunks.iter().map(Vec::len).sum::<usize>());
    if total == 0 {
        release_blocks(dict_chunks, ctx.ingest_res);
        release_blocks(arena_chunks, ctx.ingest_res);
        return Ok(0);
    }

    let owner_region_bytes = scratch.budget;
    let max_entries = split_mixed_global_owner_region_cap(owner_region_bytes).ok_or_else(|| {
        DataFusionError::ResourcesExhausted(format!(
            "mixed global byte owner region ({owner_region_bytes} bytes) cannot fit a single entry"
        ))
    })?;
    if scratch.storage.is_none() {
        let init_cap = scratch.expected.min(max_entries);
        let mut tracked = TrackedReservation::for_merge_work(
            "FusedDistinct::global_mixed_dedup",
            ctx.memory_pool,
            ctx.phase_grant,
        );
        tracked.sync_exact(MixedGlobalDedupScratch::estimate_capacity_bytes(init_cap))?;
        let dedup = MixedGlobalDedupScratch::with_capacity(init_cap);
        let alloc_after_init = dedup.table.allocation_size().saturating_add(
            dedup
                .seen
                .capacity()
                .saturating_mul(size_of::<MixedGlobalByteEntry>()),
        );
        tracked.sync_exact(alloc_after_init)?;

        scratch.storage = Some((dedup, tracked));
    }
    let (dedup, _) = scratch.storage.as_mut().expect("scratch initialized above");
    let init_cap = dedup.seen.capacity();
    #[cfg(test)]
    let alloc_after_init =
        dedup.table.allocation_size() + init_cap * size_of::<MixedGlobalByteEntry>();

    let mut count = 0u64;
    let fold_input = MixedGlobalFoldInput {
        part_idx,
        owner_runs,
        dict_chunks: &dict_chunks,
        arena_chunks: &arena_chunks,
        max_entries: init_cap,
        dicts,
        ctx,
    };
    let res = fold_global_mixed_bytes_subsplit(
        &fold_input,
        ctx.partition_plan.root_sub_split(),
        dedup,
        &mut count,
        &mut on_unique_bytes,
    );
    #[cfg(test)]
    {
        let alloc_now = dedup.table.allocation_size().saturating_add(
            dedup
                .seen
                .capacity()
                .saturating_mul(size_of::<MixedGlobalByteEntry>()),
        );
        if alloc_now > alloc_after_init {
            OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
    }
    release_blocks(dict_chunks, ctx.ingest_res);
    release_blocks(arena_chunks, ctx.ingest_res);
    res?;
    Ok(count)
}
