/// Object-store access for the optional metadata of one tenant's validated
/// file: the store it lives in and the node caches that own what is read.
pub struct FieldMetadataAccess<'a> {
    /// Store holding the file.
    pub store: &'a Arc<dyn ObjectStore>,
    /// Node byte cache that owns every acquired segment.
    pub ranges: &'a Arc<RangeCache>,
    /// Unified cache coalescing the reads and charging them while in flight.
    pub file_cache: &'a Arc<ImmutableFileCache>,
    /// Tenant the file was proved for.
    pub tenant: DataTenantId,
}

/// Indexes `footer`'s optional metadata segments by segment ID, as the
/// top-level field and kind each one describes, without reading any of them.
///
/// Segments absent from the index hold row payload.
fn field_metadata_segments(
    footer: &vortex::file::Footer,
) -> HashMap<u32, (u32, MetadataKind)> {
    use bifrost_storage::vortex::bloom::{WyrdAutoBloom, WyrdBloom};
    use bifrost_storage::vortex::ndv::WyrdNdv;

    let mut index = HashMap::new();
    let mut pending: Vec<(u32, vortex::layout::LayoutRef, bool)> = Vec::new();
    let fields = footer
        .dtype()
        .as_struct_fields_opt()
        .map_or(1, vortex::array::dtype::StructFields::nfields);
    for field in 0..fields {
        if let (Some(layout), Ok(id)) = (column_layout(footer, field), u32::try_from(field)) {
            pending.push((id, layout, false));
        }
    }
    while let Some((field, layout, in_zones)) = pending.pop() {
        let kind = if in_zones {
            Some(MetadataKind::Zones)
        } else if layout.is::<WyrdBloom>() || layout.is::<WyrdAutoBloom>() {
            Some(MetadataKind::Bloom)
        } else if layout.is::<WyrdNdv>() {
            Some(MetadataKind::Ndv)
        } else {
            None
        };
        if let Some(kind) = kind {
            for segment in layout.segment_ids() {
                index.insert(*segment, (field, kind));
            }
        }
        for slot in 0..layout.nslots() {
            if let Ok(Some(child)) = layout.slot(slot) {
                let child_in_zones = in_zones || (layout.is::<ZonedLayoutTag>() && slot == 1);
                pending.push((field, child, child_in_zones));
            }
        }
    }
    index
}

/// Bytes an open reads from the end of a file before it knows the layout.
///
/// Covers the postscript of a Bifrost file, whose size does not depend on the
/// file's width, and stays inside the seal, schema, layout and statistics that
/// follow the last data segment of even the narrowest sealed file. The open
/// then reads the rest of those at their exact range.
const FOOTER_TAIL_BYTES: usize = 1_024;

/// Bounds what opening and scanning a file through `options` may read: the open
/// reads the footer and seal alone, and a segment holding optional metadata is
/// read only when requested, at its exact range.
fn bound_optional_reads(options: vortex::file::VortexOpenOptions) -> vortex::file::VortexOpenOptions {
    options
        .with_initial_read_size(FOOTER_TAIL_BYTES)
        .with_isolated_segments(|footer| {
            field_metadata_segments(footer)
                .into_keys()
                .map(SegmentId::from)
                .collect()
        })
}

/// State shared by every request made through one [`FieldMetadataSegments`].
struct FieldMetadataReads {
    /// Cache lookup tried before any read.
    resident: CacheOnlySegments,
    /// Tags and admits acquired segments exactly as the scan's segment cache
    /// does, so execution finds them there.
    admit: CachedSegments,
    /// Exact-range reads that bypass the scan's range coalescing.
    reads: StaleMarkingReads,
    /// Coalesces concurrent misses and charges bytes before they are read.
    file_cache: Arc<ImmutableFileCache>,
    /// Tenant scoping every flight.
    tenant: DataTenantId,
    /// Validated footer locating and classifying the segments.
    footer: vortex::file::Footer,
    /// Segment classification, built on the first miss.
    segments: OnceLock<HashMap<u32, (u32, MetadataKind)>>,
    /// Answers a missing Bloom segment with an empty payload, which its reader
    /// treats as no filter, so zones are evaluated before any Bloom is read.
    defer_blooms: bool,
    /// The file's own source, answering for payload alone.
    payload: Arc<dyn SegmentSource>,
    /// Set once metadata a caller asked for could not be acquired.
    incomplete: std::sync::atomic::AtomicBool,
}

impl FieldMetadataReads {
    /// Reads segment `id` at its exact byte range and admits it to the node's
    /// byte cache.
    ///
    /// # Errors
    ///
    /// Returns the read error, or a Vortex error when the footer does not
    /// locate the segment.
    async fn read(&self, id: SegmentId) -> VortexResult<ByteBuffer> {
        let spec = *usize::try_from(*id)
            .ok()
            .and_then(|index| self.footer.segment_map().get(index))
            .ok_or_else(|| vortex::error::vortex_err!("segment {} is not in the footer", *id))?;
        let read = self
            .reads
            .read_at(
                spec.offset,
                usize::try_from(spec.length).map_err(vortex::error::VortexError::external)?,
                spec.alignment,
            )
            .await?;
        let tagged = self.admit.tag_segment(id, read.into_host().await);
        self.admit.put(id, tagged.clone()).await?;
        Ok(tagged)
    }

    /// Serves segment `id` from the node caches, acquiring it when it is
    /// optional metadata and leaving payload to the file's own source.
    ///
    /// Metadata is only ever read under admission by the leader of its flight.
    /// When that is refused or fails, the request fails too: no other source
    /// reads the segment instead.
    ///
    /// # Errors
    ///
    /// Returns the payload source's error for payload, and
    /// [`OptionalSegmentUnavailable`] for metadata that was refused or could
    /// not be read, which consumers treat as unknown evidence.
    ///
    /// [`OptionalSegmentUnavailable`]: bifrost_storage::vortex::evidence::OptionalSegmentUnavailable
    async fn serve(&self, id: SegmentId) -> VortexResult<BufferHandle> {
        // `CacheOnlySegments` answers without waiting.
        let resident = || {
            let hit = self.resident.request(id).now_or_never()?.ok()?;
            hit.as_host_opt().cloned()
        };
        if let Some(hit) = resident() {
            return Ok(BufferHandle::new_host(hit));
        }
        let kind = self
            .segments
            .get_or_init(|| field_metadata_segments(&self.footer))
            .get(&*id)
            .copied();
        let Some((field, kind)) = kind else {
            return self.payload.request(id).await;
        };
        if self.defer_blooms && kind == MetadataKind::Bloom {
            return Ok(BufferHandle::new_host(ByteBuffer::empty()));
        }
        let key = FieldMetadataKey {
            tenant_id: self.tenant,
            object: self.resident.object,
            field,
            kind,
            segment: *id,
        };
        let bytes = usize::try_from(*id)
            .ok()
            .and_then(|index| self.footer.segment_map().get(index))
            .and_then(|spec| usize::try_from(spec.length).ok())
            .unwrap_or(usize::MAX);
        match self
            .file_cache
            .read_field_metadata(key, bytes, resident, || self.read(id))
            .await
        {
            Ok(Some(acquired)) => return Ok(BufferHandle::new_host(acquired)),
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%error, segment = *id, field, ?kind, "optional metadata read failed");
            }
        }
        self.incomplete
            .store(true, std::sync::atomic::Ordering::Release);
        Err(vortex::error::VortexError::external(
            bifrost_storage::vortex::evidence::OptionalSegmentUnavailable::not_acquired(*id),
        ))
    }
}

/// [`SegmentSource`] that acquires the optional metadata a consumer requests
/// and nothing beside it.
///
/// This is the only source that reads on behalf of a cache-only file, and only
/// asynchronous planning and execution boundaries construct it: sizing handles
/// kept across queries stay on [`CacheOnlySegments`]. A miss reads exactly the
/// requested segment, never a coalesced span, after reserving its bytes.
/// Concurrent misses share one read, and the bytes stay in [`RangeCache`] for
/// the scan that follows.
#[derive(Clone)]
struct FieldMetadataSegments(Arc<FieldMetadataReads>);

impl FieldMetadataSegments {
    /// Builds the source for the object generation `meta` names over its
    /// validated `footer`, keyed as the scan's own segments are.
    fn new(
        access: &FieldMetadataAccess<'_>,
        meta: &object_store::ObjectMeta,
        footer: &vortex::file::Footer,
        defer_blooms: bool,
        payload: Arc<dyn SegmentSource>,
        #[cfg(any(test, feature = "test-support"))] counters: Option<Arc<ScanLifecycleCounters>>,
    ) -> Self {
        let (object, path) = segment_cache_key_for_meta(meta);
        Self(Arc::new(FieldMetadataReads {
            resident: CacheOnlySegments {
                cache: Some(Arc::clone(access.ranges)),
                immutable_file_cache: Some(Arc::clone(access.file_cache)),
                tenant: Some(access.tenant),
                object,
                path: Arc::clone(&path),
            },
            admit: CachedSegments {
                cache: Some(Arc::clone(access.ranges)),
                immutable_file_cache: Some(Arc::clone(access.file_cache)),
                tenant: Some(access.tenant),
                object,
                path,
                cache_writes: true,
            },
            reads: StaleMarkingReads::for_store(
                Arc::clone(access.store),
                &meta.location,
                oracle_vortex_session().handle(),
                Some(Arc::clone(access.ranges)),
                true,
                #[cfg(any(test, feature = "test-support"))]
                counters,
            ),
            file_cache: Arc::clone(access.file_cache),
            tenant: access.tenant,
            footer: footer.clone(),
            segments: OnceLock::new(),
            defer_blooms,
            payload,
            incomplete: std::sync::atomic::AtomicBool::new(false),
        }))
    }
}

impl SegmentSource for FieldMetadataSegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        let reads = Arc::clone(&self.0);
        async move { reads.serve(id).await }.boxed()
    }

    fn cache_object_key(&self) -> Option<([u8; 16], [u8; 32])> {
        self.0.resident.cache_object_key()
    }
}

/// A validated file whose optional metadata is acquired as it is requested.
///
/// Built for one planning pass and dropped with it, so no store handle
/// outlives the query.
pub struct AcquiringVortexFile {
    /// The file reading through `segments`.
    file: VortexFile,
    /// Source recording whether an acquisition fell short.
    segments: FieldMetadataSegments,
}

impl AcquiringVortexFile {
    /// Binds `cached` to an acquiring source over `access`.
    #[must_use]
    pub fn new(access: &FieldMetadataAccess<'_>, cached: &CachedOpenedVortexFile) -> Self {
        Self::bind(access, cached, false)
    }

    /// Binds `cached` to a source over `access`, holding Bloom reads back when
    /// `defer_blooms` is set.
    fn bind(
        access: &FieldMetadataAccess<'_>,
        cached: &CachedOpenedVortexFile,
        defer_blooms: bool,
    ) -> Self {
        let segments = FieldMetadataSegments::new(
            access,
            cached.object_meta(),
            cached.file().footer(),
            defer_blooms,
            cached.file().segment_source(),
            #[cfg(any(test, feature = "test-support"))]
            None,
        );
        Self {
            file: cached
                .file()
                .clone()
                .with_segment_source(Arc::new(segments.clone())),
            segments,
        }
    }

    /// The file to evaluate.
    #[must_use]
    pub const fn file(&self) -> &VortexFile {
        &self.file
    }

    /// Whether any requested metadata was refused or could not be read, so
    /// what was derived from this file is weaker than its evidence allows.
    #[must_use]
    pub fn incomplete(&self) -> bool {
        self.segments
            .0
            .incomplete
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Builds the two views [`ScanSizer`] evaluates when `cached`'s predicate
/// evidence is not resident: zones alone first, then zones with Blooms.
///
/// [`ScanSizer`]: bifrost_storage::scan_sizing::ScanSizer
#[must_use]
pub fn cold_sizing_evidence(
    access: &FieldMetadataAccess<'_>,
    cached: &CachedOpenedVortexFile,
) -> bifrost_storage::scan_sizing::ColdSizingEvidence {
    bifrost_storage::scan_sizing::ColdSizingEvidence {
        zones: AcquiringVortexFile::bind(access, cached, true).file,
        zones_and_blooms: AcquiringVortexFile::bind(access, cached, false).file,
    }
}

/// Rebinds `opened` so the optional metadata of `file` is acquired segment by
/// segment and shared with other consumers, while payload keeps reading
/// through `opened`'s own source.
///
/// Reading metadata that cannot be acquired fails, so callers must fall back to
/// a scan that does not need it.
///
/// Returns `opened` unchanged when `session` carries no tenant caches.
pub(crate) fn acquire_session_metadata(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
    opened: VortexFile,
) -> VortexFile {
    let Some(lifecycle) = session.get_opt::<VortexScanLifecycleSession>() else {
        return opened;
    };
    let (Some(ranges), Some(file_cache)) = (&lifecycle.ranges, &lifecycle.immutable_file_cache)
    else {
        return opened;
    };
    let store = session
        .get_opt::<VortexStoreSession>()
        .map_or_else(|| Arc::clone(fallback_store), |var| Arc::clone(&var.0));
    let segments = FieldMetadataSegments::new(
        &FieldMetadataAccess {
            store: &store,
            ranges,
            file_cache,
            tenant: lifecycle.tenant,
        },
        &file.object_meta,
        opened.footer(),
        false,
        opened.segment_source(),
        #[cfg(any(test, feature = "test-support"))]
        Some(Arc::clone(&lifecycle.counters)),
    );
    opened.with_segment_source(Arc::new(segments))
}

/// Attaches the granule statistics of `file`'s top-level `field` to its
/// prepared facts `index`, reading that field's zone maps only.
///
/// Does nothing when the statistics are already resident or the cache refuses
/// the entry: refusal is decided before any read, and a failed read publishes
/// nothing. Consumers then keep the conservative behavior they have for
/// unknown granules.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` fires first.
pub(crate) async fn acquire_column_granules(
    session: &VortexSession,
    fallback_store: &Arc<dyn ObjectStore>,
    file: &PartitionedFile,
    (index, field): (&PreparedFileIndex, usize),
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let Some(column) = index.columns.get(field) else {
        return Ok(());
    };
    if column.granules.is_resident() {
        return Ok(());
    }
    let Some(lifecycle) = session.get_opt::<VortexScanLifecycleSession>() else {
        return Ok(());
    };
    let (Some(file_cache), Ok(field_id)) = (&lifecycle.immutable_file_cache, u32::try_from(field))
    else {
        return Ok(());
    };
    let key = PreparedColumnKey {
        tenant_id: lifecycle.tenant,
        object: segment_cache_key_for_meta(&file.object_meta).0,
        field: field_id,
    };
    let granules = usize::try_from(index.row_count.div_ceil(u64::from(index.granule_rows).max(1)))
        .unwrap_or(usize::MAX);
    let estimated = granules
        .saturating_mul(std::mem::size_of::<GranuleStats>())
        .saturating_add(std::mem::size_of::<PreparedColumnGranules>());
    let outcome = file_cache
        .try_get_or_insert_prepared_column_async(key, estimated, cancel, || async {
            let opened = open_session_vortex_file(session, fallback_store, file).await?;
            let opened = acquire_session_metadata(session, fallback_store, file, opened);
            build_column_granules(&opened, field, &oracle_vortex_session())
                .await
                .map_err(|error| DataFusionError::External(Box::new(error)))
        })
        .await;
    match outcome {
        Ok(CacheAdmissionOutcome::Cached(entry)) => column.granules.attach(entry),
        Ok(CacheAdmissionOutcome::Uncached(_) | CacheAdmissionOutcome::Refused) => {}
        Err(CacheAdmissionError::Build(error)) => {
            tracing::debug!(%error, field, "field granule statistics were not acquired");
        }
        Err(CacheAdmissionError::Cancelled) => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
    }
    Ok(())
}
