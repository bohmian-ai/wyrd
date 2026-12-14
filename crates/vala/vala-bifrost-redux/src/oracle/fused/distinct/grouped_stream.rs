use super::{
    ArenaStr, ByteArena, DISTINCT_SWWC_BURST, DataFusionResult, DistinctValue, FlatTagTable,
    InlineOrHeap, LOCAL_DEDUP_BYPASS_MISS_STREAK, LOCAL_DEDUP_DIRECT_SLOTS,
    LOCAL_DEDUP_REPROBE_INTERVAL, LOCAL_DEDUP_REPROBE_WINDOW, LocalByteHasher, MergeGroupKey,
    PartitionPlan, PayloadStats, STRING_INTERNER_MAX_ENTRIES, SWWC_STACK_PARTITIONS,
    ScatterBlockPolicy, TrackedReservation, append_scatter_burst_with_policy,
    flat_tag_table_next_growth_peak, mix_u64, table_hash, vec_growth_bytes_for,
};
#[cfg(test)]
use super::{FIRST_SCATTER_INPUT_RECORDS, Ordering, pair_hash};

/// Running pre-admission budget tracking exact capacity increases BEFORE
/// heap allocations (block rolls, dict tables, arena growth, group tables)
/// while retaining already-charged headroom across tiles.
pub(in crate::oracle::fused) struct IngestBudget<'a> {
    /// Underlying query-owned ingest reservation.
    pub(super) reservation: &'a mut TrackedReservation,
    /// Running accounted heap bytes already committed or pre-admitted.
    pub(super) accounted: usize,
}

impl<'a> IngestBudget<'a> {
    /// Creates an [`IngestBudget`] anchored at `current_allocated_bytes`.
    #[inline]
    pub(super) fn new(
        reservation: &'a mut TrackedReservation,
        current_allocated_bytes: usize,
    ) -> Self {
        Self {
            reservation,
            accounted: current_allocated_bytes,
        }
    }

    /// Each partition owns one completed block list and one active entry.
    pub(super) fn directory_bytes<A>(parts: usize) -> usize {
        parts * (size_of::<Vec<()>>() + size_of::<A>())
    }

    /// Admits both partition indices and any wide stage as a single allocation budget.
    ///
    /// # Errors
    /// Returns a refusal without modifying either vector.
    pub(super) fn prepare_stage<T: Copy, A: Default, B>(
        &mut self,
        n: usize,
        completed: &mut Vec<Vec<B>>,
        active: &mut Vec<A>,
        bursts: &mut Vec<T>,
        lengths: &mut Vec<u8>,
        fill: T,
    ) -> DataFusionResult<()> {
        let wide = n > SWWC_STACK_PARTITIONS && bursts.is_empty();
        let stage_bytes = if wide { n * (size_of::<T>() + 1) } else { 0 };
        self.prepare_directories(n, completed, active, stage_bytes)?;
        if wide {
            *bursts = vec![fill; n];
            *lengths = vec![0; n];
        }
        Ok(())
    }

    /// Admits the first pair of directories before either allocation.
    ///
    /// # Errors
    /// A refusal leaves the directories and staging untouched.
    fn prepare_directories<A: Default, B>(
        &mut self,
        n: usize,
        completed: &mut Vec<Vec<B>>,
        active: &mut Vec<A>,
        stage_bytes: usize,
    ) -> DataFusionResult<()> {
        if active.is_empty() {
            self.pre_admit(Self::directory_bytes::<A>(n) + stage_bytes)?;
            *completed = (0..n).map(|_| Vec::new()).collect();
            *active = (0..n).map(|_| A::default()).collect();
        } else {
            self.pre_admit(stage_bytes)?;
        }
        Ok(())
    }

    /// Pre-admits `delta` additional heap bytes BEFORE the allocation occurs.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
    /// cannot admit `self.accounted + delta`.
    #[inline]
    pub(super) fn pre_admit(&mut self, delta: usize) -> DataFusionResult<()> {
        if delta == 0 {
            return Ok(());
        }
        let needed = self.accounted.saturating_add(delta);
        if needed > self.reservation.reserved() {
            // Amortize small 32 KiB block-roll reservations in 8-block slabs
            // so DataFusion pool lock/growth frequency stays bounded, falling
            // back to exact `needed` on tight pools so OOM boundaries stay exact.
            let batch_target = needed.max(
                self.reservation
                    .reserved()
                    .saturating_add(crate::oracle::hash_partition::SCATTER_BLOCK_BYTES * 8),
            );
            if self.reservation.try_grow_to(batch_target).is_err() {
                self.reservation.try_grow_to(needed)?;
            }
        }
        self.accounted = needed;
        Ok(())
    }

    /// Releases `bytes` of transient replacement overlap (e.g. the old
    /// [`FlatTagTable`] backing buffer dropped after a resize) from
    /// `self.accounted` while retaining the already-reserved headroom on
    /// `self.reservation` (avoiding per-tile shrink/regrow thrash).
    #[inline]
    pub(super) fn release_transient(&mut self, bytes: usize) {
        self.accounted = self.accounted.saturating_sub(bytes);
    }
}

/// Pre-admits any arena buffer growth required by `slice` and appends `slice`
/// into `arena`.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the buffer growth, if the full arena extent overflows `u64::MAX`,
/// or if a single slice length exceeds `u32::MAX`.
#[inline]
pub(super) fn try_intern_bytes(
    arena: &mut ByteArena,
    slice: &[u8],
    hasher: &LocalByteHasher,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<ArenaStr> {
    let growth = arena.growth_bytes_for(slice.len());
    budget.pre_admit(growth)?;
    arena.push_bytes(slice, hasher)
}

/// Pre-admits any arena buffer growth required by `slice` and appends `slice`
/// into `arena` using a precomputed 64-bit `hash` (for example from
/// [`RetainedFlatDict::entry_hashes`]).
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the query memory pool
/// cannot admit the buffer growth, if the full arena extent overflows `u64::MAX`,
/// or if a single slice length exceeds `u32::MAX`.
#[inline]
pub(super) fn try_intern_bytes_with_hash(
    arena: &mut ByteArena,
    slice: &[u8],
    hash: u64,
    budget: &mut IngestBudget<'_>,
) -> DataFusionResult<ArenaStr> {
    let growth = arena.growth_bytes_for(slice.len());
    budget.pre_admit(growth)?;
    arena.push_bytes_with_hash(slice, hash)
}

/// Bounded worker-local content-addressed string interner for non-dictionary
/// `ArrowFallback` string/binary columns.
///
/// Probes resident [`ArenaStr`] handles by content hash and byte equality
/// BEFORE copying bytes into [`ByteArena`], ensuring repeated fallback strings
/// are copied at most once per unique value while staying strictly bounded and
/// pre-admitted against `ingest_reservation`.
#[derive(Default)]
pub(super) struct BoundedStringInterner {
    /// Open-addressed hash table mapping `table_hash(str_hash)` to handle slot.
    table: FlatTagTable<u32>,
    /// Resident interned [`ArenaStr`] handles (bounded to [`STRING_INTERNER_MAX_ENTRIES`]).
    handles: Vec<ArenaStr>,
    /// Local per-worker count of byte hashes computed in [`Self::try_intern`].
    pub(super) hashes_computed: usize,
    /// Count of fallback string lookups satisfied without copying into [`ByteArena`].
    #[cfg(test)]
    pub(super) hits: usize,
}

impl BoundedStringInterner {
    /// Probes `slice` in this interner, returning the existing [`ArenaStr`]
    /// handle without copying bytes into `arena` on hit; on miss, pre-admits
    /// arena and interner table growth through `budget` before appending once.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `budget` refuses
    /// arena or interner table growth, or if the arena extent overflows.
    #[inline]
    pub(super) fn try_intern(
        &mut self,
        slice: &[u8],
        arena: &mut ByteArena,
        hasher: &LocalByteHasher,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<ArenaStr> {
        let h = hasher.hash_bytes(slice);
        self.hashes_computed = self.hashes_computed.saturating_add(1);
        self.try_intern_hashed(slice, h, arena, budget)
    }

    /// Reuses canonical dictionary hashes when widening repeated group keys.
    ///
    /// # Errors
    /// Propagates arena or interner admission failure.
    pub(super) fn try_intern_hashed(
        &mut self,
        slice: &[u8],
        h: u64,
        arena: &mut ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<ArenaStr> {
        let th = table_hash(h);
        let handles_ref: &[ArenaStr] = &self.handles;
        if let Some(&slot) = self.table.find(th, |&slot| {
            let s = handles_ref[slot as usize];
            s.hash == h && s.len as usize == slice.len() && arena.as_bytes(s) == slice
        }) {
            #[cfg(test)]
            {
                self.hits = self.hits.saturating_add(1);
            }
            return Ok(self.handles[slot as usize]);
        }

        let arena_growth = arena.growth_bytes_for(slice.len());
        let will_cache = self.handles.len() < STRING_INTERNER_MAX_ENTRIES;
        let (table_peak, vec_growth, old_table_bytes) = if will_cache {
            let tp = flat_tag_table_next_growth_peak(&self.table);
            let vg = vec_growth_bytes_for(&self.handles, 1);
            let old = if tp > 0 {
                self.table.allocation_size()
            } else {
                0
            };
            (tp, vg, old)
        } else {
            (0, 0, 0)
        };
        budget.pre_admit(
            arena_growth
                .saturating_add(table_peak)
                .saturating_add(vec_growth),
        )?;
        let handle = arena.push_bytes_with_hash(slice, h)?;
        if will_cache {
            let next_idx = u32::try_from(self.handles.len())
                .expect("bounded string interner size fits in u32");
            let handles_ref: &[ArenaStr] = &self.handles;
            let (_, inserted) = self.table.get_or_insert_with(
                th,
                |&slot| {
                    let s = handles_ref[slot as usize];
                    s.hash == h && s.len as usize == slice.len() && arena.as_bytes(s) == slice
                },
                |&slot| table_hash(handles_ref[slot as usize].hash),
                || next_idx,
            );
            if inserted {
                self.handles.push(handle);
                if old_table_bytes > 0 {
                    budget.release_transient(old_table_bytes);
                }
            }
        }
        Ok(handle)
    }

    /// Estimates heap bytes retained by this interner's hash table and handle vector.
    #[inline]
    #[must_use]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.table.allocation_size().saturating_add(
            self.handles
                .capacity()
                .saturating_mul(size_of::<ArenaStr>()),
        )
    }
}

/// Combines precomputed canonical 64-bit `(group_hash, val_hash)` into the
/// single 64-bit pair hash reused across local dedup, sub-bucket scatter,
/// and exact pair deduplication.
#[inline]
pub(crate) const fn combine_pair_hash(group_hash: u64, val_hash: u64) -> u64 {
    mix_u64(group_hash ^ val_hash.rotate_left(23).wrapping_add(0x9e37_79b9_7f4a_7c15))
}

/// One buffered `(group_key, distinct_val)` entry carrying its precomputed
/// canonical 64-bit `pair_hash` from ingestion through SWWC staging, partition
/// blocks, bounded owner-region folding, and exact deduplication.
///
/// Carrying `pair_hash` eliminates redundant pair-hash recomputations across
/// `fold_owner_region_subsplit`, direct dedup loops, and `FlatTagTable` growth
/// rehashes while keeping grouped partition ownership strictly anchored on
/// `group_hash`.
#[derive(Clone, Copy, Debug)]
pub struct DistinctPair<K: MergeGroupKey, V: DistinctValue> {
    /// Group key (`()` for global distinct).
    pub key: K,
    /// Distinct argument value.
    pub val: V,
    /// Precomputed canonical 64-bit hash of `(key, val)`.
    pub pair_hash: u64,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctPair<K, V> {
    /// Zero/placeholder entry used to initialize stack SWWC staging slots.
    pub(super) const ZERO: Self = Self {
        key: K::ZERO,
        val: V::ZERO,
        pair_hash: 0,
    };

    /// Constructs a [`DistinctPair`] from `(key, val)` and its canonical
    /// precomputed `pair_hash`.
    #[inline]
    #[must_use]
    pub(in crate::oracle::fused) const fn new(key: K, val: V, pair_hash: u64) -> Self {
        Self {
            key,
            val,
            pair_hash,
        }
    }

    /// Constructs a [`DistinctPair`] by computing its canonical `pair_hash`
    /// from `(key, val)`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) fn from_key_val(
        key: K,
        val: V,
        arena: &ByteArena,
        hasher: &LocalByteHasher,
    ) -> Self {
        Self {
            key,
            val,
            pair_hash: pair_hash(key, val, arena, hasher),
        }
    }
}

/// One slot inside a worker's fixed-size direct-mapped [`LocalDedupFront`].
#[derive(Clone, Copy)]
pub(super) struct DirectDedupSlot<K: MergeGroupKey, V: DistinctValue> {
    /// Non-zero 64-bit mixed pair hash (`0` denotes an empty slot).
    hash: u64,
    /// Resident group key.
    key: K,
    /// Resident distinct value.
    val: V,
}

/// Fixed-size L2-resident direct-mapped worker-local deduplication cache
/// sitting ahead of SWWC scatter in [`DistinctWorkerStream`].
///
/// Lazily allocates [`LOCAL_DEDUP_DIRECT_SLOTS`] slots on the first miss
/// (strictly pre-admitted against `ingest_reservation`). Collisions overwrite
/// the slot in `O(1)`. After [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive
/// misses, enters adaptive bypass mode for [`LOCAL_DEDUP_REPROBE_INTERVAL`]
/// pairs (skipping hashing and table probes completely) before re-opening a
/// [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window so skewed runs re-engage
/// automatically. Can only produce false negatives (never drops a distinct
/// pair), and downstream exact dedup removes any emitted duplicates.
pub(super) struct LocalDedupFront<K: MergeGroupKey, V: DistinctValue> {
    /// Lazily allocated direct-mapped table (`0` or [`LOCAL_DEDUP_DIRECT_SLOTS`]).
    pub(super) slots: Vec<DirectDedupSlot<K, V>>,
    /// Consecutive misses since the last hit (triggers bypass at
    /// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`]).
    miss_streak: u32,
    /// Remaining pairs to skip probing while in adaptive bypass mode (`0` when active).
    bypass_remaining: u32,
    /// Number of non-adjacent duplicate pairs absorbed before SWWC scatter.
    pub(super) hits: usize,
    /// Number of distinct slots populated at least once.
    #[cfg(test)]
    pub(super) occupied: usize,
    /// Number of direct-mapped slot overwrites on hash collision.
    #[cfg(test)]
    pub(super) evictions: usize,
    /// Number of pairs that completely skipped hashing and probing because
    /// adaptive bypass mode was active.
    #[cfg(test)]
    pub(super) probes_skipped: usize,
}

impl<K: MergeGroupKey, V: DistinctValue> LocalDedupFront<K, V> {
    /// Creates an empty [`LocalDedupFront`] with zero upfront heap allocation.
    #[inline]
    #[must_use]
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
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
    #[inline]
    fn try_absorb_warm(&mut self, pair: DistinctPair<K, V>, arena: &ByteArena) -> bool {
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return false;
        }
        let group_key = pair.key;
        let val = pair.val;
        let ph = pair.pair_hash;
        let nz_hash = if ph == 0 { 1 } else { ph };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let slot = &mut self.slots[slot_idx];
        if slot.hash == nz_hash && slot.key.eq_key(group_key, arena) && slot.val.eq_val(val, arena)
        {
            self.miss_streak = 0;
            self.hits = self.hits.saturating_add(1);
            return true;
        }
        #[cfg(test)]
        {
            if slot.hash == 0 {
                self.occupied = self.occupied.saturating_add(1);
            } else {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        *slot = DirectDedupSlot {
            hash: nz_hash,
            key: group_key,
            val,
        };
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
        false
    }

    /// Checks whether `(group_key, val)` is currently resident in its direct-mapped
    /// slot, lazily pre-admitting [`LOCAL_DEDUP_DIRECT_SLOTS`] plus any imminent
    /// `pending_block_bytes` against `budget` BEFORE allocating so a boundary OOM
    /// leaves both the front and downstream stream unallocated.
    ///
    /// When adaptive bypass mode is active (`bypass_remaining > 0`), skips
    /// pair hashing and table probing completely in `O(1)` and re-opens a
    /// [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window once the interval expires.
    ///
    /// - Returns `Ok(true)` if the pair is a duplicate absorbed by the front
    ///   (caller must skip SWWC scatter).
    /// - Returns `Ok(false)` on a bypass, miss, or collision after updating the
    ///   slot (caller must emit the pair to SWWC scatter).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if lazily allocating the
    /// direct-mapped table (plus any imminent downstream block roll) exceeds
    /// `budget`; `self` remains unchanged on refusal.
    ///
    /// # Panics
    ///
    /// Never panics because `LOCAL_DEDUP_DIRECT_SLOTS - 1` fits in `usize`.
    #[inline]
    fn try_absorb_with_reserve_hint(
        &mut self,
        pair: DistinctPair<K, V>,
        arena: &ByteArena,
        budget: Option<&mut IngestBudget<'_>>,
        pending_block_bytes: usize,
    ) -> DataFusionResult<bool> {
        if !self.slots.is_empty() {
            return Ok(self.try_absorb_warm(pair, arena));
        }
        let group_key = pair.key;
        let val = pair.val;
        let ph = pair.pair_hash;
        let nz_hash = if ph == 0 { 1 } else { ph };
        let slot_idx = usize::try_from(nz_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 1) as u64))
            .expect("direct dedup slot index fits in usize");
        let front_bytes =
            LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(size_of::<DirectDedupSlot<K, V>>());
        if let Some(b) = budget {
            if pending_block_bytes > 0 {
                // Verify imminent downstream block roll fits BEFORE allocating `self.slots`,
                // without advancing `b.accounted` for the block until `try_push_burst`.
                b.reservation.try_grow_to(
                    b.accounted
                        .saturating_add(front_bytes)
                        .saturating_add(pending_block_bytes),
                )?;
            }
            b.pre_admit(front_bytes)?;
        }
        self.slots = vec![
            DirectDedupSlot {
                hash: 0,
                key: K::ZERO,
                val: V::ZERO,
            };
            LOCAL_DEDUP_DIRECT_SLOTS
        ];
        self.slots[slot_idx] = DirectDedupSlot {
            hash: nz_hash,
            key: group_key,
            val,
        };
        self.miss_streak = 1;
        #[cfg(test)]
        {
            self.occupied = 1;
        }
        Ok(false)
    }

    /// Drops all heap buffers retained by this dedup front before merge starts.
    fn release(&mut self) {
        self.slots = Vec::new();
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Estimates heap bytes currently retained by this dedup front.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<DirectDedupSlot<K, V>>())
    }
}

/// Runtime-partitioned software write-combining (SWWC) staging buffer for
/// [`DistinctWorkerStream`], flushing [`DISTINCT_SWWC_BURST`]-entry bursts per
/// radix partition.
pub(crate) struct DistinctSwwcStage<K: MergeGroupKey, V: DistinctValue> {
    /// Runtime hash-partitioning plan shared with [`DistinctWorkerStream`].
    plan: PartitionPlan,
    /// Per-partition staged [`DistinctPair<K, V>`] entries (`num_partitions × 4`).
    buf: InlineOrHeap<[DistinctPair<K, V>; DISTINCT_SWWC_BURST], SWWC_STACK_PARTITIONS>,
    /// Number of staged entries in each partition (`0..DISTINCT_SWWC_BURST`).
    lens: InlineOrHeap<u8, SWWC_STACK_PARTITIONS>,
    /// Staged 1-register consecutive-run cache committed back to
    /// `stream.last` only once `try_flush` succeeds.
    staged_last: Option<(K, V)>,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctSwwcStage<K, V> {
    /// Creates an empty [`DistinctSwwcStage`] sized for `plan`.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn new(plan: PartitionPlan) -> Self {
        let num_parts = plan.num_partitions();
        Self {
            plan,
            buf: InlineOrHeap::new(num_parts, [DistinctPair::ZERO; DISTINCT_SWWC_BURST]),
            lens: InlineOrHeap::new(num_parts, 0),
            staged_last: None,
        }
    }

    /// Creates a [`DistinctSwwcStage`] seeded with `stream`'s current
    /// consecutive-run register and [`PartitionPlan`] so `stream.last` is not
    /// mutated until [`Self::try_flush`] succeeds.
    #[inline]
    pub(super) fn from_stream(stream: &mut DistinctWorkerStream<K, V>) -> Self {
        let n = stream.plan.num_partitions();
        let buf = InlineOrHeap::take(
            &mut stream.bursts,
            n,
            [DistinctPair::ZERO; DISTINCT_SWWC_BURST],
        );
        let lens = InlineOrHeap::take(&mut stream.lengths, n, 0);
        Self {
            plan: stream.plan,
            buf,
            lens,
            staged_last: stream.last,
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register
    /// consecutive-run cache, staging surviving pairs (with their precomputed
    /// canonical `pair_hash`) into the partition's SWWC slot and flushing full
    /// bursts into `stream`.
    ///
    /// This consecutive-run filter runs exclusively on the isolated distinct
    /// stream and never affects co-occurring rider accumulators.
    ///
    /// # Panics
    ///
    /// Never panics because `num_partitions` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn push(
        &mut self,
        group_key: K,
        group_hash: u64,
        val: V,
        val_hash: u64,
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
    ) {
        #[cfg(test)]
        FIRST_SCATTER_INPUT_RECORDS.fetch_add(1, Ordering::Relaxed);
        if let Some((lk, lv)) = stream.last
            && lk.eq_key(group_key, arena)
            && lv.eq_val(val, arena)
        {
            return;
        }
        stream.last = Some((group_key, val));

        let part_hash = if stream.is_global {
            val_hash
        } else {
            group_hash
        };
        let ph = combine_pair_hash(group_hash, val_hash);
        let part_idx = self.plan.partition_for_hash(part_hash);
        let cur = usize::from(self.lens[part_idx]);
        self.buf[part_idx][cur] = DistinctPair::new(group_key, val, ph);
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.push_burst(part_idx, &self.buf[part_idx]);
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
    }

    /// Deduplicates `(group_key, val)` against `stream`'s 1-register
    /// consecutive-run cache, staging surviving pairs into the partition's SWWC
    /// slot and pre-admitting any block roll through `budget` before allocation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block exceeds the query memory pool.
    ///
    /// # Panics
    ///
    /// Never panics because `num_partitions` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[inline]
    pub(super) fn try_push(
        &mut self,
        group: (K, u64),
        value: (V, u64),
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (group_key, _) = group;
        let (val, _) = value;
        if let Some((lk, lv)) = self.staged_last
            && lk.eq_key(group_key, arena)
            && lv.eq_val(val, arena)
        {
            stream.consecutive_hits = stream.consecutive_hits.saturating_add(1);
            return Ok(());
        }
        self.try_push_skip_last(group, value, arena, stream, budget)?;
        self.staged_last = Some((group_key, val));
        Ok(())
    }

    /// Stages `(group_key, val)` into `stream`'s SWWC buffer after checking
    /// `LocalDedupFront`, skipping the 1-register consecutive-run comparison
    /// when the caller has already performed a cheaper integer-key adjacent
    /// check (e.g. `(dict_code, primitive_val)`). Callers must update
    /// [`Self::set_staged_last`] with the last pushed pair before
    /// [`Self::try_flush`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block or lazily allocating `LocalDedupFront` exceeds the
    /// query memory pool.
    ///
    /// # Panics
    ///
    /// Never panics because `num_partitions` and `DISTINCT_SWWC_BURST`
    /// are compile-time constants fitting in `usize` and `u8`.
    #[inline]
    pub(super) fn try_push_skip_last(
        &mut self,
        group: (K, u64),
        value: (V, u64),
        arena: &ByteArena,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let (group_key, group_hash) = group;
        let (val, val_hash) = value;
        let pair = DistinctPair::new(group_key, val, combine_pair_hash(group_hash, val_hash));
        if stream.dedup_front.slots.is_empty() {
            // Cold first-row path: pre-check any imminent block roll BEFORE
            // growing `dedup_front` so a boundary OOM leaves both unallocated.
            let part_hash = if stream.is_global {
                val_hash
            } else {
                group_hash
            };
            let part_idx = self.plan.partition_for_hash(part_hash);
            let cur = usize::from(self.lens[part_idx]);
            let active = &stream.active_parts[part_idx];
            let pending_block_bytes = ScatterBlockPolicy::for_plan::<DistinctPair<K, V>>(self.plan)
                .pending_block_bytes::<DistinctPair<K, V>>(
                    active.len(),
                    active.capacity(),
                    cur + 1,
                );
            if stream.dedup_front.try_absorb_with_reserve_hint(
                pair,
                arena,
                Some(budget),
                pending_block_bytes,
            )? {
                return Ok(());
            }
        } else if stream.dedup_front.try_absorb_warm(pair, arena) {
            return Ok(());
        }

        let part_hash = if stream.is_global {
            val_hash
        } else {
            group_hash
        };
        let part_idx = self.plan.partition_for_hash(part_hash);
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
            stream.try_push_burst(part_idx, &self.buf[part_idx], Some(budget))?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Updates the staged 1-register consecutive-run cache prior to
    /// [`Self::try_flush`].
    #[inline]
    pub(super) fn set_staged_last(&mut self, last: Option<(K, V)>) {
        if last.is_some() {
            self.staged_last = last;
        }
    }

    /// Flushes all partial-burst remainders into `stream`, pre-admitting any
    /// new block allocation through `budget` before allocating, and commits
    /// `self.staged_last` to `stream.last` only after all bursts succeed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// 8,192-pair block exceeds the query memory pool.
    #[inline]
    pub(super) fn try_flush(
        self,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                stream.try_push_burst(p, &self.buf[p][..n], Some(budget))?;
            }
        }
        stream.last = self.staged_last;
        self.buf.recycle(&mut stream.bursts);
        self.lens.recycle(&mut stream.lengths);
        stream.lengths.fill(0);
        Ok(())
    }

    /// Flushes all partial-burst remainders into `stream`.
    #[cfg(test)]
    #[inline]
    pub(crate) fn flush(self, stream: &mut DistinctWorkerStream<K, V>) {
        for (p, &cnt) in self.lens.iter().enumerate() {
            let n = usize::from(cnt);
            if n > 0 {
                stream.push_burst(p, &self.buf[p][..n]);
            }
        }
    }
}

/// One worker's isolated `COUNT(DISTINCT)` stream for a single distinct
/// aggregate and concrete value type `V`, using a bounded L2-resident
/// [`LocalDedupFront`] ahead of runtime-partitioned byte-sized radix blocks.
pub(crate) struct DistinctWorkerStream<K: MergeGroupKey, V: DistinctValue> {
    /// Runtime hash-partitioning plan shared across ingest and merge.
    pub(super) plan: PartitionPlan,
    /// Payload retained by this stream.
    pub(super) payload: PayloadStats,
    /// Wide staging reused across tiles.
    bursts: Vec<[DistinctPair<K, V>; DISTINCT_SWWC_BURST]>,
    /// Valid entries per burst.
    lengths: Vec<u8>,
    /// Whether this stream is for a global (`Empty` key) `COUNT(DISTINCT)`.
    is_global: bool,
    /// 1-register consecutive-run deduplication register.
    pub(super) last: Option<(K, V)>,
    /// Bounded worker-local hash-dedup front absorbing non-adjacent duplicates
    /// before SWWC scatter.
    pub(super) dedup_front: LocalDedupFront<K, V>,
    /// Completed blocks per distinct partition.
    pub(super) completed_parts: Vec<Vec<Vec<DistinctPair<K, V>>>>,
    /// Active block per distinct partition.
    pub(super) active_parts: Vec<Vec<DistinctPair<K, V>>>,
    /// Running total of heap bytes in `completed_parts` for `O(1)` accounting.
    completed_bytes: usize,
    /// Running total of heap bytes in `active_parts` for `O(1)` accounting.
    active_bytes: usize,
    /// Total pairs actually scattered into partition blocks after dedup front.
    pub(super) scattered_pairs: usize,
    /// Total consecutive-run duplicate pairs absorbed before SWWC scatter.
    pub(super) consecutive_hits: usize,
}

impl<K: MergeGroupKey, V: DistinctValue> DistinctWorkerStream<K, V> {
    /// Creates an empty isolated distinct stream sized for `plan`.
    #[must_use]
    pub(crate) fn new(plan: PartitionPlan, is_global: bool) -> Self {
        Self {
            plan,
            payload: PayloadStats::default(),
            bursts: Vec::new(),
            lengths: Vec::new(),
            is_global,
            last: None,
            dedup_front: LocalDedupFront::new(),
            completed_parts: Vec::new(),
            active_parts: Vec::new(),
            completed_bytes: 0,
            active_bytes: 0,
            scattered_pairs: 0,
            consecutive_hits: 0,
        }
    }

    /// Returns total local duplicate hits (consecutive-run cache + direct-mapped
    /// [`LocalDedupFront`]) absorbed by this stream.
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
            [DistinctPair::ZERO; DISTINCT_SWWC_BURST],
        )?;
        Ok(self)
    }

    /// Releases the worker-local [`LocalDedupFront`] buffers before merge.
    pub(super) fn release_dedup_front(&mut self) {
        self.dedup_front.release();
        self.bursts = Vec::new();
        self.lengths = Vec::new();
    }

    /// Appends a burst of `(K, V)` pairs to partition `part_idx`, pre-admitting
    /// any newly rolled fixed-capacity block through `budget` BEFORE allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new block
    /// exceeds the query memory pool; `self` remains unchanged on refusal.
    #[inline]
    fn try_push_burst(
        &mut self,
        part_idx: usize,
        pairs: &[DistinctPair<K, V>],
        budget: Option<&mut IngestBudget<'_>>,
    ) -> DataFusionResult<()> {
        let before_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        let res = append_scatter_burst_with_policy(
            &mut self.active_parts[part_idx],
            &mut self.completed_parts[part_idx],
            ScatterBlockPolicy::for_plan::<DistinctPair<K, V>>(self.plan),
            pairs,
            budget,
        );
        let after_active = self.active_parts[part_idx]
            .capacity()
            .saturating_mul(size_of::<DistinctPair<K, V>>());
        self.active_bytes = self
            .active_bytes
            .saturating_sub(before_active)
            .saturating_add(after_active);
        self.completed_bytes += res?;
        self.scattered_pairs = self.scattered_pairs.saturating_add(pairs.len());
        Ok(())
    }

    /// Test-only unbudgeted burst append used by radix scatter unit tests.
    #[cfg(test)]
    #[inline]
    pub(super) fn push_burst(&mut self, part_idx: usize, pairs: &[DistinctPair<K, V>]) {
        if self.active_parts.is_empty() {
            self.active_parts
                .resize_with(self.plan.num_partitions(), Vec::new);
            self.completed_parts
                .resize_with(self.plan.num_partitions(), Vec::new);
        }
        let _ = self.try_push_burst(part_idx, pairs, None);
    }

    /// Returns total heap bytes reserved across all runtime partition block
    /// lists plus the bounded [`LocalDedupFront`] in `O(1)`.
    #[inline]
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        #[cfg(test)]
        debug_assert_eq!(
            self.active_bytes,
            self.active_parts
                .iter()
                .map(|b| b.capacity().saturating_mul(size_of::<DistinctPair<K, V>>()))
                .sum::<usize>()
        );
        self.completed_bytes
            .saturating_add(size_of_val(self.completed_parts.as_slice()))
            .saturating_add(size_of_val(self.active_parts.as_slice()))
            .saturating_add(self.active_bytes)
            .saturating_add(
                self.bursts.capacity() * size_of::<[DistinctPair<K, V>; DISTINCT_SWWC_BURST]>()
                    + self.lengths.capacity(),
            )
            .saturating_add(self.dedup_front.allocated_bytes())
    }

    /// Finalizes all partitions and returns their block lists for merge handoff.
    pub(crate) fn finish(mut self) -> Vec<Vec<Vec<DistinctPair<K, V>>>> {
        for (p, active) in self.active_parts.into_iter().enumerate() {
            if !active.is_empty() {
                self.completed_parts[p].push(active);
            }
        }
        self.completed_parts
    }
}
