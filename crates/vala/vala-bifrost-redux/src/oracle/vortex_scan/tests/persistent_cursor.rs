/// Rows per cursor fixture file: three engine windows (65,536 rows each) and
/// nineteen scalar granules (8,192 rows each).
const CURSOR_FILE_ROWS: i64 = 150_000;

/// Sealed multi-file warehouse read through the production tenant scan
/// source. Every file carries exact row-count statistics, a non-null `id`,
/// a five-value key `k`, a nullable `v` (null every seventh row), and a
/// three-value string `s` whose values change per file, so each file
/// transition replaces the dictionary.
struct CursorFixture {
    /// Production tenant scan source.
    source: Arc<dyn datafusion::datasource::physical_plan::FileSource>,
    /// One file group over every fixture file.
    fsc: datafusion::datasource::physical_plan::FileScanConfig,
    /// Warehouse object store.
    store: Arc<dyn ObjectStore>,
    /// Persisted object metadata, one per file.
    metas: Vec<ObjectMeta>,
    /// Ranged reads the warehouse store served, and the gate that can hold
    /// them in flight.
    log: Arc<ReadLog>,
    /// Warehouse root kept alive for the fixture's lifetime.
    _dir: tempfile::TempDir,
}

impl CursorFixture {
    /// Writes `files` sealed objects under `tenant/{name}-{i}.vortex`,
    /// pushing a dynamic `id` filter into the source when `dynamic` is set.
    ///
    /// # Errors
    ///
    /// Returns an error when writing an object or pushing the filter fails.
    async fn new(
        name: &str,
        files: i64,
        dynamic: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use datafusion::common::stats::Precision;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use datafusion::execution::object_store::ObjectStoreUrl;

        let dir = tempfile::tempdir()?;
        let log = Arc::new(ReadLog::default());
        let warehouse = logged_warehouse(dir.path(), &log);
        let store = Arc::clone(warehouse.storage().objects());
        let schema = cursor_schema();
        let (mut metas, mut parts) = (Vec::new(), Vec::new());
        for file in 0..files {
            let path = Path::from(format!("tenant/{name}-{file}.vortex"));
            let batch = cursor_batch(&schema, file)?;
            let bytes = Bytes::from(write_sealed(&batch, &[], *FIXTURE_TENANT));
            store.put(&path, bytes.into()).await?;
            opened_vortex_file_cache().invalidate_and_sync(&path, *FIXTURE_TENANT);
            let meta = store.head(&path).await?;
            let mut stats = datafusion::common::Statistics::new_unknown(&schema);
            stats.num_rows = Precision::Exact(usize::try_from(CURSOR_FILE_ROWS)?);
            parts.push(PartitionedFile::from(meta.clone()).with_statistics(Arc::new(stats)));
            metas.push(meta);
        }
        let objects = HotObjects::Warehouse(warehouse);
        let mut source =
            vortex_source_with_options(&objects, *FIXTURE_TENANT, &schema, true, Some(1));
        if dynamic {
            let options = datafusion::config::ConfigOptions::new();
            let pushed = source.try_pushdown_filters(vec![retained_claim_predicate(true)], &options)?;
            source = pushed.updated_node.ok_or("pushdown keeps the source")?;
        }
        let fsc =
            FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), Arc::clone(&source))
                .with_file_group(FileGroup::new(parts))
                .build();
        Ok(Self {
            source,
            fsc,
            store,
            metas,
            log,
            _dir: dir,
        })
    }

    /// The window `rows` of fixture file `file`, as the scheduler grants it:
    /// the file's planned part carrying one row-range access plan.
    ///
    /// # Errors
    ///
    /// Returns an error when the fixture has no file `file`.
    fn window(
        &self,
        file: usize,
        rows: std::ops::Range<u64>,
    ) -> Result<crate::oracle::vortex_engine::morsel::Morsel, Box<dyn std::error::Error>> {
        let mut part = self.fsc.file_groups[0].files().get(file).ok_or("file")?.clone();
        let plan = vortex_datafusion::VortexAccessPlan::default().with_row_range(rows);
        part.extensions.insert(plan);
        Ok(crate::oracle::vortex_engine::morsel::Morsel::new(0, part, 1))
    }

    /// The scan source as a [`VortexSource`].
    ///
    /// # Errors
    ///
    /// Returns an error when the source is not a [`VortexSource`].
    fn vortex(&self) -> Result<&VortexSource, Box<dyn std::error::Error>> {
        Ok(self
            .source
            .downcast_ref::<VortexSource>()
            .ok_or("VortexSource")?)
    }

    /// Builds the production row-partitioned scheduler for `workers`, sizing
    /// row windows with [`partitionable_file_rows`] exactly as the scalar and engine
    /// consumers do. With two or more slots every claim advances in 8,192-row
    /// granules; a lone slot takes each claim as one window, so tests that
    /// drain a single worker build two slots and leave the second idle.
    ///
    /// # Errors
    ///
    /// Returns an error when the source is not a [`VortexSource`] or the
    /// scheduler cannot be admitted.
    fn scheduler(
        &self,
        workers: usize,
    ) -> Result<Arc<crate::oracle::vortex_engine::morsel::MorselScheduler>, Box<dyn std::error::Error>>
    {
        use crate::oracle::vortex_engine::morsel::MorselScheduler;

        let vs = self.vortex()?;
        let pool: Arc<dyn MemoryPool> =
            Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default());
        let mut reservation = crate::oracle::fused::memory::FusedReservation::new("cursor", &pool);
        let sched = MorselScheduler::try_new_row_partitioned_reserved(
            &self.fsc,
            workers,
            0,
            &mut reservation,
            |file| partitionable_file_rows(vs, &self.store, file),
        )?;
        Ok(Arc::new(sched.with_split_floor_ns(0)))
    }

    /// A worker cursor bound to this fixture's source, store, and config.
    ///
    /// # Errors
    ///
    /// Returns an error when the source is not a [`VortexSource`].
    fn cursor(&self) -> Result<worker_cursor::WorkerScanCursor<'_>, Box<dyn std::error::Error>> {
        Ok(worker_cursor::WorkerScanCursor::new(
            self.vortex()?,
            Arc::clone(&self.store),
            &self.fsc,
        ))
    }

    /// This source's scan lifecycle counters right now.
    ///
    /// # Errors
    ///
    /// Returns an error when the source has no lifecycle counters.
    fn counters(&self) -> Result<ScanLifecycleSnapshot, Box<dyn std::error::Error>> {
        Ok(scan_lifecycle_counters(self.vortex()?)
            .ok_or("lifecycle counters")?
            .snapshot())
    }
}

/// The cursor fixture schema; every field carries its Iceberg field id.
fn cursor_schema() -> SchemaRef {
    let field = |name: &str, data_type: DataType, nullable: bool, id: &str| {
        Field::new(name, data_type, nullable).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    Arc::new(Schema::new(vec![
        field("id", DataType::Int64, false, "1"),
        field("k", DataType::Int32, false, "2"),
        field("v", DataType::Int64, true, "3"),
        field("s", DataType::Utf8, false, "4"),
    ]))
}

/// The expected `(k, v, s)` of fixture row `id`.
fn cursor_row(id: i64) -> (i32, Option<i64>, String) {
    let k = i32::try_from(id % 5).unwrap_or_default();
    let v = (id % 7 != 0).then_some(id);
    (k, v, format!("file-{}-{}", id / CURSOR_FILE_ROWS, id % 3))
}

/// The rows of fixture file `file`.
///
/// # Errors
///
/// Returns an error when the batch cannot be built.
fn cursor_batch(schema: &SchemaRef, file: i64) -> Result<RecordBatch, Box<dyn std::error::Error>> {
    let ids: Vec<i64> = (file * CURSOR_FILE_ROWS..(file + 1) * CURSOR_FILE_ROWS).collect();
    let rows: Vec<_> = ids.iter().map(|&id| cursor_row(id)).collect();
    Ok(RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(arrow::array::Int32Array::from_iter_values(rows.iter().map(|r| r.0))),
            Arc::new(Int64Array::from_iter(rows.iter().map(|r| r.1))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| r.2.as_str()))),
        ],
    )?)
}

/// Converts one scan batch to Arrow, checks every row against
/// [`cursor_row`], and returns its ids.
///
/// # Errors
///
/// Returns an error when the batch cannot be converted or a row's values
/// differ from the fixture.
///
/// # Panics
///
/// Panics when the batch's columns are not the fixture's `Int64` `id`,
/// `Int32` `k`, `Int64` `v`, and `Utf8` `s`: the Arrow `as_primitive` and
/// `as_string` downcasts assert their column types.
fn checked_ids(
    batch: vortex_datafusion::VortexScanBatch,
    ctx: &mut vortex::array::ExecutionCtx,
) -> Result<Vec<i64>, Box<dyn std::error::Error>> {
    let batch = match batch {
        vortex_datafusion::VortexScanBatch::Arrow(batch) => batch,
        vortex_datafusion::VortexScanBatch::Vortex(array) => {
            let fields = cursor_schema().fields().clone();
            let field = Field::new("", DataType::Struct(fields), false);
            RecordBatch::from(array.execute_arrow(Some(&field), ctx)?.as_struct())
        }
    };
    let ids = batch.column(0).as_primitive::<Int64Type>();
    let k = batch.column(1).as_primitive::<arrow::datatypes::Int32Type>();
    let v = batch.column(2).as_primitive::<Int64Type>();
    let s = batch.column(3).as_string::<i32>();
    for row in 0..batch.num_rows() {
        let got = (k.value(row), v.is_valid(row).then(|| v.value(row)), s.value(row));
        let (wk, wv, ws) = cursor_row(ids.value(row));
        if got != (wk, wv, ws.as_str()) {
            return Err(format!("row {} read {got:?}", ids.value(row)).into());
        }
    }
    Ok(ids.values().to_vec())
}

/// Installs `morsel` on `cursor` and drains it, returning the checked ids.
///
/// # Errors
///
/// Returns an error when the window fails or a row's values are wrong.
async fn read_window(
    cursor: &mut worker_cursor::WorkerScanCursor<'_>,
    morsel: crate::oracle::vortex_engine::morsel::Morsel,
    ctx: &mut vortex::array::ExecutionCtx,
) -> Result<Vec<i64>, Box<dyn std::error::Error>> {
    let cancel = CancellationToken::new();
    cursor.advance(morsel, &cancel).await?;
    let mut ids = Vec::new();
    while let Some(batch) = cursor.next_batch(&cancel).await? {
        ids.extend(checked_ids(batch, ctx)?);
    }
    Ok(ids)
}

/// Drains every claim `worker` wins from `sched` through `cursor`, the way
/// the scalar consumer does, returning the checked ids in read order.
///
/// # Errors
///
/// Returns an error when a window fails or a row's values are wrong.
async fn drain_worker(
    sched: &Arc<crate::oracle::vortex_engine::morsel::MorselScheduler>,
    worker: usize,
    cursor: &mut worker_cursor::WorkerScanCursor<'_>,
    ctx: &mut vortex::array::ExecutionCtx,
) -> Result<Vec<i64>, Box<dyn std::error::Error>> {
    use crate::oracle::vortex_engine::morsel::MorselScheduler;

    let mut ids = Vec::new();
    while let Some(claim) = MorselScheduler::claim_for_worker(sched, worker) {
        while let Some(morsel) = claim.next_morsel() {
            ids.extend(read_window(cursor, morsel, ctx).await?);
        }
    }
    Ok(ids)
}

/// Table provider scanning a [`CursorFixture`]'s files through its
/// production source, so SQL plans fuse onto the real consumers.
#[derive(Debug)]
struct CursorTable {
    /// The fixture's scan config: its source and every file.
    config: datafusion::datasource::physical_plan::FileScanConfig,
}

#[async_trait]
impl datafusion::datasource::TableProvider for CursorTable {
    fn schema(&self) -> SchemaRef {
        cursor_schema()
    }

    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }

    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        projection: Option<&[usize]>,
        _filters: &[datafusion::prelude::Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        use datafusion::datasource::physical_plan::FileScanConfigBuilder;

        let config = FileScanConfigBuilder::from(self.config.clone())
            .with_projection_indices(projection.map(<[usize]>::to_vec))?
            .build();
        Ok(DataSourceExec::from_data_source(config))
    }
}

/// Plans `sql` over `fx` on `workers` partitions without byte-splitting
/// files, as Oracle sessions do, fuses it, asserts the fused plan runs
/// `exec` (whose scan workers number `workers`), and returns the rows and
/// the executed plan.
///
/// # Errors
///
/// Returns an error when planning or execution fails or `exec` is absent.
async fn run_fused(
    fx: &CursorFixture,
    sql: &str,
    exec: &str,
    workers: usize,
) -> Result<(Vec<RecordBatch>, Arc<dyn ExecutionPlan>), Box<dyn std::error::Error>> {
    let mut config = datafusion::prelude::SessionConfig::new().with_target_partitions(workers);
    config.options_mut().optimizer.repartition_file_scans = false;
    let ctx = datafusion::prelude::SessionContext::new_with_config(config);
    let url = datafusion::execution::object_store::ObjectStoreUrl::local_filesystem();
    ctx.runtime_env()
        .register_object_store(url.as_ref(), Arc::clone(&fx.store));
    let config = fx.fsc.clone();
    ctx.register_table("t", Arc::new(CursorTable { config }))?;
    let plan = crate::oracle::fused::fuse_vortex_plans(
        ctx.sql(sql).await?.create_physical_plan().await?,
    );
    let shown = datafusion::physical_plan::displayable(plan.as_ref())
        .indent(true)
        .to_string();
    if !shown.contains(exec) {
        return Err(format!("{sql} does not fuse onto {exec}:\n{shown}").into());
    }
    let batches = datafusion::physical_plan::collect(Arc::clone(&plan), ctx.task_ctx()).await?;
    Ok((batches, plan))
}

/// Sums the count metric `name` across `plan`'s tree, or `None` when no
/// node registers it, so a missing metric never reads as zero.
fn plan_metric(plan: &dyn ExecutionPlan, name: &str) -> Option<usize> {
    let own = plan.metrics().and_then(|metrics| metrics.sum_by_name(name));
    let children = plan.children().into_iter();
    children
        .map(|child| plan_metric(child.as_ref(), name))
        .fold(own.map(|value| value.as_usize()), |sum, child| match (sum, child) {
            (None, None) => None,
            (sum, child) => Some(sum.unwrap_or(0) + child.unwrap_or(0)),
        })
}

/// Across N contiguous production windows of one file the cursor builds one
/// reader and advances it in place N - 1 times with no rebind and no
/// fallback: the file is opened, validated, and sealed once, its prepared
/// scan root, IO session, and stream are constructed once and reused by
/// every later window, every row reads back exactly, and the resolver that
/// sized the windows then also proves a statistics-free file's rows from
/// the opened-file cache.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a window fails.
///
/// # Panics
///
/// Panics when a window is not advanced in place, the reader, prepared scan,
/// or file is built or validated more than once, or a row differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_contiguous_claims_retain_preparation() -> Result<(), Box<dyn std::error::Error>>
{
    let fx = CursorFixture::new("reset_1b_contiguous", 1, false).await?;
    let vs = fx.vortex()?;
    let bare = PartitionedFile::from(fx.metas[0].clone());
    assert_eq!(partitionable_file_rows(vs, &fx.store, &bare), None, "nothing opened yet");
    let sched = fx.scheduler(2)?;
    let mut ctx = vs.vortex_session().create_execution_ctx();
    let mut cursor = fx.cursor()?;
    let ids = drain_worker(&sched, 0, &mut cursor, &mut ctx).await?;
    assert_eq!(ids, (0..CURSOR_FILE_ROWS).collect::<Vec<_>>());

    let stats = cursor.stats();
    let windows = stats.scheduled_windows;
    assert!(windows >= 19, "8,192-row granules over 150,000 rows");
    let expected = worker_cursor::WorkerCursorStats {
        scheduled_windows: windows,
        in_place_advances: windows - 1,
        reader_constructions: 1,
        source_acquisitions: 1,
        ..worker_cursor::WorkerCursorStats::default()
    };
    assert_eq!(stats, expected);
    let driver = cursor.reader_driver_stats().ok_or("a parked reader")?;
    let built = (driver.roots_admitted, driver.io_sessions, driver.streams_created);
    assert_eq!(built, (1, 1, 1), "one prepared root, IO session, and stream");
    assert_eq!(driver.in_place_advances, windows - 1, "later windows reuse them");
    let counters = fx.counters()?;
    assert_eq!(counters.range_schedulings, windows);
    assert_eq!(counters.stream_creations, 1, "one reader stream for every window");
    assert_eq!(counters.in_place_advances, windows - 1);
    assert_eq!(counters.resident_rebinds, 0, "an in-place advance is not a rebind");
    assert_eq!(counters.validated_file_creations, 1, "validated once");
    assert_eq!(counters.seal_validations, 1, "seal read once");
    let rows = u64::try_from(CURSOR_FILE_ROWS)?;
    assert_eq!(partitionable_file_rows(vs, &fx.store, &bare), Some(rows));

    cursor.release();
    assert_eq!(cursor.stats().source_releases, 1);
    assert_eq!(fx.counters()?.live_ownership_count(), 0);
    Ok(())
}

/// The scalar and engine consumers, planned from SQL and executed through
/// their production paths over three files, run every window on a retained
/// reader with exact results, and every query but the residual-filter scan
/// decodes with zero generic spans. On two workers, whose racing claims can
/// leave a gap in one worker's file, every reader stream is a freshly opened
/// file or a counted rebind, every other window advances a reader in place,
/// and pruned windows still advance in place. One worker claims each file's
/// rows in order as one window, so each file it reads is one compatible
/// run: opened once, never rebound, and never advanced in place.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a query fails.
///
/// # Panics
///
/// Panics when a query's result is wrong, an eligible query decodes a generic
/// span, a reader stream or window is unexplained, or one worker rebinds,
/// reopens a file, or does not advance a file's run of N windows N - 1 times.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_fused_cursor_consumers() -> Result<(), Box<dyn std::error::Error>> {
    use crate::oracle::fused::GENERIC_DECODE_SPANS_METRIC;
    use crate::oracle::profile::{FILES_OPENED_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC};

    let _diagnostics = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fx = CursorFixture::new("reset_1b_consumers", 3, false).await?;
    let sum = |keep: &dyn Fn(i64) -> bool| -> i64 {
        let ids = (0..3 * CURSOR_FILE_ROWS).filter(|id| keep(*id));
        ids.filter_map(|id| cursor_row(id).1).sum()
    };
    let (scalar, engine) = ("FusedScalarAggregateExec", "VortexAggregateExec");
    // The last field counts the files holding a selected row: the pruner
    // rejects the rest before any reader opens.
    let queries = [
        ("SELECT SUM(v) AS s FROM t WHERE k <> 3", scalar, sum(&|id| id % 5 != 3), false, 3),
        ("SELECT SUM(v) AS s FROM t WHERE id >= 400000", scalar, sum(&|id| id >= 400_000), true, 1),
        ("SELECT k, SUM(v) AS s FROM t GROUP BY k", engine, sum(&|_| true), true, 3),
    ];
    for ((sql, exec, want_sum, prepared, files), workers) in queries.into_iter().flat_map(|q| [(q, 2), (q, 1)]) {
        let before = fx.counters()?;
        let (batches, plan) = run_fused(&fx, sql, exec, workers).await?;
        let sums = batches.iter().map(|b| {
            let column = b.column(b.num_columns() - 1).as_primitive::<Int64Type>();
            column.iter().flatten().sum::<i64>()
        });
        assert_eq!(sums.sum::<i64>(), want_sum, "{sql}");
        let metric = |name| plan_metric(plan.as_ref(), name).ok_or(format!("{sql}: no {name}"));
        let generic = metric(GENERIC_DECODE_SPANS_METRIC)?;
        assert!(!prepared || generic == 0, "{sql}: {generic} generic decode spans");
        let after = fx.counters()?;
        let streams = after.stream_creations - before.stream_creations;
        let in_place = after.in_place_advances - before.in_place_advances;
        let rebinds = after.resident_rebinds - before.resident_rebinds;
        let windows = after.range_schedulings - before.range_schedulings;
        let opened = u64::try_from(metric(FILES_OPENED_METRIC)?)?;
        assert_eq!(u64::try_from(metric(SCANS_BUILT_METRIC)?)?, streams, "{sql}");
        assert_eq!(streams, opened + rebinds, "{sql}: every stream is explained");
        assert_eq!(in_place + streams, windows, "{sql}: every window is explained");
        assert!(opened <= files * 2, "{sql}: each worker opens each file at most once");
        if workers == 1 {
            assert_eq!((opened, rebinds), (files, 0), "{sql}: one run per file");
            assert_eq!(in_place, windows - files, "{sql}: each run of N windows advances N - 1");
        } else if sql.contains("id >=") {
            let read = u64::try_from(metric(SEGMENTS_SCANNED_METRIC)?)?;
            assert!(read < windows, "{sql}: pruned windows drain empty");
        }
        assert_eq!(after.live_ownership_count(), 0, "{sql}");
    }
    Ok(())
}

/// A thief splits the unstarted tail off a victim's running claim between
/// the victim's windows: together they read every row exactly once except
/// the victim's empty selected window, which drains without a batch and is
/// still advanced past in place; the victim's reader survives the steal and
/// the thief reads its stolen tail on a reader of its own.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a window fails.
///
/// # Panics
///
/// Panics when the thief does not split the victim's tail, coverage is not
/// disjoint and complete, or a window runs without a reader.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_steal_disjoint_coverage() -> Result<(), Box<dyn std::error::Error>> {
    use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler};
    use vortex::scan::selection::Selection;
    use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;

    let fx = CursorFixture::new("reset_1b_steal", 2, false).await?;
    let sched = fx.scheduler(2)?;
    let mut ctx = fx.vortex()?.vortex_session().create_execution_ctx();
    let (mut victim, mut thief) = (fx.cursor()?, fx.cursor()?);
    let claim = MorselScheduler::claim_for_worker(&sched, 0).ok_or("victim claim")?;
    let mut ids = read_window(&mut victim, claim.next_morsel().ok_or("window")?, &mut ctx).await?;
    let Morsel { mut file, .. } = claim.next_morsel().ok_or("empty window")?;
    let plan = file.extensions.get::<vortex_datafusion::VortexAccessPlan>().ok_or("planned window")?;
    let empty = plan.clone().with_selection(Selection::IncludeByIndex(StrictSortedBuffer::default()));
    let skipped = empty.row_range().ok_or("one row range")?;
    file.extensions.insert(empty);
    let none = read_window(&mut victim, Morsel::new(0, file, 1), &mut ctx).await?;
    assert!(none.is_empty(), "an empty selected window drains without a batch");

    let tail = claim.remaining_units();
    ids.extend(drain_worker(&sched, 1, &mut thief, &mut ctx).await?);
    assert!(claim.remaining_units() < tail, "the thief split the victim's tail");
    while let Some(morsel) = claim.next_morsel() {
        ids.extend(read_window(&mut victim, morsel, &mut ctx).await?);
    }
    drop(claim);
    ids.extend(drain_worker(&sched, 0, &mut victim, &mut ctx).await?);
    ids.sort_unstable();
    let skipped = i64::try_from(skipped.start)?..i64::try_from(skipped.end)?;
    let all = (0..2 * CURSOR_FILE_ROWS).filter(|id| !skipped.contains(id));
    assert_eq!(ids, all.collect::<Vec<_>>(), "disjoint, complete coverage");

    let (v, t) = (victim.stats(), thief.stats());
    assert!(v.in_place_advances >= 2, "the empty window and the next advance in place");
    assert_eq!((v.fallback.total(), t.fallback.total()), (0, 0));
    assert!(t.reader_constructions >= 1, "the thief reads on its own reader");
    let windows = v.scheduled_windows + t.scheduled_windows;
    let built = v.in_place_advances + v.reader_constructions;
    assert_eq!(v.scheduled_windows, built, "every victim window runs on a reader");
    assert_eq!(t.scheduled_windows, t.in_place_advances + t.reader_constructions);
    assert!(windows >= 2 * 19, "every granule is a window");
    victim.release();
    thief.release();
    assert_eq!(fx.counters()?.live_ownership_count(), 0);
    Ok(())
}

/// Three files read on one worker cross page, validity, dictionary, and
/// file boundaries with every value intact, and invalidate prepared state
/// selectively: each file transition releases the source and builds a new
/// validated, sealed, prepared file scan, every in-file window advances in
/// place, and a gap back to the open file's first rows rearms the same
/// reader without rebuilding it or revalidating the file.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a window fails.
///
/// # Panics
///
/// Panics when a file transition rebuilds more or less than its own reader,
/// source, or validated file, the gap rebuilds anything, or a row differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_boundary_rebinds() -> Result<(), Box<dyn std::error::Error>> {
    let fx = CursorFixture::new("reset_1b_boundaries", 3, false).await?;
    let sched = fx.scheduler(2)?;
    let mut ctx = fx.vortex()?.vortex_session().create_execution_ctx();
    let mut cursor = fx.cursor()?;
    let ids = drain_worker(&sched, 0, &mut cursor, &mut ctx).await?;
    assert_eq!(ids, (0..3 * CURSOR_FILE_ROWS).collect::<Vec<_>>());

    let stats = cursor.stats();
    assert!(stats.scheduled_windows >= 3 * 19);
    assert_eq!(stats.reader_constructions, 3, "one reader per file");
    assert_eq!(stats.in_place_advances, stats.scheduled_windows - 3);
    assert_eq!((stats.rebinds, stats.fallback.total()), (0, 0));
    assert_eq!(stats.source_acquisitions, 3);
    assert_eq!(stats.source_releases, 2, "each file change releases the last");
    let crossed = fx.counters()?;
    let per_file = (crossed.validated_file_creations, crossed.seal_validations);
    assert_eq!(per_file, (3, 3), "each file is validated and sealed once");
    assert_eq!(crossed.resident_rebinds, 0);
    let last = cursor.reader_driver_stats().ok_or("a parked reader")?;
    assert_eq!(last.streams_created, 1, "the last file's prepared scan is fresh");

    let gap = fx.window(2, 0..8_192)?;
    let reread = read_window(&mut cursor, gap, &mut ctx).await?;
    let start = 2 * CURSOR_FILE_ROWS;
    assert_eq!(reread, (start..start + 8_192).collect::<Vec<_>>());
    let stats = cursor.stats();
    assert_eq!((stats.rebinds, stats.reader_constructions), (0, 3), "the gap rearms");
    assert_eq!((stats.source_acquisitions, stats.source_releases), (3, 2));
    let rearmed = fx.counters()?;
    assert_eq!(rearmed.resident_rebinds, 0);
    assert_eq!(rearmed.in_place_advances, crossed.in_place_advances + 1);
    let revalidated = (rearmed.validated_file_creations, rearmed.seal_validations);
    assert_eq!(revalidated, per_file, "the open file is not revalidated");
    let driver = cursor.reader_driver_stats().ok_or("a parked reader")?;
    assert_eq!(driver.streams_created, 1, "the gap reuses the same reader");
    cursor.release();
    assert_eq!(cursor.stats().source_releases, 3);
    assert_eq!(fx.counters()?.live_ownership_count(), 0);
    Ok(())
}

/// A batch returned from a claim's first window keeps its values after the
/// reader decodes the claim's later windows in place and the cursor releases
/// its source.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a window fails.
///
/// # Panics
///
/// Panics when a later window does not reuse the reader or the held batch
/// changes after reuse and release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_held_output_survives_recycle() -> Result<(), Box<dyn std::error::Error>> {
    use crate::oracle::vortex_engine::morsel::MorselScheduler;

    let fx = CursorFixture::new("reset_1b_held", 1, false).await?;
    let sched = fx.scheduler(2)?;
    let mut ctx = fx.vortex()?.vortex_session().create_execution_ctx();
    let mut cursor = fx.cursor()?;
    let cancel = CancellationToken::new();
    let claim = MorselScheduler::claim_for_worker(&sched, 0).ok_or("first claim")?;
    cursor
        .advance(claim.next_morsel().ok_or("first window")?, &cancel)
        .await?;
    let held = cursor.next_batch(&cancel).await?.ok_or("first batch")?;
    let first = checked_ids(held.clone(), &mut ctx)?;
    let mut later = Vec::new();
    while cursor.next_batch(&cancel).await?.is_some() {}
    while let Some(morsel) = claim.next_morsel() {
        later.extend(read_window(&mut cursor, morsel, &mut ctx).await?);
    }
    assert!(cursor.stats().in_place_advances > 0, "later windows reuse the reader");
    cursor.release();
    drop(cursor);

    assert_eq!(checked_ids(held, &mut ctx)?, first, "held output is unchanged");
    let read: Vec<i64> = first.into_iter().chain(later).collect();
    assert_eq!(read, (0..i64::try_from(read.len())?).collect::<Vec<_>>());
    Ok(())
}

/// With work diagnostics on, every consumer reports its generic decode
/// spans: eligible scans decode through prepared lanes with exactly zero,
/// a projected string the engine has no prepared lane for decodes through
/// the generic path with exact results, and a scan the retained reader
/// cannot run (a dynamic filter) reads every window through the governed
/// fallback with exact rows.
///
/// # Errors
///
/// Returns an error when a fixture cannot be built, a query, or a window
/// fails.
///
/// # Panics
///
/// Panics when a result is wrong, a consumer omits or misreports its generic
/// decode spans, or the declined scan does not use the governed fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_prepared_generic_decline() -> Result<(), Box<dyn std::error::Error>> {
    use crate::oracle::fused::GENERIC_DECODE_SPANS_METRIC;

    let _diagnostics = crate::oracle::profile::enable_work_diagnostics_for_test().await;
    let fx = CursorFixture::new("reset_1b_prepared", 1, false).await?;
    let rows = (0..CURSOR_FILE_ROWS).map(cursor_row);
    let sum_v: i64 = rows.clone().filter_map(|row| row.1).sum();
    let (scalar, engine) = ("FusedScalarAggregateExec", "VortexAggregateExec");
    for (sql, exec, total, generic) in [
        ("SELECT SUM(v) AS s FROM t", scalar, sum_v, false),
        ("SELECT k, SUM(v) AS s FROM t GROUP BY k", engine, sum_v, false),
        ("SELECT k, COUNT(s) AS c FROM t GROUP BY k", engine, CURSOR_FILE_ROWS, true),
    ] {
        let (batches, plan) = run_fused(&fx, sql, exec, 2).await?;
        let got = batches.iter().map(|b| {
            let column = b.column(b.num_columns() - 1).as_primitive::<Int64Type>();
            column.iter().flatten().sum::<i64>()
        });
        assert_eq!(got.sum::<i64>(), total, "{sql}");
        let spans = plan_metric(plan.as_ref(), GENERIC_DECODE_SPANS_METRIC);
        let spans = spans.ok_or(format!("{sql}: generic decode spans are reported"))?;
        assert_eq!(spans > 0, generic, "{sql}: {spans} generic decode spans");
    }

    let fx = CursorFixture::new("reset_1b_declined", 1, true).await?;
    let sched = fx.scheduler(2)?;
    let mut ctx = fx.vortex()?.vortex_session().create_execution_ctx();
    let mut cursor = fx.cursor()?;
    let mut ids = drain_worker(&sched, 0, &mut cursor, &mut ctx).await?;
    ids.sort_unstable();
    assert_eq!(ids, (0..CURSOR_FILE_ROWS).collect::<Vec<_>>());
    let stats = cursor.stats();
    assert_eq!(stats.fallback.no_reader, stats.scheduled_windows);
    assert_eq!(stats.fallback.total(), stats.scheduled_windows);
    assert_eq!((stats.reader_constructions, stats.in_place_advances), (0, 0));
    cursor.release();
    assert_eq!(fx.counters()?.live_ownership_count(), 0);
    Ok(())
}

/// Cancelling a worker while the in-place refill of its next window is
/// parked in an object-store read refuses the read, releases the reader and
/// its source, refuses further windows, and leaves no live source or stream.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built, a window fails, or
/// the refill never reaches the store.
///
/// # Panics
///
/// Panics when cancellation does not refuse the parked refill, the refused
/// read stays parked past the settlement bound, or the source is not
/// released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_cancel_pending_refill() -> Result<(), Box<dyn std::error::Error>> {
    let fx = CursorFixture::new("reset_1b_cancel", 1, false).await?;
    let mut ctx = fx.vortex()?.vortex_session().create_execution_ctx();
    let mut cursor = fx.cursor()?;
    let first = read_window(&mut cursor, fx.window(0, 0..131_072)?, &mut ctx).await?;
    assert_eq!(first.len(), 131_072, "the opening reads cover these rows");

    let cancel = CancellationToken::new();
    fx.log.hold_reads();
    cursor.advance(fx.window(0, 131_072..139_264)?, &cancel).await?;
    assert_eq!(cursor.stats().in_place_advances, 1);
    assert_eq!(fx.counters()?.active_live_sources, 1, "pinned while pending");
    {
        let read = cursor.next_batch(&cancel);
        tokio::pin!(read);
        tokio::select! {
            biased;
            done = &mut read => {
                fx.log.release_reads();
                return Err(format!("refill finished without a read: {:?}", done.is_ok()).into());
            }
            () = fx.log.read_parked() => {}
        }
        cancel.cancel();
        assert!(read.await.is_err(), "the pending refill is refused");
    }
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while fx.log.parked_reads() > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    assert!(settled.await.is_ok(), "the refused read unparks while the gate is shut");
    assert_eq!(fx.log.parked_reads(), 0);
    fx.log.release_reads();
    let stats = cursor.stats();
    assert_eq!(stats.source_acquisitions, 1);
    assert_eq!(stats.source_releases, 1, "cancellation releases the source");
    assert_eq!(fx.counters()?.live_ownership_count(), 0);
    let next = fx.window(0, 139_264..147_456)?;
    assert!(cursor.advance(next, &cancel).await.is_err(), "no window after cancel");
    assert_eq!(cursor.stats().source_acquisitions, 1, "nothing reopened");
    Ok(())
}

/// The grouped, DISTINCT, and Top-K consumers, planned from SQL over three
/// files on two workers and on one, return exact results, explain every
/// window as a reader stream or an in-place advance, release every reader,
/// and report at most each object's size in `bytes_read`, since a row
/// window reports its prorated share rather than the whole object. The
/// DISTINCT and Top-K workers advance a reader in place across their
/// contiguous windows.
///
/// # Errors
///
/// Returns an error when the fixture cannot be built or a query fails.
///
/// # Panics
///
/// Panics when a result is wrong, a window is unexplained, a reader stays
/// live, scanned bytes exceed the objects, or an operator that reads
/// contiguous windows never advances in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reset_1b_fused_cursor_operators() -> Result<(), Box<dyn std::error::Error>> {
    use crate::oracle::profile::BYTES_READ_METRIC;
    use arrow::util::display::array_value_to_string;

    let fx = CursorFixture::new("reset_1b_operators", 3, false).await?;
    let total = usize::try_from(fx.metas.iter().map(|m| m.size).sum::<u64>())?;
    // Each file holds 40,000 rows per `s` with `k <> 3`; `v` is distinct
    // and non-null unless `id % 7 == 0`, leaving 77,142 values for `k = 0`
    // and 77,143 for every other `k`.
    let queries = [
        (
            "SELECT COUNT(*) AS c FROM t WHERE k <> 3 GROUP BY s",
            "FusedDictGroupExec",
            ["40000"; 9].join(","),
        ),
        (
            "SELECT k, COUNT(DISTINCT v) AS d FROM t GROUP BY k",
            "FusedDistinctRidersExec",
            "77142,77143,77143,77143,77143".to_owned(),
        ),
        (
            "SELECT s FROM t ORDER BY s LIMIT 3",
            "VortexTopKScanExec",
            ["file-0-0"; 3].join(","),
        ),
    ];
    for (sql, exec, want) in queries {
        let mut in_place_total = 0;
        for workers in [4, 1] {
            let before = fx.counters()?;
            let (batches, plan) = run_fused(&fx, sql, exec, workers).await?;
            let mut got = Vec::new();
            for batch in &batches {
                let column = batch.column(batch.num_columns() - 1);
                for row in 0..column.len() {
                    got.push(array_value_to_string(column, row)?);
                }
            }
            got.sort_unstable();
            assert_eq!(got.join(","), want, "{sql} on {workers} workers");
            let after = fx.counters()?;
            let streams = after.stream_creations - before.stream_creations;
            let in_place = after.in_place_advances - before.in_place_advances;
            let windows = after.range_schedulings - before.range_schedulings;
            assert_eq!(in_place + streams, windows, "{sql}: every window is explained");
            assert_eq!(after.live_ownership_count(), 0, "{sql}: every reader released");
            let bytes = plan_metric(plan.as_ref(), BYTES_READ_METRIC).ok_or("bytes_read")?;
            assert!(bytes <= total, "{sql}: {bytes} scanned bytes exceed {total}");
            in_place_total += in_place;
        }
        assert!(in_place_total > 0, "{sql}: expected positive in-place advances");
    }
    Ok(())
}
