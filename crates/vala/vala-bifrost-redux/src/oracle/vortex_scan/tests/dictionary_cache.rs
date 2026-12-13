/// Concurrent cold misses against [`FrontCodedDictCache`] for the same
/// compressed front-coded dictionary must coalesce BEFORE decompression and
/// prefix-scanning so only 1 leader runs `estimate_cold_miss` and builds
/// the [`FlatDict`] (`prefix_scans == 1`, `flat_dict_builds == 1`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn front_coded_dict_cache_single_flight_cold_miss_decodes_once() {
    use futures_util::TryStreamExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;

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

    let serialize_tagged = |path_str: &'static str, seg_id: u32| {
        let sess = session.clone();
        let leaf = compressed_leaf.clone();
        async move {
            let mut buf = Vec::new();
            sess.write_options()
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
            let opened = sess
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
    };

    // 1. Async concurrent cold misses: pause leader inside `try_get_or_insert_flat_dict_async`
    //    so all 7 followers deterministically arrive while the leader is in-flight.
    let file_cache = Arc::new(ImmutableFileCache::new(64 * 1024 * 1024, None));
    let pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&pause)));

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
    let tagged_async = serialize_tagged("tenant/single_flight_async.vortex", 71).await;

    let leader = tokio::spawn({
        let cache = Arc::clone(&fc_cache);
        let arr = tagged_async.clone();
        let sess = session.clone();
        async move { cache.decode_front_coded_async(arr, &sess).await }
    });
    pause.wait_leader_entered().await;

    let mut followers = Vec::new();
    for _ in 0..7 {
        let cache = Arc::clone(&fc_cache);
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
        assert_eq!(arr.len(), raw_strs.len());
    }
    assert_eq!(leader_arr.len(), raw_strs.len());

    let async_stats = file_cache.dict_hot_path_stats();
    assert_eq!(
        async_stats.prefix_scans, 1,
        "concurrent async cold misses must prefix-scan exactly once"
    );
    assert_eq!(
        async_stats.flat_dict_builds, 1,
        "concurrent async cold misses must build FlatDict exactly once"
    );

    // 2. Sync concurrent cold misses via `decode_front_coded`.
    let sync_pause = crate::storage::file_cache::TestFlightPause::new();
    file_cache.set_flat_dict_pause(Some(Arc::clone(&sync_pause)));
    let tagged_sync = serialize_tagged("tenant/single_flight_sync.vortex", 72).await;

    let sync_leader = tokio::task::spawn_blocking({
        let cache = Arc::clone(&fc_cache);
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
        let cache = Arc::clone(&fc_cache);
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
    assert_eq!(sync_leader_arr.len(), raw_strs.len());
    for f in sync_followers {
        let arr = f
            .await
            .expect("sync follower join")
            .expect("sync follower decode succeeds");
        assert_eq!(arr.len(), raw_strs.len());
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
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;

    const PARTIAL_TAIL: usize = 1_234;
    const TOTAL_ROWS: usize = VORTEX_EXECUTION_BATCH_ROWS + PARTIAL_TAIL;
    let ids: Vec<i64> = (0..i64::try_from(TOTAL_ROWS).expect("rows fit i64")).collect();
    let expected_sum: i64 = ids.iter().sum();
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
        let config =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source))
                .with_file_group(FileGroup::new(vec![PartitionedFile::new(
                    path.to_string(),
                    size,
                )]))
                .build();

        // 1. Direct FileOpener path (used by fused aggregate scans) respects the source's
        //    own 65,536-row batch size without relying on SessionConfig.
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
            direct_batches
                .push(item.unwrap_or_else(|e| panic!("{label} direct stream failed: {e}")));
        }
        let direct_counts: Vec<usize> = direct_batches.iter().map(RecordBatch::num_rows).collect();
        assert_eq!(
            direct_counts,
            vec![VORTEX_EXECUTION_BATCH_ROWS, PARTIAL_TAIL],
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
            TOTAL_ROWS,
            "{label}: exact total row count"
        );
        assert!(
            row_counts.contains(&VORTEX_EXECUTION_BATCH_ROWS),
            "{label}: expected a 65,536-row batch, got {row_counts:?}"
        );
        assert!(
            row_counts.contains(&PARTIAL_TAIL),
            "{label}: expected final partial batch of {PARTIAL_TAIL} rows, got {row_counts:?}"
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

    // Verify selective LIMIT scheduling still stops cleanly at the requested limit.
    let limit_source = vortex_source_with_options(
        &HotObjects::Warehouse(Arc::clone(&warehouse)),
        *FIXTURE_TENANT,
        &schema,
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

/// Verifies that:
/// 1. A front-coded dictionary containing SQL `NULL` entries is admitted to
///    `ImmutableFileCache` as a [`NullableFlatDict`] (0 legacy fallbacks)
///    and reused on warm runs (0 re-decodes, exact NULL and `""`
///    preservation, and shared cached per-code `entry_hashes` with
///    `STR_NULL_HASH` for NULL slots).
/// 2. Composite GROUP BY (`FixedPlusStr` and multi-string
///    `CompositeDictKeySchema`) with nullable dictionary string keys reuses
///    cached per-code hashes with exact DataFusion SQL parity and
///    `pool.reserved() == 0`.
#[tokio::test]
async fn nullable_dict_cache_reuses_decoded_dict_and_hashes() {
    use crate::oracle::fused::keys::strings::BYTE_HASHER_SEED;
    use crate::oracle::vortex_engine::german_str::STR_NULL_HASH;
    use crate::storage::file_cache::{extract_retained_flat_dict, extract_retained_flat_dict_any};
    use crate::tables::fields::PARQUET_FIELD_ID;
    use datafusion::common::hash_utils::LocalByteHasher;
    use vortex::array::IntoArray as _;
    use vortex::array::VortexSessionExecute as _;
    use vortex::array::arrays::VarBinViewArray;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};
    use vortex::layout::layouts::dict::FrontCodedDictCache as _;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    // --- Part 1: Direct FrontCodedDictCache nullable dictionary hit & hash reuse ---
    let pool = RecordingMemoryPool::new(64 * 1024 * 1024);
    let file_cache = Arc::new(ImmutableFileCache::new(16 * 1024 * 1024, None));
    let attempt = VortexAttemptContext::new();
    attempt.bind(
        Some(CancellationToken::new()),
        Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
    );
    let dict_slices = Arc::new(RwLock::new(HashMap::new()));
    let cache = FrontCodedDictCache::new(Arc::clone(&file_cache), attempt, dict_slices);

    let long_prefix = "https://example.invalid/segment/prefix/".to_owned();
    let expected_entries: Vec<Option<String>> = (0..40_usize)
        .map(|i| match i {
            0 | 5 | 17 | 39 => None,
            2 => Some(String::new()),
            _ => Some(format!("{long_prefix}item_{i:03}")),
        })
        .collect();
    let expected_refs: Vec<Option<&str>> =
        expected_entries.iter().map(|opt| opt.as_deref()).collect();
    let session = vortex::session::VortexSession::empty();
    let mut exec_ctx = session.create_execution_ctx();
    let encoded = encode_front_coded_test_utf8(&expected_refs);
    let encoded_vbv = encoded
        .execute::<VarBinViewArray>(&mut exec_ctx)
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
    let tagged_encoded = VarBinViewArray::new_handle(
        BufferHandle::new_host(tagged_views),
        tagged_data,
        encoded_vbv.dtype().clone(),
        encoded_vbv.validity().expect("validity").clone(),
    )
    .into_array();

    let decoded_cold = cache
        .decode_front_coded(tagged_encoded.clone(), &mut exec_ctx)
        .expect("cold decode nullable front-coded dict");
    let hot_after_cold = file_cache.dict_hot_path_stats();
    assert_eq!(
        hot_after_cold.flat_dict_builds, 1,
        "cold nullable dict must build exactly 1 cached NullableFlatDict"
    );
    assert_eq!(
        hot_after_cold.legacy_dict_fallbacks, 0,
        "nullable front-coded dict must not fall back to uncached legacy decode"
    );
    assert!(
        extract_retained_flat_dict(&decoded_cold).is_none(),
        "all-valid extractor must reject nullable FlatDict"
    );
    let retained_cold = extract_retained_flat_dict_any(&decoded_cold)
        .expect("nullable extractor must recover cached NullableFlatDict");
    assert!(retained_cold.has_nulls());
    assert_eq!(
        retained_cold.flat().empty_code,
        Some(2),
        "empty_code must identify valid empty string, never a NULL slot"
    );
    assert!(
        !retained_cold.flat().is_sorted,
        "nullable FlatDict must mark is_sorted=false"
    );
    let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
    let hashes_cold = retained_cold
        .entry_hashes()
        .expect("cached NullableFlatDict must expose cached entry_hashes");
    assert_eq!(hashes_cold.len(), expected_entries.len());
    let hashes_bytes = hashes_cold.len().saturating_mul(std::mem::size_of::<u64>());
    assert!(
        retained_cold.retained_bytes()
            >= retained_cold
                .flat()
                .retained_bytes()
                .saturating_add(hashes_bytes),
        "NullableFlatDict retained_bytes ({}) must pre-admit entry_hashes ({hashes_bytes} B) + flat payload ({} B)",
        retained_cold.retained_bytes(),
        retained_cold.flat().retained_bytes(),
    );
    for (idx, expected) in expected_entries.iter().enumerate() {
        let code = u32::try_from(idx).expect("u32");
        match expected {
            None => {
                assert!(!retained_cold.is_valid(code), "slot {idx} must be NULL");
                assert_eq!(
                    retained_cold.get_bytes(code),
                    None,
                    "NULL slot {idx} must not dereference bytes"
                );
                assert_eq!(
                    hashes_cold[idx], STR_NULL_HASH,
                    "NULL slot {idx} must hash as STR_NULL_HASH"
                );
            }
            Some(s) => {
                assert!(retained_cold.is_valid(code), "slot {idx} must be valid");
                assert_eq!(retained_cold.get_bytes(code), Some(s.as_bytes()));
                assert_eq!(hashes_cold[idx], hasher.hash_bytes(s.as_bytes()));
            }
        }
    }

    // Warm hit: 0 re-decodes, exact same cached entry_hashes slice pointer.
    let decoded_warm = cache
        .decode_front_coded(tagged_encoded, &mut exec_ctx)
        .expect("warm decode nullable front-coded dict");
    let hot_after_warm = file_cache.dict_hot_path_stats();
    assert_eq!(
        hot_after_warm.flat_dict_builds, 1,
        "warm hit must not re-decode nullable dictionary"
    );
    assert_eq!(hot_after_warm.legacy_dict_fallbacks, 0);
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
    drop(retained_cold);
    drop(decoded_warm);
    drop(decoded_cold);
    drop(cache);
    drop(file_cache);
    assert_eq!(
        pool.reserved(),
        0,
        "pool reservation must settle to 0 after dropping cache and decoded views"
    );

    // --- Part 2: End-to-end composite GROUP BY (FixedPlusStr + multi-string) SQL parity ---
    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    let schema = Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 601),
        field_with_id("cat_a", DataType::Utf8, true, 602),
        field_with_id("cat_b", DataType::Utf8, true, 603),
        field_with_id("val", DataType::Int64, false, 604),
    ]));
    let make_batch = |offset: usize, len: usize| {
        RecordBatch::try_new(
            Arc::clone(&schema),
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
    };

    let batches = vec![make_batch(0, 8_192), make_batch(8_192, 8_192)];
    let storage = storage_schema(&schema);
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
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&vx_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut dtype_opt = None;
    let mut v_batches = Vec::with_capacity(batches.len());
    for b in &batches {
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
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-nullable-dict-composite-gb".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish");
    let file_bytes = Bytes::from(sink);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let path_str = "warehouse/nullable-dict-composite-gb.vortex".to_owned();
    warehouse
        .storage()
        .objects()
        .put(
            &object_store::path::Path::from(path_str.as_str()),
            file_bytes.clone().into(),
        )
        .await
        .expect("put vortex file");
    let wh_file_cache = warehouse
        .storage()
        .immutable_file_cache()
        .expect("immutable_file_cache enabled");

    // Reference DataFusion MemTable over the exact same batches.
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

    let mut cold_builds = None;
    for (q_idx, sql) in queries.iter().enumerate() {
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

        for pass in 0..2 {
            let q_pool = RecordingMemoryPool::new(64 * 1024 * 1024);
            let actual = run_front_coded_test_sql(
                Arc::clone(&warehouse),
                Arc::clone(&schema),
                path_str.clone(),
                file_bytes.len(),
                (*sql).to_owned(),
                Arc::clone(&q_pool),
            )
            .await;
            let actual_str = arrow::util::pretty::pretty_format_batches(&actual)
                .expect("format actual")
                .to_string();
            assert_eq!(
                actual_str, expected_str,
                "query {q_idx} pass {pass} must match DataFusion SQL exactly"
            );
            assert_eq!(
                q_pool.reserved(),
                0,
                "query {q_idx} pass {pass} must settle pool.reserved() == 0"
            );
            let stats = wh_file_cache.dict_hot_path_stats();
            assert_eq!(
                stats.legacy_dict_fallbacks, 0,
                "query {q_idx} pass {pass} must have 0 legacy dictionary fallbacks"
            );
            if q_idx == 2 && pass == 0 {
                cold_builds = Some(stats.flat_dict_builds);
            } else if q_idx == 2 && pass == 1 {
                assert_eq!(
                    stats.flat_dict_builds,
                    cold_builds.expect("cold builds recorded"),
                    "warm composite GROUP BY must reuse cached dicts with 0 re-decodes"
                );
            }
        }
    }
}
