/// Maximum number of decoded `<= 32`-entry restart blocks retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded memo before FIFO eviction.
const MAX_MEMOIZED_RESTART_BLOCKS: usize = 256;

/// Maximum cumulative payload and offset bytes retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded restart-block memo.
const MAX_MEMOIZED_RESTART_BLOCK_BYTES: usize = 2 << 20;

/// Compact decoded representation of one `<= 32`-entry front-coded restart
/// block retained in [`RestartBlockMemo`] so repeated and sibling-entry lookups
/// avoid re-executing compressed `OnPair`/`Pco` arrays.
#[derive(Debug)]
struct DecodedRestartBlock {
    /// Contiguous reconstructed bytes for all valid entries in this block.
    bytes: Box<[u8]>,
    /// Prefix offsets (`len == block_len + 1`) indexing into `bytes`.
    offsets: Box<[u32]>,
    /// Bitmask of valid (non-NULL) entries within this `<= 32`-entry block.
    valid_mask: u32,
    /// Exact per-block heap bytes charged for this block (`payload + offsets +
    /// struct + Arc strong/weak header`), independent of collection capacity.
    block_bytes: usize,
}

impl DecodedRestartBlock {
    /// Returns the reconstructed byte slice for entry `offset_in_block`, or
    /// `None` if that entry is NULL or out of bounds.
    #[inline]
    fn entry(&self, offset_in_block: usize) -> Option<&[u8]> {
        if offset_in_block >= 32 || (self.valid_mask & (1_u32 << offset_in_block)) == 0 {
            return None;
        }
        let start = *self.offsets.get(offset_in_block)? as usize;
        let end = *self.offsets.get(offset_in_block + 1)? as usize;
        self.bytes.get(start..end)
    }

    /// Computes the exact per-block heap footprint in bytes for a memoized
    /// restart block with `payload_bytes` reconstructed bytes and `block_len`
    /// entries (`payload + offsets + struct + Arc` strong/weak header).
    #[inline]
    fn block_bytes_for(payload_bytes: usize, block_len: usize) -> usize {
        let offsets_bytes = block_len
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<u32>());
        let arc_header_bytes = 2_usize.saturating_mul(std::mem::size_of::<usize>());
        payload_bytes
            .saturating_add(offsets_bytes)
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(arc_header_bytes)
    }
}

/// Bounded, durably governed FIFO memo of decoded `<= 32`-entry restart blocks
/// for one [`CachedFrontCodedFingerprintsEntry`], tracking per-block bytes,
/// in-flight concurrent reservations, and actual `HashMap`/`VecDeque` capacity
/// separately and releasing all charged bytes on drop.
#[derive(Debug, Default)]
struct RestartBlockMemo {
    /// Decoded blocks keyed by restart-block index (`code / FRONT_CODE_BLOCK_SIZE`).
    blocks: HashMap<u32, Arc<DecodedRestartBlock>>,
    /// Insertion order for bounded FIFO eviction.
    order: std::collections::VecDeque<u32>,
    /// Cumulative per-block heap bytes currently retained across `blocks`.
    total_block_bytes: usize,
    /// Number of in-flight concurrent misses holding pre-reserved memo slots.
    pending_slots: usize,
    /// Cumulative per-block heap bytes reserved by in-flight concurrent misses.
    pending_bytes: usize,
    /// Durable query-execution memory reservation tracking exact retained
    /// `total_block_bytes + pending_bytes + collection_bytes()` until drop.
    reservation: Option<MemoryReservation>,
}

impl RestartBlockMemo {
    /// Creates an empty [`RestartBlockMemo`] backed by optional durable
    /// `reservation`.
    fn with_reservation(reservation: Option<MemoryReservation>) -> Self {
        Self {
            blocks: HashMap::new(),
            order: std::collections::VecDeque::new(),
            total_block_bytes: 0,
            pending_slots: 0,
            pending_bytes: 0,
            reservation,
        }
    }

    /// Computes conservative power-of-two bucket count for a `hashbrown` map
    /// with reported capacity `cap`.
    #[inline]
    fn hash_map_buckets(cap: usize) -> usize {
        if cap == 0 {
            0
        } else if cap <= 3 {
            4
        } else if cap <= 7 {
            8
        } else {
            cap.saturating_mul(8).div_ceil(7).next_power_of_two()
        }
    }

    /// Computes conservative backing bytes for `buckets` `hashbrown` slots plus
    /// control bytes and SIMD group padding.
    #[inline]
    fn hash_map_bytes_for_buckets(buckets: usize) -> usize {
        if buckets == 0 {
            0
        } else {
            buckets
                .saturating_mul(std::mem::size_of::<(u32, Arc<DecodedRestartBlock>)>() + 1)
                .saturating_add(16)
        }
    }

    /// Returns the exact conservative heap bytes currently allocated by the
    /// `HashMap` bucket table (with control bytes) and `VecDeque` backing
    /// buffer.
    #[inline]
    fn collection_bytes(&self) -> usize {
        Self::hash_map_bytes_for_buckets(Self::hash_map_buckets(self.blocks.capacity()))
            .saturating_add(
                self.order
                    .capacity()
                    .saturating_mul(std::mem::size_of::<u32>()),
            )
    }

    /// Returns the exact total durable bytes currently tracked by this memo
    /// (`total_block_bytes + pending_bytes + collection_bytes()`).
    #[inline]
    fn total_charged_bytes(&self) -> usize {
        self.total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(self.collection_bytes())
    }

    /// Attempts to grow or shrink [`Self::reservation`] to `target_bytes`.
    fn try_sync_reservation(&mut self, target_bytes: usize) -> bool {
        let Some(res) = self.reservation.as_mut() else {
            return true;
        };
        let current = res.size();
        if target_bytes > current {
            res.try_grow(target_bytes - current).is_ok()
        } else {
            if current > target_bytes {
                res.shrink(current - target_bytes);
            }
            true
        }
    }

    /// Shrinks [`Self::reservation`] down to [`Self::total_charged_bytes`] when
    /// the current reservation exceeds actual retained + pending + collection
    /// bytes. Never ignores a growth failure.
    fn shrink_reservation_to_exact(&mut self) {
        let target = self.total_charged_bytes();
        if let Some(res) = self.reservation.as_mut() {
            let current = res.size();
            if current > target {
                res.shrink(current - target);
            }
        }
    }

    /// Looks up a previously decoded restart block by `block_idx`.
    #[inline]
    fn get(&self, block_idx: u32) -> Option<Arc<DecodedRestartBlock>> {
        self.blocks.get(&block_idx).map(Arc::clone)
    }

    /// Pre-reserves `block_bytes` (plus conservative next power-of-two
    /// `hashbrown` bucket-table and `VecDeque` capacity growth) in
    /// [`Self::reservation`] BEFORE allocating memoized block buffers, counting
    /// in-flight `pending_slots` and `pending_bytes` against
    /// [`MAX_MEMOIZED_RESTART_BLOCKS`] and
    /// [`MAX_MEMOIZED_RESTART_BLOCK_BYTES`] and evicting oldest FIFO entries
    /// (shrinking only evicted per-block bytes while keeping allocated
    /// collection capacity charged).
    fn try_reserve_for_insert(&mut self, block_idx: u32, block_bytes: usize) -> bool {
        if self.blocks.contains_key(&block_idx) || block_bytes > MAX_MEMOIZED_RESTART_BLOCK_BYTES {
            return false;
        }
        while self.blocks.len().saturating_add(self.pending_slots) >= MAX_MEMOIZED_RESTART_BLOCKS
            || self
                .total_block_bytes
                .saturating_add(self.pending_bytes)
                .saturating_add(block_bytes)
                > MAX_MEMOIZED_RESTART_BLOCK_BYTES
        {
            let Some(evict_key) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.blocks.remove(&evict_key) {
                self.total_block_bytes = self.total_block_bytes.saturating_sub(evicted.block_bytes);
            }
        }
        if self.blocks.len().saturating_add(self.pending_slots) >= MAX_MEMOIZED_RESTART_BLOCKS
            || self
                .total_block_bytes
                .saturating_add(self.pending_bytes)
                .saturating_add(block_bytes)
                > MAX_MEMOIZED_RESTART_BLOCK_BYTES
        {
            self.shrink_reservation_to_exact();
            return false;
        }

        let needed_entries = self
            .blocks
            .len()
            .saturating_add(self.pending_slots)
            .saturating_add(1);
        let cur_buckets = Self::hash_map_buckets(self.blocks.capacity());
        let projected_buckets = if needed_entries > self.blocks.capacity() {
            cur_buckets
                .saturating_mul(2)
                .max(8)
                .max(Self::hash_map_buckets(needed_entries))
        } else {
            cur_buckets
        };
        let projected_fifo_cap = if needed_entries > self.order.capacity() {
            self.order
                .capacity()
                .saturating_mul(2)
                .max(4)
                .max(needed_entries.next_power_of_two())
        } else {
            self.order.capacity()
        };
        let projected_collection_bytes = Self::hash_map_bytes_for_buckets(projected_buckets)
            .saturating_add(projected_fifo_cap.saturating_mul(std::mem::size_of::<u32>()));
        let target_bytes = self
            .total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(block_bytes)
            .saturating_add(projected_collection_bytes);

        if !self.try_sync_reservation(target_bytes) {
            self.shrink_reservation_to_exact();
            return false;
        }
        let extra_map = needed_entries.saturating_sub(self.blocks.len());
        let extra_fifo = needed_entries.saturating_sub(self.order.len());
        if self.blocks.try_reserve(extra_map).is_err()
            || self.order.try_reserve(extra_fifo).is_err()
        {
            self.shrink_reservation_to_exact();
            return false;
        }
        let exact_after_reserve = self
            .total_block_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(block_bytes)
            .saturating_add(self.collection_bytes());
        if !self.try_sync_reservation(exact_after_reserve) {
            self.shrink_reservation_to_exact();
            return false;
        }
        self.pending_slots = self.pending_slots.saturating_add(1);
        self.pending_bytes = self.pending_bytes.saturating_add(block_bytes);
        true
    }

    /// Releases `block_bytes` previously reserved via
    /// [`Self::try_reserve_for_insert`] when block reconstruction fails or is
    /// aborted before [`Self::commit_reserved`].
    fn release_uninserted(&mut self, block_bytes: usize) {
        self.pending_slots = self.pending_slots.saturating_sub(1);
        self.pending_bytes = self.pending_bytes.saturating_sub(block_bytes);
        self.shrink_reservation_to_exact();
    }

    /// Commits a block whose `block.block_bytes` were previously reserved via
    /// [`Self::try_reserve_for_insert`]. If another thread inserted `block_idx`
    /// concurrently, releases the duplicate block bytes while preserving exact
    /// collection capacity accounting.
    fn commit_reserved(&mut self, block_idx: u32, block: Arc<DecodedRestartBlock>) {
        self.pending_slots = self.pending_slots.saturating_sub(1);
        self.pending_bytes = self.pending_bytes.saturating_sub(block.block_bytes);
        if !self.blocks.contains_key(&block_idx)
            && self.blocks.len() < self.blocks.capacity()
            && self.order.len() < self.order.capacity()
        {
            self.total_block_bytes = self.total_block_bytes.saturating_add(block.block_bytes);
            self.blocks.insert(block_idx, block);
            self.order.push_back(block_idx);
        }
        self.shrink_reservation_to_exact();
    }

    /// Evicts unborrowed committed restart blocks (`Arc::strong_count == 1`),
    /// shrinks collection allocations when empty and idle, and reconciles the
    /// durable memo reservation.
    fn reclaim_unborrowed(&mut self) {
        self.order.retain(|block_idx| {
            let keep = self
                .blocks
                .get(block_idx)
                .is_some_and(|block| Arc::strong_count(block) > 1);
            if !keep && let Some(evicted) = self.blocks.remove(block_idx) {
                self.total_block_bytes = self.total_block_bytes.saturating_sub(evicted.block_bytes);
            }
            keep
        });
        if self.blocks.is_empty() && self.pending_slots == 0 {
            self.blocks.shrink_to_fit();
            self.order.shrink_to_fit();
        }
        self.shrink_reservation_to_exact();
    }
}

/// RAII guard for one in-flight [`RestartBlockMemo`] reservation, ensuring
/// `pending_slots`, `pending_bytes`, and [`MemoryReservation`] are always
/// released on early return or error if [`Self::commit`] is not called.
struct PendingRestartBlockGuard<'a> {
    /// Owning memo mutex.
    memo: &'a std::sync::Mutex<RestartBlockMemo>,
    /// Reserved per-block bytes for this in-flight miss.
    block_bytes: usize,
    /// Whether ownership was transferred via [`Self::commit`].
    committed: bool,
}

impl<'a> PendingRestartBlockGuard<'a> {
    /// Attempts to pre-reserve `block_bytes` for `block_idx` and returns a
    /// guard that commits or releases the reservation automatically.
    fn try_reserve(
        memo: &'a std::sync::Mutex<RestartBlockMemo>,
        block_idx: u32,
        block_bytes: usize,
    ) -> Option<Self> {
        let reserved = memo
            .lock()
            .is_ok_and(|mut guard| guard.try_reserve_for_insert(block_idx, block_bytes));
        reserved.then(|| Self {
            memo,
            block_bytes,
            committed: false,
        })
    }

    /// Returns the per-block bytes reserved by this guard.
    #[inline]
    fn block_bytes(&self) -> usize {
        self.block_bytes
    }

    /// Commits `block` under `block_idx` and disarms drop release.
    fn commit(mut self, block_idx: u32, block: Arc<DecodedRestartBlock>) {
        self.committed = true;
        if let Ok(mut guard) = self.memo.lock() {
            guard.commit_reserved(block_idx, block);
        }
    }
}

impl Drop for PendingRestartBlockGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut guard) = self.memo.lock()
        {
            guard.release_uninserted(self.block_bytes);
        }
    }
}

/// Fixture-scoped test counters for [`FrontCodedResolveScratch`] resolution work.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FrontCodedResolveMetrics {
    /// Number of valid restart-block memo misses resolved.
    pub(crate) valid_misses: usize,
    /// Number of valid restart-block memo hits resolved.
    pub(crate) memo_hits: usize,
    /// Number of [`FrontCodedResolveScratch`] instances constructed.
    pub(crate) scratch_constructions: usize,
    /// Number of memory-pool consumers registered during scratch construction.
    pub(crate) consumer_registrations: usize,
    /// Number of times `FrontCodedResolveScratch::output` capacity increased.
    pub(crate) scratch_growths: usize,
    /// Global allocator `alloc`+`alloc_zeroed`+`realloc` calls on warm misses.
    pub(crate) warm_resolution_alloc_calls: usize,
    /// Global allocator `realloc` calls on warm misses.
    pub(crate) warm_resolution_realloc_calls: usize,
    /// Global allocator requested bytes on warm misses.
    pub(crate) warm_resolution_allocated_bytes: usize,
    /// Global allocator calls on memo hits.
    pub(crate) memo_hit_alloc_calls: usize,
    /// Global allocator `realloc` calls on memo hits.
    pub(crate) memo_hit_realloc_calls: usize,
    /// Global allocator requested bytes on memo hits.
    pub(crate) memo_hit_allocated_bytes: usize,
}

/// Explicit fixture-owned test counters for [`FrontCodedResolveScratch`]
/// resolution work, shared between a [`CachedFrontCodedFingerprintsEntry`]
/// fixture (and any scratches it constructs) and the test observing it.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct FrontCodedResolveMetricsCollector {
    inner: std::sync::Mutex<FrontCodedResolveMetrics>,
}

#[cfg(test)]
impl FrontCodedResolveMetricsCollector {
    /// Applies `f` to the guarded [`FrontCodedResolveMetrics`] snapshot.
    fn update(&self, f: impl FnOnce(&mut FrontCodedResolveMetrics)) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard);
    }

    /// Resets this fixture collector's counters to zero.
    pub(crate) fn reset(&self) {
        self.update(|m| *m = FrontCodedResolveMetrics::default());
    }

    /// Snapshots this fixture collector's counters.
    #[must_use]
    pub(crate) fn snapshot(&self) -> FrontCodedResolveMetrics {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Conservative heap byte reservation for one session-local
/// [`vortex::encodings::pco::PcoScratchPool`] retaining a single
/// `PcoDecodeWorkspace` (`pco::DecompressorScratch` ~12.5 KiB plus vector/Arc
/// overhead).
const PCO_SCRATCH_POOL_RETAINED_BYTES: usize = 16 * 1024;

/// Fixed, zero-allocation capacity of live scratches tracked in
/// [`POOL_OPTIONAL_SCRATCHES`] for shared-[`MemoryPool`] optional retention
/// reclamation. A scratch refuses optional retention if the registry is full so
/// no scratch can ever hold un-reclaimable optional credit.
const MAX_POOL_OPTIONAL_SCRATCHES: usize = 256;

/// One weak registration tying an [`OptionalScratchRetention`] handle to the
/// [`MemoryPool`] admission domain against which it holds optional credit.
struct PoolOptionalSlot {
    /// Weak handle to the owning query [`MemoryPool`] (prevents address reuse
    /// while registered).
    pool: std::sync::Weak<dyn MemoryPool>,
    /// Weak handle to the reclaimable optional retention state.
    optional: std::sync::Weak<OptionalScratchRetention>,
}

/// Process-wide fixed-capacity, zero-allocation registry of live scratches
/// holding optional retention credit, keyed by shared [`MemoryPool`] identity
/// so mandatory decodes on any entry can reclaim active or idle optional credit
/// from any scratch sharing the same pool before returning OOM.
static POOL_OPTIONAL_SCRATCHES: std::sync::Mutex<
    [Option<PoolOptionalSlot>; MAX_POOL_OPTIONAL_SCRATCHES],
> = std::sync::Mutex::new([const { None }; MAX_POOL_OPTIONAL_SCRATCHES]);

/// Registers `optional` under `pool` in [`POOL_OPTIONAL_SCRATCHES`] while
/// pruning dead handles, returning `false` if all slots are occupied by live
/// scratches.
fn register_pool_optional_scratch(
    pool: &Arc<dyn MemoryPool>,
    optional: &Arc<OptionalScratchRetention>,
) -> bool {
    let mut slots = POOL_OPTIONAL_SCRATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut free_idx: Option<usize> = None;
    for (idx, slot) in slots.iter_mut().enumerate() {
        match slot.as_ref() {
            None => {
                if free_idx.is_none() {
                    free_idx = Some(idx);
                }
            }
            Some(entry) => {
                if entry.pool.strong_count() == 0 || entry.optional.strong_count() == 0 {
                    *slot = None;
                    if free_idx.is_none() {
                        free_idx = Some(idx);
                    }
                } else if std::ptr::addr_eq(entry.optional.as_ptr(), Arc::as_ptr(optional)) {
                    return true;
                }
            }
        }
    }
    if let Some(idx) = free_idx {
        slots[idx] = Some(PoolOptionalSlot {
            pool: Arc::downgrade(pool),
            optional: Arc::downgrade(optional),
        });
        true
    } else {
        false
    }
}

/// Removes `optional` (and any dead handles) from [`POOL_OPTIONAL_SCRATCHES`].
fn unregister_pool_optional_scratch(optional: &Arc<OptionalScratchRetention>) {
    let mut slots = POOL_OPTIONAL_SCRATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for slot in slots.iter_mut() {
        if let Some(entry) = slot.as_ref()
            && (entry.pool.strong_count() == 0
                || entry.optional.strong_count() == 0
                || std::ptr::addr_eq(entry.optional.as_ptr(), Arc::as_ptr(optional)))
        {
            *slot = None;
        }
    }
}

/// Reclaims optional recycler and `PcoScratchPool` retention from every live
/// scratch registered against `pool`, without holding
/// [`POOL_OPTIONAL_SCRATCHES`] during reclamation.
fn reclaim_pool_optional_scratches(pool: &Arc<dyn MemoryPool>) {
    let mut targets = [const { None }; MAX_POOL_OPTIONAL_SCRATCHES];
    let mut count = 0_usize;
    {
        let mut slots = POOL_OPTIONAL_SCRATCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in slots.iter_mut() {
            let Some(entry) = slot.as_ref() else {
                continue;
            };
            if entry.pool.strong_count() == 0 || entry.optional.strong_count() == 0 {
                *slot = None;
                continue;
            }
            if std::ptr::addr_eq(entry.pool.as_ptr(), Arc::as_ptr(pool)) {
                if let Some(opt) = entry.optional.upgrade() {
                    targets[count] = Some(opt);
                    count += 1;
                } else {
                    *slot = None;
                }
            }
        }
    }
    for opt in targets.into_iter().take(count).flatten() {
        opt.reclaim();
    }
}

/// Mutable optional decode retention state (`pco_pool` and `recycler` declared
/// before `reservation` so pooled buffers drop before releasing pool bytes).
struct OptionalScratchRetentionState {
    /// Admitted session-local PCO codec workspace pool, or `None` when disabled.
    pco_pool: Option<vortex::encodings::pco::PcoScratchPool>,
    /// Execution-local recycling allocator for transient `OnPair`/`Pco` buffers.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Bytes reserved for [`Self::recycler`] parked buffers.
    recycler_reserved_bytes: usize,
    /// Bytes reserved for [`Self::pco_pool`] codec workspace retention.
    pco_pool_reserved_bytes: usize,
    /// Query memory reservation governing optional recycler + PCO pool bytes.
    reservation: Option<MemoryReservation>,
}

/// Thread-safe reclaimable handle for one [`FrontCodedResolveScratch`]'s
/// optional recycler and `PcoScratchPool` retention.
struct OptionalScratchRetention {
    /// Lock-free mirror of `recycler_reserved_bytes + pco_pool_reserved_bytes`.
    reserved_bytes: std::sync::atomic::AtomicUsize,
    /// Set by [`Self::reclaim`] when a live `PcoScratchPool` was cleared so
    /// the owning scratch detaches it from `ExecutionCtx` before next decode.
    pco_detach_pending: std::sync::atomic::AtomicBool,
    /// Whether this handle is currently registered in
    /// [`POOL_OPTIONAL_SCRATCHES`] (mutated exclusively by the owning scratch).
    registered: std::sync::atomic::AtomicBool,
    /// Mutex-protected optional retention state.
    state: std::sync::Mutex<OptionalScratchRetentionState>,
}

impl std::fmt::Debug for OptionalScratchRetention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptionalScratchRetention")
            .field("reserved_bytes", &self.reserved_bytes())
            .finish_non_exhaustive()
    }
}

impl OptionalScratchRetention {
    /// Creates an empty optional retention controller bound to `recycler`.
    fn new(recycler: vortex::array::memory::RecyclingBufferAllocator) -> Self {
        Self {
            reserved_bytes: std::sync::atomic::AtomicUsize::new(0),
            pco_detach_pending: std::sync::atomic::AtomicBool::new(false),
            registered: std::sync::atomic::AtomicBool::new(false),
            state: std::sync::Mutex::new(OptionalScratchRetentionState {
                pco_pool: None,
                recycler,
                recycler_reserved_bytes: 0,
                pco_pool_reserved_bytes: 0,
                reservation: None,
            }),
        }
    }

    /// Returns total bytes currently reserved for optional retention.
    #[inline]
    fn reserved_bytes(&self) -> usize {
        self.reserved_bytes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns `true` when this handle is registered in
    /// [`POOL_OPTIONAL_SCRATCHES`].
    #[inline]
    fn is_registered(&self) -> bool {
        self.registered.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Consumes and returns whether a reclaimed `PcoScratchPool` must be
    /// detached from the owning scratch's `ExecutionCtx`.
    #[inline]
    fn take_pco_detach_pending(&self) -> bool {
        self.pco_detach_pending
            .load(std::sync::atomic::Ordering::Acquire)
            && self
                .pco_detach_pending
                .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Immediately frees parked recycler buffers and PCO codec workspaces,
    /// releases all optional pool reservations, and marks `PcoScratchPool` for
    /// session detachment.
    fn reclaim(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.recycler.set_max_retained_bytes(0);
        if let Some(pco_pool) = state.pco_pool.take() {
            pco_pool.clear();
            self.pco_detach_pending
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let optional_bytes = state
            .recycler_reserved_bytes
            .saturating_add(state.pco_pool_reserved_bytes);
        state.recycler_reserved_bytes = 0;
        state.pco_pool_reserved_bytes = 0;
        self.reserved_bytes
            .store(0, std::sync::atomic::Ordering::Release);
        if let Some(res) = state.reservation.as_mut()
            && optional_bytes > 0
        {
            res.shrink(optional_bytes.min(res.size()));
        }
    }

    /// Opportunistically admits `desired_recycler` plus
    /// [`PCO_SCRATCH_POOL_RETAINED_BYTES`] against `pool`, returning any newly
    /// created `PcoScratchPool` to attach to `ExecutionCtx`.
    ///
    /// Registers `self` in [`POOL_OPTIONAL_SCRATCHES`] BEFORE reserving optional
    /// bytes against `pool` so concurrent or subsequent mandatory decodes on any
    /// entry sharing `pool` can always reclaim this credit; refuses optional
    /// retention if the bounded registry is full.
    fn try_grow(
        self: &Arc<Self>,
        pool: Option<&Arc<dyn MemoryPool>>,
        desired_recycler: usize,
    ) -> Option<vortex::encodings::pco::PcoScratchPool> {
        let mut newly_registered = false;
        if let Some(p) = pool
            && !self.is_registered()
        {
            if !register_pool_optional_scratch(p, self) {
                return None;
            }
            self.registered
                .store(true, std::sync::atomic::Ordering::Release);
            newly_registered = true;
        }
        let (new_pco, active) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target_recycler = state.recycler_reserved_bytes.max(desired_recycler);
            let target_pco = PCO_SCRATCH_POOL_RETAINED_BYTES;
            if target_recycler == state.recycler_reserved_bytes && state.pco_pool.is_some() {
                return None;
            }
            let grow_by = target_recycler
                .saturating_sub(state.recycler_reserved_bytes)
                .saturating_add(target_pco.saturating_sub(state.pco_pool_reserved_bytes));
            let admitted = match pool {
                Some(p) => {
                    let res = state.reservation.get_or_insert_with(|| {
                        MemoryConsumer::new("bifrost-vortex-front-coded-resolve-optional")
                            .register(p)
                    });
                    grow_by == 0 || res.try_grow(grow_by).is_ok()
                }
                None => true,
            };
            if admitted {
                state.recycler_reserved_bytes = target_recycler;
                state.recycler.set_max_retained_bytes(target_recycler);
                state.pco_pool_reserved_bytes = target_pco;
                self.reserved_bytes.store(
                    target_recycler.saturating_add(target_pco),
                    std::sync::atomic::Ordering::Release,
                );
                let new_pco = state.pco_pool.is_none().then(|| {
                    let pco_pool = vortex::encodings::pco::PcoScratchPool::new();
                    state.pco_pool = Some(pco_pool.clone());
                    self.pco_detach_pending
                        .store(false, std::sync::atomic::Ordering::Release);
                    pco_pool
                });
                (new_pco, true)
            } else {
                (
                    None,
                    state.recycler_reserved_bytes > 0 || state.pco_pool.is_some(),
                )
            }
        };
        if newly_registered && !active {
            unregister_pool_optional_scratch(self);
            self.registered
                .store(false, std::sync::atomic::Ordering::Release);
        }
        new_pco
    }
}

/// Caller-owned reusable scratch buffer, Vortex execution context, and
/// governed query memory reservations for repeated deferred front-coded
/// dictionary entry resolution.
pub(crate) struct FrontCodedResolveScratch {
    /// Reusable decoded entry byte buffer retained at high-water capacity.
    output: Vec<u8>,
    /// Forked Vortex execution context backed by [`Self::recycler`] (and an
    /// admitted `PcoScratchPool` only while charged in [`Self::optional`]).
    exec: vortex::array::ExecutionCtx,
    /// Execution-local recycling allocator for transient `OnPair`/`Pco` buffers.
    recycler: vortex::array::memory::RecyclingBufferAllocator,
    /// Reclaimable optional retention controller; declared after `exec` and
    /// `recycler` so pooled buffers drop before releasing optional pool bytes.
    optional: Arc<OptionalScratchRetention>,
    /// Query memory pool for lazy optional retention registration.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Mandatory query memory reservation governing `output` and transient
    /// decode peak; declared last so `output` drops before releasing the pool.
    reservation: Option<MemoryReservation>,
    /// Test-only marker set after this scratch completes its first valid miss.
    #[cfg(test)]
    resolved_any_miss: bool,
    /// Optional fixture-owned metrics collector bound by the owning
    /// [`CachedFrontCodedFingerprintsEntry`].
    #[cfg(test)]
    metrics: Option<Arc<FrontCodedResolveMetricsCollector>>,
}

impl Drop for FrontCodedResolveScratch {
    fn drop(&mut self) {
        if self.optional.is_registered() {
            unregister_pool_optional_scratch(&self.optional);
        }
    }
}

impl FrontCodedResolveScratch {
    /// Builds a forked Vortex execution context backed by `recycler` and an
    /// optional admitted [`vortex::encodings::pco::PcoScratchPool`].
    fn build_exec(
        recycler: &vortex::array::memory::RecyclingBufferAllocator,
        pco_pool: Option<vortex::encodings::pco::PcoScratchPool>,
    ) -> vortex::array::ExecutionCtx {
        use vortex::array::VortexSessionExecute as _;

        let session = ORACLE_VORTEX_SESSION
            .fork()
            .with_allocator(recycler.as_allocator_ref());
        match pco_pool {
            Some(pool) => session.with_some(pool).create_execution_ctx(),
            None => session.create_execution_ctx(),
        }
    }

    /// Constructs one reusable front-coded resolution scratch bound to `pool`,
    /// without pre-attaching `PcoScratchPool` until optional retention is
    /// admitted.
    #[must_use]
    pub(crate) fn new(pool: Option<&Arc<dyn MemoryPool>>) -> Self {
        let recycler = vortex::array::memory::RecyclingBufferAllocator::new(0);
        let exec = Self::build_exec(&recycler, None);
        let optional = Arc::new(OptionalScratchRetention::new(recycler.clone()));
        Self {
            output: Vec::new(),
            exec,
            recycler,
            optional,
            pool: pool.map(Arc::clone),
            reservation: pool.map(|p| {
                MemoryConsumer::new("bifrost-vortex-front-coded-lazy-resolve").register(p)
            }),
            #[cfg(test)]
            resolved_any_miss: false,
            #[cfg(test)]
            metrics: None,
        }
    }

    /// Attaches a fixture-owned [`FrontCodedResolveMetricsCollector`] and
    /// records this scratch construction.
    #[cfg(test)]
    #[must_use]
    fn with_metrics(mut self, collector: &Arc<FrontCodedResolveMetricsCollector>) -> Self {
        let pooled = self.pool.is_some();
        collector.update(|m| {
            m.scratch_constructions = m.scratch_constructions.saturating_add(1);
            if pooled {
                m.consumer_registrations = m.consumer_registrations.saturating_add(1);
            }
        });
        self.metrics = Some(Arc::clone(collector));
        self
    }

    /// Detaches any reclaimed `PcoScratchPool` from [`Self::exec`].
    #[inline]
    fn detach_pco_pool_if_reclaimed(&mut self) {
        if self.optional.take_pco_detach_pending() {
            self.exec = Self::build_exec(&self.recycler, None);
        }
    }

    /// Settles [`Self::reservation`] down to [`Self::output`]'s exact capacity.
    #[inline]
    fn settle_mandatory_reservation(&mut self) {
        let live = self.output.capacity();
        if let Some(res) = self.reservation.as_mut()
            && res.size() > live
        {
            res.shrink(res.size() - live);
        }
    }

    /// Admits `peak_bytes` of mandatory scratch capacity in `reservation`,
    /// reclaiming optional retention (self, every active or idle scratch
    /// registered against `pool`, and unborrowed memo entries on `entry`)
    /// before returning OOM.
    fn admit_mandatory_reservation(
        reservation: Option<&mut MemoryReservation>,
        pool: Option<&Arc<dyn MemoryPool>>,
        optional: &OptionalScratchRetention,
        entry: &CachedFrontCodedFingerprintsEntry,
        peak_bytes: usize,
    ) -> Result<(), DataFusionError> {
        let Some(res) = reservation else {
            return Ok(());
        };
        if peak_bytes <= res.size() || res.try_grow(peak_bytes - res.size()).is_ok() {
            return Ok(());
        }
        optional.reclaim();
        if let Some(p) = pool {
            reclaim_pool_optional_scratches(p);
        }
        entry.reclaim_optional_memory();
        if peak_bytes > res.size() {
            res.try_grow(peak_bytes - res.size())?;
        }
        Ok(())
    }

    /// Expands optional recycler retention and attaches a charged session-local
    /// `PcoScratchPool` after consumer completion when the pool admits both.
    fn grow_optional_retention_if_admitted(&mut self, before_req: u64) {
        let delta_req = usize::try_from(
            self.recycler
                .stats()
                .requested_bytes
                .saturating_sub(before_req),
        )
        .unwrap_or(0);
        if delta_req == 0 {
            return;
        }
        let desired_recycler = delta_req.checked_next_power_of_two().unwrap_or(delta_req);
        if let Some(pco_pool) = self.optional.try_grow(self.pool.as_ref(), desired_recycler) {
            self.exec = Self::build_exec(&self.recycler, Some(pco_pool));
            self.detach_pco_pool_if_reclaimed();
        }
    }

    /// Records test-only metrics for a restart-block memo hit.
    #[cfg(test)]
    fn record_memo_hit_metrics(
        &self,
        entry: &CachedFrontCodedFingerprintsEntry,
        memo_stats: crate::oracle::fused::test_support::AllocStats,
    ) {
        entry
            .resolve_block_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::oracle::vortex_engine::german_str::record_restart_block_resolution();
        let collector = self.metrics.as_deref().unwrap_or(&entry.resolve_metrics);
        collector.update(|m| {
            m.memo_hits = m.memo_hits.saturating_add(1);
            m.memo_hit_alloc_calls = m
                .memo_hit_alloc_calls
                .saturating_add(memo_stats.total_calls());
            m.memo_hit_realloc_calls = m
                .memo_hit_realloc_calls
                .saturating_add(memo_stats.realloc_calls);
            m.memo_hit_allocated_bytes = m.memo_hit_allocated_bytes.saturating_add(
                memo_stats
                    .allocated_bytes
                    .saturating_add(memo_stats.reallocated_bytes),
            );
        });
    }

    /// Records test-only metrics for a restart-block memo miss.
    #[cfg(test)]
    fn record_miss_metrics(
        &mut self,
        entry: &CachedFrontCodedFingerprintsEntry,
        before_cap: usize,
        miss_stats: crate::oracle::fused::test_support::AllocStats,
    ) {
        let grew = self.allocated_bytes() > before_cap;
        let is_warm = self.resolved_any_miss;
        self.resolved_any_miss = true;
        let collector = self.metrics.as_deref().unwrap_or(&entry.resolve_metrics);
        collector.update(|m| {
            m.valid_misses = m.valid_misses.saturating_add(1);
            if grew {
                m.scratch_growths = m.scratch_growths.saturating_add(1);
            }
            if is_warm {
                m.warm_resolution_alloc_calls = m
                    .warm_resolution_alloc_calls
                    .saturating_add(miss_stats.total_calls());
                m.warm_resolution_realloc_calls = m
                    .warm_resolution_realloc_calls
                    .saturating_add(miss_stats.realloc_calls);
                m.warm_resolution_allocated_bytes =
                    m.warm_resolution_allocated_bytes.saturating_add(
                        miss_stats
                            .allocated_bytes
                            .saturating_add(miss_stats.reallocated_bytes),
                    );
            }
        });
    }

    /// Resolves `code` from `entry` into this reusable scratch (or borrows a
    /// cached restart block on memo hit) and invokes `f` with the resolved
    /// `Option<&[u8]>`.
    ///
    /// Optional recycler and `PcoScratchPool` retention is never reserved
    /// before `f` completes, and any held optional retention is reclaimable by
    /// nested or sibling mandatory decodes before returning OOM.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses mandatory scratch admission even after reclaiming optional
    /// retention, or [`DataFusionError::External`] if decoding fails.
    pub(crate) fn with_entry<R>(
        &mut self,
        entry: &CachedFrontCodedFingerprintsEntry,
        code: u32,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let target_idx = usize::try_from(code).ok();
        let Some(target_idx) =
            target_idx.filter(|&i| entry.table.is_valid(code) && i < entry.raw_encoded.len())
        else {
            let result = f(None);
            self.detach_pco_pool_if_reclaimed();
            return Ok(result);
        };
        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let offset_in_block = target_idx - block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        if let Ok(block_idx) = u32::try_from(block_idx_usize) {
            #[cfg(test)]
            let (cached_block, memo_stats) =
                crate::oracle::fused::test_support::count_thread_allocation_stats(|| {
                    entry
                        .block_memo
                        .lock()
                        .ok()
                        .and_then(|memo| memo.get(block_idx))
                });
            #[cfg(not(test))]
            let cached_block = entry
                .block_memo
                .lock()
                .ok()
                .and_then(|memo| memo.get(block_idx));
            if let Some(block) = cached_block {
                #[cfg(test)]
                self.record_memo_hit_metrics(entry, memo_stats);
                let result = f(block.entry(offset_in_block));
                self.detach_pco_pool_if_reclaimed();
                return Ok(result);
            }
        }

        self.detach_pco_pool_if_reclaimed();
        let before_cap = self.allocated_bytes();
        let before_req = self.recycler.stats().requested_bytes;
        let optional = &self.optional;
        let pool = self.pool.as_ref();
        let mut admit_err: Option<DataFusionError> = None;
        let mut admit = |peak_bytes: usize| -> VortexResult<()> {
            if let Err(err) = Self::admit_mandatory_reservation(
                self.reservation.as_mut(),
                pool,
                optional,
                entry,
                peak_bytes,
            ) {
                admit_err = Some(err);
                return Err(vortex::error::vortex_err!(
                    "query memory pool exhausted growing lazy front-coded resolve scratch"
                ));
            }
            Ok(())
        };

        #[cfg(test)]
        let (resolved, miss_stats) =
            crate::oracle::fused::test_support::count_thread_allocation_stats(|| {
                entry.resolve_entry_bytes_into(code, &mut self.output, &mut self.exec, &mut admit)
            });
        #[cfg(not(test))]
        let resolved =
            entry.resolve_entry_bytes_into(code, &mut self.output, &mut self.exec, &mut admit);

        self.detach_pco_pool_if_reclaimed();
        self.settle_mandatory_reservation();
        if let Some(err) = admit_err {
            return Err(err);
        }
        let valid = resolved.map_err(|err| DataFusionError::External(Box::new(err)))?;
        #[cfg(test)]
        self.record_miss_metrics(entry, before_cap, miss_stats);
        let _ = before_cap;
        let result = f(valid.then_some(self.output.as_slice()));
        self.detach_pco_pool_if_reclaimed();
        if valid {
            self.grow_optional_retention_if_admitted(before_req);
        }
        Ok(result)
    }

    /// Returns the retained byte capacity of the reusable output buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.output.capacity()
    }

    /// Returns `true` when this scratch's execution session currently attaches
    /// a `PcoScratchPool`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_pco_scratch_pool(&self) -> bool {
        use vortex::session::SessionExt as _;
        self.exec
            .session()
            .get_opt::<vortex::encodings::pco::PcoScratchPool>()
            .is_some()
    }

    /// Returns bytes currently reserved for optional retention on this scratch.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn optional_reserved_bytes(&self) -> usize {
        self.optional.reserved_bytes()
    }

    /// Returns `(retained_bytes, requested_bytes)` from [`Self::recycler`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn recycler_bytes(&self) -> (usize, usize) {
        let s = self.recycler.stats();
        (
            s.retained_bytes,
            usize::try_from(s.requested_bytes).unwrap_or(0),
        )
    }
}

/// Retained compact front-coded dictionary fingerprint entry pairing an exact
/// 16-byte-per-code [`DictFingerprintTable`], the lightweight front-coded
/// source handle for deferred single-block exact-byte resolution, a bounded
/// restart-block memo for repeated/sibling compressed lookups, and the
/// query-execution [`MemoryReservation`] kept alive until the last borrower
/// drops.
#[derive(Debug)]
pub struct CachedFrontCodedFingerprintsEntry {
    /// Compact 16-byte-per-code 128-bit fingerprint table shared zero-copy
    /// across warm cross-query hits.
    pub(crate) table: Arc<DictFingerprintTable>,
    /// Shared charged byte-length owner (`0` for NULL entries, distinguished
    /// from valid empty strings via [`Self::table`]) retaining its own
    /// independent memory reservation across warm hits and length consumers.
    pub(crate) byte_lengths: Arc<ChargedByteLengths>,
    /// Original front-coded source array retained for O(1) single-block
    /// deferred exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is the empty string `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""` when a dictionary
    /// contains duplicate empty entries (`None` in all deduplicated dicts).
    extra_empty_codes: Option<Arc<[u32]>>,
    /// Bounded FIFO memo of decoded `<= 32`-entry restart blocks for compressed
    /// (`OnPair`/`Pco`) sources so repeated candidate and sibling lookups avoid
    /// re-decompressing the same restart block.
    block_memo: std::sync::Mutex<RestartBlockMemo>,
    /// Query-execution memory pool used to govern lazy restart-block decode and
    /// streamed entry-visit scratch buffers.
    pool: Option<Arc<dyn MemoryPool>>,
    /// Query-execution memory reservation held for the exact lifetime of this
    /// retained entry (`16 B/code` table + validity + defined struct/map overhead;
    /// [`Self::byte_lengths`] carries its own independent reservation inside
    /// [`ChargedByteLengths`]).
    _reservation: Option<MemoryReservation>,
    /// Optional handle pinning the cross-query [`ResidentFrontCodedFingerprints`]
    /// entry (and its [`MetadataReservation`]) alive while any warm borrower
    /// still references `table`, `byte_lengths`, or `raw_encoded`, even after
    /// cache eviction.
    resident: Option<Arc<ResidentFrontCodedFingerprints>>,
    /// Test-only counter of deferred restart-block decodes performed via
    /// [`Self::resolve_entry_bytes_into`].
    #[cfg(test)]
    resolve_block_calls: std::sync::atomic::AtomicUsize,
    /// Test-only cumulative count of compressed dictionary views materialized
    /// across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(test)]
    decoded_compressed_views: std::sync::atomic::AtomicUsize,
    /// Test-only high-water mark of compressed dictionary views materialized in
    /// any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(test)]
    max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize,
    /// Fixture-owned test metrics collector bound to scratches created from this
    /// entry.
    #[cfg(test)]
    pub(crate) resolve_metrics: Arc<FrontCodedResolveMetricsCollector>,
}

/// Incrementally builds a [`DecodedRestartBlock`] from decoded prefix/tail
/// entries across one `<= 32`-entry compressed restart block.
struct RestartBlockMemoBuilder {
    /// Contiguous reconstructed UTF-8/binary bytes for the block.
    bytes: Vec<u8>,
    /// Cumulative byte offsets (`len == entries + 1`).
    offsets: Vec<u32>,
    /// Bitmask of valid entries within the `<= 32`-entry block.
    valid_mask: u32,
    /// Byte start offset of the previous entry inside `bytes`.
    prev_start: usize,
    /// Byte end offset of the previous entry inside `bytes`.
    prev_end: usize,
}

impl RestartBlockMemoBuilder {
    /// Allocates buffers sized to pre-measured `payload_bytes` and `block_len`.
    fn new(payload_bytes: usize, block_len: usize) -> Self {
        let mut offsets = Vec::with_capacity(block_len.saturating_add(1));
        offsets.push(0_u32);
        Self {
            bytes: Vec::with_capacity(payload_bytes),
            offsets,
            valid_mask: 0,
            prev_start: 0,
            prev_end: 0,
        }
    }

    /// Appends a NULL slot, resetting front-coded prefix state.
    fn push_null(&mut self) {
        let cur_end = self.bytes.len();
        self.offsets
            .push(u32::try_from(cur_end).expect("checked fits u32"));
        self.prev_start = cur_end;
        self.prev_end = cur_end;
    }

    /// Appends an already-decoded entry slice for `local_idx`.
    fn push_decoded(&mut self, decoded: &[u8], local_idx: usize) {
        let cur_start = self.bytes.len();
        self.bytes.extend_from_slice(decoded);
        let cur_end = self.bytes.len();
        self.offsets
            .push(u32::try_from(cur_end).expect("checked fits u32"));
        self.valid_mask |= 1_u32 << local_idx;
        self.prev_start = cur_start;
        self.prev_end = cur_end;
    }

    /// Reconstructs and appends a tail entry after `target_idx` directly from
    /// the previously recorded entry in `self.bytes`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if prefix decoding fails.
    fn push_tail_encoded(
        &mut self,
        encoded: &[u8],
        idx: usize,
        local_idx: usize,
    ) -> VortexResult<()> {
        use vortex::layout::layouts::dict::parse_front_coded_prefix;

        let cur_start = self.bytes.len();
        let prev_len = self.prev_end.saturating_sub(self.prev_start);
        let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)?;
        self.bytes
            .extend_from_within(self.prev_start..self.prev_start + shared);
        self.bytes.extend_from_slice(suffix);
        let cur_end = self.bytes.len();
        self.offsets
            .push(u32::try_from(cur_end).expect("checked fits u32"));
        self.valid_mask |= 1_u32 << local_idx;
        self.prev_start = cur_start;
        self.prev_end = cur_end;
        Ok(())
    }

    /// Finalizes the [`DecodedRestartBlock`] when all `block_len` entries were
    /// recorded.
    fn finish(self, block_len: usize, block_bytes: usize) -> Option<DecodedRestartBlock> {
        (self.offsets.len() == block_len + 1).then(|| DecodedRestartBlock {
            bytes: self.bytes.into_boxed_slice(),
            offsets: self.offsets.into_boxed_slice(),
            valid_mask: self.valid_mask,
            block_bytes,
        })
    }
}

impl CachedFrontCodedFingerprintsEntry {
    /// Returns the original front-coded source array retained for deferred
    /// fallback decoding.
    #[inline]
    #[must_use]
    pub(crate) fn raw_encoded(&self) -> &vortex::array::ArrayRef {
        &self.raw_encoded
    }

    /// Returns `(has_at_most_one_empty_entry, first_empty_code)` when this
    /// dictionary contains no `NULL` entries, or `None` when entry-level
    /// validity must be checked.
    #[inline]
    #[must_use]
    pub(crate) fn fast_empty_code_info(&self) -> Option<(bool, Option<u32>)> {
        if self.table.validity.is_some() {
            return None;
        }
        Some((self.extra_empty_codes.is_none(), self.empty_code))
    }

    /// Returns the cached decoded byte length of dictionary entry `code`, or
    /// `None` if `code` is NULL or out of bounds.
    ///
    /// NULL validity is checked separately against [`Self::table`] so a valid
    /// empty string `""` returns `Some(0)` while a NULL entry returns `None`.
    #[inline]
    #[must_use]
    pub(crate) fn byte_len(&self, code: usize) -> Option<usize> {
        if let Some(resident) = self.resident.as_ref() {
            return resident.byte_len(code);
        }
        let code_u32 = u32::try_from(code).ok()?;
        if !self.table.is_valid(code_u32) {
            return None;
        }
        self.byte_lengths.get(code).map(|&len| len as usize)
    }

    /// Returns the shared immutable per-code byte-length slice (`0` for NULLs).
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn byte_lengths(&self) -> &Arc<[u32]> {
        self.byte_lengths.as_arc()
    }

    /// Returns the shared charged byte-length owner (`0` for NULLs) retaining
    /// its independent memory reservation.
    #[inline]
    #[must_use]
    pub(crate) fn charged_byte_lengths(&self) -> &Arc<ChargedByteLengths> {
        &self.byte_lengths
    }

    /// Constructs an unreserved [`CachedFrontCodedFingerprintsEntry`] from a
    /// custom [`DictFingerprintTable`] and front-coded source array for
    /// collision-separation unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(
        table: DictFingerprintTable,
        raw_encoded: vortex::array::ArrayRef,
    ) -> Self {
        let byte_lengths = ChargedByteLengths::uncharged(compute_test_front_coded_byte_lengths(
            &table,
            &raw_encoded,
        ));
        let mut empty_code = None;
        let mut extra_empty = Vec::new();
        for (idx, &len) in byte_lengths.as_slice().iter().enumerate() {
            if let Ok(code_u32) = u32::try_from(idx)
                && len == 0
                && table.is_valid(code_u32)
            {
                if empty_code.is_none() {
                    empty_code = Some(code_u32);
                } else {
                    extra_empty.push(code_u32);
                }
            }
        }
        Self {
            table: Arc::new(table),
            byte_lengths,
            raw_encoded,
            empty_code,
            extra_empty_codes: (!extra_empty.is_empty()).then(|| Arc::from(extra_empty)),
            block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
            pool: None,
            _reservation: None,
            resident: None,
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            resolve_metrics: Arc::new(FrontCodedResolveMetricsCollector::default()),
        }
    }

    /// Attaches a [`MemoryPool`] to a test [`CachedFrontCodedFingerprintsEntry`]
    /// so lazy resolution and streamed traversal tests can assert memory-pool
    /// refusal before allocation.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_pool_for_test(mut self, pool: Arc<dyn MemoryPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Returns `true` when `code` is a valid empty-string (`""`) dictionary entry.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty_code(&self, code: u32) -> bool {
        if self.empty_code == Some(code) {
            return true;
        }
        self.extra_empty_codes
            .as_deref()
            .is_some_and(|extra| extra.contains(&code))
    }

    /// Returns the unique empty-string code when the dictionary contains
    /// strictly one empty entry, enabling O(1) register comparison on hot loops.
    #[inline]
    #[must_use]
    pub(crate) fn unique_empty_code(&self) -> Option<u32> {
        if self.extra_empty_codes.is_none() {
            self.empty_code
        } else {
            None
        }
    }

    /// Constructs a reusable [`FrontCodedResolveScratch`] bound to this
    /// entry's query execution memory pool.
    #[must_use]
    pub(crate) fn resolution_scratch(&self) -> FrontCodedResolveScratch {
        let scratch = FrontCodedResolveScratch::new(self.pool.as_ref());
        #[cfg(test)]
        let scratch = scratch.with_metrics(&self.resolve_metrics);
        scratch
    }

    /// Reclaims unborrowed committed restart-block memo entries on this entry.
    fn reclaim_optional_memory(&self) {
        if let Ok(mut memo) = self.block_memo.lock() {
            memo.reclaim_unborrowed();
        }
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` using
    /// caller-owned `scratch` and invokes `f` with the resolved
    /// `Option<&[u8]>`, decoding only the enclosing `<= 32`-entry restart block
    /// without expanding the full dictionary.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses scratch growth, or [`DataFusionError::External`] if the
    /// front-coded restart block cannot be decoded.
    pub(crate) fn with_resolved_entry_bytes<R>(
        &self,
        code: u32,
        scratch: &mut FrontCodedResolveScratch,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        scratch.with_entry(self, code, f)
    }

    /// Borrows `self.raw_encoded` directly or stages a canonical `VarBinView`
    /// under `active_pool` admission for streamed front-coded entry visits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `active_pool` refuses
    /// staging admission or [`DataFusionError::External`] if canonicalization
    /// fails.
    #[cfg(test)]
    fn stage_streamed_source(
        &self,
        active_pool: Option<&Arc<dyn MemoryPool>>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> DataFusionResult<(FrontCodedEncodedSource, Option<MemoryReservation>)> {
        use vortex::array::arrays::VarBinViewArray;

        let n = self.raw_encoded.len();
        let mut staging_res = active_pool
            .map(|p| MemoryConsumer::new("bifrost-vortex-front-coded-stream-staging").register(p));
        if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(&self.raw_encoded, exec_ctx) {
            return Ok((borrowed, staging_res));
        }
        let staging_est = usize::try_from(self.raw_encoded.nbytes())
            .unwrap_or(0)
            .max(n.saturating_mul(std::mem::size_of::<u128>()));
        if let Some(ref mut res) = staging_res {
            res.try_grow(staging_est)?;
        }
        let vbv = self
            .raw_encoded
            .clone()
            .execute::<VarBinViewArray>(exec_ctx)
            .map_err(|err| DataFusionError::External(Box::new(err)))?;
        Ok((FrontCodedEncodedSource::VarBinView { vbv }, staging_res))
    }

    /// Grows `rolling_buf` to at least `needed_len` bytes while admitting the
    /// full `old + next` reallocation overlap against `rolling_res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pool admission or
    /// allocation fails.
    #[cfg(test)]
    fn grow_streamed_rolling_buf(
        rolling_buf: &mut Vec<u8>,
        reserved_cap: &mut usize,
        rolling_res: &mut Option<MemoryReservation>,
        needed_len: usize,
    ) -> DataFusionResult<()> {
        let next_cap = needed_len.next_power_of_two();
        if let Some(res) = rolling_res.as_mut() {
            res.try_grow(next_cap)?;
        }
        if rolling_buf
            .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
            .is_err()
        {
            if let Some(res) = rolling_res.as_mut() {
                res.shrink(next_cap.min(res.size()));
            }
            return Err(DataFusionError::ResourcesExhausted(
                "allocator refused growing front-coded streamed rolling buffer".to_owned(),
            ));
        }
        let old_cap = *reserved_cap;
        *reserved_cap = rolling_buf.capacity();
        if let Some(res) = rolling_res.as_mut() {
            res.shrink(old_cap.min(res.size()));
            let extra = reserved_cap.saturating_sub(next_cap);
            if extra > 0 {
                res.try_grow(extra)?;
            }
        }
        Ok(())
    }

    /// Streams every entry `(code, Option<&[u8]>)` of this front-coded
    /// dictionary in a single pass using one `O(max_entry_len)` rolling buffer
    /// governed by `pool` (or `self.pool`), with full `old + next` reallocation
    /// overlap admission and zero full `FlatDict` expansion.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory-pool refusal,
    /// [`DataFusionError::Execution`] on cooperative cancellation,
    /// [`DataFusionError::External`] on corrupt front-coded data, or propagates
    /// any error returned by `f`.
    #[cfg(test)]
    pub(crate) fn visit_entries_streamed(
        &self,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: Option<&CancellationToken>,
        mut f: impl FnMut(u32, Option<&[u8]>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        use vortex::array::VortexSessionExecute as _;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let active_pool = pool.or(self.pool.as_ref());
        let n = self.raw_encoded.len();
        let (source, staging_res) = self.stage_streamed_source(active_pool, &mut exec_ctx)?;

        let initial_cap = 128_usize;
        let mut rolling_res = active_pool
            .map(|p| MemoryConsumer::new("bifrost-vortex-front-coded-stream-rolling").register(p));
        if let Some(ref mut res) = rolling_res {
            res.try_grow(initial_cap)?;
        }
        let mut rolling_buf: Vec<u8> = Vec::new();
        if rolling_buf.try_reserve_exact(initial_cap).is_err() {
            return Err(DataFusionError::ResourcesExhausted(
                "allocator refused front-coded streamed rolling buffer".to_owned(),
            ));
        }
        let mut reserved_cap = rolling_buf.capacity();
        if let Some(ref mut res) = rolling_res
            && reserved_cap > res.size()
        {
            res.try_grow(reserved_cap - res.size())?;
        }
        let all_valid = self.table.validity.is_none();

        for idx in 0..n {
            if idx.trailing_zeros() >= 10 && cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let code = u32::try_from(idx).expect("dictionary code fits in u32");
            if !all_valid && !self.table.is_valid(code) {
                rolling_buf.clear();
                f(code, None)?;
                continue;
            }
            let encoded = source.encoded_slice(idx).ok_or_else(|| {
                DataFusionError::External(Box::new(vortex::error::vortex_err!(
                    "corrupt front-coded dictionary entry at index {idx}"
                )))
            })?;
            let (shared, suffix) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                (0_usize, encoded)
            } else {
                parse_front_coded_prefix(encoded, idx, rolling_buf.len())
                    .map_err(|err| DataFusionError::External(Box::new(err)))?
            };
            let needed_len = shared.saturating_add(suffix.len());
            if needed_len > reserved_cap {
                Self::grow_streamed_rolling_buf(
                    &mut rolling_buf,
                    &mut reserved_cap,
                    &mut rolling_res,
                    needed_len,
                )?;
            }
            rolling_buf.truncate(shared);
            rolling_buf.extend_from_slice(suffix);
            f(code, Some(rolling_buf.as_slice()))?;
        }
        drop(rolling_buf);
        drop(rolling_res);
        drop(source);
        drop(staging_res);
        Ok(())
    }

    /// Returns the number of deferred restart-block decodes performed on this
    /// entry via [`Self::resolve_entry_bytes_into`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resolve_block_calls(&self) -> usize {
        self.resolve_block_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the cumulative number of compressed dictionary views
    /// materialized across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn decoded_compressed_views(&self) -> usize {
        self.decoded_compressed_views
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the maximum number of compressed dictionary views materialized
    /// in any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn max_decoded_compressed_views_per_call(&self) -> usize {
        self.max_decoded_compressed_views_per_call
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the durable bytes currently charged and retained in this entry's
    /// restart-block memo.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn memo_charged_bytes(&self) -> usize {
        self.block_memo
            .lock()
            .map_or(0, |memo| memo.total_charged_bytes())
    }

    /// Resets the deferred restart-block decode counters to zero for tests.
    #[cfg(test)]
    pub(crate) fn reset_resolve_block_calls(&self) {
        self.resolve_block_calls
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.decoded_compressed_views
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.max_decoded_compressed_views_per_call
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resets this entry's fixture-owned [`FrontCodedResolveMetrics`] to zero.
    #[cfg(test)]
    pub(crate) fn reset_resolve_metrics(&self) {
        self.resolve_metrics.reset();
    }

    /// Snapshots this entry's fixture-owned [`FrontCodedResolveMetrics`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resolve_metrics(&self) -> FrontCodedResolveMetrics {
        self.resolve_metrics.snapshot()
    }

    /// Copies an already memoized restart-block entry into `out`, returning
    /// `Ok(Some(valid))` on a memo hit or `Ok(None)` on a memo miss.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `admit_scratch` rejects growing `out` or exact
    /// reservation fails.
    fn try_resolve_from_memo(
        &self,
        block_idx_usize: usize,
        offset_in_block: usize,
        out: &mut Vec<u8>,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<Option<bool>> {
        let Ok(block_idx) = u32::try_from(block_idx_usize) else {
            return Ok(None);
        };
        let cached_block = self
            .block_memo
            .lock()
            .ok()
            .and_then(|memo| memo.get(block_idx));
        let Some(block) = cached_block else {
            return Ok(None);
        };
        let Some(entry) = block.entry(offset_in_block) else {
            return Ok(Some(false));
        };
        if entry.len() > out.capacity() {
            let peak_bytes = out.capacity().saturating_add(entry.len());
            admit_scratch(peak_bytes)?;
            out.try_reserve_exact(entry.len()).map_err(|err| {
                vortex::error::vortex_err!(
                    "failed to reserve exact front-coded block scratch: {err}"
                )
            })?;
        }
        out.extend_from_slice(entry);
        Ok(Some(true))
    }

    /// Decodes one front-coded entry at `idx` into `out`, admitting scratch
    /// growth (including any `transient_decode_bytes` live during compressed
    /// block decode) before reserving capacity.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if prefix parsing, scratch admission, or
    /// allocation fails.
    fn decode_front_coded_entry_into(
        out: &mut Vec<u8>,
        idx: usize,
        encoded: &[u8],
        transient_decode_bytes: usize,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<()> {
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        if idx.is_multiple_of(FRONT_CODE_BLOCK_SIZE) {
            let needed_len = encoded.len();
            out.clear();
            if needed_len > out.capacity() {
                let peak_bytes = out
                    .capacity()
                    .saturating_add(needed_len)
                    .saturating_add(transient_decode_bytes);
                admit_scratch(peak_bytes)?;
                out.try_reserve_exact(needed_len).map_err(|err| {
                    vortex::error::vortex_err!(
                        "failed to reserve exact front-coded block scratch: {err}"
                    )
                })?;
            }
            out.extend_from_slice(encoded);
        } else {
            let (shared, suffix) = parse_front_coded_prefix(encoded, idx, out.len())?;
            let needed_len = shared.saturating_add(suffix.len());
            if needed_len > out.capacity() {
                let peak_bytes = out
                    .capacity()
                    .saturating_add(needed_len)
                    .saturating_add(transient_decode_bytes);
                admit_scratch(peak_bytes)?;
                out.try_reserve_exact(needed_len.saturating_sub(out.len()))
                    .map_err(|err| {
                        vortex::error::vortex_err!(
                            "failed to reserve exact front-coded block scratch: {err}"
                        )
                    })?;
            }
            out.truncate(shared);
            out.extend_from_slice(suffix);
        }
        Ok(())
    }

    /// Walks an uncompressed front-coded restart block from `block_start`
    /// through `target_idx`, writing the decoded entry bytes into `out`.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on corrupt front-coded entries or scratch
    /// admission failure.
    fn decode_uncompressed_restart_block(
        source: &FrontCodedEncodedSource,
        block_start: usize,
        target_idx: usize,
        out: &mut Vec<u8>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<bool> {
        let mask = source.validity_mask(exec_ctx)?;
        let all_valid = mask.all_true();
        for idx in block_start..=target_idx {
            if !all_valid && !mask.value(idx) {
                out.clear();
                continue;
            }
            let encoded = source.encoded_slice(idx).ok_or_else(|| {
                vortex::error::vortex_err!("corrupt front-coded dictionary entry at index {idx}")
            })?;
            Self::decode_front_coded_entry_into(out, idx, encoded, 0, admit_scratch)?;
        }
        Ok(true)
    }

    /// Computes exact reconstructed payload bytes across a compressed
    /// `<= 32`-entry restart block for durable memo pre-reservation.
    ///
    /// Returns `None` if the block exceeds `32` entries, overflows `u32`
    /// offsets, or contains corrupt prefix headers.
    fn measure_compressed_block_payload(
        source: &FrontCodedEncodedSource,
        mask: &vortex::mask::Mask,
        all_valid: bool,
        block_start: usize,
        decode_end: usize,
    ) -> Option<usize> {
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let block_len = decode_end - block_start;
        if block_len > 32 {
            return None;
        }
        let mut exact_payload_bytes = 0_usize;
        let mut scan_prev_len = 0_usize;
        for idx in block_start..decode_end {
            let local_idx = idx - block_start;
            if !all_valid && !mask.value(local_idx) {
                scan_prev_len = 0;
                continue;
            }
            let encoded = source.encoded_slice(local_idx)?;
            let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                encoded.len()
            } else {
                let (shared, suffix) =
                    parse_front_coded_prefix(encoded, idx, scan_prev_len).ok()?;
                shared.saturating_add(suffix.len())
            };
            exact_payload_bytes = exact_payload_bytes.saturating_add(cur_len);
            scan_prev_len = cur_len;
        }
        u32::try_from(exact_payload_bytes)
            .ok()
            .map(|_| exact_payload_bytes)
    }

    /// Decodes a sliced compressed restart block, resolving `target_idx` into
    /// `out` and opportunistically building a durably pre-reserved
    /// [`DecodedRestartBlock`] memo entry for the full block.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on corrupt front-coded entries or scratch
    /// admission failure.
    fn decode_compressed_restart_block(
        &self,
        source: &FrontCodedEncodedSource,
        target_idx: usize,
        transient_decode_bytes: usize,
        out: &mut Vec<u8>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<(
        bool,
        Option<DecodedRestartBlock>,
        Option<PendingRestartBlockGuard<'_>>,
    )> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let block_start = block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        let decode_end = block_start
            .saturating_add(FRONT_CODE_BLOCK_SIZE)
            .min(self.raw_encoded.len());
        let block_len = decode_end - block_start;
        let mask = source.validity_mask(exec_ctx)?;
        let all_valid = mask.all_true();

        let exact_payload = u32::try_from(block_idx_usize).ok().and_then(|block_idx| {
            Self::measure_compressed_block_payload(
                source,
                &mask,
                all_valid,
                block_start,
                decode_end,
            )
            .map(|bytes| (block_idx, bytes))
        });
        let pending_memo_guard = exact_payload.and_then(|(block_idx, payload_bytes)| {
            let candidate_bytes = DecodedRestartBlock::block_bytes_for(payload_bytes, block_len);
            PendingRestartBlockGuard::try_reserve(&self.block_memo, block_idx, candidate_bytes)
        });
        let mut memo_builder = exact_payload
            .filter(|_| pending_memo_guard.is_some())
            .map(|(_, payload_bytes)| RestartBlockMemoBuilder::new(payload_bytes, block_len));
        let mut target_valid = false;

        for idx in block_start..decode_end {
            let local_idx = idx - block_start;
            if idx > target_idx && memo_builder.is_none() {
                break;
            }
            if !all_valid && !mask.value(local_idx) {
                if idx <= target_idx {
                    out.clear();
                }
                if let Some(builder) = memo_builder.as_mut() {
                    builder.push_null();
                }
                continue;
            }
            let encoded = source.encoded_slice(local_idx).ok_or_else(|| {
                vortex::error::vortex_err!("corrupt front-coded dictionary entry at index {idx}")
            })?;
            if idx <= target_idx {
                Self::decode_front_coded_entry_into(
                    out,
                    idx,
                    encoded,
                    transient_decode_bytes,
                    admit_scratch,
                )?;
                if idx == target_idx {
                    target_valid = true;
                }
                if let Some(builder) = memo_builder.as_mut() {
                    builder.push_decoded(out, local_idx);
                }
            } else if let Some(builder) = memo_builder.as_mut() {
                builder.push_tail_encoded(encoded, idx, local_idx)?;
            }
        }

        let memo_block = pending_memo_guard.as_ref().and_then(|guard| {
            memo_builder.and_then(|builder| builder.finish(block_len, guard.block_bytes()))
        });
        Ok((target_valid, memo_block, pending_memo_guard))
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` into
    /// caller-owned reusable scratch buffer `out` by decoding ONLY its
    /// enclosing `<= 32`-entry front-coded restart block without expanding the
    /// full dictionary.
    ///
    /// For compressed (non-borrowed) encodings such as `OnPair` with `Pco`
    /// children, checks the bounded, durably governed per-entry restart-block
    /// memo first; on a miss, admits transient view storage through
    /// `admit_scratch` BEFORE decode allocation, slices `raw_encoded` to the
    /// full enclosing `<= 32`-entry restart block `[block_start..block_full_end)`
    /// BEFORE canonicalizing to `VarBinViewArray`, and pre-reserves durable
    /// memo bytes (payload, offsets, and map/FIFO overhead) in the entry's
    /// `MemoryReservation` BEFORE allocating memoized block buffers. Calls
    /// `admit_scratch(needed_len)` BEFORE growing `out` via `try_reserve_exact`.
    /// Returns `Ok(true)` if `code` is valid, or `Ok(false)` if `code` is NULL
    /// or out of bounds.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `admit_scratch` rejects transient decode or
    /// scratch growth, or if the front-coded restart block cannot be decoded.
    pub(crate) fn resolve_entry_bytes_into(
        &self,
        code: u32,
        out: &mut Vec<u8>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<bool> {
        use vortex::array::arrays::VarBinViewArray;
        use vortex::array::arrays::varbinview::BinaryView;
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        out.clear();
        let Ok(target_idx) = usize::try_from(code) else {
            return Ok(false);
        };
        if !self.table.is_valid(code) || target_idx >= self.raw_encoded.len() {
            return Ok(false);
        }
        #[cfg(test)]
        {
            self.resolve_block_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::oracle::vortex_engine::german_str::record_restart_block_resolution();
        }
        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let block_start = block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        let offset_in_block = target_idx - block_start;
        if let Some(valid) =
            self.try_resolve_from_memo(block_idx_usize, offset_in_block, out, admit_scratch)?
        {
            return Ok(valid);
        }
        if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(&self.raw_encoded, exec_ctx) {
            return Self::decode_uncompressed_restart_block(
                &borrowed,
                block_start,
                target_idx,
                out,
                exec_ctx,
                admit_scratch,
            );
        }
        // Admit transient view-array storage BEFORE slicing/decompressing the
        // enclosing `<= 32`-entry restart block so a refused pool never runs
        // compressed decode allocations.
        let block_full_end = block_start
            .saturating_add(FRONT_CODE_BLOCK_SIZE)
            .min(self.raw_encoded.len());
        let transient_decode_bytes =
            (block_full_end - block_start).saturating_mul(std::mem::size_of::<BinaryView>());
        admit_scratch(out.capacity().saturating_add(transient_decode_bytes))?;
        let sliced = self.raw_encoded.slice(block_start..block_full_end)?;
        let vbv = sliced.execute::<VarBinViewArray>(exec_ctx)?;
        #[cfg(test)]
        {
            let view_count = vbv.len();
            self.decoded_compressed_views
                .fetch_add(view_count, std::sync::atomic::Ordering::Relaxed);
            self.max_decoded_compressed_views_per_call
                .fetch_max(view_count, std::sync::atomic::Ordering::Relaxed);
        }
        let source = FrontCodedEncodedSource::VarBinView { vbv };
        let decode_result = self.decode_compressed_restart_block(
            &source,
            target_idx,
            transient_decode_bytes,
            out,
            exec_ctx,
            admit_scratch,
        );
        drop(source);
        let _ = admit_scratch(out.capacity());
        let (target_valid, memo_block, mut pending_memo_guard) = decode_result?;
        if target_valid
            && let (Some(block), Some(guard), Ok(block_idx)) = (
                memo_block,
                pending_memo_guard.take(),
                u32::try_from(block_idx_usize),
            )
        {
            guard.commit(block_idx, Arc::new(block));
        }
        drop(pending_memo_guard);
        Ok(target_valid)
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` by
    /// decoding ONLY its enclosing 32-entry front-coded restart block without
    /// expanding the full dictionary.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the front-coded block cannot be decoded.
    #[cfg(test)]
    pub(crate) fn resolve_entry_bytes(
        &self,
        code: u32,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Vec<u8>>> {
        let mut buf = Vec::new();
        if self.resolve_entry_bytes_into(code, &mut buf, exec_ctx, &mut |_| Ok(()))? {
            Ok(Some(buf))
        } else {
            Ok(None)
        }
    }
}

/// Computes the canonical process-seeded SipHash-2-4-128 fingerprint (`[lo, hi]`)
/// for one dictionary entry's UTF-8/binary bytes across all dictionary
/// representations.
#[inline]
#[must_use]
pub(crate) fn fp128_bytes(bytes: &[u8]) -> [u64; 2] {
    crate::oracle::engine::key::fp128_bytes(bytes)
}

/// Maximum number of entries tracked in [`FrontCodedDictCache::fingerprints_cache`]
/// before dead/oldest entries are pruned.
const MAX_FINGERPRINT_CACHE_ENTRIES: usize = 4_096;

/// Computes best-effort decoded front-coded byte lengths for test entries
/// constructed via [`CachedFrontCodedFingerprintsEntry::new_for_test`].
///
/// Leaves corrupt or non-front-coded test fixtures at `0` so negative
/// corruption tests remain constructible without panicking.
#[cfg(test)]
fn compute_test_front_coded_byte_lengths(
    table: &DictFingerprintTable,
    raw_encoded: &vortex::array::ArrayRef,
) -> Arc<[u32]> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let n = table.len();
    let mut lengths = vec![0_u32; n];
    if raw_encoded.len() != n {
        return Arc::from(lengths.into_boxed_slice());
    }
    let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
    let source =
        if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(raw_encoded, &mut exec_ctx) {
            borrowed
        } else if let Ok(vbv) = raw_encoded
            .clone()
            .execute::<VarBinViewArray>(&mut exec_ctx)
        {
            FrontCodedEncodedSource::VarBinView { vbv }
        } else {
            return Arc::from(lengths.into_boxed_slice());
        };
    let mut prev_len = 0_usize;
    for (idx, slot) in lengths.iter_mut().enumerate() {
        let Ok(code_u32) = u32::try_from(idx) else {
            break;
        };
        if !table.is_valid(code_u32) {
            prev_len = 0;
            continue;
        }
        let Some(encoded) = source.encoded_slice(idx) else {
            prev_len = 0;
            continue;
        };
        let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            encoded.len()
        } else if let Ok((shared, suffix)) = parse_front_coded_prefix(encoded, idx, prev_len) {
            shared.saturating_add(suffix.len())
        } else {
            prev_len = 0;
            continue;
        };
        *slot = u32::try_from(cur_len).unwrap_or(u32::MAX);
        prev_len = cur_len;
    }
    Arc::from(lengths.into_boxed_slice())
}

/// Borrows `values` directly when already flat, or stages a compressed leaf
/// into a `VarBinViewArray` after pre-admitting staging memory against
/// `attempt`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal or execution
/// failure.
fn stage_front_coded_fingerprint_source(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<(FrontCodedEncodedSource, Option<MemoryReservation>), FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;

    if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
        return Ok((borrowed, None));
    }
    let n = values.len();
    let staging_est = usize::try_from(values.nbytes())
        .unwrap_or(0)
        .max(n.saturating_mul(std::mem::size_of::<u128>()));
    let staging_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fp-staging",
        staging_est,
        "staging compressed front-coded dictionary for fingerprints",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;
    immutable_file_cache.record_staged_varbinview_copy();
    let vbv = values
        .clone()
        .execute::<VarBinViewArray>(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    Ok((FrontCodedEncodedSource::VarBinView { vbv }, staging_res))
}

/// Grows `rolling_buf` to accommodate `needed_len` while admitting full
/// `old + next` reallocation overlap against `table_res` before allocating.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool or allocator
/// refuses the growth.
fn grow_fingerprint_rolling_buf(
    rolling_buf: &mut Vec<u8>,
    reserved_rolling_cap: &mut usize,
    needed_len: usize,
    table_res: &mut Option<MemoryReservation>,
) -> Result<(), FrontCodedDecodeErr> {
    if needed_len <= *reserved_rolling_cap {
        return Ok(());
    }
    let next_cap = needed_len.next_power_of_two();
    if let Some(res) = table_res.as_mut() {
        res.try_grow(next_cap).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted growing fingerprint rolling scratch: {err}"
            ))
        })?;
    }
    if rolling_buf
        .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
        .is_err()
    {
        if let Some(res) = table_res.as_mut() {
            res.shrink(next_cap.min(res.size()));
        }
        return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
            "allocator refused growing fingerprint rolling scratch"
        )));
    }
    let old_cap = *reserved_rolling_cap;
    *reserved_rolling_cap = rolling_buf.capacity();
    if let Some(res) = table_res.as_mut() {
        res.shrink(old_cap.min(res.size()));
        let extra = reserved_rolling_cap.saturating_sub(next_cap);
        if extra > 0 {
            res.try_grow(extra).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted reconciling fingerprint rolling scratch: {err}"
                ))
            })?;
        }
    }
    Ok(())
}

/// Records an empty-string dictionary code `code_u32`, pre-admitting
/// reallocation overlap when duplicate empty entries grow `extra_empty_codes`.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool or allocator
/// refuses backing growth.
fn record_fingerprint_empty_code(
    code_u32: u32,
    empty_code: &mut Option<u32>,
    extra_empty_codes: &mut Vec<u32>,
    table_res: &mut Option<MemoryReservation>,
) -> Result<(), FrontCodedDecodeErr> {
    if empty_code.is_none() {
        *empty_code = Some(code_u32);
        return Ok(());
    }
    if extra_empty_codes.len() == extra_empty_codes.capacity() {
        let old_cap_bytes = extra_empty_codes
            .capacity()
            .saturating_mul(std::mem::size_of::<u32>());
        let next_cap = extra_empty_codes.capacity().saturating_mul(2).max(4);
        let next_cap_bytes = next_cap.saturating_mul(std::mem::size_of::<u32>());
        if let Some(res) = table_res.as_mut() {
            res.try_grow(next_cap_bytes).map_err(|err| {
                FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "query memory pool exhausted growing duplicate empty-code list: {err}"
                ))
            })?;
        }
        if extra_empty_codes
            .try_reserve_exact(next_cap.saturating_sub(extra_empty_codes.len()))
            .is_err()
        {
            if let Some(res) = table_res.as_mut() {
                res.shrink(next_cap_bytes.min(res.size()));
            }
            return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "allocator refused growing duplicate empty-code list"
            )));
        }
        if let Some(res) = table_res.as_mut() {
            res.shrink(old_cap_bytes.min(res.size()));
        }
    }
    extra_empty_codes.push(code_u32);
    Ok(())
}

/// Finalizes duplicate empty-string codes into `Option<Arc<[u32]>>` and
/// reconciles `table_res` to exact retained bytes after releasing rolling scratch.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` if the query memory pool refuses the
/// transient conversion peak or final retained metadata reservation.
fn finalize_fingerprint_table_reservation(
    extra_empty_codes: Vec<u32>,
    retained_bytes: usize,
    table_res: &mut Option<MemoryReservation>,
) -> Result<Option<Arc<[u32]>>, FrontCodedDecodeErr> {
    let extra_empty_bytes = extra_empty_codes
        .len()
        .saturating_mul(std::mem::size_of::<u32>());
    if extra_empty_bytes > 0
        && let Some(res) = table_res.as_mut()
    {
        res.try_grow(extra_empty_bytes).map_err(|err| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "query memory pool exhausted finalizing duplicate empty-code metadata: {err}"
            ))
        })?;
    }
    let extra_empty_arc = (!extra_empty_codes.is_empty())
        .then(|| Arc::<[u32]>::from(extra_empty_codes.into_boxed_slice()));
    let final_retained_bytes = retained_bytes.saturating_add(extra_empty_bytes);
    if let Some(res) = table_res.as_mut() {
        if res.size() > final_retained_bytes {
            res.shrink(res.size() - final_retained_bytes);
        } else if final_retained_bytes > res.size() {
            res.try_grow(final_retained_bytes - res.size())
                .map_err(|err| {
                    FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                        "query memory pool exhausted reserving duplicate empty-code metadata: {err}"
                    ))
                })?;
        }
    }
    Ok(extra_empty_arc)
}

/// Output buffers produced by [`stream_front_coded_fingerprints_and_lengths`].
struct StreamedFrontCodedMeta {
    /// Per-code 128-bit fingerprints.
    fingerprints: Vec<[u64; 2]>,
    /// Optional freshly computed per-code decoded byte lengths (`0` for NULLs).
    byte_lengths: Vec<u32>,
    /// First valid empty-string code, if present.
    empty_code: Option<u32>,
    /// Additional valid empty-string codes when duplicates exist.
    extra_empty_codes: Vec<u32>,
}

/// Streams front-coded entries from `source` in a single `O(max_entry_len)`
/// rolling-buffer pass to compute 128-bit fingerprints, empty-string codes,
/// and (when `collect_lengths` is `true`) exact checked per-code byte lengths.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any decoded length
/// overflows `u32`, or `FrontCodedDecodeErr::Vortex` on corrupt stream data or
/// memory-pool exhaustion.
fn stream_front_coded_fingerprints_and_lengths(
    source: &FrontCodedEncodedSource,
    mask: &vortex::mask::Mask,
    n: usize,
    collect_lengths: bool,
    table_res: &mut Option<MemoryReservation>,
) -> Result<StreamedFrontCodedMeta, FrontCodedDecodeErr> {
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let all_valid = mask.all_true();
    let fp_keys = crate::oracle::engine::key::FingerprintKeys::process();
    let mut fingerprints = Vec::with_capacity(n);
    let mut byte_lengths = if collect_lengths {
        Vec::with_capacity(n)
    } else {
        Vec::new()
    };
    let mut rolling_buf: Vec<u8> = Vec::with_capacity(128);
    let mut reserved_rolling_cap = rolling_buf.capacity();
    let mut empty_code: Option<u32> = None;
    let mut extra_empty_codes: Vec<u32> = Vec::new();

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            rolling_buf.clear();
            fingerprints.push([0_u64, 0_u64]);
            if collect_lengths {
                byte_lengths.push(0_u32);
            }
            continue;
        }
        let encoded = source.encoded_slice(idx).ok_or_else(|| {
            FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                "corrupt front-coded dictionary entry at index {idx}"
            ))
        })?;
        let (shared, suffix) = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
            (0_usize, encoded)
        } else {
            parse_front_coded_prefix(encoded, idx, rolling_buf.len())
                .map_err(FrontCodedDecodeErr::Vortex)?
        };
        let needed_len = shared
            .checked_add(suffix.len())
            .ok_or(FrontCodedDecodeErr::FallbackToDefault)?;
        let len_u32 =
            u32::try_from(needed_len).map_err(|_| FrontCodedDecodeErr::FallbackToDefault)?;
        grow_fingerprint_rolling_buf(
            &mut rolling_buf,
            &mut reserved_rolling_cap,
            needed_len,
            table_res,
        )?;
        rolling_buf.truncate(shared);
        rolling_buf.extend_from_slice(suffix);
        if rolling_buf.is_empty()
            && let Ok(code_u32) = u32::try_from(idx)
        {
            record_fingerprint_empty_code(
                code_u32,
                &mut empty_code,
                &mut extra_empty_codes,
                table_res,
            )?;
        }
        if collect_lengths {
            byte_lengths.push(len_u32);
        }
        fingerprints.push(fp_keys.fingerprint(&rolling_buf));
    }
    Ok(StreamedFrontCodedMeta {
        fingerprints,
        byte_lengths,
        empty_code,
        extra_empty_codes,
    })
}

/// Builds a governed [`CachedFrontCodedFingerprintsEntry`] directly from
/// front-coded dictionary `values` in a single pass using an `O(max_entry_len)`
/// rolling prefix buffer without expanding full string payloads into a
/// [`FlatDict`] or allocating dummy `VarBinView` views.
///
/// Pre-admits exact table storage (`n * 16` bytes plus optional validity
/// bitmask), cache map slot overhead, and rolling buffer growth against
/// `attempt`'s [`MemoryPool`] BEFORE allocating, charges the per-code
/// [`ChargedByteLengths`] owner independently (including conversion overlap via
/// [`ChargedByteLengths::from_vec_with_peak`], or sharing
/// `existing_byte_lengths` when already available), and retains both
/// reservations until their final borrowers drop.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::FallbackToDefault` if any decoded length
/// overflows `u32`, or `FrontCodedDecodeErr::Vortex` on memory-pool refusal,
/// decompression failure, or corrupt front-coded stream data.
fn build_front_coded_fingerprints_direct(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
    existing_byte_lengths: Option<Arc<ChargedByteLengths>>,
) -> Result<CachedFrontCodedFingerprintsEntry, FrontCodedDecodeErr> {
    let n = values.len();
    let (source, _staging_res) =
        stage_front_coded_fingerprint_source(values, exec_ctx, attempt, immutable_file_cache)?;

    let mask = source
        .validity_mask(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    let map_slot_bytes =
        std::mem::size_of::<(FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>)>();
    let retained_bytes = std::mem::size_of::<CachedFrontCodedFingerprintsEntry>()
        .saturating_add(n.saturating_mul(std::mem::size_of::<[u64; 2]>()))
        .saturating_add(if all_valid { 0 } else { n.div_ceil(8) })
        .saturating_add(map_slot_bytes);
    let mut table_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fingerprints",
        retained_bytes.saturating_add(128),
        "building front-coded dictionary fingerprint table",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;

    let shared_lengths = existing_byte_lengths.filter(|lens| lens.len() == n);
    let lengths_res = if shared_lengths.is_some() {
        None
    } else {
        reserve_execution_before_alloc(
            attempt,
            "bifrost-vortex-front-coded-fp-lengths",
            n.saturating_mul(std::mem::size_of::<u32>()),
            "building front-coded dictionary byte lengths",
        )
        .map_err(FrontCodedDecodeErr::Vortex)?
    };

    let streamed = stream_front_coded_fingerprints_and_lengths(
        &source,
        &mask,
        n,
        shared_lengths.is_none(),
        &mut table_res,
    )?;
    drop(source);

    let byte_lengths = match shared_lengths {
        Some(existing) => existing,
        None => ChargedByteLengths::from_vec_with_peak(streamed.byte_lengths, lengths_res)
            .map_err(FrontCodedDecodeErr::Vortex)?,
    };
    let extra_empty_arc = finalize_fingerprint_table_reservation(
        streamed.extra_empty_codes,
        retained_bytes,
        &mut table_res,
    )?;

    immutable_file_cache.record_fingerprint_only_build();
    let attempt_pool = attempt.memory_pool();
    let memo_res = attempt_pool
        .as_ref()
        .map(|pool| MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool));

    Ok(CachedFrontCodedFingerprintsEntry {
        table: Arc::new(DictFingerprintTable {
            fingerprints: streamed.fingerprints.into_boxed_slice(),
            validity: (!all_valid).then(|| mask.to_bit_buffer()),
        }),
        byte_lengths,
        raw_encoded: values.clone(),
        empty_code: streamed.empty_code,
        extra_empty_codes: extra_empty_arc,
        block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
        pool: attempt_pool,
        _reservation: table_res,
        resident: None,
        #[cfg(test)]
        resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        resolve_metrics: Arc::new(FrontCodedResolveMetricsCollector::default()),
    })
}
