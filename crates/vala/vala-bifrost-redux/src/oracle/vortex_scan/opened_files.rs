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
}

/// Bounded, ledger-charged cross-query cache of validated [`VortexFile`]s and
/// their [`CachedVortexMetadata`] handles, keyed strictly by
/// `(normalized_path, DataTenantId)`.
struct OpenedVortexFileCache {
    /// Cached opened files weighed by `charged_bytes`.
    entries: mini_moka::sync::Cache<(String, DataTenantId), Arc<CachedOpenedVortexFile>>,
}

impl OpenedVortexFileCache {
    /// Creates an empty bounded cache up to [`OPENED_VORTEX_FILE_CACHE_BYTES`].
    fn new() -> Self {
        let entries = mini_moka::sync::Cache::builder()
            .max_capacity(OPENED_VORTEX_FILE_CACHE_BYTES)
            .weigher(|_, entry: &Arc<CachedOpenedVortexFile>| {
                u32::try_from(entry.charged_bytes).unwrap_or(u32::MAX)
            })
            .build();
        Self { entries }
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
    /// belongs to `owner`, using a zero-atomic pointer comparison against the
    /// live `owner` `Arc`.
    fn get_for_owner_str(
        &self,
        owner: &Arc<FileMetadataCache>,
        path: &str,
        tenant: DataTenantId,
    ) -> Option<Arc<CachedOpenedVortexFile>> {
        let entry = self.entries.get(&(path.to_owned(), tenant))?;
        // `owner` is a live `&Arc`, and `entry.owner` holds a `Weak` keeping its
        // `ArcInner` allocation address unique until dropped, so pointer equality
        // is exact without bumping `owner`'s weak refcount across cores.
        if std::ptr::eq(entry.owner.as_ptr(), Arc::as_ptr(owner)) {
            Some(entry)
        } else {
            None
        }
    }

    /// Inserts a validated `entry` for `(path, tenant)`.
    fn insert(&self, path: &Path, tenant: DataTenantId, entry: Arc<CachedOpenedVortexFile>) {
        self.entries
            .insert((path.as_ref().to_owned(), tenant), entry);
    }

    /// Evicts one `(path, tenant)` entry and flushes pending maintenance so
    /// tests can verify shared-owner reservation lifetime deterministically.
    #[cfg(test)]
    fn invalidate_and_sync(&self, path: &Path, tenant: DataTenantId) {
        use mini_moka::sync::ConcurrentCacheExt as _;

        self.entries.invalidate(&(path.as_ref().to_owned(), tenant));
        self.entries.sync();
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
    /// Original front-coded source array retained for O(1) deferred
    /// single-block exact-byte resolution on collision or Top-K winner emission.
    raw_encoded: vortex::array::ArrayRef,
    /// First dictionary code whose valid entry is `""`, if any.
    empty_code: Option<u32>,
    /// Additional dictionary codes whose valid entry is `""`, if duplicates exist.
    extra_empty_codes: Option<Arc<[u32]>>,
    /// Exact retained byte weight for this resident entry (table + compressed
    /// source + resident struct + `Arc` header + slot metadata).
    #[cfg(test)]
    charged_bytes: usize,
    /// Oracle metadata ledger reservation released when the cache and every
    /// warm borrower drop their `Arc<ResidentFrontCodedFingerprints>`.
    _reservation: MetadataReservation,
}

/// Internal LRU slot inside [`FrontCodedFingerprintsStore`].
struct ResidentFingerprintSlot {
    /// Resident fingerprint entry holding its [`MetadataReservation`].
    entry: Arc<ResidentFrontCodedFingerprints>,
    /// Monotonic access tick for LRU eviction when `OracleMetadataResources`
    /// refuses a new admission under memory pressure.
    last_access: u64,
}

/// Mutable state owned directly by an [`ImmutableFileCache`]'s
/// [`FrontCodedFingerprintsStore`].
struct FrontCodedFingerprintsStoreState {
    /// Resident entries keyed by [`FlatDictKey`].
    entries: HashMap<FlatDictKey, ResidentFingerprintSlot>,
    /// Oracle metadata ledger reservation covering `entries`'s backing
    /// `hashbrown` bucket and control-byte capacity.
    map_reservation: Option<MetadataReservation>,
    /// Currently reserved `entries` map capacity byte charge.
    map_reserved_bytes: usize,
    /// Monotonic access counter for LRU ordering.
    clock: u64,
}

/// Per-[`ImmutableFileCache`] ledger-governed cross-query store of immutable
/// 16-byte-per-code front-coded dictionary fingerprint tables.
///
/// Owned directly as a field on [`ImmutableFileCache`] (with zero global outer
/// map), so clearing or dropping an [`ImmutableFileCache`] deterministically
/// releases all resident entries, `HashMap` bucket capacity, and
/// [`MetadataReservation`]s without waiting for any subsequent cache operation.
/// Every resident entry and `HashMap` capacity growth holds an exact
/// [`MetadataReservation`] from [`OracleMetadataResources`]; under memory
/// pressure, least-recently-used entries are evicted and their reservations
/// dropped before retrying admission.
pub(crate) struct FrontCodedFingerprintsStore {
    /// Synchronized LRU table of governed resident entries.
    state: std::sync::Mutex<FrontCodedFingerprintsStoreState>,
}

impl FrontCodedFingerprintsStore {
    /// Creates an empty ledger-governed fingerprint store.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(FrontCodedFingerprintsStoreState {
                entries: HashMap::new(),
                map_reservation: None,
                map_reserved_bytes: 0,
                clock: 0,
            }),
        }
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
                std::mem::size_of::<(FlatDictKey, ResidentFingerprintSlot)>().saturating_add(1),
            )
            .saturating_add(16)
    }

    /// Computes exact resident byte charge for one entry (fingerprint table +
    /// compressed source array + resident struct + `Arc` header + slot).
    const fn entry_charged_bytes(table_bytes: usize, raw_nbytes: usize) -> usize {
        table_bytes
            .saturating_add(raw_nbytes)
            .saturating_add(std::mem::size_of::<ResidentFrontCodedFingerprints>())
            .saturating_add(std::mem::size_of::<usize>().saturating_mul(2))
            .saturating_add(std::mem::size_of::<ResidentFingerprintSlot>())
    }

    /// Returns the resident fingerprint entry for `key`, updating its LRU tick.
    fn get(&self, key: FlatDictKey) -> Option<Arc<ResidentFrontCodedFingerprints>> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_tick = guard.clock.wrapping_add(1);
        guard.clock = next_tick;
        let slot = guard.entries.get_mut(&key)?;
        slot.last_access = next_tick;
        Some(Arc::clone(&slot.entry))
    }

    /// Evicts the least-recently-used resident entry, resetting `entries` and
    /// dropping `map_reservation` if the store becomes empty, and returns
    /// `true` if an entry was evicted.
    fn evict_one_lru(state: &mut FrontCodedFingerprintsStoreState) -> bool {
        let victim = state
            .entries
            .iter()
            .min_by_key(|(_, slot)| slot.last_access)
            .map(|(&k, _)| k);
        let Some(victim_key) = victim else {
            return false;
        };
        let evicted = state.entries.remove(&victim_key);
        drop(evicted);
        if state.entries.is_empty() {
            state.entries = HashMap::new();
            state.map_reservation = None;
            state.map_reserved_bytes = 0;
        }
        true
    }

    /// Admits `(table, raw_encoded)` under `resources`, charging both the entry
    /// and any `HashMap` capacity growth against
    /// [`OracleMetadataResources::try_reserve_metadata`].
    ///
    /// Evicts least-recently-used entries under memory pressure; if the ledger
    /// still refuses admission, skips cross-query caching cleanly so the active
    /// query proceeds with its query-pool entry.
    fn insert_governed(
        &self,
        key: FlatDictKey,
        table: Arc<DictFingerprintTable>,
        raw_encoded: vortex::array::ArrayRef,
        empty_code: Option<u32>,
        extra_empty_codes: Option<Arc<[u32]>>,
        resources: &OracleMetadataResources,
    ) {
        let extra_empty_bytes = extra_empty_codes
            .as_deref()
            .map_or(0, |s| s.len().saturating_mul(std::mem::size_of::<u32>()));
        let charged_bytes = Self::entry_charged_bytes(
            table.retained_bytes().saturating_add(extra_empty_bytes),
            usize::try_from(raw_encoded.nbytes()).unwrap_or(0),
        );
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.entries.contains_key(&key) {
            return;
        }

        // Reserve entry bytes first, evicting LRU entries if the ledger is full.
        let entry_reservation = loop {
            if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                break res;
            }
            if !Self::evict_one_lru(&mut guard) {
                return;
            }
        };

        // Ensure HashMap capacity growth is charged to `resources` BEFORE
        // growing the map.
        if guard.entries.len() >= guard.entries.capacity() {
            let next_cap = guard.entries.capacity().saturating_mul(2).max(8);
            let next_map_bytes = Self::map_capacity_bytes(next_cap);
            let new_map_res = loop {
                if let Ok(res) = resources.try_reserve_metadata(next_map_bytes) {
                    break res;
                }
                if !Self::evict_one_lru(&mut guard) {
                    drop(entry_reservation);
                    return;
                }
            };
            let needed = next_cap.saturating_sub(guard.entries.len());
            guard.entries.reserve(needed);
            guard.map_reservation = Some(new_map_res);
            guard.map_reserved_bytes = next_map_bytes;
        }

        let next_tick = guard.clock.wrapping_add(1);
        guard.clock = next_tick;
        guard.entries.insert(
            key,
            ResidentFingerprintSlot {
                entry: Arc::new(ResidentFrontCodedFingerprints {
                    table,
                    raw_encoded,
                    empty_code,
                    extra_empty_codes,
                    #[cfg(test)]
                    charged_bytes,
                    _reservation: entry_reservation,
                }),
                last_access: next_tick,
            },
        );
    }

    /// Clears every resident entry and releases the backing `HashMap` capacity
    /// and [`MetadataReservation`]s synchronously outside the lock.
    pub(crate) fn clear(&self) {
        let (drained_entries, drained_map_res) = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entries = std::mem::take(&mut guard.entries);
            let map_res = guard.map_reservation.take();
            guard.map_reserved_bytes = 0;
            (entries, map_res)
        };
        drop(drained_entries);
        drop(drained_map_res);
    }

    /// Returns the total resident bytes (entries + `HashMap` capacity)
    /// currently charged by this store.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_bytes(&self) -> usize {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries_bytes: usize = guard
            .entries
            .values()
            .map(|slot| slot.entry.charged_bytes)
            .sum();
        entries_bytes.saturating_add(guard.map_reserved_bytes)
    }

    /// Returns the number of resident fingerprint entries currently cached.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resident_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }
}

/// Returns the process-level bounded cross-query [`OpenedVortexFileCache`].
fn opened_vortex_file_cache() -> &'static OpenedVortexFileCache {
    /// Process-wide singleton backing [`opened_vortex_file_cache`].
    static CACHE: OnceLock<OpenedVortexFileCache> = OnceLock::new();
    CACHE.get_or_init(OpenedVortexFileCache::new)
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
    /// Authenticated tenant scoping every [`OpenedVortexFileCache`] lookup.
    tenant: DataTenantId,
}

impl Cache<Path, CachedFileMetadataEntry> for OpenedFileMetadataCache {
    /// Returns the cached entry from [`OpenedVortexFileCache`] for
    /// `(key, self.tenant)` if present, otherwise delegates to `self.inner`.
    fn get(&self, key: &Path) -> Option<CachedFileMetadataEntry> {
        if let Some(entry) = opened_vortex_file_cache().get_for_owner(&self.inner, key, self.tenant)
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
            .is_some()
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
    /// Recursively walks a column layout tree and records `(object, segment_id)`
    /// coordinates for every leaf segment under each `Dict` values child.
    fn walk_col(
        layout: &vortex::layout::LayoutRef,
        col_id: u32,
        object: ObjectIdentity,
        slice_idx: &mut u32,
        out: &mut Vec<DictSliceCoordEntry>,
    ) {
        if layout.is::<DictLayoutTag>() {
            let current_slice = *slice_idx;
            *slice_idx = slice_idx.saturating_add(1);
            if let Ok(children) = layout.children()
                && let Some(values_layout) = children.first()
            {
                for leaf in values_layout.depth_first_traversal().flatten() {
                    for seg_id in leaf.segment_ids() {
                        out.push(((object, *seg_id), (col_id, current_slice)));
                    }
                }
            }
            return;
        }
        if let Ok(children) = layout.children() {
            for child in children {
                walk_col(&child, col_id, object, slice_idx, out);
            }
        }
    }

    /// Recursively unwraps enclosing `Chunked` or `Zoned` root wrappers until
    /// reaching a `Struct` (or top-level column container) and walks each
    /// column with persistent per-column slice indices.
    fn walk_root(
        layout: &vortex::layout::LayoutRef,
        sealed_schema: Option<&arrow::datatypes::Schema>,
        object: ObjectIdentity,
        col_slice_indices: &mut HashMap<u32, u32>,
        out: &mut Vec<DictSliceCoordEntry>,
    ) {
        if layout.is::<ChunkedLayoutTag>() {
            if let Ok(children) = layout.children() {
                for child in children {
                    walk_root(&child, sealed_schema, object, col_slice_indices, out);
                }
            }
            return;
        }
        if layout.is::<ZonedLayoutTag>() {
            if let Ok(children) = layout.children()
                && let Some(data_child) = children.first()
            {
                walk_root(data_child, sealed_schema, object, col_slice_indices, out);
            }
            return;
        }
        let Ok(cols) = layout.children() else {
            return;
        };
        if layout.is::<StructLayoutTag>() || !cols.is_empty() {
            for (idx, col_layout) in cols.iter().enumerate() {
                let col_id = sealed_schema
                    .and_then(|s| s.fields().get(idx))
                    .and_then(|f| f.metadata().get(crate::tables::fields::PARQUET_FIELD_ID))
                    .and_then(|raw| raw.parse::<u32>().ok())
                    .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX));
                let slice_idx = col_slice_indices.entry(col_id).or_insert(0);
                walk_col(col_layout, col_id, object, slice_idx, out);
            }
        }
    }

    #[cfg(test)]
    COLLECT_DICT_SLICE_COORDS_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut out = Vec::new();
    let mut col_slice_indices = HashMap::new();
    walk_root(
        root_layout,
        sealed_schema,
        object,
        &mut col_slice_indices,
        &mut out,
    );
    out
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
        path: &str,
        vortex_file: &VortexFile,
        sealed_schema: Option<&arrow::datatypes::Schema>,
    ) -> DataFusionResult<Option<Arc<ChargedEntry<PreparedFileIndex>>>> {
        let Some(file_cache) = self.immutable_file_cache.as_ref() else {
            return Ok(None);
        };
        let key = PreparedIndexKey {
            tenant_id: self.tenant,
            object: ObjectIdentity::from_path(path, None),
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
        // Object-store segment reads may be admitted into the long-lived
        // node-wide `RangeCache`, so allocate them from the static/global
        // allocator rather than the per-query decode `RecyclingBufferAllocator`
        // (preventing cached segments from pinning a finished query's recycler).
        let inner = Arc::new(ObjectStoreReadAt::new_with_allocator(
            Arc::clone(&self.store),
            file.path().clone(),
            session.handle(),
            vortex::array::memory::BufferAllocatorRef::statically_allocated(),
        ));
        let path_hash = *blake3::hash(file.path().as_ref().as_bytes()).as_bytes();
        Ok(Arc::new(StaleMarkingReads {
            inner,
            ranges: self.ranges.clone(),
            cache_writes: self.cache_writes,
            path_hash,
        }))
    }

    /// The node's byte cache for `file`'s segments when the leaf reads
    /// warehouse objects; staged runs read every segment from disk.
    fn segment_cache(&self, file: &PartitionedFile) -> Option<Arc<dyn SegmentCache>> {
        if self.ranges.is_none() && self.immutable_file_cache.is_none() {
            return None;
        }
        let path_str = file.path().as_ref();
        Some(Arc::new(CachedSegments {
            cache: self.ranges.clone(),
            immutable_file_cache: self.immutable_file_cache.clone(),
            tenant: Some(self.tenant),
            object: ObjectIdentity::from_path(path_str, None),
            path: Arc::from(path_str),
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
        if let Some(cache) = &self.metadata_cache
            && let Some(cached) = opened_vortex_file_cache().get(
                cache,
                file.path(),
                self.tenant,
                file.object_meta.size,
            )
        {
            self.register_dict_slice_entries(cached.dict_slice_coords());
            // Prepare using the live governed `vortex_file` (not the cache-only
            // `cached.file()` sizing handle) so uncached zoned statistics
            // segments are fetched and published onto the shared opened-file
            // metadata for all consumers.
            if cached.prepared_index().is_none()
                && let Some(prepared) = self
                    .ensure_prepared_index(
                        file.path().as_ref(),
                        vortex_file,
                        Some(cached.storage_schema().as_ref()),
                    )
                    .await?
            {
                cached.attach_prepared_index(prepared);
            }
            return Ok(Some(Arc::clone(cached.storage_schema())));
        }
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
        let dict_slice_coords: Arc<[DictSliceCoordEntry]> = collect_dict_slice_coords(
            vortex_file.footer().layout(),
            Some(schema.as_ref()),
            ObjectIdentity::from_path(file.path().as_ref(), None),
        )
        .into();
        self.register_dict_slice_entries(&dict_slice_coords);
        let prepared_index = self
            .ensure_prepared_index(file.path().as_ref(), vortex_file, Some(schema.as_ref()))
            .await?;
        if let Some(cache) = &self.metadata_cache {
            // Rebind the cached sizing handle onto the process-wide
            // `oracle_vortex_session()` so `opened_vortex_file_cache()` never
            // pins a query's forked `VortexSession` (or its per-query
            // `RecyclingBufferAllocator` / `VortexAttemptContext`).
            let sizing_segment_source: Arc<dyn SegmentSource> = match &self.ranges {
                Some(ranges) => {
                    let path_str = file.path().as_ref();
                    Arc::new(CacheOnlySegments {
                        cache: Arc::clone(ranges),
                        immutable_file_cache: self.immutable_file_cache.clone(),
                        tenant: Some(self.tenant),
                        object: ObjectIdentity::from_path(path_str, None),
                        path: Arc::from(path_str),
                    })
                }
                None => vortex_file.segment_source(),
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
                &storage_schema,
                &sizing_summary,
                &dict_slice_coords,
            );
            let reservation = match &self.metadata_resources {
                Some(resources) => {
                    if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                        Some(Arc::new(res))
                    } else {
                        metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                        return Ok(Some(storage_schema));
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
                    storage_schema: Arc::clone(&storage_schema),
                    sizing_summary,
                    dict_slice_coords,
                    object_meta: file.object_meta.clone(),
                    owner: Arc::downgrade(cache),
                    charged_bytes,
                    prepared_index: prepared_slot,
                    _reservation: reservation,
                }),
            );
        }
        Ok(Some(storage_schema))
    }
}
