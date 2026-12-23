/// Serializes a compressed front-coded leaf into a segment-tagged Vortex
/// buffer and scans back the single tagged array chunk for single-flight cache
/// tests.
///
/// # Panics
///
/// Panics if Vortex serialization, buffer opening, or stream scanning fails.
async fn dict_cache_serialize_tagged_front_coded(
    session: &VortexSession,
    leaf: &vortex::array::ArrayRef,
    path_str: &'static str,
    seg_id: u32,
) -> vortex::array::ArrayRef {
    use futures_util::TryStreamExt as _;

    let mut buf = Vec::new();
    session
        .write_options()
        .write(&mut buf, leaf.to_array_stream())
        .await
        .expect("serialize compressed leaf");
    let tagged = SegmentExternalOwner::tag_buffer(
        ByteBuffer::from(buf),
        SegmentIdentity {
            tenant_id: *FIXTURE_TENANT,
            object: ObjectIdentity::from_path(path_str, None),
            segment_id: seg_id,
        },
        *blake3::hash(path_str.as_bytes()).as_bytes(),
    );
    let opened = session
        .open_options()
        .open_buffer(tagged)
        .expect("open tagged leaf");
    let mut stream = opened
        .scan()
        .expect("scan")
        .into_array_stream()
        .expect("stream");
    stream.try_next().await.expect("next").expect("chunk")
}

/// Verifies concurrent async cold misses on [`FrontCodedDictCache`] coalesce
/// onto a single leader before prefix scanning (`prefix_scans == 1`,
/// `flat_dict_builds == 1`).
///
/// # Panics
///
/// Panics if leader/follower decodes fail or hot-path counters diverge from 1.
async fn dict_cache_verify_single_flight_async(
    file_cache: &Arc<ImmutableFileCache>,
    fc_cache: &Arc<FrontCodedDictCache>,
    session: &VortexSession,
    tagged_async: vortex::array::ArrayRef,
    expected_len: usize,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&pause)));

    let leader = tokio::spawn({
        let cache = Arc::clone(fc_cache);
        let arr = tagged_async.clone();
        let sess = session.clone();
        async move { cache.decode_front_coded_async(arr, &sess).await }
    });
    pause.wait_leader_entered().await;

    let mut followers = Vec::new();
    for _ in 0..7 {
        let cache = Arc::clone(fc_cache);
        let arr = tagged_async.clone();
        let sess = session.clone();
        followers.push(tokio::spawn(async move {
            cache.decode_front_coded_async(arr, &sess).await
        }));
    }
    // Yield briefly so followers enter `acquire_cold_flight_async` and park
    // on the single-flight slot before the leader completes.
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;

    // While the leader is paused, only the leader has run `estimate_cold_miss`.
    assert_eq!(
        file_cache.dict_hot_path_stats().prefix_scans,
        1,
        "followers must wait on cold single-flight before prefix scanning"
    );

    pause.release();
    file_cache.set_flat_dict_pause(None);

    let leader_arr = leader
        .await
        .expect("leader join")
        .expect("leader decode succeeds");
    for f in followers {
        let arr = f
            .await
            .expect("follower join")
            .expect("follower decode succeeds");
        assert_eq!(arr.len(), expected_len);
    }
    assert_eq!(leader_arr.len(), expected_len);

    let async_stats = file_cache.dict_hot_path_stats();
    assert_eq!(
        async_stats.prefix_scans, 1,
        "concurrent async cold misses must prefix-scan exactly once"
    );
    assert_eq!(
        async_stats.flat_dict_builds, 1,
        "concurrent async cold misses must build FlatDict exactly once"
    );
}

/// Verifies concurrent sync cold misses via `decode_front_coded` coalesce onto
/// a single leader before prefix scanning.
///
/// # Panics
///
/// Panics if leader/follower decodes fail or hot-path counters diverge from 2.
async fn dict_cache_verify_single_flight_sync(
    file_cache: &Arc<ImmutableFileCache>,
    fc_cache: &Arc<FrontCodedDictCache>,
    session: &VortexSession,
    tagged_sync: vortex::array::ArrayRef,
    expected_len: usize,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let sync_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&sync_pause)));

    let sync_leader = tokio::task::spawn_blocking({
        let cache = Arc::clone(fc_cache);
        let arr = tagged_sync.clone();
        let sess = session.clone();
        move || {
            let mut ctx = sess.create_execution_ctx();
            cache.decode_front_coded(arr, &mut ctx)
        }
    });
    sync_pause.wait_leader_entered().await;

    let mut sync_followers = Vec::new();
    for _ in 0..3 {
        let cache = Arc::clone(fc_cache);
        let arr = tagged_sync.clone();
        let sess = session.clone();
        sync_followers.push(tokio::task::spawn_blocking(move || {
            let mut ctx = sess.create_execution_ctx();
            cache.decode_front_coded(arr, &mut ctx)
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    assert_eq!(
        file_cache.dict_hot_path_stats().prefix_scans,
        2,
        "sync followers must wait on cold single-flight before prefix scanning"
    );

    sync_pause.release();
    file_cache.set_flat_dict_pause(None);

    let sync_leader_arr = sync_leader
        .await
        .expect("sync leader join")
        .expect("sync leader decode succeeds");
    assert_eq!(sync_leader_arr.len(), expected_len);
    for f in sync_followers {
        let arr = f
            .await
            .expect("sync follower join")
            .expect("sync follower decode succeeds");
        assert_eq!(arr.len(), expected_len);
    }

    let final_stats = file_cache.dict_hot_path_stats();
    assert_eq!(
        final_stats.prefix_scans, 2,
        "concurrent sync cold misses must prefix-scan exactly once"
    );
    assert_eq!(
        final_stats.flat_dict_builds, 2,
        "concurrent sync cold misses must build FlatDict exactly once"
    );
}

/// Concurrent cold misses against [`FrontCodedDictCache`] for the same
/// compressed front-coded dictionary must coalesce BEFORE decompression and
/// prefix-scanning so only 1 leader runs `estimate_cold_miss` and builds
/// the [`FlatDict`] (`prefix_scans == 1`, `flat_dict_builds == 1`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn front_coded_dict_cache_single_flight_cold_miss_decodes_once() {
    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let shared_prefix = "https://example.com/single-flight-front-coded/";
    let raw_strs: Vec<String> = (0..128)
        .map(|i| format!("{shared_prefix}entry-{i:04}"))
        .collect();
    let raw_refs: Vec<Option<&str>> = raw_strs.iter().map(|s| Some(s.as_str())).collect();
    let fc_arr = encode_front_coded_test_utf8(&raw_refs);
    let compressed_leaf = BtrBlocksCompressorBuilder::from_session(&session)
        .build()
        .compress(&fc_arr, &mut exec_ctx)
        .expect("compress front-coded leaf");

    let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
    let attempt = VortexAttemptContext::new();
    let pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    attempt.bind(
        None,
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let fc_cache = Arc::new(FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        Arc::clone(&attempt),
        Arc::new(RwLock::new(HashMap::new())),
    ));

    // 1. Async concurrent cold misses.
    let tagged_async = dict_cache_serialize_tagged_front_coded(
        &session,
        &compressed_leaf,
        "tenant/single_flight_async.vortex",
        71,
    )
    .await;
    dict_cache_verify_single_flight_async(
        &file_cache,
        &fc_cache,
        &session,
        tagged_async,
        raw_strs.len(),
    )
    .await;

    // 2. Sync concurrent cold misses via `decode_front_coded`.
    let tagged_sync = dict_cache_serialize_tagged_front_coded(
        &session,
        &compressed_leaf,
        "tenant/single_flight_sync.vortex",
        72,
    )
    .await;
    dict_cache_verify_single_flight_sync(
        &file_cache,
        &fc_cache,
        &session,
        tagged_sync,
        raw_strs.len(),
    )
    .await;
}

/// Partial final-batch tail row count used by the 65K batch consistency test.
const BATCH_65K_PARTIAL_TAIL: usize = 1_234;
/// Total rows written by the 65K batch consistency test (`65,536 + 1,234`).
const BATCH_65K_TOTAL_ROWS: usize = VORTEX_EXECUTION_BATCH_ROWS + BATCH_65K_PARTIAL_TAIL;

/// Verifies both the direct `FileOpener` and `DataSourceExec` paths for one
/// `VortexSource` binding emit aligned 65,536-row batches plus the exact final
/// partial tail and row sum.
///
/// # Panics
///
/// Panics if opener creation, stream execution, batch-size alignment, or row
/// sum assertions fail.
async fn batch_65k_assert_source_execution(
    label: &str,
    source: Arc<dyn FileSource>,
    warehouse: &Arc<BifrostIcebergStorage>,
    ctx: &datafusion::prelude::SessionContext,
    path: &Path,
    size: u64,
) {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;

    let expected_sum: i64 = (0..i64::try_from(BATCH_65K_TOTAL_ROWS).expect("rows fit i64")).sum();
    let config =
        FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source))
            .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                path.to_string(),
                size,
            )]))
            .build();

    // 1. Direct FileOpener path (used by fused aggregate scans) respects the
    //    source's own 65,536-row batch size without relying on SessionConfig.
    let opener = source
        .create_file_opener(Arc::clone(warehouse.storage().objects()), &config, 0)
        .unwrap_or_else(|e| panic!("{label} create_file_opener failed: {e}"));
    let mut direct_stream = opener
        .open(PartitionedFile::new(path.to_string(), size))
        .unwrap_or_else(|e| panic!("{label} open failed: {e}"))
        .await
        .unwrap_or_else(|e| panic!("{label} open future failed: {e}"));
    let mut direct_batches: Vec<RecordBatch> = Vec::new();
    while let Some(item) = direct_stream.next().await {
        direct_batches.push(item.unwrap_or_else(|e| panic!("{label} direct stream failed: {e}")));
    }
    let direct_counts: Vec<usize> = direct_batches.iter().map(RecordBatch::num_rows).collect();
    assert_eq!(
        direct_counts,
        vec![VORTEX_EXECUTION_BATCH_ROWS, BATCH_65K_PARTIAL_TAIL],
        "{label}: direct opener must emit aligned 65,536-row batch + final partial batch"
    );

    // 2. DataSourceExec path with 65K session config preserves exact rows and sum.
    let exec = DataSourceExec::from_data_source(config);
    let batches = datafusion::physical_plan::collect(exec, ctx.task_ctx())
        .await
        .unwrap_or_else(|e| panic!("{label} scan failed: {e}"));
    let row_counts: Vec<usize> = batches.iter().map(RecordBatch::num_rows).collect();
    assert_eq!(
        row_counts.iter().sum::<usize>(),
        BATCH_65K_TOTAL_ROWS,
        "{label}: exact total row count"
    );
    assert!(
        row_counts.contains(&VORTEX_EXECUTION_BATCH_ROWS),
        "{label}: expected a 65,536-row batch, got {row_counts:?}"
    );
    assert!(
        row_counts.contains(&BATCH_65K_PARTIAL_TAIL),
        "{label}: expected final partial batch of {BATCH_65K_PARTIAL_TAIL} rows, got {row_counts:?}"
    );
    let actual_sum: i64 = batches
        .iter()
        .flat_map(|b| {
            b.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("id column")
                .values()
                .iter()
                .copied()
        })
        .sum();
    assert_eq!(actual_sum, expected_sum, "{label}: exact row values");
}

/// Verifies that a selective `LIMIT 10` scan stops cleanly at 10 rows even with
/// `65,536`-row execution batching enabled.
///
/// # Panics
///
/// Panics if scan execution fails or the emitted row count is not 10.
async fn batch_65k_assert_limit_scan(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    ctx: &datafusion::prelude::SessionContext,
    path: &Path,
    size: u64,
) {
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;

    let limit_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(warehouse)),
        *FIXTURE_TENANT,
        schema,
        true,
        Some(1),
    );
    let limit_config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), limit_source)
        .with_file_group(FileGroup::new(vec![PartitionedFile::new(
            path.to_string(),
            size,
        )]))
        .with_limit(Some(10))
        .build();
    let limit_exec = DataSourceExec::from_data_source(limit_config);
    let limit_batches = datafusion::physical_plan::collect(limit_exec, ctx.task_ctx())
        .await
        .expect("limit scan");
    let limit_rows: usize = limit_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(limit_rows, 10, "selective LIMIT scan must emit exact limit");
}

/// Verifies that [`VORTEX_EXECUTION_BATCH_ROWS`] (`65,536`) is applied
/// consistently across initial sources ([`vortex_source_with_options`]),
/// follower binding ([`bind_warehouse_source_with_options`]), and
/// cached-plan rebinding ([`bind_warehouse_vortex_source_fresh`]),
/// preserving aligned `65,536`-row batches, exact final partial tails, and
/// selective `LIMIT` bounds on both direct `FileOpener` and
/// `DataSourceExec` paths.
///
/// # Panics
///
/// Panics if fixture construction, object-store writes, opener/scan
/// execution, aligned `65,536`-row + partial-tail batch sizing, exact row
/// sums, or selective `LIMIT` enforcement fail.
#[tokio::test]
async fn vortex_execution_batch_65k_consistent_across_initial_follower_and_rebind() {
    let ids: Vec<i64> = (0..i64::try_from(BATCH_65K_TOTAL_ROWS).expect("rows fit i64")).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
    ]));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
        .expect("65k batch fixture");
    let file = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
    let size = file.len() as u64;

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path = Path::from("tenant/batch_65k.vortex");
    warehouse
        .storage()
        .objects()
        .put(&path, file.into())
        .await
        .expect("put vortex file");

    let initial_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &schema,
        true,
        Some(1),
    );
    let base_vx = initial_source
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();
    let follower_source =
        bind_warehouse_source_with_options(&base_vx, &warehouse, *FIXTURE_TENANT, true);
    let rebound_source: Arc<dyn FileSource> =
        bind_warehouse_vortex_source_fresh(&base_vx, &warehouse, *FIXTURE_TENANT, true);

    let ctx = datafusion::prelude::SessionContext::new_with_config(
        datafusion::prelude::SessionConfig::new().with_batch_size(VORTEX_EXECUTION_BATCH_ROWS),
    );
    for (label, source) in [
        ("initial", initial_source),
        ("follower", follower_source),
        ("rebind", rebound_source),
    ] {
        batch_65k_assert_source_execution(label, source, &warehouse, &ctx, &path, size).await;
    }

    batch_65k_assert_limit_scan(&warehouse, &schema, &ctx, &path, size).await;
}

/// Encodes `expected_entries` into a front-coded `VarBinViewArray` whose view
/// and data buffers are tagged with a test [`SegmentIdentity`].
///
/// # Panics
///
/// Panics if front-coding execution or validity lookup fails.
fn nullable_dict_build_tagged_encoded(
    expected_entries: &[Option<String>],
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let expected_refs: Vec<Option<&str>> = expected_entries.iter().map(Option::as_deref).collect();
    let encoded = encode_front_coded_test_utf8(&expected_refs);
    let encoded_vbv = encoded
        .execute::<VarBinViewArray>(exec_ctx)
        .expect("encoded vbv");
    let seg_identity = SegmentIdentity {
        tenant_id: *FIXTURE_TENANT,
        object: ObjectIdentity::from_bytes([0xAB; 32]),
        segment_id: 77,
    };
    let path_hash = path_hash_of("nullable-front-coded-test.vortex");
    let tagged_views = SegmentExternalOwner::tag_buffer(
        encoded_vbv.views_handle().to_host_sync(),
        seg_identity,
        path_hash,
    );
    let tagged_data: Arc<[BufferHandle]> = encoded_vbv
        .data_buffers()
        .iter()
        .map(|h| {
            BufferHandle::new_host(SegmentExternalOwner::tag_buffer(
                h.to_host_sync(),
                seg_identity,
                path_hash,
            ))
        })
        .collect();
    VarBinViewArray::new_handle(
        BufferHandle::new_host(tagged_views),
        tagged_data,
        encoded_vbv.dtype().clone(),
        encoded_vbv.validity().expect("validity").clone(),
    )
    .into_array()
}

/// Asserts that `retained` preserves NULL validity, exact string bytes,
/// `STR_NULL_HASH` for NULL codes, `LocalByteHasher` hashes for valid codes,
/// and pre-admitted `retained_bytes` covering `hashes`.
///
/// # Panics
///
/// Panics if any entry validity, byte slice, hash, or retained-byte invariant
/// fails.
fn nullable_dict_assert_entries_and_hashes(
    retained: &RetainedFlatDict,
    hashes: &[u64],
    expected_entries: &[Option<String>],
) {
    use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
    use crate::storage::dictionary::hash::STR_NULL_HASH;
    use datafusion::common::hash_utils::LocalByteHasher;

    assert!(retained.has_nulls());
    assert_eq!(
        retained.flat().empty_code,
        Some(2),
        "empty_code must identify valid empty string, never a NULL slot"
    );
    assert!(
        !retained.flat().is_sorted,
        "nullable FlatDict must mark is_sorted=false"
    );
    assert_eq!(hashes.len(), expected_entries.len());
    let hashes_bytes = hashes.len().saturating_mul(std::mem::size_of::<u64>());
    assert!(
        retained.retained_bytes()
            >= retained
                .flat()
                .retained_bytes()
                .saturating_add(hashes_bytes),
        "NullableFlatDict retained_bytes ({}) must pre-admit entry_hashes ({hashes_bytes} B) + flat payload ({} B)",
        retained.retained_bytes(),
        retained.flat().retained_bytes(),
    );
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    for (idx, expected) in expected_entries.iter().enumerate() {
        let code = u32::try_from(idx).expect("u32");
        match expected {
            None => {
                assert!(!retained.is_valid(code), "slot {idx} must be NULL");
                assert_eq!(
                    retained.get_bytes(code),
                    None,
                    "NULL slot {idx} must not dereference bytes"
                );
                assert_eq!(
                    hashes[idx], STR_NULL_HASH,
                    "NULL slot {idx} must hash as STR_NULL_HASH"
                );
            }
            Some(s) => {
                assert!(retained.is_valid(code), "slot {idx} must be valid");
                assert_eq!(retained.get_bytes(code), Some(s.as_bytes()));
                assert_eq!(hashes[idx], hasher.hash_bytes(s.as_bytes()));
            }
        }
    }
}

/// Asserts that a warm [`FrontCodedDictCache::decode_front_coded`] call reuses
/// the cached nullable dictionary with 0 rebuilds and identical `entry_hashes`
/// pointer as `hashes_cold`.
///
/// # Panics
///
/// Panics if warm decoding, cache counters, or hash-slice pointer identity
/// fail.
fn nullable_dict_assert_warm_hit(
    cache: &FrontCodedDictCache,
    file_cache: &ImmutableFileCache,
    tagged_encoded: vortex::array::ArrayRef,
    hashes_cold: &[u64],
    exec_ctx: &mut vortex::array::ExecutionCtx,
) {
    use crate::storage::file_cache::extract_retained_flat_dict_any;
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let decoded_warm = cache
        .decode_front_coded(tagged_encoded, exec_ctx)
        .expect("warm decode nullable front-coded dict");
    let hot_after_warm = file_cache.dict_hot_path_stats();
    assert_eq!(
        hot_after_warm.flat_dict_builds, 1,
        "warm hit must not re-decode nullable dictionary"
    );
    assert_eq!(hot_after_warm.dict_fallbacks, 0);
    assert!(
        hot_after_warm.flat_dict_hits >= 1,
        "warm hit must increment flat_dict_hits"
    );
    let retained_warm = extract_retained_flat_dict_any(&decoded_warm)
        .expect("warm nullable extractor must recover cached NullableFlatDict");
    let hashes_warm = retained_warm
        .entry_hashes()
        .expect("warm hit must reuse cached entry_hashes");
    assert_eq!(
        hashes_cold.as_ptr(),
        hashes_warm.as_ptr(),
        "warm hit must reuse the exact cached per-code hash table"
    );
    drop(retained_warm);
    drop(decoded_warm);
}

/// Part 1 of [`nullable_dict_cache_reuses_decoded_dict_and_hashes`]: verifies
/// direct [`FrontCodedDictCache`] admission, warm hit pointer reuse for
/// `entry_hashes`, and zero pool reservation after drop.
///
/// # Panics
///
/// Panics if cold/warm decodes, hash pointer reuse, or pool settlement fail.
fn nullable_dict_verify_direct_cache_reuse() {
    use crate::storage::file_cache::{extract_retained_flat_dict, extract_retained_flat_dict_any};
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let file_cache = Arc::new(ImmutableFileCache::new(16 * 1024 * 1024, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind(
        Some(CancellationToken::new()),
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let cache = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        attempt,
        Arc::new(RwLock::new(HashMap::new())),
    );

    let long_prefix = "https://example.invalid/segment/prefix/";
    let expected_entries: Vec<Option<String>> = (0..40_usize)
        .map(|i| match i {
            0 | 5 | 17 | 39 => None,
            2 => Some(String::new()),
            _ => Some(format!("{long_prefix}item_{i:03}")),
        })
        .collect();
    let session = vortex::session::VortexSession::empty();
    let mut exec_ctx = session.create_execution_ctx();
    let tagged_encoded = nullable_dict_build_tagged_encoded(&expected_entries, &mut exec_ctx);

    let decoded_cold = cache
        .decode_front_coded(tagged_encoded.clone(), &mut exec_ctx)
        .expect("cold decode nullable front-coded dict");
    let hot_after_cold = file_cache.dict_hot_path_stats();
    assert_eq!(
        hot_after_cold.flat_dict_builds, 1,
        "cold nullable dict must build exactly 1 cached NullableFlatDict"
    );
    assert_eq!(
        hot_after_cold.dict_fallbacks, 0,
        "nullable front-coded dict must not fall back to uncached decode"
    );
    assert!(
        extract_retained_flat_dict(&decoded_cold).is_none(),
        "all-valid extractor must reject nullable FlatDict"
    );
    let retained_cold = extract_retained_flat_dict_any(&decoded_cold)
        .expect("nullable extractor must recover cached NullableFlatDict");
    let hashes_cold = retained_cold
        .entry_hashes()
        .expect("cached NullableFlatDict must expose cached entry_hashes");
    nullable_dict_assert_entries_and_hashes(&retained_cold, hashes_cold, &expected_entries);

    nullable_dict_assert_warm_hit(
        &cache,
        &file_cache,
        tagged_encoded,
        hashes_cold,
        &mut exec_ctx,
    );

    drop(retained_cold);
    drop(decoded_cold);
    drop(cache);
    drop(file_cache);
    assert_eq!(
        pool.reserved(),
        0,
        "pool reservation must settle to 0 after dropping cache and decoded views"
    );
}

/// Builds the 4-column nullable composite GROUP BY test schema with Parquet
/// field IDs.
fn nullable_dict_composite_schema() -> Arc<Schema> {
    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 601),
        field_with_id("cat_a", DataType::Utf8, true, 602),
        field_with_id("cat_b", DataType::Utf8, true, 603),
        field_with_id("val", DataType::Int64, false, 604),
    ]))
}

/// Builds one 8,192-row batch with nullable, empty, and shared-prefix string
/// columns for composite GROUP BY parity testing.
///
/// # Panics
///
/// Panics if Arrow `RecordBatch` construction fails.
fn nullable_dict_make_composite_batch(
    schema: &Arc<Schema>,
    offset: usize,
    len: usize,
) -> RecordBatch {
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(
                (0..len)
                    .map(|i| i64::try_from((i + offset) % 7).expect("i64"))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                (0..len)
                    .map(|i| match (i + offset) % 10 {
                        0 => None,
                        1 => Some(String::new()),
                        k => Some(format!(
                            "https://service.invalid/alpha-long-prefix/cat-{k:02}"
                        )),
                    })
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                (0..len)
                    .map(|i| match (i + offset) % 6 {
                        0 => None,
                        1 => Some(String::new()),
                        k => Some(format!(
                            "https://service.invalid/beta-long-prefix/dept-{k:02}"
                        )),
                    })
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                (0..len)
                    .map(|i| i64::try_from((i + offset) % 100).expect("i64"))
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("nullable composite batch")
}

/// Writes `batches` into a sealed two-slice front-coded Vortex file using
/// compact dictionary layout options.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion or Vortex sealing fails.
async fn nullable_dict_write_composite_vortex_file(
    schema: &Arc<Schema>,
    batches: &[RecordBatch],
) -> Bytes {
    let storage = storage_schema(schema);
    let vx_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let strategy = WriteStrategyBuilder::from_session(&vx_session)
        .with_row_block_size(8_192)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(8_192)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: 8_192,
            },
            probe_len: 8_192,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(8_192),
            sort_values: true,
            ..Default::default()
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for b in batches {
        let arr = vx_session
            .arrow()
            .from_arrow_record_batch(b.clone(), &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = vx_session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push batch");
    }
    let _ = writer
        .finish_with_metadata(crate::test_fixtures::seal_segments(
            schema,
            "test-nullable-dict-composite-gb",
            *FIXTURE_TENANT,
        ))
        .await
        .expect("finish");
    Bytes::from(sink)
}

/// Runs cold and warm passes of one composite GROUP BY `sql` query against
/// `warehouse`, verifying exact parity with `ref_ctx`, zero pool leakage, zero
/// dictionary fallbacks, and returning `(cold_builds, warm_builds)`.
///
/// # Panics
///
/// Panics if reference or Vortex query execution, result parity, pool
/// settlement, or fallback assertions fail.
async fn nullable_dict_assert_composite_query(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &Arc<Schema>,
    ref_ctx: &datafusion::prelude::SessionContext,
    path_str: &str,
    file_len: usize,
    sql: &str,
) -> (u64, u64) {
    let wh_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache enabled");
    let expected = ref_ctx
        .sql(sql)
        .await
        .expect("ref sql")
        .collect()
        .await
        .expect("ref collect");
    let expected_str = arrow::util::pretty::pretty_format_batches(&expected)
        .expect("format expected")
        .to_string();

    let mut builds = [0_u64; 2];
    for (pass, build_slot) in builds.iter_mut().enumerate() {
        let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
        let actual = run_front_coded_test_sql(
            Arc::clone(warehouse),
            Arc::clone(schema),
            path_str.to_owned(),
            file_len,
            sql.to_owned(),
            Arc::clone(&q_pool),
        )
        .await;
        let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
            .expect("format actual")
            .to_string();
        assert_eq!(
            actual_str, expected_str,
            "query `{sql}` pass {pass} must match DataFusion SQL exactly"
        );
        assert_eq!(
            q_pool.reserved(),
            0,
            "query `{sql}` pass {pass} must settle pool.reserved() == 0"
        );
        let stats = wh_file_cache.dict_hot_path_stats();
        assert_eq!(
            stats.dict_fallbacks, 0,
            "query `{sql}` pass {pass} must have 0 dictionary fallbacks"
        );
        *build_slot = stats.flat_dict_builds;
    }
    (builds[0], builds[1])
}

/// Part 2 of [`nullable_dict_cache_reuses_decoded_dict_and_hashes`]: verifies
/// end-to-end composite GROUP BY (`FixedPlusStr` and multi-string) SQL parity
/// and warm dictionary cache reuse.
///
/// # Panics
///
/// Panics if file setup, SQL parity, or warm dictionary build invariance fails.
async fn nullable_dict_verify_composite_group_by_parity() {
    let schema = nullable_dict_composite_schema();
    let batches = vec![
        nullable_dict_make_composite_batch(&schema, 0, 8_192),
        nullable_dict_make_composite_batch(&schema, 8_192, 8_192),
    ];
    let file_bytes = nullable_dict_write_composite_vortex_file(&schema, &batches).await;
    let file_len = file_bytes.len();

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path_str = "warehouse/nullable-dict-composite-gb.vortex";
    warehouse
        .storage()
        .objects()
        .put(&object_store::path::Path::from(path_str), file_bytes.into())
        .await
        .expect("put vortex file");

    let ref_ctx = datafusion::prelude::SessionContext::new();
    ref_ctx
        .register_table(
            "t",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), vec![batches])
                    .expect("memtable"),
            ),
        )
        .expect("register ref table");

    let queries = [
        "SELECT id, cat_a, COUNT(*) AS cnt, SUM(val) AS s FROM t GROUP BY id, cat_a ORDER BY id, cat_a NULLS FIRST",
        "SELECT id, cat_a, COUNT(*) AS cnt FROM t GROUP BY id, cat_a ORDER BY id, cat_a NULLS FIRST",
        "SELECT id, cat_a, cat_b, COUNT(*) AS cnt, SUM(val) AS s FROM t GROUP BY id, cat_a, cat_b ORDER BY id, cat_a NULLS FIRST, cat_b NULLS FIRST",
    ];
    for (q_idx, sql) in queries.iter().enumerate() {
        let (cold_builds, warm_builds) = nullable_dict_assert_composite_query(
            &warehouse, &schema, &ref_ctx, path_str, file_len, sql,
        )
        .await;
        if q_idx == 2 {
            assert_eq!(
                warm_builds, cold_builds,
                "warm composite GROUP BY must reuse cached dicts with 0 re-decodes"
            );
        }
    }
}

/// Verifies that:
/// 1. A front-coded dictionary containing SQL `NULL` entries is admitted to
///    `ImmutableFileCache` as a [`NullableFlatDict`] (0 fallbacks)
///    and reused on warm runs (0 re-decodes, exact NULL and `""`
///    preservation, and shared cached per-code `entry_hashes` with
///    `STR_NULL_HASH` for NULL slots).
/// 2. Composite GROUP BY (`FixedPlusStr` and multi-string
///    `CompositeDictKeySchema`) with nullable dictionary string keys reuses
///    cached per-code hashes with exact DataFusion SQL parity and
///    `pool.reserved() == 0`.
#[tokio::test]
async fn nullable_dict_cache_reuses_decoded_dict_and_hashes() {
    nullable_dict_verify_direct_cache_reuse();
    nullable_dict_verify_composite_group_by_parity().await;
}

/// Two queries evaluating one cached `OnPair` dictionary share its unpacked
/// form, charge only their own index beside the shared cache's bytes, and read
/// the exact strings from it.
#[tokio::test]
async fn decoded_onpair_cache_shared_across_borrowed_and_eval_registries() {
    use crate::vortex_scan::dict_eval::SharedDictEvalRegistry;
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::VortexSessionExecute as _;

    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut ctx = session.create_execution_ctx();
    let (urls, onpair) = crate::aggregate_exec::tests::dictionary::build_nullable_onpair_url_dict(
        256, 13, 12, &mut ctx,
    );
    let oracle = crate::resources::OracleResources::for_test();
    let cache = Arc::new(crate::storage::DecodedOnPairCache::new(
        16 << 20,
        Some(oracle.metadata()),
    ));
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 << 20));
    let registry = || SharedDictEvalRegistry::with_onpair_cache(&pool, Some(Arc::clone(&cache)));
    let (first, second) = (registry(), registry());
    let mut view = |r: &SharedDictEvalRegistry| {
        r.get_or_build_onpair_view(&onpair, &mut ctx)
            .expect("build")
            .expect("OnPair")
    };
    let (a, b) = (view(&first), view(&second));
    assert!(
        Arc::ptr_eq(&a, &b),
        "one unpacked dictionary for both queries"
    );
    assert!(a.is_cache_charged(), "the shared cache owns the charge");
    assert_eq!(cache.entry_count(), 1);
    let source = usize::try_from(onpair.nbytes()).expect("bytes");
    for registry in [&first, &second] {
        assert_eq!(registry.reserved_bytes(), source + registry.index_bytes());
    }
    let mut scratch = Vec::new();
    for (i, url) in urls.iter().enumerate().take(40).skip(1) {
        if let Some(x) = url {
            scratch.clear();
            a.decode_row_into(i, &mut scratch);
            assert_eq!(scratch, x.as_bytes(), "row {i}");
        }
    }
    drop((first, second));
    assert_eq!(pool.reserved(), 0);
}

/// Recursively collects all `Dict` / `IndexedDict` values segment IDs from `layout`.
fn collect_dict_values_segments(layout: &vortex::layout::LayoutRef, out: &mut Vec<u32>) {
    use vortex::layout::layouts::dict::{Dict, IndexedDict};
    if let Ok(children) = layout.children() {
        if (layout.is::<Dict>() || layout.is::<IndexedDict>())
            && let Some(values_child) = children.first()
        {
            out.extend(values_child.segment_ids().into_iter().map(|s| *s));
        }
        for child in &children {
            collect_dict_values_segments(child, out);
        }
    }
}

/// Extracts all UTF-8 strings from column 0 across `batches`.
fn collect_first_utf8_col(batches: Vec<RecordBatch>, expected_len: usize) -> Vec<String> {
    use arrow::array::{Array as _, StringArray};
    let mut out = Vec::with_capacity(expected_len);
    for rb in batches {
        if let Some(sv) = rb
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::StringViewArray>()
        {
            out.extend((0..sv.len()).map(|i| sv.value(i).to_owned()));
        } else if let Some(sa) = rb.column(0).as_any().downcast_ref::<StringArray>() {
            out.extend((0..sa.len()).map(|i| sa.value(i).to_owned()));
        } else {
            panic!("unexpected column type: {:?}", rb.column(0).data_type());
        }
    }
    out
}

/// Runs one V2 scan of `obj_path` against `warehouse` and returns all UTF-8
/// values from column 0.
async fn scan_first_utf8_col(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    obj_path: &Path,
    file_len: usize,
    expected_len: usize,
) -> Vec<String> {
    let src = build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let batches = execute_r3_scan(
        warehouse,
        src,
        obj_path,
        file_len,
        schema,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("v2 dict scan");
    collect_first_utf8_col(batches, expected_len)
}

/// Extracts every dictionary values `(segment_id, byte_range)` extent from a
/// sealed Vortex file buffer.
fn values_segment_extents(raw_vortex: &Bytes) -> Vec<(u32, std::ops::Range<u64>)> {
    use vortex::file::OpenOptionsSessionExt as _;

    let opened_local = oracle_vortex_session()
        .open_options()
        .open_buffer(raw_vortex.clone())
        .expect("open local vortex buffer");
    let mut values_seg_ids = Vec::new();
    collect_dict_values_segments(opened_local.footer().layout(), &mut values_seg_ids);
    assert!(
        !values_seg_ids.is_empty(),
        "expected front-coded dictionary values segment"
    );
    let seg_map = opened_local.footer().segment_map();
    values_seg_ids
        .into_iter()
        .map(|seg_id| {
            let spec = seg_map[usize::try_from(seg_id).expect("seg idx")];
            (
                seg_id,
                spec.offset..spec.offset.saturating_add(u64::from(spec.length)),
            )
        })
        .collect()
}

/// Verifies that admitting a front-coded [`FlatDict`] into
/// [`ImmutableFileCache`] evicts its superseded Layer-1 [`UnwrappedSegment`],
/// and that a subsequent scan through Vortex's real `DictReader` serves the
/// warm `FlatDict` without reading or re-caching the raw dictionary values
/// segment from storage.
///
/// # Panics
///
/// Panics if writing/scanning fails, the values `UnwrappedSegment` remains
/// resident after `FlatDict` admission, or the warm scan re-reads the values
/// segment.
#[tokio::test]
async fn flat_dict_admission_evicts_unwrapped_segment_and_warm_dict_reader_skips_storage() {
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field, Schema};
    use object_store::ObjectStoreExt as _;

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, false)]));
    let urls: Vec<String> = (0..65_536_usize)
        .map(|i| {
            format!(
                "https://www.example.com/category/{:03}/article/page-with-long-prefix-{:04}-payload-padding-segment",
                i % 16,
                i % 1_024
            )
        })
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(urls.clone()))],
    )
    .expect("batch");
    let raw_vortex = write_r3_two_layer_sealed(&batch, "front_coded_evict");
    let file_len = raw_vortex.len();
    let values_extents = values_segment_extents(&raw_vortex);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let rel_path = "warehouse/t/front_coded_evict.vortex";
    let obj_path = Path::from(rel_path);
    warehouse
        .storage()
        .objects()
        .put(&obj_path, raw_vortex.into())
        .await
        .expect("put vortex object");

    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache")
        .clone();
    let object = ObjectIdentity::from_path(rel_path, None);
    let expected_dict_key =
        crate::storage::file_cache::FlatDictKey::logical(*FIXTURE_TENANT, object, 0, 0);

    // 1. Cold scan admits the exact FlatDict and evicts every values UnwrappedSegment.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&obj_path, *FIXTURE_TENANT);
    assert_eq!(
        scan_first_utf8_col(&warehouse, &schema, &obj_path, file_len, urls.len()).await,
        urls
    );
    assert!(
        file_cache.get_flat_dict_any(&expected_dict_key).is_some(),
        "expected exact FlatDictKey {expected_dict_key:?} to be resident"
    );
    for (seg_id, _) in &values_extents {
        assert!(!file_cache.contains_unwrapped_segment(&UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object,
            segment_id: *seg_id,
        }));
    }

    // 2. Evict ONLY raw RangeCache entries (keeping the exact FlatDict warm!);
    //    warm scan must short-circuit with zero reads overlapping any values segment.
    warehouse
        .storage()
        .data_cache()
        .expect("range_cache")
        .clear();
    assert!(
        file_cache.get_flat_dict_any(&expected_dict_key).is_some(),
        "exact FlatDict must remain resident before warm scan"
    );
    let reads_before = log.ranges(file_len as u64).len();
    assert_eq!(
        scan_first_utf8_col(&warehouse, &schema, &obj_path, file_len, urls.len()).await,
        urls
    );
    let all_ranges = log.ranges(file_len as u64);
    let new_ranges = &all_ranges[reads_before..];
    for (seg_id, values_range) in &values_extents {
        assert!(
            !new_ranges
                .iter()
                .any(|r| r.start < values_range.end && r.end > values_range.start),
            "warm scan must skip reading dictionary values seg {seg_id} range {values_range:?}; got {new_ranges:?}"
        );
        assert!(!file_cache.contains_unwrapped_segment(&UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object,
            segment_id: *seg_id,
        }));
    }
}

/// Fixture output for [`build_filtered_dict_v2_bytes`].
struct FilteredDictV2Fixture {
    /// Two-column `(id, url)` schema.
    schema: SchemaRef,
    /// Row `id` values.
    ids: Vec<i64>,
    /// Row `url` values.
    urls: Vec<String>,
    /// Sealed two-layer Vortex file bytes.
    raw: Bytes,
    /// Dictionary values `(segment_id, byte_range)` extents in `raw`.
    values_ranges: Vec<(u32, std::ops::Range<u64>)>,
}

/// Builds a two-column `(id: Int64, url: Utf8)` sealed two-layer Vortex file
/// across multiple row chunks so filtered V2 scans exercise repeated conjuncts,
/// partial masks, split reuse, and dictionary value prefetching.
fn build_filtered_dict_v2_bytes() -> FilteredDictV2Fixture {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::file::OpenOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));
    // 163,840 rows across 5 × 32,768 chunks exceeds Vortex's 131,072-row
    // filtered execution chunk size so filtered V2 scans genuinely span
    // multiple splits and reuse dictionary values across chunks.
    let ids: Vec<i64> = (0..163_840_i64).collect();
    let urls: Vec<String> = (0..163_840_usize)
        .map(|i| {
            format!(
                "https://www.example.com/category/{:03}/article/page-with-long-prefix-{:04}-payload-padding-segment",
                i % 16,
                i % 1_024
            )
        })
        .collect();
    let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        &schema,
        "filtered_dict_v2",
        crate::vortex::VortexWriterOptions {
            two_layer_compact: true,
            ..crate::vortex::VortexWriterOptions::default()
        },
    )
    .expect("open writer");
    for chunk in 0..5 {
        let start = chunk * 32_768;
        let end = start + 32_768;
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids[start..end].to_vec())),
                Arc::new(StringArray::from(urls[start..end].to_vec())),
            ],
        )
        .expect("chunk batch");
        writer.write(&batch).expect("write chunk");
    }
    let raw = Bytes::from(writer.finish(*FIXTURE_TENANT, None).expect("finish").2);
    let opened = oracle_vortex_session()
        .open_options()
        .open_buffer(raw.clone())
        .expect("open local");
    let mut seg_ids = Vec::new();
    collect_dict_values_segments(opened.footer().layout(), &mut seg_ids);
    assert!(!seg_ids.is_empty(), "expected dict values segments");
    let seg_map = opened.footer().segment_map();
    let ranges = seg_ids
        .into_iter()
        .map(|id| {
            let spec = seg_map[usize::try_from(id).expect("idx")];
            (id, spec.offset..spec.offset.saturating_add(u64::from(spec.length)))
        })
        .collect();
    FilteredDictV2Fixture {
        schema,
        ids,
        urls,
        raw,
        values_ranges: ranges,
    }
}

/// Executes one filtered V2 scan over `(id, url)` with repeated conjuncts on
/// `id` plus a dictionary equality predicate on `url` and returns the exact
/// sorted `(id, url)` matched rows.
async fn run_filtered_dict_v2_scan(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    obj_path: &Path,
    file_len: usize,
    target_url: &str,
) -> Vec<(i64, String)> {
    use arrow::array::{Array as _, Int64Array, StringArray, StringViewArray};
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
    use datafusion::scalar::ScalarValue;

    let id_ge = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("id", 0)),
        Operator::GtEq,
        Arc::new(Literal::new(ScalarValue::Int64(Some(1_000)))),
    )) as Arc<dyn datafusion::physical_expr::PhysicalExpr>;
    let id_lt = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("id", 0)),
        Operator::Lt,
        Arc::new(Literal::new(ScalarValue::Int64(Some(150_000)))),
    )) as Arc<dyn datafusion::physical_expr::PhysicalExpr>;
    let url_eq = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 1)),
        Operator::Eq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(target_url.to_owned())))),
    )) as Arc<dyn datafusion::physical_expr::PhysicalExpr>;

    let options = datafusion::config::ConfigOptions::new();
    let base = build_r3_scan_source(warehouse, schema, R3ScanBinding::V2, true, *FIXTURE_TENANT);
    let pushed = base
        .try_pushdown_filters(vec![id_ge, id_lt, url_eq], &options)
        .expect("pushdown filters");
    let source = pushed.updated_node.expect("updated source");
    let batches = execute_r3_scan(
        warehouse,
        source,
        obj_path,
        file_len,
        schema,
        RecordingMemoryPool::new(64 * 1024 * 1024),
    )
    .await
    .expect("filtered v2 scan");
    let mut rows = Vec::new();
    for rb in batches {
        let id_col = rb
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64 id");
        for i in 0..rb.num_rows() {
            let url = if let Some(sv) = rb.column(1).as_any().downcast_ref::<StringViewArray>() {
                sv.value(i).to_owned()
            } else {
                rb.column(1)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("utf8 url")
                    .value(i)
                    .to_owned()
            };
            rows.push((id_col.value(i), url));
        }
    }
    rows.sort_unstable();
    rows
}

/// Verifies multi-split filtered V2 scans (>131,072 rows) with multiple
/// conjuncts, partial masks, and split reuse return exact row sets while
/// skipping storage reads for warm front-coded dictionary values segments.
///
/// # Panics
///
/// Panics if filtered rows diverge, `FlatDict` is evicted, or warm filtered
/// execution reads any byte overlapping the dictionary values segments.
#[tokio::test]
async fn filtered_v2_warm_scan_skips_dict_values_prefetch_and_storage_reads() {
    use object_store::ObjectStoreExt as _;

    let FilteredDictV2Fixture {
        schema,
        ids,
        urls,
        raw,
        values_ranges,
    } = build_filtered_dict_v2_bytes();
    let file_len = raw.len();
    let target_url = urls[42].clone();
    let expected_rows: Vec<(i64, String)> = ids
        .iter()
        .zip(urls.iter())
        .filter(|(id, u)| **id >= 1_000 && **id < 150_000 && **u == target_url)
        .map(|(&id, u)| (id, u.clone()))
        .collect();
    assert!(expected_rows.len() > 100);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_r3_logged_warehouse(dir.path(), &log, &oracle);
    let rel_path = "warehouse/t/filtered_dict_v2.vortex";
    let obj_path = Path::from(rel_path);
    warehouse
        .storage()
        .objects()
        .put(&obj_path, raw.into())
        .await
        .expect("put object");

    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache")
        .clone();
    let object = ObjectIdentity::from_path(rel_path, None);
    let expected_dict_key =
        crate::storage::file_cache::FlatDictKey::logical(*FIXTURE_TENANT, object, 1, 0);

    // 1. Cold filtered scan admits FlatDict and evicts values UnwrappedSegments.
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&obj_path, *FIXTURE_TENANT);
    assert_eq!(
        run_filtered_dict_v2_scan(&warehouse, &schema, &obj_path, file_len, &target_url).await,
        expected_rows
    );
    assert!(file_cache.get_flat_dict_any(&expected_dict_key).is_some());
    for (seg_id, _) in &values_ranges {
        assert!(!file_cache.contains_unwrapped_segment(&UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object,
            segment_id: *seg_id,
        }));
    }

    // 2. Evict ONLY RangeCache; repeated warm filtered scans across multiple
    //    splits must return exact rows and never read any values segment.
    warehouse
        .storage()
        .data_cache()
        .expect("range_cache")
        .clear();
    assert!(file_cache.get_flat_dict_any(&expected_dict_key).is_some());
    let reads_before = log.ranges(file_len as u64).len();
    for _ in 0..2 {
        assert_eq!(
            run_filtered_dict_v2_scan(&warehouse, &schema, &obj_path, file_len, &target_url).await,
            expected_rows
        );
    }
    let all_ranges = log.ranges(file_len as u64);
    let new_ranges = &all_ranges[reads_before..];
    for (seg_id, range) in &values_ranges {
        assert!(
            !new_ranges
                .iter()
                .any(|r| r.start < range.end && r.end > range.start),
            "warm filtered scan must skip reading dict values seg {seg_id} range {range:?}; got {new_ranges:?}"
        );
        assert!(!file_cache.contains_unwrapped_segment(&UnwrappedSegmentKey {
            tenant_id: *FIXTURE_TENANT,
            object,
            segment_id: *seg_id,
        }));
    }
}

/// Encodes non-null `entries` as a front-coded UTF-8 `VarBinViewArray` whose
/// views and data buffers are tagged with `seg_identity`.
fn tagged_front_coded_utf8(
    entries: &[&str],
    seg_identity: SegmentIdentity,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> vortex::array::ArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinViewArray;

    let refs: Vec<Option<&str>> = entries.iter().copied().map(Some).collect();
    let encoded_vbv = encode_front_coded_test_utf8(&refs)
        .execute::<VarBinViewArray>(exec_ctx)
        .expect("encoded vbv");
    let path_hash = path_hash_of("front-coded-step2-test.vortex");
    let tagged_views = SegmentExternalOwner::tag_buffer(
        encoded_vbv.views_handle().to_host_sync(),
        seg_identity,
        path_hash,
    );
    let tagged_data: Arc<[BufferHandle]> = encoded_vbv
        .data_buffers()
        .iter()
        .map(|h| {
            BufferHandle::new_host(SegmentExternalOwner::tag_buffer(
                h.to_host_sync(),
                seg_identity,
                path_hash,
            ))
        })
        .collect();
    VarBinViewArray::new_handle(
        BufferHandle::new_host(tagged_views),
        tagged_data,
        vortex::array::dtype::DType::Utf8(vortex::array::dtype::Nullability::NonNullable),
        vortex::array::validity::Validity::NonNullable,
    )
    .into_array()
}

/// Verifies that clearing `dict_slices` (simulating > 65,536-entry eviction)
/// can never alias an unmapped physical segment `seg_id` onto a legitimately
/// mapped dictionary whose `(col_id, dict_slice_id)` equals `(seg_id, seg_id)`.
///
/// # Panics
///
/// Panics if pre-read or post-read lookup returns another dictionary's strings.
#[tokio::test]
async fn dict_slices_eviction_cannot_alias_unmapped_segment_to_mapped_flat_dict() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::array::dtype::{DType, Nullability};
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
    let attempt = VortexAttemptContext::new();
    let dict_slices = Arc::new(RwLock::new(HashMap::new()));
    let tenant = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path("warehouse/t/collide.vortex", None);

    // Map seg 2 -> logical (col_id=5, slice_id=5), deliberately colliding with
    // unmapped fallback (seg_id=5, seg_id=5) for seg 5!
    dict_slices.write().expect("w").insert((object, 2), (5, 5));
    dict_slices.write().expect("w").insert((object, 5), (1, 0));

    let seg2_vals = tagged_front_coded_utf8(
        &["alpha-entry-0", "alpha-entry-1"],
        SegmentIdentity {
            tenant_id: tenant,
            object,
            segment_id: 2,
        },
        &mut exec_ctx,
    );
    let seg5_vals = tagged_front_coded_utf8(
        &["omega-entry-0", "omega-entry-1"],
        SegmentIdentity {
            tenant_id: tenant,
            object,
            segment_id: 5,
        },
        &mut exec_ctx,
    );

    let fc = FrontCodedDictCache::new(Arc::clone(&file_cache), attempt, Arc::clone(&dict_slices));
    let out2 = fc
        .decode_front_coded(seg2_vals, &mut exec_ctx)
        .expect("admit seg 2")
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("vbv2");
    assert_eq!(out2.bytes_at(0).as_slice(), b"alpha-entry-0");

    // Simulate > 65,536-entry map eviction.
    dict_slices.write().expect("w").clear();

    // 1. Pre-read lookup for unmapped seg 5 must decline (None), never returning seg 2.
    assert!(
        fc.try_get_cached_front_coded(
            *tenant.as_uuid().as_bytes(),
            object.to_bytes(),
            5,
            &DType::Utf8(Nullability::NonNullable),
            2,
        )
        .is_none(),
        "unmapped pre-read lookup must never alias logical (5, 5)"
    );

    // 2. Post-read sync & async decode for unmapped seg 5 must return seg 5's own values.
    let out5_sync = fc
        .decode_front_coded(seg5_vals.clone(), &mut exec_ctx)
        .expect("decode seg 5 sync")
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("vbv5 sync");
    assert_eq!(out5_sync.bytes_at(0).as_slice(), b"omega-entry-0");
    assert_eq!(out5_sync.bytes_at(1).as_slice(), b"omega-entry-1");

    let out5_async = fc
        .decode_front_coded_async(seg5_vals, &session)
        .await
        .expect("decode seg 5 async")
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("vbv5 async");
    assert_eq!(out5_async.bytes_at(0).as_slice(), b"omega-entry-0");
    assert_eq!(out5_async.bytes_at(1).as_slice(), b"omega-entry-1");
}

/// Verifies that clearing `dict_slices` between hash-only dictionary deferral
/// and downstream predicate/Arrow consumption preserves deferred front-coded
/// provenance so raw encoded bytes are never exposed as decoded strings.
///
/// # Panics
///
/// Panics if `DeferredFrontCoded::detect` fails or Arrow expansion exposes
/// raw front-coded prefix bytes after `dict_slices` eviction.
#[test]
fn deferred_hash_only_front_coded_survives_dict_slices_eviction() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind_hash_only_cols([9_u32]);
    let tenant = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path("warehouse/t/deferred_evict.vortex", None);
    let identity = SegmentIdentity {
        tenant_id: tenant,
        object,
        segment_id: 4,
    };
    let dict_slices = Arc::new(RwLock::new(HashMap::from([((object, 4), (9_u32, 0_u32))])));
    let fc = Arc::new(FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        Arc::clone(&attempt),
        Arc::clone(&dict_slices),
    ));
    let session = oracle_vortex_session().with_some(VortexFrontCodedCacheSession(Arc::clone(&fc)));
    let mut exec_ctx = session.create_execution_ctx();
    let raw_fc = tagged_front_coded_utf8(
        &["shared-prefix-alpha", "shared-prefix-beta"],
        identity,
        &mut exec_ctx,
    );

    // 1. Hash-only decode defers raw front-coded values and records provenance.
    let deferred = fc
        .decode_front_coded(raw_fc, &mut exec_ctx)
        .expect("defer hash-only");

    // 2. Evict `dict_slices` before downstream consumption.
    dict_slices.write().expect("w").clear();

    // 3. Deferred detection and Arrow fallback must still identify and decode
    //    the original strings rather than exposing raw front-coded bytes.
    assert!(
        DeferredFrontCoded::detect(&deferred, &exec_ctx).is_some(),
        "DeferredFrontCoded::detect must survive dict_slices eviction"
    );
    let expanded = expand_front_coded_values_for_arrow(deferred, &mut exec_ctx)
        .expect("expand deferred")
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("vbv");
    assert_eq!(expanded.bytes_at(0).as_slice(), b"shared-prefix-alpha");
    assert_eq!(expanded.bytes_at(1).as_slice(), b"shared-prefix-beta");
}

/// Evaluates `url = needle` through Top-K's [`Phase1RowFilter`] path on `values`.
fn eval_top_k_url_eq(
    needle: &str,
    values: &vortex::array::ArrayRef,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> Vec<bool> {
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};

    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, false)]));
    let expr: Arc<dyn datafusion::physical_expr::PhysicalExpr> = Arc::new(BinaryExpr::new(
        Arc::new(Column::new("url", 0)),
        Operator::Eq,
        Arc::new(Literal::new(ScalarValue::Utf8(Some(needle.to_owned())))),
    ));
    crate::fused::top_k_scan::evaluate_dict_values_with_top_k_filter_for_test(
        expr, schema, values, exec_ctx,
    )
    .expect("top-k predicate evaluates")
}

/// Verifies that filling the hash-only deferred provenance table to
/// [`MAX_FINGERPRINT_CACHE_ENTRIES`] retains every earlier deferred
/// dictionary's provenance for Top-K predicate evaluation and expands
/// overflow dictionaries instead of silently clearing the map or leaking raw
/// front-coded bytes.
///
/// # Panics
///
/// Panics if earlier deferred provenance is lost, Top-K predicate evaluation
/// returns wrong verdicts, or the overflow dictionary is not expanded.
#[test]
fn deferred_hash_only_front_coded_retains_provenance_at_capacity_and_evaluates_top_k_predicate() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let file_cache = Arc::new(ImmutableFileCache::new(32 << 20, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind_hash_only_cols([9_u32]);
    let tenant = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path("warehouse/t/deferred_cap.vortex", None);

    let cap = u32::try_from(MAX_FINGERPRINT_CACHE_ENTRIES).expect("u32 cap");
    let slices_map: HashMap<_, _> = (0..=cap).map(|seg| ((object, seg), (9_u32, seg))).collect();
    let dict_slices = Arc::new(RwLock::new(slices_map));
    let fc = Arc::new(FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        Arc::clone(&attempt),
        Arc::clone(&dict_slices),
    ));
    let session = oracle_vortex_session().with_some(VortexFrontCodedCacheSession(Arc::clone(&fc)));
    let mut exec_ctx = session.create_execution_ctx();

    let first_id = SegmentIdentity {
        tenant_id: tenant,
        object,
        segment_id: 0,
    };
    let first_raw = tagged_front_coded_utf8(
        &["shared-prefix-alpha", "shared-prefix-beta"],
        first_id,
        &mut exec_ctx,
    );
    let first_deferred = fc
        .decode_front_coded(first_raw, &mut exec_ctx)
        .expect("defer first");

    for seg in 1..cap {
        let id = SegmentIdentity {
            tenant_id: tenant,
            object,
            segment_id: seg,
        };
        assert!(
            fc.record_hash_only_front_coded_key(
                id,
                crate::storage::file_cache::FlatDictKey::logical(tenant, object, 9, seg),
            )
            .expect("record within capacity"),
            "entry {seg} within capacity must be admitted"
        );
    }

    let overflow_raw = tagged_front_coded_utf8(
        &["overflow-prefix-alpha", "overflow-prefix-beta"],
        SegmentIdentity {
            tenant_id: tenant,
            object,
            segment_id: cap,
        },
        &mut exec_ctx,
    );
    let overflow_decoded = fc
        .decode_front_coded(overflow_raw, &mut exec_ctx)
        .expect("overflow expands");
    assert!(
        DeferredFrontCoded::detect(&overflow_decoded, &exec_ctx).is_none(),
        "overflow dictionary must be expanded rather than deferred untracked"
    );
    let overflow_vbv = overflow_decoded
        .clone()
        .execute::<VarBinViewArray>(&mut exec_ctx)
        .expect("overflow vbv");
    assert_eq!(overflow_vbv.bytes_at(0).as_slice(), b"overflow-prefix-alpha");
    assert_eq!(overflow_vbv.bytes_at(1).as_slice(), b"overflow-prefix-beta");

    assert!(
        DeferredFrontCoded::detect(&first_deferred, &exec_ctx).is_some(),
        "earlier deferred dictionary provenance must survive capacity overflow"
    );
    assert_eq!(
        eval_top_k_url_eq("shared-prefix-beta", &first_deferred, &mut exec_ctx),
        vec![false, true]
    );
    assert_eq!(
        eval_top_k_url_eq("overflow-prefix-beta", &overflow_decoded, &mut exec_ctx),
        vec![false, true]
    );
}

/// Re-admits a raw Layer-1 [`UnwrappedSegment`] for `unwrapped_key` into
/// `cache` and verifies residency.
fn re_admit_test_unwrapped(cache: &ImmutableFileCache, unwrapped_key: UnwrappedSegmentKey) {
    use vortex::buffer::ByteBuffer;
    cache
        .get_or_insert_unwrapped_segment(unwrapped_key, 64, || -> Result<_, ()> {
            Ok(crate::storage::file_cache::UnwrappedSegment {
                bytes: ByteBuffer::from(vec![0x77_u8; 64]),
            })
        })
        .expect("admit unwrapped");
    assert!(cache.contains_unwrapped_segment(&unwrapped_key));
}

/// Verifies both sync and async post-read `FlatDict` hits evict a re-admitted
/// `UnwrappedSegment` for `fc`.
async fn assert_sync_and_async_hit_evicts_unwrapped(
    file_cache: &ImmutableFileCache,
    unwrapped_key: UnwrappedSegmentKey,
    fc: &FrontCodedDictCache,
    raw_fc: &vortex::array::ArrayRef,
    session: &vortex::session::VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
    label: &str,
) {
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    re_admit_test_unwrapped(file_cache, unwrapped_key);
    let _ = fc
        .decode_front_coded(raw_fc.clone(), exec_ctx)
        .unwrap_or_else(|err| panic!("{label} sync: {err}"));
    assert!(
        !file_cache.contains_unwrapped_segment(&unwrapped_key),
        "{label} sync must evict raced UnwrappedSegment"
    );

    re_admit_test_unwrapped(file_cache, unwrapped_key);
    let _ = fc
        .decode_front_coded_async(raw_fc.clone(), session)
        .await
        .unwrap_or_else(|err| panic!("{label} async: {err}"));
    assert!(
        !file_cache.contains_unwrapped_segment(&unwrapped_key),
        "{label} async must evict raced UnwrappedSegment"
    );
}

/// [`ObjectStore`] wrapper coordinating two concurrent production scans across
/// their cold dictionary values segment fetch: both readers miss pre-read
/// lookup and arrive at `both_past_pre_read`; reader 0 completes and admits
/// `FlatDict`, then `release_second` lets reader 1 finish its storage read and
/// re-admit the raced Layer-1 [`UnwrappedSegment`] through production
/// `CachedSegments` before entering post-read reconciliation.
#[derive(Debug)]
struct RaceCoordinatingStore {
    /// Underlying local object store.
    inner: Arc<dyn object_store::ObjectStore>,
    /// Byte range of the dictionary values segment to coordinate.
    values_range: std::ops::Range<u64>,
    /// Number of cold values segment reads observed.
    values_reads: Arc<std::sync::atomic::AtomicUsize>,
    /// Two-party barrier proving both scans missed pre-read lookup concurrently.
    both_past_pre_read: Arc<tokio::sync::Barrier>,
    /// Signal fired after reader 0 admits `FlatDict` and evicts its `UnwrappedSegment`.
    release_second: Arc<tokio::sync::Notify>,
}

impl RaceCoordinatingStore {
    /// Returns whether `range` is an exact read of the tracked dictionary
    /// values segment (excluding any footer tail `initial_read`).
    fn is_values_segment_read(&self, range: &std::ops::Range<u64>) -> bool {
        *range == self.values_range
    }

    /// Synchronizes the two racing values reads before issuing storage I/O.
    async fn gate_values_read(&self) {
        let seq = self
            .values_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if seq < 2 {
            self.both_past_pre_read.wait().await;
            if seq == 1 {
                self.release_second.notified().await;
            }
        }
    }
}

impl std::fmt::Display for RaceCoordinatingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LoggedStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl object_store::ObjectStore for RaceCoordinatingStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if let Some(object_store::GetRange::Bounded(ref range)) = options.range
            && self.is_values_segment_read(range)
        {
            self.gate_values_read().await;
        }
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<Bytes>> {
        if ranges.iter().any(|r| self.is_values_segment_read(r)) {
            self.gate_values_read().await;
        }
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<Path>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&Path>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: object_store::RenameOptions,
    ) -> object_store::Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}

/// Builds a local warehouse wrapped in [`RaceCoordinatingStore`] for
/// deterministic concurrent pre-read miss coordination.
fn build_race_warehouse(
    root: &std::path::Path,
    oracle: &crate::resources::OracleResources,
    values_range: std::ops::Range<u64>,
    values_reads: Arc<std::sync::atomic::AtomicUsize>,
    both_past_pre_read: Arc<tokio::sync::Barrier>,
    release_second: Arc<tokio::sync::Notify>,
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
    .expect("policy");
    let storage = BifrostStorage::new(
        &wyrd_storage::BackendConfig::Local {
            root: root.to_path_buf(),
        },
        policy,
    )
    .expect("storage")
    .with_oracle_caches(&oracle.metadata())
    .expect("oracle caches")
    .with_objects_for_test(move |inner| {
        Arc::new(RaceCoordinatingStore {
            inner,
            values_range,
            values_reads,
            both_past_pre_read,
            release_second,
        })
    });
    Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", root.display()),
    ))
}

/// Builds the 2-column `(url, pad)` race fixture batch and returns `(schema, urls, raw_vortex, url_values_seg_id, url_values_range)`.
fn build_front_coded_race_fixture() -> (SchemaRef, Vec<String>, Bytes, u32, std::ops::Range<u64>) {
    use arrow::array::StringArray;
    use arrow::datatypes::{DataType, Field, Schema};
    use std::fmt::Write as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("url", DataType::Utf8, false),
        Field::new("pad", DataType::Utf8, false),
    ]));
    let urls: Vec<String> = (0..65_536_usize)
        .map(|i| {
            format!(
                "https://www.example.com/race/{:03}/entry-with-shared-prefix-{:04}",
                i % 16,
                i % 1_024
            )
        })
        .collect();
    // Trailing high-entropy dictionary column flushes after `url`'s dictionary
    // values so `url`'s values segment lies > 64 KiB before EOF (strictly
    // outside Vortex's footer tail `initial_read`).
    let pad_dict: Vec<String> = (0..4_096_u64)
        .map(|k| {
            let mut s = String::with_capacity(64);
            for w in 0..4_u64 {
                let mut z = k
                    .wrapping_mul(4)
                    .wrapping_add(w)
                    .wrapping_add(0x9E37_79B9_7F4A_7C15);
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let _ = write!(s, "{z:016x}");
            }
            s
        })
        .collect();
    let pad: Vec<&str> = (0..65_536_usize)
        .map(|i| pad_dict[i % pad_dict.len()].as_str())
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(urls.clone())),
            Arc::new(StringArray::from(pad)),
        ],
    )
    .expect("batch");
    let raw_vortex = write_r3_two_layer_sealed(&batch, "front_coded_race");
    let file_len = raw_vortex.len();
    let values_extents = values_segment_extents(&raw_vortex);
    assert!(
        values_extents.len() >= 2,
        "expected url and pad values segments"
    );
    let (values_seg_id, values_range) = values_extents[0].clone();
    assert!(
        (file_len as u64).saturating_sub(values_range.end) > 65_536,
        "url values segment must lie outside Vortex's 64 KiB footer initial_read"
    );
    (schema, urls, raw_vortex, values_seg_id, values_range)
}

/// Verifies through real concurrent production Vortex scans coordinated at the
/// storage/segment boundary that when two readers miss pre-read lookup
/// simultaneously, reader A admits `FlatDict` (evicting its `UnwrappedSegment`)
/// and reader B then finishes reading and re-admits the raw `UnwrappedSegment`,
/// reader B's post-read hit reconciles and evicts the raced `UnwrappedSegment`.
///
/// # Panics
///
/// Panics if both readers do not race through cold segment fetch, results
/// differ, or any raced `UnwrappedSegment` remains resident.
#[tokio::test]
async fn concurrent_post_read_flat_dict_hit_evicts_raced_unwrapped_segment() {
    use object_store::ObjectStoreExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (schema, urls, raw_vortex, values_seg_id, values_range) = build_front_coded_race_fixture();
    let file_len = raw_vortex.len();

    let values_reads = Arc::new(AtomicUsize::new(0));
    let both_past_pre_read = Arc::new(tokio::sync::Barrier::new(2));
    let release_second = Arc::new(tokio::sync::Notify::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let oracle = crate::resources::OracleResources::for_test();
    let warehouse = build_race_warehouse(
        dir.path(),
        &oracle,
        values_range,
        Arc::clone(&values_reads),
        Arc::clone(&both_past_pre_read),
        Arc::clone(&release_second),
    );

    let rel_path = "warehouse/t/front_coded_race.vortex";
    let obj_path = Path::from(rel_path);
    warehouse
        .storage()
        .objects()
        .put(&obj_path, raw_vortex.into())
        .await
        .expect("put vortex object");
    warehouse.storage().clear_data_cache_for_test();
    opened_vortex_file_cache().invalidate_and_sync(&obj_path, *FIXTURE_TENANT);

    let file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache")
        .clone();
    let object = ObjectIdentity::from_path(rel_path, None);
    let expected_dict_key =
        crate::storage::file_cache::FlatDictKey::logical(*FIXTURE_TENANT, object, 0, 0);
    let unwrapped_key = UnwrappedSegmentKey {
        tenant_id: *FIXTURE_TENANT,
        object,
        segment_id: values_seg_id,
    };

    let mut task_a = tokio::spawn({
        let (wh, sch, p, n) = (
            Arc::clone(&warehouse),
            Arc::clone(&schema),
            obj_path.clone(),
            urls.len(),
        );
        async move { scan_first_utf8_col(&wh, &sch, &p, file_len, n).await }
    });
    let mut task_b = tokio::spawn({
        let (wh, sch, p, n) = (warehouse, schema, obj_path, urls.len());
        async move { scan_first_utf8_col(&wh, &sch, &p, file_len, n).await }
    });

    let url_evictions = || {
        file_cache
            .removed_unwrapped_keys_for_test()
            .into_iter()
            .filter(|k| *k == unwrapped_key)
            .count()
    };

    let assert_first_done = || {
        assert!(file_cache.get_flat_dict_any(&expected_dict_key).is_some());
        assert!(!file_cache.contains_unwrapped_segment(&unwrapped_key));
        assert_eq!(
            url_evictions(),
            1,
            "first scan must positively admit and evict exact url values UnwrappedSegment"
        );
        release_second.notify_one();
    };

    let (out_first, out_second) = tokio::select! {
        res = &mut task_a => {
            assert_first_done();
            (res.expect("scan a"), task_b.await.expect("scan b"))
        }
        res = &mut task_b => {
            assert_first_done();
            (res.expect("scan b"), task_a.await.expect("scan a"))
        }
    };
    assert_eq!(out_first, urls);
    assert_eq!(out_second, urls);
    assert_eq!(
        values_reads.load(Ordering::SeqCst),
        2,
        "both concurrent scans must miss pre-read lookup and enter storage read"
    );
    assert!(file_cache.get_flat_dict_any(&expected_dict_key).is_some());
    assert!(
        !file_cache.contains_unwrapped_segment(&unwrapped_key),
        "raced UnwrappedSegment must be evicted by post-read reconciliation"
    );
    assert_eq!(
        url_evictions(),
        2,
        "second racing scan must positively re-admit and evict exact url values UnwrappedSegment"
    );
}

/// Verifies post-read `FlatDict` hit reconciliation evicts any raced
/// `UnwrappedSegment` across all eight sync/async decode modes (expanded,
/// length-only, hash-only, and emptiness-only).
///
/// # Panics
///
/// Panics if any decode mode leaves a raced `UnwrappedSegment` resident.
#[tokio::test]
async fn post_read_flat_dict_hit_reconciles_all_decode_modes() {
    use vortex::array::VortexSessionExecute as _;
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

    let session = oracle_vortex_session();
    let mut exec_ctx = session.create_execution_ctx();
    let file_cache = Arc::new(ImmutableFileCache::new(16 << 20, None));
    let tenant = DataTenantId::new_v7();
    let object = ObjectIdentity::from_path("warehouse/t/race_modes.vortex", None);
    let identity = SegmentIdentity {
        tenant_id: tenant,
        object,
        segment_id: 7,
    };
    let unwrapped_key = UnwrappedSegmentKey {
        tenant_id: tenant,
        object,
        segment_id: 7,
    };
    let dict_slices = Arc::new(RwLock::new(HashMap::from([((object, 7), (3_u32, 0_u32))])));
    let raw_fc = tagged_front_coded_utf8(&["race-a", "race-b"], identity, &mut exec_ctx);

    let fc_seed = FrontCodedDictCache::new(
        Arc::clone(&file_cache),
        VortexAttemptContext::new(),
        Arc::clone(&dict_slices),
    );
    let _ = fc_seed
        .decode_front_coded(raw_fc.clone(), &mut exec_ctx)
        .expect("seed flat dict");

    let len_attempt = VortexAttemptContext::new();
    len_attempt.bind_length_only_cols([(3_u32, FrontCodedLengthDemand::ByteLengthsAndEmptiness)]);
    let hash_attempt = VortexAttemptContext::new();
    hash_attempt.bind_hash_only_cols([3_u32]);
    let emp_attempt = VortexAttemptContext::new();
    emp_attempt.bind_hash_only_emptiness_cols([3_u32]);

    for (label, attempt) in [
        ("expanded", VortexAttemptContext::new()),
        ("length-only", len_attempt),
        ("hash-only", hash_attempt),
        ("emptiness-only", emp_attempt),
    ] {
        let fc =
            FrontCodedDictCache::new(Arc::clone(&file_cache), attempt, Arc::clone(&dict_slices));
        assert_sync_and_async_hit_evicts_unwrapped(
            &file_cache,
            unwrapped_key,
            &fc,
            &raw_fc,
            &session,
            &mut exec_ctx,
            label,
        )
        .await;
    }
}
