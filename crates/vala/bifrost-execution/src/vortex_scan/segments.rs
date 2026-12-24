/// Returns `true` when `store` reads from a local filesystem backend where
/// request coalescing adds unnecessary buffer slicing and copies rather than
/// saving network round-trips.
///
/// Unwraps standard wrapper layers (`LimitStore`, `ThrottledStore`,
/// `ChunkedStore`, and test `LoggedStore`) so both production `BifrostStorage`
/// stores and test wrappers over `LocalFileSystem` disable coalescing portably
/// while remote backends (`AmazonS3`, `GoogleCloudStorage`, `MicrosoftAzure`,
/// `InMemory`, etc.) retain [`CoalesceConfig::object_storage`].
#[must_use]
pub(crate) fn is_local_filesystem_store(store: &dyn ObjectStore) -> bool {
    let desc = store.to_string();
    let mut rest = desc.as_str();
    loop {
        if rest.starts_with("LocalFileSystem(") {
            return true;
        }
        if let Some(after) = rest.strip_prefix("LimitStore(")
            && let Some((_, inner)) = after.split_once(", ")
        {
            rest = inner;
            continue;
        }
        if let Some(inner) = rest
            .strip_prefix("LoggedStore(")
            .or_else(|| rest.strip_prefix("ThrottledStore("))
            .or_else(|| rest.strip_prefix("ChunkedStore("))
        {
            rest = inner;
            continue;
        }
        return false;
    }
}

/// One object's Vortex reads, failing as stale when the object is gone and
/// staging eligible segment reads in [`RangeCache`] for zero-copy admission.
///
/// A hot leaf's objects are pinned by its Oracle cut; one that vanished
/// was expired underneath the query, so its not-found read is classified
/// as the stale-object refusal Parquet hot scans raise. When `ranges` is
/// attached and `cache_writes` is enabled, uniquely owned host read buffers
/// are wrapped in a shared ledger-charged backing so [`CachedSegments::put`]
/// can admit them zero-copy while Vortex's cache adapter retains its handle.
pub(crate) struct StaleMarkingReads {
    /// The store reads.
    inner: Arc<dyn VortexReadAt>,
    /// Optional node byte cache for zero-copy staged segment charging.
    ranges: Option<Arc<RangeCache>>,
    /// Whether newly read segments should be staged for cache admission.
    cache_writes: bool,
    /// Whether nearby reads may be coalesced across segment boundaries.
    ///
    /// Local filesystem stores disable coalescing so cold reads allocate
    /// exact aligned per-segment buffers adopted zero-copy by [`RangeCache`],
    /// while remote object stores retain [`CoalesceConfig::object_storage`].
    coalesce: bool,
    /// Precomputed BLAKE3 digest of the warehouse object path for O(1)
    /// [`StorageOrigin`] provenance tagging on every host read.
    path_hash: [u8; 32],
    /// Optional scan lifecycle counters recording actual store bytes read.
    #[cfg(any(test, feature = "test-support"))]
    counters: Option<Arc<ScanLifecycleCounters>>,
}

impl StaleMarkingReads {
    /// Constructs a [`StaleMarkingReads`] adapter over `store` for `path`,
    /// disabling read coalescing when `store` is a local filesystem backend and
    /// preserving [`CoalesceConfig::object_storage`] for remote object stores.
    #[must_use]
    pub(crate) fn for_store(
        store: Arc<dyn ObjectStore>,
        path: &Path,
        handle: vortex::io::runtime::Handle,
        ranges: Option<Arc<RangeCache>>,
        cache_writes: bool,
        #[cfg(any(test, feature = "test-support"))] counters: Option<Arc<ScanLifecycleCounters>>,
    ) -> Self {
        let coalesce = !is_local_filesystem_store(store.as_ref());
        let inner = Arc::new(ObjectStoreReadAt::new_with_allocator(
            store,
            path.clone(),
            handle,
            vortex::array::memory::BufferAllocatorRef::statically_allocated(),
        ));
        let path_hash = *blake3::hash(path.as_ref().as_bytes()).as_bytes();
        Self {
            inner,
            ranges,
            cache_writes,
            coalesce,
            path_hash,
            #[cfg(any(test, feature = "test-support"))]
            counters,
        }
    }
    /// Stages a freshly read host buffer for zero-copy cache admission when
    /// `ranges` is attached and `cache_writes` is enabled, records actual
    /// bytes read into `counters`, and tags every non-empty host buffer with
    /// its warehouse [`StorageOrigin`].
    fn wrap_read_handle(
        ranges: Option<&RangeCache>,
        cache_writes: bool,
        path_hash: [u8; 32],
        file_offset: u64,
        #[cfg(any(test, feature = "test-support"))] counters: Option<&ScanLifecycleCounters>,
        handle: BufferHandle,
    ) -> BufferHandle {
        if !handle.is_on_host() {
            return handle;
        }
        let mut buf = handle.unwrap_host();
        #[cfg(any(test, feature = "test-support"))]
        if let Some(counters) = counters {
            counters.record_bytes_read(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        }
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
        self.coalesce
            .then(|| self.inner.coalesce_config())
            .flatten()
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
        #[cfg(any(test, feature = "test-support"))]
        let counters = self.counters.clone();
        self.inner
            .read_at(offset, length, alignment)
            .map(move |read| {
                read.map(|handle| {
                    Self::wrap_read_handle(
                        ranges.as_deref(),
                        cache_writes,
                        path_hash,
                        offset,
                        #[cfg(any(test, feature = "test-support"))]
                        counters.as_deref(),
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
        #[cfg(any(test, feature = "test-support"))]
        let counters = self.counters.clone();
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
                            #[cfg(any(test, feature = "test-support"))]
                            counters.as_deref(),
                            handle,
                        )
                    })
                    .map_err(mark_vortex_stale);
                (request, mapped)
            })
            .boxed()
    }
}

/// Opens a [`VortexFile`] through the production [`StaleMarkingReads`] +
/// [`CachedSegments`] stack over `store` and `cache` for tests.
#[cfg(test)]
pub(crate) fn cached_segments_for_test(
    cache: Arc<RangeCache>,
    path: &Path,
) -> Arc<dyn SegmentCache> {
    let path_str = path.as_ref();
    Arc::new(CachedSegments {
        cache: Some(cache),
        immutable_file_cache: None,
        tenant: None,
        object: ObjectIdentity::from_path(path_str, None),
        path: Arc::from(path_str),
        cache_writes: true,
    })
}

/// One warehouse object's Vortex segments in the node's byte cache.
///
/// The cache and its charging are the ones Parquet hot scans use for byte
/// ranges: warehouse objects are immutable, so a segment read once is
/// served again without a store read. An open answered wholly from the
/// footer cache confirms the object still exists in
/// [`TenantVortexReaderFactory::validate_file`], before any lookup here.
struct CachedSegments {
    /// The node's byte cache, when configured.
    cache: Option<Arc<RangeCache>>,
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

/// Execution-pool reservation owner keeping an uncached Layer-1 unwrapped
/// segment charged against the executing query's [`MemoryPool`] on cache
/// namespace refusal until the last segment handle drops.
struct UnwrappedPoolReservation {
    /// Unwrapped segment bytes kept alive for the lifetime of this owner.
    bytes: ByteBuffer,
    /// Query memory-pool reservation released when this owner drops.
    _reservation: MemoryReservation,
}

impl AsRef<[u8]> for UnwrappedPoolReservation {
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

/// Decodes `host` through Zstd-3 (governing every byte of transient `WZB2`
/// `IntPre` decode scratch growth on `attempt`'s bound query pool BEFORE
/// allocation) and tags the resulting post-wrapper buffer with `identity` and
/// `origin_pair` for Layer-1 [`ImmutableFileCache`] storage.
///
/// # Errors
///
/// Propagates any query-pool admission refusal, cancellation, or Zstd/IntPre
/// decompression error.
fn build_unwrapped_segment(
    host: &ByteBuffer,
    uncompressed_len: u64,
    origin_pair: ([u8; 32], u64),
    identity: SegmentIdentity,
    attempt: &VortexAttemptContext,
    cancel: &CancellationToken,
) -> VortexResult<UnwrappedSegment> {
    let mut scratch_res = attempt.memory_pool().as_ref().map(|pool| {
        MemoryConsumer::new("bifrost-vortex-intpre-decode-scratch").register(pool)
    });
    let unwrapped = vortex::layout::layouts::flat::zstd_unwrap_segment_governed(
        BufferHandle::new_host(host.clone()),
        uncompressed_len,
        || cancel.is_cancelled(),
        |delta| {
            if let Some(res) = scratch_res.as_mut() {
                res.try_grow(delta).map_err(|err| {
                    vortex::error::vortex_err!(
                        "query memory pool exhausted growing IntPre decode scratch for segment {} (+{delta} B): {err}",
                        identity.segment_id
                    )
                })?;
            }
            Ok(())
        },
    )?;
    drop(scratch_res);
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
            SegmentExternalOwner::from_byte_buffer_with_identity(unwrapped_buf, origin, identity),
            align,
        )
    };
    Ok(UnwrappedSegment { bytes: tagged })
}

/// Reserves `bytes` against `attempt`'s bound query [`MemoryPool`] under
/// `consumer_name` **before** running an uncached decode or expansion allocation.
///
/// # Errors
///
/// Returns a Vortex error naming `context` when the bound query `MemoryPool`
/// rejects the requested reservation.
fn reserve_execution_before_alloc(
    attempt: &VortexAttemptContext,
    consumer_name: &str,
    bytes: usize,
    context: &str,
) -> VortexResult<Option<MemoryReservation>> {
    if bytes == 0 {
        return Ok(None);
    }
    let Some(pool) = attempt.memory_pool() else {
        return Ok(None);
    };
    let reservation = MemoryConsumer::new(consumer_name).register(&pool);
    reservation.try_grow(bytes).map_err(|err| {
        vortex::error::vortex_err!("query memory pool exhausted {context}: {err}")
    })?;
    Ok(Some(reservation))
}

/// Attaches a pre-admitted (or post-reconciled) execution [`MemoryReservation`]
/// onto an uncached [`UnwrappedSegment`], preserving [`SegmentIdentity`]
/// provenance for downstream [`FlatDict`] caching until last drop.
fn wrap_uncached_unwrapped_segment(
    seg: UnwrappedSegment,
    identity: SegmentIdentity,
    origin_pair: ([u8; 32], u64),
    mut reservation: Option<MemoryReservation>,
    attempt: &VortexAttemptContext,
) -> VortexResult<BufferHandle> {
    if seg.bytes.is_empty() {
        return Ok(BufferHandle::new_host(seg.bytes));
    }
    let actual_len = seg.bytes.len();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual_len > reserved {
            res.try_grow(actual_len - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted unwrapping segment {}: {err}",
                    identity.segment_id
                )
            })?;
        } else if actual_len < reserved {
            res.shrink(reserved - actual_len);
        }
    } else if let Some(pool) = attempt.memory_pool() {
        let res = MemoryConsumer::new("bifrost-vortex-unwrapped-segment").register(&pool);
        res.try_grow(actual_len).map_err(|err| {
            vortex::error::vortex_err!(
                "query memory pool exhausted unwrapping segment {}: {err}",
                identity.segment_id
            )
        })?;
        reservation = Some(res);
    }
    if let Some(res) = reservation {
        let align = seg.bytes.alignment();
        let owned = ByteBuffer::from_external_owner(
            UnwrappedPoolReservation {
                bytes: seg.bytes,
                _reservation: res,
            },
            align,
        );
        let tagged = SegmentExternalOwner::tag_buffer(owned, identity, origin_pair.0);
        return Ok(BufferHandle::new_host(tagged));
    }
    Ok(BufferHandle::new_host(seg.bytes))
}

/// Unwraps a Zstd-wrapped segment lacking immutable [`SegmentIdentity`] under
/// the bound query [`MemoryPool`], admitting `target_len` **before** running
/// `zstd_unwrap_segment` and retaining the reconciled reservation until the
/// returned buffer drops.
///
/// # Errors
///
/// Returns a Vortex error if the attempt is cancelled, the query pool refuses
/// admission, or Zstd decompression fails.
fn unwrap_identityless_segment_governed(
    host: ByteBuffer,
    uncompressed_len: u64,
    target_len: usize,
    attempt: &VortexAttemptContext,
) -> VortexResult<BufferHandle> {
    if attempt.cancellation_token().is_cancelled() {
        return Err(vortex::error::vortex_err!(
            "segment unwrap cancelled for identity-less segment"
        ));
    }
    let mut reservation = reserve_execution_before_alloc(
        attempt,
        "bifrost-vortex-unwrapped-segment",
        target_len,
        "unwrapping identity-less segment",
    )?;
    let mut scratch_res = attempt.memory_pool().as_ref().map(|pool| {
        MemoryConsumer::new("bifrost-vortex-intpre-decode-scratch").register(pool)
    });
    let cancel = attempt.cancellation_token();
    let unwrapped = vortex::layout::layouts::flat::zstd_unwrap_segment_governed(
        BufferHandle::new_host(host),
        uncompressed_len,
        || cancel.is_cancelled(),
        |delta| {
            if let Some(res) = scratch_res.as_mut() {
                res.try_grow(delta).map_err(|err| {
                    vortex::error::vortex_err!(
                        "query memory pool exhausted growing identity-less IntPre decode scratch (+{delta} B): {err}"
                    )
                })?;
            }
            Ok(())
        },
    )?;
    drop(scratch_res);
    let bytes = unwrapped.to_host_sync();
    if bytes.is_empty() {
        return Ok(BufferHandle::new_host(bytes));
    }
    let actual_len = bytes.len();
    if let Some(ref mut res) = reservation {
        let reserved = res.size();
        if actual_len > reserved {
            res.try_grow(actual_len - reserved).map_err(|err| {
                vortex::error::vortex_err!(
                    "query memory pool exhausted unwrapping identity-less segment: {err}"
                )
            })?;
        } else if actual_len < reserved {
            res.shrink(reserved - actual_len);
        }
    }
    if let Some(res) = reservation {
        let align = bytes.alignment();
        let owned = ByteBuffer::from_external_owner(
            UnwrappedPoolReservation {
                bytes,
                _reservation: res,
            },
            align,
        );
        return Ok(BufferHandle::new_host(owned));
    }
    Ok(BufferHandle::new_host(bytes))
}

/// Converts a Layer-1 [`CacheAdmissionOutcome`] into a [`BufferHandle`],
/// pinning cache reservations for admitted segments (and evicting any dead
/// raw compressed copy from [`RangeCache`] when `evict_raw` is provided), or
/// admitting execution memory **before** calling `build_refused` when
/// namespace admission was refused.
///
/// # Errors
///
/// Returns an error if the bound query [`MemoryPool`] rejects the uncached
/// segment reservation before decode or if Zstd decompression fails.
fn finish_unwrapped_admission(
    outcome: CacheAdmissionOutcome<UnwrappedSegment>,
    target_len: usize,
    identity: SegmentIdentity,
    origin_pair: ([u8; 32], u64),
    evict_raw: Option<(&RangeCache, &Arc<str>)>,
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> VortexResult<UnwrappedSegment>,
) -> VortexResult<BufferHandle> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => {
            if let Some((range_cache, path)) = evict_raw {
                let _ = range_cache.remove_segment(path, identity.segment_id);
            }
            Ok(BufferHandle::new_host(pin_charged_unwrapped_segment(
                entry,
                identity.tenant_id,
                identity.object,
                identity.segment_id,
            )))
        }
        CacheAdmissionOutcome::Uncached(seg) => {
            wrap_uncached_unwrapped_segment(seg, identity, origin_pair, None, attempt)
        }
        CacheAdmissionOutcome::Refused => {
            let reservation = reserve_execution_before_alloc(
                attempt,
                "bifrost-vortex-unwrapped-segment",
                target_len,
                &format!("unwrapping segment {}", identity.segment_id),
            )?;
            let seg = build_refused()?;
            wrap_uncached_unwrapped_segment(seg, identity, origin_pair, reservation, attempt)
        }
    }
}

/// Session-scoped Layer-1 segment unwrapper shared across V1 (`FlatReader`),
/// V2 (`segment_scan::execute`), and follower-bound Vortex scans.
///
/// Reserves `uncompressed_len` before calling `zstd_unwrap_segment`, caches
/// post-wrapper Layer-1 bytes once per `(DataTenantId, ObjectIdentity, SegmentId)`
/// with single-flight coalescing and attempt cancellation propagation, evicts
/// the superseded raw Zstd copy from `range_cache` on cache admission so both
/// forms are never retained permanently, and falls back cleanly to
/// query-governed uncached unwrap on namespace refusal.
struct ImmutableSegmentUnwrapCache {
    /// Unified tenant-isolated Layer-1 cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
    /// Optional raw byte-range/segment cache from which dead raw Zstd copies
    /// are evicted once their unwrapped representation is admitted.
    range_cache: Option<Arc<RangeCache>>,
    /// Shared mutable per-attempt cancellation and execution-pool binding.
    attempt: Arc<VortexAttemptContext>,
}

impl fmt::Debug for ImmutableSegmentUnwrapCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImmutableSegmentUnwrapCache")
            .field(
                "is_cancelled",
                &self.attempt.cancellation_token().is_cancelled(),
            )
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
            return unwrap_identityless_segment_governed(
                host,
                uncompressed_len,
                target_len,
                &self.attempt,
            );
        };
        let origin_pair = buffer_storage_origin(&host).unwrap_or((identity.object.to_bytes(), 0));
        let key = UnwrappedSegmentKey {
            tenant_id: identity.tenant_id,
            object: identity.object,
            segment_id: identity.segment_id,
        };
        let estimated = target_len.saturating_add(std::mem::size_of::<UnwrappedSegment>());
        let cancel = self.attempt.cancellation_token();
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_unwrapped_segment_cancellable(key, estimated, &cancel, || {
                build_unwrapped_segment(
                    &host,
                    uncompressed_len,
                    origin_pair,
                    identity,
                    &self.attempt,
                    &cancel,
                )
            }) {
            Ok(outcome) => outcome,
            Err(CacheAdmissionError::Cancelled) => {
                return Err(vortex::error::vortex_err!(
                    "segment unwrap cancelled for segment {}",
                    identity.segment_id
                ));
            }
            Err(CacheAdmissionError::Build(err)) => return Err(err),
        };
        let raw_path = buffer_segment_path(&host);
        finish_unwrapped_admission(
            outcome,
            target_len,
            identity,
            origin_pair,
            self.range_cache.as_deref().zip(raw_path.as_ref()),
            &self.attempt,
            || {
                build_unwrapped_segment(
                    &host,
                    uncompressed_len,
                    origin_pair,
                    identity,
                    &self.attempt,
                    &cancel,
                )
            },
        )
    }

    fn unwrap_segment_async<'a>(
        &'a self,
        segment: BufferHandle,
        uncompressed_len: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = VortexResult<BufferHandle>> + Send + 'a>>
    {
        Box::pin(async move {
            let target_len = usize::try_from(uncompressed_len).map_err(|_| {
                vortex::error::vortex_err!(
                    "Zstd uncompressed length {uncompressed_len} exceeds usize"
                )
            })?;
            if segment.len() == target_len {
                return Ok(segment);
            }
            let host = segment.into_host().await;
            let Some((identity, _)) = buffer_segment_identity(&host) else {
                return unwrap_identityless_segment_governed(
                    host,
                    uncompressed_len,
                    target_len,
                    &self.attempt,
                );
            };
            let origin_pair =
                buffer_storage_origin(&host).unwrap_or((identity.object.to_bytes(), 0));
            let key = UnwrappedSegmentKey {
                tenant_id: identity.tenant_id,
                object: identity.object,
                segment_id: identity.segment_id,
            };
            let estimated = target_len.saturating_add(std::mem::size_of::<UnwrappedSegment>());
            let cancel = self.attempt.cancellation_token();
            let outcome = match self
                .immutable_file_cache
                .try_get_or_insert_unwrapped_segment_async(
                    key,
                    estimated,
                    Some(&cancel),
                    || async {
                        build_unwrapped_segment(
                            &host,
                            uncompressed_len,
                            origin_pair,
                            identity,
                            &self.attempt,
                            &cancel,
                        )
                    },
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(CacheAdmissionError::Cancelled) => {
                    return Err(vortex::error::vortex_err!(
                        "segment unwrap cancelled for segment {}",
                        identity.segment_id
                    ));
                }
                Err(CacheAdmissionError::Build(err)) => return Err(err),
            };
            let raw_path = buffer_segment_path(&host);
            finish_unwrapped_admission(
                outcome,
                target_len,
                identity,
                origin_pair,
                self.range_cache.as_deref().zip(raw_path.as_ref()),
                &self.attempt,
                || {
                    build_unwrapped_segment(
                        &host,
                        uncompressed_len,
                        origin_pair,
                        identity,
                        &self.attempt,
                        &cancel,
                    )
                },
            )
        })
    }
}

/// Extracts canonical [`SegmentIdentity`] from any host buffer owned by
/// `array` before eager `VarBinViewArray` canonicalization drops provenance.
///
/// The identity names the segment's whole array, so `array` gets none when it
/// holds a lazy `Slice` (for example Vortex's constant-code dictionary
/// reduction, which slices the values to the referenced entry and renumbers
/// its code to `0`): every cache keyed by the identity would otherwise alias
/// the slice with the whole array under different coordinates.
pub(crate) fn extract_segment_identity_from_array(
    array: &vortex::array::ArrayRef,
) -> Option<SegmentIdentity> {
    let mut stack = vec![array.clone()];
    let (mut visited, mut found) = (0_usize, None);
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > 128 || node.as_opt::<vortex::array::arrays::Slice>().is_some() {
            return None;
        }
        if found.is_none() {
            found = node.buffer_handles().iter().find_map(|handle| {
                let host = handle.as_host_opt().filter(|host| !host.is_empty())?;
                buffer_segment_identity(host).map(|(identity, _)| identity)
            });
        }
        for child in node.slots().iter().flatten() {
            stack.push(child.clone());
        }
    }
    found
}

impl CachedSegments {
    /// Returns segment `id` on its own allocation when `buffer` is a slice of
    /// a much larger store read ([`origin_in_larger_read`]), so nothing that
    /// keeps the segment keeps the read.
    ///
    /// The byte cache makes and owns the copy when it admits the segment, and
    /// later calls for the same segment share it. A segment the cache does not
    /// hold is copied for this caller alone.
    fn detach_from_larger_read(&self, id: SegmentId, buffer: ByteBuffer) -> ByteBuffer {
        let Some((path_hash, file_offset)) = origin_in_larger_read(&buffer) else {
            return buffer;
        };
        let alignment = buffer.alignment();
        let cached = self.cache.as_deref().and_then(|cache| {
            if self.cache_writes {
                cache.put_segment_buffer_arc(&self.path, *id, buffer.clone());
            }
            cache.peek_segment_arc(&self.path, *id)
        });
        let own = match cached {
            Some((bytes, _)) if bytes.len() == buffer.len() => {
                ByteBuffer::from(bytes).aligned(alignment)
            }
            _ => ByteBuffer::copy_from_aligned(&buffer, alignment),
        };
        let origin = StorageOrigin {
            path_hash,
            file_offset,
            base_ptr: own.as_ptr().addr(),
            base_len: own.len(),
        };
        ByteBuffer::from_external_owner(
            SegmentExternalOwner::from_byte_buffer(own, origin),
            alignment,
        )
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
        let Some(cache) = &self.cache else {
            return Ok(None);
        };
        Ok(cache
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
                        )
                        .with_path(Arc::clone(&self.path)),
                        None => SegmentExternalOwner::from_bytes(bytes, storage_origin),
                    };
                    ByteBuffer::from_external_owner(owner, align)
                } else {
                    let raw = ByteBuffer::from(bytes).aligned(align);
                    match self.tenant {
                        Some(tenant_id) => SegmentExternalOwner::tag_buffer_with_path(
                            raw,
                            SegmentIdentity {
                                tenant_id,
                                object: self.object,
                                segment_id: *id,
                            },
                            path_hash_of(self.path.as_ref()),
                            Arc::clone(&self.path),
                        ),
                        None => raw,
                    }
                }
            }))
    }

    /// Caches raw segment `id` in [`RangeCache`] when `cache_writes` is
    /// enabled and its post-wrapper Layer-1 copy is not already resident in
    /// [`ImmutableFileCache`]. Post-wrapper Layer-1 segments are admitted
    /// exclusively after Zstd unwrap inside [`ImmutableSegmentUnwrapCache`].
    ///
    /// # Errors
    ///
    /// Never fails; a segment refused by the cache ceiling or Oracle memory
    /// root is left uncached.
    async fn put(&self, id: SegmentId, buffer: ByteBuffer) -> VortexResult<()> {
        if let (Some(file_cache), Some(tenant_id)) = (&self.immutable_file_cache, self.tenant)
            && file_cache.contains_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id,
                object: self.object,
                segment_id: *id,
            })
        {
            return Ok(());
        }
        if self.cache_writes
            && let Some(cache) = &self.cache
        {
            cache.put_segment_buffer_arc(&self.path, *id, buffer);
        }
        Ok(())
    }

    /// Attaches this object's identity to a freshly read segment, detached from
    /// any much larger read by [`Self::detach_from_larger_read`].
    fn tag_segment(&self, id: SegmentId, buffer: ByteBuffer) -> ByteBuffer {
        let buffer = self.detach_from_larger_read(id, buffer);
        let Some(tenant_id) = self.tenant else {
            return buffer;
        };
        SegmentExternalOwner::tag_buffer_with_path(
            buffer,
            SegmentIdentity {
                tenant_id,
                object: self.object,
                segment_id: *id,
            },
            path_hash_of(self.path.as_ref()),
            Arc::clone(&self.path),
        )
    }

    fn cache_object_key(&self) -> Option<([u8; 16], [u8; 32])> {
        self.tenant
            .map(|tenant_id| (*tenant_id.as_uuid().as_bytes(), self.object.to_bytes()))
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
    /// Optional node byte cache checked after `immutable_file_cache`.
    cache: Option<Arc<RangeCache>>,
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
        let hit = self
            .cache
            .as_deref()
            .and_then(|cache| cache.peek_segment_arc(&self.path, *id));
        let result = match hit {
            Some((bytes, alignment)) => {
                let raw = ByteBuffer::from(bytes).aligned(Alignment::new(alignment));
                let tagged = match self.tenant {
                    Some(tenant_id) => SegmentExternalOwner::tag_buffer_with_path(
                        raw,
                        SegmentIdentity {
                            tenant_id,
                            object: self.object,
                            segment_id: *id,
                        },
                        path_hash_of(self.path.as_ref()),
                        Arc::clone(&self.path),
                    ),
                    None => raw,
                };
                Ok(BufferHandle::new_host(tagged))
            }
            None => Err(vortex::error::VortexError::external(
                bifrost_storage::vortex::evidence::OptionalSegmentUnavailable::not_cached(*id),
            )),
        };
        std::future::ready(result).boxed()
    }

    fn cache_object_key(&self) -> Option<([u8; 16], [u8; 32])> {
        self.tenant
            .map(|tenant_id| (*tenant_id.as_uuid().as_bytes(), self.object.to_bytes()))
    }
}

/// Strictly metadata-only [`SegmentSource`] attached to cached sizing handles
/// when no [`RangeCache`] is configured so [`CachedOpenedVortexFile`] never
/// retains a live object-store reader, query metrics, or execution allocator.
struct MetadataOnlySegments;

impl SegmentSource for MetadataOnlySegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        std::future::ready(Err(vortex::error::VortexError::external(
            bifrost_storage::vortex::evidence::OptionalSegmentUnavailable::metadata_only(*id),
        )))
        .boxed()
    }
}

/// Accounting snapshot separating a [`DecodeBufferDepot`]'s configured budget
/// capacity from actual allocation and resident parked bytes.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeDepotReport {
    /// Budget-derived configured retention ceiling (`managed_memory_bytes / 32`).
    pub configured_capacity_bytes: usize,
    /// Governed capacity currently reserved in the resource ledger.
    pub reserved_capacity_bytes: usize,
    /// Parked backing bytes currently retained inside the depot.
    pub resident_bytes: usize,
    /// Backing allocator calls issued since the last reset.
    pub backing_alloc_calls: u64,
    /// Backing bytes allocated since the last reset.
    pub backing_alloc_bytes: u64,
    /// Warm buffer checkouts satisfied from parked depot slabs.
    pub pool_hits: u64,
    /// Buffer checkouts that missed the depot and called the backing allocator.
    pub pool_misses: u64,
}

/// Captures a [`DecodeDepotReport`] distinguishing configured capacity from
/// live allocation and resident bytes on `depot`.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn decode_depot_report(depot: &DecodeBufferDepot) -> DecodeDepotReport {
    let stats = depot.stats();
    DecodeDepotReport {
        configured_capacity_bytes: depot.max_retained_bytes(),
        reserved_capacity_bytes: depot.reserved_bytes(),
        resident_bytes: stats.retained_bytes,
        backing_alloc_calls: stats.backing_alloc_calls,
        backing_alloc_bytes: stats.backing_alloc_bytes,
        pool_hits: stats.pool_hits,
        pool_misses: stats.pool_misses,
    }
}

/// Logical granule size in rows for adaptive gather-to-whole crossover and
/// cross-part positional gathering.
pub const ADAPTIVE_GRANULE_ROWS: usize = 8_192;

/// Logical frame size in rows tracked per granule to estimate gather seek cost.
pub const ADAPTIVE_FRAME_ROWS: usize = 1_024;

/// Estimated per-row sequential decode cost unit for whole-granule decoding.
const WHOLE_DECODE_COST_PER_ROW: u64 = 4;

/// Estimated per-position random gather cost unit.
const GATHER_COST_PER_POSITION: u64 = 12;

/// Estimated seek/page-setup cost unit per newly touched 1,024-row frame.
const GATHER_COST_PER_FRAME: u64 = 256;

/// Fixed dispatch overhead per gather invocation on a granule.
const GATHER_COST_PER_CALL: u64 = 64;

/// Decodes `array.slice(range)` to canonical form and intersects optional
/// `parent_validity`, short-circuiting all-null windows without touching child
/// pages.
///
/// # Errors
///
/// Returns a Vortex error if slicing, canonical execution, or masking fails.
fn decode_masked_slice(
    array: &vortex::array::ArrayRef,
    range: std::ops::Range<usize>,
    parent_validity: Option<&vortex::mask::Mask>,
    child_all_null: bool,
    ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<vortex::array::ArrayRef> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{BoolArray, ConstantArray};
    use vortex::array::builtins::ArrayBuiltins as _;
    use vortex::array::validity::Validity;
    use vortex::scalar::Scalar;

    let parent_window = parent_validity.map(|m| m.slice(range.clone()));
    let out_dtype = if parent_window.is_some() {
        array.dtype().as_nullable()
    } else {
        array.dtype().clone()
    };
    let parent_all_null = parent_window
        .as_ref()
        .is_some_and(vortex::mask::Mask::all_false);
    if parent_all_null || child_all_null {
        return Ok(ConstantArray::new(Scalar::null(out_dtype), range.len()).into_array());
    }

    let sliced = array.slice(range)?;
    let decoded = sliced
        .execute::<vortex::array::Canonical>(ctx)?
        .into_array();
    match parent_window {
        Some(parent_mask) if !parent_mask.all_true() => {
            let bool_mask =
                BoolArray::new(parent_mask.to_bit_buffer(), Validity::NonNullable).into_array();
            Ok(decoded
                .mask(bool_mask)?
                .execute::<vortex::array::Canonical>(ctx)?
                .into_array())
        }
        Some(_) if !decoded.dtype().is_nullable() => {
            let bool_mask = BoolArray::new(
                vortex::buffer::BitBuffer::new_set(decoded.len()),
                Validity::NonNullable,
            )
            .into_array();
            Ok(decoded
                .mask(bool_mask)?
                .execute::<vortex::array::Canonical>(ctx)?
                .into_array())
        }
        _ => Ok(decoded),
    }
}

/// Structural fingerprint of a column or parent validity representation used by
/// [`PreparedDecodeLane`] to detect incompatible validity transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneValidityShape {
    /// Non-nullable physical type with no validity bitmap.
    NonNullable,
    /// Nullable type whose validity mask is all-valid.
    AllValid,
    /// Nullable type whose validity mask is all-null.
    AllInvalid,
    /// Nullable type backed by a concrete bit-buffer validity mask.
    BitMask {
        /// Base allocation address of the bit buffer.
        ptr: usize,
        /// Starting bit offset in the bit buffer.
        offset: usize,
        /// Logical row count covered by the bit buffer.
        len: usize,
    },
}

impl LaneValidityShape {
    /// Extracts the structural validity fingerprint from `mask` and `nullable`.
    #[must_use]
    fn from_mask(nullable: bool, mask: &vortex::mask::Mask) -> Self {
        if !nullable {
            return Self::NonNullable;
        }
        match mask {
            vortex::mask::Mask::AllTrue(_) => Self::AllValid,
            vortex::mask::Mask::AllFalse(_) => Self::AllInvalid,
            vortex::mask::Mask::Values(vals) => {
                let bits = vals.bit_buffer();
                Self::BitMask {
                    ptr: bits.inner().as_ptr().addr(),
                    offset: bits.offset(),
                    len: bits.len(),
                }
            }
        }
    }
}

/// Execution mode for one granule inside [`PreparedDecodeLane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptiveGranuleMode {
    /// Serving requested positions via selective positional gathering.
    Gather,
    /// Materialized the full granule once and reusing it for subsequent reads.
    WholeGranule,
}

/// Point-in-time adaptive telemetry for one granule in [`PreparedDecodeLane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveGranuleSnapshot {
    /// Zero-based granule index within the bound column.
    pub granule_idx: usize,
    /// Current adaptive execution mode for this granule.
    pub mode: AdaptiveGranuleMode,
    /// Cumulative requested row positions targeting this granule.
    pub cumulative_requested_positions: usize,
    /// Number of distinct 1,024-row frames touched so far in this granule.
    pub touched_frames: usize,
    /// Cumulative gather invocations targeting this granule while in gather mode.
    pub gather_calls: usize,
    /// Observed local row span (`max_row - min_row + 1`) across requests.
    pub max_span: usize,
    /// Cumulative estimated gather cost units.
    pub estimated_gather_cost: u64,
    /// Estimated whole-granule decode cost units.
    pub whole_decode_cost: u64,
    /// Number of whole-granule decodes performed (`0` or `1`).
    pub whole_decode_count: usize,
    /// Number of subsequent requests served directly from the populated whole granule.
    pub whole_reuse_count: usize,
    /// Number of rows materialized in the cached whole-granule buffer (`0` in gather mode).
    pub decoded_rows: usize,
}

/// Aggregate adaptive decode report across all granules of a [`PreparedDecodeLane`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdaptiveLaneReport {
    /// Total rows in the currently bound column.
    pub total_rows: usize,
    /// Total logical granules covering the bound column.
    pub granule_count: usize,
    /// Actual `Gather -> WholeGranule` transitions performed on the bound column.
    pub transitions_to_whole: usize,
    /// Number of granules currently in [`AdaptiveGranuleMode::WholeGranule`].
    pub whole_granules_decoded: usize,
    /// Sum of whole-granule materializations performed across all granules.
    pub total_whole_decode_ops: usize,
    /// Sum of requests reused directly from populated whole granules.
    pub total_whole_reuse_ops: usize,
    /// Sum of gather invocations recorded across all granules.
    pub total_gather_calls: usize,
    /// Total rows covered by populated whole-granule buffers.
    pub decoded_coverage_rows: usize,
}

/// Persistent per-granule adaptive gather-to-whole crossover state.
struct GranuleAdaptiveState {
    /// Current execution mode for this granule.
    mode: AdaptiveGranuleMode,
    /// Cumulative requested positions across gather calls for this granule.
    cumulative_requested_positions: usize,
    /// Bitmask of distinct 1,024-row frames touched in this granule.
    touched_frames_mask: u64,
    /// Count of distinct 1,024-row frames touched in this granule.
    touched_frames_count: usize,
    /// Cumulative gather invocations targeting this granule before crossover.
    gather_calls: usize,
    /// Minimum local row index observed in this granule (`usize::MAX` if untouched).
    min_span_start: usize,
    /// Exclusive maximum local row index observed in this granule (`0` if untouched).
    max_span_end: usize,
    /// Last call epoch touching this granule (avoids per-call scratch allocation).
    last_call_epoch: u64,
    /// Populated whole-granule canonical array (materialized once on crossover).
    whole_decoded: Option<vortex::array::ArrayRef>,
    /// Number of whole-granule decodes performed (`0` or `1`).
    whole_decode_count: usize,
    /// Number of requests served directly from [`Self::whole_decoded`].
    whole_reuse_count: usize,
}

impl Default for GranuleAdaptiveState {
    fn default() -> Self {
        Self {
            mode: AdaptiveGranuleMode::Gather,
            cumulative_requested_positions: 0,
            touched_frames_mask: 0,
            touched_frames_count: 0,
            gather_calls: 0,
            min_span_start: usize::MAX,
            max_span_end: 0,
            last_call_epoch: 0,
            whole_decoded: None,
            whole_decode_count: 0,
            whole_reuse_count: 0,
        }
    }
}

impl GranuleAdaptiveState {
    /// Computes the minimum observed row span required before allowing
    /// gather-to-whole crossover on a granule of `granule_len` rows.
    #[must_use]
    const fn min_sample_span(granule_len: usize) -> usize {
        let quarter = granule_len / 4;
        if quarter > ADAPTIVE_FRAME_ROWS {
            quarter
        } else if granule_len > ADAPTIVE_FRAME_ROWS {
            ADAPTIVE_FRAME_ROWS + 1
        } else {
            granule_len
        }
    }

    /// Computes whole-granule decode cost units for `granule_len` rows.
    #[must_use]
    const fn whole_decode_cost(granule_len: usize) -> u64 {
        (granule_len as u64).saturating_mul(WHOLE_DECODE_COST_PER_ROW)
    }

    /// Returns the observed local row span across all requests targeting this granule.
    #[must_use]
    const fn max_span(&self) -> usize {
        self.max_span_end.saturating_sub(self.min_span_start)
    }

    /// Computes cumulative estimated gather cost units from positions, newly
    /// touched 1,024-row frames, and gather calls.
    #[must_use]
    const fn estimated_gather_cost(&self) -> u64 {
        (self.cumulative_requested_positions as u64)
            .saturating_mul(GATHER_COST_PER_POSITION)
            .saturating_add(
                (self.touched_frames_count as u64).saturating_mul(GATHER_COST_PER_FRAME),
            )
            .saturating_add((self.gather_calls as u64).saturating_mul(GATHER_COST_PER_CALL))
    }

    /// Records one local row offset in `0..ADAPTIVE_GRANULE_ROWS`.
    #[inline]
    fn record_position(&mut self, local_offset: usize) {
        self.cumulative_requested_positions = self.cumulative_requested_positions.saturating_add(1);
        let frame_idx = (local_offset / ADAPTIVE_FRAME_ROWS).min(63);
        let bit = 1_u64 << frame_idx;
        if (self.touched_frames_mask & bit) == 0 {
            self.touched_frames_mask |= bit;
            self.touched_frames_count = self.touched_frames_count.saturating_add(1);
        }
        if local_offset < self.min_span_start {
            self.min_span_start = local_offset;
        }
        let end = local_offset.saturating_add(1);
        if end > self.max_span_end {
            self.max_span_end = end;
        }
    }

    /// Returns `true` when this granule has reached the minimum sample span and
    /// cumulative estimated gather cost has reached whole-granule decode cost.
    #[must_use]
    const fn should_crossover(&self, granule_len: usize) -> bool {
        if granule_len == 0 {
            return false;
        }
        self.max_span() >= Self::min_sample_span(granule_len)
            && self.estimated_gather_cost() >= Self::whole_decode_cost(granule_len)
    }

    /// Builds a point-in-time [`AdaptiveGranuleSnapshot`].
    #[must_use]
    fn snapshot(&self, granule_idx: usize, granule_len: usize) -> AdaptiveGranuleSnapshot {
        AdaptiveGranuleSnapshot {
            granule_idx,
            mode: self.mode,
            cumulative_requested_positions: self.cumulative_requested_positions,
            touched_frames: self.touched_frames_count,
            gather_calls: self.gather_calls,
            max_span: self.max_span(),
            estimated_gather_cost: self.estimated_gather_cost(),
            whole_decode_cost: Self::whole_decode_cost(granule_len),
            whole_decode_count: self.whole_decode_count,
            whole_reuse_count: self.whole_reuse_count,
            decoded_rows: self
                .whole_decoded
                .as_ref()
                .map_or(0, vortex::array::ArrayRef::len),
        }
    }
}

/// Execution-local prepared decode lane retaining the bound encoded child
/// array, binding metadata, and persistent per-granule adaptive
/// gather-to-whole crossover state across compatible windows and probes of one
/// encoded Vortex column.
///
/// Rebinds automatically whenever immutable file identity, encoded child
/// identity, dictionary slice, physical type, or parent/child validity
/// representation changes; advances compatible windows and gathers without
/// rebuilding compatible lane state, constructing a thread-local
/// [`vortex::array::RepeatedArrayProbe`] per synchronous gather wave so the
/// lane remains `Send + Sync` across async worker boundaries.
pub struct PreparedDecodeLane {
    /// Immutable file identity currently bound to this lane.
    file_identity: Option<ObjectIdentity>,
    /// Dictionary slice coordinates `(col_id, dict_slice_id)` bound to this lane.
    dict_slice: Option<(u32, u32)>,
    /// Physical Vortex dtype currently bound to this lane.
    physical_dtype: Option<vortex::dtype::DType>,
    /// Child validity representation currently bound to this lane.
    child_validity_shape: Option<LaneValidityShape>,
    /// Optional parent validity representation currently bound to this lane.
    parent_validity_shape: Option<LaneValidityShape>,
    /// Optional parent validity mask intersected onto decoded windows and probes.
    parent_validity: Option<vortex::mask::Mask>,
    /// Retained handle to the currently bound encoded child array.
    array: Option<vortex::array::ArrayRef>,
    /// Persistent per-granule adaptive gather-to-whole crossover states.
    granules: Vec<GranuleAdaptiveState>,
    /// Monotonic probe-call epoch for zero-allocation per-granule touch tracking.
    call_epoch: u64,
    /// Cumulative number of `Gather -> WholeGranule` transitions performed on
    /// the currently bound column.
    transitions_to_whole: usize,
    /// Cumulative number of lane bindings/rebinds performed.
    rebind_count: usize,
    /// Cumulative number of windows decoded through this lane.
    windows_decoded: usize,
}

impl Default for PreparedDecodeLane {
    fn default() -> Self {
        Self::new()
    }
}

impl PreparedDecodeLane {
    /// Creates an unbound [`PreparedDecodeLane`] with zero retained allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            file_identity: None,
            dict_slice: None,
            physical_dtype: None,
            child_validity_shape: None,
            parent_validity_shape: None,
            parent_validity: None,
            array: None,
            granules: Vec::new(),
            call_epoch: 0,
            transitions_to_whole: 0,
            rebind_count: 0,
            windows_decoded: 0,
        }
    }

    /// Binds `array` with its `(file_identity, dict_slice, parent_validity)`
    /// context, returning `Ok(true)` if preparation was rebuilt due to an
    /// identity or validity change, or `Ok(false)` when compatible state was
    /// reused without rebuilding.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if evaluating `array`'s validity mask fails or
    /// if `parent_validity` length disagrees with `array.len()`.
    pub fn bind(
        &mut self,
        array: &vortex::array::ArrayRef,
        file_identity: Option<ObjectIdentity>,
        dict_slice: Option<(u32, u32)>,
        parent_validity: Option<&vortex::mask::Mask>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<bool> {
        if let Some(parent) = parent_validity
            && parent.len() != array.len()
        {
            return Err(vortex::error::vortex_err!(
                "prepared lane parent validity length {} does not match child length {}",
                parent.len(),
                array.len()
            ));
        }
        let child_mask = array.validity()?.execute_mask(array.len(), ctx)?;
        let child_shape = LaneValidityShape::from_mask(array.dtype().is_nullable(), &child_mask);
        let parent_shape = parent_validity.map(|m| LaneValidityShape::from_mask(true, m));

        let compatible = self
            .array
            .as_ref()
            .is_some_and(|bound| vortex::array::ArrayRef::ptr_eq(bound, array))
            && self.file_identity == file_identity
            && self.dict_slice == dict_slice
            && self.physical_dtype.as_ref() == Some(array.dtype())
            && self.child_validity_shape == Some(child_shape)
            && self.parent_validity_shape == parent_shape;
        if compatible {
            return Ok(false);
        }

        let granule_count = array.len().div_ceil(ADAPTIVE_GRANULE_ROWS);
        self.file_identity = file_identity;
        self.dict_slice = dict_slice;
        self.physical_dtype = Some(array.dtype().clone());
        self.child_validity_shape = Some(child_shape);
        self.parent_validity_shape = parent_shape;
        self.parent_validity = parent_validity.cloned();
        self.array = Some(array.clone());
        self.granules.clear();
        self.granules
            .resize_with(granule_count, GranuleAdaptiveState::default);
        self.call_epoch = 0;
        self.transitions_to_whole = 0;
        self.rebind_count = self.rebind_count.saturating_add(1);
        Ok(true)
    }

    /// Decodes row window `range` from the currently bound lane using `ctx`'s
    /// allocator-equipped session without rebuilding compatible preparation.
    ///
    /// When `range` lies entirely inside a granule that has already crossed over
    /// to [`AdaptiveGranuleMode::WholeGranule`], slices the cached whole-granule
    /// buffer directly without re-decoding. Otherwise decodes `range` directly,
    /// preserving sliced offsets, partial final tiles, all-null windows, and
    /// parent-plus-child validity intersection.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the lane is unbound, `range` is out of bounds,
    /// or decoding fails.
    pub fn decode_window(
        &mut self,
        range: std::ops::Range<usize>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<vortex::array::ArrayRef> {
        let array = self
            .array
            .as_ref()
            .ok_or_else(|| vortex::error::vortex_err!("prepared decode lane is not bound"))?
            .clone();
        if range.start > range.end || range.end > array.len() {
            return Err(vortex::error::vortex_err!(
                "prepared lane window {:?} out of bounds for len {}",
                range,
                array.len()
            ));
        }
        if !range.is_empty() {
            let start_g = range.start / ADAPTIVE_GRANULE_ROWS;
            let end_g = (range.end - 1) / ADAPTIVE_GRANULE_ROWS;
            if start_g == end_g
                && let Some(granule) = self.granules.get_mut(start_g)
                && let Some(whole) = granule.whole_decoded.as_ref()
            {
                let base = start_g.saturating_mul(ADAPTIVE_GRANULE_ROWS);
                let sliced = whole.slice((range.start - base)..(range.end - base))?;
                granule.whole_reuse_count = granule.whole_reuse_count.saturating_add(1);
                self.windows_decoded = self.windows_decoded.saturating_add(1);
                return Ok(sliced);
            }
        }
        let child_all_null = self.child_validity_shape == Some(LaneValidityShape::AllInvalid);
        let masked = decode_masked_slice(
            &array,
            range,
            self.parent_validity.as_ref(),
            child_all_null,
            ctx,
        )?;
        self.windows_decoded = self.windows_decoded.saturating_add(1);
        Ok(masked)
    }

    /// Updates persistent per-granule adaptive gather counters for `positions`
    /// and materializes any granule whose sample span and cumulative gather cost
    /// cross over to whole-granule decode.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if materializing a crossed-over granule fails.
    fn update_adaptive_granules(
        &mut self,
        positions: &[usize],
        total_len: usize,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<()> {
        if positions.is_empty() {
            return Ok(());
        }
        self.call_epoch = self.call_epoch.wrapping_add(1).max(1);
        let epoch = self.call_epoch;
        let mut min_g = usize::MAX;
        let mut max_g = 0_usize;
        for &pos in positions {
            let g_idx = pos / ADAPTIVE_GRANULE_ROWS;
            let local = pos % ADAPTIVE_GRANULE_ROWS;
            let granule = &mut self.granules[g_idx];
            if granule.last_call_epoch != epoch {
                granule.last_call_epoch = epoch;
                if granule.mode == AdaptiveGranuleMode::WholeGranule {
                    granule.whole_reuse_count = granule.whole_reuse_count.saturating_add(1);
                } else {
                    granule.gather_calls = granule.gather_calls.saturating_add(1);
                }
            }
            if granule.mode == AdaptiveGranuleMode::Gather {
                granule.record_position(local);
            }
            min_g = min_g.min(g_idx);
            max_g = max_g.max(g_idx);
        }

        let array = self
            .array
            .as_ref()
            .ok_or_else(|| vortex::error::vortex_err!("prepared decode lane is not bound"))?
            .clone();
        let child_all_null = self.child_validity_shape == Some(LaneValidityShape::AllInvalid);
        for g_idx in min_g..=max_g {
            let granule_start = g_idx.saturating_mul(ADAPTIVE_GRANULE_ROWS);
            let granule_end = granule_start
                .saturating_add(ADAPTIVE_GRANULE_ROWS)
                .min(total_len);
            let granule_len = granule_end.saturating_sub(granule_start);
            let should_switch = {
                let granule = &self.granules[g_idx];
                granule.last_call_epoch == epoch
                    && granule.mode == AdaptiveGranuleMode::Gather
                    && granule.should_crossover(granule_len)
            };
            if should_switch {
                let whole = decode_masked_slice(
                    &array,
                    granule_start..granule_end,
                    self.parent_validity.as_ref(),
                    child_all_null,
                    ctx,
                )?;
                let granule = &mut self.granules[g_idx];
                granule.mode = AdaptiveGranuleMode::WholeGranule;
                granule.whole_decoded = Some(whole);
                granule.whole_decode_count = granule.whole_decode_count.saturating_add(1);
                self.transitions_to_whole = self.transitions_to_whole.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Probes arbitrary `positions` in exact request order (including
    /// nonmonotonic indices and duplicates) into reusable buffer `out`,
    /// intersecting any bound parent validity, rejecting out-of-bounds positions
    /// upfront, and applying persistent per-granule adaptive gather-to-whole
    /// crossover automatically.
    ///
    /// # Errors
    ///
    /// Returns a Vortex error if the lane is unbound, any position is out of
    /// bounds, or decoding fails.
    pub fn probe_positions_into(
        &mut self,
        positions: &[usize],
        out: &mut Vec<vortex::scalar::Scalar>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> VortexResult<()> {
        use vortex::scalar::Scalar;

        let (array, len, out_dtype) = {
            let bound = self
                .array
                .as_ref()
                .ok_or_else(|| vortex::error::vortex_err!("prepared decode lane is not bound"))?;
            let dtype = if self.parent_validity.is_some() {
                bound.dtype().as_nullable()
            } else {
                bound.dtype().clone()
            };
            (bound.clone(), bound.len(), dtype)
        };
        for &pos in positions {
            if pos >= len {
                return Err(vortex::error::vortex_err!(
                    "row position {pos} out of bounds for lane length {len}"
                ));
            }
        }
        out.clear();
        if positions.is_empty() {
            return Ok(());
        }
        out.reserve(positions.len().saturating_sub(out.capacity()));

        self.update_adaptive_granules(positions, len, ctx)?;

        let has_parent = self.parent_validity.is_some();
        let mut probe: Option<vortex::array::RepeatedArrayProbe> = None;
        for &pos in positions {
            let g_idx = pos / ADAPTIVE_GRANULE_ROWS;
            let local = pos % ADAPTIVE_GRANULE_ROWS;
            if let Some(whole) = self.granules[g_idx].whole_decoded.as_ref() {
                out.push(whole.execute_scalar(local, ctx)?);
                continue;
            }
            if let Some(parent) = self.parent_validity.as_ref()
                && !parent.value(pos)
            {
                out.push(Scalar::null(out_dtype.clone()));
                continue;
            }
            let scalar = probe
                .get_or_insert_with(|| vortex::array::RepeatedArrayProbe::new(array.clone()))
                .execute_scalar(pos, ctx)?;
            if has_parent && !scalar.dtype().is_nullable() {
                out.push(scalar.into_nullable());
            } else {
                out.push(scalar);
            }
        }
        Ok(())
    }

    /// Returns a point-in-time adaptive execution report across all granules on
    /// the currently bound column.
    #[must_use]
    pub fn adaptive_report(&self) -> AdaptiveLaneReport {
        let total_rows = self.array.as_ref().map_or(0, vortex::array::ArrayRef::len);
        let mut whole_granules_decoded = 0_usize;
        let mut total_whole_decode_ops = 0_usize;
        let mut total_whole_reuse_ops = 0_usize;
        let mut total_gather_calls = 0_usize;
        let mut decoded_coverage_rows = 0_usize;
        for g in &self.granules {
            if g.mode == AdaptiveGranuleMode::WholeGranule {
                whole_granules_decoded = whole_granules_decoded.saturating_add(1);
            }
            total_whole_decode_ops = total_whole_decode_ops.saturating_add(g.whole_decode_count);
            total_whole_reuse_ops = total_whole_reuse_ops.saturating_add(g.whole_reuse_count);
            total_gather_calls = total_gather_calls.saturating_add(g.gather_calls);
            if let Some(whole) = g.whole_decoded.as_ref() {
                decoded_coverage_rows = decoded_coverage_rows.saturating_add(whole.len());
            }
        }
        AdaptiveLaneReport {
            total_rows,
            granule_count: self.granules.len(),
            transitions_to_whole: self.transitions_to_whole,
            whole_granules_decoded,
            total_whole_decode_ops,
            total_whole_reuse_ops,
            total_gather_calls,
            decoded_coverage_rows,
        }
    }

    /// Returns the adaptive snapshot for granule `granule_idx`, or `None` if
    /// out of bounds or unbound.
    #[must_use]
    pub fn granule_snapshot(&self, granule_idx: usize) -> Option<AdaptiveGranuleSnapshot> {
        let total_rows = self.array.as_ref()?.len();
        let granule = self.granules.get(granule_idx)?;
        let start = granule_idx.saturating_mul(ADAPTIVE_GRANULE_ROWS);
        let end = start.saturating_add(ADAPTIVE_GRANULE_ROWS).min(total_rows);
        Some(granule.snapshot(granule_idx, end.saturating_sub(start)))
    }

    /// Returns the exact decoded bytes currently retained inside materialized
    /// whole-granule buffers on this lane.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.granules
            .iter()
            .filter_map(|g| g.whole_decoded.as_ref())
            .map(|arr| usize::try_from(arr.nbytes()).unwrap_or(usize::MAX))
            .fold(0_usize, usize::saturating_add)
    }

    /// Returns the cumulative number of lane bindings/rebinds performed.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn rebind_count(&self) -> usize {
        self.rebind_count
    }

    /// Returns the cumulative number of windows decoded through this lane.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn windows_decoded(&self) -> usize {
        self.windows_decoded
    }

    /// Releases any retained probe state, populated whole-granule buffers, and
    /// parent validity masks immediately.
    pub fn clear(&mut self) {
        self.file_identity = None;
        self.dict_slice = None;
        self.physical_dtype = None;
        self.child_validity_shape = None;
        self.parent_validity_shape = None;
        self.parent_validity = None;
        self.array = None;
        self.granules = Vec::new();
        self.call_epoch = 0;
        self.transitions_to_whole = 0;
    }
}

/// Typed error returned by [`CrossPartPositionalGatherer`].
#[derive(Debug, thiserror::Error)]
pub enum PositionalGatherError {
    /// One or more requested global row positions exceed the total rows across
    /// all bound parts.
    #[error(
        "global row position {position} at request index {request_index} is out of bounds for total rows {total_rows}"
    )]
    PositionOutOfBounds {
        /// Zero-based index inside the caller's request slice.
        request_index: usize,
        /// Invalid global row position.
        position: u64,
        /// Total rows across all bound parts.
        total_rows: u64,
    },
    /// Bound part columns have incompatible physical dtypes or invalid parent
    /// validity lengths.
    #[error("incompatible parts for cross-part positional gather: {detail}")]
    IncompatibleParts {
        /// Human-readable reason.
        detail: String,
    },
    /// Underlying Vortex error while decoding a touched granule.
    #[error("vortex decode error during cross-part positional gather: {0}")]
    Decode(#[from] vortex::error::VortexError),
}

/// One encoded part column (with optional parent validity mask) participating
/// in [`CrossPartPositionalGatherer`].
#[derive(Clone)]
pub struct GatherPartColumn {
    /// Encoded Vortex column array for this part.
    array: vortex::array::ArrayRef,
    /// Optional parent validity mask intersected onto decoded granules.
    parent_validity: Option<vortex::mask::Mask>,
    /// Logical granule row width partitioning this part.
    granule_rows: usize,
}

impl GatherPartColumn {
    /// Creates a [`GatherPartColumn`] using the default [`ADAPTIVE_GRANULE_ROWS`]
    /// (`8,192`-row) granule partitioning.
    #[must_use]
    pub fn new(
        array: vortex::array::ArrayRef,
        parent_validity: Option<vortex::mask::Mask>,
    ) -> Self {
        Self {
            array,
            parent_validity,
            granule_rows: ADAPTIVE_GRANULE_ROWS,
        }
    }

    /// Overrides the logical granule width in rows (clamped to `>= 1`).
    #[cfg(test)]
    #[must_use]
    pub fn with_granule_rows(mut self, granule_rows: usize) -> Self {
        self.granule_rows = granule_rows.max(1);
        self
    }
}

/// Resolved routing entry inside [`CrossPartPositionalGatherer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResolvedGatherEntry {
    /// Index of the owning part.
    part_idx: usize,
    /// Zero-based local granule index within `parts[part_idx]`.
    local_granule: usize,
    /// Local row offset within the decoded granule (`0..granule_len`).
    granule_offset: usize,
    /// Original request index for scatter-back in exact caller order.
    output_index: usize,
}

/// Touched-granule telemetry returned by [`CrossPartPositionalGatherer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossPartGatherStats {
    /// Exact count of distinct `(part, local_granule)` granules decoded once.
    pub granules_decoded: usize,
    /// Per-part count of distinct granules decoded (`len == parts.len()`).
    pub granules_decoded_per_part: Vec<usize>,
}

/// Full result returned by [`CrossPartPositionalGatherer::gather_positions`].
#[cfg(test)]
#[derive(Debug)]
pub struct CrossPartGatherResult {
    /// Gathered values in exact caller request order preserving duplicates and
    /// child-plus-parent validity.
    pub values: Vec<vortex::scalar::Scalar>,
    /// Exact count of distinct `(part, local_granule)` granules decoded once.
    pub granules_decoded: usize,
    /// Per-part count of distinct granules decoded (`len == parts.len()`).
    pub granules_decoded_per_part: Vec<usize>,
}

/// Reusable cross-part positional gatherer that validates every global row
/// position upfront before decoding, resolves `(part, local_granule, offset,
/// output_index)`, groups requests by `(part, local_granule)` in reusable
/// scratch, decodes each touched granule strictly once, and scatters values and
/// validity back to exact caller request order preserving duplicates.
#[derive(Default)]
pub struct CrossPartPositionalGatherer {
    /// Cumulative ending global row offsets per part for `O(log P)` resolution.
    part_end_offsets: Vec<u64>,
    /// Reusable grouped routing scratch sorted by `(part_idx, local_granule)`.
    resolved: Vec<ResolvedGatherEntry>,
    /// Reusable per-part touched-granule counters.
    per_part_granules: Vec<usize>,
}

impl CrossPartPositionalGatherer {
    /// Creates an empty [`CrossPartPositionalGatherer`] with zero upfront
    /// heap allocation.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            part_end_offsets: Vec::new(),
            resolved: Vec::new(),
            per_part_granules: Vec::new(),
        }
    }

    /// Validates `parts` and `global_positions`, resolves every global position
    /// to `(part_idx, local_granule, granule_offset, output_index)`, and groups
    /// `self.resolved` by `(part_idx, local_granule)` using reusable scratch.
    ///
    /// # Errors
    ///
    /// Returns [`PositionalGatherError::IncompatibleParts`] if part dtypes or
    /// parent-validity lengths disagree, or
    /// [`PositionalGatherError::PositionOutOfBounds`] if any global position
    /// exceeds total rows (strictly before any granule decode).
    fn prepare_and_resolve(
        &mut self,
        parts: &[GatherPartColumn],
        global_positions: &[u64],
    ) -> Result<(Option<vortex::dtype::DType>, bool), PositionalGatherError> {
        self.part_end_offsets.clear();
        self.resolved.clear();
        self.per_part_granules.clear();
        self.part_end_offsets.reserve_exact(parts.len());
        self.per_part_granules.reserve_exact(parts.len());
        self.per_part_granules.resize(parts.len(), 0);

        let mut total_rows = 0_u64;
        let mut base_dtype: Option<vortex::dtype::DType> = None;
        let mut any_nullable = false;
        for (idx, part) in parts.iter().enumerate() {
            if let Some(parent) = part.parent_validity.as_ref()
                && parent.len() != part.array.len()
            {
                return Err(PositionalGatherError::IncompatibleParts {
                    detail: format!(
                        "part {idx} parent validity len {} != array len {}",
                        parent.len(),
                        part.array.len()
                    ),
                });
            }
            let part_base = part.array.dtype().as_nonnullable();
            if let Some(expected) = base_dtype.as_ref() {
                if expected != &part_base {
                    return Err(PositionalGatherError::IncompatibleParts {
                        detail: format!("part {idx} dtype {part_base:?} != expected {expected:?}"),
                    });
                }
            } else {
                base_dtype = Some(part_base);
            }
            any_nullable |= part.array.dtype().is_nullable() || part.parent_validity.is_some();
            total_rows =
                total_rows.saturating_add(u64::try_from(part.array.len()).unwrap_or(u64::MAX));
            self.part_end_offsets.push(total_rows);
        }

        // Step 1: Validate every global position strictly before decoding.
        for (request_index, &position) in global_positions.iter().enumerate() {
            if position >= total_rows {
                return Err(PositionalGatherError::PositionOutOfBounds {
                    request_index,
                    position,
                    total_rows,
                });
            }
        }

        // Step 2: Resolve each global position into `(part, local_granule, offset, output_index)`.
        self.resolved.reserve_exact(global_positions.len());
        for (output_index, &position) in global_positions.iter().enumerate() {
            let part_idx = self
                .part_end_offsets
                .partition_point(|&end| end <= position);
            let part_start = if part_idx == 0 {
                0
            } else {
                self.part_end_offsets[part_idx - 1]
            };
            let local_row = usize::try_from(position.saturating_sub(part_start))
                .expect("validated local row offset fits in usize");
            let granule_rows = parts[part_idx].granule_rows;
            self.resolved.push(ResolvedGatherEntry {
                part_idx,
                local_granule: local_row / granule_rows,
                granule_offset: local_row % granule_rows,
                output_index,
            });
        }

        // Step 3: Group by `(part_idx, local_granule)` in place.
        self.resolved
            .sort_unstable_by_key(|e| (e.part_idx, e.local_granule, e.granule_offset));

        let out_dtype = base_dtype.map(|d| if any_nullable { d.as_nullable() } else { d });
        Ok((out_dtype, any_nullable))
    }

    /// Gathers `global_positions` across `parts` into reusable buffer `out`,
    /// decoding each touched `(part, local_granule)` strictly once and
    /// scattering values and validity back to exact caller request order.
    ///
    /// # Errors
    ///
    /// Returns [`PositionalGatherError::PositionOutOfBounds`] before decoding
    /// if any requested position is out of bounds,
    /// [`PositionalGatherError::IncompatibleParts`] if part dtypes disagree, or
    /// [`PositionalGatherError::Decode`] on underlying Vortex decode failure.
    pub fn gather_positions_into(
        &mut self,
        parts: &[GatherPartColumn],
        global_positions: &[u64],
        out: &mut Vec<vortex::scalar::Scalar>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> Result<CrossPartGatherStats, PositionalGatherError> {
        use vortex::scalar::Scalar;

        let (out_dtype_opt, any_nullable) = self.prepare_and_resolve(parts, global_positions)?;
        out.clear();
        if global_positions.is_empty() {
            return Ok(CrossPartGatherStats {
                granules_decoded: 0,
                granules_decoded_per_part: self.per_part_granules.clone(),
            });
        }
        let out_dtype = out_dtype_opt.ok_or_else(|| PositionalGatherError::IncompatibleParts {
            detail: "no part columns supplied".to_owned(),
        })?;
        let placeholder_dtype = out_dtype.as_nullable();
        out.resize_with(global_positions.len(), || {
            Scalar::null(placeholder_dtype.clone())
        });

        let mut granules_decoded = 0_usize;
        let mut cursor = 0_usize;
        while cursor < self.resolved.len() {
            let first = self.resolved[cursor];
            let mut run_end = cursor + 1;
            while run_end < self.resolved.len()
                && self.resolved[run_end].part_idx == first.part_idx
                && self.resolved[run_end].local_granule == first.local_granule
            {
                run_end += 1;
            }
            let part = &parts[first.part_idx];
            let g_start = first.local_granule.saturating_mul(part.granule_rows);
            let g_end = g_start
                .saturating_add(part.granule_rows)
                .min(part.array.len());
            let decoded_granule = decode_masked_slice(
                &part.array,
                g_start..g_end,
                part.parent_validity.as_ref(),
                false,
                ctx,
            )?;
            granules_decoded = granules_decoded.saturating_add(1);
            self.per_part_granules[first.part_idx] =
                self.per_part_granules[first.part_idx].saturating_add(1);

            for entry in &self.resolved[cursor..run_end] {
                let scalar = decoded_granule.execute_scalar(entry.granule_offset, ctx)?;
                out[entry.output_index] = if any_nullable && !scalar.dtype().is_nullable() {
                    scalar.into_nullable()
                } else {
                    scalar
                };
            }
            cursor = run_end;
        }

        Ok(CrossPartGatherStats {
            granules_decoded,
            granules_decoded_per_part: self.per_part_granules.clone(),
        })
    }

    /// Gathers `global_positions` across `parts`, decoding each touched granule
    /// strictly once and returning values in exact caller request order along
    /// with actual touched-granule counts.
    ///
    /// # Errors
    ///
    /// Same error conditions as [`Self::gather_positions_into`].
    #[cfg(test)]
    pub fn gather_positions(
        &mut self,
        parts: &[GatherPartColumn],
        global_positions: &[u64],
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> Result<CrossPartGatherResult, PositionalGatherError> {
        let mut values = Vec::with_capacity(global_positions.len());
        let stats = self.gather_positions_into(parts, global_positions, &mut values, ctx)?;
        Ok(CrossPartGatherResult {
            values,
            granules_decoded: stats.granules_decoded,
            granules_decoded_per_part: stats.granules_decoded_per_part,
        })
    }

    /// Gathers primitive `i64` values and validity bits across `parts` into
    /// reusable caller buffers (`out_values`, `out_valid`), decoding each
    /// touched granule strictly once with zero per-position `Scalar` boxing.
    ///
    /// # Errors
    ///
    /// Returns [`PositionalGatherError::PositionOutOfBounds`] before decoding
    /// if any requested position is out of bounds,
    /// [`PositionalGatherError::IncompatibleParts`] if part dtypes are not
    /// `Int64`, or [`PositionalGatherError::Decode`] on decode failure.
    pub fn gather_i64_positions_into(
        &mut self,
        parts: &[GatherPartColumn],
        global_positions: &[u64],
        out_values: &mut Vec<i64>,
        out_valid: &mut Vec<bool>,
        ctx: &mut vortex::array::ExecutionCtx,
    ) -> Result<CrossPartGatherStats, PositionalGatherError> {
        use vortex::array::arrays::PrimitiveArray;
        use vortex::dtype::{DType, PType};

        let (out_dtype_opt, _) = self.prepare_and_resolve(parts, global_positions)?;
        out_values.clear();
        out_valid.clear();
        if global_positions.is_empty() {
            return Ok(CrossPartGatherStats {
                granules_decoded: 0,
                granules_decoded_per_part: self.per_part_granules.clone(),
            });
        }
        if !matches!(
            out_dtype_opt.as_ref().map(DType::as_nonnullable),
            Some(DType::Primitive(PType::I64, _))
        ) {
            return Err(PositionalGatherError::IncompatibleParts {
                detail: format!("expected I64 part columns, got {out_dtype_opt:?}"),
            });
        }
        out_values.resize(global_positions.len(), 0);
        out_valid.resize(global_positions.len(), false);

        let mut granules_decoded = 0_usize;
        let mut cursor = 0_usize;
        while cursor < self.resolved.len() {
            let first = self.resolved[cursor];
            let mut run_end = cursor + 1;
            while run_end < self.resolved.len()
                && self.resolved[run_end].part_idx == first.part_idx
                && self.resolved[run_end].local_granule == first.local_granule
            {
                run_end += 1;
            }
            let part = &parts[first.part_idx];
            let g_start = first.local_granule.saturating_mul(part.granule_rows);
            let g_end = g_start
                .saturating_add(part.granule_rows)
                .min(part.array.len());
            let decoded_granule = decode_masked_slice(
                &part.array,
                g_start..g_end,
                part.parent_validity.as_ref(),
                false,
                ctx,
            )?;
            let prim = decoded_granule.execute::<PrimitiveArray>(ctx)?;
            let vals = prim.as_slice::<i64>();
            let mask = prim.validity()?.execute_mask(prim.len(), ctx)?;
            granules_decoded = granules_decoded.saturating_add(1);
            self.per_part_granules[first.part_idx] =
                self.per_part_granules[first.part_idx].saturating_add(1);

            for entry in &self.resolved[cursor..run_end] {
                let valid = mask.value(entry.granule_offset);
                out_valid[entry.output_index] = valid;
                if valid {
                    out_values[entry.output_index] = vals[entry.granule_offset];
                }
            }
            cursor = run_end;
        }

        Ok(CrossPartGatherStats {
            granules_decoded,
            granules_decoded_per_part: self.per_part_granules.clone(),
        })
    }

    /// Returns a checked byte upper bound for internal resolution scratch
    /// (`part_end_offsets`, `resolved`, `per_part_granules`, and the returned
    /// per-part counter snapshot) covering `num_parts` parts and
    /// `num_positions` requested global positions, or `None` on overflow.
    #[must_use]
    pub const fn checked_estimate_scratch_bytes(
        num_parts: usize,
        num_positions: usize,
    ) -> Option<usize> {
        let Some(first_part_bytes) =
            std::mem::size_of::<u64>().checked_add(std::mem::size_of::<usize>())
        else {
            return None;
        };
        let Some(per_part_bytes) = first_part_bytes.checked_add(std::mem::size_of::<usize>())
        else {
            return None;
        };
        let Some(parts_total) = num_parts.checked_mul(per_part_bytes) else {
            return None;
        };
        let Some(resolved_total) =
            num_positions.checked_mul(std::mem::size_of::<ResolvedGatherEntry>())
        else {
            return None;
        };
        parts_total.checked_add(resolved_total)
    }

    /// Releases all retained scratch buffer capacity immediately.
    pub fn clear(&mut self) {
        self.part_end_offsets = Vec::new();
        self.resolved = Vec::new();
        self.per_part_granules = Vec::new();
    }
}

#[cfg(test)]
mod p0_p1_governance_tests {
    use super::*;
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::io::runtime::BlockingRuntime as _;
    use vortex::layout::layouts::flat::{intpre::IntPreView, zstd_wrap_segment_with_intpre};

    #[test]
    fn narrow_intpre_unwrap_governs_actual_scratch_refusal_cancel_and_settlement() {
        let block_len = 8_192_usize;
        let raw: Vec<u8> = (0..block_len)
            .map(|i| u8::try_from((i / 16) % 251).expect("u8"))
            .collect();
        let (wrapped, unc_len) = zstd_wrap_segment_with_intpre(
            &[ByteBuffer::copy_from(&raw)],
            &[block_len],
            1,
            IntPreView::Words(1),
            None,
        )
        .expect("wrap")
        .expect("narrow RLE wraps as WZB2");
        assert_eq!(&wrapped.as_slice()[..4], b"WZB2");

        // Tight 40 KiB pool fits raw output (8 KiB) + old 3x bound (28 KiB),
        // but MUST refuse narrow width-1 decode scratch (vals alone = 64 KiB).
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(40 * 1024));
        let tight_attempt = VortexAttemptContext::new();
        tight_attempt.bind(Some(CancellationToken::new()), Some(Arc::clone(&tight_pool)));
        let id = SegmentIdentity {
            tenant_id: DataTenantId::new_v7(),
            object: ObjectIdentity::from_bytes([7_u8; 32]),
            segment_id: 0,
        };
        assert!(
            build_unwrapped_segment(
                &wrapped,
                unc_len,
                ([7_u8; 32], 0),
                id,
                &tight_attempt,
                &CancellationToken::new()
            )
            .is_err()
        );
        assert_eq!(tight_pool.reserved(), 0);
        assert!(
            unwrap_identityless_segment_governed(
                wrapped.clone(),
                unc_len,
                block_len,
                &tight_attempt
            )
            .is_err()
        );
        assert_eq!(tight_pool.reserved(), 0);

        // Pre-cancelled token aborts cleanly and settles to 0.
        let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let cancel_attempt = VortexAttemptContext::new();
        cancel_attempt.bind(Some(cancelled.clone()), Some(Arc::clone(&ok_pool)));
        assert!(
            build_unwrapped_segment(
                &wrapped,
                unc_len,
                ([7_u8; 32], 0),
                id,
                &cancel_attempt,
                &cancelled
            )
            .is_err()
        );
        assert_eq!(ok_pool.reserved(), 0);

        // Sufficient pool succeeds and settles scratch reservation back to 0.
        let ok_attempt = VortexAttemptContext::new();
        ok_attempt.bind(Some(CancellationToken::new()), Some(Arc::clone(&ok_pool)));
        let unwrapped = build_unwrapped_segment(
            &wrapped,
            unc_len,
            ([7_u8; 32], 0),
            id,
            &ok_attempt,
            &CancellationToken::new(),
        )
        .expect("sufficient pool unwraps narrow WZB2");
        assert_eq!(unwrapped.bytes.as_slice(), raw.as_slice());
        assert_eq!(ok_pool.reserved(), 0);
    }

    fn write_int64_vortex_fixture(
        schema: &Arc<Schema>,
        tenant: DataTenantId,
        path: &str,
        start: i64,
    ) -> Vec<u8> {
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![Arc::new(Int64Array::from_iter_values(start..start + 4_096))],
        )
        .expect("batch");
        let mut writer =
            bifrost_storage::vortex::BifrostVortexWriter::try_new(Vec::new(), schema, path, &[])
                .expect("writer");
        writer.write(&batch).expect("write");
        writer.finish(tenant, None).expect("finish").2
    }

    #[tokio::test]
    async fn cache_only_and_metadata_only_segments_preserve_exact_stats_without_remote_io() {
        let meta_err = MetadataOnlySegments
            .request(SegmentId::from(0_u32))
            .await
            .expect_err("metadata-only rejects segment reads");
        assert!(bifrost_storage::vortex::evidence::is_optional_segment_unavailable(&meta_err));

        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
        let bytes_a = write_int64_vortex_fixture(&schema, tenant, "p0/a.vortex", 0);
        let bytes_b = write_int64_vortex_fixture(&schema, tenant, "p0/b.vortex", 2_048);
        let cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
        let rt = vortex::io::runtime::current::CurrentThreadRuntime::new();
        let session = bifrost_storage::vortex::bifrost_session(rt.handle());
        let open_cache_only = |path: &str, bytes: &[u8]| {
            let mem = session
                .open_options()
                .include_metadata()
                .open_buffer(ByteBuffer::copy_from(bytes))
                .expect("open mem");
            let object = ObjectIdentity::from_path(path, None);
            let source: Arc<dyn SegmentSource> = Arc::new(CacheOnlySegments {
                cache: None,
                immutable_file_cache: Some(Arc::clone(&cache)),
                tenant: Some(tenant),
                object,
                path: Arc::from(path),
            });
            let file = mem.clone().with_segment_source(source);
            (mem, file, object)
        };
        let (mem_a, file_a, obj_a) = open_cache_only("p0/a.vortex", &bytes_a);
        let (mem_b, file_b, obj_b) = open_cache_only("p0/b.vortex", &bytes_b);

        // Cold cache miss degrades cleanly preserving exact footer stats.
        let (cold_stats, _) =
            bifrost_storage::vortex::evidence::exact_vortex_statistics_and_top_q16_from_files_async(
                &schema,
                &[(&file_a, &schema), (&file_b, &schema)],
            )
            .await
            .expect("cold cache-only miss degrades cleanly")
            .expect("exact footer stats preserved");
        assert_eq!(
            cold_stats.num_rows,
            datafusion::common::stats::Precision::Exact(8_192)
        );
        assert_eq!(
            cold_stats.column_statistics[0].min_value,
            datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(
                Some(0)
            ))
        );
        assert_eq!(
            cold_stats.column_statistics[0].max_value,
            datafusion::common::stats::Precision::Exact(datafusion::scalar::ScalarValue::Int64(
                Some(6_143)
            ))
        );
        let datafusion::common::stats::Precision::Inexact(cold_ndv) =
            cold_stats.column_statistics[0].distinct_count
        else {
            panic!("cold cache-only miss must preserve fallback WCD2 distinct_count");
        };
        assert_eq!(
            cold_ndv, 8_192,
            "fallback cold WCD2 merge NDV must equal exact WCD2 sum (8,192)"
        );

        // Warm cache hit unions exact HLL-10 registers (~6,144 distinct).
        for (mem, object) in [(&mem_a, obj_a), (&mem_b, obj_b)] {
            let ndv = bifrost_storage::vortex::ndv::find_column_ndv_data(mem.footer(), "k")
                .expect("ndv layout");
            let raw = mem
                .segment_source()
                .request(ndv.segment())
                .await
                .expect("read hll")
                .to_host_sync();
            let raw_len = raw.len();
            let key = UnwrappedSegmentKey {
                tenant_id: tenant,
                object,
                segment_id: *ndv.segment(),
            };
            cache
                .get_or_insert_unwrapped_segment::<std::convert::Infallible>(key, raw_len, || {
                    Ok(UnwrappedSegment { bytes: raw })
                })
                .expect("insert hll");
        }
        let (warm_stats, _) =
            bifrost_storage::vortex::evidence::exact_vortex_statistics_and_top_q16_from_files_async(
                &schema,
                &[(&file_a, &schema), (&file_b, &schema)],
            )
            .await
            .expect("warm cache-only hits HLL")
            .expect("exact footer stats preserved");
        let datafusion::common::stats::Precision::Inexact(warm_ndv) =
            warm_stats.column_statistics[0].distinct_count
        else {
            panic!("expected inexact distinct count");
        };
        assert!((5_000..=7_300).contains(&warm_ndv), "warm_ndv={warm_ndv}");
    }
}
