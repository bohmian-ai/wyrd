/// RAII cleanup guard removing an in-flight entry and signaling waiters on drop.
struct ProbeFlightGuard<'a> {
    /// Query cache holding the leader’s admitted slot.
    cache: &'a SharedProbeDictCache,
    /// Dictionary source key being decoded.
    key: usize,
    /// Gate to signal on drop.
    gate: Arc<DictFlight>,
}

/// Removes the in-flight entry from [`SharedProbeDictCache`] and wakes all
/// waiting peer workers on scope exit (both success and error paths).
impl Drop for ProbeFlightGuard<'_> {
    /// Cleans up the in-flight gate registration and signals waiting workers.
    fn drop(&mut self) {
        {
            let mut guard = self
                .cache
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(guard.get(&self.key), Some(ProbeSlot::Loading(gate)) if Arc::ptr_eq(gate, &self.gate))
            {
                guard.finish_flight(&self.key, &self.cache.slots);
            }
        }
        self.gate.completion.complete();
    }
}

/// Precomputed O(1) integer-code classification bounds for a byte-sorted,
/// non-null string/binary dictionary against the current full-heap bound.
#[derive(Clone, Copy, Debug)]
enum OrderedCodeCutoff {
    /// Every non-null dictionary code is strictly worse than the bound (`Ordering::Greater`).
    RejectAll,
    /// Every non-null dictionary code is strictly better than the bound (`Ordering::Less`).
    AcceptAll,
    /// ASC ordering against a byte bound: codes `< first_eq` are strictly
    /// better, `first_eq..first_gt` tie, and `>= first_gt` are strictly worse.
    Asc {
        /// First dictionary code whose value is `>= bound`.
        first_eq: usize,
        /// First dictionary code whose value is `> bound`.
        first_gt: usize,
    },
    /// DESC ordering against a byte bound: codes `< first_ge` are strictly
    /// worse, `first_ge..first_gt` tie, and `>= first_gt` are strictly better.
    Desc {
        /// First dictionary code whose value is `>= bound`.
        first_ge: usize,
        /// First dictionary code whose value is `> bound`.
        first_gt: usize,
    },
}

impl OrderedCodeCutoff {
    /// Classifies dictionary `code` against the current heap primary bound in O(1).
    #[inline]
    const fn classify(self, code: usize) -> Ordering {
        match self {
            Self::RejectAll => Ordering::Greater,
            Self::AcceptAll => Ordering::Less,
            Self::Asc { first_eq, first_gt } => {
                if code >= first_gt {
                    Ordering::Greater
                } else if code < first_eq {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }
            Self::Desc { first_ge, first_gt } => {
                if code < first_ge {
                    Ordering::Greater
                } else if code >= first_gt {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            }
        }
    }
}

/// Fixed power-of-two capacity for the process-wide immutable dictionary
/// byte-sortedness metadata table. Allocated once at initialization with zero
/// dynamic table growth on insert; each slot holds only a lightweight owner key
/// (`[u8; 32]` digest or `Weak` owner handle) and a shared single-flight
/// `OnceLock<bool>` — zero dictionary payload memory is retained.
const IMMUTABLE_SORTEDNESS_CACHE_CAPACITY: usize = 4096;

/// Process-wide test counter of actual adjacent-entry dictionary sortedness
/// proofs executed across all queries and segments.
#[cfg(test)]
static SORTEDNESS_PROOF_RUNS: AtomicUsize = AtomicUsize::new(0);

/// Returns the cumulative count of adjacent-entry dictionary sortedness proofs
/// executed in this process (used by work-budget tests to verify warm repeats
/// and secondary string keys execute zero additional proofs).
#[cfg(test)]
fn global_sortedness_proof_runs() -> usize {
    SORTEDNESS_PROOF_RUNS.load(AtomicOrdering::Relaxed)
}

/// Lookup key for [`ImmutableDictSortednessCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum SortednessLookupKey {
    /// Tenant-qualified 32-byte BLAKE3 digest from [`DecodedOnPairCache`].
    CacheDigest([u8; 32]),
    /// Address of a live [`ChargedEntry<FlatDict>`], validated against ABA
    /// reuse via [`SortednessOwnerGuard::CachedFlatDict`].
    CachedFlatDictPtr(usize),
    /// Address of a live [`UncachedFlatDictReservation`], validated against
    /// ABA reuse via [`SortednessOwnerGuard::UncachedFlatDict`].
    UncachedFlatDictPtr(usize),
    /// Address of a live [`CachedDecodedVarBinView`], validated against ABA
    /// reuse via [`SortednessOwnerGuard::DecodedVarBinView`].
    DecodedVarBinViewPtr(usize),
}

impl SortednessLookupKey {
    /// Returns the fixed-table slot index in `0..IMMUTABLE_SORTEDNESS_CACHE_CAPACITY`.
    #[inline]
    fn slot_index(self) -> usize {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        usize::try_from(hasher.finish()).unwrap_or(0) & (IMMUTABLE_SORTEDNESS_CACHE_CAPACITY - 1)
    }
}

/// Weak liveness guard paired with a cached sortedness proof so pointer-keyed
/// entries never suffer ABA aliasing and never pin dictionary payload memory.
enum SortednessOwnerGuard {
    /// Content/origin digest — self-authenticating without a weak handle.
    Digest,
    /// Weak handle to the cached [`FlatDict`] owner.
    CachedFlatDict(Weak<ChargedEntry<FlatDict>>),
    /// Weak handle to the uncached [`FlatDict`] reservation owner.
    UncachedFlatDict(Weak<UncachedFlatDictReservation>),
    /// Weak handle to the shared [`CachedDecodedVarBinView`] owner.
    DecodedVarBinView(Weak<CachedDecodedVarBinView>),
}

impl SortednessOwnerGuard {
    /// Returns `true` while the guarded immutable owner is still alive.
    #[inline]
    fn is_alive(&self) -> bool {
        match self {
            Self::Digest => true,
            Self::CachedFlatDict(w) => w.strong_count() > 0,
            Self::UncachedFlatDict(w) => w.strong_count() > 0,
            Self::DecodedVarBinView(w) => w.strong_count() > 0,
        }
    }
}

/// Lightweight immutable dictionary owner handle carried by [`RetiringProbeDict`]
/// without taking an additional strong reference to dictionary payload bytes.
enum SortednessOwnerHandle {
    /// Tenant-qualified 32-byte BLAKE3 digest from [`DecodedOnPairCache`].
    CacheDigest([u8; 32]),
    /// Weak handle and address of a [`ChargedEntry<FlatDict>`] kept alive by
    /// [`RetiringProbeDict::values`].
    CachedFlatDict {
        /// Stable address of the `ChargedEntry<FlatDict>` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<ChargedEntry<FlatDict>>,
    },
    /// Weak handle and address of an [`UncachedFlatDictReservation`] kept alive
    /// by [`RetiringProbeDict::values`].
    UncachedFlatDict {
        /// Stable address of the `UncachedFlatDictReservation` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<UncachedFlatDictReservation>,
    },
    /// Weak handle and address of a shared [`CachedDecodedVarBinView`] kept
    /// alive by [`RetiringProbeDict::values`].
    DecodedVarBinView {
        /// Stable address of the `CachedDecodedVarBinView` allocation.
        ptr: usize,
        /// Weak liveness token preventing ABA aliasing.
        weak: Weak<CachedDecodedVarBinView>,
    },
}

impl SortednessOwnerHandle {
    /// Returns the lookup key for this owner handle.
    #[inline]
    const fn lookup_key(&self) -> SortednessLookupKey {
        match self {
            Self::CacheDigest(digest) => SortednessLookupKey::CacheDigest(*digest),
            Self::CachedFlatDict { ptr, .. } => SortednessLookupKey::CachedFlatDictPtr(*ptr),
            Self::UncachedFlatDict { ptr, .. } => SortednessLookupKey::UncachedFlatDictPtr(*ptr),
            Self::DecodedVarBinView { ptr, .. } => SortednessLookupKey::DecodedVarBinViewPtr(*ptr),
        }
    }

    /// Clones a [`SortednessOwnerGuard`] for storage in a cache slot.
    fn to_guard(&self) -> SortednessOwnerGuard {
        match self {
            Self::CacheDigest(_) => SortednessOwnerGuard::Digest,
            Self::CachedFlatDict { weak, .. } => SortednessOwnerGuard::CachedFlatDict(weak.clone()),
            Self::UncachedFlatDict { weak, .. } => {
                SortednessOwnerGuard::UncachedFlatDict(weak.clone())
            }
            Self::DecodedVarBinView { weak, .. } => {
                SortednessOwnerGuard::DecodedVarBinView(weak.clone())
            }
        }
    }

    /// Returns `true` when `guard` refers to the exact same live owner as `self`.
    fn matches_guard(&self, guard: &SortednessOwnerGuard) -> bool {
        match (self, guard) {
            (Self::CacheDigest(_), SortednessOwnerGuard::Digest) => true,
            (Self::CachedFlatDict { weak, .. }, SortednessOwnerGuard::CachedFlatDict(slot_w)) => {
                weak.upgrade()
                    .zip(slot_w.upgrade())
                    .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b))
            }
            (
                Self::UncachedFlatDict { weak, .. },
                SortednessOwnerGuard::UncachedFlatDict(slot_w),
            ) => weak
                .upgrade()
                .zip(slot_w.upgrade())
                .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)),
            (
                Self::DecodedVarBinView { weak, .. },
                SortednessOwnerGuard::DecodedVarBinView(slot_w),
            ) => weak
                .upgrade()
                .zip(slot_w.upgrade())
                .is_some_and(|(a, b)| Arc::ptr_eq(&a, &b)),
            _ => false,
        }
    }
}

/// Fixed-table slot pairing an immutable dictionary owner guard with a
/// single-flight [`OnceLock<bool>`] sortedness proof cell.
struct SortednessSlot {
    /// Lookup key stored in this slot.
    key: SortednessLookupKey,
    /// Liveness guard verifying pointer-keyed entries still point to the same
    /// immutable dictionary owner.
    guard: SortednessOwnerGuard,
    /// Single-flight proof cell shared by concurrent cold workers and later
    /// warm executions so the adjacent-entry scan runs at most once per owner.
    proof: Arc<OnceLock<bool>>,
}

/// Fixed-capacity pre-sized open-addressed metadata cache mapping immutable
/// dictionary owners to their single-flight [`OnceLock<bool>`] byte-sortedness
/// proof cell.
///
/// Survives both `retire_span()` across segments and repeated warm queries
/// without pinning dictionary payload bytes or performing dynamic table growth.
/// Collisions probe linearly so live and in-flight proof cells are never
/// overwritten by a colliding key.
struct ImmutableDictSortednessCache {
    /// Pre-sized open-addressed slot table (never resized after initialization;
    /// once a slot becomes `Some`, it is only overwritten in-place so `None`
    /// remains a sound end-of-probe sentinel).
    slots: Mutex<Box<[Option<SortednessSlot>]>>,
}

impl ImmutableDictSortednessCache {
    /// Creates the pre-sized fixed-capacity immutable sortedness metadata table.
    fn new() -> Self {
        let mut slots = Vec::with_capacity(IMMUTABLE_SORTEDNESS_CACHE_CAPACITY);
        slots.resize_with(IMMUTABLE_SORTEDNESS_CACHE_CAPACITY, || None);
        Self {
            slots: Mutex::new(slots.into_boxed_slice()),
        }
    }

    /// Returns the shared single-flight [`OnceLock<bool>`] proof cell for
    /// immutable `owner` using open-addressed linear probing in the pre-sized
    /// slot table.
    ///
    /// Probes for an existing live matching key first; otherwise reuses the
    /// first empty or expired-`Weak` slot, or (only if the probe sequence is
    /// completely full) evicts a completed (`proof.get().is_some()`) slot.
    /// Never overwrites an in-flight (`proof.get().is_none()`) slot.
    fn get_or_create_cell(&self, owner: &SortednessOwnerHandle) -> Arc<OnceLock<bool>> {
        let key = owner.lookup_key();
        let base = key.slot_index();
        let mask = IMMUTABLE_SORTEDNESS_CACHE_CAPACITY - 1;
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut first_reusable: Option<usize> = None;
        let mut first_completed: Option<usize> = None;
        for step in 0..IMMUTABLE_SORTEDNESS_CACHE_CAPACITY {
            let idx = (base + step) & mask;
            match &slots[idx] {
                Some(slot) if slot.key == key && owner.matches_guard(&slot.guard) => {
                    return Arc::clone(&slot.proof);
                }
                Some(slot) if !slot.guard.is_alive() => {
                    first_reusable.get_or_insert(idx);
                }
                Some(slot) => {
                    if slot.proof.get().is_some() {
                        first_completed.get_or_insert(idx);
                    }
                }
                None => {
                    first_reusable.get_or_insert(idx);
                    break;
                }
            }
        }
        let proof = Arc::new(OnceLock::new());
        if let Some(target) = first_reusable.or(first_completed) {
            slots[target] = Some(SortednessSlot {
                key,
                guard: owner.to_guard(),
                proof: Arc::clone(&proof),
            });
        }
        proof
    }
}

/// Returns the process-wide pre-sized immutable dictionary sortedness cache.
fn immutable_sortedness_cache() -> &'static ImmutableDictSortednessCache {
    static CACHE: OnceLock<ImmutableDictSortednessCache> = OnceLock::new();
    CACHE.get_or_init(ImmutableDictSortednessCache::new)
}

/// Native spans can borrow an executed view directly. Immutable cache hits
/// keep their original owner and its independent memory reservation.
enum ProbeValues {
    /// Vortex owns the view buffers for the duration of the probe.
    Native(VarBinViewArray),
    /// A cache or charged flat dictionary owns the representation.
    Shared(Arc<CachedDecodedVarBinView>),
}

impl ProbeValues {
    /// Borrow one previously validated dictionary code without copying.
    ///
    /// # Panics
    ///
    /// Panics for a code outside the validated dictionary domain.
    fn bytes_at(&self, index: usize) -> &[u8] {
        match self {
            Self::Native(array) => {
                crate::oracle::vortex_engine::german_str::varbinview_bytes_at(array, index)
            }
            Self::Shared(array) => array.bytes_at(index),
        }
    }
}

/// Decoded string dictionary entry whose backing memory and [`MemoryReservation`]
/// retire automatically when the last active span consumer drops its [`Arc`].
pub(super) struct RetiringProbeDict {
    /// Pins the identity used by shared and span-local lookups.
    source: VortexArrayRef,
    /// Allows the last consumer to retire the query's weak index entry.
    registry: Weak<SharedProbeDictCache>,
    /// Decoded `VarBinView` dictionary values.
    values: ProbeValues,
    /// Pre-executed validity mask for dictionary entries.
    validity: Mask,
    /// Optional immutable owner key used to share sortedness proofs across
    /// spans and warm queries without pinning dictionary payload bytes.
    sortedness_owner: Option<SortednessOwnerHandle>,
    /// Lazily populated single-flight byte-sortedness proof for primary string
    /// Top-K cutoffs. Never computed eagerly during dictionary decode so
    /// secondary string keys and non-primary probes pay zero sortedness work.
    is_non_null_byte_sorted: OnceLock<bool>,
    /// Count of `bytes_opt` dictionary byte reads performed on this handle
    /// (used by work-budget tests to prove rejected rows perform zero byte reads).
    #[cfg(test)]
    bytes_opt_calls: AtomicUsize,
    /// Dedicated reservation released immediately when this entry is dropped.
    _reservation: MemoryReservation,
}

impl RetiringProbeDict {
    /// Span handle including the strong and weak reference counters.
    const HANDLE_BYTES: usize = size_of::<Self>() + 2 * size_of::<usize>();

    /// A second handle is needed only when resolving a shared cache entry.
    const SHARED_BYTES: usize = size_of::<CachedDecodedVarBinView>() + 2 * size_of::<usize>();

    /// Returns the borrowed byte slice at dictionary code `idx`, or `None` for `NULL`.
    #[inline]
    fn bytes_opt(&self, idx: usize) -> Option<&[u8]> {
        #[cfg(test)]
        {
            self.bytes_opt_calls.fetch_add(1, AtomicOrdering::Relaxed);
        }
        if !self.validity.value(idx) {
            return None;
        }
        Some(self.values.bytes_at(idx))
    }

    /// Returns the cumulative number of [`Self::bytes_opt`] calls on this handle.
    #[cfg(test)]
    #[inline]
    fn bytes_opt_calls(&self) -> usize {
        self.bytes_opt_calls.load(AtomicOrdering::Relaxed)
    }

    /// Binary search returning the first index in `0..self.validity.len()` for
    /// which `pred(bytes)` is `false`, assuming non-null byte-sorted entries.
    fn partition_point_bytes(&self, pred: impl Fn(&[u8]) -> bool) -> usize {
        let mut lo = 0_usize;
        let mut hi = self.validity.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if pred(self.values.bytes_at(mid)) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Computes an O(1) integer-code [`OrderedCodeCutoff`] against `worst` for
    /// a dictionary proven `self.is_non_null_byte_sorted`.
    fn ordered_code_cutoff(&self, worst: &SortVal, opts: SortOptions) -> OrderedCodeCutoff {
        match worst {
            SortVal::Null => {
                if opts.nulls_first {
                    OrderedCodeCutoff::RejectAll
                } else {
                    OrderedCodeCutoff::AcceptAll
                }
            }
            SortVal::Bytes(bound) => {
                let first_ge = self.partition_point_bytes(|b| b < bound.as_slice());
                let first_gt = self.partition_point_bytes(|b| b <= bound.as_slice());
                if opts.descending {
                    OrderedCodeCutoff::Desc { first_ge, first_gt }
                } else {
                    OrderedCodeCutoff::Asc {
                        first_eq: first_ge,
                        first_gt,
                    }
                }
            }
            _ => OrderedCodeCutoff::AcceptAll,
        }
    }
}

impl Drop for RetiringProbeDict {
    /// Remove only this generation. A new decode can start after the last
    /// strong handle disappears but before this destructor acquires the lock.
    fn drop(&mut self) {
        if let Some(cache) = self.registry.upgrade() {
            let key = self.source.addr();
            let mut guard = cache
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(guard.get(&key), Some(ProbeSlot::Ready(entry)) if std::ptr::eq(entry.as_ptr(), self))
            {
                guard.finish_flight(&key, &cache.slots);
            }
        }
    }
}

/// One admitted slot follows a source through decoding and publication.
enum ProbeSlot {
    /// The leader holds the source until the gate completes.
    Loading(Arc<DictFlight>),
    /// The last span drops the decoded payload and releases this slot.
    Ready(Weak<RetiringProbeDict>),
}

/// Query-scoped, span-retiring shared dictionary probe cache.
///
/// Shares decoded string dictionary preparation across concurrent workers via
/// single-flight deduplication while holding only [`Weak`] references so every
/// decoded dictionary (and its [`MemoryReservation`]) retires automatically
/// once its last active span/morsel consumer finishes.
pub(super) struct SharedProbeDictCache {
    /// Optional node-wide decoded `OnPair` cache.
    onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Optional query/worker cancellation token polled during single-flight waits.
    cancellation: Option<CancellationToken>,
    /// Weak active-entry table and single-flight gates.
    inner: Mutex<CacheMap<usize, ProbeSlot>>,
    /// Capacity of the shared slot table, including in-flight lookups.
    slots: MemoryReservation,
}

impl SharedProbeDictCache {
    /// Creates a new query-scoped span-retiring dictionary probe cache.
    pub(super) fn new(
        pool: &Arc<dyn MemoryPool>,
        onpair_cache: Option<Arc<DecodedOnPairCache>>,
        cancellation: Option<CancellationToken>,
    ) -> Self {
        Self {
            onpair_cache,
            cancellation,
            inner: Mutex::new(CacheMap::default()),
            slots: MemoryConsumer::new("VortexProbeDict[span_retiring]").register(pool),
        }
    }

    /// Estimates pre-admission bytes for decoding `source_values` before
    /// touching optional caches or executing Vortex array decode.
    fn estimate_decode_bytes(&self, source_values: &VortexArrayRef, has_retained: bool) -> usize {
        // Admit the required decode before optional sharing. A retained
        // flat dictionary already owns its payload. Other sources need
        // 16-byte views and room for up to 8x compressed expansion.
        let mut bytes = RetiringProbeDict::HANDLE_BYTES;
        if source_values.dtype().is_nullable() {
            bytes = bytes.saturating_add(source_values.len().div_ceil(8));
        }
        if has_retained || self.onpair_cache.is_some() {
            bytes = bytes.saturating_add(RetiringProbeDict::SHARED_BYTES);
        }
        if self.onpair_cache.is_none() && source_values.is::<vortex::array::arrays::VarBinView>() {
            bytes =
                bytes.saturating_add(usize::try_from(source_values.nbytes()).unwrap_or(usize::MAX));
        } else if !has_retained {
            bytes = bytes
                .saturating_add(source_values.len().saturating_mul(16))
                .saturating_add(
                    usize::try_from(source_values.nbytes())
                        .unwrap_or(usize::MAX)
                        .saturating_mul(8),
                );
        }
        bytes
    }

    /// Acquires a cached probe dictionary entry or claims single-flight load
    /// ownership with pre-admitted memory reservation.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, lock poisoning, or pool exhaustion.
    fn acquire_probe_flight<'a>(
        self: &'a Arc<Self>,
        key: usize,
        source_values: &VortexArrayRef,
    ) -> DataFusionResult<ProbeFlightOutcome<'a>> {
        loop {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedProbeDictCache lock poisoned".to_owned())
            })?;
            match guard.get(&key) {
                Some(ProbeSlot::Ready(entry)) => {
                    if let Some(dict) = entry.upgrade() {
                        return Ok(ProbeFlightOutcome::Hit(dict));
                    }
                }
                Some(ProbeSlot::Loading(gate)) => {
                    let gate = Arc::clone(gate);
                    drop(guard);
                    gate.completion
                        .wait(self.cancellation.as_ref())
                        .map_err(|_| DataFusionError::Execution("query cancelled".to_owned()))?;
                    continue;
                }
                None => {}
            }

            check_cancelled(self.cancellation.as_ref())?;
            let retained = crate::storage::file_cache::extract_retained_flat_dict(source_values);
            let bytes = self.estimate_decode_bytes(source_values, retained.is_some());
            let reservation = self.slots.new_empty();
            reservation.try_grow(bytes)?;
            let Some(gate) = optional_cache(DictFlight::new(&self.slots))? else {
                return Ok(ProbeFlightOutcome::Load {
                    reservation,
                    retained,
                    flight: None,
                });
            };
            let loading = ProbeSlot::Loading(Arc::clone(&gate));
            if let Some(stale) = guard.get_mut(&key) {
                *stale = loading;
            } else if optional_cache(guard.try_reserve_slot(&self.slots))?.is_some() {
                guard.insert(key, loading);
            } else {
                return Ok(ProbeFlightOutcome::Load {
                    reservation,
                    retained,
                    flight: None,
                });
            }
            return Ok(ProbeFlightOutcome::Load {
                reservation,
                retained,
                flight: Some(ProbeFlightGuard {
                    cache: self,
                    key,
                    gate,
                }),
            });
        }
    }

    /// Decodes `source_values` into [`ProbeValues`] along with its validity
    /// mask, sortedness cache owner handle, and retained payload byte count.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or validity evaluation fails.
    fn decode_probe_values(
        &self,
        source_values: &VortexArrayRef,
        retained_opt: Option<RetainedFlatDict>,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<(ProbeValues, Mask, Option<SortednessOwnerHandle>, usize)> {
        let values = if let Some(retained) = retained_opt {
            ProbeValues::Shared(Arc::new(CachedDecodedVarBinView::from_retained_flat_dict(
                retained,
            )))
        } else if let Some(cache) = &self.onpair_cache {
            ProbeValues::Shared(cache.get_or_decode_varbinview_with_context(
                source_values,
                ctx,
                None,
                self.cancellation.as_ref(),
            )?)
        } else {
            ProbeValues::Native(
                source_values
                    .clone()
                    .execute::<VarBinViewArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?,
            )
        };
        let (validity, sortedness_owner, payload_bytes) = match &values {
            ProbeValues::Native(array) => {
                let mask = array
                    .validity()
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                    .execute_mask(array.len(), ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                (
                    mask,
                    None,
                    usize::try_from(array.nbytes()).unwrap_or(usize::MAX),
                )
            }
            ProbeValues::Shared(decoded_view) => {
                let owner = sortedness_owner_for_decoded_view(decoded_view);
                let payload = if decoded_view.is_cache_charged() {
                    0
                } else {
                    decoded_view.retained_bytes()
                };
                (
                    decoded_view.validity_mask(ctx)?,
                    owner,
                    RetiringProbeDict::SHARED_BYTES.saturating_add(payload),
                )
            }
        };
        Ok((values, validity, sortedness_owner, payload_bytes))
    }

    /// Returns a live [`Arc<RetiringProbeDict>`] for `source_values`, decoding
    /// once under single-flight coordination and pre-admitting memory against
    /// the shared query pool before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on cancellation, Vortex decoding failure,
    /// lock poisoning, or memory-pool exhaustion.
    fn get_or_decode_str(
        self: &Arc<Self>,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<RetiringProbeDict>> {
        let key = source_values.addr();
        let (reservation, retained_opt, flight) =
            match self.acquire_probe_flight(key, source_values)? {
                ProbeFlightOutcome::Hit(hit) => return Ok(hit),
                ProbeFlightOutcome::Load {
                    reservation,
                    retained,
                    flight,
                } => (reservation, retained, flight),
            };
        let (values, validity, sortedness_owner, payload_bytes) =
            self.decode_probe_values(source_values, retained_opt, ctx)?;
        let validity_bytes = match validity {
            Mask::Values(_) => validity.len().div_ceil(8),
            Mask::AllTrue(_) | Mask::AllFalse(_) => 0,
        };
        let exact_bytes = payload_bytes.saturating_add(validity_bytes);
        reservation.try_resize(RetiringProbeDict::HANDLE_BYTES.saturating_add(exact_bytes))?;

        let entry = Arc::new(RetiringProbeDict {
            source: source_values.clone(),
            registry: flight
                .as_ref()
                .map_or_else(Weak::new, |_| Arc::downgrade(self)),
            values,
            validity,
            sortedness_owner,
            is_non_null_byte_sorted: OnceLock::new(),
            #[cfg(test)]
            bytes_opt_calls: AtomicUsize::new(0),
            _reservation: reservation,
        });
        if flight.is_some() {
            let mut guard = self.inner.lock().map_err(|_| {
                DataFusionError::Execution("SharedProbeDictCache lock poisoned".to_owned())
            })?;
            let slot = guard.get_mut(&key).ok_or_else(|| {
                DataFusionError::Internal("missing active dictionary flight".into())
            })?;
            *slot = ProbeSlot::Ready(Arc::downgrade(&entry));
        }
        Ok(entry)
    }
}

/// Outcome of acquiring a probe dictionary single-flight slot.
enum ProbeFlightOutcome<'a> {
    /// Existing live decoded dictionary hit.
    Hit(Arc<RetiringProbeDict>),
    /// Caller owns decoding and publishing the new dictionary entry.
    Load {
        /// Pre-admitted decode memory reservation.
        reservation: MemoryReservation,
        /// Optional retained flat dictionary extracted directly from the source array.
        retained: Option<RetainedFlatDict>,
        /// Single-flight guard when shared publication was admitted.
        flight: Option<ProbeFlightGuard<'a>>,
    },
}

/// Derives the weak sortedness-cache owner handle for a shared decoded view.
fn sortedness_owner_for_decoded_view(
    decoded_view: &Arc<CachedDecodedVarBinView>,
) -> Option<SortednessOwnerHandle> {
    match decoded_view.retained_flat_dict() {
        Some(RetainedFlatDict::Cached(entry)) => Some(SortednessOwnerHandle::CachedFlatDict {
            ptr: Arc::as_ptr(entry) as usize,
            weak: Arc::downgrade(entry),
        }),
        Some(RetainedFlatDict::Uncached(entry)) => Some(SortednessOwnerHandle::UncachedFlatDict {
            ptr: Arc::as_ptr(entry) as usize,
            weak: Arc::downgrade(entry),
        }),
        Some(RetainedFlatDict::CachedNullable(_) | RetainedFlatDict::UncachedNullable(_)) => None,
        None => {
            if let Some(digest) = decoded_view.cache_key_digest() {
                Some(SortednessOwnerHandle::CacheDigest(digest))
            } else if decoded_view.is_cache_charged() {
                Some(SortednessOwnerHandle::DecodedVarBinView {
                    ptr: Arc::as_ptr(decoded_view) as usize,
                    weak: Arc::downgrade(decoded_view),
                })
            } else {
                None
            }
        }
    }
}

/// Per-worker span-scoped dictionary probe resolver.
///
/// Holds strong [`Arc<RetiringProbeDict>`] references and pre-admitted
/// primitive dictionaries ONLY for the currently active segment/span. Calling
/// [`Self::retire_span`] at the end of a span drops those span-scoped handles
/// immediately so unused decoded dictionaries and primitive caches are
/// released rather than pinned for the entire query. The optional worker-local
/// [`DictThresholdVerdictCache`] retains its active source array reference and
/// admitted per-code buffer across segments for O(1) reuse and releases them
/// when this resolver is dropped.
pub(super) struct SpanProbeDictResolver {
    /// Query-scoped weak dictionary cache shared across workers.
    shared: Arc<SharedProbeDictCache>,
    /// Strong handles to string dictionaries touched during the active span.
    str_entries: DecodedEntries<Arc<RetiringProbeDict>>,
    /// Primitive dictionary cache (used strictly for numeric dicts, never strings).
    prim_cache: DictValuesCache,
    /// Backing bytes of the active span's string handle index.
    str_slots: MemoryReservation,
    /// Worker-local string/binary Top-K code verdict cache; `None` only while
    /// a segment ingest has temporarily taken ownership of it.
    verdicts: Option<DictThresholdVerdictCache>,
    /// Count of string dictionaries decoded and registered by this resolver.
    #[cfg(test)]
    string_registrations: usize,
    /// Count of rows rejected in O(1) via sorted-dictionary integer-code cutoff.
    #[cfg(test)]
    sorted_cutoff_rejections: usize,
    /// Count of adjacent-entry sortedness proofs executed by this resolver for
    /// primary string dictionaries.
    #[cfg(test)]
    sortedness_proof_runs: usize,
    /// Count of sortedness proofs executed for secondary string keys (always 0).
    #[cfg(test)]
    secondary_sortedness_proof_runs: usize,
    /// Count of dictionary byte reads performed for rows rejected by
    /// `OrderedCodeCutoff` (always 0).
    #[cfg(test)]
    rejected_row_byte_reads: usize,
}

/// Worker-local, threshold-versioned rejection cache for dictionary-encoded
/// string/binary primary `ORDER BY ... LIMIT K` keys.
///
/// Each dictionary (keyed by the identity of its values array, which the cache
/// keeps alive) owns one `u32` per code recording the generation at which that
/// code was proven strictly worse than the full heap's worst primary key.
/// `current_gen` advances whenever the heap's worst primary key changes, so a code is
/// skipped in O(1) with no dictionary lookup, comparison, or byte copy until
/// the bound moves. Dictionary code order is never assumed to be lexical.
///
/// Generation `0` is the "never judged" value; `current_gen` therefore starts
/// at `1` and wraps back to `1` after clearing every entry. The per-code
/// tables and outer entry vector are pre-admitted against the memory pool
/// before allocation, reused across segments, and released when the cache is
/// dropped.
struct DictThresholdVerdictCache {
    /// `(values array identity, per-code rejected generation)` per dictionary.
    entries: Vec<(VortexArrayRef, Vec<u32>)>,
    /// Generation stamped onto newly rejected codes; never `0`.
    current_gen: u32,
    /// Pool reservation charging the per-code tables.
    reservation: MemoryReservation,
    /// Total rows skipped by an O(1) cached verdict.
    cache_rejections: usize,
    /// Count of per-dictionary verdict tables ever registered.
    #[cfg(test)]
    registrations: usize,
}

impl DictThresholdVerdictCache {
    /// Creates an empty cache charging `pool` under `label`.
    fn new(pool: &Arc<dyn MemoryPool>, label: &'static str) -> Self {
        Self {
            entries: Vec::new(),
            current_gen: 1,
            reservation: MemoryConsumer::new(label).register(pool),
            cache_rejections: 0,
            #[cfg(test)]
            registrations: 0,
        }
    }

    /// Total heap bytes currently allocated by the outer `entries` vector and
    /// all inner per-code verdict tables.
    fn total_allocated_bytes(&self) -> usize {
        let outer = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(VortexArrayRef, Vec<u32>)>());
        let inner: usize = self
            .entries
            .iter()
            .map(|(_, t)| t.capacity().saturating_mul(size_of::<u32>()))
            .sum();
        outer.saturating_add(inner)
    }

    /// Returns the table index for dictionary `values`, reusing the admitted
    /// per-code verdict buffer across segments and dictionaries so subsequent
    /// segments sharing the same dictionary perform zero allocation or zeroing.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool cannot admit
    /// the outer vector backing plus `4 * values.len()` bytes; callers fall
    /// back to scalar comparison.
    fn entry_index(&mut self, values: &VortexArrayRef) -> DataFusionResult<usize> {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(src, _)| VortexArrayRef::ptr_eq(src, values))
        {
            return Ok(pos);
        }
        let dict_len = values.len();
        let outer_bytes = self
            .entries
            .capacity()
            .saturating_mul(size_of::<(VortexArrayRef, Vec<u32>)>());
        if let Some((slot_src, slot_table)) = self.entries.first_mut() {
            let target_inner_cap = slot_table.capacity().max(dict_len);
            let target_bytes =
                outer_bytes.saturating_add(target_inner_cap.saturating_mul(size_of::<u32>()));
            self.reservation.try_resize(target_bytes)?;
            // Changing source invalidates every verdict. Free an undersized
            // table before replacing it so the two buffers never overlap.
            if slot_table.capacity() < dict_len {
                drop(std::mem::take(slot_table));
                *slot_table = vec![0_u32; dict_len];
            } else {
                slot_table.clear();
                slot_table.resize(dict_len, 0);
            }
            *slot_src = values.clone();
            let exact = self.total_allocated_bytes();
            if let Err(err) = self.reservation.try_resize(exact) {
                self.entries.clear();
                self.entries.shrink_to_fit();
                self.reservation.resize(0);
                return Err(err);
            }
            #[cfg(test)]
            {
                self.registrations += 1;
            }
            return Ok(0);
        }
        let needed_bytes = size_of::<(VortexArrayRef, Vec<u32>)>()
            .saturating_add(dict_len.saturating_mul(size_of::<u32>()));
        self.reservation.try_resize(needed_bytes)?;
        self.entries.reserve_exact(1);
        let table = vec![0_u32; dict_len];
        self.entries.push((values.clone(), table));
        let exact = self.total_allocated_bytes();
        if let Err(err) = self.reservation.try_resize(exact) {
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.reservation.resize(0);
            return Err(err);
        }
        #[cfg(test)]
        {
            self.registrations += 1;
        }
        Ok(0)
    }

    /// Returns `true` when `code` of table `entry` was rejected under the
    /// current bound.
    ///
    /// # Panics
    ///
    /// Panics if `entry` was not returned by [`Self::entry_index`] on this
    /// cache (`entry >= self.entries.len()`).
    #[inline]
    fn is_rejected(&self, entry: usize, code: usize) -> bool {
        self.entries[entry].1.get(code) == Some(&self.current_gen)
    }

    /// Records that `code` of table `entry` is strictly worse than the current
    /// full-heap bound.
    ///
    /// # Panics
    ///
    /// Panics if `entry >= self.entries.len()`; see [`Self::is_rejected`].
    #[inline]
    fn reject(&mut self, entry: usize, code: usize) {
        let generation = self.current_gen;
        if let Some(slot) = self.entries[entry].1.get_mut(code) {
            *slot = generation;
        }
    }

    /// Invalidates every cached verdict because the heap's worst primary key changed.
    /// Wraps safely by clearing all tables when the counter is exhausted.
    fn bound_changed(&mut self) {
        if self.current_gen == u32::MAX {
            for (_, table) in &mut self.entries {
                table.fill(0);
            }
            self.current_gen = 1;
        } else {
            self.current_gen += 1;
        }
    }
}

impl SpanProbeDictResolver {
    /// Creates a new span-scoped probe resolver backed by `shared` and `pool`.
    pub(super) fn new(
        shared: Arc<SharedProbeDictCache>,
        pool: &Arc<dyn MemoryPool>,
        label: &'static str,
    ) -> Self {
        Self {
            shared,
            str_entries: DecodedEntries::default(),
            prim_cache: DictValuesCache::new(pool),
            str_slots: MemoryConsumer::new(label).register(pool),
            verdicts: Some(DictThresholdVerdictCache::new(pool, label)),
            #[cfg(test)]
            string_registrations: 0,
            #[cfg(test)]
            sorted_cutoff_rejections: 0,
            #[cfg(test)]
            sortedness_proof_runs: 0,
            #[cfg(test)]
            secondary_sortedness_proof_runs: 0,
            #[cfg(test)]
            rejected_row_byte_reads: 0,
        }
    }

    /// Number of adjacent-entry sortedness proofs executed by this resolver.
    #[cfg(test)]
    fn sortedness_proof_runs(&self) -> usize {
        self.sortedness_proof_runs
    }

    /// Number of sortedness proofs executed for secondary string keys (always 0).
    #[cfg(test)]
    fn secondary_sortedness_proof_runs(&self) -> usize {
        self.secondary_sortedness_proof_runs
    }

    /// Number of dictionary byte reads performed for rows rejected by
    /// [`OrderedCodeCutoff`] (always 0).
    #[cfg(test)]
    fn rejected_row_byte_reads(&self) -> usize {
        self.rejected_row_byte_reads
    }

    /// Resolves whether primary string dictionary `dict` is all-valid and
    /// sorted in non-decreasing byte order, caching the proof single-flight
    /// once per immutable dictionary owner across concurrent workers, spans,
    /// and warm queries without pinning dictionary payload memory.
    ///
    /// Called exclusively by the primary string-key Top-K path so secondary
    /// string keys never pay sortedness proof comparisons.
    fn is_primary_dict_non_null_byte_sorted(&mut self, dict: &RetiringProbeDict) -> bool {
        if let Some(&cached) = dict.is_non_null_byte_sorted.get() {
            return cached;
        }
        if !matches!(dict.validity, Mask::AllTrue(_)) {
            return *dict.is_non_null_byte_sorted.get_or_init(|| false);
        }
        let prove_once = || {
            #[cfg(test)]
            {
                SORTEDNESS_PROOF_RUNS.fetch_add(1, AtomicOrdering::Relaxed);
                self.sortedness_proof_runs += 1;
            }
            (0..dict.validity.len().saturating_sub(1))
                .all(|i| dict.values.bytes_at(i) <= dict.values.bytes_at(i + 1))
        };
        let is_sorted = if let Some(owner) = &dict.sortedness_owner {
            let cell = immutable_sortedness_cache().get_or_create_cell(owner);
            *cell.get_or_init(prove_once)
        } else {
            *dict.is_non_null_byte_sorted.get_or_init(prove_once)
        };
        let _ = dict.is_non_null_byte_sorted.set(is_sorted);
        is_sorted
    }

    /// Number of string dictionaries decoded and registered by this resolver.
    #[cfg(test)]
    fn string_cache_registrations(&self) -> usize {
        self.string_registrations
    }

    /// Number of per-dictionary verdict tables ever registered.
    #[cfg(test)]
    fn verdict_entries(&self) -> usize {
        self.verdicts.as_ref().map_or(0, |v| v.registrations)
    }

    /// Total rows skipped in O(1) by cached per-code Top-K verdicts or
    /// sorted-dictionary integer-code cutoffs.
    #[cfg(test)]
    fn verdict_cache_rejections(&self) -> usize {
        self.verdicts
            .as_ref()
            .map_or(0, |v| v.cache_rejections)
            .saturating_add(self.sorted_cutoff_rejections)
    }

    /// Number of rows rejected in O(1) via sorted-dictionary integer-code cutoff.
    #[cfg(test)]
    fn sorted_cutoff_rejections(&self) -> usize {
        self.sorted_cutoff_rejections
    }

    /// Retires span-scoped decoded dictionary handles while retaining admitted
    /// per-code verdict buffer storage for O(1) reuse across subsequent
    /// segments sharing the same dictionary (released on drop).
    pub(super) fn retire_span(&mut self) {
        self.str_entries.clear(&self.str_slots);
        self.prim_cache.clear();
    }

    /// Looks up or decodes string dictionary `source_values` and returns a
    /// shared handle that outlives later `&mut self` borrows.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding, cancellation, or memory
    /// reservation fails.
    fn get_str_dict_shared(
        &mut self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Arc<RetiringProbeDict>> {
        self.get_str_dict(source_values, ctx).map(Arc::clone)
    }

    /// Looks up or decodes string dictionary `source_values` for the current span.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding, cancellation, or memory reservation fails.
    fn get_str_dict(
        &mut self,
        source_values: &VortexArrayRef,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<&Arc<RetiringProbeDict>> {
        let key = source_values.addr();
        if self.str_entries.contains(key) {
            return Ok(self.str_entries.hit(key));
        }
        self.str_entries.forget_current();
        let dict = if let Some(entry) =
            optional_cache(self.shared.get_or_decode_str(source_values, ctx))?
        {
            entry
        } else {
            // A previous lookup can occupy the last bytes needed by
            // this decode. Live caller aliases retain their own charge.
            self.retire_span();
            self.shared.get_or_decode_str(source_values, ctx)?
        };
        #[cfg(test)]
        {
            self.string_registrations += 1;
        }
        Ok(self.str_entries.publish(key, dict, &self.str_slots))
    }

    /// Reads row `row` of signed integer/temporal column `col`, pre-admitting
    /// any primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_i64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<i64>> {
        read_i64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Reads row `row` of unsigned integer column `col`, pre-admitting any
    /// primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_u64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<u64>> {
        read_u64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Reads row `row` of floating-point column `col`, pre-admitting any
    /// primitive dictionary before decoding.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if decoding or memory reservation fails.
    #[inline]
    pub(super) fn read_f64(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<Option<f64>> {
        read_f64_col_row(col, row, &mut self.prim_cache, ctx)
    }

    /// Borrows the optional UTF-8/binary bytes at `row` of `col` and passes
    /// them to `f` without allocating per-code lazy tables or arena copies.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if dictionary decoding, cancellation, or
    /// memory reservation fails.
    #[inline]
    pub(super) fn with_str_bytes<R>(
        &mut self,
        col: &VortexColumn,
        row: usize,
        ctx: &mut ExecutionCtx,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> DataFusionResult<R> {
        match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                Ok(f(read_arrow_bytes(array.as_ref(), *offset + row)))
            }
            VortexColumn::Constant { scalar, .. } => {
                if scalar.is_null() {
                    return Ok(f(None));
                }
                if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
                    return Ok(f(Some(s.as_bytes())));
                }
                if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
                    return Ok(f(Some(b.as_slice())));
                }
                Ok(f(None))
            }
            VortexColumn::Dict {
                codes,
                codes_validity,
                values,
                compacted,
                offset,
                ..
            } => {
                let idx = *offset + row;
                if !codes_validity.value(idx) {
                    return Ok(f(None));
                }
                let code = codes.read_at(idx, ctx)?;
                if let Some(comp) = compacted {
                    let cid = comp.remap[code];
                    if cid == COMPACT_NULL_ID {
                        return Ok(f(None));
                    }
                    #[cfg(test)]
                    let proofs_before = global_sortedness_proof_runs();
                    let dict = self.get_str_dict(&comp.unique_values, ctx)?;
                    let res = f(dict.bytes_opt(cid as usize));
                    #[cfg(test)]
                    {
                        self.secondary_sortedness_proof_runs +=
                            global_sortedness_proof_runs().saturating_sub(proofs_before);
                    }
                    return Ok(res);
                }
                #[cfg(test)]
                let proofs_before = global_sortedness_proof_runs();
                let dict = self.get_str_dict(values, ctx)?;
                let res = f(dict.bytes_opt(code));
                #[cfg(test)]
                {
                    self.secondary_sortedness_proof_runs +=
                        global_sortedness_proof_runs().saturating_sub(proofs_before);
                }
                Ok(res)
            }
            VortexColumn::OnPair { array, offset, .. } => {
                #[cfg(test)]
                let proofs_before = global_sortedness_proof_runs();
                let dict = self.get_str_dict(array, ctx)?;
                let res = f(dict.bytes_opt(*offset + row));
                #[cfg(test)]
                {
                    self.secondary_sortedness_proof_runs +=
                        global_sortedness_proof_runs().saturating_sub(proofs_before);
                }
                Ok(res)
            }
            VortexColumn::Primitive { .. }
            | VortexColumn::PackedPrimitive { .. }
            | VortexColumn::RunEnd { .. } => Ok(f(None)),
        }
    }
}
