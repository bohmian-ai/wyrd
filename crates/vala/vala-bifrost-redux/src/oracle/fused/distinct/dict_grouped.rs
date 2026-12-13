use super::{
    Arc, BinaryHeap, CachedDecodedVarBinView, CancellationToken, DataFusionError, DataFusionResult,
    DictCodeRef, DictRegistry, DistinctScalar, DistinctTopKOrderBy, DistinctTopKSpec, FlatTagTable,
    FusedGroupKey, IngestBudget, IngestReservationPool, LocalByteHasher, Mask, MemoryPool,
    MergedGroup, PartitionPlan, RetainedDict, RetainedFlatDict, RiderColSpec, RiderKind,
    RiderState, TileColumn, TrackedReservation, WorkerRiderCol, flat_tag_table_next_growth_peak,
    table_hash, vec_growth_bytes_for,
};

/// Partitioned per-group rider chunk keyed by compact 8-byte [`DictCodeRef`].
pub(super) struct DictRiderChunk {
    /// Group keys belonging to this radix partition.
    pub(super) keys: Vec<DictCodeRef>,
    /// Precomputed 64-bit group hashes parallel to `keys`.
    pub(super) hashes: Vec<u64>,
    /// Flat row-major per-group rider accumulator states (`keys.len() * num_riders`).
    pub(super) riders: Vec<RiderState>,
    /// Number of ordinary rider accumulators per group.
    pub(super) num_riders: usize,
}

impl DictRiderChunk {
    /// Creates an empty [`DictRiderChunk`] pre-sized for `cap` groups and
    /// `num_riders` ordinary rider accumulators per group.
    fn with_capacity(cap: usize, num_riders: usize) -> Self {
        Self {
            keys: Vec::with_capacity(cap),
            hashes: Vec::with_capacity(cap),
            riders: Vec::with_capacity(cap.saturating_mul(num_riders)),
            num_riders,
        }
    }

    /// Returns the number of groups in this chunk.
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` when this chunk contains zero groups.
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Estimates heap bytes retained by this chunk in `O(1)`.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<DictCodeRef>())
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
    }
}

/// Worker-local group presence and columnar rider accumulator table keyed by
/// compact 8-byte [`DictCodeRef`] with zero [`ByteArena`] copies.
pub(super) struct DictWorkerGroupTable {
    /// Open-addressed hash table mapping `group_hash -> dense group slot`.
    table: FlatTagTable<u32>,
    /// Unique dictionary group keys observed by this worker.
    pub(super) keys: Vec<DictCodeRef>,
    /// Cached 64-bit group hashes parallel to `keys`.
    pub(super) hashes: Vec<u64>,
    /// Column-major per-group rider accumulators (`len == rider_kinds.len()`).
    pub(super) rider_cols: Vec<WorkerRiderCol>,
    /// 1-slot MRU cache `(last_key, last_slot)`.
    last: Option<(DictCodeRef, usize)>,
}

impl DictWorkerGroupTable {
    /// Creates an empty [`DictWorkerGroupTable`] for `rider_kinds`.
    #[must_use]
    pub(super) fn new(rider_kinds: &[RiderKind]) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            hashes: Vec::new(),
            rider_cols: rider_kinds.iter().map(WorkerRiderCol::for_kind).collect(),
            last: None,
        }
    }

    /// Returns the number of distinct groups observed by this worker.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` when no groups have been inserted.
    #[inline]
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Probes or inserts `(key, hash)`, pre-admitting any growth through
    /// `budget` before mutating state.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_probe_or_insert(
        &mut self,
        key: DictCodeRef,
        hash: u64,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<usize> {
        if let Some((last_k, last_slot)) = self.last
            && dicts.eq_ref(last_k, key)
        {
            return Ok(last_slot);
        }
        let th = table_hash(hash);
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        if let Some(&existing) = self.table.find(th, |&slot| {
            let s = slot as usize;
            hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
        }) {
            let slot = existing as usize;
            self.last = Some((key, slot));
            return Ok(slot);
        }
        let table_peak = flat_tag_table_next_growth_peak(&self.table);
        let rider_growth: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::growth_bytes_for_one)
            .sum();
        let vec_growth = vec_growth_bytes_for(&self.keys, 1)
            .saturating_add(vec_growth_bytes_for(&self.hashes, 1))
            .saturating_add(rider_growth);
        let old_table_bytes = if table_peak > 0 {
            self.table.allocation_size()
        } else {
            0
        };
        budget.pre_admit(table_peak.saturating_add(vec_growth))?;
        let next_idx = u32::try_from(self.keys.len()).expect("worker group count fits in u32");
        let keys_ref = &self.keys;
        let hashes_ref = &self.hashes;
        let (&mut idx, inserted) = self.table.get_or_insert_with(
            th,
            |&slot| {
                let s = slot as usize;
                hashes_ref[s] == hash && dicts.eq_ref(keys_ref[s], key)
            },
            |&slot| table_hash(hashes_ref[slot as usize]),
            || next_idx,
        );
        let slot = idx as usize;
        if inserted {
            self.keys.push(key);
            self.hashes.push(hash);
            for col in &mut self.rider_cols {
                col.push_empty();
            }
            if old_table_bytes > 0 {
                budget.release_transient(old_table_bytes);
            }
        }
        self.last = Some((key, slot));
        Ok(slot)
    }

    /// Folds an entire `num_rows` tile across all rider columns using resolved
    /// dense group `slots[..num_rows]`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if a required rider column is missing or
    /// has an unsupported physical type.
    pub(super) fn update_riders_tile(
        &mut self,
        riders: &[RiderColSpec],
        cols: &[Option<TileColumn<'_>>],
        slots: &[usize],
        num_rows: usize,
    ) -> DataFusionResult<()> {
        for (col, spec) in self.rider_cols.iter_mut().zip(riders.iter()) {
            col.fold_tile(spec, cols, slots, num_rows)?;
        }
        Ok(())
    }

    /// Estimates heap bytes currently retained by this group table.
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        let rider_bytes: usize = self
            .rider_cols
            .iter()
            .map(WorkerRiderCol::allocated_bytes)
            .sum();
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(rider_bytes)
    }

    /// Partitions all worker groups into `plan.num_partitions()` compact
    /// [`DictRiderChunk`]s while preserving exact memory-pool accounting.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if reserving the
    /// partitioned chunks exceeds `memory_pool`.
    pub(super) fn into_partitioned_rider_chunks(
        self,
        plan: PartitionPlan,
        memory_pool: &Arc<dyn MemoryPool>,
        ingest_pool: &IngestReservationPool,
    ) -> DataFusionResult<Vec<DictRiderChunk>> {
        let old_bytes = self.allocated_bytes();
        let num_riders = self.rider_cols.len();
        let num_parts = plan.num_partitions();
        let mut index = TrackedReservation::new("FusedDistinct::rider directories", memory_pool);
        let parts_bytes = num_parts * size_of::<DictRiderChunk>();
        index.try_grow_to(parts_bytes + num_parts * size_of::<usize>())?;
        let mut counts = vec![0usize; num_parts];
        for &h in &self.hashes {
            let p = plan.partition_for_hash(h);
            counts[p] += 1;
        }
        let total_groups = self.keys.len();
        let per_group_bytes = size_of::<DictCodeRef>()
            .saturating_add(size_of::<u64>())
            .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
        let est_dst_bytes = total_groups.saturating_mul(per_group_bytes);
        let mut bridge = TrackedReservation::new("FusedDistinct::dict_rider_split", memory_pool);
        bridge.try_grow_to(est_dst_bytes)?;

        let mut parts: Vec<DictRiderChunk> = (0..num_parts)
            .map(|p| DictRiderChunk::with_capacity(counts[p], num_riders))
            .collect();
        for (slot, (key, hash)) in self.keys.into_iter().zip(self.hashes).enumerate() {
            let p = plan.partition_for_hash(hash);
            parts[p].keys.push(key);
            parts[p].hashes.push(hash);
            for col in &self.rider_cols {
                parts[p].riders.push(col.to_rider_state(slot));
            }
        }
        drop(self.table);
        drop(self.rider_cols);

        let actual_dst_bytes: usize = parts.iter().map(DictRiderChunk::allocated_bytes).sum();
        bridge.sync_exact(actual_dst_bytes)?;
        ingest_pool.push_reservation(bridge)?;
        ingest_pool.release(old_bytes);
        drop(counts);
        index.sync_exact(parts_bytes)?;
        ingest_pool.push_reservation(index)?;
        Ok(parts)
    }
}

/// Borrowed dictionary value backing carried by dictionary-encoded
/// [`TileColumn`]s so both [`RetainedFlatDict`] and shared
/// [`CachedDecodedVarBinView`] dictionaries flow through zero-copy
/// [`DictCodeRef`] grouping without byte interning.
#[derive(Clone, Copy)]
pub(super) enum DictTileRef<'a> {
    /// Retained flat dictionary (`RetainedFlatDict`).
    Flat(&'a RetainedFlatDict),
    /// Shared cached or uncached decoded `VarBinViewArray` dictionary.
    VarBinView {
        /// Decoded `VarBinView` dictionary handle.
        dict: &'a Arc<CachedDecodedVarBinView>,
        /// Pre-executed validity mask for dictionary entries.
        validity: &'a Mask,
        /// Optional precomputed per-entry 64-bit hashes.
        entry_hashes: Option<&'a [u64]>,
    },
}

impl<'a> DictTileRef<'a> {
    /// Returns the number of entries in the dictionary value table.
    #[inline]
    pub(super) fn len(&self) -> usize {
        match *self {
            Self::Flat(d) => d.flat().len(),
            Self::VarBinView { dict, .. } => dict.len(),
        }
    }

    /// Returns optional precomputed per-entry 64-bit hashes.
    #[inline]
    pub(super) fn entry_hashes(&self) -> Option<&'a [u64]> {
        match *self {
            Self::Flat(d) => d.entry_hashes(),
            Self::VarBinView { entry_hashes, .. } => entry_hashes,
        }
    }

    /// Returns `true` when every dictionary entry is non-null.
    #[inline]
    pub(super) fn all_values_valid(&self) -> bool {
        match *self {
            Self::Flat(_) => true,
            Self::VarBinView { validity, .. } => matches!(validity, Mask::AllTrue(_)),
        }
    }

    /// Returns `true` when entry `idx` is non-null.
    #[inline]
    pub(super) fn is_value_valid(&self, idx: usize) -> bool {
        match *self {
            Self::Flat(_) => true,
            Self::VarBinView { validity, .. } => validity.value(idx),
        }
    }

    /// Returns the raw bytes for `code`, or `None` if `code` is out of bounds.
    #[inline]
    pub(super) fn get_bytes(&self, code: u32) -> Option<&'a [u8]> {
        match *self {
            Self::Flat(d) => d.flat().get_bytes(code),
            Self::VarBinView { dict, .. } => {
                let idx = usize::try_from(code).ok()?;
                (idx < dict.len()).then(|| dict.bytes_at(idx))
            }
        }
    }

    /// Returns `true` if `retained` points to the exact same underlying dictionary.
    #[inline]
    pub(super) fn matches_retained(&self, retained: &RetainedDict) -> bool {
        match *self {
            Self::Flat(d) => retained.ptr_eq_flat(d.flat()),
            Self::VarBinView { dict, .. } => retained.ptr_eq_cached(dict),
        }
    }

    /// Registers this dictionary into `registry` and returns its packed `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    fn register_in(
        &self,
        registry: &mut DictRegistry,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        match *self {
            Self::Flat(d) => registry.register_flat(d, budget),
            Self::VarBinView { dict, .. } => registry.register_cached_vbv(dict, budget),
        }
    }

    /// Clones an owned [`RetainedDict`] handle for caching in [`DictGroupCodeCache`].
    #[inline]
    pub(super) fn to_retained(self) -> RetainedDict {
        match self {
            Self::Flat(d) => RetainedDict::Flat(d.clone()),
            Self::VarBinView { dict, .. } => RetainedDict::VarBinView(Arc::clone(dict)),
        }
    }
}

/// Per-worker dictionary code cache for [`DictCodeRef`] group keys: caches
/// `hash` (only when `entry_hashes` is absent) and `group_slot` per unique
/// code per slice with zero [`ByteArena`] copies.
#[derive(Default)]
pub(super) struct DictGroupCodeCache {
    /// Currently bound dictionary handle (`Flat` or `VarBinView`).
    bound: Option<RetainedDict>,
    /// Registered `dict_id` of `bound` inside [`FusedDistinctAggregator::dict_registry`].
    bound_dict_id: u32,
    /// Per-code generation stamp (`seen_gen[code] == cur_gen` => already seen).
    seen_gen: Vec<u32>,
    /// Monotonic bind generation.
    cur_gen: u32,
    /// Cached 64-bit hashes per code (populated only when `entry_hashes` is `None`).
    cached_hash: Vec<u64>,
    /// Cached [`DictWorkerGroupTable`] slot per code (`UNRESOLVED_SLOT` = unresolved).
    cached_slot: Vec<u32>,
    /// Total dictionary slices bound by this cache.
    pub(super) dict_binds: usize,
    /// Total inline hashes computed on uncached dictionary entries.
    pub(super) hashes_computed: usize,
    /// Repeated code lookups served without recomputing/reprobing.
    #[cfg(test)]
    pub(super) dedup_skips: usize,
}

impl DictGroupCodeCache {
    /// Sentinel in `cached_slot` indicating the group table slot is not yet resolved.
    const UNRESOLVED_SLOT: u32 = u32::MAX;

    /// Binds `dict` into `registry` and prepares per-code memoization arrays,
    /// returning the registered `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Internal`] on registry overflow.
    pub(super) fn try_bind_ref(
        &mut self,
        dict: DictTileRef<'_>,
        registry: &mut DictRegistry,
        need_slots: bool,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<u32> {
        let same_dict = self
            .bound
            .as_ref()
            .is_some_and(|cur| dict.matches_retained(cur));
        let len = dict.len();
        if same_dict {
            if need_slots && self.cached_slot.len() < len {
                let extra = len.saturating_sub(self.cached_slot.len());
                let growth = vec_growth_bytes_for(&self.cached_slot, extra);
                budget.pre_admit(growth)?;
                self.cached_slot.resize(len, Self::UNRESOLVED_SLOT);
            }
            return Ok(self.bound_dict_id);
        }
        let dict_id = dict.register_in(registry, budget)?;
        let need_hash_cache = dict.entry_hashes().is_none();
        let mut growth = 0usize;
        if self.seen_gen.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.seen_gen,
                len - self.seen_gen.len(),
            ));
        }
        if need_hash_cache && self.cached_hash.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.cached_hash,
                len - self.cached_hash.len(),
            ));
        }
        if need_slots && self.cached_slot.len() < len {
            growth = growth.saturating_add(vec_growth_bytes_for(
                &self.cached_slot,
                len - self.cached_slot.len(),
            ));
        }
        budget.pre_admit(growth)?;
        if self.seen_gen.len() < len {
            self.seen_gen.resize(len, 0);
        }
        if need_hash_cache && self.cached_hash.len() < len {
            self.cached_hash.resize(len, 0);
        }
        if need_slots && self.cached_slot.len() < len {
            self.cached_slot.resize(len, Self::UNRESOLVED_SLOT);
        }
        if self.cur_gen == u32::MAX {
            self.seen_gen.fill(0);
            self.cur_gen = 1;
        } else {
            self.cur_gen += 1;
        }
        self.bound = Some(dict.to_retained());
        self.bound_dict_id = dict_id;
        self.dict_binds = self.dict_binds.saturating_add(1);
        Ok(dict_id)
    }

    /// Resolves the canonical 64-bit hash for `code` in `O(1)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds.
    #[inline]
    pub(super) fn resolve_hash_ref(
        &mut self,
        dict: DictTileRef<'_>,
        code: u32,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<u64> {
        let len = dict.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={len}"
            ))
        })?;
        if idx >= len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={len}"
            )));
        }
        let entry_hashes = dict.entry_hashes();
        if self.seen_gen[idx] == self.cur_gen {
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                return Ok(h);
            }
            return Ok(self.cached_hash[idx]);
        }
        let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            h
        } else {
            let bytes = dict.get_bytes(code).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict len={len}"
                ))
            })?;
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            let h = hasher.hash_bytes(bytes);
            self.cached_hash[idx] = h;
            h
        };
        if idx < self.cached_slot.len() {
            self.cached_slot[idx] = Self::UNRESOLVED_SLOT;
        }
        self.seen_gen[idx] = self.cur_gen;
        Ok(h)
    }

    /// Resolves `(DictCodeRef, group_hash, group_slot)` in `O(1)` using
    /// per-slice memoization so `groups` is probed at most once per unique
    /// dictionary code per slice.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `code` is out of bounds or
    /// [`DataFusionError::ResourcesExhausted`] on group table OOM.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal per-code memoization helper passing dict ref, id, code, group table, registry, hasher, and budget"
    )]
    pub(super) fn resolve_with_slot_ref(
        &mut self,
        dict: DictTileRef<'_>,
        dict_id: u32,
        code: u32,
        groups: &mut DictWorkerGroupTable,
        dicts: &DictRegistry,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<(DictCodeRef, u64, usize)> {
        let len = dict.len();
        let idx = usize::try_from(code).map_err(|_| {
            DataFusionError::Internal(format!(
                "dictionary code {code} exceeds usize for dict len={len}"
            ))
        })?;
        if idx >= len {
            return Err(DataFusionError::Internal(format!(
                "dictionary code {code} out of bounds for dict len={len}"
            )));
        }
        let entry_hashes = dict.entry_hashes();
        let gk = DictCodeRef::new(dict_id, code);
        if self.seen_gen[idx] == self.cur_gen {
            let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                h
            } else {
                self.cached_hash[idx]
            };
            let slot_u32 = self.cached_slot[idx];
            if slot_u32 != Self::UNRESOLVED_SLOT {
                #[cfg(test)]
                {
                    self.dedup_skips = self.dedup_skips.saturating_add(1);
                }
                return Ok((gk, h, slot_u32 as usize));
            }
            let slot = groups.try_probe_or_insert(gk, h, dicts, budget)?;
            self.cached_slot[idx] = u32::try_from(slot).expect("worker group slot fits in u32");
            #[cfg(test)]
            {
                self.dedup_skips = self.dedup_skips.saturating_add(1);
            }
            return Ok((gk, h, slot));
        }
        let h = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
            h
        } else {
            let bytes = dict.get_bytes(code).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "dictionary code {code} out of bounds for dict len={len}"
                ))
            })?;
            self.hashes_computed = self.hashes_computed.saturating_add(1);
            let h = hasher.hash_bytes(bytes);
            self.cached_hash[idx] = h;
            h
        };
        let slot = groups.try_probe_or_insert(gk, h, dicts, budget)?;
        self.cached_slot[idx] = u32::try_from(slot).expect("worker group slot fits in u32");
        self.seen_gen[idx] = self.cur_gen;
        Ok((gk, h, slot))
    }

    /// Estimates heap bytes currently retained by this cache.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.seen_gen
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.cached_hash.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.cached_slot.capacity().saturating_mul(size_of::<u32>()))
    }
}

/// Merged group row keyed by compact 8-byte [`DictCodeRef`].
pub(super) struct DictMergedGroup {
    /// Dictionary group key (`DictCodeRef::NULL` = SQL `NULL`).
    pub(super) key: DictCodeRef,
    /// Exact unique distinct counts per distinct column (`Single`/`Final`).
    pub(super) distinct_counts: Vec<u64>,
    /// Deduplicated distinct values per distinct column (`Partial`).
    pub(super) distinct_values: Vec<Vec<DistinctScalar>>,
    /// Merged ordinary rider states.
    pub(super) riders: Vec<RiderState>,
}

impl DictMergedGroup {
    /// Estimates heap bytes owned by this group beyond `size_of::<Self>()`.
    #[inline]
    pub(super) fn extra_heap_bytes(&self) -> usize {
        let count_bytes = self
            .distinct_counts
            .capacity()
            .saturating_mul(size_of::<u64>());
        let rider_bytes = self
            .riders
            .capacity()
            .saturating_mul(size_of::<RiderState>());
        let val_outer = self
            .distinct_values
            .capacity()
            .saturating_mul(size_of::<Vec<DistinctScalar>>());
        let val_inner: usize = self
            .distinct_values
            .iter()
            .map(|vs| {
                vs.capacity()
                    .saturating_mul(size_of::<DistinctScalar>())
                    .saturating_add(
                        vs.iter()
                            .map(DistinctScalar::extra_heap_bytes)
                            .sum::<usize>(),
                    )
            })
            .sum();
        count_bytes
            .saturating_add(rider_bytes)
            .saturating_add(val_outer)
            .saturating_add(val_inner)
    }
}

/// Estimates total heap bytes owned by a `Vec<DictMergedGroup>`.
pub(super) fn dict_merged_groups_bytes(groups: &Vec<DictMergedGroup>) -> usize {
    groups
        .capacity()
        .saturating_mul(size_of::<DictMergedGroup>())
        .saturating_add(
            groups
                .iter()
                .map(DictMergedGroup::extra_heap_bytes)
                .sum::<usize>(),
        )
}

/// Common read-only view shared between [`MergedGroup<FusedGroupKey>`] and
/// [`DictMergedGroup`] for Arrow distinct/rider output batch emission.
pub(super) trait MergedGroupView {
    /// Returns partial distinct values per distinct column.
    fn distinct_values(&self) -> &[Vec<DistinctScalar>];
    /// Returns merged ordinary rider states.
    fn riders(&self) -> &[RiderState];
}

impl MergedGroupView for MergedGroup<FusedGroupKey> {
    #[inline]
    fn distinct_values(&self) -> &[Vec<DistinctScalar>] {
        &self.distinct_values
    }

    #[inline]
    fn riders(&self) -> &[RiderState] {
        &self.riders
    }
}

impl MergedGroupView for DictMergedGroup {
    #[inline]
    fn distinct_values(&self) -> &[Vec<DistinctScalar>] {
        &self.distinct_values
    }

    #[inline]
    fn riders(&self) -> &[RiderState] {
        &self.riders
    }
}

/// Compares two optional SQL values using `(descending, nulls_first)`.
#[inline]
fn cmp_option_sql_local<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    nulls_first: bool,
    cmp_some: impl FnOnce(T, T) -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
        (Some(x), Some(y)) => {
            let ord = cmp_some(x, y);
            if descending { ord.reverse() } else { ord }
        }
    }
}

/// Compares two [`RiderState`] values using finalized SQL semantics with
/// `(descending, nulls_first)` ordering.
#[inline]
fn cmp_dict_rider_state_sql(
    a: &RiderState,
    b: &RiderState,
    descending: bool,
    nulls_first: bool,
) -> std::cmp::Ordering {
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
        ) => cmp_option_sql_local(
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
        ) => cmp_option_sql_local(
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
        ) => cmp_option_sql_local(
            ha.then_some(*sa),
            hb.then_some(*sb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        (RiderState::Avg { sum: sa, count: ca }, RiderState::Avg { sum: sb, count: cb }) => {
            cmp_option_sql_local(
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
        ) => cmp_option_sql_local(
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
        ) => cmp_option_sql_local(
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
        ) => cmp_option_sql_local(
            ha.then_some(*va),
            hb.then_some(*vb),
            descending,
            nulls_first,
            |x, y| x.total_cmp(&y),
        ),
        _ => std::cmp::Ordering::Equal,
    }
}

/// Compares two [`DictMergedGroup`]s according to `spec` (`Less` means `a`
/// ranks earlier / better in final SQL output), resolving dictionary bytes
/// from `dicts` only on key tie-breaks.
#[inline]
fn cmp_dict_merged_group(
    a: &DictMergedGroup,
    b: &DictMergedGroup,
    spec: DistinctTopKSpec,
    dicts: &DictRegistry,
) -> std::cmp::Ordering {
    let primary = match spec.order_by {
        DistinctTopKOrderBy::DistinctCount(idx) => {
            let ca = a.distinct_counts.get(idx).copied().unwrap_or(0);
            let cb = b.distinct_counts.get(idx).copied().unwrap_or(0);
            let ord = ca.cmp(&cb);
            if spec.descending { ord.reverse() } else { ord }
        }
        DistinctTopKOrderBy::Rider(idx) => match (a.riders.get(idx), b.riders.get(idx)) {
            (Some(ra), Some(rb)) => {
                cmp_dict_rider_state_sql(ra, rb, spec.descending, spec.nulls_first)
            }
            _ => std::cmp::Ordering::Equal,
        },
    };
    if primary != std::cmp::Ordering::Equal {
        return primary;
    }
    let (key_desc, key_nulls_first) = spec.key_tie_break.unwrap_or((false, false));
    dicts.cmp_ref(a.key, b.key, key_desc, key_nulls_first)
}

/// Heap element wrapping [`DictMergedGroup`] so the worst current winner sits
/// at the top of the max-[`BinaryHeap`].
pub(super) struct DictTopKHeapEntry<'a> {
    /// Candidate merged group.
    group: DictMergedGroup,
    /// Shared Top-K specification.
    spec: DistinctTopKSpec,
    /// Shared dictionary registry for key tie-breaks.
    dicts: &'a DictRegistry,
}

impl PartialEq for DictTopKHeapEntry<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for DictTopKHeapEntry<'_> {}

impl PartialOrd for DictTopKHeapEntry<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DictTopKHeapEntry<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        cmp_dict_merged_group(&self.group, &other.group, self.spec, self.dicts)
    }
}

/// Bounded Top-K max-heap retaining at most `limit + offset` winning
/// [`DictMergedGroup`]s while tracking exact heap bytes.
pub(super) struct DictBoundedTopKHeap<'a> {
    /// Top-K ordering and retention spec.
    spec: DistinctTopKSpec,
    /// Shared dictionary registry.
    dicts: &'a DictRegistry,
    /// Bounded max-heap of winning groups.
    pub(super) heap: BinaryHeap<DictTopKHeapEntry<'a>>,
    /// Running extra heap bytes across resident groups.
    retained_extra_bytes: usize,
}

impl<'a> DictBoundedTopKHeap<'a> {
    /// Bytes reserved per heap slot, excluding owned group payloads.
    pub(super) const fn entry_bytes() -> usize {
        size_of::<DictTopKHeapEntry<'a>>()
    }

    /// Pre-admits only slots supported by the input and the available region.
    /// Later offers charge growth before inserting additional winners.
    ///
    /// # Errors
    ///
    /// Returns a resource error if the initial container cannot be admitted.
    pub(super) fn try_new(
        spec: DistinctTopKSpec,
        dicts: &'a DictRegistry,
        expected: usize,
        budget: usize,
        tracked: &mut TrackedReservation,
        base: usize,
    ) -> DataFusionResult<Self> {
        let capacity = spec.admit_capacity(expected, budget, Self::entry_bytes(), tracked, base)?;
        Ok(Self {
            spec,
            dicts,
            heap: BinaryHeap::with_capacity(capacity),
            retained_extra_bytes: 0,
        })
    }

    /// Returns heap bytes currently retained by this Top-K heap.
    #[inline]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.heap
            .capacity()
            .saturating_mul(size_of::<DictTopKHeapEntry<'a>>())
            .saturating_add(self.retained_extra_bytes)
    }

    /// Offers all `groups` into the bounded heap, pre-admitting any growth.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(super) fn try_offer_all(
        &mut self,
        groups: Vec<DictMergedGroup>,
        tracked: &mut TrackedReservation,
        base_bytes: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let keep = self.spec.keep_count();
        if keep == 0 {
            return Ok(());
        }
        for (i, group) in groups.into_iter().enumerate() {
            if i.is_multiple_of(4_096) && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let entry = DictTopKHeapEntry {
                group,
                spec: self.spec,
                dicts: self.dicts,
            };
            if self.heap.len() < keep {
                let payload = self
                    .retained_extra_bytes
                    .saturating_add(entry.group.extra_heap_bytes());
                tracked.reserve_heap_entry(&mut self.heap, base_bytes.saturating_add(payload))?;
                self.retained_extra_bytes = payload;
                self.heap.push(entry);
            } else if let Some(worst) = self.heap.peek()
                && entry < *worst
            {
                let payload = self
                    .retained_extra_bytes
                    .saturating_sub(worst.group.extra_heap_bytes())
                    .saturating_add(entry.group.extra_heap_bytes());
                tracked.try_grow_to(
                    base_bytes
                        .saturating_add(self.heap.capacity() * Self::entry_bytes())
                        .saturating_add(payload),
                )?;
                self.heap.pop();
                self.retained_extra_bytes = payload;
                self.heap.push(entry);
            }
        }
        Ok(())
    }

    /// Consumes the heap and returns all retained `<= limit + offset` winning
    /// candidates in SQL output order without applying `offset` slicing (used
    /// by intermediate partition and per-worker heaps before final Top-K merge).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    pub(super) fn try_into_sorted_groups(
        self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let sorted = self.heap.into_sorted_vec();
        let mut out: Vec<DictMergedGroup> = sorted.into_iter().map(|e| e.group).collect();
        out.shrink_to_fit();
        Ok(out)
    }

    /// Consumes the final query-wide heap and returns the winning groups in
    /// SQL output order after applying `OFFSET` and `LIMIT`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation.
    pub(super) fn try_into_final_groups(
        self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Vec<DictMergedGroup>> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let sorted = self.heap.into_sorted_vec();
        let mut out: Vec<DictMergedGroup> = sorted
            .into_iter()
            .skip(self.spec.offset)
            .take(self.spec.limit)
            .map(|e| e.group)
            .collect();
        out.shrink_to_fit();
        Ok(out)
    }
}
