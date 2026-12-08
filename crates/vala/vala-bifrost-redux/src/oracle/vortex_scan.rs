//! Oracle's hot scan over Bifrost Vortex objects.
//!
//! A hot leaf reads Vortex objects through `vortex-datafusion`'s
//! [`VortexSource`] on a fork of the Bifrost session whose work runs on the
//! polling Tokio runtime, where Oracle polls the query's stream on its CPU lanes as it polls
//! a Parquet scan. The session holds no memory pool: the query's pool is
//! charged by the operators above the scan, as over Parquet. Wyrd adds only the reader factory, which
//! opens each object through the node's store and proves its seal's tenant and
//! decodes its schema after the footer is read and before any data segment
//! is requested.

use std::fmt;
use std::sync::{Arc, LazyLock, OnceLock, Weak};
use std::time::Duration;

use arrow::datatypes::{DataType, Field, SchemaRef};
use datafusion::common::{HashMap as DfHashMap, TableReference};
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileSource;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::{
    CachedFileMetadataEntry, FileMetadata, FileMetadataCache,
};
use datafusion::execution::cache::{Cache, CacheEntryInfo};
use datafusion::object_store::ObjectStore;
use datafusion::object_store::local::LocalFileSystem;
use datafusion_datasource::TableSchema;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt as _};
use object_store::ObjectMeta;
use object_store::path::Path;
use vortex::array::buffer::BufferHandle;
use vortex::array::memory::MemorySessionExt;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::VortexResult;
use vortex::file::{OpenOptionsSessionExt, VortexFile};
use vortex::io::object_store::ObjectStoreReadAt;
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{CoalesceConfig, ReadAtRequest, ReadAtStream, VortexReadAt};
#[cfg(test)]
use vortex::layout::LayoutReaderRef;
use vortex::layout::segments::{SegmentCache, SegmentFuture, SegmentId, SegmentSource};
use vortex::session::VortexSession;
use vortex_datafusion::reader::VortexReaderFactory;
use vortex_datafusion::{
    CachedVortexMetadata, VortexPhysicalCodec, VortexSource, VortexTableOptions,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::error::BifrostError;

use super::exec::{HotObjects, mark_vortex_stale};
use super::telemetry::laned_vortex_runtime;
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::resources::{MetadataReservation, OracleMetadataResources};
use crate::storage::file_cache::{
    CacheAdmissionError, CacheOutcome, ChargedEntry, GranuleStats, ImmutableFileCache,
    ObjectIdentity, PreparedColumnStats, PreparedFileIndex, PreparedIndexKey, StatScalar,
    UnwrappedSegment, UnwrappedSegmentKey,
};
use crate::storage::{
    RangeCache, SegmentExternalOwner, SegmentIdentity, StorageOrigin, buffer_segment_identity,
    buffer_storage_origin,
};
use crate::vortex::{SealRefusal, VortexSeal, bifrost_session, storage_schema};

/// One object's Vortex reads, failing as stale when the object is gone and
/// staging eligible segment reads in [`RangeCache`] for zero-copy admission.
///
/// A hot leaf's objects are pinned by its Oracle cut; one that vanished
/// was expired underneath the query, so its not-found read is classified
/// as the stale-object refusal Parquet hot scans raise. When `ranges` is
/// attached and `cache_writes` is enabled, uniquely owned host read buffers
/// are wrapped in a shared ledger-charged backing so [`CachedSegments::put`]
/// can admit them zero-copy while Vortex's cache adapter retains its handle.
struct StaleMarkingReads {
    /// The store reads.
    inner: Arc<dyn VortexReadAt>,
    /// Optional node byte cache for zero-copy staged segment charging.
    ranges: Option<Arc<RangeCache>>,
    /// Whether newly read segments should be staged for cache admission.
    cache_writes: bool,
    /// Precomputed BLAKE3 digest of the warehouse object path for O(1)
    /// [`StorageOrigin`] provenance tagging on every host read.
    path_hash: [u8; 32],
}

impl StaleMarkingReads {
    /// Stages a freshly read host buffer for zero-copy cache admission when
    /// `ranges` is attached and `cache_writes` is enabled, and tags every
    /// non-empty host buffer with its warehouse [`StorageOrigin`].
    fn wrap_read_handle(
        ranges: Option<&RangeCache>,
        cache_writes: bool,
        path_hash: [u8; 32],
        file_offset: u64,
        handle: BufferHandle,
    ) -> BufferHandle {
        if !handle.is_on_host() {
            return handle;
        }
        let mut buf = handle.unwrap_host();
        if cache_writes && let Some(ranges) = ranges {
            buf = ranges.prepare_segment_read(buf);
        }
        if !buf.is_empty() {
            let alignment = buf.alignment();
            let base_ptr = buf.as_ptr().addr();
            let base_len = buf.len();
            buf = ByteBuffer::from_external_owner(
                SegmentExternalOwner::from_byte_buffer(
                    buf,
                    StorageOrigin {
                        path_hash,
                        file_offset,
                        base_ptr,
                        base_len,
                    },
                ),
                alignment,
            );
        }
        BufferHandle::new_host(buf)
    }
}

impl VortexReadAt for StaleMarkingReads {
    fn uri(&self) -> Option<&Arc<str>> {
        self.inner.uri()
    }

    fn coalesce_config(&self) -> Option<CoalesceConfig> {
        self.inner.coalesce_config()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    /// The object's size.
    ///
    /// # Errors
    ///
    /// The returned future fails with the store's error, marked stale when
    /// the object no longer exists.
    fn size(&self) -> BoxFuture<'static, VortexResult<u64>> {
        self.inner
            .size()
            .map(|size| size.map_err(mark_vortex_stale))
            .boxed()
    }

    /// Reads `length` bytes at `offset` from the store.
    ///
    /// # Errors
    ///
    /// The returned future fails with the store's error, marked stale when
    /// the object no longer exists.
    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> BoxFuture<'static, VortexResult<BufferHandle>> {
        let ranges = self.ranges.clone();
        let cache_writes = self.cache_writes;
        let path_hash = self.path_hash;
        self.inner
            .read_at(offset, length, alignment)
            .map(move |read| {
                read.map(|handle| {
                    Self::wrap_read_handle(
                        ranges.as_deref(),
                        cache_writes,
                        path_hash,
                        offset,
                        handle,
                    )
                })
                .map_err(mark_vortex_stale)
            })
            .boxed()
    }

    /// Reads a batch of ranges from the store as one batch.
    ///
    /// # Errors
    ///
    /// Each failed range carries the store's error, marked stale when the
    /// object no longer exists.
    fn read_ranges(&self, requests: Arc<[ReadAtRequest]>) -> ReadAtStream {
        let ranges = self.ranges.clone();
        let cache_writes = self.cache_writes;
        let path_hash = self.path_hash;
        self.inner
            .read_ranges(requests)
            .map(move |(request, read)| {
                let offset = request.offset;
                let mapped = read
                    .map(|handle| {
                        Self::wrap_read_handle(
                            ranges.as_deref(),
                            cache_writes,
                            path_hash,
                            offset,
                            handle,
                        )
                    })
                    .map_err(mark_vortex_stale);
                (request, mapped)
            })
            .boxed()
    }
}

/// One warehouse object's Vortex segments in the node's byte cache.
///
/// The cache and its charging are the ones Parquet hot scans use for byte
/// ranges: warehouse objects are immutable, so a segment read once is
/// served again without a store read. An open answered wholly from the
/// footer cache confirms the object still exists in
/// [`TenantVortexReaderFactory::validate_file`], before any lookup here.
struct CachedSegments {
    /// The node's byte cache.
    cache: Arc<RangeCache>,
    /// Unified tenant-isolated [`ImmutableFileCache`] for Layer-1 unwrapped
    /// segments.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Owning tenant scoping [`ImmutableFileCache`] lookups and
    /// [`SegmentIdentity`] provenance tagging.
    tenant: Option<DataTenantId>,
    /// Immutable 32-byte object identity derived from `path`.
    object: ObjectIdentity,
    /// The object's normalized path in the cache, shared across segment lookups
    /// to avoid cloning a `String` per segment.
    path: Arc<str>,
    /// Whether misses should admit newly read segments into `cache`.
    ///
    /// Bulk scans larger than `cache.limit_bytes()` set this to `false` so
    /// they still benefit from hot cached segments without evicting them.
    cache_writes: bool,
}

/// Wraps a cached [`ChargedEntry<UnwrappedSegment>`] in a zero-copy
/// [`ByteBuffer`] whose external owner pins the `Arc<ChargedEntry<...>>` so
/// its [`MetadataReservation`] stays live until the last borrower drops even
/// after LRU eviction.
fn pin_charged_unwrapped_segment(
    entry: Arc<ChargedEntry<UnwrappedSegment>>,
    tenant_id: DataTenantId,
    object: ObjectIdentity,
    segment_id: u32,
) -> ByteBuffer {
    let bytes = &entry.value().bytes;
    if bytes.is_empty() {
        return bytes.clone();
    }
    let align = bytes.alignment();
    let (path_hash, file_offset) = buffer_storage_origin(bytes).unwrap_or((object.to_bytes(), 0));
    let origin = StorageOrigin {
        path_hash,
        file_offset,
        base_ptr: bytes.as_ptr().addr(),
        base_len: bytes.len(),
    };
    let identity = SegmentIdentity {
        tenant_id,
        object,
        segment_id,
    };
    ByteBuffer::from_external_owner(
        SegmentExternalOwner::from_charged_unwrapped(entry, origin, identity),
        align,
    )
}

/// Session-scoped Layer-1 segment unwrapper shared across V1 (`FlatReader`),
/// V2 (`segment_scan::execute`), and follower-bound Vortex scans.
///
/// Reserves `uncompressed_len` before calling `zstd_unwrap_segment`, caches
/// post-wrapper Layer-1 bytes once per `(DataTenantId, ObjectIdentity, SegmentId)`
/// with single-flight coalescing and attempt cancellation propagation, and
/// falls back cleanly to uncached unwrap on namespace refusal.
struct ImmutableSegmentUnwrapCache {
    /// Unified tenant-isolated Layer-1 cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
    /// Attempt cancellation token propagated to single-flight waits.
    cancel: tokio_util::sync::CancellationToken,
}

impl fmt::Debug for ImmutableSegmentUnwrapCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImmutableSegmentUnwrapCache")
            .field("is_cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl vortex::layout::layouts::flat::SegmentUnwrapCache for ImmutableSegmentUnwrapCache {
    fn unwrap_segment(
        &self,
        segment: BufferHandle,
        uncompressed_len: u64,
    ) -> VortexResult<BufferHandle> {
        let target_len = usize::try_from(uncompressed_len).map_err(|_| {
            vortex::error::vortex_err!("Zstd uncompressed length {uncompressed_len} exceeds usize")
        })?;
        // Already-unwrapped segment from Layer-1 cache: return untouched so
        // its borrower-pinned owner stays intact without re-entering Zstd.
        if segment.len() == target_len {
            return Ok(segment);
        }
        let host = segment.to_host_sync();
        let Some((identity, _)) = buffer_segment_identity(&host) else {
            return vortex::layout::layouts::flat::zstd_unwrap_segment(
                BufferHandle::new_host(host),
                uncompressed_len,
            );
        };
        let origin_pair = buffer_storage_origin(&host).unwrap_or((identity.object.to_bytes(), 0));
        let key = UnwrappedSegmentKey {
            tenant_id: identity.tenant_id,
            object: identity.object,
            segment_id: identity.segment_id,
        };
        let estimated = target_len.saturating_add(std::mem::size_of::<UnwrappedSegment>());
        let outcome = match self
            .immutable_file_cache
            .get_or_insert_unwrapped_segment_cancellable(
                key,
                estimated,
                &self.cancel,
                || -> VortexResult<UnwrappedSegment> {
                    let unwrapped = vortex::layout::layouts::flat::zstd_unwrap_segment(
                        BufferHandle::new_host(host.clone()),
                        uncompressed_len,
                    )?;
                    let unwrapped_buf = unwrapped.to_host_sync();
                    let align = unwrapped_buf.alignment();
                    let origin = StorageOrigin {
                        path_hash: origin_pair.0,
                        file_offset: origin_pair.1,
                        base_ptr: unwrapped_buf.as_ptr().addr(),
                        base_len: unwrapped_buf.len(),
                    };
                    let tagged = if unwrapped_buf.is_empty() {
                        unwrapped_buf
                    } else {
                        ByteBuffer::from_external_owner(
                            SegmentExternalOwner::from_byte_buffer_with_identity(
                                unwrapped_buf,
                                origin,
                                identity,
                            ),
                            align,
                        )
                    };
                    Ok(UnwrappedSegment { bytes: tagged })
                },
            ) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(vortex::error::vortex_err!(
                    "segment unwrap cancelled for segment {}",
                    identity.segment_id
                ));
            }
            Err(CacheAdmissionError::Build(err)) => return Err(err),
        };
        match outcome {
            CacheOutcome::Cached(entry) => {
                Ok(BufferHandle::new_host(pin_charged_unwrapped_segment(
                    entry,
                    identity.tenant_id,
                    identity.object,
                    identity.segment_id,
                )))
            }
            CacheOutcome::Uncached(seg) => Ok(BufferHandle::new_host(seg.bytes)),
        }
    }
}

#[async_trait::async_trait]
impl SegmentCache for CachedSegments {
    /// Returns segment `id` from [`ImmutableFileCache`] (Layer-1 post-wrapper
    /// segment cache, pinning its `ChargedEntry`) or falls back to
    /// [`RangeCache`], at the alignment it was stored at.
    ///
    /// # Errors
    ///
    /// Never fails; a segment not cached is `None`.
    async fn get(&self, id: SegmentId) -> VortexResult<Option<ByteBuffer>> {
        if let (Some(file_cache), Some(tenant_id)) = (&self.immutable_file_cache, self.tenant)
            && let Some(entry) = file_cache.get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id,
                object: self.object,
                segment_id: *id,
            })
        {
            return Ok(Some(pin_charged_unwrapped_segment(
                entry,
                tenant_id,
                self.object,
                *id,
            )));
        }
        Ok(self
            .cache
            .get_segment_arc(&self.path, *id)
            .map(|(bytes, alignment, origin)| {
                let align = Alignment::new(alignment);
                if !bytes.is_empty()
                    && let Some((path_hash, file_offset)) = origin
                    && align.is_ptr_aligned(bytes.as_ptr())
                {
                    let base_ptr = bytes.as_ptr().addr();
                    let base_len = bytes.len();
                    let storage_origin = StorageOrigin {
                        path_hash,
                        file_offset,
                        base_ptr,
                        base_len,
                    };
                    let owner = match self.tenant {
                        Some(tenant_id) => SegmentExternalOwner::from_bytes_with_identity(
                            bytes,
                            storage_origin,
                            SegmentIdentity {
                                tenant_id,
                                object: self.object,
                                segment_id: *id,
                            },
                        ),
                        None => SegmentExternalOwner::from_bytes(bytes, storage_origin),
                    };
                    ByteBuffer::from_external_owner(owner, align)
                } else {
                    ByteBuffer::from(bytes).aligned(align)
                }
            }))
    }

    /// Caches raw segment `id` in [`RangeCache`] when `cache_writes` is
    /// enabled. Post-wrapper Layer-1 segments are admitted exclusively after
    /// Zstd unwrap inside [`ImmutableSegmentUnwrapCache`].
    ///
    /// # Errors
    ///
    /// Never fails; a segment refused by the cache ceiling or Oracle memory
    /// root is left uncached.
    async fn put(&self, id: SegmentId, buffer: ByteBuffer) -> VortexResult<()> {
        if self.cache_writes {
            self.cache.put_segment_buffer_arc(&self.path, *id, buffer);
        }
        Ok(())
    }
}

/// A cache-only [`SegmentSource`] backed by [`ImmutableFileCache`] and
/// [`RangeCache::peek_segment_arc`].
///
/// Used during single-pass `ScanSizer` pruning so speculative zone-map and
/// `wyrd.bloom.v2` probes never trigger remote object-store IO or inflate
/// `RangeCache` hit/miss counters. A cache miss returns an error so the caller
/// fails open (keeps the file) for execution to fetch and cache the segment.
struct CacheOnlySegments {
    /// The node's byte cache.
    cache: Arc<RangeCache>,
    /// Optional unified [`ImmutableFileCache`] checked before `cache`.
    immutable_file_cache: Option<Arc<ImmutableFileCache>>,
    /// Owning tenant scoping [`ImmutableFileCache`] lookups.
    tenant: Option<DataTenantId>,
    /// Immutable 32-byte object identity derived from `path`.
    object: ObjectIdentity,
    /// The object's normalized path in the cache.
    path: Arc<str>,
}

impl SegmentSource for CacheOnlySegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        if let (Some(file_cache), Some(tenant_id)) = (&self.immutable_file_cache, self.tenant)
            && let Some(entry) = file_cache.get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id,
                object: self.object,
                segment_id: *id,
            })
        {
            return std::future::ready(Ok(BufferHandle::new_host(pin_charged_unwrapped_segment(
                entry,
                tenant_id,
                self.object,
                *id,
            ))))
            .boxed();
        }
        let hit = self.cache.peek_segment_arc(&self.path, *id);
        let result = match hit {
            Some((bytes, alignment)) => Ok(BufferHandle::new_host(
                ByteBuffer::from(bytes).aligned(Alignment::new(alignment)),
            )),
            None => Err(vortex::error::vortex_err!(
                "segment {} not cached in RangeCache",
                *id
            )),
        };
        std::future::ready(result).boxed()
    }
}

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
    /// Object metadata recorded when this entry was validated.
    object_meta: ObjectMeta,
    /// Weak handle to the owning [`FileMetadataCache`] so distinct or dropped
    /// storage instances never alias cached entries.
    owner: Weak<FileMetadataCache>,
    /// Retained bytes charged to the Oracle metadata memory ledger.
    charged_bytes: usize,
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

    /// Returns the precomputed per-column sizing and pruning summary.
    #[must_use]
    pub(crate) fn sizing_summary(&self) -> &crate::vortex::evidence::VortexFileSizingSummary {
        &self.sizing_summary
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

/// Returns the process-level bounded cross-query [`OpenedVortexFileCache`].
fn opened_vortex_file_cache() -> &'static OpenedVortexFileCache {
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

/// Estimates actual retained metadata bytes for one [`CachedOpenedVortexFile`].
///
/// Reuses [`CachedVortexMetadata::memory_size`] (footer + seal metadata
/// segments), adds the retained sealed Arrow schema allocation, the entry's
/// fixed inline struct size (which already includes `VortexFileSizingSummary`),
/// and `sizing_summary`'s heap allocations.
fn estimate_opened_file_bytes(
    cached_metadata: &CachedVortexMetadata,
    storage_schema: &SchemaRef,
    sizing_summary: &crate::vortex::evidence::VortexFileSizingSummary,
) -> usize {
    std::mem::size_of::<CachedOpenedVortexFile>()
        .saturating_add(FileMetadata::memory_size(cached_metadata))
        .saturating_add(estimate_schema_bytes(storage_schema))
        .saturating_add(sizing_summary.estimated_heap_bytes())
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
        self.cached_metadata.extra_info()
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
    /// Oracle metadata memory root for charging cached opened-file entries.
    metadata_resources: Option<OracleMetadataResources>,
    /// Whether newly read segments should be admitted into `ranges`.
    cache_writes: bool,
    /// Authenticated tenant every seal must name.
    tenant: DataTenantId,
}

impl TenantVortexReaderFactory {
    /// Ensures `path`'s [`PreparedFileIndex`] (populating real per-granule
    /// zoned auxiliary statistics, `sum_i128`/`sum_overflow`, `null_count`,
    /// `nan_count`, `dict_code_range`, and stable Iceberg field IDs) is
    /// populated in [`ImmutableFileCache`] for `self.tenant` via async
    /// single-flight admission.
    async fn ensure_prepared_index(
        &self,
        path: &str,
        vortex_file: &VortexFile,
        sealed_schema: Option<&arrow::datatypes::Schema>,
    ) -> Option<Arc<ChargedEntry<PreparedFileIndex>>> {
        let file_cache = self.immutable_file_cache.as_ref()?;
        let key = PreparedIndexKey {
            tenant_id: self.tenant,
            object: ObjectIdentity::from_path(path, None),
        };
        if let Some(hit) = file_cache.get_prepared_index(&key) {
            return Some(hit);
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
        let outcome = file_cache
            .get_or_insert_prepared_index_async(key, estimated, None, || async {
                Ok::<_, ()>(
                    build_prepared_file_index_from_file(vortex_file, sealed_schema, &session).await,
                )
            })
            .await
            .ok()?;
        match outcome {
            CacheOutcome::Cached(entry) => Some(entry),
            CacheOutcome::Uncached(_) => None,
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
        let inner = Arc::new(ObjectStoreReadAt::new_with_allocator(
            Arc::clone(&self.store),
            file.path().clone(),
            session.handle(),
            session.allocator(),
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
        let cache = self.ranges.as_ref()?;
        let path_str = file.path().as_ref();
        Some(Arc::new(CachedSegments {
            cache: Arc::clone(cache),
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
            let _ = self
                .ensure_prepared_index(
                    file.path().as_ref(),
                    cached.file(),
                    Some(cached.storage_schema().as_ref()),
                )
                .await;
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
        let _ = self
            .ensure_prepared_index(file.path().as_ref(), vortex_file, Some(schema.as_ref()))
            .await;
        if let Some(cache) = &self.metadata_cache {
            let sizing_file = match &self.ranges {
                Some(ranges) => {
                    let path_str = file.path().as_ref();
                    vortex_file
                        .clone()
                        .with_segment_source(Arc::new(CacheOnlySegments {
                            cache: Arc::clone(ranges),
                            immutable_file_cache: self.immutable_file_cache.clone(),
                            tenant: Some(self.tenant),
                            object: ObjectIdentity::from_path(path_str, None),
                            path: Arc::from(path_str),
                        }))
                }
                None => vortex_file.clone(),
            };
            let cached_metadata = Arc::new(CachedVortexMetadata::new(vortex_file));
            let sizing_summary =
                crate::vortex::evidence::VortexFileSizingSummary::from_footer(vortex_file.footer());
            let charged_bytes =
                estimate_opened_file_bytes(&cached_metadata, &storage_schema, &sizing_summary);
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
            let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
                cached_metadata,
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
                    object_meta: file.object_meta.clone(),
                    owner: Arc::downgrade(cache),
                    charged_bytes,
                    _reservation: reservation,
                }),
            );
        }
        Ok(Some(storage_schema))
    }
}

/// Process-wide Oracle [`VortexSession`] bound to [`laned_vortex_runtime`]
/// with [`vortex::scan::plan::partition::PartitionSession`] already registered
/// on the parent Bifrost session.
///
/// Cloning this session is an O(1) `Arc` bump with zero `ArcSwap` writes;
/// per-query tenant isolation lives on [`TenantVortexReaderFactory`] and
/// [`OpenedFileMetadataCache`], never on the session.
static ORACLE_VORTEX_SESSION: LazyLock<VortexSession> =
    LazyLock::new(|| bifrost_session(laned_vortex_runtime()));

/// Process-wide Oracle [`vortex_datafusion::convert::ExpressionConverter`]
/// bound to [`ORACLE_VORTEX_SESSION`], avoiding per-scan converter and UDF-map
/// allocations.
static ORACLE_EXPRESSION_CONVERTER: LazyLock<
    Arc<dyn vortex_datafusion::convert::ExpressionConverter>,
> = LazyLock::new(|| crate::vortex::variant::get::expression_converter(&ORACLE_VORTEX_SESSION));

/// Returns a cheap clone of the shared process-wide Oracle [`VortexSession`].
///
/// Every Oracle scan, distributed stage codec, and footer open shares this
/// session rather than forking per query. No mutable per-query or per-tenant
/// state is stored on the session.
#[must_use]
pub(super) fn oracle_vortex_session() -> VortexSession {
    ORACLE_VORTEX_SESSION.clone()
}

/// Returns a cheap clone of the shared process-wide Oracle
/// [`vortex_datafusion::convert::ExpressionConverter`].
#[must_use]
pub(super) fn oracle_expression_converter()
-> Arc<dyn vortex_datafusion::convert::ExpressionConverter> {
    Arc::clone(&ORACLE_EXPRESSION_CONVERTER)
}

/// The file source of a hot leaf over Vortex objects in `objects`, read as
/// `tenant` against table `schema`.
///
/// Plan it with [`super::exec::hot_file_scan`]. Warehouse objects are
/// immutable, so their footers are cached in the node's footer cache and
/// their segments in the node's byte cache; staged runs can be rewritten
/// and are opened uncached from local disk.
#[cfg(test)]
pub(super) fn vortex_source(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
) -> Arc<dyn FileSource> {
    vortex_source_with_options(objects, tenant, schema, true, None)
}

/// Like [`vortex_source`], with explicit control over whether warehouse
/// segment cache misses are admitted into the node's [`RangeCache`] and
/// per-file `VortexTableOptions::scan_concurrency`.
///
/// Bulk scans whose estimated read size exceeds the cache ceiling pass
/// `cache_writes = false` so they still read hot cached segments without
/// evicting them. Sorted / multi-file scans pass `scan_concurrency = Some(1)`
/// so DataFusion partitions parallelize across files without per-file task
/// over-subscription; single-large-file scans pass a bounded `Some(2..=4)`.
pub(super) fn vortex_source_with_options(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
    cache_writes: bool,
    scan_concurrency: Option<usize>,
) -> Arc<dyn FileSource> {
    let session = oracle_vortex_session();
    let mut options = VortexTableOptions::default();
    options.scan_v2 = true;
    let mut source = VortexSource::new(TableSchema::from(Arc::clone(schema)), session.clone())
        .with_options(options)
        .with_projection_pushdown(true);
    if let Some(concurrency) = scan_concurrency {
        source = source.with_scan_concurrency(concurrency);
    }
    tenant_reads(source, objects, tenant, cache_writes).with_batch_size(8_192)
}

/// The codec that carries a Vortex file scan in a distributed stage plan.
///
/// The leader's planning session and every follower's stage session install
/// it once, as their only user codec, so both encode it at the same position;
/// decoded scans read with the Bifrost session and are bound to the
/// follower's tenant reads by [`bind_warehouse_source`].
pub(super) fn vortex_stage_codec() -> VortexPhysicalCodec {
    VortexPhysicalCodec::new(oracle_vortex_session())
}

/// `source`, a Vortex scan a distributed stage decoded, bound to `tenant`'s
/// reads of this node's warehouse `storage`.
///
/// The wire carries the scan, never its process-local reads, as it carries a
/// Parquet scan without its reader factory; this installs the same reads
/// [`vortex_source`] composes. The decoded files, byte ranges, predicates,
/// projection and options are kept.
pub(super) fn bind_warehouse_source(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
) -> Arc<dyn FileSource> {
    bind_warehouse_source_with_options(source, storage, tenant, true)
}

/// Like [`bind_warehouse_source`], with explicit control over whether warehouse
/// segment cache misses are admitted into the node's [`RangeCache`].
pub(super) fn bind_warehouse_source_with_options(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    tenant_reads(
        source.clone(),
        &HotObjects::Warehouse(Arc::clone(storage)),
        tenant,
        cache_writes,
    )
    .with_batch_size(8_192)
}

/// Clones `source` with fresh DataFusion/Vortex metric registries and scan
/// caches and binds tenant-proving warehouse reads in-memory, avoiding a
/// `datafusion_proto` round-trip on physical-plan cache hits.
pub(super) fn bind_warehouse_vortex_source_fresh(
    source: &VortexSource,
    storage: &Arc<BifrostIcebergStorage>,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<VortexSource> {
    let bound = tenant_reads(
        source.clone_with_fresh_metrics(),
        &HotObjects::Warehouse(Arc::clone(storage)),
        tenant,
        cache_writes,
    )
    .with_batch_size(8_192);
    bound.downcast_ref::<VortexSource>().map_or_else(
        || Arc::new(source.clone_with_fresh_metrics()),
        |vx| Arc::new(vx.clone()),
    )
}

/// Internal Vortex metrics-registry marker recording the `RangeCache`
/// write-admission decision bound to a [`VortexSource`].
const RANGE_CACHE_WRITES_METRIC: &str = "wyrd.range_cache.writes";

/// Returns the `RangeCache` write-admission decision recorded when `source`
/// was bound via [`vortex_source_with_options`] or
/// [`bind_warehouse_source_with_options`], if present.
#[must_use]
pub(super) fn source_cache_writes(source: &VortexSource) -> Option<bool> {
    source
        .metrics_registry()
        .snapshot()
        .into_iter()
        .find_map(|metric| {
            if metric.name() == RANGE_CACHE_WRITES_METRIC {
                match metric.value() {
                    vortex::metrics::MetricValue::Counter(counter) => Some(counter.value() != 0),
                    _ => None,
                }
            } else {
                None
            }
        })
}

/// Installs on `source` the reads of `objects` as `tenant`: the tenant-proving
/// reader factory over the objects' store and byte cache, the footer cache for
/// warehouse objects, and the shared Variant-aware expression converter.
fn tenant_reads(
    source: VortexSource,
    objects: &HotObjects,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    vortex::metrics::MetricBuilder::new(source.metrics_registry().as_ref())
        .counter(RANGE_CACHE_WRITES_METRIC)
        .add(u64::from(cache_writes));
    let (store, cache, ranges, immutable_file_cache, metadata_resources) = match objects {
        HotObjects::Warehouse(storage) => (
            Arc::clone(storage.storage().objects()),
            storage.storage().metadata_cache().cloned(),
            storage.storage().data_cache().cloned(),
            storage.storage().immutable_file_cache().cloned(),
            storage.storage().metadata_resources().cloned(),
        ),
        HotObjects::Staged(_) => (
            Arc::new(LocalFileSystem::new()) as Arc<dyn ObjectStore>,
            None,
            None,
            None,
            None,
        ),
    };
    let factory = TenantVortexReaderFactory {
        store,
        metadata_cache: cache.clone(),
        ranges,
        immutable_file_cache: immutable_file_cache.clone(),
        metadata_resources,
        cache_writes,
        tenant,
    };
    let source = if let Some(file_cache) = immutable_file_cache {
        let session = oracle_vortex_session().fork().with_some(
            vortex::layout::layouts::flat::SegmentUnwrapSession::new(Arc::new(
                ImmutableSegmentUnwrapCache {
                    immutable_file_cache: file_cache,
                    cancel: tokio_util::sync::CancellationToken::new(),
                },
            )),
        );
        source.with_session(session)
    } else {
        source
    };
    let source = source
        .with_expression_converter(oracle_expression_converter())
        .with_vortex_reader_factory(Arc::new(factory));
    Arc::new(match cache {
        Some(cache) => source.with_file_metadata_cache(Arc::new(OpenedFileMetadataCache {
            inner: cache,
            tenant,
        })),
        None => source,
    })
}

/// Returns whether `path` is already in canonical `object_store::path::Path`
/// form so `Path::from(path).as_ref() == path` without allocating a `Path`.
#[must_use]
fn is_canonical_object_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
}

/// Synchronously looks up a validated warehouse [`CachedOpenedVortexFile`] in
/// the process-level [`OpenedVortexFileCache`] without allocating a
/// `PartitionedFile`, `Path`, or async future on canonical warehouse paths.
///
/// Used by `OracleTableProvider::cache_footers` as a zero-overhead fast path
/// when every file in the scan is already warm in cache.
#[must_use]
pub(super) fn try_get_cached_vortex_file(
    cache: &Arc<FileMetadataCache>,
    path: &str,
    tenant: DataTenantId,
    size: u64,
) -> Option<Arc<CachedOpenedVortexFile>> {
    if is_canonical_object_path(path) {
        opened_vortex_file_cache().get_by_str(cache, path, tenant, size)
    } else {
        let location = Path::from(path);
        opened_vortex_file_cache().get(cache, &location, tenant, size)
    }
}

/// Opens and validates one warehouse Vortex object for `tenant`, reusing the
/// process-level bounded [`OpenedVortexFileCache`] across queries.
///
/// On a cache hit for `(path, tenant)`, returns the already-validated
/// `Arc<CachedOpenedVortexFile>` (including its pre-built cache-only sizing
/// `LayoutReader`) without touching `FileMetadataCache`, re-opening the file,
/// or re-verifying the seal. On a miss, opens through [`cache_footer`],
/// validates the tenant seal via [`VortexSeal::read_schema`], builds the
/// cache-only sizing `LayoutReader` (backed strictly by
/// [`RangeCache::peek_segment_arc`] so sizing never triggers remote IO), charges
/// [`OracleMetadataResources`], and caches the validated entry.
///
/// # Errors
///
/// Returns the Vortex open error (marked stale when missing),
/// [`BifrostError::QueryTenantInvariant`] when the seal does not prove
/// `tenant`, or [`SealRefusal`] when the seal is invalid.
pub(super) async fn open_cached_vortex_file(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    ranges: Option<&Arc<RangeCache>>,
    metadata_resources: Option<&OracleMetadataResources>,
    tenant: DataTenantId,
    path: String,
    size: u64,
) -> DataFusionResult<Arc<CachedOpenedVortexFile>> {
    let meta = PartitionedFile::new(path.clone(), size).object_meta;
    if let Some(hit) = opened_vortex_file_cache().get(cache, &meta.location, tenant, size) {
        return Ok(hit);
    }
    metrics::counter!("bifrost_vortex_file_cache_misses_total").increment(1);
    let vortex_file = cache_footer(store, cache, ranges, path, size).await?;
    let schema =
        VortexSeal::read_schema(&vortex_file, tenant).map_err(|refusal| match refusal {
            SealRefusal::Tenant(detail) => {
                tracing::error!(
                    detail = %detail,
                    path = %meta.location,
                    "cached Vortex object does not prove the authenticated tenant"
                );
                super::QueryCatalogError::external(BifrostError::QueryTenantInvariant)
            }
            refusal @ SealRefusal::Invalid(_) => DataFusionError::External(Box::new(refusal)),
        })?;
    let storage_schema = storage_schema(&schema);
    let sizing_file = match ranges {
        Some(ranges) => {
            let path_str = meta.location.as_ref();
            vortex_file
                .clone()
                .with_segment_source(Arc::new(CacheOnlySegments {
                    cache: Arc::clone(ranges),
                    immutable_file_cache: None,
                    tenant: Some(tenant),
                    object: ObjectIdentity::from_path(path_str, None),
                    path: Arc::from(path_str),
                }))
        }
        None => vortex_file.clone(),
    };
    let cached_metadata = Arc::new(CachedVortexMetadata::new(&vortex_file));
    let sizing_summary =
        crate::vortex::evidence::VortexFileSizingSummary::from_footer(vortex_file.footer());
    let charged_bytes =
        estimate_opened_file_bytes(&cached_metadata, &storage_schema, &sizing_summary);
    let (reservation, should_cache) = match metadata_resources {
        Some(resources) => {
            if let Ok(res) = resources.try_reserve_metadata(charged_bytes) {
                (Some(Arc::new(res)), true)
            } else {
                metrics::counter!("bifrost_vortex_file_cache_refusals_total").increment(1);
                (None, false)
            }
        }
        None => (None, true),
    };
    let file_metadata: Arc<dyn FileMetadata> = Arc::new(ChargedOpenedFileMetadata {
        cached_metadata,
        _reservation: reservation.clone(),
    });
    let location = meta.location.clone();
    let entry = Arc::new(CachedOpenedVortexFile {
        file: Arc::new(sizing_file),
        file_metadata,
        storage_schema,
        sizing_summary,
        object_meta: meta,
        owner: Arc::downgrade(cache),
        charged_bytes,
        _reservation: reservation,
    });
    if should_cache {
        opened_vortex_file_cache().insert(&location, tenant, Arc::clone(&entry));
    }
    Ok(entry)
}

/// Loads one warehouse object's Vortex footer and metadata segments into the
/// node's footer cache, keyed and validated exactly as the scan's opener
/// keys them, and returns the file opened on that footer, reading its
/// segments through the node's byte cache `ranges` as the scan does; a
/// valid cached entry costs one lookup.
///
/// This is the Vortex counterpart of `DataFusion`'s `DFParquetMetadata`
/// fetch Oracle planning runs for Parquet footers: it loads, it does not
/// prove the tenant, because the scan's open proves it on every file.
///
/// # Errors
///
/// Returns the Vortex open error, marked stale when the object no longer
/// exists.
pub(super) async fn cache_footer(
    store: &Arc<dyn ObjectStore>,
    cache: &Arc<FileMetadataCache>,
    ranges: Option<&Arc<RangeCache>>,
    path: String,
    size: u64,
) -> DataFusionResult<VortexFile> {
    let meta = PartitionedFile::new(path, size).object_meta;
    let cached = cache
        .get(&meta.location)
        .filter(|entry| entry.is_valid_for(&meta))
        .and_then(|entry| {
            entry
                .file_metadata
                .as_any()
                .downcast_ref::<CachedVortexMetadata>()
                .map(|cached| (cached.footer().clone(), cached.metadata().cloned()))
        });
    let session = oracle_vortex_session();
    let path_hash = *blake3::hash(meta.location.as_ref().as_bytes()).as_bytes();
    let reads = Arc::new(StaleMarkingReads {
        inner: Arc::new(ObjectStoreReadAt::new(
            Arc::clone(store),
            meta.location.clone(),
            session.handle(),
        )),
        ranges: ranges.cloned(),
        cache_writes: true,
        path_hash,
    });
    let mut options = session.open_options().with_file_size(size);
    if let Some(ranges) = ranges {
        let path_str = meta.location.as_ref();
        options = options.with_segment_cache(Arc::new(CachedSegments {
            cache: Arc::clone(ranges),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path_str, None),
            path: Arc::from(path_str),
            cache_writes: true,
        }));
    }
    let open = |options: vortex::file::VortexOpenOptions| async move {
        options
            .open(reads)
            .await
            .map_err(|error| DataFusionError::External(Box::new(error)))
    };
    if let Some((footer, Some(metadata))) = cached {
        return open(options.with_footer(footer).with_metadata(metadata)).await;
    }
    let file = open(options.include_metadata()).await?;
    let location = meta.location.clone();
    cache.put(
        &location,
        CachedFileMetadataEntry::new(meta, Arc::new(CachedVortexMetadata::new(&file))),
    );
    Ok(file)
}

/// Extracts a [`StatScalar`] bound from a Vortex [`vortex::array::scalar::Scalar`].
fn stat_scalar_from_vortex(scalar: &vortex::array::scalar::Scalar) -> Option<StatScalar> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        if let Some(v) = prim.as_::<i64>() {
            return Some(StatScalar::I64(v));
        }
        if let Some(v) = prim.as_::<u64>() {
            return Some(StatScalar::U64(v));
        }
        if let Some(v) = prim.as_::<f64>() {
            return Some(StatScalar::F64(v));
        }
    }
    if let Some(b) = scalar.as_bool_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bool(b));
    }
    if let Some(s) = scalar.as_utf8_opt().and_then(|u| u.value()) {
        return Some(StatScalar::Bytes(s.as_bytes().to_vec()));
    }
    if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
        return Some(StatScalar::Bytes(b.to_vec()));
    }
    None
}

/// Extracts an exact signed 128-bit integer sum from a Vortex scalar
/// (supporting `i64`/`u64` primitives, `Decimal` `i128` values, and 16-byte
/// little-endian binary payloads).
fn extract_i128_from_scalar(scalar: &vortex::array::scalar::Scalar) -> Option<i128> {
    if scalar.is_null() {
        return None;
    }
    if let Some(prim) = scalar.as_primitive_opt() {
        if let Some(v) = prim.typed_value::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.typed_value::<u64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<i64>() {
            return Some(i128::from(v));
        }
        if let Some(v) = prim.as_::<u64>() {
            return Some(i128::from(v));
        }
    }
    if let Some(dec) = scalar.as_decimal_opt()
        && let Some(val) = dec.decimal_value()
    {
        return match val {
            vortex::array::scalar::DecimalValue::I8(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I16(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I32(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I64(v) => Some(i128::from(v)),
            vortex::array::scalar::DecimalValue::I128(v) => Some(v),
            vortex::array::scalar::DecimalValue::I256(_) => None,
        };
    }
    if let Some(bin) = scalar.as_binary_opt().and_then(|b| b.value())
        && bin.len() == 16
        && let Ok(arr) = <[u8; 16]>::try_from(bin.as_slice())
    {
        return Some(i128::from_le_bytes(arr));
    }
    None
}

/// Builds file-level [`PreparedFileIndex`] entries using optional Iceberg
/// `PARQUET:field_id` metadata from `sealed_schema` for stable `col_id` mapping.
fn build_prepared_file_index_with_schema(
    footer: &vortex::file::Footer,
    sealed_schema: Option<&arrow::datatypes::Schema>,
) -> PreparedFileIndex {
    let row_count = footer.row_count();
    let mut columns = Vec::new();
    if let Some(file_stats) = footer.statistics() {
        columns.reserve(file_stats.aggregates().len());
        for (idx, agg_stats) in file_stats.aggregates().iter().enumerate() {
            let mut min = None;
            let mut max = None;
            let mut null_count = 0_u64;
            let mut nan_count = 0_u64;
            let mut sum_i128 = None;
            let mut sum_overflow = false;
            let mut exact = true;
            let mut sum_priority = 0_u8;

            for stat in agg_stats.iter() {
                let id = stat.aggregate_fn().id();
                match id.as_ref() {
                    "vortex.min" | "vortex.bounded_min" | "vortex.bounded_min_v2" => {
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if min.is_none() {
                                    min = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.max" | "vortex.bounded_max" | "vortex.bounded_max_v2" => {
                        match stat.value() {
                            vortex::array::stats::Precision::Exact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                }
                            }
                            vortex::array::stats::Precision::Inexact(s) => {
                                if max.is_none() {
                                    max = stat_scalar_from_vortex(s);
                                    exact = false;
                                }
                            }
                            vortex::array::stats::Precision::Absent => {}
                        }
                    }
                    "vortex.null_count" => {
                        if let vortex::array::stats::Precision::Exact(s) = stat.value()
                            && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                        {
                            null_count = nc;
                        }
                    }
                    "vortex.nan_count" => {
                        if let vortex::array::stats::Precision::Exact(s) = stat.value()
                            && let Some(nc) = s.as_primitive_opt().and_then(|p| p.as_::<u64>())
                        {
                            nan_count = nc;
                        }
                    }
                    "vortex.sum_i128" | "vortex.sum_v2" | "vortex.sum" => {
                        let priority = match id.as_ref() {
                            "vortex.sum_i128" => 3,
                            "vortex.sum_v2" => 2,
                            _ => 1,
                        };
                        if priority < sum_priority {
                            continue;
                        }
                        if let Some(partial) = stat.partial()
                            && let Some(struct_scalar) = partial.as_struct_opt()
                        {
                            let overflow_flag = struct_scalar
                                .field_by_idx(1)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            let is_empty = struct_scalar
                                .field_by_idx(2)
                                .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                                .unwrap_or(false);
                            if overflow_flag {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                                continue;
                            }
                            if is_empty {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = None;
                                continue;
                            }
                            if let Some(sum_field) = struct_scalar.field_by_idx(0)
                                && let Some(v) = extract_i128_from_scalar(&sum_field)
                            {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                                continue;
                            }
                        }
                        if let vortex::array::stats::Precision::Exact(s) = stat.value() {
                            if let Some(v) = extract_i128_from_scalar(s) {
                                sum_priority = priority;
                                sum_overflow = false;
                                sum_i128 = Some(v);
                            } else if s.is_null() && row_count > null_count {
                                sum_priority = priority;
                                sum_overflow = true;
                                sum_i128 = None;
                                exact = false;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let col_id = sealed_schema
                .and_then(|schema| schema.fields().get(idx))
                .and_then(|field| {
                    field
                        .metadata()
                        .get(crate::tables::fields::PARQUET_FIELD_ID)
                })
                .and_then(|raw| raw.parse::<u32>().ok())
                .unwrap_or_else(|| u32::try_from(idx).unwrap_or(u32::MAX));
            let non_null = u32::try_from(row_count.saturating_sub(null_count)).unwrap_or(u32::MAX);
            columns.push(PreparedColumnStats {
                col_id,
                file_stats: GranuleStats {
                    row_range: (0, row_count),
                    min,
                    max,
                    non_null,
                    null_count: u32::try_from(null_count).unwrap_or(u32::MAX),
                    nan_count: u32::try_from(nan_count).unwrap_or(u32::MAX),
                    sum_i128,
                    sum_overflow,
                    dict_code_range: None,
                    exact,
                },
                granules: Vec::new(),
            });
        }
    }
    PreparedFileIndex {
        row_count,
        granule_rows: 8_192,
        columns,
    }
}

/// Reads the per-granule stats `StructArray` from a `Zoned` layout's auxiliary
/// child layout (slot 1).
async fn read_zoned_stats_struct(
    file: &VortexFile,
    zoned_layout: &vortex::layout::LayoutRef,
    session: &VortexSession,
) -> Option<(usize, vortex::array::arrays::StructArray)> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::layout::LayoutReaderContext;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::mask::Mask;

    let zoned = zoned_layout.as_opt::<Zoned>()?;
    let zone_len = zoned.zone_len();
    let nzones = zoned.nzones();
    if zone_len == 0 || nzones == 0 {
        return None;
    }
    let children = zoned_layout.children().ok()?;
    let stats_layout = children.get(1)?;
    let reader = stats_layout
        .new_reader(
            Arc::from("prepared_zones"),
            file.segment_source(),
            session,
            &LayoutReaderContext::default(),
        )
        .ok()?;
    let expr = vortex::expr::root().bind(stats_layout.dtype()).ok()?;
    let arr = reader
        .projection_evaluation(
            &(0..nzones as u64),
            &expr,
            vortex::array::MaskFuture::ready(Mask::new_true(nzones)),
        )
        .ok()?
        .await
        .ok()?;
    let mut exec = session.create_execution_ctx();
    let struct_arr = arr
        .execute::<vortex::array::arrays::StructArray>(&mut exec)
        .ok()?;
    Some((zone_len, struct_arr))
}

/// Extracts per-granule `[min_code, max_code]` ranges from any `Dict` child's
/// `Zoned` codes layout inside `col_layout`.
async fn read_dict_code_ranges(
    file: &VortexFile,
    col_layout: &vortex::layout::LayoutRef,
    session: &VortexSession,
) -> Vec<Option<(u32, u32)>> {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::zoned::Zoned;

    fn collect_dict_codes_zoned(
        layout: &vortex::layout::LayoutRef,
        out: &mut Vec<vortex::layout::LayoutRef>,
    ) {
        if layout.is::<Dict>()
            && let Ok(children) = layout.children()
            && let Some(codes) = children.get(1)
            && codes.is::<Zoned>()
        {
            out.push(codes.clone());
            return;
        }
        if let Ok(children) = layout.children() {
            for child in children {
                collect_dict_codes_zoned(&child, out);
            }
        }
    }

    let mut codes_zoned = Vec::new();
    collect_dict_codes_zoned(col_layout, &mut codes_zoned);
    let mut ranges = Vec::new();
    let mut exec = session.create_execution_ctx();
    for zoned_layout in &codes_zoned {
        let Some((_, stats)) = read_zoned_stats_struct(file, zoned_layout, session).await else {
            continue;
        };
        let fields = stats.names();
        let min_col = fields
            .iter()
            .position(|n| n.as_ref() == "min" || n.as_ref().starts_with("vortex.min"));
        let max_col = fields
            .iter()
            .position(|n| n.as_ref() == "max" || n.as_ref().starts_with("vortex.max"));
        let (Some(min_idx), Some(max_idx)) = (min_col, max_col) else {
            continue;
        };
        let min_arr = stats.unmasked_field(min_idx);
        let max_arr = stats.unmasked_field(max_idx);
        for z in 0..stats.len() {
            let min_c = min_arr
                .execute_scalar(z, &mut exec)
                .ok()
                .and_then(|s| s.as_primitive_opt().and_then(|p| p.as_::<u32>()));
            let max_c = max_arr
                .execute_scalar(z, &mut exec)
                .ok()
                .and_then(|s| s.as_primitive_opt().and_then(|p| p.as_::<u32>()));
            ranges.push(min_c.zip(max_c));
        }
    }
    ranges
}

/// Builds a [`PreparedFileIndex`] from an opened [`VortexFile`], populating
/// both footer totals and real per-granule (`8,192`-parent-row) auxiliary
/// statistics (including partial final granules, `null_count`, `nan_count`,
/// `sum_i128`/`sum_overflow`, `dict_code_range`, and stable Iceberg field IDs).
pub(crate) async fn build_prepared_file_index_from_file(
    file: &VortexFile,
    sealed_schema: Option<&arrow::datatypes::Schema>,
    session: &VortexSession,
) -> PreparedFileIndex {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::layout::layouts::zoned::Zoned;

    let mut index = build_prepared_file_index_with_schema(file.footer(), sealed_schema);
    let row_count = file.row_count();
    let Ok(root_children) = file.footer().layout().children() else {
        return index;
    };
    let mut exec = session.create_execution_ctx();

    for (col_idx, col_layout) in root_children.iter().enumerate() {
        if col_idx >= index.columns.len() {
            break;
        }
        // Locate the top-level `Zoned` layout for this column (skipping Bloom
        // wrappers when present).
        let zoned_layout = if col_layout.is::<Zoned>() {
            Some(col_layout.clone())
        } else {
            col_layout
                .children()
                .ok()
                .and_then(|ch| ch.into_iter().find(|c| c.is::<Zoned>()))
        };
        let Some(zoned_layout) = zoned_layout else {
            continue;
        };
        let Some((zone_len, stats)) = read_zoned_stats_struct(file, &zoned_layout, session).await
        else {
            continue;
        };
        index.granule_rows = u32::try_from(zone_len).unwrap_or(8_192);

        let dict_ranges = read_dict_code_ranges(file, &zoned_layout, session).await;
        let names = stats.names();
        let find_col = |prefixes: &[&str]| -> Option<usize> {
            names.iter().position(|n| {
                let s = n.as_ref();
                prefixes.iter().any(|p| s == *p || s.starts_with(p))
            })
        };
        let min_idx = find_col(&["min", "vortex.min", "vortex.bounded_min"]);
        let max_idx = find_col(&["max", "vortex.max", "vortex.bounded_max"]);
        let min_trunc_idx = find_col(&["min_is_truncated"]);
        let max_trunc_idx = find_col(&["max_is_truncated"]);
        let null_idx = find_col(&["null_count", "vortex.null_count"]);
        let nan_idx = find_col(&["nan_count", "vortex.nan_count"]);
        let sum_i128_idx = find_col(&["vortex.sum_i128"]);
        let sum_v2_idx = find_col(&["vortex.sum_v2"]);

        let nzones = stats.len();
        let mut granules = Vec::with_capacity(nzones);
        for z in 0..nzones {
            let start = (z as u64).saturating_mul(zone_len as u64);
            let end = start.saturating_add(zone_len as u64).min(row_count);
            let zone_rows = end.saturating_sub(start);

            let mut exact = true;
            let min = min_idx.and_then(|i| {
                let s = stats.unmasked_field(i).execute_scalar(z, &mut exec).ok()?;
                stat_scalar_from_vortex(&s)
            });
            let max = max_idx.and_then(|i| {
                let s = stats.unmasked_field(i).execute_scalar(z, &mut exec).ok()?;
                stat_scalar_from_vortex(&s)
            });
            if let Some(i) = min_trunc_idx
                && stats
                    .unmasked_field(i)
                    .execute_scalar(z, &mut exec)
                    .ok()
                    .and_then(|s| s.as_bool_opt().and_then(|b| b.value()))
                    .unwrap_or(false)
            {
                exact = false;
            }
            if let Some(i) = max_trunc_idx
                && stats
                    .unmasked_field(i)
                    .execute_scalar(z, &mut exec)
                    .ok()
                    .and_then(|s| s.as_bool_opt().and_then(|b| b.value()))
                    .unwrap_or(false)
            {
                exact = false;
            }
            let null_count = null_idx
                .and_then(|i| {
                    stats
                        .unmasked_field(i)
                        .execute_scalar(z, &mut exec)
                        .ok()
                        .and_then(|s| s.as_primitive_opt().and_then(|p| p.as_::<u64>()))
                })
                .unwrap_or(0);
            let nan_count = nan_idx
                .and_then(|i| {
                    stats
                        .unmasked_field(i)
                        .execute_scalar(z, &mut exec)
                        .ok()
                        .and_then(|s| s.as_primitive_opt().and_then(|p| p.as_::<u64>()))
                })
                .unwrap_or(0);

            let mut sum_i128 = None;
            let mut sum_overflow = false;
            let sum_col = sum_i128_idx.or(sum_v2_idx);
            if let Some(i) = sum_col
                && let Ok(s) = stats.unmasked_field(i).execute_scalar(z, &mut exec)
            {
                if let Some(st) = s.as_struct_opt() {
                    let overflow_flag = st
                        .field_by_idx(1)
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    let is_empty = st
                        .field_by_idx(2)
                        .and_then(|f| f.as_bool_opt().and_then(|b| b.value()))
                        .unwrap_or(false);
                    if overflow_flag {
                        sum_overflow = true;
                        exact = false;
                    } else if !is_empty && let Some(sum_field) = st.field_by_idx(0) {
                        sum_i128 = extract_i128_from_scalar(&sum_field);
                    }
                } else if let Some(v) = extract_i128_from_scalar(&s) {
                    sum_i128 = Some(v);
                } else if s.is_null() && zone_rows > null_count {
                    sum_overflow = true;
                    exact = false;
                }
            }

            let dict_code_range = dict_ranges.get(z).copied().flatten();
            let non_null = u32::try_from(zone_rows.saturating_sub(null_count)).unwrap_or(u32::MAX);
            granules.push(GranuleStats {
                row_range: (start, end),
                min,
                max,
                non_null,
                null_count: u32::try_from(null_count).unwrap_or(u32::MAX),
                nan_count: u32::try_from(nan_count).unwrap_or(u32::MAX),
                sum_i128,
                sum_overflow,
                dict_code_range,
                exact,
            });
        }
        index.columns[col_idx].granules = granules;
    }

    index
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::ops::Range;
    use std::sync::Mutex;

    use arrow::array::{Array, AsArray, Int64Array, RecordBatch, StringArray};
    use arrow::datatypes::{DataType, Field, Int64Type, Schema};
    use async_trait::async_trait;
    use bytes::Bytes;
    use futures_util::stream::BoxStream;
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path;
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
    };
    use serde_json::{Value, json};
    use vortex::layout::LayoutRef;

    use super::super::exec::is_tenant_invariant_error;
    use super::super::exec::tests::FIXTURE_TENANT;
    use super::super::nested_pushdown::tests::{
        HotTable, fixture_batch, json_rows, logical_schema, texts, variant_of, write_file,
    };
    use super::*;
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::storage::BifrostStorage;
    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::KEY_TENANT;
    use crate::vortex::tests::{open, write_sealed, write_with_segments};
    use wyrd_types::variant::variant_field;

    /// The ranged reads and `HEAD` requests a logged store served, in order.
    #[derive(Debug, Default)]
    pub(crate) struct ReadLog {
        ranges: Mutex<Vec<object_store::GetRange>>,
        heads: std::sync::atomic::AtomicUsize,
    }

    impl ReadLog {
        /// The byte ranges read so far from an object of `len` bytes.
        ///
        /// # Panics
        /// Panics when a logged range does not fit the object.
        pub(crate) fn ranges(&self, len: u64) -> Vec<Range<u64>> {
            self.ranges
                .lock()
                .expect("read log")
                .iter()
                .map(|range| range.as_range(len).expect("a logged range fits"))
                .collect()
        }

        /// Number of `HEAD` requests served so far.
        pub(crate) fn head_count(&self) -> usize {
            self.heads.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Logs `range`.
        fn push(&self, range: object_store::GetRange) {
            self.ranges.lock().expect("read log").push(range);
        }

        /// Logs one `HEAD` request.
        fn push_head(&self) {
            self.heads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A store that logs every ranged read before delegating it.
    #[derive(Debug)]
    pub(crate) struct LoggedStore {
        /// The store every call delegates to.
        pub(crate) inner: Arc<dyn ObjectStore>,
        /// Where ranged reads are logged.
        pub(crate) log: Arc<ReadLog>,
    }

    impl fmt::Display for LoggedStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "LoggedStore({})", self.inner)
        }
    }

    #[async_trait]
    impl ObjectStore for LoggedStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            if options.head {
                self.log.push_head();
            }
            if let Some(range) = &options.range {
                self.log.push(range.clone());
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            for range in ranges {
                self.log.push(range.clone().into());
            }
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&Path>,
            offset: &Path,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }

        async fn rename_opts(
            &self,
            from: &Path,
            to: &Path,
            options: RenameOptions,
        ) -> object_store::Result<()> {
            self.inner.rename_opts(from, to, options).await
        }
    }

    /// The fixture warehouse under `root`, its store logging ranged reads to
    /// `log`.
    ///
    /// # Panics
    /// Panics when the fixture storage is shared.
    pub(in crate::oracle) fn logged_warehouse(
        root: &std::path::Path,
        log: &Arc<ReadLog>,
    ) -> Arc<BifrostIcebergStorage> {
        let Ok(storage) = Arc::try_unwrap(BifrostStorage::for_test(root, true)) else {
            panic!("a fresh fixture storage is unshared");
        };
        let log = Arc::clone(log);
        let storage = storage.with_objects_for_test(|inner| Arc::new(LoggedStore { inner, log }));
        Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage),
            &format!("file://{}", root.display()),
        ))
    }

    /// The fixture rows as a sealed Vortex object for the fixture tenant.
    fn vortex_fixture(shredded: bool) -> Bytes {
        Bytes::from(write_sealed(&fixture_batch(shredded), &[], *FIXTURE_TENANT))
    }

    /// The byte ranges of every segment under the layout at `path` in
    /// `bytes`'s footer, each name a child of the layout before it, past
    /// any wrapping layout.
    ///
    /// # Panics
    /// Panics when a name is not a child on the path.
    pub(crate) fn segment_ranges(bytes: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
        let file = open(bytes.to_vec());
        let mut node: LayoutRef = Arc::clone(file.footer().layout());
        for name in path {
            let parent = node;
            node = parent
                .depth_first_traversal()
                .map(|layout| layout.expect("layout"))
                .find_map(|layout| {
                    layout
                        .child_names()
                        .zip(layout.children().expect("children"))
                        .find_map(|(child, layout)| (child.as_ref() == *name).then_some(layout))
                })
                .unwrap_or_else(|| panic!("no child {name} on {path:?}"));
        }
        let segments = file.footer().segment_map();
        node.depth_first_traversal()
            .flat_map(|layout| layout.expect("layout").segment_ids())
            .map(|id| {
                let spec = &segments[*id as usize];
                spec.offset..spec.offset + u64::from(spec.length)
            })
            .collect()
    }

    /// Whether any of `reads` overlaps any of `segments`.
    pub(crate) fn overlaps(reads: &[Range<u64>], segments: &[Range<u64>]) -> bool {
        reads.iter().any(|read| {
            segments
                .iter()
                .any(|segment| read.start < segment.end && segment.start < read.end)
        })
    }

    /// A Vortex hot leaf returns exactly what the Parquet hot leaf returns for
    /// the same rows, shredded or not: struct fields and a null struct,
    /// Variant keys across shredded, residual, mistyped and absent values,
    /// whole Variants, span-shaped lists of Variants, and a pushed Variant
    /// predicate.
    #[tokio::test]
    async fn vortex_hot_scan_reads_exactly_what_parquet_reads() {
        for shredded in [true, false] {
            let parquet = HotTable::new(&write_file(shredded), logical_schema());
            let vortex = HotTable::new_vortex(&vortex_fixture(shredded), logical_schema());
            for sql in [
                "SELECT s['a'] AS s_a, s['b'] AS s_b, v ->> 'a' AS v_a, v ->> 'b' AS v_b, \
                 v ->> 'c' AS v_c FROM t ORDER BY id",
                "SELECT id, s FROM t ORDER BY id",
                "SELECT id FROM t WHERE v ->> 'a' = '2' ORDER BY id",
            ] {
                let expected = parquet.sql(sql).await;
                let read = vortex.sql(sql).await;
                assert_eq!(
                    read.columns(),
                    expected.columns(),
                    "{sql}, shredded {shredded}"
                );
            }
            assert_eq!(
                json_rows(
                    vortex
                        .sql("SELECT v FROM t ORDER BY id")
                        .await
                        .column(0)
                        .as_ref()
                ),
                [
                    json!({"a": 1, "b": "x"}),
                    json!({"a": 2, "c": true}),
                    json!({"a": "str"}),
                    Value::Null,
                ],
                "shredded {shredded}"
            );
            let events = "SELECT id, events FROM t ORDER BY id";
            let (read, expected) = (vortex.sql(events).await, parquet.sql(events).await);
            assert_eq!(read.num_rows(), expected.num_rows());
            let attributes = |batch: &RecordBatch| {
                let lists = batch.column(1).as_list::<i32>();
                (0..lists.len())
                    .map(|row| {
                        (!lists.is_null(row)).then(|| {
                            let element = lists.value(row);
                            let element = element.as_struct();
                            (
                                texts(
                                    &RecordBatch::from(element.clone())
                                        .project(&[0])
                                        .expect("name"),
                                ),
                                json_rows(element.column(1).as_ref()),
                            )
                        })
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                attributes(&read),
                attributes(&expected),
                "shredded {shredded}"
            );
        }
    }

    /// The bytes an open reads before it knows the file's layout: the
    /// footer read covers at most this many bytes at the object's tail.
    const FOOTER_WINDOW: u64 = 1 << 16;

    /// The ranges of the segments under `path` in `file` that lie wholly
    /// before its footer window, so only a payload read can fetch them.
    pub(crate) fn payload_ranges(file: &Bytes, path: &[&str]) -> Vec<Range<u64>> {
        let window = file.len() as u64 - FOOTER_WINDOW;
        segment_ranges(file, path)
            .into_iter()
            .filter(|range| range.end <= window)
            .collect()
    }

    /// Reading one shredded Variant key fetches that key's typed leaf and
    /// never the bytes of its shredded sibling.
    #[tokio::test]
    async fn vortex_variant_key_read_skips_its_shredded_sibling() {
        let rows = 50_000_i64;
        let documents = (0..rows)
            .map(|row| {
                format!(
                    r#"{{"a":{row},"b":"{}"}}"#,
                    hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
                )
            })
            .collect::<Vec<_>>();
        let documents = documents
            .iter()
            .map(|doc| Some(doc.as_str()))
            .collect::<Vec<_>>();
        let variant = variant_of(
            &documents,
            Some([("a", DataType::Int64), ("b", DataType::Utf8)]),
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            variant_field("v", true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("v", variant.data_type().clone(), true)
                    .with_metadata(variant_field("v", true).metadata().clone()),
            ])),
            vec![Arc::new(Int64Array::from_iter_values(0..rows)), variant],
        )
        .expect("batch");
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let own = payload_ranges(&file, &["v", "typed_value", "a"]);
        let sibling = payload_ranges(&file, &["v", "typed_value", "b"]);
        assert!(
            !own.is_empty() && !sibling.is_empty(),
            "both leaves precede the footer"
        );

        let table = HotTable::new_vortex(&file, schema);
        let read = table.sql("SELECT v ->> 'a' FROM t WHERE id = 49999").await;
        assert_eq!(texts(&read), [vec![Some("49999".to_owned())]]);
        let reads = table.reads().ranges(file.len() as u64);
        assert!(overlaps(&reads, &own), "the key's own leaf is read");
        assert!(
            !overlaps(&reads, &sibling),
            "the sibling leaf is not read: {reads:?}, sibling {sibling:?}"
        );
    }

    /// A file too large for the opening footer read: `rows` ids and names.
    pub(in crate::oracle) fn large_batch(rows: i64) -> RecordBatch {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(Field::new("id", DataType::Int64, false), "1"),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(Int64Array::from_iter_values(0..rows)),
                Arc::new(StringArray::from_iter_values((0..rows).map(|row| {
                    hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes())
                }))),
            ],
        )
        .expect("batch")
    }

    /// A repeated hot scan of a warehouse object is served from the node's
    /// byte cache: the second query returns the same rows and reads no data
    /// segment from the store.
    #[tokio::test]
    async fn vortex_repeated_hot_scan_reads_segments_from_the_byte_cache() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&file, batch.schema());
        let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
        let first = table.sql(sql).await;
        assert_eq!(first.num_rows(), 10);
        let stored = table.reads().ranges(len).len();
        assert!(stored > 0, "the first scan reads the store");
        assert_eq!(table.sql(sql).await, first);
        assert_eq!(
            table.reads().ranges(len).len(),
            stored,
            "the repeated scan is served from the cache: {:?} of {len}",
            table.reads().ranges(len)
        );
    }

    /// A warehouse object that vanished after its footer and one column's
    /// segments were cached fails as stale via [`StaleMarkingReads`] when a
    /// subsequent scan fetches an uncached segment (Scenario 3.2).
    ///
    /// # Panics
    /// Panics when the second scan yields rows or fails without the stale marker.
    #[tokio::test]
    async fn vanished_vortex_object_fails_as_stale_on_uncached_segment() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());
        // Warm footer + `id` column segment; `name` remains uncached.
        assert_eq!(table.sql("SELECT id FROM t").await.num_rows(), 20_000);
        table.remove_vortex_object();
        // Querying the uncached `name` column must fail as stale via StaleMarkingReads.
        let plan = table.plan("SELECT name FROM t").await;
        let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
            .await
            .expect_err("a vanished object with an uncached segment must fail as stale");
        assert!(
            super::super::exec::is_stale_iceberg_object_error(&error),
            "{error}"
        );
    }

    /// Warm footer-cache hits on snapshot-pinned immutable warehouse objects
    /// issue zero `store.head()` calls (Scenario 3.1).
    #[tokio::test]
    async fn warm_footer_cache_issues_zero_head_calls() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());
        let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY id";
        assert_eq!(table.sql(sql).await.num_rows(), 10);
        let heads_after_first = table.reads().head_count();
        assert_eq!(table.sql(sql).await.num_rows(), 10);
        assert_eq!(
            table.reads().head_count(),
            heads_after_first,
            "warm footer-cache hits must issue zero store.head() calls"
        );
    }

    /// Cross-query [`OpenedVortexFileCache`] reuses the validated `VortexFile`
    /// and `LayoutReader` for the same `(path, tenant)` and rejects a wrong
    /// tenant against the same cached path with `QueryTenantInvariant`
    /// (Scenario 3.2).
    #[tokio::test]
    async fn opened_vortex_file_cache_reuses_entry_and_isolates_tenants() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let batch = large_batch(2_000);
        let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let size = bytes.len() as u64;
        let path = Path::from("tenant/cache_test.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let store = warehouse.storage().objects();
        let meta_cache = warehouse
            .storage()
            .metadata_cache()
            .expect("metadata cache");
        let data_cache = warehouse.storage().data_cache();
        let resources = warehouse.storage().metadata_resources();

        let first = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("first open");
        let second = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("second open hits cross-query cache");
        assert!(
            Arc::ptr_eq(&first, &second),
            "second open must reuse the exact cached CachedOpenedVortexFile"
        );

        let wrong_tenant = DataTenantId::new_v7();
        let err = open_cached_vortex_file(
            store,
            meta_cache,
            data_cache,
            resources,
            wrong_tenant,
            path.to_string(),
            size,
        )
        .await
        .expect_err("wrong tenant against cached path must fail");
        assert!(
            is_tenant_invariant_error(&err),
            "expected QueryTenantInvariant, got: {err}"
        );
    }

    /// A cached segment lookup that Vortex polled once and then left waiting
    /// does not keep a lookup the scan demands from finishing: a lookup reads
    /// no store, so each is answered on its first poll.
    ///
    /// # Panics
    /// Panics when a lookup is not answered on its first poll, or the
    /// demanded lookup does not return its cached segment within the
    /// deadline.
    #[tokio::test]
    async fn cached_segment_lookups_finish_beside_unpolled_lookups() {
        use futures_util::FutureExt as _;

        let path = Path::from("object.vortex");
        let cache = Arc::new(RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        ));
        for id in 0..8 {
            cache.put_segment(&path, id, &[1; 8], 8);
        }
        let segments = CachedSegments {
            cache,
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: true,
        };
        let mut waiting: Vec<_> = (0..7).map(|id| segments.get(SegmentId::from(id))).collect();
        for lookup in &mut waiting {
            assert!(
                lookup.now_or_never().is_some(),
                "a cached lookup is answered on its first poll"
            );
        }
        let demanded = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            segments.get(SegmentId::from(7)),
        )
        .await
        .expect("the demanded lookup finishes")
        .expect("the object exists");
        assert_eq!(demanded.as_deref(), Some(&[1_u8; 8][..]));
    }

    /// `trace_id = <16-byte literal>` over a `FixedSizeBinary(16)` Bloom
    /// column runs natively in the Vortex scan, keeps exactly its row, and
    /// for an absent value reads no data segment: every Bloom zone rules it
    /// out.
    #[tokio::test]
    async fn vortex_trace_id_equality_is_native_and_bloom_pruned() {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let rows = 4 * 8192_u32;
        let trace = |row: u32| {
            let mut trace = [0_u8; 16];
            trace.copy_from_slice(&blake3::hash(&row.to_le_bytes()).as_bytes()[..16]);
            trace
        };
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(
                    Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                    "1",
                ),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter((0..rows).map(trace))
                        .expect("trace ids"),
                ),
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|row| format!("span-{row}")),
                )),
            ],
        )
        .expect("batch");
        let file = Bytes::from(write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT));
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&file, batch.schema());
        let query = |trace: [u8; 16]| {
            format!(
                "SELECT name FROM t WHERE trace_id = X'{}'",
                hex::encode(trace)
            )
        };

        let plan = table.plan(&query(trace(20_000))).await;
        let names = table.run(Arc::clone(&plan)).await;
        assert_eq!(
            names
                .iter()
                .flat_map(|batch| batch.column(0).as_string::<i32>().iter())
                .collect::<Vec<_>>(),
            [Some("span-20000")]
        );
        assert!(
            crate::vortex::tests::filter_in_vortex_scan(plan.as_ref()),
            "the equality runs natively in the Vortex scan: {plan:?}"
        );

        let before = table.reads().ranges(len).len();
        let plan = table.plan(&query([0xAB; 16])).await;
        assert!(
            table
                .run(Arc::clone(&plan))
                .await
                .iter()
                .all(|batch| batch.num_rows() == 0)
        );
        let data = [
            segment_ranges(&file, &["trace_id"]),
            segment_ranges(&file, &["name"]),
        ]
        .concat()
        .into_iter()
        .filter(|range| range.end <= len - FOOTER_WINDOW)
        .collect::<Vec<_>>();
        let reads = table.reads().ranges(len).split_off(before);
        assert!(!data.is_empty(), "the data segments precede the footer");
        assert!(
            !overlaps(&reads, &data),
            "an absent trace reads no data segment: {reads:?}"
        );
    }

    /// An object with a foreign or missing tenant, or no schema segment, is
    /// refused when it is opened: the scan fails with the tenant invariant
    /// for a tenant failure and the seal refusal otherwise, emits no rows,
    /// and reads only the object's tail, while a sealed object reads its
    /// payload.
    #[tokio::test]
    async fn vortex_hot_scan_refuses_unproven_objects_before_their_payload() {
        let batch = large_batch(100_000);
        let schema = batch.schema();
        let no_schema = vec![
            (
                KEY_TENANT,
                vortex::buffer::ByteBuffer::copy_from(FIXTURE_TENANT.to_string().as_bytes()),
            ),
            (
                crate::vortex::KEY_IDENTITY,
                vortex::buffer::ByteBuffer::copy_from(b"{}"),
            ),
        ];
        for (file, tenant_refusal) in [
            (write_sealed(&batch, &[], DataTenantId::new_v7()), true),
            (write_with_segments(&batch, Vec::new()), true),
            (write_with_segments(&batch, no_schema), false),
        ] {
            let len = file.len() as u64;
            assert!(
                len > 4 * FOOTER_WINDOW,
                "the payload lies before the footer window"
            );
            let table = HotTable::new_vortex(&Bytes::from(file), Arc::clone(&schema));
            let plan = table.plan("SELECT name FROM t").await;
            let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
                .await
                .expect_err("an unproven object is refused");
            assert_eq!(is_tenant_invariant_error(&error), tenant_refusal, "{error}");
            let reads = table.reads().ranges(len);
            assert!(
                reads.iter().all(|read| read.start >= len - FOOTER_WINDOW),
                "a refused object is read only in its footer window: {reads:?}"
            );
        }

        let file = write_sealed(&batch, &[], *FIXTURE_TENANT);
        let len = file.len() as u64;
        let table = HotTable::new_vortex(&Bytes::from(file), schema);
        assert_eq!(table.sql("SELECT name FROM t").await.num_rows(), 100_000);
        assert!(
            table
                .reads()
                .ranges(len)
                .iter()
                .any(|read| read.start < len - FOOTER_WINDOW),
            "a sealed object reads its payload"
        );
    }

    /// A table that renamed a column and added a nullable one reads a Vortex
    /// object by field ID exactly as it reads the Parquet object: the renamed
    /// column keeps its values and the added one reads null.
    #[tokio::test]
    async fn vortex_hot_scan_resolves_renames_and_additions_by_field_id() {
        let with_id = |field: &Field, name: &str, id: &str| {
            Field::new(name, field.data_type().clone(), field.is_nullable()).with_metadata(
                HashMap::from([(PARQUET_FIELD_ID.to_owned(), id.to_owned())]),
            )
        };
        let logical = logical_schema();
        let evolved = Arc::new(Schema::new(vec![
            with_id(logical.field(0), "ident", "1"),
            with_id(&Field::new("added", DataType::Utf8, true), "added", "99"),
        ]));
        let sql = "SELECT ident, added FROM t ORDER BY ident";
        let read = HotTable::new_vortex(&vortex_fixture(true), Arc::clone(&evolved))
            .sql(sql)
            .await;
        let expected = HotTable::new(&write_file(true), evolved).sql(sql).await;
        assert_eq!(read.columns(), expected.columns());
        assert_eq!(
            read.column(0).as_primitive::<Int64Type>().values().to_vec(),
            [1, 2, 3, 4]
        );
        assert_eq!(read.column(1).null_count(), 4);
    }

    /// A span-shaped `FixedSizeBinary` Bloom column is written as a
    /// `wyrd.bloom.v1` filter recorded in the seal with its field ID and the
    /// shared FPP, reads back at its declared width, and an equality
    /// predicate on it keeps exactly its row for every inserted value.
    #[tokio::test]
    async fn vortex_bloom_column_keeps_every_inserted_value() {
        let id = |field: Field, id: &str| {
            field.with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let traces = 1_u8..=40;
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                id(
                    Field::new("trace_id", DataType::FixedSizeBinary(16), false),
                    "1",
                ),
                id(Field::new("name", DataType::Utf8, false), "2"),
            ])),
            vec![
                Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter(
                        traces.clone().map(|trace| [trace; 16]),
                    )
                    .expect("trace ids"),
                ),
                Arc::new(StringArray::from_iter_values(
                    traces.clone().map(|trace| format!("span-{trace}")),
                )),
            ],
        )
        .expect("batch");
        let file = write_sealed(&batch, &["trace_id"], *FIXTURE_TENANT);
        assert_eq!(
            Vec::from_iter(crate::vortex::evidence::bloom_columns(
                open(file.clone()).footer()
            )),
            ["trace_id"]
        );
        let table = HotTable::new_vortex(&Bytes::from(file), batch.schema());
        assert_eq!(
            table
                .sql("SELECT trace_id FROM t ORDER BY name")
                .await
                .column(0)
                .data_type(),
            &DataType::FixedSizeBinary(16)
        );
        for trace in traces {
            let names = table
                .sql(&format!(
                    "SELECT name FROM t WHERE trace_id = X'{}'",
                    hex::encode([trace; 16])
                ))
                .await;
            assert_eq!(texts(&names), [vec![Some(format!("span-{trace}"))]]);
        }
    }

    /// A bulk scan with `cache_writes = false` must still read hot segments
    /// from [`RangeCache`] while refusing to insert new segments or evict hot
    /// entries.
    #[tokio::test]
    async fn cached_segments_scan_resistance_preserves_hot_segments() {
        let cache = Arc::new(RangeCache::new(
            1_024,
            crate::resources::OracleResources::for_test().metadata(),
        ));
        let path = Path::from("tenant/spans/hot.vortex");
        let hot_writer = CachedSegments {
            cache: Arc::clone(&cache),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: true,
        };
        hot_writer
            .put(SegmentId::from(1), ByteBuffer::copy_from(vec![7_u8; 512]))
            .await
            .expect("hot segment put");

        let bulk_reader = CachedSegments {
            cache: Arc::clone(&cache),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: false,
        };
        // Bulk scan still benefits from hot cached segment 1.
        let hit = bulk_reader
            .get(SegmentId::from(1))
            .await
            .expect("hot get")
            .expect("hot segment must hit");
        assert_eq!(hit.as_slice(), &[7_u8; 512]);

        // Bulk scan writes many segments exceeding cache limit; none are admitted.
        for seg in 2..10_u32 {
            bulk_reader
                .put(SegmentId::from(seg), ByteBuffer::copy_from(vec![9_u8; 512]))
                .await
                .expect("bulk put");
        }
        assert!(
            cache.peek_segment(&path, 2).is_none(),
            "bulk scan with cache_writes=false must not insert into RangeCache"
        );
        assert!(
            cache.peek_segment(&path, 1).is_some(),
            "bulk scan with cache_writes=false must not evict hot segments"
        );
    }

    /// Scenario 5.1: `VortexSource` enables `scan_v2 = true` (preserved through
    /// `VortexPhysicalCodec`), accepts `DynamicFilterPhysicalExpr` for TopK
    /// (`ORDER BY ... LIMIT N`), returns exact rows, and reports non-zero
    /// `bytes_scanned` metrics.
    ///
    /// # Panics
    /// Panics if `scan_v2` is not enabled, codec round-trip drops `scan_v2`,
    /// TopK dynamic filter pushdown is absent, rows differ, or `bytes_scanned`
    /// is zero.
    #[tokio::test]
    async fn vortex_v2_topk_dynamic_filter_and_codec_roundtrip() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());

        let plan = table
            .plan("SELECT id, name FROM t ORDER BY id DESC LIMIT 10")
            .await;
        // Re-run DataFusion's FilterPushdown after HotTable swaps in VortexSource so
        // SortExec::TopK pushes its DynamicFilterPhysicalExpr into VortexSource.
        let plan = datafusion::physical_optimizer::PhysicalOptimizerRule::optimize(
            &datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new_post_optimization(
            ),
            plan,
            table.context().state().config_options(),
        )
        .expect("FilterPushdown optimize");
        let display = datafusion::physical_plan::displayable(plan.as_ref())
            .indent(true)
            .to_string();
        assert!(
            display.contains("DynamicFilter"),
            "TopK plan must push DynamicFilter into VortexSource (scan_v2=true):\n{display}"
        );

        // Verify VortexPhysicalCodec preserves scan_v2 = true on DataSourceExec.
        let mut found_vortex = false;
        let codec = vortex_stage_codec();
        datafusion::common::tree_node::TreeNode::apply(&plan, |node| {
            if let Some(exec) = (node.as_ref() as &dyn std::any::Any)
                .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                && let Some(config) = (exec.data_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>(
                )
                && let Some(src) = (config.file_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<VortexSource>()
            {
                assert!(src.options().scan_v2, "VortexSource must enable scan_v2");
                let encoded = datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec(
                    Arc::clone(node),
                    &codec,
                )
                .expect("encode DataSourceExec");
                let decoded =
                    datafusion_proto::bytes::physical_plan_from_bytes_with_extension_codec(
                        &encoded,
                        &table.context().task_ctx(),
                        &codec,
                    )
                    .expect("decode DataSourceExec");
                let decoded_exec = (decoded.as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::source::DataSourceExec>()
                    .expect("decoded DataSourceExec");
                let decoded_cfg = (decoded_exec.data_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<datafusion::datasource::physical_plan::FileScanConfig>()
                    .expect("decoded FileScanConfig");
                let decoded_src = (decoded_cfg.file_source().as_ref() as &dyn std::any::Any)
                    .downcast_ref::<VortexSource>()
                    .expect("decoded VortexSource");
                assert!(
                    decoded_src.options().scan_v2,
                    "VortexPhysicalCodec must preserve scan_v2 = true"
                );
                found_vortex = true;
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk plan");
        assert!(found_vortex, "plan must contain a VortexSource");

        let batches =
            datafusion::physical_plan::collect(Arc::clone(&plan), table.context().task_ctx())
                .await
                .expect("collect TopK");
        let ids: Vec<i64> = batches
            .iter()
            .flat_map(|b| {
                b.column(0)
                    .as_primitive::<Int64Type>()
                    .values()
                    .iter()
                    .copied()
            })
            .collect();
        let expected: Vec<i64> = (19_990..20_000).rev().collect();
        assert_eq!(ids, expected, "TopK must return exact top 10 rows");

        let mut total_bytes_scanned = 0_usize;
        datafusion::common::tree_node::TreeNode::apply(&plan, |node| {
            if let Some(metrics) = node.metrics()
                && let Some(bytes) = metrics.sum_by_name("bytes_scanned")
            {
                total_bytes_scanned += bytes.as_usize();
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk metrics");
        assert!(
            total_bytes_scanned > 0,
            "V2 TopK scan must report non-zero bytes_scanned"
        );
    }

    /// Scenario 5.1: Hash join and selective filter on Vortex V2 return exact
    /// rows and report truthful `bytes_scanned` and zone-pruning metrics.
    ///
    /// # Panics
    /// Panics if results are wrong or V2 scan metrics are missing.
    #[tokio::test]
    async fn vortex_v2_hash_join_and_selective_filter_report_truthful_metrics() {
        let batch = large_batch(20_000);
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());

        // Hash join with dynamic filter pushdown between two Vortex scans.
        let join_rows = table
            .sql(
                "SELECT a.id, a.name FROM t AS a \
                 JOIN t AS b ON a.id = b.id \
                 WHERE b.id IN (10, 15000, 19999) \
                 ORDER BY a.id",
            )
            .await;
        let join_ids: Vec<i64> = join_rows
            .column(0)
            .as_primitive::<Int64Type>()
            .values()
            .to_vec();
        assert_eq!(join_ids, vec![10, 15_000, 19_999]);

        // Selective filter triggering V2 zone pruning.
        let filter_plan = table.plan("SELECT id, name FROM t WHERE id >= 19500").await;
        let batches = datafusion::physical_plan::collect(
            Arc::clone(&filter_plan),
            table.context().task_ctx(),
        )
        .await
        .expect("collect selective filter");
        let row_count: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(row_count, 500);

        let mut bytes_scanned = 0_usize;
        let mut page_rows_pruned = 0_usize;
        let mut rg_pruned = 0_usize;
        datafusion::common::tree_node::TreeNode::apply(&filter_plan, |node| {
            if let Some(metrics) = node.metrics() {
                for metric in metrics.iter() {
                    match metric.value() {
                        datafusion::physical_plan::metrics::MetricValue::Count { name, count }
                            if name.as_ref() == "bytes_scanned" =>
                        {
                            bytes_scanned += count.value();
                        }
                        datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                            name,
                            pruning_metrics,
                        } if name.as_ref() == "page_index_rows_pruned" => {
                            page_rows_pruned += pruning_metrics.pruned();
                        }
                        datafusion::physical_plan::metrics::MetricValue::PruningMetrics {
                            name,
                            pruning_metrics,
                        } if name.as_ref() == "row_groups_pruned_statistics" => {
                            rg_pruned += pruning_metrics.pruned();
                        }
                        _ => {}
                    }
                }
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        })
        .expect("walk metrics");
        assert!(
            bytes_scanned > 0,
            "V2 selective scan must report bytes_scanned"
        );
        assert!(
            page_rows_pruned > 0 || rg_pruned > 0,
            "V2 selective scan must report non-zero pruning metrics (page_rows_pruned={page_rows_pruned}, rg_pruned={rg_pruned})"
        );
    }

    /// Scenario 5.1: 1-lane execution (`scan_concurrency = Some(1)`) and
    /// mid-scan stream cancellation over a multi-batch Variant + Bloom Vortex
    /// file complete cleanly without deadlocking or leaking lanes.
    ///
    /// # Panics
    ///
    /// Panics if 1-lane execution deadlocks, does not produce multiple batches,
    /// or fails to settle after mid-scan cancellation.
    #[tokio::test]
    async fn vortex_v2_one_lane_and_mid_scan_cancellation_complete_cleanly() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::physical_plan::ExecutionPlan;

        const TOTAL_ROWS: usize = 20_000;
        let ids: Vec<i64> = (0..i64::try_from(TOTAL_ROWS).expect("rows fit i64")).collect();
        let names: Vec<String> = (0..TOTAL_ROWS).map(|i| format!("row-{i:06}")).collect();
        let regions: Vec<String> = (0..TOTAL_ROWS)
            .map(|i| format!(r#"{{"region":"r{}"}}"#, i % 16))
            .collect();
        let variants = variant_of(
            &regions.iter().map(|s| Some(s.as_str())).collect::<Vec<_>>(),
            None,
        );
        let mut v_meta = variant_field("v", true).metadata().clone();
        v_meta.insert(PARQUET_FIELD_ID.to_owned(), "3".to_owned());
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
            Field::new("name", DataType::Utf8, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "2".to_owned(),
            )])),
            Field::new("v", variants.data_type().clone(), true).with_metadata(v_meta),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(names)),
                variants,
            ],
        )
        .expect("multi-batch Variant fixture");
        let file = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = file.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/one_lane_cancel.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, file.into())
            .await
            .expect("put vortex file");

        let make_one_lane_exec = || -> Arc<dyn ExecutionPlan> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                *FIXTURE_TENANT,
                &schema,
                true,
                Some(1),
            );
            let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .build();
            DataSourceExec::from_data_source(config)
        };

        let ctx = datafusion::prelude::SessionContext::new();
        let plan = make_one_lane_exec();
        let mut stream = plan
            .execute(0, ctx.task_ctx())
            .expect("execute 1-lane partition 0");
        // Pull first batch from a >2-batch fixture and drop stream mid-scan.
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
            .await
            .expect("1-lane V2 Variant scan must not deadlock")
            .expect("at least one batch")
            .expect("first batch ok");
        assert!(
            first.num_rows() > 0 && first.num_rows() < TOTAL_ROWS,
            "fixture must span multiple batches for true mid-scan cancellation (got {} of {TOTAL_ROWS})",
            first.num_rows()
        );
        drop(stream);
        tokio::task::yield_now().await;

        // Follow-up 1-lane full scan must complete cleanly without stuck lanes.
        let followup = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            datafusion::physical_plan::collect(make_one_lane_exec(), ctx.task_ctx()),
        )
        .await
        .expect("follow-up 1-lane scan must not deadlock")
        .expect("follow-up 1-lane scan succeeds");
        let total: usize = followup.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(total, TOTAL_ROWS);
    }

    /// `OpenedVortexFileCache` charges actual retained footer,
    /// seal metadata, and schema bytes, refuses caching when the ledger cannot
    /// cover an entry, holds its charge independently after ordinary
    /// `FileMetadataCache` eviction, and releases only when the final `Arc`
    /// owner drops.
    ///
    /// # Panics
    ///
    /// Panics if accounting undercharges, eviction drops the reservation early,
    /// final-owner drop leaks bytes, or over-budget entries are cached.
    #[tokio::test]
    async fn opened_vortex_file_cache_charges_retained_memory_refuses_and_releases_on_final_owner()
    {
        // Build a wide (24-column) multi-zone file so footer + schema materially
        // exceed the old flat `4096 + 32 * segment_count` estimate.
        const ROWS: usize = 16_384;
        const COLS: usize = 24;
        let fields: Vec<Field> = (0..COLS)
            .map(|c| {
                let mut f =
                    Field::new(format!("wide_metric_column_{c:02}"), DataType::Int64, false);
                f.set_metadata(HashMap::from([(
                    PARQUET_FIELD_ID.to_owned(),
                    (c + 1).to_string(),
                )]));
                f
            })
            .collect();
        let schema = Arc::new(Schema::new(fields));
        let arrays: Vec<arrow::array::ArrayRef> = (0..COLS)
            .map(|c| {
                let col_factor = i64::try_from(c + 1).expect("col fits i64");
                let row_end = i64::try_from(ROWS).expect("rows fit i64");
                Arc::new(Int64Array::from(
                    (0..row_end).map(|r| r * col_factor).collect::<Vec<_>>(),
                )) as arrow::array::ArrayRef
            })
            .collect();
        let batch = RecordBatch::try_new(schema, arrays).expect("wide batch");
        let bytes = Bytes::from(write_sealed(
            &batch,
            &["wide_metric_column_00"],
            *FIXTURE_TENANT,
        ));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let managed_bytes = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes as u64;
        let policy = crate::storage::BifrostStoragePolicy::resolve(
            crate::storage::BifrostStorageConfig::default(),
            managed_bytes,
            true,
        )
        .expect("storage policy");
        let storage = Arc::new(
            BifrostStorage::new(
                &wyrd_storage::BackendConfig::Local {
                    root: dir.path().to_path_buf(),
                },
                policy,
            )
            .expect("storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("oracle caches"),
        );
        let path = Path::from("tenant/wide_accounting.vortex");
        storage
            .objects()
            .put(&path, bytes.clone().into())
            .await
            .expect("put wide file");

        let meta_cache = storage.metadata_cache().expect("metadata cache");
        let data_cache = storage.data_cache();
        let resources = storage.metadata_resources();
        let idle = used();

        let entry = open_cached_vortex_file(
            storage.objects(),
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path.to_string(),
            size,
        )
        .await
        .expect("open wide file");
        // Exercise ephemeral sizing_reader and drop it; entry must not retain
        // unbounded decoded zone maps across queries.
        let reader = entry.sizing_reader().expect("ephemeral sizing reader");
        drop(reader);

        let expected_charge = estimate_opened_file_bytes(
            &CachedVortexMetadata::new(entry.file()),
            entry.storage_schema(),
            entry.sizing_summary(),
        );
        assert_eq!(entry.charged_bytes(), expected_charge);
        assert!(
            entry.charged_bytes() > 4_096 + entry.file().footer().segment_map().len() * 32,
            "wide file charge ({}) must exceed flat heuristic",
            entry.charged_bytes()
        );

        // Evict ordinary FileMetadataCache and RangeCache entries;
        // OpenedVortexFileCache must retain its own ledger charge for the wide file.
        meta_cache.clear();
        if let Some(dc) = data_cache {
            dc.clear_for_test();
        }
        assert_eq!(
            used(),
            idle + expected_charge,
            "OpenedVortexFileCache must hold its own ledger charge after FooterCache eviction"
        );

        // Obtain an execution-facing CachedFileMetadataEntry through
        // OpenedFileMetadataCache before evicting the cache and dropping `entry`.
        let exec_cache = OpenedFileMetadataCache {
            inner: Arc::clone(meta_cache),
            tenant: *FIXTURE_TENANT,
        };
        let exec_meta = exec_cache
            .get(&path)
            .expect("execution metadata cache must hit OpenedVortexFileCache");
        assert!(
            exec_meta
                .file_metadata
                .as_any()
                .downcast_ref::<CachedVortexMetadata>()
                .is_some(),
            "ChargedOpenedFileMetadata must expose CachedVortexMetadata via as_any()"
        );

        // Evict from OpenedVortexFileCache and drop `entry` while execution
        // still retains `exec_meta`: the ledger charge must remain held.
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        drop(entry);
        assert_eq!(
            used(),
            idle + expected_charge,
            "reservation must stay alive while execution retains CachedFileMetadataEntry"
        );
        drop(exec_meta);
        assert_eq!(
            used(),
            idle,
            "dropping final execution metadata owner must release the full reservation"
        );

        // Refusal under budget: leave fewer bytes than `expected_charge` and
        // verify open_cached_vortex_file still succeeds without caching.
        let path2 = Path::from("tenant/wide_refused.vortex");
        storage
            .objects()
            .put(&path2, bytes.into())
            .await
            .expect("put second wide file");
        let cap = oracle
            .snapshot()
            .expect("snapshot")
            .plan
            .managed_memory_bytes;
        let fill = oracle
            .metadata()
            .try_reserve_metadata(cap.saturating_sub(idle).saturating_sub(expected_charge / 2))
            .expect("fill ledger below required charge");
        let before_refusal = used();
        let uncached = open_cached_vortex_file(
            storage.objects(),
            meta_cache,
            data_cache,
            resources,
            *FIXTURE_TENANT,
            path2.to_string(),
            size,
        )
        .await
        .expect("over-budget open must still succeed uncached");
        assert!(
            opened_vortex_file_cache()
                .get(meta_cache, &path2, *FIXTURE_TENANT, size)
                .is_none(),
            "over-budget entry must not be admitted to OpenedVortexFileCache"
        );
        drop(uncached);
        meta_cache.clear();
        if let Some(dc) = data_cache {
            dc.clear_for_test();
        }
        assert_eq!(used(), before_refusal);
        drop(fill);
        assert_eq!(used(), idle);
    }

    /// Physical execution (`VortexSource` / `VortexOpener`) reuses
    /// the validated `OpenedVortexFileCache` across two separate scans even
    /// after ordinary `FileMetadataCache` eviction, while preserving per-query
    /// `bytes_scanned`, `cache_writes = false`, and tenant isolation.
    ///
    /// # Panics
    ///
    /// Panics if the second physical scan re-reads the footer, fails to record
    /// an execution cache hit, reports zero `bytes_scanned`, admits segments
    /// when `cache_writes = false`, or leaks entries across tenants.
    #[tokio::test]
    async fn vortex_execution_reuses_opened_file_cache_across_two_physical_scans() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use datafusion::physical_plan::ExecutionPlan;

        let batch = large_batch(2_000);
        let bytes = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/exec_reuse.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let run_scan = |tenant: DataTenantId, cache_writes: bool| -> Arc<dyn ExecutionPlan> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                tenant,
                &batch.schema(),
                cache_writes,
                Some(1),
            );
            let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .build();
            DataSourceExec::from_data_source(config)
        };

        let ctx = datafusion::prelude::SessionContext::new();
        // Scan 1 (cold): populates OpenedVortexFileCache and RangeCache.
        let plan1 = run_scan(*FIXTURE_TENANT, true);
        let batches1 = datafusion::physical_plan::collect(Arc::clone(&plan1), ctx.task_ctx())
            .await
            .expect("scan 1");
        assert_eq!(
            batches1.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );

        // Evict ordinary FooterCache so Scan 2 can only avoid store footer IO
        // by hitting OpenedVortexFileCache directly in execution!
        warehouse
            .storage()
            .metadata_cache()
            .expect("metadata cache")
            .clear();
        let heads_before = log.head_count();
        let ranges_before = log.ranges(size).len();
        let hits_before = EXEC_OPENED_FILE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);

        // Scan 2 (warm, fresh VortexSource, cache_writes=false): must hit
        // OpenedVortexFileCache in execution with zero store IO and report its
        // own per-query bytes_scanned.
        let plan2 = run_scan(*FIXTURE_TENANT, false);
        let batches2 = datafusion::physical_plan::collect(Arc::clone(&plan2), ctx.task_ctx())
            .await
            .expect("scan 2");
        assert_eq!(
            batches2.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );
        let hits_after = EXEC_OPENED_FILE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            hits_after > hits_before,
            "Scan 2 must hit OpenedVortexFileCache in execution (before={hits_before}, after={hits_after})"
        );
        assert_eq!(
            log.head_count(),
            heads_before,
            "Scan 2 must issue zero store.head() calls"
        );
        assert_eq!(
            log.ranges(size).len(),
            ranges_before,
            "Scan 2 must issue zero footer or segment reads after FooterCache clear: {:?}",
            log.ranges(size)
        );
        let bytes_scanned = plan2
            .metrics()
            .and_then(|m| m.sum_by_name("bytes_scanned"))
            .map_or(0, |v| v.as_usize());
        assert!(
            bytes_scanned > 0,
            "Scan 2 must still report per-query bytes_scanned"
        );

        // Clear RangeCache and run with cache_writes=false: segments must NOT
        // be admitted back into RangeCache while OpenedVortexFileCache still
        // serves the footer.
        let data_cache = warehouse.storage().data_cache().expect("data cache");
        data_cache.clear_for_test();
        let plan3 = run_scan(*FIXTURE_TENANT, false);
        let batches3 = datafusion::physical_plan::collect(plan3, ctx.task_ctx())
            .await
            .expect("scan 3 with cache_writes=false");
        assert_eq!(
            batches3.iter().map(RecordBatch::num_rows).sum::<usize>(),
            2_000
        );
        assert!(
            data_cache.peek_segment(&path, 0).is_none(),
            "cache_writes=false must not admit newly read segments"
        );

        // Tenant isolation: another tenant scanning the same cached path must
        // NOT hit FIXTURE_TENANT's OpenedVortexFileCache entry and must fail
        // with QueryTenantInvariant.
        let wrong_tenant = DataTenantId::new_v7();
        let plan_wrong = run_scan(wrong_tenant, true);
        let err = datafusion::physical_plan::collect(plan_wrong, ctx.task_ctx())
            .await
            .expect_err("wrong tenant scan must fail");
        assert!(
            is_tenant_invariant_error(&err),
            "expected QueryTenantInvariant, got: {err}"
        );
    }

    /// A real cold segment read through the production
    /// `StaleMarkingReads` + `SegmentCacheSourceAdapter` + `CachedSegments`
    /// stack achieves true zero-copy pointer identity and shares one ledger
    /// reservation across eviction until the final owner drops.
    ///
    /// # Panics
    ///
    /// Panics if the cold segment read copies, double-charges, releases its
    /// charge on eviction while the scan holds the buffer, or leaks on drop.
    #[tokio::test]
    async fn production_cold_segment_read_is_zero_copy_and_shares_charge_lifetime() {
        use object_store::memory::InMemory;
        use vortex::layout::segments::SegmentCacheSourceAdapter;

        /// Minimal `SegmentSource` performing a single aligned read via `reads`.
        struct SingleReadSegmentSource {
            reads: Arc<dyn VortexReadAt>,
            length: usize,
        }
        impl SegmentSource for SingleReadSegmentSource {
            fn request(&self, _id: SegmentId) -> SegmentFuture {
                self.reads.read_at(0, self.length, Alignment::new(64))
            }
        }

        let oracle = crate::resources::OracleResources::for_test();
        let used = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let idle = used();
        let cache = Arc::new(RangeCache::new(1 << 20, oracle.metadata()));
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = Path::from("tenant/cold_zero_copy.vortex");
        let payload = vec![0x5A_u8; 4_096];
        store
            .put(&path, Bytes::from(payload.clone()).into())
            .await
            .expect("put segment object");

        let session = bifrost_session(laned_vortex_runtime());
        let reads: Arc<dyn VortexReadAt> = Arc::new(StaleMarkingReads {
            inner: Arc::new(ObjectStoreReadAt::new_with_allocator(
                Arc::clone(&store),
                path.clone(),
                session.handle(),
                session.allocator(),
            )),
            ranges: Some(Arc::clone(&cache)),
            cache_writes: true,
            path_hash: *blake3::hash(path.as_ref().as_bytes()).as_bytes(),
        });

        let adapter = SegmentCacheSourceAdapter::new(
            Arc::new(CachedSegments {
                cache: Arc::clone(&cache),
                immutable_file_cache: None,
                tenant: None,
                object: ObjectIdentity::from_path(path.as_ref(), None),
                path: Arc::from(path.as_ref()),
                cache_writes: true,
            }),
            Arc::new(SingleReadSegmentSource {
                reads,
                length: payload.len(),
            }),
        );

        let returned = adapter
            .request(SegmentId::from(0))
            .await
            .expect("cold segment read succeeds");
        let host_buf = returned
            .as_host_opt()
            .expect("segment read returns host buffer");
        assert_eq!(host_buf.as_slice(), payload.as_slice());

        let (cached_bytes, alignment) = cache
            .peek_segment(&path, 0)
            .expect("cold read admitted segment to RangeCache");
        assert_eq!(
            cached_bytes.as_ptr(),
            host_buf.as_ptr(),
            "production cold segment read must be zero-copy (exact pointer identity)"
        );
        assert_eq!(alignment, 64);

        let charged_after_read = used();
        assert!(
            charged_after_read >= idle + payload.len(),
            "ledger must charge at least the segment payload ({charged_after_read} vs {})",
            idle + payload.len()
        );
        assert!(
            charged_after_read <= idle + payload.len() * 2,
            "segment must be charged once, never double-charged ({charged_after_read} vs {})",
            idle + payload.len()
        );

        // Evict from RangeCache while the scan still holds `returned`.
        drop(cached_bytes);
        cache.clear_for_test();
        assert_eq!(
            used(),
            charged_after_read,
            "eviction must keep the shared reservation alive while the scan holds the buffer"
        );
        drop(returned);
        assert_eq!(
            used(),
            idle,
            "dropping the final scan handle must release the shared reservation"
        );
    }

    /// `oracle_vortex_session()` returns cheap clones of one process-wide
    /// session with `PartitionSession` pre-warmed, runs concurrent scans
    /// cleanly without shared mutable query state, and preserves tenant
    /// isolation across concurrent callers.
    ///
    /// # Panics
    ///
    /// Panics if `PartitionSession` is not pre-warmed, if clones do not share
    /// the same `PartitionSession` instance, or if concurrent scans fail or
    /// leak across tenants.
    #[tokio::test]
    async fn oracle_vortex_session_reuses_prewarmed_session_across_concurrent_scans() {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::datasource::source::DataSourceExec;
        use datafusion::execution::object_store::ObjectStoreUrl;
        use vortex::scan::plan::partition::PartitionSession;
        use vortex::session::SessionExt as _;

        let first = oracle_vortex_session();
        let second = oracle_vortex_session();
        let first_rules = first
            .get_opt::<PartitionSession>()
            .expect("PartitionSession must be pre-warmed on oracle_vortex_session");
        let second_rules = second
            .get_opt::<PartitionSession>()
            .expect("second clone must observe the same pre-warmed PartitionSession");
        assert!(
            std::ptr::eq(&raw const *first_rules, &raw const *second_rules),
            "oracle_vortex_session must share one PartitionSession instance across calls"
        );

        let batch = large_batch(1_000);
        let bytes = Bytes::from(write_sealed(&batch, &["name"], *FIXTURE_TENANT));
        let size = bytes.len() as u64;

        let dir = tempfile::tempdir().expect("tempdir");
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let path = Path::from("tenant/shared_session_concurrent.vortex");
        warehouse
            .storage()
            .objects()
            .put(&path, bytes.into())
            .await
            .expect("put vortex file");

        let other_tenant = DataTenantId::new_v7();
        assert_ne!(other_tenant, *FIXTURE_TENANT);

        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..10 {
            let warehouse = Arc::clone(&warehouse);
            let schema = batch.schema();
            let path = path.to_string();
            let tenant = if i < 8 { *FIXTURE_TENANT } else { other_tenant };
            let expect_ok = i < 8;
            tasks.spawn(async move {
                let source = vortex_source_with_options(
                    &HotObjects::Warehouse(warehouse),
                    tenant,
                    &schema,
                    true,
                    Some(1),
                );
                let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
                    .with_file_group(FileGroup::new(vec![PartitionedFile::new(path, size)]))
                    .build();
                let plan = DataSourceExec::from_data_source(config);
                let ctx = datafusion::prelude::SessionContext::new();
                let result = datafusion::physical_plan::collect(plan, ctx.task_ctx()).await;
                (expect_ok, result)
            });
        }

        while let Some(joined) = tasks.join_next().await {
            let (expect_ok, result) = joined.expect("scan task did not panic");
            if expect_ok {
                let batches = result.expect("owning tenant concurrent scan succeeds");
                assert_eq!(
                    batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
                    1_000
                );
            } else {
                let err = result.expect_err("foreign tenant concurrent scan must fail");
                assert!(
                    is_tenant_invariant_error(&err),
                    "foreign tenant scan must fail as tenant invariant, got: {err}"
                );
            }
        }
    }

    /// S3 proof: post-wrapper Layer-1 cache unwraps once across repeated scans,
    /// pins its `MetadataReservation` across LRU eviction while a borrower
    /// holds the `ByteBuffer`, isolates tenants with identical object labels,
    /// and executes uncached cleanly on namespace refusal.
    #[tokio::test]
    async fn s3_post_wrapper_layer1_cache_pins_charge_across_eviction_and_isolates_tenants() {
        let oracle = crate::resources::OracleResources::for_test();
        let metadata = oracle.metadata();
        let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, Some(metadata.clone())));
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let object = ObjectIdentity::from_path("warehouse/same-label.vortex", None);

        // Insert a Layer-1 segment for tenant A and borrow it via `pin_charged_unwrapped_segment`.
        let payload = ByteBuffer::from(vec![0x5Au8; 64 * 1024]);
        let key_a = UnwrappedSegmentKey {
            tenant_id: tenant_a,
            object,
            segment_id: 7,
        };
        let outcome = file_cache
            .get_or_insert_unwrapped_segment(key_a, payload.len(), || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: payload.clone(),
                })
            })
            .expect("admit segment");
        let CacheOutcome::Cached(entry) = outcome else {
            panic!("expected cached admission");
        };
        let borrowed = pin_charged_unwrapped_segment(entry, tenant_a, object, 7);
        let borrowed_clone = borrowed.clone();
        assert_eq!(borrowed.len(), 64 * 1024);

        // Tenant B with the exact same object path/segment_id must NOT see tenant A's entry.
        assert!(
            file_cache
                .get_unwrapped_segment(&UnwrappedSegmentKey {
                    tenant_id: tenant_b,
                    object,
                    segment_id: 7,
                })
                .is_none(),
            "tenant B must be isolated from tenant A's unwrapped segment"
        );

        // Evict all entries from the cache; `borrowed` + `borrowed_clone` must
        // keep the reservation alive until the final borrower drops.
        let oracle_mem = || {
            oracle
                .snapshot()
                .expect("snapshot")
                .oracle_memory_used_bytes
        };
        let reserved_before_evict = oracle_mem();
        assert!(reserved_before_evict >= 64 * 1024);
        file_cache.clear();
        assert!(
            oracle_mem() >= 64 * 1024,
            "eviction with live borrower must keep its MetadataReservation alive (got {})",
            oracle_mem()
        );
        drop(borrowed);
        assert!(
            oracle_mem() >= 64 * 1024,
            "dropping first clone must keep reservation alive for second clone"
        );
        drop(borrowed_clone);
        assert_eq!(
            oracle_mem(),
            0,
            "dropping final borrower must release reservation to 0"
        );

        // Zero-ceiling namespace refusal executes uncached without error or leak.
        let zero_cache = Arc::new(ImmutableFileCache::new(0, Some(metadata)));
        let refused = zero_cache
            .get_or_insert_unwrapped_segment(key_a, payload.len(), || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: payload.clone(),
                })
            })
            .expect("zero-ceiling refusal must not error");
        assert!(matches!(refused, CacheOutcome::Uncached(_)));
        assert_eq!(oracle_mem(), 0);
    }

    /// S4 proof: cancelling a follower waiting at `get_or_insert_prepared_index_async`
    /// exits promptly with `CacheAdmissionError::Cancelled` without starting
    /// uncached work, while the held leader still delivers the cached result to
    /// an active sibling follower.
    #[tokio::test]
    async fn s4_cancelled_follower_exits_while_leader_serves_sibling_follower() {
        use tokio::sync::Notify;

        let oracle = crate::resources::OracleResources::for_test();
        let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, Some(oracle.metadata())));
        let key = PreparedIndexKey {
            tenant_id: DataTenantId::new_v7(),
            object: ObjectIdentity::from_path("warehouse/s4-cancel.vortex", None),
        };
        let leader_entered = Arc::new(Notify::new());
        let leader_release = Arc::new(Notify::new());
        let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let leader = {
            let cache = Arc::clone(&file_cache);
            let entered = Arc::clone(&leader_entered);
            let release = Arc::clone(&leader_release);
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, None, || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 100,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };
        leader_entered.notified().await;

        // Spawn a follower that gets cancelled while the leader is still held.
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let cancelled_follower = {
            let cache = Arc::clone(&file_cache);
            let token = cancel_token.clone();
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, Some(&token), || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 999,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };

        // Spawn an active sibling follower that must receive the leader's result.
        let active_follower = {
            let cache = Arc::clone(&file_cache);
            let builds = Arc::clone(&builds);
            tokio::spawn(async move {
                cache
                    .get_or_insert_prepared_index_async(key, 256, None, || async move {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, ()>(PreparedFileIndex {
                            row_count: 999,
                            granule_rows: 8_192,
                            columns: Vec::new(),
                        })
                    })
                    .await
            })
        };

        tokio::task::yield_now().await;
        cancel_token.cancel();
        let cancelled_res =
            tokio::time::timeout(std::time::Duration::from_secs(2), cancelled_follower)
                .await
                .expect("cancelled follower must exit promptly while leader is held")
                .expect("task joined");
        assert!(
            matches!(cancelled_res, Err(CacheAdmissionError::Cancelled)),
            "expected Cancelled, got {cancelled_res:?}"
        );

        // Release the leader; both leader and active follower must observe row_count == 100
        // and only 1 build must have executed.
        leader_release.notify_one();
        let leader_res = leader.await.expect("leader joins").expect("leader ok");
        let active_res = active_follower
            .await
            .expect("follower joins")
            .expect("follower ok");
        assert_eq!(leader_res.value().row_count, 100);
        assert_eq!(active_res.value().row_count, 100);
        assert_eq!(
            builds.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "single-flight must run build exactly once"
        );
    }

    /// S5 proof: `build_prepared_file_index_from_file` reads real per-granule
    /// zoned auxiliary statistics (including partial final granule, exact i128
    /// sums > i64::MAX, null/NaN counts, dict code bounds, and stable Iceberg
    /// `PARQUET:field_id` mapping).
    #[tokio::test]
    async fn s5_prepared_file_index_populates_real_granules_nan_sum_i128_and_dict_code_ranges() {
        use arrow::array::{Float64Array, TimestampMicrosecondArray};
        use arrow::datatypes::TimeUnit;
        use std::collections::HashMap;
        use vortex::file::OpenOptionsSessionExt as _;

        use crate::tables::fields::PARQUET_FIELD_ID;
        use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

        let n = 10_000_usize; // 8,192 full granule + 1,808 partial final granule
        let field_with_id = |name: &str, dt: DataType, nullable: bool, id: i32| {
            Field::new(name, dt, nullable).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                id.to_string(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field_with_id(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
                101,
            ),
            field_with_id("big_id", DataType::Int64, false, 202),
            field_with_id("metric", DataType::Float64, true, 303),
            field_with_id("category", DataType::Utf8, false, 404),
        ]));
        let n_i64 = i64::try_from(n).expect("n fits i64");
        let ts: Vec<i64> = (0..n_i64).map(|i| 1_700_000_000_000_000 + i).collect();
        // Each row is ~2e15 so 8,192 rows sum to ~1.6e19 > i64::MAX (~9.2e18).
        let big_ids: Vec<i64> = (0..n_i64).map(|i| 2_000_000_000_000_000 + i).collect();
        let metrics: Vec<Option<f64>> = (0..n)
            .map(|i| {
                if i % 10 == 0 {
                    None
                } else if i % 10 == 1 {
                    Some(f64::NAN)
                } else {
                    Some(i as f64 * 0.5)
                }
            })
            .collect();
        let categories: Vec<String> = (0..n).map(|i| format!("cat-{:02}", i % 16)).collect();

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(big_ids.clone())),
                Arc::new(Float64Array::from(metrics)),
                Arc::new(StringArray::from(categories)),
            ],
        )
        .expect("build s5 batch");

        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            schema.as_ref(),
            "test-s5-prepared-index",
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open s5 writer");
        writer.write(&batch).expect("write s5 batch");
        let (_, _, raw_bytes) = writer
            .finish(*FIXTURE_TENANT, None)
            .expect("finish s5 file");

        let session = oracle_vortex_session();
        let file = session
            .open_options()
            .include_metadata()
            .open_buffer(ByteBuffer::from(raw_bytes))
            .expect("open s5 vortex file");

        let index =
            build_prepared_file_index_from_file(&file, Some(schema.as_ref()), &session).await;
        assert_eq!(index.row_count, n as u64);
        assert_eq!(index.granule_rows, 8_192);
        assert_eq!(index.columns.len(), 4);
        assert_eq!(
            index.columns.iter().map(|c| c.col_id).collect::<Vec<_>>(),
            vec![101, 202, 303, 404],
            "PreparedFileIndex must map stable Iceberg field IDs"
        );

        // big_id (field 202): 2 granules (0..8192 and 8192..10000), exact i128 sum > i64::MAX.
        let big_col = &index.columns[1];
        assert_eq!(big_col.granules.len(), 2);
        assert_eq!(big_col.granules[0].row_range, (0, 8_192));
        assert_eq!(big_col.granules[1].row_range, (8_192, 10_000));
        let expected_g0_sum: i128 = big_ids[..8_192].iter().map(|&v| i128::from(v)).sum();
        let expected_g1_sum: i128 = big_ids[8_192..].iter().map(|&v| i128::from(v)).sum();
        assert!(expected_g0_sum > i128::from(i64::MAX));
        assert_eq!(big_col.granules[0].sum_i128, Some(expected_g0_sum));
        assert!(!big_col.granules[0].sum_overflow);
        assert_eq!(big_col.granules[1].sum_i128, Some(expected_g1_sum));
        assert!(!big_col.granules[1].sum_overflow);

        // metric (field 303): real per-granule null_count and nan_count.
        let metric_col = &index.columns[2];
        assert_eq!(metric_col.granules.len(), 2);
        assert!(metric_col.granules[0].null_count > 0);
        assert!(metric_col.granules[0].nan_count > 0);
        assert_eq!(
            metric_col.granules[0].non_null + metric_col.granules[0].null_count,
            8_192
        );
        assert_eq!(
            metric_col.granules[1].non_null + metric_col.granules[1].null_count,
            1_808
        );

        // category (field 404): sorted front-coded DictLayout -> real dict_code_range per granule.
        let cat_col = &index.columns[3];
        assert_eq!(cat_col.granules.len(), 2);
        assert_eq!(cat_col.granules[0].dict_code_range, Some((0, 15)));
        assert_eq!(cat_col.granules[1].dict_code_range, Some((0, 15)));
    }
}
