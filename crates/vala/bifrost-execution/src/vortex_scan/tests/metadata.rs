/// Builds a wide 24-column, 16,384-row sealed Vortex payload whose retained
/// footer and schema materially exceed the old flat estimate.
///
/// # Panics
///
/// Panics if row/column conversions overflow `i64` or batch construction fails.
fn build_wide_accounting_vortex_bytes() -> Bytes {
    const ROWS: usize = 16_384;
    const COLS: usize = 24;
    let fields: Vec<Field> = (0..COLS)
        .map(|c| {
            let mut f = Field::new(format!("wide_metric_column_{c:02}"), DataType::Int64, false);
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
    Bytes::from(write_sealed(
        &batch,
        &["wide_metric_column_00"],
        *FIXTURE_TENANT,
    ))
}

/// Constructs a local [`BifrostStorage`] backed by `root` and wired to
/// `oracle`'s metadata caches.
///
/// # Panics
///
/// Panics if policy resolution, local storage setup, or oracle cache wiring
/// fails.
fn build_oracle_local_storage(
    root: &std::path::Path,
    oracle: &crate::resources::OracleResources,
) -> Arc<BifrostStorage> {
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
    Arc::new(
        BifrostStorage::new(
            &wyrd_storage::BackendConfig::Local {
                root: root.to_path_buf(),
            },
            policy,
        )
        .expect("storage")
        .with_oracle_caches(&oracle.metadata())
        .expect("oracle caches"),
    )
}

/// Verifies that opening a sealed Vortex file when the oracle metadata ledger
/// lacks `expected_charge` succeeds uncached without admitting to
/// [`OpenedVortexFileCache`] and releases all bytes cleanly on drop.
///
/// # Panics
///
/// Panics if the over-budget open fails, admits an entry to the cache, or
/// leaks memory after clearing caches and dropping reservations.
async fn assert_over_budget_open_refuses_caching(
    storage: &BifrostStorage,
    oracle: &crate::resources::OracleResources,
    bytes: Bytes,
    expected_charge: usize,
    idle: usize,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let meta_cache = storage.metadata_cache().expect("metadata cache");
    let data_cache = storage.data_cache();
    let resources = storage.metadata_resources();
    let size = bytes.len() as u64;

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
        VortexSegmentCaches {
            ranges: data_cache,
            immutable_file_cache: storage.immutable_file_cache(),
        },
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
        dc.clear();
    }
    if let Some(files) = storage.immutable_file_cache() {
        files.clear();
    }
    assert_eq!(used(), before_refusal);
    drop(fill);
    assert_eq!(used(), idle);
}

/// Verifies that an execution-facing [`OpenedFileMetadataCache`] handle keeps
/// the ledger reservation alive across cache eviction and dropping `entry`,
/// releasing the full reservation only when the final owner drops.
///
/// # Panics
///
/// Panics if the execution metadata cache misses, does not expose
/// [`CachedVortexMetadata`], drops the reservation early, or leaks bytes.
fn assert_exec_meta_holds_charge_until_final_drop(
    meta_cache: &Arc<FileMetadataCache>,
    path: &Path,
    entry: Arc<CachedOpenedVortexFile>,
    oracle: &crate::resources::OracleResources,
    idle: usize,
    expected_charge: usize,
) {
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let exec_cache = OpenedFileMetadataCache {
        inner: Arc::clone(meta_cache),
        store: None,
        tenant: *FIXTURE_TENANT,
    };
    let exec_meta = exec_cache
        .get(path)
        .expect("execution metadata cache must hit OpenedVortexFileCache");
    assert!(
        exec_meta
            .file_metadata
            .as_any()
            .downcast_ref::<CachedVortexMetadata>()
            .is_some(),
        "ChargedOpenedFileMetadata must expose CachedVortexMetadata via as_any()"
    );

    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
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
async fn opened_vortex_file_cache_charges_retained_memory_refuses_and_releases_on_final_owner() {
    let bytes = build_wide_accounting_vortex_bytes();
    let size = bytes.len() as u64;

    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = crate::resources::OracleResources::for_test();
    let used = || {
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let storage = build_oracle_local_storage(dir.path(), &oracle);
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
        VortexSegmentCaches {
            ranges: data_cache,
            immutable_file_cache: storage.immutable_file_cache(),
        },
        resources,
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("open wide file");
    let reader = entry.sizing_reader().expect("ephemeral sizing reader");
    drop(reader);

    let expected_charge = estimate_opened_file_bytes(
        CachedVortexMetadata::new(entry.file()).memory_size(),
        entry.storage_schema(),
        entry.sizing_summary(),
        entry.dict_slice_coords(),
    );
    assert_eq!(entry.charged_bytes(), expected_charge);
    // The file's facts carry their own charge and live as long as the entry.
    let facts_charge = entry
        .prepared_index()
        .expect("opening publishes the file's facts")
        .retained_bytes();
    assert!(
        entry.charged_bytes() > 4_096 + entry.file().footer().segment_map().len() * 32,
        "wide file charge ({}) must exceed flat heuristic",
        entry.charged_bytes()
    );

    meta_cache.clear();
    if let Some(dc) = data_cache {
        dc.clear();
    }
    if let Some(files) = storage.immutable_file_cache() {
        files.clear();
    }
    assert_eq!(
        used(),
        idle + expected_charge + facts_charge,
        "OpenedVortexFileCache must hold its own ledger charge after FooterCache eviction"
    );

    assert_exec_meta_holds_charge_until_final_drop(
        meta_cache,
        &path,
        entry,
        &oracle,
        idle,
        expected_charge + facts_charge,
    );
    assert_over_budget_open_refuses_caching(&storage, &oracle, bytes, expected_charge, idle).await;
}

/// Builds a 1-lane physical `DataSourceExec` scan over `path` in `warehouse`
/// for `tenant` with the given `cache_writes` policy.
fn build_exec_reuse_scan_plan(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    path: &Path,
    size: u64,
    tenant: DataTenantId,
    cache_writes: bool,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;

    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        tenant,
        schema,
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
}

/// Clears `FileMetadataCache`, runs a warm scan with `cache_writes = false`,
/// and asserts it hits [`OpenedVortexFileCache`] with zero store IO and
/// non-zero per-query `bytes_scanned`.
///
/// # Panics
///
/// Panics if the warm scan fails, re-reads metadata or segments from the store,
/// misses [`OpenedVortexFileCache`], or reports zero `bytes_scanned`.
async fn assert_warm_exec_scan_reuses_opened_file_cache(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    path: &Path,
    size: u64,
    log: &ReadLog,
    ctx: &datafusion::prelude::SessionContext,
) {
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
    let plan2 = build_exec_reuse_scan_plan(warehouse, schema, path, size, *FIXTURE_TENANT, false);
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
    let batch = large_batch(2_000);
    let schema = batch.schema();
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

    let ctx = datafusion::prelude::SessionContext::new();
    // Scan 1 (cold): populates OpenedVortexFileCache and RangeCache.
    let plan1 = build_exec_reuse_scan_plan(&warehouse, &schema, &path, size, *FIXTURE_TENANT, true);
    let batches1 = datafusion::physical_plan::collect(Arc::clone(&plan1), ctx.task_ctx())
        .await
        .expect("scan 1");
    assert_eq!(
        batches1.iter().map(RecordBatch::num_rows).sum::<usize>(),
        2_000
    );

    assert_warm_exec_scan_reuses_opened_file_cache(&warehouse, &schema, &path, size, &log, &ctx)
        .await;

    // Clear RangeCache and run with cache_writes=false: segments must NOT
    // be admitted back into RangeCache while OpenedVortexFileCache still
    // serves the footer.
    let data_cache = warehouse.storage().data_cache().expect("data cache");
    data_cache.clear();
    let plan3 =
        build_exec_reuse_scan_plan(&warehouse, &schema, &path, size, *FIXTURE_TENANT, false);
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
    let plan_wrong =
        build_exec_reuse_scan_plan(&warehouse, &schema, &path, size, wrong_tenant, true);
    let err = datafusion::physical_plan::collect(plan_wrong, ctx.task_ctx())
        .await
        .expect_err("wrong tenant scan must fail");
    assert!(
        is_tenant_invariant_error(&err),
        "expected QueryTenantInvariant, got: {err}"
    );
}

/// The fused operators' opener refuses a file whose seal names another tenant
/// before any footer row count or statistic can answer a query, and opens the
/// scan tenant's own file.
///
/// # Panics
///
/// Panics if the foreign-tenant open succeeds or fails with anything other
/// than `QueryTenantInvariant`, or the owning tenant's open fails.
#[tokio::test]
async fn fused_opener_proves_the_scan_tenant_before_returning_a_footer() {
    let batch = large_batch(100_000);
    let schema = batch.schema();
    let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let size = bytes.len() as u64;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path = Path::from("tenant/fused_open.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, bytes.into())
        .await
        .expect("put vortex file");
    let file = PartitionedFile::new(path.to_string(), size);
    let open_as = |tenant| {
        let source = vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(&warehouse)),
            tenant,
            &schema,
            false,
            Some(1),
        );
        let file = file.clone();
        let store = Arc::clone(warehouse.storage().objects());
        async move {
            let vortex = (source.as_ref() as &dyn std::any::Any)
                .downcast_ref::<VortexSource>()
                .expect("Vortex source");
            open_session_vortex_file(vortex.vortex_session(), &store, &file).await
        }
    };

    let err = open_as(DataTenantId::new_v7())
        .await
        .map(|opened| opened.row_count())
        .expect_err("a foreign tenant's file must not open for a fused operator");
    assert!(
        is_tenant_invariant_error(&err),
        "expected QueryTenantInvariant, got: {err}"
    );
    let opened = open_as(*FIXTURE_TENANT)
        .await
        .expect("the owning tenant's file opens");
    assert_eq!(opened.row_count(), 100_000);
    let reads = log.ranges(size);
    assert!(
        size > 4 * FOOTER_WINDOW && reads.iter().all(|read| read.start >= size - FOOTER_WINDOW),
        "proving the tenant reads the footer and seal alone: {reads:?}"
    );
}

/// Builds the production `StaleMarkingReads` + `SegmentCacheSourceAdapter` +
/// `CachedSegments` stack over `store` and `cache` for a single aligned read
/// of `length` bytes at `path`.
fn build_cold_segment_zero_copy_adapter(
    store: Arc<dyn ObjectStore>,
    cache: Arc<RangeCache>,
    path: &Path,
    length: usize,
) -> Arc<dyn SegmentSource> {
    use vortex::layout::segments::SegmentCacheSourceAdapter;

    /// Minimal `SegmentSource` performing a single aligned read via `reads`.
    struct SingleReadSegmentSource {
        /// Underlying reader queried from offset `0` on every segment request.
        reads: Arc<dyn VortexReadAt>,
        /// Byte length requested by each aligned segment read.
        length: usize,
    }
    impl SegmentSource for SingleReadSegmentSource {
        fn request(&self, _id: SegmentId) -> SegmentFuture {
            self.reads.read_at(0, self.length, Alignment::new(64))
        }
    }

    let session = bifrost_session(laned_vortex_runtime());
    let reads: Arc<dyn VortexReadAt> = Arc::new(StaleMarkingReads::for_store(
        store,
        path,
        session.handle(),
        Some(Arc::clone(&cache)),
        true,
        None,
    ));

    Arc::new(SegmentCacheSourceAdapter::new(
        Arc::new(CachedSegments {
            cache: Some(cache),
            immutable_file_cache: None,
            tenant: None,
            object: ObjectIdentity::from_path(path.as_ref(), None),
            path: Arc::from(path.as_ref()),
            cache_writes: true,
        }),
        Arc::new(SingleReadSegmentSource { reads, length }),
    ))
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

    let adapter =
        build_cold_segment_zero_copy_adapter(store, Arc::clone(&cache), &path, payload.len());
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
    cache.clear();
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

/// Spawns one single-flight follower task waiting on `key` in `cache` with an
/// optional cancellation token, incrementing `builds` if it runs its fallback.
///
/// # Errors
///
/// The task resolves to [`CacheAdmissionError::Cancelled`] when `cancel` fires
/// while it waits.
fn spawn_prepared_index_follower(
    cache: Arc<ImmutableFileCache>,
    key: PreparedIndexKey,
    cancel: Option<tokio_util::sync::CancellationToken>,
    builds: Arc<std::sync::atomic::AtomicUsize>,
) -> tokio::task::JoinHandle<
    Result<CacheAdmissionOutcome<PreparedFileIndex>, CacheAdmissionError<()>>,
> {
    tokio::spawn(async move {
        cache
            .try_get_or_insert_prepared_index_async(key, 256, cancel.as_ref(), || async move {
                builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, ()>(PreparedFileIndex {
                    row_count: 999,
                    granule_rows: 8_192,
                    columns: Vec::new(),
                })
            })
            .await
    })
}

/// Asserts that one field's granules coalesce as a file's facts do, and that a
/// cancelled leader hands its flight to a follower without publishing what it
/// had built.
///
/// # Panics
///
/// Panics if the follower does not wait, or the leader publishes.
async fn assert_cancelled_field_leader_hands_off(
    file_cache: &Arc<ImmutableFileCache>,
    key: PreparedIndexKey,
) {
    let key = PreparedColumnKey {
        tenant_id: key.tenant_id,
        object: key.object,
        field: 0,
    };
    // Released at once: it only reports who leads and who waits.
    let flight = TestFlightPause::new();
    flight.release();
    file_cache.set_prepared_index_pause(Some(Arc::clone(&flight)));
    let cancel = tokio_util::sync::CancellationToken::new();
    let leader = tokio::spawn({
        let (cache, cancel) = (Arc::clone(file_cache), cancel.clone());
        async move {
            cache
                .try_get_or_insert_prepared_column_async(key, 256, Some(&cancel), || {
                    std::future::pending::<Result<PreparedColumnGranules, ()>>()
                })
                .await
        }
    });
    flight.wait_leader_entered().await;
    let follower = tokio::spawn({
        let cache = Arc::clone(file_cache);
        async move {
            cache
                .try_get_or_insert_prepared_column_async(key, 256, None, || async {
                    Ok::<_, ()>(PreparedColumnGranules(Vec::new()))
                })
                .await
        }
    });
    flight.wait_for_waiters(1).await;
    assert!(!follower.is_finished(), "the follower waits for the leader");
    cancel.cancel();
    assert!(matches!(
        leader.await.expect("leader joins"),
        Err(CacheAdmissionError::Cancelled)
    ));
    assert!(matches!(
        follower.await.expect("follower joins"),
        Ok(CacheAdmissionOutcome::Cached(_))
    ));
    file_cache.set_prepared_index_pause(None);
}

/// A follower cancelled after it joined the wait at
/// `try_get_or_insert_prepared_index_async` exits promptly with
/// `CacheAdmissionError::Cancelled` without starting uncached work, while the
/// held leader still delivers the cached result to an active sibling follower.
///
/// # Panics
///
/// Panics if the cancelled follower builds or outlives its cancellation, or
/// the sibling does not receive the leader's build.
#[tokio::test]
async fn cancelled_follower_exits_while_leader_serves_sibling_follower() {
    let oracle = crate::resources::OracleResources::for_test();
    let file_cache = Arc::new(ImmutableFileCache::new(4 << 20, Some(oracle.metadata())));
    let key = PreparedIndexKey {
        tenant_id: DataTenantId::new_v7(),
        object: ObjectIdentity::from_path("warehouse/follower-cancel.vortex", None),
    };
    let flight = TestFlightPause::new();
    file_cache.set_prepared_index_pause(Some(Arc::clone(&flight)));
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let leader = {
        let cache = Arc::clone(&file_cache);
        let builds = Arc::clone(&builds);
        tokio::spawn(async move {
            cache
                .try_get_or_insert_prepared_index_async(key, 256, None, || async move {
                    builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<_, ()>(PreparedFileIndex {
                        row_count: 100,
                        granule_rows: 8_192,
                        columns: Vec::new(),
                    })
                })
                .await
        })
    };
    flight.wait_leader_entered().await;

    // The follower to cancel has joined the wait before anything else happens.
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let cancelled_follower = spawn_prepared_index_follower(
        Arc::clone(&file_cache),
        key,
        Some(cancel_token.clone()),
        Arc::clone(&builds),
    );
    flight.wait_for_waiters(1).await;
    // An active sibling follower must receive the leader's result.
    let active_follower =
        spawn_prepared_index_follower(Arc::clone(&file_cache), key, None, Arc::clone(&builds));
    flight.wait_for_waiters(2).await;
    assert!(!cancelled_follower.is_finished() && !active_follower.is_finished());

    cancel_token.cancel();
    let cancelled_res = tokio::time::timeout(std::time::Duration::from_secs(2), cancelled_follower)
        .await
        .expect("cancelled follower must exit promptly while leader is held")
        .expect("task joined");
    assert!(
        matches!(cancelled_res, Err(CacheAdmissionError::Cancelled)),
        "expected Cancelled, got {cancelled_res:?}"
    );
    assert_eq!(
        builds.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the cancelled follower builds nothing while the leader is held"
    );

    // Release the leader; both leader and active follower must observe row_count == 100
    // and only 1 build must have executed.
    flight.release();
    let leader_res = leader.await.expect("leader joins").expect("leader ok");
    let active_res = active_follower
        .await
        .expect("follower joins")
        .expect("follower ok");
    for outcome in [leader_res, active_res] {
        let CacheAdmissionOutcome::Cached(entry) = outcome else {
            panic!("the led build must be cached, got {outcome:?}");
        };
        assert_eq!(entry.value().row_count, 100);
    }
    assert_eq!(
        builds.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "single-flight must run build exactly once"
    );

    assert_cancelled_field_leader_hands_off(&file_cache, key).await;
}

/// Builds an Arrow [`Field`] tagged with an Iceberg `PARQUET:field_id`.
fn field_with_id(name: &str, dt: DataType, nullable: bool, id: i32) -> Field {
    Field::new(name, dt, nullable).with_metadata(HashMap::from([(
        PARQUET_FIELD_ID.to_owned(),
        id.to_string(),
    )]))
}

/// Casts `batch` columns to match `storage` and converts it into a Vortex array.
///
/// # Panics
///
/// Panics if casting, `RecordBatch` construction, or Arrow-to-Vortex conversion
/// fails.
fn cast_batch_to_vortex(
    session: &VortexSession,
    batch: &RecordBatch,
    storage: &SchemaRef,
) -> vortex::array::ArrayRef {
    let cols = batch
        .columns()
        .iter()
        .zip(storage.fields())
        .map(|(col, field)| {
            if col.data_type() == field.data_type() {
                Ok(Arc::clone(col))
            } else {
                arrow::compute::cast(col, field.data_type())
            }
        })
        .collect::<Result<Vec<arrow::array::ArrayRef>, _>>()
        .expect("cast batch");
    let casted = RecordBatch::try_new(Arc::clone(storage), cols).expect("casted");
    session
        .arrow()
        .from_arrow_record_batch(casted, storage)
        .expect("arrow to vortex")
}

/// Writes `batches` into a sealed two-layer Zstd-wrapped Vortex file configured
/// with explicit dictionary slice row and byte bounds.
///
/// # Panics
///
/// Panics if `batches` is empty, `dict_max_rows` overflows `u32`, or
/// Arrow-to-Vortex encoding or sealing fails.
async fn write_sealed_two_layer_sliced(
    batches: &[RecordBatch],
    dict_max_rows: usize,
    dict_max_bytes: usize,
    object_identity: &str,
    tenant: DataTenantId,
) -> Bytes {
    let schema = batches[0].schema();
    let storage = storage_schema(&schema);
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(8_192)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: dict_max_bytes,
                max_len: u32::try_from(dict_max_rows).expect("fits u32"),
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(dict_max_rows),
            sort_values: true,
            ..Default::default()
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let vortex_batches: Vec<_> = batches
        .iter()
        .map(|b| cast_batch_to_vortex(&session, b, &storage))
        .collect();
    let dtype = vortex_batches[0].dtype().clone();
    let mut sink = Vec::new();
    let mut writer = session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype);
    for arr in vortex_batches {
        writer.push(arr).await.expect("push batch");
    }
    let _ = writer
        .finish_with_metadata(crate::test_fixtures::seal_segments(
            &schema,
            object_identity,
            tenant,
        ))
        .await
        .expect("finish sealed");
    Bytes::from(sink)
}

/// Returns the 8-column Arrow schema with stable Iceberg field IDs used by
/// the primary prepared-file-index fixture.
fn primary_index_schema() -> SchemaRef {
    use arrow::datatypes::TimeUnit;

    Arc::new(Schema::new(vec![
        field_with_id(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
            101,
        ),
        field_with_id("big_id", DataType::Int64, false, 202),
        field_with_id("metric", DataType::Float64, true, 303),
        field_with_id("category", DataType::Utf8, false, 404),
        field_with_id("long_note", DataType::Utf8, true, 505),
        field_with_id("exact_64", DataType::Utf8, true, 606),
        field_with_id("all_null_note", DataType::Utf8, true, 707),
        field_with_id("all_null_int", DataType::Int64, true, 808),
    ]))
}

/// Writes `batch` using two-layer compact [`BifrostVortexWriter`] options with
/// `wyrd_ingested_at` as the time column and returns the raw sealed bytes.
///
/// # Panics
///
/// Panics if opening, writing, or finishing the writer fails.
fn write_primary_vortex(schema: &Schema, batch: &RecordBatch) -> Vec<u8> {
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        schema,
        "test-s5-prepared-index",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open s5 writer");
    writer.write(batch).expect("write s5 batch");
    writer
        .finish(*FIXTURE_TENANT, None)
        .expect("finish s5 file")
        .2
}

/// Builds the 8-column, `n`-row primary fixture exercising `i128` sums,
/// NaN/null counts, sorted dict code ranges, >64-byte truncated UTF-8 bounds,
/// exact 64-byte UTF-8 bounds, and all-null columns.
///
/// # Panics
///
/// Panics if row counts overflow or writing the sealed Vortex file fails.
fn build_primary_index_fixture(n: usize) -> (SchemaRef, Vec<i64>, u32, u32, Vec<u8>) {
    use arrow::array::{Float64Array, TimestampMicrosecondArray};

    let schema = primary_index_schema();
    let n_i64 = i64::try_from(n).expect("n fits i64");
    let ts: Vec<i64> = (0..n_i64).map(|i| 1_700_000_000_000_000 + i).collect();
    // Each row is ~2e15 so 8,192 rows sum to ~1.6e19 > i64::MAX (~9.2e18).
    let big_ids: Vec<i64> = (0..n_i64).map(|i| 2_000_000_000_000_000 + i).collect();
    let metrics: Vec<Option<f64>> = (0..n)
        .map(|i| match i % 10 {
            0 => None,
            1 => Some(f64::NAN),
            _ => Some(i as f64 * 0.5),
        })
        .collect();
    let categories: Vec<String> = (0..n).map(|i| format!("cat-{:02}", i % 16)).collect();
    let long_pad = "x".repeat(72);
    let long_notes: Vec<Option<String>> = (0..n)
        .map(|i| (i % 25 != 0).then(|| format!("note-{:04}-{long_pad}-tail-{:02}", i % 32, i % 7)))
        .collect();
    let expected_long_nulls =
        u32::try_from(long_notes.iter().filter(|v| v.is_none()).count()).expect("nulls fit u32");
    let exact_pad = "e".repeat(55);
    let exact_64_vals: Vec<Option<String>> = (0..n)
        .map(|i| {
            (i % 20 != 0).then(|| {
                let s = format!("ex-{:06}{exact_pad}", i % 16);
                debug_assert_eq!(s.len(), 64);
                s
            })
        })
        .collect();
    let expected_exact_nulls =
        u32::try_from(exact_64_vals.iter().filter(|v| v.is_none()).count()).expect("nulls fit u32");

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(big_ids.clone())),
            Arc::new(Float64Array::from(metrics)),
            Arc::new(StringArray::from(categories)),
            Arc::new(StringArray::from(long_notes)),
            Arc::new(StringArray::from(exact_64_vals)),
            Arc::new(StringArray::from(vec![None::<String>; n])),
            Arc::new(Int64Array::from(vec![None::<i64>; n])),
        ],
    )
    .expect("build s5 batch");
    let raw_bytes = write_primary_vortex(schema.as_ref(), &batch);
    (
        schema,
        big_ids,
        expected_long_nulls,
        expected_exact_nulls,
        raw_bytes,
    )
}

/// Asserts primary field IDs, `big_id` exact `i128` sums, `metric` null and
/// NaN granule counts, and `category` dictionary code ranges.
///
/// # Panics
///
/// Panics if granule geometry, `i128` sums, NaN/null counts, or dictionary
/// code bounds deviate from expected values.
fn assert_numeric_and_dict_granules(index: &PreparedFileIndex, big_ids: &[i64], n: usize) {
    assert_eq!(index.row_count, n as u64);
    assert_eq!(index.granule_rows, 8_192);
    assert_eq!(index.columns.len(), 8);
    assert_eq!(
        index.columns.iter().map(|c| c.col_id).collect::<Vec<_>>(),
        vec![101, 202, 303, 404, 505, 606, 707, 808],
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
    let g0_nulls = metric_col.granules[0].null_count.expect("g0 null_count");
    let g0_nans = metric_col.granules[0].nan_count.expect("g0 nan_count");
    let g0_nn = metric_col.granules[0].non_null.expect("g0 non_null");
    assert!(g0_nulls > 0);
    assert!(g0_nans > 0);
    assert_eq!(g0_nn + g0_nulls, 8_192);
    let g1_nn = metric_col.granules[1].non_null.expect("g1 non_null");
    let g1_nulls = metric_col.granules[1].null_count.expect("g1 null_count");
    assert_eq!(g1_nn + g1_nulls, 1_808);

    // category (field 404): sorted front-coded DictLayout -> real dict_code_range per granule.
    let cat_col = &index.columns[3];
    assert_eq!(cat_col.granules.len(), 2);
    assert_eq!(cat_col.granules[0].dict_code_range, Some((0, 15)));
    assert_eq!(cat_col.granules[1].dict_code_range, Some((0, 15)));
}

/// Asserts truncated >64-byte UTF-8 bounds (`exact = false`), exact 64-byte
/// UTF-8 control bounds (`exact = true`), and all-null UTF-8 / `Int64` file
/// statistics on `index`.
///
/// # Panics
///
/// Panics if exactness flags, bounds presence, or null counts deviate from
/// expected values.
fn assert_utf8_and_null_file_stats(
    index: &PreparedFileIndex,
    expected_long_nulls: u32,
    expected_exact_nulls: u32,
    n: usize,
) {
    // Truncated vs exact-at-limit UTF-8 bounds:
    // long_note (field 505) has >64-byte strings truncated by BoundedMinV2/BoundedMaxV2:
    // bounds remain usable (Some) and null_count is known, but exact MUST be false.
    let long_col = &index.columns[4];
    assert!(
        long_col.file_stats.min.is_some() && long_col.file_stats.max.is_some(),
        "writer-truncated UTF-8 bounds must remain usable"
    );
    assert_eq!(
        long_col.file_stats.null_count,
        Some(expected_long_nulls),
        "writer-truncated UTF-8 column must retain known null_count"
    );
    assert!(
        !long_col.file_stats.exact,
        "writer-truncated BoundedMinV2/BoundedMaxV2 bounds must set exact = false"
    );
    // exact_64 (field 606) has exact 64-byte strings (not truncated): must remain exact = true.
    let exact_col = &index.columns[5];
    assert!(
        exact_col.file_stats.min.is_some() && exact_col.file_stats.max.is_some(),
        "exact 64-byte UTF-8 control must expose usable bounds"
    );
    assert_eq!(
        exact_col.file_stats.null_count,
        Some(expected_exact_nulls),
        "exact 64-byte UTF-8 control must retain known null_count"
    );
    assert!(
        exact_col.file_stats.exact,
        "non-truncated 64-byte UTF-8 control must remain exact = true"
    );
    // All-null UTF-8 column (field 707): null partial struct must not panic.
    let all_null_note_col = &index.columns[6];
    assert!(all_null_note_col.file_stats.min.is_none());
    assert!(all_null_note_col.file_stats.max.is_none());
    assert_eq!(
        all_null_note_col.file_stats.null_count,
        Some(u32::try_from(n).expect("n fits u32")),
        "all-null UTF-8 column must retain exact null_count"
    );
    // All-null Int64 column (field 808): null partial/zone sum struct must not panic.
    let all_null_int_col = &index.columns[7];
    assert!(all_null_int_col.file_stats.min.is_none());
    assert!(all_null_int_col.file_stats.max.is_none());
    assert_eq!(
        all_null_int_col.file_stats.null_count,
        Some(u32::try_from(n).expect("n fits u32")),
        "all-null Int64 column must retain exact null_count"
    );
    assert!(all_null_int_col.file_stats.sum_i128.is_none());
    assert!(!all_null_int_col.file_stats.sum_overflow);
}

/// Builds the flat-then-dictionary sealed fixture for the flat-then-dictionary case with
/// `flat_len` unique flat rows followed by `dict_len` dictionary-coded rows.
///
/// # Panics
///
/// Panics if lengths overflow `i64` or batch construction fails.
async fn build_flat_then_dict_fixture(flat_len: usize, dict_len: usize) -> (SchemaRef, Bytes) {
    use arrow::array::TimestampMicrosecondArray;
    use arrow::datatypes::TimeUnit;

    let mixed_schema = Arc::new(Schema::new(vec![
        field_with_id(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
            11,
        ),
        field_with_id("label", DataType::Utf8, false, 22),
        field_with_id("seq_id", DataType::Int64, false, 33),
    ]));
    let flat_i64 = i64::try_from(flat_len).expect("flat_len fits i64");
    let dict_i64 = i64::try_from(dict_len).expect("dict_len fits i64");
    let batch_flat = RecordBatch::try_new(
        Arc::clone(&mixed_schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(
                    (0..flat_i64)
                        .map(|i| 1_700_000_000_000_000 + i)
                        .collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(
                (0..flat_len)
                    .map(|i| format!("unique-flat-row-{i:06}"))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from((0..flat_i64).collect::<Vec<_>>())),
        ],
    )
    .expect("build flat batch");
    let batch_dict = RecordBatch::try_new(
        Arc::clone(&mixed_schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(
                    (0..dict_i64)
                        .map(|i| 1_700_000_010_000_000 + i)
                        .collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(
                (0..dict_len)
                    .map(|i| format!("dict-{:02}", i % 8))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                (flat_i64..(flat_i64 + dict_i64)).collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("build dict batch");

    let mixed_bytes = write_sealed_two_layer_sliced(
        &[batch_flat, batch_dict],
        8_192,
        64 << 20,
        "test-r3-flat-then-dict",
        *FIXTURE_TENANT,
    )
    .await;
    (mixed_schema, mixed_bytes)
}

/// Builds a projection-pushed hot scan plan projecting reordered columns
/// `[seq_id(33), label(22)]` from `mixed_path`.
///
/// # Panics
///
/// Panics if constructing the scan, wrapping with `ProjectionExec`, or running
/// `ProjectionPushdown` fails.
fn build_projected_scan_plan(
    warehouse: &Arc<BifrostIcebergStorage>,
    mixed_schema: &SchemaRef,
    mixed_path: &Path,
    mixed_len: usize,
    total_rows: usize,
) -> Arc<dyn ExecutionPlan> {
    let opts = crate::resources::OracleSessionShape::for_test().config_options();
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        *FIXTURE_TENANT,
        mixed_schema,
        true,
        None,
    );
    let base_scan = crate::hot_files::hot_file_scan(
        source,
        vec![crate::hot_files::HotFileSource {
            location: mixed_path.to_string(),
            size_bytes: mixed_len,
            row_count: Some(total_rows as u64),
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        }],
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        mixed_schema,
        None,
        &Arc::new(opts.clone()),
        None,
    )
    .expect("hot scan");
    let projected_exec: Arc<dyn datafusion::physical_plan::ExecutionPlan> = Arc::new(
        datafusion::physical_plan::projection::ProjectionExec::try_new(
            vec![
                datafusion::physical_expr::projection::ProjectionExpr::new(
                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                        "seq_id", 2,
                    )),
                    "seq_id",
                ),
                datafusion::physical_expr::projection::ProjectionExpr::new(
                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                        "label", 1,
                    )),
                    "label",
                ),
            ],
            base_scan,
        )
        .expect("projection"),
    );
    datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
        .optimize(projected_exec, &opts)
        .expect("projection pushdown")
}

/// Primes the footer-first planner cache without zoned statistics cached in
/// `RangeCache`, then executes a projected/reordered opener scan over
/// `mixed_path`.
///
/// # Panics
///
/// Panics if footer priming, projection pushdown, scan execution, or output
/// schema/row count verification fails.
async fn run_projected_opener_scan(
    warehouse: &Arc<BifrostIcebergStorage>,
    mixed_schema: &SchemaRef,
    mixed_path: &Path,
    mixed_len: usize,
    total_rows: usize,
) {
    let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
    let primed_entry = open_cached_vortex_file(
        warehouse.storage().objects(),
        meta_cache,
        VortexSegmentCaches {
            ranges: warehouse.storage().data_cache(),
            immutable_file_cache: warehouse.storage().immutable_file_cache(),
        },
        warehouse.storage().metadata_resources(),
        *FIXTURE_TENANT,
        mixed_path.to_string(),
        mixed_len as u64,
    )
    .await
    .expect("footer-first planner prime");
    let facts = primed_entry
        .prepared_index()
        .expect("a footer-first open publishes the file's facts")
        .value();
    assert!(
        facts.columns.iter().all(|c| !c.granules.is_resident()),
        "a footer-first open must not build any column's granules"
    );
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear();

    let proj_schema = Arc::new(Schema::new(vec![
        mixed_schema.field(2).clone(),
        mixed_schema.field(1).clone(),
    ]));
    let projected_scan =
        build_projected_scan_plan(warehouse, mixed_schema, mixed_path, mixed_len, total_rows);
    let ctx = datafusion::prelude::SessionContext::new();
    let out_batches = datafusion::physical_plan::collect(projected_scan, ctx.task_ctx())
        .await
        .expect("execute projected opener scan");
    assert_eq!(out_batches[0].schema(), proj_schema);
    let scanned_rows: usize = out_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(scanned_rows, total_rows);
}

/// Demands the `label` column's granules alone and asserts their exact
/// dictionary code ranges.
///
/// # Panics
///
/// Panics if acquisition fails, builds another column's granules, or yields
/// other row or code ranges.
async fn assert_only_label_granules(
    warehouse: &Arc<BifrostIcebergStorage>,
    mixed_schema: &SchemaRef,
    mixed_path: &Path,
    mixed_len: u64,
    mixed_idx: &PreparedFileIndex,
) {
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        *FIXTURE_TENANT,
        mixed_schema,
        true,
        None,
    );
    let vortex = (source.as_ref() as &dyn std::any::Any)
        .downcast_ref::<VortexSource>()
        .expect("Vortex source");
    acquire_column_granules(
        vortex.vortex_session(),
        warehouse.storage().objects(),
        &PartitionedFile::new(mixed_path.to_string(), mixed_len),
        (mixed_idx, 1),
        None,
    )
    .await
    .expect("label granules are acquired");
    assert_eq!(
        mixed_idx
            .columns
            .iter()
            .map(|c| c.granules.is_resident())
            .collect::<Vec<_>>(),
        vec![false, true, false],
        "demanding label's granules must not build another column's"
    );
    let label_col = &mixed_idx.columns[1];
    assert_eq!(label_col.col_id, 22);
    assert_eq!(label_col.granules.len(), 2);
    assert_eq!(label_col.granules[0].row_range, (0, 8_192));
    assert_eq!(label_col.granules[1].row_range, (8_192, 12_288));
    assert_eq!(
        label_col.granules[0].dict_code_range, None,
        "flat slice granule 0..8192 must NOT receive later dictionary slice code bounds"
    );
    assert_eq!(
        label_col.granules[1].dict_code_range,
        Some((0, 7)),
        "dictionary slice partial granule 8192..12288 must keep real code bounds (0, 7)"
    );
}

/// Asserts that the flat-then-dictionary opener scan published a shared
/// [`PreparedFileIndex`] across `ImmutableFileCache`, `OpenedVortexFileCache`,
/// and `OpenedFileMetadataCache` with exact per-granule dict code ranges.
///
/// # Panics
///
/// Panics if cache publication, pointer sharing, Iceberg field IDs, or granule
/// dict code ranges diverge.
async fn assert_flat_then_dict_prepared_index(
    warehouse: &Arc<BifrostIcebergStorage>,
    mixed_schema: &SchemaRef,
    mixed_path: &Path,
    mixed_len: u64,
) {
    let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let mixed_key = PreparedIndexKey {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path(mixed_path.as_ref(), None),
    };
    let mixed_entry = file_cache
        .get_prepared_index(&mixed_key)
        .expect("real opener scan must populate PreparedFileIndex in ImmutableFileCache");
    let opened_entry = opened_vortex_file_cache()
        .get(meta_cache, mixed_path, *FIXTURE_TENANT, mixed_len)
        .expect("real opener scan must populate OpenedVortexFileCache");
    let opener_prepared = opened_entry.prepared_index().expect(
        "footer-primed CachedOpenedVortexFile must publish and expose PreparedFileIndex after governed scan",
    );
    assert!(
        Arc::ptr_eq(&mixed_entry, opener_prepared),
        "opener PreparedFileIndex must point to the exact admitted cache entry"
    );
    // Second real consumer must observe the exact same published PreparedFileIndex.
    let second_consumer = opened_vortex_file_cache()
        .get(meta_cache, mixed_path, *FIXTURE_TENANT, mixed_len)
        .expect("second consumer lookup");
    let second_prepared = second_consumer
        .prepared_index()
        .expect("second consumer must see published PreparedFileIndex");
    assert!(
        Arc::ptr_eq(opener_prepared, second_prepared),
        "second real consumer must share the exact published PreparedFileIndex"
    );
    let exec_meta = OpenedFileMetadataCache {
        inner: Arc::clone(meta_cache),
        store: None,
        tenant: *FIXTURE_TENANT,
    }
    .get(mixed_path)
    .expect("execution metadata cache adapter must surface CachedOpenedVortexFile");
    assert_eq!(
        exec_meta
            .file_metadata
            .extra_info()
            .get("wyrd.prepared_index.columns")
            .map(String::as_str),
        Some("3"),
        "execution ChargedOpenedFileMetadata must expose PreparedFileIndex column count"
    );
    let mixed_idx = opener_prepared.value();
    assert_eq!(
        mixed_idx
            .columns
            .iter()
            .map(|c| c.col_id)
            .collect::<Vec<_>>(),
        vec![11, 22, 33],
        "PreparedFileIndex must keep stable Iceberg field IDs across projection/reorder"
    );
    assert!(
        mixed_idx.columns.iter().all(|c| !c.granules.is_resident()),
        "a projection demands no column's granules"
    );
    assert_only_label_granules(warehouse, mixed_schema, mixed_path, mixed_len, mixed_idx).await;
}

/// Verifies that a Vortex file written without zoned statistics
/// preserves unavailable / inexact granule markers rather than fabricating
/// exact zeros.
///
/// # Panics
///
/// Panics if writing/opening the file fails or granule metadata reports
/// exact or populated counts.
async fn verify_file_without_zoned_stats() {
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::StructArray;
    use vortex::array::dtype::FieldNames;
    use vortex::array::validity::Validity;
    use vortex::file::OpenOptionsSessionExt as _;

    let vx_session = vortex::session::VortexSession::default();
    let unzoned_arr = StructArray::try_new(
        FieldNames::from(["val"]),
        vec![vortex::array::arrays::PrimitiveArray::from_iter([10_i64, 20, 30]).into_array()],
        3,
        Validity::NonNullable,
    )
    .expect("unzoned struct")
    .into_array();
    let mut unzoned_bytes = Vec::new();
    vx_session
        .write_options()
        .with_strategy(Arc::new(FlatLayoutStrategy::default()))
        .write(&mut unzoned_bytes, unzoned_arr.to_array_stream())
        .await
        .expect("write raw unzoned vortex");
    let unzoned_file = vx_session
        .open_options()
        .open_buffer(ByteBuffer::from(unzoned_bytes))
        .expect("open raw unzoned vortex");
    let unzoned_index = index_with_every_field(&unzoned_file, None, &vx_session).await;
    assert_eq!(unzoned_index.columns.len(), 1);
    assert_eq!(
        unzoned_index.columns[0].granules.len(),
        1,
        "file without Zoned stats must still represent unknown granule metadata"
    );
    assert!(
        !unzoned_index.columns[0].granules[0].exact,
        "absent stats must mark granule exact = false"
    );
    assert_eq!(unzoned_index.columns[0].granules[0].non_null, None);
    assert_eq!(unzoned_index.columns[0].granules[0].null_count, None);
    assert_eq!(unzoned_index.columns[0].granules[0].nan_count, None);
}

/// Builds the two-granule byte-cap dictionary rollover fixture where granule 0
/// rolls over across two dictionaries mid-granule and granule 1 aligns to one
/// complete dictionary slice.
///
/// # Panics
///
/// Panics if batch construction or sealed writing fails.
async fn build_rollover_fixture() -> (SchemaRef, Bytes) {
    use arrow::array::TimestampMicrosecondArray;
    use arrow::datatypes::TimeUnit;

    let rollover_schema = Arc::new(Schema::new(vec![
        field_with_id(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
            71,
        ),
        field_with_id("bucket", DataType::Utf8, false, 72),
    ]));
    let g0_first_half: Vec<String> = (0..4_096)
        .map(|i| format!("rollover-slice0-{:02}-{}", i % 16, "a".repeat(60)))
        .collect();
    let g0_second_half: Vec<String> = (0..4_096)
        .map(|i| format!("rollover-slice1-{:02}-{}", i % 16, "b".repeat(60)))
        .collect();
    let g1_rows: Vec<String> = (0..8_192)
        .map(|i| format!("aligned-g1-{:02}-{}", i % 6, "c".repeat(80)))
        .collect();
    let make_rollover_batch = |start_ts: i64, vals: Vec<String>| {
        let len = i64::try_from(vals.len()).expect("fits i64");
        RecordBatch::try_new(
            Arc::clone(&rollover_schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..len).map(|i| start_ts + i).collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(StringArray::from(vals)),
            ],
        )
        .expect("rollover batch")
    };
    let rollover_bytes = write_sealed_two_layer_sliced(
        &[
            make_rollover_batch(1_700_000_000_000_000, g0_first_half),
            make_rollover_batch(1_700_000_000_004_096, g0_second_half),
            make_rollover_batch(1_700_000_000_008_192, g1_rows),
        ],
        8_192,
        1_536,
        "test-r4-byte-cap-rollover",
        *FIXTURE_TENANT,
    )
    .await;
    (rollover_schema, rollover_bytes)
}

/// Verifies that a mid-granule byte-cap dictionary rollover leaves the
/// straddling parent granule's `dict_code_range` as `None` while preserving
/// exact code bounds for the aligned subsequent granule.
///
/// # Panics
///
/// Panics if the writer produces fewer than 3 dictionary slices or granule
/// dictionary code bounds deviate from contract.
async fn verify_byte_cap_rollover_case(session: &VortexSession) {
    use vortex::file::OpenOptionsSessionExt as _;

    let (rollover_schema, rollover_bytes) = build_rollover_fixture().await;
    let rollover_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(rollover_bytes))
        .expect("open rollover file");
    let dict_slice_count = rollover_file
        .footer()
        .layout()
        .children()
        .expect("root children")[1]
        .depth_first_traversal()
        .flatten()
        .filter(|l| {
            l.is::<vortex::layout::layouts::dict::Dict>()
                || l.is::<vortex::layout::layouts::dict::IndexedDict>()
        })
        .count();
    assert!(
        dict_slice_count >= 3,
        "byte-cap rollover fixture must produce >=3 Dict slices (2 inside granule 0 + 1 for granule 1), got {dict_slice_count}"
    );
    let rollover_index = index_with_every_field(
        &rollover_file,
        Some(rollover_schema.as_ref()),
        session,
    )
    .await;
    let bucket_col = rollover_index
        .columns
        .iter()
        .find(|c| c.col_id == 72)
        .expect("bucket column");
    assert_eq!(bucket_col.granules.len(), 2);
    assert_eq!(bucket_col.granules[0].row_range, (0, 8_192));
    assert_eq!(bucket_col.granules[1].row_range, (8_192, 16_384));
    assert_eq!(
        bucket_col.granules[0].dict_code_range, None,
        "parent granule spanning a mid-granule byte-cap dictionary rollover must leave dict_code_range unavailable (None)"
    );
    assert_eq!(
        bucket_col.granules[1].dict_code_range,
        Some((0, 5)),
        "parent granule covered by one complete matching dictionary slice must retain exact code range (0, 5)"
    );
}

/// Builds `file`'s facts and demands the granule statistics of every field.
///
/// # Panics
///
/// Panics if a field's statistics cannot be read.
async fn index_with_every_field(
    file: &VortexFile,
    sealed_schema: Option<&Schema>,
    session: &VortexSession,
) -> PreparedFileIndex {
    let mut index = build_prepared_file_facts(file.footer(), sealed_schema);
    for (field, column) in index.columns.iter_mut().enumerate() {
        assert!(
            !column.granules.is_resident(),
            "file facts must not carry granules nobody demanded"
        );
        column.granules = build_column_granules(file, field, session)
            .await
            .expect("field granules")
            .0
            .into();
    }
    index
}

/// `build_column_granules` reads real per-granule
/// zoned auxiliary statistics (including partial final granule, exact i128
/// sums > i64::MAX, null/NaN counts, dict code bounds, and stable Iceberg
/// `PARQUET:field_id` mapping).
///
/// # Panics
///
/// Panics if a fixture cannot be written or read, or any statistic deviates
/// from the values written.
#[tokio::test]
async fn prepared_file_index_populates_real_granules_nan_sum_i128_and_dict_code_ranges() {
    use vortex::file::OpenOptionsSessionExt as _;

    const N: usize = 10_000; // 8,192 full granule + 1,808 partial final granule
    let (schema, big_ids, expected_long_nulls, expected_exact_nulls, raw_bytes) =
        build_primary_index_fixture(N);

    let session = oracle_vortex_session();
    let file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))
        .expect("open s5 vortex file");

    let index = index_with_every_field(&file, Some(schema.as_ref()), &session).await;
    assert_numeric_and_dict_granules(&index, &big_ids, N);
    assert_utf8_and_null_file_stats(&index, expected_long_nulls, expected_exact_nulls, N);

    // Real flat-then-dictionary file with partial final
    // granule and projected/reordered fields read through the real opener path.
    let flat_len = 8_192_usize;
    let dict_len = 4_096_usize;
    let (mixed_schema, mixed_bytes) = build_flat_then_dict_fixture(flat_len, dict_len).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let mixed_path = Path::from("tenant/r3_flat_then_dict.vortex");
    warehouse
        .storage()
        .objects()
        .put(&mixed_path, mixed_bytes.clone().into())
        .await
        .expect("put mixed vortex");
    run_projected_opener_scan(
        &warehouse,
        &mixed_schema,
        &mixed_path,
        mixed_bytes.len(),
        flat_len + dict_len,
    )
    .await;
    assert_flat_then_dict_prepared_index(
        &warehouse,
        &mixed_schema,
        &mixed_path,
        mixed_bytes.len() as u64,
    )
    .await;

    // A file without zone statistics.
    verify_file_without_zoned_stats().await;

    // Mid-granule byte-cap dictionary rollover.
    verify_byte_cap_rollover_case(&session).await;
}

/// Verifies `extract_i128_from_scalar` dispatches strictly by [`vortex::dtype::PType`]
/// across all primitive types without panicking on exact-type assertions, and
/// proves end-to-end [`build_column_granules`] handles unsigned
/// sums exceeding `i64::MAX` (and `u64::MAX`) accurately.
///
/// # Panics
///
/// Panics if any primitive scalar panics or returns an incorrect `i128` sum.
#[tokio::test]
async fn prepared_index_ptype_dispatch_and_unsigned_sum_exceeding_i64_max() {
    use arrow::array::UInt64Array;
    use vortex::array::dtype::{DType, Nullability, PType};
    use vortex::array::scalar::Scalar;
    use vortex::file::OpenOptionsSessionExt as _;

    // 1. Direct `PType` dispatch across every primitive type (no panic on non-i64).
    let above_i64_max: u64 = (i64::MAX as u64) + 1_000;
    assert_eq!(extract_i128_from_scalar(&Scalar::from(-7_i8)), Some(-7));
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(-300_i16)),
        Some(-300)
    );
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(-70_000_i32)),
        Some(-70_000)
    );
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(i64::MIN)),
        Some(i128::from(i64::MIN))
    );
    assert_eq!(extract_i128_from_scalar(&Scalar::from(200_u8)), Some(200));
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(50_000_u16)),
        Some(50_000)
    );
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(3_000_000_000_u32)),
        Some(3_000_000_000)
    );
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(above_i64_max)),
        Some(i128::from(above_i64_max))
    );
    assert_eq!(
        extract_i128_from_scalar(&Scalar::from(u64::MAX)),
        Some(i128::from(u64::MAX))
    );
    assert_eq!(extract_i128_from_scalar(&Scalar::from(1.5_f32)), None);
    assert_eq!(extract_i128_from_scalar(&Scalar::from(2.5_f64)), None);
    assert_eq!(
        extract_i128_from_scalar(&Scalar::null(DType::Primitive(
            PType::U64,
            Nullability::Nullable
        ))),
        None
    );

    // 2. End-to-end persisted Vortex file with `UInt64` sums exceeding `i64::MAX`
    //    and exceeding `u64::MAX`.
    let schema = Arc::new(Schema::new(vec![
        Field::new("u_over_i64", DataType::UInt64, false),
        Field::new("u_over_u64", DataType::UInt64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(UInt64Array::from(vec![i64::MAX as u64, 1_000_u64, 42_u64])),
            Arc::new(UInt64Array::from(vec![u64::MAX, 10_u64, 5_u64])),
        ],
    )
    .expect("unsigned sum batch");
    let raw = write_sealed(&batch, &[], *FIXTURE_TENANT);
    let session = oracle_vortex_session();
    let file = session
        .open_options()
        .open_buffer(ByteBuffer::from(raw))
        .expect("open unsigned sum vortex file");
    let index = index_with_every_field(&file, Some(schema.as_ref()), &session).await;
    assert_eq!(index.columns.len(), 2);
    assert_eq!(
        index.columns[0].file_stats.sum_i128,
        Some(i128::from(i64::MAX) + 1_042),
        "u64 sum exceeding i64::MAX must extract exact i128 without panicking"
    );
    assert_eq!(
        index.columns[1].file_stats.sum_i128,
        Some(i128::from(u64::MAX) + 15),
        "u64 sum exceeding u64::MAX must extract exact i128 via sum_i128"
    );
}

/// Verifies `StaleMarkingReads` disables coalescing for local filesystem
/// stores, including wrapped stores.
#[tokio::test]
async fn stale_marking_reads_skip_coalescing_on_local_stores() {
    use object_store::limit::LimitStore;
    use object_store::local::LocalFileSystem;

    let session = bifrost_session(laned_vortex_runtime());
    let dir = tempfile::tempdir().expect("tempdir");
    let local_raw: Arc<dyn ObjectStore> =
        Arc::new(LocalFileSystem::new_with_prefix(dir.path()).expect("local"));
    let local_limited: Arc<dyn ObjectStore> = Arc::new(LimitStore::new(
        LocalFileSystem::new_with_prefix(dir.path()).expect("local"),
        16,
    ));
    let local_logged: Arc<dyn ObjectStore> = Arc::new(LoggedStore {
        inner: Arc::clone(&local_limited),
        log: Arc::new(ReadLog::default()),
    });
    let path = Path::from("tenant/policy_check.vortex");
    for store in [local_raw, local_limited, local_logged] {
        let reads = StaleMarkingReads::for_store(store, &path, session.handle(), None, false, None);
        assert!(reads.coalesce_config().is_none());
    }
}

/// Verifies `StaleMarkingReads` keeps `CoalesceConfig::object_storage()` for
/// stream-backed remote stores (`InMemory`), with uncoalesced zero-copy
/// admission and coalesced sub-slice isolation over
/// `GetResultPayload::Stream`.
#[tokio::test]
async fn stale_marking_reads_coalesce_and_adopt_remote_streams() {
    use object_store::limit::LimitStore;
    use object_store::memory::InMemory;
    use vortex::io::CoalesceConfig;
    use vortex::io::segments::{FileSegmentSource, RequestMetrics, SegmentLocation};
    use vortex::layout::segments::SegmentCacheSourceAdapter;
    use vortex::metrics::DefaultMetricsRegistry;

    let session = bifrost_session(laned_vortex_runtime());
    let path = Path::from("tenant/policy_check.vortex");
    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(RangeCache::new(1 << 20, oracle.metadata()));
    let mem: Arc<dyn ObjectStore> = Arc::new(LimitStore::new(InMemory::new(), 16));
    let payload = vec![0x3C_u8; 16 * 1024];
    mem.put(&path, Bytes::from(payload).into())
        .await
        .expect("put");
    let mem_reads = StaleMarkingReads::for_store(
        Arc::clone(&mem),
        &path,
        session.handle(),
        Some(Arc::clone(&cache)),
        true,
        None,
    );
    let expected = CoalesceConfig::object_storage();
    let actual = mem_reads.coalesce_config().expect("stream store coalesces");
    assert_eq!(
        (actual.distance, actual.max_size),
        (expected.distance, expected.max_size)
    );

    let seg_src = Arc::new(SegmentCacheSourceAdapter::new(
        cached_segments_for_test(Arc::clone(&cache), &path),
        Arc::new(FileSegmentSource::open(
            Arc::from([
                SegmentLocation {
                    offset: 0,
                    length: 512,
                    alignment: Alignment::new(64),
                },
                SegmentLocation {
                    offset: 8_192,
                    length: 512,
                    alignment: Alignment::new(64),
                },
                SegmentLocation {
                    offset: 12_288,
                    length: 4_096,
                    alignment: Alignment::new(64),
                },
            ]),
            Arc::new(mem_reads),
            session.handle(),
            RequestMetrics::new(&DefaultMetricsRegistry::default(), Vec::new()),
        )),
    ));
    let (r0, r1) = tokio::join!(
        seg_src.request(SegmentId::from(0)),
        seg_src.request(SegmentId::from(1))
    );
    assert_eq!(
        (r0.expect("seg 0").len(), r1.expect("seg 1").len()),
        (512, 512)
    );
    assert_eq!(cache.aligned_copy_count(), 2);
    let r2 = seg_src.request(SegmentId::from(2)).await.expect("seg 2");
    assert_eq!(r2.len(), 4_096);
    assert_eq!(cache.aligned_copy_count(), 2);
    assert!(cache.total_bytes() <= 512 + 512 + 4_096 + 1_024);
    drop((r2, seg_src));
    cache.clear();
}

/// Regression test: a `FileMetadataCache` hit inside `open_footer` after
/// `OpenedVortexFileCache` invalidation must still load metadata segments so
/// [`VortexSeal::read_schema`] validates `KEY_TENANT` instead of failing with
/// `the tenant segment is missing`.
///
/// # Panics
///
/// Panics if writing, initial open, cache invalidation, or reopened cached
/// validation fails.
#[tokio::test]
async fn cache_footer_hit_preserves_metadata_for_tenant_seal() {
    let bytes = build_wide_accounting_vortex_bytes();
    let size = bytes.len() as u64;
    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = crate::resources::OracleResources::for_test();
    let storage = build_oracle_local_storage(dir.path(), &oracle);
    let path = Path::from(format!(
        "tenants/{}/bifrost/cache_footer_meta/data.vortex",
        *FIXTURE_TENANT
    ));
    storage
        .objects()
        .put(&path, bytes.into())
        .await
        .expect("put sealed vortex");
    let meta_cache = storage.metadata_cache().expect("meta cache");

    let first = open_cached_vortex_file(
        storage.objects(),
        meta_cache,
        VortexSegmentCaches {
            ranges: storage.data_cache(),
            immutable_file_cache: storage.immutable_file_cache(),
        },
        storage.metadata_resources(),
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("cold open_cached_vortex_file must succeed");
    assert_eq!(first.file().row_count(), 16_384);
    drop(first);

    // Clear data cache and OpenedVortexFileCache while keeping FileMetadataCache
    // warm, forcing the next open through `open_footer`'s cached-footer branch.
    storage.clear_data_cache_for_test();

    let second = open_cached_vortex_file(
        storage.objects(),
        meta_cache,
        VortexSegmentCaches {
            ranges: storage.data_cache(),
            immutable_file_cache: storage.immutable_file_cache(),
        },
        storage.metadata_resources(),
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("warm FileMetadataCache hit must preserve metadata segments for tenant seal");
    assert_eq!(second.file().row_count(), 16_384);
}

/// Verifies that `open_session_vortex_file` reuses validated cached footers
/// from `OpenedVortexFileCache` with zero object-store tail reads on warm
/// hits, falls back cleanly after cache invalidation, and still rejects a
/// foreign tenant with `QueryTenantInvariant`.
#[tokio::test]
async fn open_session_vortex_file_reuses_cached_footer_with_zero_tail_reads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("val", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from_iter_values(0..1024)),
            Arc::new(StringArray::from_iter_values((0..1024).map(|i| format!("v-{i}")))),
        ],
    )
    .expect("batch");
    let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let size = u64::try_from(bytes.len()).expect("size u64");
    let path = Path::from("warehouse/t/open_session_warm.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, bytes.into())
        .await
        .expect("put vortex");

    let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
    let _primed = open_cached_vortex_file(
        warehouse.storage().objects(),
        meta_cache,
        VortexSegmentCaches {
            ranges: warehouse.storage().data_cache(),
            immutable_file_cache: warehouse.storage().immutable_file_cache(),
        },
        warehouse.storage().metadata_resources(),
        *FIXTURE_TENANT,
        path.to_string(),
        size,
    )
    .await
    .expect("prime OpenedVortexFileCache");

    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &schema,
        true,
        Some(1),
    );
    let vx_source = (source.as_ref() as &dyn std::any::Any)
        .downcast_ref::<VortexSource>()
        .expect("VortexSource");
    let pf = PartitionedFile::new(path.to_string(), size);
    let store = Arc::clone(warehouse.storage().objects());

    let reads_before = log.ranges(size).len();
    let warm = open_session_vortex_file(vx_source.vortex_session(), &store, &pf)
        .await
        .expect("warm open_session_vortex_file");
    assert_eq!(warm.row_count(), 1024);
    assert_eq!(
        log.ranges(size).len(),
        reads_before,
        "warm open_session_vortex_file must issue 0 object-store tail reads"
    );

    // Foreign tenant must never alias or bypass seal validation.
    let foreign_src = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        DataTenantId::new_v7(),
        &schema,
        false,
        Some(1),
    );
    let foreign_vx = (foreign_src.as_ref() as &dyn std::any::Any)
        .downcast_ref::<VortexSource>()
        .expect("foreign VortexSource");
    let foreign_err = open_session_vortex_file(foreign_vx.vortex_session(), &store, &pf)
        .await
        .map(|f| f.row_count())
        .expect_err("foreign tenant must be refused");
    assert!(is_tenant_invariant_error(&foreign_err));

    // Invalidation forces clean re-read + seal verification on next open.
    invalidate_opened_vortex_file_and_sync(&path, *FIXTURE_TENANT);
    let reads_before_miss = log.ranges(size).len();
    let reopened = open_session_vortex_file(vx_source.vortex_session(), &store, &pf)
        .await
        .expect("reopen after invalidation");
    assert_eq!(reopened.row_count(), 1024);
    assert!(
        log.ranges(size).len() > reads_before_miss,
        "invalidated cache entry must re-read from store"
    );
}
