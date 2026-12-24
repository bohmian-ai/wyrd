use super::execution::execute_unordered_limit_inner;
use super::*;
use arrow::array::StringArray;
use arrow::datatypes::{Field, Schema};
use datafusion::datasource::listing::{
    ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
};
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::object_store::ObjectStore;
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use url::Url;
use vortex::array::VortexSessionExecute as _;
use vortex::array::arrays::StructArray;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt as _;
use vortex::file::WriteOptionsSessionExt as _;
use vortex::io::object_store::ObjectStoreWrite;
use vortex_datafusion::VortexFormat;

/// Writes `batch` as a Vortex file at `path` inside `store`.
///
/// # Panics
///
/// Panics if Arrow conversion, opening the writer, writing, or shutdown fails.
pub(super) async fn write_vortex_part(
    store: &Arc<dyn ObjectStore>,
    session: &vortex::session::VortexSession,
    path: &str,
    batch: &RecordBatch,
) {
    let arr = session
        .arrow()
        .from_arrow_record_batch(batch.clone(), &batch.schema())
        .expect("arrow to vortex");
    let obj_path = ObjPath::from(path);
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

/// Registers a Vortex `ListingTable` backed by `store` on a fresh
/// [`SessionContext`] with optional custom `pool`.
///
/// # Panics
///
/// Panics if the runtime cannot be built, a URL does not parse, or the table
/// cannot be created or registered.
pub(super) fn register_vortex_table_ctx(
    store: Arc<dyn ObjectStore>,
    session: vortex::session::VortexSession,
    schema: Arc<Schema>,
    (store_url, table_url, table_name): (&str, &str, &str),
    config: SessionConfig,
    pool: Option<Arc<dyn MemoryPool>>,
) -> SessionContext {
    let mut rt_builder = RuntimeEnvBuilder::new();
    if let Some(p) = pool {
        rt_builder = rt_builder.with_memory_pool(p);
    }
    let runtime = rt_builder.build_arc().expect("runtime");
    runtime.register_object_store(&Url::parse(store_url).expect("url"), store);
    let ctx = SessionContext::new_with_config_rt(config, runtime);
    let format = Arc::new(VortexFormat::new(session));
    let opts = ListingOptions::new(format).with_file_extension(".vortex");
    let listing_url = ListingTableUrl::parse(table_url).expect("url");
    let table = Arc::new(
        ListingTable::try_new(
            ListingTableConfig::new(listing_url)
                .with_listing_options(opts)
                .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table(table_name, table).expect("register");
    ctx
}

/// Plans `sql`, fuses Vortex operators, and extracts the
/// [`FusedUnorderedLimitExec`] node from the root or its direct children.
///
/// # Panics
///
/// Panics if `sql` cannot be planned or no [`FusedUnorderedLimitExec`] is
/// found at the root or among its direct children.
pub(super) async fn plan_fused_unordered_limit(
    ctx: &SessionContext,
    sql: &str,
) -> Arc<dyn ExecutionPlan> {
    let plan = ctx
        .sql(sql)
        .await
        .expect("sql")
        .create_physical_plan()
        .await
        .expect("plan");
    let fused = super::super::planner::fuse_vortex_plans(plan);
    if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
        fused
    } else {
        fused
            .children()
            .into_iter()
            .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
            .cloned()
            .expect("expected FusedUnorderedLimitExec")
    }
}

/// Extracts sorted `((user_id, search_phrase), count)` rows from a 3-column
/// output [`RecordBatch`].
///
/// # Panics
///
/// Panics unless the columns are `Int64`, `Utf8`, and `Int64`.
fn extract_sorted_user_phrase_counts(batch: &RecordBatch) -> Vec<((i64, String), i64)> {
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
    let mut rows: Vec<((i64, String), i64)> = (0..batch.num_rows())
        .map(|r| ((uids.value(r), phrases.value(r).to_owned()), cnts.value(r)))
        .collect();
    rows.sort();
    rows
}

/// Extracts sorted `(Option<user_id>, search_phrase, count)` rows from a
/// 3-column output [`RecordBatch`] whose user column may hold `NULL`.
///
/// # Panics
///
/// Panics unless the columns are `Int64`, `Utf8`, and `Int64`.
pub(super) fn nullable_user_phrase_counts(batch: &RecordBatch) -> Vec<(Option<i64>, String, i64)> {
    let column = |i: usize| batch.column(i).as_any();
    let uids = column(0).downcast_ref::<Int64Array>().expect("user_id");
    let phrases = column(1).downcast_ref::<StringArray>().expect("phrase");
    let cnts = column(2).downcast_ref::<Int64Array>().expect("count");
    let mut rows: Vec<(Option<i64>, String, i64)> = (0..batch.num_rows())
        .map(|r| {
            let user = uids.is_valid(r).then(|| uids.value(r));
            (user, phrases.value(r).to_owned(), cnts.value(r))
        })
        .collect();
    rows.sort();
    rows
}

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
/// Writes 8 multi-part Q17-shape Vortex files into `store`, returning the
/// sorted ground-truth `((user_id, search_phrase), count)` rows for `(100, "alpha")`
/// and `(200, "beta")`.
async fn write_q17_parallel_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
) -> Vec<((i64, String), i64)> {
    let (mut expected_alpha, mut expected_beta) = (0_i64, 0_i64);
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
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        write_vortex_part(
            store,
            session,
            &format!("q17_par/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }
    let mut expected_sorted = vec![
        ((100_i64, "alpha".to_owned()), expected_alpha),
        ((200_i64, "beta".to_owned()), expected_beta),
    ];
    expected_sorted.sort();
    expected_sorted
}

/// Q17 Phase B at widths 1, 2, and 4 must push the two locked users into the
/// source, test surviving rows in prepared integer tiles, probe strings only
/// for primary hits, count each locked group exactly, and overlap workers.
/// Every file's single granule holds a locked key, so the source prunes no
/// granule before decode and the row filter alone drops the misses.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unordered_limit_parallel_fixed_key_first_skips_strings_and_counts_pilot_once() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let expected_sorted = write_q17_parallel_fixture(&store, &session, &schema).await;

    let mut baseline_rows: Option<Vec<((i64, String), i64)>> = None;
    let mut max_peak_concurrent = 0usize;
    for width in [1_usize, 2, 4] {
        let ctx = register_vortex_table_ctx(
            Arc::clone(&store),
            session.clone(),
            Arc::clone(&schema),
            ("memory://q17-par/", "memory://q17-par/q17_par/", "hits"),
            BatchOverlap::config(width),
            None,
        );
        let exec_plan = plan_fused_unordered_limit(
            &ctx,
            "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2",
        )
        .await;
        let exec = exec_plan
            .downcast_ref::<FusedUnorderedLimitExec>()
            .expect("expected FusedUnorderedLimitExec");

        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("Phase B stats returned");
        assert_eq!(batch.num_rows(), 2, "width={width}");

        let got_rows = extract_sorted_user_phrase_counts(&batch);
        assert_eq!(
            got_rows, expected_sorted,
            "width={width}: exact counts mismatch"
        );
        if let Some(ref base) = baseline_rows {
            assert_eq!(&got_rows, base, "width={width} must match W=1");
        } else {
            baseline_rows = Some(got_rows);
        }

        let load = |n: &AtomicUsize| n.load(AtomicOrdering::Relaxed);
        assert_eq!(load(&stats.in_flight_workers), 0);
        assert_eq!(load(&stats.phase_b_predicate_pushed), 1, "keeps pruning");
        assert!(load(&stats.prepared_tiles) > 0);
        assert_eq!(load(&stats.phase_b_granules_pruned), 0, "hit in each");
        assert!(load(&stats.phase_b_granules_matched) >= 8, "all decode");
        let received = load(&stats.phase_b_rows_received);
        let rejected = load(&stats.rows_rejected_on_fixed_key);
        assert!(received - rejected <= 64, "only primary hits pass the lane");
        assert!(load(&stats.secondary_probes) <= 64);
        max_peak_concurrent = max_peak_concurrent.max(load(&stats.peak_concurrent_workers));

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
        write_vortex_part(
            &store,
            &session,
            &format!("ulim_oom/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }

    for (label, pool_bytes) in [("phase_a_64b", 64_usize), ("phase_b_8kib", 8 * 1024)] {
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(pool_bytes),
        );
        let ctx = register_vortex_table_ctx(
            Arc::clone(&store),
            session.clone(),
            Arc::clone(&schema),
            ("memory://ulim-oom/", "memory://ulim-oom/ulim_oom/", "t"),
            SessionConfig::new().with_target_partitions(2),
            Some(tight_pool),
        );
        let exec = plan_fused_unordered_limit(
            &ctx,
            "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2",
        )
        .await;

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

/// Class D proof: in-flight cancellation via attempt `CancellationToken`
/// while Phase B workers are paused inside real object-store I/O with live
/// reservations exercises the production `tokio::select!` cancellation
/// path, aborts and drains all workers, and settles `MemoryPool` to 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn unordered_limit_cancellation_drains_workers_and_settles_to_zero() {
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
        write_vortex_part(
            &store,
            &session,
            &format!("ulim_cancel/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }

    let cancel = CancellationToken::new();
    let grant = crate::attempt::ExecutionAttempt::new(cancel.clone());
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
    );
    let bound_task_ctx = crate::attempt::bind_test_attempt(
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
                .with_schema(schema),
        )
        .expect("table"),
    );
    ctx.register_table("t", table).expect("register");
    let exec = plan_fused_unordered_limit(
        &ctx,
        "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2",
    )
    .await;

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
    assert!(pool.reserved() > 0);
    cancel.cancel();

    let res = exec_handle.await.expect("join exec handle").expect("item");
    assert!(
        res.is_err(),
        "in-flight cancellation must abort FusedUnorderedLimitExec via production select!"
    );
    assert_eq!(pool.reserved(), 0);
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

    let (mut expected_alpha, mut expected_beta, mut expected_gamma) = (0_i64, 0_i64, 0_i64);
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
        write_vortex_part(
            &store,
            &session,
            &format!("pilot_escape/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }

    let mut expected_sorted = vec![
        ((10_i64, "alpha".to_owned()), expected_alpha),
        ((20_i64, "beta".to_owned()), expected_beta),
        ((30_i64, "gamma".to_owned()), expected_gamma),
    ];
    expected_sorted.sort();

    let mut max_peak_concurrent = 0usize;
    for width in [1_usize, 2, 4] {
        let ctx = register_vortex_table_ctx(
            Arc::clone(&store),
            session.clone(),
            Arc::clone(&schema),
            (
                "memory://pilot-esc/",
                "memory://pilot-esc/pilot_escape/",
                "hits",
            ),
            BatchOverlap::config(width),
            None,
        );
        let exec_plan = plan_fused_unordered_limit(
            &ctx,
            "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 10",
        )
        .await;
        let exec = exec_plan
            .downcast_ref::<FusedUnorderedLimitExec>()
            .expect("expected FusedUnorderedLimitExec");

        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("escape stats returned");
        assert_eq!(stats.pilot_morsels_scanned.load(AtomicOrdering::Relaxed), 2);
        assert_eq!(stats.pilot_escaped.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(stats.in_flight_workers.load(AtomicOrdering::Relaxed), 0);
        max_peak_concurrent =
            max_peak_concurrent.max(stats.peak_concurrent_workers.load(AtomicOrdering::Relaxed));

        assert_eq!(extract_sorted_user_phrase_counts(&batch), expected_sorted);
        drop(res);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
    assert!(
        max_peak_concurrent >= 2,
        "pilot escape must execute concurrently across workers (peak_concurrent_workers >= 2), got {max_peak_concurrent}"
    );
}

/// Routes `part-0.vortex` (Phase A pilot) directly to `inner` and
/// routes Phase B parts through `controlled` so concurrent Phase B
/// workers overlap at a `Barrier` and park while holding live memory.
#[derive(Debug)]
struct PhaseBControlledStore {
    /// Underlying store serving planning and Phase A pilot reads.
    inner: Arc<dyn ObjectStore>,
    /// Barrier + park store serving Phase B worker reads.
    controlled: Arc<super::super::test_support::ControlledObjectStore>,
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

/// Proves that dropping an active [`FusedUnorderedLimitExec`] stream while
/// concurrent Phase B workers are overlapped at a real `Barrier` and
/// holding live `FusedReservation`s immediately cancels `worker_cancel` via
/// `CancelOnDropGuard` (WITHOUT cancelling any external parent token),
/// drains all workers, and settles the `MemoryPool` to 0 bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unordered_limit_active_stream_drop_cancels_workers_and_settles_memory_to_zero() {
    use super::super::test_support::ControlledObjectStore;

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
        write_vortex_part(
            &inner,
            &session,
            &format!("ulim_drop/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }

    let plan_ctx = register_vortex_table_ctx(
        Arc::clone(&inner),
        session,
        schema,
        ("memory://ulim-drop/", "memory://ulim-drop/ulim_drop/", "t"),
        SessionConfig::new().with_target_partitions(2),
        None,
    );
    let exec = plan_fused_unordered_limit(
        &plan_ctx,
        "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2",
    )
    .await;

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
    assert!(controlled.peak_active() >= 2);
    assert!(pool.reserved() > 0);

    let _ = drop_tx.send(());
    stream_task.await.expect("join stream drop task");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    while (controlled.current_active() != 0 || pool.reserved() != 0)
        && tokio::time::Instant::now() < deadline
    {
        tokio::task::yield_now().await;
    }
    assert_eq!(controlled.current_active(), 0);
    assert_eq!(pool.reserved(), 0);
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
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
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
        write_vortex_part(
            &inner,
            &session,
            &format!("ulim_sched_oom/part-{idx}.vortex"),
            &batch,
        )
        .await;
    }

    let plan_ctx = register_vortex_table_ctx(
        Arc::clone(&inner),
        session,
        schema,
        (
            "memory://ulim-sched-oom/",
            "memory://ulim-sched-oom/ulim_sched_oom/",
            "t",
        ),
        SessionConfig::new().with_target_partitions(4),
        None,
    );
    let fused = plan_fused_unordered_limit(
        &plan_ctx,
        "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2",
    )
    .await;

    let tight_pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(256),
    );
    let controlled = Arc::new(
        crate::fused::test_support::ControlledObjectStore::with_overlap_barrier(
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

    let res = datafusion::physical_plan::collect(fused, exec_ctx.task_ctx()).await;
    assert!(
        matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
        "expected ResourcesExhausted on scheduling pre-admission, got {res:?}"
    );
    assert_eq!(controlled.peak_active(), 0);
    assert_eq!(tight_pool.reserved(), 0);
}

/// Verifies direct ConstantArray expansion pre-admission refuses under a tight
/// 128 KiB pool before `execute_arrow` and reconciles under a 16 MiB pool.
fn assert_direct_constant_expansion_pre_admission(schema: &SchemaRef) {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::ConstantArray;
    use vortex::scalar::Scalar;

    use crate::fused::test_support::PeakTrackingPool;
    use crate::vortex_scan::oracle_vortex_session;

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
    assert!(struct_arr.nbytes() < 32 * 1024);

    let est =
        estimate_scan_batch_decoded_bytes(&VortexScanBatch::Vortex(struct_arr.clone()), schema);
    assert!(est >= rows * 16 * 1024);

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
            schema,
            &mut ctx,
            &mut res,
            0,
        )
        .expect_err("expansion-heavy Vortex batch must be refused BEFORE execute_arrow");
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(execute_arrow_entries(), 0);
        assert!(tight_pool.peak_reserved() <= tight_limit);
    }
    assert_eq!(tight_pool.reserved(), 0);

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
            schema,
            &mut ctx,
            &mut res,
            base,
        )
        .expect("generous pool admission")
        .expect("non-empty batch");
        assert!(execute_arrow_entries() > 0);
        assert_eq!(actual_bytes, rb.get_array_memory_size());
        assert_eq!(res.reserved(), base + actual_bytes);
    }
    assert_eq!(gen_pool.reserved(), 0);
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
    use crate::fused::test_support::PeakTrackingPool;
    use crate::vortex_scan::oracle_vortex_session;
    use object_store::ObjectStoreExt as _;

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    assert_direct_constant_expansion_pre_admission(&schema);

    let session = oracle_vortex_session();
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let ids: Vec<i64> = (0..64_i64).collect();
    let phrases: Vec<String> = (0..64).map(|_| "A".repeat(32 * 1024)).collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(phrases)),
        ],
    )
    .expect("batch");
    let path_str = "ulim_exp_oom/part-0.vortex";
    write_vortex_part(&inner, &session, path_str, &batch).await;
    let meta = inner.head(&ObjPath::from(path_str)).await.expect("head");
    assert!(meta.size < 64 * 1024);

    let plan_ctx = register_vortex_table_ctx(
        Arc::clone(&inner),
        session,
        schema,
        (
            "memory://ulim-exp-oom/",
            "memory://ulim-exp-oom/ulim_exp_oom/",
            "t",
        ),
        SessionConfig::new().with_target_partitions(1),
        None,
    );
    let fused = plan_fused_unordered_limit(
        &plan_ctx,
        "SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2",
    )
    .await;

    let e2e_limit = 128 * 1024_usize;
    let e2e_pool = Arc::new(PeakTrackingPool::new(Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(e2e_limit),
    )));
    let exec_runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::clone(&e2e_pool) as Arc<dyn MemoryPool>)
        .build_arc()
        .expect("exec runtime");
    exec_runtime.register_object_store(&Url::parse("memory://ulim-exp-oom/").expect("url"), inner);
    let exec_ctx = SessionContext::new_with_config_rt(
        SessionConfig::new().with_target_partitions(1),
        exec_runtime,
    );

    let res = datafusion::physical_plan::collect(fused, exec_ctx.task_ctx()).await;
    assert!(matches!(res, Err(DataFusionError::ResourcesExhausted(_))));
    assert!(e2e_pool.peak_reserved() <= e2e_limit);
    assert_eq!(e2e_pool.reserved(), 0);
}

/// Builds a skewed `(user_id, search_phrase)` Vortex [`StructArray`] whose
/// dictionary entry 0 is 4 KiB and entries `1..256` are 1 byte.
fn build_skewed_dict_struct(rows: usize, stride: usize) -> VortexArrayRef {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{ConstantArray, DictArray, PrimitiveArray, VarBinViewArray};
    use vortex::buffer::Buffer;
    use vortex::scalar::Scalar;

    let mut dict_entries: Vec<String> = Vec::with_capacity(256);
    dict_entries.push("W".repeat(4096));
    for _ in 1..256 {
        dict_entries.push("x".to_owned());
    }
    let dict_values = VarBinViewArray::from_iter_str(dict_entries).into_array();
    let codes: Vec<u16> = (0..rows)
        .map(|i| {
            if i % stride == 0 {
                u16::try_from(i / stride).expect("code fits in u16")
            } else {
                0_u16
            }
        })
        .collect();
    let codes_arr = PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable).into_array();
    let dict_col = DictArray::try_new(codes_arr, dict_values)
        .expect("skewed dict array")
        .into_array();
    let id_col = ConstantArray::new(Scalar::from(1_i64), rows).into_array();
    StructArray::try_new(
        ["user_id", "search_phrase"].into(),
        vec![id_col, dict_col],
        rows,
        Validity::NonNullable,
    )
    .expect("skewed struct array")
    .into_array()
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
    use crate::fused::test_support::PeakTrackingPool;
    use crate::vortex_scan::oracle_vortex_session;

    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, false),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let rows = 65_536_usize;
    let struct_arr = build_skewed_dict_struct(rows, 256);

    let est =
        estimate_scan_batch_decoded_bytes(&VortexScanBatch::Vortex(struct_arr.clone()), &schema);
    assert!(est >= rows * 4096);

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
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(execute_arrow_entries(), 0);
        assert!(tight_pool.peak_reserved() <= tight_limit);
    }
    assert_eq!(tight_pool.reserved(), 0);

    let ctrl_struct = build_skewed_dict_struct(512, 64);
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
        assert_eq!(execute_arrow_entries(), 1);
        assert_eq!(actual_bytes, rb.get_array_memory_size());
        assert_eq!(res.reserved(), actual_bytes);
    }
    assert_eq!(gen_pool.reserved(), 0);
}

/// Writes 5 Vortex files for the Q17 NULL-key Phase-B pushdown test, returning
/// the sorted ground-truth `(Option<user_id>, search_phrase, count)` rows.
async fn write_q17_null_pushdown_fixture(
    store: &Arc<dyn ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
) -> Vec<(Option<i64>, String, i64)> {
    let (mut expected_null, mut expected_42) = (0_i64, 0_i64);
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
            users.push(Some(42));
            phrases.push("other_phrase".to_owned());
        }
        while users.len() < 2048 {
            let idx = i64::try_from(users.len()).expect("fits i64");
            users.push(Some(100_000 + part * 10_000 + idx));
            phrases.push(format!("miss_{part}_{idx}"));
        }
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        write_vortex_part(
            store,
            session,
            &format!("q17_null_pushdown/part-{part}.vortex"),
            &batch,
        )
        .await;
    }
    let mut expected = vec![
        (None, "null_phrase".to_owned(), expected_null),
        (Some(42), "hit_phrase".to_owned(), expected_42),
    ];
    expected.sort();
    expected
}

/// Verifies Q17 Phase-B primary-key `IN (...)` pushdown skips non-matching
/// files/granules in `VortexSource` while the prepared lane probes strings
/// only for primary hits and `NULL` primary keys, counts stay exact across
/// files, and `NULL` primary keys stay distinct groups (`IS NULL OR IN`).
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unordered_limit_phase_b_pushdown_skips_non_matching_files_and_preserves_null_keys() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        field_with_id("user_id", "1"),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let expected = write_q17_null_pushdown_fixture(&store, &session, &schema).await;

    let ctx = register_vortex_table_ctx(
        store,
        session,
        schema,
        (
            "memory://q17-null/",
            "memory://q17-null/q17_null_pushdown/",
            "hits",
        ),
        SessionConfig::new().with_target_partitions(2),
        None,
    );
    let exec_plan = plan_fused_unordered_limit(
        &ctx,
        "SELECT user_id, search_phrase, COUNT(*) AS c FROM hits GROUP BY user_id, search_phrase LIMIT 2",
    )
    .await;
    let exec = exec_plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .expect("expected FusedUnorderedLimitExec");

    let metrics = ExecutionPlanMetricsSet::new();
    let (batch, res, stats) =
        execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
            .await
            .expect("execute");
    let stats = stats.expect("Phase B stats");

    let load = |n: &AtomicUsize| n.load(AtomicOrdering::Relaxed);
    assert_eq!(load(&stats.phase_b_predicate_pushed), 1);
    let pruned = load(&stats.phase_b_granules_pruned);
    assert!(pruned > 0, "non-matching granules skipped before decode");
    let received = load(&stats.phase_b_rows_received);
    let rejected = load(&stats.rows_rejected_on_fixed_key);
    assert!(
        received - rejected <= 24,
        "only key-42 and NULL rows pass the lane: received {received}, rejected {rejected}"
    );
    assert!(stats.secondary_probes.load(AtomicOrdering::Relaxed) <= 24);
    assert_eq!(batch.num_rows(), 2);

    assert_eq!(nullable_user_phrase_counts(&batch), expected);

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

/// One test file: `(path, rows, access_ranges)`.
type PhaseBFile<'a> = (&'a str, u64, Option<Vec<std::ops::Range<u64>>>);

/// Builds a one-group scan config over `(path, rows, access_ranges)` files
/// with exact row counts (`None` ranges cover the whole file), plus a
/// production scheduler with `workers` slots.
fn phase_b_scheduler(
    files: &[PhaseBFile<'_>],
    workers: usize,
) -> (Arc<MorselScheduler>, FileScanConfig, FusedReservation) {
    use datafusion::common::stats::{Precision, Statistics};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::object_store::ObjectStoreUrl;
    let part_files = files
        .iter()
        .map(|(path, rows, ranges)| {
            let mut pf = PartitionedFile::new(*path, rows * 8);
            pf.statistics = Some(Arc::new(Statistics {
                num_rows: Precision::Exact(usize::try_from(*rows).expect("rows")),
                total_byte_size: Precision::Absent,
                column_statistics: Vec::new(),
            }));
            let plan = vortex_datafusion::VortexAccessPlan::default();
            pf.extensions.insert(match ranges {
                Some(ranges) => plan.with_row_ranges(ranges.clone()),
                None => plan.with_row_range(0..*rows),
            });
            pf
        })
        .collect::<Vec<_>>();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "user_id",
        DataType::Int64,
        true,
    )]));
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let source = Arc::new(VortexSource::new(schema.into(), session));
    let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
        .with_file_group(FileGroup::new(part_files))
        .build();
    let pool: Arc<dyn MemoryPool> = Arc::new(
        datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20),
    );
    let mut res = FusedReservation::new("phase_b_scheduler", &pool);
    let sched = MorselScheduler::try_new_reserved(&config, workers, 0, &mut res).expect("sched");
    (Arc::new(sched), config, res)
}

/// Drains every Phase B span worker 0 claims, as `(location, row_range)`.
fn drain_phase_b_spans(sched: &Arc<MorselScheduler>) -> Vec<(String, std::ops::Range<u64>)> {
    let mut claim = None;
    let mut spans = Vec::new();
    while let Some(m) = workers::next_phase_b_morsel(sched, 0, &mut claim) {
        let rows = m
            .file
            .extensions
            .get::<vortex_datafusion::VortexAccessPlan>()
            .and_then(vortex_datafusion::VortexAccessPlan::row_range)
            .expect("row-range morsel");
        spans.push((m.file.object_meta.location.as_ref().to_owned(), rows));
    }
    spans
}

/// Exact `user_id` file statistics with `nulls` nulls over `[min, max]`.
fn user_id_stats(min: i64, max: i64, nulls: Option<u32>, exact: bool) -> GranuleStats {
    GranuleStats {
        row_range: (0, 0),
        min: Some(StatScalar::I64(min)),
        max: Some(StatScalar::I64(max)),
        non_null: None,
        null_count: nulls,
        nan_count: Some(0),
        sum_i128: None,
        sum_overflow: false,
        dict_code_range: None,
        exact,
    }
}

/// Builds a single-column `user_id` matcher over `config` from `keys`.
fn user_id_matcher(keys: &[Option<i64>], config: &FileScanConfig) -> LockedGroupMatcher {
    let keys = keys
        .iter()
        .map(|k| vec![k.map_or(CompositeKeyVal::Null, CompositeKeyVal::Int64)])
        .collect();
    LockedGroupMatcher::new(vec![(0, DataType::Int64)], keys, config)
}

/// Phase B claims many adjacent granules of one file per open and proves the
/// file's statistics once, where granule-at-a-time claiming opened (and
/// re-proved) every granule.
#[tokio::test]
async fn phase_b_coalesces_adjacent_granules_and_proves_each_file_once() {
    let rows = 1_048_576_u64;
    let files = [("hits/a.vortex", rows, None)];
    let (granule_sched, _, _res0) = phase_b_scheduler(&files, 2);
    let mut granule_opens = 0_usize;
    while granule_sched.next_for_worker(0).is_some() {
        granule_opens += 1;
    }
    let (sched, config, _res) = phase_b_scheduler(&files, 2);
    let spans = drain_phase_b_spans(&sched);
    let covered: u64 = spans.iter().map(|(_, r)| r.end - r.start).sum();
    assert_eq!(covered, rows, "every row claimed exactly once");
    assert!(
        spans.len() * 16 <= granule_opens,
        "coalesced opens {} vs granule opens {granule_opens}",
        spans.len()
    );

    let matcher = user_id_matcher(&[Some(5)], &config);
    let stats = user_id_stats(100, 200, Some(0), true);
    for (location, _) in &spans {
        assert!(matcher.excludes_file(location, |f| Some(f.excludes_stats(&stats, rows))));
    }
    assert_eq!(matcher.census.evaluations.load(AtomicOrdering::Relaxed), 1);
}

/// Non-contiguous access ranges of one file are never merged across the gap.
#[tokio::test]
async fn phase_b_keeps_non_contiguous_ranges_separate() {
    let ranges = vec![0..100_000_u64, 400_000..500_000];
    let files = [("hits/b.vortex", 1_000_000, Some(ranges.clone()))];
    let (sched, _, _res) = phase_b_scheduler(&files, 4);
    let spans = drain_phase_b_spans(&sched);
    for (_, span) in &spans {
        assert!(
            ranges
                .iter()
                .any(|r| r.start <= span.start && span.end <= r.end),
            "span {span:?} crosses a gap between access ranges"
        );
    }
    let covered: u64 = spans.iter().map(|(_, r)| r.end - r.start).sum();
    assert_eq!(covered, 200_000);
    assert!(spans.len() >= 2, "each access range yields its own span");
}

/// Unresolvable or inexact statistics retain the file; unresolved files are
/// re-decided on the next span instead of being cached as retained.
#[tokio::test]
async fn phase_b_census_retains_files_without_usable_stats() {
    let files = [("hits/c.vortex", 10_000, None)];
    let (_, config, _res) = phase_b_scheduler(&files, 1);
    let matcher = user_id_matcher(&[Some(5)], &config);
    let mut attempts = 0;
    for _ in 0..3 {
        assert!(!matcher.excludes_file("hits/c.vortex", |_| {
            attempts += 1;
            None
        }));
    }
    assert_eq!(attempts, 3, "unresolved files are retried");
    assert_eq!(matcher.census.evaluations.load(AtomicOrdering::Relaxed), 0);

    let filter = matcher.primary_fixed.as_ref().expect("primary filter");
    assert!(!filter.excludes_stats(&user_id_stats(100, 200, Some(0), false), 10_000));
    assert!(!filter.excludes_stats(&user_id_stats(100, 200, None, true), 10_000));
    assert!(!filter.excludes_stats(&user_id_stats(1, 200, Some(0), true), 10_000));
    assert!(!matcher.excludes_file("hits/unknown.vortex", |_| Some(true)));
}

/// A locked group with a `NULL` primary key retains files holding nulls and
/// only excludes out-of-range files proven null-free.
#[tokio::test]
async fn phase_b_census_respects_null_locked_groups() {
    let files = [("hits/d.vortex", 10_000, None)];
    let (_, config, _res) = phase_b_scheduler(&files, 1);
    let with_null = user_id_matcher(&[Some(5), None], &config);
    let filter = with_null.primary_fixed.as_ref().expect("primary filter");
    assert!(!filter.excludes_stats(&user_id_stats(100, 200, Some(3), true), 10_000));
    assert!(filter.excludes_stats(&user_id_stats(100, 200, Some(0), true), 10_000));
    assert!(!filter.excludes_stats(&user_id_stats(0, 0, Some(10_000), true), 10_000));

    let non_null = user_id_matcher(&[Some(5)], &config);
    let filter = non_null.primary_fixed.as_ref().expect("primary filter");
    assert!(filter.excludes_stats(&user_id_stats(0, 0, Some(10_000), true), 10_000));
    assert!(filter.excludes_stats(&user_id_stats(100, 200, Some(3), true), 10_000));
}

/// Decisions belong to one locked predicate: a matcher for different locked
/// keys re-decides the same file instead of reusing the earlier exclusion.
#[tokio::test]
async fn phase_b_census_is_rebuilt_for_a_changed_locked_predicate() {
    let files = [("hits/e.vortex", 10_000, None)];
    let (_, config, _res) = phase_b_scheduler(&files, 1);
    let stats = user_id_stats(100, 200, Some(0), true);
    let decide = |f: &PrimaryFixedFilter| Some(f.excludes_stats(&stats, 10_000));

    let first = user_id_matcher(&[Some(5)], &config);
    assert!(first.excludes_file("hits/e.vortex", decide));
    assert!(first.excludes_file("hits/e.vortex", |_| unreachable!("cached verdict")));

    let changed = user_id_matcher(&[Some(150)], &config);
    assert!(!changed.excludes_file("hits/e.vortex", decide));
    assert_eq!(changed.census.evaluations.load(AtomicOrdering::Relaxed), 1);
}

/// Writes three `multi/part-*.vortex` files of `rows_per_file` rows where
/// every 1000th row is `(7, "hit")`, the next is `(NULL, "hit")`, and all
/// other rows are unique groups.
async fn write_recurring_group_parts(
    store: &Arc<dyn ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &SchemaRef,
    rows_per_file: i64,
) {
    for part in 0..3_i64 {
        let users: Vec<Option<i64>> = (0..rows_per_file)
            .map(|i| match i % 1000 {
                0 => Some(7),
                1 => None,
                _ => Some(100_000 + part * rows_per_file + i),
            })
            .collect();
        let phrases: Vec<String> = (0..rows_per_file)
            .map(|i| {
                if i % 1000 < 2 {
                    "hit".to_owned()
                } else {
                    format!("m{i}")
                }
            })
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        write_vortex_part(store, session, &format!("multi/part-{part}.vortex"), &batch).await;
    }
}

/// Locked groups whose rows recur in every granule of every file are counted
/// exactly once across the pilot remainder and coalesced Phase B claims.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn phase_b_counts_exactly_across_pilot_and_coalesced_claims() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let rows_per_file = 5 * 8192_i64;
    write_recurring_group_parts(&store, &session, &schema, rows_per_file).await;
    let per_key = 3 * ((rows_per_file + 999) / 1000);
    for width in [1_usize, 4] {
        let ctx = register_vortex_table_ctx(
            Arc::clone(&store),
            session.clone(),
            Arc::clone(&schema),
            ("memory://multi/", "memory://multi/multi/", "hits"),
            SessionConfig::new().with_target_partitions(width),
            None,
        );
        let plan = plan_fused_unordered_limit(
            &ctx,
            "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2",
        )
        .await;
        let exec = plan
            .downcast_ref::<FusedUnorderedLimitExec>()
            .expect("exec");
        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, _) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let users = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("u");
        let counts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("c");
        let mut got: Vec<(Option<i64>, i64)> = (0..batch.num_rows())
            .map(|r| (users.is_valid(r).then(|| users.value(r)), counts.value(r)))
            .collect();
        got.sort_unstable();
        assert_eq!(
            got,
            vec![(None, per_key), (Some(7), per_key)],
            "width={width}"
        );
        drop(res);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}

/// Builds an `Int64` field carrying Iceberg `PARQUET:field_id` `id`.
///
/// Listing-table files are never resident in the opened-file cache, so a
/// primary column with a field id makes the zone walk decline and pins the
/// Phase B completion path that cold Iceberg scans take.
fn field_with_id(name: &str, id: &str) -> Field {
    Field::new(name, DataType::Int64, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        id.to_owned(),
    )]))
}

/// The census resolves the primary column by stable field id: a renamed
/// column still reads its own statistics, while a file whose reused name is
/// bound to a different field id is retained instead of pruned by that other
/// column's statistics.
#[tokio::test]
async fn phase_b_census_retains_files_whose_reused_name_has_another_field_id() {
    let table_field = field_with_id("user_id", "7");
    let reused = Schema::new(vec![field_with_id("user_id", "3")]);
    let renamed = Schema::new(vec![field_with_id("uid", "7")]);
    assert_eq!(workers::file_column_name(&table_field, &reused), None);
    assert_eq!(
        workers::file_column_name(&table_field, &renamed),
        Some("uid")
    );
    let unversioned = Field::new("user_id", DataType::Int64, true);
    assert_eq!(
        workers::file_column_name(&unversioned, &reused),
        Some("user_id")
    );

    let files = [("hits/reused.vortex", 10_000, None)];
    let (_, config, _res) = phase_b_scheduler(&files, 1);
    let matcher = user_id_matcher(&[Some(5)], &config);
    let filter = matcher.primary_fixed.as_ref().expect("primary filter");
    let other_column_stats = user_id_stats(100, 200, Some(0), true);
    assert!(filter.excludes_stats(&other_column_stats, 10_000));
    assert!(!matcher.excludes_file("hits/reused.vortex", |f| {
        workers::file_column_name(&table_field, &reused).map_or(Some(false), |_| {
            Some(f.excludes_stats(&other_column_stats, 10_000))
        })
    }));
}

/// Lane narrowing keeps exactly the locked values representable in the tile
/// width and marks every row equal to one of them, including repeats.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[test]
fn lane_keys_narrow_to_tile_width_and_mark_exact_hits() {
    let keys = |vals: &[i64]| -> Vec<Vec<CompositeKeyVal>> {
        vals.iter()
            .map(|&v| vec![CompositeKeyVal::Int64(v)])
            .collect()
    };
    let signed = build_primary_fixed_filter(0, 0, &DataType::Int8, &keys(&[5, 300, -3]));
    let lane = workers::LaneKeys::<i8>::narrow(&signed).expect("small set narrows");
    let mut hits = [true; 6];
    lane.mark_hits(&[5, -3, 44, 5, i8::MIN], &mut hits);
    assert_eq!(hits, [true, true, false, true, false, true]);

    let unsigned = build_primary_fixed_filter(
        0,
        0,
        &DataType::UInt8,
        &[
            vec![CompositeKeyVal::UInt64(255)],
            vec![CompositeKeyVal::UInt64(256)],
            vec![CompositeKeyVal::Null],
        ],
    );
    let lane = workers::LaneKeys::<u8>::narrow(&unsigned).expect("small set narrows");
    let mut hits = [false; 3];
    lane.mark_hits(&[255, 0, 0], &mut hits);
    assert_eq!(
        hits,
        [true, false, false],
        "256 and NULL never match a u8 value"
    );

    let wide: Vec<i64> = (0..=i64::try_from(LINEAR_PRIMARY_FILTER_MAX).expect("fits")).collect();
    let large = build_primary_fixed_filter(0, 0, &DataType::Int64, &keys(&wide));
    assert!(workers::LaneKeys::<i64>::narrow(&large).is_none());
}

/// Writes three `lanes/part-*.vortex` files repeating the same 60 users
/// (every tenth user under two phrases), a `NULL` user, and unique filler,
/// plus a fourth whose users all lie above every other file's, returning
/// exact counts for every group of the first three.
///
/// # Panics
///
/// Panics if a part batch cannot be built or written.
async fn write_lane_sweep_parts(
    store: &Arc<dyn ObjectStore>,
    session: &vortex::session::VortexSession,
    schema: &SchemaRef,
) -> HashMap<(Option<i64>, String), i64> {
    let mut truth: HashMap<(Option<i64>, String), i64> = HashMap::new();
    for part in 0..3_i64 {
        let mut rows: Vec<(Option<i64>, String)> = Vec::with_capacity(2048);
        for u in 0..60_i64 {
            rows.push((Some(u), format!("p{u}")));
            if u % 10 == 0 {
                rows.push((Some(u), "alt".to_owned()));
            }
        }
        rows.push((None, "nul".to_owned()));
        for i in 0..1800_i64 {
            rows.push((Some(1_000_000 + part * 10_000 + i), format!("m{i}")));
        }
        for row in &rows {
            *truth.entry(row.clone()).or_default() += 1;
        }
        let (users, phrases): (Vec<Option<i64>>, Vec<String>) = rows.into_iter().unzip();
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(users)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        write_vortex_part(store, session, &format!("lanes/part-{part}.vortex"), &batch).await;
    }
    let users = Int64Array::from_iter_values(2_000_000..2_001_800);
    let phrases = StringArray::from_iter_values((0..1800).map(|i| format!("d{i}")));
    let batch = RecordBatch::try_new(Arc::clone(schema), vec![Arc::new(users), Arc::new(phrases)])
        .expect("disjoint batch");
    write_vortex_part(store, session, "lanes/part-3.vortex", &batch).await;
    truth
}

/// Phase B must push every locked primary set into the scan and then test
/// it in prepared tiles through the branchless lane (at most
/// [`LINEAR_PRIMARY_FILTER_MAX`] users, `LIMIT 10`) or the hashed lookup (more,
/// `LIMIT 50`), emitting distinct complete groups with exact counts summed
/// across the three mixed files, including users locked under two phrases.
/// Both lanes consume prepared tiles and probe secondaries for hits while
/// the pushed predicate leaves them no unlocked row to reject, and a fourth
/// file whose users are provably disjoint from every locked key is pruned by
/// the source before any of its rows is received.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase_b_lane_and_pushdown_count_locked_groups_exactly() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        field_with_id("user_id", "1"),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let truth = write_lane_sweep_parts(&store, &session, &schema).await;
    for (limit, hashed) in [(10_usize, false), (50, true)] {
        let ctx = register_vortex_table_ctx(
            Arc::clone(&store),
            session.clone(),
            Arc::clone(&schema),
            ("memory://lanes/", "memory://lanes/lanes/", "hits"),
            SessionConfig::new().with_target_partitions(2),
            None,
        );
        let sql = format!(
            "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT {limit}"
        );
        let plan = plan_fused_unordered_limit(&ctx, &sql).await;
        let exec = plan
            .downcast_ref::<FusedUnorderedLimitExec>()
            .expect("exec");
        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("Phase B executed");
        let rows = nullable_user_phrase_counts(&batch);
        let groups: std::collections::HashSet<_> = rows
            .iter()
            .map(|(user, phrase, _)| (*user, phrase))
            .collect();
        assert_eq!(
            (rows.len(), groups.len()),
            (limit, limit),
            "distinct groups"
        );
        let users: std::collections::HashSet<_> = rows.iter().filter_map(|r| r.0).collect();
        assert_eq!(
            users.len() > LINEAR_PRIMARY_FILTER_MAX,
            hashed,
            "limit={limit}"
        );
        assert!(
            rows.iter().any(|r| r.2 == 3),
            "a locked group spans all files"
        );
        for (user, phrase, count) in rows {
            let key = (user, phrase);
            assert_eq!(Some(&count), truth.get(&key), "limit={limit} {key:?}");
        }
        let load = |n: &AtomicUsize| n.load(AtomicOrdering::Relaxed);
        assert_eq!(load(&stats.phase_b_predicate_pushed), 1);
        assert!(load(&stats.prepared_tiles) > 0);
        assert_eq!(
            load(&stats.rows_rejected_on_fixed_key),
            0,
            "source filters rows"
        );
        assert!(load(&stats.secondary_probes) > 0, "limit={limit}");
        let pruned = load(&stats.phase_b_granules_pruned);
        assert!(pruned > 0, "limit={limit}: disjoint file pruned pre-decode");
        drop(res);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}

/// When the pool refuses the Phase B pushdown predicate, the source prunes
/// no granule and the prepared-tile lane alone rejects every unlocked row it
/// receives, so the counts stay exact without the pushed filter.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase_b_refused_pushdown_rejects_unlocked_rows_in_the_lane() {
    use super::super::test_support::PeakTrackingPool;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        field_with_id("user_id", "1"),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    let truth = write_lane_sweep_parts(&store, &session, &schema).await;
    let pool = PeakTrackingPool::new(Arc::new(GreedyMemoryPool::new(1 << 30)))
        .with_consumer_cap("FusedUnorderedLimitExec[phase_b_pushdown]", 0);
    let ctx = register_vortex_table_ctx(
        store,
        session,
        schema,
        ("memory://lanes/", "memory://lanes/lanes/", "hits"),
        SessionConfig::new().with_target_partitions(2),
        Some(Arc::new(pool)),
    );
    let sql = "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 10";
    let plan = plan_fused_unordered_limit(&ctx, sql).await;
    let exec = plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .expect("exec");
    let metrics = ExecutionPlanMetricsSet::new();
    let (batch, res, stats) =
        execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
            .await
            .expect("execute");
    let stats = stats.expect("Phase B executed");
    let rows = nullable_user_phrase_counts(&batch);
    assert_eq!(rows.len(), 10);
    for (user, phrase, count) in rows {
        let key = (user, phrase);
        assert_eq!(Some(&count), truth.get(&key), "{key:?}");
    }
    let load = |n: &AtomicUsize| n.load(AtomicOrdering::Relaxed);
    assert_eq!(load(&stats.phase_b_predicate_pushed), 0, "pool refused it");
    assert_eq!(load(&stats.phase_b_granules_pruned), 0, "no predicate");
    let rejected = load(&stats.rows_rejected_on_fixed_key);
    assert!(rejected > 0, "the lane rejects unlocked rows");
    assert!(rejected < load(&stats.phase_b_rows_received));
    drop(res);
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
}

/// The Phase B pushdown predicate is admitted before any literal is built
/// and declined when the pool refuses it, leaving nothing charged so the
/// exact matcher runs alone; an admitted predicate holds its charge until the
/// pushed source and its reservation drop.
///
/// # Panics
///
/// Panics if fixture setup fails or a charge or pushdown verdict differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase_b_pushdown_admits_predicate_or_declines_on_refusal() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let session =
        crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
    let schema = Arc::new(Schema::new(vec![
        Field::new("user_id", DataType::Int64, true),
        Field::new("search_phrase", DataType::Utf8, false),
    ]));
    write_q17_null_pushdown_fixture(&store, &session, &schema).await;
    let ctx = register_vortex_table_ctx(
        store,
        session,
        schema,
        (
            "memory://q17-null/",
            "memory://q17-null/q17_null_pushdown/",
            "hits",
        ),
        SessionConfig::new().with_target_partitions(2),
        None,
    );
    let sql =
        "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2";
    let plan = plan_fused_unordered_limit(&ctx, sql).await;
    let exec = plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .expect("exec");
    let matcher = user_id_matcher(&[Some(42), Some(7), None], &exec.spec.file_scan_config);
    let filter = matcher.primary_fixed.as_ref().expect("primary filter");
    let cancel = CancellationToken::new();
    let charge = pushdown_predicate_bytes(2);
    let tight: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge - 1));
    assert!(build_phase_b_primary_pushdown(&exec.spec, filter, &cancel, &tight).is_none());
    assert_eq!(tight.reserved(), 0);
    let exact: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(charge));
    let pushed = build_phase_b_primary_pushdown(&exec.spec, filter, &cancel, &exact);
    assert_eq!(exact.reserved(), charge);
    drop(pushed.expect("pushed"));
    assert_eq!(exact.reserved(), 0);
}

/// A secondary span charges nothing until a row hits: a probe without
/// candidates peels nothing, a refused peel leaves the span unpeeled and
/// counts nothing, and an admitted peel decodes the sliced secondary column
/// across its chunk boundary, counts the hit, and holds its charge until the
/// span drops, which releases every byte.
///
/// # Panics
///
/// Panics if fixture construction fails or an assertion does not hold.
#[tokio::test]
async fn lazy_secondary_span_admits_peel_only_on_hit_and_releases_on_drop() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::{ChunkedArray, PrimitiveArray};
    use vortex::dtype::FieldNames;

    let (_, config, _res) = phase_b_scheduler(&[("hits/s.vortex", 8, None)], 1);
    let keys = vec![vec![CompositeKeyVal::Int64(1), CompositeKeyVal::Int64(13)]];
    let cols = vec![(0, DataType::Int64), (1, DataType::Int64)];
    let matcher = LockedGroupMatcher::new(cols, keys, &config);
    let prim = |v: Vec<i64>| PrimitiveArray::from_iter(v).into_array();
    let secondary = ChunkedArray::try_new(
        vec![prim((10..14).collect()), prim((14..18).collect())],
        prim(vec![0]).dtype().clone(),
    )
    .expect("chunked")
    .into_array();
    let leaf = StructArray::try_new(
        FieldNames::from(["user_id", "phrase"]),
        vec![prim(vec![1; 8]), secondary],
        8,
        Validity::NonNullable,
    )
    .expect("struct")
    .into_array();
    let big: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let shared = Arc::new(SharedProbeDictCache::new(&big, None, None));
    let mut resolver = SpanProbeDictResolver::new(shared, &big, "test");
    let mut ctx = vortex::session::VortexSession::empty().create_execution_ctx();
    let mut counts = [0_i64];

    let tiny: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8));
    let mut span = LazySecondarySpan::new(&leaf, (2, 5), FusedReservation::new("span", &tiny));
    span.verify_and_count(1, &[], &matcher, &mut counts, &mut resolver, &mut ctx)
        .expect("no candidates");
    assert!(span.segments.is_none());
    let refused = span.verify_and_count(1, &[0], &matcher, &mut counts, &mut resolver, &mut ctx);
    assert!(matches!(
        refused,
        Err(DataFusionError::ResourcesExhausted(_))
    ));
    assert!(span.segments.is_none());
    drop(span);
    assert_eq!((tiny.reserved(), counts), (0, [0]));

    let span_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
    let res = FusedReservation::new("span", &span_pool);
    let mut span = LazySecondarySpan::new(&leaf, (2, 5), res);
    for row in 0..5 {
        span.verify_and_count(row, &[0], &matcher, &mut counts, &mut resolver, &mut ctx)
            .expect("verify");
    }
    assert_eq!(counts, [1], "only phrase 13, span row 1, matches");
    assert_eq!(span.segments.as_ref().map(Vec::len), Some(2));
    assert!(span_pool.reserved() > 0);
    drop(span);
    assert_eq!(span_pool.reserved(), 0);
}

/// Runs `sql` over `ctx` and returns sorted `(Option<i64>, String, i64)` counts.
///
/// # Panics
///
/// Panics if planning, execution, or pool settlement fails.
async fn run_limit_rows(ctx: &SessionContext, sql: &str) -> Vec<(Option<i64>, String, i64)> {
    let plan = plan_fused_unordered_limit(ctx, sql).await;
    let exec = plan
        .downcast_ref::<FusedUnorderedLimitExec>()
        .expect("exec");
    let metrics = ExecutionPlanMetricsSet::new();
    let (batch, res, _) =
        execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
            .await
            .expect("execute");
    let rows = nullable_user_phrase_counts(&batch);
    drop((batch, res));
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    rows
}

/// Verifies route attribution for zone walk (overlapping equal-min granules and
/// recurring last-file group), locked phase B, pilot escape, zero-event disabled
/// isolation, and concurrent span-attributed correlation via a scoped subscriber.
///
/// # Panics
///
/// Panics if any route, counter, count, settlement, or span correlation differs.
#[test]
fn unordered_limit_work_routes_and_disabled_control() {
    use tracing::Instrument as _;
    let cap = crate::fused::top_k_scan::DiagEventCapture::new("bifrost_execution::unordered_limit");
    let handle = cap.handle();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    tracing::subscriber::with_default(cap, || {
        rt.block_on(async {
            let session = crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
            let mk_ctx = |store: Arc<dyn ObjectStore>, dir: &str, nullable: bool| {
                let schema = Arc::new(Schema::new(vec![
                    Field::new("user_id", DataType::Int64, nullable),
                    Field::new("search_phrase", DataType::Utf8, false),
                ]));
                register_vortex_table_ctx(store, session.clone(), schema, (&format!("memory://{dir}/"), &format!("memory://{dir}/multi/"), "hits"), SessionConfig::new().with_target_partitions(2), None)
            };
            // Zone walk: overlapping min=1 across 3 files + high-min file to allow zone ordering.
            let z_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let z_schema = Arc::new(Schema::new(vec![Field::new("user_id", DataType::Int64, false), Field::new("search_phrase", DataType::Utf8, false)]));
            for (p, u) in [(0, vec![1, 2, 3, 4]), (1, vec![1, 5, 6, 7]), (2, vec![1, 8, 9, 10]), (3, vec![50, 51, 52, 53])] {
                let rb = RecordBatch::try_new(Arc::clone(&z_schema), vec![Arc::new(Int64Array::from(u)), Arc::new(StringArray::from(vec!["hit"; 4]))]).expect("rb");
                write_vortex_part(&z_store, &session, &format!("multi/part-{p}.vortex"), &rb).await;
            }
            let z_ctx = mk_ctx(z_store, "zw", false);
            let sql = "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2";
            let off_rows = {
                let _off = tokio::task::spawn_blocking(crate::diagnostics::lock_work_diagnostics_off_for_test).await.expect("off");
                let r = run_limit_rows(&z_ctx, sql).await;
                assert!(handle.take_events().is_empty(), "zero events when disabled");
                r
            };
            // Phase B (reusing write_recurring_group_parts) and pilot escape.
            let p_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let n_schema = Arc::new(Schema::new(vec![Field::new("user_id", DataType::Int64, true), Field::new("search_phrase", DataType::Utf8, false)]));
            write_recurring_group_parts(&p_store, &session, &n_schema, 16_384).await;
            let p_ctx = mk_ctx(p_store, "pb", true);
            let e_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            for p in 0..4 {
                let rb = RecordBatch::try_new(Arc::clone(&n_schema), vec![Arc::new(Int64Array::from(vec![Some(10), Some(20)])), Arc::new(StringArray::from(vec!["a", "b"]))]).expect("rb");
                write_vortex_part(&e_store, &session, &format!("multi/part-{p}.vortex"), &rb).await;
            }
            let e_ctx = mk_ctx(e_store, "esc", true);
            let _on = crate::diagnostics::enable_work_diagnostics_for_test().await;
            let (z_rows, pb_rows, esc_rows) = tokio::join!(
                run_limit_rows(&z_ctx, sql).instrument(tracing::info_span!("req", req_id = 1_u64)),
                run_limit_rows(&p_ctx, sql).instrument(tracing::info_span!("req", req_id = 2_u64)),
                run_limit_rows(&e_ctx, "SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 5").instrument(tracing::info_span!("req", req_id = 3_u64)),
            );
            assert_eq!(off_rows, z_rows);
            assert!(z_rows.iter().any(|r| r.0 == Some(1) && r.2 == 3));
            assert_eq!(pb_rows.iter().find(|r| r.0 == Some(7)).map(|r| r.2), Some(3 * ((16_384 + 999) / 1000)));
            assert_eq!(esc_rows.iter().find(|r| r.0 == Some(10)).map(|r| r.2), Some(4));
            let evs = handle.take_events();
            let by_req = |req: u64| evs.iter().find(|(id, _)| *id == Some(req)).expect("event");
            let num = crate::fused::top_k_scan::DiagEventCapture::field_u64;
            let route = |e| crate::fused::top_k_scan::DiagEventCapture::field_str(e, "route");
            assert_eq!(evs.len(), 3);
            let (z, pb, es) = (by_req(1), by_req(2), by_req(3));
            assert_eq!((route(z), num(z, "empty_scans"), num(z, "decoded_rows")), ("zone_walk", 0, 12));
            assert_eq!(route(pb), "locked_phase_b");
            assert_eq!((num(pb, "pilot_rows"), num(pb, "decoded_rows"), num(pb, "fixed_first_batches"), num(pb, "general_batches")), (16_384, 68, 2, 0));
            assert_eq!((route(es), num(es, "pilot_rows")), ("pilot_escape", 4));
        });
    });
}

/// Verifies `excludes_range` proofs across edge, null, overlap, and cancel cases.
#[test]
fn phase_b_excludes_range_validates_bounds_exactness_nulls_and_cancel() {
    let (_, cfg, _r) = phase_b_scheduler(&[("hits/r.vortex", 24_576, None)], 1);
    let mk = user_id_matcher(&[Some(150)], &cfg);
    let mn = user_id_matcher(&[Some(7), None], &cfg);
    let fk = mk.primary_fixed.as_ref().expect("k");
    let fn_ = mn.primary_fixed.as_ref().expect("n");
    let g = |s, e, lo, hi, n, ex| GranuleStats {
        row_range: (s, e),
        ..user_id_stats(lo, hi, n, ex)
    };
    let ex = |f: &PrimaryFixedFilter, gs: &[GranuleStats], r, n| f.excludes_range(gs, r, n, None);
    let g0 = g(0, 8192, 1000, 2000, Some(0), true);
    let gs = [g0.clone(), g(8192, 16384, 100, 200, Some(0), true)];
    let nul = [g(0, 8192, 1000, 2000, Some(1), true)];
    assert!(ex(fk, &gs, 0..8192, 16384).expect("ok") && ex(fn_, &[g0], 0..8192, 8192).expect("ok"));
    assert!(!ex(fn_, &nul, 0..8192, 8192).expect("ok") && !ex(fk, &[], 0..100, 100).expect("ok"));
    // Partial overlap uses full 8192-row granule count, not 4096.
    for (s, e, lo, hi, n, exact, rs, re, total) in [
        (0, 8192, 100, 200, Some(4096), true, 0, 4096, 8192),
        (0, 8192, 1000, 2000, None, true, 0, 8192, 8192),
        (0, 8192, 1000, 2000, Some(0), false, 0, 8192, 8192),
        (0, 100, 1000, 2000, Some(101), true, 0, 100, 100),
        (200, 100, 1000, 2000, Some(0), true, 100, 200, 300),
        (0, 400, 1000, 2000, Some(0), true, 0, 100, 300),
        (0, 50, 1000, 2000, Some(0), true, 0, 100, 100),
        (0, 8192, 1000, 2000, Some(0), true, 100, 100, 8192),
        (0, 8192, 1000, 2000, Some(0), true, 200, 100, 8192),
        (0, 8192, 1000, 2000, Some(0), true, 0, 9000, 8192),
        (0, 8192, 2000, 1000, Some(0), true, 0, 8192, 8192),
    ] {
        assert!(!ex(fk, &[g(s, e, lo, hi, n, exact)], rs..re, total).expect("ok"));
    }
    let g2 = |s, e| g(s, e, 1000, 2000, Some(0), true);
    let ok = |x: &[GranuleStats], r, n| ex(fk, x, r, n).expect("ok");
    assert!(!ok(&[g2(0, 100), g2(200, 300)], 50..250, 300));
    assert!(!ok(&[g2(0, 100), g2(50, 150)], 0..100, 150));
    assert!(!ok(&gs, 8192..16384, 16384) && !ok(&gs, 4096..12288, 16384));
    let rev = g(0, 8192, 2000, 1000, Some(0), true);
    let uk = [vec![CompositeKeyVal::UInt64(150)]];
    let uf = build_primary_fixed_filter(0, 0, &DataType::UInt64, &uk);
    let (mut ug, c) = (rev.clone(), CancellationToken::new());
    (ug.min, ug.max) = (Some(StatScalar::U64(2000)), Some(StatScalar::U64(1000)));
    assert!(!fk.excludes_stats(&rev, 8192) && !uf.excludes_stats(&ug, 8192));
    assert!(!ex(&uf, &[ug], 0..8192, 8192).expect("ok"));
    let long: Vec<_> = (0..1026).map(|i| g2(i, i + 1)).collect();
    c.cancel();
    assert!(fk.excludes_range(&long, 0..1026, 1026, Some(&c)).is_err());
}

/// Runs one `run_phase_b_worker` pass returning `(counts, opens, scans)`.
/// # Errors
/// Returns [`DataFusionError`] on cancellation, scan, or pool failure.
/// # Panics
/// Panics if lifecycle counters are absent or pool bytes remain after drop.
async fn run_warmed_worker(
    (vx, store, meta): (
        &Arc<VortexSource>,
        &Arc<dyn ObjectStore>,
        &object_store::ObjectMeta,
    ),
    rs: Vec<std::ops::Range<u64>>,
    (key, sch): (Option<i64>, &SchemaRef),
    (init, attempt_cancel): (Option<VortexBatchStream>, Option<CancellationToken>),
) -> DataFusionResult<(Vec<i64>, u64, usize)> {
    use datafusion::common::stats::{Precision::Exact, Statistics};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileScanConfigBuilder as Fsc, FileSource};
    use datafusion::execution::memory_pool::GreedyMemoryPool as Gmp;
    use datafusion::execution::object_store::ObjectStoreUrl;
    let mut file = PartitionedFile::from(meta.clone());
    file.statistics = Some(Arc::new(Statistics {
        num_rows: Exact(57344),
        ..Default::default()
    }));
    file.extensions
        .insert(vortex_datafusion::VortexAccessPlan::default().with_row_ranges(rs));
    let src = Arc::clone(vx) as Arc<dyn FileSource>;
    let fsc = Fsc::new(ObjectStoreUrl::local_filesystem(), src);
    let cfg = Arc::new(fsc.with_file_group(FileGroup::new(vec![file])).build());
    let pool: Arc<dyn MemoryPool> = Arc::new(Gmp::new(64 << 20));
    let mut sr = FusedReservation::new("sched", &pool);
    let sched = Arc::new(MorselScheduler::try_new_reserved(&cfg, 1, 0, &mut sr).expect("s"));
    let cols = vec![(0, DataType::Int64), (1, DataType::Utf8)];
    let k0 = key.map_or(CompositeKeyVal::Null, CompositeKeyVal::Int64);
    let k1 = CompositeKeyVal::Str(if key.is_some() { "hit" } else { "nul" }.into());
    let lk = vec![vec![k0, k1]];
    let matcher = Arc::new(LockedGroupMatcher::new(cols.clone(), lk, &cfg));
    let metrics = ExecutionPlanMetricsSet::new();
    let ctr = |name| MetricBuilder::new(&metrics).counter(name, 0);
    let scans = ctr("scans_built");
    let spec = Arc::new(FusedUnorderedLimitSpec {
        file_scan_config: (*cfg).clone(),
        vortex_source: Arc::clone(vx),
        raw_schema: Arc::clone(sch),
        group_scan_cols: cols,
        limit: 1,
        output_col_map: vec![],
        output_schema: Arc::clone(sch),
        has_filter: false,
    });
    let substrate = UnorderedLimitSubstrateMetrics {
        files_opened: ctr("files_opened"),
        scans_built: scans.clone(),
        segments_scanned: ctr("segments_scanned"),
        bytes_read: ctr("bytes_read"),
    };
    let shared_dicts = Arc::new(SharedProbeDictCache::new(&pool, None, None));
    let shared = Arc::new(PhaseBShared {
        scheduler: sched,
        spec,
        phase_b_source: Arc::clone(vx),
        phase_b_config: cfg,
        _pushdown_res: None,
        matcher,
        object_store: Arc::clone(store),
        shared_dicts,
        pool: Arc::clone(&pool),
        substrate,
        diag_enabled: false,
        attempt_cancel,
    });
    let lc = crate::vortex_scan::scan_lifecycle_counters(vx).expect("lifecycle");
    let before = lc.snapshot().range_schedulings;
    let (cnt, wr, _) = run_phase_b_worker(0, init, None, shared).await?;
    drop((wr, sr));
    assert_eq!(pool.reserved(), 0);
    Ok((cnt, lc.snapshot().range_schedulings - before, scans.value()))
}

/// Real multi-granule Vortex Phase B proof for range exclusion and invariants.
///
/// # Panics
///
/// Panics if a disjoint morsel is scheduled or the final range is miscounted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase_b_range_exclusion_skips_disjoint_morsels_and_counts_final_range() {
    use crate::test_fixtures::{FIXTURE_TENANT as T, warehouse_objects};
    use crate::vortex_scan::{LiveScanRangeOpener, lookup_cached_prepared_index_for_test as lpi};
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::FileScanConfigBuilder as Fsc;
    use object_store::ObjectStoreExt as _;
    let mk_s = |id| {
        let ph = Field::new("p", DataType::Utf8, false);
        Arc::new(Schema::new(vec![field_with_id("user_id", id), ph]))
    };
    let schema = mk_s("1");
    let cell = |i: i64| match (i / 8192, i % 8192) {
        (0, 0..3) | (6, 0..4) => (Some(7), "hit"),
        (6, 4..6) => (None, "nul"),
        (gr, r) => (Some((gr + 1) * 1000 + r % 500), "x"),
    };
    let uid = Arc::new(Int64Array::from_iter((0..57344).map(|i| cell(i).0)));
    let phr = Arc::new(StringArray::from_iter_values((0..57344).map(|i| cell(i).1)));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![uid, phr]).expect("b");
    let dir = tempfile::tempdir().expect("d");
    let path = object_store::path::Path::from("t/rp.vx");
    let wh = warehouse_objects(dir.path());
    let store = Arc::clone(wh.storage().objects());
    let raw = crate::vortex::tests::write_sealed(&batch, &[], *T).into();
    store.put(&path, raw).await.expect("put");
    let meta = store.head(&path).await.expect("head");
    let hot = crate::hot_files::HotObjects::Warehouse(Arc::clone(&wh));
    let src = crate::vortex_scan::vortex_source_with_options(&hot, *T, &schema, true, Some(1));
    let vx = Arc::new(src.downcast_ref::<VortexSource>().expect("vx").clone());
    let gran = |idx: u64| idx * 8192..(idx + 1) * 8192;
    let mut f0 = PartitionedFile::from(meta.clone());
    f0.extensions
        .insert(vortex_datafusion::VortexAccessPlan::default().with_row_range(gran(0)));
    let fs = datafusion::execution::object_store::ObjectStoreUrl::local_filesystem();
    let cfg0 = Fsc::new(fs, src)
        .with_file_group(FileGroup::new(vec![f0.clone()]))
        .build();
    let mut op = LiveScanRangeOpener::new();
    let (p_s, _) = op.open_range(&vx, &store, &cfg0, 0, f0).await.expect("w");
    let mc = wh.storage().metadata_cache().expect("mc");
    let pi = lpi(mc, &path, *T, meta.size).expect("i");
    let resident = || {
        let cols = &pi.value().columns;
        (cols[0].granules.len(), cols[1].granules.len())
    };
    assert_eq!(resident(), (0, 0), "opening a range demands no granules");
    let (env, bad, m2) = ((&vx, &store, &meta), mk_s("99"), [gran(2), gran(6)]);
    let (r0, c) = (
        vec![gran(0), gran(2), gran(4), gran(6)],
        CancellationToken::new(),
    );
    let p_in: Option<VortexBatchStream> = Some(Box::pin(p_s));
    for (rs, k, sch, init, want) in [
        (r0, Some(7), &schema, None, (vec![7], 2, 2)),
        (m2.to_vec(), Some(7), &schema, None, (vec![4], 1, 1)),
        (m2.to_vec(), None, &schema, None, (vec![2], 1, 1)),
        (m2.to_vec(), Some(7), &bad, None, (vec![4], 2, 2)),
        (m2.to_vec(), Some(7), &schema, p_in, (vec![7], 1, 1)),
    ] {
        let g = run_warmed_worker(env, rs, (k, sch), (init, None)).await;
        assert_eq!(g.expect("ok"), want);
    }
    assert_eq!(resident(), (7, 0), "only the primary column is demanded");
    op.release();
    crate::vortex_scan::invalidate_opened_vortex_file_and_sync(&path, *T);
    let cold = run_warmed_worker(env, m2.to_vec(), (Some(7), &schema), (None, None)).await;
    assert_eq!(cold.expect("cold"), (vec![4], 2, 2));
    c.cancel();
    let ce = run_warmed_worker(env, m2.to_vec(), (Some(7), &schema), (None, Some(c))).await;
    assert!(ce.is_err());
    crate::vortex_scan::invalidate_opened_vortex_file_and_sync(&path, *T);
}
