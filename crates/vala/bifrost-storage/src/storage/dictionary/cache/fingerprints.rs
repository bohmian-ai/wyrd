/// Compact decoded representation of one `<= 32`-entry front-coded restart
/// block retained in [`RestartBlockMemo`] so repeated and sibling-entry lookups
/// avoid re-executing compressed `OnPair`/`Pco` arrays.
///
/// The block owns its memory charge, so a borrowed block stays both readable
/// and charged after the memo lets go of it.
#[derive(Debug)]
pub struct DecodedRestartBlock {
    /// Contiguous reconstructed bytes for all valid entries in this block.
    bytes: Box<[u8]>,
    /// Prefix offsets (`len == block_len + 1`) indexing into `bytes`.
    offsets: Box<[u32]>,
    /// Bitmask of valid (non-NULL) entries within this `<= 32`-entry block.
    valid_mask: u32,
    /// Query memory held for this block, taken before its buffers were
    /// allocated; declared last so they drop first. `None` without a pool.
    _charge: Option<MemoryReservation>,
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

    /// Returns the bytes to charge for a retained block of `block_len` entries
    /// holding `payload_bytes` reconstructed bytes: its payload, offsets,
    /// struct, `Arc` counters, and share of the memo's hash table.
    fn charge_bytes(payload_bytes: usize, block_len: usize) -> usize {
        /// Upper bound per block on the table's slots and control bytes,
        /// including the old table that stays live while a larger one fills.
        const TABLE_SHARE: usize = 96;
        payload_bytes
            .saturating_add((block_len + 1) * std::mem::size_of::<u32>())
            .saturating_add(std::mem::size_of::<Self>())
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(TABLE_SHARE)
    }
}

/// Decoded restart blocks of one [`CachedFrontCodedFingerprintsEntry`], kept so
/// a query decodes each block at most once while its memory limit has room.
///
/// The query memory limit is the only bound: every block is charged before it
/// is allocated. Blocks nobody borrows are given back when a charge is refused,
/// on this memo or, through the pool's [`RegionDepot`], on any other consumer.
#[derive(Debug, Default)]
pub(crate) struct RestartBlockMemo {
    /// Decoded blocks keyed by restart-block index (`code / FRONT_CODE_BLOCK_SIZE`).
    ///
    /// Never held while memory is requested, because a refused request comes
    /// back through [`Self::reclaim_unborrowed`].
    blocks: std::sync::Mutex<HashMap<u32, Arc<DecodedRestartBlock>>>,
    /// Empty registration on the query's pool that each block's charge is
    /// split from; `None` when no pool governs the entry.
    consumer: Option<MemoryReservation>,
}

impl RestartBlockMemo {
    /// Creates an empty memo charging `pool` and registers it with the pool's
    /// [`RegionDepot`], so a refused allocation elsewhere can reclaim it.
    fn governed_by(pool: Option<&Arc<dyn MemoryPool>>) -> Arc<Self> {
        let memo = Arc::new(Self {
            blocks: std::sync::Mutex::default(),
            consumer: pool.map(|pool| {
                MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool)
            }),
        });
        if let Some(pool) = pool {
            RegionDepot::governing(pool).register_restart_memo(&memo);
        }
        memo
    }

    /// Locks the block table. Every update leaves the table valid, so a lock
    /// poisoned by a panicking borrower is still usable.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Arc<DecodedRestartBlock>>> {
        self.blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Charges `bytes` for one block about to be decoded, giving back this
    /// memo's unborrowed blocks and retrying once when the pool refuses.
    ///
    /// # Errors
    ///
    /// Returns the pool's refusal when `bytes` do not fit after reclaiming.
    fn try_charge(&self, bytes: usize) -> DataFusionResult<Option<MemoryReservation>> {
        let Some(consumer) = self.consumer.as_ref() else {
            return Ok(None);
        };
        let charge = consumer.new_empty();
        if charge.try_grow(bytes).is_err() {
            self.reclaim_unborrowed();
            charge.try_grow(bytes)?;
        }
        Ok(Some(charge))
    }

    /// Keeps `block` unless another thread already stored `block_idx`, in which
    /// case the duplicate and its charge are dropped.
    fn insert(&self, block_idx: u32, block: DecodedRestartBlock) {
        self.lock()
            .entry(block_idx)
            .or_insert_with(|| Arc::new(block));
    }

    /// Drops every block nobody borrows, returning whether any was dropped.
    pub(crate) fn reclaim_unborrowed(&self) -> bool {
        let mut blocks = self.lock();
        let before = blocks.len();
        blocks.retain(|_, block| Arc::strong_count(block) > 1);
        blocks.shrink_to_fit();
        blocks.len() < before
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
/// source handle for deferred single-block exact-byte resolution, a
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
    /// Decoded `<= 32`-entry restart blocks of a compressed (`OnPair`/`Pco`)
    /// source, so repeated candidate and sibling lookups avoid decompressing
    /// the same block again.
    block_memo: Arc<RestartBlockMemo>,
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
    /// Query memory taken for the finished block; declared last so an
    /// abandoned builder frees its buffers before the charge.
    charge: Option<MemoryReservation>,
}

impl RestartBlockMemoBuilder {
    /// Allocates buffers sized to pre-measured `payload_bytes` and `block_len`,
    /// which `charge` already covers.
    fn new(payload_bytes: usize, block_len: usize, charge: Option<MemoryReservation>) -> Self {
        let mut offsets = Vec::with_capacity(block_len.saturating_add(1));
        offsets.push(0_u32);
        Self {
            bytes: Vec::with_capacity(payload_bytes),
            offsets,
            valid_mask: 0,
            prev_start: 0,
            prev_end: 0,
            charge,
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

    /// Finishes the block once every entry was pushed.
    fn finish(self) -> DecodedRestartBlock {
        DecodedRestartBlock {
            bytes: self.bytes.into_boxed_slice(),
            offsets: self.offsets.into_boxed_slice(),
            valid_mask: self.valid_mask,
            _charge: self.charge,
        }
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
    pub fn new_for_test(table: DictFingerprintTable, raw_encoded: vortex::array::ArrayRef) -> Self {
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
            block_memo: Arc::default(),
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
    /// so lazy resolution, its restart-block memo, and streamed traversal tests
    /// can assert memory-pool charges and refusal.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_pool_for_test(mut self, pool: Arc<dyn MemoryPool>) -> Self {
        self.block_memo = RestartBlockMemo::governed_by(Some(&pool));
        self.pool = Some(pool);
        self
    }

    /// Builds an entry pinned to `resident` whose source array is replaced by
    /// `raw_encoded`, for post-eviction decode tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn pinned_for_test(
        resident: Arc<ResidentFrontCodedFingerprints>,
        raw_encoded: vortex::array::ArrayRef,
        pool: Arc<dyn MemoryPool>,
    ) -> Self {
        Self {
            raw_encoded,
            strictly_byte_sorted: false,
            ..Self::from_resident(resident, Some(pool))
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
        self.block_memo.lock().get(&block_idx).map(Arc::clone)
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
        Self {
            table: Arc::clone(&resident.table),
            byte_lengths: Arc::clone(&resident.byte_lengths),
            raw_encoded: resident.raw_encoded.clone(),
            empty_code: resident.empty_code,
            extra_empty_codes: resident.extra_empty_codes.clone(),
            strictly_byte_sorted: resident.strictly_byte_sorted,
            block_memo: RestartBlockMemo::governed_by(pool.as_ref()),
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
        Self {
            table: Arc::new(table),
            byte_lengths,
            raw_encoded,
            empty_code,
            extra_empty_codes,
            strictly_byte_sorted,
            block_memo: RestartBlockMemo::governed_by(pool.as_ref()),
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

    /// Gives back the memory of every memoized restart block nobody borrows.
    pub fn reclaim_optional_memory(&self) {
        self.block_memo.reclaim_unborrowed();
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
            .values()
            .map(|block| {
                DecodedRestartBlock::charge_bytes(block.bytes.len(), block.offsets.len() - 1)
            })
            .sum()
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
        block_idx: u32,
        offset_in_block: usize,
        out: &mut Vec<u8>,
        admit_scratch: &mut impl FnMut(usize) -> VortexResult<()>,
    ) -> VortexResult<Option<bool>> {
        let Some(block) = self.memoized_block(block_idx) else {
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

    /// Decodes the sliced compressed restart block enclosing `target_idx`,
    /// resolving that entry into `out` and returning whether it is valid.
    ///
    /// The whole block is memoized when its charge is admitted; otherwise only
    /// the entries up to `target_idx` are decoded and nothing is kept.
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
    ) -> VortexResult<bool> {
        use vortex::layout::layouts::dict::FRONT_CODE_BLOCK_SIZE;

        let block_start = target_idx - target_idx % FRONT_CODE_BLOCK_SIZE;
        let decode_end = block_start
            .saturating_add(FRONT_CODE_BLOCK_SIZE)
            .min(self.raw_encoded.len());
        let block_len = decode_end - block_start;
        let mask = source.validity_mask(exec_ctx)?;
        let all_valid = mask.all_true();

        let mut memo_builder = Self::measure_compressed_block_payload(
            source,
            &mask,
            all_valid,
            block_start,
            decode_end,
        )
        .and_then(|payload_bytes| {
            let bytes = DecodedRestartBlock::charge_bytes(payload_bytes, block_len);
            let charge = self.block_memo.try_charge(bytes).ok()?;
            Some(RestartBlockMemoBuilder::new(
                payload_bytes,
                block_len,
                charge,
            ))
        });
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

        if let Some(builder) = memo_builder {
            let block_idx = u32::try_from(block_start / FRONT_CODE_BLOCK_SIZE)?;
            self.block_memo.insert(block_idx, builder.finish());
        }
        Ok(target_valid)
    }

    /// Resolves the exact UTF-8/binary bytes of dictionary entry `code` into
    /// caller-owned reusable scratch buffer `out` by decoding ONLY its
    /// enclosing `<= 32`-entry front-coded restart block without expanding the
    /// full dictionary.
    ///
    /// For compressed (non-borrowed) encodings such as `OnPair` with `Pco`
    /// children, checks the per-entry restart-block memo first; on a miss, admits transient view storage through
    /// `admit_scratch` BEFORE decode allocation, slices `raw_encoded` to the
    /// full enclosing `<= 32`-entry restart block `[block_start..block_full_end)`
    /// BEFORE canonicalizing to `VarBinViewArray`, and charges the block to the
    /// query's pool BEFORE allocating the copy the memo keeps. A refused charge
    /// only means the block is not kept. Calls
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
        let offset_in_block = target_idx % FRONT_CODE_BLOCK_SIZE;
        let block_start = target_idx - offset_in_block;
        let block_idx = u32::try_from(target_idx / FRONT_CODE_BLOCK_SIZE)?;
        if let Some(valid) =
            self.try_resolve_from_memo(block_idx, offset_in_block, out, admit_scratch)?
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
        decode_result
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

/// Restart-block memo duplicate handling, borrowing, and charge settlement.
#[cfg(test)]
mod restart_block_memo_tests {
    use super::*;

    /// Charges and builds a one-entry block of `payload_len` bytes.
    ///
    /// # Panics
    ///
    /// Panics if the memo's pool refuses the charge.
    fn block(memo: &RestartBlockMemo, payload_len: usize) -> DecodedRestartBlock {
        let charge = memo
            .try_charge(DecodedRestartBlock::charge_bytes(payload_len, 1))
            .expect("charge restart block");
        let mut builder = RestartBlockMemoBuilder::new(payload_len, 1, charge);
        builder.push_decoded(&vec![b'x'; payload_len], 0);
        builder.finish()
    }

    /// Two misses on one block keep one copy, an abandoned or refused block
    /// leaves no charge, a borrowed block outlives reclaim, and every charge
    /// settles to zero.
    #[test]
    fn restart_block_charges_follow_their_blocks() {
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 10),
        );
        let memo = RestartBlockMemo::governed_by(Some(&pool));

        let (first, second) = (block(&memo, 128), block(&memo, 128));
        let one_block = pool.reserved() / 2;
        memo.insert(7, first);
        memo.insert(7, second);
        assert_eq!(pool.reserved(), one_block, "the duplicate is not kept");

        drop(block(&memo, 64));
        assert_eq!(pool.reserved(), one_block, "an abandoned block is released");

        let borrowed = memo.lock().get(&7).map(Arc::clone).expect("kept block");
        memo.insert(8, block(&memo, 128));
        assert!(memo.try_charge(2 << 10).is_err(), "larger than the pool");
        assert_eq!(
            memo.lock().len(),
            1,
            "a refusal drops unborrowed blocks only"
        );
        assert_eq!(pool.reserved(), one_block);

        drop(memo);
        assert_eq!(borrowed.entry(0), Some([b'x'; 128].as_slice()));
        assert_eq!(pool.reserved(), one_block, "a borrowed block stays charged");
        drop(borrowed);
        assert_eq!(pool.reserved(), 0);
    }
}
