#[cfg(test)]
use super::{
    AggregateOutputMode, DistinctScalar, DistinctTopKSpec, DistinctValue, FusedReservation,
    MergeGroupKey, OwnedGroupKey, PartialDistinctGroup, PartialDistinctState,
    emit_dict_merged_batch, emit_merged_batch, intern_owned_group_key, merge_workers_to_retained,
    own_group_key, push_partial_distinct_vals,
};
use super::{
    Arc, BYTE_HASHER_SEED, BoundedStringInterner, ByteArena, CachedDecodedVarBinView,
    CancellationToken, CompositeExtractState, Count, DataFusionError, DataFusionResult,
    DictCodeCache, DictCodeRef, DictComparisonScratch, DictGroupCodeCache, DictMergedGroup,
    DictOwnerRunCache, DictRegistry, DictWorkerGroupTable, DistinctLayout, DistinctStreamSet,
    DistinctSwwcStage, DistinctValKind, FusedDistinctSpec, FusedGroupKey, GlobalDictEntry,
    GlobalDictStream, GlobalDictSwwcStage, GroupReservations, IngestBudget, IngestReservationPool,
    Int64GroupKey, LocalByteHasher, MemoryPool, MergedGroup, NULL_KEY_HASH, PartitionPlan,
    RecordBatch, RetainedFlatDict, RiderKind, RiderState, T1_DEFAULT_BYTES, TileColumn,
    TrackedReservation, TypedDictDistinctStream, TypedDistinctStream, WorkerGroupTable,
    extract_composite_group_keys, extract_tile_dict_group_keys_with_slots,
    extract_tile_dict_ref_keys, extract_tile_dict_ref_keys_with_slots, extract_tile_group_keys,
    extract_tile_i64_group_keys, fold_global_rider_tile, ingest_dict_grouped_single_prim_distinct,
    ingest_dict_grouped_tile_for_keys, ingest_dict_key_single_prim_distinct,
    ingest_global_bytes_distinct, ingest_grouped_tile_for_keys,
    ingest_int64_key_single_prim_distinct, mix_u64, schedule_vec,
};

/// Merged group vector returned from single-worker [`FusedDistinctAggregator::run_merge`].
pub(super) enum RetainedMergeGroups {
    /// Standard [`FusedGroupKey`] merged groups.
    Standard(Vec<MergedGroup<FusedGroupKey>>),
    /// Compact zero-copy [`DictCodeRef`] merged groups.
    Dict(Vec<DictMergedGroup>),
}

#[cfg(test)]
impl RetainedMergeGroups {
    /// Returns `true` when zero merged groups are held.
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Standard(gs) => gs.is_empty(),
            Self::Dict(gs) => gs.is_empty(),
        }
    }
}

/// Merged output paired with its live reservation owners so returned groups
/// and the backing [`ByteArena`] / [`DictRegistry`] remain continuously
/// governed by the query memory pool through final output batch emission with
/// zero release/reacquire gap.
pub(super) struct RetainedMergeOutput {
    /// Backing byte arena for string/binary group keys.
    pub(super) arena: Arc<ByteArena>,
    /// Query-scoped immutable dictionary handles retained until drop.
    pub(super) dicts: Arc<DictRegistry>,
    /// Merged groups (consolidated to at most 1 row for global aggregates).
    pub(super) groups: RetainedMergeGroups,
    /// Live ingest reservation pool retained (shrunk to `arena + dicts` bytes)
    /// until [`Self::arena`] and [`Self::dicts`] drop.
    pub(super) _arena_reservation: Arc<IngestReservationPool>,
    /// Live reservations covering [`Self::groups`] until drop.
    pub(super) _group_reservations: GroupReservations,
}

/// Stateful fused `COUNT(DISTINCT)` + ordinary aggregate rider accumulator
/// supporting both `Single` and `Partial -> Final` execution with full
/// [`TrackedReservation`] memory governance.
pub(crate) struct FusedDistinctAggregator {
    /// Immutable aggregate specification.
    pub(super) spec: FusedDistinctSpec,
    /// Runtime hash-partitioning plan shared across ingest and merge.
    partition_plan: PartitionPlan,
    /// Arena fanout for a string worker that encounters decoded group keys.
    arena_plan: PartitionPlan,
    /// Original compact runs retained across the first decoded tile.
    pub(super) compact: Vec<TypedDictDistinctStream>,
    /// Query-owned DataFusion memory pool.
    #[cfg(test)]
    memory_pool: Arc<dyn MemoryPool>,
    /// Worker-local byte arena backing string/binary group keys and distinct values.
    pub(super) arena: ByteArena,
    /// Query-scoped dictionary registry retaining immutable dictionary handles
    /// so dictionary-backed strings never copy bytes into [`Self::arena`].
    pub(super) dict_registry: DictRegistry,
    /// Fixed-seed byte hasher shared across ingest and merge.
    hasher: LocalByteHasher,
    /// Specialized global (`()`) or grouped (`FusedGroupKey`) stream & rider state.
    pub(super) stream_set: DistinctStreamSet,
    /// Per-worker generation-based dictionary cache for string/binary group keys.
    group_dict_cache: DictCodeCache,
    /// Per-worker zero-copy dictionary cache for [`DictCodeRef`] group keys.
    dict_group_cache: DictGroupCodeCache,
    /// Worker-local composite identity registry handle (lazily registered).
    composite_dict_id: Option<u32>,
    /// Worker-local owned fallback string backing handle (lazily registered).
    owned_bytes_dict_id: Option<u32>,
    /// Per-column zero-copy dictionary caches for two-column composite group keys.
    composite_group_caches: [DictGroupCodeCache; 2],
    /// Reusable left/right front-coded comparison scratch owned by this worker.
    cmp_scratch: DictComparisonScratch,
    /// Optional query-local forced composite component hash (tests only).
    #[cfg(test)]
    forced_composite_hash: Option<u64>,
    /// Test-only composite row counts observed by this worker.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_rows: usize,
    /// Test-only composite dictionary-backed row counts observed by this worker.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_dictionary_rows: usize,
    /// Test-only composite plain-string fallback row counts observed by this worker.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) composite_fallback_rows: usize,
    /// Test-only composite rows resolved from lazy front-coded fingerprints.
    #[cfg(test)]
    pub(crate) composite_front_coded_rows: usize,
    /// Test-only composite dictionary rows whose hash was overridden by `forced_composite_hash`.
    #[cfg(test)]
    pub(crate) forced_composite_hash_hits: usize,
    /// Per-worker generation-based dictionary caches for each distinct column.
    distinct_dict_caches: Vec<DictCodeCache>,
    /// Bounded worker-local content-addressed interner for non-dictionary
    /// `ArrowFallback` string/binary group keys and distinct values.
    str_interner: BoundedStringInterner,
    /// Reusable per-batch/tile group-key scratch buffer (`Grouped` mode).
    row_keys_scratch: Vec<FusedGroupKey>,
    /// Reusable per-batch/tile dictionary group-key scratch buffer (`GroupedDict` mode).
    row_dict_keys_scratch: Vec<DictCodeRef>,
    /// Reusable per-batch/tile specialized primitive group-key scratch buffer
    /// (`GroupedInt64` mode).
    row_i64_keys_scratch: Vec<Int64GroupKey>,
    /// Reusable per-batch/tile group-hash scratch buffer (unused in global mode).
    row_hashes_scratch: Vec<u64>,
    /// Reusable per-batch/tile resolved group-slot scratch buffer for columnar
    /// rider folding (used when grouped with `riders.len() > 0`).
    row_slots_scratch: Vec<usize>,
    /// Reusable per-batch/tile non-null distinct mask (used only when
    /// grouped with 0 riders and `distincts.len() > 1`).
    row_any_distinct_scratch: Vec<bool>,
    /// Cached ordinary rider kinds matching `spec.riders`.
    rider_kinds: Vec<RiderKind>,
    /// Optional work-diagnostic counter for [`FUSED_DISTINCT_RIDER_ROWS_METRIC`].
    diag_rider_rows: Option<Count>,
    /// Total selected rows consumed by this aggregator.
    pub(super) consumed_rows: usize,
    /// Local per-worker count of non-dictionary key/distinct hashes computed
    /// across ingested tiles and full-dictionary fast paths (zero per-row atomics).
    hashes_computed: usize,
    /// Local per-worker count of proven full-dictionary domains admitted onto
    /// cached [`DictOwnerRuns`] handles without visiting per-row codes.
    full_dict_owner_run_hits: usize,
    /// Local per-worker count of rows whose dictionary codes or raw byte values
    /// were visited on the per-row global bytes distinct fallback path.
    row_code_visits: usize,
    /// Local per-worker count of global bytes distinct tiles/batches that fell
    /// back to per-row code or raw byte ingestion instead of full-dictionary
    /// owner-run admission.
    fallback_hits: usize,
    /// Optional shared cache of prepared bucket-ordered dictionary-owner runs
    /// reused across warm global `COUNT(DISTINCT bytes)` executions.
    owner_run_cache: Option<Arc<DictOwnerRunCache>>,
    /// Live ingest memory reservation declared last so Rust's field drop order
    /// frees all governed backing allocations (arena, dictionary registry,
    /// streams, caches, and scratch buffers) BEFORE releasing memory back to
    /// the query pool.
    pub(super) ingest_reservation: TrackedReservation,
}

impl FusedDistinctAggregator {
    /// Creates a new single-worker [`FusedDistinctAggregator`] governed by
    /// `memory_pool`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
    ) -> Self {
        Self::new_for_worker(spec, memory_pool, diag_rider_rows, 0)
    }

    /// Creates a new worker-local [`FusedDistinctAggregator`] tagged with
    /// `worker_id` using the default runtime [`PartitionPlan`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_worker(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
        worker_id: u32,
    ) -> Self {
        Self::new_for_worker_with_plan(
            spec,
            memory_pool,
            diag_rider_rows,
            worker_id,
            PartitionPlan::for_estimate(0, 32, 1, 0, T1_DEFAULT_BYTES),
        )
    }

    /// Plans each physical stream independently so dictionary admission can
    /// happen after worker construction without changing already routed rows.
    pub(crate) fn for_estimate(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag: Option<Count>,
        worker_id: u32,
        rows: u64,
        width: usize,
        share: u64,
    ) -> Self {
        let plan = |bytes| PartitionPlan::for_estimate(rows, bytes, width, share, T1_DEFAULT_BYTES);
        let ordinary = plan(spec.planned_record_width_bytes());
        let alternate = match spec.layout() {
            DistinctLayout::Dictionary => plan(spec.record_width_for(DistinctLayout::General)),
            DistinctLayout::Global => plan(size_of::<GlobalDictEntry>() as u64),
            _ => ordinary,
        };
        Self::with_plans(spec, memory_pool, diag, worker_id, ordinary, alternate)
    }

    /// Selects the common low-bit prefix when a file admitted compact entries.
    pub(super) fn physical_plan(&self) -> PartitionPlan {
        if let DistinctStreamSet::Global { dict_streams, .. } = &self.stream_set
            && let Some(stream) = dict_streams.iter().find(|s| s.admitted)
        {
            return stream.plan;
        }
        if let Some(stream) = self.compact.first() {
            return stream.plan();
        }
        self.partition_plan
    }

    #[cfg(test)]
    /// Creates a new worker-local [`FusedDistinctAggregator`] tagged with
    /// `worker_id` and configured with runtime `partition_plan`.
    #[must_use]
    pub(crate) fn new_for_worker_with_plan(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
        worker_id: u32,
        partition_plan: PartitionPlan,
    ) -> Self {
        Self::with_plans(
            spec,
            memory_pool,
            diag_rider_rows,
            worker_id,
            partition_plan,
            partition_plan,
        )
    }

    /// Creates typed and compact streams with their respective fanouts.
    fn with_plans(
        spec: FusedDistinctSpec,
        memory_pool: Arc<dyn MemoryPool>,
        diag_rider_rows: Option<Count>,
        worker_id: u32,
        partition_plan: PartitionPlan,
        alternate_plan: PartitionPlan,
    ) -> Self {
        let rider_kinds: Vec<RiderKind> = spec.riders.iter().map(|r| r.kind.clone()).collect();
        let num_distincts = spec.distincts.len();
        let stream_set = match spec.layout() {
            DistinctLayout::Global => {
                let riders = rider_kinds.iter().map(RiderState::for_kind).collect();
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, partition_plan, true))
                    .collect();
                let dict_streams = (0..num_distincts)
                    .map(|_| GlobalDictStream::new(alternate_plan))
                    .collect();
                DistinctStreamSet::Global {
                    riders,
                    streams,
                    dict_streams,
                }
            }
            DistinctLayout::Integer => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, partition_plan, false))
                    .collect();
                DistinctStreamSet::GroupedInt64 {
                    groups: WorkerGroupTable::new(&rider_kinds),
                    streams,
                }
            }
            DistinctLayout::Dictionary | DistinctLayout::Composite => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDictDistinctStream::new(d.val_kind, partition_plan))
                    .collect();
                DistinctStreamSet::GroupedDict {
                    groups: Box::new(DictWorkerGroupTable::new(&rider_kinds)),
                    streams,
                }
            }
            DistinctLayout::General => {
                let streams = spec
                    .distincts
                    .iter()
                    .map(|d| TypedDistinctStream::new(d.val_kind, partition_plan, false))
                    .collect();
                DistinctStreamSet::Grouped {
                    groups: WorkerGroupTable::new(&rider_kinds),
                    streams,
                }
            }
        };
        let (depot, memory_pool) =
            crate::oracle::memory::RegionDepot::for_pool(Arc::clone(&memory_pool));
        let ingest_reservation =
            TrackedReservation::new(format!("FusedDistinct::ingest[{worker_id}]"), &memory_pool);
        Self {
            spec,
            partition_plan,
            arena_plan: alternate_plan,
            compact: Vec::new(),
            #[cfg(test)]
            memory_pool,
            ingest_reservation,
            arena: ByteArena::for_worker_in(worker_id, Some(depot)),
            dict_registry: DictRegistry::for_worker(worker_id),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            stream_set,
            group_dict_cache: DictCodeCache::default(),
            dict_group_cache: DictGroupCodeCache::default(),
            composite_dict_id: None,
            owned_bytes_dict_id: None,
            composite_group_caches: [DictGroupCodeCache::default(), DictGroupCodeCache::default()],
            cmp_scratch: DictComparisonScratch::new(),
            #[cfg(test)]
            forced_composite_hash: None,
            #[cfg(any(test, feature = "test-support"))]
            composite_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            composite_dictionary_rows: 0,
            #[cfg(any(test, feature = "test-support"))]
            composite_fallback_rows: 0,
            #[cfg(test)]
            composite_front_coded_rows: 0,
            #[cfg(test)]
            forced_composite_hash_hits: 0,
            distinct_dict_caches: (0..num_distincts)
                .map(|_| DictCodeCache::default())
                .collect(),
            str_interner: BoundedStringInterner::default(),
            row_keys_scratch: Vec::new(),
            row_dict_keys_scratch: Vec::new(),
            row_i64_keys_scratch: Vec::new(),
            row_hashes_scratch: Vec::new(),
            row_slots_scratch: Vec::new(),
            row_any_distinct_scratch: Vec::new(),
            rider_kinds,
            diag_rider_rows,
            consumed_rows: 0,
            hashes_computed: 0,
            full_dict_owner_run_hits: 0,
            row_code_visits: 0,
            fallback_hits: 0,
            owner_run_cache: None,
        }
    }

    /// Attaches a shared [`DictOwnerRunCache`] so proven fully referenced
    /// dictionaries reuse pre-bucketed immutable owner runs across warm
    /// global `COUNT(DISTINCT bytes)` executions.
    pub(crate) fn set_owner_run_cache(&mut self, cache: Arc<DictOwnerRunCache>) {
        self.owner_run_cache = Some(cache);
    }

    /// Sets a query-local forced composite component hash for collision tests.
    #[cfg(test)]
    pub(crate) fn set_forced_composite_hash(&mut self, hash: Option<u64>) {
        self.forced_composite_hash = hash;
    }

    /// Returns the number of proven full-dictionary domains admitted onto
    /// cached [`DictOwnerRuns`] handles by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn full_dict_owner_run_hits(&self) -> usize {
        self.full_dict_owner_run_hits
    }

    /// Returns the number of rows whose codes or raw bytes were visited on the
    /// global bytes distinct fallback path by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn row_code_visits(&self) -> usize {
        self.row_code_visits
    }

    /// Returns the number of bytes allocated/copied into this worker's query
    /// [`ByteArena`] (zero when all inputs use dictionary owner runs).
    #[inline]
    #[must_use]
    pub(crate) fn arena_copied_bytes(&self) -> usize {
        self.arena.allocated_bytes()
    }

    /// Returns the number of global bytes distinct tiles/batches that fell
    /// back to per-row code or raw byte ingestion on this worker.
    #[inline]
    #[must_use]
    pub(crate) fn fallback_hits(&self) -> usize {
        self.fallback_hits
    }

    /// Returns total key/value hashes computed by this worker across direct
    /// non-dictionary ingest, string interner probes, and dictionary-code cache misses.
    #[inline]
    #[must_use]
    pub(crate) fn hashes_computed(&self) -> usize {
        self.hashes_computed
            .saturating_add(self.str_interner.hashes_computed)
            .saturating_add(self.group_dict_cache.hashes_computed)
            .saturating_add(self.dict_group_cache.hashes_computed)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.hashes_computed)
                    .sum::<usize>(),
            )
    }

    /// Returns total dictionary slices bound/materialized by this worker.
    #[inline]
    #[must_use]
    pub(crate) fn dict_slices_materialized(&self) -> usize {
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

    /// Returns total selected rows consumed by this aggregator.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn consumed_rows(&self) -> usize {
        self.consumed_rows
    }

    /// Returns the number of unique groups stored in the worker-local group
    /// table (`0` in global mode).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn worker_group_count(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global { .. } => 0,
            DistinctStreamSet::GroupedInt64 { groups, .. } => groups.len(),
            DistinctStreamSet::GroupedDict { groups, .. } => groups.len(),
            DistinctStreamSet::Grouped { groups, .. } => groups.len(),
        }
    }

    /// Returns the total used byte length in this aggregator's byte arena.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn arena_len_bytes(&self) -> usize {
        self.arena.len_bytes()
    }

    /// Returns the total allocated heap bytes in this aggregator's byte arena.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn arena_allocated_bytes(&self) -> usize {
        self.arena.allocated_bytes()
    }

    /// Returns total fallback string interner hits that avoided copying into
    /// [`ByteArena`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn str_interner_hits(&self) -> usize {
        self.str_interner.hits
    }

    /// Returns total calls into [`BoundedStringInterner::try_intern`].
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn str_interner_calls(&self) -> usize {
        self.str_interner.hashes_computed
    }

    /// Returns total pairs scattered into partition blocks across all distinct
    /// streams (after the 1-register cache and [`LocalDedupFront`]).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_scattered_pairs(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.scattered_entries)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::scattered_pairs)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::scattered_pairs)
                .sum(),
        }
    }

    /// Returns total non-adjacent duplicates absorbed by [`LocalDedupFront`]
    /// across all distinct streams before SWWC scatter.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_hits(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.hits)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_hits)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_hits)
                .sum(),
        }
    }

    /// Returns total pairs that bypassed [`LocalDedupFront`] hashing and probing
    /// across all distinct streams.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_probes_skipped(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.probes_skipped)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_probes_skipped)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_probes_skipped)
                .sum(),
        }
    }

    /// Returns total direct-mapped slot evictions across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn total_dedup_front_evictions(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum::<usize>()
                .saturating_add(
                    dict_streams
                        .iter()
                        .map(|ds| ds.dedup_front.evictions)
                        .sum::<usize>(),
                ),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum(),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_evictions)
                .sum(),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_evictions)
                .sum(),
        }
    }

    /// Returns the maximum resident entry count across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_dedup_front_len(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .chain(dict_streams.iter().map(|ds| ds.dedup_front.occupied))
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_len)
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the maximum resident pair capacity across all [`LocalDedupFront`]
    /// instances in this aggregator.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_dedup_front_capacity(&self) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .chain(dict_streams.iter().map(|ds| ds.dedup_front.slots.len()))
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedInt64 { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::GroupedDict { streams, .. } => streams
                .iter()
                .map(TypedDictDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
            DistinctStreamSet::Grouped { streams, .. } => streams
                .iter()
                .map(TypedDistinctStream::dedup_front_capacity)
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the number of prepared [`DictOwnerRuns`] currently admitted on
    /// this worker for distinct column `d_idx` (tests only).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn owner_run_count(&self, d_idx: usize) -> usize {
        match &self.stream_set {
            DistinctStreamSet::Global { dict_streams, .. } => {
                dict_streams.get(d_idx).map_or(0, |s| s.owner_runs.len())
            }
            _ => 0,
        }
    }

    /// Returns `true` when this aggregator uses the zero-overhead global `()`
    /// distinct stream set.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn is_global_stream(&self) -> bool {
        matches!(self.stream_set, DistinctStreamSet::Global { .. })
    }

    /// Returns the immutable [`FusedDistinctSpec`] owned by this aggregator.
    #[inline]
    #[must_use]
    pub(crate) fn spec(&self) -> &FusedDistinctSpec {
        &self.spec
    }

    /// Returns `true` when this aggregator computes an unfiltered-eligible
    /// global single-column `COUNT(DISTINCT bytes)` with no ordinary riders,
    /// allowing [`Self::ingest_global_full_dict`] to read dictionary value sets
    /// directly without decoding per-row codes when every entry is referenced.
    #[inline]
    #[must_use]
    pub(crate) fn is_global_single_bytes_distinct(&self) -> Option<usize> {
        if self.spec.is_global()
            && self.spec.riders.is_empty()
            && self.spec.distincts.len() == 1
            && self.spec.distincts[0].val_kind == DistinctValKind::Bytes
        {
            Some(self.spec.distincts[0].col_idx)
        } else {
            None
        }
    }

    /// Ingests an entire unmasked, non-null dictionary value set for a global
    /// `COUNT(DISTINCT bytes)` span whose layout guarantees every dictionary
    /// entry `0..dict.flat().len()` is referenced by at least one row in
    /// `num_rows`.
    ///
    /// Skips per-row code decoding completely, reuses cached
    /// [`RetainedFlatDict::entry_hashes`] when available, and skips any
    /// dictionary entries already emitted for the exact same [`FlatDict`]
    /// identity.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    ///
    /// # Panics
    ///
    /// Panics if `dict.flat().len()` exceeds `u32::MAX`.
    pub(crate) fn ingest_global_full_dict(
        &mut self,
        d_idx: usize,
        dict: &RetainedFlatDict,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }
        if self.distinct_dict_caches[d_idx].is_full_dict_emitted(dict) {
            #[cfg(test)]
            {
                self.distinct_dict_caches[d_idx].dedup_skips = self.distinct_dict_caches[d_idx]
                    .dedup_skips
                    .saturating_add(num_rows);
            }
        } else {
            let initial_bytes = self.allocated_bytes();
            let DistinctStreamSet::Global {
                streams,
                dict_streams,
                ..
            } = &mut self.stream_set
            else {
                return Err(DataFusionError::Internal(
                    "ingest_global_full_dict requires Global stream set".to_owned(),
                ));
            };
            if !matches!(streams.get(d_idx), Some(TypedDistinctStream::Bytes(_))) {
                return Err(DataFusionError::Internal(format!(
                    "ingest_global_full_dict requires Bytes stream at index {d_idx}"
                )));
            }
            let dict_stream = &mut dict_streams[d_idx];
            dict_stream.admitted = true;
            let dict_cache = &mut self.distinct_dict_caches[d_idx];
            let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);
            let dict_id = self.dict_registry.register_flat(dict, &mut budget)?;
            let flat = dict.flat();
            let flat_len = flat.len();
            if let Some(run) = self
                .owner_run_cache
                .as_ref()
                .and_then(|c| c.get_or_build_flat(dict))
            {
                dict_stream.try_push_owner_run(dict_id, run, &mut budget)?;
                self.full_dict_owner_run_hits = self.full_dict_owner_run_hits.saturating_add(1);
                dict_cache.mark_full_dict_emitted(dict);
                #[cfg(test)]
                {
                    dict_cache.dedup_skips = dict_cache
                        .dedup_skips
                        .saturating_add(num_rows.saturating_sub(flat_len));
                }
            } else {
                let entry_hashes = dict.entry_hashes();
                let has_nulls = dict.has_nulls();
                let mut stage =
                    GlobalDictSwwcStage::from_stream(dict_stream.prepare_stage(&mut budget)?);
                let mut batch_hashes = 0usize;
                for idx in 0..flat_len {
                    if dict_cache.is_bitmap_code_seen(dict, idx) {
                        continue;
                    }
                    let code = u32::try_from(idx).expect("flat dict entry index fits in u32");
                    if has_nulls && !dict.is_valid(code) {
                        continue;
                    }
                    let val_hash = if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied())
                    {
                        h
                    } else {
                        let bytes = flat.get_bytes(code).ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "dictionary code {code} out of bounds for flat dict len={flat_len}"
                            ))
                        })?;
                        batch_hashes = batch_hashes.saturating_add(1);
                        self.hasher.hash_bytes(bytes)
                    };
                    let entry = GlobalDictEntry {
                        val_hash,
                        code_ref: DictCodeRef::new(dict_id, code),
                    };
                    stage.try_push(entry, &self.dict_registry, dict_stream, &mut budget)?;
                }
                self.hashes_computed = self.hashes_computed.saturating_add(batch_hashes);
                stage.try_flush(dict_stream, &mut budget)?;
                dict_cache.mark_full_dict_emitted(dict);
                #[cfg(test)]
                {
                    dict_cache.dedup_skips = dict_cache
                        .dedup_skips
                        .saturating_add(num_rows.saturating_sub(flat_len));
                }
            }
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Ingests all non-null dictionary entries from a shared
    /// [`Arc<CachedDecodedVarBinView>`] value set for an unfiltered global
    /// `COUNT(DISTINCT bytes)` slice, keeping the immutable handle alive in
    /// [`Self::dict_registry`] and scattering compact 16-byte
    /// `(val_hash, dict_id, code)` entries with zero [`ByteArena`] copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    ///
    /// # Panics
    ///
    /// Panics if `cached.len()` exceeds `u32::MAX`.
    pub(crate) fn ingest_global_full_cached_varbinview(
        &mut self,
        d_idx: usize,
        cached: &Arc<CachedDecodedVarBinView>,
        validity: &vortex::mask::Mask,
        entry_hashes: Option<&[u64]>,
        precomputed_hashes: usize,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }
        let len = cached.len();
        if len > 0 && !matches!(validity, vortex::mask::Mask::AllFalse(_)) {
            if self.distinct_dict_caches[d_idx].is_full_dict_emitted_vbv(cached) {
                if precomputed_hashes > 0 {
                    self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
                }
                #[cfg(test)]
                {
                    self.distinct_dict_caches[d_idx].dedup_skips = self.distinct_dict_caches[d_idx]
                        .dedup_skips
                        .saturating_add(num_rows);
                }
            } else {
                let initial_bytes = self.allocated_bytes();
                let DistinctStreamSet::Global {
                    streams,
                    dict_streams,
                    ..
                } = &mut self.stream_set
                else {
                    return Err(DataFusionError::Internal(
                        "ingest_global_full_cached_varbinview requires Global stream set"
                            .to_owned(),
                    ));
                };
                if !matches!(streams.get(d_idx), Some(TypedDistinctStream::Bytes(_))) {
                    return Err(DataFusionError::Internal(format!(
                        "ingest_global_full_cached_varbinview requires Bytes stream at index {d_idx}"
                    )));
                }
                let dict_stream = &mut dict_streams[d_idx];
                dict_stream.admitted = true;
                let dict_cache = &mut self.distinct_dict_caches[d_idx];
                let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);
                let dict_id = self
                    .dict_registry
                    .register_cached_vbv(cached, &mut budget)?;
                if let Some(run) = self
                    .owner_run_cache
                    .as_ref()
                    .and_then(|c| c.get_or_build_varbinview(cached, validity, entry_hashes))
                {
                    dict_stream.try_push_owner_run(dict_id, run, &mut budget)?;
                    self.full_dict_owner_run_hits = self.full_dict_owner_run_hits.saturating_add(1);
                    self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
                    dict_cache.mark_full_dict_emitted_vbv(cached);
                    #[cfg(test)]
                    {
                        dict_cache.dedup_skips = dict_cache
                            .dedup_skips
                            .saturating_add(num_rows.saturating_sub(len));
                    }
                } else {
                    let mut stage =
                        GlobalDictSwwcStage::from_stream(dict_stream.prepare_stage(&mut budget)?);
                    let all_valid = matches!(validity, vortex::mask::Mask::AllTrue(_));
                    let mut batch_hashes = 0usize;
                    for idx in 0..len {
                        if (!all_valid && !validity.value(idx))
                            || dict_cache.is_bitmap_code_seen_vbv(cached, idx)
                        {
                            continue;
                        }
                        let val_hash =
                            if let Some(h) = entry_hashes.and_then(|hs| hs.get(idx).copied()) {
                                h
                            } else {
                                batch_hashes = batch_hashes.saturating_add(1);
                                self.hasher.hash_bytes(cached.bytes_at(idx))
                            };
                        let code =
                            u32::try_from(idx).expect("varbinview dict entry index fits in u32");
                        let entry = GlobalDictEntry {
                            val_hash,
                            code_ref: DictCodeRef::new(dict_id, code),
                        };
                        stage.try_push(entry, &self.dict_registry, dict_stream, &mut budget)?;
                    }
                    self.hashes_computed = self
                        .hashes_computed
                        .saturating_add(precomputed_hashes.saturating_add(batch_hashes));
                    stage.try_flush(dict_stream, &mut budget)?;
                    dict_cache.mark_full_dict_emitted_vbv(cached);
                    #[cfg(test)]
                    {
                        dict_cache.dedup_skips = dict_cache
                            .dedup_skips
                            .saturating_add(num_rows.saturating_sub(len));
                    }
                }
            }
        } else if precomputed_hashes > 0 {
            self.hashes_computed = self.hashes_computed.saturating_add(precomputed_hashes);
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Ingests all non-null dictionary entries from a decoded
    /// [`vortex::array::arrays::VarBinViewArray`] value set for an unfiltered
    /// global `COUNT(DISTINCT bytes)` slice by wrapping it in an uncached
    /// [`CachedDecodedVarBinView`] and delegating to
    /// [`Self::ingest_global_full_cached_varbinview`] with zero [`ByteArena`]
    /// copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM or
    /// [`DataFusionError::Internal`] if called on a non-global or non-bytes
    /// distinct stream.
    #[cfg(test)]
    pub(crate) fn ingest_global_full_varbinview(
        &mut self,
        d_idx: usize,
        values: &vortex::array::arrays::VarBinViewArray,
        validity: &vortex::mask::Mask,
        entry_hashes: Option<&[u64]>,
        precomputed_hashes: usize,
        num_rows: usize,
    ) -> DataFusionResult<()> {
        let cached = Arc::new(CachedDecodedVarBinView::new_uncached(values.clone()));
        self.ingest_global_full_cached_varbinview(
            d_idx,
            &cached,
            validity,
            entry_hashes,
            precomputed_hashes,
            num_rows,
        )
    }

    /// Records `num_rows` consumed rows from a full-dictionary slice whose
    /// dictionary value table is empty (all-`NULL` codes) without allocating
    /// any distinct stream state.
    #[inline]
    pub(crate) fn record_empty_global_rows(&mut self, num_rows: usize) {
        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }
    }

    /// Returns total repeated dictionary-code lookups served in `O(1)` via
    /// generation-based [`DictCodeCache`] across group and distinct columns.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn dict_code_dedup_skips(&self) -> usize {
        self.group_dict_cache
            .dedup_skips
            .saturating_add(self.dict_group_cache.dedup_skips)
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(|c| c.dedup_skips)
                    .sum(),
            )
    }

    /// Returns `true` when every distinct stream's consecutive-run register
    /// (`last`) is `None`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn all_stream_lasts_none(&self) -> bool {
        match &self.stream_set {
            DistinctStreamSet::Global { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
            DistinctStreamSet::GroupedInt64 { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
            DistinctStreamSet::GroupedDict { streams, .. } => {
                streams.iter().all(TypedDictDistinctStream::last_is_none)
            }
            DistinctStreamSet::Grouped { streams, .. } => {
                streams.iter().all(TypedDistinctStream::last_is_none)
            }
        }
    }

    /// Estimates heap bytes currently held by this aggregator's ingest state
    /// and reusable scratch buffers.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        let dict_cache_bytes: usize = self
            .group_dict_cache
            .allocated_bytes()
            .saturating_add(self.dict_group_cache.allocated_bytes())
            .saturating_add(self.composite_group_caches[0].allocated_bytes())
            .saturating_add(self.composite_group_caches[1].allocated_bytes())
            .saturating_add(
                self.distinct_dict_caches
                    .iter()
                    .map(DictCodeCache::allocated_bytes)
                    .sum(),
            );
        let scratch_bytes = self
            .row_keys_scratch
            .capacity()
            .saturating_mul(size_of::<FusedGroupKey>())
            .saturating_add(
                self.row_dict_keys_scratch
                    .capacity()
                    .saturating_mul(size_of::<DictCodeRef>()),
            )
            .saturating_add(
                self.row_i64_keys_scratch
                    .capacity()
                    .saturating_mul(size_of::<Int64GroupKey>()),
            )
            .saturating_add(
                self.row_hashes_scratch
                    .capacity()
                    .saturating_mul(size_of::<u64>()),
            )
            .saturating_add(
                self.row_slots_scratch
                    .capacity()
                    .saturating_mul(size_of::<usize>()),
            )
            .saturating_add(self.row_any_distinct_scratch.capacity());
        self.arena
            .allocated_bytes()
            .saturating_add(self.dict_registry.allocated_bytes())
            .saturating_add(self.stream_set.allocated_bytes())
            .saturating_add(
                self.compact
                    .capacity()
                    .saturating_mul(size_of::<TypedDictDistinctStream>()),
            )
            .saturating_add(
                self.compact
                    .iter()
                    .map(TypedDictDistinctStream::allocated_bytes)
                    .sum::<usize>(),
            )
            .saturating_add(dict_cache_bytes)
            .saturating_add(self.str_interner.allocated_bytes())
            .saturating_add(scratch_bytes)
    }

    /// Size the handoff after all mixed workers have chosen their final layout.
    ///
    /// # Errors
    /// Rejects insufficient directory space before taking any worker's runs.
    pub(super) fn compact_directory(
        workers: &[Self],
        charge: &mut TrackedReservation,
    ) -> DataFusionResult<Vec<Vec<TypedDictDistinctStream>>> {
        schedule_vec(
            charge,
            workers.iter().filter(|w| !w.compact.is_empty()).count(),
        )
    }

    /// Upgrades a [`DistinctStreamSet::GroupedDict`] worker into
    /// [`DistinctStreamSet::Grouped`] when a non-dictionary string batch
    /// arrives or when combining mixed dictionary and non-dictionary workers.
    ///
    /// Empty streams defer their directories until the first tile.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if interning retained
    /// dictionary group keys into [`Self::arena`] exceeds the query pool.
    pub(super) fn ensure_arena_grouped(&mut self) -> DataFusionResult<()> {
        let DistinctStreamSet::GroupedDict { groups, streams } = &self.stream_set else {
            return Ok(());
        };
        let retain = !groups.is_empty() || streams.iter().any(|stream| !stream.is_empty());
        let directory = if retain {
            streams
                .capacity()
                .saturating_mul(size_of::<TypedDictDistinctStream>())
        } else {
            0
        };
        self.dict_group_cache = DictGroupCodeCache::default();
        self.row_dict_keys_scratch = Vec::new();
        let initial_bytes = self.allocated_bytes().saturating_add(directory);
        self.ingest_reservation.try_grow_to(initial_bytes)?;
        self.partition_plan = self.arena_plan;
        let placeholder_streams = self
            .spec
            .distincts
            .iter()
            .map(|d| TypedDistinctStream::new(d.val_kind, self.partition_plan, false))
            .collect();
        let old_set = std::mem::replace(
            &mut self.stream_set,
            DistinctStreamSet::Grouped {
                groups: WorkerGroupTable::new(&self.rider_kinds),
                streams: placeholder_streams,
            },
        );
        let DistinctStreamSet::GroupedDict {
            groups: old_groups,
            streams: old_streams,
        } = old_set
        else {
            unreachable!();
        };
        let DistinctStreamSet::Grouped {
            groups: new_groups, ..
        } = &mut self.stream_set
        else {
            unreachable!();
        };

        if !retain {
            return Ok(());
        }
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);

        let mut hash_scratch = DictComparisonScratch::new();
        let mut intern_ref = |r: DictCodeRef,
                              arena: &mut ByteArena,
                              dicts: &DictRegistry,
                              hasher: &LocalByteHasher,
                              budget: &mut IngestBudget<'_>|
         -> DataFusionResult<(FusedGroupKey, u64)> {
            if r.is_null() {
                return Ok((FusedGroupKey::Str(None), NULL_KEY_HASH));
            }
            let bytes = dicts.get_bytes(r);
            let h = dicts.try_hash_ref(r, hasher, &mut hash_scratch)?;
            let s = self
                .str_interner
                .try_intern_hashed(bytes, h, arena, budget)?;
            Ok((FusedGroupKey::Str(Some(s)), h))
        };

        for (slot, (&gk, &gh)) in old_groups
            .keys
            .iter()
            .zip(old_groups.hashes.iter())
            .enumerate()
        {
            let (fgk, _) = intern_ref(
                gk,
                &mut self.arena,
                &self.dict_registry,
                &self.hasher,
                &mut budget,
            )?;
            let new_slot = new_groups.try_probe_or_insert(fgk, gh, &self.arena, &mut budget)?;
            for (dst_col, src_col) in new_groups
                .rider_cols
                .iter_mut()
                .zip(old_groups.rider_cols.iter())
            {
                let st = src_col.to_rider_state(slot);
                dst_col.merge_from_state(new_slot, &st);
            }
        }
        let group_bytes = old_groups.allocated_bytes();
        drop(old_groups);
        budget.release_transient(group_bytes);

        self.compact = old_streams;
        for stream in &mut self.compact {
            stream.release_dedup_front();
        }
        let current = self.allocated_bytes();
        self.ingest_reservation.sync_exact(current)?;
        Ok(())
    }

    /// Pre-admits reusable per-tile scratch buffer growth BEFORE `Vec::reserve`
    /// while retaining already-charged headroom across tiles.
    ///
    /// Dynamic state growth (distinct block rolls, dictionary code tables,
    /// arena byte copies, interner tables, dedup fronts, and group/presence
    /// table inserts) is strictly pre-admitted right before each actual
    /// capacity increase via [`IngestBudget`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// cannot admit the scratch buffer growth for this tile.
    fn reserve_tile_scratch(&mut self, num_rows: usize) -> DataFusionResult<()> {
        let extra_scratch = match &self.stream_set {
            DistinctStreamSet::Global { .. } => 0usize,
            DistinctStreamSet::GroupedInt64 { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_i64_keys_scratch.capacity())
                    .saturating_mul(size_of::<Int64GroupKey>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() && self.spec.group_width() < 2 {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
            DistinctStreamSet::GroupedDict { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_dict_keys_scratch.capacity())
                    .saturating_mul(size_of::<DictCodeRef>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() && self.spec.group_width() < 2 {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
            DistinctStreamSet::Grouped { .. } => {
                let extra_keys = num_rows
                    .saturating_sub(self.row_keys_scratch.capacity())
                    .saturating_mul(size_of::<FusedGroupKey>());
                let extra_hashes = num_rows
                    .saturating_sub(self.row_hashes_scratch.capacity())
                    .saturating_mul(size_of::<u64>());
                let extra_slots = if self.spec.riders.is_empty() && self.spec.group_width() < 2 {
                    0
                } else {
                    num_rows
                        .saturating_sub(self.row_slots_scratch.capacity())
                        .saturating_mul(size_of::<usize>())
                };
                let extra_mask = if self.spec.riders.is_empty() && self.spec.distincts.len() > 1 {
                    num_rows.saturating_sub(self.row_any_distinct_scratch.capacity())
                } else {
                    0
                };
                extra_keys
                    .saturating_add(extra_hashes)
                    .saturating_add(extra_slots)
                    .saturating_add(extra_mask)
            }
        };
        let needed = self.allocated_bytes().saturating_add(extra_scratch);
        self.ingest_reservation.try_grow_to(needed)
    }

    /// Ingests all rows of `batch` into the fused distinct and rider states.
    ///
    /// Every row updates every ordinary rider and registers its group key even
    /// if the distinct key is repeated or `NULL`. Non-null distinct keys are
    /// routed to their isolated distinct streams.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Execution`] for
    /// unsupported column types.
    #[cfg(test)]
    pub(crate) fn ingest_batch(&mut self, batch: &RecordBatch) -> DataFusionResult<()> {
        self.ingest_batch_with_cancel(batch, None)
    }

    /// Ingests an Arrow [`RecordBatch`] in bounded `<= 4,096`-row slices,
    /// polling `cancel` between slices so large Arrow batches abort promptly
    /// on cancellation or sibling error.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] on cancellation or unsupported
    /// column types, or [`DataFusionError::ResourcesExhausted`] if memory
    /// reservation exceeds the query pool.
    pub(crate) fn ingest_batch_with_cancel(
        &mut self,
        batch: &RecordBatch,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        const STACK_COLS: usize = 16;
        const ARROW_TILE_ROWS: usize = 4_096;
        let total_rows = batch.num_rows();
        if total_rows == 0 {
            return Ok(());
        }
        let num_cols = batch.num_columns();
        let mut row_offset = 0usize;
        while row_offset < total_rows {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let tile_rows = (total_rows - row_offset).min(ARROW_TILE_ROWS);
            if num_cols <= STACK_COLS {
                let mut stack_cols: [Option<TileColumn<'_>>; STACK_COLS] =
                    [const { None }; STACK_COLS];
                for (i, slot) in stack_cols.iter_mut().take(num_cols).enumerate() {
                    *slot = Some(TileColumn::Arrow {
                        array: batch.column(i).as_ref(),
                        offset: row_offset,
                        mask_offset: 0,
                        ancestor_mask: None,
                    });
                }
                self.ingest_tile(tile_rows, &stack_cols[..num_cols])?;
            } else {
                let cols: Vec<Option<TileColumn<'_>>> = (0..num_cols)
                    .map(|i| {
                        Some(TileColumn::Arrow {
                            array: batch.column(i).as_ref(),
                            offset: row_offset,
                            mask_offset: 0,
                            ancestor_mask: None,
                        })
                    })
                    .collect();
                self.ingest_tile(tile_rows, &cols)?;
            }
            row_offset += tile_rows;
        }
        Ok(())
    }

    /// Ingests `num_rows` aligned rows from `cols` (indexed by raw scan schema
    /// column index) into the fused distinct and rider states.
    ///
    /// Pre-admits growth before allocating while retaining charged headroom
    /// across tiles, folds ordinary riders immediately into worker-local state
    /// without per-row rider-stream writes, and applies generation-based
    /// dictionary-code deduplication/caching before string byte resolution.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Execution`] /
    /// [`DataFusionError::Internal`] on column mismatch or unsupported type.
    pub(crate) fn ingest_tile(
        &mut self,
        num_rows: usize,
        cols: &[Option<TileColumn<'_>>],
    ) -> DataFusionResult<()> {
        if num_rows == 0 {
            return Ok(());
        }

        if matches!(self.stream_set, DistinctStreamSet::GroupedDict { .. })
            && self.spec.group_width() == 1
        {
            let Some(&(g_idx, _)) = self.spec.group_cols.first() else {
                return Err(DataFusionError::Internal(
                    "grouped distinct stream set missing group_cols".to_owned(),
                ));
            };
            let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                DataFusionError::Internal(format!(
                    "missing group column {g_idx} in fused distinct tile"
                ))
            })?;
            let is_dict_group = matches!(
                g_col,
                TileColumn::DictFlatU32 { .. }
                    | TileColumn::DictFlatU16 { .. }
                    | TileColumn::DictFlatU8 { .. }
                    | TileColumn::DictVarBinViewU32 { .. }
                    | TileColumn::DictVarBinViewU16 { .. }
                    | TileColumn::DictVarBinViewU8 { .. }
            );
            if !is_dict_group {
                self.ensure_arena_grouped()?;
            }
        }

        // Pre-admit scratch growth BEFORE allocating, allocate scratch first,
        // and THEN anchor `IngestBudget` on the post-scratch allocation so
        // dynamic growth is always accounted cumulatively on top of live scratch.
        self.reserve_tile_scratch(num_rows)?;
        match &self.stream_set {
            DistinctStreamSet::Global { .. } => {}
            DistinctStreamSet::GroupedInt64 { .. } => {
                self.row_i64_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_i64_keys_scratch.capacity() < num_rows {
                    self.row_i64_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() || self.spec.group_width() == 2 {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
            DistinctStreamSet::GroupedDict { .. } => {
                self.row_dict_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_dict_keys_scratch.capacity() < num_rows {
                    self.row_dict_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() || self.spec.group_width() == 2 {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
            DistinctStreamSet::Grouped { .. } => {
                self.row_keys_scratch.clear();
                self.row_hashes_scratch.clear();
                if self.row_keys_scratch.capacity() < num_rows {
                    self.row_keys_scratch.reserve_exact(num_rows);
                }
                if self.row_hashes_scratch.capacity() < num_rows {
                    self.row_hashes_scratch.reserve_exact(num_rows);
                }
                if !self.spec.riders.is_empty() || self.spec.group_width() == 2 {
                    self.row_slots_scratch.clear();
                    if self.row_slots_scratch.capacity() < num_rows {
                        self.row_slots_scratch.reserve_exact(num_rows);
                    }
                } else if self.spec.distincts.len() > 1 {
                    self.row_any_distinct_scratch.clear();
                    if self.row_any_distinct_scratch.capacity() < num_rows {
                        self.row_any_distinct_scratch.reserve_exact(num_rows);
                    }
                }
            }
        }
        let initial_bytes = self.allocated_bytes();
        let mut budget = IngestBudget::new(&mut self.ingest_reservation, initial_bytes);

        match &mut self.stream_set {
            DistinctStreamSet::Global {
                riders, streams, ..
            } => {
                // 1. Fold ordinary riders in columnar per-rider loops without
                //    per-row RiderKind/RiderState enum dispatch.
                if !riders.is_empty() {
                    for (ri, rider_spec) in self.spec.riders.iter().enumerate() {
                        fold_global_rider_tile(&mut riders[ri], rider_spec, cols, num_rows)?;
                    }
                }

                // 2. Push non-NULL distinct values into isolated `()` streams.
                for (d_idx, d_spec) in self.spec.distincts.iter().enumerate() {
                    let col = cols
                        .get(d_spec.col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {} in fused distinct tile",
                                d_spec.col_idx
                            ))
                        })?;
                    match &mut streams[d_idx] {
                        TypedDistinctStream::I32(stream) => {
                            let mut stage =
                                DistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget)?);
                            let mut tile_hashes = 0usize;
                            if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                                let mut prev: Option<i32> = None;
                                for &val in vals {
                                    if prev == Some(val) {
                                        continue;
                                    }
                                    prev = Some(val);
                                    let vh = mix_u64(u64::from(val.cast_unsigned()));
                                    tile_hashes = tile_hashes.saturating_add(1);
                                    stage.try_push(
                                        ((), 0),
                                        (val, vh),
                                        &self.arena,
                                        stream,
                                        &mut budget,
                                    )?;
                                }
                            } else {
                                let mut prev: Option<i32> = None;
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_i32(r)? {
                                        if prev == Some(val) {
                                            continue;
                                        }
                                        prev = Some(val);
                                        let vh = mix_u64(u64::from(val.cast_unsigned()));
                                        tile_hashes = tile_hashes.saturating_add(1);
                                        stage.try_push(
                                            ((), 0),
                                            (val, vh),
                                            &self.arena,
                                            stream,
                                            &mut budget,
                                        )?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::I64(stream) => {
                            let mut stage =
                                DistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget)?);
                            let mut prev: Option<i64> = None;
                            let mut tile_hashes = 0usize;
                            let mut push_val = |val: i64| -> DataFusionResult<()> {
                                if prev == Some(val) {
                                    return Ok(());
                                }
                                prev = Some(val);
                                let vh = mix_u64(val.cast_unsigned());
                                tile_hashes = tile_hashes.saturating_add(1);
                                stage.try_push(((), 0), (val, vh), &self.arena, stream, &mut budget)
                            };
                            if let Some(vals) = col.as_contiguous_i64_slice(num_rows) {
                                for &val in vals {
                                    push_val(val)?;
                                }
                            } else if let Some(vals) = col.as_contiguous_i32_slice(num_rows) {
                                for &val in vals {
                                    push_val(i64::from(val))?;
                                }
                            } else {
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_i64(r)? {
                                        push_val(val)?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::U64(stream) => {
                            let mut stage =
                                DistinctSwwcStage::from_stream(stream.prepare_stage(&mut budget)?);
                            let mut prev: Option<u64> = None;
                            let mut tile_hashes = 0usize;
                            if let Some(vals) = col.as_contiguous_u64_slice(num_rows) {
                                for &val in vals {
                                    if prev == Some(val) {
                                        continue;
                                    }
                                    prev = Some(val);
                                    let vh = mix_u64(val);
                                    tile_hashes = tile_hashes.saturating_add(1);
                                    stage.try_push(
                                        ((), 0),
                                        (val, vh),
                                        &self.arena,
                                        stream,
                                        &mut budget,
                                    )?;
                                }
                            } else {
                                for r in 0..num_rows {
                                    if let Some(val) = col.extract_u64(r)? {
                                        if prev == Some(val) {
                                            continue;
                                        }
                                        prev = Some(val);
                                        let vh = mix_u64(val);
                                        tile_hashes = tile_hashes.saturating_add(1);
                                        stage.try_push(
                                            ((), 0),
                                            (val, vh),
                                            &self.arena,
                                            stream,
                                            &mut budget,
                                        )?;
                                    }
                                }
                            }
                            self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                            stage.try_flush(stream, &mut budget)?;
                        }
                        TypedDistinctStream::Bytes(stream) => {
                            let dict_cache = &mut self.distinct_dict_caches[d_idx];
                            let visited_rows = ingest_global_bytes_distinct(
                                col,
                                num_rows,
                                dict_cache,
                                &mut self.str_interner,
                                &mut self.arena,
                                &self.hasher,
                                stream,
                                &mut budget,
                            )?;
                            if visited_rows > 0 {
                                self.row_code_visits =
                                    self.row_code_visits.saturating_add(visited_rows);
                                self.fallback_hits = self.fallback_hits.saturating_add(1);
                            }
                        }
                    }
                }
            }
            DistinctStreamSet::GroupedInt64 { groups, streams } => {
                let Some(&(g_idx, _)) = self.spec.group_cols.first() else {
                    return Err(DataFusionError::Internal(
                        "grouped distinct stream set missing group_cols".to_owned(),
                    ));
                };
                let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing group column {g_idx} in fused distinct tile"
                    ))
                })?;

                if self.spec.riders.is_empty()
                    && self.spec.distincts.len() == 1
                    && !matches!(streams[0], TypedDistinctStream::Bytes(_))
                {
                    let d_col_idx = self.spec.distincts[0].col_idx;
                    let d_col = cols
                        .get(d_col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {d_col_idx} in fused distinct tile"
                            ))
                        })?;
                    let tile_hashes = ingest_int64_key_single_prim_distinct(
                        g_col,
                        d_col,
                        num_rows,
                        groups,
                        &mut streams[0],
                        &self.arena,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(tile_hashes);
                } else {
                    let group_hashes = extract_tile_i64_group_keys(
                        g_col,
                        num_rows,
                        &mut self.row_i64_keys_scratch,
                        &mut self.row_hashes_scratch,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(group_hashes);

                    let slots_prepopulated = if self.spec.riders.is_empty() {
                        false
                    } else {
                        groups.resolve_int64_slots_batch(
                            &self.row_i64_keys_scratch,
                            &self.row_hashes_scratch,
                            num_rows,
                            &mut self.row_slots_scratch,
                            &self.arena,
                            &mut budget,
                        )?;
                        true
                    };

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_i64_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        slots_prepopulated,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                }
            }
            DistinctStreamSet::GroupedDict { groups, streams } => {
                if self.spec.group_width() == 2 {
                    let mut extract_state = CompositeExtractState {
                        caches: &mut self.composite_group_caches,
                        registry: &mut self.dict_registry,
                        composite_dict_id: &mut self.composite_dict_id,
                        owned_bytes_dict_id: &mut self.owned_bytes_dict_id,
                        groups,
                        cmp_scratch: &mut self.cmp_scratch,
                        keys: &mut self.row_dict_keys_scratch,
                        hashes: &mut self.row_hashes_scratch,
                        slots: &mut self.row_slots_scratch,
                        #[cfg(test)]
                        forced_composite_hash: self.forced_composite_hash,
                        #[cfg(test)]
                        front_coded_rows: &mut self.composite_front_coded_rows,
                        #[cfg(test)]
                        forced_hash_hits: &mut self.forced_composite_hash_hits,
                    };
                    let (dict_rows, fallback_rows) = extract_composite_group_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &mut extract_state,
                        &self.hasher,
                        &mut budget,
                    )?;
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        self.composite_rows = self.composite_rows.saturating_add(num_rows);
                        self.composite_dictionary_rows =
                            self.composite_dictionary_rows.saturating_add(dict_rows);
                        self.composite_fallback_rows =
                            self.composite_fallback_rows.saturating_add(fallback_rows);
                    }
                    let _ = (dict_rows, fallback_rows);
                    let val_hashes = ingest_dict_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_dict_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        true,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.dict_registry,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else {
                    let Some(&(g_idx, _)) = self.spec.group_cols.first() else {
                        return Err(DataFusionError::Internal(
                            "grouped distinct stream set missing group_cols".to_owned(),
                        ));
                    };
                    let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                        DataFusionError::Internal(format!(
                            "missing group column {g_idx} in fused distinct tile"
                        ))
                    })?;

                    if self.spec.riders.is_empty()
                        && self.spec.distincts.len() == 1
                        && !matches!(streams[0], TypedDictDistinctStream::Bytes(_))
                    {
                        let d_col_idx = self.spec.distincts[0].col_idx;
                        let d_col =
                            cols.get(d_col_idx)
                                .and_then(Option::as_ref)
                                .ok_or_else(|| {
                                    DataFusionError::Internal(format!(
                                        "missing distinct column {d_col_idx} in fused distinct tile"
                                    ))
                                })?;
                        let val_hashes = ingest_dict_key_single_prim_distinct(
                            g_col,
                            d_col,
                            num_rows,
                            &mut self.dict_group_cache,
                            &mut self.dict_registry,
                            groups,
                            &mut streams[0],
                            &self.arena,
                            &self.hasher,
                            &mut budget,
                        )?;
                        self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                    } else if !self.spec.riders.is_empty() {
                        extract_tile_dict_ref_keys_with_slots(
                            g_col,
                            num_rows,
                            &mut self.dict_group_cache,
                            &mut self.dict_registry,
                            groups,
                            &self.hasher,
                            &mut self.row_dict_keys_scratch,
                            &mut self.row_hashes_scratch,
                            &mut self.row_slots_scratch,
                            &mut budget,
                        )?;
                        let val_hashes = ingest_dict_grouped_tile_for_keys(
                            &self.spec,
                            cols,
                            num_rows,
                            &self.row_dict_keys_scratch,
                            &self.row_hashes_scratch,
                            &mut self.row_slots_scratch,
                            true,
                            &mut self.row_any_distinct_scratch,
                            groups,
                            streams,
                            &mut self.distinct_dict_caches,
                            &mut self.str_interner,
                            &mut self.arena,
                            &self.dict_registry,
                            &self.hasher,
                            &mut budget,
                        )?;
                        self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                    } else {
                        extract_tile_dict_ref_keys(
                            g_col,
                            num_rows,
                            &mut self.dict_group_cache,
                            &mut self.dict_registry,
                            &self.hasher,
                            &mut self.row_dict_keys_scratch,
                            &mut self.row_hashes_scratch,
                            &mut budget,
                        )?;
                        let val_hashes = ingest_dict_grouped_tile_for_keys(
                            &self.spec,
                            cols,
                            num_rows,
                            &self.row_dict_keys_scratch,
                            &self.row_hashes_scratch,
                            &mut self.row_slots_scratch,
                            false,
                            &mut self.row_any_distinct_scratch,
                            groups,
                            streams,
                            &mut self.distinct_dict_caches,
                            &mut self.str_interner,
                            &mut self.arena,
                            &self.dict_registry,
                            &self.hasher,
                            &mut budget,
                        )?;
                        self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                    }
                }
            }
            DistinctStreamSet::Grouped { groups, streams } => {
                let Some(&(g_idx, _)) = self.spec.group_cols.first() else {
                    return Err(DataFusionError::Internal(
                        "grouped distinct stream set missing group_cols".to_owned(),
                    ));
                };
                let g_col = cols.get(g_idx).and_then(Option::as_ref).ok_or_else(|| {
                    DataFusionError::Internal(format!(
                        "missing group column {g_idx} in fused distinct tile"
                    ))
                })?;

                let is_dict_group = matches!(
                    g_col,
                    TileColumn::DictFlatU32 { .. }
                        | TileColumn::DictFlatU16 { .. }
                        | TileColumn::DictFlatU8 { .. }
                );
                if is_dict_group
                    && self.spec.riders.is_empty()
                    && self.spec.distincts.len() == 1
                    && !matches!(streams[0], TypedDistinctStream::Bytes(_))
                {
                    let d_col_idx = self.spec.distincts[0].col_idx;
                    let d_col = cols
                        .get(d_col_idx)
                        .and_then(Option::as_ref)
                        .ok_or_else(|| {
                            DataFusionError::Internal(format!(
                                "missing distinct column {d_col_idx} in fused distinct tile"
                            ))
                        })?;
                    let val_hashes = ingest_dict_grouped_single_prim_distinct(
                        g_col,
                        d_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        groups,
                        &mut streams[0],
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else if is_dict_group && !self.spec.riders.is_empty() {
                    extract_tile_dict_group_keys_with_slots(
                        g_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        groups,
                        &mut self.arena,
                        &self.hasher,
                        &mut self.row_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        &mut budget,
                    )?;

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        true,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                } else {
                    let group_hashes = extract_tile_group_keys(
                        g_col,
                        num_rows,
                        &mut self.group_dict_cache,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut self.row_keys_scratch,
                        &mut self.row_hashes_scratch,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(group_hashes);

                    let val_hashes = ingest_grouped_tile_for_keys(
                        &self.spec,
                        cols,
                        num_rows,
                        &self.row_keys_scratch,
                        &self.row_hashes_scratch,
                        &mut self.row_slots_scratch,
                        false,
                        &mut self.row_any_distinct_scratch,
                        groups,
                        streams,
                        &mut self.distinct_dict_caches,
                        &mut self.str_interner,
                        &mut self.arena,
                        &self.hasher,
                        &mut budget,
                    )?;
                    self.hashes_computed = self.hashes_computed.saturating_add(val_hashes);
                }
            }
        }

        self.consumed_rows = self.consumed_rows.saturating_add(num_rows);
        if let Some(counter) = &self.diag_rider_rows {
            counter.add(num_rows);
        }

        // Only grow if actual usage exceeded pre-admitted headroom; never shrink per tile.
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Merges a [`PartialDistinctState`] produced by another worker/partition
    /// into `self`, re-deduplicating distinct values across partials and
    /// merging rider states (including `AVG` `(sum, count)` pairs).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds the query pool, or [`DataFusionError::Internal`] on mismatched
    /// partial schemas.
    #[cfg(test)]
    pub(crate) fn merge_partial(&mut self, partial: PartialDistinctState) -> DataFusionResult<()> {
        self.ensure_arena_grouped()?;
        if !partial.groups.is_empty() {
            let group_rider_growth = partial.groups.len().saturating_mul(
                size_of::<FusedGroupKey>().saturating_add(
                    self.spec
                        .riders
                        .len()
                        .saturating_mul(size_of::<RiderState>()),
                ),
            );
            self.ingest_reservation
                .try_grow_to(self.allocated_bytes().saturating_add(group_rider_growth))?;
        }
        for group in partial.groups {
            if group.riders.len() != self.spec.riders.len()
                || group.distinct_values.len() != self.spec.distincts.len()
            {
                return Err(DataFusionError::Internal(
                    "mismatched partial distinct state arity".to_owned(),
                ));
            }
            self.consumed_rows = self.consumed_rows.saturating_add(1);
            let current_alloc = self.allocated_bytes();
            match &mut self.stream_set {
                DistinctStreamSet::Global {
                    riders, streams, ..
                } => {
                    for (dst, src) in riders.iter_mut().zip(group.riders.iter()) {
                        dst.merge_from(src);
                    }
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        match &mut streams[d_idx] {
                            TypedDistinctStream::I32(stream) => {
                                let mut stage = DistinctSwwcStage::new(stream.plan);
                                for v in vals {
                                    let DistinctScalar::I32(i) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected I32 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = i.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, i, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::I64(stream) => {
                                let mut stage = DistinctSwwcStage::new(stream.plan);
                                for v in vals {
                                    let DistinctScalar::I64(i) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected I64 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = i.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, i, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::U64(stream) => {
                                let mut stage = DistinctSwwcStage::new(stream.plan);
                                for v in vals {
                                    let DistinctScalar::U64(u) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected U64 DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let vh = u.hash_val(&self.arena, &self.hasher);
                                    stage.push((), 0, u, vh, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                            TypedDistinctStream::Bytes(stream) => {
                                let mut stage = DistinctSwwcStage::new(stream.plan);
                                for v in vals {
                                    let DistinctScalar::Bytes(b) = v else {
                                        return Err(DataFusionError::Internal(
                                            "expected Bytes DistinctScalar in partial merge"
                                                .to_owned(),
                                        ));
                                    };
                                    let interned = self.arena.push_bytes(&b, &self.hasher)?;
                                    stage.push((), 0, interned, interned.hash, &self.arena, stream);
                                }
                                stage.flush(stream);
                            }
                        }
                    }
                }
                DistinctStreamSet::GroupedInt64 { groups, streams } => {
                    let OwnedGroupKey::Int64(v) = group.key else {
                        return Err(DataFusionError::Internal(
                            "expected Int64 OwnedGroupKey in GroupedInt64 partial merge".to_owned(),
                        ));
                    };
                    let gk = Int64GroupKey(v);
                    let gh = gk.hash_key(&self.arena, &self.hasher);
                    let mut budget = IngestBudget::new(&mut self.ingest_reservation, current_alloc);
                    let slot = groups.try_probe_or_insert(gk, gh, &self.arena, &mut budget)?;
                    groups.merge_partial_riders(slot, &group.riders);
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        push_partial_distinct_vals(
                            &mut streams[d_idx],
                            gk,
                            gh,
                            vals,
                            &mut self.arena,
                            &self.hasher,
                        )?;
                    }
                }
                DistinctStreamSet::GroupedDict { .. } => {
                    unreachable!("ensure_arena_grouped upgrades GroupedDict before merge_partial");
                }
                DistinctStreamSet::Grouped { groups, streams } => {
                    let gk = intern_owned_group_key(&group.key, &mut self.arena, &self.hasher)?;
                    let gh = gk.hash_key(&self.arena, &self.hasher);
                    let mut budget = IngestBudget::new(&mut self.ingest_reservation, current_alloc);
                    let slot = groups.try_probe_or_insert(gk, gh, &self.arena, &mut budget)?;
                    groups.merge_partial_riders(slot, &group.riders);
                    for (d_idx, vals) in group.distinct_values.into_iter().enumerate() {
                        push_partial_distinct_vals(
                            &mut streams[d_idx],
                            gk,
                            gh,
                            vals,
                            &mut self.arena,
                            &self.hasher,
                        )?;
                    }
                }
            }
        }
        let current_bytes = self.allocated_bytes();
        self.ingest_reservation.try_grow_to(current_bytes)?;
        Ok(())
    }

    /// Drops all retained dictionary handles held by per-column
    /// [`DictCodeCache`]s so no uncached [`RetainedDict`] outlives the caller's
    /// scan scratch reservation.
    pub(crate) fn unbind_dict_caches(&mut self) {
        self.group_dict_cache.unbind();
        for c in &mut self.distinct_dict_caches {
            c.unbind();
        }
    }

    /// Releases per-tile scratch buffers and bound dictionary handles, syncing
    /// [`Self::ingest_reservation`] to the exact retained state before merge.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if syncing retained
    /// bytes against the query memory pool fails.
    pub(super) fn release_ingest_scratch(&mut self) -> DataFusionResult<()> {
        self.unbind_dict_caches();
        self.group_dict_cache = DictCodeCache::default();
        self.dict_group_cache = DictGroupCodeCache::default();
        self.distinct_dict_caches.clear();
        self.str_interner = BoundedStringInterner::default();
        self.stream_set.release_dedup_fronts();
        self.row_keys_scratch = Vec::new();
        self.row_dict_keys_scratch = Vec::new();
        self.row_i64_keys_scratch = Vec::new();
        self.row_hashes_scratch = Vec::new();
        self.row_slots_scratch = Vec::new();
        self.row_any_distinct_scratch = Vec::new();
        let retained = self.allocated_bytes();
        self.ingest_reservation.sync_exact(retained)
    }

    /// Runs radix merge across all partitions and produces [`PartialDistinctState`]
    /// for `Partial -> Final` handoff, releasing all reservations on completion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory pool OOM.
    #[cfg(test)]
    pub(crate) fn finish_partial(self) -> DataFusionResult<PartialDistinctState> {
        let spec = self.spec.clone();
        let memory_pool = Arc::clone(&self.memory_pool);
        let output = merge_workers_to_retained(
            spec,
            vec![self],
            AggregateOutputMode::Partial,
            memory_pool,
            1,
            None,
            None,
            #[cfg(test)]
            None,
        )?;
        let out_groups = match output.groups {
            RetainedMergeGroups::Standard(gs) => gs
                .into_iter()
                .map(|g| PartialDistinctGroup {
                    key: own_group_key(g.key, &output.arena),
                    distinct_values: g.distinct_values,
                    riders: g.riders,
                })
                .collect(),
            RetainedMergeGroups::Dict(gs) => gs
                .into_iter()
                .map(|g| PartialDistinctGroup {
                    key: if g.key.is_null() {
                        OwnedGroupKey::Bytes(None)
                    } else {
                        OwnedGroupKey::Bytes(Some(output.dicts.get_bytes(g.key).to_vec()))
                    },
                    distinct_values: g.distinct_values,
                    riders: g.riders,
                })
                .collect(),
        };
        drop(output.arena);
        drop(output.dicts);
        Ok(PartialDistinctState { groups: out_groups })
    }

    /// Runs radix merge across all partitions and emits a finalized SQL
    /// [`RecordBatch`] (`[group_key?, distinct_counts..., rider_finals...]`),
    /// retaining reservations through final batch emission and releasing them
    /// once the batch is constructed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_final(self) -> DataFusionResult<RecordBatch> {
        let (batch, _res) = self.finish_final_top_k_with_reservation(None)?;
        Ok(batch)
    }

    /// Runs radix merge across all partitions and emits a finalized SQL
    /// [`RecordBatch`] paired with its live output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_final_with_reservation(
        self,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        self.finish_final_top_k_with_reservation(None)
    }

    /// Runs radix merge across all partitions with an optional pushed-down
    /// [`DistinctTopKSpec`] and emits at most `limit` winning finalized rows
    /// paired with their live output [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_final_top_k_with_reservation(
        self,
        top_k: Option<DistinctTopKSpec>,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let spec = self.spec.clone();
        let memory_pool = Arc::clone(&self.memory_pool);
        let mode = match spec.output_mode {
            AggregateOutputMode::Partial => AggregateOutputMode::Final,
            other => other,
        };
        let output = merge_workers_to_retained(
            spec.clone(),
            vec![self],
            mode,
            Arc::clone(&memory_pool),
            1,
            None,
            top_k,
            #[cfg(test)]
            None,
        )?;
        let (batch, output_res) = match &output.groups {
            RetainedMergeGroups::Standard(gs) => {
                emit_merged_batch(&spec, mode, &output.arena, gs, &memory_pool, None)?
            }
            RetainedMergeGroups::Dict(gs) => {
                emit_dict_merged_batch(&spec, mode, &output.dicts, gs, &memory_pool, None, None)?
            }
        };
        drop(output);
        Ok((batch, output_res))
    }

    /// Runs radix merge across all partitions and emits a DataFusion-compatible
    /// `Partial` [`RecordBatch`] (`[group_key?, distinct_lists..., rider_partials...]`),
    /// retaining reservations through output batch emission and releasing them
    /// once the batch is constructed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_partial_batch(self) -> DataFusionResult<RecordBatch> {
        let (batch, _res) = self.finish_partial_batch_with_reservation()?;
        Ok(batch)
    }

    /// Runs radix merge across all partitions and emits a DataFusion-compatible
    /// `Partial` [`RecordBatch`] paired with its live output
    /// [`FusedReservation`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on OOM, UTF-8 validation failure, or Arrow
    /// batch construction error.
    #[cfg(test)]
    pub(crate) fn finish_partial_batch_with_reservation(
        self,
    ) -> DataFusionResult<(RecordBatch, FusedReservation)> {
        let spec = self.spec.clone();
        let memory_pool = Arc::clone(&self.memory_pool);
        let output = merge_workers_to_retained(
            spec.clone(),
            vec![self],
            AggregateOutputMode::Partial,
            Arc::clone(&memory_pool),
            1,
            None,
            None,
            #[cfg(test)]
            None,
        )?;
        let (batch, output_res) = match &output.groups {
            RetainedMergeGroups::Standard(gs) => emit_merged_batch(
                &spec,
                AggregateOutputMode::Partial,
                &output.arena,
                gs,
                &memory_pool,
                None,
            )?,
            RetainedMergeGroups::Dict(gs) => emit_dict_merged_batch(
                &spec,
                AggregateOutputMode::Partial,
                &output.dicts,
                gs,
                &memory_pool,
                None,
                None,
            )?,
        };
        drop(output);
        Ok((batch, output_res))
    }
}
