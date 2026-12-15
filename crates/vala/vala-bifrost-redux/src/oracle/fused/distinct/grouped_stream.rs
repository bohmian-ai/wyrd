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
    /// When `true`, pre-admits exact `needed` bytes without adding the
    /// speculative 8-block slab cushion (used during end-of-ingest drain).
    exact_only: bool,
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
            exact_only: false,
        }
    }

    /// Creates an exact-admission [`IngestBudget`] anchored at
    /// `current_allocated_bytes` without speculative slab-batch over-reserving.
    #[inline]
    pub(super) fn new_exact(
        reservation: &'a mut TrackedReservation,
        current_allocated_bytes: usize,
    ) -> Self {
        Self {
            reservation,
            accounted: current_allocated_bytes,
            exact_only: true,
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
            if self.exact_only {
                self.reservation.try_grow_to(needed)?;
            } else {
                // Amortize full scatter-block rolls (`~32 KiB` payload) in
                // 8-block slabs while capping small metadata/progressive-block
                // cushions at 1 block so small governed workloads never inflate
                // peak by 256 KiB on a tiny growth, falling back to exact
                // `needed` on tight pools.
                let cushion = if delta >= crate::oracle::hash_partition::SCATTER_BLOCK_BYTES / 2 {
                    crate::oracle::hash_partition::SCATTER_BLOCK_BYTES * 8
                } else {
                    crate::oracle::hash_partition::SCATTER_BLOCK_BYTES
                };
                let batch_target = needed.max(self.reservation.reserved().saturating_add(cushion));
                if self.reservation.try_grow_to(batch_target).is_err() {
                    self.reservation.try_grow_to(needed)?;
                }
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

/// Sentinel `u16` partition index denoting an empty slot in
/// [`DictLocalDedupFront`].
pub(super) const DEDUP_EMPTY_PART_U16: u16 = u16::MAX;

/// Outcome of probing or inserting one pair into a bounded 2-way LRU local
/// pair accumulator.
pub(super) enum DedupInsertOutcome<P> {
    /// Pair matched an existing resident slot (duplicate absorbed).
    Hit,
    /// Pair was retained in an empty slot (no scatter write needed).
    Retained,
    /// Both ways in the bucket were occupied; the LRU occupant was evicted and
    /// must be emitted to SWWC scatter.
    Evicted(P),
    /// Adaptive bypass mode is active; caller should emit the incoming pair
    /// directly behind consecutive-run collapse.
    Bypass,
}

/// One slot inside a worker's fixed-size 2-way LRU [`LocalDedupFront`].
///
/// Matches the exact size of [`DistinctPair<K, V>`] (`24 B` for integer keys,
/// `48 B` for composite keys) by using `hash == 0` as the empty-slot sentinel
/// and deriving partition indices from precomputed inline hashes on eviction
/// or drain.
#[derive(Clone, Copy)]
pub(super) struct DirectDedupSlot<K: MergeGroupKey, V: DistinctValue> {
    /// Non-zero 64-bit mixed pair hash (`0` denotes an empty slot).
    hash: u64,
    /// Resident group key.
    key: K,
    /// Resident distinct value.
    val: V,
}

impl<K: MergeGroupKey, V: DistinctValue> DirectDedupSlot<K, V> {
    /// Empty slot sentinel.
    const EMPTY: Self = Self {
        hash: 0,
        key: K::ZERO,
        val: V::ZERO,
    };

    /// Reconstructs `(DistinctPair<K, V>, part_idx)` for an occupied slot.
    #[inline]
    fn into_pair_and_part(
        self,
        global_part: Option<u16>,
        plan: PartitionPlan,
        arena: &ByteArena,
    ) -> (DistinctPair<K, V>, usize) {
        let part_idx = global_part.map_or_else(
            || {
                let dummy_hasher = LocalByteHasher::with_seed(0);
                plan.partition_for_hash(self.key.hash_key(arena, &dummy_hasher))
            },
            usize::from,
        );
        (DistinctPair::new(self.key, self.val, self.hash), part_idx)
    }
}

/// Fixed-size L2-resident 2-way LRU worker-local pair accumulator sitting
/// ahead of SWWC scatter in [`DistinctWorkerStream`].
///
/// Lazily allocates [`LOCAL_DEDUP_DIRECT_SLOTS`] slots on the first pair
/// (strictly pre-admitted against `ingest_reservation`). Pairs are retained in
/// their 2-way bucket until evicted by a collision or drained at ingest end,
/// avoiding scatter writes for non-evicted pairs. After
/// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`] consecutive misses, enters adaptive
/// bypass mode for [`LOCAL_DEDUP_REPROBE_INTERVAL`] pairs (skipping table
/// probes while preserving consecutive-run collapse) before re-opening a
/// [`LOCAL_DEDUP_REPROBE_WINDOW`]-pair probe window so skewed runs re-engage
/// automatically.
pub(super) struct LocalDedupFront<K: MergeGroupKey, V: DistinctValue> {
    /// Lazily allocated 2-way bucketed table (`0` or [`LOCAL_DEDUP_DIRECT_SLOTS`]).
    pub(super) slots: Vec<DirectDedupSlot<K, V>>,
    /// Parallel `u16` partition index per slot populated only for global
    /// (`is_global = true`) streams; stays empty (`0` bytes) for grouped streams.
    global_parts: Vec<u16>,
    /// Consecutive misses since the last hit (triggers bypass at
    /// [`LOCAL_DEDUP_BYPASS_MISS_STREAK`]).
    miss_streak: u32,
    /// Remaining pairs to skip probing while in adaptive bypass mode (`0` when active).
    bypass_remaining: u32,
    /// Number of non-adjacent duplicate pairs absorbed before SWWC scatter.
    pub(super) hits: usize,
    /// Number of live resident pairs currently retained in `self.slots`.
    pub(super) occupied: usize,
    /// Number of 2-way LRU slot evictions emitted to SWWC scatter.
    #[cfg(test)]
    pub(super) evictions: usize,
    /// Number of pairs that completely skipped table probing because adaptive
    /// bypass mode was active.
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
            global_parts: Vec::new(),
            miss_streak: 0,
            bypass_remaining: 0,
            hits: 0,
            occupied: 0,
            #[cfg(test)]
            evictions: 0,
            #[cfg(test)]
            probes_skipped: 0,
        }
    }

    /// Computes the aligned 2-way bucket start index (`even`) for `pair_hash`.
    #[inline]
    fn bucket_start(pair_hash: u64) -> usize {
        usize::try_from(pair_hash & ((LOCAL_DEDUP_DIRECT_SLOTS - 2) as u64))
            .expect("2-way dedup bucket index fits in usize")
    }

    /// Records a miss and enters adaptive bypass mode once `miss_streak`
    /// reaches [`LOCAL_DEDUP_BYPASS_MISS_STREAK`].
    #[inline]
    fn record_miss(&mut self) {
        self.miss_streak = self.miss_streak.saturating_add(1);
        if self.miss_streak >= LOCAL_DEDUP_BYPASS_MISS_STREAK {
            self.bypass_remaining = LOCAL_DEDUP_REPROBE_INTERVAL;
        }
    }

    /// Fast warm-path 2-way LRU probe/retain/evict once `self.slots` is
    /// initialized.
    #[inline]
    fn probe_or_evict_warm(
        &mut self,
        pair: DistinctPair<K, V>,
        global_part: Option<u16>,
        arena: &ByteArena,
    ) -> DedupInsertOutcome<(DirectDedupSlot<K, V>, Option<u16>)> {
        if pair.pair_hash == 0 {
            return DedupInsertOutcome::Bypass;
        }
        if self.bypass_remaining > 0 {
            self.bypass_remaining -= 1;
            #[cfg(test)]
            {
                self.probes_skipped = self.probes_skipped.saturating_add(1);
            }
            if self.bypass_remaining == 0 {
                self.miss_streak = LOCAL_DEDUP_BYPASS_MISS_STREAK - LOCAL_DEDUP_REPROBE_WINDOW;
            }
            return DedupInsertOutcome::Bypass;
        }
        let ph = pair.pair_hash;
        let s0 = Self::bucket_start(ph);
        let s1 = s0 + 1;
        let slot0 = self.slots[s0];
        if slot0.hash == 0 {
            self.slots[s0] = DirectDedupSlot {
                hash: ph,
                key: pair.key,
                val: pair.val,
            };
            if let Some(p) = global_part {
                self.global_parts[s0] = p;
            }
            self.occupied = self.occupied.saturating_add(1);
            self.record_miss();
            return DedupInsertOutcome::Retained;
        }
        if slot0.hash == ph
            && slot0.key.eq_key(pair.key, arena)
            && slot0.val.eq_val(pair.val, arena)
        {
            self.miss_streak = 0;
            self.hits = self.hits.saturating_add(1);
            return DedupInsertOutcome::Hit;
        }
        let slot1 = self.slots[s1];
        if slot1.hash == 0 {
            self.slots[s1] = DirectDedupSlot {
                hash: ph,
                key: pair.key,
                val: pair.val,
            };
            if let Some(p) = global_part {
                self.global_parts[s1] = p;
            }
            self.occupied = self.occupied.saturating_add(1);
            self.record_miss();
            return DedupInsertOutcome::Retained;
        }
        if slot1.hash == ph
            && slot1.key.eq_key(pair.key, arena)
            && slot1.val.eq_val(pair.val, arena)
        {
            self.slots[s0] = slot1;
            self.slots[s1] = slot0;
            if global_part.is_some() {
                self.global_parts.swap(s0, s1);
            }
            self.miss_streak = 0;
            self.hits = self.hits.saturating_add(1);
            return DedupInsertOutcome::Hit;
        }
        let evicted_part = if let Some(p) = global_part {
            let old_p1 = self.global_parts[s1];
            self.global_parts[s1] = self.global_parts[s0];
            self.global_parts[s0] = p;
            Some(old_p1)
        } else {
            None
        };
        self.slots[s1] = slot0;
        self.slots[s0] = DirectDedupSlot {
            hash: ph,
            key: pair.key,
            val: pair.val,
        };
        #[cfg(test)]
        {
            self.evictions = self.evictions.saturating_add(1);
        }
        self.record_miss();
        DedupInsertOutcome::Evicted((slot1, evicted_part))
    }

    /// Lazily pre-admits and allocates [`LOCAL_DEDUP_DIRECT_SLOTS`] slots on
    /// the first pair and retains `pair` inside its home bucket without
    /// emitting to SWWC scatter.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if allocating the
    /// bounded table exceeds `budget`; `self` remains unchanged on refusal.
    #[inline]
    fn init_and_retain(
        &mut self,
        pair: DistinctPair<K, V>,
        global_part: Option<u16>,
        budget: Option<&mut IngestBudget<'_>>,
    ) -> DataFusionResult<()> {
        let per_slot =
            size_of::<DirectDedupSlot<K, V>>().saturating_add(if global_part.is_some() {
                size_of::<u16>()
            } else {
                0
            });
        let front_bytes = LOCAL_DEDUP_DIRECT_SLOTS.saturating_mul(per_slot);
        if let Some(b) = budget {
            b.pre_admit(front_bytes)?;
        }
        self.slots = vec![DirectDedupSlot::EMPTY; LOCAL_DEDUP_DIRECT_SLOTS];
        if global_part.is_some() {
            self.global_parts = vec![DEDUP_EMPTY_PART_U16; LOCAL_DEDUP_DIRECT_SLOTS];
        }
        let s0 = Self::bucket_start(pair.pair_hash);
        self.slots[s0] = DirectDedupSlot {
            hash: pair.pair_hash,
            key: pair.key,
            val: pair.val,
        };
        if let Some(p) = global_part {
            self.global_parts[s0] = p;
        }
        self.occupied = 1;
        self.miss_streak = 1;
        Ok(())
    }

    /// Drops all heap buffers retained by this dedup front before merge starts.
    fn release(&mut self) {
        debug_assert_eq!(
            self.occupied, 0,
            "LocalDedupFront must be drained before release"
        );
        self.slots = Vec::new();
        self.global_parts = Vec::new();
        self.occupied = 0;
        self.miss_streak = 0;
        self.bypass_remaining = 0;
    }

    /// Estimates heap bytes currently retained by this dedup front in `O(1)`.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.slots
            .capacity()
            .saturating_mul(size_of::<DirectDedupSlot<K, V>>())
            .saturating_add(
                self.global_parts
                    .capacity()
                    .saturating_mul(size_of::<u16>()),
            )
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

    /// Records variable-width payload metadata for a non-duplicate distinct
    /// value accepted by `stream` (immediately upon first retention or bypass
    /// so `Partial` merge sizing sees exact payload stats before drain).
    #[inline]
    fn record_payload(val: V, arena: &ByteArena, stream: &mut DistinctWorkerStream<K, V>) {
        let bytes = val.scalar_extra_heap_bytes(arena);
        if bytes > 0 {
            stream.payload.include(PayloadStats {
                largest: bytes,
                total: bytes,
            });
        }
    }

    /// Stages one surviving or evicted `pair` into `part_idx`'s SWWC burst
    /// buffer and flushes full bursts.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new block
    /// exceeds `budget`.
    #[inline]
    fn stage_pair(
        &mut self,
        pair: DistinctPair<K, V>,
        part_idx: usize,
        stream: &mut DistinctWorkerStream<K, V>,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        let cur = usize::from(self.lens[part_idx]);
        self.buf[part_idx][cur] = pair;
        if cur + 1 == DISTINCT_SWWC_BURST {
            stream.try_push_burst(part_idx, &self.buf[part_idx], Some(budget))?;
            self.lens[part_idx] = 0;
        } else {
            self.lens[part_idx] = u8::try_from(cur + 1).expect("burst fits in u8");
        }
        Ok(())
    }

    /// Probes or retains `(group_key, val)` in `stream`'s 2-way LRU
    /// [`LocalDedupFront`], emitting only evicted occupants (or bypass pairs)
    /// into `stream`'s SWWC buffer. Skips the 1-register consecutive-run
    /// comparison when the caller already verified inequality via integer
    /// registers. Callers must update [`Self::set_staged_last`] with the last
    /// pushed pair before [`Self::try_flush`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if rolling a new
    /// scatter block or lazily allocating [`LocalDedupFront`] exceeds the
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
        let global_part = stream.is_global.then(|| {
            u16::try_from(self.plan.partition_for_hash(val_hash))
                .expect("partition index fits in u16")
        });
        if stream.dedup_front.slots.is_empty() {
            if pair.pair_hash == 0 {
                Self::record_payload(val, arena, stream);
                let part_idx = global_part
                    .map_or_else(|| self.plan.partition_for_hash(group_hash), usize::from);
                return self.stage_pair(pair, part_idx, stream, budget);
            }
            stream
                .dedup_front
                .init_and_retain(pair, global_part, Some(budget))?;
            Self::record_payload(val, arena, stream);
            return Ok(());
        }
        match stream
            .dedup_front
            .probe_or_evict_warm(pair, global_part, arena)
        {
            DedupInsertOutcome::Hit => Ok(()),
            DedupInsertOutcome::Retained => {
                Self::record_payload(val, arena, stream);
                Ok(())
            }
            DedupInsertOutcome::Evicted((evicted, ev_global_part)) => {
                Self::record_payload(val, arena, stream);
                let (ev_pair, ev_part) =
                    evicted.into_pair_and_part(ev_global_part, self.plan, arena);
                self.stage_pair(ev_pair, ev_part, stream, budget)
            }
            DedupInsertOutcome::Bypass => {
                Self::record_payload(val, arena, stream);
                let part_idx = global_part
                    .map_or_else(|| self.plan.partition_for_hash(group_hash), usize::from);
                self.stage_pair(pair, part_idx, stream, budget)
            }
        }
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

    /// Returns the number of live pairs currently retained inside
    /// [`LocalDedupFront`] awaiting eviction or end-of-ingest drain.
    #[inline]
    #[must_use]
    pub(super) const fn resident_dedup_pairs(&self) -> usize {
        self.dedup_front.occupied
    }

    /// Drains all surviving pairs retained in [`LocalDedupFront`] into their
    /// target partition blocks through `budget`, then drops the dedup table
    /// and releases its transient bytes from `budget`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admitting destination
    /// scatter blocks exceeds `budget`; restores any undrained slots on error.
    pub(super) fn drain_dedup_front(
        &mut self,
        arena: &ByteArena,
        budget: &mut IngestBudget<'_>,
    ) -> DataFusionResult<()> {
        if self.dedup_front.occupied == 0 {
            let front_bytes = self.dedup_front.allocated_bytes();
            self.dedup_front.release();
            budget.release_transient(front_bytes);
            return Ok(());
        }
        let mut stage = DistinctSwwcStage::from_stream(self.prepare_stage(budget)?);
        let mut slots = std::mem::take(&mut self.dedup_front.slots);
        let global_parts = std::mem::take(&mut self.dedup_front.global_parts);
        let front_bytes = slots
            .capacity()
            .saturating_mul(size_of::<DirectDedupSlot<K, V>>())
            .saturating_add(global_parts.capacity().saturating_mul(size_of::<u16>()));
        for (idx, slot) in slots.iter_mut().enumerate() {
            if slot.hash != 0 {
                let gp = global_parts.get(idx).copied();
                let (pair, part_idx) = slot.into_pair_and_part(gp, self.plan, arena);
                if let Err(err) = stage.stage_pair(pair, part_idx, self, budget) {
                    self.dedup_front.slots = slots;
                    self.dedup_front.global_parts = global_parts;
                    return Err(err);
                }
                slot.hash = 0;
                self.dedup_front.occupied = self.dedup_front.occupied.saturating_sub(1);
            }
        }
        if let Err(err) = stage.try_flush(self, budget) {
            self.dedup_front.slots = slots;
            self.dedup_front.global_parts = global_parts;
            return Err(err);
        }
        drop(slots);
        drop(global_parts);
        self.dedup_front.occupied = 0;
        self.dedup_front.miss_streak = 0;
        self.dedup_front.bypass_remaining = 0;
        budget.release_transient(front_bytes);
        Ok(())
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
