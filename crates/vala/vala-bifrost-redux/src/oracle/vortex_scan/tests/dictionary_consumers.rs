/// Verifies that persisted `OnPair`+`Pco` front-coded dictionaries with
/// high cardinality, long shared prefixes, NULLs, and empty strings stay
/// strictly on the 16-byte-per-code fingerprint path for eligible grouping
/// SQL scans with zero `FlatDict` expansion, zero full-string fallback
/// rows, one cold build + zero warm rebuilds across consecutive queries,
/// exactly one rebuild per evicted identity after deliberate eviction,
/// exact result parity (including predicate queries that require string
/// bytes), and clean reservation settlement on success, cancellation, and
/// memory-pool refusal.
#[tokio::test]
async fn front_coded_predicate_and_grouping_decode_each_dictionary_once() {
    const LONG_PREFIX: &str = "https://telemetry.wyrd.example.org/v1/workspaces/prod-us-east-1/segments/front-coded-shared-prefix/";
    const DIRECT_CARDINALITY: usize = 4_096;
    const SQL_ROWS_PER_SLICE: usize = 8_192;
    const SQL_SLICES: usize = 2;
    const SQL_TOTAL_ROWS: usize = SQL_ROWS_PER_SLICE * SQL_SLICES;
    const SQL_DISTINCT_NON_EMPTY: usize = 2_048;

    // 1. Direct persisted OnPair+PCO front-coded dictionary contract:
    //    16 B/code payload, 1 cold build, 0 warm rebuilds across
    //    independent sessions, 1 rebuild after deliberate eviction, and
    //    clean reservation settlement on success, cancellation, and refusal.
    let build_session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let direct_owned: Vec<Option<String>> = (0..DIRECT_CARDINALITY)
        .map(|i| match i {
            0 => None,
            1 => Some(String::new()),
            _ => Some(format!("{LONG_PREFIX}direct-entry-{i:05}")),
        })
        .collect();
    let direct_refs: Vec<Option<&[u8]>> = direct_owned
        .iter()
        .map(|opt| opt.as_deref().map(str::as_bytes))
        .collect();
    let persisted_onpair_pco = persist_front_coded_onpair_pco(
        &build_session,
        &direct_refs,
        false,
        "warehouse/fc_fp_once/direct_onpair_pco.vortex",
        11,
    )
    .await;

    let direct_metadata = crate::resources::OracleResources::for_test().metadata();
    let direct_ledger_baseline = direct_metadata.process_memory_used_bytes();
    let direct_file_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
    let direct_pool = RecordingMemoryPool::new(128 << 20);
    let direct_pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&direct_pool) as Arc<dyn MemoryPool>;
    let mut dict_map = HashMap::new();
    dict_map.insert(
        (
            ObjectIdentity::from_path("warehouse/fc_fp_once/direct_onpair_pco.vortex", None),
            11_u32,
        ),
        (701_u32, 0_u32),
    );
    let shared_dict_map = Arc::new(RwLock::new(dict_map));

    let cold_attempt = VortexAttemptContext::new();
    cold_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
    let cold_fc = FrontCodedDictCache::new(
        Arc::clone(&direct_file_cache),
        cold_attempt,
        Arc::clone(&shared_dict_map),
    )
    .with_metadata_resources(Some(direct_metadata.clone()));
    let mut exec_ctx = build_session.create_execution_ctx();
    let cold_entry = cold_fc
        .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
        .expect("cold persisted OnPair+PCO fingerprint build");
    assert_eq!(cold_entry.table.len(), DIRECT_CARDINALITY);
    let expected_table_bytes =
        std::mem::size_of::<crate::storage::file_cache::DictFingerprintTable>()
            + DIRECT_CARDINALITY * std::mem::size_of::<[u64; 2]>()
            + DIRECT_CARDINALITY.div_ceil(8);
    assert_eq!(
        cold_entry.table.retained_bytes(),
        expected_table_bytes,
        "fingerprint table payload must be exact 16 B/code plus 1-bit validity mask"
    );
    let expected_entry_bytes = FrontCodedFingerprintsStore::entry_charged_bytes(
        expected_table_bytes,
        usize::try_from(persisted_onpair_pco.nbytes()).unwrap_or(0),
    );
    let expected_resident_bytes =
        expected_entry_bytes.saturating_add(FrontCodedFingerprintsStore::map_capacity_bytes(8));
    assert_eq!(
        direct_file_cache
            .front_coded_fingerprints()
            .resident_bytes(),
        expected_resident_bytes,
        "governed cross-query fingerprint store must record exact entry + map capacity bytes"
    );
    assert_eq!(
        direct_metadata
            .process_memory_used_bytes()
            .saturating_sub(direct_ledger_baseline),
        u64::try_from(expected_resident_bytes).expect("u64"),
        "OracleMetadataResources ledger must reflect exact resident entry + map capacity bytes"
    );
    assert!(!cold_entry.table.is_valid(0), "code 0 must remain NULL");
    assert_eq!(
        cold_entry.table.fp128(1),
        Some(fp128_bytes(b"")),
        "code 1 must hash empty string accurately"
    );
    assert_eq!(
        cold_entry.table.fp128(2_047),
        Some(fp128_bytes(
            direct_owned[2_047].as_deref().expect("entry").as_bytes()
        )),
        "high-cardinality shared-prefix entry must hash accurately"
    );
    drop(cold_entry);
    assert_eq!(
        direct_pool.reserved(),
        0,
        "cold fingerprint entry drop must settle query pool reservations to 0"
    );

    let direct_after_cold = direct_file_cache.dict_hot_path_stats();
    assert_eq!(direct_after_cold.fingerprint_only_builds, 1);
    assert_eq!(direct_after_cold.flat_dict_builds, 0);
    assert_eq!(direct_after_cold.direct_decode_payload_bytes, 0);
    assert_eq!(direct_after_cold.direct_decode_offset_bytes, 0);

    // Warm cross-query reuse with a brand-new FrontCodedDictCache session: 0 rebuilds.
    // Hold the warm borrower across deliberate eviction and prove its
    // MetadataReservation stays charged until the borrower itself drops.
    let warm_attempt = VortexAttemptContext::new();
    warm_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
    let warm_fc = FrontCodedDictCache::new(
        Arc::clone(&direct_file_cache),
        warm_attempt,
        Arc::clone(&shared_dict_map),
    )
    .with_metadata_resources(Some(direct_metadata.clone()));
    let warm_entry = warm_fc
        .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
        .expect("warm cross-query fingerprint reuse");
    assert_eq!(warm_entry.table.len(), DIRECT_CARDINALITY);
    assert_eq!(direct_pool.reserved(), 0);
    assert_eq!(
        direct_metadata
            .process_memory_used_bytes()
            .saturating_sub(direct_ledger_baseline),
        u64::try_from(expected_resident_bytes).expect("u64"),
        "warm cross-query reuse must not add ledger charge"
    );
    let direct_after_warm = direct_file_cache.dict_hot_path_stats();
    assert_eq!(
        direct_after_warm.fingerprint_only_builds, 1,
        "warm cross-query reuse must perform 0 additional fingerprint builds"
    );
    assert_eq!(direct_after_warm.flat_dict_builds, 0);
    assert_eq!(direct_after_warm.direct_decode_payload_bytes, 0);
    assert_eq!(direct_after_warm.direct_decode_offset_bytes, 0);

    // Deliberate eviction while warm borrower is still alive:
    // map capacity is released, while the warm borrower keeps the entry's
    // MetadataReservation charged until `warm_entry` drops.
    direct_file_cache.front_coded_fingerprints().clear();
    assert_eq!(
        direct_file_cache
            .front_coded_fingerprints()
            .resident_bytes(),
        0,
        "invalidation must clear cache table immediately"
    );
    assert_eq!(
        direct_metadata
            .process_memory_used_bytes()
            .saturating_sub(direct_ledger_baseline),
        u64::try_from(expected_entry_bytes).expect("u64"),
        "warm borrower must keep its entry MetadataReservation charged across eviction"
    );
    drop(warm_entry);
    assert_eq!(
        direct_metadata.process_memory_used_bytes(),
        direct_ledger_baseline,
        "dropping last warm borrower must release 100% of OracleMetadataResources ledger bytes"
    );
    let rebuild_attempt = VortexAttemptContext::new();
    rebuild_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
    let rebuild_fc = FrontCodedDictCache::new(
        Arc::clone(&direct_file_cache),
        rebuild_attempt,
        Arc::clone(&shared_dict_map),
    )
    .with_metadata_resources(Some(direct_metadata.clone()));
    let rebuilt_entry = rebuild_fc
        .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
        .expect("rebuild after deliberate eviction");
    assert_eq!(rebuilt_entry.table.len(), DIRECT_CARDINALITY);
    drop(rebuilt_entry);
    assert_eq!(direct_pool.reserved(), 0);
    assert_eq!(
        direct_file_cache
            .dict_hot_path_stats()
            .fingerprint_only_builds,
        2,
        "deliberate eviction must trigger exactly 1 rebuild"
    );
    assert_eq!(
        direct_metadata
            .process_memory_used_bytes()
            .saturating_sub(direct_ledger_baseline),
        u64::try_from(expected_resident_bytes).expect("u64"),
        "rebuild must restore exact OracleMetadataResources ledger charge"
    );

    // Cancellation and memory-pool refusal must settle reservations to 0.
    direct_file_cache.front_coded_fingerprints().clear();
    assert_eq!(
        direct_metadata.process_memory_used_bytes(),
        direct_ledger_baseline,
        "post-rebuild invalidation must settle OracleMetadataResources ledger to baseline"
    );
    let cancelled_token = CancellationToken::new();
    cancelled_token.cancel();
    let cancel_attempt = VortexAttemptContext::new();
    cancel_attempt.bind(Some(cancelled_token), Some(Arc::clone(&direct_pool_dyn)));
    let cancel_fc = FrontCodedDictCache::new(
        Arc::clone(&direct_file_cache),
        cancel_attempt,
        Arc::clone(&shared_dict_map),
    );
    assert!(
        cancel_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .is_err(),
        "cancelled fingerprint preparation must fail"
    );
    assert_eq!(direct_pool.reserved(), 0);

    let tiny_pool = RecordingMemoryPool::new(512);
    let refusal_attempt = VortexAttemptContext::new();
    refusal_attempt.bind(None, Some(Arc::clone(&tiny_pool) as Arc<dyn MemoryPool>));
    let refusal_fc = FrontCodedDictCache::new(
        Arc::clone(&direct_file_cache),
        refusal_attempt,
        Arc::clone(&shared_dict_map),
    );
    assert!(
        refusal_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .is_err(),
        "tight pool must refuse fingerprint build cleanly"
    );
    assert_eq!(
        tiny_pool.reserved(),
        0,
        "refused fingerprint build must settle pool reservations to 0"
    );

    // Owner drop & clear() settlement: dropping ImmutableFileCache releases
    // 100% of resident fingerprint entries + map capacity deterministically
    // WITHOUT any subsequent cache operation.
    {
        let ephemeral_cache = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let eph_attempt = VortexAttemptContext::new();
        eph_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let eph_fc = FrontCodedDictCache::new(
            Arc::clone(&ephemeral_cache),
            eph_attempt,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let eph_entry = eph_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("ephemeral build");
        drop(eph_entry);
        drop(eph_fc);
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes).expect("u64"),
            "ephemeral owner must charge exact resident bytes before drop"
        );
        // First verify ImmutableFileCache::clear() settles immediately.
        ephemeral_cache.clear();
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "ImmutableFileCache::clear must release 100% of resident fingerprint bytes"
        );
        // Re-populate and verify Drop settles immediately with zero further cache ops.
        let eph_attempt2 = VortexAttemptContext::new();
        eph_attempt2.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let eph_fc2 = FrontCodedDictCache::new(
            Arc::clone(&ephemeral_cache),
            eph_attempt2,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let eph_entry2 = eph_fc2
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("ephemeral rebuild before drop");
        drop(eph_entry2);
        drop(eph_fc2);
        assert!(
            direct_metadata.process_memory_used_bytes() > direct_ledger_baseline,
            "repopulated ephemeral owner must be resident before drop"
        );
        drop(ephemeral_cache);
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "dropping ImmutableFileCache must release 100% of resident fingerprint bytes immediately"
        );

        // Multi-owner isolation + independent owner-drop cleanup: two
        // independent ImmutableFileCache owners sharing the same
        // OracleMetadataResources must charge independently; dropping owner
        // A releases only owner A's exact bytes while owner B stays warm,
        // and dropping owner B settles the ledger to exact baseline.
        let owner_a = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let owner_b = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let attempt_a = VortexAttemptContext::new();
        attempt_a.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let fc_a = FrontCodedDictCache::new(
            Arc::clone(&owner_a),
            attempt_a,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        let attempt_b = VortexAttemptContext::new();
        attempt_b.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let fc_b = FrontCodedDictCache::new(
            Arc::clone(&owner_b),
            attempt_b,
            Arc::clone(&shared_dict_map),
        )
        .with_metadata_resources(Some(direct_metadata.clone()));
        drop(
            fc_a.decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .expect("owner A build"),
        );
        drop(
            fc_b.decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
                .expect("owner B build"),
        );
        drop(fc_a);
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes * 2).expect("u64"),
            "two independent owners must charge 2x exact resident bytes"
        );
        drop(owner_a);
        assert_eq!(
            direct_metadata
                .process_memory_used_bytes()
                .saturating_sub(direct_ledger_baseline),
            u64::try_from(expected_resident_bytes).expect("u64"),
            "dropping owner A must release only owner A's exact bytes"
        );
        assert_eq!(
            owner_b.front_coded_fingerprints().resident_count(),
            1,
            "owner B must remain warm after owner A drops"
        );
        drop(fc_b);
        drop(owner_b);
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "dropping owner B must settle ledger to exact baseline"
        );
    }

    // Tight OracleMetadataResources pressure triggers LRU eviction cleanly:
    // leave room for 1 resident entry (+ map capacity) but NOT 2, then admit
    // a second dictionary and verify LRU eviction keeps exactly 1 resident
    // entry and settles to exact baseline on drop.
    {
        let second_persisted = persist_front_coded_onpair_pco(
            &build_session,
            &direct_refs,
            false,
            "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
            12,
        )
        .await;
        let mut lru_map = HashMap::new();
        lru_map.insert(
            (
                ObjectIdentity::from_path("warehouse/fc_fp_once/direct_onpair_pco.vortex", None),
                11_u32,
            ),
            (701_u32, 0_u32),
        );
        lru_map.insert(
            (
                ObjectIdentity::from_path(
                    "warehouse/fc_fp_once/direct_onpair_pco_second.vortex",
                    None,
                ),
                12_u32,
            ),
            (701_u32, 1_u32),
        );
        let lru_dict_map = Arc::new(RwLock::new(lru_map));
        let lru_owner = Arc::new(ImmutableFileCache::new(64 << 20, None));
        let lru_attempt = VortexAttemptContext::new();
        lru_attempt.bind(None, Some(Arc::clone(&direct_pool_dyn)));
        let lru_fc = FrontCodedDictCache::new(Arc::clone(&lru_owner), lru_attempt, lru_dict_map)
            .with_metadata_resources(Some(direct_metadata.clone()));

        // Admit first entry, then pin remaining ledger headroom so a second
        // entry can only fit by evicting the first via LRU.
        let first = lru_fc
            .decode_front_coded_fingerprints_sync(&persisted_onpair_pco, &mut exec_ctx)
            .expect("admit first lru entry");
        drop(first);
        assert_eq!(lru_owner.front_coded_fingerprints().resident_count(), 1);
        let snapshot = direct_metadata.snapshot().expect("resource snapshot");
        let oracle_cap = snapshot.plan.managed_memory_bytes;
        let used_now = snapshot.governed_memory_used_bytes;
        let free_room = oracle_cap.saturating_sub(used_now);
        let pressure_bytes = free_room.saturating_sub(expected_entry_bytes / 2);
        let pressure_hold = direct_metadata
            .try_reserve_metadata(pressure_bytes)
            .expect("pin oracle metadata headroom for LRU eviction test");

        let second = lru_fc
            .decode_front_coded_fingerprints_sync(&second_persisted, &mut exec_ctx)
            .expect("second entry triggers LRU eviction of first");
        drop(second);
        assert_eq!(
            lru_owner.front_coded_fingerprints().resident_count(),
            1,
            "tight OracleMetadataResources pressure must evict the LRU entry before admitting the new one"
        );
        drop(pressure_hold);
        drop(lru_fc);
        drop(lru_owner);
        assert_eq!(
            direct_metadata.process_memory_used_bytes(),
            direct_ledger_baseline,
            "dropping LRU owner + pressure reservation must settle ledger to exact baseline"
        );
    }

    // 2. End-to-end production SQL scans over a persisted two-slice
    //    front-coded Vortex file with high cardinality, long shared
    //    prefixes, NULLs, and empty strings.
    let field_with_id = |name: &str, dt: DataType, is_nullable: bool, id: i32| {
        Field::new(name, dt, is_nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_string(),
        )]))
    };
    let schema = Arc::new(Schema::new(vec![
        field_with_id("url", DataType::Utf8, true, 701),
        field_with_id("counter_id", DataType::Int64, false, 702),
    ]));
    let mut expected_counts: HashMap<Option<String>, i64> = HashMap::new();
    let mut expected_like_counts: HashMap<Option<String>, i64> = HashMap::new();
    let make_sql_batch =
        |slice_idx: usize,
         expected_counts: &mut HashMap<Option<String>, i64>,
         expected_like_counts: &mut HashMap<Option<String>, i64>| {
            let mut urls: Vec<Option<String>> = Vec::with_capacity(SQL_ROWS_PER_SLICE);
            let mut counters: Vec<i64> = Vec::with_capacity(SQL_ROWS_PER_SLICE);
            for row in 0..SQL_ROWS_PER_SLICE {
                let global_row = slice_idx * SQL_ROWS_PER_SLICE + row;
                let url_opt = if row < 320 {
                    None
                } else if row < 760 {
                    Some(String::new())
                } else if row < 1_400 {
                    Some(format!("{LONG_PREFIX}hot-shard-{:04}/landing", row % 8))
                } else {
                    let key_id = (global_row - 1_400) % SQL_DISTINCT_NON_EMPTY;
                    Some(format!("{LONG_PREFIX}shard-{key_id:04}/page-view"))
                };
                *expected_counts.entry(url_opt.clone()).or_insert(0) += 1;
                if url_opt
                    .as_deref()
                    .is_some_and(|s| s.contains("hot-shard-0003"))
                {
                    *expected_like_counts.entry(url_opt.clone()).or_insert(0) += 1;
                }
                urls.push(url_opt);
                counters.push(i64::try_from(global_row % 16).expect("counter fits i64"));
            }
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(StringArray::from(urls)),
                    Arc::new(Int64Array::from(counters)),
                ],
            )
            .expect("sql batch")
        };

    let storage = storage_schema(&schema);
    let strategy = WriteStrategyBuilder::from_session(&build_session)
        .with_row_block_size(SQL_ROWS_PER_SLICE)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(SQL_ROWS_PER_SLICE)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: u32::try_from(SQL_ROWS_PER_SLICE).expect("slice len fits u32"),
            },
            probe_len: SQL_ROWS_PER_SLICE,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(SQL_ROWS_PER_SLICE),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&build_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();

    let mut v_batches = Vec::with_capacity(SQL_SLICES);
    let mut dtype_opt = None;
    for slice_idx in 0..SQL_SLICES {
        let batch = make_sql_batch(slice_idx, &mut expected_counts, &mut expected_like_counts);
        let arr = build_session
            .arrow()
            .from_arrow_record_batch(batch, &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = build_session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push slice");
    }
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-front-coded-fp-once".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish vortex file");
    let file_bytes = Bytes::from(sink);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = Arc::clone(
        warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache"),
    );
    let path_str = "warehouse/fc_fp_once/sql_onpair_pco.vortex".to_owned();
    let sealed_len = file_bytes.len();
    warehouse
        .storage()
        .objects()
        .put(&Path::from(path_str.as_str()), file_bytes.into())
        .await
        .expect("put sealed file");

    let run_sql_with_plan = |sql: &str, pool: Arc<RecordingMemoryPool>| {
        let warehouse = Arc::clone(&warehouse);
        let schema = Arc::clone(&schema);
        let path_str = path_str.clone();
        let sql = sql.to_owned();
        async move {
            let df_ctx = datafusion::prelude::SessionContext::new();
            df_ctx
                .register_table(
                    "t",
                    Arc::new(
                        datafusion::datasource::MemTable::try_new(
                            Arc::clone(&schema),
                            vec![Vec::new()],
                        )
                        .expect("memtable"),
                    ),
                )
                .expect("register");
            let opts = crate::resources::OracleSessionShape::for_test().config_options();
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                *FIXTURE_TENANT,
                &schema,
                true,
                None,
            );
            let base_scan = super::super::exec::hot_file_scan(
                source,
                vec![super::super::exec::HotFileSource {
                    location: path_str,
                    size_bytes: sealed_len,
                    row_count: Some(u64::try_from(SQL_TOTAL_ROWS).expect("row count fits u64")),
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                }],
                &HotObjects::Warehouse(warehouse),
                &schema,
                None,
                &Arc::new(opts.clone()),
                None,
            )
            .expect("base scan");
            let swapped = df_ctx
                .sql(&sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan")
                .transform_up(|node| {
                    if !node.children().is_empty() {
                        return Ok(Transformed::no(node));
                    }
                    let cols = node
                        .schema()
                        .fields()
                        .iter()
                        .map(|f| {
                            let idx = schema.index_of(f.name()).expect("col");
                            datafusion::physical_expr::projection::ProjectionExpr::new(
                                Arc::new(datafusion::physical_expr::expressions::Column::new(
                                    f.name(),
                                    idx,
                                )),
                                f.name(),
                            )
                        })
                        .collect::<Vec<_>>();
                    Ok(Transformed::yes(Arc::new(
                        datafusion::physical_plan::projection::ProjectionExec::try_new(
                            cols,
                            Arc::clone(&base_scan),
                        )?,
                    )))
                })
                .expect("swap")
                .data;
            let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
                .optimize(swapped, &opts)
                .expect("filter pushdown");
            let projected =
                datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                    .optimize(filtered, &opts)
                    .expect("projection pushdown");
            let fused = super::super::fused::fuse_vortex_plans(projected);
            let grant = super::super::bindings::OracleExecutionGrant::for_test(
                crate::oracle::QueryClass::Analytical,
            );
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let task_ctx = super::super::bindings::bind_test_session(
                datafusion::prelude::SessionConfig::new(),
                pool,
                grant,
            );
            let batches = datafusion::physical_plan::collect(Arc::clone(&fused), task_ctx)
                .await
                .expect("collect sql");
            (fused, batches)
        }
    };

    let mut expected_top10: Vec<(Option<String>, i64)> = expected_counts.into_iter().collect();
    expected_top10.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_top10.truncate(10);

    let collect_url_counts = |batches: &[RecordBatch], url_col: usize, count_col: usize| {
        let mut out = Vec::new();
        for batch in batches {
            let urls = batch
                .column(url_col)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("url utf8 column");
            let counts = batch
                .column(count_col)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count i64 column");
            for row in 0..batch.num_rows() {
                let key = (!urls.is_null(row)).then(|| urls.value(row).to_owned());
                out.push((key, counts.value(row)));
            }
        }
        out
    };

    let find_fallback_rows = |plan: &Arc<dyn ExecutionPlan>| -> usize {
        let mut total = 0_usize;
        let mut stack = vec![Arc::clone(plan)];
        while let Some(node) = stack.pop() {
            if let Some(metrics) = node.metrics() {
                for metric in metrics.iter() {
                    if metric.value().name() == "full_string_fallback_rows" {
                        total = total.saturating_add(metric.value().as_usize());
                    }
                }
            }
            for child in node.children() {
                stack.push(Arc::clone(child));
            }
        }
        total
    };

    let grouping_sql =
        "SELECT url, COUNT(*) AS c FROM t GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
    let sql_pool = RecordingMemoryPool::new(128 << 20);

    // Cold eligible fingerprint-only grouping scan.
    let (cold_plan, cold_batches) = run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(
        collect_url_counts(&cold_batches, 0, 1),
        expected_top10,
        "cold eligible grouping must match exact ground truth including NULL and empty strings"
    );
    assert_eq!(
        find_fallback_rows(&cold_plan),
        0,
        "eligible fingerprint-only grouping must have 0 full-string fallback rows"
    );
    assert_eq!(
        sql_pool.reserved(),
        0,
        "cold grouping scan must settle all query reservations to 0"
    );
    let stats_after_cold = file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_cold.fingerprint_only_builds, SQL_SLICES as u64,
        "cold eligible grouping must build exactly 1 fingerprint table per dictionary slice"
    );
    assert_eq!(
        stats_after_cold.flat_dict_builds, 0,
        "eligible fingerprint-only grouping must perform 0 FlatDict builds"
    );
    assert_eq!(
        stats_after_cold.direct_decode_payload_bytes, 0,
        "eligible fingerprint-only grouping must expand 0 FlatDict payload bytes"
    );
    assert_eq!(
        stats_after_cold.direct_decode_offset_bytes, 0,
        "eligible fingerprint-only grouping must expand 0 FlatDict offset bytes"
    );
    assert_eq!(
        file_cache.flat_dicts_accounted_bytes(),
        (0, 0),
        "eligible fingerprint-only grouping must admit 0 FlatDict bytes"
    );

    // Warm consecutive eligible grouping queries: 0 additional builds, 0 expansion bytes.
    let (warm_plan_1, warm_batches_1) =
        run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(collect_url_counts(&warm_batches_1, 0, 1), expected_top10);
    assert_eq!(find_fallback_rows(&warm_plan_1), 0);
    assert_eq!(sql_pool.reserved(), 0);

    let const_grouping_sql = "SELECT 1 AS k, url, COUNT(*) AS c FROM t GROUP BY 1, url ORDER BY c DESC, url ASC LIMIT 10";
    let (warm_plan_2, warm_batches_2) =
        run_sql_with_plan(const_grouping_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(collect_url_counts(&warm_batches_2, 1, 2), expected_top10);
    assert_eq!(find_fallback_rows(&warm_plan_2), 0);
    assert_eq!(sql_pool.reserved(), 0);

    let stats_after_warm = file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_warm.fingerprint_only_builds, SQL_SLICES as u64,
        "consecutive warm eligible grouping queries must perform 0 additional fingerprint builds"
    );
    assert_eq!(stats_after_warm.flat_dict_builds, 0);
    assert_eq!(stats_after_warm.direct_decode_payload_bytes, 0);
    assert_eq!(stats_after_warm.direct_decode_offset_bytes, 0);

    // Deliberate cache eviction: verify exact OracleMetadataResources ledger
    // release, then next eligible query triggers exactly 1 rebuild per slice.
    let sql_metadata = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata_resources");
    let resident_fp_bytes = file_cache.front_coded_fingerprints().resident_bytes();
    assert!(
        resident_fp_bytes > 0,
        "eligible grouping queries must retain governed resident fingerprint bytes"
    );
    let ledger_before_evict = sql_metadata.process_memory_used_bytes();
    file_cache.front_coded_fingerprints().clear();
    let ledger_after_evict = sql_metadata.process_memory_used_bytes();
    assert_eq!(
        ledger_before_evict.saturating_sub(ledger_after_evict),
        u64::try_from(resident_fp_bytes).expect("u64"),
        "deliberate eviction must release exact resident fingerprint bytes from OracleMetadataResources"
    );
    let (evict_plan, evict_batches) = run_sql_with_plan(grouping_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(collect_url_counts(&evict_batches, 0, 1), expected_top10);
    assert_eq!(find_fallback_rows(&evict_plan), 0);
    assert_eq!(sql_pool.reserved(), 0);
    let stats_after_evict = file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_after_evict.fingerprint_only_builds,
        (SQL_SLICES * 2) as u64,
        "deliberate eviction must trigger exactly 1 fingerprint rebuild per evicted slice"
    );
    assert_eq!(stats_after_evict.flat_dict_builds, 0);
    assert_eq!(stats_after_evict.direct_decode_payload_bytes, 0);
    assert_eq!(stats_after_evict.direct_decode_offset_bytes, 0);

    // Final cleanup releases all resident fingerprint bytes back to the ledger.
    let ledger_before_cleanup = sql_metadata.process_memory_used_bytes();
    let rebuilt_resident_bytes = file_cache.front_coded_fingerprints().resident_bytes();
    file_cache.front_coded_fingerprints().clear();
    assert_eq!(
        ledger_before_cleanup.saturating_sub(sql_metadata.process_memory_used_bytes()),
        u64::try_from(rebuilt_resident_bytes).expect("u64"),
        "cleanup invalidation must release 100% of rebuilt fingerprint bytes"
    );

    // Predicate + grouping scan that genuinely needs string bytes: exact parity,
    // each dictionary decoded once on cold miss and 0 rebuilds on warm repeat.
    let mut expected_like: Vec<(Option<String>, i64)> = expected_like_counts.into_iter().collect();
    expected_like.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let pred_sql = "SELECT url, COUNT(*) AS c FROM t WHERE url LIKE '%hot-shard-0003%' GROUP BY url ORDER BY c DESC, url ASC LIMIT 10";
    let (_pred_cold_plan, pred_cold_batches) =
        run_sql_with_plan(pred_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(
        collect_url_counts(&pred_cold_batches, 0, 1),
        expected_like,
        "predicate grouping scan must preserve exact string-predicate parity"
    );
    assert_eq!(sql_pool.reserved(), 0);
    let pred_cold_builds = file_cache.dict_hot_path_stats().flat_dict_builds;
    assert_eq!(
        pred_cold_builds, SQL_SLICES as u64,
        "predicate grouping scan must decode each dictionary slice once on cold miss"
    );

    let (_pred_warm_plan, pred_warm_batches) =
        run_sql_with_plan(pred_sql, Arc::clone(&sql_pool)).await;
    assert_eq!(collect_url_counts(&pred_warm_batches, 0, 1), expected_like);
    assert_eq!(sql_pool.reserved(), 0);
    assert_eq!(
        file_cache.dict_hot_path_stats().flat_dict_builds,
        pred_cold_builds,
        "warm predicate grouping scan must reuse cached FlatDict with 0 rebuilds"
    );
}

/// Verifies that front-coded dictionary consumers across
/// `VortexAggregateExec` (`FixedPlusStr` narrow `U64` count-only, wide
/// `U128` headers + non-count aggregates `SUM`/`AVG`, and emptiness
/// predicates `<> ''`) and `FusedDictGroupExec` perform **0** full
/// `FlatDict` string payload expansions (`flat_dict_builds == 0`), while
/// full-payload consumers (real-byte predicates / `MIN(str)`) still
/// materialize exact bytes, with exact NULLs, empty strings, forced
/// collisions, representative lifetime across eviction, and zero leaked
/// reservations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn front_coded_consumers_materialize_only_required_dictionary_state() {
    use arrow::array::{Array as _, Float64Array, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use datafusion::common::tree_node::{Transformed, TreeNode as _};
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::VarBinArray;
    use vortex::array::dtype::{DType, Nullability};
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::file::WriteStrategyBuilder;
    use vortex::layout::layouts::dict::writer::{DictLayoutConstraints, DictLayoutOptions};
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;

    const SLICES: usize = 2;
    const ROWS_PER_SLICE: usize = 640;
    const TOTAL_ROWS: usize = SLICES * ROWS_PER_SLICE;

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("counter_id", DataType::Int64, false),
        Field::new("metric", DataType::Int64, false),
        Field::new("phrase", DataType::Utf8, true),
    ]));

    let mut expected_u64_counts: HashMap<(i64, Option<String>), i64> = HashMap::new();
    let mut expected_u64_nonempty: HashMap<(i64, Option<String>), i64> = HashMap::new();
    let mut expected_u128_aggs: HashMap<(i64, i64, Option<String>), (i64, i64)> = HashMap::new();
    let mut expected_dict_counts: HashMap<Option<String>, i64> = HashMap::new();
    let mut expected_like_counts: HashMap<(i64, Option<String>), i64> = HashMap::new();

    let make_batch = |slice_idx: usize,
                      u64_counts: &mut HashMap<(i64, Option<String>), i64>,
                      u64_nonempty: &mut HashMap<(i64, Option<String>), i64>,
                      u128_aggs: &mut HashMap<(i64, i64, Option<String>), (i64, i64)>,
                      dict_counts: &mut HashMap<Option<String>, i64>,
                      like_counts: &mut HashMap<(i64, Option<String>), i64>|
     -> RecordBatch {
        let mut uids = Vec::with_capacity(ROWS_PER_SLICE);
        let mut cids = Vec::with_capacity(ROWS_PER_SLICE);
        let mut metrics = Vec::with_capacity(ROWS_PER_SLICE);
        let mut phrases: Vec<Option<String>> = Vec::with_capacity(ROWS_PER_SLICE);
        for i in 0..ROWS_PER_SLICE {
            let uid = i64::try_from(i % 7).expect("uid");
            let cid = i64::try_from((i % 5) + 100).expect("cid");
            let metric = i64::try_from((i % 13) + 1).expect("metric");
            let phrase = match i % 16 {
                0 => None,
                1 => Some(String::new()),
                2 => Some(format!(
                    "https://needle-match.example/s{slice_idx}/item-{}",
                    i % 4
                )),
                _ => Some(format!(
                    "https://search.example/s{slice_idx}/phrase-{:03}",
                    i % 24
                )),
            };
            *u64_counts.entry((uid, phrase.clone())).or_insert(0) += 1;
            if phrase.as_deref().is_some_and(|s| !s.is_empty()) {
                *u64_nonempty.entry((uid, phrase.clone())).or_insert(0) += 1;
            }
            let e = u128_aggs
                .entry((uid, cid, phrase.clone()))
                .or_insert((0, 0));
            e.0 += 1;
            e.1 += metric;
            *dict_counts.entry(phrase.clone()).or_insert(0) += 1;
            if phrase
                .as_deref()
                .is_some_and(|s| s.contains("needle-match"))
            {
                *like_counts.entry((uid, phrase.clone())).or_insert(0) += 1;
            }
            uids.push(uid);
            cids.push(cid);
            metrics.push(metric);
            phrases.push(phrase);
        }
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(uids)),
                Arc::new(Int64Array::from(cids)),
                Arc::new(Int64Array::from(metrics)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("record batch")
    };

    let storage = storage_schema(&schema);
    let build_session = oracle_vortex_session();
    let strategy = WriteStrategyBuilder::from_session(&build_session)
        .with_row_block_size(ROWS_PER_SLICE)
        .with_data_block_target_bytes(None)
        .with_segment_row_multiple(ROWS_PER_SLICE)
        .with_flat_strategy(Arc::new(FlatLayoutStrategy::default().with_zstd_wrap(true)))
        .with_dict_options(DictLayoutOptions {
            constraints: DictLayoutConstraints {
                max_bytes: 64 << 20,
                max_len: u32::try_from(ROWS_PER_SLICE).expect("slice len fits u32"),
            },
            probe_len: ROWS_PER_SLICE,
            strings_only: true,
            max_ndv_ratio: Some(0.65),
            max_rows: Some(ROWS_PER_SLICE),
            sort_values: true,
        })
        .with_btrblocks_builder(
            BtrBlocksCompressorBuilder::from_session(&build_session)
                .with_compact()
                .exclude_zstd(),
        )
        .build();
    let mut v_batches = Vec::with_capacity(SLICES);
    let mut dtype_opt = None;
    for slice_idx in 0..SLICES {
        let batch = make_batch(
            slice_idx,
            &mut expected_u64_counts,
            &mut expected_u64_nonempty,
            &mut expected_u128_aggs,
            &mut expected_dict_counts,
            &mut expected_like_counts,
        );
        let arr = build_session
            .arrow()
            .from_arrow_record_batch(batch, &storage)
            .expect("arrow to vortex");
        if dtype_opt.is_none() {
            dtype_opt = Some(arr.dtype().clone());
        }
        v_batches.push(arr);
    }
    let mut sink = Vec::new();
    let mut writer = build_session
        .write_options()
        .include_nested_statistics()
        .with_strategy(strategy)
        .writer(&mut sink, dtype_opt.expect("dtype"));
    for arr in v_batches {
        writer.push(arr).await.expect("push slice");
    }
    let seal = crate::vortex::VortexSeal::new(
        &schema,
        "test-front-coded-consumers-only-required".to_owned(),
        *FIXTURE_TENANT,
        None,
    );
    let _ = writer
        .finish_with_metadata(seal.segments().expect("seal segments"))
        .await
        .expect("finish vortex file");
    let file_bytes = Bytes::from(sink);

    let dir = tempfile::tempdir().expect("tempdir");
    let log = Arc::new(ReadLog::default());
    let warehouse = logged_warehouse(dir.path(), &log);
    let file_cache = Arc::clone(
        warehouse
            .storage()
            .immutable_file_cache()
            .expect("immutable_file_cache"),
    );
    let path_str = "warehouse/fc_consumers/fixed_plus_str.vortex".to_owned();
    let sealed_len = file_bytes.len();
    warehouse
        .storage()
        .objects()
        .put(&Path::from(path_str.as_str()), file_bytes.into())
        .await
        .expect("put sealed file");

    let run_sql = |sql: &str, pool: Arc<RecordingMemoryPool>| {
        let warehouse = Arc::clone(&warehouse);
        let schema = Arc::clone(&schema);
        let path_str = path_str.clone();
        let sql = sql.to_owned();
        async move {
            let df_ctx = datafusion::prelude::SessionContext::new();
            df_ctx
                .register_table(
                    "t",
                    Arc::new(
                        datafusion::datasource::MemTable::try_new(
                            Arc::clone(&schema),
                            vec![Vec::new()],
                        )
                        .expect("memtable"),
                    ),
                )
                .expect("register");
            let opts = crate::resources::OracleSessionShape::for_test().config_options();
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&warehouse)),
                *FIXTURE_TENANT,
                &schema,
                true,
                None,
            );
            let base_scan = super::super::exec::hot_file_scan(
                source,
                vec![super::super::exec::HotFileSource {
                    location: path_str,
                    size_bytes: sealed_len,
                    row_count: Some(u64::try_from(TOTAL_ROWS).expect("u64")),
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                }],
                &HotObjects::Warehouse(warehouse),
                &schema,
                None,
                &Arc::new(opts.clone()),
                None,
            )
            .expect("base scan");
            let swapped = df_ctx
                .sql(&sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan")
                .transform_up(|node| {
                    if !node.children().is_empty() {
                        return Ok(Transformed::no(node));
                    }
                    let cols = node
                        .schema()
                        .fields()
                        .iter()
                        .map(|f| {
                            let idx = schema.index_of(f.name()).expect("col");
                            datafusion::physical_expr::projection::ProjectionExpr::new(
                                Arc::new(datafusion::physical_expr::expressions::Column::new(
                                    f.name(),
                                    idx,
                                )),
                                f.name(),
                            )
                        })
                        .collect::<Vec<_>>();
                    Ok(Transformed::yes(Arc::new(
                        datafusion::physical_plan::projection::ProjectionExec::try_new(
                            cols,
                            Arc::clone(&base_scan),
                        )?,
                    )))
                })
                .expect("swap")
                .data;
            let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
                .optimize(swapped, &opts)
                .expect("filter pushdown");
            let projected =
                datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
                    .optimize(filtered, &opts)
                    .expect("projection pushdown");
            let fused = super::super::fused::fuse_vortex_plans(projected);
            let grant = super::super::bindings::OracleExecutionGrant::for_test(
                crate::oracle::QueryClass::Analytical,
            );
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
            );
            let task_ctx = super::super::bindings::bind_test_session(
                datafusion::prelude::SessionConfig::new(),
                pool,
                grant,
            );
            let batches = datafusion::physical_plan::collect(Arc::clone(&fused), task_ctx)
                .await
                .expect("collect sql");
            (fused, batches)
        }
    };

    let sql_pool = RecordingMemoryPool::new(128 << 20);

    // 1. VortexAggregateExec FixedPlusStr narrow U64 COUNT(*): 0 FlatDict builds.
    let (plan_u64, batches_u64) = run_sql(
        "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
        Arc::clone(&sql_pool),
    )
    .await;
    let plan_u64_str = datafusion::physical_plan::displayable(plan_u64.as_ref())
        .indent(true)
        .to_string();
    assert!(
        plan_u64_str.contains("VortexAggregateExec") && plan_u64_str.contains("FixedPlusStr"),
        "expected FixedPlusStr VortexAggregateExec:\n{plan_u64_str}"
    );
    let cmp_opt_nulls_last = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    };
    let mut exp_u64: Vec<((i64, Option<String>), i64)> = expected_u64_counts.into_iter().collect();
    exp_u64.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
    });
    exp_u64.truncate(15);
    let mut got_u64 = Vec::new();
    for batch in &batches_u64 {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let ps = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..batch.num_rows() {
            got_u64.push((
                (
                    uids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                cs.value(r),
            ));
        }
    }
    assert_eq!(got_u64, exp_u64, "narrow U64 FixedPlusStr exact parity");
    drop(plan_u64);
    drop(batches_u64);
    assert_eq!(sql_pool.reserved(), 0);

    // 2. VortexAggregateExec FixedPlusStr narrow U64 with emptiness predicate (`phrase <> ''`): 0 FlatDict builds.
    let (plan_ne, batches_ne) = run_sql(
        "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase <> '' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 15",
        Arc::clone(&sql_pool),
    )
    .await;
    let mut exp_ne: Vec<((i64, Option<String>), i64)> = expected_u64_nonempty.into_iter().collect();
    exp_ne.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
    });
    exp_ne.truncate(15);
    let mut got_ne = Vec::new();
    for batch in &batches_ne {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let ps = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..batch.num_rows() {
            got_ne.push((
                (
                    uids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                cs.value(r),
            ));
        }
    }
    assert_eq!(
        got_ne, exp_ne,
        "FixedPlusStr with phrase <> '' exact parity"
    );
    drop(plan_ne);
    drop(batches_ne);
    assert_eq!(sql_pool.reserved(), 0);

    // 3. VortexAggregateExec FixedPlusStr wide U128 header (2x Int64 = 128 bits)
    //    + non-count aggregates (SUM + AVG): exercises ingest/mod.rs:1223 with 0 FlatDict builds.
    let (plan_u128, batches_u128) = run_sql(
        "SELECT user_id, counter_id, phrase, COUNT(*) AS c, SUM(metric) AS s, AVG(metric) AS a \
         FROM t GROUP BY user_id, counter_id, phrase ORDER BY c DESC, user_id ASC, counter_id ASC, phrase ASC LIMIT 15",
        Arc::clone(&sql_pool),
    )
    .await;
    let plan_u128_str = datafusion::physical_plan::displayable(plan_u128.as_ref())
        .indent(true)
        .to_string();
    assert!(
        plan_u128_str.contains("VortexAggregateExec") && plan_u128_str.contains("FixedPlusStr"),
        "expected wide U128 FixedPlusStr VortexAggregateExec:\n{plan_u128_str}"
    );
    let mut exp_u128: Vec<_> = expected_u128_aggs.into_iter().collect();
    exp_u128.sort_by(|a, b| {
        b.1.0
            .cmp(&a.1.0)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| cmp_opt_nulls_last(&a.0.2, &b.0.2))
    });
    exp_u128.truncate(15);
    let mut got_u128 = Vec::new();
    for batch in &batches_u128 {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let cids = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cid");
        let ps = batch
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(3)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        let ss = batch
            .column(4)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("s");
        let avgs = batch
            .column(5)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("a");
        for r in 0..batch.num_rows() {
            let c = cs.value(r);
            let s = ss.value(r);
            assert!((avgs.value(r) - (s as f64 / c as f64)).abs() < 1e-9);
            got_u128.push((
                (
                    uids.value(r),
                    cids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                (c, s),
            ));
        }
    }
    assert_eq!(
        got_u128, exp_u128,
        "wide U128 FixedPlusStr + SUM/AVG exact parity"
    );
    drop(plan_u128);
    drop(batches_u128);
    assert_eq!(sql_pool.reserved(), 0);

    // 4. FusedDictGroupExec compact Top-K grouping: 0 FlatDict builds.
    let (plan_dict, batches_dict) = run_sql(
        "SELECT phrase, COUNT(*) AS c FROM t GROUP BY phrase ORDER BY c DESC, phrase ASC LIMIT 10",
        Arc::clone(&sql_pool),
    )
    .await;
    let mut exp_dict: Vec<(Option<String>, i64)> = expected_dict_counts.into_iter().collect();
    exp_dict.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_opt_nulls_last(&a.0, &b.0)));
    exp_dict.truncate(10);
    let mut got_dict = Vec::new();
    for batch in &batches_dict {
        let ps = batch
            .column(0)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..batch.num_rows() {
            got_dict.push((
                (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                cs.value(r),
            ));
        }
    }
    assert_eq!(got_dict, exp_dict, "FusedDictGroupExec exact parity");
    drop(plan_dict);
    drop(batches_dict);
    assert_eq!(sql_pool.reserved(), 0);

    // Zero FlatDict payload expansions across ALL fingerprint-only consumers!
    let stats_fp_only = file_cache.dict_hot_path_stats();
    assert_eq!(
        stats_fp_only.flat_dict_builds, 0,
        "VortexAggregateExec FixedPlusStr (U64/U128/non-count/emptiness) and FusedDictGroupExec must perform 0 FlatDict payload expansions"
    );
    assert_eq!(
        stats_fp_only.direct_decode_payload_bytes, 0,
        "0 FlatDict payload bytes may be expanded by fingerprint-only consumers"
    );
    assert!(
        stats_fp_only.fingerprint_only_builds >= SLICES as u64,
        "fingerprint-only consumers must populate FrontCodedFingerprintsStore"
    );

    // 5. Representative lifetime across cache eviction: pin a live borrower
    //    across FrontCodedFingerprintsStore::clear(), verify it stays valid
    //    and resolves exact bytes after eviction, and verify the metadata
    //    ledger releases its exact bytes only when the last borrower drops.
    let sql_metadata = warehouse
        .storage()
        .metadata_resources()
        .expect("warehouse metadata_resources");
    let resident_bytes = file_cache.front_coded_fingerprints().resident_bytes();
    assert!(resident_bytes > 0);
    let pinned_borrower: Arc<ResidentFrontCodedFingerprints> = {
        let guard = file_cache
            .front_coded_fingerprints()
            .state
            .lock()
            .expect("lock");
        Arc::clone(&guard.entries.values().next().expect("resident entry").entry)
    };
    let pinned_entry_bytes = pinned_borrower.charged_bytes;
    let ledger_before_clear = sql_metadata.process_memory_used_bytes();
    file_cache.front_coded_fingerprints().clear();
    let ledger_after_clear = sql_metadata.process_memory_used_bytes();
    assert!(
        ledger_after_clear
            > ledger_before_clear.saturating_sub(u64::try_from(resident_bytes).expect("u64")),
        "pinned borrower must keep its MetadataReservation alive across cache eviction"
    );
    // Borrower still resolves exact bytes after eviction.
    assert!(!pinned_borrower.table.is_empty());
    let mut evict_fc_entry_1 = Vec::new();
    evict_fc_entry_1.push(6_u8); // shared prefix "evict-"
    evict_fc_entry_1.extend_from_slice(b"survived");
    let evict_fc_arr = VarBinArray::from_iter(
        [
            Some(b"evict-first".as_slice()),
            Some(evict_fc_entry_1.as_slice()),
        ],
        DType::Utf8(Nullability::NonNullable),
    )
    .into_array();
    let evicted_cached_entry = CachedFrontCodedFingerprintsEntry {
        table: Arc::clone(&pinned_borrower.table),
        raw_encoded: evict_fc_arr,
        empty_code: pinned_borrower.empty_code,
        extra_empty_codes: pinned_borrower.extra_empty_codes.clone(),
        block_memo: std::sync::Mutex::new(RestartBlockMemo::default()),
        pool: Some(Arc::clone(&sql_pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>),
        _reservation: None,
        _resident: Some(Arc::clone(&pinned_borrower)),
        #[cfg(test)]
        resolve_block_calls: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        decoded_compressed_views: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        max_decoded_compressed_views_per_call: std::sync::atomic::AtomicUsize::new(0),
        #[cfg(test)]
        streamed_entries_visited: std::sync::atomic::AtomicUsize::new(0),
    };
    drop(pinned_borrower);
    let mut scratch = evicted_cached_entry.resolution_scratch();
    let decoded_after_evict = evicted_cached_entry
        .with_resolved_entry_bytes(1, &mut scratch, |opt| opt.map(<[u8]>::to_vec))
        .expect("pinned borrower must decode exact entry bytes after cache eviction");
    drop(scratch);
    assert_eq!(
        decoded_after_evict.as_deref(),
        Some(b"evict-survived".as_slice()),
        "post-eviction lazy decode must reconstruct exact front-coded bytes"
    );
    assert_eq!(sql_pool.reserved(), 0);
    drop(evicted_cached_entry);
    let ledger_after_drop = sql_metadata.process_memory_used_bytes();
    assert_eq!(
        ledger_after_clear.saturating_sub(ledger_after_drop),
        u64::try_from(pinned_entry_bytes).expect("u64"),
        "dropping the last borrower must release its exact MetadataReservation bytes"
    );
    assert_eq!(
        ledger_before_clear.saturating_sub(ledger_after_drop),
        u64::try_from(resident_bytes).expect("u64"),
        "eviction + last borrower drop must settle 100% of resident fingerprint bytes"
    );

    // 6. Full-payload consumer (real-byte LIKE predicate) genuinely needs
    //    resident bytes: expands FlatDict and returns exact results.
    let (plan_like, batches_like) = run_sql(
        "SELECT user_id, phrase, COUNT(*) AS c FROM t WHERE phrase LIKE '%needle-match%' GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
        Arc::clone(&sql_pool),
    )
    .await;
    let mut exp_like: Vec<((i64, Option<String>), i64)> =
        expected_like_counts.into_iter().collect();
    exp_like.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| cmp_opt_nulls_last(&a.0.1, &b.0.1))
    });
    exp_like.truncate(10);
    let mut got_like = Vec::new();
    for batch in &batches_like {
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("uid");
        let ps = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("phrase");
        let cs = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        for r in 0..batch.num_rows() {
            got_like.push((
                (
                    uids.value(r),
                    (!ps.is_null(r)).then(|| ps.value(r).to_owned()),
                ),
                cs.value(r),
            ));
        }
    }
    assert_eq!(got_like, exp_like, "real-byte LIKE predicate exact parity");
    drop(plan_like);
    drop(batches_like);
    assert_eq!(sql_pool.reserved(), 0);
    assert!(
        file_cache.dict_hot_path_stats().flat_dict_builds >= SLICES as u64,
        "real-byte LIKE consumer must still materialize FlatDict bytes"
    );

    // 7. End-to-end FixedPlusStr forced 64-bit hash collision grouping on
    //    BorrowedDict::FrontCodedFingerprints + governed memory refusal
    //    before allocation.
    let mut fc_entry_1 = Vec::new();
    fc_entry_1.push(10_u8); // shared prefix "collision-"
    fc_entry_1.extend_from_slice(b"right-payload");
    let fc_arr = VarBinArray::from_iter(
        [
            Some(b"collision-left-payload".as_slice()),
            Some(fc_entry_1.as_slice()),
        ],
        DType::Utf8(Nullability::NonNullable),
    )
    .into_array();
    let coll_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(1 << 20),
    );
    let coll_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]].into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        )
        .with_pool_for_test(Arc::clone(&coll_pool)),
    );
    let reg = crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry::new(
        &coll_pool, false,
    );
    let slot = reg
        .register_front_coded_fingerprints(&fc_arr, Arc::clone(&coll_entry), &build_session)
        .expect("register front-coded fingerprints");
    let shared = reg.snapshot();
    let arena = crate::oracle::vortex_engine::german_str::StrArena::new();
    let store =
        crate::oracle::vortex_engine::german_str::StrStore::single(&shared, arena.as_slice());
    let k0 = crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey::new(
        42,
        crate::oracle::vortex_engine::german_str::GermanStr::from_fp128_dict_entry(slot, 0, 1),
        0xCAFE_BABE_u64,
    );
    let k1 = crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey::new(
        42,
        crate::oracle::vortex_engine::german_str::GermanStr::from_fp128_dict_entry(slot, 1, 2),
        0xCAFE_BABE_u64,
    );
    let mut cmp_scratch = crate::oracle::vortex_engine::german_str::StrComparisonScratch::default();
    assert!(
        !<crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey as crate::oracle::vortex_engine::key_layout::GroupKey>::try_eq_key(k0, k1, &store, &mut cmp_scratch).expect("eq"),
        "FixedPlusStr keys sharing fp_lo with distinct fp_hi must not coalesce"
    );
    // Aggregate colliding FixedPlusStr keys through WorkerKeyState and verify
    // exact 2 distinct groups with exact counts and lazy survivor decoding.
    let coll_aggs = [crate::oracle::vortex_engine::agg_state::AggKind::CountStar];
    let coll_scatter = crate::oracle::vortex_engine::agg_state::ScatterSpec::build(&coll_aggs);
    let mut coll_state = crate::oracle::vortex_engine::ingest::WorkerKeyState::<
        crate::oracle::vortex_engine::key_layout::CompactFixed64StrKey,
    >::new_with_pool(&coll_aggs, &coll_scatter, Some(&coll_pool));
    coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 3, &coll_aggs, &shared, &arena);
    coll_state.ingest_count_only_run(k1, 0xCAFE_BABE_u64, 2, &coll_aggs, &shared, &arena);
    coll_state.ingest_count_only_run(k0, 0xCAFE_BABE_u64, 4, &coll_aggs, &shared, &arena);
    let finished = coll_state.finish(0, &coll_aggs).expect("finish");
    let mut decoder = crate::oracle::vortex_engine::german_str::StrOutputDecoder::new();
    let mut coll_groups: std::collections::BTreeMap<(u64, Option<Vec<u8>>), u64> =
        std::collections::BTreeMap::new();
    for part_vec in &finished.flushed {
        for flushed in part_vec {
            for (i, &k) in flushed.keys.iter().enumerate() {
                let s = decoder
                    .with_decoded_bytes(&store, k.str, |opt| opt.map(<[u8]>::to_vec))
                    .expect("decode colliding survivor");
                let cnt = flushed.accs[i].lo;
                *coll_groups.entry((k.fixed, s)).or_insert(0) += cnt;
            }
        }
    }
    assert_eq!(
        coll_groups.len(),
        2,
        "forced 64-bit collision must aggregate into 2 distinct FixedPlusStr groups"
    );
    assert_eq!(
        coll_groups.get(&(42, Some(b"collision-left-payload".to_vec()))),
        Some(&7)
    );
    assert_eq!(
        coll_groups.get(&(42, Some(b"collision-right-payload".to_vec()))),
        Some(&2)
    );
    drop(finished);
    drop(shared);
    drop(reg);
    drop(coll_entry);
    assert!(
        coll_pool.reserved() > 0,
        "live decoder front-coded scratch must stay charged until dropped"
    );
    drop(decoder);
    assert_eq!(coll_pool.reserved(), 0);

    // Governed memory refusal before allocation on tight pool (lazy resolve + registration).
    let zero_pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8));
    let tight_entry = Arc::new(
        CachedFrontCodedFingerprintsEntry::new_for_test(
            crate::storage::file_cache::DictFingerprintTable {
                fingerprints: vec![[0xCAFE_BABE_u64, 1], [0xCAFE_BABE_u64, 2]].into_boxed_slice(),
                validity: None,
            },
            fc_arr.clone(),
        )
        .with_pool_for_test(Arc::clone(&zero_pool)),
    );
    let mut tight_scratch = tight_entry.resolution_scratch();
    assert!(
        tight_entry
            .with_resolved_entry_bytes(0, &mut tight_scratch, |_| ())
            .is_err(),
        "8-byte pool must refuse lazy front-coded resolve before growing scratch"
    );
    drop(tight_scratch);
    assert_eq!(zero_pool.reserved(), 0);
    let tight_reg = crate::oracle::vortex_engine::german_str::SharedBorrowedDictRegistry::new(
        &zero_pool, false,
    );
    let reg_err = tight_reg
        .register_front_coded_fingerprints(&fc_arr, Arc::clone(&tight_entry), &build_session)
        .expect_err("8-byte pool must refuse slot vector growth before allocation");
    assert!(
        matches!(reg_err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {reg_err:?}"
    );
    drop(tight_reg);
    assert_eq!(zero_pool.reserved(), 0);
}
