/// Maximum number of decoded `<= 32`-entry restart blocks retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded memo before FIFO eviction.
pub const MAX_MEMOIZED_RESTART_BLOCKS: usize = 256;

/// Maximum cumulative payload and offset bytes retained in one
/// [`CachedFrontCodedFingerprintsEntry`]'s bounded restart-block memo.
pub const MAX_MEMOIZED_RESTART_BLOCK_BYTES: usize = 2 << 20;

/// Compact decoded representation of one `<= 32`-entry front-coded restart
/// block retained in [`RestartBlockMemo`] so repeated and sibling-entry lookups
/// avoid re-executing compressed `OnPair`/`Pco` arrays.
#[derive(Debug)]
pub struct DecodedRestartBlock {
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
    pub fn entry(&self, offset_in_block: usize) -> Option<&[u8]> {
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
    pub fn block_bytes_for(payload_bytes: usize, block_len: usize) -> usize {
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
pub struct RestartBlockMemo {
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
    pub fn with_reservation(reservation: Option<MemoryReservation>) -> Self {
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
    pub fn collection_bytes(&self) -> usize {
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
    pub fn total_charged_bytes(&self) -> usize {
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
    pub fn get(&self, block_idx: u32) -> Option<Arc<DecodedRestartBlock>> {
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
pub struct PendingRestartBlockGuard<'a> {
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
    pub fn try_reserve(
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
    pub fn commit(mut self, block_idx: u32, block: Arc<DecodedRestartBlock>) {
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

/// Fixture-scoped test counters for front-coded resolve scratch resolution work.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrontCodedResolveMetrics {
    /// Number of valid restart-block memo misses resolved.
    pub valid_misses: usize,
    /// Number of valid restart-block memo hits resolved.
    pub memo_hits: usize,
    /// Number of front-coded resolve scratch instances constructed.
    pub scratch_constructions: usize,
    /// Number of memory-pool consumers registered during scratch construction.
    pub consumer_registrations: usize,
    /// Number of times the resolve scratch output buffer capacity increased.
    pub scratch_growths: usize,
    /// Global allocator `alloc`+`alloc_zeroed`+`realloc` calls on warm misses.
    pub warm_resolution_alloc_calls: usize,
    /// Global allocator `realloc` calls on warm misses.
    pub warm_resolution_realloc_calls: usize,
    /// Global allocator requested bytes on warm misses.
    pub warm_resolution_allocated_bytes: usize,
    /// Global allocator calls on memo hits.
    pub memo_hit_alloc_calls: usize,
    /// Global allocator `realloc` calls on memo hits.
    pub memo_hit_realloc_calls: usize,
    /// Global allocator requested bytes on memo hits.
    pub memo_hit_allocated_bytes: usize,
}

/// Explicit fixture-owned test counters for front-coded resolve scratch
/// resolution work, shared between a [`CachedFrontCodedFingerprintsEntry`]
/// fixture (and any scratches it constructs) and the test observing it.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub struct FrontCodedResolveMetricsCollector {
    inner: std::sync::Mutex<FrontCodedResolveMetrics>,
}

#[cfg(any(test, feature = "test-support"))]
impl FrontCodedResolveMetricsCollector {
    /// Applies `f` to the guarded [`FrontCodedResolveMetrics`] snapshot.
    pub fn update(&self, f: impl FnOnce(&mut FrontCodedResolveMetrics)) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard);
    }

    /// Resets this fixture collector's counters to zero.
    pub fn reset(&self) {
        self.update(|m| *m = FrontCodedResolveMetrics::default());
    }

    /// Snapshots this fixture collector's counters.
    #[must_use]
    pub fn snapshot(&self) -> FrontCodedResolveMetrics {
        *self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    pub table: Arc<DictFingerprintTable>,
    /// Shared charged byte-length owner (`0` for NULL entries, distinguished
    /// from valid empty strings via [`Self::table`]) retaining its own
    /// independent memory reservation across warm hits and length consumers.
    pub byte_lengths: Arc<ChargedByteLengths>,
    /// Original front-coded source array retained for O(1) single-block
    /// deferred exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is the empty string `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""` when a dictionary
    /// contains duplicate empty entries (`None` in all deduplicated dicts).
    extra_empty_codes: Option<Arc<[u32]>>,
    /// `true` only when the full immutable dictionary has no `NULL` entries and
    /// every valid entry sorts strictly after its predecessor in byte order.
    strictly_byte_sorted: bool,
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
    #[cfg(any(test, feature = "test-support"))]
    resolve_block_calls: std::sync::atomic::AtomicUsize,
    /// Test-only cumulative count of compressed dictionary views materialized
    /// across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(any(test, feature = "test-support"))]
    decoded_compressed_views: std::sync::atomic::AtomicUsize,
    /// Test-only high-water mark of compressed dictionary views materialized in
    /// any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(any(test, feature = "test-support"))]
    max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize,
    /// Fixture-owned test metrics collector bound to scratches created from this
    /// entry.
    #[cfg(any(test, feature = "test-support"))]
    pub resolve_metrics: Arc<FrontCodedResolveMetricsCollector>,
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
    pub fn raw_encoded(&self) -> &vortex::array::ArrayRef {
        &self.raw_encoded
    }

    /// Returns `true` when the complete immutable dictionary was proven to
    /// contain no `NULL` entries and to be strictly increasing in byte order.
    ///
    /// Defaults to `false` when no proof was captured (for example in
    /// synthetic test constructors).
    #[inline]
    #[must_use]
    pub fn is_strictly_byte_sorted(&self) -> bool {
        self.strictly_byte_sorted
    }

    /// Returns `(has_at_most_one_empty_entry, first_empty_code)` when this
    /// dictionary contains no `NULL` entries, or `None` when entry-level
    /// validity must be checked.
    #[inline]
    #[must_use]
    pub fn fast_empty_code_info(&self) -> Option<(bool, Option<u32>)> {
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
    pub fn byte_len(&self, code: usize) -> Option<usize> {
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
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn byte_lengths(&self) -> &Arc<[u32]> {
        self.byte_lengths.as_arc()
    }

    /// Returns the shared charged byte-length owner (`0` for NULLs) retaining
    /// its independent memory reservation.
    #[inline]
    #[must_use]
    pub fn charged_byte_lengths(&self) -> &Arc<ChargedByteLengths> {
        &self.byte_lengths
    }

    /// Constructs an unreserved [`CachedFrontCodedFingerprintsEntry`] from a
    /// custom [`DictFingerprintTable`] and front-coded source array for
    /// collision-separation unit tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn new_for_test(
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
            strictly_byte_sorted: false,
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
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_pool_for_test(mut self, pool: Arc<dyn MemoryPool>) -> Self {
        self.pool = Some(pool);
        self
    }

    /// Installs `reservation` as the restart-block memo's charge so governed
    /// lazy-decode tests observe memo growth against a known pool.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_memo_reservation_for_test(self, reservation: MemoryReservation) -> Self {
        if let Ok(mut memo) = self.block_memo.lock() {
            *memo = RestartBlockMemo::with_reservation(Some(reservation));
        }
        self
    }

    /// Builds an entry pinned to `resident` whose source array is replaced by
    /// `raw_encoded` and whose memo is ungoverned, for post-eviction decode
    /// tests that must observe zero pool charge after resolution.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn pinned_for_test(
        resident: Arc<ResidentFrontCodedFingerprints>,
        raw_encoded: vortex::array::ArrayRef,
        pool: Arc<dyn MemoryPool>,
    ) -> Self {
        Self {
            table: Arc::clone(&resident.table),
            byte_lengths: Arc::clone(&resident.byte_lengths),
            raw_encoded,
            empty_code: resident.empty_code,
            extra_empty_codes: resident.extra_empty_codes.clone(),
            strictly_byte_sorted: false,
            block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
            pool: Some(pool),
            _reservation: None,
            resident: Some(resident),
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            resolve_metrics: Arc::new(FrontCodedResolveMetricsCollector::default()),
        }
    }

    /// Returns `true` when `code` is a valid empty-string (`""`) dictionary entry.
    #[inline]
    #[must_use]
    pub fn is_empty_code(&self, code: u32) -> bool {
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
    pub fn unique_empty_code(&self) -> Option<u32> {
        if self.extra_empty_codes.is_none() {
            self.empty_code
        } else {
            None
        }
    }

    /// Returns the query-execution memory pool governing this entry's lazy
    /// restart-block decodes, if the entry is attempt-scoped.
    #[must_use]
    pub fn pool(&self) -> Option<&Arc<dyn MemoryPool>> {
        self.pool.as_ref()
    }

    /// Returns whether `code` names a valid (non-NULL) entry that this
    /// dictionary's retained source can resolve.
    #[must_use]
    pub fn resolvable(&self, code: u32) -> bool {
        usize::try_from(code).is_ok_and(|i| self.table.is_valid(code) && i < self.raw_encoded.len())
    }

    /// Returns the memoized decoded restart block `block_idx`, if resident.
    #[must_use]
    pub fn memoized_block(&self, block_idx: u32) -> Option<Arc<DecodedRestartBlock>> {
        self.block_memo.lock().ok().and_then(|memo| memo.get(block_idx))
    }

    /// Counts one restart-block resolution served for this entry.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_resolve_block_call(&self) {
        self.resolve_block_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Builds a query-scoped entry borrowing `resident`'s published table,
    /// byte lengths, and encoded source, with a fresh restart-block memo
    /// governed by `pool` (the attempt's memory pool, when present).
    ///
    /// The entry pins `resident` (and its metadata reservation) for as long
    /// as it lives, so store eviction never frees bytes a borrower reads.
    #[must_use]
    pub fn from_resident(
        resident: Arc<ResidentFrontCodedFingerprints>,
        pool: Option<Arc<dyn MemoryPool>>,
    ) -> Self {
        let memo_res = pool.as_ref().map(|pool| {
            MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool)
        });
        Self {
            table: Arc::clone(&resident.table),
            byte_lengths: Arc::clone(&resident.byte_lengths),
            raw_encoded: resident.raw_encoded.clone(),
            empty_code: resident.empty_code,
            extra_empty_codes: resident.extra_empty_codes.clone(),
            strictly_byte_sorted: resident.strictly_byte_sorted,
            block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
            pool,
            _reservation: None,
            resident: Some(resident),
            #[cfg(any(test, feature = "test-support"))]
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            resolve_metrics: Arc::new(FrontCodedResolveMetricsCollector::default()),
        }
    }

    /// Wraps a freshly built fingerprint table and its charged byte lengths
    /// into a retained entry that holds `reservation` until the last borrower
    /// drops.
    ///
    /// `empty_codes` is `(first_empty_code, extra_empty_codes)`.
    /// `strictly_byte_sorted` records whether the single-pass fingerprint
    /// stream proved strict byte ordering across all valid entries with no
    /// `NULL`s. The restart-block memo registers its own consumer on `pool` so
    /// lazy decode stays governed by the building query's memory pool.
    #[must_use]
    pub fn built(
        table: DictFingerprintTable,
        byte_lengths: Arc<ChargedByteLengths>,
        raw_encoded: vortex::array::ArrayRef,
        (empty_code, extra_empty_codes): (Option<u32>, Option<Arc<[u32]>>),
        strictly_byte_sorted: bool,
        pool: Option<Arc<dyn MemoryPool>>,
        reservation: Option<MemoryReservation>,
    ) -> Self {
        let memo_res = pool.as_ref().map(|pool| {
            MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool)
        });
        Self {
            table: Arc::new(table),
            byte_lengths,
            raw_encoded,
            empty_code,
            extra_empty_codes,
            strictly_byte_sorted,
            block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
            pool,
            _reservation: reservation,
            resident: None,
            #[cfg(any(test, feature = "test-support"))]
            resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(any(test, feature = "test-support"))]
            resolve_metrics: Arc::new(FrontCodedResolveMetricsCollector::default()),
        }
    }

    /// Reclaims unborrowed committed restart-block memo entries on this entry.
    pub fn reclaim_optional_memory(&self) {
        if let Ok(mut memo) = self.block_memo.lock() {
            memo.reclaim_unborrowed();
        }
    }

    /// Borrows `self.raw_encoded` directly or stages a canonical `VarBinView`
    /// under `active_pool` admission for streamed front-coded entry visits.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `active_pool` refuses
    /// staging admission or [`DataFusionError::External`] if canonicalization
    /// fails.
    #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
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
    ///
    /// # Panics
    ///
    /// Panics if the dictionary holds more than `u32::MAX` entries.
    #[cfg(any(test, feature = "test-support"))]
    pub fn visit_entries_streamed(
        &self,
        pool: Option<&Arc<dyn MemoryPool>>,
        cancel: Option<&CancellationToken>,
        mut f: impl FnMut(u32, Option<&[u8]>) -> DataFusionResult<()>,
    ) -> DataFusionResult<()> {
        use vortex::array::VortexSessionExecute as _;
        use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, parse_front_coded_prefix};

        let mut exec_ctx = DICTIONARY_VORTEX_SESSION.create_execution_ctx();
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
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resolve_block_calls(&self) -> usize {
        self.resolve_block_calls
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the cumulative number of compressed dictionary views
    /// materialized across [`Self::resolve_entry_bytes_into`] calls.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn decoded_compressed_views(&self) -> usize {
        self.decoded_compressed_views
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the maximum number of compressed dictionary views materialized
    /// in any single [`Self::resolve_entry_bytes_into`] call.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn max_decoded_compressed_views_per_call(&self) -> usize {
        self.max_decoded_compressed_views_per_call
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the durable bytes currently charged and retained in this entry's
    /// restart-block memo.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn memo_charged_bytes(&self) -> usize {
        self.block_memo
            .lock()
            .map_or(0, |memo| memo.total_charged_bytes())
    }

    /// Resets the deferred restart-block decode counters to zero for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_resolve_block_calls(&self) {
        self.resolve_block_calls
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.decoded_compressed_views
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.max_decoded_compressed_views_per_call
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Resets this entry's fixture-owned [`FrontCodedResolveMetrics`] to zero.
    #[cfg(any(test, feature = "test-support"))]
    pub fn reset_resolve_metrics(&self) {
        self.resolve_metrics.reset();
    }

    /// Snapshots this entry's fixture-owned [`FrontCodedResolveMetrics`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resolve_metrics(&self) -> FrontCodedResolveMetrics {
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
    pub fn resolve_entry_bytes_into(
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
        #[cfg(any(test, feature = "test-support"))]
        {
            self.resolve_block_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::storage::dictionary::diagnostics::record_restart_block_resolution();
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
        #[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
    pub fn resolve_entry_bytes(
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

/// Computes best-effort decoded front-coded byte lengths for test entries
/// constructed via [`CachedFrontCodedFingerprintsEntry::new_for_test`].
///
/// Leaves corrupt or non-front-coded test fixtures at `0` so negative
/// corruption tests remain constructible without panicking.
#[cfg(any(test, feature = "test-support"))]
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
    let mut exec_ctx = DICTIONARY_VORTEX_SESSION.create_execution_ctx();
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

/// Restart-block memo FIFO, duplicate-commit, abort, and drop settlement.
#[cfg(test)]
mod restart_block_memo_tests {
    use super::*;

    /// Builds a synthetic single-entry [`DecodedRestartBlock`] of `payload_len`
    /// bytes for focused [`RestartBlockMemo`] accounting tests.
    ///
    /// # Panics
    ///
    /// Panics if `payload_len` overflows `u32`.
    fn make_test_restart_block(payload_len: usize) -> Arc<DecodedRestartBlock> {
        let bytes = vec![b'x'; payload_len].into_boxed_slice();
        let offsets = vec![0_u32, u32::try_from(payload_len).expect("len fits u32")].into_boxed_slice();
        let block_bytes = DecodedRestartBlock::block_bytes_for(payload_len, 1);
        Arc::new(DecodedRestartBlock {
            bytes,
            offsets,
            valid_mask: 1,
            block_bytes,
        })
    }

    /// Exercises FIFO eviction and concurrent duplicate-commit accounting on `memo`.
    ///
    /// # Panics
    ///
    /// Panics if FIFO eviction order, pending counts, or pool charges mismatch.
    fn verify_restart_block_memo_fifo_and_duplicates(
        memo: &std::sync::Mutex<RestartBlockMemo>,
        memo_pool: &dyn datafusion::execution::memory_pool::MemoryPool,
        total_inserts: u32,
    ) {
        for idx in 0..total_inserts {
            let blk = make_test_restart_block(64);
            let guard = PendingRestartBlockGuard::try_reserve(memo, idx, blk.block_bytes)
                .expect("reserve memo slot");
            guard.commit(idx, blk);
        }
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.blocks.len(), MAX_MEMOIZED_RESTART_BLOCKS);
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert!(m.get(0).is_none() && m.get(3).is_none());
            assert!(m.get(4).is_some() && m.get(total_inserts - 1).is_some());
            assert!(m.collection_bytes() > 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }

        let dup_idx = total_inserts + 10;
        let blk_first = make_test_restart_block(128);
        let blk_second = make_test_restart_block(128);
        let g1 = PendingRestartBlockGuard::try_reserve(memo, dup_idx, blk_first.block_bytes)
            .expect("reserve first concurrent miss");
        let g2 = PendingRestartBlockGuard::try_reserve(memo, dup_idx, blk_second.block_bytes)
            .expect("reserve second concurrent miss");
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 2);
            assert_eq!(m.pending_bytes, blk_first.block_bytes * 2);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }
        g1.commit(dup_idx, blk_first);
        let reserved_after_first = memo_pool.reserved();
        g2.commit(dup_idx, Arc::clone(&blk_second));
        assert_eq!(
            memo_pool.reserved(),
            reserved_after_first.saturating_sub(blk_second.block_bytes),
            "duplicate concurrent commit must release duplicate block_bytes while keeping collection capacity charged"
        );
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }
    }

    /// Verifies [`RestartBlockMemo`] FIFO eviction, concurrent duplicate commits,
    /// post-reservation abort via [`PendingRestartBlockGuard`], and full drop
    /// settlement.
    ///
    /// # Panics
    ///
    /// Panics if any pending count, reservation size, or final settlement check
    /// fails.
    #[test]
    fn restart_block_memo_accounting_settles_to_zero() {
        use datafusion::execution::memory_pool::GreedyMemoryPool;

        let memo_pool_dyn: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 << 20));
        let memo_pool = memo_pool_dyn.as_ref();
        let memo_res = MemoryConsumer::new("fc_restart_memo_accounting").register(&memo_pool_dyn);
        let memo = std::sync::Mutex::new(RestartBlockMemo::with_reservation(Some(memo_res)));

        let total_inserts = u32::try_from(MAX_MEMOIZED_RESTART_BLOCKS + 4).expect("fits u32");
        verify_restart_block_memo_fifo_and_duplicates(&memo, memo_pool, total_inserts);

        let abort_idx = total_inserts + 20;
        let abort_bytes = DecodedRestartBlock::block_bytes_for(256, 1);
        let reserved_before_abort = memo_pool.reserved();
        let abort_guard = PendingRestartBlockGuard::try_reserve(&memo, abort_idx, abort_bytes)
            .expect("reserve abortable miss");
        let reserved_with_active = memo_pool.reserved();
        assert!(reserved_with_active >= reserved_before_abort.saturating_add(abort_bytes));
        assert!(
            PendingRestartBlockGuard::try_reserve(
                &memo,
                abort_idx + 1,
                MAX_MEMOIZED_RESTART_BLOCK_BYTES + 1,
            )
            .is_none()
        );
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 1);
            assert_eq!(m.pending_bytes, abort_bytes);
            assert_eq!(memo_pool.reserved(), reserved_with_active);
        }
        drop(abort_guard);
        {
            let m = memo.lock().expect("memo lock");
            assert_eq!(m.pending_slots, 0);
            assert_eq!(m.pending_bytes, 0);
            assert_eq!(memo_pool.reserved(), m.total_charged_bytes());
        }
        drop(memo);
        assert_eq!(
            memo_pool.reserved(),
            0,
            "dropping RestartBlockMemo must release 100% of block + collection capacity reservations"
        );
    }
}
