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
use std::sync::Arc;

use arrow::datatypes::SchemaRef;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileSource;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::cache::cache_manager::{CachedFileMetadataEntry, FileMetadataCache};
use datafusion::object_store::ObjectStore;
use datafusion::object_store::local::LocalFileSystem;
use datafusion_datasource::TableSchema;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt, StreamExt as _};
use object_store::ObjectStoreExt as _;
use object_store::path::Path;
use vortex::array::buffer::BufferHandle;
use vortex::array::memory::MemorySessionExt;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::{VortexError, VortexResult};
use vortex::file::{OpenOptionsSessionExt, VortexFile};
use vortex::io::object_store::ObjectStoreReadAt;
use vortex::io::session::RuntimeSessionExt;
use vortex::io::{CoalesceConfig, ReadAtRequest, ReadAtStream, VortexReadAt};
use vortex::layout::segments::{SegmentCache, SegmentId};
use vortex::session::VortexSession;
use vortex_datafusion::reader::VortexReaderFactory;
use vortex_datafusion::{CachedVortexMetadata, VortexPhysicalCodec, VortexSource};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::error::BifrostError;

use super::exec::{HotObjects, mark_vortex_stale};
use super::telemetry::laned_vortex_runtime;
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::storage::RangeCache;
use crate::vortex::{SealRefusal, VortexSeal, bifrost_session, storage_schema};

/// One object's Vortex reads, failing as stale when the object is gone.
///
/// A hot leaf's objects are pinned by its Oracle cut; one that vanished
/// was expired underneath the query, so its not-found read is classified
/// as the stale-object refusal Parquet hot scans raise.
struct StaleMarkingReads {
    /// The store reads.
    inner: Arc<dyn VortexReadAt>,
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
        self.inner
            .read_at(offset, length, alignment)
            .map(|read| read.map_err(mark_vortex_stale))
            .boxed()
    }

    /// Reads a batch of ranges from the store as one batch.
    ///
    /// # Errors
    ///
    /// Each failed range carries the store's error, marked stale when the
    /// object no longer exists.
    fn read_ranges(&self, requests: Arc<[ReadAtRequest]>) -> ReadAtStream {
        self.inner
            .read_ranges(requests)
            .map(|(request, read)| (request, read.map_err(mark_vortex_stale)))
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
    /// The object's path in the cache.
    path: Path,
    /// Whether misses should admit newly read segments into `cache`.
    ///
    /// Bulk scans larger than `cache.limit_bytes()` set this to `false` so
    /// they still benefit from hot cached segments without evicting them.
    cache_writes: bool,
}

#[async_trait::async_trait]
impl SegmentCache for CachedSegments {
    /// Returns segment `id` from the cache, at the alignment it was stored
    /// at.
    ///
    /// # Errors
    ///
    /// Never fails; a segment not cached is `None`.
    async fn get(&self, id: SegmentId) -> VortexResult<Option<ByteBuffer>> {
        Ok(self
            .cache
            .get_segment(&self.path, *id)
            .map(|(bytes, alignment)| ByteBuffer::from(bytes).aligned(Alignment::new(alignment))))
    }

    /// Caches segment `id` at its alignment when `cache_writes` is enabled,
    /// transferring ownership without copying when the buffer is uniquely
    /// owned and aligned.
    ///
    /// # Errors
    ///
    /// Never fails; a segment refused by the cache ceiling or Oracle memory
    /// root is left uncached.
    async fn put(&self, id: SegmentId, buffer: ByteBuffer) -> VortexResult<()> {
        if self.cache_writes {
            self.cache.put_segment_buffer(&self.path, *id, buffer);
        }
        Ok(())
    }
}

/// Opens a hot leaf's Vortex objects through one store and proves each
/// object's seal for the reading tenant.
struct TenantVortexReaderFactory {
    /// The store the leaf's objects live in.
    store: Arc<dyn ObjectStore>,
    /// The node's byte cache, for warehouse objects only: a staged scratch
    /// path can be reused, so staged scans read uncached.
    ranges: Option<Arc<RangeCache>>,
    /// Whether newly read segments should be admitted into `ranges`.
    cache_writes: bool,
    /// Authenticated tenant every seal must name.
    tenant: DataTenantId,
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
        Ok(Arc::new(StaleMarkingReads { inner }))
    }

    /// The node's byte cache for `file`'s segments when the leaf reads
    /// warehouse objects; staged runs read every segment from disk.
    fn segment_cache(&self, file: &PartitionedFile) -> Option<Arc<dyn SegmentCache>> {
        let cache = self.ranges.as_ref()?;
        Some(Arc::new(CachedSegments {
            cache: Arc::clone(cache),
            path: file.path().clone(),
            cache_writes: self.cache_writes,
        }))
    }

    /// Seals live in keyed metadata segments, so every open loads them.
    fn include_metadata(&self) -> bool {
        true
    }

    /// Proves `vortex_file`'s tenant, as a Parquet scan proves its footer
    /// tenant, and returns its sealed storage schema, so the scan adapts the
    /// file by its own field IDs. An open answered wholly from the footer
    /// cache has read nothing from the store, so it first confirms the
    /// object still exists, as Parquet does before its first cached range:
    /// a pinned object that vanished fails as stale instead of being
    /// answered from the caches.
    ///
    /// # Errors
    ///
    /// Fails, marked stale, when a footer-cached object no longer exists.
    /// Returns [`BifrostError::QueryTenantInvariant`] in its catalog
    /// envelope when the file does not prove the reading tenant, and the
    /// [`SealRefusal`] when its schema segment is missing or malformed.
    async fn validate_file(
        &self,
        file: &PartitionedFile,
        vortex_file: &VortexFile,
        from_cache: bool,
    ) -> DataFusionResult<Option<SchemaRef>> {
        if from_cache {
            self.store.head(file.path()).await.map_err(|error| {
                DataFusionError::External(Box::new(mark_vortex_stale(VortexError::from(error))))
            })?;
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
        Ok(Some(storage_schema(&schema)))
    }
}

/// The file source of a hot leaf over Vortex objects in `objects`, read as
/// `tenant` against table `schema`.
///
/// Plan it with [`super::exec::hot_file_scan`]. Warehouse objects are
/// immutable, so their footers are cached in the node's footer cache and
/// their segments in the node's byte cache; staged runs can be rewritten
/// and are opened uncached from local disk.
/// Projection and predicate pushdown run natively in the Vortex scan at
/// Vortex's default concurrency.
pub(super) fn vortex_source(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
) -> Arc<dyn FileSource> {
    vortex_source_with_cache_writes(objects, tenant, schema, true)
}

/// Like [`vortex_source`], with explicit control over whether warehouse
/// segment cache misses are admitted into the node's [`RangeCache`].
///
/// Bulk scans whose estimated read size exceeds the cache ceiling pass
/// `cache_writes = false` so they still read hot cached segments without
/// evicting them.
pub(super) fn vortex_source_with_cache_writes(
    objects: &HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    let session = bifrost_session(laned_vortex_runtime());
    let source = VortexSource::new(TableSchema::from(Arc::clone(schema)), session.clone())
        .with_projection_pushdown(true);
    tenant_reads(source, &session, objects, tenant, cache_writes)
}

/// The codec that carries a Vortex file scan in a distributed stage plan.
///
/// The leader's planning session and every follower's stage session install
/// it once, as their only user codec, so both encode it at the same position;
/// decoded scans read with the Bifrost session and are bound to the
/// follower's tenant reads by [`bind_warehouse_source`].
pub(super) fn vortex_stage_codec() -> VortexPhysicalCodec {
    VortexPhysicalCodec::new(bifrost_session(laned_vortex_runtime()))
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
    tenant_reads(
        source.clone(),
        &bifrost_session(laned_vortex_runtime()),
        &HotObjects::Warehouse(Arc::clone(storage)),
        tenant,
        true,
    )
}

/// Installs on `source` the reads of `objects` as `tenant`: the tenant-proving
/// reader factory over the objects' store and byte cache, the footer cache for
/// warehouse objects, and the Variant-aware expression converter of `session`.
fn tenant_reads(
    source: VortexSource,
    session: &VortexSession,
    objects: &HotObjects,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn FileSource> {
    let (store, cache, ranges) = match objects {
        HotObjects::Warehouse(storage) => (
            Arc::clone(storage.storage().objects()),
            storage.storage().metadata_cache().cloned(),
            storage.storage().data_cache().cloned(),
        ),
        HotObjects::Staged(_) => (
            Arc::new(LocalFileSystem::new()) as Arc<dyn ObjectStore>,
            None,
            None,
        ),
    };
    let factory = TenantVortexReaderFactory {
        store,
        ranges,
        cache_writes,
        tenant,
    };
    let source = source
        .with_expression_converter(crate::vortex::variant::get::expression_converter(session))
        .with_vortex_reader_factory(Arc::new(factory));
    Arc::new(match cache {
        Some(cache) => source.with_file_metadata_cache(cache),
        None => source,
    })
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
                .map(|cached| cached.footer().clone())
        });
    let session = bifrost_session(laned_vortex_runtime());
    let reads = Arc::new(StaleMarkingReads {
        inner: Arc::new(ObjectStoreReadAt::new(
            Arc::clone(store),
            meta.location.clone(),
            session.handle(),
        )),
    });
    let mut options = session.open_options().with_file_size(size);
    if let Some(ranges) = ranges {
        options = options.with_segment_cache(Arc::new(CachedSegments {
            cache: Arc::clone(ranges),
            path: meta.location.clone(),
            cache_writes: true,
        }));
    }
    let open = |options: vortex::file::VortexOpenOptions| async move {
        options
            .open(reads)
            .await
            .map_err(|error| DataFusionError::External(Box::new(error)))
    };
    if let Some(footer) = cached {
        return open(options.with_footer(footer)).await;
    }
    let file = open(options.include_metadata()).await?;
    let location = meta.location.clone();
    cache.put(
        &location,
        CachedFileMetadataEntry::new(meta, Arc::new(CachedVortexMetadata::new(&file))),
    );
    Ok(file)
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

    /// The ranged reads a logged store served, in order.
    #[derive(Debug, Default)]
    pub(crate) struct ReadLog(Mutex<Vec<object_store::GetRange>>);

    impl ReadLog {
        /// The byte ranges read so far from an object of `len` bytes.
        ///
        /// # Panics
        /// Panics when a logged range does not fit the object.
        pub(crate) fn ranges(&self, len: u64) -> Vec<Range<u64>> {
            self.0
                .lock()
                .expect("read log")
                .iter()
                .map(|range| range.as_range(len).expect("a logged range fits"))
                .collect()
        }

        /// Logs `range`.
        fn push(&self, range: object_store::GetRange) {
            self.0.lock().expect("read log").push(range);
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

    /// A warehouse object that vanished after its segments were cached fails
    /// the next scan with the typed stale marker rather than being answered
    /// from the cache, as a vanished Parquet object does.
    ///
    /// # Panics
    /// Panics when the second scan yields rows or fails without the marker.
    #[tokio::test]
    async fn vanished_vortex_object_fails_as_stale_despite_cached_segments() {
        let batch = large_batch(1_000);
        let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
        let table = HotTable::new_vortex(&file, batch.schema());
        let sql = "SELECT name FROM t";
        assert_eq!(table.sql(sql).await.num_rows(), 1_000);
        table.remove_vortex_object();
        let plan = table.plan(sql).await;
        let error = datafusion::physical_plan::collect(plan, table.context().task_ctx())
            .await
            .expect_err("a vanished object must not be answered from the cache");
        assert!(
            super::super::exec::is_stale_iceberg_object_error(&error),
            "{error}"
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
            path,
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
            path: path.clone(),
            cache_writes: true,
        };
        hot_writer
            .put(SegmentId::from(1), ByteBuffer::copy_from(vec![7_u8; 512]))
            .await
            .expect("hot segment put");

        let bulk_reader = CachedSegments {
            cache: Arc::clone(&cache),
            path: path.clone(),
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
}
