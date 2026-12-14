//! Tenant-verified warehouse object reads, stale-object classification, and
//! worker plan binding for Parquet and Vortex scans.

use super::*;

/// Domain marker for one authenticated warehouse object lost after cut
/// selection, raised by Iceberg file planning or by the Parquet read.
#[derive(Debug, thiserror::Error)]
#[error("authenticated Iceberg object disappeared after cut selection")]
pub(super) struct OracleIcebergStaleObject {
    /// Exact typed storage cause retained for diagnostics and downcast proof.
    #[source]
    pub(super) source: Box<dyn std::error::Error + Send + Sync>,
}

/// Maps an Iceberg scan failure into the `DataFusion` error the scan raises.
///
/// A catalogued [`BifrostError`] in the chain, such as the footer tenant
/// refusal, is raised through [`QueryCatalogError`] so it keeps its identity
/// across peers. Otherwise a typed Iceberg-only stale marker is preserved
/// without classifying adjacent IO.
pub(in crate::oracle) fn iceberg_datafusion_error<E>(error: E) -> DataFusionError
where
    E: Error + Send + Sync + 'static,
{
    if let Some(catalog) = QueryCatalogError::find(&error) {
        QueryCatalogError::external(catalog)
    } else if error_chain_contains_not_found(&error) {
        DataFusionError::External(Box::new(OracleIcebergStaleObject {
            source: Box::new(error),
        }))
    } else {
        DataFusionError::External(Box::new(error))
    }
}

#[cfg(test)]
/// Proves one scanned object's footer names the authenticated tenant.
///
/// This is the one tenant check of the shared Parquet scan: published Iceberg
/// footers, hot objects, and Scribe staged runs all reach it before any row
/// group is decoded. The comparison happens once per opened object, so its
/// cost is independent of row count.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTenantInvariant`] when the footer carries no
/// tenant, more than one tenant, or a tenant other than `tenant`.
pub(super) fn verify_scanned_footer_tenant(
    metadata: &ParquetMetaData,
    tenant: DataTenantId,
) -> Result<(), BifrostError> {
    crate::parquet::footer::verify_footer_tenant(metadata.file_metadata(), tenant).map_err(
        |detail| {
            tracing::error!(
                detail = %detail,
                "scanned object footer does not prove the authenticated tenant"
            );
            BifrostError::QueryTenantInvariant
        },
    )
}

/// Detects the footer tenant refusal anywhere in an execution error chain.
///
/// [`verify_scanned_footer_tenant`] fails a scan with
/// [`BifrostError::QueryTenantInvariant`] the moment an opened object's footer
/// is missing or names a foreign tenant. That refusal is a security outcome, not a
/// transport failure, so every layer that classifies a stream error must
/// recognize it here rather than collapsing it into a retryable class and
/// losing the reason the query was refused.
pub(crate) fn is_tenant_invariant_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if matches!(
            source.downcast_ref::<BifrostError>(),
            Some(BifrostError::QueryTenantInvariant)
        ) {
            return true;
        }
        current = source.source();
    }
    false
}

/// Detects only the marker emitted by authenticated Iceberg object access.
pub(crate) fn is_stale_iceberg_object_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if source.downcast_ref::<OracleIcebergStaleObject>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

#[cfg(test)]
/// Opens every object an Oracle Parquet scan reads through `DataFusion`'s own
/// reader factory, and proves each footer's tenant before a row is decoded.
///
/// This and the node's byte-range cache are the Wyrd-specific steps of a hot
/// or staged scan; the reads, footer caching, pruning, and decoding are all
/// `DataFusion`'s.
#[derive(Debug)]
pub(super) struct TenantParquetReaderFactory {
    /// `DataFusion`'s reader factory the objects are opened through.
    pub(super) inner: Arc<dyn ParquetFileReaderFactory>,
    /// Authenticated tenant every footer must name.
    pub(super) tenant: DataTenantId,
    /// The node's byte-range cache and the warehouse store it caches, for
    /// warehouse objects only: a staged scratch path can be reused, so staged
    /// scans read uncached.
    pub(super) ranges: Option<(Arc<RangeCache>, Arc<dyn ObjectStore>)>,
}

#[cfg(test)]
impl ParquetFileReaderFactory for TenantParquetReaderFactory {
    /// Opens `file` through the inner factory behind the tenant check.
    ///
    /// # Errors
    ///
    /// Returns the inner factory's error.
    fn create_reader(
        &self,
        partition_index: usize,
        file: PartitionedFile,
        metadata_size_hint: Option<usize>,
        metrics: &ExecutionPlanMetricsSet,
    ) -> DataFusionResult<Box<dyn AsyncFileReader + Send>> {
        let ranges = self.ranges.as_ref().map(|(cache, store)| CachedRanges {
            cache: Arc::clone(cache),
            store: Arc::clone(store),
            path: file.object_meta.location.clone(),
            scanned: MetricBuilder::new(metrics)
                .with_new_label("filename", file.object_meta.location.to_string())
                .with_type(MetricType::Summary)
                .bytes_counter("bytes_scanned", partition_index),
            present: false,
        });
        Ok(Box::new(TenantParquetReader {
            inner: self
                .inner
                .create_reader(partition_index, file, metadata_size_hint, metrics)?,
            tenant: self.tenant,
            ranges,
        }))
    }
}

#[cfg(test)]
/// One opened object whose footer is tenant-proved when it is loaded.
pub(super) struct TenantParquetReader {
    /// `DataFusion`'s reader for the object.
    pub(super) inner: Box<dyn AsyncFileReader + Send>,
    /// Authenticated tenant the footer must name.
    pub(super) tenant: DataTenantId,
    /// This object's view of the node's byte-range cache, when the object is
    /// a warehouse object on a node with the cache.
    pub(super) ranges: Option<CachedRanges>,
}

#[cfg(test)]
/// One warehouse object's reads through the node's byte-range cache.
///
/// A cache hit reads no store, so this keeps the two things a store read
/// would have done: it counts the hit's bytes in the scan's `bytes_scanned`,
/// as `DataFusion`'s reader counts every byte it reads, and before its first
/// hit it confirms the object still exists, so a pinned object that vanished
/// still fails the scan as stale instead of being answered from the cache.
pub(super) struct CachedRanges {
    /// The node's byte-range cache.
    pub(super) cache: Arc<RangeCache>,
    /// The warehouse store the object lives in.
    pub(super) store: Arc<dyn ObjectStore>,
    /// The object's path in `store` and in `cache`.
    pub(super) path: object_store::path::Path,
    /// The scan's `bytes_scanned` for this object, which hits add to.
    pub(super) scanned: Count,
    /// Whether this reader has confirmed the object exists.
    pub(super) present: bool,
}

#[cfg(test)]
impl CachedRanges {
    /// Returns the cached bytes of `range`, counting them as scanned, once
    /// the object is confirmed to exist.
    ///
    /// # Errors
    ///
    /// Returns the store's error, marked stale when the object no longer
    /// exists.
    async fn get(&mut self, range: &Range<u64>) -> parquet::errors::Result<Option<Bytes>> {
        let Some(bytes) = self.cache.get(&self.path, range) else {
            return Ok(None);
        };
        if !self.present {
            self.store
                .head(&self.path)
                .await
                .map_err(|error| mark_stale(ParquetError::External(Box::new(error))))?;
            self.present = true;
        }
        self.scanned.add(bytes.len());
        Ok(Some(bytes))
    }
}

#[cfg(test)]
/// Marks a read failure caused by a vanished object as stale.
///
/// A pinned cut can name an object that Forge removed after the cut was
/// chosen. That race is the one failure a caller may replan, so it carries the
/// typed [`OracleIcebergStaleObject`] marker; every other failure is returned
/// unchanged.
pub(super) fn mark_stale(error: ParquetError) -> ParquetError {
    if error_chain_contains_not_found(&error) {
        ParquetError::External(Box::new(OracleIcebergStaleObject {
            source: Box::new(error),
        }))
    } else {
        error
    }
}

/// Marks a Vortex read failure caused by a vanished object as stale, as
/// [`mark_stale`] does for a Parquet read.
pub(in crate::oracle) fn mark_vortex_stale(
    error: vortex::error::VortexError,
) -> vortex::error::VortexError {
    if error_chain_contains_not_found(&error) {
        vortex::error::VortexError::external(OracleIcebergStaleObject {
            source: Box::new(error),
        })
    } else {
        error
    }
}

#[cfg(test)]
impl AsyncFileReader for TenantParquetReader {
    /// Reads one byte range from the range cache, else through the inner
    /// reader, caching what it read.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error, marked stale
    /// when the object no longer exists.
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move {
            if let Some(ranges) = &mut self.ranges
                && let Some(bytes) = ranges.get(&range).await?
            {
                return Ok(bytes);
            }
            let bytes = self
                .inner
                .get_bytes(range.clone())
                .await
                .map_err(mark_stale)?;
            let bytes = if let Some(ranges) = &self.ranges {
                ranges.cache.put(&ranges.path, range, bytes)
            } else {
                bytes
            };
            Ok(bytes)
        }
        .boxed()
    }

    /// Reads several byte ranges, each from the range cache when it holds
    /// it; the rest are read together through the inner reader, so its
    /// coalescing still applies, and cached.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error, marked stale
    /// when the object no longer exists, or a general error when the inner
    /// reader returns fewer ranges than it was asked for.
    fn get_byte_ranges(
        &mut self,
        ranges: Vec<Range<u64>>,
    ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
        async move {
            let Some(cached) = &mut self.ranges else {
                return self.inner.get_byte_ranges(ranges).await.map_err(mark_stale);
            };
            let mut found: Vec<Option<Bytes>> = Vec::with_capacity(ranges.len());
            for range in &ranges {
                found.push(cached.get(range).await?);
            }
            let missing: Vec<Range<u64>> = ranges
                .iter()
                .zip(&found)
                .filter(|(_, bytes)| bytes.is_none())
                .map(|(range, _)| range.clone())
                .collect();
            if !missing.is_empty() {
                let read = self
                    .inner
                    .get_byte_ranges(missing.clone())
                    .await
                    .map_err(mark_stale)?;
                let mut read = missing.into_iter().zip(read);
                for slot in found.iter_mut().filter(|slot| slot.is_none()) {
                    let (range, bytes) = read.next().ok_or_else(|| {
                        ParquetError::General(
                            "the object store returned fewer byte ranges than requested".to_owned(),
                        )
                    })?;
                    let bytes = cached.cache.put(&cached.path, range, bytes);
                    *slot = Some(bytes);
                }
            }
            Ok(found.into_iter().flatten().collect())
        }
        .boxed()
    }

    /// Loads the footer through the inner reader and proves its tenant.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error (marked stale
    /// when the object no longer exists), or with
    /// [`BifrostError::QueryTenantInvariant`] in its catalog envelope as the
    /// external source when the footer tenant is missing or foreign; the
    /// envelope is what keeps the code when a worker forwards the error.
    fn get_metadata<'a>(
        &'a mut self,
        options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        async move {
            let metadata = self.inner.get_metadata(options).await.map_err(mark_stale)?;
            verify_scanned_footer_tenant(&metadata, self.tenant).map_err(|error| {
                ParquetError::External(Box::new(super::super::QueryCatalogError(error)))
            })?;
            Ok(metadata)
        }
        .boxed()
    }
}

/// Reads a tenant's warehouse objects through the node's object store,
/// proving every file's tenant before a row is decoded.
///
/// A distributed stage reaches a worker as protobuf, which carries the scan
/// but never its reads, so the decoded scan would read without the proof;
/// [`Self::bind`] restores the Vortex warehouse reads the leader composed
/// through upstream's [`WorkerPlanRewriteHandler`] seam via
/// [`super::super::vortex_scan::bind_warehouse_source`] and binds the follower
/// attempt's cancellation token and governed memory pool. Non-Vortex or
/// non-warehouse file scans are rejected closed, so every distributed stage
/// file is proved identically wherever its scan runs.
#[derive(Debug)]
pub(crate) struct TenantWarehouseReads {
    /// The node's warehouse store and footer cache.
    objects: Arc<BifrostIcebergStorage>,
    /// Authenticated tenant every footer must name.
    tenant: DataTenantId,
    /// Follower graph attempt cancellation token wired onto rebound Vortex sources.
    attempt_cancel: CancellationToken,
    /// Follower graph execution memory pool wired onto rebound Vortex sources.
    attempt_pool: Option<Arc<dyn MemoryPool>>,
}

impl TenantWarehouseReads {
    /// Binds the node's warehouse store to one authenticated tenant.
    #[cfg(test)]
    pub(crate) fn new(objects: Arc<BifrostIcebergStorage>, tenant: DataTenantId) -> Self {
        Self::with_attempt(objects, tenant, CancellationToken::new(), None)
    }

    /// Binds the node's warehouse store to one authenticated tenant together
    /// with the follower graph's cancellation token and governed memory pool.
    #[must_use]
    pub(crate) fn with_attempt(
        objects: Arc<BifrostIcebergStorage>,
        tenant: DataTenantId,
        attempt_cancel: CancellationToken,
        attempt_pool: Option<Arc<dyn MemoryPool>>,
    ) -> Self {
        Self {
            objects,
            tenant,
            attempt_cancel,
            attempt_pool,
        }
    }

    /// Builds `DataFusion`'s warehouse reader factory — footer-cached when the
    /// node has a footer cache — behind the tenant proof and the node's
    /// byte-range cache, when it has one. Only the Parquet reference scan
    /// tests read through it.
    #[cfg(test)]
    pub(super) fn reader_factory(&self) -> Arc<dyn ParquetFileReaderFactory> {
        let store = Arc::clone(self.objects.storage().objects());
        let inner: Arc<dyn ParquetFileReaderFactory> = match self.objects.storage().metadata_cache()
        {
            Some(cache) => Arc::new(CachedParquetFileReaderFactory::new(
                store,
                Arc::clone(cache),
            )),
            None => Arc::new(DefaultParquetFileReaderFactory::new(store)),
        };
        Arc::new(TenantParquetReaderFactory {
            inner,
            tenant: self.tenant,
            ranges: self.objects.storage().data_cache().map(|cache| {
                (
                    Arc::clone(cache),
                    Arc::clone(self.objects.storage().objects()),
                )
            }),
        })
    }

    /// Rebinds every file scan in a decoded stage plan to this tenant's
    /// warehouse reads.
    ///
    /// Only the scan's reads change; its files, projection, predicates, and
    /// partitioning are the ones the coordinator planned.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` plan error when a file scan is not a Vortex scan
    /// of warehouse-relative paths, the only file scan Oracle plans.
    pub(super) fn bind(
        &self,
        plan: Arc<dyn ExecutionPlan>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let rebound = plan
            .transform_up(|node| {
                let Some(exec) = node.downcast_ref::<DataSourceExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(config) = exec.data_source().downcast_ref::<FileScanConfig>() else {
                    return Ok(Transformed::no(node));
                };
                if config.object_store_url != ObjectStoreUrl::local_filesystem() {
                    return plan_err!("Oracle stages read only warehouse-relative files");
                }
                let Some(vortex) = config.file_source().downcast_ref::<VortexSource>() else {
                    return plan_err!("Oracle stages read only Vortex file scans");
                };
                let mut config = config.clone();
                config.file_source = super::super::vortex_scan::bind_warehouse_source(
                    vortex,
                    &self.objects,
                    self.tenant,
                );
                let exec = exec.clone().with_data_source(Arc::new(config));
                Ok(Transformed::yes(Arc::new(exec) as Arc<dyn ExecutionPlan>))
            })
            .data()?;
        super::super::vortex_scan::bind_plan_attempt_context(
            rebound.as_ref(),
            Some(self.attempt_cancel.clone()),
            self.attempt_pool.clone(),
        );
        Ok(rebound)
    }
}

impl WorkerPlanRewriteHandler for TenantWarehouseReads {
    /// Binds a worker's decoded stage plan to this tenant's warehouse reads.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::bind`] refusal, which aborts the stage.
    fn rewrite_worker_plan(
        &self,
        event: WorkerPlanRewriteEvent,
    ) -> DataFusionResult<WorkerPlanRewriteEventResponse> {
        let bound = self.bind(event.plan)?;
        let fused = super::super::fused::fuse_worker_vortex_plans(bound);
        Ok(WorkerPlanRewriteEventResponse::new(fused))
    }
}
