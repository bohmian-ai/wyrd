/// Test-only `MemoryPool` delegating to a [`FairSpillPool`] while
/// recording peak and live reserved bytes so refusal execution-charging
/// checks observe real allocations without brittle sleep heuristics.
struct RecordingMemoryPool {
    /// Underlying bounded DataFusion memory pool enforcing `limit`.
    inner: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// High-water mark of reserved bytes observed across all consumers.
    peak_bytes: std::sync::atomic::AtomicUsize,
}

impl std::fmt::Debug for RecordingMemoryPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordingMemoryPool")
            .field("reserved", &self.inner.reserved())
            .field(
                "peak_bytes",
                &self.peak_bytes.load(std::sync::atomic::Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl RecordingMemoryPool {
    /// Constructs a bounded recording pool with maximum `limit` bytes.
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(datafusion::execution::memory_pool::FairSpillPool::new(
                limit,
            )),
            peak_bytes: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Updates `peak_bytes` from the current reserved byte count.
    fn update_peak(&self) {
        let current = self.inner.reserved();
        let _ = self
            .peak_bytes
            .fetch_max(current, std::sync::atomic::Ordering::SeqCst);
    }

    /// Returns the highest concurrent reserved byte count observed so far.
    fn peak(&self) -> usize {
        self.peak_bytes.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl fmt::Display for RecordingMemoryPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RecordingMemoryPool")
    }
}

impl datafusion::execution::memory_pool::MemoryPool for RecordingMemoryPool {
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }

    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    fn grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.inner.grow(reservation, additional);
        self.update_peak();
    }

    fn shrink(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.inner.shrink(reservation, shrink);
    }

    fn try_grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> DataFusionResult<()> {
        let res = self.inner.try_grow(reservation, additional);
        if res.is_ok() {
            self.update_peak();
        }
        res
    }

    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        self.inner.memory_limit()
    }

    fn name(&self) -> &'static str {
        "RecordingMemoryPool"
    }
}

/// R3 proof for FIND-R12-02: cold range-backed and footer-seeded Zstd
/// segment reads across V2, V1, and follower bindings carry canonical
/// segment identity, decode once into Layer-1 `ImmutableFileCache`, retain
/// reservations across eviction while a view is borrowed, isolate tenants,
/// track concurrent distinct-key `resident + in_flight`, and charge query
/// `MemoryPool` on namespace refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_real_segment_cache_charges_cold_and_borrowed_reads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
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
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: dir.path().to_path_buf(),
        },
        policy,
    )
    .expect("storage")
    .with_oracle_caches(&oracle.metadata())
    .expect("oracle caches")
    .with_objects_for_test(|inner| {
        Arc::new(LoggedStore {
            inner,
            log: Arc::clone(&log),
        })
    });
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", dir.path().display()),
    ));
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");

    let write_two_layer_sealed = |batch: &RecordBatch, name: &str| {
        let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            name,
            crate::vortex::VortexWriterOptions {
                two_layer_compact: true,
                ..crate::vortex::VortexWriterOptions::default()
            },
        )
        .expect("open two-layer writer");
        writer.write(batch).expect("write two-layer batch");
        Bytes::from(
            writer
                .finish(*FIXTURE_TENANT, None)
                .expect("finish two-layer")
                .2,
        )
    };

    // 1. Range-backed Zstd-wrapped file (> 64 KiB payload).
    let big_batch = large_batch(20_000);
    let big_bytes = write_two_layer_sealed(&big_batch, "test-r3-cold-range");
    let big_path = Path::from("tenant/r3_cold_range.vortex");
    warehouse
        .storage()
        .objects()
        .put(&big_path, big_bytes.clone().into())
        .await
        .expect("put big vortex");

    // 2. Footer-seeded Zstd-wrapped file (< 64 KiB total).
    let small_batch = large_batch(300);
    let small_bytes = write_two_layer_sealed(&small_batch, "test-r3-cold-footer");
    assert!(small_bytes.len() < usize::try_from(FOOTER_WINDOW).expect("window fits usize"));
    let small_path = Path::from("tenant/r3_cold_footer.vortex");
    warehouse
        .storage()
        .objects()
        .put(&small_path, small_bytes.clone().into())
        .await
        .expect("put small vortex");

    let run_real_scan = |path: &Path,
                         size: usize,
                         schema: &SchemaRef,
                         scan_v2: bool,
                         follower: bool,
                         cache_writes: bool,
                         tenant: DataTenantId,
                         pool: Arc<RecordingMemoryPool>| {
        let warehouse = Arc::clone(&warehouse);
        let schema = Arc::clone(schema);
        let path = path.to_string();
        async move {
            let source: Arc<dyn FileSource> = if follower {
                let mut base = VortexSource::new(
                    TableSchema::from(Arc::clone(&schema)),
                    oracle_vortex_session(),
                );
                let mut opts = vortex_datafusion::VortexTableOptions::default();
                opts.scan_v2 = scan_v2;
                base = base.with_options(opts).with_projection_pushdown(true);
                bind_warehouse_source_with_options(&base, &warehouse, tenant, cache_writes)
            } else if scan_v2 {
                vortex_source_with_options(
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    tenant,
                    &schema,
                    cache_writes,
                    None,
                )
            } else {
                let mut opts = vortex_datafusion::VortexTableOptions::default();
                opts.scan_v2 = false;
                let src = VortexSource::new(
                    TableSchema::from(Arc::clone(&schema)),
                    oracle_vortex_session(),
                )
                .with_options(opts)
                .with_projection_pushdown(true);
                tenant_reads(
                    src,
                    &HotObjects::Warehouse(Arc::clone(&warehouse)),
                    tenant,
                    cache_writes,
                )
            };
            let plan = super::super::exec::hot_file_scan(
                source,
                vec![super::super::exec::HotFileSource {
                    location: path,
                    size_bytes: size,
                    row_count: None,
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                }],
                &HotObjects::Warehouse(warehouse),
                &schema,
                None,
                &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
                None,
            )
            .expect("plan scan");
            let grant = super::super::bindings::OracleExecutionGrant::for_test(
                crate::oracle::QueryClass::Analytical,
            );
            bind_plan_attempt_context(
                plan.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let task_ctx = super::super::bindings::bind_test_session(
                datafusion::prelude::SessionConfig::new(),
                pool,
                grant,
            );
            datafusion::physical_plan::collect(plan, task_ctx).await
        }
    };

    // Cold V2 read on range-backed file must admit Layer-1 unwrapped segments.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
    let pool1 = RecordingMemoryPool::new(64 * 1024 * 1024);
    let rows1: usize = run_real_scan(
        &big_path,
        big_bytes.len(),
        &big_batch.schema(),
        true,
        false,
        true,
        *FIXTURE_TENANT,
        Arc::clone(&pool1),
    )
    .await
    .expect("cold V2 range scan")
    .iter()
    .map(RecordBatch::num_rows)
    .sum();
    assert_eq!(rows1, 20_000);
    let stats_after_cold_v2 = file_cache.stats()[0];
    assert!(
        stats_after_cold_v2.misses > 0,
        "cold range-backed V2 scan must admit eligible segments into Layer-1 cache: {stats_after_cold_v2:?}"
    );
    let (resident_after_v2, _) = file_cache.unwrapped_segments_accounted_bytes();
    assert!(
        resident_after_v2 > 0,
        "cold V2 scan must retain unwrapped segment bytes in ImmutableFileCache"
    );

    // Repeat V2 scan with RangeCache cleared & cache_writes=false must hit Layer-1 without re-decoding.
    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear_for_test();
    let rows_hit: usize = run_real_scan(
        &big_path,
        big_bytes.len(),
        &big_batch.schema(),
        true,
        false,
        false,
        *FIXTURE_TENANT,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("warm Layer-1 V2 scan")
    .iter()
    .map(RecordBatch::num_rows)
    .sum();
    assert_eq!(rows_hit, 20_000);
    let stats_after_hit = file_cache.stats()[0];
    assert!(
        stats_after_hit.hits > stats_after_cold_v2.hits,
        "repeated read after RangeCache eviction must hit Layer-1 unwrapped_segments: {stats_after_hit:?}"
    );
    assert_eq!(
        stats_after_hit.misses, stats_after_cold_v2.misses,
        "eligible fragments must decode once across repeated reads"
    );

    // Cold footer-seeded read on small file (< 64 KiB) must also admit Layer-1 segments.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
    let misses_before_small = file_cache.stats()[0].misses;
    let rows_small: usize = run_real_scan(
        &small_path,
        small_bytes.len(),
        &small_batch.schema(),
        true,
        false,
        true,
        *FIXTURE_TENANT,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("cold footer-seeded V2 scan")
    .iter()
    .map(RecordBatch::num_rows)
    .sum();
    assert_eq!(rows_small, 300);
    assert!(
        file_cache.stats()[0].misses > misses_before_small,
        "footer-seeded segment read must carry identity and admit to Layer-1 cache"
    );

    // Cold V1 (scan_v2 = false) and Follower binding (bind_warehouse_source) paths.
    for (label, scan_v2, follower) in [("V1", false, false), ("follower", true, true)] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
        let before = file_cache.stats()[0].misses;
        let rows: usize = run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            scan_v2,
            follower,
            true,
            *FIXTURE_TENANT,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
        .await
        .expect(label)
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(rows, 20_000, "{label} row count");
        assert!(
            file_cache.stats()[0].misses > before,
            "{label} cold path must admit unwrapped segments into Layer-1 cache"
        );
    }

    // Two-tenant isolation control: another tenant cannot read FIXTURE_TENANT's key.
    let wrong_tenant = DataTenantId::new_v7();
    assert!(
        file_cache
            .get_unwrapped_segment(&UnwrappedSegmentKey {
                tenant_id: wrong_tenant,
                object: ObjectIdentity::from_path(big_path.as_ref(), None),
                segment_id: 0,
            })
            .is_none()
    );
    let wrong_res = run_real_scan(
        &big_path,
        big_bytes.len(),
        &big_batch.schema(),
        true,
        false,
        true,
        wrong_tenant,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect_err("wrong tenant scan must fail");
    assert!(is_tenant_invariant_error(&wrong_res));

    // Eviction while a borrowed view is held retains the charge in OracleResources; dropping frees it.
    let key_obj = ObjectIdentity::from_path(big_path.as_ref(), None);
    let admitted_seg = open(big_bytes.to_vec())
        .footer()
        .layout()
        .depth_first_traversal()
        .filter_map(Result::ok)
        .flat_map(|l| l.segment_ids())
        .find_map(|seg_id| {
            file_cache
                .get_unwrapped_segment(&UnwrappedSegmentKey {
                    tenant_id: *FIXTURE_TENANT,
                    object: key_obj,
                    segment_id: *seg_id,
                })
                .map(|entry| (*seg_id, entry))
        })
        .expect("cold scan must admit at least one unwrapped segment");
    let borrowed_charge = admitted_seg.1.retained_bytes();
    let borrowed_handle =
        pin_charged_unwrapped_segment(admitted_seg.1, *FIXTURE_TENANT, key_obj, admitted_seg.0);
    let mem_before_evict = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    assert!(mem_before_evict >= borrowed_charge);
    file_cache.clear();
    assert_eq!(file_cache.unwrapped_segments_accounted_bytes().0, 0);
    assert!(
        oracle
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
            >= borrowed_charge,
        "eviction must retain shared reservation while borrowed handle lives"
    );
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
    opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
    let mem_while_borrowed = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    assert!(
        mem_while_borrowed >= borrowed_charge,
        "borrowed reservation ({borrowed_charge}) must remain charged while borrowed handle lives (live={mem_while_borrowed})"
    );
    drop(borrowed_handle);
    let mem_after_drop = oracle
        .snapshot()
        .expect("snapshot")
        .oracle_memory_used_bytes;
    assert_eq!(
        mem_while_borrowed.saturating_sub(mem_after_drop),
        borrowed_charge,
        "dropping final borrowed handle must release exact retained segment reservation"
    );

    // Concurrent distinct-key admission: resident (small_path) + in_flight (big_path)
    // both remain live and bounded simultaneously.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&small_path, *FIXTURE_TENANT);
    opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
    let small_warm_rows: usize = run_real_scan(
        &small_path,
        small_bytes.len(),
        &small_batch.schema(),
        true,
        false,
        true,
        *FIXTURE_TENANT,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("warm small scan")
    .iter()
    .map(RecordBatch::num_rows)
    .sum();
    assert_eq!(small_warm_rows, 300);

    let pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&pause)));
    let pause_task_handle = tokio::spawn({
        run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            true,
            false,
            true,
            *FIXTURE_TENANT,
            RecordingMemoryPool::new(64 * 1024 * 1024),
        )
    });
    pause.wait_leader_entered().await;
    let (resident_live, in_flight_live) = file_cache.unwrapped_segments_accounted_bytes();
    assert!(
        resident_live > 0 && in_flight_live > 0,
        "concurrent resident ({resident_live}) + in_flight ({in_flight_live}) bytes must both be accounted before decode allocation"
    );
    pause.release();
    file_cache.set_unwrapped_segment_pause(None);
    let pause_rows: usize = pause_task_handle
        .await
        .expect("join")
        .expect("scan after pause")
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
    assert_eq!(pause_rows, 20_000);
    let (_, in_flight_done) = file_cache.unwrapped_segments_accounted_bytes();
    assert_eq!(in_flight_done, 0);

    // R4 FIND-R12-02: Unified resident + in-flight admission bound under tight cap.
    // Populate resident bytes, hold one admitted build live with resident
    // bytes, start a distinct oversized key, and verify resident + in-flight
    // stays strictly under cap with reconciled charge and full release.
    file_cache.clear();
    let tight_cap = 5_120_usize;
    let entry_bytes = 2_048_usize;
    file_cache.set_unwrapped_segments_cap_for_test(Some(tight_cap));
    for sid in 0..96_u32 {
        let k = UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path("tenant/r4_same_shard_res.vortex", None),
            segment_id: sid,
        };
        let _ = file_cache.get_or_insert_unwrapped_segment(k, entry_bytes, || {
            Ok::<_, ()>(UnwrappedSegment {
                bytes: ByteBuffer::copy_from(vec![0xAB_u8; entry_bytes]),
            })
        });
    }
    let (res_before_flight, _) = file_cache.unwrapped_segments_accounted_bytes();
    assert!(
        res_before_flight > 0,
        "tight-cap fixture must hold live resident bytes"
    );
    let shard_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_unwrapped_segment_pause(Some(Arc::clone(&shard_pause)));
    let flight_key = UnwrappedSegmentKey {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path("tenant/r4_same_shard_flight.vortex", None),
        segment_id: 1_000,
    };
    let flight_actual_len = 1_536_usize;
    let flight_handle = tokio::task::spawn_blocking({
        let fc = Arc::clone(file_cache);
        move || {
            fc.get_or_insert_unwrapped_segment(flight_key, entry_bytes, || {
                Ok::<_, ()>(UnwrappedSegment {
                    bytes: ByteBuffer::copy_from(vec![0xCD_u8; flight_actual_len]),
                })
            })
        }
    });
    shard_pause.wait_leader_entered().await;
    // Start a 2nd distinct oversized key while 1st build + resident bytes are live.
    let second_key = UnwrappedSegmentKey {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path("tenant/r4_same_shard_second.vortex", None),
        segment_id: 2_000,
    };
    let second_outcome = file_cache
        .get_or_insert_unwrapped_segment(second_key, tight_cap + 1, || {
            Ok::<_, ()>(UnwrappedSegment {
                bytes: ByteBuffer::copy_from(vec![0xEF_u8; 64]),
            })
        })
        .expect("second key executes");
    assert!(
        matches!(second_outcome, CacheOutcome::Uncached(_)),
        "oversized second key must be refused while resident + in_flight stay under cap"
    );
    let (res_mid, inf_mid) = file_cache.unwrapped_segments_accounted_bytes();
    assert!(res_mid > 0 && inf_mid == entry_bytes);
    assert!(
        res_mid + inf_mid <= tight_cap,
        "resident ({res_mid}) + in_flight ({inf_mid}) must remain bounded under cap ({tight_cap})"
    );
    shard_pause.release();
    file_cache.set_unwrapped_segment_pause(None);
    let flight_outcome = flight_handle
        .await
        .expect("flight join")
        .expect("flight ok");
    let CacheOutcome::Cached(flight_entry) = flight_outcome else {
        panic!("first admitted build must commit to cache");
    };
    assert_eq!(
        flight_entry.retained_bytes(),
        flight_actual_len + std::mem::size_of::<UnwrappedSegment>(),
        "committed entry must reconcile charge from estimate to actual retained bytes"
    );
    drop(flight_entry);
    file_cache.clear();
    assert_eq!(
        file_cache.unwrapped_segments_accounted_bytes(),
        (0, 0),
        "clearing constrained shard must release all accounted bytes"
    );

    // R4 FIND-R12-02: Namespace refusal (ceiling = 0) with constrained execution pool
    // (< decoded length) MUST refuse BEFORE decode allocation (zero decode start,
    // zero retained allocation, expected refusal). Raising ONLY execution capacity
    // succeeds across V1, V2, and follower bindings with execution charge held
    // throughout live borrow and released on drop.
    file_cache.set_unwrapped_segments_cap_for_test(Some(0));
    let opened_big = open(big_bytes.to_vec());
    let (real_seg_id, real_uncompressed_len) = opened_big
        .footer()
        .layout()
        .depth_first_traversal()
        .flatten()
        .filter_map(|l| {
            let flat = l.as_opt::<vortex::layout::layouts::flat::Flat>()?;
            let uncomp = flat.zstd_uncompressed_len()?;
            Some((flat.segment_id(), uncomp))
        })
        .max_by_key(|&(_, uncomp)| uncomp)
        .expect("big_bytes must contain at least one Zstd-wrapped flat segment");
    let real_uncomp_usize = usize::try_from(real_uncompressed_len).expect("fits usize");
    assert!(
        real_uncomp_usize > 256,
        "expected Zstd-wrapped segment > 256 bytes, got {real_uncomp_usize}"
    );
    let real_seg_bytes = opened_big
        .segment_source()
        .request(real_seg_id)
        .await
        .expect("fetch real wrapped segment")
        .to_host_sync();
    let real_seg_identity = SegmentIdentity {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_path(big_path.as_ref(), None),
        segment_id: *real_seg_id,
    };
    let path_hash = *blake3::hash(big_path.as_ref().as_bytes()).as_bytes();

    // Corrupt 1 byte of the compressed payload: if decode starts before execution
    // admission, `zstd_unwrap_segment` returns a Zstd decompression error instead of
    // the typed memory-pool refusal.
    let mut corrupt_payload = real_seg_bytes.as_slice().to_vec();
    corrupt_payload[0] ^= 0xFF;
    let tagged_corrupt = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(corrupt_payload),
        real_seg_identity,
        path_hash,
    );
    let tight_exec_pool = RecordingMemoryPool::new(512);
    let refusal_attempt = VortexAttemptContext::new();
    refusal_attempt.bind(
        None,
        Some(
            Arc::clone(&tight_exec_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>
        ),
    );
    let unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: Arc::clone(file_cache),
        attempt: Arc::clone(&refusal_attempt),
    };
    let sync_refusal_err = vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment(
        &unwrapper,
        BufferHandle::new_host(tagged_corrupt.clone()),
        real_uncompressed_len,
    )
    .expect_err("sync unwrap under namespace refusal + tight execution pool must refuse");
    assert!(
        sync_refusal_err
            .to_string()
            .contains("query memory pool exhausted"),
        "sync unwrap must refuse BEFORE starting Zstd decode (got: {sync_refusal_err})"
    );
    assert_eq!(
        file_cache.unwrapped_segments_accounted_bytes(),
        (0, 0),
        "refused sync unwrap must retain zero cache bytes"
    );
    assert_eq!(tight_exec_pool.reserved(), 0);

    let async_refusal_err =
        vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment_async(
            &unwrapper,
            BufferHandle::new_host(tagged_corrupt),
            real_uncompressed_len,
        )
        .await
        .expect_err("async unwrap under namespace refusal + tight execution pool must refuse");
    assert!(
        async_refusal_err
            .to_string()
            .contains("query memory pool exhausted"),
        "async unwrap must refuse BEFORE starting Zstd decode (got: {async_refusal_err})"
    );
    assert_eq!(
        file_cache.unwrapped_segments_accounted_bytes(),
        (0, 0),
        "refused async unwrap must retain zero cache bytes"
    );
    assert_eq!(tight_exec_pool.reserved(), 0);

    // Real cold footer (`small_path`) and range-backed (`big_path`) scans under
    // namespace refusal + constrained execution pool (< decoded length) must fail
    // with typed memory refusal and retain zero bytes.
    for (label, target_path, target_bytes, target_schema) in [
        ("cold-range", &big_path, &big_bytes, big_batch.schema()),
        (
            "cold-footer",
            &small_path,
            &small_bytes,
            small_batch.schema(),
        ),
    ] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(target_path, *FIXTURE_TENANT);
        let constrained_pool = RecordingMemoryPool::new(16);
        let err = run_real_scan(
            target_path,
            target_bytes.len(),
            &target_schema,
            true,
            false,
            true,
            *FIXTURE_TENANT,
            Arc::clone(&constrained_pool),
        )
        .await
        .expect_err("constrained execution pool under namespace refusal must fail");
        assert!(
            err.to_string().contains("query memory pool exhausted")
                || err.to_string().contains("memory")
                || err.to_string().contains("Memory"),
            "{label}: expected memory refusal error, got: {err}"
        );
        assert_eq!(
            file_cache.unwrapped_segments_accounted_bytes(),
            (0, 0),
            "{label}: refused scan must retain zero cache bytes"
        );
        assert_eq!(
            constrained_pool.reserved(),
            0,
            "{label}: refused scan must release execution reservation"
        );
    }

    // Raise ONLY execution capacity (namespace cap still 0): live borrowed handle
    // retains the admitted execution charge until dropped, and V1, V2, and follower
    // bindings all return exact rows with execution charge observed.
    let ample_exec_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let ample_attempt = VortexAttemptContext::new();
    ample_attempt.bind(
        None,
        Some(
            Arc::clone(&ample_exec_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>
        ),
    );
    let ample_unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: Arc::clone(file_cache),
        attempt: Arc::clone(&ample_attempt),
    };
    let tagged_real =
        SegmentExternalOwner::tag_buffer(real_seg_bytes, real_seg_identity, path_hash);
    let borrowed_sync = vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment(
        &ample_unwrapper,
        BufferHandle::new_host(tagged_real.clone()),
        real_uncompressed_len,
    )
    .expect("ample execution pool admits sync uncached unwrap");
    assert!(
        ample_exec_pool.reserved() >= usize::try_from(real_uncompressed_len).expect("usize"),
        "sync uncached borrow must hold execution charge throughout live borrow"
    );
    drop(borrowed_sync);
    assert_eq!(
        ample_exec_pool.reserved(),
        0,
        "dropping sync borrowed handle must release execution charge"
    );
    let borrowed_async = vortex::layout::layouts::flat::SegmentUnwrapCache::unwrap_segment_async(
        &ample_unwrapper,
        BufferHandle::new_host(tagged_real),
        real_uncompressed_len,
    )
    .await
    .expect("ample execution pool admits async uncached unwrap");
    assert!(
        ample_exec_pool.reserved() >= usize::try_from(real_uncompressed_len).expect("usize"),
        "async uncached borrow must hold execution charge throughout live borrow"
    );
    drop(borrowed_async);
    assert_eq!(
        ample_exec_pool.reserved(),
        0,
        "dropping async borrowed handle must release execution charge"
    );

    for (label, scan_v2, follower) in [
        ("V2-refusal-ok", true, false),
        ("V1-refusal-ok", false, false),
        ("follower-refusal-ok", true, true),
    ] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(&big_path, *FIXTURE_TENANT);
        let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let rows_refused: usize = run_real_scan(
            &big_path,
            big_bytes.len(),
            &big_batch.schema(),
            scan_v2,
            follower,
            true,
            *FIXTURE_TENANT,
            Arc::clone(&refusal_pool),
        )
        .await
        .unwrap_or_else(|e| panic!("{label}: namespace refusal with ample pool failed: {e}"))
        .iter()
        .map(RecordBatch::num_rows)
        .sum();
        assert_eq!(rows_refused, 20_000, "{label}: exact rows");
        assert!(
            refusal_pool.peak() > 0,
            "{label}: namespace refusal must charge unwrapped segment bytes against query MemoryPool (peak={})",
            refusal_pool.peak()
        );
        assert_eq!(
            refusal_pool.reserved(),
            0,
            "{label}: execution reservation must return to zero after scan drops"
        );
    }
    file_cache.set_unwrapped_segments_cap_for_test(None);
}
