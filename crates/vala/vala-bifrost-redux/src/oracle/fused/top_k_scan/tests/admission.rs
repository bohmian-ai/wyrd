/// Proves that Phase 2 pre-admits the projected payload byte estimate
/// BEFORE `FileOpener::open` / `stream.next()` materializes the projected
/// batch: a tight `GreedyMemoryPool` that completes Phase 1 cleanly MUST
/// return `ResourcesExhausted` from `VortexTopKScanExec[phase2_fetch]`
/// with ZERO Phase-2 object-store reads and ZERO materialized payload rows,
/// settling all reservations back to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_phase2_pre_materialization_oom_refuses_before_payload_read() {
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    /// Counting object-store wrapper that records every read issued after
    /// `phase2_started` flips to `true`.
    #[derive(Debug)]
    struct Phase2ReadCountingStore {
        /// Underlying in-memory store.
        inner: Arc<dyn object_store::ObjectStore>,
        /// Signal flipped to `true` upon entering Phase 2.
        phase2_started: Arc<AtomicBool>,
        /// Total `get_opts` / `get_ranges` calls observed during Phase 2.
        phase2_reads: Arc<AtomicUsize>,
    }

    impl std::fmt::Display for Phase2ReadCountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Phase2ReadCountingStore")
        }
    }

    #[async_trait::async_trait]
    impl object_store::ObjectStore for Phase2ReadCountingStore {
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
            if self.phase2_started.load(AtomicOrdering::Acquire) {
                self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &object_store::path::Path,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            if self.phase2_started.load(AtomicOrdering::Acquire) {
                self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
            }
            self.inner.get_ranges(location, ranges).await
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

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Utf8, false),
        Field::new("payload_c", DataType::Utf8, false),
        Field::new("payload_d", DataType::Utf8, false),
        Field::new("payload_e", DataType::Utf8, false),
        Field::new("payload_f", DataType::Utf8, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let times: Vec<i64> = (0..256_i64).collect();
    let vals: Vec<&str> = vec!["payload_text_value"; 256];
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(times)),
            Arc::new(StringArray::from(vals.clone())),
            Arc::new(StringArray::from(vals.clone())),
            Arc::new(StringArray::from(vals.clone())),
            Arc::new(StringArray::from(vals.clone())),
            Arc::new(StringArray::from(vals.clone())),
            Arc::new(StringArray::from(vals)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = object_store::path::Path::from("topk_p2_pre_oom/part-0.vortex");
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

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-pre-oom/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-p2-pre-oom/topk_p2_pre_oom/",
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

    // LIMIT 200 over 1 file:
    // - Phase 1 scans only `event_time` (Int64) + row_idx (~49 KiB peak
    //   including tile scratch + global heap, then releases both before Phase 2).
    // - Phase 2 projected payload estimate for 200 rows x (Int64 + 6 Utf8 cols)
    //   is `200*8 + 6*(201*4 + 200*64) = 83,224` bytes (~81.3 KiB).
    // - A 64 KiB pool completes Phase 1 and Phase 2 task setup, then refuses
    //   inside `fetch_phase2_file` BEFORE opening the file or materializing.
    let plan = plan_ctx
        .sql("SELECT event_time, payload_a, payload_b, payload_c, payload_d, payload_e, payload_f FROM t ORDER BY event_time ASC LIMIT 200")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();
    let phase2_reads = Arc::new(AtomicUsize::new(0));
    let counting_store = Arc::new(Phase2ReadCountingStore {
        inner: Arc::clone(&inner_store),
        phase2_started: Arc::clone(&phase2_signal),
        phase2_reads: Arc::clone(&phase2_reads),
    });

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 * 1024),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-pre-oom/").expect("url"),
        counting_store as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "Phase 1 must complete and enter Phase 2 before pre-materialization OOM refusal"
    );
    assert_eq!(
        phase2_reads.load(AtomicOrdering::SeqCst),
        0,
        "Phase 2 pre-materialization OOM must refuse BEFORE Vortex issues any Phase-2 payload read"
    );
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "no Phase-2 Selection::IncludeByIndex open may occur after pre-materialization OOM"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "zero Phase-2 payload rows may be materialized after pre-materialization OOM"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after Phase-2 pre-materialization OOM"
    );
}

/// Verifies that the non-ZoneWalk scheduling path in `VortexTopKScanExec`
/// pre-admits [`MorselScheduler`] via `try_new_reserved` and accounts for
/// `path_to_idx` SwissTable bucket overhead against
/// `VortexTopKScanExec[morsel_schedule]`, refusing BEFORE allocating
/// `MorselScheduler` or issuing any object-store reads and settling to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_non_zone_walk_scheduling_pre_admission_oom_settles_to_zero() {
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Utf8, false),
        Field::new("payload_c", DataType::Utf8, false),
        Field::new("payload_d", DataType::Utf8, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for idx in 0..4_i64 {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![idx * 10, idx * 10 + 1])),
                Arc::new(StringArray::from(vec!["a", "b"])),
                Arc::new(StringArray::from(vec!["c", "d"])),
                Arc::new(StringArray::from(vec!["e", "f"])),
                Arc::new(StringArray::from(vec!["g", "h"])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = object_store::path::Path::from(format!("topk_sched_oom/part-{idx}.vortex"));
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
        &url::Url::parse("memory://topk-sched-oom/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-sched-oom/topk_sched_oom/",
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

    let plan = plan_ctx
        .sql("SELECT event_time, payload_a, payload_b, payload_c, payload_d FROM t ORDER BY event_time ASC LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let cfg = topk_exec.file_scan_config();
    let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(cfg);
    // Set pool ceiling to exactly `raw_sched_bytes` so initial file
    // deduplication succeeds while `MorselScheduler::try_new_reserved` on
    // the non-ZoneWalk path refuses before opening any file.
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(raw_sched_bytes),
    );
    let controlled = Arc::new(
        crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&inner_store),
            0,
        ),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-sched-oom/").expect("url"),
        Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        exec_runtime,
    );

    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted on non-ZoneWalk scheduling pre-admission, got {res:?}"
    );
    assert_eq!(
        controlled.peak_active(),
        0,
        "non-ZoneWalk scheduling pre-admission OOM must refuse before opening any file"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after non-ZoneWalk scheduling pre-admission OOM"
    );
}

/// Proves that non-ZoneWalk morsel expansion pre-admits every materialized
/// `PartitionedFile` clone's owned heap bytes (long path + large partition
/// values) BEFORE `MorselScheduler::pop_pilot()` allocates it: under an
/// independently calculated pool ceiling large enough for initial file
/// setup AND `MorselScheduler::try_new_reserved` construction, expansion
/// across many byte-range pilot morsels refuses specifically at the
/// morsel-expansion boundary before opening any file and settles to 0.
///
/// # Panics
///
/// Panics if `MorselScheduler::try_new_reserved` fails to pass, if
/// expansion fails to return `ResourcesExhausted`, if `peak_reserved` does
/// not cross past scheduler construction into expansion, if any object
/// store read occurs, or if `pool.reserved()` does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_expanded_schedule_long_path_partition_values_oom_refuses_at_expansion_boundary()
{
    let file_schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Int64, false),
        Field::new("payload_b", DataType::Int64, false),
        Field::new("payload_c", DataType::Int64, false),
        Field::new("payload_d", DataType::Int64, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    let long_dir = "d".repeat(20 * 1024);
    let full_path = format!("topk_exp_bound/{long_dir}/part-0.vortex");
    let path_len = full_path.len();
    let part_val_len = 16 * 1024_usize;

    // Build a single physical file carrying a >20 KiB path, a 16 KiB
    // `partition_values` scalar, and a 64 MiB byte size so
    // `MorselScheduler` constructs 1 segment (1 shared file) while
    // `pop_pilot()` expands it into many pilot morsels, each cloning
    // >36 KiB of owned `PartitionedFile` heap bytes.
    let mut pf = PartitionedFile::new(full_path, 64 * 1024 * 1024_u64);
    pf.partition_values
        .push(datafusion::common::ScalarValue::Utf8(Some(
            "v".repeat(part_val_len),
        )));
    let expanded_source =
        vortex_datafusion::VortexSource::new(Arc::clone(&file_schema).into(), session);
    let expanded_cfg = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
        datafusion::execution::object_store::ObjectStoreUrl::parse("memory://topk-exp-bound/")
            .expect("object store url"),
        Arc::new(expanded_source.clone()),
    )
    .with_file_group(datafusion::datasource::physical_plan::FileGroup::new(vec![
        pf,
    ]))
    .build();
    let sort_exprs = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("event_time", 0)),
        SortOptions::new(false, false),
    )])
    .expect("lex ordering");
    let expanded_exec: Arc<dyn ExecutionPlan> = Arc::new(
        VortexTopKScanExec::try_new(
            sort_exprs,
            0,
            2,
            expanded_cfg.clone(),
            expanded_source,
            Arc::clone(&file_schema),
            None,
        )
        .expect("VortexTopKScanExec with expanded file metadata"),
    );

    // Independently calculate a pool ceiling from the known long path +
    // partition value footprint (without calling `estimate_raw_schedule_bytes`):
    // - `unique_files` + `raw_morsels` + `path_to_idx` + `MorselScheduler`
    //   (1 shared file + 4 live worker seed clones) need ~8 copies of
    //   `unit_file_bytes` (~284 KiB).
    // - `10 * unit_file_bytes` (~369 KiB) comfortably passes scheduler
    //   construction while refusing during multi-morsel `pop_pilot()`
    //   expansion (which clones >36 KiB per pilot morsel across 16 morsels).
    let unit_file_bytes = path_len + part_val_len;
    let pool_limit = unit_file_bytes * 10;

    let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(&expanded_cfg);
    let scheduler_bytes = MorselScheduler::estimated_bytes(&expanded_cfg, 4);
    let pre_expand_bytes = raw_sched_bytes + scheduler_bytes;
    assert!(
        pre_expand_bytes < pool_limit,
        "independent pool ceiling ({pool_limit}) must comfortably exceed raw_sched ({raw_sched_bytes}) + scheduler ({scheduler_bytes}) = {pre_expand_bytes}"
    );

    let peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_limit,
        )),
    ));
    let controlled = Arc::new(
        crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&inner_store),
            0,
        ),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&peak_pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-exp-bound/").expect("url"),
        Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(4),
        exec_runtime,
    );

    let res = collect(Arc::clone(&expanded_exec), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[morsel_schedule]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[morsel_schedule] at morsel-expansion boundary, got {res:?}"
    );
    // Tight-at-first-expansion sub-case: prove directly via
    // `count_thread_allocations` that `expand_split_morsels` performs ZERO
    // heap allocations beyond the reservation refusal baseline when
    // pre-admission refuses right at `pre_expand_bytes + 1` (so moving
    // `pop_pilot()` ahead of `sync_exact` fails immediately).
    let direct_pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pre_expand_bytes.saturating_add(1),
        ));
    let mut direct_res = FusedReservation::new("VortexTopKScanExec[morsel_schedule]", &direct_pool);
    direct_res
        .sync_exact(raw_sched_bytes)
        .expect("raw_sched_bytes must fit");
    let direct_scheduler = MorselScheduler::try_new_reserved(&expanded_cfg, 4, 0, &mut direct_res)
        .expect("scheduler construction must fit");
    let mut direct_path_to_idx = std::collections::HashMap::new();
    let mut direct_max_owned = 0_usize;
    for fg in &expanded_cfg.file_groups {
        for f in fg.files() {
            direct_path_to_idx.insert(f.object_meta.location.to_string(), 0_u32);
            direct_max_owned = direct_max_owned.max(partitioned_file_owned_bytes(f));
        }
    }
    let (expand_err, expand_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            expand_split_morsels(
                &direct_scheduler,
                &direct_path_to_idx,
                pre_expand_bytes,
                direct_max_owned,
                &mut direct_res,
            )
        });
    assert!(
        matches!(expand_err, Err(DataFusionError::ResourcesExhausted(_))),
        "expand_split_morsels must refuse at pre_expand_bytes + 1, got {:?}",
        expand_err.err()
    );
    let ((), baseline_refusal_allocs) =
        crate::oracle::fused::test_support::count_thread_allocations(|| {
            let _ = direct_res.sync_exact(pre_expand_bytes.saturating_add(direct_max_owned));
        });
    assert_eq!(
        expand_allocs, baseline_refusal_allocs,
        "refused expand_split_morsels must perform zero allocations beyond the reservation error baseline (got {expand_allocs} vs baseline {baseline_refusal_allocs})"
    );
    drop(direct_res);
    assert_eq!(direct_pool.reserved(), 0, "direct_pool must settle to 0");
    assert!(
        peak_pool.peak_reserved() > pre_expand_bytes,
        "peak_reserved ({}) must exceed pre_expand_bytes ({pre_expand_bytes}), proving scheduler construction PASSED and refusal occurred during morsel expansion",
        peak_pool.peak_reserved()
    );
    assert!(
        peak_pool.peak_reserved() <= pool_limit,
        "peak_reserved ({}) must not exceed pool ceiling ({pool_limit})",
        peak_pool.peak_reserved()
    );
    assert_eq!(
        controlled.peak_active(),
        0,
        "morsel-expansion OOM must refuse before opening any file"
    );
    assert_eq!(
        peak_pool.reserved(),
        0,
        "MemoryPool must settle to 0 after morsel-expansion OOM"
    );
}

/// Verifies that Phase-2 pre-admission bounds wide variable-length payloads
/// (8 KiB strings where a naive 64 B/value estimate would have fit) from
/// physical file size BEFORE `FileOpener::open` / `stream.next()` reads or
/// materializes payload data, returning `ResourcesExhausted` with
/// `phase2_reads == 0`, `topk_phase2_selected_rows == Some(0)`, and
/// `pool.reserved() == 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_phase2_wide_payload_oom_refuses_before_materialization() {
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;

    /// Counting object-store wrapper that records every read issued after
    /// `phase2_started` flips to `true`.
    #[derive(Debug)]
    struct WidePhase2CountingStore {
        inner: Arc<dyn object_store::ObjectStore>,
        phase2_started: Arc<AtomicBool>,
        phase2_reads: Arc<AtomicUsize>,
    }

    impl std::fmt::Display for WidePhase2CountingStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("WidePhase2CountingStore")
        }
    }

    #[async_trait::async_trait]
    impl object_store::ObjectStore for WidePhase2CountingStore {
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
            if self.phase2_started.load(AtomicOrdering::Acquire) {
                self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &object_store::path::Path,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            if self.phase2_started.load(AtomicOrdering::Acquire) {
                self.phase2_reads.fetch_add(1, AtomicOrdering::SeqCst);
            }
            self.inner.get_ranges(location, ranges).await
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

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("wide_a", DataType::Utf8, false),
        Field::new("pad_b", DataType::Int64, false),
        Field::new("pad_c", DataType::Int64, false),
        Field::new("pad_d", DataType::Int64, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    // Generate 64 rows of distinct incompressible 8 KiB ASCII strings so
    // physical file size is ~512 KiB (~8 KiB/row) while a naive 64 B/value
    // estimate for LIMIT 16 would only reserve ~2 KiB.
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut wide_vals = Vec::with_capacity(64);
    for _ in 0..64 {
        let mut s = String::with_capacity(8192);
        for _ in 0..8192 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let ch = b'!' + (state % 90) as u8;
            s.push(ch as char);
        }
        wide_vals.push(s);
    }
    let times: Vec<i64> = (0..64_i64).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(StringArray::from(wide_vals)),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = object_store::path::Path::from("topk_p2_wide_oom/part-0.vortex");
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

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-wide-oom/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-p2-wide-oom/topk_p2_wide_oom/",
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

    // LIMIT 16 over 64 rows of 8 KiB strings:
    // - Phase 1 scans only `event_time` (Int64) + row_idx (< 64 KiB peak).
    // - Actual 16-row Phase 2 payload is > 128 KiB (`16 * 8 KiB`), whereas
    //   a naive 64 B/value estimate would have reserved < 2 KiB and allowed
    //   `stream.next()` to materialize > 128 KiB past the pool ceiling.
    // - A 128 KiB pool completes Phase 1, then refuses BEFORE Phase-2 open.
    let plan = plan_ctx
        .sql("SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();
    let phase2_reads = Arc::new(AtomicUsize::new(0));
    let counting_store = Arc::new(WidePhase2CountingStore {
        inner: Arc::clone(&inner_store),
        phase2_started: Arc::clone(&phase2_signal),
        phase2_reads: Arc::clone(&phase2_reads),
    });

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(128 * 1024),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-wide-oom/").expect("url"),
        counting_store as Arc<dyn object_store::ObjectStore>,
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "Phase 1 must complete and enter Phase 2 before wide-payload OOM refusal"
    );
    assert_eq!(
        phase2_reads.load(AtomicOrdering::SeqCst),
        0,
        "wide-payload Phase-2 pre-admission OOM must refuse BEFORE any Phase-2 object-store read"
    );
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "no Phase-2 Selection::IncludeByIndex open may occur after wide-payload OOM"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "zero Phase-2 payload rows may be materialized after wide-payload OOM"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after wide-payload Phase-2 OOM"
    );
}

/// Proves that `VortexTopKScanExec` Phase 2 pre-admits a proven **decoded**
/// payload upper bound from the Vortex file footer's `UncompressedSizeInBytes`
/// metadata BEFORE `opener.open(file)` / `stream.next()` materializes the
/// batch — even when the physical compressed file on disk is tiny (64 rows
/// of 64 KiB repeated `'A'` strings compressing to a few KiB on disk while
/// expanding to 4 MiB decoded).
///
/// # Panics
///
/// Panics if the compressed file is not tiny, if Phase 2 fails to refuse
/// with `ResourcesExhausted` before `Selection::IncludeByIndex` payload
/// materialization, if `peak_reserved` exceeds the pool ceiling, or if
/// `pool.reserved()` does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_highly_compressible_wide_payload_oom_refuses_before_materialization() {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use object_store::ObjectStoreExt as _;
    use vortex::arrow::ArrowSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("wide_a", DataType::Utf8, false),
        Field::new("pad_b", DataType::Int64, false),
        Field::new("pad_c", DataType::Int64, false),
        Field::new("pad_d", DataType::Int64, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    // 64 rows of 64 KiB repeated 'A' strings: compresses to a few KiB on
    // disk (far smaller than the 128 KiB pool), while decoded payload is
    // 4 MiB total (1 MiB for LIMIT 16).
    let wide_vals: Vec<String> = (0..64).map(|_| "A".repeat(64 * 1024)).collect();
    let times: Vec<i64> = (0..64_i64).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(StringArray::from(wide_vals)),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = object_store::path::Path::from("topk_p2_compressible_oom/part-0.vortex");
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

    let meta = inner_store.head(&path).await.expect("head");
    let pool_limit = 128 * 1024_usize;
    assert!(
        meta.size < 96 * 1024,
        "highly compressible Vortex file must be far smaller than the 128 KiB pool (< 96 KiB vs 4 MiB decoded), got {} B",
        meta.size
    );

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-comp-oom/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-p2-comp-oom/topk_p2_compressible_oom/",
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

    let plan = plan_ctx
        .sql("SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();

    let peak_pool = Arc::new(crate::oracle::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_limit,
        )),
    ));
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&peak_pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-comp-oom/").expect("url"),
        Arc::clone(&inner_store),
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "Phase 1 must complete and enter Phase 2 before compressible wide-payload OOM refusal"
    );
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "no Phase-2 Selection::IncludeByIndex payload open may occur after decoded-bound OOM"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "zero Phase-2 payload rows may be materialized after decoded-bound OOM"
    );
    assert!(
        peak_pool.peak_reserved() <= pool_limit,
        "peak_reserved ({}) must not exceed budget ({pool_limit})",
        peak_pool.peak_reserved()
    );
    assert_eq!(
        peak_pool.reserved(),
        0,
        "MemoryPool must settle to 0 after compressible wide-payload Phase-2 OOM"
    );
}

/// Proves that `footer_varlen_uncompressed_bytes` and Phase-2 pre-admission
/// fail closed when footer `UncompressedSizeInBytes` stats are **partial**
/// (1 of 2 projected variable-length columns carries exact stats while the
/// second lacks them), refusing BEFORE Phase-2 materialization with
/// `topk_phase2_selected_rows == Some(0)` and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if partial footer stats are accepted, if Phase-2 fails to refuse
/// with `ResourcesExhausted` before opening payload rows, or if the pool
/// does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_partial_footer_stats_refuses_before_materialization() {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use object_store::ObjectStoreExt as _;
    use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::UncompressedSizeInBytes;
    use vortex::array::aggregate_fn::{AggregateFnVTableExt as _, EmptyOptions};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::dtype::FieldPath;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("wide_a", DataType::Utf8, false),
        Field::new("wide_b", DataType::Utf8, false),
        Field::new("pad_c", DataType::Int64, false),
        Field::new("pad_d", DataType::Int64, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    let times: Vec<i64> = (0..32_i64).collect();
    let vals_a: Vec<String> = (0..32).map(|_| "A".repeat(4096)).collect();
    let vals_b: Vec<String> = (0..32).map(|_| "B".repeat(32 * 1024)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(StringArray::from(vals_a)),
            Arc::new(StringArray::from(vals_b)),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = object_store::path::Path::from("topk_p2_partial_stats/part-0.vortex");
    let mut writer =
        vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
            .await
            .expect("open writer");
    // Record `UncompressedSizeInBytes` ONLY for `wide_a`, omitting `wide_b`.
    session
        .write_options()
        .with_file_statistics(vec![])
        .with_field_file_statistics(
            FieldPath::from_name("wide_a"),
            vec![UncompressedSizeInBytes.bind(EmptyOptions)],
        )
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex with partial stats");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");

    // Direct unit check on the written footer: `wide_a` alone is covered,
    // while `[wide_a, wide_b]` MUST return `None` (no partial subtotal).
    let meta = inner_store
        .head(&path)
        .await
        .expect("written file metadata");
    let footer = crate::oracle::vortex_scan::open_session_footer(
        &session,
        &inner_store,
        &PartitionedFile::from(meta),
    )
    .await
    .expect("open footer");
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned()]).is_some(),
        "covered column wide_a alone must report exact uncompressed bytes"
    );
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned(), "wide_b".to_owned()],)
            .is_none(),
        "partial footer stats (wide_b missing UncompressedSizeInBytes) must return None"
    );

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-partial/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-p2-partial/topk_p2_partial_stats/",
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

    let plan = plan_ctx
        .sql("SELECT event_time, wide_a, wide_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();

    // Even under a generous pool, partial stats must fail closed BEFORE
    // Phase-2 payload materialization.
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-partial/").expect("url"),
        Arc::clone(&inner_store),
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch] on partial footer stats, got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "Phase 1 must complete and enter Phase 2 before partial-stats refusal"
    );
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "no Phase-2 Selection::IncludeByIndex open may occur on partial footer stats"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "zero Phase-2 payload rows may be materialized on partial footer stats"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after partial-stats Phase-2 refusal"
    );
}

/// Proves that `footer_varlen_uncompressed_bytes` and Phase-2 pre-admission
/// fail closed when footer `UncompressedSizeInBytes` stats are **missing**
/// altogether (never substituting an `8x` compressed-file heuristic),
/// refusing BEFORE Phase-2 materialization with
/// `topk_phase2_selected_rows == Some(0)` and `pool.reserved() == 0`.
///
/// # Panics
///
/// Panics if missing footer stats are accepted, if Phase-2 fails to refuse
/// with `ResourcesExhausted` before opening payload rows, or if the pool
/// does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_missing_footer_stats_refuses_before_materialization() {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use object_store::ObjectStoreExt as _;
    use vortex::arrow::ArrowSessionExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("wide_a", DataType::Utf8, false),
        Field::new("pad_b", DataType::Int64, false),
        Field::new("pad_c", DataType::Int64, false),
        Field::new("pad_d", DataType::Int64, false),
    ]));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    let times: Vec<i64> = (0..32_i64).collect();
    let vals_a: Vec<String> = (0..32).map(|_| "A".repeat(32 * 1024)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(StringArray::from(vals_a)),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times.clone())),
            Arc::new(Int64Array::from(times)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = object_store::path::Path::from("topk_p2_missing_stats/part-0.vortex");
    let mut writer =
        vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner_store), &path)
            .await
            .expect("open writer");
    session
        .write_options()
        .with_file_statistics(vec![])
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex without stats");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");

    let meta = inner_store
        .head(&path)
        .await
        .expect("written file metadata");
    let footer = crate::oracle::vortex_scan::open_session_footer(
        &session,
        &inner_store,
        &PartitionedFile::from(meta),
    )
    .await
    .expect("open footer");
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned()]).is_none(),
        "missing footer UncompressedSizeInBytes stats must return None"
    );

    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-missing/").expect("url"),
        Arc::clone(&inner_store),
    );
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(vortex_datafusion::VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = datafusion::datasource::listing::ListingTableUrl::parse(
        "memory://topk-p2-missing/topk_p2_missing_stats/",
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

    let plan = plan_ctx
        .sql(
            "SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8",
        )
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let phase2_signal = topk_exec.phase2_started_signal();

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &url::Url::parse("memory://topk-p2-missing/").expect("url"),
        Arc::clone(&inner_store),
    );
    let exec_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch] on missing footer stats, got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "Phase 1 must complete and enter Phase 2 before missing-stats refusal"
    );
    let topk = find_top_k_exec(&fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "no Phase-2 Selection::IncludeByIndex open may occur on missing footer stats"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "zero Phase-2 payload rows may be materialized on missing footer stats"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after missing-stats Phase-2 refusal"
    );
}

/// Verifies that `footer_varlen_uncompressed_bytes` fails closed (`None`)
/// for nested `List<Struct<...>>` / `Struct { nested_variant, wide_utf8 }`
/// payloads when leaf `UncompressedSizeInBytes` statistics are absent or
/// `Precision::Inexact`, preventing partial nested bounds from authorizing
/// Phase-2 payload materialization.
#[tokio::test]
async fn topk_phase2_nested_struct_without_leaf_stats_refuses_before_materialization() {
    use arrow::array::StructArray;
    use arrow::datatypes::{Field, Fields};
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::dtype::FieldPath;
    use vortex::file::WriteOptionsSessionExt as _;

    let struct_fields = Fields::from(vec![
        Field::new("meta", DataType::Utf8, false),
        Field::new("wide_utf8", DataType::Utf8, false),
    ]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("nested", DataType::Struct(struct_fields.clone()), false),
    ]));
    let n = 16_usize;
    let meta = Arc::new(StringArray::from(vec!["m"; n])) as ArrayRef;
    let wide = Arc::new(StringArray::from(vec!["A".repeat(4096); n])) as ArrayRef;
    let struct_arr = StructArray::try_new(struct_fields, vec![meta, wide], None).expect("struct");
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from_iter_values(
                0..i64::try_from(n).expect("n"),
            )) as ArrayRef,
            Arc::new(struct_arr) as ArrayRef,
        ],
    )
    .expect("batch");

    let session = vortex::session::VortexSession::default();
    let vortex_arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("from_arrow");
    let uncompressed_stat = vortex::array::stats::Stat::UncompressedSizeInBytes
        .aggregate_fn()
        .expect("uncompressed_size aggregate_fn");
    let mut bytes = Vec::new();
    session
        .write_options()
        .with_file_statistics(vec![uncompressed_stat])
        .with_field_file_statistics(
            FieldPath::from_iter([
                vortex::dtype::Field::from("nested"),
                vortex::dtype::Field::from("wide_utf8"),
            ]),
            vec![],
        )
        .write(&mut bytes, vortex_arr.to_array_stream())
        .await
        .expect("write vortex");
    let vfile = session
        .open_options()
        .open_buffer(vortex::buffer::ByteBuffer::from(bytes))
        .expect("open vortex");
    assert!(
        vfile.footer().statistics().is_some(),
        "file must retain footer statistics on `event_time` and `nested.meta` so `footer.statistics()?` does not short-circuit before nested coverage validation"
    );
    let layout_fallback_bytes =
        crate::vortex::evidence::column_bytes(vfile.footer(), |n| n == "nested");
    assert!(
        layout_fallback_bytes > 0,
        "nested column must have positive partial `column_bytes` ({layout_fallback_bytes}) from `nested.meta` while `nested.wide_utf8` lacks stats"
    );
    let projected = vec!["nested".to_string()];
    assert_eq!(
        footer_varlen_uncompressed_bytes(vfile.footer(), &projected),
        None,
        "nested Struct<meta, wide_utf8> with partial leaf stats (`wide_utf8` missing) must fail closed (None)"
    );
}
