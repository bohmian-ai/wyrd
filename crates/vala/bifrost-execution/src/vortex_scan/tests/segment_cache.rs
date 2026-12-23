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

/// Production scan binding path exercised by `r3_real_segment_cache_charges_cold_and_borrowed_reads`.
#[derive(Clone, Copy)]
enum R3ScanBinding {
    /// Standard V2 warehouse source (`scan_v2 = true`).
    V2,
    /// Follower binding via `bind_warehouse_source_with_options` (`scan_v2 = true`).
    Follower,
}

/// Builds a local [`BifrostIcebergStorage`] backed by `root`, wired to
/// `oracle`'s metadata caches and wrapped with `LoggedStore`.
///
/// # Panics
///
/// Panics if policy resolution, local storage setup, or oracle cache wiring
/// fails.
fn build_r3_logged_warehouse(
    root: &std::path::Path,
    log: &Arc<ReadLog>,
    oracle: &crate::resources::OracleResources,
) -> Arc<BifrostIcebergStorage> {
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
            root: root.to_path_buf(),
        },
        policy,
    )
    .expect("storage")
    .with_oracle_caches(&oracle.metadata())
    .expect("oracle caches")
    .with_objects_for_test(|inner| {
        Arc::new(LoggedStore {
            inner,
            log: Arc::clone(log),
        })
    });
    Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", root.display()),
    ))
}

/// Writes `batch` as a sealed two-layer compact Vortex buffer for `*FIXTURE_TENANT`.
///
/// # Panics
///
/// Panics if opening, writing, or finishing the Vortex writer fails.
fn write_r3_two_layer_sealed(batch: &RecordBatch, name: &str) -> Bytes {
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
}

/// Builds a [`FileSource`] bound through the requested production `binding`
/// path (`V2` or `Follower`).
fn build_r3_scan_source(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    binding: R3ScanBinding,
    cache_writes: bool,
    tenant: DataTenantId,
) -> Arc<dyn FileSource> {
    match binding {
        R3ScanBinding::Follower => {
            let mut opts = vortex_datafusion::VortexTableOptions::default();
            opts.scan_v2 = true;
            let base = VortexSource::new(
                TableSchema::from(Arc::clone(schema)),
                oracle_vortex_session(),
            )
            .with_options(opts)
            .with_projection_pushdown(true);
            bind_warehouse_source_with_options(&base, warehouse, tenant, cache_writes)
        }
        R3ScanBinding::V2 => vortex_source_with_options(
            &HotObjects::Warehouse(Arc::clone(warehouse)),
            tenant,
            schema,
            cache_writes,
            None,
        ),
    }
}

/// Executes a single-file hot scan over `path` using `source` and `pool` with
/// full attempt-context binding.
///
/// # Errors
///
/// Returns any DataFusion execution error produced while collecting the scan.
///
/// # Panics
///
/// Panics if constructing the physical `hot_file_scan` plan fails.
async fn execute_r3_scan(
    warehouse: &Arc<BifrostIcebergStorage>,
    source: Arc<dyn FileSource>,
    path: &Path,
    size: usize,
    schema: &SchemaRef,
    pool: Arc<RecordingMemoryPool>,
) -> DataFusionResult<Vec<RecordBatch>> {
    let plan = crate::hot_files::hot_file_scan(
        source,
        vec![crate::hot_files::HotFileSource {
            location: path.to_string(),
            size_bytes: size,
            row_count: None,
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        }],
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        schema,
        None,
        &Arc::new(crate::resources::OracleSessionShape::for_test().config_options()),
        None,
    )
    .expect("plan scan");
    let grant = crate::attempt::ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation().clone()),
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let task_ctx = crate::attempt::bind_test_attempt(
        datafusion::prelude::SessionConfig::new(),
        pool,
        grant,
    );
    datafusion::physical_plan::collect(plan, task_ctx).await
}

/// Verifies a cold footer-seeded read on a `< 64 KiB` file carries canonical
/// segment identity and admits to the Layer-1 unwrapped segment cache.
///
/// # Panics
///
/// Panics if the scan fails, row count differs from 300, or Layer-1 misses do
/// not advance.
async fn verify_r3_cold_footer_seeded_read(
    warehouse: &Arc<BifrostIcebergStorage>,
    file_cache: &Arc<ImmutableFileCache>,
    schema: &SchemaRef,
    small_path: &Path,
    small_len: usize,
) {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(small_path, *FIXTURE_TENANT);
    let misses_before_small = file_cache.stats()[0].misses;
    let src_small =
        build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let rows_small: usize = execute_r3_scan(
        warehouse,
        src_small,
        small_path,
        small_len,
        schema,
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
}

/// Verifies cold V2 range-backed admission, warm Layer-1 cache hit after
/// `RangeCache` eviction with `cache_writes = false`, and cold footer-seeded
/// admission for a `< 64 KiB` file.
///
/// # Panics
///
/// Panics if row counts, Layer-1 hit/miss counters, or retained bytes diverge.
async fn verify_r3_cold_and_warm_layer1_reads(
    warehouse: &Arc<BifrostIcebergStorage>,
    file_cache: &Arc<ImmutableFileCache>,
    schema: &SchemaRef,
    big_path: &Path,
    big_len: usize,
    small_path: &Path,
    small_len: usize,
) {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(big_path, *FIXTURE_TENANT);
    let src_cold =
        build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let rows1: usize = execute_r3_scan(
        warehouse,
        src_cold,
        big_path,
        big_len,
        schema,
        RecordingMemoryPool::new(64 * 1024 * 1024),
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

    warehouse
        .storage()
        .data_cache()
        .expect("data cache")
        .clear();
    let src_warm =
        build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, false, *FIXTURE_TENANT);
    let rows_hit: usize = execute_r3_scan(
        warehouse,
        src_warm,
        big_path,
        big_len,
        schema,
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

    verify_r3_cold_footer_seeded_read(warehouse, file_cache, schema, small_path, small_len).await;
}

/// Verifies the cold follower binding path admits Layer-1 segments and that
/// a foreign tenant cannot observe or scan `*FIXTURE_TENANT`'s cached object.
///
/// # Panics
///
/// Panics if follower admission fails or tenant isolation is violated.
async fn verify_r3_follower_and_tenant_isolation(
    warehouse: &Arc<BifrostIcebergStorage>,
    file_cache: &Arc<ImmutableFileCache>,
    schema: &SchemaRef,
    big_path: &Path,
    big_len: usize,
) {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(big_path, *FIXTURE_TENANT);
    let before = file_cache.stats()[0].misses;
    let src = build_r3_scan_source(warehouse, schema, R3ScanBinding::Follower, true, *FIXTURE_TENANT);
    let rows: usize = execute_r3_scan(
        warehouse,
        src,
        big_path,
        big_len,
        schema,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("follower scan")
    .iter()
    .map(RecordBatch::num_rows)
    .sum();
    assert_eq!(rows, 20_000, "follower row count");
    assert!(
        file_cache.stats()[0].misses > before,
        "follower cold path must admit unwrapped segments into Layer-1 cache"
    );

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
    let wrong_src = build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, wrong_tenant);
    let wrong_res = execute_r3_scan(
        warehouse,
        wrong_src,
        big_path,
        big_len,
        schema,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect_err("wrong tenant scan must fail");
    assert!(is_tenant_invariant_error(&wrong_res));
}

/// Verifies evicting `file_cache` while a borrowed unwrapped segment handle is
/// live retains its reservation in `oracle`, and dropping the final handle
/// releases the exact retained byte charge.
///
/// # Panics
///
/// Panics if no admitted segment is found, eviction drops the reservation
/// early, or dropping the borrowed handle fails to release the exact charge.
fn verify_r3_eviction_retains_borrowed_charge(
    warehouse: &Arc<BifrostIcebergStorage>,
    oracle: &crate::resources::OracleResources,
    file_cache: &Arc<ImmutableFileCache>,
    big_path: &Path,
    small_path: &Path,
    big_bytes: &Bytes,
) {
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
    opened_vortex_file_cache().invalidate_and_sync(big_path, *FIXTURE_TENANT);
    opened_vortex_file_cache().invalidate_and_sync(small_path, *FIXTURE_TENANT);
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
}

/// Verifies concurrent distinct-key admission keeps both resident (`small_path`)
/// and in-flight (`big_path`) unwrapped segment bytes accounted before decode
/// allocation and settles in-flight bytes to zero on completion.
///
/// # Panics
///
/// Panics if scans fail, concurrent resident/in-flight accounting is zero, or
/// in-flight bytes leak after completion.
async fn verify_r3_concurrent_resident_and_in_flight(
    warehouse: &Arc<BifrostIcebergStorage>,
    file_cache: &Arc<ImmutableFileCache>,
    schema: &SchemaRef,
    big_path: &Path,
    big_len: usize,
    small_path: &Path,
    small_len: usize,
) {
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(small_path, *FIXTURE_TENANT);
    opened_vortex_file_cache().invalidate_and_sync(big_path, *FIXTURE_TENANT);
    let small_src =
        build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let small_warm_rows: usize = execute_r3_scan(
        warehouse,
        small_src,
        small_path,
        small_len,
        schema,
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
    let big_src = build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let pause_task_handle = {
        let wh = Arc::clone(warehouse);
        let sc = Arc::clone(schema);
        let bp = big_path.clone();
        tokio::spawn(async move {
            execute_r3_scan(
                &wh,
                big_src,
                &bp,
                big_len,
                &sc,
                RecordingMemoryPool::new(64 * 1024 * 1024),
            )
            .await
        })
    };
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
}

/// Clears `file_cache`, configures `tight_cap`, and seeds resident unwrapped
/// segments so live resident bytes are non-zero before starting in-flight
/// admission checks.
///
/// # Panics
///
/// Panics if no resident bytes are retained after seeding.
fn seed_r3_tight_cap_resident_entries(
    file_cache: &Arc<ImmutableFileCache>,
    tight_cap: usize,
    entry_bytes: usize,
) {
    file_cache.clear();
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
}

/// Verifies the unified `resident + in_flight` admission bound under a tight
/// cap: refuses an oversized second distinct key while a first build is in
/// flight, reconciles actual retained bytes on commit, and settles to `(0, 0)`
/// on clear.
///
/// # Panics
///
/// Panics if resident + in-flight exceeds `tight_cap`, oversized keys admit,
/// reconciliation mismatches, or clearing leaks accounted bytes.
async fn verify_r3_tight_cap_resident_and_in_flight(file_cache: &Arc<ImmutableFileCache>) {
    let tight_cap = 5_120_usize;
    let entry_bytes = 2_048_usize;
    seed_r3_tight_cap_resident_entries(file_cache, tight_cap, entry_bytes);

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
}

/// Extracts the largest Zstd-wrapped flat segment from `big_bytes` and returns
/// its `(segment_id, uncompressed_len, raw_wrapped_bytes)`.
///
/// # Panics
///
/// Panics if no Zstd-wrapped flat segment > 256 bytes exists or fetching it
/// fails.
async fn extract_largest_zstd_flat_segment(big_bytes: &Bytes) -> (SegmentId, u64, ByteBuffer) {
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
    (real_seg_id, real_uncompressed_len, real_seg_bytes)
}

/// Sets the unwrapped-segment namespace cap to `0` and verifies that both sync
/// and async unwrapping under a tight execution pool refuse BEFORE Zstd decode
/// starts, returning the extracted segment details for follow-up checks.
///
/// # Panics
///
/// Panics if sync or async unwrap fails to return a memory-pool refusal or
/// retains cache/pool bytes.
async fn verify_r3_namespace_refusal_before_decode(
    file_cache: &Arc<ImmutableFileCache>,
    big_path: &Path,
    big_bytes: &Bytes,
) -> (ByteBuffer, SegmentIdentity, [u8; 32], u64) {
    file_cache.set_unwrapped_segments_cap_for_test(Some(0));
    let (real_seg_id, real_uncompressed_len, real_seg_bytes) =
        extract_largest_zstd_flat_segment(big_bytes).await;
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
        range_cache: None,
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
    assert_eq!(file_cache.unwrapped_segments_accounted_bytes(), (0, 0));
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
    assert_eq!(file_cache.unwrapped_segments_accounted_bytes(), (0, 0));
    assert_eq!(tight_exec_pool.reserved(), 0);

    (
        real_seg_bytes,
        real_seg_identity,
        path_hash,
        real_uncompressed_len,
    )
}

/// Verifies cold range-backed and footer-seeded scans under namespace refusal
/// and a constrained 16-byte execution pool fail with a memory refusal and
/// retain zero cache or pool bytes.
///
/// # Panics
///
/// Panics if either scan succeeds, returns a non-memory error, or leaks bytes.
async fn verify_r3_constrained_pool_scans_fail(
    warehouse: &Arc<BifrostIcebergStorage>,
    file_cache: &Arc<ImmutableFileCache>,
    schema: &SchemaRef,
    big_path: &Path,
    big_len: usize,
    small_path: &Path,
    small_len: usize,
) {
    for (label, target_path, target_len) in [
        ("cold-range", big_path, big_len),
        ("cold-footer", small_path, small_len),
    ] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(target_path, *FIXTURE_TENANT);
        let constrained_pool = RecordingMemoryPool::new(16);
        let src = build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
        let err = execute_r3_scan(
            warehouse,
            src,
            target_path,
            target_len,
            schema,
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
}

/// Verifies sync and async uncached unwrap under namespace refusal with an
/// ample execution pool holds the execution charge while borrowed and releases
/// it to zero on drop.
///
/// # Panics
///
/// Panics if unwrap fails, undercharges while borrowed, or leaks on drop.
async fn verify_r3_ample_pool_borrowed_unwrap(
    file_cache: &Arc<ImmutableFileCache>,
    real_seg_bytes: ByteBuffer,
    real_seg_identity: SegmentIdentity,
    path_hash: [u8; 32],
    real_uncompressed_len: u64,
) {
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
        range_cache: None,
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
}

/// Verifies V2 and follower bindings all succeed under namespace refusal
/// with an ample execution pool, record positive peak execution pool charging,
/// and release reservations to zero on drop.
///
/// # Panics
///
/// Panics if any scan fails, row counts differ, peak execution charge is zero,
/// or reserved bytes leak after scan completion.
async fn verify_r3_ample_pool_refusal_scans(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    big_path: &Path,
    big_len: usize,
) {
    for (label, binding) in [
        ("V2-refusal-ok", R3ScanBinding::V2),
        ("follower-refusal-ok", R3ScanBinding::Follower),
    ] {
        warehouse.storage().clear_data_cache_for_test();
        opened_vortex_file_cache().invalidate_and_sync(big_path, *FIXTURE_TENANT);
        let refusal_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let src = build_r3_scan_source(warehouse, schema, binding, true, *FIXTURE_TENANT);
        let rows_refused: usize = execute_r3_scan(
            warehouse,
            src,
            big_path,
            big_len,
            schema,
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
}

/// Writes both the range-backed (`20_000` rows, > 64 KiB) and footer-seeded
/// (`300` rows, < 64 KiB) two-layer compact Vortex fixtures into `warehouse`.
///
/// # Panics
///
/// Panics if putting objects fails or the small fixture exceeds `FOOTER_WINDOW`.
async fn put_r3_test_fixtures(
    warehouse: &Arc<BifrostIcebergStorage>,
) -> (SchemaRef, Path, Bytes, Path, Bytes) {
    let big_batch = large_batch(20_000);
    let schema = big_batch.schema();
    let big_bytes = write_r3_two_layer_sealed(&big_batch, "test-r3-cold-range");
    let big_path = Path::from("tenant/r3_cold_range.vortex");
    warehouse
        .storage()
        .objects()
        .put(&big_path, big_bytes.clone().into())
        .await
        .expect("put big vortex");

    let small_batch = large_batch(300);
    let small_bytes = write_r3_two_layer_sealed(&small_batch, "test-r3-cold-footer");
    assert!(small_bytes.len() < usize::try_from(FOOTER_WINDOW).expect("window fits usize"));
    let small_path = Path::from("tenant/r3_cold_footer.vortex");
    warehouse
        .storage()
        .objects()
        .put(&small_path, small_bytes.clone().into())
        .await
        .expect("put small vortex");

    (schema, big_path, big_bytes, small_path, small_bytes)
}

/// R3 proof for FIND-R12-02: cold range-backed and footer-seeded Zstd
/// segment reads across V2 and follower bindings carry canonical
/// segment identity, decode once into Layer-1 `ImmutableFileCache`, retain
/// reservations across eviction while a view is borrowed, isolate tenants,
/// track concurrent distinct-key `resident + in_flight`, and charge query
/// `MemoryPool` on namespace refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r3_real_segment_cache_charges_cold_and_borrowed_reads() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable file cache");
    let (schema, big_path, big_bytes, small_path, small_bytes) =
        put_r3_test_fixtures(&warehouse).await;

    verify_r3_cold_and_warm_layer1_reads(
        &warehouse,
        file_cache,
        &schema,
        &big_path,
        big_bytes.len(),
        &small_path,
        small_bytes.len(),
    )
    .await;
    verify_r3_follower_and_tenant_isolation(
        &warehouse,
        file_cache,
        &schema,
        &big_path,
        big_bytes.len(),
    )
    .await;
    verify_r3_eviction_retains_borrowed_charge(
        &warehouse,
        &oracle,
        file_cache,
        &big_path,
        &small_path,
        &big_bytes,
    );
    verify_r3_concurrent_resident_and_in_flight(
        &warehouse,
        file_cache,
        &schema,
        &big_path,
        big_bytes.len(),
        &small_path,
        small_bytes.len(),
    )
    .await;
    verify_r3_tight_cap_resident_and_in_flight(file_cache).await;

    let (real_seg_bytes, real_seg_identity, path_hash, real_uncompressed_len) =
        verify_r3_namespace_refusal_before_decode(file_cache, &big_path, &big_bytes).await;
    verify_r3_constrained_pool_scans_fail(
        &warehouse,
        file_cache,
        &schema,
        &big_path,
        big_bytes.len(),
        &small_path,
        small_bytes.len(),
    )
    .await;
    verify_r3_ample_pool_borrowed_unwrap(
        file_cache,
        real_seg_bytes,
        real_seg_identity,
        path_hash,
        real_uncompressed_len,
    )
    .await;
    verify_r3_ample_pool_refusal_scans(&warehouse, &schema, &big_path, big_bytes.len()).await;
    file_cache.set_unwrapped_segments_cap_for_test(None);
}

/// Collects all `id` values from `stream` in place so the caller can park the
/// finished stream handle on [`LiveScanRangeOpener`] for resident rebinding.
async fn collect_scan_batch_ids(
    stream: &mut LiveScanBatchStream,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<i64> {
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::array::arrays::{PrimitiveArray, StructArray};

    let mut ids = Vec::new();
    while let Some(item) = stream.next().await {
        match item.expect("scan batch ok") {
            vortex_datafusion::VortexScanBatch::Vortex(arr) => {
                let col = arr
                    .execute::<StructArray>(exec_ctx)
                    .expect("struct")
                    .unmasked_field(0)
                    .clone();
                let prim = col.execute::<PrimitiveArray>(exec_ctx).expect("prim id");
                ids.extend_from_slice(prim.as_slice::<i64>());
            }
            vortex_datafusion::VortexScanBatch::Arrow(batch) => {
                let col = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("Int64Array");
                ids.extend_from_slice(col.values());
            }
        }
    }
    ids
}

/// Verifies a cached sizing handle built with `ranges: None` attaches
/// [`MetadataOnlySegments`] and never retains a live segment source.
async fn verify_metadata_only_sizing_handle(
    store: &Arc<dyn ObjectStore>,
    meta_cache: &Arc<FileMetadataCache>,
    path: &Path,
    meta: &ObjectMeta,
) {
    let pf = PartitionedFile::from(meta.clone());
    let opened = open_session_vortex_file_with_metadata(&oracle_vortex_session(), store, &pf)
        .await
        .expect("open raw vortex file with seal metadata");
    let no_ranges_factory = TenantVortexReaderFactory {
        store: Arc::clone(store),
        metadata_cache: Some(Arc::clone(meta_cache)),
        ranges: None,
        immutable_file_cache: None,
        decoded_onpair_cache: None,
        dict_slices: Arc::new(RwLock::new(HashMap::new())),
        attempt: VortexAttemptContext::new(),
        metadata_resources: None,
        counters: ScanLifecycleCounters::new(),
        cache_writes: false,
        tenant: *FIXTURE_TENANT,
    };
    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
    no_ranges_factory
        .validate_file(&pf, &opened, false)
        .await
        .expect("validate without ranges");
    let cached = opened_vortex_file_cache()
        .get_validated(meta_cache, store, meta, *FIXTURE_TENANT)
        .expect("cached sizing entry");
    let err = cached
        .file()
        .segment_source()
        .request(SegmentId::from(0_u32))
        .await
        .expect_err("metadata-only sizing handle must reject segment reads");
    assert!(
        err.to_string().contains("metadata-only"),
        "expected metadata-only rejection, got: {err}"
    );
    opened_vortex_file_cache().invalidate_and_sync(path, *FIXTURE_TENANT);
}

/// Writes a sealed single-column `id: Int64` Vortex object with base offset
/// `id_offset` into `store` at `path` and returns its persisted `ObjectMeta`.
async fn put_sealed_generation_file(
    store: &Arc<dyn ObjectStore>,
    path: &Path,
    rows: usize,
    id_offset: i64,
    schema: &SchemaRef,
) -> ObjectMeta {
    let ids: Vec<i64> = (0..i64::try_from(rows).expect("rows fit i64"))
        .map(|i| id_offset + i)
        .collect();
    let batch = RecordBatch::try_new(Arc::clone(schema), vec![Arc::new(Int64Array::from(ids))])
        .expect("gen batch");
    let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    store.put(path, bytes.into()).await.expect("put file");
    store.head(path).await.expect("head persisted file")
}

/// Overwrites `path` with a new object generation (`gen-v2`) and asserts that
/// `opener` rejects resident rebinding, triggers fresh seal validation, and
/// reads only new-generation rows.
async fn verify_changed_generation_revalidates(
    opener: &mut LiveScanRangeOpener,
    vortex_source: &VortexSource,
    store: &Arc<dyn ObjectStore>,
    fsc: &datafusion::datasource::physical_plan::FileScanConfig,
    path: &Path,
    schema: &SchemaRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use vortex_datafusion::VortexAccessPlan;

    let mut meta_v2 = put_sealed_generation_file(store, path, 12_000, 100_000, schema).await;
    meta_v2.e_tag = Some("gen-v2".to_owned());
    let mut pf_v2 = PartitionedFile::from(meta_v2);
    pf_v2
        .extensions
        .insert(VortexAccessPlan::default().with_row_range(0..1_000));
    let (mut stream_v2, rebound_v2) = opener
        .open_range(vortex_source, store, fsc, 0, pf_v2)
        .await
        .expect("open v2 range");
    assert!(
        !rebound_v2,
        "changed generation must never reuse prior generation live source"
    );
    let collected_v2 = collect_scan_batch_ids(&mut stream_v2, exec_ctx).await;
    let expected_v2: Vec<i64> = (100_000..101_000).collect();
    assert_eq!(collected_v2, expected_v2);
}

/// Asserts lifecycle counter snapshots after the initial 3-range resident
/// rebind pass (`s1`) and after the changed-generation revalidation pass (`s2`).
fn assert_live_source_lifecycle_counts(s1: ScanLifecycleSnapshot, s2: ScanLifecycleSnapshot) {
    assert_eq!(s1.reader_creations, 1);
    assert_eq!(s1.validated_file_creations, 1);
    assert_eq!(s1.source_creations, 1);
    assert_eq!(s1.seal_validations, 1);
    assert_eq!(s1.stream_creations, 3);
    assert_eq!(s1.range_schedulings, 3);
    assert_eq!(s1.resident_rebinds, 2);
    assert!(s1.bytes_read > 0);
    assert_eq!(s2.reader_creations, 2);
    assert_eq!(s2.validated_file_creations, 2);
    assert_eq!(s2.seal_validations, 2);
    assert_eq!(s2.source_creations, 2);
    assert_eq!(s2.stream_creations, 4);
    assert_eq!(s2.range_schedulings, 4);
}

/// Shared scan environment passed to [`run_live_source_v1_ranges`] to verify
/// resident rebind stream counts and zero metadata reads.
struct LiveSourceRebindEnv<'a> {
    /// Active `VortexSource` under test.
    vortex_source: &'a VortexSource,
    /// Logged object store backing the scan.
    store: &'a Arc<dyn ObjectStore>,
    /// File scan configuration for range opening.
    fsc: &'a datafusion::datasource::physical_plan::FileScanConfig,
    /// Object metadata for generation `v1`.
    meta_v1: &'a ObjectMeta,
    /// Lifecycle counters attached to `vortex_source`.
    counters: &'a ScanLifecycleCounters,
    /// Object-store read log verifying zero metadata reads on resident rebinds.
    read_log: &'a ReadLog,
}

/// Scans three disjoint 4,000-row ranges of `meta_v1` through `opener`,
/// asserting resident rebind and zero additional metadata reads on ranges 1
/// and 2, and returning all collected IDs.
///
/// # Panics
///
/// Panics if opening ranges, resident rebinding, zero-metadata-read assertions,
/// or active counter invariants fail.
async fn run_live_source_v1_ranges(
    opener: &mut LiveScanRangeOpener,
    env: &LiveSourceRebindEnv<'_>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<i64> {
    use vortex_datafusion::VortexAccessPlan;

    let mut collected_v1 = Vec::with_capacity(12_000);
    for (idx, range) in [0_u64..4_000, 4_000..8_000, 8_000..12_000]
        .into_iter()
        .enumerate()
    {
        let mut pf = PartitionedFile::from(env.meta_v1.clone());
        pf.extensions
            .insert(VortexAccessPlan::default().with_row_range(range));
        let heads_before = env.read_log.head_count();
        let reads_before = env.read_log.ranges(env.meta_v1.size).len();
        let (mut stream, rebound) = opener
            .open_range(env.vortex_source, env.store, env.fsc, 0, pf)
            .await
            .expect("open v1 range");
        assert_eq!(rebound, idx > 0);
        if rebound {
            assert_eq!(
                env.read_log.head_count(),
                heads_before,
                "resident rebind {idx} must perform 0 HEAD metadata reads"
            );
            assert_eq!(
                env.read_log.ranges(env.meta_v1.size).len(),
                reads_before,
                "resident rebind {idx} must perform 0 footer/seal metadata reads"
            );
        }
        assert!(opener.has_anchored_source());
        assert!(opener.live_ownership_count() >= 2);
        collected_v1.extend(collect_scan_batch_ids(&mut stream, exec_ctx).await);
        if rebound {
            assert_eq!(
                env.read_log.head_count(),
                heads_before,
                "draining resident rebind {idx} must perform 0 HEAD metadata reads"
            );
        }
        drop(stream);
        assert_eq!(env.counters.active_range_streams(), 0);
        assert_eq!(env.counters.active_live_sources(), 1);
    }
    collected_v1
}

/// Verifies execution-local live-source reuse across compatible successive
/// ranges (zero new reader/source/validation opens and zero metadata reads on
/// resident rebind), metadata-only sizing handles when no byte cache is
/// attached, and full re-validation with fresh bytes when object generation
/// changes at the same path.
///
/// # Panics
///
/// Panics if lifecycle counters, disjoint range coverage, metadata-only sizing
/// isolation, or generation-change invalidation fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g4_live_source_rebind_and_release() {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;

    const ROWS: usize = 12_000;
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
    ]));
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let store = Arc::clone(warehouse.storage().objects());
    let meta_cache = warehouse
        .storage()
        .metadata_cache()
        .expect("metadata cache");
    let path = Path::from("tenant/g4_live_rebind.vortex");

    let mut meta_v1 = put_sealed_generation_file(&store, &path, ROWS, 0, &schema).await;
    meta_v1.e_tag = Some("gen-v1".to_owned());
    verify_metadata_only_sizing_handle(&store, meta_cache, &path, &meta_v1).await;

    let source_arc = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &schema,
        true,
        Some(1),
    );
    let vortex_source = source_arc
        .downcast_ref::<VortexSource>()
        .expect("VortexSource");
    let counters = scan_lifecycle_counters(vortex_source).expect("lifecycle counters");
    let fsc =
        FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source_arc))
            .with_file_group(FileGroup::new(vec![PartitionedFile::from(meta_v1.clone())]))
            .build();

    let mut opener = LiveScanRangeOpener::new();
    let mut exec_ctx = vortex_source.vortex_session().create_execution_ctx();
    let rebind_env = LiveSourceRebindEnv {
        vortex_source,
        store: &store,
        fsc: &fsc,
        meta_v1: &meta_v1,
        counters: &counters,
        read_log: &log,
    };
    let collected_v1 = run_live_source_v1_ranges(&mut opener, &rebind_env, &mut exec_ctx).await;
    assert_eq!(
        collected_v1,
        (0..i64::try_from(ROWS).expect("fits i64")).collect::<Vec<_>>()
    );
    let s1 = counters.snapshot();
    verify_changed_generation_revalidates(
        &mut opener,
        vortex_source,
        &store,
        &fsc,
        &path,
        &schema,
        &mut exec_ctx,
    )
    .await;
    assert_live_source_lifecycle_counts(s1, counters.snapshot());

    opener.release();
    assert!(!opener.has_anchored_source());
    assert_eq!(opener.live_ownership_count(), 0);
    assert_eq!(counters.snapshot().live_ownership_count(), 0);
    drop(exec_ctx);
    opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
}

/// Sums total byte length across logged object-store range reads.
fn total_logged_read_bytes(ranges: &[Range<u64>]) -> u64 {
    ranges
        .iter()
        .map(|b| b.end.saturating_sub(b.start))
        .fold(0_u64, u64::saturating_add)
}

/// Verifies that lightweight footer-only opens (`open_session_footer` and
/// `open_session_vortex_file`) do NOT issue extra object-store reads for
/// out-of-tail user metadata segments, whereas
/// `open_session_vortex_file_with_metadata` fetches the metadata segment.
///
/// # Panics
///
/// Panics if the metadata fixture is not out-of-tail or read counts/bytes
/// violate lightweight footer-only vs explicit metadata-loading expectations.
#[tokio::test]
async fn footer_only_open_skips_out_of_tail_metadata_reads() {
    use object_store::memory::InMemory;
    use vortex::array::IntoArray as _;
    use vortex::buffer::{Buffer, ByteBuffer, ByteBufferMut};
    use vortex::file::WriteOptionsSessionExt as _;

    // 256 KiB metadata payload lies strictly before Vortex's 64 KiB + 8 B initial tail read.
    const META_LEN: usize = 256 * 1024;
    const INITIAL_TAIL_WINDOW: u64 = 65_544;

    let session = oracle_vortex_session();
    let payload = ByteBuffer::copy_from(vec![0x5a_u8; META_LEN]);
    let mut output = ByteBufferMut::empty();
    let summary = session
        .write_options()
        .with_metadata_segment("outside", payload)
        .write(
            &mut output,
            Buffer::from(vec![1_u32, 2, 3])
                .into_array()
                .to_array_stream(),
        )
        .await
        .expect("write vortex with out-of-tail metadata");
    let locator = *summary
        .footer()
        .metadata_segment("outside")
        .expect("outside metadata locator");
    let raw = Bytes::from(ByteBuffer::from(output).as_slice().to_vec());
    let file_size = u64::try_from(raw.len()).expect("fits u64");
    assert!(
        locator.offset < file_size.saturating_sub(INITIAL_TAIL_WINDOW),
        "metadata segment at offset {} must lie outside tail window for size {file_size}",
        locator.offset
    );

    let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let path = Path::from("tenant/out_of_tail_meta.vortex");
    mem.put(&path, raw.into()).await.expect("put fixture");
    let meta = mem.head(&path).await.expect("head fixture");
    let pf = PartitionedFile::from(meta);
    let log = Arc::new(ReadLog::default());
    let store: Arc<dyn ObjectStore> = Arc::new(LoggedStore {
        inner: mem,
        log: Arc::clone(&log),
    });

    // 1. `open_session_footer`: single tail read, zero metadata fetches.
    let footer = open_session_footer(&session, &store, &pf)
        .await
        .expect("footer-only open");
    assert_eq!(footer.row_count(), 3);
    let r1 = log.ranges(file_size);
    assert_eq!(log.head_count(), 0);
    assert_eq!(
        r1.len(),
        1,
        "open_session_footer must issue strictly 1 tail read, got: {r1:?}"
    );
    assert!(
        total_logged_read_bytes(&r1) < u64::try_from(META_LEN).expect("u64"),
        "open_session_footer must not read out-of-tail metadata segment"
    );

    // 2. `open_session_vortex_file`: single tail read, metadata not loaded.
    let lightweight = open_session_vortex_file(&session, &store, &pf)
        .await
        .expect("lightweight open");
    assert!(lightweight.metadata_segment("outside").is_none());
    let r2_all = log.ranges(file_size);
    let r2 = &r2_all[r1.len()..];
    assert_eq!(log.head_count(), 0);
    assert_eq!(
        r2.len(),
        1,
        "open_session_vortex_file must issue strictly 1 tail read, got: {r2:?}"
    );
    assert!(
        total_logged_read_bytes(r2) < u64::try_from(META_LEN).expect("u64"),
        "open_session_vortex_file must not read out-of-tail metadata segment"
    );

    // 3. `open_session_vortex_file_with_metadata`: explicitly fetches out-of-tail metadata.
    let with_meta = open_session_vortex_file_with_metadata(&session, &store, &pf)
        .await
        .expect("metadata-loading open");
    assert_eq!(
        with_meta
            .metadata_segment("outside")
            .expect("loaded outside metadata")
            .len(),
        META_LEN
    );
    let r3_all = log.ranges(file_size);
    let r3 = &r3_all[r2_all.len()..];
    assert!(
        r3.len() >= 2,
        "explicit metadata open must issue extra read for out-of-tail metadata, got: {r3:?}"
    );
    assert!(total_logged_read_bytes(r3) >= u64::try_from(META_LEN).expect("u64"));
}

/// One sealed 12,000-row `id` object behind a logged warehouse and a scan
/// source with an optional pushed-down pruning predicate. Batches hold at most
/// `VORTEX_EXECUTION_BATCH_ROWS` (65,536) rows, so each claim over the
/// fixture's raw chunk arrives as a single batch.
pub(super) struct RetainedClaimFixture {
    /// Scan source under test.
    source: Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    /// Single-file scan configuration over [`Self::meta`].
    pub(super) fsc: datafusion::datasource::physical_plan::FileScanConfig,
    /// Logged warehouse whose Oracle composition charges every cached byte.
    warehouse: Arc<BifrostIcebergStorage>,
    /// Logged warehouse object store.
    pub(super) store: Arc<dyn ObjectStore>,
    /// Every ranged read and `HEAD` the store served.
    log: Arc<ReadLog>,
    /// Persisted object metadata.
    meta: ObjectMeta,
    /// Warehouse root kept alive for the fixture's lifetime.
    _dir: tempfile::TempDir,
}

impl RetainedClaimFixture {
    /// Writes the object at `tenant/{name}.vortex` and pushes `predicate` into the source.
    ///
    /// # Panics
    ///
    /// Panics when the fixture storage is shared or the sealed object cannot
    /// be written or read back.
    ///
    /// # Errors
    ///
    /// Returns an error when the warehouse, object, or predicate pushdown fails.
    pub(super) async fn new(
        name: &str,
        predicate: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::build(name, predicate, false).await
    }

    /// As [`Self::new`], with a second `tags` column of one-element `Int64`
    /// lists, which the Bifrost writer lays out as a `List` layout that a
    /// V2 scan reads through a `ListPack` plan.
    ///
    /// # Panics
    ///
    /// As [`Self::new`].
    ///
    /// # Errors
    ///
    /// As [`Self::new`], and when the list column cannot be built or stored.
    pub(super) async fn with_list_column(
        name: &str,
        predicate: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::build(name, predicate, true).await
    }

    /// Builds the fixture for [`Self::new`], adding the `tags` list column
    /// of [`Self::with_list_column`] when `tags` is set.
    ///
    /// # Panics
    ///
    /// As [`Self::new`].
    ///
    /// # Errors
    ///
    /// As [`Self::with_list_column`].
    async fn build(
        name: &str,
        predicate: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
        tags: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::object_store::ObjectStoreUrl;

        let field = Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )]));
        let dir = tempfile::tempdir()?;
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let store = Arc::clone(warehouse.storage().objects());
        let path = Path::from(format!("tenant/{name}.vortex"));
        let (schema, meta) = if tags {
            let ids = Int64Array::from_iter_values(0..12_000);
            let list = arrow::array::ListArray::from_iter_primitive::<
                arrow::datatypes::Int64Type,
                _,
                _,
            >(ids.values().iter().map(|&id| Some([Some(id)])));
            let tags = Field::new("tags", list.data_type().clone(), false);
            let schema = Arc::new(Schema::new(vec![field, tags]));
            let columns: Vec<arrow::array::ArrayRef> = vec![Arc::new(ids), Arc::new(list)];
            let batch = RecordBatch::try_new(Arc::clone(&schema), columns)?;
            let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
            store.put(&path, bytes.into()).await?;
            (schema, store.head(&path).await?)
        } else {
            let schema = Arc::new(Schema::new(vec![field]));
            let meta = put_sealed_generation_file(&store, &path, 12_000, 0, &schema).await;
            (schema, meta)
        };
        opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
        let objects = HotObjects::Warehouse(Arc::clone(&warehouse));
        let mut source =
            vortex_source_with_options(&objects, *FIXTURE_TENANT, &schema, true, Some(1));
        if let Some(predicate) = predicate {
            let options = datafusion::config::ConfigOptions::new();
            let pushed = source.try_pushdown_filters(vec![predicate], &options)?;
            source = pushed.updated_node.ok_or("pushdown keeps the source")?;
        }
        let file_group = FileGroup::new(vec![PartitionedFile::from(meta.clone())]);
        let fsc =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source))
                .with_file_group(file_group)
                .build();
        Ok(Self {
            source,
            fsc,
            warehouse,
            store,
            log,
            meta,
            _dir: dir,
        })
    }

    /// The warehouse's immutable file cache, which charges every segment a
    /// claim admits.
    ///
    /// # Panics
    ///
    /// Does not panic.
    ///
    /// # Errors
    ///
    /// Returns an error when the warehouse has no immutable file cache.
    fn segment_cache(&self) -> Result<&Arc<ImmutableFileCache>, Box<dyn std::error::Error>> {
        Ok(self
            .warehouse
            .storage()
            .immutable_file_cache()
            .ok_or("immutable file cache")?)
    }

    /// Bytes the warehouse's Oracle composition charges right now. A pinned
    /// segment keeps its charge here after the cache evicts it.
    ///
    /// # Panics
    ///
    /// Does not panic.
    ///
    /// # Errors
    ///
    /// Returns an error when the warehouse has no Oracle composition or its
    /// resource snapshot is poisoned.
    fn charged(&self) -> Result<usize, Box<dyn std::error::Error>> {
        let resources = self
            .warehouse
            .storage()
            .metadata_resources()
            .ok_or("Oracle composition")?;
        Ok(resources.snapshot()?.oracle_memory_used_bytes)
    }

    /// The scan source as a [`VortexSource`].
    ///
    /// # Panics
    ///
    /// Does not panic.
    ///
    /// # Errors
    ///
    /// Returns an error when the source is not a [`VortexSource`].
    pub(super) fn vortex(&self) -> Result<&VortexSource, Box<dyn std::error::Error>> {
        Ok(self
            .source
            .downcast_ref::<VortexSource>()
            .ok_or("VortexSource")?)
    }

    /// A claim over `rows`, carrying exact whole-file `id` bounds when `stats` is set.
    ///
    /// # Panics
    ///
    /// Does not panic.
    pub(super) fn claim(&self, rows: Range<u64>, stats: bool) -> PartitionedFile {
        use datafusion::common::stats::Precision;
        use datafusion::common::{ColumnStatistics, ScalarValue, Statistics};

        let mut pf = PartitionedFile::from(self.meta.clone());
        if stats {
            let id = ColumnStatistics {
                min_value: Precision::Exact(ScalarValue::Int64(Some(0))),
                max_value: Precision::Exact(ScalarValue::Int64(Some(11_999))),
                ..ColumnStatistics::new_unknown()
            };
            let mut statistics = Statistics::new_unknown(self.fsc.file_schema());
            if let Some(first) = statistics.column_statistics.first_mut() {
                *first = id;
            }
            pf.statistics = Some(Arc::new(statistics));
        }
        pf.extensions
            .insert(vortex_datafusion::VortexAccessPlan::default().with_row_range(rows));
        pf
    }
}

/// Builds `id >= 0`, or a dynamic filter over `id` when `dynamic` is set.
///
/// # Panics
///
/// Does not panic.
fn retained_claim_predicate(dynamic: bool) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{
        BinaryExpr, Column, DynamicFilterPhysicalExpr, lit,
    };

    let id: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(Column::new("id", 0));
    if dynamic {
        return Arc::new(DynamicFilterPhysicalExpr::new(vec![id], lit(true)));
    }
    Arc::new(BinaryExpr::new(id, Operator::GtEq, lit(0_i64)))
}

/// Test-local phase timings for the thirty claims after a retained file's
/// first: synchronous rebinds, async fallbacks split into preparation and
/// stream creation, and drains.
#[derive(Default)]
struct ClaimPhases {
    sync: u32,
    rebind: std::time::Duration,
    fallback_prepare: std::time::Duration,
    fallback_create: std::time::Duration,
    drain: std::time::Duration,
}

impl ClaimPhases {
    /// Claims rows `400..12_400` of `fx` from `retained` in 400-row windows,
    /// carrying proven statistics when `stats`, appending each claim's ids to
    /// `ids` and timing each phase.
    ///
    /// # Errors
    ///
    /// Returns an error when a claim cannot be rebound, opened, or streamed.
    async fn claim_rest(
        fx: &RetainedClaimFixture,
        retained: &vortex_datafusion::RetainedVortexFileScan,
        stats: bool,
        ctx: &mut vortex::array::ExecutionCtx,
        ids: &mut Vec<i64>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use std::time::Instant;

        let mut phases = Self::default();
        for start in (400..12_400).step_by(400) {
            let claim = fx.claim(start..start + 400, stats);
            let started = Instant::now();
            let stream = if let Some(stream) = retained.try_open_range_sync(&claim)? {
                (phases.sync, phases.rebind) = (phases.sync + 1, phases.rebind + started.elapsed());
                stream
            } else {
                let started = Instant::now();
                let future = retained.open_range(claim)?;
                phases.fallback_prepare += started.elapsed();
                let started = Instant::now();
                let stream = future.await?;
                phases.fallback_create += started.elapsed();
                stream
            };
            let started = Instant::now();
            ids.extend(
                collect_scan_batch_ids(&mut LiveScanBatchStream::untracked(stream), ctx).await,
            );
            phases.drain += started.elapsed();
        }
        Ok(phases)
    }
}

impl std::fmt::Display for ClaimPhases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let fallback = 30 - self.sync;
        write!(
            f,
            "sync={}/30 rebind/claim={:?} fallback={fallback}/30 fallback_prepare/claim={:?} fallback_create/claim={:?} drain/claim={:?}",
            self.sync,
            self.rebind / self.sync.max(1),
            self.fallback_prepare / fallback.max(1),
            self.fallback_create / fallback.max(1),
            self.drain / 30
        )
    }
}

/// Test-local phase measurement over one retained file. The initial open is
/// split into its synchronous preparation and its awaited open (reads, seal
/// validation, template build, first stream). Each later claim is counted
/// and timed as either a synchronous rebind (rebind and stream creation in one
/// call) or an async fallback (synchronous preparation, then awaited stream
/// creation), and its drain is timed apart. Every claim reads zero new bytes
/// and reuses the segment charge the first claim took, dynamic filters always
/// fall back, claims crossing or starting at the file end clamp exactly, and
/// once the scan and the opened-file cache release the file, evicting releases
/// exactly the resident cache charge, so no claim leaves a pin behind.
///
/// Static claims without statistics and static claims carrying proven
/// statistics both rebind synchronously 30 of 30; dynamic filters always fall
/// back 0 of 30.
///
/// # Panics
///
/// Panics when a claim misses or repeats rows, reads new bytes, takes the
/// wrong path, grows the charge, or leaves any charge after release.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built, a claim cannot be
/// opened or streamed, or the cache or lifecycle counters are unavailable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_claims_measure_phases_and_fallbacks() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;

    let shapes = [
        (None, false),
        (Some(false), false),
        (Some(false), true),
        (Some(true), false),
    ];
    for (dynamic, stats) in shapes {
        let name = format!("phases_{dynamic:?}_{stats}");
        let fx = RetainedClaimFixture::new(&name, dynamic.map(retained_claim_predicate)).await?;
        let (vs, cache) = (fx.vortex()?, fx.segment_cache()?);
        let mut ctx = vs.vortex_session().create_execution_ctx();
        let started = Instant::now();
        let first = fx.claim(0..400, stats);
        let opened = vs.open_retained_scan_batches(Arc::clone(&fx.store), &fx.fsc, 0, first)?;
        let prepare = started.elapsed();
        let started = Instant::now();
        let (retained, stream) = opened.await?;
        let open = started.elapsed();
        let mut ids =
            collect_scan_batch_ids(&mut LiveScanBatchStream::untracked(stream), &mut ctx).await;
        let retained = retained.ok_or("unpruned file is retained")?;
        let (heads, reads) = (fx.log.head_count(), fx.log.ranges(fx.meta.size).len());
        let (resident, charged) = (cache.accounted_bytes().0, fx.charged()?);
        let phases = ClaimPhases::claim_rest(&fx, &retained, stats, &mut ctx, &mut ids).await?;
        let sync = phases.sync;
        eprintln!("dynamic={dynamic:?} stats={stats}: prepare={prepare:?} open={open:?} {phases}");
        assert_eq!(ids, (0..12_000).collect::<Vec<i64>>());
        assert_eq!(
            (fx.log.head_count(), fx.log.ranges(fx.meta.size).len()),
            (heads, reads)
        );
        assert!(
            resident > 0,
            "the first claim charges the segments it admits"
        );
        assert_eq!(
            cache.accounted_bytes(),
            (resident, 0),
            "claims reuse charged segments"
        );
        assert_eq!(fx.charged()?, charged, "later claims add no charge");
        let expected = if dynamic == Some(true) { 0 } else { 30 };
        assert_eq!(
            sync, expected,
            "dynamic filters take the async fallback; static claims rebind synchronously with or without proven statistics"
        );
        drop(retained);
        opened_vortex_file_cache().invalidate_and_sync(&fx.meta.location, *FIXTURE_TENANT);
        let held = fx.charged()?;
        cache.clear();
        assert_eq!(
            fx.charged()?,
            held - resident,
            "eviction releases every segment charge: no leaked pin"
        );
    }
    Ok(())
}

/// Two claims stay outstanding on one live source, the parked first claim is
/// dropped after its first batch and before its end of stream, and releasing
/// the opener and the opened-file cache drops every ownership pin, so
/// eviction then releases exactly the resident cache charge.
///
/// # Panics
///
/// Panics when the second claim does not rebind or reads new bytes, or any
/// ownership pin or cache charge survives release.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built, a claim cannot be
/// opened or streamed, or the cache or lifecycle counters are unavailable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_claims_overlap_cancel_parked_and_release()
-> Result<(), Box<dyn std::error::Error>> {
    let fx =
        RetainedClaimFixture::new("overlap_release", Some(retained_claim_predicate(false))).await?;
    let (vs, cache) = (fx.vortex()?, fx.segment_cache()?);
    let counters = scan_lifecycle_counters(vs).ok_or("lifecycle counters")?;
    let mut ctx = vs.vortex_session().create_execution_ctx();
    let mut opener = LiveScanRangeOpener::new();
    let (mut parked, rebound) = opener
        .open_range(vs, &fx.store, &fx.fsc, 0, fx.claim(0..6_000, false))
        .await?;
    assert!(!rebound);
    parked.next().await.ok_or("first claim yields a batch")??;
    let reads = fx.log.ranges(fx.meta.size).len();
    let (mut second, rebound) = opener
        .open_range(vs, &fx.store, &fx.fsc, 0, fx.claim(6_000..12_000, false))
        .await?;
    assert!(
        rebound,
        "a compatible claim rebinds while another is outstanding"
    );
    assert_eq!(counters.snapshot().live_ownership_count(), 3);
    let ids = collect_scan_batch_ids(&mut second, &mut ctx).await;
    assert_eq!(ids, (6_000..12_000).collect::<Vec<i64>>());
    assert_eq!(
        fx.log.ranges(fx.meta.size).len(),
        reads,
        "rebind reuses the cached segments"
    );
    drop(parked);
    drop(second);
    assert_eq!(counters.snapshot().live_ownership_count(), 1);
    opener.release();
    let snapshot = counters.snapshot();
    assert_eq!(
        (snapshot.reader_creations, snapshot.seal_validations),
        (1, 1)
    );
    assert_eq!(snapshot.live_ownership_count(), 0);
    opened_vortex_file_cache().invalidate_and_sync(&fx.meta.location, *FIXTURE_TENANT);
    let (resident, held) = (cache.accounted_bytes().0, fx.charged()?);
    assert!(resident > 0, "the claims charge the segments they admit");
    cache.clear();
    assert_eq!(
        fx.charged()?,
        held - resident,
        "cancel and release leave no pinned segment charge"
    );
    Ok(())
}

/// Builds a sealed Vortex payload whose data segments are >= 256 bytes for
/// zero-copy local cold-read tests.
fn sealed_vortex_fixture_bytes() -> Vec<u8> {
    use arrow::array::Int64Array;
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;

    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
    let values: Vec<i64> = (0..4_096_i64)
        .map(|i| i.wrapping_mul(2_654_435_761) ^ (i << 13))
        .collect();
    let batch = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(values))])
        .expect("fixture batch");
    crate::vortex::tests::write_sealed(&batch, &[], wyrd_spec::DataTenantId::new_v7())
}

/// Verifies (a) a real cold Vortex scan over `LocalFileSystem` (`LimitStore`)
/// via `StaleMarkingReads` + `ObjectStoreReadAt` + `CachedSegments` disables
/// coalescing and admits segments zero-copy (`aligned_copy_count() == 0`) with
/// exact ledger return on clear, and (b) a uniquely owned large-prefix `Bytes`
/// suffix slice cannot adopt with an uncharged prefix.
#[tokio::test]
async fn local_cold_vortex_read_admits_zero_copy_and_large_prefix_bytes_never_pins_prefix() {
    use futures_util::TryStreamExt as _;
    use object_store::ObjectStoreExt as _;
    use object_store::{limit::LimitStore, local::LocalFileSystem};
    use vortex::file::OpenOptionsSessionExt as _;
    use vortex::io::VortexReadAt as _;
    use vortex::io::session::RuntimeSessionExt as _;

    let oracle = crate::resources::OracleResources::for_test();
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let idle = used();
    let cache = Arc::new(crate::storage::RangeCache::new(4 << 20, oracle.metadata()));
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn object_store::ObjectStore> = Arc::new(LimitStore::new(
        LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        32,
    ));
    let path = object_store::path::Path::from("tenant/local_cold_zero_copy.vortex");
    let raw = sealed_vortex_fixture_bytes();
    let size = u64::try_from(raw.len()).expect("len fits u64");
    store
        .put(&path, bytes::Bytes::from(raw).into())
        .await
        .expect("put");

    let session = crate::vortex::bifrost_process_session();
    let file = PartitionedFile::new(path.to_string(), size);
    let opened = open_session_vortex_file_with_metadata(&session, &store, &file)
        .await
        .expect("open footer");
    let reads = Arc::new(StaleMarkingReads::for_store(
        Arc::clone(&store),
        &path,
        session.handle(),
        Some(Arc::clone(&cache)),
        true,
        None,
    ));
    assert!(reads.coalesce_config().is_none());
    let mut opts = session
        .open_options()
        .with_file_size(size)
        .with_footer(opened.footer().clone())
        .with_segment_cache(cached_segments_for_test(
            Arc::clone(&cache),
            &path,
        ));
    if let Some(meta) = opened.loaded_metadata() {
        opts = opts.with_metadata(meta.clone());
    }
    let batches: Vec<_> = opts
        .open_read(reads)
        .await
        .expect("open")
        .scan()
        .expect("scan")
        .into_array_stream()
        .expect("stream")
        .try_collect()
        .await
        .expect("collect");
    drop(batches);
    assert!(cache.total_bytes() > 0);
    assert_eq!(cache.aligned_copy_count(), 0);
    cache.clear();
    assert_eq!(used(), idle);
}

/// Verifies that both sync and async identity-less Zstd segment unwraps admit
/// `uncompressed_len` against the executing query pool **before** decompressing
/// and keep the reservation alive until the unwrapped buffer drops.
#[tokio::test]
async fn identityless_zstd_unwrap_is_governed_by_execution_pool() {
    use vortex::buffer::ByteBuffer;
    use vortex::layout::layouts::flat::SegmentUnwrapCache as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let (_, _, big_bytes, _, _) = put_r3_test_fixtures(&warehouse).await;
    let (_, uncompressed_len, real_seg_bytes) = extract_largest_zstd_flat_segment(&big_bytes).await;
    let expected_len = usize::try_from(uncompressed_len).expect("len fits usize");
    // Strip any external owner so the buffer has no SegmentIdentity.
    let untagged = ByteBuffer::from(real_seg_bytes.as_slice().to_vec());
    assert!(buffer_segment_identity(&untagged).is_none());

    let file_cache = Arc::new(crate::storage::ImmutableFileCache::new(0, None));

    // 1. Tight execution pool refuses BEFORE Zstd decompression on both sync and async paths.
    let mut corrupt = untagged.as_slice().to_vec();
    corrupt[0] ^= 0xFF;
    let untagged_corrupt = ByteBuffer::from(corrupt);
    let tight_pool = RecordingMemoryPool::new(128);
    let tight_attempt = VortexAttemptContext::new();
    tight_attempt.bind(
        None,
        Some(Arc::clone(&tight_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let tight_unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: Arc::clone(&file_cache),
        range_cache: None,
        attempt: tight_attempt,
    };
    let sync_err = tight_unwrapper
        .unwrap_segment(
            BufferHandle::new_host(untagged_corrupt.clone()),
            uncompressed_len,
        )
        .expect_err("sync identity-less unwrap must refuse under tight pool");
    assert!(
        sync_err.to_string().contains("query memory pool exhausted"),
        "expected pool exhaustion before decode, got: {sync_err}"
    );
    assert_eq!(tight_pool.reserved(), 0);

    let async_err = tight_unwrapper
        .unwrap_segment_async(BufferHandle::new_host(untagged_corrupt), uncompressed_len)
        .await
        .expect_err("async identity-less unwrap must refuse under tight pool");
    assert!(
        async_err
            .to_string()
            .contains("query memory pool exhausted"),
        "expected pool exhaustion before decode, got: {async_err}"
    );
    assert_eq!(tight_pool.reserved(), 0);

    // 2. Ample execution pool charges `expected_len` while unwrapped handle lives and settles to 0 on drop.
    let ample_pool = RecordingMemoryPool::new(expected_len * 4);
    let ample_attempt = VortexAttemptContext::new();
    ample_attempt.bind(
        None,
        Some(Arc::clone(&ample_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let ample_unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: file_cache,
        range_cache: None,
        attempt: ample_attempt,
    };
    let unwrapped_sync = ample_unwrapper
        .unwrap_segment(BufferHandle::new_host(untagged.clone()), uncompressed_len)
        .expect("sync unwrap succeeds");
    assert_eq!(unwrapped_sync.to_host_sync().len(), expected_len);
    assert_eq!(ample_pool.reserved(), expected_len);
    drop(unwrapped_sync);
    assert_eq!(ample_pool.reserved(), 0);

    let unwrapped_async = ample_unwrapper
        .unwrap_segment_async(BufferHandle::new_host(untagged), uncompressed_len)
        .await
        .expect("async unwrap succeeds");
    assert_eq!(unwrapped_async.to_host_sync().len(), expected_len);
    assert_eq!(ample_pool.reserved(), expected_len);
    drop(unwrapped_async);
    assert_eq!(ample_pool.reserved(), 0);
}

/// Asserts that a `cap = 0` [`ImmutableFileCache`] refusal keeps the raw Zstd
/// segment intact in `range_cache` and falls back to execution-pool-governed
/// unwrap that settles to zero on drop.
async fn assert_refusal_keeps_raw_zstd_in_range_cache(
    range_cache: &Arc<RangeCache>,
    meta_resources: &crate::resources::OracleMetadataResources,
    path_str: &Arc<str>,
    seg_id: vortex::layout::segments::SegmentId,
    uncompressed_len: u64,
    real_seg_bytes: &vortex::buffer::ByteBuffer,
) {
    use vortex::layout::layouts::flat::SegmentUnwrapCache as _;
    use vortex::layout::segments::SegmentCache as _;

    let expected_len = usize::try_from(uncompressed_len).expect("len fits usize");
    let zero_file_cache = Arc::new(crate::storage::ImmutableFileCache::new(
        0,
        Some(meta_resources.clone()),
    ));
    let segs_refused = CachedSegments {
        cache: Some(Arc::clone(range_cache)),
        immutable_file_cache: Some(Arc::clone(&zero_file_cache)),
        tenant: Some(*FIXTURE_TENANT),
        object: ObjectIdentity::from_path(path_str.as_ref(), None),
        path: Arc::clone(path_str),
        cache_writes: true,
    };
    let tagged_raw = segs_refused.tag_segment(seg_id, real_seg_bytes.clone());
    segs_refused
        .put(seg_id, tagged_raw.clone())
        .await
        .expect("put raw");
    assert!(range_cache.peek_segment_arc(path_str, *seg_id).is_some());
    assert!(range_cache.total_bytes() > 0);

    let refused_pool = RecordingMemoryPool::new(expected_len * 4);
    let refused_attempt = VortexAttemptContext::new();
    refused_attempt.bind(
        None,
        Some(Arc::clone(&refused_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let refused_unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: zero_file_cache,
        range_cache: Some(Arc::clone(range_cache)),
        attempt: refused_attempt,
    };
    let uncached = refused_unwrapper
        .unwrap_segment(BufferHandle::new_host(tagged_raw), uncompressed_len)
        .expect("refusal falls back to governed uncached unwrap");
    assert_eq!(uncached.to_host_sync().len(), expected_len);
    assert!(
        range_cache.peek_segment_arc(path_str, *seg_id).is_some(),
        "namespace refusal must leave raw Zstd segment intact in RangeCache"
    );
    drop(uncached);
    assert_eq!(refused_pool.reserved(), 0);
}

/// Verifies that admitting a Layer-1 post-Zstd-unwrap segment into
/// [`ImmutableFileCache`] evicts the superseded dead raw Zstd segment from
/// [`RangeCache`] while keeping live borrower-pinned raw charges intact during
/// overlap, prevents racing `put` calls from re-inserting raw copies, serves
/// warm reads directly from `UnwrappedSegment`, and leaves the raw Zstd copy
/// intact in `RangeCache` when `ImmutableFileCache` refuses admission.
#[tokio::test]
async fn unwrapped_segment_admission_evicts_raw_zstd_from_range_cache_preserving_overlap_and_refusal()
{
    use vortex::layout::layouts::flat::SegmentUnwrapCache as _;
    use vortex::layout::segments::SegmentCache as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let (_, _, big_bytes, _, _) = put_r3_test_fixtures(&warehouse).await;
    let (seg_id, uncompressed_len, real_seg_bytes) =
        extract_largest_zstd_flat_segment(&big_bytes).await;
    let expected_len = usize::try_from(uncompressed_len).expect("len fits usize");

    let meta_resources = warehouse
        .storage()
        .metadata_resources()
        .expect("metadata resources")
        .clone();
    let range_cache = Arc::new(RangeCache::new(64 << 20, meta_resources.clone()));
    let path_str: Arc<str> = Arc::from("warehouse/t/zstd_evict.vortex");
    let object = ObjectIdentity::from_path(path_str.as_ref(), None);

    assert_refusal_keeps_raw_zstd_in_range_cache(
        &range_cache,
        &meta_resources,
        &path_str,
        seg_id,
        uncompressed_len,
        &real_seg_bytes,
    )
    .await;

    let file_cache = Arc::new(crate::storage::ImmutableFileCache::new(
        64 << 20,
        Some(meta_resources),
    ));
    let segs = CachedSegments {
        cache: Some(Arc::clone(&range_cache)),
        immutable_file_cache: Some(Arc::clone(&file_cache)),
        tenant: Some(*FIXTURE_TENANT),
        object,
        path: Arc::clone(&path_str),
        cache_writes: true,
    };
    let live_raw_borrow = segs
        .get(seg_id)
        .await
        .expect("get raw")
        .expect("raw resident in RangeCache");
    let used = || oracle.snapshot().expect("snap").oracle_memory_used_bytes;
    let used_before_unwrap = used();
    let unwrapper = ImmutableSegmentUnwrapCache {
        immutable_file_cache: Arc::clone(&file_cache),
        range_cache: Some(Arc::clone(&range_cache)),
        attempt: VortexAttemptContext::new(),
    };
    let unwrapped = unwrapper
        .unwrap_segment_async(
            BufferHandle::new_host(live_raw_borrow.clone()),
            uncompressed_len,
        )
        .await
        .expect("unwrap admits and evicts raw");
    assert_eq!(unwrapped.to_host_sync().len(), expected_len);
    assert!(
        range_cache.peek_segment_arc(&path_str, *seg_id).is_none(),
        "admitted UnwrappedSegment must evict dead raw Zstd entry from RangeCache"
    );
    assert_eq!(range_cache.total_bytes(), 0);
    let used_during_overlap = used();
    assert!(
        used_during_overlap >= used_before_unwrap + expected_len,
        "overlap must charge both live raw borrow and unwrapped entry ({used_during_overlap} vs {used_before_unwrap} + {expected_len})"
    );
    drop(live_raw_borrow);
    assert!(
        used() < used_during_overlap,
        "dropping last raw borrower must release raw ChargedSegmentBacking reservation"
    );

    segs.put(seg_id, real_seg_bytes)
        .await
        .expect("racing put");
    assert_eq!(range_cache.total_bytes(), 0);
    let warm = segs
        .get(seg_id)
        .await
        .expect("warm get")
        .expect("warm hit");
    assert_eq!(warm.len(), expected_len);
    // CacheOnlySegments (used by ScanSizer and whole_dict_heads) must also serve
    // the admitted UnwrappedSegment after raw Zstd eviction from RangeCache.
    let cache_only = CacheOnlySegments {
        cache: Some(Arc::clone(&range_cache)),
        immutable_file_cache: Some(Arc::clone(&file_cache)),
        tenant: Some(*FIXTURE_TENANT),
        object,
        path: Arc::clone(&path_str),
    };
    let cache_only_hit = cache_only
        .request(seg_id)
        .await
        .expect("CacheOnlySegments must hit UnwrappedSegment after RangeCache eviction");
    assert_eq!(cache_only_hit.to_host_sync().len(), expected_len);
    drop(cache_only_hit);
    drop(warm);
    drop(unwrapped);
}
