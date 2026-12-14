#[cfg(test)]
use super::{AtomicUsize, Ordering};
use super::{
    ByteArena, CancellationToken, DENSE_INT_GROUP_LIMIT, DICT_LOCAL_SLOT_CACHE_SLOTS,
    DataFusionError, DataFusionResult, DictCodeRef, DictCodeSlotEntry, DictDistinctPair,
    DistinctDedupScratch, DistinctPair, DistinctScalar, DistinctValue, FlatTagTable, FusedGroupKey,
    Int64GroupKey, LocalByteHasher, MergeGroupKey, SPARSE_INT_SLOT_CACHE_SLOTS, TrackedReservation,
    flat_tag_table_next_growth_peak, table_hash, vec_realloc_peak_bytes_for,
};

/// Direct-mapped cache entry mapping a sparse or negative `i64` group key to
/// its resolved slot index inside [`LocalGroupCounts`].
#[derive(Clone, Copy)]
struct IntSlotCacheEntry {
    /// Cached `i64` group key.
    key: i64,
    /// Resolved local group slot index, or `u32::MAX` when empty.
    slot: u32,
}

impl IntSlotCacheEntry {
    /// Empty sentinel slot.
    const EMPTY: Self = Self {
        key: 0,
        slot: u32::MAX,
    };
}

/// Typed view of a [`MergeGroupKey`] when checking whether it represents an
/// integer group key (`Value(i64)` / `Null`) or a non-integer key (`NotInt`).
#[derive(Clone, Copy)]
enum Int64GroupKeyView {
    /// Key is not an integer group key (e.g. `()`, `UInt64`, or `Str`).
    NotInt,
    /// Key is an integer SQL `NULL`.
    Null,
    /// Key is a non-null signed 64-bit integer.
    Value(i64),
}

/// Extracts an [`Int64GroupKeyView`] with zero-cost monomorphization per
/// concrete [`MergeGroupKey`].
#[inline]
fn as_int64_group_key<K: MergeGroupKey>(key: K) -> Int64GroupKeyView {
    let any = &key as &dyn std::any::Any;
    if let Some(&Int64GroupKey(v)) = any.downcast_ref::<Int64GroupKey>() {
        return v.map_or(Int64GroupKeyView::Null, Int64GroupKeyView::Value);
    }
    if let Some(&FusedGroupKey::Int64(v)) = any.downcast_ref::<FusedGroupKey>() {
        return v.map_or(Int64GroupKeyView::Null, Int64GroupKeyView::Value);
    }
    Int64GroupKeyView::NotInt
}

/// Compact accumulator for batching per-group unique counts before updating
/// `MergeTable`.
pub(super) struct LocalGroupCounts<K: MergeGroupKey> {
    /// Open-addressed hash table mapping `(hash, key)` to slot index.
    table: FlatTagTable<u32>,
    /// Distinct group keys observed.
    pub(super) keys: Vec<K>,
    /// Precomputed key hashes parallel to `keys`.
    hashes: Vec<u64>,
    /// Unique value counts parallel to `keys`.
    counts: Vec<u64>,
    /// One-slot MRU cache `(key, slot)` for consecutive identical group keys.
    last: Option<(K, usize)>,
    /// Lazily pre-admitted dense direct-index table for small non-negative
    /// integer group keys (`0..DENSE_INT_GROUP_LIMIT`, sentinel `u32::MAX`),
    /// eliminating semantic group hashing and hash-table probing on surviving
    /// deduplicated pairs.
    dense_slots: Vec<u32>,
    /// Set to `true` when the memory pool refuses lazy dense-table admission.
    pub(super) dense_failed: bool,
    /// Lazily pre-admitted direct-mapped `(i64 -> slot)` cache for sparse or
    /// negative integer keys outside `0..DENSE_INT_GROUP_LIMIT`.
    sparse_cache: Vec<IntSlotCacheEntry>,
    /// Set to `true` when the memory pool refuses lazy sparse-cache admission.
    sparse_cache_failed: bool,
    /// Dedicated slot index for integer SQL `NULL` keys.
    null_slot: Option<u32>,
    /// Count of direct dense/sparse/null slot hits (test telemetry).
    #[cfg(test)]
    pub(super) direct_slot_hits: usize,
}

impl<K: MergeGroupKey> LocalGroupCounts<K> {
    /// Creates an empty [`LocalGroupCounts`].
    pub(super) fn new() -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            last: None,
            dense_slots: Vec::new(),
            dense_failed: false,
            sparse_cache: Vec::new(),
            sparse_cache_failed: false,
            null_slot: None,
            #[cfg(test)]
            direct_slot_hits: 0,
        }
    }

    /// Releases transient dense and sparse slot lookup caches once leaf
    /// accumulation finishes.
    pub(super) fn release_caches(&mut self) {
        self.dense_slots = Vec::new();
        self.sparse_cache = Vec::new();
    }

    /// Computes `(table_peak, vec_peak)` if inserting a new key triggers
    /// hash-table or independent vector reallocation, capturing full `old + next`
    /// overlap peaks before any old buffer is freed.
    #[inline]
    fn next_insert_peak_growth_bytes(&self) -> (usize, usize) {
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let vec_peak = vec_realloc_peak_bytes_for(&self.keys, 1)
            .saturating_add(vec_realloc_peak_bytes_for(&self.hashes, 1))
            .saturating_add(vec_realloc_peak_bytes_for(&self.counts, 1));
        (table_peak, vec_peak)
    }

    /// Lazily initializes `self.dense_slots` when eligible and resolves or
    /// inserts small non-negative integer `key` at `idx < DENSE_INT_GROUP_LIMIT`.
    /// Returns `Ok(true)` when handled directly, or `Ok(false)` when callers
    /// should fall back to hash-table probing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if vector growth
    /// admission fails before mutating `self`.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    fn try_add_dense_int(
        &mut self,
        key: K,
        idx: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<bool> {
        const UNRESOLVED: u32 = u32::MAX;
        if self.dense_slots.is_empty() && !self.dense_failed && self.keys.len() >= 2 {
            let dense_bytes = DENSE_INT_GROUP_LIMIT.saturating_mul(size_of::<u32>());
            if tracked
                .try_grow_to(
                    base_bytes
                        .saturating_add(self.allocated_bytes())
                        .saturating_add(dense_bytes),
                )
                .is_ok()
            {
                let mut dense = vec![UNRESOLVED; DENSE_INT_GROUP_LIMIT];
                for (existing_slot, &existing_k) in self.keys.iter().enumerate() {
                    if let Int64GroupKeyView::Value(ev) = as_int64_group_key(existing_k)
                        && let Ok(ei) = usize::try_from(ev)
                        && ei < DENSE_INT_GROUP_LIMIT
                    {
                        dense[ei] =
                            u32::try_from(existing_slot).expect("local group count fits in u32");
                    }
                }
                self.dense_slots = dense;
            } else {
                self.dense_failed = true;
            }
        }
        if self.dense_slots.is_empty() {
            return Ok(false);
        }
        let cached = self.dense_slots[idx];
        if cached != UNRESOLVED {
            let slot = cached as usize;
            self.counts[slot] += 1;
            self.last = Some((key, slot));
            #[cfg(test)]
            {
                self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
            }
            return Ok(true);
        }
        let vec_peak = vec_realloc_peak_bytes_for(&self.keys, 1)
            .saturating_add(vec_realloc_peak_bytes_for(&self.hashes, 1))
            .saturating_add(vec_realloc_peak_bytes_for(&self.counts, 1));
        if vec_peak > 0 {
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(vec_peak),
            )?;
        }
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let slot = next_idx as usize;
        self.keys.push(key);
        self.hashes.push(0);
        self.counts.push(1);
        self.dense_slots[idx] = next_idx;
        if vec_peak > 0 {
            tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
        }
        self.last = Some((key, slot));
        Ok(true)
    }

    /// Probes the direct-mapped sparse integer cache for `val`, incrementing
    /// its count and returning `true` on hit.
    ///
    /// # Panics
    ///
    /// Panics only if the masked cache index does not fit in `usize`.
    #[inline]
    fn try_hit_sparse_int(&mut self, key: K, val: i64) -> bool {
        if self.sparse_cache.is_empty() {
            return false;
        }
        let cidx =
            usize::try_from(val.cast_unsigned() & ((SPARSE_INT_SLOT_CACHE_SLOTS - 1) as u64))
                .expect("sparse slot cache index fits in usize");
        let cached = self.sparse_cache[cidx];
        if cached.slot == u32::MAX || cached.key != val {
            return false;
        }
        let slot = cached.slot as usize;
        self.counts[slot] += 1;
        self.last = Some((key, slot));
        #[cfg(test)]
        {
            self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
        }
        true
    }

    /// Resolves or inserts `key` via [`FlatTagTable`], pre-admitting table and
    /// vector reallocation peaks before mutating `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    fn add_via_hash_table(
        &mut self,
        key: K,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<usize> {
        let h = key.hash_key(arena, hasher);
        let th = table_hash(h);
        let (table_peak, vec_peak) = self.next_insert_peak_growth_bytes();
        let total_peak = table_peak.saturating_add(vec_peak);
        if total_peak > 0 {
            let keys_ref: &[K] = &self.keys;
            let hashes_ref: &[u64] = &self.hashes;
            if let Some(&existing) = self.table.find(th, |&s| {
                let si = s as usize;
                hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
            }) {
                let s = existing as usize;
                self.counts[s] += 1;
                return Ok(s);
            }
            tracked.try_grow_to(
                base_bytes
                    .saturating_add(self.allocated_bytes())
                    .saturating_add(total_peak),
            )?;
        }
        let next_idx = u32::try_from(self.keys.len()).expect("local group count fits in u32");
        let keys_ref: &[K] = &self.keys;
        let hashes_ref: &[u64] = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&s| {
                let si = s as usize;
                hashes_ref[si] == h && keys_ref[si].eq_key(key, arena)
            },
            |&s| table_hash(hashes_ref[s as usize]),
            || next_idx,
        );
        let s = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(h);
            self.counts.push(1);
            if total_peak > 0 {
                tracked.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
            }
        } else {
            self.counts[s] += 1;
        }
        Ok(s)
    }

    /// Updates `null_slot` or the lazily initialized sparse integer cache for
    /// `int_view` after resolving `slot` via the hash table.
    ///
    /// # Panics
    ///
    /// Panics if `slot` exceeds `u32::MAX` or the masked cache index does not
    /// fit in `usize`.
    #[inline]
    fn record_int_slot_cache(
        &mut self,
        int_view: Int64GroupKeyView,
        slot: usize,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) {
        match int_view {
            Int64GroupKeyView::NotInt => {}
            Int64GroupKeyView::Null => {
                self.null_slot = Some(u32::try_from(slot).expect("local group count fits in u32"));
            }
            Int64GroupKeyView::Value(v) => {
                if matches!(usize::try_from(v), Ok(i) if i < DENSE_INT_GROUP_LIMIT) {
                    return;
                }
                if self.sparse_cache.is_empty() && !self.sparse_cache_failed && self.keys.len() >= 2
                {
                    let cache_bytes =
                        SPARSE_INT_SLOT_CACHE_SLOTS.saturating_mul(size_of::<IntSlotCacheEntry>());
                    if tracked
                        .try_grow_to(
                            base_bytes
                                .saturating_add(self.allocated_bytes())
                                .saturating_add(cache_bytes),
                        )
                        .is_ok()
                    {
                        self.sparse_cache =
                            vec![IntSlotCacheEntry::EMPTY; SPARSE_INT_SLOT_CACHE_SLOTS];
                    } else {
                        self.sparse_cache_failed = true;
                    }
                }
                if !self.sparse_cache.is_empty() {
                    let cidx = usize::try_from(
                        v.cast_unsigned() & ((SPARSE_INT_SLOT_CACHE_SLOTS - 1) as u64),
                    )
                    .expect("sparse slot cache index fits in usize");
                    self.sparse_cache[cidx] = IntSlotCacheEntry {
                        key: v,
                        slot: u32::try_from(slot).expect("local group count fits in u32"),
                    };
                }
            }
        }
    }

    /// Increments the unique count for `key` by `1`, using direct dense/sparse
    /// slot indexing for integer group keys to avoid a second semantic hash
    /// and [`FlatTagTable`] probe on surviving deduplicated pairs. Pre-admits
    /// any replacement peak or vector growth against `tracked` BEFORE mutating
    /// state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Panics if the number of distinct groups in one partition exceeds `u32::MAX`.
    #[inline]
    pub(super) fn try_add_one(
        &mut self,
        key: K,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if let Some((last_k, last_slot)) = self.last
            && last_k.eq_key(key, arena)
        {
            self.counts[last_slot] += 1;
            return Ok(());
        }

        let int_view = as_int64_group_key(key);
        match int_view {
            Int64GroupKeyView::NotInt => {}
            Int64GroupKeyView::Null => {
                if let Some(slot_u32) = self.null_slot {
                    let slot = slot_u32 as usize;
                    self.counts[slot] += 1;
                    self.last = Some((key, slot));
                    #[cfg(test)]
                    {
                        self.direct_slot_hits = self.direct_slot_hits.saturating_add(1);
                    }
                    return Ok(());
                }
            }
            Int64GroupKeyView::Value(v) => {
                if let Ok(idx) = usize::try_from(v)
                    && idx < DENSE_INT_GROUP_LIMIT
                {
                    if self.try_add_dense_int(key, idx, tracked, base_bytes)? {
                        return Ok(());
                    }
                } else if self.try_hit_sparse_int(key, v) {
                    return Ok(());
                }
            }
        }

        let slot = self.add_via_hash_table(key, arena, hasher, tracked, base_bytes)?;
        self.record_int_slot_cache(int_view, slot, tracked, base_bytes);
        self.last = Some((key, slot));
        Ok(())
    }

    /// Estimates heap bytes retained by this accumulator.
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<K>()))
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.dense_slots.capacity().saturating_mul(size_of::<u32>()))
            .saturating_add(
                self.sparse_cache
                    .capacity()
                    .saturating_mul(size_of::<IntSlotCacheEntry>()),
            )
    }

    /// Emits all accumulated `(key, count)` pairs into `on_unique_count`,
    /// polling `cancel` every 4,096 groups so sibling cancellation interrupts
    /// large emission phases promptly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or propagates
    /// any error from `on_unique_count`.
    pub(super) fn emit_into(
        self,
        cancel: Option<&CancellationToken>,
        mut on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        for (i, (k, c)) in self.keys.into_iter().zip(self.counts).enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            on_unique_count(k, c)?;
        }
        Ok(())
    }
}

/// Test-only counter recording total bounded owner-region distinct folds
/// completed without destination-bucket repartition copies.
#[cfg(test)]
pub(super) static OWNER_REGION_DISTINCT_FOLDS: AtomicUsize = AtomicUsize::new(0);

/// Test-only counter recording total 8-way split subdivisions triggered when a
/// bounded owner-region pair table reached capacity.
#[cfg(test)]
pub(super) static OWNER_REGION_DISTINCT_SUBDIVISIONS: AtomicUsize = AtomicUsize::new(0);

/// Test-only counter recording total source pair visits across bounded
/// owner-region folds to guard against eager multi-pass rescanning.
#[cfg(test)]
pub(super) static OWNER_REGION_DISTINCT_SOURCE_VISITS: AtomicUsize = AtomicUsize::new(0);

/// Resets test-only bounded owner-region distinct counters.
#[cfg(test)]
pub(super) fn reset_owner_region_distinct_metrics() {
    OWNER_REGION_DISTINCT_FOLDS.store(0, Ordering::SeqCst);
    OWNER_REGION_DISTINCT_SUBDIVISIONS.store(0, Ordering::SeqCst);
    OWNER_REGION_DISTINCT_SOURCE_VISITS.store(0, Ordering::SeqCst);
}

/// Returns `(folds, subdivisions, source_visits)` recorded by bounded
/// owner-region distinct execution since the last reset.
#[cfg(test)]
pub(super) fn owner_region_distinct_metrics() -> (usize, usize, usize) {
    (
        OWNER_REGION_DISTINCT_FOLDS.load(Ordering::SeqCst),
        OWNER_REGION_DISTINCT_SUBDIVISIONS.load(Ordering::SeqCst),
        OWNER_REGION_DISTINCT_SOURCE_VISITS.load(Ordering::SeqCst),
    )
}

/// Computes the exact retained heap bytes of one bounded owner-region leaf
/// holding `n` distinct pairs and up to `n` distinct groups, accounting for
/// power-of-two `Vec` growth, [`FlatTagTable<u32>`] 75%-load power-of-two
/// bucket sizing (`cap * 5 + 16`), and optional integer/dictionary slot-cache
/// headroom.
#[inline]
#[must_use]
pub(super) fn owner_region_retained_bytes_for_sizes(
    n: usize,
    pair_size: usize,
    key_size: usize,
    cache_bytes: usize,
) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    if n == 0 {
        return 0;
    }
    let vec_cap = n.next_power_of_two().max(4);
    let mut table_cap = n
        .saturating_mul(4)
        .div_ceil(3)
        .next_power_of_two()
        .max(GROUP_WIDTH);
    while table_cap.saturating_sub(table_cap >> 2) < n {
        table_cap = table_cap.saturating_mul(2);
    }
    let table_bytes = table_cap
        .saturating_mul(BYTES_PER_SLOT)
        .saturating_add(GROUP_WIDTH);
    let pair_bytes = table_bytes.saturating_add(vec_cap.saturating_mul(pair_size));
    let acc_bytes = table_bytes
        .saturating_add(vec_cap.saturating_mul(key_size))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(cache_bytes);
    pair_bytes.saturating_add(acc_bytes)
}

/// Binary-searches the largest positive entry count `<= max_hi` whose
/// `bytes_for_n(n)` stays strictly `<= region_bytes`, returning `None` when
/// even a single entry cannot fit within `region_bytes`.
#[inline]
#[must_use]
pub(super) fn max_fitting_owner_entries(
    region_bytes: usize,
    max_hi: usize,
    bytes_for_n: impl Fn(usize) -> usize,
) -> Option<usize> {
    if bytes_for_n(1) > region_bytes {
        return None;
    }
    let mut lo = 1usize;
    let mut hi = max_hi.max(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if bytes_for_n(mid) <= region_bytes {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(lo)
}

/// Computes the exact largest pair-table capacity whose rounded power-of-two
/// `Vec` + [`FlatTagTable`] + slot-cache retained bytes for both the pair dedup
/// table and the group accumulator fit within `region_bytes`, or
/// `None` when even a single pair cannot fit.
#[inline]
#[must_use]
pub(super) fn split_owner_region_pair_cap<K: MergeGroupKey, V: DistinctValue>(
    region_bytes: usize,
) -> Option<usize> {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let full_cache_bytes = DENSE_INT_GROUP_LIMIT.saturating_mul(size_of::<u32>());
    let cache_bytes = if region_bytes >= full_cache_bytes.saturating_mul(2) {
        full_cache_bytes
    } else {
        0
    };
    let hi = region_bytes / size_of::<DistinctPair<K, V>>().max(1);
    max_fitting_owner_entries(region_bytes, hi, |n| {
        let pair_bytes = DistinctDedupScratch::<K, V>::estimate_capacity_bytes(n);
        let vec_cap = n.next_power_of_two().max(4);
        let mut table_cap = n
            .saturating_mul(4)
            .div_ceil(3)
            .next_power_of_two()
            .max(GROUP_WIDTH);
        while table_cap.saturating_sub(table_cap >> 2) < n {
            table_cap = table_cap.saturating_mul(2);
        }
        let table_bytes = table_cap
            .saturating_mul(BYTES_PER_SLOT)
            .saturating_add(GROUP_WIDTH);
        let acc_bytes = table_bytes
            .saturating_add(vec_cap.saturating_mul(size_of::<K>()))
            .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
            .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
            .saturating_add(cache_bytes);
        pair_bytes.saturating_add(acc_bytes)
    })
}

/// Returns the optional dictionary code-slot cache byte budget eligible for
/// `region_bytes`: full cache bytes when `region_bytes >= 2 * full_cache_bytes`,
/// or `0` when the grant is too small to fund the optional cache.
#[inline]
#[must_use]
pub(super) const fn dict_slot_cache_budget_bytes(region_bytes: usize) -> usize {
    let full_cache_bytes =
        DICT_LOCAL_SLOT_CACHE_SLOTS.saturating_mul(size_of::<DictCodeSlotEntry>());
    if region_bytes >= full_cache_bytes.saturating_mul(2) {
        full_cache_bytes
    } else {
        0
    }
}

/// Dictionary-keyed counterpart to [`split_owner_region_pair_cap`], computing
/// the largest pair-table capacity whose rounded `Vec` + [`FlatTagTable`] +
/// slot-cache retained bytes fit strictly within `region_bytes`, or `None` when
/// even a single pair cannot fit.
#[inline]
#[must_use]
pub(super) fn split_dict_owner_region_pair_cap<V: DistinctValue>(
    region_bytes: usize,
) -> Option<usize> {
    let cache_bytes = dict_slot_cache_budget_bytes(region_bytes);
    let hi = region_bytes / size_of::<DictDistinctPair<V>>().max(1);
    max_fitting_owner_entries(region_bytes, hi, |n| {
        owner_region_retained_bytes_for_sizes(
            n,
            size_of::<DictDistinctPair<V>>(),
            size_of::<DictCodeRef>(),
            cache_bytes,
        )
    })
}

/// Computes the exact retained heap bytes of one bounded `Partial`
/// owner-region leaf holding `n` distinct pairs and up to `n` distinct groups
/// in [`LocalGroupValues`] or [`DictLocalGroupValues`], taking
/// `live_dedup_bytes.max(estimated_dedup_bytes)` so retained parent capacities
/// after `dedup.reset()` are fully accounted for alongside outer `Vec` +
/// [`FlatTagTable<u32>`] sizing, worst-case per-group nested
/// `Vec<DistinctScalar>` allocation, and optional slot-cache headroom.
#[inline]
#[must_use]
pub(super) fn owner_region_partial_leaf_retained_bytes_for_sizes(
    n: usize,
    pair_size: usize,
    key_size: usize,
    cache_bytes: usize,
    live_dedup_bytes: usize,
) -> usize {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    if n == 0 {
        return live_dedup_bytes;
    }
    let vec_cap = n.next_power_of_two().max(4);
    let mut table_cap = n
        .saturating_mul(4)
        .div_ceil(3)
        .next_power_of_two()
        .max(GROUP_WIDTH);
    while table_cap.saturating_sub(table_cap >> 2) < n {
        table_cap = table_cap.saturating_mul(2);
    }
    let table_bytes = table_cap
        .saturating_mul(BYTES_PER_SLOT)
        .saturating_add(GROUP_WIDTH);
    let est_pair_bytes = table_bytes.saturating_add(vec_cap.saturating_mul(pair_size));
    let dedup_bytes = live_dedup_bytes.max(est_pair_bytes);
    let inner_min_cap = if size_of::<DistinctScalar>() <= 1_024 {
        4usize
    } else {
        1usize
    };
    let worst_inner_bytes = n
        .saturating_mul(inner_min_cap)
        .saturating_mul(size_of::<DistinctScalar>());
    let acc_bytes = table_bytes
        .saturating_add(vec_cap.saturating_mul(key_size))
        .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
        .saturating_add(vec_cap.saturating_mul(size_of::<Vec<DistinctScalar>>()))
        .saturating_add(worst_inner_bytes)
        .saturating_add(cache_bytes);
    dedup_bytes.saturating_add(acc_bytes)
}

/// Computes the exact retained heap bytes of a fresh bounded `Partial`
/// owner-region leaf holding `n` distinct pairs and up to `n` distinct groups.
#[inline]
#[must_use]
pub(super) fn owner_region_partial_retained_bytes_for_sizes(
    n: usize,
    pair_size: usize,
    key_size: usize,
    cache_bytes: usize,
) -> usize {
    owner_region_partial_leaf_retained_bytes_for_sizes(n, pair_size, key_size, cache_bytes, 0)
}

/// Computes the exact largest pair-table capacity for `Partial` owner-region
/// leaves whose pair dedup table plus nested [`LocalGroupValues`] retained
/// bytes fit strictly within `region_bytes`, or `None` when even a single pair
/// cannot fit.
#[inline]
#[must_use]
pub(super) fn split_owner_region_partial_pair_cap<K: MergeGroupKey, V: DistinctValue>(
    region_bytes: usize,
) -> Option<usize> {
    const GROUP_WIDTH: usize = 16;
    const BYTES_PER_SLOT: usize = size_of::<u8>() + size_of::<u32>();
    let hi = region_bytes / size_of::<DistinctPair<K, V>>().max(1);
    max_fitting_owner_entries(region_bytes, hi, |n| {
        let pair_bytes = DistinctDedupScratch::<K, V>::estimate_capacity_bytes(n);
        let vec_cap = n.next_power_of_two().max(4);
        let mut table_cap = n
            .saturating_mul(4)
            .div_ceil(3)
            .next_power_of_two()
            .max(GROUP_WIDTH);
        while table_cap.saturating_sub(table_cap >> 2) < n {
            table_cap = table_cap.saturating_mul(2);
        }
        let table_bytes = table_cap
            .saturating_mul(BYTES_PER_SLOT)
            .saturating_add(GROUP_WIDTH);
        let inner_min_cap = if size_of::<DistinctScalar>() <= 1_024 {
            4usize
        } else {
            1usize
        };
        let worst_inner_bytes = n
            .saturating_mul(inner_min_cap)
            .saturating_mul(size_of::<DistinctScalar>());
        let acc_bytes = table_bytes
            .saturating_add(vec_cap.saturating_mul(size_of::<K>()))
            .saturating_add(vec_cap.saturating_mul(size_of::<u64>()))
            .saturating_add(vec_cap.saturating_mul(size_of::<Vec<DistinctScalar>>()))
            .saturating_add(worst_inner_bytes);
        pair_bytes.saturating_add(acc_bytes)
    })
}

/// Dictionary-keyed counterpart to [`split_owner_region_partial_pair_cap`],
/// computing the largest `Partial` pair-table capacity whose pair dedup table
/// plus nested [`DictLocalGroupValues`] + slot-cache retained bytes fit
/// strictly within `region_bytes`, or `None` when even a single pair cannot fit.
#[inline]
#[must_use]
pub(super) fn split_dict_owner_region_partial_pair_cap<V: DistinctValue>(
    region_bytes: usize,
) -> Option<usize> {
    let cache_bytes = dict_slot_cache_budget_bytes(region_bytes);
    let hi = region_bytes / size_of::<DictDistinctPair<V>>().max(1);
    max_fitting_owner_entries(region_bytes, hi, |n| {
        owner_region_partial_retained_bytes_for_sizes(
            n,
            size_of::<DictDistinctPair<V>>(),
            size_of::<DictCodeRef>(),
            cache_bytes,
        )
    })
}
