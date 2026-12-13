use super::execution::execute_unordered_limit_inner;
use super::*;
use arrow::array::StringArray;
use arrow::datatypes::{Field, Schema};
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::{SessionConfig, SessionContext};
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use url::Url;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

/// Holds the first delivered batch until a different worker has a batch too.
pub(super) struct BatchOverlap {
    /// Only the first pair participates, even if workers scan uneven tails.
    arrivals: AtomicUsize,
    /// Both workers must reach the batch consumer independently.
    barrier: tokio::sync::Barrier,
}

impl BatchOverlap {
    /// Request overlap only for parallel fixture executions.
    fn config(width: usize) -> SessionConfig {
        let config = SessionConfig::new().with_target_partitions(width);
        if width == 1 {
            return config;
        }
        config.with_extension(Arc::new(Self {
            arrivals: AtomicUsize::new(0),
            barrier: tokio::sync::Barrier::new(2),
        }))
    }

    /// Wait once for two live batches.
    ///
    /// # Panics
    /// Panics if parallel execution fails to deliver a second batch in time.
    pub(super) async fn wait(&self) {
        if self.arrivals.fetch_add(1, AtomicOrdering::Relaxed) < 2 {
            tokio::time::timeout(std::time::Duration::from_secs(5), self.barrier.wait())
                .await
                .expect("two workers must concurrently hold real scan batches");
        }
    }
}

/// Proves that `FusedUnorderedLimitExec` admits output Arrow buffers
/// against `FusedReservation` and retains that reservation inside the
/// returned stream until stream drop.
#[tokio::test]
async fn unordered_limit_exec_retains_output_reservation_until_stream_drop() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(vec![
            "alpha_group",
            "beta_group",
            "alpha_group",
        ]))],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = ObjPath::from("ulim_exec/part-0.vortex");
    let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://ulim-exec/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(1), runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://ulim-exec/ulim_exec/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let plan = ctx
        .sql("SELECT key, COUNT(*) FROM t GROUP BY key LIMIT 1")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
        fused
    } else {
        fused
            .children()
            .into_iter()
            .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
            .cloned()
            .expect("expected FusedUnorderedLimitExec in fused plan")
    };

    let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute");
    let out = stream.next().await.expect("batch").expect("ok batch");
    assert_eq!(out.num_rows(), 1);
    assert!(out.get_array_memory_size() > 0);
    assert!(
        ctx.runtime_env().memory_pool.reserved() >= out.get_array_memory_size(),
        "FusedUnorderedLimitExec output Arrow buffers must remain charged while stream is alive"
    );
    drop(stream);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// Like-for-like Q17 proof (Class B + Class C):
/// 1. Multi-file `(UserID: Int64, SearchPhrase: Utf8)` table executes across
///    parallel Phase B `JoinSet` workers (`W = 1, 2, 4`), proving simultaneous
///    active-worker overlap (`peak_concurrent_workers >= 2`) and cross-width
///    result parity.
/// 2. Phase A locks `LIMIT 2` candidate groups from the pilot morsel and
///    counts pilot rows **exactly once** (never double-counting).
/// 3. Phase B scans `UserID` via [`PreparedPrimitive<i64>`] tiles and
///    rejects non-matching `UserID` rows BEFORE probing or peeling
///    `SearchPhrase`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unordered_limit_parallel_fixed_key_first_skips_strings_and_counts_pilot_once() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));

    let mut expected_alpha = 0_i64;
    let mut expected_beta = 0_i64;
    for idx in 0..8_i64 {
        let mut users: Vec<i64> = Vec::with_capacity(8192);
        let mut phrases: Vec<String> = Vec::with_capacity(8192);
        for _ in 0..3 {
            users.push(100);
            phrases.push("alpha".to_owned());
            expected_alpha += 1;
        }
        for _ in 0..2 {
            users.push(200);
            phrases.push("beta".to_owned());
            expected_beta += 1;
        }
        for _ in 0..2 {
            users.push(100);
            phrases.push("other".to_owned());
        }
        for i in 0..8185_i64 {
            users.push(10_000 + (idx * 10_000) + ((i * 7919) % 9_973));
            phrases.push(format!("miss_{idx}_{i}"));
        }

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("q17_par/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let mut expected_sorted = vec![
        ((100_i64, "alpha".to_owned()), expected_alpha),
        ((200_i64, "beta".to_owned()), expected_beta),
    ];
    expected_sorted.sort();

    let mut baseline_rows: Option<Vec<((i64, String), i64)>> = None;
    let mut max_peak_concurrent = 0usize;
    for width in [1_usize, 2, 4] {
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://q17-par/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(BatchOverlap::config(width), runtime);
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://q17-par/q17_par/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("hits", table).expect("register");

        let plan = ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if let Some(e) = fused.downcast_ref::<FusedUnorderedLimitExec>() {
            e
        } else {
            fused
                .children()
                .into_iter()
                .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
                .expect("expected FusedUnorderedLimitExec")
        };

        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("Phase B stats returned");

        assert_eq!(batch.num_rows(), 2, "width={width}");
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("user_id");
        let phrases = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("search_phrase");
        let cnts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count");

        let mut got_rows: Vec<((i64, String), i64)> = (0..batch.num_rows())
            .map(|r| ((uids.value(r), phrases.value(r).to_owned()), cnts.value(r)))
            .collect();
        got_rows.sort();
        assert_eq!(
            got_rows, expected_sorted,
            "width={width}: exact full-table counts must match ground truth (pilot rows counted once)"
        );
        if let Some(ref base) = baseline_rows {
            assert_eq!(
                &got_rows, base,
                "width={width} must produce identical output to W=1"
            );
        } else {
            baseline_rows = Some(got_rows);
        }

        let tiles = stats.prepared_tiles.load(AtomicOrdering::Relaxed);
        let pushed = stats.phase_b_predicate_pushed.load(AtomicOrdering::Relaxed);
        let received = stats.phase_b_rows_received.load(AtomicOrdering::Relaxed);
        let sec_probes = stats.secondary_probes.load(AtomicOrdering::Relaxed);
        let in_flight = stats.in_flight_workers.load(AtomicOrdering::Relaxed);
        let peak_concurrent = stats.peak_concurrent_workers.load(AtomicOrdering::Relaxed);
        assert_eq!(in_flight, 0, "all workers must drain before completion");
        assert_eq!(
            pushed, 1,
            "width={width}: Phase B must push locked primary-key IN (...) predicate into VortexSource"
        );
        assert!(
            tiles > 0,
            "width={width}: Phase B must scan UserID via PreparedPrimitive<i64> tiles"
        );
        assert!(
            received < 256,
            "width={width}: Phase B pushdown must eliminate >99.5% of non-matching rows in VortexSource before decoding, got {received} rows"
        );
        assert!(
            sec_probes <= 64,
            "width={width}: fixed-key-first rejection must only probe secondary strings on fixed-key hits, got {sec_probes}"
        );
        max_peak_concurrent = max_peak_concurrent.max(peak_concurrent);

        drop(res);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
    assert!(
        max_peak_concurrent >= 2,
        "Phase B must achieve simultaneous multi-worker overlap (peak_concurrent_workers >= 2), got {max_peak_concurrent}"
    );
}

/// Class D proof: tight `GreedyMemoryPool` fails pre-admission cleanly
/// BOTH in Phase A (64 B) AND in-flight during Phase B worker startup
/// (after Phase A locks groups), draining all workers and settling to 0 B.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_limit_tight_memory_pool_rejects_and_releases_to_zero() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    for idx in 0..3_usize {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("ulim_oom/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    for (label, pool_bytes) in [("phase_a_64b", 64_usize), ("phase_b_8kib", 8 * 1024)] {
        let tight_pool = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
            pool_bytes,
        ));
        let runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(tight_pool)
            .build_arc()
            .expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://ulim-oom/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim-oom/ulim_oom/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
            fused
        } else {
            fused
                .children()
                .into_iter()
                .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
                .cloned()
                .expect("expected FusedUnorderedLimitExec")
        };

        let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute");
        let res = stream.next().await.expect("item");
        assert!(
            res.is_err(),
            "{label}: tight {pool_bytes}-byte MemoryPool must reject pre-admission"
        );
        drop(stream);
        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "{label}: MemoryPool reservation must drain and settle to 0 after OOM failure"
        );
    }
}

/// Class D proof: in-flight cancellation via attempt `CancellationToken`
/// while Phase B workers are paused inside real object-store I/O with live
/// reservations exercises the production `tokio::select!` cancellation
/// path, aborts and drains all workers, and settles `MemoryPool` to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unordered_limit_cancellation_drains_workers_and_settles_to_zero() {
    /// ObjectStore wrapper that signals once a Phase B part read begins and
    /// parks that read so the test can fire real in-flight cancellation.
    #[derive(Debug)]
    struct GatedCancelStore {
        /// Backing in-memory object store holding the written Vortex parts.
        inner: Arc<InMemory>,
        /// Notifier fired when a Phase B worker begins reading a non-pilot part.
        phase_b_started: Arc<tokio::sync::Notify>,
        /// Armed after planning so Phase A reads normally while Phase B parks.
        gate_active: Arc<std::sync::atomic::AtomicBool>,
    }

    impl std::fmt::Display for GatedCancelStore {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "GatedCancelStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for GatedCancelStore {
        async fn put_opts(
            &self,
            location: &ObjPath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjPath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            if self.gate_active.load(AtomicOrdering::SeqCst)
                && !location.as_ref().ends_with("part-0.vortex")
            {
                self.phase_b_started.notify_waiters();
                futures_util::future::pending::<()>().await;
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjPath,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            if self.gate_active.load(AtomicOrdering::SeqCst)
                && !location.as_ref().ends_with("part-0.vortex")
            {
                self.phase_b_started.notify_waiters();
                futures_util::future::pending::<()>().await;
            }
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjPath>,
        ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjPath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjPath,
            to: &ObjPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    let inner = Arc::new(InMemory::new());
    let phase_b_started = Arc::new(tokio::sync::Notify::new());
    let gate_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store: Arc<dyn ObjectStore> = Arc::new(GatedCancelStore {
        inner: Arc::clone(&inner),
        phase_b_started: Arc::clone(&phase_b_started),
        gate_active: Arc::clone(&gate_active),
    });
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    for idx in 0..4_usize {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d"])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("ulim_cancel/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let cancel = CancellationToken::new();
    let mut grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
        wyrd_spec::vala::api::QueryClass::Interactive,
    );
    grant.cancellation = cancel.clone();
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let bound_task_ctx = crate::oracle::bindings::bind_test_session(
        SessionConfig::new().with_target_partitions(2),
        Arc::clone(&pool),
        grant,
    );
    bound_task_ctx.runtime_env().register_object_store(
        &Url::parse("memory://ulim-cancel/").expect("url"),
        Arc::clone(&store),
    );
    let ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        bound_task_ctx.runtime_env(),
    );

    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://ulim-cancel/ulim_cancel/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");

    let plan = ctx
        .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
        fused
    } else {
        fused
            .children()
            .into_iter()
            .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
            .cloned()
            .expect("expected FusedUnorderedLimitExec")
    };

    // Enable the Phase B I/O gate after planning so Phase A completes on
    // part-0 and Phase B workers park inside real `open_scan_batches` I/O
    // with live reservations.
    gate_active.store(true, AtomicOrdering::SeqCst);
    let notified = phase_b_started.notified();
    let mut stream = exec
        .execute(0, Arc::clone(&bound_task_ctx))
        .expect("execute");
    let exec_handle = tokio::spawn(async move {
        let res = stream.next().await;
        drop(stream);
        res
    });

    notified.await;
    assert!(
        pool.reserved() > 0,
        "Phase B workers must hold live reservations before cancellation fires"
    );
    cancel.cancel();

    let res = exec_handle.await.expect("join exec handle").expect("item");
    assert!(
        res.is_err(),
        "in-flight cancellation must abort FusedUnorderedLimitExec via production select!"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool reservation must drain and settle to 0 after in-flight cancellation"
    );
}

/// Proves that when `< K` distinct groups exist across many files, Phase A
/// stops on the first claim without any new keys instead of scanning all
/// files serially, fans out the remaining files across parallel workers,
/// and produces exact single-counted group totals with 0-byte settlement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unordered_limit_pilot_escape_fans_out_parallel_and_counts_once() {
    check_pilot_escape(2048).await;
}

/// A full first file larger than one aligned segment must still allow the
/// production pilot to open a second file when discovery made progress.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn byte_governed_morsel_limit_and_dict_eval_contract_unordered_limit_count() {
    check_pilot_escape(70_000).await;
}

/// Compares complete group results and pilot work at each worker width.
async fn check_pilot_escape(first_file_rows: usize) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));

    // 8 files, only 3 distinct groups total while LIMIT 10 (> 3).
    // Group (30, "gamma") only appears in files 4..8 to prove newly
    // discovered groups after Phase A are counted completely and accurately.
    let mut expected_alpha = 0_i64;
    let mut expected_beta = 0_i64;
    let mut expected_gamma = 0_i64;
    for idx in 0..8_usize {
        let rows = if idx == 0 { first_file_rows } else { 2048 };
        let mut users = Vec::with_capacity(rows);
        let mut phrases = Vec::with_capacity(rows);
        for r in 0..rows {
            if r % 2 == 0 {
                users.push(10);
                phrases.push("alpha");
                expected_alpha += 1;
            } else if idx >= 4 && r % 4 == 1 {
                users.push(30);
                phrases.push("gamma");
                expected_gamma += 1;
            } else {
                users.push(20);
                phrases.push("beta");
                expected_beta += 1;
            }
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("pilot_escape/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let mut expected_sorted = vec![
        ((10_i64, "alpha".to_owned()), expected_alpha),
        ((20_i64, "beta".to_owned()), expected_beta),
        ((30_i64, "gamma".to_owned()), expected_gamma),
    ];
    expected_sorted.sort();

    let mut max_peak_concurrent = 0usize;
    for width in [1_usize, 2, 4] {
        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://pilot-esc/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(BatchOverlap::config(width), runtime);
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://pilot-esc/pilot_escape/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("hits", table).expect("register");

        let plan = ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 10")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if let Some(e) = fused.downcast_ref::<FusedUnorderedLimitExec>() {
            e
        } else {
            fused
                .children()
                .into_iter()
                .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
                .expect("expected FusedUnorderedLimitExec")
        };

        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("escape stats returned");

        assert_eq!(
            stats.pilot_morsels_scanned.load(AtomicOrdering::Relaxed),
            2,
            "width={width}: the second file confirms discovery stalled before parallel escape"
        );
        assert_eq!(
            stats.pilot_escaped.load(AtomicOrdering::Relaxed),
            1,
            "width={width}: Phase A must transition to parallel escape when < K groups found"
        );
        assert_eq!(
            stats.in_flight_workers.load(AtomicOrdering::Relaxed),
            0,
            "width={width}: all escape workers must drain"
        );
        max_peak_concurrent =
            max_peak_concurrent.max(stats.peak_concurrent_workers.load(AtomicOrdering::Relaxed));

        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("user_id");
        let phrases = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("search_phrase");
        let cnts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count");
        let mut got_rows: Vec<((i64, String), i64)> = (0..batch.num_rows())
            .map(|r| ((uids.value(r), phrases.value(r).to_owned()), cnts.value(r)))
            .collect();
        got_rows.sort();
        assert_eq!(
            got_rows, expected_sorted,
            "width={width}: pilot escape must produce exact single-counted totals across all 8 files"
        );

        drop(res);
        assert_eq!(
            ctx.runtime_env().memory_pool.reserved(),
            0,
            "width={width}: MemoryPool must settle to 0 after dropping output reservation"
        );
    }
    assert!(
        max_peak_concurrent >= 2,
        "pilot escape must execute concurrently across workers (peak_concurrent_workers >= 2), got {max_peak_concurrent}"
    );
}

/// Proves that dropping an active [`FusedUnorderedLimitExec`] stream while
/// concurrent Phase B workers are overlapped at a real `Barrier` and
/// holding live `FusedReservation`s immediately cancels `worker_cancel` via
/// `CancelOnDropGuard` (WITHOUT cancelling any external parent token),
/// drains all workers, and settles the `MemoryPool` to 0 bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unordered_limit_active_stream_drop_cancels_workers_and_settles_memory_to_zero() {
    use super::super::test_support::ControlledObjectStore;

    /// Routes `part-0.vortex` (Phase A pilot) directly to `inner` and
    /// routes Phase B parts through `controlled` so concurrent Phase B
    /// workers overlap at a `Barrier` and park while holding live memory.
    #[derive(Debug)]
    struct PhaseBControlledStore {
        /// Underlying store serving planning and Phase A pilot reads.
        inner: Arc<dyn ObjectStore>,
        /// Barrier + park store serving Phase B worker reads.
        controlled: Arc<ControlledObjectStore>,
    }

    impl PhaseBControlledStore {
        /// Returns the target store for `location`.
        fn route(&self, location: &ObjPath) -> &dyn ObjectStore {
            if location.as_ref().ends_with("part-0.vortex") {
                self.inner.as_ref()
            } else {
                self.controlled.as_ref()
            }
        }
    }

    impl fmt::Display for PhaseBControlledStore {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            f.write_str("PhaseBControlledStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for PhaseBControlledStore {
        async fn put_opts(
            &self,
            location: &ObjPath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjPath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            self.route(location).get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjPath,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<bytes::Bytes>> {
            self.route(location).get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjPath>,
        ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjPath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjPath,
            to: &ObjPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    for idx in 0..4_usize {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d"])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("ulim_drop/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

    // Plan against the raw in-memory store so listing does not hit the barrier.
    let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
    plan_runtime.register_object_store(
        &Url::parse("memory://ulim-drop/").expect("url"),
        Arc::clone(&inner),
    );
    let plan_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        plan_runtime,
    );
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://ulim-drop/ulim_drop/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let plan = plan_ctx
        .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
        fused
    } else {
        fused
            .children()
            .into_iter()
            .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
            .cloned()
            .expect("expected FusedUnorderedLimitExec")
    };

    // Execute with a plain `SessionContext` (NO external parent cancellation token)
    // backed by a `ControlledObjectStore` barrier + park gate for Phase B.
    let park_ready = Arc::new(tokio::sync::Notify::new());
    let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
    let controlled = Arc::new(
        ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner), 2).with_park_gate(
            2,
            Arc::clone(&park_ready),
            park_rx,
        ),
    );
    let gated_store: Arc<dyn ObjectStore> = Arc::new(PhaseBControlledStore {
        inner: Arc::clone(&inner),
        controlled: Arc::clone(&controlled),
    });
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let exec_runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &Url::parse("memory://ulim-drop/").expect("url"),
        gated_store,
    );
    let exec_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(2),
        exec_runtime,
    );
    let task_ctx = exec_ctx.task_ctx();

    let notified = park_ready.notified();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
    let stream_task = tokio::spawn(async move {
        let mut stream = exec.execute(0, task_ctx).expect("execute");
        tokio::select! {
            biased;
            _ = drop_rx => {
                drop(stream);
            }
            _ = stream.next() => {
                panic!("stream must remain parked at Phase B barrier until dropped");
            }
        }
    });

    notified.await;
    assert!(
        controlled.peak_active() >= 2,
        "at least 2 Phase B workers must overlap concurrently at the barrier"
    );
    assert!(
        pool.reserved() > 0,
        "Phase B workers must hold live reservations before active stream drop"
    );

    let _ = drop_tx.send(());
    stream_task.await.expect("join stream drop task");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    while (controlled.current_active() != 0 || pool.reserved() != 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        controlled.current_active(),
        0,
        "all Phase B worker I/O tasks must drain after active stream drop"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "MemoryPool must settle to 0 after active stream drop without external parent cancel"
    );
}

/// Verifies that `FusedUnorderedLimitExec` pre-admits [`MorselScheduler`]
/// and its worker `seeds` vector against `MemoryPool` BEFORE allocating or
/// opening any pilot/worker scan, returning `ResourcesExhausted` from
/// `FusedUnorderedLimitExec[morsel_schedule]` with zero object-store reads
/// and settling the pool back to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_limit_scheduling_pre_admission_oom_refuses_before_worker_allocation() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    for idx in 0..4_i64 {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![idx, idx + 100])),
                Arc::new(StringArray::from(vec!["alpha", "beta"])),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("ulim_sched_oom/part-{idx}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

    let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
    plan_runtime.register_object_store(
        &Url::parse("memory://ulim-sched-oom/").expect("url"),
        Arc::clone(&inner),
    );
    let plan_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(4),
        plan_runtime,
    );
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://ulim-sched-oom/ulim_sched_oom/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let plan = plan_ctx
        .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    assert!(
        fused.downcast_ref::<FusedUnorderedLimitExec>().is_some()
            || fused
                .children()
                .into_iter()
                .any(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some()),
        "expected FusedUnorderedLimitExec"
    );

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(256),
    );
    let controlled = Arc::new(
        crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&inner),
            0,
        ),
    );
    let exec_runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&tight_pool))
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &Url::parse("memory://ulim-sched-oom/").expect("url"),
        Arc::clone(&controlled) as Arc<dyn ObjectStore>,
    );
    let exec_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(4),
        exec_runtime,
    );

    let res = datafusion::physical_plan::collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted on scheduling pre-admission, got {res:?}"
    );
    assert_eq!(
        controlled.peak_active(),
        0,
        "scheduling pre-admission OOM must refuse before any worker opens or reads a file"
    );
    assert_eq!(
        tight_pool.reserved(),
        0,
        "MemoryPool must settle to 0 after scheduling pre-admission OOM"
    );
}

/// Proves that `admit_and_decode_scan_batch` and `FusedUnorderedLimitExec`
/// pre-admit a decoded-size upper bound BEFORE calling `execute_arrow`,
/// refusing expansion-heavy Vortex inputs (tiny encoded `ConstantArray`
/// expanding to multi-MiB Arrow `Utf8` buffers) with `ResourcesExhausted`
/// before Arrow decoding allocates, and reconciling to exact
/// `RecordBatch::get_array_memory_size()` when admitted.
///
/// # Panics
///
/// Panics if pre-admission fails to reject before `execute_arrow` allocates,
/// if `peak_reserved` exceeds the pool budget, or if `pool.reserved()` does
/// not settle to zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_limit_execute_arrow_expansion_pre_admission_refuses_before_decode() {
    use arrow::datatypes::Field;
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use url::Url;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::ConstantArray;
    use vortex::scalar::Scalar;
    use vortex_datafusion::VortexFormat;

    use crate::oracle::fused::test_support::PeakTrackingPool;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    // Part 1: Direct expansion-sensitive pre-admission proof on a tiny
    // ConstantArray (16 KiB string repeated 256 times -> ~16 KiB encoded,
    // > 4 MiB decoded Arrow Utf8).
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let rows = 256_usize;
    let wide_str = "A".repeat(16 * 1024);
    let id_col = ConstantArray::new(Scalar::from(7_i64), rows).into_array();
    let str_col = ConstantArray::new(Scalar::from(wide_str.as_str()), rows).into_array();
    let struct_arr = StructArray::try_new(
        ["user_id", "search_phrase"].into(),
        vec![id_col, str_col],
        rows,
        Validity::NonNullable,
    )
    .expect("struct array")
    .into_array();
    assert!(
        struct_arr.nbytes() < 32 * 1024,
        "encoded ConstantArray struct must be tiny (< 32 KiB), got {} B",
        struct_arr.nbytes()
    );

    let est =
        estimate_scan_batch_decoded_bytes(&VortexScanBatch::Vortex(struct_arr.clone()), &schema);
    assert!(
        est >= rows * 16 * 1024,
        "decoded upper bound must reflect full ConstantArray expansion (>= {} B), got {est} B",
        rows * 16 * 1024
    );

    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let tight_limit = 128 * 1024_usize;
    let tight_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(tight_limit),
    )));
    let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
    {
        let mut res = FusedReservation::new("test_ulim_expansion", &pool_dyn);
        reset_execute_arrow_entries();
        let err = admit_and_decode_scan_batch(
            VortexScanBatch::Vortex(struct_arr.clone()),
            &schema,
            &mut ctx,
            &mut res,
            0,
        )
        .expect_err("expansion-heavy Vortex batch must be refused BEFORE execute_arrow");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            execute_arrow_entries(),
            0,
            "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
        );
        assert!(
            tight_pool.peak_reserved() <= tight_limit,
            "peak_reserved ({}) must not exceed tight limit ({tight_limit})",
            tight_pool.peak_reserved()
        );
    }
    assert_eq!(
        tight_pool.reserved(),
        0,
        "pool must settle to 0 after refusal"
    );

    // Under a generous pool, admission succeeds, enters `execute_arrow`,
    // and reconciles to exact `RecordBatch::get_array_memory_size()`.
    let gen_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    )));
    let gen_dyn: Arc<dyn MemoryPool> = Arc::clone(&gen_pool) as Arc<dyn MemoryPool>;
    {
        let mut res = FusedReservation::new("test_ulim_reconcile", &gen_dyn);
        let base = 4096_usize;
        res.sync_exact(base).expect("base reserve");
        reset_execute_arrow_entries();
        let (rb, actual_bytes) = admit_and_decode_scan_batch(
            VortexScanBatch::Vortex(struct_arr),
            &schema,
            &mut ctx,
            &mut res,
            base,
        )
        .expect("generous pool admission")
        .expect("non-empty batch");
        assert!(
            execute_arrow_entries() > 0,
            "generous pool admission must enter execute_arrow"
        );
        assert_eq!(actual_bytes, rb.get_array_memory_size());
        assert_eq!(
            res.reserved(),
            base + actual_bytes,
            "reservation must reconcile to exact base + batch.get_array_memory_size()"
        );
    }
    assert_eq!(gen_pool.reserved(), 0, "generous pool must settle to 0");

    // Part 2: End-to-end FusedUnorderedLimitExec over a highly compressible
    // Vortex file (64 rows of 32 KiB repeated 'A' -> tiny on-disk file,
    // ~2 MiB decoded Arrow batch) fails with ResourcesExhausted under a
    // 128 KiB pool and settles to 0.
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let ids: Vec<i64> = (0..64_i64).collect();
    let phrases: Vec<String> = (0..64).map(|_| "A".repeat(32 * 1024)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(arrow::array::StringArray::from(phrases)),
        ],
    )
    .expect("batch");
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let path = ObjectPath::from("ulim_exp_oom/part-0.vortex");
    let mut writer = vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

    let meta = inner.head(&path).await.expect("head");
    assert!(
        meta.size < 64 * 1024,
        "compressed Vortex file should be far smaller than the 128 KiB pool (< 64 KiB vs 2 MiB decoded), got {} B",
        meta.size
    );

    let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
    plan_runtime.register_object_store(
        &Url::parse("memory://ulim-exp-oom/").expect("url"),
        Arc::clone(&inner),
    );
    let plan_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(1),
        plan_runtime,
    );
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table_url = ListingTableUrl::parse("memory://ulim-exp-oom/ulim_exp_oom/").expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(table_url)
                .with_listing_options(opts)
                .with_schema(Arc::clone(&schema)),
        )
        .expect("table"),
    );
    plan_ctx.register_table("t", table).expect("register");
    let plan = plan_ctx
        .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);

    let e2e_limit = 128 * 1024_usize;
    let e2e_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(e2e_limit),
    )));
    let exec_runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&e2e_pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(
        &Url::parse("memory://ulim-exp-oom/").expect("url"),
        Arc::clone(&inner),
    );
    let exec_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let res = datafusion::physical_plan::collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted for expansion-heavy pilot decode, got {res:?}"
    );
    assert!(
        e2e_pool.peak_reserved() <= e2e_limit,
        "e2e peak_reserved ({}) must not exceed budget ({e2e_limit})",
        e2e_pool.peak_reserved()
    );
    assert_eq!(
        e2e_pool.reserved(),
        0,
        "e2e MemoryPool must settle to 0 after refusal"
    );
}

/// Proves that `estimate_scan_batch_decoded_bytes` uses a true worst-case
/// `max_value_bytes * num_rows` upper bound (not average dictionary value
/// width) for skewed `DictArray` inputs: 65,536 rows selecting mostly one
/// 4 KiB string among 256 dictionary entries (where average width would
/// underestimate at ~1.1 MiB) is refused with `ResourcesExhausted` strictly
/// BEFORE `execute_arrow` (`execute_arrow_entries() == 0`), while a
/// generous-pool control enters `execute_arrow` (`> 0`) and reconciles to
/// exact `RecordBatch::get_array_memory_size()`.
///
/// # Panics
///
/// Panics if the decoded upper bound underestimates the skewed dictionary,
/// if refusal enters `execute_arrow`, if `peak_reserved` exceeds the pool
/// ceiling, or if the generous-pool control fails to enter `execute_arrow`.
#[test]
fn unordered_limit_skewed_dictionary_pre_admission_refuses_before_execute_arrow() {
    use arrow::datatypes::Field;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{ConstantArray, DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::buffer::Buffer;
    use vortex::scalar::Scalar;

    use crate::oracle::fused::test_support::PeakTrackingPool;
    use crate::oracle::vortex_scan::oracle_vortex_session;

    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));

    // 256 dictionary entries: entry 0 is 4 KiB, entries 1..256 are 1 byte.
    // Average width is ~17 B, but 65,536 rows mostly referencing entry 0
    // decode to ~256 MiB in Arrow `Utf8`.
    let mut dict_entries: Vec<String> = Vec::with_capacity(256);
    dict_entries.push("W".repeat(4096));
    for _ in 1..256 {
        dict_entries.push("x".to_owned());
    }
    let dict_values = VarBinViewArray::from_iter_str(dict_entries).into_array();

    let rows = 65_536_usize;
    let codes: Vec<u16> = (0..rows)
        .map(|i| {
            if i % 256 == 0 {
                u16::try_from(i / 256).expect("code fits in u16")
            } else {
                0_u16
            }
        })
        .collect();
    let codes_arr = PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable).into_array();
    let dict_col = DictArray::try_new(codes_arr, dict_values.clone())
        .expect("skewed dict array")
        .into_array();
    let id_col = ConstantArray::new(Scalar::from(1_i64), rows).into_array();
    let struct_arr = StructArray::try_new(
        ["user_id", "search_phrase"].into(),
        vec![id_col, dict_col],
        rows,
        Validity::NonNullable,
    )
    .expect("skewed struct array")
    .into_array();

    let est =
        estimate_scan_batch_decoded_bytes(&VortexScanBatch::Vortex(struct_arr.clone()), &schema);
    assert!(
        est >= rows * 4096,
        "skewed dictionary upper bound must reflect max_value_bytes * num_rows (>= {} B), got {est} B",
        rows * 4096
    );

    // An 8 MiB pool would have PASSED an average-width estimate (~1.1 MiB)
    // and exploded to ~256 MiB inside `execute_arrow`. The true upper bound
    // refuses strictly BEFORE `execute_arrow`.
    let session = oracle_vortex_session();
    let mut ctx = session.create_execution_ctx();
    let tight_limit = 8 * 1024 * 1024_usize;
    let tight_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(tight_limit),
    )));
    let tight_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
    {
        let mut res = FusedReservation::new("test_ulim_skewed_dict", &tight_dyn);
        reset_execute_arrow_entries();
        let err = admit_and_decode_scan_batch(
            VortexScanBatch::Vortex(struct_arr),
            &schema,
            &mut ctx,
            &mut res,
            0,
        )
        .expect_err("skewed dictionary must be refused BEFORE execute_arrow");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(
            execute_arrow_entries(),
            0,
            "skewed-dictionary refusal must fire strictly BEFORE execute_arrow allocates"
        );
        assert!(
            tight_pool.peak_reserved() <= tight_limit,
            "peak_reserved ({}) must not exceed tight limit ({tight_limit})",
            tight_pool.peak_reserved()
        );
    }
    assert_eq!(
        tight_pool.reserved(),
        0,
        "tight pool must settle to 0 after skewed-dictionary refusal"
    );

    // Generous-pool control over the same skewed dictionary (512 rows ->
    // ~2 MiB upper bound under a 16 MiB pool): enters `execute_arrow` once
    // and reconciles to exact `RecordBatch::get_array_memory_size()`.
    let ctrl_rows = 512_usize;
    let ctrl_codes: Vec<u16> = (0..ctrl_rows)
        .map(|i| {
            if i % 64 == 0 {
                u16::try_from(i / 64).expect("code fits in u16")
            } else {
                0_u16
            }
        })
        .collect();
    let ctrl_dict = DictArray::try_new(
        PrimitiveArray::new(Buffer::from(ctrl_codes), Validity::NonNullable).into_array(),
        dict_values,
    )
    .expect("ctrl dict")
    .into_array();
    let ctrl_struct = StructArray::try_new(
        ["user_id", "search_phrase"].into(),
        vec![
            ConstantArray::new(Scalar::from(1_i64), ctrl_rows).into_array(),
            ctrl_dict,
        ],
        ctrl_rows,
        Validity::NonNullable,
    )
    .expect("ctrl struct")
    .into_array();

    let gen_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    )));
    let gen_dyn: Arc<dyn MemoryPool> = Arc::clone(&gen_pool) as Arc<dyn MemoryPool>;
    {
        let mut res = FusedReservation::new("test_ulim_skewed_dict_ctrl", &gen_dyn);
        reset_execute_arrow_entries();
        let (rb, actual_bytes) = admit_and_decode_scan_batch(
            VortexScanBatch::Vortex(ctrl_struct),
            &schema,
            &mut ctx,
            &mut res,
            0,
        )
        .expect("generous pool control")
        .expect("non-empty control batch");
        assert_eq!(
            execute_arrow_entries(),
            1,
            "generous pool control must enter execute_arrow once"
        );
        assert_eq!(actual_bytes, rb.get_array_memory_size());
        assert_eq!(res.reserved(), actual_bytes);
    }
    assert_eq!(gen_pool.reserved(), 0, "control pool must settle to 0");
}

/// Verifies Q17 Phase-B primary-key `IN (...)` pushdown skips non-matching
/// files/granules in `VortexSource` while preserving exact counts, AND
/// preserves `NULL` primary keys via `IS NULL OR col IN (...)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_limit_phase_b_pushdown_skips_non_matching_files_and_preserves_null_keys() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));

    // Part 0 locks 2 candidate groups: `(NULL, "null_phrase")` and `(42, "hit_phrase")`.
    // Parts 1..4 contain mostly non-matching users (100_000..110_000), plus a few
    // `(NULL, "null_phrase")` and `(42, "hit_phrase")` hits in parts 1 and 3, and
    // ZERO matching users in parts 2 and 4.
    let mut expected_null = 0_i64;
    let mut expected_42 = 0_i64;
    for part in 0..5_i64 {
        let mut users: Vec<Option<i64>> = Vec::with_capacity(2048);
        let mut phrases: Vec<String> = Vec::with_capacity(2048);
        if part == 0 || part == 1 || part == 3 {
            for _ in 0..3 {
                users.push(None);
                phrases.push("null_phrase".to_owned());
                expected_null += 1;
            }
            for _ in 0..4 {
                users.push(Some(42));
                phrases.push("hit_phrase".to_owned());
                expected_42 += 1;
            }
            // Same user_id=42 with a different secondary phrase (must NOT be counted).
            users.push(Some(42));
            phrases.push("other_phrase".to_owned());
        }
        while users.len() < 2048 {
            let idx = i64::try_from(users.len()).expect("fits i64");
            users.push(Some(100_000 + part * 10_000 + idx));
            phrases.push(format!("miss_{part}_{idx}"));
        }

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from(format!("q17_null_pushdown/part-{part}.vortex"));
        let mut writer = ObjectStoreWrite::new(Arc::clone(&store), &path)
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

    let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
    runtime.register_object_store(
        &Url::parse("memory://q17-null/").expect("url"),
        Arc::clone(&store),
    );
    let ctx =
        SessionContext::new_with_config_rt(SessionConfig::new().with_target_partitions(2), runtime);
    let format = Arc::new(VortexFormat::new(session.clone()));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let table = ListingTable::try_new(
        ListingTableConfig::new(
            ListingTableUrl::parse("memory://q17-null/q17_null_pushdown/").expect("url"),
        )
        .with_listing_options(opts)
        .with_schema(Arc::clone(&schema)),
    )
    .expect("table");
    ctx.register_table("hits", Arc::new(table))
        .expect("register");

    let plan = ctx
        .sql("SELECT user_id, search_phrase, COUNT(*) AS c FROM hits GROUP BY user_id, search_phrase LIMIT 2")
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    let exec = fused
        .downcast_ref::<FusedUnorderedLimitExec>()
        .or_else(|| {
            fused
                .children()
                .into_iter()
                .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
        })
        .expect("expected FusedUnorderedLimitExec");

    let metrics = ExecutionPlanMetricsSet::new();
    let (batch, res, stats) =
        execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
            .await
            .expect("execute");
    let stats = stats.expect("Phase B stats");

    assert_eq!(
        stats.phase_b_predicate_pushed.load(AtomicOrdering::Relaxed),
        1,
        "Phase B must push `col = 42 OR col IS NULL` into VortexSource"
    );
    let received = stats.phase_b_rows_received.load(AtomicOrdering::Relaxed);
    assert!(
        received < 128,
        "Phase B pushdown must skip non-matching files/rows even with NULL key locked, got {received} rows"
    );

    assert_eq!(batch.num_rows(), 2);
    let uids = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("user_id");
    let phrases = batch
        .column(1)
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("search_phrase");
    let cnts = batch
        .column(2)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("count");

    let mut got: Vec<(Option<i64>, String, i64)> = (0..batch.num_rows())
        .map(|r| {
            (
                uids.is_valid(r).then(|| uids.value(r)),
                phrases.value(r).to_owned(),
                cnts.value(r),
            )
        })
        .collect();
    got.sort();
    let mut expected = vec![
        (None, "null_phrase".to_owned(), expected_null),
        (Some(42), "hit_phrase".to_owned(), expected_42),
    ];
    expected.sort();
    assert_eq!(
        got, expected,
        "NULL and non-NULL locked keys must match exact counts"
    );

    drop(res);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// A replacement table needs space for both generations until rehash completes.
#[test]
fn unordered_limit_refuses_hash_growth_before_rehash() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let mut index = HashMap::with_capacity(3);
    for i in 0..index.capacity() {
        index.insert(vec![CompositeKeyVal::Str(i.to_string())], i);
    }
    let prior = hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(index.capacity());
    let next = hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(index.len() + 1);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(prior + next - 1));
    let mut reservation = FusedReservation::new("rehash", &pool);
    reservation.sync_exact(prior).expect("current table");
    let capacity = index.capacity();
    assert!(matches!(
        reserve_count_entry(&mut index, &mut reservation, prior),
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert_eq!(index.capacity(), capacity);
    assert_eq!(pool.reserved(), prior);
    drop(index);
    drop(reservation);
    assert_eq!(pool.reserved(), 0);
}
