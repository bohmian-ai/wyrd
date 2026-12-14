use super::{
    ArenaStr, ByteArena, DISTINCT_SWWC_BURST, DataFusionError, DataFusionResult, DataType,
    DictCodeRef, DictComparisonScratch, DictRegistry, DistinctValKind, DistinctValue, IngestBudget,
    IngestReservationPool, InlineOrHeap, LOCAL_DEDUP_BYPASS_MISS_STREAK, LOCAL_DEDUP_DIRECT_SLOTS,
    LOCAL_DEDUP_REPROBE_INTERVAL, LOCAL_DEDUP_REPROBE_WINDOW, PartitionPlan, SWWC_STACK_PARTITIONS,
    ScatterBlockPolicy, TrackedReservation, append_blocks, append_scatter_burst_with_policy,
    block_list_bytes, combine_pair_hash,
};

/// Returns `true` when a group column of Arrow type `dt` is string or binary
/// (directly or dictionary-encoded) and eligible for zero-copy [`DictCodeRef`]
/// grouped distinct execution.
#[inline]
pub(super) fn is_str_group_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}

/// Compact 24-byte `(DictCodeRef, V, pair_hash)` pair for dictionary-grouped
/// `COUNT(DISTINCT)` streams, halving scatter/dedup DRAM traffic relative to
/// 48-byte `DistinctPair<FusedGroupKey, i64>` with zero [`ByteArena`] copies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DictDistinctPair<V: DistinctValue> {
    /// Compact 8-byte dictionary group key (`DictCodeRef::NULL` = SQL `NULL`).
    pub(super) key: DictCodeRef,
    /// Native distinct value (`i32`, `i64`, `u64`, or `ArenaStr`).
    pub(super) val: V,
    /// Precomputed canonical 64-bit hash of `(key, val)`.
    pub(super) pair_hash: u64,
}

const _: () = assert!(size_of::<DictDistinctPair<i64>>() == 24);
const _: () = assert!(size_of::<DictDistinctPair<i32>>() == 24);
const _: () = assert!(size_of::<DictDistinctPair<u64>>() == 24);

impl<V: DistinctValue> DictDistinctPair<V> {
    /// Zero placeholder used to initialize stack SWWC staging slots.
    pub(super) const ZERO: Self = Self {
        key: DictCodeRef::NULL,
        val: V::ZERO,
        pair_hash: 0,
    };

    /// Constructs a [`DictDistinctPair`] from `(key, val, pair_hash)`.
    #[inline]
    #[must_use]
    pub(super) const fn new(key: DictCodeRef, val: V, pair_hash: u64) -> Self {
        Self {
            key,
            val,
            pair_hash,
        }
    }
}

/// One slot inside a worker's direct-mapped [`DictLocalDedupFront`].
#[derive(Clone, Copy)]
struct DictDirectDedupSlot<V: DistinctValue> {
    /// Non-zero 64-bit mixed pair hash (`0` denotes empty slot).
    hash: u64,
    /// Resident 8-byte dictionary group key.
    key: DictCodeRef,
    /// Resident distinct value.
    val: V,
}

/// Adaptive L2-resident direct-mapped dedup front for [`DictDistinctPair<V>`]
/// streams. Resolves bytes from [`DictRegistry`] only on hash match.
struct DictLocalDedupFront<V: DistinctValue> {
    /// Lazily allocated direct-mapped slots (`0` or [`LOCAL_DEDUP_DIRECT_SLOTS`]).
    slots: Vec<DictDirectDedupSlot<V>>,
    /// Consecutive misses since last hit.
    miss_streak: u32,
    /// Remaining pairs to skip probing while in adaptive bypass mode.
    bypass_remaining: u32,
    /// Reusable left/right front-coded comparison scratch owned by this stream.
    cmp_scratch: DictComparisonScratch,
    /// Duplicates absorbed before SWWC scatter.
    hits: usize,
    /// Distinct slots populated at least once.
    #[cfg(test)]
    occupied: usize,
    /// Slot overwrites on collision.
    #[cfg(test)]
    evictions: usize,
    /// Pairs that skipped probing due to adaptive bypass mode.
    #[cfg(test)]
    probes_skipped: usize,
}

impl<V: DistinctValue> DictLocalDedupFront<V> {
    /// Creates an empty [`DictLocalDedupFront`] with zero upfront allocation.
    #[inline]
    #[must_use]
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            cmp_scratch: DictComparisonScratch::new(),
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
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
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
        let nz_hash = if pair.pair_hash == 0 {
            1
        } else {
            pair.pair_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let slot = &mut self.slots[slot_idx];
        if slot.hash == nz_hash
            && slot.val.eq_val(pair.val, arena)
            && dicts.try_eq_ref(slot.key, pair.key, &mut self.cmp_scratch)?
        {
            self.miss_streak = 0;
            self.hits = self.hits.saturating_add(1);
            return Ok(true);
        }
        #[cfg(test)]
        {
            if slot.hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = DictDirectDedupSlot {
            hash: nz_hash,
            key: pair.key,
            val: pair.val,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        Ok(false)
    }

    /// Probes or updates the direct-mapped slot for `pair`, resolving bytes
    /// from `dicts` only on hash match.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazy allocation
    /// exceeds `budget`.
    #[inline]
    fn try_absorb(
        &mut self,
        pair: DictDistinctPair<V>,
        arena: &ByteArena,
        dicts: &DictRegistry,
        budget: &mut IngestBudget<'_>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if !self.slots.is_empty() {
            return self.try_absorb_warm(pair, arena, dicts);
        }
        let nz_hash = if pair.pair_hash == 0 {
            1
        } else {
            pair.pair_hash
        };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let front_bytes =
            LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<DictDirectDedupSlot<V>>());
        if pending_block_bytes > 0 {
            budget.reservation.try_grow_to(
                budget
                    .accounted
                    .saturating_add(front_bytes)
                    .saturating_add(pending_block_bytes),
            )?;
        }
        budget.pre_admit(front_bytes)?;
        self.slots = vec![
            DictDirectDedupSlot {
                hash: 0,
                key: DictCodeRef::NULL,
                val: V::ZERO,
            };
            LOCAL_DEDUP_DIRECT_SLOTS
        ];
        self.slots[slot_idx] = DictDirectDedupSlot {
            hash: nz_hash,
            key: pair.key,
            val: pair.val,
        };
        self.miss_streak = 1;
        #[cfg(test)]
        {
            self.occupied = 1;
        }
        Ok(false)
    }

    /// Drops all heap buffers retained by this dedup front before merge.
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
            .saturating_mul(size_of::<DictDirectDedupSlot<V>>())
    }
}

/// Variable-width values surviving the ingest dedup front.
#[derive(Default, Clone, Copy)]
pub(super) struct PayloadStats {
    /// Largest indivisible scalar copy.
    pub(super) largest: usize,
    /// Total bytes across scattered values.
    pub(super) total: usize,
}

impl PayloadStats {
    /// Combines worker or column totals without walking source pairs.
    pub(super) fn include(&mut self, other: Self) {
        self.largest = self.largest.max(other.largest);
        self.total = self.total.saturating_add(other.total);
    }
}

/// Worker-local runtime-partitioned stream of compact [`DictDistinctPair<V>`]
/// entries for dictionary-grouped `COUNT(DISTINCT)` queries.
pub(super) struct DictDistinctWorkerStream<V: DistinctValue> {
    /// Runtime hash-partitioning plan shared across ingest and merge.
    plan: PartitionPlan,
    /// Payload retained by this stream.
    pub(super) payload: PayloadStats,
    /// Wide staging reused across tiles.
    bursts: Vec<[DictDistinctPair<V>; DISTINCT_SWWC_BURST]>,
    /// Valid entries per burst.
    lengths: Vec<u8>,
    /// 1-register consecutive-run deduplication register.
    last: Option<(DictCodeRef, V)>,
    /// Adaptive direct-mapped dedup front absorbing non-adjacent duplicates.
    dedup_front: DictLocalDedupFront<V>,
    /// Completed slabs per radix partition.
    completed_parts: Vec<Vec<Vec<DictDistinctPair<V>>>>,
    /// Active slab per radix partition.
    pub(super) active_parts: Vec<Vec<DictDistinctPair<V>>>,
    /// Running total of heap bytes in `completed_parts`.
    completed_bytes: usize,
    /// Running total of heap bytes in `active_parts` for `O(1)` accounting.
    active_bytes: usize,
    /// Total pairs scattered into partition blocks.
    pub(super) scattered_pairs: usize,
    /// Total consecutive-run duplicate pairs absorbed before SWWC scatter.
    pub(super) consecutive_hits: usize,
}

impl<V: DistinctValue> DictDistinctWorkerStream<V> {
    /// Creates an empty [`DictDistinctWorkerStream`] sized for `plan`.
    #[must_use]
    pub(super) fn new(plan: PartitionPlan) -> Self {
        Self {
            plan,
            payload: PayloadStats::default(),
            bursts: Vec::new(),
            lengths: Vec::new(),
            last: None,
            dedup_front: DictLocalDedupFront::new(),
            completed_parts: Vec::new(),
            active_parts: Vec::new(),
            completed_bytes: 0,
            active_bytes: 0,
            scattered_pairs: 0,
            consecutive_hits: 0,
        }
    }

    /// Returns total local duplicate hits (consecutive-run cache +
    /// [`DictLocalDedupFront`]) absorbed by this stream.
    #[inline]
    #[must_use]
    pub(super) fn local_duplicate_hits(&self) -> usize {
        self.consecutive_hits.saturating_add(self.dedup_front.hits)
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
            [DictDistinctPair::ZERO; DISTINCT_SWWC_BURST],
        )?;
        Ok(self)
    }

    /// Releases the worker-local dedup front before merge starts.
    fn release_dedup_front(&mut self) {
        self.dedup_front.release();
        self.bursts = Vec::new();
        self.lengths = Vec::new();
    }

    /// Returns `true` when this stream contains zero pairs across all partitions.
    #[must_use]
    fn is_empty(&self) -> bool {
        self.completed_bytes == 0 && self.active_parts.iter().all(Vec::is_empty)
    }

    /// Appends a burst of [`DictDistinctPair<V>`] entries to partition
    /// `part_idx`, pre-admitting any newly rolled block via `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_push_burst(
        &mut self,
        part_idx: usize,
        pairs: &[DictDistinctPair<V>],
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let before_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<DictDistinctPair<V>>());
        let res = append_scatter_burst_with_policy(
            &mut self.active_parts[part_idx],
            &mut self.completed_parts[part_idx],
            ScatterBlockPolicy::for_plan::<DictDistinctPair<V>>(self.plan),
            pairs,
            Some(budget),
        );
        let after_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<DictDistinctPair<V>>());
        self.active_bytes = self
            .active_bytes
            .saturating_sub(before_active)
            .saturating_add(after_active);
        self.completed_bytes += res?;
        self.scattered_pairs = self.scattered_pairs.saturating_add(pairs.len());
        Ok(())
    }

    /// Returns heap bytes currently retained across all partition blocks and
    /// the dedup front in `O(1)`.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        #[cfg(test)]
        debug_assert_eq!(
            self.active_bytes,
            self.active_parts
                .iter()
                .map(|b| b
                    .capacity()
                    .saturating_mul(size_of::<DictDistinctPair<V>>()))
                .sum::<usize>()
        );
        self.completed_bytes
            .saturating_add(size_of_val(self.completed_parts.as_slice()))
            .saturating_add(size_of_val(self.active_parts.as_slice()))
            .saturating_add(self.active_bytes)
            .saturating_add(
                self.bursts.capacity() * size_of::<[DictDistinctPair<V>; DISTINCT_SWWC_BURST]>()
                    + self.lengths.capacity(),
            )
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Finalizes all partitions and returns their block lists for merge handoff.
    pub(super) fn finish(mut self) -> Vec<Vec<Vec<DictDistinctPair<V>>>> {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}

/// Runtime-partitioned SWWC burst stage for [`DictDistinctWorkerStream<V>`].
pub(super) struct DictDistinctSwwcStage<V: DistinctValue> {
    /// Runtime hash-partitioning plan shared with [`DictDistinctWorkerStream<V>`].
    plan: PartitionPlan,
    /// Per-partition staged pairs (`num_partitions × DISTINCT_SWWC_BURST`).
    buf: InlineOrHeap<[DictDistinctPair<V>; DISTINCT_SWWC_BURST], SWWC_STACK_PARTITIONS>,
    /// Number of staged entries per partition.
    lens: InlineOrHeap<u8, SWWC_STACK_PARTITIONS>,
    /// Staged 1-register consecutive-run cache committed back on `try_flush`.
    staged_last: Option<(DictCodeRef, V)>,
}

impl<V: DistinctValue> DictDistinctSwwcStage<V> {
    /// Creates a [`DictDistinctSwwcStage`] seeded with `stream.last` and `stream.plan`.
    #[inline]
    pub(super) fn from_stream(stream: &mut DictDistinctWorkerStream<V>) -> Self {
        let n = stream.plan.num_partitions();
        let buf = InlineOrHeap::take(
            &mut stream.bursts,
            n,
            [DictDistinctPair::ZERO; DISTINCT_SWWC_BURST],
        );
        let lens = InlineOrHeap::take(&mut stream.lengths, n, 0);
        Self {
            plan: stream.plan,
            buf,
            lens,
            staged_last: stream.last,
        }
    }

    /// Updates `staged_last` without mutating `stream.last` until `try_flush`.
    #[inline]
    pub(super) fn set_staged_last(&mut self, last: Option<(DictCodeRef, V)>) {
        self.staged_last = last;
    }

    /// Deduplicates `(group_key, val)` against `staged_last` and the stream's
    /// dedup front, staging surviving pairs into partition `group_hash & 31`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_push(
        &mut self,
        group: (DictCodeRef, u64),
        value: (V, u64),
        arena: &ByteArena,
        dicts: &DictRegistry,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (gk, gh) = group;
        let (val, vh) = value;
        if let Some((lk, lv)) = self.staged_last
            && lv.eq_val(val, arena)
            && dicts.try_eq_ref(lk, gk, &mut stream.dedup_front.cmp_scratch)?
        {
            return Ok(());
        }
        self.try_push_skip_last((gk, gh), (val, vh), arena, dicts, stream, budget)?;
        self.staged_last = Some((gk, val));
        Ok(())
    }

    /// Same as [`Self::try_push`] when the caller already verified consecutive
    /// inequality via `(code, val)` registers.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    #[inline]
    pub(super) fn try_push_skip_last(
        &mut self,
        group: (DictCodeRef, u64),
        value: (V, u64),
        arena: &ByteArena,
        dicts: &DictRegistry,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (gk, gh) = group;
        let (val, vh) = value;
        let ph = combine_pair_hash(gh, vh);
        let pair = DictDistinctPair::new(gk, val, ph);
        if stream.dedup_front.slots.is_empty() {
            let part_idx = self.plan.partition_for_hash(gh);
            let cur = usize::from(self.lens[part_idx]);
            let active = &stream.active_parts[part_idx];
            let pending_block_bytes =
                ScatterBlockPolicy::for_plan::<DictDistinctPair<V>>(self.plan)
                    .pending_block_bytes::<DictDistinctPair<V>>(
                        active.len(),
                        active.capacity(),
                        cur + 1,
                    );
            if stream
                .dedup_front
                .try_absorb(pair, arena, dicts, budget, pending_block_bytes)?
            {
                return Ok(());
            }
        } else if stream.dedup_front.try_absorb_warm(pair, arena, dicts)? {
            return Ok(());
        }
        let part_idx = self.plan.partition_for_hash(gh);
        let cur = usize::from(self.lens[part_idx]);
        let bytes = val.scalar_extra_heap_bytes(arena);
        if bytes > 0 {
            stream.payload.include(PayloadStats {
                largest: bytes,
                total: bytes,
            });
        }
        self.buf[part_idx][cur] = pair;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], budget)?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Flushes all staged bursts into `stream` and commits `staged_last`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on OOM.
    pub(super) fn try_flush(
        self,
        stream: &mut DictDistinctWorkerStream<V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for part_idx in 0..self.plan.num_partitions() {
            let len = usize::from(self.lens[part_idx]);
            if len > 0 {
                stream.try_push_burst(part_idx, &self.buf[part_idx][..len], budget)?;
            }
        }
        stream.last = self.staged_last;
        self.buf.recycle(&mut stream.bursts);
        self.lens.recycle(&mut stream.lengths);
        stream.lengths.fill(0);
        Ok(())
    }
}

/// Typed per-distinct-aggregate stream wrapper for [`DictCodeRef`] group keys.
pub(super) enum TypedDictDistinctStream {
    /// 32-bit signed integer distinct stream.
    I32(DictDistinctWorkerStream<i32>),
    /// 64-bit signed integer distinct stream.
    I64(DictDistinctWorkerStream<i64>),
    /// 64-bit unsigned integer distinct stream.
    U64(DictDistinctWorkerStream<u64>),
    /// Arena-backed byte-slice distinct stream.
    Bytes(DictDistinctWorkerStream<ArenaStr>),
}

impl TypedDictDistinctStream {
    /// Creates an empty [`TypedDictDistinctStream`] for `val_kind` and `plan`.
    #[must_use]
    pub(super) fn new(val_kind: DistinctValKind, plan: PartitionPlan) -> Self {
        match val_kind {
            DistinctValKind::I32 => Self::I32(DictDistinctWorkerStream::new(plan)),
            DistinctValKind::I64 => Self::I64(DictDistinctWorkerStream::new(plan)),
            DistinctValKind::U64 => Self::U64(DictDistinctWorkerStream::new(plan)),
            DistinctValKind::Bytes => Self::Bytes(DictDistinctWorkerStream::new(plan)),
        }
    }

    /// Releases the worker-local dedup front before merge.
    pub(super) fn release_dedup_front(&mut self) {
        match self {
            Self::I32(s) => s.release_dedup_front(),
            Self::I64(s) => s.release_dedup_front(),
            Self::U64(s) => s.release_dedup_front(),
            Self::Bytes(s) => s.release_dedup_front(),
        }
    }

    /// Compact sources keep their original low-bit prefix through merge.
    pub(super) fn plan(&self) -> PartitionPlan {
        match self {
            Self::I32(s) => s.plan,
            Self::I64(s) => s.plan,
            Self::U64(s) => s.plan,
            Self::Bytes(s) => s.plan,
        }
    }

    /// Returns `true` when this stream contains zero pairs.
    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::I32(s) => s.is_empty(),
            Self::I64(s) => s.is_empty(),
            Self::U64(s) => s.is_empty(),
            Self::Bytes(s) => s.is_empty(),
        }
    }

    /// Returns `true` when this stream's consecutive-run register is `None`.
    #[cfg(test)]
    pub(super) fn last_is_none(&self) -> bool {
        match self {
            Self::I32(s) => s.last.is_none(),
            Self::I64(s) => s.last.is_none(),
            Self::U64(s) => s.last.is_none(),
            Self::Bytes(s) => s.last.is_none(),
        }
    }

    /// Returns total pairs scattered into partition blocks.
    pub(super) fn scattered_pairs(&self) -> usize {
        match self {
            Self::I32(s) => s.scattered_pairs,
            Self::I64(s) => s.scattered_pairs,
            Self::U64(s) => s.scattered_pairs,
            Self::Bytes(s) => s.scattered_pairs,
        }
    }

    /// Returns total local duplicate hits (consecutive-run cache +
    /// [`DictLocalDedupFront`]) absorbed before scatter.
    pub(super) fn local_duplicate_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.local_duplicate_hits(),
            Self::I64(s) => s.local_duplicate_hits(),
            Self::U64(s) => s.local_duplicate_hits(),
            Self::Bytes(s) => s.local_duplicate_hits(),
        }
    }

    /// Returns total duplicates absorbed by [`DictLocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_hits(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.hits,
            Self::I64(s) => s.dedup_front.hits,
            Self::U64(s) => s.dedup_front.hits,
            Self::Bytes(s) => s.dedup_front.hits,
        }
    }

    /// Returns total pairs that bypassed [`DictLocalDedupFront`] probing.
    #[cfg(test)]
    pub(super) fn dedup_front_probes_skipped(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.probes_skipped,
            Self::I64(s) => s.dedup_front.probes_skipped,
            Self::U64(s) => s.dedup_front.probes_skipped,
            Self::Bytes(s) => s.dedup_front.probes_skipped,
        }
    }

    /// Returns total direct-mapped slot evictions in [`DictLocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_evictions(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.evictions,
            Self::I64(s) => s.dedup_front.evictions,
            Self::U64(s) => s.dedup_front.evictions,
            Self::Bytes(s) => s.dedup_front.evictions,
        }
    }

    /// Returns resident entry count in [`DictLocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_len(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.occupied,
            Self::I64(s) => s.dedup_front.occupied,
            Self::U64(s) => s.dedup_front.occupied,
            Self::Bytes(s) => s.dedup_front.occupied,
        }
    }

    /// Returns slot capacity in [`DictLocalDedupFront`].
    #[cfg(test)]
    pub(super) fn dedup_front_capacity(&self) -> usize {
        match self {
            Self::I32(s) => s.dedup_front.slots.len(),
            Self::I64(s) => s.dedup_front.slots.len(),
            Self::U64(s) => s.dedup_front.slots.len(),
            Self::Bytes(s) => s.dedup_front.slots.len(),
        }
    }

    /// Returns heap bytes currently retained by this stream.
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(s) => s.allocated_bytes(),
            Self::I64(s) => s.allocated_bytes(),
            Self::U64(s) => s.allocated_bytes(),
            Self::Bytes(s) => s.allocated_bytes(),
        }
    }

    /// Finalizes all runtime partitions into [`DictDistinctPartitionChunks`].
    ///
    /// # Errors
    /// Propagates destination admission failures without collecting a temporary directory.
    pub(super) fn visit_parts(
        self,
        mut visit: impl FnMut(usize, DictDistinctPartitionChunks) -> DataFusionResult<()>,
    ) -> DataFusionResult<usize> {
        let mut count = 0;
        let mut consume = |(p, chunk)| {
            count += 1;
            visit(p, chunk)
        };
        match self {
            Self::I32(s) => s
                .finish()
                .into_iter()
                .map(DictDistinctPartitionChunks::I32)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::I64(s) => s
                .finish()
                .into_iter()
                .map(DictDistinctPartitionChunks::I64)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::U64(s) => s
                .finish()
                .into_iter()
                .map(DictDistinctPartitionChunks::U64)
                .enumerate()
                .try_for_each(&mut consume)?,
            Self::Bytes(s) => s
                .finish()
                .into_iter()
                .map(DictDistinctPartitionChunks::Bytes)
                .enumerate()
                .try_for_each(&mut consume)?,
        }
        Ok(count)
    }
}

/// Partition-scoped chunks of [`DictDistinctPair<V>`] entries handed from
/// ingest to radix merge and deduplication.
pub(crate) enum DictDistinctPartitionChunks {
    /// 32-bit signed integer distinct pairs.
    I32(Vec<Vec<DictDistinctPair<i32>>>),
    /// 64-bit signed integer distinct pairs.
    I64(Vec<Vec<DictDistinctPair<i64>>>),
    /// 64-bit unsigned integer distinct pairs.
    U64(Vec<Vec<DictDistinctPair<u64>>>),
    /// Arena-backed byte-slice distinct pairs.
    Bytes(Vec<Vec<DictDistinctPair<ArenaStr>>>),
}

impl DictDistinctPartitionChunks {
    /// Includes the largest compatible source in the worker's capacity plan.
    pub(super) fn include_layout(&self, sizes: &mut [usize; 4]) {
        let idx = match self {
            Self::I32(_) => 0,
            Self::I64(_) => 1,
            Self::U64(_) => 2,
            Self::Bytes(_) => 3,
        };
        sizes[idx] = sizes[idx].max(self.total_pairs());
    }

    /// Returns total pairs across all chunks.
    #[must_use]
    pub(super) fn total_pairs(&self) -> usize {
        match self {
            Self::I32(c) => c.iter().map(Vec::len).sum(),
            Self::I64(c) => c.iter().map(Vec::len).sum(),
            Self::U64(c) => c.iter().map(Vec::len).sum(),
            Self::Bytes(c) => c.iter().map(Vec::len).sum(),
        }
    }

    /// Counts the complete destination backing retired after the last fold.
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        match self {
            Self::I32(blocks) => block_list_bytes(blocks),
            Self::I64(blocks) => block_list_bytes(blocks),
            Self::U64(blocks) => block_list_bytes(blocks),
            Self::Bytes(blocks) => block_list_bytes(blocks),
        }
    }

    /// Appends all blocks from `other` into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on variant mismatch.
    pub(super) fn extend_from(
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
                    "mismatched DictDistinctPartitionChunks variants during combine".to_owned(),
                ));
            }
        }
        Ok(())
    }
}
