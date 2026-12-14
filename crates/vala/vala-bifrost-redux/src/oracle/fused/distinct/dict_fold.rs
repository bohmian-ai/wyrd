use super::{
    Arc, BoundedPairInsert, ByteArena, CancellationToken, DICT_LOCAL_SLOT_CACHE_SLOTS,
    DataFusionError, DataFusionResult, DedupContext, DictCodeRef, DictComparisonScratch,
    DictDistinctPair, DictRegistry, DistinctDedupScratch, DistinctOwnerFilter, DistinctPair,
    DistinctScalar, DistinctValue, FlatTagTable, LocalByteHasher, MemoryPool, MergeGroupKey,
    MergePhaseGrant, OwnerFoldConfig, PairScratch, PairSource, TrackedReservation,
    dict_slot_cache_budget_bytes, estimate_flat_tag_table_bytes, fill_owner_region,
    flat_tag_table_next_growth_peak, fold_owner_region_subsplit,
    owner_region_partial_leaf_retained_bytes_for_sizes, split_dict_owner_region_pair_cap,
    split_dict_owner_region_partial_pair_cap, split_owner_region_pair_cap,
    split_owner_region_partial_pair_cap, table_hash,
};
#[cfg(test)]
use super::{
    OWNER_REGION_DISTINCT_FOLDS, OWNER_REGION_DISTINCT_SOURCE_VISITS,
    OWNER_REGION_DISTINCT_SUBDIVISIONS, OWNER_TABLE_GROWTH_EVENTS, Ordering, SCRATCH_BUILDS,
    observe_source_run,
};

/// Computes the full incoming replacement allocation bytes (`next_cap * size_of::<T>()`)
/// required when pushing `add` elements into `vec` triggers reallocation,
/// capturing the simultaneous `old + next` overlap peak before the old buffer
/// is freed, or `0` when existing capacity suffices.
#[inline]
#[must_use]
pub(super) fn vec_realloc_peak_bytes_for<T>(vec: &Vec<T>, add: usize) -> usize {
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
    let next_cap = vec.capacity().saturating_mul(2).max(needed).max(min_cap);
    next_cap.saturating_mul(size_of::<T>())
}

/// Advances `(running_net, peak_delta)` for one `Vec<T>` that will grow by
/// `add` elements sequentially after earlier containers have already finished
/// reallocating and freed their old buffers.
///
/// While `vec` reallocates, its old buffer and incoming `next_cap` buffer
/// coexist simultaneously (`running_net + new_bytes`), after which the old
/// buffer is freed and `running_net` advances by `new_bytes - old_bytes`.
#[inline]
pub(in crate::oracle::fused) fn accumulate_vec_realloc_peak<T>(
    vec: &Vec<T>,
    add: usize,
    running_net: &mut usize,
    peak_delta: &mut usize,
) {
    let new_bytes = vec_realloc_peak_bytes_for(vec, add);
    if new_bytes == 0 {
        return;
    }
    let old_bytes = vec.capacity().saturating_mul(size_of::<T>());
    *peak_delta = (*peak_delta).max(running_net.saturating_add(new_bytes));
    *running_net = running_net.saturating_add(new_bytes.saturating_sub(old_bytes));
}

/// Returns the maximum entries an empty `table` accepts before its next
/// reallocation, mirroring `flat_tag_table_insert_headroom` at `len == 0`.
#[inline]
fn flat_tag_table_empty_headroom(table: &FlatTagTable<u32>) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let cap = table.allocation_size().saturating_sub(GROUP_WIDTH) / BYTES_PER_SLOT;
    cap.saturating_sub(cap >> 2)
}

/// Returns how many further entries `table` accepts before its next
/// reallocation, mirroring the growth threshold used by
/// `flat_tag_table_next_growth_peak`.
///
/// Lets a dedup scratch skip per-pair growth arithmetic: while the result is
/// positive and the pair vector has spare capacity, an insert cannot allocate
/// and needs no memory-pool admission.
#[inline]
pub(super) fn flat_tag_table_insert_headroom(table: &FlatTagTable<u32>) -> usize {
    flat_tag_table_empty_headroom(table).saturating_sub(table.len())
}

/// Reusable scratch table deduplicating [`DictDistinctPair<V>`] entries by
/// `(pair_hash, key, val)` resolving dictionary bytes from [`DictRegistry`]
/// only on hash match.
pub(super) struct DictDedupScratch<V: DistinctValue> {
    /// Fingerprint table mapping `pair_hash -> seen index`.
    table: FlatTagTable<u32>,
    /// Unique pairs retained for exact equality verification.
    pub(super) seen: Vec<DictDistinctPair<V>>,
    /// Inserts remaining before the table's next growth; `0` forces the
    /// admission-checked slow path in `try_insert_pair`.
    headroom: usize,
    /// Reusable left/right front-coded comparison scratch owned across leaves.
    pub(super) cmp_scratch: DictComparisonScratch,
    /// Peak distinct-pair occupancy observed across completed leaves.
    pub(super) peak_occupancy: usize,
    /// Count of bounded pair-insertion overflows triggering refinement.
    pub(super) bounded_insert_failures: u64,
    /// Count of disjoint-routing-bit subdivision retries executed.
    pub(super) subdivision_retries: u64,
    /// Count of index growth rehashes performed.
    pub(super) rehashes: u64,
    /// Count of pairs physically written to merge-side destination buffers.
    pub(super) rescattered_pairs: u64,
    /// Successful pair insertions in the current leaf (tests only).
    #[cfg(test)]
    pub(super) inserted_pairs: usize,
}

impl<V: DistinctValue> DictDedupScratch<V> {
    /// Estimates heap bytes required by [`Self::with_capacity`].
    pub(super) fn estimate_capacity_bytes(init_cap: usize) -> usize {
        estimate_flat_tag_table_bytes(init_cap)
            .saturating_add(init_cap.saturating_mul(size_of::<DictDistinctPair<V>>()))
    }

    /// Creates a [`DictDedupScratch`] pre-sized for `init_cap` pairs.
    pub(super) fn with_capacity(init_cap: usize) -> Self {
        #[cfg(test)]
        SCRATCH_BUILDS.with(|n| n.set(n.get() + 1));
        let table = FlatTagTable::with_capacity(init_cap);
        let headroom = flat_tag_table_insert_headroom(&table);
        Self {
            table,
            seen: Vec::with_capacity(init_cap),
            headroom,
            cmp_scratch: DictComparisonScratch::default(),
            peak_occupancy: 0,
            bounded_insert_failures: 0,
            subdivision_retries: 0,
            rehashes: 0,
            rescattered_pairs: 0,
            #[cfg(test)]
            inserted_pairs: 0,
        }
    }

    /// Maximum distinct pairs that fit without growing either `self.table` or
    /// `self.seen`.
    #[inline]
    #[must_use]
    pub(super) fn bounded_capacity(&self) -> usize {
        self.seen
            .capacity()
            .min(flat_tag_table_empty_headroom(&self.table))
    }

    /// Drains accumulated telemetry counters from this dedup table into an
    /// [`super::metrics::OwnerFoldTelemetry`] delta and resets monotonic
    /// counters so repeated drains never double-count.
    pub(super) fn drain_telemetry(&mut self) -> super::metrics::OwnerFoldTelemetry {
        let delta = super::metrics::OwnerFoldTelemetry {
            scratch_capacity: self.allocated_bytes(),
            scratch_reuses: 0,
            dedup_occupancy: self.peak_occupancy,
            bounded_insert_failures: self.bounded_insert_failures,
            subdivision_retries: self.subdivision_retries,
            rehashes: self.rehashes,
            rescattered_pairs: self.rescattered_pairs,
        };
        self.bounded_insert_failures = 0;
        self.subdivision_retries = 0;
        self.rehashes = 0;
        self.rescattered_pairs = 0;
        delta
    }

    /// Clears all buffered entries while retaining capacities.
    fn reset(&mut self) {
        self.table.clear();
        self.seen.clear();
        self.headroom = flat_tag_table_insert_headroom(&self.table);
        #[cfg(test)]
        {
            self.inserted_pairs = 0;
        }
    }

    /// Returns heap bytes currently retained by this scratch owner.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.seen
                .capacity()
                .saturating_mul(size_of::<DictDistinctPair<V>>()),
        )
    }

    /// Probes `self.table` for `pair` using fallible dictionary equality,
    /// returning any front-coded resolution error before mutation.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors from [`DictRegistry::try_eq_ref`].
    #[inline]
    fn try_contains_pair(
        &mut self,
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
        dicts: &DictRegistry,
    ) -> DataFusionResult<bool> {
        let h = pair.pair_hash;
        let th = table_hash(h);
        let seen_ref = &self.seen;
        let cmp_scratch = &mut self.cmp_scratch;
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let existing = seen_ref[idx as usize];
            if existing.pair_hash != h || !existing.val.eq_val(pair.val, arena) {
                return false;
            }
            match dicts.try_eq_ref(existing.key, pair.key, cmp_scratch) {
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

    /// Probes or inserts `pair`, pre-admitting any growth via `tracked` before
    /// mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or propagates
    /// front-coded resolution errors.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct pairs exceeds `u32::MAX`.
    #[inline]
    fn try_insert_pair(
        &mut self,
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        if self.try_contains_pair(pair, arena, dicts)? {
            return Ok(false);
        }
        let h = pair.pair_hash;
        let th = table_hash(h);
        if self.headroom > 0 && self.seen.len() < self.seen.capacity() {
            let next_idx = u32::try_from(self.seen.len()).expect("distinct count fits in u32");
            let seen_ref = &self.seen;
            let _ = self.table.get_or_insert_with(
                th,
                |_| false,
                |&idx| table_hash(seen_ref[idx as usize].pair_hash),
                || next_idx,
            );
            self.seen.push(pair);
            #[cfg(test)]
            {
                self.inserted_pairs = self.inserted_pairs.saturating_add(1);
            }
            self.headroom -= 1;
            return Ok(true);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        if table_peak > 0 {
            self.rehashes = self.rehashes.saturating_add(1);
        }
        let vec_peak = vec_realloc_peak_bytes_for(&self.seen, 1);
        let total_peak = table_peak.saturating_add(vec_peak);
        if total_peak > 0 {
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
            |&idx| table_hash(seen_ref[idx as usize].pair_hash),
            || next_idx,
        );
        if table_peak > 0 {
            self.rehashes = self.rehashes.saturating_add(1);
        }
        self.seen.push(pair);
        #[cfg(test)]
        {
            self.inserted_pairs = self.inserted_pairs.saturating_add(1);
        }
        if total_peak > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        self.headroom = flat_tag_table_insert_headroom(&self.table);
        Ok(true)
    }

    /// Probes or inserts `pair` into this bounded scratch table, returning
    /// [`BoundedPairInsert::Overflow`] without allocating or mutating `self`
    /// once `self.seen.len() >= max_pairs` and `pair` is not already present.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving growth
    /// within `max_pairs` exceeds `tracked` or propagates front-coded
    /// resolution errors.
    #[inline]
    fn try_insert_pair_bounded(
        &mut self,
        pair: DictDistinctPair<V>,
        max_pairs: usize,
        arena: &ByteArena,
        dicts: &DictRegistry,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<BoundedPairInsert> {
        if self.seen.len() >= max_pairs {
            if self.try_contains_pair(pair, arena, dicts)? {
                return Ok(BoundedPairInsert::Duplicate);
            }
            return Ok(BoundedPairInsert::Overflow);
        }
        if self.try_insert_pair(pair, arena, dicts, tracked, base_bytes)? {
            Ok(BoundedPairInsert::Inserted)
        } else {
            Ok(BoundedPairInsert::Duplicate)
        }
    }
}

/// Direct-mapped cache entry mapping an immutable `(dict_id, code)` reference
/// to its resolved slot index inside [`DictLocalGroupCounts`].
#[derive(Clone, Copy)]
pub(super) struct DictCodeSlotEntry {
    /// Cached immutable dictionary reference.
    key: DictCodeRef,
    /// Resolved local group slot index, or `u32::MAX` when empty.
    slot: u32,
}

impl DictCodeSlotEntry {
    /// Empty sentinel slot.
    const EMPTY: Self = Self {
        key: DictCodeRef::NULL,
        slot: u32::MAX,
    };
}

/// Computes the direct-mapped cache slot index for `key` within
/// [`DICT_LOCAL_SLOT_CACHE_SLOTS`] using fast integer mixing with zero string
/// hashing or dictionary lookup.
#[inline]
#[must_use]
const fn dict_code_slot_cache_index(key: DictCodeRef) -> usize {
    let mixed = key.code ^ key.dict_id.wrapping_mul(0x9E37_79B9);
    (mixed as usize) & (DICT_LOCAL_SLOT_CACHE_SLOTS - 1)
}

/// Populates a fresh direct-mapped `(DictCodeRef -> local_slot)` lookup cache
/// from existing non-null `keys`.
///
/// # Panics
///
/// Panics if `keys.len()` exceeds `u32::MAX`.
fn populate_code_slot_cache(keys: &[DictCodeRef]) -> Vec<DictCodeSlotEntry> {
    let mut cache = vec![DictCodeSlotEntry::EMPTY; DICT_LOCAL_SLOT_CACHE_SLOTS];
    for (existing_slot, &existing_key) in keys.iter().enumerate() {
        if !existing_key.is_null() {
            let idx = dict_code_slot_cache_index(existing_key);
            cache[idx] = DictCodeSlotEntry {
                key: existing_key,
                slot: u32::try_from(existing_slot).expect("local group slot fits in u32"),
            };
        }
    }
    cache
}

/// Partition-local accumulator batching unique distinct counts per
/// [`DictCodeRef`] group key before emitting into [`DictMergeTable`].
pub(super) struct DictLocalGroupCounts {
    /// Open-addressed table mapping `group_hash -> dense group index`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Accumulated unique distinct counts parallel to `keys`.
    counts: Vec<u64>,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
    /// Dedicated slot index for SQL `NULL` (`DictCodeRef::NULL`), avoiding
    /// hash-table lookup on repeated null groups.
    null_slot: Option<u32>,
    /// Lazily pre-admitted direct-mapped `(DictCodeRef -> local_slot)` cache
    /// so repeated surviving pairs for the same `(dict_id, code)` increment
    /// `counts[slot] += 1` directly without re-hashing or string comparison,
    /// while preserving exact cross-dictionary equality and collision safety.
    code_slot_cache: Vec<DictCodeSlotEntry>,
    /// Set to `true` when the memory pool or owner region budget refuses lazy
    /// cache admission so subsequent misses fall back cleanly to `table`
    /// without retrying or stealing headroom from sibling owners.
    cache_failed: bool,
    /// Per-owner region byte ceiling bounding lazy slot-cache admission so an
    /// owner whose share omitted the cache cannot claim sibling grant headroom.
    region_budget: usize,
    /// Count of direct `(dict_id, code)` slot cache hits (test telemetry).
    #[cfg(test)]
    pub(super) slot_cache_hits: usize,
}

impl DictLocalGroupCounts {
    /// Creates an empty [`DictLocalGroupCounts`] with an unbounded region
    /// budget for tests.
    #[cfg(test)]
    #[must_use]
    pub(super) fn new() -> Self {
        Self::with_region_budget(usize::MAX, dict_slot_cache_budget_bytes(usize::MAX))
    }

    /// Creates an empty [`DictLocalGroupCounts`] bounded by `region_budget`
    /// and pre-decided `slot_cache_bytes` (`0` disables lazy cache creation so
    /// sizing, leaf admission, and cache construction share one decision).
    #[must_use]
    pub(super) fn with_region_budget(region_budget: usize, slot_cache_bytes: usize) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            last: None,
            null_slot: None,
            code_slot_cache: Vec::new(),
            cache_failed: slot_cache_bytes == 0,
            region_budget,
            #[cfg(test)]
            slot_cache_hits: 0,
        }
    }

    /// Releases the transient `(DictCodeRef -> local_slot)` lookup cache once
    /// sub-bucket accumulation finishes and before handing counts off to merge.
    #[cfg(test)]
    pub(super) fn release_cache(&mut self) {
        self.code_slot_cache = Vec::new();
    }

    /// Clears logical entries while retaining hash-table, vector, and optional
    /// direct-mapped slot-cache allocations for reuse across leaves.
    fn clear_entries(&mut self) {
        if self.keys.is_empty() {
            debug_assert!(self.table.is_empty());
            debug_assert!(self.last.is_none());
            debug_assert!(self.null_slot.is_none());
            return;
        }
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.counts.clear();
        self.last = None;
        self.null_slot = None;
        if !self.code_slot_cache.is_empty() {
            self.code_slot_cache.fill(DictCodeSlotEntry::EMPTY);
        }
    }

    /// Prepares this reusable count accumulator for a new leaf bounded by
    /// `region_budget` and `slot_cache_bytes`, reconciling its `tracked`
    /// reservation and dropping oversized backing if a tighter lane requires it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reconciling `tracked`
    /// fails.
    pub(super) fn prepare_for_leaf(
        &mut self,
        region_budget: usize,
        slot_cache_bytes: usize,
        dedup_bytes: usize,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        if !self.keys.is_empty() {
            self.clear_entries();
        }
        let remaining_budget = region_budget.saturating_sub(dedup_bytes);
        if !self.code_slot_cache.is_empty()
            && (slot_cache_bytes == 0 || self.allocated_bytes() > remaining_budget)
        {
            self.code_slot_cache = Vec::new();
        }
        if self.allocated_bytes() > remaining_budget {
            *self = Self::with_region_budget(remaining_budget, slot_cache_bytes);
        } else {
            self.region_budget = remaining_budget;
            self.cache_failed = slot_cache_bytes == 0;
        }
        tracked.sync_exact(self.allocated_bytes())
    }

    /// Returns heap bytes currently retained by this accumulator.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.code_slot_cache
                    .capacity()
                    .saturating_mul(size_of::<DictCodeSlotEntry>()),
            )
    }

    /// Probes `self.table` for `key` with precomputed `hash` using fallible
    /// dictionary equality.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors from [`DictRegistry::try_eq_ref`].
    fn find_slot(
        &self,
        key: DictCodeRef,
        hash: u64,
        dicts: &DictRegistry,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<Option<usize>> {
        let th = table_hash(hash);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let s = idx as usize;
            if hashes_ref[s] != hash {
                return false;
            }
            match dicts.try_eq_ref(keys_ref[s], key, scratch) {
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
        Ok(found.map(|&slot_u32| slot_u32 as usize))
    }

    /// Inserts a new `(key, hash)` entry with initial count `1`, pre-admitting
    /// table and vector reallocation peak against `tracked`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    fn insert_new_slot(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_peak = vec_realloc_peak_bytes_for(&self.keys, 1)
            .saturating_add(vec_realloc_peak_bytes_for(&self.hashes, 1))
            .saturating_add(vec_realloc_peak_bytes_for(&self.counts, 1));
        let total_peak = table_peak.saturating_add(vec_peak);
        if total_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let hashes_ref = &self.hashes;
        let _ = self.table.get_or_insert_with(
            table_hash(hash),
            |_| false,
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        self.keys.push(key);
        self.hashes.push(hash);
        self.counts.push(1);
        if total_peak > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(next_idx as usize)
    }

    /// Updates the dedicated `NULL` slot or lazily initialized direct-mapped
    /// `(dict_id, code) -> local_slot` cache after resolving `slot`.
    ///
    /// # Panics
    ///
    /// Panics if `slot` exceeds `u32::MAX`.
    fn record_cached_slot(
        &mut self,
        key: DictCodeRef,
        slot: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) {
        let slot_u32 = u32::try_from(slot).expect("local group slot fits in u32");
        if key.is_null() {
            self.null_slot = Some(slot_u32);
            return;
        }
        if self.code_slot_cache.is_empty() && !self.cache_failed && self.keys.len() >= 2 {
            let cache_bytes =
                DICT_LOCAL_SLOT_CACHE_SLOTS.saturating_mul(size_of::<DictCodeSlotEntry>());
            let target = base_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(cache_bytes);
            if target <= self.region_budget && tracked.try_grow_to(target).is_ok() {
                self.code_slot_cache = populate_code_slot_cache(&self.keys);
            } else {
                self.cache_failed = true;
            }
        }
        if !self.code_slot_cache.is_empty() {
            let cidx = dict_code_slot_cache_index(key);
            self.code_slot_cache[cidx] = DictCodeSlotEntry {
                key,
                slot: slot_u32,
            };
        }
    }

    /// Increments the unique count for `key` by 1, checking the 1-register MRU
    /// slot, dedicated `NULL` slot, and direct-mapped `(dict_id, code)` slot
    /// cache before falling back to semantic hashing and [`FlatTagTable`]
    /// lookup. Pre-admits any growth against `tracked`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    pub(super) fn try_add_one(
        &mut self,
        key: DictCodeRef,
        dicts: &DictRegistry,
        hasher: &LocalByteHasher,
        scratch: &mut DictComparisonScratch,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if let Some((lk, lslot)) = self.last
            && lk == key
        {
            self.counts[lslot] = self.counts[lslot].saturating_add(1);
            return Ok(());
        }
        let cached_slot = if key.is_null() {
            self.null_slot.map(|s| s as usize)
        } else if !self.code_slot_cache.is_empty() {
            let cached = self.code_slot_cache[dict_code_slot_cache_index(key)];
            (cached.slot != u32::MAX && cached.key == key).then_some(cached.slot as usize)
        } else {
            None
        };
        if let Some(slot) = cached_slot {
            self.counts[slot] = self.counts[slot].saturating_add(1);
            self.last = Some((key, slot));
            #[cfg(test)]
            {
                self.slot_cache_hits = self.slot_cache_hits.saturating_add(1);
            }
            return Ok(());
        }
        let hash = dicts.try_hash_ref(key, hasher, scratch)?;
        let slot = if let Some(existing) = self.find_slot(key, hash, dicts, scratch)? {
            self.counts[existing] = self.counts[existing].saturating_add(1);
            existing
        } else {
            self.insert_new_slot(key, hash, tracked, base_bytes)?
        };
        self.record_cached_slot(key, slot, tracked, base_bytes);
        self.last = Some((key, slot));
        Ok(())
    }

    /// Emits all accumulated `(key, hash, count)` entries into `on_group`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// errors from `on_group`.
    #[cfg(test)]
    pub(super) fn emit_into(
        self,
        cancel: Option<&CancellationToken>,
        mut on_group: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (i, ((key, hash), count)) in self
            .keys
            .into_iter()
            .zip(self.hashes)
            .zip(self.counts)
            .enumerate()
        {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_group(key, hash, count)?;
        }
        Ok(())
    }

    /// Emits all accumulated `(key, hash, count)` entries into `on_group` and
    /// clears logical entries while retaining allocated backing for reuse.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// errors from `on_group`.
    pub(super) fn emit_and_clear(
        &mut self,
        cancel: Option<&CancellationToken>,
        mut on_group: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let len = self.keys.len();
        for i in 0..len {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_group(self.keys[i], self.hashes[i], self.counts[i])?;
        }
        self.clear_entries();
        Ok(())
    }
}

/// Partition-local accumulator batching deduplicated [`DistinctScalar`] lists
/// per [`DictCodeRef`] group key before emitting into [`DictMergeTable`] in
/// `Partial` mode.
pub(super) struct DictLocalGroupValues {
    /// Open-addressed table mapping `group_hash -> dense group index`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys.
    keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Deduplicated scalar lists parallel to `keys`.
    values: Vec<Vec<DistinctScalar>>,
    /// Running heap bytes for inner `values` vectors and any payloads charged
    /// directly to this accumulator's reservation.
    inner_bytes: usize,
    /// Running heap bytes for owned [`DistinctScalar`] payloads charged on an
    /// external destination reservation during zero-double-charge transfer.
    external_payload_bytes: usize,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
    /// Dedicated slot index for SQL `NULL` (`DictCodeRef::NULL`).
    null_slot: Option<u32>,
    /// Lazily pre-admitted direct-mapped `(DictCodeRef -> local_slot)` cache.
    code_slot_cache: Vec<DictCodeSlotEntry>,
    /// Set to `true` when the memory pool or owner region budget refuses lazy
    /// cache admission.
    cache_failed: bool,
    /// Per-owner region byte ceiling bounding lazy slot-cache admission so an
    /// owner whose share omitted the cache cannot claim sibling grant headroom.
    region_budget: usize,
}

impl DictLocalGroupValues {
    /// Creates an empty [`DictLocalGroupValues`] with an unbounded region
    /// budget for tests.
    #[cfg(test)]
    #[must_use]
    pub(super) fn new() -> Self {
        Self::with_region_budget(usize::MAX, dict_slot_cache_budget_bytes(usize::MAX))
    }

    /// Creates an empty [`DictLocalGroupValues`] bounded by `region_budget`
    /// and pre-decided `slot_cache_bytes` (`0` disables lazy cache creation so
    /// sizing, leaf admission, and cache construction share one decision).
    #[must_use]
    pub(super) fn with_region_budget(region_budget: usize, slot_cache_bytes: usize) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            values: Vec::new(),
            inner_bytes: 0,
            external_payload_bytes: 0,
            last: None,
            null_slot: None,
            code_slot_cache: Vec::new(),
            cache_failed: slot_cache_bytes == 0,
            region_budget,
        }
    }

    /// Clears logical entries and resets `inner_bytes` while retaining outer
    /// hash-table, vector, and optional slot-cache capacities for reuse.
    pub(super) fn clear_entries(&mut self) {
        if self.keys.is_empty() {
            debug_assert!(self.table.is_empty());
            debug_assert_eq!(self.inner_bytes, 0);
            debug_assert_eq!(self.external_payload_bytes, 0);
            debug_assert!(self.last.is_none());
            debug_assert!(self.null_slot.is_none());
            return;
        }
        self.table.clear();
        self.keys.clear();
        self.hashes.clear();
        self.values.clear();
        self.inner_bytes = 0;
        self.external_payload_bytes = 0;
        self.last = None;
        self.null_slot = None;
        if !self.code_slot_cache.is_empty() {
            self.code_slot_cache.fill(DictCodeSlotEntry::EMPTY);
        }
    }

    /// Prepares this reusable `Partial` value accumulator for a new leaf
    /// bounded by `region_budget` and `slot_cache_bytes`, reconciling its
    /// `tracked` reservation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reconciling `tracked`
    /// fails.
    pub(super) fn prepare_for_leaf(
        &mut self,
        region_budget: usize,
        slot_cache_bytes: usize,
        dedup_bytes: usize,
        tracked: &mut TrackedReservation,
    ) -> DataFusionResult<()> {
        if !self.keys.is_empty() {
            self.clear_entries();
        }
        let remaining_budget = region_budget.saturating_sub(dedup_bytes);
        if !self.code_slot_cache.is_empty()
            && (slot_cache_bytes == 0 || self.allocated_bytes() > remaining_budget)
        {
            self.code_slot_cache = Vec::new();
        }
        if self.allocated_bytes() > remaining_budget {
            *self = Self::with_region_budget(remaining_budget, slot_cache_bytes);
        } else {
            self.region_budget = remaining_budget;
            self.cache_failed = slot_cache_bytes == 0;
        }
        tracked.sync_exact(self.allocated_bytes())
    }

    /// Returns heap bytes currently retained by this accumulator.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.values
                    .capacity()
                    .saturating_mul(size_of::<Vec<DistinctScalar>>()),
            )
            .saturating_add(self.inner_bytes)
            .saturating_add(
                self.code_slot_cache
                    .capacity()
                    .saturating_mul(size_of::<DictCodeSlotEntry>()),
            )
    }

    /// Probes `self.table` for `key` with precomputed `hash` using fallible
    /// dictionary equality.
    ///
    /// # Errors
    ///
    /// Propagates front-coded resolution errors from [`DictRegistry::try_eq_ref`].
    fn find_slot(
        &self,
        key: DictCodeRef,
        hash: u64,
        dicts: &DictRegistry,
        scratch: &mut DictComparisonScratch,
    ) -> DataFusionResult<Option<usize>> {
        let th = table_hash(hash);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let mut eq_err: Option<DataFusionError> = None;
        let found = self.table.find(th, |&idx| {
            if eq_err.is_some() {
                return false;
            }
            let s = idx as usize;
            if hashes_ref[s] != hash {
                return false;
            }
            match dicts.try_eq_ref(keys_ref[s], key, scratch) {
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
        Ok(found.map(|&slot_u32| slot_u32 as usize))
    }

    /// Inserts a new `(key, hash)` slot with an empty scalar bucket,
    /// pre-admitting table and vector reallocation peak against `tracked`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    fn insert_new_slot(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_peak = vec_realloc_peak_bytes_for(&self.keys, 1)
            .saturating_add(vec_realloc_peak_bytes_for(&self.hashes, 1))
            .saturating_add(vec_realloc_peak_bytes_for(&self.values, 1));
        let total_peak = table_peak.saturating_add(vec_peak);
        if total_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let hashes_ref = &self.hashes;
        let _ = self.table.get_or_insert_with(
            table_hash(hash),
            |_| false,
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        self.keys.push(key);
        self.hashes.push(hash);
        self.values.push(Vec::new());
        if total_peak > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(next_idx as usize)
    }

    /// Updates the dedicated `NULL` slot or lazily initialized direct-mapped
    /// `(dict_id, code) -> local_slot` cache after resolving `slot`.
    ///
    /// # Panics
    ///
    /// Panics if `slot` exceeds `u32::MAX`.
    fn record_cached_slot(
        &mut self,
        key: DictCodeRef,
        slot: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) {
        let slot_u32 = u32::try_from(slot).expect("local group slot fits in u32");
        if key.is_null() {
            self.null_slot = Some(slot_u32);
            return;
        }
        if self.code_slot_cache.is_empty() && !self.cache_failed && self.keys.len() >= 2 {
            let cache_bytes =
                DICT_LOCAL_SLOT_CACHE_SLOTS.saturating_mul(size_of::<DictCodeSlotEntry>());
            let local_target = base_bytes
                .saturating_add(self.allocated_bytes())
                .saturating_add(cache_bytes);
            let region_target = local_target.saturating_add(self.external_payload_bytes);
            if region_target <= self.region_budget && tracked.try_grow_to(local_target).is_ok() {
                self.code_slot_cache = populate_code_slot_cache(&self.keys);
            } else {
                self.cache_failed = true;
            }
        }
        if !self.code_slot_cache.is_empty() {
            let cidx = dict_code_slot_cache_index(key);
            self.code_slot_cache[cidx] = DictCodeSlotEntry {
                key,
                slot: slot_u32,
            };
        }
    }

    /// Resolves or inserts the local group slot for `key`, consulting the MRU
    /// register, dedicated `NULL` slot, and direct-mapped code cache first.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or propagates
    /// front-coded dictionary resolution errors.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    fn resolve_slot(
        &mut self,
        key: DictCodeRef,
        dict_cfg: &DictOwnerFoldConfig<'_>,
        scratch: &mut DictComparisonScratch,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        if let Some((lk, lslot)) = self.last
            && lk == key
        {
            return Ok(lslot);
        }
        if key.is_null()
            && let Some(slot_u32) = self.null_slot
        {
            let s = slot_u32 as usize;
            self.last = Some((key, s));
            return Ok(s);
        }
        if !key.is_null() && !self.code_slot_cache.is_empty() {
            let cached = self.code_slot_cache[dict_code_slot_cache_index(key)];
            if cached.slot != u32::MAX && cached.key == key {
                let s = cached.slot as usize;
                self.last = Some((key, s));
                return Ok(s);
            }
        }
        let hash = dict_cfg
            .dicts
            .try_hash_ref(key, dict_cfg.cfg.hasher, scratch)?;
        let resolved = match self.find_slot(key, hash, dict_cfg.dicts, scratch)? {
            Some(existing) => existing,
            None => self.insert_new_slot(key, hash, tracked, base_bytes)?,
        };
        self.record_cached_slot(key, resolved, tracked, base_bytes);
        self.last = Some((key, resolved));
        Ok(resolved)
    }

    /// Appends one deduplicated `entry` into its local group bucket,
    /// pre-admitting table, vector, cache, and scalar payload growth against
    /// `tracked` before materializing the scalar or mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or propagates
    /// front-coded dictionary resolution errors.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    #[cfg(test)]
    pub(super) fn try_add_value<V: DistinctValue>(
        &mut self,
        entry: DictDistinctPair<V>,
        dict_cfg: &DictOwnerFoldConfig<'_>,
        scratch: &mut DictComparisonScratch,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        let slot = self.resolve_slot(entry.key, dict_cfg, scratch, tracked, base_bytes)?;
        let payload_bytes = entry.val.scalar_extra_heap_bytes(dict_cfg.cfg.arena);
        let cur_alloc = self.allocated_bytes();
        let dst = &mut self.values[slot];
        let cap_before = dst.capacity();
        let inner_peak = vec_realloc_peak_bytes_for(dst, 1);
        let need = inner_peak.saturating_add(payload_bytes);
        if need > 0 {
            tracked.try_grow_to(base_bytes.saturating_add(cur_alloc).saturating_add(need))?;
        }
        let scalar = entry.val.to_scalar(dict_cfg.cfg.arena);
        dst.push(scalar);
        let cap_delta = dst.capacity().saturating_sub(cap_before);
        self.inner_bytes = self
            .inner_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()))
            .saturating_add(payload_bytes);
        if inner_peak > 0 && cap_before > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Appends one deduplicated `entry` into its local group bucket, admitting
    /// outer/inner container growth against `values_tracked` and owned
    /// [`DistinctScalar`] heap payload bytes directly against `payload_tracked`
    /// so subsequent transfer into [`super::DictMergeTable`] moves ownership
    /// without transient double-charging.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM (rolling back any
    /// uncommitted inner-vector reservation growth before returning) or
    /// propagates front-coded dictionary resolution errors.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds
    /// `u32::MAX`.
    pub(super) fn try_add_value_transfer<V: DistinctValue>(
        &mut self,
        entry: DictDistinctPair<V>,
        dict_cfg: &DictOwnerFoldConfig<'_>,
        scratch: &mut DictComparisonScratch,
        (values_tracked, values_base): (&mut TrackedReservation, usize),
        (payload_tracked, payload_base, pending_payload_bytes): (
            &mut TrackedReservation,
            usize,
            &mut usize,
        ),
    ) -> DataFusionResult<()> {
        let slot = self.resolve_slot(entry.key, dict_cfg, scratch, values_tracked, values_base)?;
        let payload_bytes = entry.val.scalar_extra_heap_bytes(dict_cfg.cfg.arena);
        let cur_alloc = self.allocated_bytes();
        let dst = &mut self.values[slot];
        let cap_before = dst.capacity();
        let inner_peak = vec_realloc_peak_bytes_for(dst, 1);
        if inner_peak > 0 {
            values_tracked.try_grow_to(
                values_base
                    .saturating_add(cur_alloc)
                    .saturating_add(inner_peak),
            )?;
        }
        if payload_bytes > 0 {
            let target = payload_base
                .saturating_add(*pending_payload_bytes)
                .saturating_add(payload_bytes);
            if let Err(err) = payload_tracked.try_grow_to(target) {
                if inner_peak > 0 {
                    let _ = values_tracked.sync_exact(values_base.saturating_add(cur_alloc));
                }
                return Err(err);
            }
        }
        let scalar = entry.val.to_scalar(dict_cfg.cfg.arena);
        dst.push(scalar);
        let cap_delta = dst.capacity().saturating_sub(cap_before);
        self.inner_bytes = self
            .inner_bytes
            .saturating_add(cap_delta.saturating_mul(size_of::<DistinctScalar>()));
        *pending_payload_bytes = pending_payload_bytes.saturating_add(payload_bytes);
        self.external_payload_bytes = self.external_payload_bytes.saturating_add(payload_bytes);
        if inner_peak > 0 && cap_before > 0 {
            values_tracked.sync_exact(values_base.saturating_add(self.allocated_bytes()))?;
        }
        Ok(())
    }

    /// Emits all accumulated `(key, hash, scalars)` group batches into
    /// `on_group` by moving each scalar vector out, then clears logical entries
    /// while retaining outer table and vector capacities for reuse.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// errors from `on_group`.
    pub(super) fn emit_and_clear(
        &mut self,
        cancel: Option<&CancellationToken>,
        mut on_group: impl FnMut(DictCodeRef, u64, Vec<DistinctScalar>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let len = self.keys.len();
        for i in 0..len {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let key = self.keys[i];
            let hash = self.hashes[i];
            let scalars = std::mem::take(&mut self.values[i]);
            on_group(key, hash, scalars)?;
        }
        self.clear_entries();
        Ok(())
    }
}

/// Immutable configuration shared across recursive bounded dictionary
/// owner-region distinct fold calls.
pub(super) struct DictOwnerFoldConfig<'a> {
    /// Core owner-region fold configuration.
    pub(super) cfg: OwnerFoldConfig<'a>,
    /// Shared immutable dictionary registry for cross-dictionary equality.
    pub(super) dicts: &'a DictRegistry,
    /// Single cache-eligibility byte budget shared across sizing, leaf
    /// admission, and lazy slot-cache construction (`0` when omitted).
    pub(super) slot_cache_bytes: usize,
}

/// Scans `chunks` for pairs matching `filter` and inserts them into bounded
/// `dedup` storage, returning `Some(overflow_pair_hash)` on capacity or
/// `Partial` owner-region overflow and `None` when the leaf finishes cleanly.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if a single distinct value
/// exceeds the bounded `Partial` owner-region byte limit or reservation growth
/// fails, [`DataFusionError::Execution`] on cancellation, or propagates
/// front-coded dictionary resolution errors.
fn scan_dict_owner_region_leaf<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    filter: DistinctOwnerFilter,
    dict_cfg: &DictOwnerFoldConfig<'_>,
    dedup: &mut DictDedupScratch<V>,
    tracked: &mut TrackedReservation,
    acc_bytes: usize,
) -> DataFusionResult<Option<u64>> {
    let cfg = &dict_cfg.cfg;
    let dicts = dict_cfg.dicts;
    let mut overflow_pair_hash: Option<u64> = None;
    let mut leaf_payload_bytes = 0usize;
    let dict_cache_bytes = dict_cfg.slot_cache_bytes;
    let mut seen_checked = 0usize;
    'scan: for chunk in chunks {
        for &entry in chunk {
            if seen_checked.is_multiple_of(4_096)
                && cfg.cancel.is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            seen_checked = seen_checked.wrapping_add(1);
            if !filter.pair.matches(entry.pair_hash) {
                continue;
            }
            if let Some(group) = filter.group
                && !group.matches(dicts.try_hash_ref(
                    entry.key,
                    cfg.hasher,
                    &mut dedup.cmp_scratch,
                )?)
            {
                continue;
            }
            let entry_payload = if cfg.partial_region_bytes.is_some() {
                entry.val.scalar_extra_heap_bytes(cfg.arena)
            } else {
                0
            };
            if let Some(region_limit) = cfg.partial_region_bytes {
                let next_retained = owner_region_partial_leaf_retained_bytes_for_sizes(
                    dedup.seen.len().saturating_add(1),
                    size_of::<DictDistinctPair<V>>(),
                    size_of::<DictCodeRef>(),
                    dict_cache_bytes,
                    dedup.allocated_bytes(),
                )
                .saturating_add(leaf_payload_bytes)
                .saturating_add(entry_payload);
                if next_retained > region_limit {
                    if dedup.seen.is_empty() {
                        return Err(DataFusionError::ResourcesExhausted(
                            "single distinct value exceeds bounded Partial owner-region byte limit"
                                .to_owned(),
                        ));
                    }
                    if dedup.try_contains_pair(entry, cfg.arena, dicts)? {
                        continue;
                    }
                    overflow_pair_hash = Some(entry.pair_hash);
                    break 'scan;
                }
            }
            match dedup.try_insert_pair_bounded(
                entry,
                cfg.max_pair_slots,
                cfg.arena,
                dicts,
                tracked,
                acc_bytes,
            )? {
                BoundedPairInsert::Duplicate => {}
                BoundedPairInsert::Inserted => {
                    leaf_payload_bytes = leaf_payload_bytes.saturating_add(entry_payload);
                }
                BoundedPairInsert::Overflow => {
                    overflow_pair_hash = Some(entry.pair_hash);
                    break 'scan;
                }
            }
        }
    }
    #[cfg(test)]
    OWNER_REGION_DISTINCT_SOURCE_VISITS.fetch_add(seen_checked, Ordering::Relaxed);
    Ok(overflow_pair_hash)
}

/// Folds dictionary-keyed distinct `chunks` matching `filter` directly into
/// bounded [`DictDedupScratch`] storage and invokes `on_deduped_pairs` once per
/// non-overflowing leaf, recursively refining the `pair_hash` split into 8
/// finer sub-splits on overflow without allocating or copying destination
/// repartition buckets.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if reserving bounded pair
/// or accumulator storage exceeds `tracked` or hash bits are exhausted, or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn fold_dict_owner_region_subsplit<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    filter: DistinctOwnerFilter,
    dict_cfg: &DictOwnerFoldConfig<'_>,
    dedup: &mut DictDedupScratch<V>,
    tracked: &mut TrackedReservation,
    acc_bytes: &mut usize,
    on_deduped_pairs: &mut impl FnMut(
        &[DictDistinctPair<V>],
        &mut DictComparisonScratch,
        &mut TrackedReservation,
        usize,
    ) -> DataFusionResult<usize>,
) -> DataFusionResult<()> {
    if dict_cfg
        .cfg
        .cancel
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    #[cfg(test)]
    observe_source_run(chunks);
    dedup.reset();
    let overflow_pair_hash =
        scan_dict_owner_region_leaf(chunks, filter, dict_cfg, dedup, tracked, *acc_bytes)?;
    if let Some(overflow_hash) = overflow_pair_hash {
        dedup.bounded_insert_failures = dedup.bounded_insert_failures.saturating_add(1);
        #[cfg(test)]
        OWNER_REGION_DISTINCT_SUBDIVISIONS.fetch_add(1, Ordering::Relaxed);
        let all_same_pair_hash = !dedup.seen.is_empty()
            && dedup
                .seen
                .iter()
                .all(|pair| pair.pair_hash == overflow_hash);
        // Discard partial leaf results immediately before refining or failing.
        dedup.reset();
        if !filter.can_refine() || all_same_pair_hash {
            return Err(DataFusionError::ResourcesExhausted(
                "distinct owner-region split exhausted hash bits within bounded pair capacity"
                    .to_owned(),
            ));
        }
        dedup.subdivision_retries = dedup.subdivision_retries.saturating_add(1);
        for sub in 0..8u64 {
            fold_dict_owner_region_subsplit(
                chunks,
                filter.refine_pair_child(sub),
                dict_cfg,
                dedup,
                tracked,
                acc_bytes,
                on_deduped_pairs,
            )?;
        }
        return Ok(());
    }

    dedup.peak_occupancy = dedup.peak_occupancy.max(dedup.seen.len());
    if !dedup.seen.is_empty() {
        #[cfg(test)]
        OWNER_REGION_DISTINCT_FOLDS.fetch_add(1, Ordering::Relaxed);
        let dedup_bytes = dedup.allocated_bytes();
        *acc_bytes = on_deduped_pairs(&dedup.seen, &mut dedup.cmp_scratch, tracked, dedup_bytes)?;
        dedup.reset();
    }
    Ok(())
}

impl<K: MergeGroupKey, V: DistinctValue> PairScratch<DistinctDedupScratch<K, V>> {
    /// Folds the full partition into one table first. Only a failed insertion
    /// can hand the untouched source to parallel prefix owners. Serial overflow
    /// reuses the same table across children.
    ///
    /// # Errors
    /// Propagates admission, cancellation, hash exhaustion and emission failures.
    pub(super) fn partition_fold<'a>(
        &mut self,
        ctx: &DedupContext<'a>,
        chunks: &[Vec<DistinctPair<K, V>>],
        total_pairs: usize,
        partial: bool,
        mut emit: impl FnMut(
            &[DistinctPair<K, V>],
            &mut TrackedReservation,
            usize,
        ) -> DataFusionResult<usize>,
    ) -> DataFusionResult<Option<OwnerFoldConfig<'a>>> {
        let fit = |workers| {
            let bytes = ctx
                .owner_share
                .sub_share(workers)
                .bytes()
                .min(self.budget / workers);
            let slots = if partial {
                split_owner_region_partial_pair_cap::<K, V>(bytes.saturating_sub(self.payload))
            } else {
                split_owner_region_pair_cap::<K, V>(bytes)
            }?;
            Some(OwnerFoldConfig {
                arena: ctx.arena,
                hasher: ctx.hasher,
                cancel: ctx.cancel,
                max_pair_slots: total_pairs.min(slots),
                filter_by_group_hash: false,
                partial_region_bytes: partial.then_some(bytes),
            })
        };
        let single = fit(1).ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "distinct owner region ({} bytes) cannot fit a single pair",
                ctx.owner_share.bytes().min(self.budget)
            ))
        })?;
        let workers = ctx.child_workers();
        let parallel = (workers > 1 && total_pairs >= workers)
            .then(|| fit(workers))
            .flatten();
        let root = DistinctOwnerFilter::root(ctx.partition_plan.radix_shift());
        let (dedup, tracked) = self.typed(partial, ctx.memory_pool, ctx.phase_grant)?;
        #[cfg(test)]
        let initial = dedup.allocated_bytes();
        if let Some(parallel) = parallel {
            if !fill_owner_region(PairSource::native(chunks), root, &single, dedup, tracked, 0)? {
                // Preserve root telemetry before releasing backing for child workers.
                self.release_storage();
                return Ok(Some(parallel));
            }
            emit(&dedup.seen, tracked, dedup.allocated_bytes())?;
        } else {
            fold_owner_region_subsplit(chunks, root, &single, dedup, tracked, &mut 0, &mut emit)?;
        }
        #[cfg(test)]
        if dedup.allocated_bytes() > initial {
            OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
        }
        Ok(None)
    }

    /// Retains one admitted typed table across prefixes and owner slices.
    ///
    /// # Errors
    ///
    /// Returns a resource error if the fitted table cannot be admitted.
    pub(super) fn typed(
        &mut self,
        partial: bool,
        pool: &Arc<dyn MemoryPool>,
        grant: Option<&Arc<MergePhaseGrant>>,
    ) -> DataFusionResult<&mut (DistinctDedupScratch<K, V>, TrackedReservation)> {
        if let Some(ref mut storage) = self.storage {
            storage.0.reset();
            self.reuses = self.reuses.saturating_add(1);
            return Ok(storage);
        }
        let dedup_budget = self.budget.saturating_sub(self.payload);
        let max_pair_slots = if partial {
            split_owner_region_partial_pair_cap::<K, V>(dedup_budget)
        } else {
            split_owner_region_pair_cap::<K, V>(dedup_budget)
        }
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "distinct owner region ({dedup_budget} bytes) cannot fit a single pair"
            ))
        })?;
        let init_cap = self.expected.min(max_pair_slots);

        let mut dedup_tracked =
            TrackedReservation::for_merge_work("FusedDistinct::dedup_filtered_fold", pool, grant);
        dedup_tracked.sync_exact(DistinctDedupScratch::<K, V>::estimate_capacity_bytes(
            init_cap,
        ))?;
        let dedup = DistinctDedupScratch::<K, V>::with_capacity(init_cap);
        let alloc_after_init = dedup.allocated_bytes();
        self.peak_capacity = self.peak_capacity.max(alloc_after_init);
        dedup_tracked.sync_exact(alloc_after_init)?;

        Ok(self.storage.insert((dedup, dedup_tracked)))
    }
}

impl<V: DistinctValue> PairScratch<DictDedupScratch<V>> {
    /// Returns the optional dictionary code-slot cache byte budget funded for
    /// this lane's sizing budget (`self.budget - self.payload` in `Partial`
    /// mode, `self.budget` in count mode).
    #[inline]
    #[must_use]
    pub(super) const fn slot_cache_bytes(&self, partial: bool) -> usize {
        let sizing_budget = if partial {
            self.budget.saturating_sub(self.payload)
        } else {
            self.budget
        };
        dict_slot_cache_budget_bytes(sizing_budget)
    }

    /// Admits one compatible table and retains its charge across group prefixes.
    /// The pair fold resets the table before each pass.
    ///
    /// # Errors
    ///
    /// Returns a resource error if one pair or the fitted allocation cannot fit.
    pub(super) fn dictionary(
        &mut self,
        pool: &Arc<dyn MemoryPool>,
        grant: Option<&Arc<MergePhaseGrant>>,
        partial: bool,
    ) -> DataFusionResult<&mut (DictDedupScratch<V>, TrackedReservation)> {
        if let Some(ref mut storage) = self.storage {
            storage.0.reset();
            self.reuses = self.reuses.saturating_add(1);
            return Ok(storage);
        }
        let sizing_budget = if partial {
            self.budget.saturating_sub(self.payload)
        } else {
            self.budget
        };
        let slots = if partial {
            split_dict_owner_region_partial_pair_cap::<V>(sizing_budget)
        } else {
            split_dict_owner_region_pair_cap::<V>(sizing_budget)
        }
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(format!(
                "distinct dict owner region ({} bytes) cannot fit a single pair",
                self.budget
            ))
        })?;
        let capacity = self.expected.min(slots);
        let mut tracked =
            TrackedReservation::for_merge_work("FusedDistinct::dict_dedup", pool, grant);
        tracked.sync_exact(DictDedupScratch::<V>::estimate_capacity_bytes(capacity))?;
        let dedup = DictDedupScratch::with_capacity(capacity);
        let alloc_bytes = dedup.allocated_bytes();
        self.peak_capacity = self.peak_capacity.max(alloc_bytes);
        tracked.sync_exact(alloc_bytes)?;
        Ok(self.storage.insert((dedup, tracked)))
    }
}

/// Deduplicates one partition of [`DictDistinctPair<V>`] chunks and emits
/// batched `(DictCodeRef, group_hash, delta)` counts into `on_unique_count`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
#[cfg(test)]
pub(super) fn dedup_dict_partition_counts<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    filter: DistinctOwnerFilter,
    scratch: &mut PairScratch<DictDedupScratch<V>>,
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    on_unique_count: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
) -> DataFusionResult<usize> {
    let mut local_counts = None;
    dedup_dict_partition_counts_reusing(
        chunks,
        filter,
        (scratch, &mut local_counts),
        dicts,
        ctx,
        on_unique_count,
    )
}

/// Deduplicates one partition of [`DictDistinctPair<V>`] chunks using a
/// caller-owned reusable [`DictLocalGroupCounts`] slot to batch unique counts
/// per [`DictCodeRef`] group key without per-leaf table/cache churn.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
/// [`DataFusionError::Execution`] on cancellation.
pub(super) fn dedup_dict_partition_counts_reusing<V: DistinctValue>(
    chunks: &[Vec<DictDistinctPair<V>>],
    filter: DistinctOwnerFilter,
    (scratch, local_counts_slot): (
        &mut PairScratch<DictDedupScratch<V>>,
        &mut Option<(DictLocalGroupCounts, TrackedReservation)>,
    ),
    dicts: &DictRegistry,
    ctx: &DedupContext<'_>,
    on_unique_count: impl FnMut(DictCodeRef, u64, u64) -> DataFusionResult<()>,
) -> DataFusionResult<usize> {
    if ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let total_pairs: usize = chunks.iter().map(Vec::len).sum();
    if total_pairs == 0 {
        return Ok(0);
    }

    let mut on_unique_count = on_unique_count;
    let owner_region_bytes = scratch.budget;
    let slot_cache_bytes = scratch.slot_cache_bytes(false);
    let (dedup, tracked) = scratch.dictionary(ctx.memory_pool, ctx.phase_grant, false)?;
    #[cfg(test)]
    let alloc_after_init = dedup.allocated_bytes();
    let fold_cfg = OwnerFoldConfig {
        arena: ctx.arena,
        hasher: ctx.hasher,
        cancel: ctx.cancel,
        max_pair_slots: dedup.bounded_capacity(),
        filter_by_group_hash: false,
        partial_region_bytes: None,
    };
    let dict_cfg = DictOwnerFoldConfig {
        cfg: fold_cfg,
        dicts,
        slot_cache_bytes,
    };
    let mut acc_bytes = 0usize;
    let mut completed_pairs = 0usize;
    let fold_res = fold_dict_owner_region_subsplit(
        chunks,
        filter,
        &dict_cfg,
        dedup,
        tracked,
        &mut acc_bytes,
        &mut |pairs, cmp_scratch, _tr, dedup_bytes| {
            completed_pairs = completed_pairs.saturating_add(pairs.len());
            let (leaf_counts, counts_tracked) = local_counts_slot.get_or_insert_with(|| {
                (
                    DictLocalGroupCounts::with_region_budget(
                        owner_region_bytes.saturating_sub(dedup_bytes),
                        slot_cache_bytes,
                    ),
                    TrackedReservation::for_merge_work(
                        "FusedDistinct::dict_local_group_counts",
                        ctx.memory_pool,
                        ctx.phase_grant,
                    ),
                )
            });
            leaf_counts.prepare_for_leaf(
                owner_region_bytes,
                slot_cache_bytes,
                dedup_bytes,
                counts_tracked,
            )?;
            for &entry in pairs {
                leaf_counts.try_add_one(
                    entry.key,
                    dicts,
                    ctx.hasher,
                    cmp_scratch,
                    counts_tracked,
                    0,
                )?;
            }
            leaf_counts.emit_and_clear(ctx.cancel, &mut on_unique_count)?;
            counts_tracked.sync_exact(leaf_counts.allocated_bytes())?;
            Ok(0)
        },
    );
    #[cfg(test)]
    if dedup.allocated_bytes() > alloc_after_init {
        OWNER_TABLE_GROWTH_EVENTS.fetch_add(1, Ordering::Relaxed);
    }
    fold_res?;
    Ok(completed_pairs)
}
