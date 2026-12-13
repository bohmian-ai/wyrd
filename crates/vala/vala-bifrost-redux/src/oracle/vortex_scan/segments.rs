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

/// Decodes `host` through Zstd-3 and tags the resulting post-wrapper buffer
/// with `identity` and `origin_pair` for Layer-1 [`ImmutableFileCache`] storage.
///
/// # Errors
///
/// Propagates any Zstd decompression error from `zstd_unwrap_segment`.
fn build_unwrapped_segment(
    host: &ByteBuffer,
    uncompressed_len: u64,
    origin_pair: ([u8; 32], u64),
    identity: SegmentIdentity,
) -> VortexResult<UnwrappedSegment> {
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

/// Converts a Layer-1 [`CacheAdmissionOutcome`] into a [`BufferHandle`],
/// pinning cache reservations for admitted segments, or admitting execution
/// memory **before** calling `build_refused` when namespace admission was
/// refused.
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
    attempt: &VortexAttemptContext,
    build_refused: impl FnOnce() -> VortexResult<UnwrappedSegment>,
) -> VortexResult<BufferHandle> {
    match outcome {
        CacheAdmissionOutcome::Cached(entry) => {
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
/// with single-flight coalescing and attempt cancellation propagation, and
/// falls back cleanly to query-governed uncached unwrap on namespace refusal.
struct ImmutableSegmentUnwrapCache {
    /// Unified tenant-isolated Layer-1 cache.
    immutable_file_cache: Arc<ImmutableFileCache>,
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
        let cancel = self.attempt.cancellation_token();
        let outcome = match self
            .immutable_file_cache
            .try_get_or_insert_unwrapped_segment_cancellable(key, estimated, &cancel, || {
                build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity)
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
        finish_unwrapped_admission(
            outcome,
            target_len,
            identity,
            origin_pair,
            &self.attempt,
            || build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity),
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
                return vortex::layout::layouts::flat::zstd_unwrap_segment(
                    BufferHandle::new_host(host),
                    uncompressed_len,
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
                        build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity)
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
            finish_unwrapped_admission(
                outcome,
                target_len,
                identity,
                origin_pair,
                &self.attempt,
                || build_unwrapped_segment(&host, uncompressed_len, origin_pair, identity),
            )
        })
    }
}

/// Extracts canonical [`SegmentIdentity`] from any host buffer owned by
/// `array` before eager `VarBinViewArray` canonicalization drops provenance.
fn extract_segment_identity_from_array(array: &vortex::array::ArrayRef) -> Option<SegmentIdentity> {
    let mut stack = vec![array.clone()];
    let mut visited = 0_usize;
    while let Some(node) = stack.pop() {
        visited += 1;
        if visited > 128 {
            return None;
        }
        for handle in node.buffer_handles() {
            if let Some(host) = handle.as_host_opt()
                && !host.is_empty()
                && let Some((identity, _)) = buffer_segment_identity(host)
            {
                return Some(identity);
            }
        }
        for child in node.slots().iter().flatten() {
            stack.push(child.clone());
        }
    }
    None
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
                        ),
                        None => SegmentExternalOwner::from_bytes(bytes, storage_origin),
                    };
                    ByteBuffer::from_external_owner(owner, align)
                } else {
                    let raw = ByteBuffer::from(bytes).aligned(align);
                    match self.tenant {
                        Some(tenant_id) => SegmentExternalOwner::tag_buffer(
                            raw,
                            SegmentIdentity {
                                tenant_id,
                                object: self.object,
                                segment_id: *id,
                            },
                            path_hash_of(self.path.as_ref()),
                        ),
                        None => raw,
                    }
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
        if self.cache_writes
            && let Some(cache) = &self.cache
        {
            cache.put_segment_buffer_arc(&self.path, *id, buffer);
        }
        Ok(())
    }

    fn tag_segment(&self, id: SegmentId, buffer: ByteBuffer) -> ByteBuffer {
        let Some(tenant_id) = self.tenant else {
            return buffer;
        };
        SegmentExternalOwner::tag_buffer(
            buffer,
            SegmentIdentity {
                tenant_id,
                object: self.object,
                segment_id: *id,
            },
            path_hash_of(self.path.as_ref()),
        )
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
            Some((bytes, alignment)) => {
                let raw = ByteBuffer::from(bytes).aligned(Alignment::new(alignment));
                let tagged = match self.tenant {
                    Some(tenant_id) => SegmentExternalOwner::tag_buffer(
                        raw,
                        SegmentIdentity {
                            tenant_id,
                            object: self.object,
                            segment_id: *id,
                        },
                        path_hash_of(self.path.as_ref()),
                    ),
                    None => raw,
                };
                Ok(BufferHandle::new_host(tagged))
            }
            None => Err(vortex::error::vortex_err!(
                "segment {} not cached in RangeCache",
                *id
            )),
        };
        std::future::ready(result).boxed()
    }
}
