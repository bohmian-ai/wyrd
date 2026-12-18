/// Compact 1-bit-per-key duplicate tracker (`seen_once` = 0, `seen_twice+` = 1)
/// avoiding an 8-byte `u64` frequency table in Pass 1 (`twopass_bare`).
#[derive(Default)]
struct DupBitset {
    words: Vec<u64>,
}

impl DupBitset {
    /// Ensures bit `slot` is addressable and sets it to `is_dup`.
    #[inline]
    fn push_bit(&mut self, slot: usize, is_dup: bool) {
        let word_idx = slot >> 6;
        if word_idx >= self.words.len() {
            self.words.resize(word_idx + 1, 0);
        }
        if is_dup {
            self.words[word_idx] |= 1_u64 << (slot & 63);
        }
    }

    /// Marks `slot` as seen at least twice (`duplicate = true`).
    #[inline]
    fn mark_dup(&mut self, slot: usize) {
        self.words[slot >> 6] |= 1_u64 << (slot & 63);
    }

    /// Returns `true` when `slot` has been observed at least twice.
    #[inline]
    fn is_dup(&self, slot: usize) -> bool {
        let word_idx = slot >> 6;
        word_idx < self.words.len() && (self.words[word_idx] & (1_u64 << (slot & 63))) != 0
    }

    /// Returns bytes currently allocated by this bitset.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.words.capacity().saturating_mul(size_of::<u64>())
    }

    /// Estimates backing bytes required for `cap` keys.
    #[inline]
    fn estimate_bytes(cap: usize) -> usize {
        cap.div_ceil(64).saturating_mul(size_of::<u64>())
    }
}

/// Fixed-width primitive Pass-1 scalar key (`i64` or `u64`) supporting
/// canonical 8-byte raw encoding and order-preserving XOR masking for
/// single-branch [`Pass1TopKFloor`] rejection.
trait Pass1ScalarKey: Copy + Ord {
    /// Converts `self` to its canonical 8-byte raw `u64` representation.
    fn to_raw_u64(self) -> u64;

    /// Returns the XOR mask that maps `self.to_raw_u64()` to an unsigned
    /// ascending order key (`0` = best, `u64::MAX` = worst) for `descending`.
    fn order_flip_mask(descending: bool) -> u64;
}

impl Pass1ScalarKey for i64 {
    #[inline]
    fn to_raw_u64(self) -> u64 {
        self.cast_unsigned()
    }

    #[inline]
    fn order_flip_mask(descending: bool) -> u64 {
        const SIGN_BIT: u64 = 1_u64 << 63;
        if descending {
            SIGN_BIT ^ u64::MAX
        } else {
            SIGN_BIT
        }
    }
}

impl Pass1ScalarKey for u64 {
    #[inline]
    fn to_raw_u64(self) -> u64 {
        self
    }

    #[inline]
    fn order_flip_mask(descending: bool) -> u64 {
        if descending { u64::MAX } else { 0 }
    }
}

/// Bounded per-worker (and global) top-`K` distinct scalar key tracker used as
/// the Pass-1 singleton floor.
///
/// Stores retained keys in a contiguous sorted [`Vec<T>`] (ascending for
/// `Asc`/`Unspecified`, descending for `Desc`) so exact heap capacity is
/// `keys.capacity() * size_of::<T>()` with zero hidden node allocations. Once
/// full (`keys.len() == limit`), [`Self::should_consider_raw`] XORs the raw key
/// with [`Self::flip_mask`] and compares against the cached unsigned worst key
/// [`Self::fast_threshold`] in a single predicted-not-taken branch per run.
struct Pass1TopKFloor<T: Pass1ScalarKey> {
    /// Maximum number of distinct candidate keys retained (`limit + offset`).
    limit: usize,
    /// `true` when keeping the `limit` largest keys (`SecondaryScalarOrder::Desc`).
    descending: bool,
    /// Precomputed XOR mask mapping `val.to_raw_u64()` into ascending unsigned
    /// order (`0` = best, `u64::MAX` = worst) so [`Self::should_consider_raw`]
    /// avoids branching on [`Self::descending`].
    flip_mask: u64,
    /// Cached order-mapped worst key currently retained once `keys.len() == limit`
    /// (`u64::MAX` while open; `0` when `limit == 0`).
    fast_threshold: u64,
    /// `true` while `limit > 0 && keys.len() < limit` so even the maximum
    /// order-mapped key (`u64::MAX`) enters before the floor fills; `false`
    /// once full or when `limit == 0`.
    open: bool,
    /// Contiguous sorted distinct candidate keys (`keys.len() <= limit`).
    keys: Vec<T>,
}

impl<T: Pass1ScalarKey> Pass1TopKFloor<T> {
    /// Creates an empty top-`limit` distinct scalar key floor for `order`.
    #[must_use]
    fn new(limit: usize, order: SecondaryScalarOrder) -> Self {
        let descending = matches!(order, SecondaryScalarOrder::Desc { .. });
        let open = limit > 0;
        Self {
            limit,
            descending,
            flip_mask: T::order_flip_mask(descending),
            fast_threshold: if open { u64::MAX } else { 0 },
            open,
            keys: Vec::new(),
        }
    }

    /// Creates an empty top-`limit` distinct scalar key floor pre-sized to
    /// `initial_cap.min(limit)` elements (caller must pre-admit the capacity).
    #[must_use]
    fn with_capacity(limit: usize, initial_cap: usize, order: SecondaryScalarOrder) -> Self {
        let descending = matches!(order, SecondaryScalarOrder::Desc { .. });
        let open = limit > 0;
        Self {
            limit,
            descending,
            flip_mask: T::order_flip_mask(descending),
            fast_threshold: if open { u64::MAX } else { 0 },
            open,
            keys: Vec::with_capacity(initial_cap.min(limit)),
        }
    }

    /// Returns the number of distinct candidate keys currently retained.
    #[inline]
    #[must_use]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns exact heap bytes currently allocated by [`Self::keys`].
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.keys.capacity().saturating_mul(size_of::<T>())
    }

    /// Fast hot-path predicate returning `true` only when the raw 8-byte key
    /// `raw` might enter the top-`limit` distinct set, using a single branch
    /// against the cached order-mapped threshold.
    #[inline]
    #[must_use]
    fn should_consider_raw(&self, raw: u64) -> bool {
        let ordered = raw ^ self.flip_mask;
        (ordered < self.fast_threshold) | self.open
    }

    /// Fast hot-path predicate returning `true` only when `val` might enter
    /// the top-`limit` distinct set.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn should_consider(&self, val: T) -> bool {
        self.should_consider_raw(val.to_raw_u64())
    }

    /// Refreshes [`Self::fast_threshold`] and clears [`Self::open`] once
    /// [`Self::keys`] reaches [`Self::limit`].
    #[inline]
    fn refresh_fast_threshold(&mut self) {
        if let Some(&worst) = self.keys.last() {
            self.fast_threshold = worst.to_raw_u64() ^ self.flip_mask;
            self.open = false;
        }
    }

    /// Locates `val` in [`Self::keys`] according to [`Self::descending`].
    #[inline]
    fn search(&self, val: T) -> Result<usize, usize> {
        if self.descending {
            self.keys.binary_search_by(|k| val.cmp(k))
        } else {
            self.keys.binary_search(&val)
        }
    }

    /// Inserts `val` into the bounded distinct top-`limit` set when `self.keys`
    /// already has spare capacity or is already full at `self.limit`.
    fn insert_preallocated(&mut self, val: T) {
        if self.limit == 0 {
            return;
        }
        let Err(pos) = self.search(val) else {
            return;
        };
        if self.keys.len() < self.limit {
            self.keys.insert(pos, val);
            if self.keys.len() == self.limit {
                self.refresh_fast_threshold();
            }
        } else if pos < self.limit {
            let _ = self.keys.pop();
            self.keys.insert(pos, val);
            self.refresh_fast_threshold();
        }
    }

    /// Inserts `val` into the bounded distinct top-`limit` set, pre-admitting
    /// coexisting old + new capacity on `reservation` (relative to `base_bytes`
    /// of sibling allocations governed by the same reservation) before growing
    /// [`Self::keys`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` refuses
    /// projected growth of [`Self::keys`].
    fn try_insert(
        &mut self,
        val: T,
        reservation: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.limit == 0 {
            return Ok(());
        }
        let Err(pos) = self.search(val) else {
            return Ok(());
        };
        if self.keys.len() < self.limit {
            if self.keys.len() == self.keys.capacity() {
                let old_cap = self.keys.capacity();
                let new_cap = if old_cap == 0 {
                    self.limit.min(16)
                } else {
                    old_cap.saturating_mul(2).min(self.limit)
                };
                let peak = base_bytes.saturating_add(
                    old_cap
                        .saturating_add(new_cap)
                        .saturating_mul(size_of::<T>()),
                );
                reservation.sync(peak)?;
                self.keys
                    .reserve_exact(new_cap.saturating_sub(self.keys.len()));
                self.keys.insert(pos, val);
                reservation.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
            } else {
                self.keys.insert(pos, val);
            }
            if self.keys.len() == self.limit {
                self.refresh_fast_threshold();
            }
        } else if pos < self.limit {
            let _ = self.keys.pop();
            self.keys.insert(pos, val);
            self.refresh_fast_threshold();
        }
        Ok(())
    }

    /// Consumes this floor and yields its retained distinct candidate keys.
    fn into_iter(self) -> std::vec::IntoIter<T> {
        self.keys.into_iter()
    }
}

/// Number of 8-byte raw keys per governed [`RegionDepot`]-backed Pass-1 scatter
/// block when `num_partitions <= 128` (`4_096 * 8 = 32 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `4 MiB`
/// per worker).
const PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS: usize = 4_096;

/// Number of 8-byte raw keys per governed [`RegionDepot`]-backed Pass-1 scatter
/// block when `128 < num_partitions <= 512` (`2_048 * 8 = 16 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `8 MiB`
/// per worker).
const PASS1_SCATTER_BLOCK_ELEMS_MEDIUM_PARTS: usize = 2_048;

/// Number of 8-byte raw keys per governed [`RegionDepot`]-backed Pass-1 scatter
/// block when `num_partitions > 512` (`1_024 * 8 = 8 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `16 MiB`
/// per worker at 2,048 partitions).
const PASS1_SCATTER_BLOCK_ELEMS_LARGE_PARTS: usize = 1_024;

/// Selects the power-of-two governed [`RegionDepot`] block length (in `u64`
/// elements) for [`Pass1PrimScatter`] from `num_partitions`.
///
/// Every returned element count maps to an exact power-of-two [`RegionDepot`]
/// size class (`32 KiB` for `<= 128` partitions, `16 KiB` for `<= 512`
/// partitions, `8 KiB` for `> 512` partitions), reducing block-allocation and
/// depot-lock turnover while keeping per-worker tail residency bounded.
#[inline]
#[must_use]
const fn pass1_scatter_block_elems(num_partitions: usize) -> usize {
    if num_partitions <= 128 {
        PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS
    } else if num_partitions <= 512 {
        PASS1_SCATTER_BLOCK_ELEMS_MEDIUM_PARTS
    } else {
        PASS1_SCATTER_BLOCK_ELEMS_LARGE_PARTS
    }
}

/// One `block_elems`-sized sub-slice inside a worker-owned [`Pass1SlabPool`].
#[derive(Clone, Copy, Debug)]
struct Pass1BlockSpan {
    /// Index of the owning slab inside [`Pass1SlabPool::slabs`].
    slab_idx: u32,
    /// Starting word offset inside `slabs[slab_idx]`.
    start: u32,
    /// Number of valid `u64` keys written into this block span (`<= block_elems`).
    len: u32,
}

/// Worker-owned reservation-backed slab pool subdivided into `block_elems`
/// partition blocks for [`Pass1PrimScatter`].
///
/// Slabs are leased from the query pool's governed [`RegionDepot`] via
/// [`RegionDepot::try_take_initialized_u64_bounded`] with progressive sizing
/// (`4 -> 8 -> 16 -> ...` blocks up to `1 MiB` per slab) so small scans keep
/// capacity proportional to touched partitions while large scans amortize
/// allocation and depot lock overhead across up to 128 blocks per slab.
struct Pass1SlabPool {
    /// Worker-owned initialized slabs (`Vec<u64>`), returned via
    /// [`RegionDepot::put_initialized_u64s`] on drop.
    slabs: Vec<Vec<u64>>,
    /// Partition block capacity in `u64` elements (`4_096`, `2_048`, or `1_024`).
    block_elems: usize,
    /// Next unallocated `block_elems`-aligned word offset inside the active slab.
    cursor_words: usize,
    /// Usable `block_elems`-multiple word capacity of the active slab.
    active_cap_words: usize,
    /// Sum of `slab.capacity()` (in `u64` elements) across [`Self::slabs`].
    total_slab_cap: usize,
    /// Governed depot slabs are leased from and parked back into.
    region: Arc<RegionDepot>,
}

impl Pass1SlabPool {
    /// Maximum target byte size (`1 MiB`) for a single Pass-1 scatter slab.
    const MAX_SLAB_BYTES: usize = 1 << 20;

    /// Creates an empty slab pool subdividing into `block_elems`-word blocks
    /// leased from `region`.
    #[inline]
    fn new(block_elems: usize, region: Arc<RegionDepot>) -> Self {
        Self {
            slabs: Vec::new(),
            block_elems,
            cursor_words: 0,
            active_cap_words: 0,
            total_slab_cap: 0,
            region,
        }
    }

    /// Returns exact heap bytes held by [`Self::slabs`] and their backing storage.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.slabs
            .capacity()
            .saturating_mul(size_of::<Vec<u64>>())
            .saturating_add(self.total_slab_cap.saturating_mul(size_of::<u64>()))
    }

    /// Returns `true` when the active slab has room for another `block_elems` block.
    #[inline]
    fn has_free_block(&self) -> bool {
        self.cursor_words.saturating_add(self.block_elems) <= self.active_cap_words
    }

    /// Subdivides and returns the next `(slab_idx, start_word)` block from the
    /// active slab (caller must verify [`Self::has_free_block`]).
    #[inline]
    fn bump_block(&mut self) -> (u32, u32) {
        let slab_idx = u32::try_from(self.slabs.len() - 1).expect("slab idx fits in u32");
        let start = u32::try_from(self.cursor_words).expect("slab offset fits in u32");
        self.cursor_words = self.cursor_words.saturating_add(self.block_elems);
        (slab_idx, start)
    }

    /// Returns the target block count for the next slab allocation (`4..=128`,
    /// capped at [`Self::MAX_SLAB_BYTES`]).
    #[inline]
    fn next_slab_blocks(&self) -> usize {
        let max_blocks =
            (Self::MAX_SLAB_BYTES / (self.block_elems.saturating_mul(size_of::<u64>()))).max(1);
        let shift = u32::try_from(self.slabs.len().min(5)).unwrap_or(5);
        (4_usize << shift).min(max_blocks)
    }

    /// Appends `slab` and updates active cursor bounds and [`Self::total_slab_cap`].
    #[inline]
    fn push_slab(&mut self, slab: Vec<u64>) {
        let usable = (slab.len() / self.block_elems).saturating_mul(self.block_elems);
        self.total_slab_cap = self.total_slab_cap.saturating_add(slab.capacity());
        self.slabs.push(slab);
        self.cursor_words = 0;
        self.active_cap_words = usable;
    }

    /// Returns a slice view over `span`.
    #[cfg(test)]
    #[inline]
    fn span_slice(&self, span: Pass1BlockSpan) -> &[u64] {
        let s = span.start as usize;
        &self.slabs[span.slab_idx as usize][s..s + span.len as usize]
    }
}

impl Drop for Pass1SlabPool {
    /// Returns all worker-owned slabs back to the governed [`RegionDepot`]
    /// via a single batched [`RegionDepot::put_initialized_u64s`] call on drop.
    fn drop(&mut self) {
        if !self.slabs.is_empty() {
            self.region
                .put_initialized_u64s(std::mem::take(&mut self.slabs));
        }
    }
}

/// One radix partition's active tail-block write cursor inside
/// [`Pass1PrimScatter`].
///
/// Holds only the four fields [`Pass1PrimScatter::record_run`] reads on every
/// run, so all `2,048` per-worker cursors (`12 B` each, `24 KiB`) stay
/// L1-resident during scatter. Retired block spans live in the parallel cold
/// [`Pass1PrimScatter::retired`] spine, which only block rollover and drain
/// touch.
#[derive(Clone, Copy)]
struct Pass1PrimShard {
    /// Index of the slab holding the active tail block (`u32::MAX` when unset).
    slab: u32,
    /// Word offset inside `slabs[slab]` where the active tail block starts.
    start: u32,
    /// Number of valid `u64` keys currently in the active tail block (`<= cap`).
    len: u16,
    /// Capacity of the active tail block in `u64` elements (`0` or `block_elems`).
    cap: u16,
}

impl Default for Pass1PrimShard {
    #[inline]
    fn default() -> Self {
        Self {
            slab: u32::MAX,
            start: 0,
            len: 0,
            cap: 0,
        }
    }
}

impl Pass1PrimShard {
    /// Returns the active tail block as a span, or `None` when it is empty.
    #[inline]
    fn active_span(self) -> Option<Pass1BlockSpan> {
        (self.len > 0).then(|| Pass1BlockSpan {
            slab_idx: self.slab,
            start: self.start,
            len: u32::from(self.len),
        })
    }
}

/// Bare 8-byte key scatter buffer for one Pass-1 worker over fixed-width
/// primitive scalar keys (`i64` / `u64`).
///
/// Workers collapse consecutive identical scalar runs in a register and emit
/// the raw 8-byte `u64` key ONCE for `run_len == 1` or TWICE for
/// `run_len >= 2` directly into L2-sized radix partitions subdivided out of
/// worker-owned reservation-backed [`Pass1SlabPool`] regions (`32 KiB`, `16 KiB`,
/// or `8 KiB` blocks; zero per-block heap allocations, zero geometric
/// doubling/copying, zero hash vector, zero duplicate bitmap), while maintaining
/// a bounded [`Pass1TopKFloor<T>`] for tie-break-safe singleton admission.
struct Pass1PrimScatter<T: Pass1ScalarKey> {
    /// Per-partition hot tail-block cursors (`shards.len() == num_partitions`).
    shards: Vec<Pass1PrimShard>,
    /// Per-partition completely filled block spans retired from [`Self::shards`]
    /// (`retired.len() == num_partitions`), kept apart so the hot cursors stay
    /// compact.
    retired: Vec<Vec<Pass1BlockSpan>>,
    /// Partition-count-adaptive block length in `u64` elements (`4_096`, `2_048`, or `1_024`).
    block_elems: usize,
    /// Sum of `retired[part].capacity()` (in [`Pass1BlockSpan`] slots) across [`Self::retired`].
    total_full_spine_cap: usize,
    /// Power-of-two partition mask (`shards.len() - 1`).
    part_mask: usize,
    /// Per-worker bounded top-`K` distinct scalar key floor.
    floor: Pass1TopKFloor<T>,
    /// `true` if this worker observed at least one SQL `NULL` scalar key.
    has_null: bool,
    /// Worker-owned reservation-backed slabs subdivided into [`Self::block_elems`]
    /// blocks. Declared BEFORE [`Self::reservation`] so on early drop slabs
    /// park in the governed `RegionDepot` strictly before their charge releases.
    slabs: Pass1SlabPool,
    /// Query memory-pool reservation governing [`Self::shards`], [`Self::slabs`],
    /// and [`Self::floor`].
    reservation: FusedReservation,
}

impl<T: Pass1ScalarKey> Pass1PrimScatter<T> {
    /// Creates an empty bare scatter state with `num_partitions` radix shards
    /// and partition-count-adaptive block sizing, pre-admitting the outer shard
    /// header vector against `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// outer shard vector allocation.
    fn try_new(
        num_partitions: usize,
        retention_bound: usize,
        order: SecondaryScalarOrder,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let block_elems = pass1_scatter_block_elems(p);
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_scatter", pool);
        reservation.sync_exact(Self::header_bytes(p))?;
        let shards = vec![Pass1PrimShard::default(); p];
        let mut retired = Vec::with_capacity(p);
        retired.resize_with(p, Vec::new);
        Ok(Self {
            shards,
            retired,
            block_elems,
            total_full_spine_cap: 0,
            part_mask: p - 1,
            floor: Pass1TopKFloor::new(retention_bound, order),
            has_null: false,
            reservation,
            slabs: Pass1SlabPool::new(block_elems, RegionDepot::governing(pool)),
        })
    }

    /// Returns the exact per-partition header bytes [`Self::try_new`] admits
    /// for `num_partitions` radix partitions: one hot [`Pass1PrimShard`]
    /// cursor plus one empty retired-span spine header each.
    #[inline]
    #[must_use]
    const fn header_bytes(num_partitions: usize) -> usize {
        num_partitions
            .saturating_mul(size_of::<Pass1PrimShard>() + size_of::<Vec<Pass1BlockSpan>>())
    }

    /// Returns exact shard header + span-list spine + slab payload bytes
    /// (excluding [`Self::floor`]).
    #[inline]
    fn shards_bytes(&self) -> usize {
        self.shards
            .capacity()
            .saturating_mul(size_of::<Pass1PrimShard>())
            .saturating_add(
                self.retired
                    .capacity()
                    .saturating_mul(size_of::<Vec<Pass1BlockSpan>>()),
            )
            .saturating_add(
                self.total_full_spine_cap
                    .saturating_mul(size_of::<Pass1BlockSpan>()),
            )
            .saturating_add(self.slabs.allocated_bytes())
    }

    /// Returns exact live allocated bytes governed by [`Self::reservation`].
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.shards_bytes()
            .saturating_add(self.floor.allocated_bytes())
    }

    /// Records one collapsed scalar run `(val, raw, is_dup)`, updating the
    /// bounded top-`K` floor when `val` beats its cached threshold and
    /// appending `raw` once (`is_dup == false`) or twice (`is_dup == true`)
    /// into its radix partition via a single-branch inline fast path.
    ///
    /// The fast path reads only the partition's compact [`Pass1PrimShard`]
    /// cursor and its slab; `len + need <= cap <= block_elems` keeps
    /// the `u16` length update in range without a checked conversion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if leasing a new slab
    /// or growing the floor exceeds the memory pool.
    #[inline]
    fn record_run(&mut self, val: T, raw: u64, is_dup: bool) -> DataFusionResult<()> {
        if self.floor.should_consider_raw(raw) {
            self.insert_floor(val)?;
        }
        let part = partition_for_raw_key(raw, self.part_mask);
        let need = 1 + u16::from(is_dup);
        let shard = &mut self.shards[part];
        if shard.len + need <= shard.cap {
            let off = shard.start as usize + usize::from(shard.len);
            let slab = &mut self.slabs.slabs[shard.slab as usize];
            slab[off] = raw;
            if is_dup {
                slab[off + 1] = raw;
            }
            shard.len += need;
            return Ok(());
        }
        self.rollover_and_record_run(part, raw, is_dup)
    }

    /// Pre-admits floor growth and inserts `val` into [`Self::floor`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing [`Self::floor`]
    /// exceeds the memory pool.
    #[cold]
    #[inline(never)]
    fn insert_floor(&mut self, val: T) -> DataFusionResult<()> {
        let base_bytes = self.shards_bytes();
        self.floor
            .try_insert(val, &mut self.reservation, base_bytes)
    }

    /// Cold rollover path when `shards[part]` lacks room for `1 + is_dup`
    /// raw keys: fills any remaining single tail slot so every retired block is
    /// completely full, subdivides a fresh [`Self::block_elems`] block from
    /// [`Self::slabs`] (leasing a new worker slab on exhaustion), and writes
    /// the remaining key(s).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if leasing a new slab
    /// or growing `retired[part]` exceeds the memory pool.
    #[cold]
    #[inline(never)]
    fn rollover_and_record_run(
        &mut self,
        part: usize,
        raw: u64,
        is_dup: bool,
    ) -> DataFusionResult<()> {
        let shard = &mut self.shards[part];
        if shard.len < shard.cap {
            let off = (shard.start as usize).saturating_add(usize::from(shard.len));
            self.slabs.slabs[shard.slab as usize][off] = raw;
            shard.len += 1;
            return self.alloc_block_and_push(part, raw);
        }
        self.alloc_block_and_push(part, raw)?;
        if is_dup {
            let shard = &mut self.shards[part];
            let off = (shard.start as usize).saturating_add(usize::from(shard.len));
            self.slabs.slabs[shard.slab as usize][off] = raw;
            shard.len += 1;
        }
        Ok(())
    }

    /// Ensures [`Self::slabs`] has a free `block_elems` block (pre-admitting
    /// any new worker slab and spine growth before leasing from
    /// the governed [`RegionDepot`]), retires `shards[part]`'s filled block span,
    /// assigns a fresh subdivided block, pushes `raw`, and reconciles live bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected slab or spine growth, or
    /// [`DataFusionError::Internal`] if `block_elems` exceeds a `u16` block
    /// capacity (checked before any state changes).
    #[cold]
    #[inline(never)]
    fn alloc_block_and_push(&mut self, part: usize, raw: u64) -> DataFusionResult<()> {
        let block_elems = self.block_elems;
        let block_cap = u16::try_from(block_elems).map_err(|_| {
            DataFusionError::Internal(format!("pass1 block of {block_elems} keys exceeds u16"))
        })?;
        let cur_non_empty = self.shards[part].len > 0;
        let old_full_cap = self.retired[part].capacity();
        let need_full_grow = cur_non_empty && self.retired[part].len() == old_full_cap;
        let new_full_cap = if need_full_grow {
            if old_full_cap == 0 {
                4
            } else {
                old_full_cap.saturating_mul(2)
            }
        } else {
            old_full_cap
        };
        let full_growth_peak = if need_full_grow {
            new_full_cap.saturating_mul(size_of::<Pass1BlockSpan>())
        } else {
            0
        };

        let need_new_slab = !self.slabs.has_free_block();
        let old_slabs_cap = self.slabs.slabs.capacity();
        let need_slabs_spine = need_new_slab && self.slabs.slabs.len() == old_slabs_cap;
        let new_slabs_cap = if need_slabs_spine {
            if old_slabs_cap == 0 {
                4
            } else {
                old_slabs_cap.saturating_mul(2)
            }
        } else {
            old_slabs_cap
        };
        let slabs_spine_peak = if need_slabs_spine {
            new_slabs_cap.saturating_mul(size_of::<Vec<u64>>())
        } else {
            0
        };

        let base_peak = self
            .allocated_bytes()
            .saturating_add(full_growth_peak)
            .saturating_add(slabs_spine_peak);

        let chosen_slab = if need_new_slab {
            let mut blocks = self.slabs.next_slab_blocks();
            let admitted_elems = loop {
                let need_elems = blocks.saturating_mul(block_elems);
                let slab_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(need_elems);
                match self.reservation.sync(base_peak.saturating_add(slab_bytes)) {
                    Ok(()) => break (need_elems, slab_bytes),
                    Err(_) if blocks > 1 => {
                        blocks /= 2;
                    }
                    Err(err) => return Err(err),
                }
            };
            let slab = self
                .slabs
                .region
                .try_take_initialized_u64_bounded(admitted_elems.0, admitted_elems.1)?;
            Some(slab)
        } else {
            if full_growth_peak > 0 {
                self.reservation.sync(base_peak)?;
            }
            None
        };

        if let Some(slab) = chosen_slab {
            if need_slabs_spine {
                self.slabs
                    .slabs
                    .reserve_exact(new_slabs_cap.saturating_sub(self.slabs.slabs.len()));
            }
            self.slabs.push_slab(slab);
        }

        let retired = &mut self.retired[part];
        if need_full_grow {
            retired.reserve_exact(new_full_cap.saturating_sub(retired.len()));
            let actual_full_cap = retired.capacity();
            self.total_full_spine_cap = self
                .total_full_spine_cap
                .saturating_sub(old_full_cap)
                .saturating_add(actual_full_cap);
        }

        let shard = &mut self.shards[part];
        if let Some(span) = shard.active_span() {
            retired.push(span);
        }
        let (slab_idx, start) = self.slabs.bump_block();
        self.slabs.slabs[slab_idx as usize][start as usize] = raw;
        shard.slab = slab_idx;
        shard.start = start;
        shard.len = 1;
        shard.cap = block_cap;

        self.reservation.sync_exact(self.allocated_bytes())?;
        Ok(())
    }

    /// Returns a read-only slice over the active tail of partition `part`.
    #[cfg(test)]
    #[inline]
    fn shard_cur_slice(&self, part: usize) -> &[u64] {
        let shard = &self.shards[part];
        if shard.len == 0 {
            return &[];
        }
        let s = shard.start as usize;
        &self.slabs.slabs[shard.slab as usize][s..s + usize::from(shard.len)]
    }

    /// Records that at least one `NULL` scalar key was observed.
    #[inline]
    fn record_null(&mut self) {
        self.has_null = true;
    }

    /// Returns the number of non-empty block spans currently held by
    /// partition `part` (retired spans plus a non-empty active tail).
    ///
    /// # Panics
    ///
    /// Panics if `part >= num_partitions`.
    #[inline]
    fn non_empty_block_count(&self, part: usize) -> usize {
        self.retired[part]
            .len()
            .saturating_add(usize::from(self.shards[part].len > 0))
    }

    /// Returns total scattered key count of partition `part` across its
    /// retired spans and active tail.
    ///
    /// # Panics
    ///
    /// Panics if `part >= num_partitions`.
    #[cfg(test)]
    fn partition_len(&self, part: usize) -> usize {
        self.retired[part]
            .iter()
            .map(|s| s.len as usize)
            .fold(usize::from(self.shards[part].len), usize::saturating_add)
    }

    /// Moves every non-empty block span of every partition, tagged with
    /// `worker_idx`, into its partition bucket in `buckets` and resets all
    /// cursors. Retired span spines keep their (still charged) capacity.
    ///
    /// # Panics
    ///
    /// Panics if `buckets.len() < num_partitions`.
    fn drain_into_buckets(&mut self, worker_idx: u32, buckets: &mut [Pass1PrimBucket]) {
        for (part, (shard, retired)) in self.shards.iter_mut().zip(&mut self.retired).enumerate() {
            let bucket = &mut buckets[part];
            for span in retired.drain(..).chain(shard.active_span()) {
                bucket.push_span(Pass1BucketSpan {
                    worker_idx,
                    slab_idx: span.slab_idx,
                    start: span.start,
                    len: span.len,
                });
            }
            *shard = Pass1PrimShard::default();
        }
    }
}

/// One scattered block span inside [`Pass1PrimBucket`] referencing a specific
/// scan worker's [`Pass1SlabPool`].
#[derive(Clone, Copy, Debug)]
struct Pass1BucketSpan {
    /// Index into `worker_slabs`.
    worker_idx: u32,
    /// Index into `worker_slabs[worker_idx].slabs`.
    slab_idx: u32,
    /// Word offset inside the slab.
    start: u32,
    /// Number of valid `u64` keys in this span.
    len: u32,
}

/// One L2-sized radix partition's scattered raw 8-byte key spans collected
/// across all Pass-1 scan workers (plus any injected global floor keys).
#[derive(Default)]
struct Pass1PrimBucket {
    /// Non-empty slab spans routed to this partition.
    spans: Vec<Pass1BucketSpan>,
    /// Optional injected global top-`K` floor keys (two entries per key).
    floor_keys: Vec<u64>,
    /// Total scattered key count across [`Self::spans`] and [`Self::floor_keys`].
    total_len: usize,
}

impl Pass1PrimBucket {
    /// Appends a non-empty slab span to this partition bucket.
    #[inline]
    fn push_span(&mut self, span: Pass1BucketSpan) {
        if span.len == 0 {
            return;
        }
        self.total_len = self.total_len.saturating_add(span.len as usize);
        self.spans.push(span);
    }

    /// Appends injected floor keys into this partition bucket.
    #[inline]
    fn extend_floor_keys(&mut self, keys: &[u64]) {
        if keys.is_empty() {
            return;
        }
        self.total_len = self.total_len.saturating_add(keys.len());
        self.floor_keys.extend_from_slice(keys);
    }
}

/// Reusable inline open-addressed `u64` duplicate detector borrowed ONCE per
/// Pass-1 merge worker from the governed [`RegionDepot`] and reset across
/// L2-sized radix partitions.
///
/// Uses `0` as the empty-slot sentinel and tracks `key == 0` out-of-band via
/// `zero_state` (`0` = unseen, `1` = seen once, `2` = seen twice / emitted),
/// while keeping a 1-bit-per-slot duplicate bitmap so keys seen `>= 2` times
/// are emitted into `admitted` strictly once and unique keys touch only the
/// inline key slots (1 cache line per probe). Depot storage may hold stale
/// words: a partition window is zeroed the first time it reaches past the
/// zeroed prefix, and afterwards each reset clears only the key and bitmap
/// ranges the previous partition dirtied. Probes never leave the window.
struct ReusableU64DupSet {
    /// Key slots `[..slots]` (`0` = empty sentinel) followed by the duplicate
    /// flag bitmap (touched only on duplicate hits).
    words: Vec<u64>,
    /// Power-of-two slot count; the bitmap starts at this word.
    slots: usize,
    /// Probe window of the current partition (`<= zeroed_cap`); `0` before
    /// the first [`Self::reset_for_partition`], which must precede inserts.
    active_cap: usize,
    /// Leading slots whose keys and bitmap words are zeroed or dirtied only
    /// within [`Self::active_cap`]; storage past it may hold stale words.
    zeroed_cap: usize,
    /// Bitmask for indexing the active key slots (`active_cap - 1`).
    mask: usize,
    /// Out-of-band state for `key == 0` (`0` = unseen, `1` = seen once, `2` = emitted).
    zero_state: u8,
    /// Distinct non-null keys observed in the current partition.
    distinct_count: usize,
    /// Distinct keys seen `>= 2` times (emitted) in the current partition.
    dup_count: usize,
    /// Whether the current partition set any bitmap bit; a duplicate zero key
    /// is tracked out-of-band and leaves it unset.
    bits_dirty: bool,
}

impl ReusableU64DupSet {
    /// Returns `(slots, words)`: `cap` rounded up to a power of two `>= 16`
    /// and the key-plus-bitmap words that many slots need.
    #[inline]
    #[must_use]
    fn storage_words(cap: usize) -> (usize, usize) {
        let slots = cap.max(16).next_power_of_two();
        (slots, slots + slots.div_ceil(64))
    }

    /// Allocates a zero-initialized table with `cap` slots outside any depot.
    #[cfg(test)]
    #[must_use]
    fn new(cap: usize) -> Self {
        let (slots, words) = Self::storage_words(cap);
        let mut set = Self::with_storage(vec![0; words], slots);
        set.zeroed_cap = slots;
        set
    }

    /// Borrows initialized storage for `cap` slots from `depot`, admitting its
    /// actual capacity into `reservation` before the depot releases its charge.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if admission or
    /// allocation fails.
    fn try_take(
        cap: usize,
        depot: &RegionDepot,
        reservation: &mut FusedReservation,
    ) -> DataFusionResult<Self> {
        let (slots, words) = Self::storage_words(cap);
        let storage = depot.try_take_initialized_u64_vec(words, reservation)?;
        Ok(Self::with_storage(storage, slots))
    }

    /// Wraps possibly stale `words` (initialized for at least `slots` keys
    /// plus bitmap) as a table with nothing zeroed yet.
    fn with_storage(words: Vec<u64>, slots: usize) -> Self {
        Self {
            words,
            slots,
            active_cap: 0,
            zeroed_cap: 0,
            mask: 0,
            zero_state: 0,
            distinct_count: 0,
            dup_count: 0,
            bits_dirty: false,
        }
    }

    /// Releases the backing storage for return to a depot.
    fn into_storage(self) -> Vec<u64> {
        self.words
    }

    /// Returns exact live heap bytes allocated by this reusable table.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.words.capacity().saturating_mul(size_of::<u64>())
    }

    /// Resets the table for a new partition of `part_len` scattered entries,
    /// sizing the probe window to `next_power_of_two(2 * part_len)`: clears
    /// the key slots (and, after a non-zero duplicate, bitmap words) the previous
    /// partition dirtied, then zeroes stale storage only where the new window
    /// first reaches past the zeroed prefix.
    fn reset_for_partition(&mut self, part_len: usize) {
        let next_cap = part_len
            .saturating_mul(2)
            .max(16)
            .next_power_of_two()
            .min(self.slots);
        let (keys, bits) = self.words.split_at_mut(self.slots);
        keys[..self.active_cap].fill(0);
        if self.bits_dirty {
            bits[..self.active_cap.div_ceil(64)].fill(0);
        }
        if next_cap > self.zeroed_cap {
            keys[self.zeroed_cap..next_cap].fill(0);
            bits[self.zeroed_cap.div_ceil(64)..next_cap.div_ceil(64)].fill(0);
            self.zeroed_cap = next_cap;
        }
        self.active_cap = next_cap;
        self.mask = next_cap - 1;
        self.zero_state = 0;
        self.distinct_count = 0;
        self.dup_count = 0;
        self.bits_dirty = false;
    }

    /// Probes and inserts `key` into the active partition window using
    /// `hash_fn`. Returns `true` if and only if this is the 2nd observation of
    /// `key` (transitioning from seen-once to duplicate).
    #[inline]
    fn insert_with_hash(&mut self, key: u64, hash_fn: &impl Fn(u64) -> u64) -> bool {
        if key == 0 {
            return match self.zero_state {
                0 => {
                    self.zero_state = 1;
                    self.distinct_count += 1;
                    false
                }
                1 => {
                    self.zero_state = 2;
                    self.dup_count += 1;
                    true
                }
                _ => false,
            };
        }
        let mask = self.mask;
        let (keys, bits) = self.words.split_at_mut(self.slots);
        let keys = &mut keys[..=mask];
        let mask_u64 = u64::try_from(mask).unwrap_or(u64::MAX);
        let mut slot = usize::try_from(hash_fn(key) & mask_u64).unwrap_or(0);
        loop {
            let cur = keys[slot];
            if cur == 0 {
                keys[slot] = key;
                self.distinct_count += 1;
                return false;
            }
            if cur == key {
                let word_idx = slot >> 6;
                let bit = 1_u64 << (slot & 63);
                if (bits[word_idx] & bit) == 0 {
                    bits[word_idx] |= bit;
                    self.bits_dirty = true;
                    self.dup_count += 1;
                    return true;
                }
                return false;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Returns the exact count of singleton keys (seen once and not promoted)
    /// eliminated in the current partition.
    #[inline]
    #[must_use]
    fn eliminated_singletons(&self) -> u64 {
        self.distinct_count.saturating_sub(self.dup_count) as u64
    }
}

/// Output of one Pass-1 primitive merge worker across its assigned L2-sized
/// radix partitions (already deduplicated keys seen `>= 2` times plus exact
/// eliminated singleton count).
struct Pass1MergeWorkerOut {
    /// Deduplicated keys seen `>= 2` times across this merge worker's partitions.
    admitted: Vec<u64>,
    /// Exact count of eliminated singleton rows across this merge worker's partitions.
    eliminated_rows: u64,
    /// Memory-pool reservation governing [`Self::admitted`].
    reservation: FusedReservation,
}

/// Cold growth helper for [`merge_pass1_u64_buckets`] that pre-admits the
/// old + new overlap peak of `admitted` against `merge_res` before doubling
/// its capacity and reconciling exact live bytes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if growing `admitted`
/// exceeds the query memory pool.
#[cold]
#[inline(never)]
fn grow_pass1_admitted(
    admitted: &mut Vec<u64>,
    table_bytes: usize,
    merge_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let old_cap = admitted.capacity();
    let new_cap = if old_cap == 0 {
        16
    } else {
        old_cap.saturating_mul(2)
    };
    let peak = table_bytes.saturating_add(
        old_cap
            .saturating_add(new_cap)
            .saturating_mul(size_of::<u64>()),
    );
    merge_res.sync(peak)?;
    admitted.reserve_exact(new_cap.saturating_sub(admitted.len()));
    merge_res.sync_exact(
        table_bytes.saturating_add(admitted.capacity().saturating_mul(size_of::<u64>())),
    )
}

/// Streams one merge worker's assigned L2-sized radix partitions through a
/// single pre-sized [`ReusableU64DupSet`] borrowed from and returned to the
/// governed [`RegionDepot`], emitting only keys seen `>= 2` times into a
/// compact `Vec<u64>` while polling `cancel` every 4,096 keys.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
/// [`DataFusionError::Execution`] on cancellation.
fn merge_pass1_u64_buckets(
    buckets: &[Pass1PrimBucket],
    worker_slabs: &[Pass1SlabPool],
    pool: &Arc<dyn MemoryPool>,
    hash_fn: impl Fn(u64) -> u64,
    cancel: &CancellationToken,
) -> DataFusionResult<Pass1MergeWorkerOut> {
    let max_part_len = buckets.iter().map(|b| b.total_len).max().unwrap_or(0);
    if max_part_len == 0 {
        return Ok(Pass1MergeWorkerOut {
            admitted: Vec::new(),
            eliminated_rows: 0,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1_merge", pool),
        });
    }

    let table_cap = max_part_len
        .checked_mul(2)
        .and_then(|n| n.max(16).checked_next_power_of_two())
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "Pass-1 reusable duplicate table capacity overflow".to_owned(),
            )
        })?;
    let depot = RegionDepot::governing(pool);
    let mut merge_res = FusedReservation::new("FusedTwoPassTopK::pass1_merge", pool);
    let mut dup_set = ReusableU64DupSet::try_take(table_cap, &depot, &mut merge_res)?;
    let table_bytes = dup_set.allocated_bytes();

    let mut admitted: Vec<u64> = Vec::new();
    let mut eliminated_rows = 0u64;
    let mut keys_since_cancel_poll = 0usize;

    for bucket in buckets {
        check_cancelled(Some(cancel))?;
        if bucket.total_len == 0 {
            continue;
        }
        dup_set.reset_for_partition(bucket.total_len);
        for span in &bucket.spans {
            let start = span.start as usize;
            let end = start.saturating_add(span.len as usize);
            let slice =
                &worker_slabs[span.worker_idx as usize].slabs[span.slab_idx as usize][start..end];
            merge_pass1_u64_slice(
                slice,
                &mut dup_set,
                &mut admitted,
                table_bytes,
                &mut merge_res,
                &hash_fn,
                (cancel, &mut keys_since_cancel_poll),
            )?;
        }
        if !bucket.floor_keys.is_empty() {
            merge_pass1_u64_slice(
                &bucket.floor_keys,
                &mut dup_set,
                &mut admitted,
                table_bytes,
                &mut merge_res,
                &hash_fn,
                (cancel, &mut keys_since_cancel_poll),
            )?;
        }
        eliminated_rows = eliminated_rows.saturating_add(dup_set.eliminated_singletons());
    }

    let storage = dup_set.into_storage();
    merge_res.sync_exact(admitted.capacity().saturating_mul(size_of::<u64>()))?;
    depot.put_initialized_u64_vec(storage);
    Ok(Pass1MergeWorkerOut {
        admitted,
        eliminated_rows,
        reservation: merge_res,
    })
}

/// Inserts one contiguous `u64` slice into `dup_set`, pushing newly promoted
/// duplicates into `admitted` while polling `cancel` every 4,096 keys.
fn merge_pass1_u64_slice(
    slice: &[u64],
    dup_set: &mut ReusableU64DupSet,
    admitted: &mut Vec<u64>,
    table_bytes: usize,
    merge_res: &mut FusedReservation,
    hash_fn: &impl Fn(u64) -> u64,
    (cancel, keys_since_cancel_poll): (&CancellationToken, &mut usize),
) -> DataFusionResult<()> {
    for sub in slice.chunks(CANCEL_POLL_MASK + 1) {
        if *keys_since_cancel_poll > CANCEL_POLL_MASK {
            check_cancelled(Some(cancel))?;
            *keys_since_cancel_poll = 0;
        }
        for &key in sub {
            if dup_set.insert_with_hash(key, hash_fn) {
                if admitted.len() == admitted.capacity() {
                    grow_pass1_admitted(admitted, table_bytes, merge_res)?;
                }
                admitted.push(key);
            }
        }
        *keys_since_cancel_poll = keys_since_cancel_poll.saturating_add(sub.len());
    }
    Ok(())
}

/// Combines disjoint Pass-1 primitive merge-worker outputs into the final
/// [`FlatU64AdmitSet`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn combine_pass1_u64_merge_outputs(
    outputs: Vec<Pass1MergeWorkerOut>,
    admit_null: bool,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatU64AdmitSet> {
    if outputs.len() == 1 {
        let o = outputs.into_iter().next().expect("checked len == 1");
        return FlatU64AdmitSet::try_from_keys(
            o.admitted,
            admit_null,
            o.eliminated_rows,
            o.reservation,
            cancel,
        );
    }

    let mut total_admitted = 0usize;
    let mut eliminated_rows = 0u64;
    for o in &outputs {
        total_admitted = total_admitted.saturating_add(o.admitted.len());
        eliminated_rows = eliminated_rows.saturating_add(o.eliminated_rows);
    }
    let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool);
    reservation.sync_exact(total_admitted.saturating_mul(size_of::<u64>()))?;
    let mut raw_keys = Vec::with_capacity(total_admitted);
    for o in outputs {
        check_cancelled(cancel)?;
        raw_keys.extend_from_slice(&o.admitted);
    }
    FlatU64AdmitSet::try_from_keys(raw_keys, admit_null, eliminated_rows, reservation, cancel)
}

/// Compact bare Pass-1 string/binary duplicate set backed by
/// [`HashedStringKey`], [`StringArena`], and 1-bit [`DupBitset`].
struct Pass1BytesBare {
    table: FlatTagTable<u32>,
    keys: Vec<HashedStringKey>,
    dup_bits: DupBitset,
    arena: StringArena,
    /// Exact payload bytes already written into [`Self::arena`], used to avoid
    /// phantom doubling when remaining capacity fits the next key.
    arena_used_bytes: usize,
    has_null: bool,
    reservation: FusedReservation,
}

impl Pass1BytesBare {
    /// Creates an empty bare Pass-1 bytes set governed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            dup_bits: DupBitset::default(),
            arena: StringArena::default(),
            arena_used_bytes: 0,
            has_null: false,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1", pool),
        }
    }

    /// Returns `true` when this shard holds no keys and no `NULL` observation.
    #[inline]
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.has_null
    }

    /// Returns live allocated bytes held by this bare Pass-1 bytes set.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<HashedStringKey>()),
            )
            .saturating_add(self.dup_bits.allocated_bytes())
            .saturating_add(self.arena.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector/arena reallocation) before inserting a new key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the projected capacity growth.
    fn reserve_for_insert(&mut self, extra_arena_bytes: usize) -> DataFusionResult<bool> {
        let next_len = self.keys.len().saturating_add(1);
        let vec_growing = next_len > self.keys.capacity();
        let projected_cap = if vec_growing {
            self.keys.capacity().saturating_mul(2).max(16)
        } else {
            self.keys.capacity()
        };
        let cur_table = self.table.allocation_size();
        let table_growing = next_len > self.table.capacity();
        let table_est = if table_growing {
            cur_table.saturating_add(estimate_flat_tag_table_bytes(next_len))
        } else {
            cur_table
        };
        let keys_est = if vec_growing {
            self.keys
                .capacity()
                .saturating_add(projected_cap)
                .saturating_mul(size_of::<HashedStringKey>())
        } else {
            projected_cap.saturating_mul(size_of::<HashedStringKey>())
        };
        let cur_arena = self.arena.allocated_bytes();
        let arena_projected =
            cur_arena.saturating_add(self.arena.estimate_growth_for_lengths([extra_arena_bytes]));
        let arena_growing = arena_projected > cur_arena;
        let projected = table_est
            .saturating_add(keys_est)
            .saturating_add(DupBitset::estimate_bytes(projected_cap))
            .saturating_add(arena_projected);
        self.reservation.sync(projected)?;
        Ok(table_growing || vec_growing || arena_growing)
    }

    /// Records one observation of borrowed `bytes` with precomputed hash `h`
    /// and returns its dense slot.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new
    /// distinct key exceeds the memory pool.
    fn record_bytes_with_hash(&mut self, bytes: &[u8], h: u64) -> DataFusionResult<usize> {
        if let Some(&slot) = self.table.find(h, |&s| {
            let k = self.keys[s as usize];
            k.hash() == h && k.eq_raw_bytes(bytes, &self.arena)
        }) {
            let idx = slot as usize;
            self.dup_bits.mark_dup(idx);
            return Ok(idx);
        }
        let extra = if bytes.len() > INLINE_STR_MAX {
            bytes.len()
        } else {
            0
        };
        let grew = self.reserve_for_insert(extra)?;
        let k = HashedStringKey::from_bytes_with_hash(bytes, h, &mut self.arena);
        self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra);
        let slot = self.keys.len();
        let idx = u32::try_from(slot).expect("pass1 bytes keys fit in u32");
        self.keys.push(k);
        self.dup_bits.push_bit(slot, false);
        let keys_ref = &self.keys;
        self.table
            .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
        if grew {
            self.reservation.sync_exact(self.allocated_bytes())?;
        }
        Ok(slot)
    }

    /// Marks `slot` as duplicate (used when run-collapsing consecutive equal
    /// string slices).
    #[inline]
    fn mark_slot_dup(&mut self, slot: usize) {
        self.dup_bits.mark_dup(slot);
    }

    /// Records that at least one `NULL` scalar key was observed.
    #[inline]
    fn record_null(&mut self) {
        self.has_null = true;
    }

    /// Merges another worker's bare Pass-1 bytes shard into `self` reusing
    /// cached hashes and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_from(
        &mut self,
        other: Self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.has_null |= other.has_null;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for (src_slot, &k) in other.keys.iter().enumerate() {
            if (src_slot & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let bytes = k.as_bytes(&other.arena, &mut inline_buf);
            let h = k.hash();
            if let Some(&slot) = self.table.find(h, |&s| {
                let existing = self.keys[s as usize];
                existing.hash() == h && existing.eq_raw_bytes(bytes, &self.arena)
            }) {
                self.dup_bits.mark_dup(slot as usize);
                continue;
            }
            let extra = if bytes.len() > INLINE_STR_MAX {
                bytes.len()
            } else {
                0
            };
            let grew = self.reserve_for_insert(extra)?;
            let new_k = HashedStringKey::from_bytes_with_hash(bytes, h, &mut self.arena);
            self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra);
            let dst_slot = self.keys.len();
            let idx = u32::try_from(dst_slot).expect("pass1 merged keys fit in u32");
            self.keys.push(new_k);
            self.dup_bits
                .push_bit(dst_slot, other.dup_bits.is_dup(src_slot));
            let keys_ref = &self.keys;
            self.table
                .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
            if grew {
                self.reservation.sync_exact(self.allocated_bytes())?;
            }
        }
        Ok(())
    }
}

/// Partitioned per-worker bare Pass-1 state specialized by [`ScalarKeyFamily`].
/// Each worker routes keys into `num_partitions` disjoint hash shards so owner
/// tasks can merge and select candidates concurrently without a serial global
/// coordinator merge.
enum Pass1WorkerState {
    I64(Pass1PrimScatter<i64>),
    U64(Pass1PrimScatter<u64>),
    Bool {
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        false_state: u8,
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        true_state: u8,
        has_null: bool,
    },
    Bytes {
        shards: Vec<Pass1BytesBare>,
        part_mask: usize,
        hasher: LocalByteHasher,
    },
}

impl Pass1WorkerState {
    /// Creates an empty hash-partitioned per-worker bare Pass-1 state for
    /// `family` with `num_partitions` disjoint shards.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// initial shard header vector allocation for primitive scatter states.
    fn try_new(
        family: ScalarKeyFamily,
        num_partitions: usize,
        retention_bound: usize,
        secondary_order: SecondaryScalarOrder,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let part_mask = p - 1;
        match family {
            ScalarKeyFamily::I64 => Ok(Self::I64(Pass1PrimScatter::try_new(
                p,
                retention_bound,
                secondary_order,
                pool,
            )?)),
            ScalarKeyFamily::U64 => Ok(Self::U64(Pass1PrimScatter::try_new(
                p,
                retention_bound,
                secondary_order,
                pool,
            )?)),
            ScalarKeyFamily::Bool => Ok(Self::Bool {
                false_state: 0,
                true_state: 0,
                has_null: false,
            }),
            ScalarKeyFamily::Bytes => Ok(Self::Bytes {
                shards: (0..p).map(|_| Pass1BytesBare::new(pool)).collect(),
                part_mask,
                hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            }),
        }
    }
}

/// Pruned per-partition Pass-1 bytes owner output (all repeated keys plus at
/// most `retention_bound` top singletons for one disjoint hash partition,
/// emitted after dropping the full partition hash table).
struct Pass1BytesOwnerOut {
    repeated: Vec<HashedStringKey>,
    singletons: Vec<HashedStringKey>,
    arena: StringArena,
    has_null: bool,
    eliminated_rows: u64,
    reservation: FusedReservation,
}

/// Merges one owner partition's byte-key Pass-1 shards, selects all repeated
/// keys plus the top `retention_bound` singletons, and drops the full hash
/// table immediately before returning.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass1_bytes_owner(
    mut shards: Vec<Pass1BytesBare>,
    spec: TwoPassAdmissionSpec,
    cancel: &CancellationToken,
) -> DataFusionResult<Pass1BytesOwnerOut> {
    let best_idx = shards
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.keys.len())
        .map_or(0, |(idx, _)| idx);
    let mut dst = shards.swap_remove(best_idx);
    for src in shards {
        if !src.is_empty() {
            dst.merge_from(src, Some(cancel))?;
        }
    }

    let retention_bound = spec.limit().saturating_add(spec.offset());
    let order = spec.secondary_order();
    let mut repeated_count = 0usize;
    let mut singleton_count = 0usize;
    for idx in 0..dst.keys.len() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        if dst.dup_bits.is_dup(idx) {
            repeated_count += 1;
        } else {
            singleton_count += 1;
        }
    }
    let heap_cap = retention_bound.min(singleton_count);
    let base_bytes = dst.allocated_bytes();
    let sel_bytes = heap_cap.saturating_mul(size_of::<usize>()).saturating_add(
        repeated_count
            .saturating_add(heap_cap)
            .saturating_mul(size_of::<HashedStringKey>()),
    );
    dst.reservation
        .sync_exact(base_bytes.saturating_add(sel_bytes))?;

    let mut repeated = Vec::with_capacity(repeated_count);
    let mut top_singleton_heap: Vec<usize> = Vec::with_capacity(heap_cap);
    let cmp_idx = |&a: &usize, &b: &usize| -> Ordering {
        let mut buf_a = [0u8; INLINE_STR_MAX];
        let mut buf_b = [0u8; INLINE_STR_MAX];
        let ba = dst.keys[a].as_bytes(&dst.arena, &mut buf_a);
        let bb = dst.keys[b].as_bytes(&dst.arena, &mut buf_b);
        match order {
            SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => ba.cmp(bb),
            SecondaryScalarOrder::Desc { .. } => bb.cmp(ba),
        }
    };
    for (idx, &k) in dst.keys.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        if dst.dup_bits.is_dup(idx) {
            repeated.push(k);
        } else if heap_cap > 0 {
            bounded_max_heap_push(&mut top_singleton_heap, heap_cap, idx, &cmp_idx);
        }
    }
    let mut singletons = Vec::with_capacity(top_singleton_heap.len());
    for (i, idx) in top_singleton_heap.into_iter().enumerate() {
        if (i & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        singletons.push(dst.keys[idx]);
    }
    let eliminated_rows = (singleton_count - singletons.len()) as u64;
    let has_null = dst.has_null;
    let arena = dst.arena;
    let mut reservation = dst.reservation;
    drop(dst.table);
    drop(dst.keys);
    drop(dst.dup_bits);
    let live_bytes = repeated
        .capacity()
        .saturating_add(singletons.capacity())
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(arena.allocated_bytes());
    reservation.sync_exact(live_bytes)?;
    Ok(Pass1BytesOwnerOut {
        repeated,
        singletons,
        arena,
        has_null,
        eliminated_rows,
        reservation,
    })
}

/// Slab-sizing statistics accumulated across Pass-1 admitted byte keys before
/// pre-admitting and allocating a combined [`StringArena`].
#[derive(Default)]
struct Pass1BytesArenaPlan {
    regular_payload_bytes: usize,
    regular_count: usize,
    max_regular_len: usize,
    oversized_bytes: usize,
    oversized_count: usize,
}

impl Pass1BytesArenaPlan {
    /// Accounts for one admitted byte key of length `len` bytes.
    #[inline]
    fn observe_len(&mut self, len: usize) {
        if len > INLINE_STR_MAX {
            if len > STRING_ARENA_SLAB_BYTES {
                self.oversized_bytes = self.oversized_bytes.saturating_add(len);
                self.oversized_count = self.oversized_count.saturating_add(1);
            } else {
                self.regular_payload_bytes = self.regular_payload_bytes.saturating_add(len);
                self.regular_count = self.regular_count.saturating_add(1);
                self.max_regular_len = self.max_regular_len.max(len);
            }
        }
    }

    /// Returns total non-inline payload bytes across regular and oversized keys.
    #[inline]
    fn arena_needed(&self) -> usize {
        self.regular_payload_bytes
            .saturating_add(self.oversized_bytes)
    }

    /// Returns the slab-accurate fresh [`StringArena`] allocation estimate.
    #[inline]
    fn estimated_slab_bytes(&self) -> usize {
        StringArena::estimate_fresh_slab_bytes(
            self.regular_payload_bytes,
            self.regular_count,
            self.max_regular_len,
            self.oversized_bytes,
            self.oversized_count,
        )
    }
}

/// Fast path combining a single Pass-1 byte-key owner into [`FlatBytesAdmitSet`]
/// without copying string arena payloads.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn combine_single_pass1_bytes_owner(
    mut o: Pass1BytesOwnerOut,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatBytesAdmitSet> {
    let total = o.repeated.len().saturating_add(o.singletons.len());
    let existing_bytes = o
        .repeated
        .capacity()
        .saturating_add(o.singletons.capacity())
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(o.arena.allocated_bytes());
    let combined_vec_bytes = total.saturating_mul(size_of::<HashedStringKey>());
    // Pre-admit combined key vector while `o.repeated` + `o.singletons` coexist.
    o.reservation
        .sync_exact(existing_bytes.saturating_add(combined_vec_bytes))?;
    let mut keys = Vec::with_capacity(total);
    let mut copied = 0usize;
    for k in o.repeated {
        if (copied & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        copied += 1;
        keys.push(k);
    }
    for k in o.singletons {
        if (copied & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        copied += 1;
        keys.push(k);
    }
    o.reservation.sync_exact(
        keys.capacity()
            .saturating_mul(size_of::<HashedStringKey>())
            .saturating_add(o.arena.allocated_bytes()),
    )?;
    FlatBytesAdmitSet::try_from_owned_keys(
        keys,
        o.arena,
        o.has_null,
        o.eliminated_rows,
        o.reservation,
        cancel,
    )
}

/// Selects at most `keep_singletons` `(owner_idx, singleton_idx)` pairs from
/// `owners` under `order` using a bounded max-heap pre-sized to `keep_singletons`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn select_top_pass1_bytes_singletons(
    owners: &[Pass1BytesOwnerOut],
    keep_singletons: usize,
    order: SecondaryScalarOrder,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<(usize, usize)>> {
    let mut top_singletons: Vec<(usize, usize)> = Vec::with_capacity(keep_singletons);
    if keep_singletons == 0 {
        return Ok(top_singletons);
    }
    let cmp_ref = |&(oa, sa): &(usize, usize), &(ob, sb): &(usize, usize)| -> Ordering {
        let mut buf_a = [0u8; INLINE_STR_MAX];
        let mut buf_b = [0u8; INLINE_STR_MAX];
        let ba = owners[oa].singletons[sa].as_bytes(&owners[oa].arena, &mut buf_a);
        let bb = owners[ob].singletons[sb].as_bytes(&owners[ob].arena, &mut buf_b);
        match order {
            SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => ba.cmp(bb),
            SecondaryScalarOrder::Desc { .. } => bb.cmp(ba),
        }
    };
    let mut scan_idx = 0usize;
    for (o_idx, o) in owners.iter().enumerate() {
        for s_idx in 0..o.singletons.len() {
            if (scan_idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            scan_idx += 1;
            bounded_max_heap_push(
                &mut top_singletons,
                keep_singletons,
                (o_idx, s_idx),
                &cmp_ref,
            );
        }
    }
    Ok(top_singletons)
}

/// Measures slab-accurate [`StringArena`] requirements across all repeated keys
/// in `owners` and selected `top_singletons`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn measure_pass1_bytes_arena(
    owners: &[Pass1BytesOwnerOut],
    top_singletons: &[(usize, usize)],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Pass1BytesArenaPlan> {
    let mut plan = Pass1BytesArenaPlan::default();
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut size_idx = 0usize;
    for o in owners {
        for &k in &o.repeated {
            if (size_idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            size_idx += 1;
            plan.observe_len(k.as_bytes(&o.arena, &mut inline_buf).len());
        }
    }
    for &(o_idx, s_idx) in top_singletons {
        if (size_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        size_idx += 1;
        let k = owners[o_idx].singletons[s_idx];
        plan.observe_len(k.as_bytes(&owners[o_idx].arena, &mut inline_buf).len());
    }
    Ok(plan)
}

/// Copies all repeated keys from `owners` and selected `top_singletons` into a
/// fresh combined key vector and [`StringArena`].
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` is triggered.
fn copy_pass1_bytes_admitted(
    owners: &[Pass1BytesOwnerOut],
    top_singletons: &[(usize, usize)],
    arena_needed: usize,
    total_admitted: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(Vec<HashedStringKey>, StringArena)> {
    let mut combined_arena = StringArena::with_capacity(arena_needed);
    let mut combined_keys = Vec::with_capacity(total_admitted);
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut seen_idx = 0usize;
    for o in owners {
        for &k in &o.repeated {
            if (seen_idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            seen_idx += 1;
            let b = k.as_bytes(&o.arena, &mut inline_buf);
            combined_keys.push(HashedStringKey::from_bytes_with_hash(
                b,
                k.hash(),
                &mut combined_arena,
            ));
        }
    }
    for &(o_idx, s_idx) in top_singletons {
        if (seen_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        seen_idx += 1;
        let k = owners[o_idx].singletons[s_idx];
        let b = k.as_bytes(&owners[o_idx].arena, &mut inline_buf);
        combined_keys.push(HashedStringKey::from_bytes_with_hash(
            b,
            k.hash(),
            &mut combined_arena,
        ));
    }
    Ok((combined_keys, combined_arena))
}

/// Combines pruned per-partition byte-key Pass-1 owner outputs into the final
/// [`FlatBytesAdmitSet`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn combine_pass1_bytes_owners(
    owners: Vec<Pass1BytesOwnerOut>,
    spec: &TwoPassAdmissionSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatBytesAdmitSet> {
    if owners.len() == 1 {
        let owner = owners.into_iter().next().expect("checked len == 1");
        return combine_single_pass1_bytes_owner(owner, cancel);
    }

    let retention_bound = spec.limit().saturating_add(spec.offset());
    let order = spec.secondary_order();
    let mut admit_null = false;
    let mut eliminated_rows = 0u64;
    let mut total_repeated = 0usize;
    let mut total_singletons = 0usize;
    for o in &owners {
        admit_null |= o.has_null;
        eliminated_rows = eliminated_rows.saturating_add(o.eliminated_rows);
        total_repeated = total_repeated.saturating_add(o.repeated.len());
        total_singletons = total_singletons.saturating_add(o.singletons.len());
    }
    let keep_singletons = retention_bound.min(total_singletons);

    // Pre-admit bounded top-K singleton heap BEFORE allocating, then scan all
    // owners' singletons while polling `cancel` every 4,096 items.
    let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool);
    let heap_bytes = keep_singletons.saturating_mul(size_of::<(usize, usize)>());
    reservation.sync_exact(heap_bytes)?;
    let top_singletons =
        select_top_pass1_bytes_singletons(&owners, keep_singletons, order, cancel)?;
    eliminated_rows = eliminated_rows.saturating_add((total_singletons - keep_singletons) as u64);

    // Compute slab-accurate arena bytes needed for combined admitted keys.
    let arena_plan = measure_pass1_bytes_arena(&owners, &top_singletons, cancel)?;
    let total_admitted = total_repeated.saturating_add(keep_singletons);
    let combined_est_bytes = total_admitted
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(arena_plan.estimated_slab_bytes());
    reservation.sync_exact(heap_bytes.saturating_add(combined_est_bytes))?;
    let (combined_keys, combined_arena) = copy_pass1_bytes_admitted(
        &owners,
        &top_singletons,
        arena_plan.arena_needed(),
        total_admitted,
        cancel,
    )?;
    drop(top_singletons);
    drop(owners);
    let actual_combined_bytes = combined_keys
        .capacity()
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(combined_arena.allocated_bytes());
    reservation.sync_exact(actual_combined_bytes)?;

    FlatBytesAdmitSet::try_from_owned_keys(
        combined_keys,
        combined_arena,
        admit_null,
        eliminated_rows,
        reservation,
        cancel,
    )
}

/// Maintains a bounded binary max-heap of at most `cap` elements under `cmp`
/// (retaining the `cap` smallest elements according to `cmp` so the worst kept
/// element sits at index `0`).
fn bounded_max_heap_push<T>(
    heap: &mut Vec<T>,
    cap: usize,
    item: T,
    cmp: &impl Fn(&T, &T) -> Ordering,
) {
    if cap == 0 {
        return;
    }
    if heap.len() < cap {
        let mut idx = heap.len();
        heap.push(item);
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if cmp(&heap[idx], &heap[parent]) == Ordering::Greater {
                heap.swap(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
        return;
    }
    if cmp(&item, &heap[0]) != Ordering::Less {
        return;
    }
    heap[0] = item;
    let len = heap.len();
    let mut idx = 0usize;
    loop {
        let left = idx * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let largest = if right < len && cmp(&heap[right], &heap[left]) == Ordering::Greater {
            right
        } else {
            left
        };
        if cmp(&heap[largest], &heap[idx]) == Ordering::Greater {
            heap.swap(idx, largest);
            idx = largest;
        } else {
            break;
        }
    }
}

/// Reusable per-worker primitive tile scratch for Pass 1 and Pass 2.
#[derive(Default)]
struct ScalarTileScratch {
    i8: Option<Box<PrimitiveTileScratch<i8>>>,
    i16: Option<Box<PrimitiveTileScratch<i16>>>,
    i32: Option<Box<PrimitiveTileScratch<i32>>>,
    i64: Option<Box<PrimitiveTileScratch<i64>>>,
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    u64: Option<Box<PrimitiveTileScratch<u64>>>,
}

impl ScalarTileScratch {
    /// Returns the exact total heap bytes retained across all boxed
    /// [`PrimitiveTileScratch`] instances currently allocated in this scratch.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let mut total = 0usize;
        if self.i8.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i8>>());
        }
        if self.i16.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i16>>());
        }
        if self.i32.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i32>>());
        }
        if self.i64.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i64>>());
        }
        if self.u8.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        if self.u16.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u32.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u64.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
        }
        total
    }

    /// Pre-admits `size_of::<PrimitiveTileScratch<T>>()` on `res` before
    /// boxing a new scratch slot when `slot` is `None`, never shrinking `res`
    /// below any other live allocations (such as `admitted_rows`) sharing `res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit
    /// the new scratch allocation.
    fn get_or_alloc<'a, T: FastLanesChunkUnpack + Default>(
        slot: &'a mut Option<Box<PrimitiveTileScratch<T>>>,
        cur_total: usize,
        res: &mut FusedReservation,
    ) -> DataFusionResult<&'a mut PrimitiveTileScratch<T>> {
        if slot.is_none() {
            let next_scratch = cur_total.saturating_add(size_of::<PrimitiveTileScratch<T>>());
            let prev_covered = cur_total.max(size_of::<PrimitiveTileScratch<i64>>());
            let delta = next_scratch.saturating_sub(prev_covered);
            let target = res.reserved().saturating_add(delta).max(next_scratch);
            if target > res.reserved() {
                res.sync(target)?;
            }
            *slot = Some(Box::default());
        }
        Ok(slot.as_deref_mut().expect("just initialized"))
    }
    /// Returns the typed [`PrimitiveTileScratch`] for `T`, pre-admitting
    /// `size_of::<PrimitiveTileScratch<T>>()` on `res` before boxing if absent.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit
    /// the new scratch allocation.
    fn get_or_alloc_for<T: TileScratchSlot>(
        &mut self,
        res: &mut FusedReservation,
    ) -> DataFusionResult<&mut PrimitiveTileScratch<T>> {
        let cur_total = self.allocated_bytes();
        Self::get_or_alloc(T::slot_mut(self), cur_total, res)
    }

    /// Returns the typed [`PrimitiveTileScratch`] for `T`, boxing a default
    /// instance if absent (used when scratch bytes were already pre-admitted).
    #[inline]
    fn get_or_insert_for<T: TileScratchSlot>(&mut self) -> &mut PrimitiveTileScratch<T> {
        T::slot_mut(self).get_or_insert_with(Box::default)
    }
}

/// Maps a primitive integer type to its corresponding boxed tile scratch slot
/// inside [`ScalarTileScratch`].
trait TileScratchSlot: FastLanesChunkUnpack + Default {
    /// Returns a mutable reference to this type's slot in `scratch`.
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>>;
}

impl TileScratchSlot for i8 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.i8
    }
}

impl TileScratchSlot for i16 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.i16
    }
}

impl TileScratchSlot for i32 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.i32
    }
}

impl TileScratchSlot for i64 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.i64
    }
}

impl TileScratchSlot for u8 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.u8
    }
}

impl TileScratchSlot for u16 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.u16
    }
}

impl TileScratchSlot for u32 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.u32
    }
}

impl TileScratchSlot for u64 {
    #[inline]
    fn slot_mut(scratch: &mut ScalarTileScratch) -> &mut Option<Box<PrimitiveTileScratch<Self>>> {
        &mut scratch.u64
    }
}

/// Grows `res` by `extra` bytes to pre-admit temporary decode buffers without
/// shrinking any live buffers sharing `res`, returning the previous reserved
/// byte count for reconciliation once temporary buffers drop.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit
/// `extra` bytes.
#[inline]
fn reserve_temp_decode(res: &mut FusedReservation, extra: usize) -> DataFusionResult<usize> {
    let prev = res.reserved();
    if extra > 0 {
        res.sync(prev.saturating_add(extra))?;
    }
    Ok(prev)
}

/// Reconciles `res` after temporary decode buffers drop while preserving
/// `prev_reserved` and any newly allocated [`ScalarTileScratch`] growth.
#[inline]
fn release_temp_decode(
    res: &mut FusedReservation,
    prev_reserved: usize,
    scratch_before: usize,
    scratch_after: usize,
) {
    let scratch_delta = scratch_after.saturating_sub(scratch_before);
    let target = prev_reserved.saturating_add(scratch_delta);
    if res.reserved() > target {
        let _ = res.sync_exact(target);
    }
}

#[cfg(test)]
mod reusable_dup_set_depot_tests {
    use datafusion::execution::memory_pool::GreedyMemoryPool;

    use super::*;
    use crate::oracle::fused::test_support::count_thread_allocations;

    /// A dup set borrowing depot storage that an earlier execution left full
    /// of stale keys and duplicate bits reuses it without a fresh allocation,
    /// and partitions that expand into stale storage, shrink, and re-expand
    /// see no stale key, duplicate flag, or zero-key state from that execution
    /// or from the previous partition.
    #[test]
    fn reused_depot_storage_never_leaks_stale_keys_or_duplicate_flags() {
        let (depot, pool) = RegionDepot::for_pool(Arc::new(GreedyMemoryPool::new(64 << 20)));
        let mut res = FusedReservation::new("dup_set", &pool);
        let hash = |k: u64| k.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut first = ReusableU64DupSet::try_take(4096, &depot, &mut res).expect("take");
        first.reset_for_partition(2048);
        for k in (0..2048_u64).chain(0..2048) {
            first.insert_with_hash(k, &hash);
        }
        assert_eq!(first.dup_count, 2048);
        let bytes = first.allocated_bytes();
        let mut storage = first.into_storage();
        storage.fill(u64::MAX);
        res.sync_exact(0).expect("release");
        depot.put_initialized_u64_vec(storage);
        let allocs = depot.allocs();

        let mut second = ReusableU64DupSet::try_take(4096, &depot, &mut res).expect("reuse");
        assert_eq!((depot.allocs(), second.allocated_bytes()), (allocs, bytes));
        assert_eq!(res.reserved(), bytes);
        for part_len in [16, 2048, 16, 1024] {
            second.reset_for_partition(part_len);
            let dups: Vec<bool> = [0, 7, u64::MAX, 7, 0, u64::MAX, 0]
                .into_iter()
                .map(|k| second.insert_with_hash(k, &hash))
                .collect();
            assert_eq!(dups, [false, false, false, true, true, true, false]);
            assert_eq!(second.eliminated_singletons(), 0);
        }
        let (_, allocs) = count_thread_allocations(|| {
            depot.put_initialized_u64_vec(second.into_storage());
            ReusableU64DupSet::try_take(4096, &depot, &mut res).expect("warm")
        });
        assert_eq!(allocs, 0, "warm single-buffer return and checkout");
    }
}
