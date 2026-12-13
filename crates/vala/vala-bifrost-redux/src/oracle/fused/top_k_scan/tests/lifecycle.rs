/// Recursively finds the first [`VortexTopKScanExec`] inside `plan`.
fn find_top_k_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<&VortexTopKScanExec> {
    if let Some(e) = plan.downcast_ref::<VortexTopKScanExec>() {
        return Some(e);
    }
    plan.children().into_iter().find_map(find_top_k_exec)
}

/// Proves that `VortexTopKScanExec` fails cleanly under both Phase-1 and
/// Phase-2 boundary OOM pools, and aborts/drains all workers under live
/// in-flight cancellation with `ControlledObjectStore` (`Barrier` + park
/// gate), settling `MemoryPool::reserved()` to `0` in every case.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_k_scan_live_boundary_oom_and_in_flight_cancellation_settle_to_zero() {
    use super::super::test_support::{ControlledObjectStore, PeakTrackingPool};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Utf8, false),
    ]));
    let big_payload = "x".repeat(4096);
    let mut part_batches = Vec::with_capacity(4);
    for part_idx in 0..4_i64 {
        // Interleave `event_time` across all 4 parts so top-K winners
        // span every part and exercise concurrent Phase 2 gather.
        let times: Vec<i64> = (0..32_i64).map(|r| r * 4 + part_idx).collect();
        let pa: Vec<&str> = vec![big_payload.as_str(); 32];
        let pb: Vec<&str> = vec![big_payload.as_str(); 32];
        part_batches.push(
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(times)),
                    Arc::new(StringArray::from(pa)),
                    Arc::new(StringArray::from(pb)),
                ],
            )
            .expect("batch"),
        );
    }

    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, batch) in part_batches.iter().enumerate() {
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_ctrl/part-{idx}.vortex"));
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    // 1. Live boundary OOM:
    // - Phase 1 worker OOM: sort on 4 KiB `payload_a` with a pool large
    //   enough to admit global heap init (~1.4 KiB) and spawn workers, but
    //   too tight to hold 16 x 4 KiB string candidates in Phase 1 worker heaps.
    // - Phase 2 payload-gather OOM: sort on narrow `Int64` `event_time` with
    //   a pool that completes Phase 1 completely (narrow scan + heap) and
    //   fails specifically inside `VortexTopKScanExec[phase2_fetch]`.
    for (label, sql, target_partitions, pool_bytes, min_expected_peak, expected_consumer) in [
        (
            "phase1_worker_heap_growth",
            "SELECT event_time, payload_a, payload_b FROM t ORDER BY payload_a ASC LIMIT 16",
            1_usize,
            24 * 1024_usize,
            2 * 17 * size_of::<HeapEntry>() + 4096,
            "VortexTopKScanExec[phase1_worker]",
        ),
        (
            "phase2_payload_gather",
            "SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 16",
            2_usize,
            48 * 1024_usize,
            17 * size_of::<HeapEntry>() + 1,
            "VortexTopKScanExec[phase2_fetch]",
        ),
    ] {
        let peak_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(pool_bytes),
        )));
        let pool: Arc<dyn MemoryPool> = Arc::clone(&peak_pool) as Arc<dyn MemoryPool>;
        let runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &url::Url::parse("memory://topk-oom/").expect("url"),
            Arc::clone(&inner_store),
        );
        let ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
            runtime,
        );
        let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
        let opts = datafusion::datasource::listing::ListingOptions::new(format)
            .with_file_extension(".vortex");
        let table_url =
            datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-oom/topk_ctrl/")
                .expect("url");
        let table = Arc::new(
            datafusion::datasource::listing::ListingTable::try_new(
                datafusion::datasource::listing::ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            find_top_k_exec(&fused).is_some(),
            "{label}: expected VortexTopKScanExec"
        );

        // For the Phase-2 boundary OOM case, swap in a Phase-2-only barrier
        // store across distinct winning files so concurrent Phase-2 gather
        // overlap (`peak_active >= 2`) is proven before OOM fires and
        // drains (`current_active == 0`).
        let p2_oom_controlled = (label == "phase2_payload_gather").then(|| {
            let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&inner_store),
                2,
            ));
            let signal = find_top_k_exec(&fused)
                .expect("VortexTopKScanExec")
                .phase2_started_signal();
            let wrapped = Arc::new(Phase2OnlyControlledStore::new(
                Arc::clone(&inner_store),
                Arc::clone(&controlled),
                signal,
                2,
            ));
            ctx.runtime_env().register_object_store(
                &url::Url::parse("memory://topk-oom/").expect("url"),
                wrapped as Arc<dyn object_store::ObjectStore>,
            );
            controlled
        });

        let res = collect(fused, ctx.task_ctx()).await;
        assert!(
            matches!(
                res,
                Err(DataFusionError::ResourcesExhausted(ref msg))
                    if msg.contains(expected_consumer)
            ),
            "{label}: expected ResourcesExhausted from {expected_consumer}, got {res:?}"
        );
        assert!(
            peak_pool.peak_reserved() >= min_expected_peak,
            "{label}: peak reservation ({}) must reach at least {min_expected_peak} (proving live worker heap growth / phase2 execution)",
            peak_pool.peak_reserved()
        );
        if let Some(controlled) = p2_oom_controlled {
            assert!(
                controlled.peak_active() >= 2,
                "{label}: concurrent Phase-2 gather must overlap >= 2 workers before OOM (peak={})",
                controlled.peak_active()
            );
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
            while controlled.current_active() != 0 && tokio::time::Instant::now() < deadline {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                controlled.current_active(),
                0,
                "{label}: all concurrent Phase-2 gather workers must drain after OOM"
            );
        }
        assert_eq!(
            pool.reserved(),
            0,
            "{label}: MemoryPool must settle to 0 after OOM failure"
        );
    }

    // 2. Live in-flight cancellation: 2 workers overlap at Barrier + park
    // inside ControlledObjectStore while holding live reservations, then
    // attempt CancellationToken fires and drains cleanly to 0.
    let park_ready = Arc::new(tokio::sync::Notify::new());
    let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
    let controlled =
        Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&park_ready), park_rx),
        );
    let cancel = CancellationToken::new();
    let mut grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
        wyrd_spec::vala::api::QueryClass::Interactive,
    );
    grant.cancellation = cancel.clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let bound_task_ctx = crate::oracle::bindings::bind_test_session(
        datafusion::prelude::SessionConfig::new().with_target_partitions(2),
        Arc::clone(&pool),
        grant,
    );
    // Register the raw store during planning so listing/metadata does not park,
    // then swap to `ControlledObjectStore` for execution.
    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-cancel/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(2),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-cancel/topk_ctrl/")
            .expect("url");
    let table = Arc::new(
        datafusion::datasource::listing::ListingTable::try_new(
            datafusion::datasource::listing::ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let plan = plan_ctx
        .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    assert!(
        find_top_k_exec(&fused).is_some(),
        "expected VortexTopKScanExec for live cancellation test"
    );

    bound_task_ctx.runtime_env().register_object_store(
        &url::Url::parse("memory://topk-cancel/").expect("url"),
        Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
    );

    let notified = park_ready.notified();
    let exec_handle = tokio::spawn(async move { collect(fused, bound_task_ctx).await });
    notified.await;

    assert!(
        controlled.peak_active() >= 2,
        "at least 2 Phase 1 workers must overlap concurrently at the barrier"
    );
    assert!(
        pool.reserved() > 0,
        "Phase 1 workers must hold live reservations before cancellation fires"
    );

    cancel.cancel();
    let res = exec_handle.await.expect("join exec handle");
    assert!(
        res.is_err(),
        "in-flight cancellation must abort VortexTopKScanExec"
    );
    // Allow any detached Vortex background I/O task a brief tick to finish
    // dropping its `ActiveWorkerGuard` after `JoinSet` cancellation drains.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
    while controlled.current_active() != 0 && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        controlled.current_active(),
        0,
        "all Phase 1 worker I/O tasks must drain before returning"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after in-flight cancellation"
    );

    // 3. Live Phase-2 in-flight cancellation: Phase 1 completes normally,
    // then >=2 concurrent Phase-2 gather workers overlap at a Phase-2-only
    // Barrier + park gate while holding live `phase2_fetch` reservations,
    // then `CancellationToken` aborts and drains cleanly to 0.
    let p2_park_ready = Arc::new(tokio::sync::Notify::new());
    let (_p2_park_tx, p2_park_rx) = tokio::sync::watch::channel(false);
    let p2_controlled =
        Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&p2_park_ready), p2_park_rx),
        );
    let p2_cancel = CancellationToken::new();
    let mut p2_grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
        wyrd_spec::vala::api::QueryClass::Interactive,
    );
    p2_grant.cancellation = p2_cancel.clone();
    let p2_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let p2_bound_task_ctx = crate::oracle::bindings::bind_test_session(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        Arc::clone(&p2_pool),
        p2_grant,
    );
    let p2_plan = plan_ctx
        .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let p2_fused = super::super::planner::fuse_vortex_plans(p2_plan);
    let p2_signal = find_top_k_exec(&p2_fused)
        .expect("expected VortexTopKScanExec for Phase 2 cancellation test")
        .phase2_started_signal();
    let p2_store = Arc::new(Phase2OnlyControlledStore::new(
        Arc::clone(&inner_store),
        Arc::clone(&p2_controlled),
        p2_signal,
        2,
    ));
    p2_bound_task_ctx.runtime_env().register_object_store(
        &url::Url::parse("memory://topk-cancel/").expect("url"),
        p2_store as Arc<dyn object_store::ObjectStore>,
    );

    let p2_notified = p2_park_ready.notified();
    let p2_handle = tokio::spawn(async move { collect(p2_fused, p2_bound_task_ctx).await });
    p2_notified.await;

    assert!(
        p2_controlled.peak_active() >= 2,
        "at least 2 Phase 2 gather workers must overlap concurrently at the Phase-2 barrier"
    );
    assert!(
        p2_pool.reserved() > 0,
        "concurrent Phase 2 gather workers must hold live reservations before cancellation fires"
    );

    p2_cancel.cancel();
    let p2_res = p2_handle.await.expect("join p2 exec handle");
    assert!(
        p2_res.is_err(),
        "in-flight Phase 2 cancellation must abort VortexTopKScanExec"
    );
    let p2_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(200);
    while p2_controlled.current_active() != 0 && tokio::time::Instant::now() < p2_deadline {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        p2_controlled.current_active(),
        0,
        "all Phase 2 gather worker I/O tasks must drain before returning"
    );
    assert_eq!(
        p2_pool.reserved(),
        0,
        "MemoryPool must settle to 0 after Phase 2 in-flight cancellation"
    );
}

/// Verifies tight-grant uncached replacement and primitive dictionary slot
/// admission/retirement on `resolver`.
fn assert_tight_grant_and_prim_dict_retirement(
    resolver: &mut SpanProbeDictResolver,
    pool: &Arc<dyn MemoryPool>,
    ctx: &mut ExecutionCtx,
) {
    // Only the decoded payload and its handle fit. The shared gate and
    // optional indexes must not displace them from the worker grant.
    let tiny = VarBinViewArray::from_iter_str(["a"]).into_array();
    let decode_grant =
        RetiringProbeDict::HANDLE_BYTES + usize::try_from(tiny.nbytes()).expect("tiny dictionary");
    let limited: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(decode_grant),
    );
    let registry = Arc::new(SharedProbeDictCache::new(&limited, None, None));
    let mut uncached = SpanProbeDictResolver::new(registry, &limited, "tight_probe");
    let entry = uncached
        .get_str_dict(&tiny, ctx)
        .expect("uncached probe");
    assert_eq!(entry.bytes_opt(0), Some(b"a".as_slice()));
    assert_eq!(uncached.str_entries.bytes(), 0);
    assert_eq!(limited.reserved(), decode_grant);
    let other = VarBinViewArray::from_iter_str(["b"]).into_array();
    let next = uncached
        .get_str_dict(&other, ctx)
        .expect("replace decode");
    assert_eq!(next.bytes_opt(0), Some(b"b".as_slice()));
    uncached.retire_span();
    assert_eq!(limited.reserved(), 0);

    let make_col = |vals: [i64; 2]| VortexColumn::Dict {
        codes: DictCodes::Primitive(vortex::array::arrays::PrimitiveArray::from_iter([1_u32])),
        codes_validity: Mask::new_true(1),
        values: vortex::array::arrays::PrimitiveArray::from_iter(vals).into_array(),
        compacted: None,
        offset: 0,
        len: 1,
    };
    let col1 = make_col([11_i64, 17]);
    let col2 = make_col([23_i64, 29]);
    assert_eq!(resolver.read_i64(&col1, 0, ctx).expect("numeric 1"), Some(17));
    assert_eq!(resolver.read_i64(&col2, 0, ctx).expect("numeric 2"), Some(29));
    assert!(
        pool.reserved() > 4 * size_of::<i64>() + 2,
        "promoted primitive cache slots must be admitted"
    );
    resolver.retire_span();
    assert_eq!(pool.reserved(), 0);
}

/// Span-local string and primitive indexes retire with their span. A shared
/// string dictionary and its index remain charged until the last alias drops.
///
/// # Panics
///
/// Fails if an active entry escapes admission or a retired span retains bytes.
#[test]
fn span_probe_dict_resolver_retires_decoded_dicts_after_span() {
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(4 * 1024 * 1024),
    );
    let shared = Arc::new(SharedProbeDictCache::new(&pool, None, None));
    let mut resolver = SpanProbeDictResolver::new(Arc::clone(&shared), &pool, "test_probe_dict");
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let mut ctx = session.create_execution_ctx();

    let make_dict = |prefix: &str| {
        let vals: Vec<String> = (0..128)
            .map(|i| format!("{prefix}_{i:04}_{}", "a".repeat(64)))
            .collect();
        let arr = vortex::array::arrays::VarBinArray::from_iter(
            vals.iter().map(|s| Some(s.as_str())),
            vortex::dtype::DType::Utf8(vortex::dtype::Nullability::NonNullable),
        )
        .into_array();
        let decoded_bytes = RetiringProbeDict::HANDLE_BYTES
            + vals.len() * size_of::<vortex::array::arrays::varbinview::BinaryView>()
            + vals.iter().map(String::len).sum::<usize>();
        (arr, decoded_bytes)
    };
    let (arr1, decoded1) = make_dict("dict_a");
    let (arr2, decoded2) = make_dict("dict_b");

    // First distinct dictionary uses inline CacheMap storage (zero slot overhead).
    let entry1 = resolver.get_str_dict(&arr1, &mut ctx).expect("decode dict 1");
    assert_eq!(entry1.bytes_opt(0).expect("row 0").len(), "dict_a_0000_".len() + 64);
    assert_eq!(pool.reserved(), decoded1);
    assert_eq!(resolver.str_entries.bytes(), 0);
    assert_eq!(shared.slots.size(), 0);

    // Second distinct dictionary promotes both CacheMaps to admitted HashMaps.
    let _ = resolver.get_str_dict(&arr2, &mut ctx).expect("decode dict 2");
    let total_decoded = decoded1 + decoded2;
    assert!(
        pool.reserved() >= total_decoded + size_of::<(VortexArrayRef, Arc<RetiringProbeDict>)>(),
        "promoted span handles require storage beyond the dictionary payloads"
    );
    assert_eq!(
        pool.reserved(),
        total_decoded + resolver.str_entries.bytes() + shared.slots.size(),
        "both indexes must be charged in addition to the decoded payloads"
    );
    resolver.retire_span();
    assert_eq!(pool.reserved(), 0, "retire_span() must settle MemoryPool to 0");
    assert_eq!(resolver.str_entries.bytes(), 0);

    let alias1 = resolver.get_str_dict_shared(&arr1, &mut ctx).expect("share 1");
    let alias2 = resolver.get_str_dict_shared(&arr2, &mut ctx).expect("share 2");
    let active_bytes = pool.reserved();
    resolver.retire_span();
    assert!(pool.reserved() < active_bytes, "span slots must retire independently");
    assert_eq!(pool.reserved(), total_decoded + shared.slots.size());
    assert!(shared.slots.size() > 0);
    drop(alias1);
    drop(alias2);
    assert_eq!(pool.reserved(), 0, "last alias releases the shared slots");

    assert_tight_grant_and_prim_dict_retirement(&mut resolver, &pool, &mut ctx);
}

/// Proves that the early-stop ordered ZoneWalk terminates claiming
/// immediately at the first granule whose exact bound strictly exceeds the
/// active Top-K threshold (`TOPK_GRANULES_CLAIMED_METRIC` strictly bounded
/// rather than atomically claiming and skipping every tail granule).
#[tokio::test]
async fn top_k_scan_early_stop_ordered_zone_walk_bounds_claimed_granules() {
    let mut key_meta = std::collections::HashMap::new();
    key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Int64, false).with_metadata(key_meta),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));

    // 16 ordered granules of 2 rows each (32 rows total):
    // - G0 [0..2): (1, 40, 1004), (1, 30, 1003)
    // - G1 [2..4): (1, 10, 1001), (1, 20, 1002)  <- secondary tie winners
    // - G2..G15:   strictly worse keys 2..15      <- G2 triggers early stop; G3..G15 never claimed
    let mut keys = Vec::with_capacity(32);
    let mut secondaries = Vec::with_capacity(32);
    let mut ids = Vec::with_capacity(32);
    let mut granules = Vec::with_capacity(16);

    keys.extend_from_slice(&[1, 1, 1, 1]);
    secondaries.extend_from_slice(&[40, 30, 10, 20]);
    ids.extend_from_slice(&[1004, 1003, 1001, 1002]);
    granules.push(make_granule(
        (0, 2),
        Some(StatScalar::I64(1)),
        Some(StatScalar::I64(1)),
        Some(2),
        Some(0),
        true,
    ));
    granules.push(make_granule(
        (2, 4),
        Some(StatScalar::I64(1)),
        Some(StatScalar::I64(1)),
        Some(2),
        Some(0),
        true,
    ));
    for g in 2..16_u64 {
        let k = i64::try_from(g).expect("fits i64");
        keys.push(k);
        keys.push(k);
        secondaries.push(1);
        secondaries.push(2);
        ids.push(2000 + k * 10);
        ids.push(2001 + k * 10);
        granules.push(make_granule(
            (g * 2, g * 2 + 2),
            Some(StatScalar::I64(k)),
            Some(StatScalar::I64(k)),
            Some(2),
            Some(0),
            true,
        ));
    }

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(keys)),
            Arc::new(Int64Array::from(secondaries)),
            Arc::new(Int64Array::from(ids)),
        ],
    )
    .expect("batch");

    let (ctx, mut fsc, vs, scan_schema) = setup_vortex_scan_fixture(&[batch], None).await;
    // Single worker exercises the worker early-stop loop directly without
    // the multi-worker startup pre-prune path.
    let single_cfg = datafusion::prelude::SessionConfig::new().with_target_partitions(1);
    let single_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        single_cfg,
        Arc::clone(&ctx.runtime_env()),
    );

    let prepared_index = SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
        row_count: 32,
        granule_rows: 2,
        columns: vec![PreparedColumnStats {
            col_id: 1,
            file_stats: make_granule(
                (0, 32),
                Some(StatScalar::I64(1)),
                Some(StatScalar::I64(15)),
                Some(32),
                Some(0),
                true,
            ),
            granules,
        }],
    });
    let evidence = PartSortEvidence {
        sort_columns: vec![PartSortColumn {
            field_id: 1,
            descending: false,
            nulls_first: false,
        }],
        prepared_index: Some(prepared_index),
    };
    for group in &mut fsc.file_groups {
        let files: Vec<PartitionedFile> = group
            .iter()
            .map(|file| {
                let mut cloned = file.clone();
                cloned.range = None;
                cloned.extensions.insert(evidence.clone());
                cloned
            })
            .collect();
        *group = datafusion::datasource::physical_plan::FileGroup::new(files);
    }

    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("secondary", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("lex ordering");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 1, 2, fsc, vs, scan_schema, None)
            .expect("top-k scan"),
    );
    let batches = collect(
        Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
        single_ctx.task_ctx(),
    )
    .await
    .expect("collect top-k");
    let combined = concat_batches(&exec.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), 2);
    let out_ids = combined
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    assert_eq!(out_ids.values().as_ref(), &[1002, 1003]);
    assert_eq!(
        metric_count(exec.as_ref(), TOPK_GRANULES_CLAIMED_METRIC),
        Some(3),
        "early-stop ordered walk must stop at G2 without claiming tail granules G3..G15"
    );
    assert_eq!(
        metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
        Some(14),
        "all 14 strictly worse granules G2..G15 must be accounted as pruned"
    );
    assert_eq!(single_ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Test-only [`object_store::ObjectStore`] wrapper that serves the startup
/// granule file (`part-0.vortex`) directly, routes the first read of each
/// surviving parallel file (`part-1.vortex`, `part-2.vortex`) through
/// [`super::super::test_support::ControlledObjectStore`] to prove live
/// multi-worker overlap (`peak_active >= 2`) without second-read barrier
/// re-entry races, and counts any reads against strictly worse tail files
/// (`part-3..part-7`).
struct StartupThenBarrierStore {
    /// Underlying in-memory store for `part-0` and tail inspection.
    inner: Arc<dyn object_store::ObjectStore>,
    /// Controlled overlap barrier store for surviving parallel granules.
    controlled: Arc<super::super::test_support::ControlledObjectStore>,
    /// Distinct surviving file paths that have already entered the barrier.
    barrier_files_entered: Mutex<std::collections::HashSet<String>>,
    /// Total reads observed on `part-0.vortex`.
    startup_reads: AtomicUsize,
    /// Total reads observed on strictly worse tail files (`part-3..`).
    tail_reads: AtomicUsize,
}

impl std::fmt::Debug for StartupThenBarrierStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartupThenBarrierStore")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for StartupThenBarrierStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StartupThenBarrierStore")
    }
}

impl StartupThenBarrierStore {
    /// Routes `location` to the appropriate underlying store and updates
    /// startup/tail read counters.
    fn route(&self, location: &object_store::path::Path) -> &dyn object_store::ObjectStore {
        let s = location.as_ref();
        if s.ends_with("part-0.vortex") {
            self.startup_reads.fetch_add(1, AtomicOrdering::SeqCst);
            self.inner.as_ref()
        } else if s.ends_with("part-1.vortex") || s.ends_with("part-2.vortex") {
            let first_read = self
                .barrier_files_entered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(s.to_owned());
            if first_read {
                self.controlled.as_ref()
            } else {
                self.inner.as_ref()
            }
        } else {
            self.tail_reads.fetch_add(1, AtomicOrdering::SeqCst);
            self.inner.as_ref()
        }
    }
}

/// Test-only [`object_store::ObjectStore`] wrapper that bypasses
/// `controlled` completely during Phase 1 (`phase2_started == false`) and
/// routes the first Phase-2 read of each distinct winning file through
/// `controlled` (`phase2_started == true`) so overlap barriers and park
/// gates are provably satisfied strictly inside concurrent Phase-2 gather
/// without second-read barrier re-entry races.
struct Phase2OnlyControlledStore {
    /// Underlying store serving Phase 1 and post-barrier reads.
    inner: Arc<dyn object_store::ObjectStore>,
    /// Controlled barrier/park store activated strictly during Phase 2.
    controlled: Arc<super::super::test_support::ControlledObjectStore>,
    /// Signal flipped to `true` immediately on Phase 2 entry.
    phase2_started: Arc<AtomicBool>,
    /// Maximum number of distinct winning files routed through `controlled`
    /// (matches `ControlledObjectStore`'s barrier width so extra workers
    /// never enter a second barrier generation).
    max_controlled_files: usize,
    /// Distinct winning file paths already routed to `controlled` in Phase 2.
    phase2_files_entered: Mutex<std::collections::HashSet<String>>,
}

impl Phase2OnlyControlledStore {
    /// Creates a new Phase-2-only controlled store wrapper routing at most
    /// `max_controlled_files` distinct winning files through `controlled`.
    fn new(
        inner: Arc<dyn object_store::ObjectStore>,
        controlled: Arc<super::super::test_support::ControlledObjectStore>,
        phase2_started: Arc<AtomicBool>,
        max_controlled_files: usize,
    ) -> Self {
        Self {
            inner,
            controlled,
            phase2_started,
            max_controlled_files,
            phase2_files_entered: Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Routes `location` to `controlled` ONLY on the first Phase-2 read of
    /// up to `max_controlled_files` distinct winning files, and to `inner`
    /// otherwise.
    fn route(&self, location: &object_store::path::Path) -> &dyn object_store::ObjectStore {
        if !self.phase2_started.load(AtomicOrdering::Acquire) {
            return self.inner.as_ref();
        }
        let mut entered = self
            .phase2_files_entered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let route_controlled = entered.len() < self.max_controlled_files
            && entered.insert(location.as_ref().to_owned());
        drop(entered);
        if route_controlled {
            self.controlled.as_ref()
        } else {
            self.inner.as_ref()
        }
    }
}

impl std::fmt::Debug for Phase2OnlyControlledStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phase2OnlyControlledStore")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for Phase2OnlyControlledStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Phase2OnlyControlledStore")
    }
}

#[async_trait::async_trait]
impl object_store::ObjectStore for Phase2OnlyControlledStore {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.route(location).get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &object_store::path::Path,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<bytes::Bytes>> {
        self.route(location).get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
    {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&object_store::path::Path>,
        offset: &object_store::path::Path,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[async_trait::async_trait]
impl object_store::ObjectStore for StartupThenBarrierStore {
    async fn put_opts(
        &self,
        location: &object_store::path::Path,
        payload: object_store::PutPayload,
        opts: object_store::PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &object_store::path::Path,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &object_store::path::Path,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.route(location).get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &object_store::path::Path,
        ranges: &[std::ops::Range<u64>],
    ) -> object_store::Result<Vec<bytes::Bytes>> {
        self.route(location).get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<
            'static,
            object_store::Result<object_store::path::Path>,
        >,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
    {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&object_store::path::Path>,
        offset: &object_store::path::Path,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&object_store::path::Path>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &object_store::path::Path,
        to: &object_store::path::Path,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Proves the 1-granule startup bound-establishment width policy:
/// - `part-0.vortex` runs alone first to establish `worst_primary = 1`,
/// - strictly worse tail parts `part-3..part-7` are pruned BEFORE widening
///   (zero reads, zero claims),
/// - surviving tied parts `part-1` and `part-2` widen to parallel workers
///   and prove genuine live concurrent overlap (`peak_active >= 2`) via
///   `ControlledObjectStore`'s `Barrier`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_k_scan_startup_bound_prunes_tail_before_widening_with_live_overlap() {
    use super::super::test_support::ControlledObjectStore;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    struct StartupPartFixture {
        keys: Vec<i64>,
        secondaries: Vec<i64>,
        ids: Vec<i64>,
        min_k: i64,
        max_k: i64,
    }

    let mut key_meta = std::collections::HashMap::new();
    key_meta.insert("PARQUET:field_id".to_owned(), "1".to_owned());
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Int64, false).with_metadata(key_meta),
        Field::new("secondary", DataType::Int64, false),
        Field::new("id", DataType::Int64, false),
    ]));

    let part_data = [
        // part-0: establishes heap_limit=3 bound with primary key = 1
        StartupPartFixture {
            keys: vec![1, 1, 1, 1],
            secondaries: vec![40, 30, 50, 60],
            ids: vec![104, 103, 105, 106],
            min_k: 1,
            max_k: 1,
        },
        // part-1 & part-2: tied on primary key = 1 -> survive startup bound and overlap
        StartupPartFixture {
            keys: vec![1, 1],
            secondaries: vec![10, 25],
            ids: vec![101, 125],
            min_k: 1,
            max_k: 1,
        },
        StartupPartFixture {
            keys: vec![1, 1],
            secondaries: vec![20, 35],
            ids: vec![102, 135],
            min_k: 1,
            max_k: 1,
        },
        // part-3..part-7: strictly worse -> pruned BEFORE widening
        StartupPartFixture {
            keys: vec![10, 10],
            secondaries: vec![1, 2],
            ids: vec![301, 302],
            min_k: 10,
            max_k: 10,
        },
        StartupPartFixture {
            keys: vec![20, 20],
            secondaries: vec![1, 2],
            ids: vec![401, 402],
            min_k: 20,
            max_k: 20,
        },
        StartupPartFixture {
            keys: vec![30, 30],
            secondaries: vec![1, 2],
            ids: vec![501, 502],
            min_k: 30,
            max_k: 30,
        },
        StartupPartFixture {
            keys: vec![40, 40],
            secondaries: vec![1, 2],
            ids: vec![601, 602],
            min_k: 40,
            max_k: 40,
        },
        StartupPartFixture {
            keys: vec![50, 50],
            secondaries: vec![1, 2],
            ids: vec![701, 702],
            min_k: 50,
            max_k: 50,
        },
    ];

    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for (idx, part) in part_data.iter().enumerate() {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(part.keys.clone())),
                Arc::new(Int64Array::from(part.secondaries.clone())),
                Arc::new(Int64Array::from(part.ids.clone())),
            ],
        )
        .expect("part batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_startup/part-{idx}.vortex"));
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-startup/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-startup/topk_startup/",
    )
    .expect("url");
    let table = Arc::new(
        datafusion::datasource::listing::ListingTable::try_new(
            datafusion::datasource::listing::ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let scan_plan = plan_ctx
        .sql("SELECT key, secondary, id FROM t")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let dse = scan_plan
        .downcast_ref::<datafusion::datasource::memory::DataSourceExec>()
        .expect("DataSourceExec");
    let mut fsc = dse
        .data_source()
        .downcast_ref::<FileScanConfig>()
        .expect("FileScanConfig")
        .clone();
    let vs = fsc
        .file_source()
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();

    // Attach exact `PartSortEvidence` to each part by filename index.
    let mut all_files: Vec<PartitionedFile> = fsc
        .file_groups
        .iter()
        .flat_map(|g| g.iter().cloned())
        .collect();
    all_files.sort_by(|a, b| a.object_meta.location.cmp(&b.object_meta.location));
    for (idx, file) in all_files.iter_mut().enumerate() {
        let part = &part_data[idx];
        let nrows_u64 = u64::try_from(part.keys.len()).expect("fits u64");
        let nrows_u32 = u32::try_from(part.keys.len()).expect("fits u32");
        let g = make_granule(
            (0, nrows_u64),
            Some(StatScalar::I64(part.min_k)),
            Some(StatScalar::I64(part.max_k)),
            Some(nrows_u32),
            Some(0),
            true,
        );
        let evidence = PartSortEvidence {
            sort_columns: vec![PartSortColumn {
                field_id: 1,
                descending: false,
                nulls_first: false,
            }],
            prepared_index: Some(SharedPreparedFileIndex::from_uncharged(PreparedFileIndex {
                row_count: nrows_u64,
                granule_rows: nrows_u32,
                columns: vec![PreparedColumnStats {
                    col_id: 1,
                    file_stats: g.clone(),
                    granules: vec![g],
                }],
            })),
        };
        file.range = None;
        file.extensions.insert(evidence);
    }
    fsc.file_groups = vec![datafusion::datasource::physical_plan::FileGroup::new(
        all_files,
    )];

    let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(&inner_store),
        2,
    ));
    let routing_store = Arc::new(StartupThenBarrierStore {
        inner: Arc::clone(&inner_store),
        controlled: Arc::clone(&controlled),
        barrier_files_entered: Mutex::new(std::collections::HashSet::new()),
        startup_reads: AtomicUsize::new(0),
        tail_reads: AtomicUsize::new(0),
    });
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-startup/").expect("url"),
        Arc::clone(&routing_store) as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        exec_runtime,
    );

    let sort_exprs = LexOrdering::new(vec![
        PhysicalSortExpr::new(
            Arc::new(Column::new("key", 0)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
        PhysicalSortExpr::new(
            Arc::new(Column::new("secondary", 1)),
            SortOptions {
                descending: false,
                nulls_first: false,
            },
        ),
    ])
    .expect("lex ordering");

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let exec = Arc::new(
        VortexTopKScanExec::try_new(sort_exprs, 0, 3, fsc, vs, Arc::clone(&schema), None)
            .expect("top-k scan"),
    );
    let batches = collect(
        Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
        exec_ctx.task_ctx(),
    )
    .await
    .expect("collect top-k");
    let combined = concat_batches(&exec.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), 3);
    let out_ids = combined
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    assert_eq!(out_ids.values().as_ref(), &[101, 102, 125]);
    assert!(
        routing_store.startup_reads.load(AtomicOrdering::SeqCst) > 0,
        "startup granule part-0 must have been read first"
    );
    assert_eq!(
        routing_store.tail_reads.load(AtomicOrdering::SeqCst),
        0,
        "strictly worse tail parts part-3..part-7 must never be opened after startup bound"
    );
    assert!(
        controlled.peak_active() >= 2,
        "remaining surviving granules part-1 and part-2 must overlap concurrently at Barrier (peak={})",
        controlled.peak_active()
    );
    assert_eq!(controlled.current_active(), 0);
    assert_eq!(
        metric_count(exec.as_ref(), TOPK_GRANULES_CLAIMED_METRIC),
        Some(3),
        "only startup part-0 plus surviving part-1 and part-2 should be claimed"
    );
    assert_eq!(
        metric_count(exec.as_ref(), TOPK_GRANULES_PRUNED_METRIC),
        Some(5),
        "all 5 tail parts part-3..part-7 must be pruned before widening"
    );
    assert_eq!(exec_ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Proves that concurrent RowId-sorted Phase-2 winner gather across
/// multiple touched files preserves exact rank order + `OFFSET` when
/// winning rows are scrambled across files and non-monotonic row indices.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_k_scan_concurrent_rowid_sorted_phase2_gather_preserves_rank_and_offset() {
    use super::super::test_support::ControlledObjectStore;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Int64, false),
        Field::new("secondary", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
        Field::new("id", DataType::Int64, false),
    ]));

    // 4 files x 20 rows = 80 rows. Within each file, row order is scrambled
    // so winning `row_idx` values are non-monotonic in rank order and
    // interleaved across all 4 files.
    let mut all_rows: Vec<(i64, i64, String, i64)> = Vec::with_capacity(80);
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    for file_idx in 0..4_i64 {
        let mut ks = Vec::with_capacity(20);
        let mut secs = Vec::with_capacity(20);
        let mut payloads = Vec::with_capacity(20);
        let mut ids = Vec::with_capacity(20);
        for r in 0..20_i64 {
            // Non-monotonic key order inside each file, interleaving across files.
            let rev = 19 - r;
            let key = (rev * 7 + file_idx * 3) % 23;
            let sec = (r * 5 + file_idx) % 17;
            let id = file_idx * 1000 + r;
            let payload = format!("f{file_idx}_r{r}_k{key}_s{sec}");
            all_rows.push((key, sec, payload.clone(), id));
            ks.push(key);
            secs.push(sec);
            payloads.push(payload);
            ids.push(id);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ks)),
                Arc::new(Int64Array::from(secs)),
                Arc::new(StringArray::from(payloads)),
                Arc::new(Int64Array::from(ids)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_p2/part-{file_idx}.vortex"));
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    // Compute expected top rows for `ORDER BY key ASC, secondary DESC, id ASC OFFSET 3 LIMIT 12`.
    all_rows.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.3.cmp(&b.3))
    });
    let expected = &all_rows[3..15];

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-p2/topk_p2/")
            .expect("url");
    let table = Arc::new(
        datafusion::datasource::listing::ListingTable::try_new(
            datafusion::datasource::listing::ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let plan = plan_ctx
        .sql("SELECT key, secondary, payload, id FROM t ORDER BY key ASC, secondary DESC, id ASC LIMIT 12 OFFSET 3")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();

    let controlled = Arc::new(ControlledObjectStore::with_overlap_barrier(
        Arc::clone(&inner_store),
        2,
    ));
    let p2_only_store = Arc::new(Phase2OnlyControlledStore::new(
        Arc::clone(&inner_store),
        Arc::clone(&controlled),
        phase2_signal,
        2,
    ));
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2/").expect("url"),
        p2_only_store as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let batches = collect(Arc::clone(&fused), exec_ctx.task_ctx())
        .await
        .expect("collect");
    let combined = concat_batches(&fused.schema(), &batches).expect("concat");
    assert_eq!(combined.num_rows(), expected.len());
    let out_keys = combined
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("key");
    let out_secs = combined
        .column(1)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("secondary");
    let out_payloads = combined
        .column(2)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("payload");
    let out_ids = combined
        .column(3)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id");

    for (i, (ek, es, ep, eid)) in expected.iter().enumerate() {
        assert_eq!(out_keys.value(i), *ek, "rank {i} key mismatch");
        assert_eq!(out_secs.value(i), *es, "rank {i} secondary mismatch");
        assert_eq!(
            out_payloads.value(i),
            ep.as_str(),
            "rank {i} payload mismatch"
        );
        assert_eq!(out_ids.value(i), *eid, "rank {i} id mismatch");
    }
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(12),
        "only the 12 post-OFFSET winning payload rows may be gathered"
    );
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(12),
        "Selection::IncludeByIndex at the Vortex read boundary must select exactly the 12 post-OFFSET winning rows"
    );
    assert!(
        controlled.peak_active() >= 2,
        "multi-file Top-K scan + gather must execute concurrently"
    );
    assert_eq!(controlled.current_active(), 0);
    assert_eq!(exec_ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Proves that dropping an active [`VortexTopKScanExec`] stream while
/// concurrent Phase-1 or Phase-2 workers are overlapped at a real `Barrier`
/// and holding live `FusedReservation`s immediately cancels child worker
/// tokens via `CancelOnDropGuard` (WITHOUT cancelling any external parent
/// token), drains all workers, and settles the `MemoryPool` to 0 bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn top_k_scan_active_stream_drop_cancels_workers_and_settles_memory_to_zero() {
    use super::super::test_support::ControlledObjectStore;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Utf8, false),
    ]));
    let big_payload = "z".repeat(1024);
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for part_idx in 0..4_i64 {
        let times: Vec<i64> = (0..32_i64).map(|r| r * 4 + part_idx).collect();
        let pa: Vec<&str> = vec![big_payload.as_str(); 32];
        let pb: Vec<&str> = vec![big_payload.as_str(); 32];
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(times)),
                Arc::new(StringArray::from(pa)),
                Arc::new(StringArray::from(pb)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_drop/part-{part_idx}.vortex"));
        let mut writer =
            vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
                .await
                .expect("open writer");
        session
            .write_options()
            .write(&mut writer, arr.to_array_stream())
            .await
            .expect("write vortex");
        vortex::io::VortexWrite::shutdown(&mut writer)
            .await
            .expect("shutdown");
    }

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-drop/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session.clone()));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url =
        datafusion::datasource::listing::ListingTableUrl::parse("memory://topk-drop/topk_drop/")
            .expect("url");
    let table = Arc::new(
        datafusion::datasource::listing::ListingTable::try_new(
            datafusion::datasource::listing::ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");

    // Case 1: Active stream drop during Phase 1 (NO external parent cancellation).
    {
        let plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            find_top_k_exec(&fused).is_some(),
            "expected VortexTopKScanExec for Phase 1 active-stream-drop test"
        );

        let park_ready = Arc::new(tokio::sync::Notify::new());
        let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
        let controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&park_ready), park_rx),
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-drop/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(2),
            exec_runtime,
        );
        let task_ctx = exec_ctx.task_ctx();

        let notified = park_ready.notified();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
        let stream_task = tokio::spawn(async move {
            let mut stream = fused.execute(0, task_ctx).expect("execute");
            tokio::select! {
                biased;
                _ = drop_rx => {
                    drop(stream);
                }
                _ = stream.next() => {
                    panic!("Phase 1 stream must stay parked at barrier until dropped");
                }
            }
        });

        notified.await;
        assert!(
            controlled.peak_active() >= 2,
            "at least 2 Phase 1 workers must overlap at the barrier"
        );
        assert!(
            pool.reserved() > 0,
            "Phase 1 workers must hold live reservations before active stream drop"
        );

        let _ = drop_tx.send(());
        stream_task.await.expect("join Phase 1 stream drop task");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while (controlled.current_active() != 0 || pool.reserved() != 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            controlled.current_active(),
            0,
            "all Phase 1 worker I/O tasks must drain after active stream drop"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after Phase 1 active stream drop"
        );
    }

    // Case 2: Active stream drop during Phase 2 (NO external parent cancellation).
    {
        let plan = plan_ctx
            .sql("SELECT event_time, payload_a, payload_b FROM t ORDER BY event_time ASC LIMIT 8")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let p2_signal = find_top_k_exec(&fused)
            .expect("expected VortexTopKScanExec for Phase 2 active-stream-drop test")
            .phase2_started_signal();

        let p2_park_ready = Arc::new(tokio::sync::Notify::new());
        let (_p2_park_tx, p2_park_rx) = tokio::sync::watch::channel(false);
        let p2_controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner_store), 2)
                .with_park_gate(2, Arc::clone(&p2_park_ready), p2_park_rx),
        );
        let p2_store = Arc::new(Phase2OnlyControlledStore::new(
            Arc::clone(&inner_store),
            Arc::clone(&p2_controlled),
            p2_signal,
            2,
        ));
        let p2_pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&p2_pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &url::Url::parse("memory://topk-drop/").expect("url"),
            p2_store as Arc<dyn object_store::ObjectStore>,
        );
        let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
            datafusion::prelude::SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );
        let task_ctx = exec_ctx.task_ctx();

        let notified = p2_park_ready.notified();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
        let stream_task = tokio::spawn(async move {
            let mut stream = fused.execute(0, task_ctx).expect("execute");
            tokio::select! {
                biased;
                _ = drop_rx => {
                    drop(stream);
                }
                _ = stream.next() => {
                    panic!("Phase 2 stream must stay parked at barrier until dropped");
                }
            }
        });

        notified.await;
        assert!(
            p2_controlled.peak_active() >= 2,
            "at least 2 Phase 2 workers must overlap at the barrier"
        );
        assert!(
            p2_pool.reserved() > 0,
            "Phase 2 workers must hold live reservations before active stream drop"
        );

        let _ = drop_tx.send(());
        stream_task.await.expect("join Phase 2 stream drop task");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while (p2_controlled.current_active() != 0 || p2_pool.reserved() != 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            p2_controlled.current_active(),
            0,
            "all Phase 2 worker I/O tasks must drain after active stream drop"
        );
        assert_eq!(
            p2_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after Phase 2 active stream drop"
        );
    }
}
