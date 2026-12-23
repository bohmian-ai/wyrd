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

    /// Dictionary codes strictly better than the bound: a prefix of
    /// `0..dict_len` under ASC, a suffix under DESC.
    const fn better_codes(self, dict_len: usize) -> std::ops::Range<usize> {
        match self {
            Self::RejectAll => 0..0,
            Self::AcceptAll => 0..dict_len,
            Self::Asc { first_eq, .. } => 0..first_eq,
            Self::Desc { first_gt, .. } => first_gt..dict_len,
        }
    }
}

/// Fixed power-of-two capacity for the process-wide immutable dictionary
/// byte-sortedness metadata table. Allocated once at initialization with zero
/// dynamic table growth on insert; each slot holds only a lightweight owner key
/// (`[u8; 32]` digest or `Weak` owner handle) and a shared single-flight
/// [`SortednessProof`] — zero dictionary payload memory is retained.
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

/// Process-wide test counter of lazy front-coded segments whose part cut was
/// seeded from a full-domain proof.
#[cfg(test)]
static SEEDED_CUT_SEGMENTS: AtomicUsize = AtomicUsize::new(0);

/// Returns the cumulative count of lazy front-coded segments that seeded their
/// part cut in this process.
#[cfg(test)]
fn seeded_cut_segments() -> usize {
    SEEDED_CUT_SEGMENTS.load(AtomicOrdering::Relaxed)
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
    /// Tenant-qualified identity of an immutable front-coded dictionary slice
    /// read lazily ([`DeferredFrontCoded`]).
    FrontCodedSlice(crate::storage::file_cache::FlatDictKey),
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
    /// Immutable identity of a lazily read front-coded dictionary slice;
    /// self-authenticating like [`Self::CacheDigest`].
    FrontCodedSlice(crate::storage::file_cache::FlatDictKey),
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
            Self::FrontCodedSlice(key) => SortednessLookupKey::FrontCodedSlice(*key),
            Self::CachedFlatDict { ptr, .. } => SortednessLookupKey::CachedFlatDictPtr(*ptr),
            Self::UncachedFlatDict { ptr, .. } => SortednessLookupKey::UncachedFlatDictPtr(*ptr),
            Self::DecodedVarBinView { ptr, .. } => SortednessLookupKey::DecodedVarBinViewPtr(*ptr),
        }
    }

    /// Clones a [`SortednessOwnerGuard`] for storage in a cache slot.
    fn to_guard(&self) -> SortednessOwnerGuard {
        match self {
            Self::CacheDigest(_) | Self::FrontCodedSlice(_) => SortednessOwnerGuard::Digest,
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
            (
                Self::CacheDigest(_) | Self::FrontCodedSlice(_),
                SortednessOwnerGuard::Digest,
            ) => true,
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

/// Comparisons between cancellation polls in a primary-dictionary
/// sortedness proof.
const PROOF_CANCEL_STRIDE: usize = 1024;

mod sortedness_proof;
use sortedness_proof::SortednessProof;

/// Fixed-table slot pairing an immutable dictionary owner guard with a
/// single-flight [`SortednessProof`] cell.
struct SortednessSlot {
    /// Lookup key stored in this slot.
    key: SortednessLookupKey,
    /// Liveness guard verifying pointer-keyed entries still point to the same
    /// immutable dictionary owner.
    guard: SortednessOwnerGuard,
    /// Single-flight proof cell shared by concurrent cold workers and later
    /// warm executions so the adjacent-entry scan runs at most once per owner.
    proof: Arc<SortednessProof>,
}

/// Fixed-capacity pre-sized open-addressed metadata cache mapping immutable
/// dictionary owners to their single-flight [`SortednessProof`] cell.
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

    /// Returns the shared single-flight [`SortednessProof`] cell for
    /// immutable `owner` using open-addressed linear probing in the pre-sized
    /// slot table.
    ///
    /// Probes for an existing live matching key first; otherwise reuses the
    /// first empty or expired-`Weak` slot, or (only if the probe sequence is
    /// completely full) reclaims an idle slot ([`SortednessProof::is_idle`]):
    /// proven or failed, never one whose proof is in flight.
    fn get_or_create_cell(&self, owner: &SortednessOwnerHandle) -> Arc<SortednessProof> {
        let key = owner.lookup_key();
        let base = key.slot_index();
        let mask = IMMUTABLE_SORTEDNESS_CACHE_CAPACITY - 1;
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut first_reusable: Option<usize> = None;
        let mut first_idle: Option<usize> = None;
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
                    if slot.proof.is_idle() {
                        first_idle.get_or_insert(idx);
                    }
                }
                None => {
                    first_reusable.get_or_insert(idx);
                    break;
                }
            }
        }
        let proof = Arc::new(SortednessProof::default());
        if let Some(target) = first_reusable.or(first_idle) {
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
                crate::storage::dictionary::onpair::varbinview_bytes_at(array, index)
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
        let expanded;
        let deferred = retained_opt
            .is_none()
            .then(|| crate::vortex_scan::DeferredFrontCoded::detect(source_values, ctx))
            .flatten();
        let source_values = if let Some(dict) = deferred {
            expanded = dict.expand(ctx)?;
            &expanded
        } else {
            source_values
        };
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
        Some(
            RetainedFlatDict::CachedNullable(_)
            | RetainedFlatDict::Column(_)
            | RetainedFlatDict::UncachedNullable(_),
        ) => None,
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
    /// Reusable per-row resolved dictionary ids for dictionary-head ingestion
    /// (`NULL_DICT_ID` marks a NULL row); charged by the worker reservation.
    code_ids: Vec<u32>,
    /// Reusable `(dictionary id, selected multiplicity)` head window of
    /// entry-level dictionary heads; charged by the worker reservation.
    dict_heads: Vec<(u32, u32)>,
    /// Worker-local part cutoffs of lazily read sorted front-coded sort keys.
    part_cuts: PartCuts,
    /// Front-coded dictionary slices of the current scan batch whose every
    /// entry is referenced by a valid code of a row this batch delivers
    /// ([`Self::record_full_domain`]); charged by the worker reservation.
    full_domain: Vec<FullDomainSlice>,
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
            code_ids: Vec::new(),
            dict_heads: Vec::new(),
            part_cuts: PartCuts::Unopened,
            full_domain: Vec::new(),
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

    /// Heap bytes retained by the reusable dictionary-id, head-window, and
    /// full-domain scratch.
    fn code_ids_bytes(&self) -> usize {
        self.code_ids
            .capacity()
            .saturating_mul(size_of::<u32>())
            .saturating_add(self.dict_heads.capacity().saturating_mul(size_of::<(u32, u32)>()))
            .saturating_add(
                self.full_domain
                    .capacity()
                    .saturating_mul(size_of::<FullDomainSlice>()),
            )
    }

    /// Drops the reusable dictionary-id, head-window, and full-domain scratch.
    pub(super) fn release_code_scratch(&mut self) {
        self.code_ids = Vec::new();
        self.dict_heads = Vec::new();
        self.full_domain = Vec::new();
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
    /// string keys never pay sortedness proof comparisons. The shared proof
    /// polls the query's cancellation every [`PROOF_CANCEL_STRIDE`]
    /// comparisons; a cancelled proof reports unsorted (the conservative
    /// verdict) without publishing it.
    fn is_primary_dict_non_null_byte_sorted(&mut self, dict: &RetiringProbeDict) -> bool {
        if let Some(&cached) = dict.is_non_null_byte_sorted.get() {
            return cached;
        }
        if !matches!(dict.validity, Mask::AllTrue(_)) {
            return *dict.is_non_null_byte_sorted.get_or_init(|| false);
        }
        let cancel = self.shared.cancellation.clone();
        let prove_once = || -> DataFusionResult<bool> {
            #[cfg(test)]
            {
                SORTEDNESS_PROOF_RUNS.fetch_add(1, AtomicOrdering::Relaxed);
                self.sortedness_proof_runs += 1;
            }
            for i in 0..dict.validity.len().saturating_sub(1) {
                if i % PROOF_CANCEL_STRIDE == 0 {
                    check_cancelled(cancel.as_ref())?;
                }
                if dict.values.bytes_at(i) > dict.values.bytes_at(i + 1) {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        let proven = match &dict.sortedness_owner {
            Some(owner) => immutable_sortedness_cache()
                .get_or_create_cell(owner)
                .prove_within(cancel.as_ref(), prove_once),
            // An unowned dictionary proves on a private cell: nothing to share.
            None => SortednessProof::default().prove_within(None, prove_once),
        };
        let Ok(Some(is_sorted)) = proven else {
            return false;
        };
        let _ = dict.is_non_null_byte_sorted.set(is_sorted);
        is_sorted
    }

    /// Resolves whether lazily read front-coded dictionary `dict` is
    /// all-valid and strictly ascending in byte order, proving it at most once
    /// per immutable backing identity in the process-wide sortedness cache: one
    /// elected caller traverses outside the cell's lock, polling the query's
    /// cancellation, while concurrent misses wait on it cancellation-aware.
    /// A view is sorted when its whole backing is, so the proof covers the
    /// backing the cache key names. Decode and rolling buffers are
    /// charged to a child of the resolver's reservation before they allocate
    /// and released when the proof completes. A failed proof publishes
    /// nothing, so concurrent waiters and later calls retry it.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the pool refuses the
    /// decode, a [`DataFusionError::Execution`] if the query is cancelled, or
    /// a [`DataFusionError`] if decoding fails or an entry is corrupt.
    fn is_deferred_dict_sorted(
        &mut self,
        dict: &crate::vortex_scan::DeferredFrontCoded,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<bool> {
        let owner = SortednessOwnerHandle::FrontCodedSlice(dict.key());
        let cell = immutable_sortedness_cache().get_or_create_cell(&owner);
        let cancel = self.shared.cancellation.clone();
        let proven = cell.prove_within(cancel.as_ref(), || {
            #[cfg(test)]
            {
                SORTEDNESS_PROOF_RUNS.fetch_add(1, AtomicOrdering::Relaxed);
                self.sortedness_proof_runs += 1;
            }
            dict.is_strictly_sorted(ctx, &self.str_slots, cancel.as_ref())
        })?;
        proven.ok_or_else(|| DataFusionError::Execution("query cancelled".to_owned()))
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

/// Resolved dictionary id marking a NULL row in decoded id scratch.
const NULL_DICT_ID: u32 = u32::MAX;

/// Decodes `codes[offset..offset + len]` once into `ids`, applying code
/// validity and the optional compacted `remap`, so per-row ingestion compares
/// integers instead of re-reading packed codes row by row.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when a code or resolved id falls
/// outside the dictionary, or a [`DataFusionError`] if unpacking fails.
fn decode_dict_ids(
    code_col: (&DictCodes, &Mask, usize, usize),
    dict: (Option<&[u32]>, usize),
    ctx: &mut ExecutionCtx,
    ids: &mut Vec<u32>,
) -> DataFusionResult<()> {
    let (codes, codes_validity, offset, len) = code_col;
    let (remap, dict_len) = dict;
    ids.clear();
    ids.reserve_exact(len);
    ids.resize(len, NULL_DICT_ID);
    let all_valid = matches!(codes_validity, Mask::AllTrue(_));
    let mut out_of_range = None;
    crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
        if !all_valid && !codes_validity.value(offset + r) {
            return;
        }
        let id = match remap.map(|map| map.get(code)) {
            None => code,
            Some(Some(&cid)) if cid == COMPACT_NULL_ID => return,
            Some(Some(&cid)) => cid as usize,
            Some(None) => {
                out_of_range = Some(code);
                return;
            }
        };
        match u32::try_from(id) {
            Ok(id32) if id < dict_len => ids[r] = id32,
            _ => out_of_range = Some(id),
        }
    })?;
    match out_of_range {
        Some(code) => Err(DataFusionError::Execution(format!(
            "dictionary code {code} out of range for {dict_len}-entry dictionary"
        ))),
        None => Ok(()),
    }
}

/// Returns the length of the direct slot table [`push_head_table`] builds for
/// head window `heads` (sorted by id): `0` when the window is empty or a
/// contiguous id range, else one entry per id from its first to its last head.
fn head_table_len(heads: &[(u32, u32)]) -> usize {
    match (heads.first(), heads.last()) {
        (Some(&(first, _)), Some(&(last, _))) if (last - first) as usize + 1 != heads.len() => {
            (last - first) as usize + 1
        }
        _ => 0,
    }
}

/// Appends to `table` the [`head_table_len`] entries of head window `heads`
/// (sorted by id): `slot + 1` at each head's offset from the first head and
/// `0` at every other id, so membership is one indexed read per row. The
/// caller charges the table's capacity before calling; it is reserved exactly.
fn push_head_table(heads: &[(u32, u32)], table: &mut Vec<u32>) {
    let len = head_table_len(heads);
    let Some(&(first, _)) = heads.first().filter(|_| len > 0) else {
        return;
    };
    let start = table.len();
    table.reserve_exact(len);
    table.resize(start + len, 0);
    for ((id, _), slot) in heads.iter().zip(1_u32..) {
        table[start + (id - first) as usize] = slot;
    }
}

/// Returns the slot of dictionary id `id` in head window `heads` (sorted by
/// id): its offset from the first head when the window is a contiguous id
/// range (`table` empty), else the entry of its [`push_head_table`] `table`.
#[inline]
fn head_slot(heads: &[(u32, u32)], table: &[u32], id: usize) -> Option<usize> {
    let (&(first, _), &(last, _)) = (heads.first()?, heads.last()?);
    let id = u32::try_from(id).ok()?;
    if id < first || id > last {
        return None;
    }
    let offset = (id - first) as usize;
    if table.is_empty() {
        return Some(offset);
    }
    table.get(offset)?.checked_sub(1).map(|slot| slot as usize)
}

/// Counts the selected rows of `codes[offset..offset + len]` holding each
/// entry of head window `heads` (sorted by id, counts zeroed), applying code
/// validity and the optional compacted `remap`. Each row finds its head
/// through one indexed read of the window's direct slot `table`
/// ([`push_head_table`]), never a search. No other entry is counted: a
/// row with a NULL code or a NULL dictionary value (`classify.0`) adds to the
/// NULL count, and any other row only asks `classify.1` whether it still
/// competes beyond the window.
///
/// Returns the selected NULL rows and whether a competing row lies beyond
/// `heads` ([`DictHeadCount`]).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when a code or resolved id falls
/// outside the dictionary, or a [`DataFusionError`] if unpacking fails.
fn count_dict_heads(
    code_col: (&DictCodes, &Mask, usize, usize),
    dict: (Option<&[u32]>, usize),
    selected: Option<&[bool]>,
    ctx: &mut ExecutionCtx,
    heads: &mut [(u32, u32)],
    table: &[u32],
    classify: (impl Fn(usize) -> bool, impl Fn(usize) -> bool),
) -> DataFusionResult<DictHeadCount> {
    let (codes, codes_validity, offset, len) = code_col;
    let (remap, dict_len) = dict;
    let (null_entry, spills) = classify;
    let all_valid = matches!(codes_validity, Mask::AllTrue(_));
    let (mut nulls, mut spilled) = (0_usize, false);
    let mut out_of_range = None;
    #[cfg(test)]
    let mut visits = 0_usize;
    crate::vortex_scan::vector::visit_dict_codes(codes, offset, len, ctx, |r, code| {
        #[cfg(test)]
        {
            visits += 1;
        }
        if selected.is_some_and(|sel| !sel[r]) {
            return;
        }
        if !all_valid && !codes_validity.value(offset + r) {
            nulls += 1;
            return;
        }
        let id = match remap.map(|map| map.get(code)) {
            None => code,
            Some(Some(&cid)) if cid == COMPACT_NULL_ID => {
                nulls += 1;
                return;
            }
            Some(Some(&cid)) => cid as usize,
            Some(None) => {
                out_of_range = Some(code);
                return;
            }
        };
        if id >= dict_len {
            out_of_range = Some(id);
        } else if let Some(slot) = head_slot(heads, table, id) {
            heads[slot].1 = heads[slot].1.saturating_add(1);
        } else if null_entry(id) {
            nulls += 1;
        } else {
            spilled = spilled || spills(id);
        }
    })?;
    match out_of_range {
        Some(code) => Err(DataFusionError::Execution(format!(
            "dictionary code {code} out of range for {dict_len}-entry dictionary"
        ))),
        None => Ok(DictHeadCount {
            nulls,
            spilled,
            #[cfg(test)]
            visits,
        }),
    }
}

/// Outcome of [`count_dict_heads`] over one head window.
struct DictHeadCount {
    /// Selected NULL rows (NULL codes or NULL dictionary values).
    nulls: usize,
    /// Whether a competing row lies beyond the head window.
    spilled: bool,
    /// Codes read while counting.
    #[cfg(test)]
    visits: usize,
}

/// Per-code admission verdicts for one dictionary-encoded primary segment.
enum CodeVerdicts<'c> {
    /// Byte-sorted dictionary: O(1) integer cutoff recomputed only when the
    /// full heap's worst primary key moves (`None` until first needed).
    Sorted(Option<OrderedCodeCutoff>),
    /// Unordered dictionary: worker-local threshold verdicts for table `entry`.
    Cached(&'c mut DictThresholdVerdictCache, usize),
}

impl CodeVerdicts<'_> {
    /// Classifies non-null dictionary id `id` against the full heap's worst
    /// primary key, reading dictionary bytes only for codes not yet judged.
    fn judge(
        &mut self,
        id: usize,
        worst: &SortVal,
        dict_bytes: &RetiringProbeDict,
        opts: SortOptions,
    ) -> Ordering {
        match self {
            Self::Sorted(cutoff) => cutoff
                .get_or_insert_with(|| dict_bytes.ordered_code_cutoff(worst, opts))
                .classify(id),
            Self::Cached(cache, entry) => {
                if cache.is_rejected(*entry, id) {
                    cache.cache_rejections += 1;
                    return Ordering::Greater;
                }
                let ord =
                    cmp_opt_against_sort_val(dict_bytes.bytes_opt(id), worst, opts, |x, o| match o {
                        SortVal::Bytes(y) => x.cmp(y.as_slice()),
                        _ => Ordering::Equal,
                    });
                if ord == Ordering::Greater {
                    cache.reject(*entry, id);
                }
                ord
            }
        }
    }

    /// Whether non-null dictionary id `id` is already proven strictly worse
    /// than the full heap's worst primary key (only cached verdicts remember).
    fn rejects(&self, id: usize) -> bool {
        match self {
            Self::Sorted(_) => false,
            Self::Cached(cache, entry) => cache.is_rejected(*entry, id),
        }
    }

    /// Drops verdicts made against a worst primary key that has since moved.
    fn bound_moved(&mut self) {
        match self {
            Self::Sorted(cutoff) => *cutoff = None,
            Self::Cached(cache, _) => cache.bound_changed(),
        }
    }
}

impl Phase1SegmentIngestor<'_> {
    /// Dictionary-head ingestion for a dictionary-encoded string/binary
    /// primary key: the single owner of dictionary primary-key ingestion.
    /// Sortedness is proven per dictionary; nothing is assumed across files or
    /// parts.
    ///
    /// When every output column is the single sort key (rows with equal keys
    /// are indistinguishable), it ranks entries before rows (see
    /// [`Self::ingest_dict_head_entries`]): an unordered dictionary only when
    /// it is no longer than the segment, since ranking it judges every entry.
    /// Otherwise, and for the rows a head window cannot cover, it decodes the
    /// codes once, rejects rows whose code cannot beat the full heap's worst
    /// key by integer verdict alone, and admits each surviving row.
    ///
    /// A key-only segment whose entries still compete after ranking is
    /// suspended rather than counted ([`DeferredDictHeads`]); suspended
    /// segments the heap's boundary displaces are pruned first.
    ///
    /// Returns `Ok(false)` when the primary column is not dictionary-encoded or
    /// an unordered dictionary's verdict table cannot be admitted.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, dictionary decode
    /// failure, out-of-range codes, tie-break read failure, or memory
    /// reservation failure.
    fn try_ingest_dict_string_heads(&mut self, rows: SegmentRows<'_>) -> DataFusionResult<bool> {
        let primary_narrow = self.spec.sort_narrow_indices[0];
        if !is_str_or_bin_sort_type(&self.spec.narrow_types[primary_narrow]) {
            return Ok(false);
        }
        self.prune_deferred_dict_heads();
        self.ingest_dict_key(rows, &rows.seg.columns[primary_narrow], true)
    }

    /// Ingests dictionary key `column` of `rows` for
    /// [`Self::try_ingest_dict_string_heads`]; `suspend` lets an entry-level
    /// segment be suspended after ranking, its retained bytes charged while
    /// it ranks. A suspension the pool refuses reads nothing and changes no
    /// state, so the store drains and the segment is counted directly.
    ///
    /// Returns `Ok(false)` as [`Self::try_ingest_dict_string_heads`] does.
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_ingest_dict_string_heads`].
    fn ingest_dict_key(
        &mut self,
        rows: SegmentRows<'_>,
        column: &VortexColumn,
        suspend: bool,
    ) -> DataFusionResult<bool> {
        let VortexColumn::Dict {
            codes,
            codes_validity,
            values,
            compacted,
            offset,
            ..
        } = column
        else {
            return Ok(false);
        };
        if compacted.is_none()
            && self.ingest_deferred_front_coded(rows, (codes, codes_validity, *offset), values, None)?
        {
            return Ok(true);
        }
        let (dict_src, remap) = match compacted {
            Some(comp) => (&comp.unique_values, Some(comp.remap.as_slice())),
            None => (values, None),
        };
        let dict_len = dict_src.len();
        if u32::try_from(dict_len).is_err() {
            return Ok(false);
        }
        let dict_bytes = self.resolver.get_str_dict_shared(dict_src, self.ctx)?;
        let mut cache = None;
        if !self
            .resolver
            .is_primary_dict_non_null_byte_sorted(&dict_bytes)
        {
            let Some(mut taken) = self.resolver.verdicts.take() else {
                return Ok(false);
            };
            let Ok(entry) = taken.entry_index(dict_src) else {
                self.resolver.verdicts = Some(taken);
                return Ok(false);
            };
            cache = Some((taken, entry));
        }
        let entry_level = self.spec.direct_emit_map.is_some()
            && self.spec.sort_options.len() == 1
            && (cache.is_none() || dict_len <= rows.seg.len);
        let pass = match (entry_level, suspend) {
            (false, _) => DictHeadsPass::Rows,
            (true, false) => DictHeadsPass::Entries,
            (true, true) => DictHeadsPass::Suspend,
        };
        let table_bound = if cache.is_some() { dict_len } else { 0 };
        let resume = DeferredDictHeads::resume_bytes(rows, self.spec.heap_limit(), table_bound);
        let retained = match pass {
            DictHeadsPass::Suspend => self.deferred.suspension_bytes(column, rows, resume),
            DictHeadsPass::Rows | DictHeadsPass::Entries => 0,
        };
        let mut heads = std::mem::take(&mut self.resolver.dict_heads);
        let mut ids = std::mem::take(&mut self.resolver.code_ids);
        let code_col = ((codes, codes_validity, *offset, rows.seg.len), remap);
        let mut verdicts = match &mut cache {
            Some((taken, entry)) => CodeVerdicts::Cached(taken, *entry),
            None => CodeVerdicts::Sorted(None),
        };
        let outcome = self.ingest_dict_heads(
            rows.with_extra_scratch(rows.extra_scratch_bytes.saturating_add(retained)),
            &dict_bytes,
            code_col,
            pass,
            (&mut heads, &mut ids),
            &mut verdicts,
        );
        self.resolver.dict_heads = heads;
        self.resolver.code_ids = ids;
        if let Some((taken, _)) = cache {
            self.resolver.verdicts = Some(taken);
        }
        let suspended = match outcome {
            Ok(Some(best)) => self.suspend_dict_heads(rows, column, (best, resume)),
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        match suspended {
            Err(DataFusionError::ResourcesExhausted(_)) if pass == DictHeadsPass::Suspend => {
                self.drain_deferred_dict_heads(rows.extra_scratch_bytes)?;
                self.ingest_dict_key(rows, column, false)
            }
            other => other.map(|()| true),
        }
    }

    /// Lazy Top-K over a front-coded dictionary the scan left unexpanded
    /// ([`DeferredFrontCoded`](crate::vortex_scan::DeferredFrontCoded))
    /// for a key-only single-key plan, once the dictionary is proven strictly
    /// sorted ([`SpanProbeDictResolver::is_deferred_dict_sorted`]). One pass
    /// over the selected rows' codes keeps the `heap_limit` best codes with
    /// multiplicity (equal codes are equal keys, so only strict losers are
    /// dropped) and counts NULL rows; only the surviving distinct codes are
    /// rendered, through their restart blocks, and admitted best first until
    /// one cannot strictly beat the full heap's worst key. Keys compare by
    /// actual bytes in the heap, across dictionaries; OFFSET applies at emit.
    /// Before that pass, the worker's [`PartCutTable`] rejects rows of this
    /// dictionary slice ranked strictly past the `LIMIT + OFFSET` best codes
    /// this worker already took from it, across segments. When the scan
    /// proved every code of the slice stands for a delivered row
    /// ([`SpanProbeDictResolver::record_full_domain`]), no row selection drops
    /// rows, and the slice holds more than `LIMIT + OFFSET` codes (with
    /// `lane`, `LIMIT + OFFSET` eligible codes), the cut is seeded at the
    /// `LIMIT + OFFSET`-th best such code before any row is read.
    ///
    /// `lane`, when present, is a lifted filter's per-entry verdict on these
    /// values: the same pass rejects rows whose entry's verdict is `0` and
    /// NULL rows (the filter is never `TRUE` for NULL), so eligibility and head
    /// selection share one traversal.
    ///
    /// Returns `Ok(false)`, leaving the segment to the expanding path, when the
    /// plan is not key-only single-key, the values are not deferred, the
    /// dictionary is not strictly sorted, or `lane` does not cover exactly the
    /// dictionary's entries.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on an out-of-range code, a decode or
    /// unpacking failure, or a memory reservation failure.
    ///
    /// # Panics
    ///
    /// Does not panic: the single sort key is checked before it is read, and
    /// `lane` is read only at codes already checked below the dictionary
    /// length, which `lane` matches exactly.
    fn ingest_deferred_front_coded(
        &mut self,
        rows: SegmentRows<'_>,
        code_col: (&DictCodes, &Mask, usize),
        values: &VortexArrayRef,
        lane: Option<&VerdictLane>,
    ) -> DataFusionResult<bool> {
        if self.spec.direct_emit_map.is_none() || self.spec.sort_options.len() != 1 {
            return Ok(false);
        }
        let Some(dict) = crate::vortex_scan::DeferredFrontCoded::detect(values, self.ctx)
            .filter(|dict| lane.is_none_or(|lane| lane.ncodes == dict.len()))
        else {
            return Ok(false);
        };
        if !self.resolver.is_deferred_dict_sorted(&dict, self.ctx)? {
            return Ok(false);
        }
        let opts = self.spec.sort_options[0];
        let limit = self.spec.heap_limit();
        let scratch = limit.saturating_mul(
            2 * size_of::<u32>() + size_of::<(u32, u32)>() + size_of::<SortVal>(),
        );
        let rows = rows.with_extra_scratch(rows.extra_scratch_bytes.saturating_add(scratch));
        self.tracked.sync(self.live_heap_bytes(rows.extra_scratch_bytes))?;
        // Descending ranks invert codes so one max-heap keeps the best codes.
        let rank = |code: u32| if opts.descending { u32::MAX - code } else { code };
        let (codes, validity, offset) = code_col;
        let (all_valid, dict_len) = (validity.all_true(), dict.len());
        let mut best = BinaryHeap::with_capacity(limit.saturating_add(1));
        let (mut nulls, mut out_of_range) = (0_usize, None);
        let resolver = &mut *self.resolver;
        let n = self.spec.fetch.saturating_add(self.spec.skip);
        // A view renumbers its backing's codes: no seed, no shared cut.
        let shared_cut = !dict.is_view();
        let lane_bits = lane.map(VerdictLane::bits);
        let seed_rows = match lane_bits {
            _ if !shared_cut || rows.selected.is_some() => SeedRows::Filtered,
            Some(bits) => SeedRows::Eligible(bits),
            None => SeedRows::All,
        };
        let seed = resolver.cut_seed(&dict.key(), (dict_len, n), opts.descending, seed_rows);
        let mut cut = shared_cut
            .then(|| resolver.part_cuts.get_or_open(self.spec.fetch, self.spec.skip, || resolver.str_slots.new_empty()))
            .flatten()
            .map(|table| (table.part_for(dict.key()), table));
        let mut local_cut = cut.as_ref().map_or(seed, |(p, t)| t.current_cut(*p).min(seed));
        crate::vortex_scan::vector::visit_dict_codes(codes, offset, rows.seg.len, self.ctx, |r, code| {
            if !rows.is_selected(r) {
                return;
            }
            if !all_valid && !validity.value(offset + r) {
                // The lane's filter is never `TRUE` for NULL.
                nulls += usize::from(lane.is_none());
                return;
            }
            let Some(code) = u32::try_from(code).ok().filter(|&c| (c as usize) < dict_len) else {
                out_of_range = Some(code);
                return;
            };
            let r = rank(code);
            if u64::from(r) > local_cut { return; }
            // In bounds: `code < dict_len == lane.ncodes`, checked above.
            if lane_bits.is_some_and(|bits| {
                #[cfg(test)]
                DEFERRED_LANE_ACCESSES.fetch_add(1, AtomicOrdering::Relaxed);
                !bits.is_selected(code as usize)
            }) {
                return;
            }
            admit_deferred_rank(cut.as_mut(), seed, &mut best, limit, r, &mut local_cut);
        })?;
        if let Some(code) = out_of_range {
            return Err(DataFusionError::Execution(format!(
                "dictionary code {code} out of range for {dict_len}-entry dictionary"
            )));
        }
        let mut heads: Vec<(u32, u32)> = Vec::with_capacity(best.len());
        for code in best.into_sorted_vec().into_iter().map(rank) {
            match heads.last_mut() {
                Some((head, count)) if *head == code => *count += 1,
                _ => heads.push((code, 1)),
            }
        }
        self.admit_deferred_heads(rows, &dict, &heads, nulls)?;
        Ok(true)
    }

    /// Renders the distinct best codes `heads` (`(code, multiplicity)`, best
    /// first) of sorted dictionary `dict` through their restart blocks,
    /// charging each key before it is copied, then admits them best first
    /// until one cannot strictly beat the full heap's worst key, with the
    /// `nulls` NULL rows placed by the sort's NULL ordering.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if decoding fails, the dictionary yields
    /// a NULL entry, or a memory reservation fails.
    ///
    /// # Panics
    ///
    /// Panics if the spec has no sort key. It never happens: the only
    /// caller, [`Self::ingest_deferred_front_coded`], runs it only for a
    /// single-key plan.
    fn admit_deferred_heads(
        &mut self,
        rows: SegmentRows<'_>,
        dict: &crate::vortex_scan::DeferredFrontCoded,
        heads: &[(u32, u32)],
        nulls: usize,
    ) -> DataFusionResult<()> {
        let opts = self.spec.sort_options[0];
        let mut ascending: Vec<u32> = heads.iter().map(|&(code, _)| code).collect();
        if opts.descending {
            ascending.reverse();
        }
        let live = self.live_heap_bytes(rows.extra_scratch_bytes);
        let (tracked, mut key_bytes) = (&mut *self.tracked, 0_usize);
        let mut keys = Vec::with_capacity(ascending.len());
        let decode = self.resolver.str_slots.new_empty();
        dict.visit_codes(&ascending, self.ctx, &decode, |_, entry| {
            let bytes = entry.ok_or_else(|| {
                DataFusionError::Internal("sorted front-coded dictionary holds a NULL".to_owned())
            })?;
            key_bytes = key_bytes.saturating_add(bytes.len());
            tracked.sync(live.saturating_add(key_bytes))?;
            keys.push(SortVal::Bytes(bytes.to_vec()));
            Ok(())
        })?;
        if opts.descending {
            keys.reverse();
        }
        let rows = rows.with_extra_scratch(rows.extra_scratch_bytes.saturating_add(key_bytes));
        if opts.nulls_first {
            self.admit_key_copies(rows, (u64::MAX, &SortVal::Null), nulls)?;
        }
        for (&(code, count), key) in heads.iter().zip(&keys) {
            if !self.admit_key_copies(rows, (u64::from(code), key), count as usize)? {
                break;
            }
        }
        if !opts.nulls_first {
            self.admit_key_copies(rows, (u64::MAX, &SortVal::Null), nulls)?;
        }
        Ok(())
    }

    /// Admits up to `count` copies (at most the heap limit) of key-only
    /// candidate `key` with tie-break row index `entry.0` while each copy
    /// strictly beats a full heap's worst key, charging each copy's bytes
    /// before it is allocated.
    ///
    /// Returns `false` when the first copy cannot enter a full heap.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving the copied key bytes fails.
    fn admit_key_copies(
        &mut self,
        rows: SegmentRows<'_>,
        entry: (u64, &SortVal),
        count: usize,
    ) -> DataFusionResult<bool> {
        let (row_idx, key) = entry;
        let (limit, opts) = (self.spec.heap_limit(), self.spec.sort_options[0]);
        let bytes = match key {
            SortVal::Bytes(b) => Some(b.as_slice()),
            _ => None,
        };
        for copy in 0..count.min(limit) {
            if self.heap.len() >= limit
                && let Some(worst) = self.heap.peek()
                && cmp_opt_against_sort_val(bytes, &worst.keys[0], opts, |x, o| match o {
                    SortVal::Bytes(y) => x.cmp(y.as_slice()),
                    _ => Ordering::Equal,
                }) != Ordering::Less
            {
                return Ok(copy > 0);
            }
            let live = self.live_heap_bytes(rows.extra_scratch_bytes);
            self.tracked.sync(live.saturating_add(bytes.map_or(0, <[u8]>::len)))?;
            self.admit_candidate_row(rows, 0, row_idx, Some(key.clone()))?;
        }
        Ok(true)
    }

    /// Runs one dictionary-head segment of [`Self::ingest_dict_key`] over the
    /// taken `scratch` head window and id buffer: entry-level heads first
    /// unless `pass` is [`DictHeadsPass::Rows`], then the row loop over
    /// decoded ids for every row the heads did not cover. Both taken buffers
    /// stay charged ([`Self::charge_dict_scratch`]) while either path runs.
    ///
    /// Returns the segment's best ranked key when [`DictHeadsPass::Suspend`]
    /// suspended it before any code was read.
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_ingest_dict_string_heads`].
    fn ingest_dict_heads(
        &mut self,
        rows: SegmentRows<'_>,
        dict_bytes: &RetiringProbeDict,
        code_col: ((&DictCodes, &Mask, usize, usize), Option<&[u32]>),
        pass: DictHeadsPass,
        scratch_bufs: (&mut Vec<(u32, u32)>, &mut Vec<u32>),
        verdicts: &mut CodeVerdicts<'_>,
    ) -> DataFusionResult<Option<SortVal>> {
        let (heads, ids) = scratch_bufs;
        let entry_level = pass != DictHeadsPass::Rows;
        if entry_level {
            #[cfg(test)]
            DictHeadWork::add(&self.spec.head_work.entry_segments, 1);
            let suspend = pass == DictHeadsPass::Suspend;
            match self.ingest_dict_head_entries(rows, dict_bytes, code_col, (heads, ids), verdicts, suspend)? {
                EntryHeads::Complete => return Ok(None),
                EntryHeads::Suspended(best) => return Ok(Some(best)),
                EntryHeads::Fallback => {}
            }
            #[cfg(test)]
            DictHeadWork::add(&self.spec.head_work.row_fallbacks, 1);
        }
        let len = rows.seg.len;
        let table_len = if entry_level { head_table_len(heads) } else { 0 };
        let id_rows = self.charge_dict_scratch(
            rows,
            heads.capacity(),
            ids.capacity().max(len.saturating_add(table_len)),
        )?;
        ids.clear();
        ids.reserve_exact(len.saturating_add(table_len));
        let dict_len = dict_bytes.validity.len();
        decode_dict_ids(code_col.0, (code_col.1, dict_len), self.ctx, ids)?;
        if entry_level {
            #[cfg(test)]
            DictHeadWork::add(&self.spec.head_work.fallback_visits, len);
            push_head_table(heads, ids);
        }
        let (row_ids, table) = ids.split_at(len);
        let covered = entry_level.then_some(heads.as_slice());
        self.ingest_dict_head_rows(id_rows, dict_bytes, row_ids, covered, table, verdicts)?;
        Ok(None)
    }

    /// Charges the worker's live bytes plus BOTH taken dictionary scratch
    /// buffers at `head_slots` head-window and `id_slots` id capacity, so
    /// neither allocation escapes the reservation while it is out of the
    /// resolver. Returns `rows` with that scratch added to its live extra
    /// scratch for every later admission charge.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the reservation
    /// cannot grow.
    fn charge_dict_scratch<'r>(
        &mut self,
        rows: SegmentRows<'r>,
        head_slots: usize,
        id_slots: usize,
    ) -> DataFusionResult<SegmentRows<'r>> {
        let scratch = head_slots
            .saturating_mul(size_of::<(u32, u32)>())
            .saturating_add(id_slots.saturating_mul(size_of::<u32>()));
        let extra = rows.extra_scratch_bytes.saturating_add(scratch);
        self.tracked.sync(self.live_heap_bytes(extra))?;
        Ok(rows.with_extra_scratch(extra))
    }

    /// Returns the full heap's worst primary key: the boundary a row must
    /// strictly beat to enter, or `None` while the heap still has room.
    fn full_heap_worst_primary(&self) -> Option<&SortVal> {
        (self.heap.len() >= self.spec.heap_limit())
            .then(|| self.heap.peek())
            .flatten()
            .map(|w| &w.keys[0])
    }

    /// Ranks dictionary entries before any row is read: fills `heads`, sorted
    /// by id with zeroed counts, with up to `heap_limit` non-null entries that
    /// rank first under the primary order and strictly beat a full heap's
    /// worst key. A byte-sorted dictionary takes that window from its integer
    /// cutoff without reading bytes; an unordered dictionary keeps a bounded
    /// best-entries selection, judging each entry once through its cached
    /// verdicts.
    ///
    /// Returns the eligible id range and whether eligible entries were left
    /// outside the window.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation.
    fn rank_dict_heads(
        &self,
        dict_bytes: &RetiringProbeDict,
        heads: &mut Vec<(u32, u32)>,
        verdicts: &mut CodeVerdicts<'_>,
    ) -> DataFusionResult<(std::ops::Range<usize>, bool)> {
        let opts = self.spec.sort_options[0];
        let window = self.spec.heap_limit().max(1);
        let dict_len = dict_bytes.validity.len();
        let worst = self.full_heap_worst_primary();
        heads.clear();
        heads.reserve_exact(window.saturating_mul(2));
        if matches!(verdicts, CodeVerdicts::Sorted(_)) {
            let eligible = worst
                .map_or(OrderedCodeCutoff::AcceptAll, |w| {
                    dict_bytes.ordered_code_cutoff(w, opts)
                })
                .better_codes(dict_len);
            let ranked = if opts.descending {
                eligible.end.saturating_sub(window).max(eligible.start)..eligible.end
            } else {
                eligible.start..eligible.end.min(eligible.start.saturating_add(window))
            };
            let truncated = ranked.len() < eligible.len();
            heads.extend(ranked.filter_map(|id| Some((u32::try_from(id).ok()?, 0))));
            return Ok((eligible, truncated));
        }
        let rank = |a: &(u32, u32), b: &(u32, u32)| {
            let ord = dict_bytes
                .values
                .bytes_at(a.0 as usize)
                .cmp(dict_bytes.values.bytes_at(b.0 as usize));
            if opts.descending { ord.reverse() } else { ord }
        };
        let mut truncated = false;
        for (id, id32) in (0..dict_len).zip(0_u32..) {
            if (id & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            if !dict_bytes.validity.value(id)
                || worst.is_some_and(|w| verdicts.judge(id, w, dict_bytes, opts) != Ordering::Less)
            {
                continue;
            }
            if heads.len() == window.saturating_mul(2) {
                heads.select_nth_unstable_by(window - 1, rank);
                heads.truncate(window);
                truncated = true;
            }
            heads.push((id32, 0));
        }
        if heads.len() > window {
            heads.select_nth_unstable_by(window - 1, rank);
            heads.truncate(window);
            truncated = true;
        }
        heads.sort_unstable_by_key(|&(id, _)| id);
        Ok((0..dict_len, truncated))
    }

    /// Entry-level head selection of [`Self::try_ingest_dict_string_heads`]:
    /// ranks entries first ([`Self::rank_dict_heads`]), counts only the head
    /// window's selected multiplicities in one pass over the codes, then
    /// expands each head into that many candidates best entry first. NULL
    /// rows (NULL codes or NULL dictionary values) form one entry ranked first
    /// or last by `nulls_first`. Losing entries are never counted or expanded.
    ///
    /// No competing entry leaves the segment without a single code visit
    /// when its rows are proven non-NULL (all-valid codes and dictionary
    /// values, no compacted remap) or a full heap's boundary no NULL can
    /// strictly beat. Otherwise each row
    /// finds its head through the window's direct slot table, built in the
    /// taken `ids` buffer.
    ///
    /// When `suspend`, a segment that still competes after ranking returns
    /// [`EntryHeads::Suspended`] with its best key before any code is read.
    ///
    /// Returns [`EntryHeads::Fallback`] when the window cannot prove it holds
    /// the segment's first `heap_limit` rows: heads without selected rows left
    /// it short while a competing row lies beyond it. `heads` is then sorted
    /// by id and admitted, so the row fallback skips its entries and NULL
    /// rows.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] on cancellation, out-of-range codes,
    /// unpacking failure, or memory reservation failure.
    fn ingest_dict_head_entries(
        &mut self,
        rows: SegmentRows<'_>,
        dict_bytes: &RetiringProbeDict,
        code_col: ((&DictCodes, &Mask, usize, usize), Option<&[u32]>),
        scratch_bufs: (&mut Vec<(u32, u32)>, &mut Vec<u32>),
        verdicts: &mut CodeVerdicts<'_>,
        suspend: bool,
    ) -> DataFusionResult<EntryHeads> {
        let (heads, table) = scratch_bufs;
        let opts = self.spec.sort_options[0];
        let sorted = matches!(verdicts, CodeVerdicts::Sorted(_));
        let window_slots = self.spec.heap_limit().max(1).saturating_mul(2);
        self.charge_dict_scratch(rows, heads.capacity().max(window_slots), table.capacity())?;
        let (eligible, truncated) = self.rank_dict_heads(dict_bytes, heads, verdicts)?;
        let dict_len = dict_bytes.validity.len();
        #[cfg(test)]
        DictHeadWork::add(&self.spec.head_work.domain_entries, dict_len);
        let dict_nulls = !dict_bytes.validity.all_true();
        let may_null = dict_nulls || !code_col.0.1.all_true() || code_col.1.is_some();
        if heads.is_empty()
            && (!may_null
                || self.full_heap_worst_primary().is_some_and(|worst| {
                    cmp_opt_against_sort_val(None::<&[u8]>, worst, opts, |_, _| Ordering::Equal)
                        != Ordering::Less
                }))
        {
            return Ok(EntryHeads::Complete);
        }
        if suspend {
            let rows = self.charge_dict_scratch(rows, heads.capacity(), table.capacity())?;
            let best = self.best_dict_head(rows, heads, dict_bytes, (sorted, may_null))?;
            return Ok(EntryHeads::Suspended(best));
        }
        let table_len = head_table_len(heads);
        let rows = self.charge_dict_scratch(rows, heads.capacity(), table.capacity().max(table_len))?;
        table.clear();
        push_head_table(heads, table);
        let judged = &*verdicts;
        let count = count_dict_heads(
            code_col.0,
            (code_col.1, dict_len),
            rows.selected,
            self.ctx,
            heads,
            table,
            (
                |id| dict_nulls && !dict_bytes.validity.value(id),
                |id| truncated && eligible.contains(&id) && !judged.rejects(id),
            ),
        )?;
        #[cfg(test)]
        {
            DictHeadWork::add(&self.spec.head_work.counted_entries, heads.len());
            DictHeadWork::add(&self.spec.head_work.code_visits, count.visits);
        }
        let DictHeadCount { nulls, spilled, .. } = count;
        let leading_nulls = if opts.nulls_first { nulls } else { 0 };
        let covered = heads.iter().map(|&(_, n)| n as usize).sum::<usize>() + leading_nulls;
        let mut complete = !spilled || covered >= self.spec.heap_limit();
        let by_value = |a: &(u32, u32), b: &(u32, u32)| {
            let bytes = |h: &(u32, u32)| dict_bytes.values.bytes_at(h.0 as usize);
            bytes(a).cmp(bytes(b))
        };
        if !sorted {
            heads.sort_unstable_by(by_value);
        }
        if opts.nulls_first {
            self.admit_dict_entry(rows, dict_bytes, None, nulls, verdicts)?;
        }
        for step in 0..heads.len() {
            if (step & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            let slot = if opts.descending { heads.len() - 1 - step } else { step };
            let (id, count) = heads[slot];
            if count == 0 {
                continue;
            }
            let id = Some(id as usize);
            if !self.admit_dict_entry(rows, dict_bytes, id, count as usize, verdicts)? {
                #[cfg(test)]
                if sorted {
                    self.resolver.sorted_cutoff_rejections += 1;
                }
                // Every later head and every row beyond the window ranks no better.
                complete = true;
                break;
            }
        }
        if !opts.nulls_first {
            self.admit_dict_entry(rows, dict_bytes, None, nulls, verdicts)?;
        }
        if complete {
            return Ok(EntryHeads::Complete);
        }
        if !sorted {
            heads.sort_unstable_by_key(|&(id, _)| id);
        }
        Ok(EntryHeads::Fallback)
    }

    /// Admits up to `count` copies (at most the heap limit) of dictionary
    /// entry `id` (`None` = NULL) while each copy strictly beats a full heap's
    /// worst key. Equal keys are skipped: with key-only output they are
    /// indistinguishable from the entries already held.
    ///
    /// Returns `false` when the first copy cannot enter a full heap.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if reserving the copied key bytes fails.
    fn admit_dict_entry(
        &mut self,
        rows: SegmentRows<'_>,
        dict_bytes: &RetiringProbeDict,
        id: Option<usize>,
        count: usize,
        verdicts: &mut CodeVerdicts<'_>,
    ) -> DataFusionResult<bool> {
        let heap_limit = self.spec.heap_limit();
        let opts = self.spec.sort_options[0];
        let bytes = id.and_then(|i| dict_bytes.bytes_opt(i));
        let row_idx = id.map_or(u64::MAX, |i| u64::try_from(i).unwrap_or(u64::MAX));
        for copy in 0..count.min(heap_limit) {
            if self.heap.len() >= heap_limit
                && let Some(worst) = self.heap.peek()
            {
                let ord = match id {
                    Some(i) => verdicts.judge(i, &worst.keys[0], dict_bytes, opts),
                    None => cmp_opt_against_sort_val(
                        None::<&[u8]>,
                        &worst.keys[0],
                        opts,
                        |_, _| Ordering::Equal,
                    ),
                };
                if ord != Ordering::Less {
                    return Ok(copy > 0);
                }
            }
            let key = match bytes {
                Some(b) => {
                    let live = self.live_heap_bytes(rows.extra_scratch_bytes);
                    self.tracked.sync(live.saturating_add(b.len()))?;
                    SortVal::Bytes(b.to_vec())
                }
                None => SortVal::Null,
            };
            let evicted = self.admit_candidate_row(rows, 0, row_idx, Some(key))?;
            if let Some(old_worst) = evicted
                && self
                    .heap
                    .peek()
                    .is_some_and(|w| w.keys[0] != old_worst.keys[0])
            {
                verdicts.bound_moved();
            }
        }
        Ok(true)
    }

    /// Row loop of [`Self::try_ingest_dict_string_heads`] over decoded
    /// `ids`, skipping NULL rows and rows of the `covered` head window (with
    /// its [`push_head_table`] slot `table`) that entry-level heads already
    /// admitted.
    ///
    /// # Errors
    ///
    /// Same as [`Self::try_ingest_dict_string_heads`].
    fn ingest_dict_head_rows(
        &mut self,
        rows: SegmentRows<'_>,
        dict_bytes: &RetiringProbeDict,
        ids: &[u32],
        covered: Option<&[(u32, u32)]>,
        table: &[u32],
        verdicts: &mut CodeVerdicts<'_>,
    ) -> DataFusionResult<()> {
        let heap_limit = self.spec.heap_limit();
        let primary_opts = self.spec.sort_options[0];
        for (r, &id) in ids.iter().enumerate() {
            if (r & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(self.cancel)?;
            }
            if !rows.is_selected(r) {
                continue;
            }
            if covered.is_some_and(|heads| {
                id == NULL_DICT_ID
                    || !dict_bytes.validity.value(id as usize)
                    || head_slot(heads, table, id as usize).is_some()
            }) {
                continue;
            }
            let row_idx = rows.row_idx(r);
            if self.heap.len() >= heap_limit
                && let Some(worst) = self.heap.peek()
            {
                let ord = if id == NULL_DICT_ID {
                    cmp_opt_against_sort_val(
                        None::<&[u8]>,
                        &worst.keys[0],
                        primary_opts,
                        |_, _| Ordering::Equal,
                    )
                } else {
                    #[cfg(test)]
                    let reads_before = dict_bytes.bytes_opt_calls();
                    let ord =
                        verdicts.judge(id as usize, &worst.keys[0], dict_bytes, primary_opts);
                    #[cfg(test)]
                    if ord == Ordering::Greater && matches!(verdicts, CodeVerdicts::Sorted(_)) {
                        self.resolver.sorted_cutoff_rejections += 1;
                        self.resolver.rejected_row_byte_reads +=
                            dict_bytes.bytes_opt_calls().saturating_sub(reads_before);
                    }
                    ord
                };
                if ord == Ordering::Greater {
                    continue;
                }
                if ord == Ordering::Equal
                    && !tie_beats_worst(
                        rows.seg,
                        r,
                        (rows.file_idx, row_idx),
                        self.spec,
                        worst,
                        self.resolver,
                        self.ctx,
                    )?
                {
                    continue;
                }
            }
            let primary = match (id != NULL_DICT_ID)
                .then(|| dict_bytes.bytes_opt(id as usize))
                .flatten()
            {
                Some(bytes) => {
                    let live = self.live_heap_bytes(rows.extra_scratch_bytes);
                    self.tracked.sync(live.saturating_add(bytes.len()))?;
                    SortVal::Bytes(bytes.to_vec())
                }
                None => SortVal::Null,
            };
            let evicted = self.admit_candidate_row(rows, r, row_idx, Some(primary))?;
            if let Some(old_worst) = evicted
                && self
                    .heap
                    .peek()
                    .is_some_and(|w| w.keys[0] != old_worst.keys[0])
            {
                verdicts.bound_moved();
            }
        }
        Ok(())
    }
}

/// Returns `true` for string/binary primary sort key types.
const fn is_str_or_bin_sort_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    )
}
