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
    // Build a wide (24-column) multi-zone file so footer + schema materially
    // exceed the old flat `4096 + 32 * segment_count` estimate.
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
        entry.dict_slice_coords(),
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
            cache: Some(Arc::clone(&cache)),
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
    let cancelled_res = tokio::time::timeout(std::time::Duration::from_secs(2), cancelled_follower)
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
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use std::collections::HashMap;
    use vortex::VortexSessionDefault as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::StructArray;
    use vortex::array::dtype::FieldNames;
    use vortex::array::validity::Validity;
    use vortex::file::{OpenOptionsSessionExt as _, WriteOptionsSessionExt as _};

    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    /// Writes `batches` into a sealed two-layer Zstd-wrapped Vortex file
    /// configured with explicit dictionary slice row and byte bounds.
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
        use vortex::arrow::ArrowSessionExt as _;
        use vortex::compressor::BtrBlocksCompressorBuilder;
        use vortex::file::WriteStrategyBuilder;
        use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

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
            })
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(&session)
                    .with_compact()
                    .exclude_zstd(),
            )
            .build();
        let mut dtype_opt = None;
        let mut vortex_batches = Vec::with_capacity(batches.len());
        for b in batches {
            let cols = b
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
            let casted = RecordBatch::try_new(Arc::clone(&storage), cols).expect("casted");
            let arr = session
                .arrow()
                .from_arrow_record_batch(casted, &storage)
                .expect("arrow to vortex");
            if dtype_opt.is_none() {
                dtype_opt = Some(arr.dtype().clone());
            }
            vortex_batches.push(arr);
        }
        let mut sink = Vec::new();
        let mut writer = session
            .write_options()
            .include_nested_statistics()
            .with_strategy(strategy)
            .writer(&mut sink, dtype_opt.expect("dtype"));
        for arr in vortex_batches {
            writer.push(arr).await.expect("push batch");
        }
        let seal =
            crate::vortex::VortexSeal::new(&schema, object_identity.to_owned(), tenant, None);
        let _ = writer
            .finish_with_metadata(seal.segments().expect("seal segments"))
            .await
            .expect("finish sealed");
        Bytes::from(sink)
    }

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
        field_with_id("long_note", DataType::Utf8, true, 505),
        field_with_id("exact_64", DataType::Utf8, true, 606),
        field_with_id("all_null_note", DataType::Utf8, true, 707),
        field_with_id("all_null_int", DataType::Int64, true, 808),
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
    // >64-byte strings so `BoundedMinV2` / `BoundedMaxV2` truncate bounds while recording known nulls.
    let long_pad = "x".repeat(72);
    let long_notes: Vec<Option<String>> = (0..n)
        .map(|i| {
            if i % 25 == 0 {
                None
            } else {
                Some(format!("note-{:04}-{long_pad}-tail-{:02}", i % 32, i % 7))
            }
        })
        .collect();
    let expected_long_nulls =
        u32::try_from(long_notes.iter().filter(|v| v.is_none()).count()).expect("nulls fit u32");
    // Exact 64-byte control strings: must stay exact (not truncated) with known nulls.
    let exact_pad = "e".repeat(55);
    let exact_64_vals: Vec<Option<String>> = (0..n)
        .map(|i| {
            if i % 20 == 0 {
                None
            } else {
                let s = format!("ex-{:06}{exact_pad}", i % 16);
                debug_assert_eq!(s.len(), 64);
                Some(s)
            }
        })
        .collect();
    let expected_exact_nulls =
        u32::try_from(exact_64_vals.iter().filter(|v| v.is_none()).count()).expect("nulls fit u32");
    let all_null_notes: Vec<Option<String>> = vec![None; n];
    let all_null_ints: Vec<Option<i64>> = vec![None; n];

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(big_ids.clone())),
            Arc::new(Float64Array::from(metrics)),
            Arc::new(StringArray::from(categories)),
            Arc::new(StringArray::from(long_notes)),
            Arc::new(StringArray::from(exact_64_vals)),
            Arc::new(StringArray::from(all_null_notes)),
            Arc::new(Int64Array::from(all_null_ints)),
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

    let index = build_prepared_file_index_from_file(&file, Some(schema.as_ref()), &session).await;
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

    // R4 FIND-R12-07 truncated vs exact-at-limit UTF-8 bounds:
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

    // R3 FIND-R12-07 Case 2: real flat-then-dictionary file with partial final
    // granule and projected/reordered fields read through the real opener path.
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
    let flat_len = 8_192_usize;
    let dict_len = 4_096_usize; // partial second granule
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

    // R4 FIND-R12-07 Case 2: Prime the real Oracle planning/footer path FIRST
    // (`open_cached_vortex_file`, as called by `OracleTableProvider::cache_footers`)
    // with zoned statistics segments still uncached in RangeCache, then open via
    // the normal governed reader.
    let meta_cache = warehouse.storage().metadata_cache().expect("meta cache");
    let primed_entry = open_cached_vortex_file(
        warehouse.storage().objects(),
        meta_cache,
        warehouse.storage().data_cache(),
        warehouse.storage().metadata_resources(),
        *FIXTURE_TENANT,
        mixed_path.to_string(),
        mixed_bytes.len() as u64,
    )
    .await
    .expect("footer-first planner prime");
    assert!(
        primed_entry.prepared_index().is_none(),
        "footer-first sizing entry starts without a prepared index"
    );
    // Ensure zoned statistics segments are uncached in RangeCache while keeping
    // the sizing-only opened-file entry live in OpenedVortexFileCache.
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear_for_test();

    // Drive real opener with reordered/projected fields [seq_id(33), label(22)].
    let proj_schema = Arc::new(Schema::new(vec![
        mixed_schema.field(2).clone(),
        mixed_schema.field(1).clone(),
    ]));
    let opts = crate::resources::OracleSessionShape::for_test().config_options();
    let source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &mixed_schema,
        true,
        None,
    );
    let base_scan = super::super::exec::hot_file_scan(
        source,
        vec![super::super::exec::HotFileSource {
            location: mixed_path.to_string(),
            size_bytes: mixed_bytes.len(),
            row_count: Some((flat_len + dict_len) as u64),
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        }],
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        &mixed_schema,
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
    let projected_scan =
        datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
            .optimize(projected_exec, &opts)
            .expect("projection pushdown");
    let ctx = datafusion::prelude::SessionContext::new();
    let out_batches = datafusion::physical_plan::collect(projected_scan, ctx.task_ctx())
        .await
        .expect("execute projected opener scan");
    assert_eq!(out_batches[0].schema(), proj_schema);
    let total_rows: usize = out_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, flat_len + dict_len);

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
        .get(
            meta_cache,
            &mixed_path,
            *FIXTURE_TENANT,
            mixed_bytes.len() as u64,
        )
        .expect("real opener scan must populate OpenedVortexFileCache");
    let opener_prepared = opened_entry
        .prepared_index()
        .expect("footer-primed CachedOpenedVortexFile must publish and expose PreparedFileIndex after governed scan");
    assert!(
        Arc::ptr_eq(&mixed_entry, opener_prepared),
        "opener PreparedFileIndex must point to the exact admitted cache entry"
    );
    // Second real consumer must observe the exact same published PreparedFileIndex.
    let second_consumer = opened_vortex_file_cache()
        .get(
            meta_cache,
            &mixed_path,
            *FIXTURE_TENANT,
            mixed_bytes.len() as u64,
        )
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
        tenant: *FIXTURE_TENANT,
    }
    .get(&mixed_path)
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
    let label_col = mixed_idx
        .columns
        .iter()
        .find(|c| c.col_id == 22)
        .expect("label column");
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

    // R3 FIND-R12-07 Case 3: legacy file without zone statistics preserves
    // unavailable / inexact markers rather than fabricating exact zeros.
    let vx_session = vortex::session::VortexSession::default();
    let legacy_arr = StructArray::try_new(
        FieldNames::from(["val"]),
        vec![vortex::array::arrays::PrimitiveArray::from_iter([10_i64, 20, 30]).into_array()],
        3,
        Validity::NonNullable,
    )
    .expect("legacy struct")
    .into_array();
    let mut legacy_bytes = Vec::new();
    vx_session
        .write_options()
        .with_strategy(Arc::new(
            vortex::layout::layouts::flat::writer::FlatLayoutStrategy::default(),
        ))
        .write(&mut legacy_bytes, legacy_arr.to_array_stream())
        .await
        .expect("write raw legacy vortex");
    let legacy_file = vx_session
        .open_options()
        .open_buffer(ByteBuffer::from(legacy_bytes))
        .expect("open raw legacy vortex");
    let legacy_index = build_prepared_file_index_from_file(&legacy_file, None, &vx_session).await;
    assert_eq!(legacy_index.columns.len(), 1);
    assert_eq!(
        legacy_index.columns[0].granules.len(),
        1,
        "legacy file without Zoned stats must still represent unknown granule metadata"
    );
    assert!(
        !legacy_index.columns[0].granules[0].exact,
        "absent legacy stats must mark granule exact = false"
    );
    assert_eq!(legacy_index.columns[0].granules[0].non_null, None);
    assert_eq!(legacy_index.columns[0].granules[0].null_count, None);
    assert_eq!(legacy_index.columns[0].granules[0].nan_count, None);

    // R4 FIND-R12-07 Case 4: real byte-cap rollover inside a parent granule with
    // differing adjacent code extrema. Granule 0 (0..8192) rolls over mid-granule
    // across two distinct dictionaries; granule 1 (8192..16384) is covered by one
    // complete matching dictionary slice.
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
    let rollover_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(rollover_bytes))
        .expect("open rollover file");
    // Verify the writer actually produced >=2 Dict slices inside parent granule 0.
    let dict_slice_count = rollover_file
        .footer()
        .layout()
        .children()
        .expect("root children")[1]
        .depth_first_traversal()
        .flatten()
        .filter(|l| l.is::<vortex::layout::layouts::dict::Dict>())
        .count();
    assert!(
        dict_slice_count >= 3,
        "byte-cap rollover fixture must produce >=3 Dict slices (2 inside granule 0 + 1 for granule 1), got {dict_slice_count}"
    );
    let rollover_index = build_prepared_file_index_from_file(
        &rollover_file,
        Some(rollover_schema.as_ref()),
        &session,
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
