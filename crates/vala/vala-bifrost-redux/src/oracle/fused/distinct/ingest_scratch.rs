use super::{
    BYTE_HASHER_SEED, BoundedStringInterner, DictCodeCache, DictCodeRef, DictGroupCodeCache,
    DistinctStreamSet, FusedDistinctSpec, FusedGroupKey, Int64GroupKey, LocalByteHasher,
    MergeGroupKey,
};

/// Borrowed string-interning capability for one distinct column, pairing its
/// dictionary code cache with the worker's fallback string interner and hasher.
pub(super) struct BytesInterner<'a> {
    /// Generation-based dictionary code cache for the active distinct column.
    pub(super) dict_cache: &'a mut DictCodeCache,
    /// Bounded content-addressed interner for non-dictionary fallback strings.
    pub(super) str_interner: &'a mut BoundedStringInterner,
    /// Fixed-seed byte hasher shared across ingest and merge.
    pub(super) hasher: &'a LocalByteHasher,
}

/// Persistent worker-local dictionary caches, fallback string interner, and
/// fixed-seed byte hasher owned by [`super::FusedDistinctAggregator`].
pub(super) struct WorkerStringCaches {
    /// Fixed-seed byte hasher shared across ingest and merge.
    pub(super) hasher: LocalByteHasher,
    /// Per-worker generation-based dictionary cache for string/binary group keys.
    pub(super) group_dict_cache: DictCodeCache,
    /// Per-worker zero-copy dictionary cache for [`DictCodeRef`] group keys.
    pub(super) dict_group_cache: DictGroupCodeCache,
    /// Per-worker generation-based dictionary caches for each distinct column.
    pub(super) distinct_dict_caches: Vec<DictCodeCache>,
    /// Bounded worker-local content-addressed interner for non-dictionary
    /// `ArrowFallback` string/binary group keys and distinct values.
    pub(super) str_interner: BoundedStringInterner,
}

impl WorkerStringCaches {
    /// Creates fresh worker string caches sized for `num_distincts` distinct columns.
    pub(super) fn new(num_distincts: usize) -> Self {
        Self {
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            group_dict_cache: DictCodeCache::default(),
            dict_group_cache: DictGroupCodeCache::default(),
            distinct_dict_caches: (0..num_distincts)
                .map(|_| DictCodeCache::default())
                .collect(),
            str_interner: BoundedStringInterner::default(),
        }
    }

    /// Borrows a [`BytesInterner`] bound to distinct column `d_idx`.
    #[inline]
    pub(super) fn bytes_interner(&mut self, d_idx: usize) -> BytesInterner<'_> {
        BytesInterner {
            dict_cache: &mut self.distinct_dict_caches[d_idx],
            str_interner: &mut self.str_interner,
            hasher: &self.hasher,
        }
    }

    /// Returns total hashes computed inside string interner and dictionary caches.
    #[inline]
    #[must_use]
    pub(super) fn hashes_computed(&self) -> usize {
        self.str_interner
            .hashes_computed
            .saturating_add(self.group_dict_cache.hashes_computed)
            .saturating_add(self.dict_group_cache.hashes_computed)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.hashes_computed)
                    .sum::<usize>(),
            )
    }

    /// Returns total dictionary slices bound across group and distinct caches.
    #[inline]
    #[must_use]
    pub(super) fn dict_binds(&self) -> usize {
        self.group_dict_cache
            .dict_binds
            .saturating_add(self.dict_group_cache.dict_binds)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.dict_binds)
                    .sum::<usize>(),
            )
    }

    /// Returns total dictionary-code dedup hits across group and distinct caches.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) fn dedup_skips(&self) -> usize {
        self.group_dict_cache
            .dedup_skips
            .saturating_add(self.dict_group_cache.dedup_skips)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.dedup_skips)
                    .sum::<usize>(),
            )
    }

    /// Returns heap bytes held by all dictionary caches and the string interner.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.group_dict_cache
            .allocated_bytes()
            .saturating_add(self.dict_group_cache.allocated_bytes())
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(DictCodeCache::allocated_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(self.str_interner.allocated_bytes())
    }

    /// Drops all retained dictionary handles held by per-column [`DictCodeCache`]s.
    pub(super) fn unbind_all(&mut self) {
        self.group_dict_cache.unbind();
        for c in &mut self.distinct_dict_caches {
            c.unbind();
        }
    }

    /// Releases all cache buffers before merge.
    pub(super) fn reset_scratch(&mut self) {
        self.unbind_all();
        self.group_dict_cache = DictCodeCache::default();
        self.dict_group_cache = DictGroupCodeCache::default();
        self.distinct_dict_caches.clear();
        self.str_interner = BoundedStringInterner::default();
    }
}

/// Reusable per-tile key, hash, slot, and null-presence scratch lanes owned by
/// [`super::FusedDistinctAggregator`].
#[derive(Default)]
pub(super) struct TileScratch {
    /// Reusable per-batch/tile group-key scratch buffer (`Grouped` mode).
    pub(super) keys: Vec<FusedGroupKey>,
    /// Reusable per-batch/tile dictionary group-key scratch buffer (`GroupedDict` mode).
    pub(super) dict_keys: Vec<DictCodeRef>,
    /// Reusable per-batch/tile specialized narrow integer group-key scratch
    /// buffer (`GroupedInt32` mode).
    pub(super) i32_keys: Vec<super::Int32GroupKey>,
    /// Reusable per-batch/tile specialized primitive group-key scratch buffer
    /// (`GroupedInt64` mode).
    pub(super) i64_keys: Vec<Int64GroupKey>,
    /// Reusable per-batch/tile group-hash scratch buffer (unused in global mode).
    pub(super) hashes: Vec<u64>,
    /// Reusable per-batch/tile resolved group-slot scratch buffer for columnar
    /// rider folding (used when grouped with `riders.len() > 0`).
    pub(super) slots: Vec<usize>,
    /// Reusable per-batch/tile non-null distinct mask (used only when
    /// grouped with 0 riders and `distincts.len() > 1`).
    pub(super) any_distinct: Vec<bool>,
}

/// Group-key types backed by a dedicated typed lane inside [`TileScratch`].
pub(super) trait GroupedScratchKey: MergeGroupKey {
    /// Returns the extracted group-key slice from `scratch`.
    fn scratch_keys(scratch: &TileScratch) -> &[Self];

    /// Splits `scratch` into disjoint key, hash, and optional multi-distinct
    /// presence lanes.
    fn scratch_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut [bool]);

    /// Splits `scratch` into disjoint key, hash, and mutable slot lanes.
    fn scratch_slot_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut Vec<usize>);
}

impl GroupedScratchKey for super::Int32GroupKey {
    #[inline]
    fn scratch_keys(scratch: &TileScratch) -> &[Self] {
        &scratch.i32_keys
    }

    #[inline]
    fn scratch_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut [bool]) {
        (
            &scratch.i32_keys,
            &scratch.hashes,
            &mut scratch.any_distinct,
        )
    }

    #[inline]
    fn scratch_slot_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut Vec<usize>) {
        (&scratch.i32_keys, &scratch.hashes, &mut scratch.slots)
    }
}

impl GroupedScratchKey for Int64GroupKey {
    #[inline]
    fn scratch_keys(scratch: &TileScratch) -> &[Self] {
        &scratch.i64_keys
    }

    #[inline]
    fn scratch_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut [bool]) {
        (
            &scratch.i64_keys,
            &scratch.hashes,
            &mut scratch.any_distinct,
        )
    }

    #[inline]
    fn scratch_slot_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut Vec<usize>) {
        (&scratch.i64_keys, &scratch.hashes, &mut scratch.slots)
    }
}

impl GroupedScratchKey for FusedGroupKey {
    #[inline]
    fn scratch_keys(scratch: &TileScratch) -> &[Self] {
        &scratch.keys
    }

    #[inline]
    fn scratch_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut [bool]) {
        (&scratch.keys, &scratch.hashes, &mut scratch.any_distinct)
    }

    #[inline]
    fn scratch_slot_lanes(scratch: &mut TileScratch) -> (&[Self], &[u64], &mut Vec<usize>) {
        (&scratch.keys, &scratch.hashes, &mut scratch.slots)
    }
}

impl TileScratch {
    /// Returns total heap capacity bytes held across all six scratch lanes.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<FusedGroupKey>())
            .saturating_add(
                self.dict_keys
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(
                self.i32_keys
                    .capacity()
                    .saturating_mul(size_of::<super::Int32GroupKey>()),
            )
            .saturating_add(
                self.i64_keys
                    .capacity()
                    .saturating_mul(size_of::<Int64GroupKey>()),
            )
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.slots.capacity().saturating_mul(size_of::<usize>()))
            .saturating_add(self.any_distinct.capacity())
    }

    /// Computes additional scratch bytes required to ingest `num_rows` under
    /// `stream_set` and `spec`.
    #[must_use]
    pub(super) fn extra_bytes_for(
        &self,
        stream_set: &DistinctStreamSet,
        spec: &FusedDistinctSpec,
        num_rows: usize,
    ) -> usize {
        let extra_keys = match stream_set {
            DistinctStreamSet::Global { .. } => return 0,
            DistinctStreamSet::GroupedInt32 { .. } => num_rows
                .saturating_sub(self.i32_keys.capacity())
                .saturating_mul(size_of::<super::Int32GroupKey>()),
            DistinctStreamSet::GroupedInt64 { .. } => num_rows
                .saturating_sub(self.i64_keys.capacity())
                .saturating_mul(size_of::<Int64GroupKey>()),
            DistinctStreamSet::GroupedDict { .. } => num_rows
                .saturating_sub(self.dict_keys.capacity())
                .saturating_mul(size_of::<DictCodeRef>()),
            DistinctStreamSet::Grouped { .. } => num_rows
                .saturating_sub(self.keys.capacity())
                .saturating_mul(size_of::<FusedGroupKey>()),
        };
        let extra_hashes = num_rows
            .saturating_sub(self.hashes.capacity())
            .saturating_mul(size_of::<u64>());
        let extra_slots = if spec.riders.is_empty() && spec.group_width() < 2 {
            0
        } else {
            num_rows
                .saturating_sub(self.slots.capacity())
                .saturating_mul(size_of::<usize>())
        };
        let extra_mask = if spec.riders.is_empty() && spec.distincts.len() > 1 {
            num_rows.saturating_sub(self.any_distinct.capacity())
        } else {
            0
        };
        extra_keys
            .saturating_add(extra_hashes)
            .saturating_add(extra_slots)
            .saturating_add(extra_mask)
    }

    /// Clears and reserves capacity in the active scratch lanes for `num_rows`.
    pub(super) fn prepare_for_tile(
        &mut self,
        stream_set: &DistinctStreamSet,
        spec: &FusedDistinctSpec,
        num_rows: usize,
    ) {
        match stream_set {
            DistinctStreamSet::Global { .. } => return,
            DistinctStreamSet::GroupedInt32 { .. } => {
                self.i32_keys.clear();
                if self.i32_keys.capacity() < num_rows {
                    self.i32_keys.reserve_exact(num_rows);
                }
            }
            DistinctStreamSet::GroupedInt64 { .. } => {
                self.i64_keys.clear();
                if self.i64_keys.capacity() < num_rows {
                    self.i64_keys.reserve_exact(num_rows);
                }
            }
            DistinctStreamSet::GroupedDict { .. } => {
                self.dict_keys.clear();
                if self.dict_keys.capacity() < num_rows {
                    self.dict_keys.reserve_exact(num_rows);
                }
            }
            DistinctStreamSet::Grouped { .. } => {
                self.keys.clear();
                if self.keys.capacity() < num_rows {
                    self.keys.reserve_exact(num_rows);
                }
            }
        }
        self.hashes.clear();
        if self.hashes.capacity() < num_rows {
            self.hashes.reserve_exact(num_rows);
        }
        if !spec.riders.is_empty() || spec.group_width() == 2 {
            self.slots.clear();
            if self.slots.capacity() < num_rows {
                self.slots.reserve_exact(num_rows);
            }
        } else if spec.distincts.len() > 1 {
            self.any_distinct.clear();
            if self.any_distinct.capacity() < num_rows {
                self.any_distinct.reserve_exact(num_rows);
            }
        }
    }

    /// Drops all scratch allocations before merge.
    pub(super) fn release(&mut self) {
        self.keys = Vec::new();
        self.dict_keys = Vec::new();
        self.i32_keys = Vec::new();
        self.i64_keys = Vec::new();
        self.hashes = Vec::new();
        self.slots = Vec::new();
        self.any_distinct = Vec::new();
    }
}
