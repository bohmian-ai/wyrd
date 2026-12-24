/// Byte ceiling for the process-level cross-query opened `VortexFile` /
/// `LayoutReader` cache (32 MiB, weighed by estimated retained bytes and
/// charged to [`OracleMetadataResources`]).
const OPENED_VORTEX_FILE_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// One validated, immutable warehouse [`VortexFile`] cached across queries for
/// a specific `(path, tenant)`.
///
/// Holds the opened `VortexFile`, its cached footer/seal metadata handle for
/// execution reuse via the execution `OpenedFileMetadataCache`, its cache-only sizing
/// `VortexFile` view, its verified sealed storage schema, and its Oracle
/// metadata memory reservation. Sizing `LayoutReader`s are built ephemerally
/// per query from `sizing_file` so lazily decoded zone maps are never retained
/// across queries without accounting.
pub struct CachedOpenedVortexFile {
    /// The opened `VortexFile`, backed by [`CacheOnlySegments`] when a
    /// [`RangeCache`] is attached so it never pins the initial tail-read
    /// buffer or issues object-store IO during `ScanSizer` pruning.
    pub file: Arc<VortexFile>,
    /// Pre-built execution-facing [`FileMetadata`] handle sharing this entry's
    /// [`MetadataReservation`] so `OpenedFileMetadataCache::get` serves hits
    /// with a single `Arc::clone` and zero heap allocation.
    pub file_metadata: Arc<dyn FileMetadata>,
    /// Sealed storage schema validated for the entry's [`DataTenantId`].
    pub storage_schema: SchemaRef,
    /// Precomputed per-column sizing and pruning metadata derived once from
    /// the validated footer.
    pub sizing_summary: crate::vortex::evidence::VortexFileSizingSummary,
    /// Precomputed `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// dictionary-slice coordinates collected once per immutable opened file
    /// so warm opens never re-walk the root layout tree.
    pub dict_slice_coords: Arc<[DictSliceCoordEntry]>,
    /// Object metadata recorded when this entry was validated.
    pub object_meta: ObjectMeta,
    /// Weak handle to the owning [`ObjectStore`] so distinct stores never
    /// alias validated file metadata or sealed schemas.
    pub store: Option<Weak<dyn ObjectStore>>,
    /// Weak handle to the owning [`FileMetadataCache`] so distinct or dropped
    /// storage instances never alias cached entries.
    pub owner: Weak<FileMetadataCache>,
    /// Retained bytes charged to the Oracle metadata memory ledger.
    pub charged_bytes: usize,
    /// Footer-level file facts published when the file is validated, shared with
    /// execution-facing `ChargedOpenedFileMetadata`. Each column's granule
    /// statistics are attached to them only when a consumer demands the field,
    /// and stay charged as their own `ImmutableFileCache` entry.
    pub prepared_index: Arc<OnceLock<Arc<ChargedEntry<PreparedFileIndex>>>>,
    /// Shared memory ledger reservation held while any `Arc` owner (either
    /// this entry or a handed-out execution-facing `ChargedOpenedFileMetadata`) retains it.
    pub reservation: Option<Arc<MetadataReservation>>,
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
    pub fn file(&self) -> &VortexFile {
        &self.file
    }

    /// Builds an ephemeral cache-only [`vortex::layout::LayoutReaderRef`] for one `ScanSizer`
    /// pass from the cached footer.
    ///
    /// Building per query avoids retaining lazily decoded zone maps across
    /// queries outside the memory ledger while still reusing the parsed footer
    /// and [`RangeCache`] segments without object-store IO.
    ///
    /// # Errors
    ///
    /// Returns the Vortex error if the layout reader cannot be constructed.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sizing_reader(&self) -> VortexResult<vortex::layout::LayoutReaderRef> {
        self.file.layout_reader()
    }

    /// Returns the object-store metadata the file was opened from.
    #[must_use]
    pub fn object_meta(&self) -> &ObjectMeta {
        &self.object_meta
    }

    /// Returns the parsed footer metadata shared with DataFusion's file
    /// metadata cache.
    #[must_use]
    pub fn file_metadata(&self) -> &Arc<dyn FileMetadata> {
        &self.file_metadata
    }

    /// Returns the validated sealed storage schema.
    #[must_use]
    pub fn storage_schema(&self) -> &SchemaRef {
        &self.storage_schema
    }

    /// Returns the retained [`PreparedFileIndex`] resolved at file opening, if available.
    #[must_use]
    pub fn prepared_index(&self) -> Option<&Arc<ChargedEntry<PreparedFileIndex>>> {
        self.prepared_index.get()
    }

    /// Publishes `index` onto this shared opened-file entry and its
    /// execution-facing `ChargedOpenedFileMetadata` handle when not already attached.
    pub fn attach_prepared_index(&self, index: Arc<ChargedEntry<PreparedFileIndex>>) {
        let _ = self.prepared_index.set(index);
    }

    /// Returns the precomputed per-column sizing and pruning summary.
    #[must_use]
    pub fn sizing_summary(&self) -> &crate::vortex::evidence::VortexFileSizingSummary {
        &self.sizing_summary
    }

    /// Returns the cached `(object, values_segment_id) -> (col_id, dict_slice_id)`
    /// coordinates collected once when this immutable file was first opened.
    #[must_use]
    pub fn dict_slice_coords(&self) -> &[DictSliceCoordEntry] {
        &self.dict_slice_coords
    }

    /// Returns the retained bytes charged to the Oracle metadata ledger.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn charged_bytes(&self) -> usize {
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
    pub fn matches_store_weak(&self, store_weak: Option<&Weak<dyn ObjectStore>>) -> bool {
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
pub struct OpenedVortexFileCache {
    /// Read-mostly map and weight accounting.
    state: RwLock<OpenedVortexFileCacheState>,
    /// Monotonic LRU access clock shared across warm reads and inserts.
    clock: std::sync::atomic::AtomicU64,
    /// Opt-in v2 cache-owner telemetry counters (no-op when disabled).
    profile: crate::profile_v2::CacheOwnerCounters,
}

impl OpenedVortexFileCache {
    /// Creates an empty bounded cache up to [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    fn new() -> Self {
        Self {
            state: RwLock::new(OpenedVortexFileCacheState::default()),
            clock: std::sync::atomic::AtomicU64::new(0),
            profile: crate::profile_v2::CacheOwnerCounters::new(),
        }
    }

    /// Captures a cumulative v2 profile snapshot for [`CacheOwner::OpenedFile`].
    #[must_use]
    pub fn profile_snapshot(&self) -> crate::profile_v2::CacheOwnerCounterSnapshot {
        let retained = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .weighted_bytes;
        self.profile.snapshot(retained)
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
    pub fn get(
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
    pub fn get_by_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
        size: u64,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.get_for_owner_str(owner, path, tenant);
        let Some(entry) = entry else {
            self.profile.record_miss();
            return None;
        };
        if entry.object_meta.size == size {
            self.profile.record_hit();
            metrics::counter!("bifrost_vortex_file_cache_hits_total").increment(1);
            Some(entry)
        } else {
            self.profile.record_miss();
            None
        }
    }

    /// Returns the cached opened file for `(meta.location, tenant)` if it
    /// belongs to `owner` and `store` and matches the full immutable object
    /// generation (`size`, `last_modified`, `e_tag`, `version`).
    pub fn get_validated(
        &self,
        owner: &Arc<FileMetadataCache>,
        store: &Arc<dyn ObjectStore>,
        meta: &ObjectMeta,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.get_for_owner_str(owner, meta.location.as_ref(), tenant);
        let Some(entry) = entry else {
            self.profile.record_miss();
            return None;
        };
        if entry.matches_generation(meta) && entry.matches_store(store) {
            self.profile.record_hit();
            metrics::counter!("bifrost_vortex_file_cache_hits_total").increment(1);
            Some(entry)
        } else {
            self.profile.record_miss();
            None
        }
    }

    /// Returns the cached opened file for `(path, tenant)` if it belongs to
    /// `owner`, leaving `ObjectMeta` validation to the caller.
    pub fn get_for_owner(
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
    pub fn insert(&self, path: &Path, tenant: DataTenantId, entry: Arc<CachedOpenedVortexFile>) {
        let _ = self.insert_inner(None, path, tenant, entry);
    }

    /// Atomically inserts `entry` for `(path, tenant)` only when no entry for
    /// `owner` with the exact `size` is already resident under the write lock.
    ///
    /// Returns `true` when `entry` was inserted and `false` when an equivalent
    /// entry was already present (preserving it untouched), when `owner` is
    /// retired, or when `entry` exceeds [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    #[must_use]
    pub fn insert_if_absent(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &Path,
        tenant: DataTenantId,
        size: u64,
        entry: Arc<CachedOpenedVortexFile>,
    ) -> bool {
        self.insert_inner(Some((owner, size)), path, tenant, entry)
    }

    /// Inserts `entry` under the write lock, optionally declining to overwrite
    /// an existing entry matching `(owner, size)`.
    fn insert_inner(
        &self,
        keep_existing: Option<(&Arc<FileMetadataCache>, u64)>,
        path: &Path,
        tenant: DataTenantId,
        entry: Arc<CachedOpenedVortexFile>,
    ) -> bool {
        let weight = u64::try_from(entry.charged_bytes).unwrap_or(u64::MAX);
        if weight > OPENED_VORTEX_FILE_CACHE_BYTES {
            self.profile.record_refusal();
            return false;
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
                return false;
            }
            if let Some((owner, size)) = keep_existing
                && let Some(existing) = guard.entries.get(&key)
                && std::ptr::eq(existing.entry.owner.as_ptr(), Arc::as_ptr(owner))
                && existing.entry.object_meta().size == size
            {
                existing
                    .last_access
                    .store(tick, std::sync::atomic::Ordering::Relaxed);
                return false;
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
                self.profile.record_rebuild();
                evicted.push(prev.entry);
            }
            guard.weighted_bytes = guard.weighted_bytes.saturating_add(weight);
            self.profile.record_admission();
            self.profile.observe_retained_bytes(guard.weighted_bytes);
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
                    self.profile.record_eviction(1);
                    evicted.push(removed.entry);
                }
            }
            if guard.entries.is_empty() && guard.entries.capacity() > 0 {
                guard.entries = HashMap::new();
                guard.weighted_bytes = 0;
            }
        }
        drop(evicted);
        true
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
    pub fn invalidate_and_sync(&self, path: &Path, tenant: DataTenantId) {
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
pub struct ResidentFrontCodedFingerprints {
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
    /// `true` only when the full immutable dictionary has no `NULL` entries and
    /// every valid entry sorts strictly after its predecessor in byte order.
    strictly_byte_sorted: bool,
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
    /// Returns the shared fingerprint table this resident entry pins.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn table(&self) -> &Arc<DictFingerprintTable> {
        &self.table
    }

    /// Returns the exact metadata bytes this resident entry charges.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn charged_bytes(&self) -> usize {
        self.charged_bytes
    }

    /// Returns the cached decoded byte length of dictionary entry `code`, or
    /// `None` if `code` is NULL or out of bounds.
    #[inline]
    #[must_use]
    pub fn byte_len(&self, code: usize) -> Option<usize> {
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
pub enum FingerprintSlotKind {
    /// The dictionary's 16-byte-per-code fingerprint table.
    Fp128,
    /// The table's route-bucketed valid identities.
    Runs,
    /// The dictionary's [`DerivedDictTable`] under one expression's semantics.
    Derived(DerivedDictSpec),
}

/// Resident value of one [`FrontCodedFingerprintsStore`] slot.
pub enum ResidentFingerprintValue {
    /// Fingerprint table entry holding its [`MetadataReservation`].
    Fp128(Arc<ResidentFrontCodedFingerprints>),
    /// Published fingerprint runs holding their own reservations.
    Runs(Arc<FingerprintRuns>),
    /// A derived table being built or published, holding its own reservation.
    Derived(DerivedSlot),
}

/// Internal LRU slot inside [`FrontCodedFingerprintsStore`].
pub struct ResidentFingerprintSlot {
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
    pub const fn fp128(&self) -> Option<&Arc<ResidentFrontCodedFingerprints>> {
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
pub fn lock_fingerprint_store(
    shared: &FingerprintStoreShared,
) -> std::sync::MutexGuard<'_, FrontCodedFingerprintsStoreState> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Mutable state owned directly by an [`ImmutableFileCache`]'s
/// [`FrontCodedFingerprintsStore`].
pub struct FrontCodedFingerprintsStoreState {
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
pub struct FrontCodedFingerprintsStore {
    /// Synchronized LRU table of governed resident slots, shared weakly with
    /// resident entries so runs builds reach it without a cycle.
    state: Arc<FingerprintStoreShared>,
    /// Opt-in v2 cache-owner telemetry for front-coded dictionary entries.
    front_coded_profile: crate::profile_v2::CacheOwnerCounters,
    /// Opt-in v2 cache-owner telemetry for compact fingerprint tables.
    fingerprint_profile: crate::profile_v2::CacheOwnerCounters,
}

impl FrontCodedFingerprintsStore {
    /// Returns `key`'s published resident [`FingerprintRuns`] straight from
    /// the runs slot, with no decode, no table, and no IO, so warm runs stay
    /// reachable after the fingerprint table was evicted. Returns `None`
    /// when no runs are resident.
    #[must_use]
    pub fn resident_runs(&self, key: FlatDictKey) -> Option<Arc<FingerprintRuns>> {
        let mut state = lock_fingerprint_store(&self.state);
        match &state.touch(key, FingerprintSlotKind::Runs)?.value {
            ResidentFingerprintValue::Runs(runs) => Some(Arc::clone(runs)),
            ResidentFingerprintValue::Fp128(_) | ResidentFingerprintValue::Derived(_) => None,
        }
    }

    /// Test census of the resident store:
    /// `(runs builds ever elected, resident runs slots, resident table slots)`.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn census(&self) -> (u64, usize, usize) {
        let state = lock_fingerprint_store(&self.state);
        let count = |kind| state.entries.keys().filter(|(_, k)| *k == kind).count();
        (
            state.next_flight,
            count(FingerprintSlotKind::Runs),
            count(FingerprintSlotKind::Fp128),
        )
    }

    /// Returns any resident fingerprint table slot's entry, for borrower
    /// lifetime tests that pin one across eviction.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn any_resident_table(&self) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        lock_fingerprint_store(&self.state)
            .entries
            .values()
            .find_map(ResidentFingerprintSlot::fp128)
            .map(Arc::clone)
    }

    /// Test eviction of every resident fingerprint table slot, keeping the
    /// runs slots; returns the slots evicted.
    #[cfg(any(test, feature = "test-support"))]
    pub fn evict_tables(&self) -> usize {
        let evicted: Vec<_> = lock_fingerprint_store(&self.state)
            .entries
            .extract_if(|(_, kind), _| *kind == FingerprintSlotKind::Fp128)
            .collect();
        evicted.len()
    }

    /// Creates an empty ledger-governed fingerprint store whose tables, runs,
    /// map capacity, and flights never charge more than `limit_bytes`
    /// combined, counting evicted backing a borrower still pins.
    #[must_use]
    pub fn with_limit(limit_bytes: usize) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(
                FrontCodedFingerprintsStoreState::new(limit_bytes),
            )),
            front_coded_profile: crate::profile_v2::CacheOwnerCounters::new(),
            fingerprint_profile: crate::profile_v2::CacheOwnerCounters::new(),
        }
    }

    /// Captures cumulative v2 profile snapshots for [`CacheOwner::FrontCoded`]
    /// and [`CacheOwner::Fingerprint`].
    #[must_use]
    pub fn profile_snapshots(
        &self,
    ) -> (
        crate::profile_v2::CacheOwnerCounterSnapshot,
        crate::profile_v2::CacheOwnerCounterSnapshot,
    ) {
        let retained = u64::try_from(lock_fingerprint_store(&self.state).map_reserved_bytes)
            .unwrap_or(u64::MAX);
        (
            self.front_coded_profile.snapshot(retained),
            self.fingerprint_profile.snapshot(retained),
        )
    }

    /// Creates an empty fingerprint store bounded only by the ledger.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(usize::MAX)
    }

    /// Returns the conservative `hashbrown` power-of-two bucket + control-byte
    /// allocation size for `cap` entries.
    pub const fn map_capacity_bytes(cap: usize) -> usize {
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
    pub const fn entry_charged_bytes(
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
    pub fn get(&self, key: FlatDictKey) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        let entry = lock_fingerprint_store(&self.state)
            .touch(key, FingerprintSlotKind::Fp128)
            .and_then(|slot| slot.fp128().map(Arc::clone));
        let Some(entry) = entry else {
            self.front_coded_profile.record_miss();
            self.fingerprint_profile.record_miss();
            return None;
        };
        self.front_coded_profile.record_hit();
        self.fingerprint_profile.record_hit();
        #[cfg(any(test, feature = "test-support"))]
        crate::storage::dictionary::diagnostics::record_warm_resident_reuse(entry.table_identity());
        Some(entry)
    }

    /// Returns the resident [`ChargedByteLengths`] owner for `key` (updating
    /// its LRU tick) without recording a full fingerprint-table warm reuse.
    pub fn get_charged_byte_lengths(&self, key: FlatDictKey) -> Option<Arc<ChargedByteLengths>> {
        let mut guard = lock_fingerprint_store(&self.state);
        let entry = guard.touch(key, FingerprintSlotKind::Fp128)?.fp128()?;
        Some(Arc::clone(&entry.byte_lengths))
    }

    /// Returns the admission epoch a fingerprint-table build captures before
    /// it starts; [`Self::insert_governed`] refuses the table once a clear or
    /// retirement has advanced it.
    pub fn admission_epoch(&self) -> u64 {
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
    pub fn insert_governed(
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
                    strictly_byte_sorted: entry.strictly_byte_sorted,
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
                let retained = u64::try_from(guard.map_reserved_bytes).unwrap_or(u64::MAX);
                drop(guard);
                self.front_coded_profile.record_admission();
                self.front_coded_profile.observe_retained_bytes(retained);
                self.fingerprint_profile.record_admission();
                self.fingerprint_profile.observe_retained_bytes(retained);
                #[cfg(any(test, feature = "test-support"))]
                crate::storage::dictionary::diagnostics::record_resident_table_insert(table_id);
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
    pub fn clear(&self) {
        self.drain(false);
    }

    /// Permanently retires this store for a retiring Oracle owner: drains it
    /// as [`Self::clear`] does and fences every later lookup, election,
    /// reservation, and publication, so a borrower that begins preparation
    /// afterwards keeps its query-scoped table and leaves nothing charged.
    pub fn retire(&self) {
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
    pub fn retire_where(&self, mut dead: impl FnMut(&FlatDictKey) -> bool) {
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
}

#[cfg(any(test, feature = "test-support"))]
impl Default for FrontCodedFingerprintsStore {
    /// Creates an empty store bounded only by the ledger, identical to
    /// [`FrontCodedFingerprintsStore::new`].
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the process-level bounded cross-query [`OpenedVortexFileCache`].
pub fn opened_vortex_file_cache() -> &'static OpenedVortexFileCache {
    /// Process-wide singleton backing [`opened_vortex_file_cache`].
    static CACHE: OnceLock<OpenedVortexFileCache> = OnceLock::new();
    CACHE.get_or_init(OpenedVortexFileCache::new)
}

/// Evicts every entry owned by `owner` from the process-wide opened-file cache
/// and flushes pending maintenance synchronously.
pub fn invalidate_opened_files_for_owner(owner: &Arc<FileMetadataCache>) {
    opened_vortex_file_cache().invalidate_owner_and_sync(owner);
}

/// Fences `owner` for its retiring Oracle and evicts its entries from the
/// process-wide opened-file cache; a later insert for `owner` is dropped.
pub fn retire_opened_files_for_owner(owner: &Arc<FileMetadataCache>) {
    opened_vortex_file_cache().retire_owner_and_sync(owner);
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
pub fn segment_cache_key_for_meta(meta: &ObjectMeta) -> (ObjectIdentity, Arc<str>) {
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
pub fn warehouse_object_identity(path: &str) -> ObjectIdentity {
    segment_cache_key_for_meta(&PartitionedFile::new(path, 0).object_meta).0
}

#[cfg(test)]
mod opened_file_cache_tests {
    use std::sync::{Arc, OnceLock};

    use arrow::array::{Int64Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::execution::cache::cache_manager::{CacheManager, CacheManagerConfig};
    use object_store::path::Path;
    use vortex_datafusion::CachedVortexMetadata;
    use wyrd_spec::DataTenantId;

    use super::{CachedOpenedVortexFile, FileMetadataCache, OpenedVortexFileCache};
    use crate::vortex::tests::{open, write_sealed};

    /// Builds a validated [`CachedOpenedVortexFile`] bound to `owner` and `size`.
    fn entry_for(
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
        size: u64,
    ) -> Arc<CachedOpenedVortexFile> {
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1_i64, 2]))],
        )
        .expect("batch");
        let bytes = write_sealed(&batch, &[], tenant);
        let file = Arc::new(open(bytes));
        let file_metadata: Arc<dyn datafusion::execution::cache::cache_manager::FileMetadata> =
            Arc::new(CachedVortexMetadata::new(&file));
        let sizing_summary =
            crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());
        let object_meta = PartitionedFile::new(path.to_owned(), size).object_meta;
        Arc::new(CachedOpenedVortexFile {
            file,
            file_metadata,
            storage_schema: schema,
            sizing_summary,
            dict_slice_coords: Arc::from([]),
            object_meta,
            store: None,
            owner: Arc::downgrade(owner),
            charged_bytes: 1_024,
            prepared_index: Arc::new(OnceLock::new()),
            reservation: None,
        })
    }

    /// Proves [`OpenedVortexFileCache::insert_if_absent`] declines to overwrite
    /// a resident same-owner, same-size entry under the write lock while
    /// replacing a stale-size entry.
    ///
    /// # Panics
    ///
    /// Panics if `insert_if_absent` overwrites the existing entry, fails to
    /// insert into an empty slot, or fails to replace a stale-size slot.
    #[test]
    fn insert_if_absent_preserves_existing_same_owner_entry() {
        let cache = OpenedVortexFileCache::new();
        let owner = CacheManager::try_new(&CacheManagerConfig::default())
            .expect("cache manager")
            .get_file_metadata_cache();
        let tenant = DataTenantId::new_v7();
        let path_str = "tenant/table/part-0.vortex";
        let path = Path::from(path_str);

        let first = entry_for(&owner, path_str, tenant, 4_096);
        let second = entry_for(&owner, path_str, tenant, 4_096);
        assert!(!Arc::ptr_eq(&first, &second));

        assert!(cache.insert_if_absent(&owner, &path, tenant, 4_096, Arc::clone(&first)));
        assert!(
            !cache.insert_if_absent(&owner, &path, tenant, 4_096, Arc::clone(&second)),
            "same-owner same-size entry must not be overwritten"
        );
        let resident = cache
            .get_for_owner(&owner, &path, tenant)
            .expect("resident entry");
        assert!(
            Arc::ptr_eq(&resident, &first),
            "existing entry pointer must remain untouched"
        );

        let newer = entry_for(&owner, path_str, tenant, 8_192);
        assert!(
            cache.insert_if_absent(&owner, &path, tenant, 8_192, Arc::clone(&newer)),
            "different-size entry must replace stale slot"
        );
        let replaced = cache
            .get_for_owner(&owner, &path, tenant)
            .expect("replaced entry");
        assert!(Arc::ptr_eq(&replaced, &newer));
    }
}
