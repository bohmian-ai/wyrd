#[cfg(test)]
use super::AtomicUsize;
use super::{
    Arc, ArenaStr, ByteArena, CancellationToken, DataFusionError, DataFusionResult, DictCodeRef,
    DictDedupScratch, DictDistinctPair, DictDistinctPartitionChunks, DistinctDedupScratch,
    DistinctPair, DistinctScalar, DistinctValue, IngestReservationPool, LocalByteHasher,
    MemoryPool, MergeGroupKey, MergePhaseGrant, MergeTable, OWNER_CHILDREN, OwnerRegionShare,
    PartitionMergeContext, PartitionPlan, SubSplitFilter, TrackedReservation, append_blocks,
    block_list_bytes, dedup_partition_counts, dedup_partition_values,
    fold_filtered_pairs_into_merge_table, fold_partition_into_merge_table,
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
}

/// Retains the backing charge for exactly as long as its pair table.
pub(super) struct PairScratch<S> {
    /// Space left for one indivisible value alongside reusable storage.
    pub(super) payload: usize,
    /// Largest source column sharing this layout.
    pub(super) expected: usize,
    /// Admitted scratch budget, divided among the active layouts.
    pub(super) budget: usize,
    /// Allocated on the first leaf that reaches this layout.
    pub(super) storage: Option<(S, TrackedReservation)>,
}

impl<S> PairScratch<S> {
    /// Records a layout's share without allocating before the first fold.
    pub(super) fn new(expected: usize, budget: usize) -> Self {
        Self {
            expected,
            payload: 0,
            budget,
            storage: None,
        }
    }
}

impl<K: MergeGroupKey> GroupFoldScratch<K> {
    /// Returns the root pair buffers before child workers share this region.
    pub(in crate::oracle::fused) fn release_tables(&mut self) {
        self.i32s.storage = None;
        self.i64s.storage = None;
        self.u64s.storage = None;
        self.bytes.storage = None;
    }

    /// Divides the pair half of this owner's region among compatible layouts.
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

    /// Splits one worker's budget among the active layouts.
    fn from_sizes(sizes: [usize; 4], bytes: usize) -> Self {
        let budget = bytes / sizes.iter().filter(|&&n| n > 0).count().max(1);
        Self {
            i32s: PairScratch::new(sizes[0], budget),
            i64s: PairScratch::new(sizes[1], budget),
            u64s: PairScratch::new(sizes[2], budget),
            bytes: PairScratch::new(sizes[3], budget),
        }
    }
}

impl DictFoldScratch {
    /// Reserves the largest value before dividing reusable scratch.
    pub(super) fn with_payload(sizes: [usize; 4], bytes: usize, payload: usize) -> Self {
        let payload = if sizes[3] > 0 { payload.min(bytes) } else { 0 };
        let mut scratch = Self::from_sizes(sizes, bytes - payload);
        scratch.bytes.payload = payload;
        scratch.bytes.budget += payload;
        scratch
    }

    /// Splits one worker's budget among the active layouts.
    pub(super) fn from_sizes(sizes: [usize; 4], bytes: usize) -> Self {
        let budget = bytes / sizes.iter().filter(|&&n| n > 0).count().max(1);
        Self {
            i32s: PairScratch::new(sizes[0], budget),
            i64s: PairScratch::new(sizes[1], budget),
            u64s: PairScratch::new(sizes[2], budget),
            bytes: PairScratch::new(sizes[3], budget),
        }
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
