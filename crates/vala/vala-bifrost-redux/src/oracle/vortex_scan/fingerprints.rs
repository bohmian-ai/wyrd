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

/// Thread-local test counters for [`FrontCodedResolveScratch`] resolution work.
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

#[cfg(test)]
thread_local! {
    static FRONT_CODED_RESOLVE_METRICS: std::cell::Cell<FrontCodedResolveMetrics> =
        const { std::cell::Cell::new(FrontCodedResolveMetrics {
            valid_misses: 0,
            memo_hits: 0,
            scratch_constructions: 0,
            consumer_registrations: 0,
            scratch_growths: 0,
            warm_resolution_alloc_calls: 0,
            warm_resolution_realloc_calls: 0,
            warm_resolution_allocated_bytes: 0,
            memo_hit_alloc_calls: 0,
            memo_hit_realloc_calls: 0,
            memo_hit_allocated_bytes: 0,
        }) };
}

/// Resets thread-local [`FrontCodedResolveMetrics`] counters to zero.
#[cfg(test)]
pub(crate) fn reset_front_coded_resolve_metrics() {
    FRONT_CODED_RESOLVE_METRICS.with(|m| m.set(FrontCodedResolveMetrics::default()));
}

/// Snapshots thread-local [`FrontCodedResolveMetrics`] counters.
#[cfg(test)]
#[must_use]
pub(crate) fn snapshot_front_coded_resolve_metrics() -> FrontCodedResolveMetrics {
    FRONT_CODED_RESOLVE_METRICS.with(std::cell::Cell::get)
}

/// Caller-owned reusable scratch buffer, Vortex execution context, and
/// grow-only query memory reservation for repeated deferred front-coded
/// dictionary entry resolution.
pub(crate) struct FrontCodedResolveScratch {
    /// Reusable decoded entry byte buffer retained at high-water capacity.
    output: Vec<u8>,
    /// Reusable Vortex execution context bound to the shared Oracle session.
    exec: vortex::array::ExecutionCtx,
    /// Grow-only query memory reservation governing `output` and transient decode.
    reservation: Option<MemoryReservation>,
    /// Test-only marker set after this scratch completes its first valid miss.
    #[cfg(test)]
    resolved_any_miss: bool,
}

impl FrontCodedResolveScratch {
    /// Constructs one reusable front-coded resolution scratch bound to `pool`,
    /// creating a single Vortex execution context and registering one memory
    /// consumer when `pool` is present.
    #[must_use]
    pub(crate) fn new(pool: Option<&Arc<dyn MemoryPool>>) -> Self {
        use vortex::array::VortexSessionExecute as _;
        #[cfg(test)]
        FRONT_CODED_RESOLVE_METRICS.with(|cell| {
            let mut m = cell.get();
            m.scratch_constructions = m.scratch_constructions.saturating_add(1);
            if pool.is_some() {
                m.consumer_registrations = m.consumer_registrations.saturating_add(1);
            }
            cell.set(m);
        });
        Self {
            output: Vec::new(),
            exec: ORACLE_VORTEX_SESSION.create_execution_ctx(),
            reservation: pool.map(|p| {
                MemoryConsumer::new("bifrost-vortex-front-coded-lazy-resolve").register(p)
            }),
            #[cfg(test)]
            resolved_any_miss: false,
        }
    }

    /// Resolves `code` from `entry` into this reusable scratch (or borrows a
    /// cached restart block on memo hit) and invokes `f` with the resolved
    /// `Option<&[u8]>`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses grow-only scratch admission, or [`DataFusionError::External`] if
    /// decoding the enclosing front-coded restart block fails.
    pub(crate) fn with_entry<R>(
        &mut self,
        entry: &CachedFrontCodedFingerprintsEntry,
        code: u32,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let Ok(target_idx) = usize::try_from(code) else {
            return Ok(f(None));
        };
        if !entry.table.is_valid(code) || target_idx >= entry.raw_encoded.len() {
            return Ok(f(None));
        }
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
                {
                    entry
                        .resolve_block_calls
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    FRONT_CODED_RESOLVE_METRICS.with(|cell| {
                        let mut m = cell.get();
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
                        cell.set(m);
                    });
                }
                return Ok(f(block.entry(offset_in_block)));
            }
        }

        let before_cap = self.allocated_bytes();
        let mut admit_err: Option<DataFusionError> = None;
        let mut admit = |peak_bytes: usize| -> VortexResult<()> {
            if let Some(ref mut res) = self.reservation
                && peak_bytes > res.size()
                && let Err(err) = res.try_grow(peak_bytes.saturating_sub(res.size()))
            {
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

        if let Some(err) = admit_err {
            return Err(err);
        }
        let valid = resolved.map_err(|err| DataFusionError::External(Box::new(err)))?;
        #[cfg(test)]
        {
            let grew = self.allocated_bytes() > before_cap;
            let is_warm = self.resolved_any_miss;
            self.resolved_any_miss = true;
            FRONT_CODED_RESOLVE_METRICS.with(|cell| {
                let mut m = cell.get();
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
                    m.warm_resolution_allocated_bytes = m
                        .warm_resolution_allocated_bytes
                        .saturating_add(
                            miss_stats
                                .allocated_bytes
                                .saturating_add(miss_stats.reallocated_bytes),
                        );
                }
                cell.set(m);
            });
        }
        let _ = before_cap;
        Ok(f(valid.then_some(self.output.as_slice())))
    }

    /// Returns the retained byte capacity of the reusable output buffer.
    #[must_use]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.output.capacity()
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
    /// retained entry (`16 B/code` table + validity + defined struct/map overhead).
    _reservation: Option<MemoryReservation>,
    /// Optional handle pinning the cross-query [`ResidentFrontCodedFingerprints`]
    /// entry (and its [`MetadataReservation`]) alive while any warm borrower
    /// still references `table` or `raw_encoded`, even after cache eviction.
    _resident: Option<Arc<ResidentFrontCodedFingerprints>>,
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
    /// Test-only counter of entries visited via [`Self::visit_entries_streamed`].
    #[cfg(test)]
    streamed_entries_visited: std::sync::atomic::AtomicUsize,
}

impl CachedFrontCodedFingerprintsEntry {
    /// Constructs an unreserved [`CachedFrontCodedFingerprintsEntry`] from a
    /// custom [`DictFingerprintTable`] and front-coded source array for
    /// collision-separation unit tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_for_test(
        table: DictFingerprintTable,
        raw_encoded: vortex::array::ArrayRef,
    ) -> Self {
        Self {
            table: Arc::new(table),
            raw_encoded,
            empty_code: None,
            extra_empty_codes: None,
            block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
            pool: None,
            _reservation: None,
            _resident: None,
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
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

    /// Returns the number of entries visited via [`Self::visit_entries_streamed`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn streamed_entries_visited(&self) -> usize {
        self.streamed_entries_visited
            .load(std::sync::atomic::Ordering::Relaxed)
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
        FrontCodedResolveScratch::new(self.pool.as_ref())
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
    pub(crate) fn visit_entries_streamed(
        &self,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: Option<&CancellationToken>,
        mut f: impl FnMut(u32, Option<&[u8]>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        use vortex::array::VortexSessionExecute as _;
        use vortex::array::arrays::VarBinViewArray;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let mut exec_ctx = ORACLE_VORTEX_SESSION.create_execution_ctx();
        let active_pool = pool.or(self.pool.as_ref());
        let n = self.raw_encoded.len();
        let mut staging_res = active_pool
            .map(|p| MemoryConsumer::new("bifrost-vortex-front-coded-stream-staging").register(p));
        let source = if let Some(borrowed) =
            FrontCodedEncodedSource::try_borrow(&self.raw_encoded, &mut exec_ctx)
        {
            borrowed
        } else {
            let staging_est = usize::try_from(self.raw_encoded.nbytes())
                .unwrap_or(0)
                .max(n.saturating_mul(std::mem::size_of::<u128>()));
            if let Some(ref mut res) = staging_res {
                res.try_grow(staging_est)?;
            }
            let vbv = self
                .raw_encoded
                .clone()
                .execute::<VarBinViewArray>(&mut exec_ctx)
                .map_err(|err| DataFusionError::External(Box::new(err)))?;
            FrontCodedEncodedSource::VarBinView { vbv }
        };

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
            #[cfg(test)]
            {
                self.streamed_entries_visited
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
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
                let next_cap = needed_len.next_power_of_two();
                if let Some(ref mut res) = rolling_res {
                    res.try_grow(next_cap)?;
                }
                if rolling_buf
                    .try_reserve_exact(next_cap.saturating_sub(rolling_buf.len()))
                    .is_err()
                {
                    if let Some(ref mut res) = rolling_res {
                        res.shrink(next_cap.min(res.size()));
                    }
                    return Err(DataFusionError::ResourcesExhausted(
                        "allocator refused growing front-coded streamed rolling buffer".to_owned(),
                    ));
                }
                let old_cap = reserved_cap;
                reserved_cap = rolling_buf.capacity();
                if let Some(ref mut res) = rolling_res {
                    res.shrink(old_cap.min(res.size()));
                    let extra = reserved_cap.saturating_sub(next_cap);
                    if extra > 0 {
                        res.try_grow(extra)?;
                    }
                }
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
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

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
        }
        let block_idx_usize = target_idx / FRONT_CODE_BLOCK_SIZE;
        let block_start = block_idx_usize * FRONT_CODE_BLOCK_SIZE;
        let offset_in_block = target_idx - block_start;
        if let Ok(block_idx) = u32::try_from(block_idx_usize) {
            let cached_block = self
                .block_memo
                .lock()
                .ok()
                .and_then(|memo| memo.get(block_idx));
            if let Some(block) = cached_block {
                let Some(entry) = block.entry(offset_in_block) else {
                    return Ok(false);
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
                return Ok(true);
            }
        }
        let block_end = target_idx + 1;
        let block_full_end = block_start
            .saturating_add(FRONT_CODE_BLOCK_SIZE)
            .min(self.raw_encoded.len());
        let mut transient_decode_bytes = 0_usize;
        let (source, slice_offset, decode_end, is_compressed) = if let Some(borrowed) =
            FrontCodedEncodedSource::try_borrow(&self.raw_encoded, exec_ctx)
        {
            (borrowed, 0_usize, block_end, false)
        } else {
            // Admit transient view-array storage BEFORE slicing/decompressing the
            // enclosing `<= 32`-entry restart block so a refused pool never runs
            // compressed decode allocations.
            let block_len = block_full_end - block_start;
            transient_decode_bytes = block_len.saturating_mul(std::mem::size_of::<BinaryView>());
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
            (
                FrontCodedEncodedSource::VarBinView { vbv },
                block_start,
                block_full_end,
                true,
            )
        };
        let mut memo_block: Option<DecodedRestartBlock> = None;
        let mut pending_memo_guard: Option<PendingRestartBlockGuard<'_>> = None;
        let decode_result = (|| -> VortexResult<bool> {
            let mask = source.validity_mask(exec_ctx)?;
            let all_valid = mask.all_true();
            if !is_compressed {
                for idx in block_start..decode_end {
                    let local_idx = idx - slice_offset;
                    if !all_valid && !mask.value(local_idx) {
                        out.clear();
                        continue;
                    }
                    let encoded = source.encoded_slice(local_idx).ok_or_else(|| {
                        vortex::error::vortex_err!(
                            "corrupt front-coded dictionary entry at index {idx}"
                        )
                    })?;
                    if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        let needed_len = encoded.len();
                        out.clear();
                        if needed_len > out.capacity() {
                            let peak_bytes = out.capacity().saturating_add(needed_len);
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
                            let peak_bytes = out.capacity().saturating_add(needed_len);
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
                }
                return Ok(true);
            }

            // Compressed path: compute exact reconstructed payload size across
            // the `<= 32`-entry restart block and durably pre-reserve memo
            // storage (per-block payload + offsets + Arc header + collection
            // capacity) via a RAII pending guard BEFORE allocating memoized
            // block buffers.
            let block_len = decode_end - block_start;
            let mut exact_payload_bytes = 0_usize;
            let mut scan_prev_len = 0_usize;
            let mut can_memo = block_len <= 32 && u32::try_from(block_idx_usize).is_ok();
            if can_memo {
                for idx in block_start..decode_end {
                    let local_idx = idx - slice_offset;
                    if !all_valid && !mask.value(local_idx) {
                        scan_prev_len = 0;
                        continue;
                    }
                    let Some(encoded) = source.encoded_slice(local_idx) else {
                        can_memo = false;
                        break;
                    };
                    let cur_len = if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                        encoded.len()
                    } else if let Ok((shared, suffix)) =
                        parse_front_coded_prefix(encoded, idx, scan_prev_len)
                    {
                        shared.saturating_add(suffix.len())
                    } else {
                        can_memo = false;
                        break;
                    };
                    exact_payload_bytes = exact_payload_bytes.saturating_add(cur_len);
                    scan_prev_len = cur_len;
                }
                if u32::try_from(exact_payload_bytes).is_err() {
                    can_memo = false;
                }
            }

            if can_memo && let Ok(block_idx) = u32::try_from(block_idx_usize) {
                let candidate_block_bytes =
                    DecodedRestartBlock::block_bytes_for(exact_payload_bytes, block_len);
                pending_memo_guard = PendingRestartBlockGuard::try_reserve(
                    &self.block_memo,
                    block_idx,
                    candidate_block_bytes,
                );
            }
            let memo_ok = pending_memo_guard.is_some();

            let mut block_bytes = if memo_ok {
                Vec::with_capacity(exact_payload_bytes)
            } else {
                Vec::new()
            };
            let mut block_offsets = if memo_ok {
                let mut v = Vec::with_capacity(block_len.saturating_add(1));
                v.push(0_u32);
                v
            } else {
                Vec::new()
            };
            let mut valid_mask = 0_u32;
            let mut prev_start = 0_usize;
            let mut prev_end = 0_usize;
            let mut target_valid = false;

            for idx in block_start..decode_end {
                let local_idx = idx - slice_offset;
                if idx > target_idx && !memo_ok {
                    break;
                }
                if !all_valid && !mask.value(local_idx) {
                    if idx <= target_idx {
                        out.clear();
                    }
                    if memo_ok {
                        let cur_end = block_bytes.len();
                        block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                        prev_start = cur_end;
                        prev_end = cur_end;
                    }
                    continue;
                }
                let encoded = source.encoded_slice(local_idx).ok_or_else(|| {
                    vortex::error::vortex_err!(
                        "corrupt front-coded dictionary entry at index {idx}"
                    )
                })?;

                if idx <= target_idx {
                    if idx % FRONT_CODE_BLOCK_SIZE == 0 {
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
                    if idx == target_idx {
                        target_valid = true;
                    }
                    if memo_ok {
                        let cur_start = block_bytes.len();
                        block_bytes.extend_from_slice(out);
                        let cur_end = block_bytes.len();
                        block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                        valid_mask |= 1_u32 << local_idx;
                        prev_start = cur_start;
                        prev_end = cur_end;
                    }
                } else if memo_ok {
                    let cur_start = block_bytes.len();
                    let prev_len = prev_end.saturating_sub(prev_start);
                    let (shared, suffix) = parse_front_coded_prefix(encoded, idx, prev_len)?;
                    block_bytes.extend_from_within(prev_start..prev_start + shared);
                    block_bytes.extend_from_slice(suffix);
                    let cur_end = block_bytes.len();
                    block_offsets.push(u32::try_from(cur_end).expect("checked fits u32"));
                    valid_mask |= 1_u32 << local_idx;
                    prev_start = cur_start;
                    prev_end = cur_end;
                }
            }

            if let Some(guard) = pending_memo_guard.as_ref()
                && block_offsets.len() == block_len + 1
            {
                memo_block = Some(DecodedRestartBlock {
                    bytes: block_bytes.into_boxed_slice(),
                    offsets: block_offsets.into_boxed_slice(),
                    valid_mask,
                    block_bytes: guard.block_bytes(),
                });
            }
            Ok(target_valid)
        })();
        drop(source);
        if transient_decode_bytes > 0 {
            let _ = admit_scratch(out.capacity());
        }
        if let (Ok(true), Some(block), Some(guard), Ok(block_idx)) = (
            &decode_result,
            memo_block,
            pending_memo_guard.take(),
            u32::try_from(block_idx_usize),
        ) {
            guard.commit(block_idx, Arc::new(block));
        }
        drop(pending_memo_guard);
        decode_result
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

/// Independent secondary 64-bit seed paired with
/// [`crate::oracle::fused::keys::strings::BYTE_HASHER_SEED`] to form 128-bit
/// dictionary fingerprints (`16 bytes/code`) whose `lo` word (`fp[0]`) matches
/// the canonical partition hash domain across `FlatDict`, `NullableFlatDict`,
/// `VarBinView`, and Arrow fallback dictionaries.
const DICT_FP128_SECONDARY_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Computes the canonical single-pass 128-bit fingerprint (`[lo, hi]`) for one
/// dictionary entry's UTF-8/binary bytes, where `lo` (`fp[0]`) is identical to
/// `LocalByteHasher::with_seed(BYTE_HASHER_SEED)` so equal strings always land
/// in the same radix partition across all dictionary representations.
#[inline]
#[must_use]
pub(crate) fn fp128_bytes(bytes: &[u8]) -> [u64; 2] {
    let primary = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let secondary =
        datafusion::common::hash_utils::LocalByteHasher::with_seed(DICT_FP128_SECONDARY_SEED);
    [primary.hash_bytes(bytes), secondary.hash_bytes(bytes)]
}

/// Maximum number of entries tracked in [`FrontCodedDictCache::fingerprints_cache`]
/// before dead/oldest entries are pruned.
const MAX_FINGERPRINT_CACHE_ENTRIES: usize = 4_096;

/// Builds a governed [`CachedFrontCodedFingerprintsEntry`] directly from
/// front-coded dictionary `values` in a single pass using an `O(max_entry_len)`
/// rolling prefix buffer without expanding full string payloads into a
/// [`FlatDict`] or allocating dummy `VarBinView` views.
///
/// Pre-admits exact table storage (`n * 16` bytes plus optional validity
/// bitmask), cache map slot overhead, and rolling buffer growth against
/// `attempt`'s [`MemoryPool`] BEFORE allocating, and retains the
/// [`MemoryReservation`] on the returned entry for its full lifetime.
///
/// # Errors
///
/// Returns `FrontCodedDecodeErr::Vortex` on memory-pool refusal, decompression
/// failure, or corrupt front-coded stream data.
fn build_front_coded_fingerprints_direct(
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    attempt: &VortexAttemptContext,
    immutable_file_cache: &ImmutableFileCache,
) -> Result<CachedFrontCodedFingerprintsEntry, FrontCodedDecodeErr> {
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

    let n = values.len();
    let (source, _staging_res) =
        if let Some(borrowed) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
            (borrowed, None)
        } else {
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
            (FrontCodedEncodedSource::VarBinView { vbv }, staging_res)
        };

    let mask = source
        .validity_mask(exec_ctx)
        .map_err(FrontCodedDecodeErr::Vortex)?;
    let all_valid = mask.all_true();
    let initial_rolling_cap = 128_usize;
    let map_slot_bytes =
        std::mem::size_of::<(FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>)>();
    let retained_bytes = std::mem::size_of::<CachedFrontCodedFingerprintsEntry>()
        .saturating_add(n.saturating_mul(std::mem::size_of::<[u64; 2]>()))
        .saturating_add(if all_valid { 0 } else { n.div_ceil(8) })
        .saturating_add(map_slot_bytes);
    let mut table_res = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-front-coded-fingerprints",
        retained_bytes.saturating_add(initial_rolling_cap),
        "building front-coded dictionary fingerprint table",
    )
    .map_err(FrontCodedDecodeErr::Vortex)?;

    let primary_hasher = datafusion::common::hash_utils::LocalByteHasher::with_seed(
        crate::oracle::fused::keys::strings::BYTE_HASHER_SEED,
    );
    let secondary_hasher =
        datafusion::common::hash_utils::LocalByteHasher::with_seed(DICT_FP128_SECONDARY_SEED);
    let mut fingerprints = Vec::with_capacity(n);
    let mut rolling_buf: Vec<u8> = Vec::with_capacity(initial_rolling_cap);
    let mut reserved_rolling_cap = rolling_buf.capacity();
    let mut empty_code: Option<u32> = None;
    let mut extra_empty_codes: Vec<u32> = Vec::new();

    for idx in 0..n {
        if !all_valid && !mask.value(idx) {
            rolling_buf.clear();
            fingerprints.push([0_u64, 0_u64]);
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
        let needed_len = shared.saturating_add(suffix.len());
        if needed_len > reserved_rolling_cap {
            let next_cap = needed_len.next_power_of_two();
            // Admit full `old + next` reallocation overlap BEFORE growing
            // `rolling_buf`, then release `old` once the buffer moves.
            if let Some(ref mut res) = table_res {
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
                if let Some(ref mut res) = table_res {
                    res.shrink(next_cap.min(res.size()));
                }
                return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                    "allocator refused growing fingerprint rolling scratch"
                )));
            }
            let old_cap = reserved_rolling_cap;
            reserved_rolling_cap = rolling_buf.capacity();
            if let Some(ref mut res) = table_res {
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
        }
        rolling_buf.truncate(shared);
        rolling_buf.extend_from_slice(suffix);
        if rolling_buf.is_empty()
            && let Ok(code_u32) = u32::try_from(idx)
        {
            if empty_code.is_none() {
                empty_code = Some(code_u32);
            } else {
                if extra_empty_codes.len() == extra_empty_codes.capacity() {
                    let old_cap_bytes = extra_empty_codes
                        .capacity()
                        .saturating_mul(std::mem::size_of::<u32>());
                    let next_cap = extra_empty_codes.capacity().saturating_mul(2).max(4);
                    let next_cap_bytes = next_cap.saturating_mul(std::mem::size_of::<u32>());
                    // Admit full `old + next` reallocation overlap BEFORE growing.
                    if let Some(ref mut res) = table_res {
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
                        if let Some(ref mut res) = table_res {
                            res.shrink(next_cap_bytes.min(res.size()));
                        }
                        return Err(FrontCodedDecodeErr::Vortex(vortex::error::vortex_err!(
                            "allocator refused growing duplicate empty-code list"
                        )));
                    }
                    if let Some(ref mut res) = table_res {
                        res.shrink(old_cap_bytes.min(res.size()));
                    }
                }
                extra_empty_codes.push(code_u32);
            }
        }
        fingerprints.push([
            primary_hasher.hash_bytes(&rolling_buf),
            secondary_hasher.hash_bytes(&rolling_buf),
        ]);
    }
    drop(rolling_buf);
    drop(source);

    let extra_empty_bytes = extra_empty_codes
        .len()
        .saturating_mul(std::mem::size_of::<u32>());
    // Admit transient `Vec -> Box<[u32]> -> Arc<[u32]>` conversion overlap BEFORE converting.
    if extra_empty_bytes > 0
        && let Some(ref mut res) = table_res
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
    if let Some(ref mut res) = table_res {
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

    immutable_file_cache.record_fingerprint_only_build();

    let attempt_pool = attempt.memory_pool();
    let memo_res = attempt_pool
        .as_ref()
        .map(|pool| MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool));

    Ok(CachedFrontCodedFingerprintsEntry {
        table: Arc::new(DictFingerprintTable {
            fingerprints: fingerprints.into_boxed_slice(),
            validity: (!all_valid).then(|| mask.to_bit_buffer()),
        }),
        raw_encoded: values.clone(),
        empty_code,
        extra_empty_codes: extra_empty_arc,
        block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
        pool: attempt_pool,
        _reservation: table_res,
        _resident: None,
        #[cfg(test)]
        resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
    })
}
