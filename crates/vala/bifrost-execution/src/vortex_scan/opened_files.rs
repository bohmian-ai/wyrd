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

/// Evicts one `(path, tenant)` entry from the process-wide opened-file cache
/// and flushes pending maintenance synchronously.
#[cfg(any(test, feature = "test-support"))]
pub fn invalidate_opened_vortex_file_and_sync(path: &Path, tenant: DataTenantId) {
    opened_vortex_file_cache().invalidate_and_sync(path, tenant);
}

/// Least bytes the footer-level facts of `footer`'s file retain, before they
/// are built.
fn estimate_file_facts_bytes(footer: &vortex::file::Footer) -> usize {
    let columns = footer
        .dtype()
        .as_struct_fields_opt()
        .map_or(1, vortex::array::dtype::StructFields::nfields);
    std::mem::size_of::<PreparedFileIndex>()
        .saturating_add(columns.saturating_mul(std::mem::size_of::<PreparedColumnStats>()))
}

/// Publishes the footer-level facts of the validated file `key` names, or
/// returns the resident ones, without reading any segment.
///
/// Returns `None` when the cache refuses them.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires while another
/// caller publishes them.
async fn publish_file_facts(
    file_cache: &ImmutableFileCache,
    key: PreparedIndexKey,
    footer: &vortex::file::Footer,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<Arc<ChargedEntry<PreparedFileIndex>>>> {
    let estimated = estimate_file_facts_bytes(footer);
    match file_cache
        .try_get_or_insert_prepared_index_async(key, estimated, cancel, || async {
            Ok::<_, std::convert::Infallible>(build_prepared_file_facts(footer, sealed_schema))
        })
        .await
    {
        Ok(CacheAdmissionOutcome::Cached(entry)) => Ok(Some(entry)),
        Ok(CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused) => Ok(None),
        Err(CacheAdmissionError::Cancelled) => Err(DataFusionError::Execution(
            "prepared index preparation cancelled".to_owned(),
        )),
        Err(CacheAdmissionError::Build(never)) => match never {},
    }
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

/// What [`CachedVortexMetadata`]'s `memory_size` reports for `file` (footer
/// and seal metadata segments), before one is built.
fn estimate_vortex_metadata_bytes(file: &VortexFile) -> usize {
    let segments = file.loaded_metadata().into_iter().flat_map(|all| all.iter());
    file.footer()
        .approx_byte_size()
        .unwrap_or(64 * 1024)
        .saturating_add(segments.map(|(key, bytes)| key.len() + bytes.len()).sum())
}

/// Estimates actual retained metadata bytes for one [`CachedOpenedVortexFile`].
///
/// Starts from `metadata_bytes`, what its [`CachedVortexMetadata`] retains, and
/// adds the sealed Arrow schema allocation, the entry's fixed inline struct
/// size (which already includes `VortexFileSizingSummary`), `sizing_summary`'s
/// heap allocations, and the cached dictionary-slice coordinate table.
fn estimate_opened_file_bytes(
    metadata_bytes: usize,
    storage_schema: &SchemaRef,
    sizing_summary: &crate::vortex::evidence::VortexFileSizingSummary,
    dict_slice_coords: &[DictSliceCoordEntry],
) -> usize {
    std::mem::size_of::<CachedOpenedVortexFile>()
        .saturating_add(metadata_bytes)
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
    /// Shared once-cell publishing the file's [`PreparedFileIndex`] facts to
    /// opener consumers.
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
            let object_meta = entry.object_meta().clone();
            return Some(CachedFileMetadataEntry::new(
                object_meta,
                Arc::clone(entry.file_metadata()),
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
    if layout.is::<DictLayoutTag>()
        || layout.is::<vortex::layout::layouts::dict::IndexedDict>()
    {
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
///
/// Only populated under `test` / `test-support`; production builds compile out
/// all 11 atomic fields so scan hot paths perform zero lifecycle atomic writes.
#[derive(Debug, Default)]
pub struct ScanLifecycleCounters {
    /// Number of underlying `VortexReadAt` readers constructed.
    #[cfg(any(test, feature = "test-support"))]
    reader_creations: std::sync::atomic::AtomicU64,
    /// Number of `validate_file` calls executed for fresh file opens.
    #[cfg(any(test, feature = "test-support"))]
    validated_file_creations: std::sync::atomic::AtomicU64,
    /// Number of cold or generation-changed `VortexSeal::read_schema` runs.
    #[cfg(any(test, feature = "test-support"))]
    seal_validations: std::sync::atomic::AtomicU64,
    /// Number of segment-source bindings constructed during file opens.
    #[cfg(any(test, feature = "test-support"))]
    source_creations: std::sync::atomic::AtomicU64,
    /// Number of per-range batch streams constructed.
    #[cfg(any(test, feature = "test-support"))]
    stream_creations: std::sync::atomic::AtomicU64,
    /// Number of ranges scheduled onto scan workers.
    #[cfg(any(test, feature = "test-support"))]
    range_schedulings: std::sync::atomic::AtomicU64,
    /// Number of ranges that built a new stream or reader on an already
    /// anchored live file.
    #[cfg(any(test, feature = "test-support"))]
    resident_rebinds: std::sync::atomic::AtomicU64,
    /// Number of contiguous windows installed on an already running retained
    /// reader, building nothing.
    #[cfg(any(test, feature = "test-support"))]
    in_place_advances: std::sync::atomic::AtomicU64,
    /// Number of currently anchored live sources held by [`LiveScanRangeOpener`].
    #[cfg(any(test, feature = "test-support"))]
    active_live_sources: std::sync::atomic::AtomicUsize,
    /// Number of currently active [`LiveScanBatchStream`] range streams.
    #[cfg(any(test, feature = "test-support"))]
    active_range_streams: std::sync::atomic::AtomicUsize,
    /// Cumulative bytes returned by underlying object-store reads.
    #[cfg(any(test, feature = "test-support"))]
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

#[cfg(any(test, feature = "test-support"))]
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
/// optional weak [`FileMetadataCache`] handle and segment caches on a forked
/// scan [`VortexSession`].
#[derive(Clone, Debug)]
struct VortexScanLifecycleSession {
    /// Owning authenticated tenant for this scan source.
    tenant: DataTenantId,
    /// Separate lifecycle counters for this scan source.
    #[cfg(any(test, feature = "test-support"))]
    counters: Arc<ScanLifecycleCounters>,
    /// Weak handle to the owning [`FileMetadataCache`] for zero-allocation
    /// lookup in [`OpenedVortexFileCache`].
    metadata_cache: Option<Weak<FileMetadataCache>>,
    /// Node byte-range/segment cache for warehouse reads.
    ranges: Option<Arc<RangeCache>>,
    /// Unified tenant-isolated Layer-1 unwrapped segment cache.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Whether cold segment misses should admit raw bytes into `ranges`.
    cache_writes: bool,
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
    #[cfg(any(test, feature = "test-support"))]
    counters: Option<Arc<ScanLifecycleCounters>>,
}

impl LiveScanBatchStream {
    /// Wraps `inner` without lifecycle-counter tracking (used by tests).
    #[cfg(test)]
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
    #[cfg(any(test, feature = "test-support"))]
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

    /// Wraps `inner` with zero lifecycle-counter overhead in production builds.
    #[cfg(not(any(test, feature = "test-support")))]
    #[must_use]
    fn from_stream(
        inner: futures_util::stream::BoxStream<
            'static,
            DataFusionResult<vortex_datafusion::VortexScanBatch>,
        >,
    ) -> Self {
        Self { inner }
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

#[cfg(any(test, feature = "test-support"))]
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
    #[cfg(any(test, feature = "test-support"))]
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
            #[cfg(any(test, feature = "test-support"))]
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
        #[cfg(any(test, feature = "test-support"))]
        let counters = if matches_retained {
            self.anchor_counters.clone()
        } else {
            source
                .vortex_session()
                .get_opt::<VortexScanLifecycleSession>()
                .map(|s| Arc::clone(&s.counters))
        };
        #[cfg(any(test, feature = "test-support"))]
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
                #[cfg(any(test, feature = "test-support"))]
                if let Some(c) = counters.as_ref() {
                    c.record_live_source_acquired();
                    self.anchor_counters = Some(Arc::clone(c));
                }
            }
            (stream, false)
        };
        #[cfg(any(test, feature = "test-support"))]
        if let Some(counters) = counters.as_ref() {
            counters.record_stream_creation();
            if rebound {
                counters.record_resident_rebind();
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        let stream = LiveScanBatchStream::tracked(raw_stream, counters);
        #[cfg(not(any(test, feature = "test-support")))]
        let stream = LiveScanBatchStream::from_stream(raw_stream);
        Ok((stream, rebound))
    }

    /// Drops any retained file scan handle immediately.
    pub fn release(&mut self) {
        self.anchored_identity = None;
        self.retained_scan = None;
        #[cfg(any(test, feature = "test-support"))]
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
    /// Optional decoded dictionary cache also indexing dictionary slice coordinates.
    decoded_onpair_cache: Option<Arc<DecodedOnPairCache>>,
    /// Shared dictionary value segment -> `(col_id, dict_slice_id)` map.
    dict_slices: Arc<RwLock<HashMap<DictSliceSegmentKey, DictSliceCoords>>>,
    /// Per-attempt cancellation and execution-pool context.
    attempt: Arc<VortexAttemptContext>,
    /// Oracle metadata memory root for charging cached opened-file entries.
    metadata_resources: Option<OracleMetadataResources>,
    /// Separate scan lifecycle counters attached to this source.
    #[cfg(any(test, feature = "test-support"))]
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

    /// Returns `object`'s footer-level facts, publishing them for this tenant
    /// under the attempt's cancellation token when they are not resident.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if the query attempt is cancelled
    /// while another caller publishes them.
    async fn ensure_prepared_index(
        &self,
        object: ObjectIdentity,
        vortex_file: &VortexFile,
        sealed_schema: Option<&arrow::datatypes::Schema>,
    ) -> DataFusionResult<Option<Arc<ChargedEntry<PreparedFileIndex>>>> {
        let Some(file_cache) = self.immutable_file_cache.as_ref() else {
            return Ok(None);
        };
        publish_file_facts(
            file_cache,
            PreparedIndexKey {
                tenant_id: self.tenant,
                object,
            },
            vortex_file.footer(),
            sealed_schema,
            Some(&self.attempt.cancellation_token()),
        )
        .await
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
        let sizing_segment_source: Arc<dyn SegmentSource> = if self.ranges.is_some()
            || self.immutable_file_cache.is_some()
        {
            Arc::new(CacheOnlySegments {
                cache: self.ranges.clone(),
                immutable_file_cache: self.immutable_file_cache.clone(),
                tenant: Some(self.tenant),
                object,
                path: cache_key,
            })
        } else {
            Arc::new(MetadataOnlySegments)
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
            FileMetadata::memory_size(cached_metadata.as_ref()),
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
                reservation,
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
        #[cfg(any(test, feature = "test-support"))]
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
            #[cfg(any(test, feature = "test-support"))]
            Some(Arc::clone(&self.counters)),
        )))
    }

    /// Reads the footer and seal alone at open, and optional metadata only when
    /// the scan asks for it.
    fn open_options(
        &self,
        _file: &PartitionedFile,
        options: vortex::file::VortexOpenOptions,
    ) -> vortex::file::VortexOpenOptions {
        bound_optional_reads(options)
    }

    /// The node's byte cache for `file`'s segments when the leaf reads
    /// warehouse objects; staged runs read every segment from disk.
    fn segment_cache(&self, file: &PartitionedFile) -> Option<Arc<dyn SegmentCache>> {
        #[cfg(any(test, feature = "test-support"))]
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
    /// Publishes only what the footer states. No zone map, Bloom filter or NDV
    /// segment is read here: each is acquired by the consumer that demands it.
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
        #[cfg(any(test, feature = "test-support"))]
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
            // The facts were refused or not yet built when the file was cached.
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
        #[cfg(any(test, feature = "test-support"))]
        self.counters.record_seal_validation();
        let schema =
            VortexSeal::read_schema(vortex_file, self.tenant).map_err(|refusal| match refusal {
                SealRefusal::Tenant(detail) => {
                    tracing::error!(
                        detail = %detail,
                        path = %file.path(),
                        "scanned Vortex object does not prove the authenticated tenant"
                    );
                    crate::errors::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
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
