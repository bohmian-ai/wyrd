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
    /// Governed set of [`FlatDictKey`]s that Vortex's `DictLayout` confirmed
    /// are front-coded (`decode_front_coded` / `decode_front_coded_async` ran
    /// on them while `hash_only_cols` contained their `col_id`), paired with
    /// its query-execution [`MemoryReservation`]. Cleared and freed completely
    /// when [`HashOnlyColsGuard`] drops so zero uncharged metadata is retained.
    hash_only_front_coded_keys: std::sync::Mutex<(
        std::collections::HashSet<FlatDictKey>,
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
            hash_only_front_coded_keys: std::sync::Mutex::new((
                std::collections::HashSet::new(),
                None,
            )),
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

    /// Records `key` as a Vortex-confirmed front-coded dictionary deferred for
    /// fingerprint-only resolution on this session, pre-admitting set backing
    /// bytes against `self.attempt`'s memory pool BEFORE growing the set.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the query memory pool refuses backing growth.
    fn record_hash_only_front_coded_key(&self, key: FlatDictKey) -> VortexResult<()> {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (set, res_slot) = &mut *guard;
        if set.contains(&key) {
            return Ok(());
        }
        if set.len() >= MAX_FINGERPRINT_CACHE_ENTRIES {
            set.clear();
        }
        if set.len() >= set.capacity() {
            let next_cap = set.capacity().saturating_mul(2).max(16);
            let next_bytes = next_cap
                .saturating_mul(8)
                .div_ceil(7)
                .next_power_of_two()
                .saturating_mul(std::mem::size_of::<FlatDictKey>().saturating_add(1))
                .saturating_add(16);
            if let Some(res) = res_slot {
                // Pre-admit old + replacement hash table peak during reallocation,
                // then settle down to `next_bytes` after `set.reserve` completes.
                let cur = res.size();
                let peak_bytes = cur.saturating_add(next_bytes);
                res.try_grow(peak_bytes.saturating_sub(cur))
                    .map_err(|err| {
                        vortex::error::vortex_err!(
                            "query memory pool exhausted tracking hash-only front-coded keys: {err}"
                        )
                    })?;
                set.reserve(next_cap.saturating_sub(set.len()));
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
                set.reserve(next_cap.saturating_sub(set.len()));
            }
        }
        set.insert(key);
        Ok(())
    }

    /// Releases all backing memory and the [`MemoryReservation`] held by
    /// [`Self::hash_only_front_coded_keys`].
    pub(crate) fn clear_hash_only_front_coded_keys(&self) {
        let mut guard = self
            .hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = std::collections::HashSet::new();
        guard.1 = None;
    }

    /// Returns whether `key` was confirmed front-coded by Vortex on this
    /// session via [`Self::record_hash_only_front_coded_key`].
    #[must_use]
    fn is_hash_only_front_coded_key(&self, key: &FlatDictKey) -> bool {
        self.hash_only_front_coded_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
            .contains(key)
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
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if !is_mapped
            || !self.attempt.is_hash_only_col(key.col_id)
            || !self.is_hash_only_front_coded_key(&key)
        {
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
        let attempt_pool = self.attempt.memory_pool();
        let memo_res = attempt_pool.as_ref().map(|pool| {
            MemoryConsumer::new("bifrost-vortex-front-coded-restart-memo").register(pool)
        });
        Arc::new(CachedFrontCodedFingerprintsEntry {
            table: Arc::clone(&resident.table),
            byte_lengths: Arc::clone(&resident.byte_lengths),
            raw_encoded: resident.raw_encoded.clone(),
            empty_code: resident.empty_code,
            extra_empty_codes: resident.extra_empty_codes.clone(),
            block_memo: std::sync::Mutex::new(RestartBlockMemo::with_reservation(memo_res)),
            pool: attempt_pool,
            _reservation: None,
            resident: Some(resident),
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
        if let Some(key) = cache_key
            && let Some(resident) = self
                .immutable_file_cache
                .front_coded_fingerprints()
                .get(key)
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
                && let Some(resident) = self
                    .immutable_file_cache
                    .front_coded_fingerprints()
                    .insert_governed(key, &entry, resources)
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
                self.immutable_file_cache.record_legacy_dict_fallback();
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
                self.immutable_file_cache.record_legacy_dict_fallback();
                return decode_front_coded_default_charged(
                    values,
                    &mut exec_ctx,
                    &self.attempt,
                );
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
    fn resolve_key_mapped(&self, identity: SegmentIdentity) -> (FlatDictKey, bool) {
        let mapped = self
            .dict_slices
            .read()
            .ok()
            .and_then(|guard| guard.get(&(identity.object, identity.segment_id)).copied());
        let is_mapped = mapped.is_some();
        let (col_id, dict_slice_id) = mapped.unwrap_or((identity.segment_id, identity.segment_id));
        (
            FlatDictKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                col_id,
                dict_slice_id,
            },
            is_mapped,
        )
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
    /// charged legacy fallback decode, or a propagated Vortex error.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if decoding or legacy fallback fails.
    fn resolve_front_coded_result(
        &self,
        result: Result<vortex::array::ArrayRef, FrontCodedDecodeErr>,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        match result {
            Ok(arr) => Ok(arr),
            Err(FrontCodedDecodeErr::FallbackToDefault) => {
                self.immutable_file_cache.record_legacy_dict_fallback();
                decode_front_coded_default_charged(values, exec_ctx, &self.attempt)
            }
            Err(FrontCodedDecodeErr::Vortex(err)) => Err(err),
        }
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
        key: FlatDictKey,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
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
        key: FlatDictKey,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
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
        key: FlatDictKey,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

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
        key: FlatDictKey,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        est: FrontCodedReadyEstimate,
        cancel: &CancellationToken,
        session: &VortexSession,
    ) -> VortexResult<vortex::array::ArrayRef> {
        use vortex::array::VortexSessionExecute as _;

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
    fn decode_front_coded_expanded_sync(
        &self,
        key: FlatDictKey,
        dtype: vortex::array::dtype::DType,
        values: vortex::array::ArrayRef,
        exec_ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let cancel = self.attempt.cancellation_token();
        let _leader_guard = match self.acquire_cold_flight_sync(key, &cancel)? {
            ColdFlightAcquire::Cached(retained) => {
                return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
            }
            ColdFlightAcquire::Leader(guard) => guard,
        };
        let est = match self.estimate_cold_miss(&values, exec_ctx)? {
            FrontCodedEstimate::Ready(est) => est,
            FrontCodedEstimate::FallbackToDefault => {
                self.immutable_file_cache.record_legacy_dict_fallback();
                return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
            }
        };
        if est.has_nulls {
            self.admit_nullable_cold_miss_sync(key, dtype, values, est, &cancel, exec_ctx)
        } else {
            self.admit_flat_cold_miss_sync(key, dtype, values, est, &cancel, exec_ctx)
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
            self.immutable_file_cache.record_legacy_dict_fallback();
            return decode_front_coded_default_charged(values, exec_ctx, &self.attempt);
        };
        let (key, is_mapped) = self.resolve_key_mapped(identity);
        if is_mapped && let Some(demand) = self.attempt.length_only_demand(key.col_id) {
            return self.decode_front_coded_lengths_sync(key, demand, values, dtype, exec_ctx);
        }
        if is_mapped && self.attempt.is_hash_only_col(key.col_id) {
            self.record_hash_only_front_coded_key(key)?;
            return Ok(values);
        }
        if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
            let entry = self.decode_front_coded_fingerprints_sync(&values, exec_ctx)?;
            return varbinview_from_front_coded_fingerprints_emptiness(
                &entry,
                dtype,
                &self.attempt,
            );
        }
        self.decode_front_coded_expanded_sync(key, dtype, values, exec_ctx)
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
                self.immutable_file_cache.record_legacy_dict_fallback();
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
                self.record_hash_only_front_coded_key(key)?;
                return Ok(values);
            }
            if is_mapped && self.attempt.is_hash_only_emptiness_col(key.col_id) {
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
                    return Ok(varbin_array_from_retained_flat_dict(retained, dtype));
                }
                ColdFlightAcquire::Leader(guard) => guard,
            };
            let mut exec_ctx = session.create_execution_ctx();
            let est = match self.estimate_cold_miss(&values, &mut exec_ctx)? {
                FrontCodedEstimate::Ready(est) => est,
                FrontCodedEstimate::FallbackToDefault => {
                    self.immutable_file_cache.record_legacy_dict_fallback();
                    return decode_front_coded_default_charged(
                        values,
                        &mut exec_ctx,
                        &self.attempt,
                    );
                }
            };
            if est.has_nulls {
                self.admit_nullable_cold_miss_async(key, dtype, values, est, &cancel, session)
                    .await
            } else {
                self.admit_flat_cold_miss_async(key, dtype, values, est, &cancel, session)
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
                    fc.decode_front_coded_expanded_sync(key, dtype, raw, exec_ctx)
                }
                None => decode_front_coded_default_charged(raw, exec_ctx, &fc.attempt),
            }
            .map_err(map_err);
        }
        if let Some(id) = extract_segment_identity_from_array(&values) {
            let (key, is_mapped) = fc.resolve_key_mapped(id);
            if is_mapped && fc.attempt.is_hash_only_col(key.col_id) && fc.is_hash_only_front_coded_key(&key) {
                return fc.decode_front_coded_expanded_sync(key, values.dtype().clone(), values, exec_ctx).map_err(map_err);
            }
        }
        return Ok(values);
    }
    let Some(fp_entry) = extract_front_coded_fingerprints(&values) else {
        return Ok(values);
    };
    let raw = fp_entry.raw_encoded().clone();
    if raw.dtype().is_utf8() {
        use vortex::array::{IntoArray as _, arrays::{VarBinView, VarBinViewArray}};
        let fc_vbv = if raw.as_opt::<VarBinView>().is_some() {
            raw
        } else {
            raw.execute::<VarBinViewArray>(exec_ctx).map_err(map_err)?.into_array()
        };
        vortex::layout::layouts::dict::decode_front_coded_utf8_default(fc_vbv, exec_ctx).map_err(map_err)
    } else {
        Ok(raw)
    }
}

#[cfg(test)]
mod onpair_dict_cache_tests {
    use super::*;
    use crate::storage::file_cache::extract_retained_flat_dict_any;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vortex::array::arrays::{PrimitiveArray, VarBinViewArray};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::encodings::pco::Pco;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::dict::{FRONT_CODE_BLOCK_SIZE, FrontCodedDictCache as _};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex_onpair::{OnPair, OnPairArrayExt as _, OnPairArraySlotsExt as _};

    /// Test memory pool delegating admission to [`GreedyMemoryPool`] while
    /// tracking peak reserved bytes for staging admission assertions.
    #[derive(Debug)]
    struct TrackingMemoryPool {
        /// Underlying greedy memory pool enforcing the configured byte limit.
        inner: GreedyMemoryPool,
        /// Highest simultaneously reserved byte count observed on this pool.
        peak: AtomicUsize,
    }

    impl TrackingMemoryPool {
        /// Creates a new [`TrackingMemoryPool`] with ceiling `limit` bytes.
        fn new(limit: usize) -> Arc<Self> {
            Arc::new(Self {
                inner: GreedyMemoryPool::new(limit),
                peak: AtomicUsize::new(0),
            })
        }

        /// Returns the peak simultaneously reserved byte count observed so far.
        fn peak(&self) -> usize {
            self.peak.load(Ordering::Acquire)
        }
    }

    impl fmt::Display for TrackingMemoryPool {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "TrackingMemoryPool({})", self.inner)
        }
    }

    impl MemoryPool for TrackingMemoryPool {
        fn name(&self) -> &str {
            self.inner.name()
        }

        fn grow(&self, reservation: &MemoryReservation, additional: usize) {
            self.inner.grow(reservation, additional);
            self.peak.fetch_max(self.inner.reserved(), Ordering::AcqRel);
        }

        fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
            self.inner.shrink(reservation, shrink);
        }

        fn try_grow(
            &self,
            reservation: &MemoryReservation,
            additional: usize,
        ) -> datafusion::common::Result<()> {
            self.inner.try_grow(reservation, additional)?;
            self.peak.fetch_max(self.inner.reserved(), Ordering::AcqRel);
            Ok(())
        }

        fn reserved(&self) -> usize {
            self.inner.reserved()
        }
    }

    /// Encodes `values` into a front-coded `VarBinViewArray` matching Vortex's
    /// 32-entry restart-block wire format for UTF-8 or binary dictionaries.
    fn encode_front_coded_bytes(
        values: &[Option<&[u8]>],
        is_binary: bool,
    ) -> vortex::array::ArrayRef {
        let mut encoded: Vec<Option<Vec<u8>>> = Vec::with_capacity(values.len());
        let mut prev: &[u8] = b"";
        for (idx, val) in values.iter().enumerate() {
            let Some(cur) = val else {
                encoded.push(None);
                prev = b"";
                continue;
            };
            if idx % FRONT_CODE_BLOCK_SIZE == 0 {
                encoded.push(Some((*cur).to_vec()));
            } else {
                let shared = prev
                    .iter()
                    .zip(cur.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                let mut entry = Vec::with_capacity(5 + cur.len() - shared);
                let mut rem = shared;
                loop {
                    let mut byte = u8::try_from(rem & 0x7f).expect("7-bit varint chunk");
                    rem >>= 7;
                    if rem != 0 {
                        byte |= 0x80;
                    }
                    entry.push(byte);
                    if rem == 0 {
                        break;
                    }
                }
                entry.extend_from_slice(&cur[shared..]);
                encoded.push(Some(entry));
            }
            prev = cur;
        }
        if is_binary {
            VarBinViewArray::from_iter_nullable_bin(encoded.iter().map(|opt| opt.as_deref()))
                .into_array()
        } else {
            VarBinViewArray::from_iter_nullable_str(encoded.iter().map(|opt| {
                opt.as_deref()
                    .map(|b| std::str::from_utf8(b).expect("valid utf-8 front-coded entry"))
            }))
            .into_array()
        }
    }

    /// Generates a deterministic multi-block UTF-8 dictionary covering empty
    /// strings, long shared prefixes, multi-byte UTF-8, and optional NULLs.
    fn sample_entries(count: usize, nullable: bool) -> Vec<Option<String>> {
        (0..count)
            .map(|i| {
                if nullable && (i == 0 || i % 19 == 3) {
                    None
                } else if i == 7 {
                    Some(String::new())
                } else if i % 11 == 0 {
                    Some(format!(
                        "https://www.google.com/search?q=onpair-item-{i:04}&lang=en"
                    ))
                } else if i % 13 == 0 {
                    Some(format!(
                        "https://shop.example.ru/catalog/Пуховички-{i:04}-🚀"
                    ))
                } else {
                    Some(format!(
                        "https://news.example.org/article/segment-prefix-{i:04}/index.html"
                    ))
                }
            })
            .collect()
    }

    /// Serializes `leaf` into a flat Vortex buffer tagged with
    /// [`SegmentIdentity`] and scans back the single `OnPair` chunk.
    async fn serialize_and_scan_tagged_onpair(
        session: &VortexSession,
        leaf: &vortex::array::ArrayRef,
        path_str: &'static str,
        seg_id: u32,
    ) -> vortex::array::ArrayRef {
        use futures_util::TryStreamExt as _;

        let mut buf = Vec::new();
        session
            .write_options()
            .with_strategy(Arc::new(FlatLayoutStrategy::default()))
            .write(&mut buf, leaf.to_array_stream())
            .await
            .expect("serialize OnPair front-coded leaf");
        let tagged = SegmentExternalOwner::tag_buffer(
            ByteBuffer::from(buf),
            SegmentIdentity {
                tenant_id: crate::test_support::tenant(),
                object: ObjectIdentity::from_path(path_str, None),
                segment_id: seg_id,
            },
            *blake3::hash(path_str.as_bytes()).as_bytes(),
        );
        let opened = session
            .open_options()
            .open_buffer(tagged)
            .expect("open tagged OnPair leaf");
        let mut stream = opened
            .scan()
            .expect("scan tagged OnPair leaf")
            .into_array_stream()
            .expect("array stream");
        let persisted = stream
            .try_next()
            .await
            .expect("next chunk")
            .expect("non-empty chunk");
        assert!(
            persisted.as_opt::<OnPair>().is_some(),
            "persisted leaf must remain OnPair-encoded"
        );
        assert!(
            extract_segment_identity_from_array(&persisted).is_some(),
            "persisted OnPair leaf must carry SegmentIdentity"
        );
        persisted
    }

    /// Compresses a front-coded dictionary with `OnPair` and optionally wraps
    /// its integer slot children (`codes`, `codes_offsets`,
    /// `uncompressed_lengths`) in `Pco`, then persists and scans it back from
    /// a segment-tagged Vortex buffer so production [`FrontCodedDictCache`]
    /// cold-miss admission runs end-to-end.
    async fn persist_tagged_onpair_front_coded(
        session: &VortexSession,
        values: &[Option<&[u8]>],
        is_binary: bool,
        pco_children: bool,
        path_str: &'static str,
        seg_id: u32,
    ) -> vortex::array::ArrayRef {
        let mut build_ctx = session.create_execution_ctx();
        let fc_arr = encode_front_coded_bytes(values, is_binary);
        let onpair_raw =
            vortex_onpair::onpair_compress(&fc_arr, vortex_onpair::DEFAULT_CONFIG, &mut build_ctx)
                .expect("compress front-coded dict with OnPair");
        let leaf = if pco_children {
            let op = onpair_raw
                .as_opt::<OnPair>()
                .expect("compressed array must be OnPair");
            let codes = op
                .codes()
                .clone()
                .execute::<PrimitiveArray>(&mut build_ctx)
                .expect("codes");
            let offsets = op
                .codes_offsets()
                .clone()
                .execute::<PrimitiveArray>(&mut build_ctx)
                .expect("codes_offsets");
            let lengths = op
                .uncompressed_lengths()
                .clone()
                .execute::<PrimitiveArray>(&mut build_ctx)
                .expect("uncompressed_lengths");
            OnPair::try_new(
                op.dtype().clone(),
                op.dict_bytes_handle().clone(),
                op.dict_offsets().clone(),
                Pco::from_primitive(codes.as_view(), 3, 256, &mut build_ctx)
                    .expect("pco codes")
                    .into_array(),
                Pco::from_primitive(offsets.as_view(), 3, 256, &mut build_ctx)
                    .expect("pco offsets")
                    .into_array(),
                Pco::from_primitive(lengths.as_view(), 3, 256, &mut build_ctx)
                    .expect("pco lengths")
                    .into_array(),
                op.array_validity().clone(),
            )
            .expect("rebuild OnPair with PCO children")
            .into_array()
        } else {
            onpair_raw
        };
        serialize_and_scan_tagged_onpair(session, &leaf, path_str, seg_id).await
    }

    /// Builds a fresh `(ImmutableFileCache, TrackingMemoryPool, FrontCodedDictCache)`
    /// fixture bound to `cancel`.
    fn make_cache_fixture(
        file_cache_bytes: usize,
        pool_limit: usize,
        cancel: CancellationToken,
    ) -> (
        Arc<ImmutableFileCache>,
        Arc<TrackingMemoryPool>,
        FrontCodedDictCache,
    ) {
        let file_cache = Arc::new(ImmutableFileCache::new(file_cache_bytes, None));
        let pool = TrackingMemoryPool::new(pool_limit);
        let attempt = VortexAttemptContext::new();
        attempt.bind(Some(cancel), Some(Arc::clone(&pool) as Arc<dyn MemoryPool>));
        let fc_cache = FrontCodedDictCache::new(
            Arc::clone(&file_cache),
            attempt,
            Arc::new(RwLock::new(HashMap::new())),
        );
        (file_cache, pool, fc_cache)
    }

    /// Invokes either the synchronous (`decode_front_coded`) or asynchronous
    /// (`decode_front_coded_async`) production entry point on `fc_cache`.
    async fn run_dict_cache_decode(
        fc_cache: &FrontCodedDictCache,
        session: &VortexSession,
        persisted: vortex::array::ArrayRef,
        is_async: bool,
    ) -> VortexResult<vortex::array::ArrayRef> {
        if is_async {
            fc_cache.decode_front_coded_async(persisted, session).await
        } else {
            let mut exec_ctx = session.create_execution_ctx();
            fc_cache.decode_front_coded(persisted, &mut exec_ctx)
        }
    }

    /// Asserts that `decoded` is backed by a [`RetainedFlatDict`] matching
    /// every expected entry and NULL validity slot byte-for-byte.
    fn assert_decoded_matches_expected(
        decoded: &vortex::array::ArrayRef,
        expected: &[Option<&[u8]>],
        expect_nullable: bool,
    ) {
        let retained = extract_retained_flat_dict_any(decoded)
            .expect("decoded dictionary must be backed by RetainedFlatDict");
        assert_eq!(retained.has_nulls(), expect_nullable);
        assert_eq!(decoded.len(), expected.len());
        assert_eq!(retained.flat().offsets.len(), expected.len() + 1);
        for (idx, exp) in expected.iter().enumerate() {
            let code = u32::try_from(idx).expect("u32 code");
            assert_eq!(
                retained.get_bytes(code),
                *exp,
                "entry mismatch at code {idx}"
            );
        }
    }

    /// Runs a cold-miss + warm-hit pair on either the sync or async production
    /// [`FrontCodedDictCache`] entry point and asserts 0 `VarBinView` staging
    /// copies, exact decoded parity, and 0 retained pool bytes after drop.
    async fn verify_onpair_cold_and_warm(
        session: &VortexSession,
        persisted: &vortex::array::ArrayRef,
        expected: &[Option<&[u8]>],
        nullable: bool,
        is_async: bool,
        path_str: &str,
    ) {
        let (file_cache, pool, fc_cache) =
            make_cache_fixture(64 << 20, 64 << 20, CancellationToken::new());
        let cold = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async)
            .await
            .expect("OnPair cold decode");
        assert_decoded_matches_expected(&cold, expected, nullable);
        assert!(
            pool.peak() > 0,
            "OnPair cold miss must admit staging bytes on execution pool (is_async={is_async})"
        );
        let stats_cold = file_cache.dict_hot_path_stats();
        assert_eq!(
            stats_cold.staged_varbinview_copies, 0,
            "OnPair cold miss must perform 0 VarBinView copies ({path_str}, is_async={is_async})"
        );
        assert_eq!(stats_cold.legacy_dict_fallbacks, 0);
        assert_eq!(stats_cold.prefix_scans, 1);
        assert_eq!(stats_cold.flat_dict_builds, 1);

        let warm = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async)
            .await
            .expect("OnPair warm decode");
        assert_decoded_matches_expected(&warm, expected, nullable);
        let stats_warm = file_cache.dict_hot_path_stats();
        assert_eq!(stats_warm.staged_varbinview_copies, 0);
        assert_eq!(stats_warm.flat_dict_builds, 1);
        assert!(stats_warm.flat_dict_hits >= 1);

        drop(warm);
        drop(cold);
        drop(fc_cache);
        drop(file_cache);
        assert_eq!(pool.reserved(), 0, "OnPair pool must settle to 0");
    }

    /// Asserts that invoking [`FrontCodedDictCache`] under `pool_limit` and
    /// `cancel` returns `Err` with 0 `VarBinView` staging copies and 0 leaked
    /// pool bytes for both sync and async entry points.
    async fn assert_onpair_decode_err_zero_leak(
        session: &VortexSession,
        persisted: &vortex::array::ArrayRef,
        pool_limit: usize,
        pre_cancel: bool,
        label: &str,
    ) {
        for is_async in [false, true] {
            let cancel = CancellationToken::new();
            if pre_cancel {
                cancel.cancel();
            }
            let (file_cache, pool, fc_cache) = make_cache_fixture(64 << 20, pool_limit, cancel);
            let res = run_dict_cache_decode(&fc_cache, session, persisted.clone(), is_async).await;
            assert!(
                res.is_err(),
                "{label} (is_async={is_async}) must return Err"
            );
            assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
            assert_eq!(
                pool.reserved(),
                0,
                "{label} (is_async={is_async}) must leak 0 bytes"
            );
        }
    }

    /// Proves that BOTH synchronous (`decode_front_coded`) and asynchronous
    /// (`decode_front_coded_async`) production [`FrontCodedDictCache`] entry
    /// points decode persisted `OnPair` and `OnPair+PCO` front-coded
    /// dictionaries (all-valid and nullable, UTF-8 and binary) directly via
    /// [`FrontCodedEncodedSource::ContiguousDecoded`] with zero `VarBinView`
    /// staging copies, exact decoded values, warm cache reuse, and exact
    /// execution memory-pool settlement.
    #[tokio::test]
    async fn front_coded_dict_cache_onpair_sync_and_async_skip_varbinview_staging() {
        let session = ORACLE_VORTEX_SESSION.clone();
        let cases = [
            (false, false, false, "tenant/onpair_sync_flat.vortex", 11_u32),
            (true, false, false, "tenant/onpair_sync_null.vortex", 12_u32),
            (false, false, true, "tenant/onpair_pco_flat.vortex", 13_u32),
            (true, false, true, "tenant/onpair_pco_null.vortex", 14_u32),
            (true, true, true, "tenant/onpair_pco_bin.vortex", 15_u32),
        ];

        for (nullable, is_binary, pco_children, path_str, seg_id) in cases {
            let owned = sample_entries(192, nullable);
            let expected: Vec<Option<&[u8]>> = owned
                .iter()
                .map(|opt| opt.as_deref().map(str::as_bytes))
                .collect();
            let persisted = persist_tagged_onpair_front_coded(
                &session,
                &expected,
                is_binary,
                pco_children,
                path_str,
                seg_id,
            )
            .await;

            for is_async in [false, true] {
                verify_onpair_cold_and_warm(
                    &session, &persisted, &expected, nullable, is_async, path_str,
                )
                .await;
            }
        }
    }

    /// Verifies that when `ImmutableFileCache` refuses namespace admission for
    /// an `OnPair` front-coded dictionary, both sync and async paths reuse the
    /// staged `ContiguousDecoded` source with 0 `VarBinView` copies, hold an
    /// active execution-pool reservation covering the returned uncached
    /// [`FlatDict`]/[`NullableFlatDict`], and settle to 0 bytes on drop.
    #[tokio::test]
    async fn front_coded_dict_cache_onpair_cache_refusal_charges_and_releases_cleanly() {
        let session = ORACLE_VORTEX_SESSION.clone();
        for nullable in [false, true] {
            let owned = sample_entries(160, nullable);
            let expected: Vec<Option<&[u8]>> = owned
                .iter()
                .map(|opt| opt.as_deref().map(str::as_bytes))
                .collect();
            let persisted = persist_tagged_onpair_front_coded(
                &session,
                &expected,
                false,
                true,
                if nullable {
                    "tenant/onpair_refused_null.vortex"
                } else {
                    "tenant/onpair_refused_flat.vortex"
                },
                if nullable { 21 } else { 22 },
            )
            .await;

            // Tiny 1-byte file cache forces `CacheAdmissionOutcome::Refused`.
            for is_async in [false, true] {
                let (file_cache, pool, fc_cache) =
                    make_cache_fixture(1, 64 << 20, CancellationToken::new());
                let decoded =
                    run_dict_cache_decode(&fc_cache, &session, persisted.clone(), is_async)
                        .await
                        .expect("refused OnPair decode");
                assert_decoded_matches_expected(&decoded, &expected, nullable);
                let retained = extract_retained_flat_dict_any(&decoded).expect("retained dict");
                assert!(
                    pool.reserved() >= retained.retained_bytes(),
                    "uncached OnPair dict must retain execution-pool reservation"
                );
                assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
                assert_eq!(file_cache.dict_hot_path_stats().legacy_dict_fallbacks, 0);
                drop(retained);
                drop(decoded);
                drop(fc_cache);
                drop(file_cache);
                assert_eq!(
                    pool.reserved(),
                    0,
                    "pool must settle to 0 after dropping refused uncached OnPair dict"
                );
            }
        }
    }

    /// Verifies that OOM (both pre-decode and post-decode reconciliation),
    /// cancellation, and corrupt front-coded payloads on `OnPair` dictionaries
    /// return errors with 0 `VarBinView` staging copies and 0 leaked memory
    /// pool bytes on both sync and async paths.
    #[tokio::test]
    async fn front_coded_dict_cache_onpair_oom_cancel_and_error_leak_zero_bytes() {
        let session = ORACLE_VORTEX_SESSION.clone();
        let owned = sample_entries(256, true);
        let expected: Vec<Option<&[u8]>> = owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted = persist_tagged_onpair_front_coded(
            &session,
            &expected,
            false,
            true,
            "tenant/onpair_error_paths.vortex",
            31,
        )
        .await;

        let op = persisted.as_opt::<OnPair>().expect("OnPair");
        let mut measure_ctx = session.create_execution_ctx();
        let plan = compute_onpair_staging_plan(op, &mut measure_ctx).expect("staging plan");
        let actual_staged = FrontCodedEncodedSource::try_decode_onpair(&persisted, &mut measure_ctx)
            .expect("decode OnPair for sizing")
            .expect("OnPair decoded")
            .staged_bytes();
        assert!(
            plan.pre_decode_bytes >= actual_staged,
            "exact OnPair pre-decode admission ({}) must cover actual staged bytes ({actual_staged})",
            plan.pre_decode_bytes
        );

        // 1. Pre-decode OOM (both tiny pool and pool just below decoded payload).
        assert_onpair_decode_err_zero_leak(&session, &persisted, 16, false, "pre-decode OOM").await;
        assert_onpair_decode_err_zero_leak(
            &session,
            &persisted,
            actual_staged.saturating_sub(16),
            false,
            "pre-decode decoded-size OOM",
        )
        .await;

        // 2. Cancellation before admission settles with 0 leaked bytes.
        assert_onpair_decode_err_zero_leak(&session, &persisted, 64 << 20, true, "cancelled").await;

        // 3. Corrupt front-coded varint inside OnPair fails cleanly with 0 leaks.
        let mut corrupt_entries: Vec<Option<&[u8]>> = vec![Some(b"restart-entry")];
        corrupt_entries.extend(std::iter::repeat_n(Some(&[0xff_u8; 16][..]), 63));
        let corrupt_vbv =
            VarBinViewArray::from_iter_nullable_bin(corrupt_entries.iter().copied()).into_array();
        let mut build_ctx = session.create_execution_ctx();
        let corrupt_onpair = vortex_onpair::onpair_compress(
            &corrupt_vbv,
            vortex_onpair::DEFAULT_CONFIG,
            &mut build_ctx,
        )
        .expect("compress corrupt payload with OnPair");
        let corrupt_persisted = serialize_and_scan_tagged_onpair(
            &session,
            &corrupt_onpair,
            "tenant/onpair_corrupt.vortex",
            32,
        )
        .await;
        assert_onpair_decode_err_zero_leak(
            &session,
            &corrupt_persisted,
            64 << 20,
            false,
            "corrupt OnPair front-coded stream",
        )
        .await;
    }

    /// Verifies that aborting an in-flight async `OnPair` cold-miss decode
    /// AFTER staging (`pool.reserved() >= actual_staged`, 0 `VarBinView`
    /// copies) drops [`StagedFrontCodedSource`] cleanly and settles
    /// `pool.reserved() == 0`.
    #[tokio::test]
    async fn front_coded_dict_cache_onpair_inflight_abort_releases_staging_reservation() {
        let session = ORACLE_VORTEX_SESSION.clone();
        let owned = sample_entries(192, false);
        let expected: Vec<Option<&[u8]>> = owned
            .iter()
            .map(|opt| opt.as_deref().map(str::as_bytes))
            .collect();
        let persisted = persist_tagged_onpair_front_coded(
            &session,
            &expected,
            false,
            true,
            "tenant/onpair_inflight_abort.vortex",
            41,
        )
        .await;
        let mut measure_ctx = session.create_execution_ctx();
        let actual_staged = FrontCodedEncodedSource::try_decode_onpair(&persisted, &mut measure_ctx)
            .expect("decode OnPair for sizing")
            .expect("OnPair decoded")
            .staged_bytes();

        let (file_cache, pool, fc_cache) =
            make_cache_fixture(64 << 20, 64 << 20, CancellationToken::new());
        let fc_cache = Arc::new(fc_cache);
        let pause = crate::storage::file_cache::TestFlightPause::new();
        file_cache.set_flat_dict_pause(Some(Arc::clone(&pause)));

        let leader = tokio::spawn({
            let cache = Arc::clone(&fc_cache);
            let arr = persisted.clone();
            let sess = session.clone();
            async move { cache.decode_front_coded_async(arr, &sess).await }
        });
        pause.wait_leader_entered().await;
        assert!(
            pool.reserved() >= actual_staged,
            "live OnPair staging must hold >= {actual_staged} B reserved, got {}",
            pool.reserved()
        );
        assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);

        leader.abort();
        let join_err = leader.await.expect_err("aborted task must report JoinError");
        assert!(join_err.is_cancelled());
        pause.release();
        file_cache.set_flat_dict_pause(None);
        drop(fc_cache);
        drop(file_cache);
        assert_eq!(
            pool.reserved(),
            0,
            "aborted in-flight OnPair decode must leak 0 bytes"
        );
    }

    /// Proves that a highly compressible `OnPair` (both plain and `OnPair+PCO`)
    /// front-coded dictionary under a memory-pool grant larger than its
    /// compressed bytes but smaller than its exact decoded payload bytes
    /// refuses **before** `vortex_onpair::decode_contiguous_bytes` allocates
    /// the decoded payload buffer and settles `pool.reserved() == 0`.
    #[tokio::test]
    async fn front_coded_dict_cache_onpair_highly_compressible_refuses_before_payload_alloc() {
        use vortex::array::memory::{MemorySessionExt as _, RecyclingBufferAllocator};

        let base_session = ORACLE_VORTEX_SESSION.clone();
        let repeated_tail = concat!(
            "https://cdn.wyrd-verification.example.org/assets/telemetry/",
            "region-us-east-1/service-oracle/shard-primary/segment-block-alpha/",
            "region-us-east-1/service-oracle/shard-primary/segment-block-beta/",
            "region-us-east-1/service-oracle/shard-primary/segment-block-gamma/",
        )
        .repeat(3);
        let owned: Vec<String> = (0..256)
            .map(|i| format!("{i:04}-{repeated_tail}"))
            .collect();
        let expected: Vec<Option<&[u8]>> = owned.iter().map(|s| Some(s.as_bytes())).collect();

        for (pco_children, path_str, seg_id) in [
            (false, "tenant/onpair_compressible_plain.vortex", 51_u32),
            (true, "tenant/onpair_compressible_pco.vortex", 52_u32),
        ] {
            let persisted = persist_tagged_onpair_front_coded(
                &base_session,
                &expected,
                false,
                pco_children,
                path_str,
                seg_id,
            )
            .await;
            let op = persisted.as_opt::<OnPair>().expect("OnPair");
            let compressed_bytes = usize::try_from(persisted.nbytes()).unwrap_or(0);
            let lengths_est = onpair_uncompressed_lengths_staging_bytes(op);
            let mut size_ctx = base_session.create_execution_ctx();
            let plan = compute_onpair_staging_plan(op, &mut size_ctx).expect("staging plan");
            assert!(
                plan.decoded_payload_bytes >= compressed_bytes.saturating_mul(3),
                "fixture must be highly compressible (decoded={}, compressed={compressed_bytes})",
                plan.decoded_payload_bytes
            );

            // Grant strictly more than compressed bytes (and materialized
            // lengths) but strictly less than decoded payload bytes.
            let pool_limit = compressed_bytes
                .saturating_mul(2)
                .max(lengths_est.saturating_add(4096));
            assert!(
                pool_limit > compressed_bytes && pool_limit < plan.decoded_payload_bytes,
                "pool_limit ({pool_limit}) must lie between compressed ({compressed_bytes}) and decoded ({})",
                plan.decoded_payload_bytes
            );

            for is_async in [false, true] {
                let alloc = RecyclingBufferAllocator::new(0);
                let session = base_session.clone().with_allocator(alloc.as_allocator_ref());
                let (file_cache, pool, fc_cache) =
                    make_cache_fixture(64 << 20, pool_limit, CancellationToken::new());
                let res =
                    run_dict_cache_decode(&fc_cache, &session, persisted.clone(), is_async).await;
                assert!(
                    res.is_err(),
                    "compressible OnPair (pco={pco_children}, is_async={is_async}) must refuse"
                );
                let stats = alloc.stats();
                assert!(
                    stats.backing_alloc_bytes < plan.decoded_payload_bytes as u64,
                    "refusal must occur before allocating decoded payload ({} B >= {} B, pco={pco_children}, is_async={is_async})",
                    stats.backing_alloc_bytes,
                    plan.decoded_payload_bytes
                );
                if !pco_children {
                    assert_eq!(
                        stats.backing_alloc_bytes, 0,
                        "primitive lengths refusal must allocate 0 payload bytes"
                    );
                }
                assert!(pool.peak() <= pool_limit);
                assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
                assert_eq!(
                    pool.reserved(),
                    0,
                    "refused compressible OnPair decode must settle pool.reserved() to 0"
                );
            }
        }
    }

    #[tokio::test]
    async fn onpair_lengths_decode_skips_varbinview_staging_and_releases_pool() {
        let base_session = oracle_vortex_session();
        let entries: Vec<Option<&[u8]>> = vec![
            Some(b""),
            Some("https://αβ.example/p0".as_bytes()),
            Some("https://αβ.example/p0/long".as_bytes()),
            None,
            Some("é".as_bytes()),
        ];
        let mut expected_bytes: Vec<Option<u64>> = Vec::with_capacity(entries.len());
        let mut expected_chars: Vec<Option<u64>> = Vec::with_capacity(entries.len());
        for val in &entries {
            expected_bytes.push(val.map(|b| u64::try_from(b.len()).expect("u64")));
            expected_chars.push(val.map(|b| u64::try_from(std::str::from_utf8(b).expect("utf8").chars().count()).expect("u64")));
        }
        let persisted = persist_tagged_onpair_front_coded(
            &base_session, &entries, false, false, "lens/fc.vortex", 91,
        )
        .await;
        for (demand, expected) in [
            (FrontCodedLengthDemand::ByteLengthsAndEmptiness, &expected_bytes),
            (FrontCodedLengthDemand::CharLengthsAndEmptiness, &expected_chars),
        ] {
            for is_async in [false, true] {
                let (file_cache, pool, fc_cache) =
                    make_cache_fixture(16 << 20, 4 << 20, CancellationToken::new());
                fc_cache
                    .dict_slices
                    .write()
                    .expect("lock")
                    .insert((ObjectIdentity::from_path("lens/fc.vortex", None), 91), (701, 0));
                fc_cache.attempt.bind_length_only_cols([(701, demand)]);
                let decoded =
                    run_dict_cache_decode(&fc_cache, &base_session, persisted.clone(), is_async)
                        .await
                        .expect("decode lengths");
                assert_eq!(file_cache.dict_hot_path_stats().staged_varbinview_copies, 0);
                assert_eq!(file_cache.dict_hot_path_stats().flat_dict_builds, 0);
                let cached = crate::oracle::vortex_scan::extract_front_coded_lengths(&decoded)
                    .expect("FrontCodedLengthsOwner");
                assert_eq!(cached.len(), entries.len());
                for (i, exp) in expected.iter().enumerate() {
                    let valid = cached.validity().is_none_or(|m| m.value(i));
                    let got = valid.then(|| match demand {
                        FrontCodedLengthDemand::ByteLengthsAndEmptiness => u64::from(cached.byte_lengths()[i]),
                        FrontCodedLengthDemand::CharLengthsAndEmptiness => u64::from(cached.char_lengths()[i]),
                    });
                    assert_eq!(got, *exp, "mismatch at code {i} ({demand:?})");
                }
                drop((decoded, cached));
                drop((fc_cache, file_cache));
                assert_eq!(pool.reserved(), 0, "pool must settle to 0");
            }
        }
    }
}
