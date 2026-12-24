/// Counting [`object_store::ObjectStore`] wrapper that records every read
/// issued after `phase2_started` flips to `true`.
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

/// Returns the 5-column wide-payload schema shared across Phase-2 admission tests.
fn adm_wide_payload_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("wide_a", DataType::Utf8, false),
        Field::new("pad_b", DataType::Int64, false),
        Field::new("pad_c", DataType::Int64, false),
        Field::new("pad_d", DataType::Int64, false),
    ]))
}

/// Generates `rows` distinct incompressible ASCII strings of `width` bytes
/// using a deterministic xorshift64 sequence.
fn adm_incompressible_wide_strings(rows: usize, width: usize) -> Vec<String> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut wide_vals = Vec::with_capacity(rows);
    for _ in 0..rows {
        let mut s = String::with_capacity(width);
        for _ in 0..width {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let ch = b'!' + (state % 90) as u8;
            s.push(ch as char);
        }
        wide_vals.push(s);
    }
    wide_vals
}

/// Writes `batch` to `store` at `path` as a Vortex file with default file statistics.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion or writing to the in-memory object store fails.
async fn adm_write_vortex_batch(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    path: &str,
    batch: &RecordBatch,
) {
    use vortex::arrow::ArrowSessionExt as _;

    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = object_store::path::Path::from(path);
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &obj_path)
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

/// Writes `batch` to `store` at `path` with default file statistics disabled,
/// optionally recording `UncompressedSizeInBytes` only for `stat_field`.
///
/// # Panics
///
/// Panics if Arrow-to-Vortex conversion or writing to the in-memory object store fails.
async fn adm_write_vortex_batch_with_optional_stat(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    path: &str,
    batch: &RecordBatch,
    stat_field: Option<&'static str>,
) {
    use vortex::array::aggregate_fn::fns::uncompressed_size_in_bytes::UncompressedSizeInBytes;
    use vortex::array::aggregate_fn::{AggregateFnVTableExt as _, EmptyOptions};
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::dtype::FieldPath;

    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = object_store::path::Path::from(path);
    let mut writer = ObjectStoreWrite::new(Arc::clone(store), &obj_path)
        .await
        .expect("open writer");
    let write_opts = session.write_options().with_file_statistics(vec![]);
    let write_opts = if let Some(field) = stat_field {
        write_opts.with_field_file_statistics(
            FieldPath::from_name(field),
            vec![UncompressedSizeInBytes.bind(EmptyOptions)],
        )
    } else {
        write_opts
    };
    write_opts
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");
}

/// Opens the Vortex [`vortex::file::Footer`] for `path` in `store`.
///
/// # Panics
///
/// Panics if reading object metadata or opening the Vortex footer fails.
async fn adm_open_written_footer(
    session: &vortex::session::VortexSession,
    store: &Arc<dyn object_store::ObjectStore>,
    path: &str,
) -> vortex::file::Footer {
    use object_store::ObjectStoreExt as _;

    let meta = store
        .head(&object_store::path::Path::from(path))
        .await
        .expect("written file metadata");
    crate::vortex_scan::open_session_footer(session, store, &PartitionedFile::from(meta))
        .await
        .expect("open footer")
}

/// Builds a planning [`datafusion::prelude::SessionContext`] with Vortex table
/// `t` registered against `store` at `store_url` / `table_url`.
///
/// # Panics
///
/// Panics if runtime construction, URL parsing, or table registration fails.
fn adm_plan_ctx(
    session: vortex::session::VortexSession,
    store: Arc<dyn object_store::ObjectStore>,
    schema: SchemaRef,
    store_url: &str,
    table_url: &str,
    target_partitions: usize,
) -> datafusion::prelude::SessionContext {
    let plan_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .build_arc()
        .expect("plan runtime");
    plan_runtime.register_object_store(&url::Url::parse(store_url).expect("url"), store);
    let plan_ctx = datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
        plan_runtime,
    );
    let format = Arc::new(VortexFormat::new(session));
    let opts =
        datafusion::datasource::listing::ListingOptions::new(format).with_file_extension(".vortex");
    let parsed_table_url =
        datafusion::datasource::listing::ListingTableUrl::parse(table_url).expect("url");
    let table = Arc::new(
        datafusion::datasource::listing::ListingTable::try_new(
            datafusion::datasource::listing::ListingTableConfig::new(parsed_table_url)
                .with_listing_options(opts)
                .with_schema(schema),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    plan_ctx
}

/// Builds a 1-partition planning context for table `t`, plans `sql`, fuses it
/// into [`VortexTopKScanExec`], and returns `(fused_plan, phase2_started_signal)`.
///
/// # Panics
///
/// Panics if planning fails or the fused plan does not contain [`VortexTopKScanExec`].
async fn adm_plan_fused_phase2_signal(
    session: vortex::session::VortexSession,
    store: Arc<dyn object_store::ObjectStore>,
    schema: SchemaRef,
    store_url: &str,
    table_url: &str,
    sql: &str,
) -> (Arc<dyn ExecutionPlan>, Arc<AtomicBool>) {
    let plan_ctx = adm_plan_ctx(session, store, schema, store_url, table_url, 1);
    let plan = plan_ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let phase2_signal = find_top_k_exec(&fused)
        .expect("expected VortexTopKScanExec")
        .phase2_started_signal();
    (fused, phase2_signal)
}

/// Builds an execution [`datafusion::prelude::SessionContext`] bound to `pool`
/// and `store` at `store_url`.
///
/// # Panics
///
/// Panics if runtime construction or URL parsing fails.
fn adm_exec_ctx(
    store_url: &str,
    store: Arc<dyn object_store::ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> datafusion::prelude::SessionContext {
    let exec_runtime = datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
        .with_memory_pool(pool)
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(&url::Url::parse(store_url).expect("url"), store);
    datafusion::prelude::SessionContext::new_with_config_rt(
        datafusion::prelude::SessionConfig::new().with_target_partitions(target_partitions),
        exec_runtime,
    )
}

/// Asserts that Phase-2 pre-materialization refused with `ResourcesExhausted`
/// from `VortexTopKScanExec[phase2_fetch]` after entering Phase 2, with zero
/// selected or gathered payload rows and zero residual pool reservation.
///
/// # Panics
///
/// Panics if any refusal, signal, metric, or reservation invariant is violated.
fn assert_phase2_fetch_oom_before_materialization(
    res: Result<Vec<RecordBatch>, DataFusionError>,
    fused: &Arc<dyn ExecutionPlan>,
    phase2_signal: &AtomicBool,
    pool: &dyn MemoryPool,
    context: &str,
) {
    assert!(
        matches!(
            res,
            Err(DataFusionError::ResourcesExhausted(ref msg))
                if msg.contains("VortexTopKScanExec[phase2_fetch]")
        ),
        "{context}: expected ResourcesExhausted from VortexTopKScanExec[phase2_fetch], got {res:?}"
    );
    assert!(
        phase2_signal.load(AtomicOrdering::Acquire),
        "{context}: Phase 1 must complete and enter Phase 2 before refusal"
    );
    let topk = find_top_k_exec(fused).expect("top-k exec");
    assert_eq!(
        metric_count(topk, TOPK_PHASE2_SELECTED_ROWS_METRIC),
        Some(0),
        "{context}: no Phase-2 Selection::IncludeByIndex open may occur after refusal"
    );
    assert_eq!(
        metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC),
        Some(0),
        "{context}: zero Phase-2 payload rows may be materialized after refusal"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "{context}: MemoryPool must settle to 0 after Phase-2 refusal"
    );
}

/// Builds a single-file [`FileScanConfig`] and [`VortexTopKScanExec`] carrying a
/// long directory path (`long_dir_len` bytes) and a large partition scalar
/// (`part_val_len` bytes) over a synthetic 64 MiB file size, returning
/// `(config, plan, unit_file_bytes)`.
///
/// # Panics
///
/// Panics if URL, sort ordering, or `VortexTopKScanExec` construction fails.
fn adm_build_expanded_schedule_exec(
    session: vortex::session::VortexSession,
    long_dir_len: usize,
    part_val_len: usize,
) -> (FileScanConfig, Arc<dyn ExecutionPlan>, usize) {
    let file_schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Int64, false),
        Field::new("payload_b", DataType::Int64, false),
        Field::new("payload_c", DataType::Int64, false),
        Field::new("payload_d", DataType::Int64, false),
    ]));
    let long_dir = "d".repeat(long_dir_len);
    let full_path = format!("topk_exp_bound/{long_dir}/part-0.vortex");
    let unit_file_bytes = full_path.len() + part_val_len;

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
    (expanded_cfg, expanded_exec, unit_file_bytes)
}

/// Proves via `count_thread_allocations` that `expand_split_morsels` performs
/// zero heap allocations beyond the reservation refusal baseline when
/// pre-admission refuses right at `pre_expand_bytes + 1`.
///
/// # Panics
///
/// Panics if scheduler construction fails, if `expand_split_morsels` does not
/// return `ResourcesExhausted`, if extra allocations occur, or if the pool does
/// not settle to zero.
fn assert_expand_split_morsels_refuses_zero_alloc(
    expanded_cfg: &FileScanConfig,
    raw_sched_bytes: usize,
    pre_expand_bytes: usize,
) {
    let direct_pool: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pre_expand_bytes.saturating_add(1),
        ));
    let mut direct_res = FusedReservation::new("VortexTopKScanExec[morsel_schedule]", &direct_pool);
    direct_res
        .sync_exact(raw_sched_bytes)
        .expect("raw_sched_bytes must fit");
    let direct_scheduler = MorselScheduler::try_new_reserved(expanded_cfg, 4, 0, &mut direct_res)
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
        crate::fused::test_support::count_thread_allocations(|| {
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
        crate::fused::test_support::count_thread_allocations(|| {
            let _ = direct_res.sync_exact(pre_expand_bytes.saturating_add(direct_max_owned));
        });
    assert_eq!(
        expand_allocs, baseline_refusal_allocs,
        "refused expand_split_morsels must perform zero allocations beyond the reservation error baseline (got {expand_allocs} vs baseline {baseline_refusal_allocs})"
    );
    drop(direct_res);
    assert_eq!(direct_pool.reserved(), 0, "direct_pool must settle to 0");
}

/// Proves that Phase 2 pre-admits the projected payload byte estimate
/// BEFORE `FileOpener::open` / `stream.next()` materializes the projected
/// batch: a tight `GreedyMemoryPool` that completes Phase 1 cleanly MUST
/// return `ResourcesExhausted` from `VortexTopKScanExec[phase2_fetch]`
/// with ZERO Phase-2 object-store reads and ZERO materialized payload rows,
/// settling all reservations back to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_phase2_pre_materialization_oom_refuses_before_payload_read() {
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
    let long_val = "payload_text_value".repeat(22);
    let vals: Vec<&str> = vec![long_val.as_str(); 256];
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
    adm_write_vortex_batch(
        &session,
        &inner_store,
        "topk_p2_pre_oom/part-0.vortex",
        &batch,
    )
    .await;

    // LIMIT 200 over 1 file:
    // - Phase 1 scans only `event_time` (Int64) + row_idx (~49 KiB peak) and
    //   retains the opened VortexFile handle within an 80 KiB pool.
    // - Each projected Utf8 column has exact uncompressed size ~101 KiB
    //   (> 80 KiB pool), so Phase-2 per-column pre-admission refuses BEFORE
    //   any Phase-2 object-store read or row materialization.
    let (fused, phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-pre-oom/",
        "memory://topk-p2-pre-oom/topk_p2_pre_oom/",
        "SELECT event_time, payload_a, payload_b, payload_c, payload_d, payload_e, payload_f FROM t ORDER BY event_time ASC LIMIT 200",
    )
    .await;
    let phase2_reads = Arc::new(AtomicUsize::new(0));
    let counting_store = Arc::new(Phase2ReadCountingStore {
        inner: inner_store,
        phase2_started: Arc::clone(&phase2_signal),
        phase2_reads: Arc::clone(&phase2_reads),
    });

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(80 * 1024),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-pre-oom/",
        counting_store as Arc<dyn object_store::ObjectStore>,
        Arc::clone(&pool),
        1,
    );

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert_phase2_fetch_oom_before_materialization(
        res,
        &fused,
        phase2_signal.as_ref(),
        pool.as_ref(),
        "phase2 pre-materialization OOM",
    );
    assert_eq!(
        phase2_reads.load(AtomicOrdering::SeqCst),
        0,
        "Phase 2 pre-materialization OOM must refuse BEFORE Vortex issues any Phase-2 payload read"
    );
}

/// Verifies that the non-ZoneWalk scheduling path in `VortexTopKScanExec`
/// pre-admits [`MorselScheduler`] via `try_new_reserved` and accounts for
/// `path_to_idx` SwissTable bucket overhead against
/// `VortexTopKScanExec[morsel_schedule]`, refusing BEFORE allocating
/// `MorselScheduler` or issuing any object-store reads and settling to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_k_scan_non_zone_walk_scheduling_pre_admission_oom_settles_to_zero() {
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
        let path = format!("topk_sched_oom/part-{idx}.vortex");
        adm_write_vortex_batch(&session, &inner_store, &path, &batch).await;
    }

    let plan_ctx = adm_plan_ctx(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-sched-oom/",
        "memory://topk-sched-oom/topk_sched_oom/",
        4,
    );
    let plan = plan_ctx
        .sql("SELECT event_time, payload_a, payload_b, payload_c, payload_d FROM t ORDER BY event_time ASC LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let topk_exec = find_top_k_exec(&fused).expect("expected VortexTopKScanExec");
    let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(topk_exec.file_scan_config());
    // Set pool ceiling to exactly `raw_sched_bytes` so initial file
    // deduplication succeeds while `MorselScheduler::try_new_reserved` on
    // the non-ZoneWalk path refuses before opening any file.
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(raw_sched_bytes),
    );
    let controlled = Arc::new(
        crate::fused::test_support::ControlledObjectStore::with_overlap_barrier(
            inner_store,
            0,
        ),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-sched-oom/",
        Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        Arc::clone(&pool),
        4,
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
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (expanded_cfg, expanded_exec, unit_file_bytes) =
        adm_build_expanded_schedule_exec(session, 20 * 1024, 16 * 1024);

    // Independently calculate a pool ceiling from the known long path +
    // partition value footprint (without calling `estimate_raw_schedule_bytes`):
    // - `unique_files` + `raw_morsels` + `path_to_idx` + `MorselScheduler`
    //   (1 shared file + 4 live worker seed clones) need ~8 copies of
    //   `unit_file_bytes` (~284 KiB).
    // - `10 * unit_file_bytes` (~369 KiB) comfortably passes scheduler
    //   construction while refusing during multi-morsel `pop_pilot()`
    //   expansion (which clones >36 KiB per pilot morsel across 16 morsels).
    let pool_limit = unit_file_bytes * 10;
    let (_, raw_sched_bytes) = estimate_raw_schedule_bytes(&expanded_cfg);
    let scheduler_bytes = MorselScheduler::estimated_bytes(&expanded_cfg, 4);
    let pre_expand_bytes = raw_sched_bytes + scheduler_bytes;
    assert!(
        pre_expand_bytes < pool_limit,
        "independent pool ceiling ({pool_limit}) must comfortably exceed raw_sched ({raw_sched_bytes}) + scheduler ({scheduler_bytes}) = {pre_expand_bytes}"
    );

    let peak_pool = Arc::new(crate::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_limit,
        )),
    ));
    let controlled = Arc::new(
        crate::fused::test_support::ControlledObjectStore::with_overlap_barrier(
            inner_store,
            0,
        ),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-exp-bound/",
        Arc::clone(&controlled) as Arc<dyn object_store::ObjectStore>,
        Arc::clone(&peak_pool) as Arc<dyn MemoryPool>,
        4,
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
    assert_expand_split_morsels_refuses_zero_alloc(
        &expanded_cfg,
        raw_sched_bytes,
        pre_expand_bytes,
    );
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
    let schema = adm_wide_payload_schema();
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    // Generate 64 rows of distinct incompressible 8 KiB ASCII strings so
    // physical file size is ~512 KiB (~8 KiB/row) while a naive 64 B/value
    // estimate for LIMIT 16 would only reserve ~2 KiB.
    let wide_vals = adm_incompressible_wide_strings(64, 8192);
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
    adm_write_vortex_batch(
        &session,
        &inner_store,
        "topk_p2_wide_oom/part-0.vortex",
        &batch,
    )
    .await;

    // LIMIT 16 over 64 rows of 8 KiB strings:
    // - Phase 1 scans only `event_time` (Int64) + row_idx (< 64 KiB peak).
    // - Actual 16-row Phase 2 payload is > 128 KiB (`16 * 8 KiB`), whereas
    //   a naive 64 B/value estimate would have reserved < 2 KiB and allowed
    //   `stream.next()` to materialize > 128 KiB past the pool ceiling.
    // - A 128 KiB pool completes Phase 1, then refuses BEFORE Phase-2 open.
    let (fused, phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-wide-oom/",
        "memory://topk-p2-wide-oom/topk_p2_wide_oom/",
        "SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16",
    )
    .await;
    let phase2_reads = Arc::new(AtomicUsize::new(0));
    let counting_store = Arc::new(Phase2ReadCountingStore {
        inner: inner_store,
        phase2_started: Arc::clone(&phase2_signal),
        phase2_reads: Arc::clone(&phase2_reads),
    });

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(128 * 1024),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-wide-oom/",
        counting_store as Arc<dyn object_store::ObjectStore>,
        Arc::clone(&pool),
        1,
    );

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert_phase2_fetch_oom_before_materialization(
        res,
        &fused,
        phase2_signal.as_ref(),
        pool.as_ref(),
        "wide-payload Phase-2 OOM",
    );
    assert_eq!(
        phase2_reads.load(AtomicOrdering::SeqCst),
        0,
        "wide-payload Phase-2 pre-admission OOM must refuse BEFORE any Phase-2 object-store read"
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
    use object_store::ObjectStoreExt as _;

    let schema = adm_wide_payload_schema();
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
    let path_str = "topk_p2_compressible_oom/part-0.vortex";
    adm_write_vortex_batch(&session, &inner_store, path_str, &batch).await;

    let meta = inner_store
        .head(&object_store::path::Path::from(path_str))
        .await
        .expect("head");
    let pool_limit = 128 * 1024_usize;
    assert!(
        meta.size < 96 * 1024,
        "highly compressible Vortex file must be far smaller than the 128 KiB pool (< 96 KiB vs 4 MiB decoded), got {} B",
        meta.size
    );

    let (fused, phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-comp-oom/",
        "memory://topk-p2-comp-oom/topk_p2_compressible_oom/",
        "SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 16",
    )
    .await;

    let peak_pool = Arc::new(crate::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_limit,
        )),
    ));
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-comp-oom/",
        inner_store,
        Arc::clone(&peak_pool) as Arc<dyn MemoryPool>,
        1,
    );

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert_phase2_fetch_oom_before_materialization(
        res,
        &fused,
        phase2_signal.as_ref(),
        peak_pool.as_ref(),
        "compressible wide-payload Phase-2 OOM",
    );
    assert!(
        peak_pool.peak_reserved() <= pool_limit,
        "peak_reserved ({}) must not exceed budget ({pool_limit})",
        peak_pool.peak_reserved()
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
    let path_str = "topk_p2_partial_stats/part-0.vortex";
    // Record `UncompressedSizeInBytes` ONLY for `wide_a`, omitting `wide_b`.
    adm_write_vortex_batch_with_optional_stat(
        &session,
        &inner_store,
        path_str,
        &batch,
        Some("wide_a"),
    )
    .await;

    // Direct unit check on the written footer: `wide_a` alone is covered,
    // while `[wide_a, wide_b]` MUST return `None` (no partial subtotal).
    let footer = adm_open_written_footer(&session, &inner_store, path_str).await;
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned()]).is_some(),
        "covered column wide_a alone must report exact uncompressed bytes"
    );
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned(), "wide_b".to_owned()])
            .is_none(),
        "partial footer stats (wide_b missing UncompressedSizeInBytes) must return None"
    );

    let (fused, phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-partial/",
        "memory://topk-p2-partial/topk_p2_partial_stats/",
        "SELECT event_time, wide_a, wide_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8",
    )
    .await;

    // Even under a generous pool, partial stats must fail closed BEFORE
    // Phase-2 payload materialization.
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-partial/",
        inner_store,
        Arc::clone(&pool),
        1,
    );

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert_phase2_fetch_oom_before_materialization(
        res,
        &fused,
        phase2_signal.as_ref(),
        pool.as_ref(),
        "partial footer stats Phase-2 refusal",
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
    let schema = adm_wide_payload_schema();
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
    let path_str = "topk_p2_missing_stats/part-0.vortex";
    adm_write_vortex_batch_with_optional_stat(&session, &inner_store, path_str, &batch, None).await;

    let footer = adm_open_written_footer(&session, &inner_store, path_str).await;
    assert!(
        footer_varlen_uncompressed_bytes(&footer, &["wide_a".to_owned()]).is_none(),
        "missing footer UncompressedSizeInBytes stats must return None"
    );

    let (fused, phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-missing/",
        "memory://topk-p2-missing/topk_p2_missing_stats/",
        "SELECT event_time, wide_a, pad_b, pad_c, pad_d FROM t ORDER BY event_time ASC LIMIT 8",
    )
    .await;

    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-missing/",
        inner_store,
        Arc::clone(&pool),
        1,
    );

    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let res = collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert_phase2_fetch_oom_before_materialization(
        res,
        &fused,
        phase2_signal.as_ref(),
        pool.as_ref(),
        "missing footer stats Phase-2 refusal",
    );
}

/// A Bifrost-written top-level Variant column, which file statistics never
/// size, is bounded by the exact total its `wyrd.variant.v1` layout records,
/// alone and beside a `Utf8` column sized by its leaf statistic, so Phase-2
/// admits a Top-K over a Variant payload instead of refusing it.
///
/// # Panics
///
/// Panics when the Variant column is left unbounded or bounded by anything
/// other than its recorded layout total.
#[test]
fn topk_phase2_variant_column_is_bounded_by_its_layout_total() {
    use wyrd_types::variant::variant_field;

    let documents = (0..64)
        .map(|row| format!(r#"{{"revision":{row},"state":"{}"}}"#, "s".repeat(256)))
        .collect::<Vec<_>>();
    let documents = documents
        .iter()
        .map(|doc| Some(doc.as_str()))
        .collect::<Vec<_>>();
    let value = crate::test_fixtures::variant_of(&documents, None);
    let reason = Arc::new(StringArray::from(vec!["accepted"; documents.len()])) as ArrayRef;
    let schema = Arc::new(Schema::new(vec![
        Field::new("reason", DataType::Utf8, false),
        Field::new("value", value.data_type().clone(), true)
            .with_metadata(variant_field("value", true).metadata().clone()),
    ]));
    let batch = RecordBatch::try_new(schema, vec![reason, value]).expect("batch");
    let file = crate::vortex::tests::open(crate::vortex::tests::write_sealed(
        &batch,
        &[],
        *crate::test_fixtures::FIXTURE_TENANT,
    ));
    let footer = file.footer();

    let variant_total =
        crate::vortex::evidence::variant_column_bytes(footer, "value").expect("Variant total");
    assert!(variant_total > 0, "the Variant layout records its bytes");
    assert_eq!(
        crate::vortex::evidence::variant_column_bytes(footer, "reason"),
        None,
        "a Utf8 column is not a Variant"
    );
    let reason_bytes =
        footer_varlen_uncompressed_bytes(footer, &["reason".to_owned()]).expect("Utf8 bound");
    assert_eq!(
        footer_varlen_uncompressed_bytes(footer, &["value".to_owned()]),
        Some(usize::try_from(variant_total).expect("fits")),
        "a Variant column is bounded by its exact layout total"
    );
    assert_eq!(
        footer_varlen_uncompressed_bytes(footer, &["reason".to_owned(), "value".to_owned()]),
        Some(reason_bytes + usize::try_from(variant_total).expect("fits")),
        "Utf8 and Variant bounds add"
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

/// Writes a single-granule (`4096` rows) persisted Vortex file chunked into
/// `32` `128`-row blocks so one touched granule range (`0..4096`) yields many
/// chunks (`chunk_count >> range_count`), returning the store, metadata,
/// opened file handle, and schema.
async fn adm_write_multi_chunk_single_granule_file(
    session: &vortex::session::VortexSession,
    path_str: &str,
) -> (
    Arc<dyn object_store::ObjectStore>,
    object_store::ObjectMeta,
    Arc<vortex::file::VortexFile>,
    SchemaRef,
) {
    use std::num::NonZeroUsize;

    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjPath;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
    use vortex::layout::layouts::struct_::writer::StructStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    const ROWS: usize = 4_096;
    const BLOCK_ROWS: usize = 128;

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let ids: Vec<i64> = (0..i64::try_from(ROWS).expect("rows")).collect();
    let labels: Vec<String> = (0..ROWS).map(|i| format!("row-{i:04}")).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .expect("multi-chunk batch");

    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let chunked_flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        chunked_flat,
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: NonZeroUsize::new(BLOCK_ROWS).expect("nonzero"),
            ..ZonedLayoutOptions::default()
        },
    ));
    let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
        zoned,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: BLOCK_ROWS,
            block_size_target: None,
            canonicalize: false,
        },
    ));
    let strategy: Arc<dyn LayoutStrategy> = Arc::new(StructStrategy::new(
        Arc::clone(&flat),
        Arc::new(ChunkedLayoutStrategy::new(repartition)),
    ));

    let store: Arc<dyn object_store::ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = ObjPath::from(path_str);
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &obj_path)
        .await
        .expect("writer");
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut writer, arr.to_array_stream())
        .await
        .expect("write multi-chunk vortex");
    vortex::io::VortexWrite::shutdown(&mut writer)
        .await
        .expect("shutdown");
    let meta = store.head(&obj_path).await.expect("head");
    let pf = datafusion::datasource::listing::PartitionedFile::from(meta.clone());
    let opened = Arc::new(
        crate::vortex_scan::open_session_vortex_file(session, &store, &pf)
            .await
            .expect("open multi-chunk file"),
    );
    (store, meta, opened, schema)
}

/// Counts non-empty Vortex chunks yielded when scanning `row_range` from `opened`.
async fn adm_count_non_empty_range_chunks(
    opened: &vortex::file::VortexFile,
    row_range: std::ops::Range<u64>,
) -> usize {
    use futures_util::StreamExt as _;

    let mut raw_stream = opened
        .scan()
        .expect("scan")
        .with_row_range(row_range)
        .with_ordered(true)
        .into_array_stream()
        .expect("stream");
    let mut chunk_count = 0_usize;
    while let Some(item) = raw_stream.next().await {
        if !item.expect("chunk").is_empty() {
            chunk_count += 1;
        }
    }
    chunk_count
}

/// Asserts that a Phase-2 positional gather with `tight_limit` refuses with
/// [`DataFusionError::ResourcesExhausted`] and settles its pool to `0`.
async fn adm_assert_tight_positional_gather_refusal(
    store: Arc<dyn object_store::ObjectStore>,
    session: vortex::session::VortexSession,
    pf: datafusion::datasource::listing::PartitionedFile,
    opened: Arc<vortex::file::VortexFile>,
    schema: SchemaRef,
    positions: &[u64],
    tight_limit: usize,
) {
    let tight_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(tight_limit),
    );
    let mut tight_harness =
        super::Phase2PositionalGatherHarness::new(store, session, pf, opened, schema, &tight_pool);
    let err = tight_harness
        .fetch_positions(positions, 0)
        .await
        .expect_err("tight pool below multi-chunk peak must refuse");
    assert!(
        matches!(err, DataFusionError::ResourcesExhausted(_)),
        "expected ResourcesExhausted, got {err:?}"
    );
    drop(tight_harness);
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must settle strictly to 0 on multi-chunk admission refusal"
    );
}

/// Proves that Phase-2 positional gathering dynamically pre-admits per-part
/// `Vec<RawPositionalPart>`, `Vec<GatherPartColumn>`, and
/// [`crate::vortex_scan::CrossPartPositionalGatherer`] resolution
/// scratch when a single granule range (`range_count == 1`) yields many Vortex
/// chunks (`chunk_count >= 16`), refuses cleanly under a tight pool below the
/// multi-chunk peak, and settles the pool strictly to `0` on both paths.
///
/// # Panics
///
/// Panics if the fixture fails to yield multiple chunks per range, if gathered
/// rows diverge, if dynamic peak accounting fails, or if pool bytes leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_positional_gather_multi_chunk_per_range_admission_and_settlement() {
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let (store, meta, opened, schema) =
        adm_write_multi_chunk_single_granule_file(&session, "topk_p2_multi_chunk/part-0.vortex")
            .await;

    let chunk_count = adm_count_non_empty_range_chunks(&opened, 0..4_096).await;
    assert!(
        chunk_count >= 16,
        "single granule range 0..4096 must yield many chunks (got {chunk_count})"
    );

    let positions: Vec<u64> = (0..16_u64).map(|i| i * 256 + 17).collect();
    let pf = datafusion::datasource::listing::PartitionedFile::from(meta);
    let ample_pool = Arc::new(crate::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            32 * 1024 * 1024,
        )),
    ));
    let ample_dyn: Arc<dyn MemoryPool> = Arc::clone(&ample_pool) as Arc<dyn MemoryPool>;
    let mut harness = super::Phase2PositionalGatherHarness::new(
        Arc::clone(&store),
        session.clone(),
        pf.clone(),
        Arc::clone(&opened),
        Arc::clone(&schema),
        &ample_dyn,
    );
    let (batch, batch_bytes) = harness
        .fetch_positions(&positions, 0)
        .await
        .expect("multi-chunk single-range positional gather");
    assert_eq!(batch.num_rows(), positions.len());
    let out_ids = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("id col");
    let out_labels = batch
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("label col");
    for (idx, &pos) in positions.iter().enumerate() {
        assert_eq!(out_ids.value(idx), i64::try_from(pos).expect("pos"));
        assert_eq!(out_labels.value(idx), format!("row-{pos:04}"));
    }
    let observed_peak = ample_pool.peak_reserved();
    let multi_chunk_scratch =
        super::compute_positional_scratch_bytes(&schema, 1, chunk_count, 4_096, positions.len())
            .expect("checked multi-chunk scratch");
    let one_range_scratch =
        super::compute_positional_scratch_bytes(&schema, 1, 1, 4_096, positions.len())
            .expect("checked 1-range scratch");
    assert!(
        multi_chunk_scratch > one_range_scratch,
        "multi-chunk scratch ({multi_chunk_scratch}) must exceed 1-range scratch ({one_range_scratch})"
    );
    assert!(
        observed_peak >= batch_bytes.saturating_add(multi_chunk_scratch),
        "observed peak ({observed_peak}) must cover multi-chunk parts + scratch admission"
    );
    drop(batch);
    drop(harness);
    assert_eq!(
        ample_pool.reserved(),
        0,
        "ample pool must settle strictly to 0 after multi-chunk gather"
    );

    adm_assert_tight_positional_gather_refusal(
        store,
        session,
        pf,
        opened,
        schema,
        &positions,
        observed_peak.saturating_sub(1),
    )
    .await;
}

/// Verifies that `build_phase2_projection_source` declines Top-K fusion when
/// `DataSourceExec` exposes a non-physical pushed expression column (such as
/// `to_char(window_start, '%H:%M') AS opened`) that does not exist in
/// `file_schema`, preventing Phase-2 footer bound lookup from refusing the
/// query with `ResourcesExhausted`.
///
/// # Panics
///
/// Panics if `build_phase2_projection_source` accepts a non-physical column
/// name or rejects a valid physical column projection.
#[test]
fn topk_declines_non_physical_pushed_scan_output_columns() {
    use datafusion::datasource::physical_plan::{FileScanConfigBuilder, FileSource as _};
    use datafusion::datasource::table_schema::TableSchema;
    use datafusion::execution::object_store::ObjectStoreUrl;
    use datafusion::physical_expr::expressions::{Column, Literal};
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
    use datafusion::scalar::ScalarValue;
    use vortex::VortexSessionDefault as _;

    let file_schema = Arc::new(Schema::new(vec![
        Field::new("window_start", DataType::Int64, false),
        Field::new("verdict", DataType::Utf8, false),
    ]));
    let pushed_scan_schema = Arc::new(Schema::new(vec![
        Field::new("opened", DataType::Utf8, false),
        Field::new("verdict", DataType::Utf8, false),
        Field::new("window_start", DataType::Int64, false),
    ]));
    let session = VortexSession::default();
    let table_schema = TableSchema::from(file_schema.clone());
    let vortex_source = VortexSource::new(table_schema, session);
    let file_scan_config = FileScanConfigBuilder::new(
        ObjectStoreUrl::parse("memory://test").expect("url"),
        Arc::new(vortex_source.clone()),
    )
    .build();

    assert!(
        super::build_phase2_projection_source(
            vortex_source.clone(),
            &file_scan_config,
            &pushed_scan_schema,
            &[0, 1],
            false,
        )
        .is_none(),
        "pushed non-physical expression column `opened` must decline Top-K fusion"
    );
    let (_, _, _, varlen_names) = super::build_phase2_projection_source(
        vortex_source.clone(),
        &file_scan_config,
        &file_schema,
        &[0, 1],
        false,
    )
    .expect("physical columns must still be accepted");
    assert_eq!(varlen_names.as_ref(), &["verdict".to_owned()]);

    // Even when a pushed non-column expression is aliased to an existing
    // physical column name (`verdict`), Top-K fusion must still decline.
    let aliased_expr_proj = ProjectionExprs::from(vec![
        ProjectionExpr::new(Arc::new(Column::new("window_start", 0)), "window_start"),
        ProjectionExpr::new(
            Arc::new(Literal::new(ScalarValue::Utf8(Some("computed".to_owned())))),
            "verdict",
        ),
    ]);
    let aliased_source = vortex_source
        .try_pushdown_projection(&aliased_expr_proj)
        .expect("pushdown")
        .expect("vortex source accepts projection");
    let aliased_vortex_source = aliased_source
        .downcast_ref::<VortexSource>()
        .expect("VortexSource")
        .clone();
    assert!(
        super::build_phase2_projection_source(
            aliased_vortex_source,
            &file_scan_config,
            &file_schema,
            &[0, 1],
            false,
        )
        .is_none(),
        "pushed non-column expression aliased to physical column `verdict` must decline Top-K fusion"
    );
}

/// Verifies that Phase-2 positional gather succeeds on a wide, highly
/// compressible file whose summed projected variable-length columns exceed
/// the query memory pool (`8 MiB > 3 MiB`) while each independently
/// materializable column and the 10-row gathered working set fit within the
/// pool, returning exact ordered output and settling reservations to `0`.
///
/// # Panics
///
/// Panics if the summed uncompressed column bounds do not exceed the pool, if
/// the query fails, if output rows are wrong, if peak reservation exceeds the
/// pool ceiling, or if `pool.reserved()` does not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topk_phase2_wide_compressible_file_succeeds_per_column_under_summed_ceiling() {
    use object_store::ObjectStoreExt as _;

    let col_names: Vec<String> = (0..16).map(|i| format!("wide_{i}")).collect();
    let mut fields = vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("event_date", DataType::Date32, true),
        Field::new(
            "ingested_at",
            DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
    ];
    for name in &col_names {
        fields.push(Field::new(name, DataType::Utf8, false));
    }
    let schema = Arc::new(Schema::new(fields));
    let inner_store: Arc<dyn object_store::ObjectStore> =
        Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());

    // 64 rows x 16 Utf8 columns of 8 KiB highly compressible strings + Date32
    // and Timestamp(UTC): ~512 KiB uncompressed per string column (~8 MiB
    // summed across all 16 columns), while actual 10-row gathered output is
    // ~1.28 MiB (< 4 MiB pool).
    let rows = 64_usize;
    let times: Vec<i64> = (0..64_i64).rev().collect();
    let dates: Vec<Option<i32>> = (0..64_i32)
        .map(|i| (i % 5 != 0).then_some(15_900 + i))
        .collect();
    let ingested: Vec<i64> = (0..64_i64).map(|i| 1_700_000_000_000_000 + i).collect();
    let mut arrays: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(times)),
        Arc::new(arrow::array::Date32Array::from(dates)),
        Arc::new(
            arrow::array::TimestampMicrosecondArray::from(ingested).with_timezone("UTC"),
        ),
    ];
    for (ci, _) in col_names.iter().enumerate() {
        let ch = char::from(b'A' + u8::try_from(ci).expect("ci fits u8"));
        let pad = ch.to_string().repeat(8 * 1024);
        let vals: Vec<String> = (0..rows).map(|r| format!("{r:04}-{pad}")).collect();
        arrays.push(Arc::new(StringArray::from(vals)));
    }
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).expect("batch");
    let path_str = "topk_p2_wide_ok/part-0.vortex";
    adm_write_vortex_batch(&session, &inner_store, path_str, &batch).await;

    let meta = inner_store
        .head(&object_store::path::Path::from(path_str))
        .await
        .expect("head");
    let footer = crate::vortex_scan::open_session_footer(
        &session,
        &inner_store,
        &PartitionedFile::from(meta),
    )
    .await
    .expect("footer");
    let summed = super::footer_varlen_uncompressed_bytes(&footer, &col_names)
        .expect("exact footer stats for all 8 columns");
    let pool_limit = 4 * 1024 * 1024_usize;
    assert!(
        summed > pool_limit,
        "summed uncompressed bounds ({summed}) must exceed pool ({pool_limit}) to prove per-column admission"
    );

    let (fused, _phase2_signal) = adm_plan_fused_phase2_signal(
        session,
        Arc::clone(&inner_store),
        schema,
        "memory://topk-p2-wide-ok/",
        "memory://topk-p2-wide-ok/topk_p2_wide_ok/",
        "SELECT * FROM t ORDER BY event_time ASC LIMIT 10",
    )
    .await;

    let peak_pool = Arc::new(crate::fused::test_support::PeakTrackingPool::new(
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_limit,
        )),
    ));
    let exec_ctx = adm_exec_ctx(
        "memory://topk-p2-wide-ok/",
        inner_store,
        Arc::clone(&peak_pool) as Arc<dyn MemoryPool>,
        1,
    );

    let batches = collect(Arc::clone(&fused), exec_ctx.task_ctx())
        .await
        .expect("wide compressible Phase-2 gather must succeed under per-column admission");
    let got_times: Vec<i64> = batches
        .iter()
        .flat_map(|b| {
            let col = b.column(0).as_any().downcast_ref::<Int64Array>().expect("event_time");
            (0..b.num_rows()).map(|i| col.value(i)).collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(got_times, (0..10_i64).collect::<Vec<_>>());
    assert!(
        peak_pool.peak_reserved() <= pool_limit,
        "peak_reserved ({}) must stay within pool_limit ({pool_limit})",
        peak_pool.peak_reserved()
    );
    drop(batches);
    assert_eq!(peak_pool.reserved(), 0, "pool.reserved() must settle to 0");
}
