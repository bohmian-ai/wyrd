/// Byte ceiling for the process-level cross-query opened `VortexFile` /
/// `LayoutReader` cache (32 MiB, weighed by estimated retained bytes and
/// charged to [`OracleMetadataResources`]).
const OPENED_VORTEX_FILE_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// One validated, immutable warehouse [`VortexFile`] cached across queries for
/// a specific `(path, tenant)`.
///
/// Holds the opened `VortexFile`, its cached footer/seal metadata handle for
/// execution reuse via [`OpenedFileMetadataCache`], its cache-only sizing
/// `VortexFile` view, its verified sealed storage schema, and its Oracle
/// metadata memory reservation. Sizing `LayoutReader`s are built ephemerally
/// per query from `sizing_file` so lazily decoded zone maps are never retained
/// across queries without accounting.
pub(crate) struct CachedOpenedVortexFile {
    /// The opened `VortexFile`, backed by [`CacheOnlySegments`] when a
    /// [`RangeCache`] is attached so it never pins the initial tail-read
    /// buffer or issues object-store IO during `ScanSizer` pruning.
    file: Arc<VortexFile>,
    /// Pre-built execution-facing [`FileMetadata`] handle sharing this entry's
    /// [`MetadataReservation`] so `OpenedFileMetadataCache::get` serves hits
    /// with a single `Arc::clone` and zero heap allocation.
    file_metadata: Arc<dyn FileMetadata>,
    /// Sealed storage schema validated for the entry's [`DataTenantId`].
    storage_schema: SchemaRef,
    /// Precomputed per-column sizing and pruning metadata derived once from
    /// the validated footer.
    sizing_summary: crate::vortex::evidence::VortexFileSizingSummary,
    /// Precomputed `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// dictionary-slice coordinates collected once per immutable opened file
    /// so warm opens never re-walk the root layout tree.
    dict_slice_coords: Arc<[DictSliceCoordEntry]>,
    /// Object metadata recorded when this entry was validated.
    object_meta: ObjectMeta,
    /// Weak handle to the owning [`ObjectStore`] so distinct stores never
    /// alias validated file metadata or sealed schemas.
    store: Option<Weak<dyn ObjectStore>>,
    /// Weak handle to the owning [`FileMetadataCache`] so distinct or dropped
    /// storage instances never alias cached entries.
    owner: Weak<FileMetadataCache>,
    /// Retained bytes charged to the Oracle metadata memory ledger.
    charged_bytes: usize,
    /// Prepared file and granule statistics index published once resolved via
    /// a live governed scan, shared with [`ChargedOpenedFileMetadata`].
    prepared_index: Arc<OnceLock<Arc<ChargedEntry<PreparedFileIndex>>>>,
    /// Shared memory ledger reservation held while any `Arc` owner (either
    /// this entry or a handed-out [`ChargedOpenedFileMetadata`]) retains it.
    _reservation: Option<Arc<MetadataReservation>>,
}

impl fmt::Debug for CachedOpenedVortexFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedOpenedVortexFile")
            .field("file_size", &self.object_meta.size)
            .field("charged_bytes", &self.charged_bytes)
            .finish_non_exhaustive()
    }
}

impl CachedOpenedVortexFile {
    /// Returns the cached [`VortexFile`].
    #[must_use]
    pub(crate) fn file(&self) -> &VortexFile {
        &self.file
    }

    /// Builds an ephemeral cache-only [`LayoutReaderRef`] for one `ScanSizer`
    /// pass from the cached footer.
    ///
    /// Building per query avoids retaining lazily decoded zone maps across
    /// queries outside the memory ledger while still reusing the parsed footer
    /// and [`RangeCache`] segments without object-store IO.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error if the layout reader cannot be constructed.
    #[cfg(test)]
    pub(crate) fn sizing_reader(&self) -> VortexResult<LayoutReaderRef> {
        self.file.layout_reader()
    }

    /// Returns the validated sealed storage schema.
    #[must_use]
    pub(crate) fn storage_schema(&self) -> &SchemaRef {
        &self.storage_schema
    }

    /// Returns the retained [`PreparedFileIndex`] resolved at file opening, if available.
    #[must_use]
    pub(crate) fn prepared_index(&self) -> Option<&Arc<ChargedEntry<PreparedFileIndex>>> {
        self.prepared_index.get()
    }

    /// Publishes `index` onto this shared opened-file entry and its
    /// [`ChargedOpenedFileMetadata`] handle when not already attached.
    pub(crate) fn attach_prepared_index(&self, index: Arc<ChargedEntry<PreparedFileIndex>>) {
        let _ = self.prepared_index.set(index);
    }

    /// Returns the precomputed per-column sizing and pruning summary.
    #[must_use]
    pub(crate) fn sizing_summary(&self) -> &crate::vortex::evidence::VortexFileSizingSummary {
        &self.sizing_summary
    }

    /// Returns the cached `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// coordinates collected once when this immutable file was first opened.
    #[must_use]
    pub(crate) fn dict_slice_coords(&self) -> &[DictSliceCoordEntry] {
        &self.dict_slice_coords
    }

    /// Returns the retained bytes charged to the Oracle metadata ledger.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }

    /// Returns `true` when `meta` matches this entry's full immutable object
    /// generation (`size`, `last_modified`, `e_tag`, and `version`).
    #[must_use]
    fn matches_generation(&self, meta: &ObjectMeta) -> bool {
        self.object_meta.size == meta.size
            && self.object_meta.last_modified == meta.last_modified
            && self.object_meta.e_tag == meta.e_tag
            && self.object_meta.version == meta.version
    }

    /// Returns `true` when this entry was validated against `store`.
    #[must_use]
    fn matches_store(&self, store: &Arc<dyn ObjectStore>) -> bool {
        self.store
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|existing| Arc::ptr_eq(&existing, store))
    }

    /// Returns `true` when this entry was validated against the same store
    /// referenced by `store_weak`, or when `store_weak` is `None`.
    #[must_use]
    fn matches_store_weak(&self, store_weak: Option<&Weak<dyn ObjectStore>>) -> bool {
        let Some(target) = store_weak else {
            return true;
        };
        let Some(existing) = self.store.as_ref() else {
            return true;
        };
        target
            .upgrade()
            .zip(existing.upgrade())
            .is_some_and(|(lhs, rhs)| Arc::ptr_eq(&lhs, &rhs))
    }
}

/// Borrowed trait-object view over `(normalized_path, DataTenantId)` enabling
/// zero-allocation lookups and invalidations in [`OpenedVortexFileCache`].
trait OpenedVortexFileLookupKey {
    /// Returns the normalized object path slice.
    fn path(&self) -> &str;
    /// Returns the authenticated tenant identifier.
    fn tenant(&self) -> DataTenantId;
}

impl PartialEq for dyn OpenedVortexFileLookupKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.tenant() == other.tenant() && self.path() == other.path()
    }
}

impl Eq for dyn OpenedVortexFileLookupKey + '_ {}

impl std::hash::Hash for dyn OpenedVortexFileLookupKey + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tenant().hash(state);
        std::hash::Hash::hash(self.path(), state);
    }
}

/// Owned cache key stored in [`OpenedVortexFileCache`], preserving exact
/// `(normalized_path, DataTenantId)` equality and hashing identically to
/// `dyn OpenedVortexFileLookupKey`.
#[derive(Clone, Debug, Eq)]
struct OpenedVortexFileKey {
    /// Normalized object path string.
    path: Box<str>,
    /// Authenticated tenant scoping the cached entry.
    tenant: DataTenantId,
}

impl PartialEq for OpenedVortexFileKey {
    fn eq(&self, other: &Self) -> bool {
        self.tenant == other.tenant && self.path == other.path
    }
}

impl std::hash::Hash for OpenedVortexFileKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tenant.hash(state);
        std::hash::Hash::hash(&*self.path, state);
    }
}

impl OpenedVortexFileLookupKey for OpenedVortexFileKey {
    fn path(&self) -> &str {
        &self.path
    }

    fn tenant(&self) -> DataTenantId {
        self.tenant
    }
}

impl<'a> std::borrow::Borrow<dyn OpenedVortexFileLookupKey + 'a> for OpenedVortexFileKey {
    fn borrow(&self) -> &(dyn OpenedVortexFileLookupKey + 'a) {
        self
    }
}

/// Stack-allocated borrowed lookup key avoiding heap allocation on every
/// [`OpenedVortexFileCache`] lookup and invalidation.
struct BorrowedOpenedVortexFileKey<'a> {
    /// Borrowed normalized object path slice.
    path: &'a str,
    /// Authenticated tenant scoping the lookup.
    tenant: DataTenantId,
}

impl OpenedVortexFileLookupKey for BorrowedOpenedVortexFileKey<'_> {
    fn path(&self) -> &str {
        self.path
    }

    fn tenant(&self) -> DataTenantId {
        self.tenant
    }
}

/// One cached slot inside [`OpenedVortexFileCache`] carrying an atomic LRU
/// tick so warm read hits take only a shared read lock.
struct OpenedVortexFileSlot {
    /// Cached opened Vortex file entry.
    entry: Arc<CachedOpenedVortexFile>,
    /// Last-access clock tick updated atomically on warm hits.
    last_access: std::sync::atomic::AtomicU64,
}

/// Mutable map and byte weight tracked inside [`OpenedVortexFileCache`].
#[derive(Default)]
struct OpenedVortexFileCacheState {
    /// Cached opened files keyed by `(normalized_path, DataTenantId)`.
    entries: HashMap<OpenedVortexFileKey, OpenedVortexFileSlot>,
    /// Cumulative `charged_bytes` across all currently cached entries.
    weighted_bytes: u64,
    /// Owners fenced by [`OpenedVortexFileCache::retire_owner_and_sync`];
    /// inserts check it under the write lock. A `Weak` keeps each owner's
    /// allocation address unique while listed, and retirement prunes owners
    /// already dropped, which can no longer insert.
    retired_owners: Vec<Weak<FileMetadataCache>>,
}

/// Bounded, ledger-charged cross-query cache of validated [`VortexFile`]s and
/// their [`CachedVortexMetadata`] handles, keyed strictly by
/// `(normalized_path, DataTenantId)`.
///
/// Warm lookups take a shared read lock with zero heap allocations via
/// [`BorrowedOpenedVortexFileKey`], and invalidation drops evicted entries
/// synchronously without deferred epoch-reclamation retention.
struct OpenedVortexFileCache {
    /// Read-mostly map and weight accounting.
    state: RwLock<OpenedVortexFileCacheState>,
    /// Monotonic LRU access clock shared across warm reads and inserts.
    clock: std::sync::atomic::AtomicU64,
}

impl OpenedVortexFileCache {
    /// Creates an empty bounded cache up to [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    fn new() -> Self {
        Self {
            state: RwLock::new(OpenedVortexFileCacheState::default()),
            clock: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Returns the next monotonic LRU tick.
    #[inline]
    fn next_tick(&self) -> u64 {
        self.clock
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1)
    }

    /// Returns the cached opened file for `(path, tenant)` if it belongs to
    /// `owner` and matches `size`.
    fn get(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &Path,
        tenant: DataTenantId,
        size: u64,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        self.get_by_str(owner, path.as_ref(), tenant, size)
    }

    /// Returns the cached opened file for normalized `(path, tenant)` if it
    /// belongs to `owner` and matches `size`.
    fn get_by_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
        size: u64,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.get_for_owner_str(owner, path, tenant)?;
        if entry.object_meta.size == size {
            metrics::counter!("bifrost_vortex_file_cache_hits_total").increment(1);
            Some(entry)
        } else {
            None
        }
    }

    /// Returns the cached opened file for `(meta.location, tenant)` if it
    /// belongs to `owner` and `store` and matches the full immutable object
    /// generation (`size`, `last_modified`, `e_tag`, `version`).
    fn get_validated(
        &self,
        owner: &Arc<FileMetadataCache>,
        store: &Arc<dyn ObjectStore>,
        meta: &ObjectMeta,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.get_for_owner_str(owner, meta.location.as_ref(), tenant)?;
        if entry.matches_generation(meta) && entry.matches_store(store) {
            metrics::counter!("bifrost_vortex_file_cache_hits_total").increment(1);
            Some(entry)
        } else {
            None
        }
    }

    /// Returns the cached opened file for `(path, tenant)` if it belongs to
    /// `owner`, leaving `ObjectMeta` validation to the caller.
    fn get_for_owner(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &Path,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        self.get_for_owner_str(owner, path.as_ref(), tenant)
    }

    /// Returns the cached opened file for normalized `(path, tenant)` if it
    /// belongs to `owner`, using a zero-allocation borrowed key and a
    /// zero-atomic pointer comparison against the live `owner` `Arc`.
    fn get_for_owner_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let lookup: &dyn OpenedVortexFileLookupKey = &BorrowedOpenedVortexFileKey { path, tenant };
        let guard = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = guard.entries.get(lookup)?;
        // `owner` is a live `&Arc`, and `entry.owner` holds a `Weak` keeping its
        // `ArcInner` allocation address unique until dropped, so pointer equality
        // is exact without bumping `owner`'s weak refcount across cores.
        if std::ptr::eq(slot.entry.owner.as_ptr(), Arc::as_ptr(owner)) {
            slot.last_access
                .store(self.next_tick(), std::sync::atomic::Ordering::Relaxed);
            Some(Arc::clone(&slot.entry))
        } else {
            None
        }
    }

    /// Inserts a validated `entry` for `(path, tenant)` and evicts least-recently
    /// used entries when total weighted bytes exceed [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    fn insert(&self, path: &Path, tenant: DataTenantId, entry: Arc<CachedOpenedVortexFile>) {
        let weight = u64::try_from(entry.charged_bytes).unwrap_or(u64::MAX);
        if weight > OPENED_VORTEX_FILE_CACHE_BYTES {
            return;
        }
        let key = OpenedVortexFileKey {
            path: Box::<str>::from(path.as_ref()),
            tenant,
        };
        let tick = self.next_tick();
        let mut evicted = Vec::new();
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard
                .retired_owners
                .iter()
                .any(|retired| retired.ptr_eq(&entry.owner))
            {
                return;
            }
            if let Some(prev) = guard.entries.insert(
                key,
                OpenedVortexFileSlot {
                    entry,
                    last_access: std::sync::atomic::AtomicU64::new(tick),
                },
            ) {
                let prev_weight = u64::try_from(prev.entry.charged_bytes).unwrap_or(u64::MAX);
                guard.weighted_bytes = guard.weighted_bytes.saturating_sub(prev_weight);
                evicted.push(prev.entry);
            }
            guard.weighted_bytes = guard.weighted_bytes.saturating_add(weight);
            while guard.weighted_bytes > OPENED_VORTEX_FILE_CACHE_BYTES {
                let victim = guard
                    .entries
                    .iter()
                    .min_by_key(|(_, slot)| {
                        slot.last_access.load(std::sync::atomic::Ordering::Relaxed)
                    })
                    .map(|(k, _)| k.clone());
                let Some(victim_key) = victim else {
                    break;
                };
                if let Some(removed) = guard.entries.remove(&victim_key) {
                    let removed_weight =
                        u64::try_from(removed.entry.charged_bytes).unwrap_or(u64::MAX);
                    guard.weighted_bytes = guard.weighted_bytes.saturating_sub(removed_weight);
                    evicted.push(removed.entry);
                }
            }
            if guard.entries.is_empty() && guard.entries.capacity() > 0 {
                guard.entries = HashMap::new();
                guard.weighted_bytes = 0;
            }
        }
        drop(evicted);
    }

    /// Evicts every entry belonging to `owner` synchronously and releases map
    /// capacity when empty so storage teardown retains zero bytes.
    fn invalidate_owner_and_sync(&self, owner: &Arc<FileMetadataCache>) {
        let owner_ptr = Arc::as_ptr(owner);
        let mut evicted = Vec::new();
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.entries.retain(|_, slot| {
                if std::ptr::eq(slot.entry.owner.as_ptr(), owner_ptr) {
                    evicted.push(Arc::clone(&slot.entry));
                    false
                } else {
                    true
                }
            });
            for entry in &evicted {
                let w = u64::try_from(entry.charged_bytes).unwrap_or(u64::MAX);
                guard.weighted_bytes = guard.weighted_bytes.saturating_sub(w);
            }
            if guard.entries.is_empty() && guard.entries.capacity() > 0 {
                guard.entries = HashMap::new();
                guard.weighted_bytes = 0;
            }
        }
        drop(evicted);
    }

    /// Fences `owner` against later inserts, then evicts its entries as
    /// [`Self::invalidate_owner_and_sync`] does. Never undone.
    ///
    /// The fence is set under the write lock an insert checks it under, so
    /// an insert racing retirement either lands before the eviction or is
    /// dropped, and a scan still running cannot republish a charged entry.
    fn retire_owner_and_sync(&self, owner: &Arc<FileMetadataCache>) {
        {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .retired_owners
                .retain(|retired| retired.strong_count() > 0);
            guard.retired_owners.push(Arc::downgrade(owner));
        }
        self.invalidate_owner_and_sync(owner);
    }

    /// Evicts one `(path, tenant)` entry synchronously so tests can verify
    /// shared-owner reservation lifetime deterministically with zero retained
    /// capacity when empty.
    #[cfg(any(test, feature = "test-support"))]
    fn invalidate_and_sync(&self, path: &Path, tenant: DataTenantId) {
        let lookup: &dyn OpenedVortexFileLookupKey = &BorrowedOpenedVortexFileKey {
            path: path.as_ref(),
            tenant,
        };
        let removed = {
            let mut guard = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = guard.entries.remove(lookup);
            if let Some(ref slot) = removed {
                let w = u64::try_from(slot.entry.charged_bytes).unwrap_or(u64::MAX);
                guard.weighted_bytes = guard.weighted_bytes.saturating_sub(w);
            }
            if guard.entries.is_empty() && guard.entries.capacity() > 0 {
                guard.entries = HashMap::new();
                guard.weighted_bytes = 0;
            }
            removed
        };
        drop(removed);
    }
}

/// Immutable cross-query resident entry for one front-coded dictionary's
/// 16-byte-per-code fingerprint table and compressed source array, governed
/// strictly by [`OracleMetadataResources`].
///
/// Retains zero query-execution [`MemoryReservation`] handles so individual
/// query pools settle to `0` immediately upon completion while subsequent
/// queries reuse the fingerprint table with zero rebuilds and zero flat-dict
/// expansion. Its retained bytes are charged to the shared Oracle metadata
/// ledger via [`MetadataReservation`] and remain charged until both the cache
/// and all warm borrowers drop their `Arc` handles.
#[derive(Debug)]
pub(crate) struct ResidentFrontCodedFingerprints {
    /// Shared immutable 16-byte-per-code fingerprint table.
    table: Arc<DictFingerprintTable>,
    /// Shared charged byte-length owner (`0` for NULL entries, distinguished
    /// from valid empty strings via [`Self::table`]) retaining its own
    /// independent [`MetadataReservation`] even if this resident entry is
    /// evicted while a length consumer remains live.
    byte_lengths: Arc<ChargedByteLengths>,
    /// Original front-coded source array retained for O(1) deferred
    /// single-block exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""`, if duplicates exist.
    extra_empty_codes: Option<Arc<[u32]>>,
    /// Exact retained byte weight for this resident entry (table + byte
    /// lengths + compressed source + resident struct + `Arc` header + slot metadata).
    #[cfg(any(test, feature = "test-support"))]
    charged_bytes: usize,
    /// Ledger charge, and store-ceiling charge that also counts the byte
    /// lengths, released when the cache and every warm borrower drop their
    /// `Arc<ResidentFrontCodedFingerprints>`.
    _reservation: CeilingCharge,
    /// Dictionary key this entry was admitted under, shared by its
    /// [`FingerprintSlotKind::Runs`] sibling slot.
    key: FlatDictKey,
    /// Store generation this entry was admitted under; a later
    /// [`FrontCodedFingerprintsStore::clear`] retires it.
    generation: u64,
    /// Set under the store lock when
    /// [`FrontCodedFingerprintsStore::retire_where`] retires this entry's
    /// object; a retired entry never elects a runs build.
    retired: std::sync::atomic::AtomicBool,
    /// Owning store state, weak so a resident entry never keeps its store
    /// alive or forms a cycle through the store's own slot.
    store: Weak<FingerprintStoreShared>,
    /// Ledger the [`FingerprintRuns`] sibling reserves against.
    resources: OracleMetadataResources,
}

impl ResidentFrontCodedFingerprints {
    /// Returns the cached decoded byte length of dictionary entry `code`, or
    /// `None` if `code` is NULL or out of bounds.
    #[inline]
    #[must_use]
    pub(crate) fn byte_len(&self, code: usize) -> Option<usize> {
        let code_u32 = u32::try_from(code).ok()?;
        if !self.table.is_valid(code_u32) {
            return None;
        }
        self.byte_lengths.get(code).map(|&len| len as usize)
    }

    /// Returns the stable pointer identity of this resident fingerprint table.
    #[cfg(any(test, feature = "test-support"))]
    #[inline]
    #[must_use]
    pub fn table_identity(&self) -> usize {
        Arc::as_ptr(&self.table).addr()
    }
}

/// Kind of one [`FrontCodedFingerprintsStore`] slot.
///
/// Every kind of one dictionary share its [`FlatDictKey`], the store's access
/// clock, LRU, and metadata ledger, and hit and evict independently: evicting
/// one never invalidates a held sibling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FingerprintSlotKind {
    /// The dictionary's 16-byte-per-code fingerprint table.
    Fp128,
    /// The table's route-bucketed valid identities.
    Runs,
    /// The dictionary's [`DerivedDictTable`] under one expression's semantics.
    Derived(DerivedDictSpec),
}

/// Resident value of one [`FrontCodedFingerprintsStore`] slot.
enum ResidentFingerprintValue {
    /// Fingerprint table entry holding its [`MetadataReservation`].
    Fp128(Arc<ResidentFrontCodedFingerprints>),
    /// Published fingerprint runs holding their own reservations.
    Runs(Arc<FingerprintRuns>),
    /// A derived table being built or published, holding its own reservation.
    Derived(DerivedSlot),
}

/// Internal LRU slot inside [`FrontCodedFingerprintsStore`].
struct ResidentFingerprintSlot {
    /// Resident value; its reservations release when the last holder drops.
    value: ResidentFingerprintValue,
    /// Monotonic access tick for LRU eviction when `OracleMetadataResources`
    /// refuses a new admission under memory pressure.
    last_access: u64,
}

impl ResidentFingerprintValue {
    /// Returns whether a borrower outside the store still holds this value,
    /// so evicting it would release no bytes.
    fn is_pinned(&self) -> bool {
        match self {
            Self::Fp128(entry) => Arc::strong_count(entry) > 1,
            Self::Runs(runs) => Arc::strong_count(runs) > 1,
            Self::Derived(slot) => slot.is_pinned(),
        }
    }
}

impl ResidentFingerprintSlot {
    /// Returns the fingerprint table entry of an [`FingerprintSlotKind::Fp128`]
    /// slot.
    const fn fp128(&self) -> Option<&Arc<ResidentFrontCodedFingerprints>> {
        match &self.value {
            ResidentFingerprintValue::Fp128(entry) => Some(entry),
            ResidentFingerprintValue::Runs(_) | ResidentFingerprintValue::Derived(_) => None,
        }
    }
}

/// Synchronized state shared by a [`FrontCodedFingerprintsStore`] and the
/// weak handles of its resident entries.
type FingerprintStoreShared = std::sync::Mutex<FrontCodedFingerprintsStoreState>;

/// Locks `shared`, recovering the state of a poisoned lock: every mutation
/// leaves the maps consistent before it can panic.
fn lock_fingerprint_store(
    shared: &FingerprintStoreShared,
) -> std::sync::MutexGuard<'_, FrontCodedFingerprintsStoreState> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Mutable state owned directly by an [`ImmutableFileCache`]'s
/// [`FrontCodedFingerprintsStore`].
struct FrontCodedFingerprintsStoreState {
    /// Resident slots keyed by dictionary and slot kind.
    entries: HashMap<(FlatDictKey, FingerprintSlotKind), ResidentFingerprintSlot>,
    /// Ledger and ceiling charge covering `entries`'s backing `hashbrown`
    /// bucket and control-byte capacity.
    map_reservation: Option<CeilingCharge>,
    /// Currently reserved `entries` map capacity byte charge.
    map_reserved_bytes: usize,
    /// Monotonic access counter for LRU ordering.
    clock: u64,
    /// In-flight [`FingerprintRuns`] builds, one elected leader per
    /// dictionary, each charging its own flight bytes.
    flights: HashMap<FlatDictKey, RunsFlight>,
    /// Retirement generation advanced by [`FrontCodedFingerprintsStore::clear`];
    /// entries and flights of an earlier generation never publish.
    generation: u64,
    /// Admission epoch advanced by every clear and per-object retirement; a
    /// fingerprint table built under an earlier epoch never publishes.
    epoch: u64,
    /// Identity of the next elected flight, unique across generations.
    next_flight: u64,
    /// Set once by [`FrontCodedFingerprintsStore::retire`]: a retired store
    /// never serves, elects, reserves, or publishes again.
    retired: bool,
    /// Combined ceiling every charge of this store counts against.
    ceiling: Arc<FingerprintCeiling>,
}

impl FrontCodedFingerprintsStoreState {
    /// Advances the access clock and returns the new tick.
    const fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Returns the slot of `key`, updating its LRU tick; a retired store
    /// serves none.
    fn touch(
        &mut self,
        key: FlatDictKey,
        kind: FingerprintSlotKind,
    ) -> Option<&ResidentFingerprintSlot> {
        if self.retired {
            return None;
        }
        let tick = self.tick();
        let slot = self.entries.get_mut(&(key, kind))?;
        slot.last_access = tick;
        Some(slot)
    }

    /// Unlinks the least-recently-used slot, skipping slots a borrower still
    /// holds when `unpinned_only` (their bytes would not free), while keeping
    /// the backing `HashMap` allocation and `map_reservation` intact.
    fn unlink_lru(&mut self, unpinned_only: bool) -> Option<ResidentFingerprintValue> {
        let victim = self
            .entries
            .iter()
            .filter(|(_, slot)| !unpinned_only || !slot.value.is_pinned())
            .min_by_key(|(_, slot)| slot.last_access)
            .map(|(&k, _)| k)?;
        self.entries.remove(&victim).map(|slot| slot.value)
    }

    /// Releases the backing `HashMap` capacity and `map_reservation` when
    /// `entries` is empty so an idle store retains zero bytes.
    fn release_empty_map(&mut self) {
        if self.entries.is_empty() {
            self.entries = HashMap::new();
            self.map_reservation = None;
            self.map_reserved_bytes = 0;
        }
    }
}

/// Victims of each kind [`FrontCodedFingerprintsStore::retire_where`] moves
/// out of the store per lock hold; they drop from a fixed stack batch after
/// the lock releases, so retirement allocates nothing.
const RETIRE_BATCH: usize = 64;

/// Per-[`ImmutableFileCache`] ledger-governed cross-query store of immutable
/// front-coded dictionary fingerprint tables, their fingerprint runs, and their
/// governed [`DerivedDictTable`]s.
///
/// Owned directly as a field on [`ImmutableFileCache`] (with zero global outer
/// map), so clearing or dropping an [`ImmutableFileCache`] deterministically
/// releases all resident slots, `HashMap` bucket capacity, and
/// [`MetadataReservation`]s without waiting for any subsequent cache operation.
/// Every resident slot, runs flight, and `HashMap` capacity growth holds an
/// exact [`MetadataReservation`] from [`OracleMetadataResources`]; under
/// memory pressure, least-recently-used slots of either kind are evicted
/// before retrying admission, and runs reservations unlink only unpinned
/// victims, dropping each outside the lock.
pub(crate) struct FrontCodedFingerprintsStore {
    /// Synchronized LRU table of governed resident slots, shared weakly with
    /// resident entries so runs builds reach it without a cycle.
    state: Arc<FingerprintStoreShared>,
}

impl FrontCodedFingerprintsStore {
    /// Creates an empty ledger-governed fingerprint store whose tables, runs,
    /// map capacity, and flights never charge more than `limit_bytes`
    /// combined, counting evicted backing a borrower still pins.
    #[must_use]
    pub(crate) fn with_limit(limit_bytes: usize) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(
                FrontCodedFingerprintsStoreState::new(limit_bytes),
            )),
        }
    }

    /// Creates an empty fingerprint store bounded only by the ledger.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_limit(usize::MAX)
    }

    /// Returns the conservative `hashbrown` power-of-two bucket + control-byte
    /// allocation size for `cap` entries.
    const fn map_capacity_bytes(cap: usize) -> usize {
        if cap == 0 {
            return 0;
        }
        cap.saturating_mul(8)
            .div_ceil(7)
            .next_power_of_two()
            .saturating_mul(
                std::mem::size_of::<((FlatDictKey, FingerprintSlotKind), ResidentFingerprintSlot)>(
                )
                .saturating_add(1),
            )
            .saturating_add(16)
    }

    /// Computes exact resident byte charge for one entry (fingerprint table +
    /// byte-length table + compressed source array + resident struct + `Arc`
    /// header + slot).
    const fn entry_charged_bytes(
        table_bytes: usize,
        byte_lengths_bytes: usize,
        raw_nbytes: usize,
    ) -> usize {
        table_bytes
            .saturating_add(byte_lengths_bytes)
            .saturating_add(raw_nbytes)
            .saturating_add(std::mem::size_of::<ResidentFrontCodedFingerprints>())
            .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<ResidentFingerprintSlot>())
    }

    /// Returns the resident fingerprint entry for `key`, updating its LRU tick.
    fn get(&self, key: FlatDictKey) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        let entry = Arc::clone(
            lock_fingerprint_store(&self.state)
                .touch(key, FingerprintSlotKind::Fp128)?
                .fp128()?,
        );
        #[cfg(any(test, feature = "test-support"))]
        crate::oracle::vortex_engine::german_str::record_warm_resident_reuse(
            entry.table_identity(),
        );
        Some(entry)
    }

    /// Returns the resident [`ChargedByteLengths`] owner for `key` (updating
    /// its LRU tick) without recording a full fingerprint-table warm reuse.
    fn get_charged_byte_lengths(&self, key: FlatDictKey) -> Option<Arc<ChargedByteLengths>> {
        let mut guard = lock_fingerprint_store(&self.state);
        let entry = guard.touch(key, FingerprintSlotKind::Fp128)?.fp128()?;
        Some(Arc::clone(&entry.byte_lengths))
    }

    /// Returns the admission epoch a fingerprint-table build captures before
    /// it starts; [`Self::insert_governed`] refuses the table once a clear or
    /// retirement has advanced it.
    pub(crate) fn admission_epoch(&self) -> u64 {
        lock_fingerprint_store(&self.state).epoch
    }

    /// Admits `entry` under `resources`, charging the fingerprint table,
    /// per-code byte lengths, compressed source, and any `HashMap` capacity
    /// growth against [`OracleMetadataResources::try_reserve_metadata`].
    ///
    /// On successful admission, atomically transfers the shared
    /// [`ChargedByteLengths`] owner's charge from query to resident ownership
    /// so simultaneous borrowers never double-reserve the same length
    /// allocation, and returns the resident entry handle. Under memory
    /// pressure it unlinks unpinned least-recently-used slots under the store
    /// lock and drops each after releasing it, then retries. Returns `None`,
    /// leaving `entry.byte_lengths`'s query ownership intact so the active
    /// query proceeds with its query-pool entry, when the ledger or the
    /// store ceiling still refuses admission, the store is retired, or
    /// `epoch` (captured by [`Self::admission_epoch`] before the build) has
    /// been retired.
    fn insert_governed(
        &self,
        key: FlatDictKey,
        entry: &CachedFrontCodedFingerprintsEntry,
        resources: &OracleMetadataResources,
        epoch: u64,
    ) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        let extra_empty_bytes = entry
            .extra_empty_codes
            .as_deref()
            .map_or(0, |s| s.len().saturating_mul(std::mem::size_of::<u32>()));
        let byte_lengths_bytes = entry
            .byte_lengths
            .len()
            .saturating_mul(std::mem::size_of::<u32>());
        let charged_bytes = Self::entry_charged_bytes(
            entry
                .table
                .retained_bytes()
                .saturating_add(extra_empty_bytes),
            byte_lengths_bytes,
            usize::try_from(entry.raw_encoded.nbytes()).unwrap_or(0),
        );
        let entry_only_bytes = charged_bytes.saturating_sub(byte_lengths_bytes);
        {
            let mut guard = lock_fingerprint_store(&self.state);
            if guard.retired || guard.epoch != epoch {
                return None;
            }
            if let Some(existing) = guard.touch(key, FingerprintSlotKind::Fp128) {
                return existing.fp128().map(Arc::clone);
            }
        }
        let entry_reservation = reserve_unpinned_with_eviction(
            &self.state,
            resources,
            entry_only_bytes,
            charged_bytes,
        )?;
        loop {
            let mut guard = lock_fingerprint_store(&self.state);
            if guard.retired || guard.epoch != epoch {
                return None;
            }
            if let Some(existing) = guard.touch(key, FingerprintSlotKind::Fp128) {
                return existing.fp128().map(Arc::clone);
            }
            // Reserve any map growth BEFORE promoting `entry.byte_lengths`,
            // so a refusal leaves its query ownership untouched.
            let growth = guard.reserve_map_growth(resources).ok().filter(|_| {
                entry.byte_lengths.try_promote_to_resident(
                    resources,
                    byte_lengths_bytes,
                    &mut || false,
                )
            });
            if let Some(growth) = growth {
                guard.apply_map_growth(growth);
                let last_access = guard.tick();
                #[cfg(any(test, feature = "test-support"))]
                let table_id = Arc::as_ptr(&entry.table).addr();
                let resident = Arc::new(ResidentFrontCodedFingerprints {
                    table: Arc::clone(&entry.table),
                    byte_lengths: Arc::clone(&entry.byte_lengths),
                    raw_encoded: entry.raw_encoded.clone(),
                    empty_code: entry.empty_code,
                    extra_empty_codes: entry.extra_empty_codes.clone(),
                    #[cfg(any(test, feature = "test-support"))]
                    charged_bytes,
                    _reservation: entry_reservation,
                    key,
                    generation: guard.generation,
                    retired: std::sync::atomic::AtomicBool::new(false),
                    store: Arc::downgrade(&self.state),
                    resources: resources.clone(),
                });
                guard.entries.insert(
                    (key, FingerprintSlotKind::Fp128),
                    ResidentFingerprintSlot {
                        value: ResidentFingerprintValue::Fp128(Arc::clone(&resident)),
                        last_access,
                    },
                );
                drop(guard);
                #[cfg(any(test, feature = "test-support"))]
                crate::oracle::vortex_engine::german_str::record_resident_table_insert(table_id);
                return Some(resident);
            }
            let victim = guard.unlink_lru(true);
            guard.release_empty_map();
            drop(guard);
            drop(victim?);
        }
    }

    /// Retires the current generation: unlinks every resident slot of both
    /// kinds and every runs flight, so earlier entries and in-flight leaders
    /// never publish, then releases the backing `HashMap` capacity and
    /// [`MetadataReservation`]s synchronously outside the lock. Borrowed
    /// handles keep their own reservations until they drop. The store stays
    /// usable, so tests clear it as a barrier.
    pub(crate) fn clear(&self) {
        self.drain(false);
    }

    /// Permanently retires this store for a retiring Oracle owner: drains it
    /// as [`Self::clear`] does and fences every later lookup, election,
    /// reservation, and publication, so a borrower that begins preparation
    /// afterwards keeps its query-scoped table and leaves nothing charged.
    pub(crate) fn retire(&self) {
        self.drain(true);
    }

    /// Advances the generation and epoch, setting the permanent fence when
    /// `retire`, unlinks every slot, flight, and the map reservation, then
    /// resolves each detached flight's waiters with [`RunsOutcome::Refused`]
    /// and drops everything outside the lock.
    fn drain(&self, retire: bool) {
        let (entries, flights, map) = {
            let mut guard = lock_fingerprint_store(&self.state);
            guard.retired |= retire;
            guard.generation = guard.generation.wrapping_add(1);
            guard.epoch = guard.epoch.wrapping_add(1);
            guard.map_reserved_bytes = 0;
            (
                std::mem::take(&mut guard.entries),
                std::mem::take(&mut guard.flights),
                guard.map_reservation.take(),
            )
        };
        for flight in flights.values() {
            flight.gate.resolve(RunsOutcome::Refused);
        }
        drop((entries, flights, map));
    }

    /// Retires every dictionary whose key `dead` selects, such as each slice
    /// of a retired object or every dead part a sweep finds.
    ///
    /// The first pass advances the admission epoch under the store lock, so
    /// no table built before the call publishes. Each pass then unlinks up to
    /// [`RETIRE_BATCH`] slots of either kind of the selected keys, marking
    /// each unlinked table retired so a borrower still holding it never
    /// elects another runs build, and detaches up to [`RETIRE_BATCH`]
    /// selected runs flights so their leaders cannot publish. Victims move
    /// into fixed stack batches and drop after the lock releases; passes
    /// repeat until one finds nothing left. Borrowed handles keep their own
    /// reservations until they drop.
    pub(crate) fn retire_where(&self, mut dead: impl FnMut(&FlatDictKey) -> bool) {
        let mut first = true;
        loop {
            let mut slots: [Option<ResidentFingerprintValue>; RETIRE_BATCH] =
                [const { None }; RETIRE_BATCH];
            let mut flights: [Option<RunsFlight>; RETIRE_BATCH] = [const { None }; RETIRE_BATCH];
            let full = {
                let mut guard = lock_fingerprint_store(&self.state);
                if std::mem::take(&mut first) {
                    guard.epoch = guard.epoch.wrapping_add(1);
                }
                let mut unlinked = 0;
                let selected = guard.entries.extract_if(|(key, _), _| dead(key));
                for (cell, (_, slot)) in slots.iter_mut().zip(selected) {
                    if let ResidentFingerprintValue::Fp128(entry) = &slot.value {
                        entry
                            .retired
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    *cell = Some(slot.value);
                    unlinked += 1;
                }
                let mut detached = 0;
                let selected = guard.flights.extract_if(|key, _| dead(key));
                for (cell, (_, flight)) in flights.iter_mut().zip(selected) {
                    *cell = Some(flight);
                    detached += 1;
                }
                guard.release_empty_map();
                guard.fit_flights();
                unlinked == RETIRE_BATCH || detached == RETIRE_BATCH
            };
            drop((slots, flights));
            if !full {
                return;
            }
        }
    }

    /// Returns the total resident bytes (fingerprint tables, published
    /// fingerprint runs, and `HashMap` capacity) currently charged by this
    /// store.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        let guard = lock_fingerprint_store(&self.state);
        let slot_bytes: usize = guard
            .entries
            .values()
            .map(|slot| match &slot.value {
                ResidentFingerprintValue::Fp128(entry) => entry.charged_bytes,
                ResidentFingerprintValue::Runs(runs) => runs.retained_bytes(),
                ResidentFingerprintValue::Derived(slot) => slot.retained_bytes(),
            })
            .sum();
        slot_bytes.saturating_add(guard.map_reserved_bytes)
    }

    /// Returns the number of resident fingerprint tables currently cached.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resident_count(&self) -> usize {
        lock_fingerprint_store(&self.state)
            .entries
            .values()
            .filter(|slot| slot.fp128().is_some())
            .count()
    }

    /// Returns `(table_identity, active_external_borrowers)` for every resident
    /// fingerprint table currently cached, where `active_external_borrowers`
    /// excludes the cache's own `Arc` reference.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn resident_identities(&self) -> Vec<(usize, usize)> {
        lock_fingerprint_store(&self.state)
            .entries
            .values()
            .filter_map(ResidentFingerprintSlot::fp128)
            .map(|entry| {
                (
                    entry.table_identity(),
                    Arc::strong_count(entry).saturating_sub(1),
                )
            })
            .collect()
    }
}

/// Returns the process-level bounded cross-query [`OpenedVortexFileCache`].
fn opened_vortex_file_cache() -> &'static OpenedVortexFileCache {
    /// Process-wide singleton backing [`opened_vortex_file_cache`].
    static CACHE: OnceLock<OpenedVortexFileCache> = OnceLock::new();
    CACHE.get_or_init(OpenedVortexFileCache::new)
}

/// Test-only helper returning a cached [`PreparedFileIndex`] for `(path, tenant, size)`.
#[cfg(test)]
#[must_use]
pub(crate) fn lookup_cached_prepared_index_for_test(
    owner: &Arc<FileMetadataCache>,
    path: &Path,
    tenant: DataTenantId,
    size: u64,
) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
    opened_vortex_file_cache()
        .get(owner, path, tenant, size)
        .and_then(|cached| cached.prepared_index().cloned())
}

/// Evicts every entry owned by `owner` from the process-wide opened-file cache
/// and flushes pending maintenance synchronously.
pub(crate) fn invalidate_opened_files_for_owner(owner: &Arc<FileMetadataCache>) {
    opened_vortex_file_cache().invalidate_owner_and_sync(owner);
}

/// Fences `owner` for its retiring Oracle and evicts its entries from the
/// process-wide opened-file cache; a later insert for `owner` is dropped.
pub(crate) fn retire_opened_files_for_owner(owner: &Arc<FileMetadataCache>) {
    opened_vortex_file_cache().retire_owner_and_sync(owner);
}

/// Evicts one `(path, tenant)` entry from the process-wide opened-file cache
/// and flushes pending maintenance synchronously.
#[cfg(any(test, feature = "test-support"))]
pub fn invalidate_opened_vortex_file_and_sync(path: &Path, tenant: DataTenantId) {
    opened_vortex_file_cache().invalidate_and_sync(path, tenant);
}

/// Test-only counter recording how many physical scan metadata lookups hit
/// [`OpenedVortexFileCache`] through [`OpenedFileMetadataCache`].
#[cfg(test)]
static EXEC_OPENED_FILE_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Estimates heap bytes retained by one Arrow [`Field`] and any nested
/// children.
fn estimate_field_bytes(field: &Field) -> usize {
    let mut bytes = std::mem::size_of::<Field>().saturating_add(field.name().len());
    for (k, v) in field.metadata() {
        bytes = bytes.saturating_add(k.len()).saturating_add(v.len());
    }
    match field.data_type() {
        DataType::Struct(fields) => {
            for child in fields {
                bytes = bytes.saturating_add(estimate_field_bytes(child));
            }
        }
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::FixedSizeList(child, _)
        | DataType::ListView(child)
        | DataType::LargeListView(child)
        | DataType::Map(child, _) => {
            bytes = bytes.saturating_add(estimate_field_bytes(child));
        }
        DataType::Union(fields, _) => {
            for (_, child) in fields.iter() {
                bytes = bytes.saturating_add(estimate_field_bytes(child));
            }
        }
        _ => {}
    }
    bytes
}

/// Estimates heap bytes retained by one sealed Arrow [`SchemaRef`].
fn estimate_schema_bytes(schema: &SchemaRef) -> usize {
    let mut bytes = std::mem::size_of::<arrow::datatypes::Schema>();
    for (k, v) in schema.metadata() {
        bytes = bytes.saturating_add(k.len()).saturating_add(v.len());
    }
    for field in schema.fields() {
        bytes = bytes.saturating_add(estimate_field_bytes(field));
    }
    bytes
}

/// Test-only counter recording how many times [`collect_dict_slice_coords`]
/// walked a Vortex file's root layout tree.
#[cfg(test)]
static COLLECT_DICT_SLICE_COORDS_CALLS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Estimates actual retained metadata bytes for one [`CachedOpenedVortexFile`].
///
/// Reuses [`CachedVortexMetadata::memory_size`] (footer + seal metadata
/// segments), adds the retained sealed Arrow schema allocation, the entry's
/// fixed inline struct size (which already includes `VortexFileSizingSummary`),
/// `sizing_summary`'s heap allocations, and the cached dictionary-slice
/// coordinate table.
fn estimate_opened_file_bytes(
    cached_metadata: &CachedVortexMetadata,
    storage_schema: &SchemaRef,
    sizing_summary: &crate::vortex::evidence::VortexFileSizingSummary,
    dict_slice_coords: &[DictSliceCoordEntry],
) -> usize {
    std::mem::size_of::<CachedOpenedVortexFile>()
        .saturating_add(FileMetadata::memory_size(cached_metadata))
        .saturating_add(estimate_schema_bytes(storage_schema))
        .saturating_add(sizing_summary.estimated_heap_bytes())
        .saturating_add(
            dict_slice_coords
                .len()
                .saturating_mul(std::mem::size_of::<DictSliceCoordEntry>()),
        )
}

/// Execution-facing [`FileMetadata`] wrapper that binds [`CachedVortexMetadata`]
/// to its shared [`MetadataReservation`] before handing it to `VortexOpener`.
///
/// Delegating [`FileMetadata::as_any`] to `cached_metadata` preserves
/// downstream `downcast_ref::<CachedVortexMetadata>()` while guaranteeing that
/// cache eviction cannot release the Oracle metadata ledger charge while an
/// active scan still holds the metadata.
struct ChargedOpenedFileMetadata {
    /// Cached footer and seal metadata segments.
    cached_metadata: Arc<CachedVortexMetadata>,
    /// Shared once-cell publishing the [`PreparedFileIndex`] to opener
    /// consumers as soon as a live governed scan prepares it.
    prepared_index: Arc<OnceLock<Arc<ChargedEntry<PreparedFileIndex>>>>,
    /// Shared memory ledger reservation kept alive until the last owner drops.
    _reservation: Option<Arc<MetadataReservation>>,
}

impl FileMetadata for ChargedOpenedFileMetadata {
    fn as_any(&self) -> &dyn std::any::Any {
        self.cached_metadata.as_any()
    }

    fn memory_size(&self) -> usize {
        self.cached_metadata.memory_size()
    }

    fn extra_info(&self) -> datafusion::common::HashMap<String, String> {
        let mut info = self.cached_metadata.extra_info();
        if let Some(idx) = self.prepared_index.get() {
            info.insert(
                "wyrd.prepared_index.columns".to_owned(),
                idx.value().columns.len().to_string(),
            );
        }
        info
    }
}

/// Execution-facing [`FileMetadataCache`] adapter that consults the validated
/// cross-query [`OpenedVortexFileCache`] for `tenant` before falling back to
/// the node's [`FileMetadataCache`].
///
/// Connecting this adapter to [`VortexSource::with_file_metadata_cache`] lets
/// physical scans reuse cached `Footer` and `MetadataSegments` directly from
/// [`OpenedVortexFileCache`] across queries (even after ordinary footer-cache
/// eviction) while keeping per-query metrics, `cache_writes`, and the
/// [`MetadataReservation`] lifetime intact.
struct OpenedFileMetadataCache {
    /// The node's underlying footer cache, also used as the ownership scope
    /// key for [`OpenedVortexFileCache`].
    inner: Arc<FileMetadataCache>,
    /// Optional owning [`ObjectStore`] preventing cross-store footer aliasing.
    store: Option<Weak<dyn ObjectStore>>,
    /// Authenticated tenant scoping every [`OpenedVortexFileCache`] lookup.
    tenant: DataTenantId,
}

impl Cache<Path, CachedFileMetadataEntry> for OpenedFileMetadataCache {
    /// Returns the cached entry from [`OpenedVortexFileCache`] for
    /// `(key, self.tenant)` if present and matching `self.store`, otherwise
    /// delegates to `self.inner`.
    fn get(&self, key: &Path) -> Option<CachedFileMetadataEntry> {
        if let Some(entry) = opened_vortex_file_cache().get_for_owner(&self.inner, key, self.tenant)
            && entry.matches_store_weak(self.store.as_ref())
        {
            metrics::counter!("bifrost_vortex_file_cache_exec_hits_total").increment(1);
            #[cfg(test)]
            EXEC_OPENED_FILE_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::trace!(
                prepared_index_present = entry.prepared_index().is_some(),
                "reusing cached opened VortexFile metadata"
            );
            let object_meta = entry.object_meta.clone();
            return Some(CachedFileMetadataEntry::new(
                object_meta,
                Arc::clone(&entry.file_metadata),
            ));
        }
        self.inner.get(key)
    }

    /// Delegates footer insertion to `self.inner`.
    fn put(&self, key: &Path, value: CachedFileMetadataEntry) -> Option<CachedFileMetadataEntry> {
        self.inner.put(key, value)
    }

    /// Delegates entry removal to `self.inner`.
    fn remove(&self, key: &Path) -> Option<CachedFileMetadataEntry> {
        self.inner.remove(key)
    }

    /// Reports whether `key` is cached in [`OpenedVortexFileCache`] or
    /// `self.inner`.
    fn contains_key(&self, key: &Path) -> bool {
        opened_vortex_file_cache()
            .get_for_owner(&self.inner, key, self.tenant)
            .is_some_and(|entry| entry.matches_store_weak(self.store.as_ref()))
            || self.inner.contains_key(key)
    }

    /// Delegates cached entry count to `self.inner`.
    fn len(&self) -> usize {
        self.inner.len()
    }

    /// Delegates cache clearing to `self.inner`.
    fn clear(&self) {
        self.inner.clear();
    }

    /// Names the adapter in `DataFusion` diagnostics.
    fn name(&self) -> String {
        "BifrostOpenedVortexMetadataCache".to_owned()
    }

    /// Delegates configured byte limit to `self.inner`.
    fn cache_limit(&self) -> usize {
        self.inner.cache_limit()
    }

    /// Delegates limit updates to `self.inner`.
    fn update_cache_limit(&self, limit: usize) {
        self.inner.update_cache_limit(limit);
    }

    /// Delegates cache TTL to `self.inner`.
    fn cache_ttl(&self) -> Option<Duration> {
        self.inner.cache_ttl()
    }

    /// Delegates TTL updates to `self.inner`.
    fn update_cache_ttl(&self, ttl: Option<Duration>) {
        self.inner.update_cache_ttl(ttl);
    }

    /// Delegates table entry invalidation to `self.inner`.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `self.inner`.
    fn drop_table_entries(&self, table_ref: &TableReference) -> DataFusionResult<()> {
        self.inner.drop_table_entries(table_ref)
    }

    /// Delegates entry listing to `self.inner`.
    fn list_entries(&self) -> DfHashMap<Path, CacheEntryInfo<CachedFileMetadataEntry>> {
        self.inner.list_entries()
    }
}

/// Recursively records every leaf segment under a `Dict` values subtree.
fn collect_dict_values_segments(
    layout: &vortex::layout::LayoutRef,
    col_id: u32,
    current_slice: u32,
    object: ObjectIdentity,
    out: &mut Vec<DictSliceCoordEntry>,
) {
    for seg_id in layout.segment_ids() {
        out.push(((object, *seg_id), (col_id, current_slice)));
    }
    if layout.nchildren() == 0 {
        return;
    }
    for slot in 0..layout.nslots() {
        if let Ok(Some(child)) = layout.slot(slot) {
            collect_dict_values_segments(&child, col_id, current_slice, object, out);
        }
    }
}

/// Recursively walks a column layout tree and records `(object, segment_id)`
/// coordinates for every leaf segment under each `Dict` values child,
/// skipping auxiliary `Zoned` stats subtrees.
fn walk_dict_slice_col(
    layout: &vortex::layout::LayoutRef,
    col_id: u32,
    object: ObjectIdentity,
    slice_idx: &mut u32,
    out: &mut Vec<DictSliceCoordEntry>,
) {
    if layout.nchildren() == 0 {
        return;
    }
    if layout.is::<DictLayoutTag>() {
        let current_slice = *slice_idx;
        *slice_idx = slice_idx.saturating_add(1);
        if let Ok(Some(values_layout)) = layout.slot(0) {
            collect_dict_values_segments(&values_layout, col_id, current_slice, object, out);
        }
        return;
    }
    if layout.is::<ZonedLayoutTag>() {
        if let Ok(Some(data_child)) = layout.slot(0) {
            walk_dict_slice_col(&data_child, col_id, object, slice_idx, out);
        }
        return;
    }
    for slot in 0..layout.nslots() {
        if let Ok(Some(child)) = layout.slot(slot) {
            walk_dict_slice_col(&child, col_id, object, slice_idx, out);
        }
    }
}

/// Recursively unwraps enclosing `Chunked` or `Zoned` root wrappers until
/// reaching a `Struct` (or top-level column container) and walks each
/// column with persistent per-column slice indices.
fn walk_dict_slice_root(
    layout: &vortex::layout::LayoutRef,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    object: ObjectIdentity,
    col_slice_indices: &mut Option<HashMap<u32, u32>>,
    out: &mut Vec<DictSliceCoordEntry>,
) {
    if layout.is::<ChunkedLayoutTag>() {
        let _ = col_slice_indices.get_or_insert_with(HashMap::new);
        for slot in 0..layout.nslots() {
            if let Ok(Some(child)) = layout.slot(slot) {
                walk_dict_slice_root(&child, sealed_schema, object, col_slice_indices, out);
            }
        }
        return;
    }
    if layout.is::<ZonedLayoutTag>() {
        if let Ok(Some(data_child)) = layout.slot(0) {
            walk_dict_slice_root(&data_child, sealed_schema, object, col_slice_indices, out);
        }
        return;
    }
    if !layout.is::<StructLayoutTag>() && layout.nchildren() == 0 {
        return;
    }
    let start_slot = usize::from(layout.is::<StructLayoutTag>());
    let mut col_idx = 0usize;
    for slot in start_slot..layout.nslots() {
        let Ok(Some(col_layout)) = layout.slot(slot) else {
            continue;
        };
        let idx = col_idx;
        col_idx = col_idx.saturating_add(1);
        let col_id = sealed_schema
            .and_then(|s| s.fields().get(idx))
            .and_then(|f| f.metadata().get(crate::tables::fields::PARQUET_FIELD_ID))
            .and_then(|raw| raw.parse::<u32>().ok())
            .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX));
        if let Some(map) = col_slice_indices.as_mut() {
            let slice_idx = map.entry(col_id).or_insert(0);
            walk_dict_slice_col(&col_layout, col_id, object, slice_idx, out);
        } else {
            let mut slice_idx = 0u32;
            walk_dict_slice_col(&col_layout, col_id, object, &mut slice_idx, out);
        }
    }
}

/// Collects `(object, values_segment_id) -> (col_id, dict_slice_id)`
/// coordinates across `root_layout`'s top-level columns using stable Iceberg
/// `PARQUET:field_id`s when `sealed_schema` is present, unwrapping any
/// enclosing `Chunked` or `Zoned` root layouts so every column segment is
/// mapped to its true `(col_id, dict_slice_id)`.
fn collect_dict_slice_coords(
    root_layout: &vortex::layout::LayoutRef,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    object: ObjectIdentity,
) -> Vec<DictSliceCoordEntry> {
    #[cfg(test)]
    COLLECT_DICT_SLICE_COORDS_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut out = Vec::new();
    let mut col_slice_indices = None;
    walk_dict_slice_root(
        root_layout,
        sealed_schema,
        object,
        &mut col_slice_indices,
        &mut out,
    );
    out
}

/// Separate execution-level counters tracking reader creation, validated file
/// creation, seal validation, segment-source creation, range stream creation,
/// range scheduling, resident rebinds, in-place advances, live-source
/// ownership, and actual object-store bytes read.
#[derive(Debug, Default)]
pub struct ScanLifecycleCounters {
    /// Number of underlying `VortexReadAt` readers constructed.
    reader_creations: std::sync::atomic::AtomicU64,
    /// Number of `validate_file` calls executed for fresh file opens.
    validated_file_creations: std::sync::atomic::AtomicU64,
    /// Number of cold or generation-changed `VortexSeal::read_schema` runs.
    seal_validations: std::sync::atomic::AtomicU64,
    /// Number of segment-source bindings constructed during file opens.
    source_creations: std::sync::atomic::AtomicU64,
    /// Number of per-range batch streams constructed.
    stream_creations: std::sync::atomic::AtomicU64,
    /// Number of ranges scheduled onto scan workers.
    range_schedulings: std::sync::atomic::AtomicU64,
    /// Number of ranges that built a new stream or reader on an already
    /// anchored live file.
    resident_rebinds: std::sync::atomic::AtomicU64,
    /// Number of contiguous windows installed on an already running retained
    /// reader, building nothing.
    in_place_advances: std::sync::atomic::AtomicU64,
    /// Number of currently anchored live sources held by [`LiveScanRangeOpener`].
    active_live_sources: std::sync::atomic::AtomicUsize,
    /// Number of currently active [`LiveScanBatchStream`] range streams.
    active_range_streams: std::sync::atomic::AtomicUsize,
    /// Cumulative bytes returned by underlying object-store reads.
    bytes_read: std::sync::atomic::AtomicU64,
}

/// Point-in-time snapshot of [`ScanLifecycleCounters`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanLifecycleSnapshot {
    /// Number of underlying `VortexReadAt` readers constructed.
    pub reader_creations: u64,
    /// Number of `validate_file` calls executed for fresh file opens.
    pub validated_file_creations: u64,
    /// Number of cold or generation-changed `VortexSeal::read_schema` runs.
    pub seal_validations: u64,
    /// Number of segment-source bindings constructed during file opens.
    pub source_creations: u64,
    /// Number of per-range batch streams constructed.
    pub stream_creations: u64,
    /// Number of ranges scheduled onto scan workers.
    pub range_schedulings: u64,
    /// Number of ranges that built a new stream or reader on an already
    /// anchored live file.
    pub resident_rebinds: u64,
    /// Number of contiguous windows installed on an already running retained
    /// reader, building nothing.
    pub in_place_advances: u64,
    /// Number of currently anchored live sources held by [`LiveScanRangeOpener`].
    pub active_live_sources: usize,
    /// Number of currently active [`LiveScanBatchStream`] range streams.
    pub active_range_streams: usize,
    /// Cumulative bytes returned by underlying object-store reads.
    pub bytes_read: u64,
}

#[cfg(any(test, feature = "test-support"))]
impl ScanLifecycleSnapshot {
    /// Returns the total live ownership pins currently held on this source
    /// (`active_live_sources + active_range_streams`).
    #[must_use]
    pub const fn live_ownership_count(&self) -> usize {
        self.active_live_sources
            .saturating_add(self.active_range_streams)
    }
}

impl ScanLifecycleCounters {
    /// Creates zeroed [`ScanLifecycleCounters`].
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Records one `VortexReadAt` reader creation.
    pub(crate) fn record_reader_creation(&self) {
        self.reader_creations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one `validate_file` invocation.
    pub(crate) fn record_validated_file_creation(&self) {
        self.validated_file_creations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one cold or changed-generation seal verification.
    pub(crate) fn record_seal_validation(&self) {
        self.seal_validations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one segment-source binding creation.
    pub(crate) fn record_source_creation(&self) {
        self.source_creations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one range stream creation.
    pub(crate) fn record_stream_creation(&self) {
        self.stream_creations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one scheduled range.
    pub(crate) fn record_range_scheduled(&self) {
        self.range_schedulings
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one resident live-file rebind: a new stream or reader built
    /// on an already anchored file.
    pub(crate) fn record_resident_rebind(&self) {
        self.resident_rebinds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records one window advanced in place on a running retained reader.
    pub(crate) fn record_in_place_advance(&self) {
        self.in_place_advances
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records acquisition of an anchored live source on [`LiveScanRangeOpener`].
    pub(crate) fn record_live_source_acquired(&self) {
        self.active_live_sources
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Records release of an anchored live source on [`LiveScanRangeOpener`].
    pub(crate) fn record_live_source_released(&self) {
        let _ = self.active_live_sources.try_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |v| Some(v.saturating_sub(1)),
        );
    }

    /// Records acquisition of an active [`LiveScanBatchStream`].
    pub(crate) fn record_range_stream_acquired(&self) {
        self.active_range_streams
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Records drop/release of an active [`LiveScanBatchStream`].
    pub(crate) fn record_range_stream_released(&self) {
        let _ = self.active_range_streams.try_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |v| Some(v.saturating_sub(1)),
        );
    }

    /// Records `bytes` returned by an underlying object-store read.
    pub(crate) fn record_bytes_read(&self, bytes: u64) {
        self.bytes_read
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Returns the number of currently anchored live sources on this source.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn active_live_sources(&self) -> usize {
        self.active_live_sources
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Returns the number of currently active range streams on this source.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn active_range_streams(&self) -> usize {
        self.active_range_streams
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Captures a consistent snapshot of all lifecycle counters.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn snapshot(&self) -> ScanLifecycleSnapshot {
        use std::sync::atomic::Ordering::{Acquire, Relaxed};
        ScanLifecycleSnapshot {
            reader_creations: self.reader_creations.load(Relaxed),
            validated_file_creations: self.validated_file_creations.load(Relaxed),
            seal_validations: self.seal_validations.load(Relaxed),
            source_creations: self.source_creations.load(Relaxed),
            stream_creations: self.stream_creations.load(Relaxed),
            range_schedulings: self.range_schedulings.load(Relaxed),
            resident_rebinds: self.resident_rebinds.load(Relaxed),
            in_place_advances: self.in_place_advances.load(Relaxed),
            active_live_sources: self.active_live_sources.load(Acquire),
            active_range_streams: self.active_range_streams.load(Acquire),
            bytes_read: self.bytes_read.load(Relaxed),
        }
    }
}

/// Session variable carrying [`ScanLifecycleCounters`], owning tenant, and
/// optional weak [`FileMetadataCache`] handle on a forked scan
/// [`VortexSession`].
#[derive(Clone, Debug)]
struct VortexScanLifecycleSession {
    /// Owning authenticated tenant for this scan source.
    tenant: DataTenantId,
    /// Separate lifecycle counters for this scan source.
    counters: Arc<ScanLifecycleCounters>,
    /// Weak handle to the owning [`FileMetadataCache`] for zero-allocation
    /// lookup in [`OpenedVortexFileCache`].
    metadata_cache: Option<Weak<FileMetadataCache>>,
}

impl vortex::session::SessionVar for VortexScanLifecycleSession {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Full identity governing execution-local live-file reuse across successive
/// morsels: tenant, store, immutable object generation, seal/source, and
/// adapted schema/projection. Never keys on path alone.
#[derive(Clone)]
pub(crate) struct LiveFileIdentity {
    /// Authenticated tenant scoping the scan source (when bound via `tenant_reads`).
    tenant: Option<DataTenantId>,
    /// Weak handle to the backing [`ObjectStore`] so distinct stores never alias.
    store: Weak<dyn ObjectStore>,
    /// Object path within `store`.
    location: Path,
    /// Immutable object byte size.
    size: u64,
    /// Immutable object modification timestamp seconds.
    last_modified_secs: i64,
    /// Immutable object modification timestamp subsecond nanoseconds.
    last_modified_nanos: u32,
    /// Immutable object ETag generation token, if present.
    e_tag: Option<String>,
    /// Immutable object version token, if present.
    version: Option<String>,
    /// Pointer identity of the [`VortexSource`] owning the validated seal and caches.
    source_addr: usize,
    /// Weak handle to `file_scan_config.file_source` enabling zero-allocation
    /// schema/projection fast-path matching across consecutive ranges.
    file_source: Weak<dyn datafusion::datasource::physical_plan::FileSource>,
    /// Adapted file schema governing projection and filter binding.
    file_schema: SchemaRef,
    /// Projected output schema for this scan config, when derivable.
    projected_schema: Option<SchemaRef>,
    /// Partition column literal values attached to the file.
    partition_values: Vec<datafusion::scalar::ScalarValue>,
    /// Partition index attached to the retained `VortexOpener` metrics context.
    partition: usize,
    /// Advisory row limit captured on the retained `VortexOpener`.
    limit: Option<usize>,
    /// Whether the scan config requests output ordering preservation.
    has_output_ordering: bool,
}

impl LiveFileIdentity {
    /// Builds a [`LiveFileIdentity`] from the active `source`, `store`,
    /// `file_scan_config`, `partition`, and `file`.
    #[must_use]
    pub(crate) fn from_scan(
        source: &VortexSource,
        store: &Arc<dyn ObjectStore>,
        file_scan_config: &datafusion::datasource::physical_plan::FileScanConfig,
        partition: usize,
        file: &PartitionedFile,
    ) -> Self {
        let tenant = source
            .vortex_session()
            .get_opt::<VortexScanLifecycleSession>()
            .map(|s| s.tenant);
        let projected_schema = match file_scan_config.file_source.projection() {
            Some(_) => file_scan_config.projected_schema().ok(),
            None => Some(Arc::clone(
                file_scan_config.file_source.table_schema().table_schema(),
            )),
        };
        Self {
            tenant,
            store: Arc::downgrade(store),
            location: file.object_meta.location.clone(),
            size: file.object_meta.size,
            last_modified_secs: file.object_meta.last_modified.timestamp(),
            last_modified_nanos: file.object_meta.last_modified.timestamp_subsec_nanos(),
            e_tag: file.object_meta.e_tag.clone(),
            version: file.object_meta.version.clone(),
            source_addr: std::ptr::from_ref(source).addr(),
            file_source: Arc::downgrade(&file_scan_config.file_source),
            file_schema: Arc::clone(file_scan_config.file_schema()),
            projected_schema,
            partition_values: file.partition_values.clone(),
            partition,
            limit: file_scan_config.limit,
            has_output_ordering: !file_scan_config.output_ordering.is_empty(),
        }
    }

    /// Restores into `file`, a window that matched this identity, the object
    /// location, `ETag`, version, and partition values this identity holds.
    pub(crate) fn restore_window(&self, file: &mut PartitionedFile) {
        file.object_meta.location.clone_from(&self.location);
        file.object_meta.e_tag.clone_from(&self.e_tag);
        file.object_meta.version.clone_from(&self.version);
        file.partition_values.clone_from(&self.partition_values);
    }

    /// Returns `true` when `(source, store, file_scan_config, partition, file)`
    /// matches this identity without allocating on the hot rebind path.
    #[must_use]
    fn matches_scan(
        &self,
        source: &VortexSource,
        store: &Arc<dyn ObjectStore>,
        file_scan_config: &datafusion::datasource::physical_plan::FileScanConfig,
        partition: usize,
        file: &PartitionedFile,
    ) -> bool {
        let has_output_ordering = !file_scan_config.output_ordering.is_empty();
        if self.source_addr != std::ptr::from_ref(source).addr()
            || self.partition != partition
            || self.limit != file_scan_config.limit
            || self.has_output_ordering != has_output_ordering
            || self.size != file.object_meta.size
            || self.last_modified_secs != file.object_meta.last_modified.timestamp()
            || self.last_modified_nanos != file.object_meta.last_modified.timestamp_subsec_nanos()
            || self.e_tag != file.object_meta.e_tag
            || self.version != file.object_meta.version
            || self.location.as_ref() != file.object_meta.location.as_ref()
            || self.partition_values != file.partition_values
        {
            return false;
        }
        let same_store = self
            .store
            .upgrade()
            .is_some_and(|lhs| Arc::ptr_eq(&lhs, store));
        if !same_store {
            return false;
        }
        let tenant = source
            .vortex_session()
            .get_opt::<VortexScanLifecycleSession>()
            .map(|s| s.tenant);
        if self.tenant != tenant {
            return false;
        }
        let same_file_source = self
            .file_source
            .upgrade()
            .is_some_and(|lhs| Arc::ptr_eq(&lhs, &file_scan_config.file_source));
        if same_file_source {
            return true;
        }
        let other_file_schema = file_scan_config.file_schema();
        if !(Arc::ptr_eq(&self.file_schema, other_file_schema)
            || self.file_schema == *other_file_schema)
        {
            return false;
        }
        let other_projected = match file_scan_config.file_source.projection() {
            Some(_) => file_scan_config.projected_schema().ok(),
            None => Some(Arc::clone(
                file_scan_config.file_source.table_schema().table_schema(),
            )),
        };
        self.projected_schema == other_projected
    }
}

/// Range batch stream returned by [`LiveScanRangeOpener::open_range`] that
/// accounts for live range-stream ownership without adding an extra heap
/// allocation.
pub struct LiveScanBatchStream {
    /// Underlying range batch stream retaining `VortexSource`'s live
    /// `OpenedScanFile`.
    inner: futures_util::stream::BoxStream<
        'static,
        DataFusionResult<vortex_datafusion::VortexScanBatch>,
    >,
    /// Optional lifecycle counters decremented when this range stream drops.
    counters: Option<Arc<ScanLifecycleCounters>>,
}

impl LiveScanBatchStream {
    /// Wraps `inner` without lifecycle-counter tracking (used for replay streams).
    #[must_use]
    pub(crate) fn untracked(
        inner: futures_util::stream::BoxStream<
            'static,
            DataFusionResult<vortex_datafusion::VortexScanBatch>,
        >,
    ) -> Self {
        Self {
            inner,
            counters: None,
        }
    }

    /// Wraps `inner` and records acquisition on `counters` until drop.
    #[must_use]
    fn tracked(
        inner: futures_util::stream::BoxStream<
            'static,
            DataFusionResult<vortex_datafusion::VortexScanBatch>,
        >,
        counters: Option<Arc<ScanLifecycleCounters>>,
    ) -> Self {
        if let Some(c) = counters.as_ref() {
            c.record_range_stream_acquired();
        }
        Self { inner, counters }
    }
}

impl futures_util::Stream for LiveScanBatchStream {
    type Item = DataFusionResult<vortex_datafusion::VortexScanBatch>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl Drop for LiveScanBatchStream {
    fn drop(&mut self) {
        if let Some(counters) = self.counters.take() {
            counters.record_range_stream_released();
        }
    }
}

/// Execution-local owner that retains a [`vortex_datafusion::RetainedVortexFileScan`]
/// handle across compatible consecutive morsels so the opened file, validated
/// seal, compiled schema plan, reusable scan driver, and cached V2 scan template
/// stay resident with zero new reader/source opens, opener rebuilds, or
/// metadata reads.
///
/// Drops the retained scan handle immediately on identity mismatch, on
/// [`Self::release`], or when the worker drops.
pub struct LiveScanRangeOpener {
    /// Full identity of the file retained by [`Self::retained_scan`].
    anchored_identity: Option<LiveFileIdentity>,
    /// Execution-local retained file scan handle enabling direct synchronous
    /// range rebinding across consecutive compatible morsels without spawning
    /// dummy anchor streams or reconstructing openers.
    retained_scan: Option<vortex_datafusion::RetainedVortexFileScan>,
    /// Lifecycle counters tracking the retained live source pin until release.
    anchor_counters: Option<Arc<ScanLifecycleCounters>>,
}

impl Default for LiveScanRangeOpener {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveScanRangeOpener {
    /// Creates an empty execution-local [`LiveScanRangeOpener`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            anchored_identity: None,
            retained_scan: None,
            anchor_counters: None,
        }
    }

    /// Opens the next morsel `file`, keeping any compatible prior file live via
    /// [`vortex_datafusion::RetainedVortexFileScan`] so consecutive ranges
    /// rebind synchronously without reopening, re-validating, or rebuilding
    /// openers.
    ///
    /// Returns `(stream, rebound)` where `rebound` is `true` when `file`
    /// rebound onto an already-live retained file scan.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by `VortexSource::open_retained_scan_batches`,
    /// `RetainedVortexFileScan::try_open_range_sync`, or
    /// `RetainedVortexFileScan::open_range`.
    pub async fn open_range(
        &mut self,
        source: &VortexSource,
        store: &Arc<dyn ObjectStore>,
        file_scan_config: &datafusion::datasource::physical_plan::FileScanConfig,
        partition: usize,
        file: PartitionedFile,
    ) -> DataFusionResult<(LiveScanBatchStream, bool)> {
        let matches_retained = self.anchored_identity.as_ref().is_some_and(|anchored| {
            anchored.matches_scan(source, store, file_scan_config, partition, &file)
        });
        let counters = if matches_retained {
            self.anchor_counters.clone()
        } else {
            source
                .vortex_session()
                .get_opt::<VortexScanLifecycleSession>()
                .map(|s| Arc::clone(&s.counters))
        };
        if let Some(counters) = counters.as_ref() {
            counters.record_range_scheduled();
        }
        let (raw_stream, rebound) = if matches_retained
            && let Some(retained) = self.retained_scan.as_ref()
        {
            let stream = match retained.try_open_range_sync(&file)? {
                Some(sync_stream) => sync_stream,
                None => retained.open_range(file)?.await?,
            };
            (stream, true)
        } else {
            self.release();
            let identity =
                LiveFileIdentity::from_scan(source, store, file_scan_config, partition, &file);
            let (retained, stream) = source
                .open_retained_scan_batches(Arc::clone(store), file_scan_config, partition, file)?
                .await?;
            if let Some(retained) = retained {
                self.anchored_identity = Some(identity);
                self.retained_scan = Some(retained);
                if let Some(c) = counters.as_ref() {
                    c.record_live_source_acquired();
                    self.anchor_counters = Some(Arc::clone(c));
                }
            }
            (stream, false)
        };
        if let Some(counters) = counters.as_ref() {
            counters.record_stream_creation();
            if rebound {
                counters.record_resident_rebind();
            }
        }
        let stream = LiveScanBatchStream::tracked(raw_stream, counters);
        Ok((stream, rebound))
    }

    /// Drops any retained file scan handle immediately.
    pub fn release(&mut self) {
        self.anchored_identity = None;
        self.retained_scan = None;
        if let Some(counters) = self.anchor_counters.take() {
            counters.record_live_source_released();
        }
    }

    /// Returns `true` while this opener holds a live retained file scan handle.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn has_anchored_source(&self) -> bool {
        self.retained_scan.is_some()
    }

    /// Returns the number of live retained sources currently owned by this
    /// opener (`1` while retained, `0` after [`Self::release`]).
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn live_source_count(&self) -> usize {
        if self.retained_scan.is_some() { 1 } else { 0 }
    }

    /// Returns the total live ownership pins currently held on the anchored
    /// [`VortexSource`] (anchored live sources plus active range streams), or
    /// [`Self::live_source_count`] when the source carries no lifecycle counters.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn live_ownership_count(&self) -> usize {
        self.anchor_counters.as_ref().map_or_else(
            || self.live_source_count(),
            |c| {
                c.active_live_sources()
                    .saturating_add(c.active_range_streams())
            },
        )
    }
}

impl Drop for LiveScanRangeOpener {
    fn drop(&mut self) {
        self.release();
    }
}

/// Derives an optional immutable generation qualifier from `meta` when the
/// object carries explicit generation metadata (`e_tag`, `version`, or a
/// non-epoch `last_modified`), preserving bare-path keying for snapshot-pinned
/// objects that omit generation fields.
#[must_use]
fn object_generation_tag(meta: &ObjectMeta) -> Option<String> {
    let has_ts =
        meta.last_modified.timestamp() != 0 || meta.last_modified.timestamp_subsec_nanos() != 0;
    if meta.e_tag.is_none() && meta.version.is_none() && !has_ts {
        return None;
    }
    Some(format!(
        "sz={};ts={}.{:09};et={};ver={}",
        meta.size,
        meta.last_modified.timestamp(),
        meta.last_modified.timestamp_subsec_nanos(),
        meta.e_tag.as_deref().unwrap_or(""),
        meta.version.as_deref().unwrap_or(""),
    ))
}

/// Computes the generation-qualified `(ObjectIdentity, Arc<str>)` segment-cache
/// key pair for `meta` so distinct object generations at the same path never
/// alias cached segments or prepared indexes.
#[must_use]
fn segment_cache_key_for_meta(meta: &ObjectMeta) -> (ObjectIdentity, Arc<str>) {
    let path_str = meta.location.as_ref();
    match object_generation_tag(meta) {
        Some(tag) => (
            ObjectIdentity::from_path(path_str, Some(&tag)),
            Arc::from(format!("{path_str}\x1f{tag}")),
        ),
        None => (
            ObjectIdentity::from_path(path_str, None),
            Arc::from(path_str),
        ),
    }
}

/// Returns the generation-qualified [`ObjectIdentity`] a scan admits cached
/// entries of warehouse object `path` under, for retirement to compare
/// against. Scans open warehouse objects through [`PartitionedFile::new`],
/// whose metadata carries no generation fields, so the identity derives from
/// the canonical path through the same [`segment_cache_key_for_meta`].
#[must_use]
pub(crate) fn warehouse_object_identity(path: &str) -> ObjectIdentity {
    segment_cache_key_for_meta(&PartitionedFile::new(path, 0).object_meta).0
}

/// Opens a hot leaf's Vortex objects through one store and proves each
/// object's seal for the reading tenant.
struct TenantVortexReaderFactory {
    /// The store the leaf's objects live in.
    store: Arc<dyn ObjectStore>,
    /// The node's footer cache, used to scope cross-query opened-file cache
    /// lookups for warehouse objects; `None` for staged runs.
    metadata_cache: Option<Arc<FileMetadataCache>>,
    /// The node's byte cache, for warehouse objects only: a staged scratch
    /// path can be reused, so staged scans read uncached.
    ranges: Option<Arc<RangeCache>>,
    /// Unified tenant-isolated [`ImmutableFileCache`] for Layer-1 unwrapped
    /// segments and prepared footer/granule statistics indexes.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Optional legacy dictionary cache also indexing dictionary slice coordinates.
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Shared dictionary value segment -> `(col_id, dict_slice_id)` map.
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Per-attempt cancellation and execution-pool context.
    attempt: Arc<VortexAttemptContext>,
    /// Oracle metadata memory root for charging cached opened-file entries.
    metadata_resources: Option<OracleMetadataResources>,
    /// Separate scan lifecycle counters attached to this source.
    counters: Arc<ScanLifecycleCounters>,
    /// Whether newly read segments should be admitted into `ranges`.
    cache_writes: bool,
    /// Authenticated tenant every seal must name.
    tenant: DataTenantId,
}

impl TenantVortexReaderFactory {
    /// Registers precomputed `(object, segment_id) -> (col_id, dict_slice_id)`
    /// mappings into both the scan-local `dict_slices` map and the node-wide
    /// [`DecodedOnPairCache`], skipping write locks when the entries are
    /// already present while still re-registering cleanly after map eviction.
    fn register_dict_slice_entries(&self, entries: &[DictSliceCoordEntry]) {
        let Some(&(first_k, _)) = entries.first() else {
            return;
        };
        let &(last_k, _) = entries.last().unwrap_or(&(first_k, (0, 0)));

        let local_present = self
            .dict_slices
            .read()
            .is_ok_and(|guard| guard.contains_key(&first_k) && guard.contains_key(&last_k));
        if !local_present && let Ok(mut guard) = self.dict_slices.write() {
            if guard.len() > 65_536 {
                guard.clear();
            }
            for &(k, v) in entries {
                guard.insert(k, v);
            }
        }
        if let Some(onpair) = &self.decoded_onpair_cache {
            let onpair_present = onpair.lookup_dict_slice(first_k.0, first_k.1).is_some()
                && onpair.lookup_dict_slice(last_k.0, last_k.1).is_some();
            if !onpair_present {
                onpair.register_dict_slices(entries);
            }
        }
    }

    /// Ensures `path`'s [`PreparedFileIndex`] (populating real per-granule
    /// zoned auxiliary statistics, `sum_i128`/`sum_overflow`, `null_count`,
    /// `nan_count`, `dict_code_range`, and stable Iceberg field IDs) is
    /// populated in [`ImmutableFileCache`] for `self.tenant` via async
    /// single-flight admission, respecting the attempt cancellation token.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the query attempt is cancelled
    /// while awaiting index preparation.
    async fn ensure_prepared_index(
        &self,
        object: ObjectIdentity,
        vortex_file: &VortexFile,
        sealed_schema: Option<&arrow::datatypes::Schema>,
    ) -> DataFusionResult<Option<Arc<ChargedEntry<PreparedFileIndex>>>> {
        let Some(file_cache) = self.immutable_file_cache.as_ref() else {
            return Ok(None);
        };
        let key = PreparedIndexKey {
            tenant_id: self.tenant,
            object,
        };
        if let Some(hit) = file_cache.get_prepared_index(&key) {
            return Ok(Some(hit));
        }
        let col_count = vortex_file
            .footer()
            .statistics()
            .map_or(0, |stats| stats.aggregates().len());
        let est_granules = usize::try_from(vortex_file.row_count().div_ceil(8_192)).unwrap_or(1);
        let estimated =
            std::mem::size_of::<PreparedFileIndex>().saturating_add(col_count.saturating_mul(
                std::mem::size_of::<PreparedColumnStats>().saturating_add(
                    est_granules.saturating_mul(std::mem::size_of::<GranuleStats>()),
                ),
            ));
        let session = oracle_vortex_session();
        let cancel = self.attempt.cancellation_token();
        let outcome = match file_cache
            .try_get_or_insert_prepared_index_async(key, estimated, Some(&cancel), || async {
                Ok::<_, ()>(
                    build_prepared_file_index_from_file(vortex_file, sealed_schema, &session).await,
                )
            })
            .await
        {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(DataFusionError::Execution(
                    "prepared index preparation cancelled".to_owned(),
                ));
            }
            Err(CacheAdmissionError::Build(())) => return Ok(None),
        };
        match outcome {
            CacheAdmissionOutcome::Cached(entry) => Ok(Some(entry)),
            CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused => Ok(None),
        }
    }

    /// Inserts a newly validated [`VortexFile`] into the process-wide
    /// [`OpenedVortexFileCache`] under `self.metadata_cache` and
    /// `self.metadata_resources` admission, binding a cache-only/metadata-only
    /// sizing handle so no per-query session or allocator is pinned.
    fn cache_validated_file(
        &self,
        file: &PartitionedFile,
        vortex_file: &VortexFile,
        segment_key: (ObjectIdentity, Arc<str>),
        storage_schema: &SchemaRef,
        dict_slice_coords: Arc<[DictSliceCoordEntry]>,
        prepared_index: Option<Arc<ChargedEntry<PreparedFileIndex>>>,
    ) {
        let Some(cache) = &self.metadata_cache else {
            return;
        };
        let (object, cache_key) = segment_key;
        // Rebind the cached sizing handle onto the process-wide
        // `oracle_vortex_session()` and a strictly metadata-only or
        // cache-only `SegmentSource` so `opened_vortex_file_cache()` never
        // pins a query's forked `VortexSession`, live segment source, or
        // per-query `RecyclingBufferAllocator` / `VortexAttemptContext`.
        let sizing_segment_source: Arc<dyn SegmentSource> = match &self.ranges {
            Some(ranges) => Arc::new(CacheOnlySegments {
                cache: Arc::clone(ranges),
                immutable_file_cache: self.immutable_file_cache.clone(),
                tenant: Some(self.tenant),
                object,
                path: cache_key,
            }),
            None => Arc::new(MetadataOnlySegments),
        };
        let sizing_file = VortexFile::new(
            vortex_file.footer().clone(),
            sizing_segment_source,
            oracle_vortex_session(),
        );
        let cached_metadata = Arc::new(CachedVortexMetadata::new(vortex_file));
        let sizing_summary =
            crate::vortex::evidence::VortexFileSizingSummary::from_footer(vortex_file.footer());
        let charged_bytes = estimate_opened_file_bytes(
            &cached_metadata,
            storage_schema,
            &sizing_summary,
            &dict_slice_coords,
        );
        let reservation = match &self.metadata_resources {
            Some(resources) => {
                if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                    Some(Arc::new(res))
                } else {
                    metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                    return;
                }
            }
            None => None,
        };
        let prepared_slot = Arc::new(OnceLock::new());
        if let Some(idx) = prepared_index {
            let _ = prepared_slot.set(idx);
        }
        let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
            cached_metadata,
            prepared_index: Arc::clone(&prepared_slot),
            _reservation: reservation.clone(),
        });
        opened_vortex_file_cache().insert(
            file.path(),
            self.tenant,
            Arc::new(CachedOpenedVortexFile {
                file: Arc::new(sizing_file),
                file_metadata,
                storage_schema: Arc::clone(storage_schema),
                sizing_summary,
                dict_slice_coords,
                object_meta: file.object_meta.clone(),
                store: Some(Arc::downgrade(&self.store)),
                owner: Arc::downgrade(cache),
                charged_bytes,
                prepared_index: prepared_slot,
                _reservation: reservation,
            }),
        );
    }
}

impl fmt::Debug for TenantVortexReaderFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantVortexReaderFactory")
            .field("store", &self.store)
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl VortexReaderFactory for TenantVortexReaderFactory {
    /// Reads `file` from the leaf's store through the session allocator.
    ///
    /// # Errors
    ///
    /// Never fails; a missing object fails its first read as stale.
    fn create_reader(
        &self,
        file: &PartitionedFile,
        session: &VortexSession,
    ) -> DataFusionResult<Arc<dyn VortexReadAt>> {
        self.counters.record_reader_creation();
        // Object-store segment reads may be admitted into the long-lived
        // node-wide `RangeCache`, so allocate them from the static/global
        // allocator rather than the per-query decode `RecyclingBufferAllocator`
        // (preventing cached segments from pinning a finished query's recycler).
        Ok(Arc::new(StaleMarkingReads::for_store(
            Arc::clone(&self.store),
            file.path(),
            session.handle(),
            self.ranges.clone(),
            self.cache_writes,
            Some(Arc::clone(&self.counters)),
        )))
    }

    /// The node's byte cache for `file`'s segments when the leaf reads
    /// warehouse objects; staged runs read every segment from disk.
    fn segment_cache(&self, file: &PartitionedFile) -> Option<Arc<dyn SegmentCache>> {
        self.counters.record_source_creation();
        if self.ranges.is_none() && self.immutable_file_cache.is_none() {
            return None;
        }
        let (object, cache_key) = segment_cache_key_for_meta(&file.object_meta);
        Some(Arc::new(CachedSegments {
            cache: self.ranges.clone(),
            immutable_file_cache: self.immutable_file_cache.clone(),
            tenant: Some(self.tenant),
            object,
            path: cache_key,
            cache_writes: self.cache_writes,
        }))
    }

    /// Seals live in keyed metadata segments, so every open loads them.
    fn include_metadata(&self) -> bool {
        true
    }

    /// Proves `vortex_file`'s tenant, as a Parquet scan proves its footer
    /// tenant, and returns its sealed storage schema, so the scan adapts the
    /// file by its own field IDs.
    ///
    /// Immutable, snapshot-pinned warehouse objects skip `store.head()` on
    /// footer-cache hits, relying on `BifrostCatalog` cut validation and
    /// [`StaleMarkingReads`] on actual segment fetch. When the cross-query
    /// [`OpenedVortexFileCache`] already holds a validated entry for
    /// `(file.path(), self.tenant)`, its sealed storage schema is reused
    /// without re-parsing the seal.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryTenantInvariant`] in its catalog
    /// envelope when the file does not prove the reading tenant, and the
    /// [`SealRefusal`] when its schema segment is missing or malformed.
    async fn validate_file(
        &self,
        file: &PartitionedFile,
        vortex_file: &VortexFile,
        _from_cache: bool,
    ) -> DataFusionResult<Option<SchemaRef>> {
        self.counters.record_validated_file_creation();
        let (object, cache_key) = segment_cache_key_for_meta(&file.object_meta);
        if let Some(cache) = &self.metadata_cache
            && let Some(cached) = opened_vortex_file_cache().get_validated(
                cache,
                &self.store,
                &file.object_meta,
                self.tenant,
            )
        {
            self.register_dict_slice_entries(cached.dict_slice_coords());
            // Prepare via live governed `vortex_file` so uncached zoned stats publish cleanly.
            if cached.prepared_index().is_none()
                && let Some(prepared) = self
                    .ensure_prepared_index(
                        object,
                        vortex_file,
                        Some(cached.storage_schema().as_ref()),
                    )
                    .await?
            {
                cached.attach_prepared_index(prepared);
            }
            return Ok(Some(Arc::clone(cached.storage_schema())));
        }
        self.counters.record_seal_validation();
        let schema =
            VortexSeal::read_schema(vortex_file, self.tenant).map_err(|refusal| match refusal {
                SealRefusal::Tenant(detail) => {
                    tracing::error!(
                        detail = %detail,
                        path = %file.path(),
                        "scanned Vortex object does not prove the authenticated tenant"
                    );
                    super::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
                }
                refusal @ SealRefusal::Invalid(_) => DataFusionError::External(Box::new(refusal)),
            })?;
        let storage_schema = storage_schema(&schema);
        let dict_slice_coords: Arc<[DictSliceCoordEntry]> =
            collect_dict_slice_coords(vortex_file.footer().layout(), Some(schema.as_ref()), object)
                .into();
        self.register_dict_slice_entries(&dict_slice_coords);
        let prepared_index = self
            .ensure_prepared_index(object, vortex_file, Some(schema.as_ref()))
            .await?;
        self.cache_validated_file(
            file,
            vortex_file,
            (object, cache_key),
            &storage_schema,
            dict_slice_coords,
            prepared_index,
        );
        Ok(Some(storage_schema))
    }
}
