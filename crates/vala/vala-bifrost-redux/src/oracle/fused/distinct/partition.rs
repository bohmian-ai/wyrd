#[cfg(test)]
use super::AtomicUsize;
use super::{
    Arc, ArenaStr, ByteArena, CancellationToken, DataFusionError, DataFusionResult, DictCodeRef,
    DictDedupScratch, DictDistinctPair, DictDistinctPartitionChunks, DictLocalGroupCounts,
    DictLocalGroupValues, DictMergeTable, DistinctDedupScratch, DistinctPair, DistinctScalar,
    DistinctValue, IngestReservationPool, LocalByteHasher, MemoryPool, MergeGroupKey,
    MergePhaseGrant, MergeTable, OWNER_CHILDREN, OwnerRegionShare, PartitionMergeContext,
    PartitionPlan, SubSplitFilter, TrackedReservation, append_blocks, block_list_bytes,
    dedup_partition_counts, dedup_partition_values, fold_filtered_pairs_into_merge_table,
    fold_partition_into_merge_table,
};

/// Shared immutable context for deduplicating one partition's distinct chunks.
pub(crate) struct DedupContext<'a> {
    /// Shared byte arena backing string/binary keys and distinct values.
    pub(crate) arena: &'a ByteArena,
    /// Fixed-seed byte hasher.
    pub(crate) hasher: &'a LocalByteHasher,
    /// Query-owned DataFusion memory pool.
    pub(crate) memory_pool: &'a Arc<dyn MemoryPool>,
    /// Optional ingest reservation pool drained as chunks are consumed.
    pub(crate) ingest_res: Option<&'a IngestReservationPool>,
    /// Maximum worker threads permitted for parallel owner-region dedup.
    pub(crate) max_dedup_threads: usize,
    /// Optional query cancellation token checked across dedup granules.
    pub(crate) cancel: Option<&'a CancellationToken>,
    /// Runtime hash-partitioning plan shared across ingest and merge.
    pub(crate) partition_plan: PartitionPlan,
    /// Immutable per-owner working-set share derived from the phase's
    /// [`MergePhaseGrant`].
    pub(crate) owner_share: OwnerRegionShare,
    /// Optional live phase-owned [`MergePhaseGrant`] governing working-set
    /// allocations without double-charging `memory_pool`.
    pub(crate) phase_grant: Option<&'a Arc<MergePhaseGrant>>,
    /// Optional per-call test counter recording parallel worker-thread fanout
    /// without process-wide global mutable state.
    #[cfg(test)]
    pub(crate) workers_probe: Option<&'a AtomicUsize>,
}

impl DedupContext<'_> {
    /// The same funded width sizes child tables and schedules their owners.
    pub(super) fn child_workers(&self) -> usize {
        self.max_dedup_threads.clamp(1, OWNER_CHILDREN)
    }
}

/// Partition-scoped chunks of [`DistinctPair<K, V>`] entries handed from
/// ingest to radix merge and deduplication.
pub(crate) enum DistinctPartitionChunks<K: MergeGroupKey> {
    /// 32-bit signed integer distinct pairs.
    I32(Vec<Vec<DistinctPair<K, i32>>>),
    /// 64-bit signed integer distinct pairs.
    I64(Vec<Vec<DistinctPair<K, i64>>>),
    /// 64-bit unsigned integer distinct pairs.
    U64(Vec<Vec<DistinctPair<K, u64>>>),
    /// Arena-backed byte-slice distinct pairs.
    Bytes(Vec<Vec<DistinctPair<K, ArenaStr>>>),
    /// Both source layouts share one dedup table and canonical pair hash.
    Mixed(Box<MixedColumn<K>>),
}

/// A mixed column owns only source descriptors, never a widened pair buffer.
pub(crate) struct MixedColumn<K: MergeGroupKey> {
    /// Arena workers sharing the compact partition prefix.
    pub(super) native: DistinctPartitionChunks<K>,
    /// Compact worker blocks with the same physical value kind.
    pub(super) compact: DictDistinctPartitionChunks,
    /// Resolves a compact key only while the owner consumes it.
    pub(super) resolve: fn(&ByteArena, DictCodeRef, &LocalByteHasher) -> K,
}

/// Borrowed runs scanned together on each bounded refinement.
#[derive(Clone, Copy)]
pub(super) struct PairSource<'a, K: MergeGroupKey, V: DistinctValue> {
    /// Original native blocks.
    pub(super) native: &'a [Vec<DistinctPair<K, V>>],
    /// Optional original compact blocks and key projection.
    pub(super) compact: Option<CompactSource<'a, K, V>>,
}

/// Original compact blocks and their consuming group projection.
type CompactSource<'a, K, V> = (&'a [Vec<DictDistinctPair<V>>], GroupResolver<K>);

/// Projects a dictionary key into the consuming table's key layout.
type GroupResolver<K> = fn(&ByteArena, DictCodeRef, &LocalByteHasher) -> K;

impl<'a, K: MergeGroupKey, V: DistinctValue> PairSource<'a, K, V> {
    /// Native sources require no projection.
    pub(super) fn native(native: &'a [Vec<DistinctPair<K, V>>]) -> Self {
        Self {
            native,
            compact: None,
        }
    }
}

/// One reusable pair table per physical value layout, shared across columns and group leaves.
pub(super) struct DictFoldScratch {
    /// Signed narrow integer pairs.
    pub(super) i32s: PairScratch<DictDedupScratch<i32>>,
    /// Signed wide integer pairs.
    pub(super) i64s: PairScratch<DictDedupScratch<i64>>,
    /// Unsigned wide integer pairs.
    pub(super) u64s: PairScratch<DictDedupScratch<u64>>,
    /// Arena references, never owned scalar strings.
    pub(super) bytes: PairScratch<DictDedupScratch<ArenaStr>>,
    /// Reusable admitted dictionary merge table retained across assigned partitions.
    pub(super) owner_table: Option<(DictMergeTable, TrackedReservation)>,
    /// Reusable local group-count batcher retained across leaves and partitions.
    pub(super) local_counts: Option<(DictLocalGroupCounts, TrackedReservation)>,
    /// Reusable local group-value batcher retained across `Partial` leaves and partitions.
    pub(super) local_values: Option<(DictLocalGroupValues, TrackedReservation)>,
    /// Telemetry preserved across backing release or absorbed from child owners.
    pending_telemetry: super::metrics::OwnerFoldTelemetry,
}

/// One reusable pair table per physical value layout, shared across columns and group leaves.
pub(in crate::oracle::fused) struct GroupFoldScratch<K: MergeGroupKey> {
    /// Signed narrow integer pairs.
    i32s: PairScratch<DistinctDedupScratch<K, i32>>,
    /// Signed wide integer pairs.
    i64s: PairScratch<DistinctDedupScratch<K, i64>>,
    /// Unsigned wide integer pairs.
    u64s: PairScratch<DistinctDedupScratch<K, u64>>,
    /// Arena references, never owned scalar strings.
    bytes: PairScratch<DistinctDedupScratch<K, ArenaStr>>,
    /// Reusable admitted group merge table retained across assigned partitions.
    owner_table: Option<(MergeTable<K>, TrackedReservation)>,
    /// Telemetry preserved across backing release or absorbed from child owners.
    pending_telemetry: super::metrics::OwnerFoldTelemetry,
}

/// Retains the backing charge for exactly as long as its pair table.
pub(super) struct PairScratch<S> {
    /// Space left for one indivisible value alongside reusable storage.
    pub(super) payload: usize,
    /// Largest source column sharing this layout.
    pub(super) expected: usize,
    /// Admitted scratch budget for this layout.
    pub(super) budget: usize,
    /// Allocated on the first leaf that reaches this layout.
    pub(super) storage: Option<(S, TrackedReservation)>,
    /// Number of times an already-allocated table was reused across leaves.
    pub(super) reuses: u64,
    /// Maximum allocated table capacity (bytes) observed for this layout.
    pub(super) peak_capacity: usize,
    /// Telemetry preserved before releasing storage or absorbed from child workers.
    pub(super) archived: super::metrics::OwnerFoldTelemetry,
}

impl<S> PairScratch<S> {
    /// Records a layout's share without allocating before the first fold.
    pub(super) fn new(expected: usize, budget: usize) -> Self {
        Self {
            expected,
            payload: 0,
            budget,
            storage: None,
            reuses: 0,
            peak_capacity: 0,
            archived: super::metrics::OwnerFoldTelemetry::default(),
        }
    }

    /// Absorbs one child worker's completed telemetry delta into this lane.
    pub(super) fn absorb_child_telemetry(&mut self, delta: super::metrics::OwnerFoldTelemetry) {
        self.archived.merge_from(delta);
    }
}

impl<K: MergeGroupKey, V: DistinctValue> PairScratch<DistinctDedupScratch<K, V>> {
    /// Preserves live dedup telemetry in [`Self::archived`] before dropping the
    /// backing table and reservation.
    pub(super) fn release_storage(&mut self) {
        let delta = self.drain_lane_telemetry();
        self.archived.merge_from(delta);
        self.storage = None;
    }

    /// Drains live and archived telemetry deltas for this typed lane without
    /// double-counting across repeated calls.
    fn drain_lane_telemetry(&mut self) -> super::metrics::OwnerFoldTelemetry {
        let mut delta = std::mem::take(&mut self.archived);
        let mut cap = self.peak_capacity;
        if let Some((ref mut dedup, _)) = self.storage {
            let live = dedup.drain_telemetry();
            cap = cap.max(live.scratch_capacity);
            self.peak_capacity = cap;
            delta.merge_from(live);
        }
        delta.scratch_capacity = delta.scratch_capacity.max(cap);
        delta.scratch_reuses = delta
            .scratch_reuses
            .saturating_add(std::mem::take(&mut self.reuses));
        delta
    }
}

impl<V: DistinctValue> PairScratch<DictDedupScratch<V>> {
    /// Drains live and archived telemetry deltas for this dictionary lane
    /// without double-counting across repeated calls.
    fn drain_lane_telemetry(&mut self) -> super::metrics::OwnerFoldTelemetry {
        let mut delta = std::mem::take(&mut self.archived);
        let mut cap = self.peak_capacity;
        if let Some((ref mut dedup, _)) = self.storage {
            let live = dedup.drain_telemetry();
            cap = cap.max(live.scratch_capacity);
            self.peak_capacity = cap;
            delta.merge_from(live);
        }
        delta.scratch_capacity = delta.scratch_capacity.max(cap);
        delta.scratch_reuses = delta
            .scratch_reuses
            .saturating_add(std::mem::take(&mut self.reuses));
        delta
    }
}

/// Combines four simultaneously active lane telemetry deltas into one
/// owner-level [`super::metrics::OwnerFoldTelemetry`], summing scratch
/// capacity across all active lanes before merging with `pending`.
fn combine_owner_lane_telemetry(
    lanes: [super::metrics::OwnerFoldTelemetry; 4],
    pending: super::metrics::OwnerFoldTelemetry,
) -> super::metrics::OwnerFoldTelemetry {
    let mut combined_cap = 0_usize;
    let mut out = super::metrics::OwnerFoldTelemetry::default();
    for lane in lanes {
        combined_cap = combined_cap.saturating_add(lane.scratch_capacity);
        out.scratch_reuses = out.scratch_reuses.saturating_add(lane.scratch_reuses);
        out.dedup_occupancy = out.dedup_occupancy.max(lane.dedup_occupancy);
        out.bounded_insert_failures = out
            .bounded_insert_failures
            .saturating_add(lane.bounded_insert_failures);
        out.subdivision_retries = out
            .subdivision_retries
            .saturating_add(lane.subdivision_retries);
        out.rehashes = out.rehashes.saturating_add(lane.rehashes);
        out.rescattered_pairs = out.rescattered_pairs.saturating_add(lane.rescattered_pairs);
    }
    out.scratch_capacity = combined_cap;
    out.merge_from(pending);
    out
}

impl<K: MergeGroupKey> GroupFoldScratch<K> {
    /// Drains this owner's combined telemetry across all active layouts and
    /// preserved root/child deltas without double-counting on subsequent calls.
    pub(in crate::oracle::fused) fn drain_telemetry(
        &mut self,
    ) -> super::metrics::OwnerFoldTelemetry {
        let pending = std::mem::take(&mut self.pending_telemetry);
        let lanes = [
            self.i32s.drain_lane_telemetry(),
            self.i64s.drain_lane_telemetry(),
            self.u64s.drain_lane_telemetry(),
            self.bytes.drain_lane_telemetry(),
        ];
        let mut out = combine_owner_lane_telemetry(lanes, pending);
        out.rescattered_pairs = out
            .rescattered_pairs
            .saturating_add(super::global_dict::drain_thread_merge_rescatter_writes());
        out
    }

    /// Absorbs one parallel child worker's completed telemetry delta during
    /// settlement.
    pub(in crate::oracle::fused) fn merge_child_telemetry(
        &mut self,
        delta: super::metrics::OwnerFoldTelemetry,
    ) {
        self.pending_telemetry.merge_from(delta);
    }

    /// Flushes this owner's accumulated scratch capacity (summed across
    /// simultaneously active lanes), reuses, occupancy, bounded insert
    /// failures, subdivision retries, rehashes, and instrumented pair
    /// rescatter writes into `metrics`.
    pub(crate) fn flush_metrics(&mut self, metrics: &super::DistinctExecutionMetrics) {
        let delta = self.drain_telemetry();
        if delta.is_non_empty() {
            metrics.record_owner_fold(delta);
        }
    }

    /// Preserves root telemetry before returning the root pair buffers and
    /// cached owner merge table so child workers can share this region without
    /// losing root counters.
    pub(in crate::oracle::fused) fn release_tables(&mut self) {
        let root_delta = self.drain_telemetry();
        self.pending_telemetry.merge_from(root_delta);
        self.i32s.storage = None;
        self.i64s.storage = None;
        self.u64s.storage = None;
        self.bytes.storage = None;
        self.owner_table = None;
    }

    /// Takes this worker's reusable admitted [`MergeTable`] when its layout,
    /// minimum capacity (if specified), and byte budget match, or pre-admits
    /// and allocates a fresh table of `init_cap` groups otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting the table
    /// exceeds `ctx.memory_pool` or `ctx.phase_grant`.
    pub(in crate::oracle::fused) fn take_or_admit_owner_table(
        &mut self,
        init_cap: usize,
        max_budget: usize,
        min_cap: Option<usize>,
        ctx: &PartitionMergeContext<'_>,
    ) -> DataFusionResult<(MergeTable<K>, TrackedReservation)> {
        let collect_values = ctx.mode.is_partial();
        if let Some((table, mut tracked)) = self.owner_table.take() {
            let compatible =
                table.matches_layout(ctx.rider_kinds.len(), ctx.num_distincts, collect_values)
                    && min_cap.is_none_or(|req| table.keys_capacity() >= req)
                    && table.allocated_bytes() <= max_budget;
            if compatible {
                debug_assert!(table.is_empty());
                tracked.sync_exact(table.allocated_bytes())?;
                return Ok((table, tracked));
            }
            drop((table, tracked));
        }
        let mut tracked = TrackedReservation::for_merge_work(
            "FusedDistinct::merge_partition_table",
            ctx.memory_pool,
            ctx.phase_grant,
        );
        tracked.sync_exact(MergeTable::<K>::estimate_capacity_bytes(
            init_cap,
            ctx.rider_kinds.len(),
            ctx.num_distincts,
            collect_values,
        ))?;
        let table =
            MergeTable::with_capacity(init_cap, ctx.rider_kinds, ctx.num_distincts, collect_values);
        tracked.sync_exact(table.allocated_bytes())?;
        Ok((table, tracked))
    }

    /// Clears any remaining entries and returns an admitted [`MergeTable`] to
    /// this worker's scratch for zero-allocation reuse on subsequent
    /// partitions.
    pub(in crate::oracle::fused) fn return_owner_table(
        &mut self,
        mut table: MergeTable<K>,
        mut tracked: TrackedReservation,
    ) {
        table.clear();
        let _ = tracked.sync_exact(table.allocated_bytes());
        self.owner_table = Some((table, tracked));
    }

    /// Returns the retained control-clear counter on the cached reusable
    /// [`MergeTable`], if present (tests only).
    #[cfg(test)]
    #[must_use]
    pub(in crate::oracle::fused) fn owner_table_control_clears(&self) -> Option<usize> {
        self.owner_table
            .as_ref()
            .map(|(table, _)| table.control_clears())
    }

    /// Divides the pair half of this owner's region among compatible layouts
    /// according to each active lane's individual requirement.
    pub(in crate::oracle::fused) fn new(
        columns: &[(usize, DistinctPartitionChunks<K>)],
        share: OwnerRegionShare,
    ) -> Self {
        let mut sizes = [0usize; 4];
        for (_, column) in columns {
            column.include_layout(&mut sizes);
        }
        Self::from_sizes(sizes, share.bytes() / 2)
    }

    /// Reserves the largest value before dividing reusable scratch.
    pub(super) fn with_payload(sizes: [usize; 4], bytes: usize, payload: usize) -> Self {
        let payload = if sizes[3] > 0 { payload.min(bytes) } else { 0 };
        let mut scratch = Self::from_sizes(sizes, bytes - payload);
        scratch.bytes.payload = payload;
        scratch.bytes.budget += payload;
        scratch
    }

    /// Distributes one worker's budget across active layouts using each lane's
    /// individual typed scratch and leaf requirement.
    pub(crate) fn from_sizes(sizes: [usize; 4], bytes: usize) -> Self {
        let lane_reqs = super::schedule::typed_pair_lane_requirements::<K>(sizes);
        let min_floors =
            super::schedule::typed_pair_lane_requirements::<K>(sizes.map(|n| usize::from(n > 0)));
        let budgets = super::schedule::allocate_lane_budgets(lane_reqs, min_floors, bytes);
        Self {
            i32s: PairScratch::new(sizes[0], budgets[0]),
            i64s: PairScratch::new(sizes[1], budgets[1]),
            u64s: PairScratch::new(sizes[2], budgets[2]),
            bytes: PairScratch::new(sizes[3], budgets[3]),
            owner_table: None,
            pending_telemetry: super::metrics::OwnerFoldTelemetry::default(),
        }
    }
}

impl DictFoldScratch {
    /// Drains this owner's combined dictionary scratch telemetry across all
    /// simultaneously active lanes without double-counting.
    pub(super) fn drain_telemetry(&mut self) -> super::metrics::OwnerFoldTelemetry {
        let pending = std::mem::take(&mut self.pending_telemetry);
        let lanes = [
            self.i32s.drain_lane_telemetry(),
            self.i64s.drain_lane_telemetry(),
            self.u64s.drain_lane_telemetry(),
            self.bytes.drain_lane_telemetry(),
        ];
        let mut out = combine_owner_lane_telemetry(lanes, pending);
        out.rescattered_pairs = out
            .rescattered_pairs
            .saturating_add(super::global_dict::drain_thread_merge_rescatter_writes());
        out
    }

    /// Flushes this owner's accumulated dictionary scratch telemetry into `metrics`.
    pub(super) fn flush_metrics(&mut self, metrics: &super::DistinctExecutionMetrics) {
        let delta = self.drain_telemetry();
        if delta.is_non_empty() {
            metrics.record_owner_fold(delta);
        }
    }

    /// Reserves the largest value before dividing reusable scratch.
    pub(super) fn with_payload(sizes: [usize; 4], bytes: usize, payload: usize) -> Self {
        let payload = if sizes[3] > 0 { payload.min(bytes) } else { 0 };
        let mut scratch = Self::from_sizes(sizes, bytes - payload);
        scratch.bytes.payload = payload;
        scratch.bytes.budget += payload;
        scratch
    }

    /// Distributes one worker's budget across active dictionary layouts using
    /// each lane's individual scratch and leaf requirement.
    pub(super) fn from_sizes(sizes: [usize; 4], bytes: usize) -> Self {
        let lane_reqs = super::schedule::dict_pair_lane_requirements(sizes);
        let min_floors =
            super::schedule::dict_pair_lane_requirements(sizes.map(|n| usize::from(n > 0)));
        let budgets = super::schedule::allocate_lane_budgets(lane_reqs, min_floors, bytes);
        Self {
            i32s: PairScratch::new(sizes[0], budgets[0]),
            i64s: PairScratch::new(sizes[1], budgets[1]),
            u64s: PairScratch::new(sizes[2], budgets[2]),
            bytes: PairScratch::new(sizes[3], budgets[3]),
            owner_table: None,
            local_counts: None,
            local_values: None,
            pending_telemetry: super::metrics::OwnerFoldTelemetry::default(),
        }
    }

    /// Returns the retained control-clear counter on the cached reusable
    /// [`DictMergeTable`], if present (tests only).
    #[cfg(test)]
    #[must_use]
    pub(super) fn owner_table_control_clears(&self) -> Option<usize> {
        self.owner_table
            .as_ref()
            .map(|(table, _)| table.control_clears())
    }
}

/// Typed view common to direct and refined owner folds.
enum ColumnSource<'a, K: MergeGroupKey> {
    /// Source blocks for I32 values.
    I32(PairSource<'a, K, i32>),
    /// Source blocks for I64 values.
    I64(PairSource<'a, K, i64>),
    /// Source blocks for U64 values.
    U64(PairSource<'a, K, u64>),
    /// Source blocks for Bytes values.
    Bytes(PairSource<'a, K, ArenaStr>),
}

impl<K: MergeGroupKey> DistinctPartitionChunks<K> {
    /// Joins the two physical layouts without changing either block list.
    ///
    /// # Panics
    /// Both runs originate from the same physical column in the query spec.
    fn source(&self) -> ColumnSource<'_, K> {
        let (native, compact) = match self {
            Self::Mixed(m) => (&m.native, Some((&m.compact, m.resolve))),
            _ => (self, None),
        };
        match native {
            Self::Mixed(_) => unreachable!("mixed sources are attached once"),
            Self::I32(chunks) => ColumnSource::I32(PairSource {
                native: chunks,
                compact: compact.map(|(runs, resolve)| {
                    let DictDistinctPartitionChunks::I32(blocks) = runs else {
                        unreachable!("column layout matches its compact runs")
                    };
                    (blocks.as_slice(), resolve)
                }),
            }),
            Self::I64(chunks) => ColumnSource::I64(PairSource {
                native: chunks,
                compact: compact.map(|(runs, resolve)| {
                    let DictDistinctPartitionChunks::I64(blocks) = runs else {
                        unreachable!("column layout matches its compact runs")
                    };
                    (blocks.as_slice(), resolve)
                }),
            }),
            Self::U64(chunks) => ColumnSource::U64(PairSource {
                native: chunks,
                compact: compact.map(|(runs, resolve)| {
                    let DictDistinctPartitionChunks::U64(blocks) = runs else {
                        unreachable!("column layout matches its compact runs")
                    };
                    (blocks.as_slice(), resolve)
                }),
            }),
            Self::Bytes(chunks) => ColumnSource::Bytes(PairSource {
                native: chunks,
                compact: compact.map(|(runs, resolve)| {
                    let DictDistinctPartitionChunks::Bytes(blocks) = runs else {
                        unreachable!("column layout matches its compact runs")
                    };
                    (blocks.as_slice(), resolve)
                }),
            }),
        }
    }

    /// Includes the largest compatible source in the worker's capacity plan.
    pub(super) fn include_layout(&self, sizes: &mut [usize; 4]) {
        let idx = match self {
            Self::I32(_) => 0,
            Self::I64(_) => 1,
            Self::U64(_) => 2,
            Self::Bytes(_) => 3,
            Self::Mixed(m) => {
                let mut layout = [0; 4];
                m.compact.include_layout(&mut layout);
                for (size, n) in sizes.iter_mut().zip(layout) {
                    if n > 0 {
                        *size = (*size).max(self.total_pairs());
                    }
                }
                return;
            }
        };
        sizes[idx] = sizes[idx].max(self.total_pairs());
    }

    /// Returns the total number of `(group_key, val)` pairs across all chunks.
    #[must_use]
    pub(crate) fn total_pairs(&self) -> usize {
        match self {
            Self::Mixed(m) => m.native.total_pairs() + m.compact.total_pairs(),
            Self::I32(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::I64(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::U64(chunks) => chunks.iter().map(Vec::len).sum(),
            Self::Bytes(chunks) => chunks.iter().map(Vec::len).sum(),
        }
    }

    /// Counts the complete destination backing retired after the last fold.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        match self {
            Self::Mixed(m) => {
                size_of_val(m.as_ref()) + m.native.allocated_bytes() + m.compact.allocated_bytes()
            }
            Self::I32(blocks) => block_list_bytes(blocks),
            Self::I64(blocks) => block_list_bytes(blocks),
            Self::U64(blocks) => block_list_bytes(blocks),
            Self::Bytes(blocks) => block_list_bytes(blocks),
        }
    }

    /// Folds pairs in `self` whose group hash matches `group_filter` directly
    /// into `table` without exceeding `max_groups`, reading source chunks in place with zero physical scatter.
    ///
    /// Returns `Ok(true)` if all matching pairs were folded into `table`, or
    /// `Ok(false)` if inserting a new distinct group key would exceed
    /// `max_groups` (signaling the
    /// caller to clear `table` and refine `group_filter` 8-way over the same
    /// read-only source chunks).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool` or `ctx.phase_grant`, or
    /// [`DataFusionError::Execution`] on cancellation.
    pub(in crate::oracle::fused) fn fold_filtered_into_merge_table(
        &self,
        distinct_idx: usize,
        (group_filter, max_groups): (SubSplitFilter, usize),
        table: &mut MergeTable<K>,
        ctx: &PartitionMergeContext<'_>,
        (tracked, base_bytes): (&mut TrackedReservation, usize),
        scratch: &mut GroupFoldScratch<K>,
    ) -> DataFusionResult<bool> {
        match self.source() {
            ColumnSource::I32(chunks) => fold_filtered_pairs_into_merge_table(
                chunks,
                distinct_idx,
                (group_filter, max_groups),
                table,
                ctx,
                (tracked, base_bytes),
                &mut scratch.i32s,
            ),
            ColumnSource::I64(chunks) => fold_filtered_pairs_into_merge_table(
                chunks,
                distinct_idx,
                (group_filter, max_groups),
                table,
                ctx,
                (tracked, base_bytes),
                &mut scratch.i64s,
            ),
            ColumnSource::U64(chunks) => fold_filtered_pairs_into_merge_table(
                chunks,
                distinct_idx,
                (group_filter, max_groups),
                table,
                ctx,
                (tracked, base_bytes),
                &mut scratch.u64s,
            ),
            ColumnSource::Bytes(chunks) => fold_filtered_pairs_into_merge_table(
                chunks,
                distinct_idx,
                (group_filter, max_groups),
                table,
                ctx,
                (tracked, base_bytes),
                &mut scratch.bytes,
            ),
        }
    }

    /// Appends all blocks from `other` into `self` when combining multiple
    /// workers' chunks for the same `(partition, distinct_idx)`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] if `self` and `other` have
    /// mismatched physical distinct value kinds.
    pub(crate) fn extend_from(
        &mut self,
        other: Self,
        charge: &mut TrackedReservation,
        ingest: &IngestReservationPool,
    ) -> DataFusionResult<()> {
        match (self, other) {
            (Self::I32(dst), Self::I32(src)) => append_blocks(dst, src, charge, ingest)?,
            (Self::I64(dst), Self::I64(src)) => append_blocks(dst, src, charge, ingest)?,
            (Self::U64(dst), Self::U64(src)) => append_blocks(dst, src, charge, ingest)?,
            (Self::Bytes(dst), Self::Bytes(src)) => append_blocks(dst, src, charge, ingest)?,
            _ => {
                return Err(DataFusionError::Internal(
                    "mismatched DistinctPartitionChunks variants during worker combine".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Internal/test entry point allowing tests to override the inner parallel
    /// sub-bucket threshold and observe parallel worker fanout directly.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    #[cfg(test)]
    pub(crate) fn fold_into_merge_table_with_threshold(
        self,
        distinct_idx: usize,
        table: &mut MergeTable<K>,
        ctx: &PartitionMergeContext<'_>,
        reservation: (&mut TrackedReservation, usize),
        parallel_threshold: usize,
        workers_probe: Option<&AtomicUsize>,
    ) -> DataFusionResult<()> {
        let mut sizes = [0; 4];
        self.include_layout(&mut sizes);
        self.fold_into_merge_table(
            distinct_idx,
            table,
            ctx,
            reservation,
            &mut GroupFoldScratch::from_sizes(sizes, ctx.owner_share.bytes()),
            (parallel_threshold, workers_probe),
        )
    }

    /// Folds a column with the worker's layout table until real overflow funds child owners.
    ///
    /// # Errors
    /// Propagates cancellation and admission failures from the pair and group tables.
    pub(in crate::oracle::fused) fn fold_into_merge_table(
        self,
        distinct_idx: usize,
        table: &mut MergeTable<K>,
        ctx: &PartitionMergeContext<'_>,
        reservation: (&mut TrackedReservation, usize),
        scratch: &mut GroupFoldScratch<K>,
        #[cfg(test)] probe: (usize, Option<&AtomicUsize>),
    ) -> DataFusionResult<()> {
        match self {
            Self::Mixed(_) => Err(DataFusionError::Internal(
                "mixed runs require grouped source fold".to_owned(),
            )),
            Self::I32(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                reservation,
                &mut scratch.i32s,
                #[cfg(test)]
                probe,
            ),
            Self::I64(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                reservation,
                &mut scratch.i64s,
                #[cfg(test)]
                probe,
            ),
            Self::U64(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                reservation,
                &mut scratch.u64s,
                #[cfg(test)]
                probe,
            ),
            Self::Bytes(chunks) => fold_partition_into_merge_table(
                chunks,
                distinct_idx,
                table,
                ctx,
                reservation,
                &mut scratch.bytes,
                #[cfg(test)]
                probe,
            ),
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_count(group_key, delta)` with batched unique counts per group
    /// for `Single`/`Final` execution.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    #[cfg(test)]
    pub(crate) fn dedup_counts(
        self,
        ctx: &DedupContext<'_>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut sizes = [0; 4];
        self.include_layout(&mut sizes);
        self.dedup_counts_with_scratch(
            &mut GroupFoldScratch::from_sizes(sizes, ctx.owner_share.bytes()),
            ctx,
            on_unique_count,
        )
    }

    /// Reuses this worker's admitted layout across ordinary partitions.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory refusal and callback failures.
    pub(super) fn dedup_counts_with_scratch(
        self,
        scratch: &mut GroupFoldScratch<K>,
        ctx: &DedupContext<'_>,
        on_unique_count: impl FnMut(K, u64) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::Mixed(_) => Err(DataFusionError::Internal(
                "mixed runs require grouped source fold".to_owned(),
            )),
            Self::I32(chunks) => {
                dedup_partition_counts(chunks, ctx, &mut scratch.i32s, on_unique_count)
            }
            Self::I64(chunks) => {
                dedup_partition_counts(chunks, ctx, &mut scratch.i64s, on_unique_count)
            }
            Self::U64(chunks) => {
                dedup_partition_counts(chunks, ctx, &mut scratch.u64s, on_unique_count)
            }
            Self::Bytes(chunks) => {
                dedup_partition_counts(chunks, ctx, &mut scratch.bytes, on_unique_count)
            }
        }
    }

    /// Deduplicates all `(group_key, val)` pairs in `self` and invokes
    /// `on_unique_value(group_key, scalar)` for each unique pair for `Partial`
    /// state emission.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if memory reservation
    /// exceeds `ctx.memory_pool`, or [`DataFusionError::Execution`] on
    /// cancellation.
    #[cfg(test)]
    pub(crate) fn dedup_values(
        self,
        ctx: &DedupContext<'_>,
        on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        let mut sizes = [0; 4];
        self.include_layout(&mut sizes);
        self.dedup_values_with_scratch(
            &mut GroupFoldScratch::from_sizes(sizes, ctx.owner_share.bytes()),
            ctx,
            on_unique_value,
        )
    }

    /// Reuses this worker's admitted layout across ordinary partitions.
    ///
    /// # Errors
    ///
    /// Propagates cancellation, memory refusal and callback failures.
    pub(super) fn dedup_values_with_scratch(
        self,
        scratch: &mut GroupFoldScratch<K>,
        ctx: &DedupContext<'_>,
        on_unique_value: impl FnMut(K, DistinctScalar) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        match self {
            Self::Mixed(_) => Err(DataFusionError::Internal(
                "mixed runs require grouped source fold".to_owned(),
            )),
            Self::I32(chunks) => {
                dedup_partition_values(chunks, ctx, &mut scratch.i32s, on_unique_value)
            }
            Self::I64(chunks) => {
                dedup_partition_values(chunks, ctx, &mut scratch.i64s, on_unique_value)
            }
            Self::U64(chunks) => {
                dedup_partition_values(chunks, ctx, &mut scratch.u64s, on_unique_value)
            }
            Self::Bytes(chunks) => {
                dedup_partition_values(chunks, ctx, &mut scratch.bytes, on_unique_value)
            }
        }
    }
}
