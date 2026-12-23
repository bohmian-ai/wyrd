/// Result of attempting to claim single-flight leadership for demand-specific
/// front-coded length decoding.
enum LengthsFlightAcquire<'a> {
    /// A full [`RetainedFlatDict`] is already warm in `ImmutableFileCache`.
    CachedFlat(RetainedFlatDict),
    /// A [`CachedFrontCodedLengthsEntry`] is already warm on this session.
    CachedLengths(Arc<CachedFrontCodedLengthsEntry>),
    /// Caller is the sole leader responsible for decoding lengths for `key`.
    Leader(ColdFrontCodedLeaderGuard<'a>),
}

/// RAII guard releasing a [`FlatDictKey`] single-flight slot and waking all
/// waiting followers on leader completion, error, cancellation, or panic.
struct ColdFrontCodedLeaderGuard<'a> {
    /// Owning in-flight map on [`FrontCodedDictCache`].
    map: &'a std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Dictionary key owned by this leader.
    key: FlatDictKey,
    /// Shared slot waited on by followers.
    slot: Arc<crate::storage::SingleFlightGate>,
}

impl Drop for ColdFrontCodedLeaderGuard<'_> {
    fn drop(&mut self) {
        {
            let mut guard = self
                .map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(current) = guard.get(&self.key)
                && Arc::ptr_eq(current, &self.slot)
            {
                guard.remove(&self.key);
            }
        }
        self.slot.complete();
    }
}

/// Result of attempting to claim cold-decode leadership for a [`FlatDictKey`].
enum ColdFlightAcquire<'a> {
    /// Entry was already resident or became resident while waiting on a leader.
    Cached(RetainedFlatDict),
    /// Caller is the sole leader responsible for estimating and building `key`.
    Leader(ColdFrontCodedLeaderGuard<'a>),
}

/// Session-scoped front-coded dictionary cache shared across V2 (`SharePlan`)
/// and V1 (`DictReader`) scans, admitting expanded offsets + payload bytes into
/// `ImmutableFileCache::flat_dicts` under real `(col_id, dict_slice_id)`
/// before decoding and exposing a zero-copy `VarBinArray`.
pub(crate) struct FrontCodedDictCache {
    /// Node-wide tenant-isolated Layer-1/dict cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
    /// Optional Oracle metadata memory root governing cross-query resident
    /// front-coded fingerprint tables.
    metadata_resources: Option<OracleMetadataResources>,
    /// Per-attempt cancellation and memory-pool context.
    attempt: Arc<VortexAttemptContext>,
    /// Mapping `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// populated on file validation.
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Single-flight gate coalescing concurrent cold misses BEFORE
    /// decompression and prefix-scanning inside [`Self::estimate_cold_miss`].
    cold_in_flight: std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Session-scoped weak cache of demand-specific front-coded lengths and
    /// emptiness views, keyed by `(FlatDictKey, FrontCodedLengthDemand)` so
    /// concurrent/repeated readers share one decode while dropping all query
    /// memory-pool reservations immediately when scan views drop.
    lengths_cache: std::sync::Mutex<
        HashMap<(FlatDictKey, FrontCodedLengthDemand), Weak<CachedFrontCodedLengthsEntry>>,
    >,
    /// Single-flight gate coalescing concurrent length-only decodes for the
    /// same [`FlatDictKey`].
    lengths_in_flight:
        std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Session-scoped bounded weak cache of compact
    /// [`CachedFrontCodedFingerprintsEntry`] values built directly from
    /// front-coded bytes without expanding full string payloads. Using `Weak`
    /// ensures query-execution [`MemoryReservation`]s drop immediately when
    /// active scan views complete.
    fingerprints_cache:
        std::sync::Mutex<HashMap<FlatDictKey, Weak<CachedFrontCodedFingerprintsEntry>>>,
    /// Single-flight gate coalescing concurrent fingerprint-only decodes for
    /// the same [`FlatDictKey`].
    fingerprints_in_flight:
        std::sync::Mutex<HashMap<FlatDictKey, Arc<crate::storage::SingleFlightGate>>>,
    /// Physical [`SegmentIdentity`] -> logical [`FlatDictKey`] map of
    /// Vortex-confirmed front-coded dictionaries deferred for fingerprint-only
    /// resolution on this session (so deferred detection survives `dict_slices`
    /// eviction), paired with its query-execution [`MemoryReservation`].
    /// Entries are retained for the lifetime of the attempt and cleared
    /// completely when [`HashOnlyColsGuard`] drops so zero uncharged metadata
    /// is retained.
    hash_only_front_coded_keys: std::sync::Mutex<(
        HashMap<SegmentIdentity, FlatDictKey>,
        Option<MemoryReservation>,
    )>,
}

impl fmt::Debug for FrontCodedDictCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrontCodedDictCache")
            .field(
                "is_cancelled",
                &self.attempt.cancellation_token().is_cancelled(),
            )
            .finish_non_exhaustive()
    }
}

/// Borrowed or execution-pool-charged front-coded dictionary source whose
/// temporary staging [`MemoryReservation`] is released strictly after the
/// underlying decoded buffers drop.
struct StagedFrontCodedSource {
    /// Borrowed or decoded front-coded source (dropped first).
    source: FrontCodedEncodedSource,
    /// Temporary execution-pool reservation governing `source`'s staged heap
    /// buffers (dropped second).
    _reservation: Option<MemoryReservation>,
}

/// Reconciles an active staging [`MemoryReservation`] to `actual_staging`
/// bytes, growing or shrinking the reservation to match the materialized
/// buffers.
///
/// # Errors
///
/// Returns a Vortex error if growing the reservation exceeds the query memory
/// pool ceiling.
fn reconcile_staging_reservation(
    staging_res: &mut Option<MemoryReservation>,
    actual_staging: usize,
    context: &str,
) -> VortexResult<()> {
    if let Some(res) = staging_res.as_mut() {
        let current = res.size();
        if actual_staging > current {
            res.try_grow(actual_staging - current).map_err(|err| {
                vortex::error::vortex_err!("query memory pool exhausted {context}: {err}")
            })?;
        } else if actual_staging < current {
            res.shrink(current - actual_staging);
        }
    }
    Ok(())
}

/// Outcome of cold-miss payload estimation for a front-coded dictionary.
/// Ready-to-admit estimate produced by [`FrontCodedDictCache::estimate_cold_miss`].
struct FrontCodedReadyEstimate {
    /// Exact struct + offsets + validity + expanded payload byte charge.
    estimated_bytes: usize,
    /// Exact expanded UTF-8/binary payload bytes.
    precomputed_payload_bytes: Option<usize>,
    /// Precomputed validity mask reused during flat-dict expansion.
    precomputed_validity: Option<vortex::mask::Mask>,
    /// Whether the dictionary contains at least one NULL entry.
    has_nulls: bool,
    /// Borrowed or staged front-coded source (plus its staging reservation)
    /// ready for direct expansion without re-decompressing a compressed leaf.
    staged: StagedFrontCodedSource,
}

/// Pre-allocation size estimate returned by [`FrontCodedDictCache::estimate_cold_miss`].
enum FrontCodedEstimate {
    /// Ready to admit/build [`FlatDict`] or [`NullableFlatDict`] with exact
    /// pre-allocation `estimated_bytes` and staged [`FrontCodedEncodedSource`].
    Ready(FrontCodedReadyEstimate),
    /// Dictionary exceeds `u32::MAX` bytes; fall back directly to Vortex's
    /// default front-coded decoder.
    FallbackToDefault,
}

/// Cold-miss dictionary cache target pairing the expanded [`FlatDictKey`] with
/// its underlying Layer-1 [`SegmentIdentity`] so admission can evict the
/// superseded [`UnwrappedSegment`] without retaining duplicate copies.
#[derive(Clone, Copy)]
struct ColdDictTarget {
    /// Target [`FlatDict`] cache key.
    key: FlatDictKey,
    /// Underlying Layer-1 unwrapped segment identity.
    identity: SegmentIdentity,
}

impl FrontCodedDictCache {
    /// Constructs a new session-scoped [`FrontCodedDictCache`].
    pub(crate) fn new(
        immutable_file_cache: Arc<ImmutableFileCache>,
        attempt: Arc<VortexAttemptContext>,
        dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    ) -> Self {
        Self {
            immutable_file_cache,
            metadata_resources: None,
            attempt,
            dict_slices,
            cold_in_flight: std::sync::Mutex::new(HashMap::new()),
            lengths_cache: std::sync::Mutex::new(HashMap::new()),
            lengths_in_flight: std::sync::Mutex::new(HashMap::new()),
            fingerprints_cache: std::sync::Mutex::new(HashMap::new()),
            fingerprints_in_flight: std::sync::Mutex::new(HashMap::new()),
            hash_only_front_coded_keys: std::sync::Mutex::new((HashMap::new(), None)),
        }
    }

    /// Attaches an [`OracleMetadataResources`] root so immutable
    /// 16-byte-per-code fingerprint tables can be admitted into the governed
    /// cross-query [`FrontCodedFingerprintsStore`] under the Oracle memory
    /// ledger.
    #[must_use]
    pub(crate) fn with_metadata_resources(
        mut self,
        metadata_resources: Option<OracleMetadataResources>,
    ) -> Self {
        self.metadata_resources = metadata_resources;
        self
    }

    /// Records `(identity -> key)` as a Vortex-confirmed front-coded dictionary
    /// deferred for fingerprint-only resolution on this session, keyed by
    /// immutable physical [`SegmentIdentity`] so deferred detection survives
    /// `dict_slices` map eviction. Pre-admits map backing bytes against
    /// `self.attempt`'s memory pool BEFORE growing the map.
    ///
    /// Returns `Ok(true)` when `identity` is tracked (already present or newly
    /// inserted). Returns `Ok(false)` when the map has reached
    /// [`MAX_FINGERPRINT_CACHE_ENTRIES`], preserving every previously deferred
    /// dictionary's provenance so the caller expands this dictionary instead of
    /// returning untracked raw front-coded bytes.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the query memory pool refuses backing growth.
    fn record_hash_only_front_coded_key(
        &self,
        identity: SegmentIdentity,
        key: FlatDictKey,
    ) -> VortexResult<bool> {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (map, res_slot) = &mut *guard;
        if map.contains_key(&identity) {
            return Ok(true);
        }
        if map.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
            return Ok(false);
        }
        if map.len() >= map.capacity() {
            let next_cap = map.capacity().saturating_mul(2).max(16);
            let next_bytes = next_cap
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .saturating_mul(
                    std::mem::size_of::<(SegmentIdentity, FlatDictKey)>().saturating_add(1),
                )
                .saturating_add(16);
            if let Some(res) = res_slot {
                // Pre-admit old + replacement hash table peak during reallocation,
                // then settle down to `next_bytes` after `map.reserve` completes.
                let cur = res.size();
                let peak_bytes = cur.saturating_add(next_bytes);
                res.try_grow(peak_bytes.saturating_sub(cur))
                    .map_err(|err| {
                        vortex::error::vortex_err!(
                            "query memory pool exhausted tracking hash-only front-coded keys: {err}"
                        )
                    })?;
                map.reserve(next_cap.saturating_sub(map.len()));
                let excess = res.size().saturating_sub(next_bytes);
                if excess > 0 {
                    res.shrink(excess);
                }
            } else {
                *res_slot = reserve_execution_before_alloc(
                    &self.attempt,
                    "bifrost-vortex-hash-only-fc-keys",
                    next_bytes,
                    "tracking hash-only front-coded dictionary keys",
                )?;
                map.reserve(next_cap.saturating_sub(map.len()));
            }
        }
        map.insert(identity, key);
        Ok(true)
    }

    /// Releases all backing memory and the [`MemoryReservation`] held by
    /// [`Self::hash_only_front_coded_keys`].
    pub(crate) fn clear_hash_only_front_coded_keys(&self) {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = HashMap::new();
        guard.1 = None;
    }

    /// Returns the recorded logical [`FlatDictKey`] when `identity` was
    /// confirmed front-coded by Vortex on this session via
    /// [`Self::record_hash_only_front_coded_key`], independent of subsequent
    /// `dict_slices` eviction.
    #[must_use]
    pub(crate) fn lookup_hash_only_front_coded_key(
        &self,
        identity: &SegmentIdentity,
    ) -> Option<FlatDictKey> {
        self.hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .get(identity)
            .copied()
    }

    /// Synchronously claims single-flight leadership for fingerprint-only
    /// front-coded decoding on `key`, waiting on any active leader and
    /// returning a warm [`CachedFrontCodedFingerprintsEntry`] if it becomes
    /// resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_fingerprints_flight_sync(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<Result<Arc<CachedFrontCodedFingerprintsEntry>, ColdFrontCodedLeaderGuard<'_>>>
    {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary fingerprint preparation cancelled"
                ));
            }
            if let Some(cached) = self
                .fingerprints_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .and_then(Weak::upgrade)
            {
                return Ok(Ok(cached));
            }
            let wait_slot = {
                let mut flights = self
                    .fingerprints_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(cached) = self
                    .fingerprints_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&key)
                    .and_then(Weak::upgrade)
                {
                    return Ok(Ok(cached));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(Err(ColdFrontCodedLeaderGuard {
                        map: &self.fingerprints_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!(
                        "front-coded dictionary fingerprint preparation cancelled"
                    )
                })?;
            }
        }
    }

    /// Resolves `values` into a governed [`CachedFrontCodedFingerprintsEntry`]
    /// if and only if `values` is a mapped segment belonging to a column
    /// currently bound in [`VortexAttemptContext::hash_only_cols`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool refusal, or corrupt
    /// front-coded stream data.
    pub(crate) fn try_decode_hash_only_fingerprints_sync(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<Arc<CachedFrontCodedFingerprintsEntry>>> {
        let Some(identity) = extract_segment_identity_from_array(values) else {
            return Ok(None);
        };
        let Some(key) = self.lookup_hash_only_front_coded_key(&identity) else {
            return Ok(None);
        };
        if !self.attempt.is_hash_only_col(key.col_id) {
            return Ok(None);
        }
        self.decode_front_coded_fingerprints_sync(values, exec_ctx)
            .map(Some)
    }

    /// Looks up an already-allocated [`ChargedByteLengths`] owner for `key`
    /// matching `expected_len` across session-local length caches so
    /// fingerprint construction shares both the length array and its
    /// independent reservation zero-copy.
    fn existing_byte_lengths_from_lengths_cache(
        &self,
        key: FlatDictKey,
        expected_len: usize,
    ) -> Option<Arc<ChargedByteLengths>> {
        let guard = self
            .lengths_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for demand in [
            FrontCodedLengthDemand::ByteLengthsAndEmptiness,
            FrontCodedLengthDemand::CharLengthsAndEmptiness,
        ] {
            if let Some(entry) = guard.get(&(key, demand)).and_then(Weak::upgrade)
                && entry.cached.charged_byte_lengths().len() == expected_len
            {
                return Some(Arc::clone(entry.cached.charged_byte_lengths()));
            }
        }
        None
    }

    /// Looks up an already-allocated [`ChargedByteLengths`] owner for `key`
    /// matching `expected_len` across resident and session-local fingerprint
    /// caches so length-only consumers share both the length array and its
    /// independent reservation zero-copy.
    fn existing_byte_lengths_from_fingerprints(
        &self,
        key: FlatDictKey,
        expected_len: usize,
    ) -> Option<Arc<ChargedByteLengths>> {
        if let Some(resident_lens) = self
            .immutable_file_cache
            .front_coded_fingerprints()
            .get_charged_byte_lengths(key)
            && resident_lens.len() == expected_len
        {
            return Some(resident_lens);
        }
        if let Some(entry) = self
            .fingerprints_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .and_then(Weak::upgrade)
            && entry.charged_byte_lengths().len() == expected_len
        {
            return Some(Arc::clone(entry.charged_byte_lengths()));
        }
        None
    }

    /// Wraps a process-wide resident front-coded fingerprint entry in a
    /// query-scoped [`CachedFrontCodedFingerprintsEntry`] with a fresh
    /// attempt-governed restart-block memo.
    fn fingerprints_entry_from_resident(
        &self,
        resident: Arc<ResidentFrontCodedFingerprints>,
    ) -> Arc<CachedFrontCodedFingerprintsEntry> {
        Arc::new(CachedFrontCodedFingerprintsEntry::from_resident(
            resident,
            self.attempt.memory_pool(),
        ))
    }

    /// Inserts `entry` into the session-scoped weak fingerprint cache for `key`,
    /// returning an existing live strong handle if another caller won the race.
    fn cache_fingerprints_entry(
        &self,
        key: FlatDictKey,
        entry: Arc<CachedFrontCodedFingerprintsEntry>,
    ) -> Arc<CachedFrontCodedFingerprintsEntry> {
        let mut guard = self
            .fingerprints_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
            guard.retain(|_, weak| weak.strong_count() > 0);
            if guard.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
                guard.clear();
            }
        }
        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        guard.insert(key, Arc::downgrade(&entry));
        entry
    }

    /// Synchronously retrieves or builds a governed
    /// [`CachedFrontCodedFingerprintsEntry`] directly from front-coded `values`
    /// without materializing an expanded [`FlatDict`] string payload buffer.
    ///
    /// Coalesces concurrent cold misses via single-flight leadership and
    /// returns a cached `Arc<CachedFrontCodedFingerprintsEntry>` on warm hits
    /// with zero rebuilds and zero string payload expansion, retaining its
    /// [`MemoryReservation`] until the last borrower drops.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool refusal, or corrupt
    /// front-coded stream data.
    pub(crate) fn decode_front_coded_fingerprints_sync(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Arc<CachedFrontCodedFingerprintsEntry>> {
        let cancel = self.attempt.cancellation_token();
        if cancel.is_cancelled() {
            return Err(vortex::error::vortex_err!(
                "front-coded dictionary fingerprint preparation cancelled"
            ));
        }
        let cache_key = extract_segment_identity_from_array(values)
            .map(|identity| self.resolve_key_mapped(identity).0);
        let _leader_guard = if let Some(key) = cache_key {
            match self.acquire_fingerprints_flight_sync(key, &cancel)? {
                Ok(cached) => return Ok(cached),
                Err(guard) => Some(guard),
            }
        } else {
            None
        };
        let fingerprints = self.immutable_file_cache.front_coded_fingerprints();
        let epoch = fingerprints.admission_epoch();
        if let Some(key) = cache_key
            && let Some(resident) = fingerprints.get(key)
        {
            let entry = self.fingerprints_entry_from_resident(resident);
            return Ok(self.cache_fingerprints_entry(key, entry));
        }
        let shared_lengths = cache_key
            .and_then(|key| self.existing_byte_lengths_from_lengths_cache(key, values.len()));
        let entry = match build_front_coded_fingerprints_direct(
            values,
            exec_ctx,
            &self.attempt,
            &self.immutable_file_cache,
            shared_lengths,
        ) {
            Ok(entry) => Arc::new(entry),
            Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary fingerprint build overflowed"
                ));
            }
        };
        if let Some(key) = cache_key {
            if let Some(resources) = self.metadata_resources.as_ref()
                && let Some(resident) = fingerprints.insert_governed(key, &entry, resources, epoch)
            {
                let wrapped = self.fingerprints_entry_from_resident(resident);
                drop(entry);
                return Ok(self.cache_fingerprints_entry(key, wrapped));
            }
            return Ok(self.cache_fingerprints_entry(key, entry));
        }
        Ok(entry)
    }

    /// Synchronously claims single-flight leadership for demand-specific
    /// front-coded length decoding on `key`, returning a warm [`RetainedFlatDict`]
    /// or [`CachedFrontCodedLengthsEntry`] when already resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_lengths_flight_sync(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        cancel: &CancellationToken,
    ) -> VortexResult<LengthsFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(LengthsFlightAcquire::CachedFlat(entry));
            }
            if let Some(entry) = self
                .lengths_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(key, demand))
                .and_then(Weak::upgrade)
            {
                return Ok(LengthsFlightAcquire::CachedLengths(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .lengths_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(LengthsFlightAcquire::CachedFlat(entry));
                }
                if let Some(entry) = self
                    .lengths_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&(key, demand))
                    .and_then(Weak::upgrade)
                {
                    return Ok(LengthsFlightAcquire::CachedLengths(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(LengthsFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.lengths_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Asynchronously claims single-flight leadership for demand-specific
    /// front-coded length decoding on `key`, awaiting any active leader
    /// without blocking a worker thread.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    async fn acquire_lengths_flight_async(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        cancel: &CancellationToken,
    ) -> VortexResult<LengthsFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(LengthsFlightAcquire::CachedFlat(entry));
            }
            if let Some(entry) = self
                .lengths_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&(key, demand))
                .and_then(Weak::upgrade)
            {
                return Ok(LengthsFlightAcquire::CachedLengths(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .lengths_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(LengthsFlightAcquire::CachedFlat(entry));
                }
                if let Some(entry) = self
                    .lengths_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&(key, demand))
                    .and_then(Weak::upgrade)
                {
                    return Ok(LengthsFlightAcquire::CachedLengths(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(LengthsFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.lengths_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait_async(Some(cancel)).await.map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Synchronously decodes only byte lengths, UTF-8 character lengths, and
    /// emptiness views for `values`, caching the result per `(FlatDictKey, demand)`
    /// with single-flight coalescing and without expanding a full [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded_lengths_sync(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        values: vortex::array::ArrayRef,
        dtype: vortex::array::dtype::DType,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self.acquire_lengths_flight_sync(key, demand, &cancel)? {
            LengthsFlightAcquire::CachedFlat(retained) => {
                if let Some(identity) = extract_segment_identity_from_array(&values) {
                    self.evict_superseded_unwrapped_segment(identity);
                }
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            LengthsFlightAcquire::CachedLengths(entry) => {
                return Ok(varbinview_from_front_coded_lengths(&entry, dtype));
            }
            LengthsFlightAcquire::Leader(guard) => guard,
        };
        let existing_lengths = self.existing_byte_lengths_from_fingerprints(key, values.len());
        let staged = self.stage_encoded_values(&values, exec_ctx)?;
        let built = build_front_coded_lengths(
            &staged.source,
            &dtype,
            demand,
            exec_ctx,
            &self.attempt,
            existing_lengths,
        );
        drop(staged);
        let entry = Arc::new(match built {
            Ok(entry) => entry,
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                self.immutable_file_cache.record_dict_fallback();
                return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
            }
            Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
        });
        self.lengths_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((key, demand), Arc::downgrade(&entry));
        Ok(varbinview_from_front_coded_lengths(&entry, dtype))
    }

    /// Asynchronously decodes only byte lengths, UTF-8 character lengths, and
    /// emptiness views for `values`, caching the result per `(FlatDictKey, demand)`
    /// with single-flight coalescing and without expanding a full [`FlatDict`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    async fn decode_front_coded_lengths_async(
        &self,
        key: FlatDictKey,
        demand: FrontCodedLengthDemand,
        values: vortex::array::ArrayRef,
        dtype: vortex::array::dtype::DType,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self
            .acquire_lengths_flight_async(key, demand, &cancel)
            .await?
        {
            LengthsFlightAcquire::CachedFlat(retained) => {
                if let Some(identity) = extract_segment_identity_from_array(&values) {
                    self.evict_superseded_unwrapped_segment(identity);
                }
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            LengthsFlightAcquire::CachedLengths(entry) => {
                return Ok(varbinview_from_front_coded_lengths(&entry, dtype));
            }
            LengthsFlightAcquire::Leader(guard) => guard,
        };
        let existing_lengths = self.existing_byte_lengths_from_fingerprints(key, values.len());
        let mut exec_ctx = session.create_execution_ctx();
        let staged = self.stage_encoded_values(&values, &mut exec_ctx)?;
        let built = build_front_coded_lengths(
            &staged.source,
            &dtype,
            demand,
            &mut exec_ctx,
            &self.attempt,
            existing_lengths,
        );
        drop(staged);
        let entry = Arc::new(match built {
            Ok(entry) => entry,
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                self.immutable_file_cache.record_dict_fallback();
                return decode_front_coded_default_charged(values, &mut exec_ctx, &self.attempt);
            }
            Err(FrontCodedDecodeErr::Vortex(err)) => return Err(err),
        });
        self.lengths_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((key, demand), Arc::downgrade(&entry));
        Ok(varbinview_from_front_coded_lengths(&entry, dtype))
    }

    /// Synchronously claims single-flight leadership for a cold [`FlatDictKey`]
    /// before decompression or prefix-scanning, waiting on any active leader
    /// and returning [`ColdFlightAcquire::Cached`] if the entry becomes
    /// resident.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    fn acquire_cold_flight_sync(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<ColdFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(ColdFlightAcquire::Cached(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .cold_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(ColdFlightAcquire::Cached(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(ColdFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.cold_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait(Some(cancel)).map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Asynchronously claims single-flight leadership for a cold
    /// [`FlatDictKey`] before decompression or prefix-scanning, awaiting any
    /// active leader without blocking a worker thread.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if `cancel` fires while waiting on a leader.
    async fn acquire_cold_flight_async(
        &self,
        key: FlatDictKey,
        cancel: &CancellationToken,
    ) -> VortexResult<ColdFlightAcquire<'_>> {
        loop {
            if cancel.is_cancelled() {
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                return Ok(ColdFlightAcquire::Cached(entry));
            }
            let wait_slot = {
                let mut flights = self
                    .cold_in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = self.immutable_file_cache.get_flat_dict_any(&key) {
                    return Ok(ColdFlightAcquire::Cached(entry));
                }
                if let Some(slot) = flights.get(&key) {
                    Some(Arc::clone(slot))
                } else {
                    let slot = Arc::new(crate::storage::SingleFlightGate::new());
                    flights.insert(key, Arc::clone(&slot));
                    return Ok(ColdFlightAcquire::Leader(ColdFrontCodedLeaderGuard {
                        map: &self.cold_in_flight,
                        key,
                        slot,
                    }));
                }
            };
            if let Some(slot) = wait_slot {
                slot.wait_async(Some(cancel)).await.map_err(|_| {
                    vortex::error::vortex_err!("front-coded dictionary preparation cancelled")
                })?;
            }
        }
    }

    /// Resolves the canonical [`FlatDictKey`] for `identity` in O(1) without
    /// inspecting dictionary values, returning whether `(object, segment_id)`
    /// was explicitly mapped in `dict_slices`.
    ///
    /// Mapped segments use [`FlatDictKey::logical`] while unmapped segments
    /// use the disjoint [`FlatDictKey::unmapped_segment`] namespace so map
    /// eviction can never collide with legitimately mapped coordinates.
    fn resolve_key_mapped(&self, identity: SegmentIdentity) -> (FlatDictKey, bool) {
        match self
            .dict_slices
            .read()
            .ok()
            .and_then(|guard| guard.get(&(identity.object, identity.segment_id)).copied())
        {
            Some((col_id, dict_slice_id)) => (
                FlatDictKey::logical(identity.tenant_id, identity.object, col_id, dict_slice_id),
                true,
            ),
            None => (
                FlatDictKey::unmapped_segment(
                    identity.tenant_id,
                    identity.object,
                    identity.segment_id,
                ),
                false,
            ),
        }
    }

    /// Decompresses a non-`OnPair` compressed values leaf into a canonical
    /// `VarBinViewArray` under `self.attempt`'s memory pool.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if staging memory admission or decompression
    /// fails.
    fn stage_varbinview_values(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<StagedFrontCodedSource> {
        use vortex::array::arrays::VarBinViewArray;

        let n = values.len();
        let staging_est = usize::try_from(values.nbytes())
            .unwrap_or(0)
            .max(n.saturating_mul(std::mem::size_of::<u128>()));
        let mut staging_res = reserve_execution_before_alloc(
            &self.attempt,
            "bifrost-vortex-front-coded-staging",
            staging_est,
            "staging compressed front-coded dictionary",
        )?;
        self.immutable_file_cache.record_staged_varbinview_copy();
        let vbv = values.clone().execute::<VarBinViewArray>(exec_ctx)?;
        let actual_staging = usize::try_from(vbv.nbytes()).unwrap_or(staging_est);
        if let Err(err) = reconcile_staging_reservation(
            &mut staging_res,
            actual_staging,
            "staging compressed front-coded dictionary",
        ) {
            drop(vbv);
            drop(staging_res);
            return Err(err);
        }
        Ok(StagedFrontCodedSource {
            source: FrontCodedEncodedSource::VarBinView { vbv },
            _reservation: staging_res,
        })
    }

    /// Pre-admits exact `OnPair` decoded staging bytes from `uncompressed_lengths`
    /// before calling [`FrontCodedEncodedSource::try_decode_onpair`], ensuring a
    /// highly compressible `OnPair` dictionary refuses before allocating its
    /// decoded payload buffer.
    ///
    /// Returns `Ok(None)` if the decoded payload overflows `u32` offsets so the
    /// caller can fall back to [`Self::stage_varbinview_values`].
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if memory-pool admission or `OnPair`
    /// decompression fails.
    fn stage_onpair_values(
        &self,
        values: &vortex::array::ArrayRef,
        onpair: vortex::array::ArrayView<'_, vortex_onpair::OnPair>,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<Option<StagedFrontCodedSource>> {
        let lengths_est = onpair_uncompressed_lengths_staging_bytes(onpair);
        let mut staging_res = if lengths_est > 0 {
            reserve_execution_before_alloc(
                &self.attempt,
                "bifrost-vortex-front-coded-staging",
                lengths_est,
                "staging OnPair uncompressed lengths",
            )?
        } else {
            None
        };
        let plan = compute_onpair_staging_plan(onpair, exec_ctx)?;
        if u32::try_from(plan.decoded_payload_bytes).is_err() {
            drop(staging_res);
            return Ok(None);
        }
        if staging_res.is_some() {
            reconcile_staging_reservation(
                &mut staging_res,
                plan.pre_decode_bytes,
                "staging OnPair front-coded dictionary",
            )?;
        } else {
            staging_res = reserve_execution_before_alloc(
                &self.attempt,
                "bifrost-vortex-front-coded-staging",
                plan.pre_decode_bytes,
                "staging OnPair front-coded dictionary",
            )?;
        }
        let Some(source) = FrontCodedEncodedSource::try_decode_onpair(values, exec_ctx)? else {
            drop(staging_res);
            return Ok(None);
        };
        let actual_staging = source.staged_bytes();
        if let Err(err) = reconcile_staging_reservation(
            &mut staging_res,
            actual_staging,
            "staging OnPair front-coded dictionary",
        ) {
            drop(source);
            drop(staging_res);
            return Err(err);
        }
        Ok(Some(StagedFrontCodedSource {
            source,
            _reservation: staging_res,
        }))
    }

    /// Borrows `values` directly, decodes `OnPair` directly into contiguous
    /// `(bytes, u32 offsets)` without materializing a `VarBinViewArray`, or
    /// stages other compressed encodings into a `VarBinViewArray` under
    /// `self.attempt`'s memory pool before walking front-coded prefixes.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if staging memory admission or decompression
    /// fails.
    fn stage_encoded_values(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<StagedFrontCodedSource> {
        if let Some(source) = FrontCodedEncodedSource::try_borrow(values, exec_ctx) {
            return Ok(StagedFrontCodedSource {
                source,
                _reservation: None,
            });
        }
        if let Some(onpair) = values.as_opt::<vortex_onpair::OnPair>()
            && let Some(staged) = self.stage_onpair_values(values, onpair, exec_ctx)?
        {
            return Ok(staged);
        }
        self.stage_varbinview_values(values, exec_ctx)
    }

    /// Computes exact pre-allocation expanded byte size `(offsets + payload)`
    /// once on a cold `flat_dicts` miss.
    ///
    /// When `values` is a compressed leaf, reserves staging memory against
    /// `self.attempt`'s [`MemoryPool`] **before** decompressing (`OnPair`
    /// decodes directly to contiguous bytes + `u32` offsets without building
    /// `VarBinView`; other encodings stage to `VarBinView`), then walks the
    /// front-coded prefix headers so the exact expanded payload + offsets are
    /// reserved before [`build_flat_dict_from_front_coded`] allocates its
    /// target buffer.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if staging admission or decompression fails.
    fn estimate_cold_miss(
        &self,
        values: &vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<FrontCodedEstimate> {
        let n = values.len();
        let offsets_bytes = n
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<u32>());
        let staged = self.stage_encoded_values(values, exec_ctx)?;

        let (payload_bytes, precomputed_payload_bytes, precomputed_validity, has_nulls) =
            if let Ok(mask) = staged.source.validity_mask(exec_ctx) {
                let has_nulls = !mask.all_true();
                self.immutable_file_cache.record_prefix_scan();
                if let Some(exact) =
                    estimate_front_coded_expanded_payload_bytes(&staged.source, &mask)
                {
                    if u32::try_from(exact).is_err() {
                        drop(staged);
                        return Ok(FrontCodedEstimate::FallbackToDefault);
                    }
                    (exact, Some(exact), Some(mask), has_nulls)
                } else {
                    let fallback_est = staged.source.staged_bytes().saturating_mul(2);
                    (fallback_est, None, Some(mask), has_nulls)
                }
            } else {
                let fallback_est = staged.source.staged_bytes().saturating_mul(2);
                (fallback_est, None, None, false)
            };
        let struct_bytes = if has_nulls {
            std::mem::size_of::<NullableFlatDict>()
        } else {
            std::mem::size_of::<FlatDict>()
        };
        let validity_bytes = if has_nulls { n.div_ceil(8) } else { 0 };
        let entry_hashes_bytes = if has_nulls {
            n.saturating_mul(std::mem::size_of::<u64>())
        } else {
            0
        };
        let estimated_bytes = struct_bytes
            .saturating_add(offsets_bytes)
            .saturating_add(validity_bytes)
            .saturating_add(entry_hashes_bytes)
            .saturating_add(payload_bytes);
        Ok(FrontCodedEstimate::Ready(FrontCodedReadyEstimate {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            has_nulls,
            staged,
        }))
    }

    /// Maps a [`FrontCodedDecodeErr`] result onto either the decoded array, a
    /// charged generic fallback decode, or a propagated Vortex error.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if decoding or the generic fallback fails.
    fn resolve_front_coded_result(
        &self,
        result: Result<vortex::array::ArrayRef, FrontCodedDecodeErr>,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        match result {
            Ok(arr) => Ok(arr),
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                self.immutable_file_cache.record_dict_fallback();
                decode_front_coded_default_charged(values, exec_ctx, &self.attempt)
            }
            Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
        }
    }

    /// Evicts the superseded Layer-1 [`UnwrappedSegment`] backing `identity`
    /// once its expanded [`FlatDict`] is admitted into `self.immutable_file_cache`
    /// so both representations are never retained concurrently.
    fn evict_superseded_unwrapped_segment(&self, identity: SegmentIdentity) {
        let _ = self
            .immutable_file_cache
            .remove_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                segment_id: identity.segment_id,
            });
    }

    /// Synchronously admits and expands a nullable front-coded dictionary into
    /// `self.immutable_file_cache`, falling back to charged execution decoding
    /// on namespace refusal or `u32` overflow.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory exhaustion, or corrupt
    /// dictionary data.
    fn admit_nullable_cold_miss_sync(
        &self,
        target: ColdDictTarget,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let ColdDictTarget { key, identity } = target;
        let FrontCodedReadyEstimate {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            staged,
            ..
        } = est;
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_nullable_flat_dict_cancellable(
                key,
                estimated_bytes,
                Some(cancel),
                || {
                    let nullable = build_nullable_flat_dict_from_front_coded(
                        &staged.source,
                        exec_ctx,
                        precomputed_payload_bytes,
                        precomputed_validity.as_ref(),
                        &self.immutable_file_cache,
                    )?;
                    self.immutable_file_cache.record_flat_dict_build();
                    self.immutable_file_cache
                        .record_dictionary_build_for_key(key);
                    Ok(nullable)
                },
            ) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                drop(staged);
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            Err(CacheAdmissionError::Build(err)) => {
                drop(staged);
                return self.resolve_front_coded_result(Err(err), values, exec_ctx);
            }
        };
        if matches!(outcome, CacheAdmissionOutcome::Cached(_)) {
            self.evict_superseded_unwrapped_segment(identity);
        }
        let staged = matches!(outcome, CacheAdmissionOutcome::Refused).then_some(staged);
        let result = finish_nullable_front_coded_admission(
            outcome,
            estimated_bytes,
            dtype,
            &self.attempt,
            || {
                let source = &staged
                    .as_ref()
                    .expect("staged source present for refused build")
                    .source;
                let nullable = build_nullable_flat_dict_from_front_coded(
                    source,
                    exec_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(nullable)
            },
        );
        drop(staged);
        self.resolve_front_coded_result(result, values, exec_ctx)
    }

    /// Synchronously admits and expands a non-null front-coded dictionary into
    /// `self.immutable_file_cache`, falling back to charged execution decoding
    /// on namespace refusal or `u32` overflow.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory exhaustion, or corrupt
    /// dictionary data.
    fn admit_flat_cold_miss_sync(
        &self,
        target: ColdDictTarget,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let ColdDictTarget { key, identity } = target;
        let FrontCodedReadyEstimate {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            staged,
            ..
        } = est;
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_flat_dict_cancellable(key, estimated_bytes, Some(cancel), || {
                let flat = build_flat_dict_from_front_coded(
                    &staged.source,
                    exec_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(flat)
            }) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                drop(staged);
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            Err(CacheAdmissionError::Build(err)) => {
                drop(staged);
                return self.resolve_front_coded_result(Err(err), values, exec_ctx);
            }
        };
        if matches!(outcome, CacheAdmissionOutcome::Cached(_)) {
            self.evict_superseded_unwrapped_segment(identity);
        }
        let staged = matches!(outcome, CacheAdmissionOutcome::Refused).then_some(staged);
        let result =
            finish_front_coded_admission(outcome, estimated_bytes, dtype, &self.attempt, || {
                let source = &staged
                    .as_ref()
                    .expect("staged source present for refused build")
                    .source;
                let flat = build_flat_dict_from_front_coded(
                    source,
                    exec_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(flat)
            });
        drop(staged);
        self.resolve_front_coded_result(result, values, exec_ctx)
    }

    /// Asynchronously admits and expands a nullable front-coded dictionary into
    /// `self.immutable_file_cache`, falling back to charged execution decoding
    /// on namespace refusal or `u32` overflow.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory exhaustion, or corrupt
    /// dictionary data.
    async fn admit_nullable_cold_miss_async(
        &self,
        target: ColdDictTarget,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

        let ColdDictTarget { key, identity } = target;

        let FrontCodedReadyEstimate {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            staged,
            ..
        } = est;
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_nullable_flat_dict_async(
                key,
                estimated_bytes,
                Some(cancel),
                || async {
                    let mut build_ctx = session.create_execution_ctx();
                    let nullable = build_nullable_flat_dict_from_front_coded(
                        &staged.source,
                        &mut build_ctx,
                        precomputed_payload_bytes,
                        precomputed_validity.as_ref(),
                        &self.immutable_file_cache,
                    )?;
                    self.immutable_file_cache.record_flat_dict_build();
                    self.immutable_file_cache
                        .record_dictionary_build_for_key(key);
                    Ok(nullable)
                },
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                drop(staged);
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            Err(CacheAdmissionError::Build(err)) => {
                drop(staged);
                let mut fallback_ctx = session.create_execution_ctx();
                return self.resolve_front_coded_result(Err(err), values, &mut fallback_ctx);
            }
        };
        if matches!(outcome, CacheAdmissionOutcome::Cached(_)) {
            self.evict_superseded_unwrapped_segment(identity);
        }
        let staged = matches!(outcome, CacheAdmissionOutcome::Refused).then_some(staged);
        let mut refused_ctx = session.create_execution_ctx();
        let result = finish_nullable_front_coded_admission(
            outcome,
            estimated_bytes,
            dtype,
            &self.attempt,
            || {
                let source = &staged
                    .as_ref()
                    .expect("staged source present for refused build")
                    .source;
                let nullable = build_nullable_flat_dict_from_front_coded(
                    source,
                    &mut refused_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(nullable)
            },
        );
        drop(staged);
        let mut fallback_ctx = session.create_execution_ctx();
        self.resolve_front_coded_result(result, values, &mut fallback_ctx)
    }

    /// Asynchronously admits and expands a non-null front-coded dictionary into
    /// `self.immutable_file_cache`, falling back to charged execution decoding
    /// on namespace refusal or `u32` overflow.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory exhaustion, or corrupt
    /// dictionary data.
    async fn admit_flat_cold_miss_async(
        &self,
        target: ColdDictTarget,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

        let ColdDictTarget { key, identity } = target;

        let FrontCodedReadyEstimate {
            estimated_bytes,
            precomputed_payload_bytes,
            precomputed_validity,
            staged,
            ..
        } = est;
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_flat_dict_async(key, estimated_bytes, Some(cancel), || async {
                let mut build_ctx = session.create_execution_ctx();
                let flat = build_flat_dict_from_front_coded(
                    &staged.source,
                    &mut build_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(flat)
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                drop(staged);
                return Err(vortex::error::vortex_err!(
                    "front-coded dictionary preparation cancelled"
                ));
            }
            Err(CacheAdmissionError::Build(err)) => {
                drop(staged);
                let mut fallback_ctx = session.create_execution_ctx();
                return self.resolve_front_coded_result(Err(err), values, &mut fallback_ctx);
            }
        };
        if matches!(outcome, CacheAdmissionOutcome::Cached(_)) {
            self.evict_superseded_unwrapped_segment(identity);
        }
        let staged = matches!(outcome, CacheAdmissionOutcome::Refused).then_some(staged);
        let mut refused_ctx = session.create_execution_ctx();
        let result =
            finish_front_coded_admission(outcome, estimated_bytes, dtype, &self.attempt, || {
                let source = &staged
                    .as_ref()
                    .expect("staged source present for refused build")
                    .source;
                let flat = build_flat_dict_from_front_coded(
                    source,
                    &mut refused_ctx,
                    precomputed_payload_bytes,
                    precomputed_validity.as_ref(),
                    &self.immutable_file_cache,
                )?;
                self.immutable_file_cache.record_flat_dict_build();
                self.immutable_file_cache
                    .record_dictionary_build_for_key(key);
                Ok(flat)
            });
        drop(staged);
        let mut fallback_ctx = session.create_execution_ctx();
        self.resolve_front_coded_result(result, values, &mut fallback_ctx)
    }

    /// Expands a front-coded `values` array into an owned UTF-8 flat or nullable
    /// dictionary through `ImmutableFileCache` and `self.attempt`'s pool.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded_expanded_sync(
        &self,
        key: FlatDictKey,
        identity: SegmentIdentity,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self.acquire_cold_flight_sync(key, &cancel)? {
            ColdFlightAcquire::Cached(retained) => {
                self.evict_superseded_unwrapped_segment(identity);
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            ColdFlightAcquire::Leader(guard) => guard,
        };
        let est = match self.estimate_cold_miss(&values, exec_ctx)? {
            FrontCodedEstimate::Ready(est) => est,
            FrontCodedEstimate::FallbackToDefault => {
                self.immutable_file_cache.record_dict_fallback();
                return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
            }
        };
        let target = ColdDictTarget { key, identity };
        if est.has_nulls {
            self.admit_nullable_cold_miss_sync(target, dtype, values, est, &cancel, exec_ctx)
        } else {
            self.admit_flat_cold_miss_sync(target, dtype, values, est, &cancel, exec_ctx)
        }
    }
}

impl vortex::layout::layouts::dict::FrontCodedDictCache for FrontCodedDictCache {
    /// Synchronously decodes a front-coded dictionary values array into a
    /// zero-copy `VarBinArray` backed by a cached or execution-pool-charged
    /// [`FlatDict`], reserving namespace or execution memory **before**
    /// allocating the expanded payload and offsets.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded(
        &self,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let dtype = values.dtype().clone();
        let Some(identity) = extract_segment_identity_from_array(&values) else {
            self.immutable_file_cache.record_dict_fallback();
            return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
        };
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if is_mapped && let Some(demand) = self.attempt.length_only_demand(key.col_id) {
            return self.decode_front_coded_lengths_sync(key, demand, values, dtype, exec_ctx);
        }
        if is_mapped && self.attempt.is_hash_only_col(key.col_id) {
            if self.immutable_file_cache.get_flat_dict_any(&key).is_some() {
                self.evict_superseded_unwrapped_segment(identity);
            }
            if self.record_hash_only_front_coded_key(identity, key)? {
                return Ok(values);
            }
            // Tracking map reached capacity: keep earlier deferred provenance
            // intact and expand this dictionary instead of returning untracked
            // raw front-coded bytes.
        }
        if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
            if self.immutable_file_cache.get_flat_dict_any(&key).is_some() {
                self.evict_superseded_unwrapped_segment(identity);
            }
            let entry = self.decode_front_coded_fingerprints_sync(&values, exec_ctx)?;
            return varbinview_from_front_coded_fingerprints_emptiness(
                &entry,
                dtype,
                &self.attempt,
            );
        }
        self.decode_front_coded_expanded_sync(key, identity, dtype, values, exec_ctx)
    }

    /// Returns a warm zero-copy `VarBinArray` backed by a resident [`FlatDict`]
    /// or [`NullableFlatDict`] before `DictReader` reads or unwraps the raw
    /// front-coded values segment, enforcing tenant isolation, exact entry
    /// count, UTF-8/binary compatibility, and nullability compatibility.
    fn try_get_cached_front_coded(
        &self,
        tenant_bytes: [u8; 16],
        object_bytes: [u8; 32],
        segment_id: u32,
        dtype: &vortex::array::dtype::DType,
        values_len: usize,
    ) -> Option<vortex::array::ArrayRef> {
        let identity = SegmentIdentity {
            tenant_id: DataTenantId::from_bytes(tenant_bytes).ok()?,
            object: ObjectIdentity::from_bytes(object_bytes),
            segment_id,
        };
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if !is_mapped {
            return None;
        }
        let retained = self.immutable_file_cache.get_flat_dict_any(&key)?;
        let is_binary = match dtype {
            vortex::array::dtype::DType::Binary(_) => true,
            vortex::array::dtype::DType::Utf8(_) => false,
            _ => return None,
        };
        if retained.flat().len() != values_len
            || retained.flat().is_binary != is_binary
            || (!dtype.is_nullable() && retained.has_nulls())
        {
            return None;
        }
        Some(varbin_array_from_retained_flat_dict(
            retained,
            dtype.clone(),
        ))
    }

    /// Asynchronously decodes a front-coded dictionary values array using
    /// single-flight `ImmutableFileCache` admission with cancellation support
    /// and pre-allocation execution charging on namespace refusal.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error on cancellation, memory-pool exhaustion, or
    /// corrupt front-coded stream data.
    fn decode_front_coded_async<'a>(
        &'a self,
        values: vortex::array::ArrayRef,
        session: &'a VortexSession,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = VortexResult<vortex::array::ArrayRef>> + Send + 'a>,
    > {
        use vortex::array::VortexSessionExecute as _;

        Box::pin(async move {
            let dtype = values.dtype().clone();
            let Some(identity) = extract_segment_identity_from_array(&values) else {
                self.immutable_file_cache.record_dict_fallback();
                let mut exec_ctx = session.create_execution_ctx();
                return decode_front_coded_default_charged(values, &mut exec_ctx, &self.attempt);
            };
            let (key, is_mapped) = self.resolve_key_mapped(identity);
            if is_mapped && let Some(demand) = self.attempt.length_only_demand(key.col_id) {
                return self
                    .decode_front_coded_lengths_async(key, demand, values, dtype, session)
                    .await;
            }
            if is_mapped && self.attempt.is_hash_only_col(key.col_id) {
                if self.immutable_file_cache.get_flat_dict_any(&key).is_some() {
                    self.evict_superseded_unwrapped_segment(identity);
                }
                if self.record_hash_only_front_coded_key(identity, key)? {
                    return Ok(values);
                }
                // Tracking map reached capacity: keep earlier deferred
                // provenance intact and expand this dictionary instead of
                // returning untracked raw front-coded bytes.
            }
            if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
                if self.immutable_file_cache.get_flat_dict_any(&key).is_some() {
                    self.evict_superseded_unwrapped_segment(identity);
                }
                let mut exec_ctx = session.create_execution_ctx();
                let entry = self.decode_front_coded_fingerprints_sync(&values, &mut exec_ctx)?;
                return varbinview_from_front_coded_fingerprints_emptiness(
                    &entry,
                    dtype,
                    &self.attempt,
                );
            }
            let cancel = self.attempt.cancellation_token();
            let _leader_guard = match self.acquire_cold_flight_async(key, &cancel).await? {
                ColdFlightAcquire::Cached(retained) => {
                    self.evict_superseded_unwrapped_segment(identity);
                    return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
                }
                ColdFlightAcquire::Leader(guard) => guard,
            };
            let mut exec_ctx = session.create_execution_ctx();
            let est = match self.estimate_cold_miss(&values, &mut exec_ctx)? {
                FrontCodedEstimate::Ready(est) => est,
                FrontCodedEstimate::FallbackToDefault => {
                    self.immutable_file_cache.record_dict_fallback();
                    return decode_front_coded_default_charged(
                        values,
                        &mut exec_ctx,
                        &self.attempt,
                    );
                }
            };
            let target = ColdDictTarget { key, identity };
            if est.has_nulls {
                self.admit_nullable_cold_miss_async(target, dtype, values, est, &cancel, session)
                    .await
            } else {
                self.admit_flat_cold_miss_async(target, dtype, values, est, &cancel, session)
                    .await
            }
        })
    }
}

/// Expands deferred front-coded `values` (`HashOnly` or `EmptinessOnly`) into
/// true decoded UTF-8 values under governed pool admission before Arrow fallback.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on pool refusal,
/// [`DataFusionError::Execution`] on cancellation, or
/// [`DataFusionError::External`] on decode failures.
pub(crate) fn expand_front_coded_values_for_arrow(
    values: vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> DataFusionResult<vortex::array::ArrayRef> {
    use vortex::session::SessionExt as _;
    let map_err = |err: vortex::error::VortexError| {
        let msg = err.to_string();
        if msg.contains("ResourcesExhausted")
            || msg.contains("memory pool exhausted")
            || msg.contains("Failed to allocate additional")
        {
            DataFusionError::ResourcesExhausted(msg)
        } else if msg.contains("cancelled") {
            DataFusionError::Execution(msg)
        } else {
            DataFusionError::External(Box::new(err))
        }
    };
    let fc_cache = exec_ctx
        .session()
        .get_opt::<VortexFrontCodedCacheSession>()
        .map(|v| Arc::clone(&v.0));
    if let Some(fc) = fc_cache {
        if let Some(fp_entry) = extract_front_coded_fingerprints(&values) {
            let raw = fp_entry.raw_encoded().clone();
            let dtype = raw.dtype().clone();
            return match extract_segment_identity_from_array(&raw) {
                Some(id) => {
                    let (key, _) = fc.resolve_key_mapped(id);
                    fc.decode_front_coded_expanded_sync(key, id, dtype, raw, exec_ctx)
                }
                None => decode_front_coded_default_charged(raw, exec_ctx, &fc.attempt),
            }
            .map_err(map_err);
        }
        if let Some(id) = extract_segment_identity_from_array(&values)
            && let Some(key) = fc.lookup_hash_only_front_coded_key(&id)
            && fc.attempt.is_hash_only_col(key.col_id)
        {
            return fc
                .decode_front_coded_expanded_sync(
                    key,
                    id,
                    values.dtype().clone(),
                    values,
                    exec_ctx,
                )
                .map_err(map_err);
        }
        return Ok(values);
    }
    let Some(fp_entry) = extract_front_coded_fingerprints(&values) else {
        return Ok(values);
    };
    let raw = fp_entry.raw_encoded().clone();
    if raw.dtype().is_utf8() {
        use vortex::array::{
            IntoArray as _,
            arrays::{VarBinView, VarBinViewArray},
        };
        let fc_vbv = if raw.as_opt::<VarBinView>().is_some() {
            raw
        } else {
            raw.execute::<VarBinViewArray>(exec_ctx)
                .map_err(map_err)?
                .into_array()
        };
        vortex::layout::layouts::dict::decode_front_coded_utf8_default(fc_vbv, exec_ctx)
            .map_err(map_err)
    } else {
        Ok(raw)
    }
}

#[cfg(test)]
mod onpair_dict_cache_tests {
    include!("tests/onpair_dict_cache.rs");
}
