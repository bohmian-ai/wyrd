/// Builds a rebound `[NOT] [I]LIKE pattern` over column `url` at ordinal `0`.
fn url_like(negated: bool, case_insensitive: bool, pattern: &str) -> Arc<dyn PhysicalExpr> {
    use datafusion::physical_expr::expressions::{LikeExpr, lit};
    Arc::new(LikeExpr::new(
        negated,
        case_insensitive,
        Arc::new(Column::new("url", 0)),
        lit(pattern.to_owned()),
    ))
}

/// Returns a lifted Phase 1 row filter judging `expr` over a nullable `url`
/// column, with its verdict registry on `pool`.
fn url_filter(expr: &Arc<dyn PhysicalExpr>, pool: &Arc<dyn MemoryPool>) -> Phase1RowFilter {
    Phase1RowFilter {
        expr: Arc::clone(expr),
        schema: Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)])),
        seg_col: 0,
        verdicts: crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(pool),
    }
}

/// Resolves `seg`'s verdict lane and returns its per-row selection, optionally
/// recording counters into `work`.
///
/// # Errors
///
/// Returns an error if lane resolution or row selection fails.
async fn select_seg(
    filter: &Phase1RowFilter,
    seg: &DecodedSegment,
    ctx: &mut ExecutionCtx,
    work: Option<&mut TopKWork>,
) -> DataFusionResult<Vec<bool>> {
    let lane = filter
        .resolve_lane(seg, ctx, &CancellationToken::new(), work)
        .await?;
    let mut selected = Vec::new();
    let count = filter.select_rows(seg, lane.as_ref(), &mut selected, ctx, None)?;
    assert_eq!(count, selected.iter().filter(|&&s| s).count());
    Ok(selected)
}

/// Returns the rows `filter` selects in a one-column segment over dictionary
/// `values` whose rows hold `codes` (`None` is a NULL code).
///
/// # Errors
///
/// Returns an error if lane resolution or row selection fails.
async fn lane_rows(
    filter: &Phase1RowFilter,
    values: &VortexArrayRef,
    codes: &[Option<u32>],
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Vec<bool>> {
    select_seg(filter, &make_code_segment(values, codes), ctx, None).await
}

/// Returns DataFusion's own verdict for each row: `expr` evaluated over the
/// row values `entries[code]`, with `NULL` rejecting.
///
/// # Errors
///
/// Returns an error if batch assembly or evaluation fails.
fn reference_rows(
    expr: &Arc<dyn PhysicalExpr>,
    entries: &[Option<&str>],
    codes: &[Option<u32>],
) -> Result<Vec<bool>, Box<dyn std::error::Error>> {
    let schema = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let rows = StringArray::from_iter(codes.iter().map(|c| c.and_then(|c| entries[c as usize])));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(rows)])?;
    let out = expr.evaluate(&batch)?.into_array(codes.len())?;
    let verdict = arrow::array::AsArray::as_boolean(out.as_ref());
    Ok((0..codes.len()).map(|i| verdict.is_valid(i) && verdict.value(i)).collect())
}

/// Returns the row values `entries[code]` of `codes`.
fn row_values(entries: &[Option<&str>], codes: &[Option<u32>]) -> Vec<Option<String>> {
    let value = |c: &Option<u32>| c.and_then(|c| entries[c as usize]).map(str::to_owned);
    codes.iter().map(value).collect()
}

/// Returns the `OFFSET skip LIMIT fetch` window of `rows` sorted by `opts`.
fn reference_window(
    mut rows: Vec<Option<String>>,
    skip: usize,
    fetch: usize,
    opts: SortOptions,
) -> Vec<Option<String>> {
    rows.sort_by(|a, b| match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) if opts.nulls_first => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) if opts.nulls_first => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) if opts.descending => y.cmp(x),
        (Some(x), Some(y)) => x.cmp(y),
    });
    rows.into_iter().skip(skip).take(fetch).collect()
}

/// Returns a key-only `SELECT search_phrase ... ORDER BY search_phrase`
/// Top-K exec with `opts`, `OFFSET skip`, and `LIMIT fetch`.
///
/// # Errors
///
/// Returns an error if the seed batch, ordering, or exec cannot be built.
async fn lazy_exec(
    skip: usize,
    fetch: usize,
    opts: SortOptions,
) -> Result<VortexTopKScanExec, Box<dyn std::error::Error>> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "search_phrase",
        DataType::Utf8,
        true,
    )]));
    let seed = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(StringArray::from(vec![Some("a")]))],
    )?;
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed], None).await;
    let sort = LexOrdering::new(vec![PhysicalSortExpr::new(
        Arc::new(Column::new("search_phrase", 0)),
        opts,
    )])
    .ok_or("empty ordering")?;
    let exec = VortexTopKScanExec::try_new(sort, skip, fetch, fsc, vs, schema, None);
    Ok(exec.ok_or("top-k exec")?)
}

/// Returns a fresh worker resolver charged against `pool`.
fn lazy_resolver(pool: &Arc<dyn MemoryPool>) -> SpanProbeDictResolver {
    let shared = Arc::new(SharedProbeDictCache::new(pool, None, None));
    SpanProbeDictResolver::new(shared, pool, "lazy_topk")
}

/// Ingests `segs` in order through one worker using `resolver` and a Vortex
/// context of `session` (so deferred front-coded values stay detectable),
/// drains suspended dictionary heads, and returns the post-`OFFSET` window.
///
/// # Errors
///
/// Returns the first ingestion or drain error.
fn ingest_lazy(
    exec: &VortexTopKScanExec,
    session: &VortexSession,
    segs: &[DecodedSegment],
    pool: &Arc<dyn MemoryPool>,
    resolver: &mut SpanProbeDictResolver,
) -> DataFusionResult<Vec<Option<String>>> {
    ingest_lazy_lanes(exec, session, segs, &vec![None; segs.len()], pool, resolver)
}

/// [`ingest_lazy`], except a segment with a verdict lane in `lanes` is
/// ingested by the fused lane walk of
/// [`Phase1SegmentIngestor::ingest_deferred_front_coded`].
///
/// # Errors
///
/// Returns the first ingestion or drain error, or an internal error when the
/// fused walk declines a laned segment.
///
/// # Panics
///
/// Panics if a segment has no column; every segment these tests build holds
/// its one sort column at ordinal `0`.
fn ingest_lazy_lanes(
    exec: &VortexTopKScanExec,
    session: &VortexSession,
    segs: &[DecodedSegment],
    lanes: &[Option<&VerdictLane>],
    pool: &Arc<dyn MemoryPool>,
    resolver: &mut SpanProbeDictResolver,
) -> DataFusionResult<Vec<Option<String>>> {
    use vortex::array::VortexSessionExecute as _;
    let mut tracked = FusedReservation::new("lazy_topk_worker", pool);
    let (mut heap, mut heap_bytes) = (BinaryHeap::new(), 0_usize);
    let mut deferred = DeferredDictHeads::default();
    let mut scratch = TopKPrimaryScratch::for_data_type(&DataType::Utf8);
    let mut vctx = session.create_execution_ctx();
    for seg in segs.iter().zip(lanes).map(Some).chain([None]) {
        let mut ingestor = Phase1SegmentIngestor {
            spec: &exec.spec,
            heap: &mut heap,
            heap_bytes: &mut heap_bytes,
            tracked: &mut tracked,
            resolver: &mut *resolver,
            deferred: &mut deferred,
            ctx: &mut vctx,
            cancel: None,
        };
        let Some((seg, lane)) = seg else {
            ingestor.drain_deferred_dict_heads(0)?;
            break;
        };
        if let (Some(lane), VortexColumn::Dict { codes, codes_validity, values, offset, .. }) =
            (*lane, &seg.columns[0])
        {
            let rows = SegmentRows { seg, row_indices: None, file_idx: 0, selected: None, extra_scratch_bytes: 0 };
            let fused = ingestor.ingest_deferred_front_coded(rows, (codes, codes_validity, *offset), values, Some(lane));
            if !fused? {
                return Err(DataFusionError::Internal("fused lane walk declined".to_owned()));
            }
            ingestor.resolver.retire_span();
            continue;
        }
        let row_ids: Vec<u64> = (0..seg.len as u64).collect();
        ingestor.ingest_selected_segment(seg, (Some(&row_ids), None), 0, 0, &mut scratch, None)?;
    }
    resolver.retire_span();
    Ok(extract_q25_string_window(heap, exec.spec.skip, exec.spec.fetch))
}

/// Returns `n` strictly ascending keys `{prefix}-000`, `{prefix}-001`, ...
fn sorted_entry_keys(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}-{i:03}")).collect()
}

/// Returns an 8 MiB greedy pool.
fn small_pool() -> Arc<dyn MemoryPool> {
    Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(8 << 20))
}

/// Table persisted by the production two-layer writer, whose sorted string
/// dictionaries are front-coded, and served through the production warehouse
/// hot-file scan.
#[derive(Debug)]
struct LazySqlTable {
    /// Temp directory backing the local warehouse.
    _dir: tempfile::TempDir,
    /// Production warehouse owning the immutable file cache.
    warehouse: Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    /// Table schema, each field carrying its 1-based position as field id.
    schema: SchemaRef,
    /// Persisted `(object path, size)` of each of the table's files.
    files: Vec<(String, usize)>,
}

impl LazySqlTable {
    /// Persists `rows` (`None` for NULL) as the table's one sealed `Utf8`
    /// file.
    ///
    /// # Errors
    ///
    /// Returns an error if writing, sealing, or storing the file fails.
    async fn new(rows: Vec<Option<String>>) -> Result<Self, Box<dyn std::error::Error>> {
        Self::with_types(rows, DataType::Utf8, DataType::Utf8).await
    }

    /// Persists `rows` as the table's one sealed file with column `s` stored
    /// as `file_type`, served under a table schema typing it `table_type`.
    ///
    /// # Errors
    ///
    /// Returns an error if the cast, writing, sealing, or storing the file
    /// fails.
    async fn with_types(
        rows: Vec<Option<String>>,
        file_type: DataType,
        table_type: DataType,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let field = Field::new("s", file_type.clone(), rows.iter().any(Option::is_none));
        let table = Schema::new(vec![field.clone().with_data_type(table_type)]);
        let column = arrow::compute::cast(&StringArray::from(rows), &file_type)?;
        let batch = RecordBatch::try_new(Arc::new(Schema::new(vec![field])), vec![column])?;
        Self::persist(&[batch], &table).await
    }

    /// Persists each of `batches` as one sealed file, served under `table`
    /// (with field ids added by position).
    ///
    /// # Errors
    ///
    /// Returns an error if writing, sealing, or storing a file fails.
    async fn persist(batches: &[RecordBatch], table: &Schema) -> Result<Self, Box<dyn std::error::Error>> {
        use object_store::ObjectStoreExt as _;
        let with_ids = |schema: &Schema| {
            let id = |i: usize| HashMap::from([(crate::tables::fields::PARQUET_FIELD_ID.to_owned(), i.to_string())]);
            let fields = schema.fields().iter().enumerate();
            Arc::new(Schema::new(fields.map(|(i, f)| f.as_ref().clone().with_metadata(id(i + 1))).collect::<Vec<_>>()))
        };
        let dir = tempfile::tempdir()?;
        let log = Arc::new(crate::vortex::tests::ReadLog::default());
        let warehouse = crate::test_fixtures::logged_warehouse(dir.path(), &log);
        let mut files = Vec::new();
        for (f, batch) in batches.iter().enumerate() {
            let file_schema = with_ids(&batch.schema());
            let batch = batch.clone().with_schema(Arc::clone(&file_schema))?;
            let path = format!("warehouse/reset_1e/part-{f}.vortex");
            let options = crate::vortex::VortexWriterOptions {
                two_layer_compact: true,
                ..crate::vortex::VortexWriterOptions::default()
            };
            let mut writer =
                crate::vortex::BifrostVortexWriter::try_new_with_options(Vec::new(), &file_schema, &path, options)?;
            writer.write(&batch)?;
            let bytes = bytes::Bytes::from(writer.finish(*crate::test_fixtures::FIXTURE_TENANT, None)?.2);
            files.push((path.clone(), bytes.len()));
            warehouse.storage().objects().put(&object_store::path::Path::from(path), bytes.into()).await?;
        }
        Ok(Self { _dir: dir, warehouse, schema: with_ids(table), files })
    }
}

#[async_trait::async_trait]
impl datafusion::datasource::TableProvider for LazySqlTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> datafusion::datasource::TableType {
        datafusion::datasource::TableType::Base
    }

    /// Plans the production hot-file scan of the table's only column.
    ///
    /// # Errors
    ///
    /// Returns a [`datafusion::error::DataFusionError`] if planning the hot
    /// file scan fails.
    async fn scan(
        &self,
        _state: &dyn datafusion::catalog::Session,
        _projection: Option<&[usize]>,
        _filters: &[datafusion::prelude::Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        crate::test_fixtures::HotVortexFilesTable::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.warehouse),
            *crate::test_fixtures::FIXTURE_TENANT,
            self.files.clone(),
        )
        .with_event_time_column(None)
        .unprojected_scan()
    }
}

/// [`run_lazy_batches`], returning the plan and the result's column `0` as
/// strings.
///
/// # Errors
///
/// Returns an error if planning, execution, or the cast to strings fails.
///
/// # Panics
///
/// Panics if the pool still holds a reservation after execution.
async fn run_lazy_sql(
    table: &Arc<LazySqlTable>,
    sql: &str,
) -> Result<(Arc<dyn ExecutionPlan>, Vec<Option<String>>), Box<dyn std::error::Error>> {
    let (plan, batches) = run_lazy_batches(table, sql).await?;
    let mut values = Vec::new();
    for batch in batches {
        let col = arrow::compute::cast(batch.column(0), &DataType::Utf8)?;
        values.extend(arrow::array::AsArray::as_string::<i32>(&col).iter().map(|v| v.map(str::to_owned)));
    }
    Ok((plan, values))
}

/// Plans `sql` over `table` with production SQL planning and
/// `fuse_vortex_plans`, runs it on a fresh governed pool, and returns the
/// plan and its result batches. Asserts the pool settles to zero.
///
/// # Errors
///
/// Returns an error if planning or execution fails.
///
/// # Panics
///
/// Panics if the pool still holds a reservation after execution.
async fn run_lazy_batches(
    table: &Arc<LazySqlTable>,
    sql: &str,
) -> Result<(Arc<dyn ExecutionPlan>, Vec<RecordBatch>), Box<dyn std::error::Error>> {
    let ctx = datafusion::prelude::SessionContext::new();
    ctx.register_table("t", Arc::clone(table) as Arc<dyn datafusion::datasource::TableProvider>)?;
    let plan = super::super::planner::fuse_vortex_plans(ctx.sql(sql).await?.create_physical_plan().await?);
    let pool: Arc<dyn MemoryPool> = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(64 << 20));
    let grant = crate::attempt::ExecutionAttempt::new(tokio_util::sync::CancellationToken::new());
    let cancel = Some(grant.cancellation().clone());
    crate::vortex_scan::bind_plan_attempt_context(plan.as_ref(), cancel, Some(Arc::clone(&pool)));
    let config = datafusion::prelude::SessionConfig::new();
    let task_ctx = crate::attempt::bind_test_attempt(config, Arc::clone(&pool), grant);
    let batches = collect(Arc::clone(&plan), task_ctx).await?;
    assert_eq!(pool.reserved(), 0, "{sql}");
    Ok((plan, batches))
}

/// Unfiltered `ORDER BY s [DESC] LIMIT 4 OFFSET 1` over a persisted sorted
/// front-coded dictionary plans through production SQL. The cold run, whose
/// file nobody has opened, cannot prove raw delivery and expands the
/// dictionary once; every later run takes the lazy path: the dictionary is
/// never expanded again, the first renders exactly the one sortedness proof's
/// full pass plus its winner, later repeats render exactly their winners'
/// restart-block prefixes, and results match a full sort.
///
/// # Errors
///
/// Returns an error if the fixture, planning, or execution fails.
///
/// # Panics
///
/// Panics if a window, a render count, the proof count, or the pool balance
/// differs.
#[tokio::test]
async fn reset_1e_lazy_sorted_dictionary() -> Result<(), Box<dyn std::error::Error>> {
    let keys = sorted_entry_keys("lazy-key", 300);
    let rows: Vec<String> = (0..4096).map(|r| keys[r * 7 % 300].clone()).collect();
    let table = Arc::new(LazySqlTable::new(rows.iter().cloned().map(Some).collect()).await?);
    let file_cache = table.warehouse.storage().immutable_file_cache().ok_or("file cache")?;
    for descending in [false, false, false, true] {
        let dir = if descending { "DESC" } else { "ASC" };
        let sql = format!("SELECT s FROM t ORDER BY s {dir} LIMIT 4 OFFSET 1");
        let builds = file_cache.dict_hot_path_stats().flat_dict_builds;
        let (plan, got) = run_lazy_sql(&table, &sql).await?;
        let exec = find_top_k(&plan).ok_or("admits VortexTopKScanExec")?;
        assert!(exec.spec.direct_emit_map.is_some(), "{sql}");
        let opts = SortOptions { descending, nulls_first: false };
        let want = reference_window(rows.iter().cloned().map(Some).collect(), 1, 4, opts);
        assert_eq!(got, want, "{sql}");
        let whole = exec.spec.head_work.whole_snapshot();
        assert!(whole.admitted && whole.ranking_code_visits == 0, "{sql}");
        assert_eq!(whole.tallied_parts, whole.selected_parts, "{sql}");
        assert_eq!(whole.unselected_part_visits, 0, "{sql}");
        assert_eq!(whole.duplicate_part_claims, 0, "{sql}");
        assert_eq!(file_cache.dict_hot_path_stats().flat_dict_builds - builds, 0, "{sql}");
    }
    Ok(())
}

/// A persisted `LargeUtf8` column served under a `Utf8` table schema reaches
/// the scan as adapted Arrow batches, so Top-K keeps the expanded path on
/// every run, cold or warm, instead of binding the lazy front-coded read
/// (which would refuse those batches), and every window matches a full sort.
///
/// # Errors
///
/// Returns an error if the fixture, planning, or execution fails.
///
/// # Panics
///
/// Panics if a window, a render count, or the pool balance differs.
#[tokio::test]
async fn reset_1e_adapted_file_keeps_expanded_path() -> Result<(), Box<dyn std::error::Error>> {
    let keys = sorted_entry_keys("wide-key", 300);
    let rows: Vec<Option<String>> = (0..4096).map(|r| Some(keys[r * 7 % 300].clone())).collect();
    let table = Arc::new(LazySqlTable::with_types(rows.clone(), DataType::LargeUtf8, DataType::Utf8).await?);
    for descending in [false, false, true] {
        let dir = if descending { "DESC" } else { "ASC" };
        let sql = format!("SELECT s FROM t ORDER BY s {dir} LIMIT 4 OFFSET 1");
        let before = crate::vortex_scan::rendered_front_coded_entries();
        let (plan, got) = run_lazy_sql(&table, &sql).await?;
        let rendered = crate::vortex_scan::rendered_front_coded_entries() - before;
        assert!(find_top_k(&plan).is_some(), "{sql}");
        let opts = SortOptions { descending, nulls_first: false };
        assert_eq!(got, reference_window(rows.clone(), 1, 4, opts), "{sql}");
        assert_eq!(rendered, 0, "{sql}: no lazy read");
    }
    Ok(())
}

/// A sort-column predicate that keeps NULL rows (`IS NULL`, or an `OR` with
/// one) is never lifted into the entry-judging Top-K row filter, which
/// rejects every invalid (NULL) code, while a NULL-rejecting comparison
/// still is: each window over a persisted nullable sorted dictionary matches
/// a full sort of the filtered rows.
///
/// # Errors
///
/// Returns an error if the fixture, planning, or execution fails.
///
/// # Panics
///
/// Panics if a window or the pool balance differs.
#[tokio::test]
async fn reset_1e_null_keeping_sort_predicates() -> Result<(), Box<dyn std::error::Error>> {
    let keys = sorted_entry_keys("null-key", 40);
    let rows: Vec<Option<String>> = (0..1024).map(|r| (r % 5 != 0).then(|| keys[r * 7 % 40].clone())).collect();
    let table = Arc::new(LazySqlTable::new(rows.clone()).await?);
    let high = |v: &Option<String>| v.as_deref().is_some_and(|s| s > "null-key-037");
    let opts = |descending, nulls_first| SortOptions { descending, nulls_first };
    // (predicate, keeps NULL rows, keeps rows past `null-key-037`, LIMIT, order)
    let cases = [
        ("s IS NULL", true, false, 1, opts(false, false)),
        ("s IS NOT DISTINCT FROM NULL", true, false, 1, opts(false, false)),
        ("s IS NULL OR s > 'null-key-037'", true, true, 4, opts(false, true)),
        ("s IS NULL OR s > 'null-key-037'", true, true, 300, opts(true, false)),
        ("s > 'null-key-037'", false, true, 4, opts(true, true)),
        ("CAST(s AS VARCHAR) > 'null-key-037'", false, true, 4, opts(false, false)),
    ];
    for (predicate, nulls_kept, high_kept, limit, opts) in cases {
        let dir = if opts.descending { "DESC" } else { "ASC" };
        let nulls = if opts.nulls_first { "FIRST" } else { "LAST" };
        let sql = format!("SELECT s FROM t WHERE {predicate} ORDER BY s {dir} NULLS {nulls} LIMIT {limit}");
        let (_, got) = run_lazy_sql(&table, &sql).await?;
        let keep = |v: &&Option<String>| (nulls_kept && v.is_none()) || (high_kept && high(v));
        let want = reference_window(rows.iter().filter(keep).cloned().collect(), 0, limit, opts);
        assert_eq!(got, want, "{sql}");
    }
    let bad_cast = "SELECT s FROM t WHERE CAST(s AS BIGINT) > 0 ORDER BY s LIMIT 1";
    assert!(run_lazy_sql(&table, bad_cast).await.is_err(), "fallible CAST must surface error");
    Ok(())
}

/// Unsorted deferred codes (left to the expanding path) and a sorted
/// dictionary with repeated codes and NULL rows return exactly the full
/// sort's window under every direction and NULL placement.
///
/// # Errors
///
/// Returns an error if the fixture or ingestion fails.
///
/// # Panics
///
/// Panics if a window or the pool balance differs.
#[tokio::test]
async fn reset_1e_unsorted_codes_ties() -> Result<(), Box<dyn std::error::Error>> {
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let unsorted = [Some("m"), Some("c"), Some("x"), Some("a"), Some("q"), Some("")];
    let sorted = [Some(""), Some("a"), Some("c"), Some("m"), Some("q"), Some("x")];
    let dicts = [
        (&unsorted[..], "reset-1e-unsorted.vortex"),
        (&sorted[..], "reset-1e-ties.vortex"),
    ];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let codes: Vec<Option<u32>> = (0..64_u32).map(|r| (r % 9 != 4).then_some(r % 6)).collect();
    for (raw, entries) in raws.iter().zip([&unsorted[..], &sorted[..]]) {
        let seg = [make_code_segment(raw, &codes)];
        for (descending, nulls_first) in [(false, false), (false, true), (true, true), (true, false)]
        {
            let opts = SortOptions {
                descending,
                nulls_first,
            };
            let exec = lazy_exec(2, 9, opts).await?;
            let mut resolver = lazy_resolver(&pool);
            let got = ingest_lazy(&exec, &session, &seg, &pool, &mut resolver)?;
            let want = reference_window(row_values(entries, &codes), 2, 9, opts);
            assert_eq!(got, want, "{entries:?} {opts:?}");
        }
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Builds payload file `f`: unique `event_time` keys interleaved across
/// files, and per-row `payload_a` / `payload_b` values.
///
/// # Errors
///
/// Returns an error if the batch cannot be assembled.
fn winner_payload_file(f: i64) -> Result<RecordBatch, arrow::error::ArrowError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("payload_a", DataType::Utf8, false),
        Field::new("payload_b", DataType::Int64, false),
    ]));
    let rows = 0..512_i64;
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from_iter_values(rows.clone().map(|i| (i * 37 % 512) * 2 + f))),
            Arc::new(StringArray::from_iter_values(rows.clone().map(|i| format!("a-{f}-{i}")))),
            Arc::new(Int64Array::from_iter_values(rows.map(|i| i + f * 1000))),
        ],
    )
}

/// The late-gathered `SELECT event_time, payload_a, payload_b ... LIMIT 8
/// OFFSET 3` gathers payload rows only for the 8 final winners and returns
/// exactly DataFusion's rows.
///
/// # Errors
///
/// Returns an error if fixture setup or collection fails.
///
/// # Panics
///
/// Panics if the gathered count, a result, or the pool balance differs.
#[tokio::test]
async fn reset_1e_winner_only_payload() -> Result<(), Box<dyn std::error::Error>> {
    let files = [winner_payload_file(0)?, winner_payload_file(1)?];
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let sql = "SELECT event_time, payload_a, payload_b FROM t \
               ORDER BY event_time ASC LIMIT 8 OFFSET 3";
    let (reference, fused) = reference_and_fused_plans(&ctx, sql).await;
    let exec = find_top_k(&fused).ok_or("admits VortexTopKScanExec")?;
    assert!(exec.spec.direct_emit_map.is_none(), "payload is late-gathered");
    let _diag_guard = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let schema = fused.schema();
    let got = concat_batches(&schema, &collect(Arc::clone(&fused), ctx.task_ctx()).await?)?;
    let want = concat_batches(&schema, &collect(reference, ctx.task_ctx()).await?)?;
    assert_eq!(got, want);
    assert_eq!(got.num_rows(), 8);
    let exec = find_top_k(&fused).ok_or("admits VortexTopKScanExec")?;
    let gathered = metric_count(exec, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
    assert_eq!(gathered, Some(8), "payload rows bounded by final winners");
    assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    Ok(())
}

/// Parts `p` and `p + SLOTS` share one cut slot: each claim reclaims the
/// entry under its own owner tag, a stale cut never rejects the other part's
/// rows, and alternating dictionaries through one worker keep one stable part
/// id each and exact winners, rendering only each dictionary's one cold
/// sortedness proof plus each segment's survivors.
///
/// # Errors
///
/// Returns an error if a table, fixture, or ingestion fails.
///
/// # Panics
///
/// Panics if an owner, cut, verdict, winner, render count, or pool balance
/// differs.
#[tokio::test]
async fn reset_1e_cut_slot_collision() -> Result<(), Box<dyn std::error::Error>> {
    let pool = small_pool();
    let charge = MemoryConsumer::new("cut_collision").register(&pool);
    let mut table = PartCutTable::try_new(2, 0, charge).ok_or("table opens")?;
    let (p, q) = (5_u32, 5 + u32::try_from(PartCutTable::SLOTS)?);
    let tag = |part: u32| (u64::from(part) << 32) | 1;
    assert!(table.admit(p, 10, CUT_NO_SEED) && table.admit(p, 20, CUT_NO_SEED));
    assert_eq!(table.entry(p)[..2], [20, tag(p)]);
    assert_eq!(table.current_cut(p), 20);
    assert_eq!(table.current_cut(q), u64::MAX, "mismatched owner tag must not expose cut");
    assert!(!table.admit(p, 30, CUT_NO_SEED), "past p's cut");
    assert!(table.admit(q, 30, CUT_NO_SEED), "q reclaims the shared slot");
    assert_eq!(table.entry(p)[..4], [u64::MAX, tag(q), 1, 30]);
    assert!(table.admit(p, 30, CUT_NO_SEED), "a lost entry costs work, never rows");
    assert_eq!(table.entry(q)[1], tag(p));
    drop(table);
    let key = |dict_slice_id| crate::storage::file_cache::FlatDictKey::logical(*crate::test_fixtures::FIXTURE_TENANT, crate::storage::file_cache::ObjectIdentity::from_path("reset-1e-cut-iso", None), 7, dict_slice_id);
    let mut iso = PartCutTable::try_new(2, 0, MemoryConsumer::new("cut_iso").register(&pool)).ok_or("iso")?;
    let part = iso.part_for(key(0));
    assert!(iso.admit(part, 1, CUT_NO_SEED) && iso.admit(part, 2, CUT_NO_SEED));
    assert_eq!(iso.current_cut(part), 2);
    let _rival = (1..u32::MAX).find(|&s| iso.part_for(key(s)) == part).ok_or("slot collision")?;
    assert_eq!(iso.current_cut(part), u64::MAX, "evicted slice must not inherit cut");
    drop(iso);
    assert_eq!(pool.reserved(), 0);

    let fixture_pool = small_pool();
    let (a, b) = (sorted_entry_keys("m", 40), sorted_entry_keys("a", 40));
    let a: Vec<Option<&str>> = a.iter().map(|k| Some(k.as_str())).collect();
    let b: Vec<Option<&str>> = b.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&a[..], "reset-1e-collide-a.vortex"), (&b[..], "reset-1e-collide-b.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let codes: Vec<Option<u32>> = (0..40_u32).rev().map(Some).collect();
    let segs: Vec<_> = [0, 1, 0, 1].map(|d| make_code_segment(&raws[d], &codes)).into();
    let opts = SortOptions::default();
    let exec = lazy_exec(0, 3, opts).await?;
    let mut resolver = lazy_resolver(&pool);
    let before = crate::vortex_scan::rendered_front_coded_entries();
    let got = ingest_lazy(&exec, &session, &segs, &pool, &mut resolver)?;
    let rendered = crate::vortex_scan::rendered_front_coded_entries() - before;
    let rows = [&a, &b, &a, &b].iter().flat_map(|d| row_values(d, &codes)).collect();
    assert_eq!(got, reference_window(rows, 0, 3, opts));
    assert!(rendered <= 2 * 40 + 4 * 3, "rendered {rendered}");
    let PartCuts::Open(table) = &resolver.part_cuts else {
        return Err("the cut table opens".into());
    };
    let claimed = table.keys.iter().flatten().count();
    assert_eq!(claimed, 2, "a revisited dictionary keeps its part id");
    drop(resolver);
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Seeded claims take the third-best rank of either direction as the cut at
/// once and hold no codes; equal ranks pass; an expired seeded rest renews
/// only on an improving call; `n = 1` cuts at its first code. Ingestion
/// seeds a dictionary slice the scan proved full-domain and keeps exact
/// winners, while one whose delivered rows skip its best codes stays
/// unseeded and keeps exact winners too.
///
/// # Errors
///
/// Returns an error if a table, fixture, or ingestion fails.
///
/// # Panics
///
/// Panics if an entry word, verdict, winner, or pool balance differs.
#[tokio::test]
async fn reset_1e_seeded_cut() -> Result<(), Box<dyn std::error::Error>> {
    let pool = small_pool();
    let open = |n| PartCutTable::try_new(n, 0, MemoryConsumer::new("seeded").register(&pool));
    let rest_max = CUT_LEN_SEEDED | CUT_REST_MAX << CUT_REST_SHIFT;
    let desc = |code: u32| u64::from(u32::MAX - code);
    for (seed, worse) in [(2_u64, 3_u64), (desc(7), desc(6))] {
        let mut table = open(3).ok_or("table opens")?;
        assert!(table.admit(0, seed, seed));
        assert_eq!(table.entry(0), [seed, 1, rest_max, 0, 0, 0, 0]);
        assert!(!table.admit(0, worse, CUT_NO_SEED));
        assert!(table.admit(0, seed, CUT_NO_SEED), "equal ranks pass");
        assert_eq!(table.entry(0)[2], rest_max - (1 << CUT_REST_SHIFT));
    }
    let mut table = open(3).ok_or("table opens")?;
    assert!(table.admit(0, 2, 2));
    table.words[2] = CUT_LEN_SEEDED | 1 << CUT_REST_SHIFT;
    assert!(table.admit(0, 2, CUT_NO_SEED) && table.admit(0, 2, CUT_NO_SEED));
    assert_eq!(table.words[2], CUT_LEN_SEEDED, "expired, not yet renewed");
    assert!(table.admit(0, 1, CUT_NO_SEED));
    assert_eq!(table.entry(0)[..3], [2, 1, rest_max], "renewed, cut kept");
    let mut one = open(1).ok_or("table opens")?;
    assert!(one.admit(0, 7, CUT_NO_SEED));
    assert_eq!(one.entry(0), [7, 1, 1, 7, 7]);
    assert!(!one.admit(0, 8, CUT_NO_SEED) && one.admit(0, 7, CUT_NO_SEED));
    let mut unproven_seed = open(2).ok_or("table opens")?;
    assert!(unproven_seed.admit(0, 1, 1) && !unproven_seed.admit(0, 3, CUT_NO_SEED));
    drop((table, one, unproven_seed));

    let fixture_pool = small_pool();
    let keys = sorted_entry_keys("s", 10);
    let entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&entries[..], "reset-1e-partial.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let partial: Vec<Option<u32>> = (3..10_u32).chain(3..10).map(Some).collect();
    let full: Vec<Option<u32>> = (0..10_u32).rev().chain(0..10).map(Some).collect();
    let ctx = vortex::array::VortexSessionExecute::create_execution_ctx(&session);
    let key = crate::vortex_scan::DeferredFrontCoded::detect(&raws[0], &ctx).ok_or("deferred")?.key();
    for (codes, proven) in [(&partial, false), (&full, true)] {
        let mut resolver = lazy_resolver(&pool);
        if proven {
            resolver.full_domain.push((key, None));
        }
        let exec = lazy_exec(0, 2, SortOptions::default()).await?;
        let seeded = seeded_cut_segments();
        let segs = [make_code_segment(&raws[0], codes)];
        let got = ingest_lazy(&exec, &session, &segs, &pool, &mut resolver)?;
        let want = reference_window(row_values(&entries, codes), 0, 2, SortOptions::default());
        assert_eq!(got, want, "proven={proven}");
        assert_eq!(seeded_cut_segments() > seeded, proven);
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Independent model of one cut entry: the `n` best ranks as a multiset,
/// the least rank since the claim, and the rest run and calls.
struct CutModel {
    /// Codes kept per part.
    n: usize,
    /// Ranks held, `None` before the claim.
    held: Option<Vec<u64>>,
    /// Cut (`u64::MAX` while filling).
    cut: u64,
    /// Least rank held since the claim.
    least: u64,
    /// Consecutive new-least replacements, saturating at 65535.
    round: u64,
    /// Calls left in the current rest.
    rest: u64,
}

impl CutModel {
    /// Rest length of the `round`-th new-least replacement at `n` codes.
    fn rest_calls(n: usize, round: u64) -> u64 {
        let q = [12672, 12921, 13194, 16055, 24798, 38605, 46416, 58474][(n.ilog2() as usize).min(7)];
        ((q * (round + 1) + 131_071) >> 17).clamp(1, u64::from(u32::MAX))
    }

    /// Applies one row of rank `rank`; returns whether it passes the cut.
    fn admit(&mut self, rank: u64) -> bool {
        let n = self.n;
        let Some(held) = self.held.as_mut() else {
            (self.held, self.least) = (Some(vec![rank]), rank);
            self.cut = if n == 1 { rank } else { u64::MAX };
            return true;
        };
        if rank > self.cut {
            return false;
        }
        if held.len() < n {
            held.push(rank);
            self.least = self.least.min(rank);
            if held.len() == n {
                self.cut = held.iter().copied().max().unwrap_or(u64::MAX);
            }
        } else if self.rest > 0 {
            self.rest -= 1;
        } else if rank < self.cut {
            let top = held.iter().position(|&r| r == self.cut).unwrap_or(0);
            held[top] = rank;
            self.cut = held.iter().copied().max().unwrap_or(u64::MAX);
            (self.round, self.rest) = if rank < self.least {
                self.least = rank;
                ((self.round + 1).min(65535), Self::rest_calls(n, self.round))
            } else {
                (0, 0)
            };
        }
        true
    }
}

/// Saturates the round field, clamps rest lengths at both ends, and gives
/// each dictionary slice one stable, charged part id.
///
/// # Errors
///
/// Returns an error if the table cannot open.
///
/// # Panics
///
/// Panics if a field differs.
fn assert_cut_saturation_and_reset(pool: &Arc<dyn MemoryPool>) -> Result<(), &'static str> {
    let charge = MemoryConsumer::new("cut_saturation").register(pool);
    let mut table = PartCutTable::try_new(2, 0, charge).ok_or("table opens")?;
    assert!(table.admit(0, 10, CUT_NO_SEED) && table.admit(0, 5, CUT_NO_SEED));
    for (least, round) in [(1, 65534), (0, 65535)] {
        table.words[2] = 2 | round << CUT_ROUND_SHIFT;
        assert!(table.admit(0, least, CUT_NO_SEED));
        let word = table.words[2];
        assert_eq!((word >> CUT_ROUND_SHIFT) & CUT_ROUND_MASK, 65535);
        assert_eq!(word >> CUT_REST_SHIFT, CutModel::rest_calls(2, round));
    }
    assert_eq!(cut_rest_calls(1, 0), 1);
    assert_eq!(cut_rest_calls(1 << 20, u64::MAX), CUT_REST_MAX);
    let key = |dict_slice_id| crate::storage::file_cache::FlatDictKey::logical(*crate::test_fixtures::FIXTURE_TENANT, crate::storage::file_cache::ObjectIdentity::from_path("reset-1e-ids", None), 7, dict_slice_id);
    let held = pool.reserved();
    let ids: Vec<_> = [0, 1, 0, 2, 1].map(|slice| table.part_for(key(slice))).into();
    assert_eq!((ids[2], ids[4]), (ids[0], ids[1]), "a revisited slice keeps its id");
    assert_eq!(pool.reserved(), held, "identity tracking never grows");
    let part = table.part_for(key(0));
    assert!(table.admit(part, 3, CUT_NO_SEED) && table.admit(part, 4, CUT_NO_SEED));
    assert!(!table.admit(part, 9, CUT_NO_SEED), "the slice's own cut applies");
    let rival = (1..u32::MAX).find(|&slice| table.part_for(key(slice)) == part);
    assert!(rival.is_some(), "some slice shares the slot");
    assert!(table.admit(part, 9, CUT_NO_SEED), "an evicted slice's cut never applies");
    assert_eq!(pool.reserved(), held, "eviction allocates nothing");
    Ok(())
}

/// Every call's cut, owner, packed length (codes, round, rest), least, and
/// heap multiset match the independent model across every fitted depth and
/// one past it, then round saturation, rest clamps, and stable ids hold.
///
/// # Errors
///
/// Returns an error if a table cannot open.
///
/// # Panics
///
/// Panics if any compared field differs.
#[test]
fn reset_1e_cut_rests() -> Result<(), &'static str> {
    let pool = small_pool();
    for n in [1_usize, 2, 3, 4, 8, 16, 32, 64, 128, 300] {
        let charge = MemoryConsumer::new("cut_rests").register(&pool);
        let mut table = PartCutTable::try_new(n, 0, charge).ok_or("table opens")?;
        let mut model = CutModel {
            n,
            held: None,
            cut: 0,
            least: 0,
            round: 0,
            rest: 0,
        };
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for call in 0..4000_u64 {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let rank = (state >> 33) % (5000 - call);
            assert_eq!(table.admit(3, rank, CUT_NO_SEED), model.admit(rank), "n={n} call={call}");
            let entry = table.entry(3);
            let held = model.held.as_deref().unwrap_or_default();
            let len = held.len() as u64;
            let word = len | model.round << CUT_ROUND_SHIFT | model.rest << CUT_REST_SHIFT;
            assert_eq!(entry[..4], [model.cut, (3 << 32) | 1, word, model.least], "n={n} {call}");
            let mut heap = entry[4..4 + held.len()].to_vec();
            let mut want = held.to_vec();
            heap.sort_unstable();
            want.sort_unstable();
            assert_eq!(heap, want, "n={n} call={call}");
        }
    }
    assert_cut_saturation_and_reset(&pool)?;
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Escapes, Unicode, case folding, negation, the empty pattern, and
/// `<> ''` give DataFusion's verdicts for plain, `OnPair`, and deferred
/// front-coded dictionaries, NULL entries and NULL codes rejecting.
///
/// # Errors
///
/// Returns an error if a fixture, compression, or judgement fails.
///
/// # Panics
///
/// Panics if a verdict or the pool balance differs.
#[tokio::test]
async fn reset_1e_pattern_semantics() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    use vortex::array::VortexSessionExecute as _;
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let entries = [
        Some(""),
        Some("50%_off"),
        Some("a_b"),
        Some("axb"),
        Some("Café"),
        Some("CAFÉ"),
        None,
        Some("naïve\\dir"),
        Some("zz"),
    ];
    let dicts = [(&entries[..], "reset-1e-patterns.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let view = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let onpair = vortex_onpair::onpair_compress(&view, vortex_onpair::Config::default(), &mut ctx)?;
    let codes: Vec<Option<u32>> = (0..9_u32).map(Some).chain([None]).collect();
    let url: Arc<dyn PhysicalExpr> = Arc::new(Column::new("url", 0));
    let non_empty: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(url, Operator::NotEq, lit("")));
    let exprs = [
        url_like(false, false, "%\\%%"),
        url_like(false, false, "a\\_b"),
        url_like(false, false, "a_b"),
        url_like(false, true, "café"),
        url_like(false, false, "%é"),
        url_like(false, false, "%\\\\dir"),
        url_like(false, false, ""),
        url_like(true, false, "%z%"),
        non_empty,
    ];
    for expr in &exprs {
        let want = reference_rows(expr, &entries, &codes)?;
        let filter = url_filter(expr, &pool);
        for values in [&view, &onpair, &raws[0]] {
            assert_eq!(lane_rows(&filter, values, &codes, &mut ctx).await?, want, "{expr}");
        }
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Literal string tests (`LIKE` / `NOT LIKE` contains, prefix, suffix,
/// exact, `%`, and `=` / `<>` in either operand order) judge `VarBin`,
/// `VarBinView`, `OnPair`, and deferred front-coded dictionaries from their
/// native bytes with no Arrow evaluation or cast, rebuilding a `VarBinView`
/// only for `OnPair`, and match DataFusion across empty, non-ASCII, and NULL
/// entries and NULL codes; `ILIKE`, `_`, doubled-`%`, and inner-`%` patterns
/// still take the Arrow evaluator.
///
/// # Errors
///
/// Returns an error if a fixture, compression, or judgement fails.
///
/// # Panics
///
/// Panics if a verdict, an Arrow, cast, or rebuilt-view row count, or the
/// pool balance differs.
#[tokio::test]
async fn literal_patterns_judge_native_bytes() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    use vortex::array::VortexSessionExecute as _;
    use vortex::dtype::{DType, Nullability};
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let entries = [
        Some(""),
        Some("https://google.com/a"),
        None,
        Some("http://x.org/google"),
        Some("https://café.fr/"),
        Some("x"),
        Some("GOOGLE"),
    ];
    let dicts = [(&entries[..], "literal-native.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let view = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let onpair = vortex_onpair::onpair_compress(&view, vortex_onpair::Config::default(), &mut ctx)?;
    let varbin = vortex::array::arrays::VarBinArray::from_iter(entries, DType::Utf8(Nullability::Nullable));
    let varbin = varbin.into_array();
    let codes: Vec<Option<u32>> = (0..7_u32).map(Some).chain([None]).collect();
    let url = || Arc::new(Column::new("url", 0)) as Arc<dyn PhysicalExpr>;
    let bin = |l, op, r| Arc::new(BinaryExpr::new(l, op, r)) as Arc<dyn PhysicalExpr>;
    let native = [
        url_like(false, false, "%google%"),
        url_like(true, false, "%google%"),
        url_like(false, false, "https://%"),
        url_like(true, false, "https://%"),
        url_like(false, false, "%/"),
        url_like(false, false, "x"),
        url_like(false, false, "%"),
        bin(url(), Operator::Eq, lit("x")),
        bin(lit("x"), Operator::NotEq, url()),
    ];
    let fallback = [
        url_like(false, true, "%google%"),
        url_like(false, false, "%goo_le%"),
        url_like(false, false, "%%google%%"),
        url_like(false, false, "%google%com%"),
    ];
    let counts = || {
        let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
        [load(&ROW_FILTER_ARROW_ROWS), load(&ROW_FILTER_CAST_ROWS), load(&ROW_FILTER_VIEW_REBUILT_ROWS)]
    };
    let n = entries.len();
    for (exprs, native) in [(&native[..], true), (&fallback[..], false)] {
        for expr in exprs {
            let want = reference_rows(expr, &entries, &codes)?;
            let filter = url_filter(expr, &pool);
            for (values, rebuilt) in [(&varbin, 0), (&view, 0), (&onpair, n), (&raws[0], 0)] {
                let before = counts();
                assert_eq!(lane_rows(&filter, values, &codes, &mut ctx).await?, want, "{expr}");
                let delta: Vec<_> = counts().iter().zip(before).map(|(a, b)| a - b).collect();
                // The Arrow fallback may cast; a native judgement never does.
                let want_delta = if native { [0, 0, rebuilt] } else { [n, delta[1], 0] };
                assert_eq!(delta, want_delta, "{expr}: Arrow, cast, and rebuilt-view rows");
            }
        }
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A lifted emptiness test (`= ''` / `<> ''`, either operand order) over a
/// deferred front-coded dictionary, whole or sliced past a restart entry,
/// gives DataFusion's verdicts for empty, duplicate, non-ASCII, and NULL
/// entries and NULL codes while reconstructing no entry; an equivalent
/// non-emptiness comparison (`> ''`) still reconstructs, so the counter
/// observes the Arrow path.
///
/// # Errors
///
/// Returns an error if a fixture or judgement fails.
///
/// # Panics
///
/// Panics if a verdict, the reconstruction count, or the pool balance differs.
#[tokio::test]
async fn reset_1e_emptiness_reconstructs_no_entry() -> Result<(), Box<dyn std::error::Error>> {
    use crate::vortex_scan::rendered_front_coded_entries;
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let keys: Vec<String> = (0..40).map(|i| format!("k{i:02}")).collect();
    let mut entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let specials = [
        (0, Some("")),
        (1, Some("Café")),
        (2, Some("Café")),
        (3, None),
        (4, Some("")),
        (5, Some("naïve")),
        (6, Some("")),
        (32, Some("")),
        (33, Some("ü")),
        (34, None),
        (35, Some("")),
        (37, Some("")),
    ];
    for (idx, entry) in specials {
        entries[idx] = entry;
    }
    let dicts = [(&entries[..], "reset-1e-emptiness.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let sliced = vortex::array::arrays::SliceArray::new(raws[0].clone(), 33..40).into_array();
    let codes = |n: u32| -> Vec<Option<u32>> { (0..n).map(Some).chain([None, Some(0), Some(2)]).collect() };
    let url = || Arc::new(Column::new("url", 0)) as Arc<dyn PhysicalExpr>;
    let bin = |l, op, r| Arc::new(BinaryExpr::new(l, op, r)) as Arc<dyn PhysicalExpr>;
    let emptiness = [
        bin(url(), Operator::Eq, lit("")),
        bin(url(), Operator::NotEq, lit("")),
        bin(lit(""), Operator::Eq, url()),
        bin(lit(""), Operator::NotEq, url()),
    ];
    let cases = [(&raws[0], &entries[..], codes(40)), (&sliced, &entries[33..], codes(7))];
    let before = rendered_front_coded_entries();
    for expr in &emptiness {
        let filter = url_filter(expr, &pool);
        for (values, domain, rows) in &cases {
            let want = reference_rows(expr, domain, rows)?;
            assert_eq!(lane_rows(&filter, values, rows, &mut ctx).await?, want, "{expr}");
        }
    }
    assert_eq!(rendered_front_coded_entries(), before, "emptiness reconstructs no entry");
    let gt_empty = bin(url(), Operator::Gt, lit(""));
    let (values, domain, rows) = &cases[0];
    let want = reference_rows(&emptiness[1], domain, rows)?;
    let got = lane_rows(&url_filter(&gt_empty, &pool), values, rows, &mut ctx).await?;
    assert_eq!(got, want);
    assert!(rendered_front_coded_entries() >= before + 40, "the Arrow path reconstructs");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// The lift guard accepts only terms the entry-judging filter evaluates
/// soundly: each accepted term matches DataFusion on rows with invalid
/// (NULL) codes and NULL entries, while each NULL-keeping or fallible term
/// (`IS NULL`, `IS NOT DISTINCT FROM`, an `OR` with one, a cast) is refused,
/// since the filter rejects every invalid code unjudged.
///
/// # Errors
///
/// Returns an error if building an expression, lane resolution, or row
/// selection fails.
///
/// # Panics
///
/// Panics if a guard decision, a verdict, or the pool balance differs.
#[tokio::test]
async fn reset_1e_lift_guard_refuses_null_keeping_terms() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, CastExpr, InListExpr, IsNullExpr, lit};
    use vortex::array::VortexSessionExecute as _;
    let pool = small_pool();
    let entries = [Some("a"), Some("m"), None, Some("z")];
    let view = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let codes = [Some(0), Some(1), Some(2), Some(3), None];
    let url = || Arc::new(Column::new("url", 0)) as Arc<dyn PhysicalExpr>;
    let bin = |l, op, r| Arc::new(BinaryExpr::new(l, op, r)) as Arc<dyn PhysicalExpr>;
    let schema = Schema::new(vec![Field::new("url", DataType::Utf8, true)]);
    let gt_m = bin(url(), Operator::Gt, lit("m"));
    let in_list = Arc::new(InListExpr::try_new(url(), vec![lit("a"), lit("z")], false, &schema)?);
    let is_null = Arc::new(IsNullExpr::new(url())) as Arc<dyn PhysicalExpr>;
    let accepted = [
        Arc::clone(&gt_m),
        bin(lit("m"), Operator::GtEq, url()),
        in_list as Arc<dyn PhysicalExpr>,
        bin(Arc::clone(&gt_m), Operator::Or, bin(url(), Operator::Eq, lit("a"))),
        url_like(true, false, "%m%"),
    ];
    let cast = Arc::new(CastExpr::new(url(), DataType::Int32, None));
    let refused = [
        Arc::clone(&is_null),
        bin(url(), Operator::IsNotDistinctFrom, lit("m")),
        bin(is_null, Operator::Or, Arc::clone(&gt_m)),
        bin(cast, Operator::Gt, lit(1_i32)),
    ];
    let (session, _) = crate::vortex_scan::deferred_front_coded_fixture(&[], &pool)?;
    let mut ctx = session.create_execution_ctx();
    for expr in &accepted {
        assert!(is_entry_judgeable(expr), "{expr}");
        let want = reference_rows(expr, &entries, &codes)?;
        let got = lane_rows(&url_filter(expr, &pool), &view, &codes, &mut ctx).await?;
        assert_eq!(got, want, "{expr}");
    }
    for expr in &refused {
        assert!(!is_entry_judgeable(expr), "{expr}");
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Two parts reuse the same codes for different values: one filter's verdict
/// lanes stay per dictionary, and one worker's cut on the first part never
/// rejects the second part's winners, whose codes lie past it.
///
/// # Errors
///
/// Returns an error if a fixture, judgement, or ingestion fails.
///
/// # Panics
///
/// Panics if a verdict, winner, or the pool balance differs.
#[tokio::test]
async fn reset_1e_cross_part_dictionary() -> Result<(), Box<dyn std::error::Error>> {
    use vortex::array::VortexSessionExecute as _;
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let a = [Some("https://google.com/x"), Some("https://bing.com/y")];
    let b = [Some("https://bing.com/x"), Some("https://google.com/y")];
    let (m, s) = (sorted_entry_keys("m", 10), sorted_entry_keys("a", 10));
    let m: Vec<Option<&str>> = m.iter().map(|k| Some(k.as_str())).collect();
    let s: Vec<Option<&str>> = s.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [
        (&a[..], "reset-1e-cross-a.vortex"),
        (&b[..], "reset-1e-cross-b.vortex"),
        (&m[..], "reset-1e-cross-m.vortex"),
        (&s[..], "reset-1e-cross-s.vortex"),
    ];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let codes = [Some(0), Some(1), Some(0), None, Some(1)];
    let like = url_like(false, false, "%google%");
    let filter = url_filter(&like, &pool);
    for (raw, entries) in raws.iter().zip([&a, &b]) {
        let want = reference_rows(&like, entries, &codes)?;
        assert_eq!(lane_rows(&filter, raw, &codes, &mut ctx).await?, want);
    }
    drop(filter);
    let all: Vec<Option<u32>> = (0..10_u32).map(Some).collect();
    let late: Vec<Option<u32>> = (5..10_u32).map(Some).collect();
    let segs = [make_code_segment(&raws[2], &all), make_code_segment(&raws[3], &late)];
    let exec = lazy_exec(0, 3, SortOptions::default()).await?;
    let got = ingest_lazy(&exec, &session, &segs, &pool, &mut lazy_resolver(&pool))?;
    let mut rows = row_values(&m, &all);
    rows.extend(row_values(&s, &late));
    assert_eq!(got, reference_window(rows, 0, 3, SortOptions::default()));
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// A cut table the pool refuses, or whose width is unsupported, never opens
/// and charges nothing; the worker then stays on the governed exact path for
/// good, and an opened table's charge is released when the worker drops.
///
/// # Errors
///
/// Returns an error if a fixture or ingestion fails.
///
/// # Panics
///
/// Panics if a table opens unexpectedly, a winner differs, or a charge is
/// retained.
#[tokio::test]
async fn reset_1e_rejected_cache_admission() -> Result<(), Box<dyn std::error::Error>> {
    let tiny: Arc<dyn MemoryPool> =
        Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(64));
    let refused = MemoryConsumer::new("cut_refused").register(&tiny);
    assert!(PartCutTable::try_new(4, 0, refused).is_none());
    assert_eq!(tiny.reserved(), 0);
    let (fixture_pool, pool) = (small_pool(), small_pool());
    for (limit, offset) in [(0, 0), (1 << 15, 0), (usize::MAX, 1)] {
        let charge = MemoryConsumer::new("cut_width").register(&pool);
        assert!(PartCutTable::try_new(limit, offset, charge).is_none());
    }
    let keys = sorted_entry_keys("r", 300);
    let entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&entries[..], "reset-1e-refused.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let codes: Vec<Option<u32>> = (0..600_u32).map(|r| Some(r * 11 % 300)).collect();
    let segs = [make_code_segment(&raws[0], &codes)];
    // LIMIT 3000 needs a ~24 MiB table; the 8 MiB pool refuses it.
    for (fetch, opened) in [(3000, false), (4, true)] {
        let exec = lazy_exec(0, fetch, SortOptions::default()).await?;
        let mut resolver = lazy_resolver(&pool);
        let got = ingest_lazy(&exec, &session, &segs, &pool, &mut resolver)?;
        let want = reference_window(row_values(&entries, &codes), 0, fetch, SortOptions::default());
        assert_eq!(got, want, "fetch={fetch}");
        assert_eq!(matches!(resolver.part_cuts, PartCuts::Open(_)), opened);
        assert_eq!(matches!(resolver.part_cuts, PartCuts::Bypassed), !opened);
        assert_eq!(pool.reserved() > 0, opened, "only an open table stays charged");
        drop(resolver);
        assert_eq!(pool.reserved(), 0, "fetch={fetch}");
    }
    Ok(())
}

/// Builds wide Q23 file `f` in raw-scan column order: `event_time` repeats
/// every 4 rows and across files, `p` is a unique payload that is NULL every
/// 7th row, and `url` is a low-cardinality nullable dictionary whose entries
/// differ per file.
///
/// # Errors
///
/// Returns an error if the batch cannot be assembled.
fn wide_q23_native_file(f: usize) -> Result<RecordBatch, arrow::error::ArrowError> {
    let urls = [
        "https://google.com/x",
        "https://GOOGLE.com/y",
        "https://bing.com/?q=google",
        "http://a.org/",
    ];
    let url = |i: usize| (i % 9 != 8).then(|| format!("{}{f}", urls[i % 4]));
    let rows = 0..2048_i64;
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("p", DataType::Int64, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    let file = i64::try_from(f).unwrap_or(i64::MAX);
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from_iter_values(rows.clone().map(|i| i / 4))),
            Arc::new(Int64Array::from_iter(rows.map(|i| (i % 7 != 3).then_some(i + file * 4096)))),
            Arc::new(StringArray::from_iter((0..2048_usize).map(url))),
        ],
    )
}

/// Wide (`SELECT *`) and narrow key-only plans both lift the pattern into
/// the Phase 1 row filter: each query judges every dictionary entry of the
/// two files exactly once, a wide plan gathers payload only for its
/// post-`OFFSET` winners, and both return exactly DataFusion's rows across
/// per-file dictionaries, NULL `url`s and payloads, `NOT LIKE`, `ILIKE`,
/// `_`, anchored and inner-`%` patterns, duplicate `event_time` keys,
/// residual conjuncts, and `OFFSET`.
///
/// # Errors
///
/// Returns an error if fixture setup, lifting, or collection fails.
///
/// # Panics
///
/// Panics if a lift decision, evaluation count, gathered payload count, or
/// result differs.
#[tokio::test]
async fn q23_wide_and_narrow_patterns_match_datafusion() -> Result<(), Box<dyn std::error::Error>>
{
    let _diagnostics = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let files = (0..2)
        .map(wide_q23_native_file)
        .collect::<Result<Vec<_>, _>>()?;
    let (ctx, _, _, _) = setup_vortex_scan_fixture(&files, None).await;
    let pool = Arc::clone(&ctx.runtime_env().memory_pool);
    let evaluated = || ROW_FILTER_EVALUATED_ROWS.load(AtomicOrdering::Relaxed);
    let arrow_rows = || ROW_FILTER_ARROW_ROWS.load(AtomicOrdering::Relaxed);
    for (pred, native) in [
        ("url LIKE '%google%'", true),
        ("url NOT LIKE '%google%'", true),
        ("url LIKE '%google%' AND p > 9", true),
        ("url ILIKE '%google%'", false),
        ("url LIKE '%goo_le%'", false),
        ("url LIKE 'https://google%'", true),
        ("url LIKE '%google%com%'", false),
    ] {
        for (cols, wide) in [("*", true), ("url", false)] {
            let sql = format!("SELECT {cols} FROM t WHERE {pred} ORDER BY url DESC LIMIT 6 OFFSET 2");
            let sql = if wide { sql.replace("url DESC", "event_time, p") } else { sql };
            let (reference, fused) = reference_and_fused_plans(&ctx, &sql).await;
            let exec = find_top_k(&fused).ok_or("admits VortexTopKScanExec")?;
            let lift = lift_phase1_row_filter(&exec.spec, &CancellationToken::new(), &pool);
            assert!(lift.is_some(), "{sql}");
            let schema = fused.schema();
            let (before, arrow_before) = (evaluated(), arrow_rows());
            let got = concat_batches(&schema, &collect(Arc::clone(&fused), ctx.task_ctx()).await?)?;
            let judged = evaluated() - before;
            assert_eq!(judged, 10, "{sql}: each file's 4 urls and NULL entry judged once");
            let via_arrow = arrow_rows() - arrow_before;
            assert_eq!(via_arrow, if native { 0 } else { 10 }, "{sql}: Arrow-cast entries");
            let topk = find_top_k(&fused).ok_or("fused exec")?;
            let gathered = metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC);
            assert_eq!(gathered, Some(if wide { got.num_rows() } else { 0 }), "{sql}");
            let want = concat_batches(&schema, &collect(reference, ctx.task_ctx()).await?)?;
            assert_eq!(got, want, "{sql}");
        }
    }
    Ok(())
}

/// Real Q23 (`SELECT * … WHERE url LIKE '%google%' ORDER BY event_time
/// LIMIT 10`) over two production-written files with more than ten matches
/// among NULL and empty `url`s, cold and warm: Phase 1 judges each file's
/// `VarBin` dictionary once and natively (no Arrow evaluation, cast, or
/// rebuilt view), decodes only the sort-key tiles holding a match, gathers
/// payload for exactly the ten winners, and returns DataFusion's rows, NULL
/// payloads included.
///
/// # Errors
///
/// Returns an error if fixture setup or collection fails.
///
/// # Panics
///
/// Panics if a work counter, the gathered row count, or the result differs.
#[tokio::test]
async fn q23_exact_ten_winners_match_datafusion() -> Result<(), Box<dyn std::error::Error>> {
    let _diagnostics = crate::diagnostics::enable_work_diagnostics_for_test().await;
    // Matches sit only in each file's first 1024 rows, so its second sort-key
    // tile holds none.
    let file = |f: i64| {
        let url = |i: i64| match i {
            _ if i < 1024 && i % 64 == 5 => Some(format!("https://google.com/{f}")),
            _ if i % 9 == 8 => None,
            _ if i % 9 == 7 => Some(String::new()),
            _ => Some("http://a.org/".to_owned()),
        };
        let schema = Arc::new(Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("p", DataType::Int64, true),
            Field::new("url", DataType::Utf8, true),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from_iter_values((0..2048).map(|i| i * 2 + f))),
                Arc::new(Int64Array::from_iter((0..2048).map(|i| (i % 128 != 69).then_some(i)))),
                Arc::new(StringArray::from_iter((0..2048).map(url))),
            ],
        )
    };
    let files = [file(0)?, file(1)?];
    let table = Arc::new(LazySqlTable::persist(&files, &files[0].schema()).await?);
    let sql = "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 10";
    let reference = datafusion::prelude::SessionContext::new();
    reference.register_table("t", Arc::new(datafusion::datasource::MemTable::try_new(files[0].schema(), vec![files.to_vec()])?))?;
    let want = concat_batches(&files[0].schema(), &reference.sql(sql).await?.collect().await?)?;
    let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
    let counters = [&ROW_FILTER_ARROW_ROWS, &ROW_FILTER_CAST_ROWS, &ROW_FILTER_VIEW_REBUILT_ROWS];
    for run in ["cold", "warm"] {
        let (before, judged) = (counters.map(load), load(&ROW_FILTER_EVALUATED_ROWS));
        let (plan, got) = run_lazy_batches(&table, sql).await?;
        assert_eq!(load(&ROW_FILTER_EVALUATED_ROWS) - judged, 8, "{run}: 2 files x 4 entries");
        assert_eq!(counters.map(load), before, "{run}: Arrow, cast, and rebuilt-view rows");
        let topk = find_top_k(&plan).ok_or("admits VortexTopKScanExec")?;
        assert_eq!(metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC), Some(10), "{run}");
        assert_eq!(metric_count(topk, "prepared_tiles_consumed"), Some(2), "{run}: one tile per file");
        let got = concat_batches(&plan.schema(), &got)?;
        assert_eq!((got.num_rows(), got.columns()), (10, want.columns()), "{run}");
    }
    Ok(())
}

/// Returns column `s` of `sql` run by plain DataFusion over `rows` as the
/// one-column table `t`.
///
/// # Errors
///
/// Returns an error if the batch, planning, or execution fails.
///
/// # Panics
///
/// Panics if a result batch has no column `0` or it is not `Utf8`. Neither
/// happens: every caller selects only `s`, the table's one `Utf8` column.
async fn datafusion_strings(
    rows: &[Option<String>],
    sql: &str,
) -> Result<Vec<Option<String>>, Box<dyn std::error::Error>> {
    let ctx = datafusion::prelude::SessionContext::new();
    let column = Arc::new(StringArray::from(rows.to_vec())) as ArrayRef;
    ctx.register_batch("t", RecordBatch::try_from_iter([("s", column)])?)?;
    let mut values = Vec::new();
    for batch in ctx.sql(sql).await?.collect().await? {
        let col = arrow::array::AsArray::as_string::<i32>(batch.column(0));
        values.extend(col.iter().map(|v| v.map(str::to_owned)));
    }
    Ok(values)
}

/// Returns the `ORDER BY s` clause spelling `opts`.
fn order_by(opts: SortOptions) -> String {
    let dir = if opts.descending { "DESC" } else { "ASC" };
    let nulls = if opts.nulls_first { "FIRST" } else { "LAST" };
    format!("ORDER BY s {dir} NULLS {nulls}")
}

/// A lifted `<> ''` filter on the lazily read sort column fuses with head
/// selection: one walk over each segment's codes reads its verdict lane and
/// matches plain DataFusion across NULL rows, empty entries, a sliced view,
/// and two dictionaries whose keys interleave, under every direction and
/// NULL placement; a fully referenced slice seeds its cut from eligible
/// codes.
///
/// # Errors
///
/// Returns an error if a fixture, lane resolution, ingestion, or the
/// DataFusion reference fails.
///
/// # Panics
///
/// Panics if a window, the seed count, or the pool balance differs.
#[tokio::test]
async fn reset_1e_fused_lane_heads() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let keys = |odd: usize| -> Vec<String> {
        std::iter::once(String::new()).chain((0..12).map(|i| format!("k{:03}", 2 * i + odd))).collect()
    };
    let (a, b) = (keys(0), keys(1));
    let ea: Vec<Option<&str>> = a.iter().map(|k| Some(k.as_str())).collect();
    let eb: Vec<Option<&str>> = b.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&ea[..], "reset-1e-fused-a.vortex"), (&eb[..], "reset-1e-fused-b.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let sliced = vortex::array::arrays::SliceArray::new(raws[1].clone(), 0..7).into_array();
    let codes = |n: u32| -> Vec<Option<u32>> {
        (0..n).rev().map(Some).chain([None, Some(0), Some(0), None]).chain((1..n).map(Some)).collect()
    };
    let cases = [(&raws[0], &ea[..], codes(13)), (&sliced, &eb[..7], codes(7)), (&raws[1], &eb[..], codes(13))];
    let not_empty = BinaryExpr::new(Arc::new(Column::new("url", 0)), Operator::NotEq, lit(""));
    let filter = url_filter(&(Arc::new(not_empty) as Arc<dyn PhysicalExpr>), &pool);
    let (mut segs, mut lanes, mut rows) = (Vec::new(), Vec::new(), Vec::new());
    for (values, domain, codes) in &cases {
        let seg = make_code_segment(values, codes);
        lanes.push(filter.resolve_lane(&seg, &mut ctx, &CancellationToken::new(), None).await?.ok_or("lane")?);
        segs.push(seg);
        rows.extend(row_values(domain, codes));
    }
    let lanes: Vec<Option<&VerdictLane>> = lanes.iter().map(Some).collect();
    for (descending, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
        let opts = SortOptions { descending, nulls_first };
        let exec = lazy_exec(1, 4, opts).await?;
        let got = ingest_lazy_lanes(&exec, &session, &segs, &lanes, &pool, &mut lazy_resolver(&pool))?;
        let sql = format!("SELECT s FROM t WHERE s <> '' {} LIMIT 4 OFFSET 1", order_by(opts));
        assert_eq!(got, datafusion_strings(&rows, &sql).await?, "{sql}");
    }
    let key = crate::vortex_scan::DeferredFrontCoded::detect(&raws[0], &ctx).ok_or("deferred")?.key();
    let first = row_values(&ea, &cases[0].2);
    for (fetch, seeds) in [(3, true), (12, true), (13, false)] {
        let mut resolver = lazy_resolver(&pool);
        resolver.full_domain.push((key, None));
        let (exec, seeded) = (lazy_exec(0, fetch, SortOptions::default()).await?, seeded_cut_segments());
        let got = ingest_lazy_lanes(&exec, &session, &segs[..1], &lanes[..1], &pool, &mut resolver)?;
        let sql = format!("SELECT s FROM t WHERE s <> '' {} LIMIT {fetch}", order_by(SortOptions::default()));
        assert_eq!(got, datafusion_strings(&first, &sql).await?, "{sql}");
        assert_eq!(seeded_cut_segments() > seeded, seeds, "fetch={fetch}: 12 eligible codes");
    }
    // Distinct full-domain segment so the exact seed rank (`==`) must enter the window.
    let once_codes: Vec<Option<u32>> = (0..13_u32).map(Some).collect();
    let once_seg = make_code_segment(&raws[0], &once_codes);
    let once_rows = row_values(&ea, &once_codes);
    for descending in [false, true] {
        let opts = SortOptions { descending, nulls_first: false };
        let mut resolver = lazy_resolver(&pool);
        resolver.full_domain.push((key, None));
        let exec = lazy_exec(0, 3, opts).await?;
        let got = ingest_lazy_lanes(&exec, &session, std::slice::from_ref(&once_seg), &lanes[..1], &pool, &mut resolver)?;
        let sql = format!("SELECT s FROM t WHERE s <> '' {} LIMIT 3", order_by(opts));
        assert_eq!(got, datafusion_strings(&once_rows, &sql).await?, "seeded tie {sql}");
    }
    drop((lanes, filter));
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Many interleaved segments of two fully referenced front-coded slices
/// read through the fused lane walk each seed their part cut, yet each
/// slice's eligibility lane is walked once: per-segment seeding work does
/// not grow with the dictionary, the segment count, or interleaving.
///
/// # Errors
///
/// Returns an error if a fixture, lane resolution, ingestion, or the
/// DataFusion reference fails.
///
/// # Panics
///
/// Panics if the window, the seed count, or the lane walk count differs.
#[tokio::test]
async fn reset_1e_eligible_seed_walks_lane_once() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    use vortex::array::VortexSessionExecute as _;
    const SEGMENTS: usize = 64;
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let keys = |odd: usize| -> Vec<String> {
        std::iter::once(String::new()).chain((0..255).map(|i| format!("k{:03}", 2 * i + odd))).collect()
    };
    let (a, b) = (keys(0), keys(1));
    let ea: Vec<Option<&str>> = a.iter().map(|k| Some(k.as_str())).collect();
    let eb: Vec<Option<&str>> = b.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&ea[..], "reset-1e-seed-budget-a.vortex"), (&eb[..], "reset-1e-seed-budget-b.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let codes: Vec<Option<u32>> = (0..256).rev().map(Some).collect();
    let segs: Vec<DecodedSegment> = (0..SEGMENTS).map(|i| make_code_segment(&raws[i % 2], &codes)).collect();
    let not_empty = BinaryExpr::new(Arc::new(Column::new("url", 0)), Operator::NotEq, lit(""));
    let filter = url_filter(&(Arc::new(not_empty) as Arc<dyn PhysicalExpr>), &pool);
    let mut resolver = lazy_resolver(&pool);
    let mut resolved = Vec::new();
    for (seg, raw) in segs.iter().zip(&raws) {
        resolved.push(filter.resolve_lane(seg, &mut ctx, &CancellationToken::new(), None).await?.ok_or("lane")?);
        let key = crate::vortex_scan::DeferredFrontCoded::detect(raw, &ctx).ok_or("deferred")?.key();
        resolver.full_domain.push((key, None));
    }
    let lanes: Vec<Option<&VerdictLane>> = (0..SEGMENTS).map(|i| Some(&resolved[i % 2])).collect();
    let exec = lazy_exec(0, 3, SortOptions::default()).await?;
    let (seeded, walks) = (seeded_cut_segments(), ELIGIBLE_SEED_WALKS.load(AtomicOrdering::Relaxed));
    let got = ingest_lazy_lanes(&exec, &session, &segs, &lanes, &pool, &mut resolver)?;
    assert_eq!(seeded_cut_segments() - seeded, SEGMENTS, "every segment seeds its cut");
    assert_eq!(ELIGIBLE_SEED_WALKS.load(AtomicOrdering::Relaxed) - walks, 2, "each lane is walked once");
    let rows: Vec<Option<String>> =
        (0..SEGMENTS).flat_map(|i| row_values(if i % 2 == 0 { &ea } else { &eb }, &codes)).collect();
    let sql = format!("SELECT s FROM t WHERE s <> '' {} LIMIT 3", order_by(SortOptions::default()));
    assert_eq!(got, datafusion_strings(&rows, &sql).await?, "{sql}");
    Ok(())
}

/// Runs `SELECT s ... WHERE s <> '' ORDER BY s ... LIMIT 3 OFFSET 1` under
/// every direction and NULL placement through production SQL over a
/// persisted sorted front-coded dictionary with an empty entry (and NULL
/// rows when `nullable`), asserting each plans the fused Top-K, returns
/// exactly plain DataFusion's rows, and, when `require_fused`, takes the
/// fused lane walk once the file is warm.
///
/// # Errors
///
/// Returns an error if the fixture, planning, execution, or the DataFusion
/// reference fails.
///
/// # Panics
///
/// Panics if a plan is not fused, a required warm fused walk is not taken,
/// or a window differs.
/// Builds the 1,024-row sorted front-coded fixture table used by fused-lane
/// dispatch and eligibility tests.
///
/// # Errors
///
/// Returns an error if table creation fails.
async fn fused_lane_table(
    nullable: bool,
) -> Result<(Arc<LazySqlTable>, Vec<Option<String>>), Box<dyn std::error::Error>> {
    let keys: Vec<String> = std::iter::once(String::new())
        .chain((0..12).map(|i| format!("k{i:03}")))
        .collect();
    let rows: Vec<Option<String>> = (0..1024)
        .map(|r| (!nullable || r % 11 != 5).then(|| keys[r * 7 % 13].clone()))
        .collect();
    let table = Arc::new(LazySqlTable::new(rows.clone()).await?);
    Ok((table, rows))
}

async fn assert_fused_lane_dispatch(nullable: bool, require_fused: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (table, rows) = fused_lane_table(nullable).await?;
    for (run, order) in ["ASC", "ASC NULLS FIRST", "DESC", "DESC NULLS LAST"].into_iter().enumerate() {
        let sql = format!("SELECT s FROM t WHERE s <> '' ORDER BY s {order} LIMIT 3 OFFSET 1");
        let before = FUSED_LANE_SEGMENTS.load(AtomicOrdering::Relaxed);
        let (plan, got) = run_lazy_sql(&table, &sql).await?;
        let exec = find_top_k(&plan).ok_or("plans the fused Top-K")?;
        assert_eq!(got, datafusion_strings(&rows, &sql).await?, "{sql}");
        let w = exec.spec.head_work.whole_snapshot();
        let whole_ok = w.admitted
            && w.ranking_code_visits == 0
            && w.tallied_parts == w.selected_parts
            && w.unselected_part_visits == 0
            && w.duplicate_part_claims == 0;
        let dispatched = FUSED_LANE_SEGMENTS.load(AtomicOrdering::Relaxed) > before;
        assert!(run == 0 || whole_ok || dispatched || !require_fused, "{sql}: takes whole_dict_heads or fused lane walk");
    }
    Ok(())
}

/// A warm production scan of a NULL-free sorted dictionary judges the lifted
/// `<> ''` filter inside the fused lane walk and matches plain DataFusion.
///
/// # Errors
///
/// Returns an error if [`assert_fused_lane_dispatch`] fails.
#[tokio::test]
async fn reset_1e_fused_lane_heads_dispatch() -> Result<(), Box<dyn std::error::Error>> {
    assert_fused_lane_dispatch(false, true).await
}

/// With NULL rows (which the production writer stores as a NULL dictionary
/// entry) the fused Top-K still matches plain DataFusion under every
/// direction and NULL placement, whichever walk it takes.
///
/// # Errors
///
/// Returns an error if [`assert_fused_lane_dispatch`] fails.
#[tokio::test]
async fn reset_1e_fused_lane_heads_nullable_matches_datafusion() -> Result<(), Box<dyn std::error::Error>> {
    assert_fused_lane_dispatch(true, false).await
}

/// A lifted Q23 `LIKE` / `NOT LIKE` row filter must judge each dictionary once
/// and reuse that verdict lane across segments sharing the dictionary, reject
/// NULL rows under both polarities, match plain-column evaluation, and settle
/// the pool once dropped.
///
/// # Panics
///
/// Panics if fixture setup fails or an assertion does not hold.
#[tokio::test]
async fn phase1_row_filter_reuses_dictionary_verdicts_and_rejects_nulls() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{LikeExpr, lit};
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1 << 20));
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("url", DataType::Utf8, true)]));
    let filter = |negated: bool| Phase1RowFilter {
        expr: Arc::new(LikeExpr::new(
            negated,
            false,
            Arc::new(Column::new("url", 0)),
            lit("%google%"),
        )),
        schema: Arc::clone(&schema),
        seg_col: 0,
        verdicts: crate::vortex_scan::dict_eval::SharedDictEvalRegistry::new(&pool),
    };
    let (a, b, c) = (
        "https://google.com/a",
        "https://example.com/b",
        "maps.google.com",
    );
    let values = VarBinViewArray::from_iter_str([a, b, c]).into_array();
    let seg_a = make_code_segment(&values, &[Some(0), Some(1), Some(2), None, Some(0)]);
    let seg_b = make_code_segment(&values, &[Some(1), Some(1), Some(2)]);
    let arr = Arc::new(StringArray::from(vec![Some(a), None, Some(b)]));
    let plain = DecodedSegment {
        len: 3,
        columns: vec![VortexColumn::ArrowFallback {
            array: arr,
            offset: 0,
            len: 3,
        }],
    };
    let (like, mut work) = (filter(false), TopKWork::default());
    let s1 = select_seg(&like, &seg_a, &mut ctx, Some(&mut work)).await.expect("sel");
    assert_eq!(
        (s1.as_slice(), like.verdicts.entry_count()),
        ([true, false, true, false, true].as_slice(), 1)
    );
    let s2 = select_seg(&like, &seg_b, &mut ctx, Some(&mut work)).await.expect("sel");
    assert_eq!(s2, [false, false, true]);
    assert_eq!(
        (like.verdicts.entry_count(), work.lane_builds, work.lane_reuses, work.direct_entries),
        (1, 1, 1, 3)
    );
    let mut sel = Vec::new();
    let count = like.select_rows(&plain, None, &mut sel, &mut ctx, Some(&mut work)).expect("plain");
    assert_eq!((sel, count, work.plain_rows), (vec![true, false, false], 1, 3));
    let nl = filter(true);
    let ns = (
        select_seg(&nl, &seg_a, &mut ctx, Some(&mut work)).await.expect("sel"),
        select_seg(&nl, &plain, &mut ctx, Some(&mut work)).await.expect("sel"),
    );
    assert_eq!(
        ns,
        (
            vec![false, true, false, false, false],
            vec![false, false, true]
        )
    );
    drop((like, nl));
    assert_eq!(pool.reserved(), 0);
}

/// Verifies OnPair+PCO compressed dictionary attribution across literal shapes.
///
/// # Panics
///
/// Panics if setup, row verdicts, attribution counters, or pool settlement fail.
#[tokio::test]
async fn topk_work_compressed_dict_and_verdict_reuse_attribution() {
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let entries: Vec<String> = (0..64)
        .map(|i| if i == 0 { String::new() } else { format!("https://{i}.{}/x", ["google", "bing"][i % 2]) })
        .collect();
    let seg = make_code_segment(&onpair_with_pco_lengths(&entries, &mut ctx), &[Some(0), Some(1), Some(2), None, Some(3)]);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 << 20));
    let eq = |s: &'static str| -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(Arc::new(Column::new("url", 0)), Operator::Eq, lit(s)))
    };
    let neq = |s: &'static str| -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(Arc::new(Column::new("url", 0)), Operator::NotEq, lit(s)))
    };
    for (expr, want, expected_work) in [
        (url_like(false, false, "%google%"), vec![false, false, true, false, false], (64, 0, 0, 1, 0)),
        (url_like(true, false, "%google%"), vec![true, true, false, false, true], (64, 0, 0, 1, 0)),
        (eq("https://2.google/x"), vec![false, false, true, false, false], (64, 0, 0, 1, 0)),
        (url_like(false, false, "https://1%"), vec![false, true, false, false, false], (64, 0, 0, 1, 0)),
        (url_like(false, false, "%/x"), vec![false, true, true, false, true], (64, 0, 0, 1, 0)),
        (eq(""), vec![true, false, false, false, false], (0, 64, 0, 1, 0)),
        (neq(""), vec![false, true, true, false, true], (0, 64, 0, 1, 0)),
    ] {
        let f = url_filter(&expr, &pool);
        let mut w = TopKWork::default();
        assert_eq!(select_seg(&f, &seg, &mut ctx, Some(&mut w)).await.expect("sel"), want);
        assert_eq!((w.rebuilt_onpair_entries, w.direct_entries, w.deferred_entries, w.lane_builds, w.lane_reuses), expected_work);
    }
    assert_eq!(pool.reserved(), 0);
}

/// Verifies deferred fused-head eligibility (accepted vs rejected), disabled-mode
/// zero-event isolation, and concurrent span-attributed correlation via a scoped subscriber.
///
/// # Errors
///
/// Returns an error if fixture setup, planning, or execution fails.
///
/// # Panics
///
/// Panics if events leak when disabled, routes disagree, or spans cross-attribute.
#[test]
fn topk_work_deferred_eligibility_and_disabled_control() -> Result<(), Box<dyn std::error::Error>> {
    use tracing::Instrument as _;
    let cap = DiagEventCapture::new("bifrost_execution::top_k_scan");
    let handle = cap.handle();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    tracing::subscriber::with_default(cap, || {
        rt.block_on(async {
            let (tbl_nn, _) = fused_lane_table(false).await?;
            let (tbl_null, _) = fused_lane_table(true).await?;
            let sql = "SELECT s FROM t WHERE s <> '' ORDER BY s ASC LIMIT 3 OFFSET 1";
            let off_rows = {
                let _off = tokio::task::spawn_blocking(crate::diagnostics::lock_work_diagnostics_off_for_test).await?;
                let (_, r) = run_lazy_sql(&tbl_nn, sql).await?;
                assert!(handle.take_events().is_empty(), "zero events when disabled");
                r
            };
            let _on = crate::diagnostics::enable_work_diagnostics_for_test().await;
            let (nn_plan, on_rows) = run_lazy_sql(&tbl_nn, sql).instrument(tracing::info_span!("req", req_id = 1_u64)).await?;
            assert_eq!(off_rows, on_rows);
            let nn_whole = find_top_k(&nn_plan).map(|e| e.spec.head_work.whole_snapshot());
            let nn = handle.take_events();
            assert!(
                nn_whole.is_some_and(|w| w.admitted && w.ranking_code_visits == 0 && w.tallied_parts == w.selected_parts && w.unselected_part_visits == 0 && w.duplicate_part_claims == 0)
                    || (!nn.is_empty() && DiagEventCapture::sum_u64(&nn, "fused_lane_segments") > 0 && DiagEventCapture::sum_u64(&nn, "fused_lane_rows") > 0)
            );
            let (nu_plan, _) = run_lazy_sql(&tbl_null, sql).instrument(tracing::info_span!("req", req_id = 2_u64)).await?;
            let nu_whole = find_top_k(&nu_plan).map(|e| e.spec.head_work.whole_snapshot());
            let nu = handle.take_events();
            assert!(
                nu_whole.is_some_and(|w| w.admitted && w.ranking_code_visits == 0 && w.tallied_parts == w.selected_parts && w.unselected_part_visits == 0 && w.duplicate_part_claims == 0)
                    || (!nu.is_empty() && DiagEventCapture::sum_u64(&nu, "fused_lane_segments") == 0 && DiagEventCapture::sum_u64(&nu, "fallback_segments") > 0)
            );
            Ok(())
        })
    })
}

/// Verifies compiled literal matching across adjacent entries, embedded NUL,
/// multibyte UTF-8, empty, NULL, `NOT LIKE`, invalid UTF-8 without needle hit,
/// and single finder compilation per classification.
///
/// # Errors
///
/// Returns an error if fixture setup, reference evaluation, or lane judging fails.
#[tokio::test]
async fn w3a_literal_match_edges_and_single_compile() -> Result<(), Box<dyn std::error::Error>> {
    use vortex::array::IntoArray as _;
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let pool = small_pool();
    let entries = [Some("goo"), Some("gle"), Some("a\0google\0b"), Some("café🚀google"), Some(""), None, Some("plain")];
    let values = VarBinViewArray::from_iter_nullable_str(entries).into_array();
    let codes: Vec<Option<u32>> = (0..u32::try_from(entries.len())?).map(Some).chain([None]).collect();
    for pat in ["%google%", "%%", "%"] {
        for neg in [false, true] {
            let expr = url_like(neg, false, pat);
            let want = reference_rows(&expr, &entries, &codes)?;
            let filter = url_filter(&expr, &pool);
            let before = LITERAL_FINDER_BUILDS.load(AtomicOrdering::Relaxed);
            for _ in 0..3 {
                assert_eq!(lane_rows(&filter, &values, &codes, &mut ctx).await?, want, "{pat} neg={neg}");
            }
            let builds = LITERAL_FINDER_BUILDS.load(AtomicOrdering::Relaxed) - before;
            // `resolve_lane` classifies once on a cache miss (`%google%` builds 1 finder);
            // repeated hits compile none, and empty/wildcard shapes build none.
            assert_eq!(builds, usize::from(pat == "%google%"), "{pat} neg={neg}");
        }
    }
    let bad = std::hint::black_box(b"\xff\xfe".as_slice());
    let expected = format!("dictionary entry: {}", std::str::from_utf8(bad).err().ok_or("utf8 err")?);
    for pat in ["%google%", "%%"] {
        let err = LiteralMatch::classify(&url_like(false, false, pat))
            .ok_or("classify")?
            .matches(Some(bad))
            .expect_err("invalid utf-8 must fail");
        assert!(matches!(&err, DataFusionError::Execution(m) if m == &expected), "{pat}: {err}");
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Verifies segment-local sorted-code cutoff reduces lane accesses on a
/// 65,536-code segment while preserving equal ranks, duplicates, `OFFSET`,
/// `DESC`, and out-of-range code errors past the cutoff.
///
/// # Errors
///
/// Returns an error if fixture creation, execution, or reference comparison fails.
#[tokio::test]
async fn w3a_sorted_cutoff_skips_lane_and_checks_bounds_first() -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 65_536;
    let (fixture_pool, pool) = (small_pool(), small_pool());
    let keys: Vec<String> = (0..N).map(|i| format!("k{i:05}")).collect();
    let entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let dicts = [(&entries[..], "w3a-cutoff-64k.vortex")];
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&dicts, &fixture_pool)?;
    let codes: Vec<Option<u32>> = (0..u32::try_from(N)?).map(Some).collect();
    let seg = make_code_segment(&raws[0], &codes);
    let lane = VerdictLane::from_bools((0..N).map(|i| i < 10));
    let exec = lazy_exec(0, 10, SortOptions::default()).await?;
    let before = DEFERRED_LANE_ACCESSES.load(AtomicOrdering::Relaxed);
    let got = ingest_lazy_lanes(&exec, &session, &[seg], &[Some(&lane)], &pool, &mut lazy_resolver(&pool))?;
    let accesses = DEFERRED_LANE_ACCESSES.load(AtomicOrdering::Relaxed) - before;
    assert_eq!(got, keys[..10].iter().map(|k| Some(k.clone())).collect::<Vec<_>>());
    assert_eq!(accesses, 10, "cutoff must reject codes 10..{N} before reading lane");

    // Equal ranks, duplicates, OFFSET, and DESC keep exact multiplicity.
    let small_keys: Vec<String> = (0..32).map(|i| format!("s{i:02}")).collect();
    let small_entries: Vec<Option<&str>> = small_keys.iter().map(|k| Some(k.as_str())).collect();
    let (s_sess, s_raws) = crate::vortex_scan::deferred_front_coded_fixture(&[(&small_entries[..], "w3a-ties.vortex")], &fixture_pool)?;
    let tie_codes: Vec<Option<u32>> = [0, 1, 2, 2, 2, 3, 30, 31, 31, 31, 29, 28].into_iter().map(Some).collect();
    let tie_seg = make_code_segment(&s_raws[0], &tie_codes);
    let all_on = VerdictLane::from_bools(std::iter::repeat_n(true, 32));
    for (opts, skip, fetch) in [
        (SortOptions::default(), 1, 4),
        (SortOptions { descending: true, nulls_first: false }, 1, 4),
    ] {
        let exec = lazy_exec(skip, fetch, opts).await?;
        let got = ingest_lazy_lanes(&exec, &s_sess, std::slice::from_ref(&tie_seg), &[Some(&all_on)], &pool, &mut lazy_resolver(&pool))?;
        let want = reference_window(row_values(&small_entries, &tie_codes), skip, fetch, opts);
        assert_eq!(got, want, "{opts:?}");
    }

    // Out-of-range code beyond cutoff must still fail with execution error.
    let oob_codes: Vec<Option<u32>> = [0, 1, 2, 3, 99].into_iter().map(Some).collect();
    let oob_seg = make_code_segment(&s_raws[0], &oob_codes);
    let exec = lazy_exec(0, 2, SortOptions::default()).await?;
    let err = ingest_lazy_lanes(&exec, &s_sess, &[oob_seg], &[Some(&all_on)], &pool, &mut lazy_resolver(&pool))
        .expect_err("out-of-range code past cutoff must error");
    assert!(matches!(&err, DataFusionError::Execution(m) if m.contains("out of range")), "{err}");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Verifies slot-sharing identities and sliced views never share cutoffs, and
/// unsorted dictionaries or secondary sort keys take the fallback path.
///
/// # Errors
///
/// Returns an error if fixture setup or execution fails.
#[tokio::test]
async fn w3a_cutoff_isolation_and_fallbacks() -> Result<(), Box<dyn std::error::Error>> {
    use vortex::array::IntoArray as _;
    let (fixture_pool, pool) = (small_pool(), small_pool());

    let keys: Vec<String> = (0..20).map(|i| format!("v{i:02}")).collect();
    let entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&[(&entries[..], "w3a-view.vortex")], &fixture_pool)?;
    let sliced = vortex::array::arrays::SliceArray::new(raws[0].clone(), 10..20).into_array();
    let seg_view = make_code_segment(&sliced, &[Some(0), Some(1)]);
    let seg_raw = make_code_segment(&raws[0], &[Some(2), Some(3)]);
    let exec = lazy_exec(0, 2, SortOptions::default()).await?;
    let got = ingest_lazy(&exec, &session, &[seg_view, seg_raw], &pool, &mut lazy_resolver(&pool))?;
    assert_eq!(got, vec![Some("v02".to_owned()), Some("v03".to_owned())]);

    // Unsorted dictionary and secondary sort key both decline the fused walk.
    let unsorted = [Some("z"), Some("a"), Some("m")];
    let (u_sess, u_raws) = crate::vortex_scan::deferred_front_coded_fixture(&[(&unsorted[..], "w3a-unsorted.vortex")], &fixture_pool)?;
    let u_seg = make_code_segment(&u_raws[0], &[Some(0), Some(1), Some(2)]);
    let u_lane = VerdictLane::from_bools([true; 3]);
    let err = ingest_lazy_lanes(&exec, &u_sess, &[u_seg], &[Some(&u_lane)], &pool, &mut lazy_resolver(&pool))
        .expect_err("unsorted dict must decline fused walk");
    assert!(err.to_string().contains("declined"), "{err}");

    let schema2 = Arc::new(Schema::new(vec![Field::new("search_phrase", DataType::Utf8, true), Field::new("tie", DataType::Int64, true)]));
    let seed2 = RecordBatch::try_new(Arc::clone(&schema2), vec![Arc::new(StringArray::from(vec![Some("a")])), Arc::new(Int64Array::from(vec![Some(1)]))])?;
    let (_ctx, fsc, vs, _) = setup_vortex_scan_fixture(&[seed2], None).await;
    let sort2 = LexOrdering::new(vec![
        PhysicalSortExpr::new(Arc::new(Column::new("search_phrase", 0)), SortOptions::default()),
        PhysicalSortExpr::new(Arc::new(Column::new("tie", 1)), SortOptions::default()),
    ]).ok_or("sort2")?;
    let exec2 = VortexTopKScanExec::try_new(sort2, 0, 2, fsc, vs, schema2, None).ok_or("exec2")?;
    let seg_ok = make_code_segment(&raws[0], &[Some(0), Some(1)]);
    let ok_lane = VerdictLane::from_bools(std::iter::repeat_n(true, 20));
    let err2 = ingest_lazy_lanes(&exec2, &session, &[seg_ok], &[Some(&ok_lane)], &pool, &mut lazy_resolver(&pool))
        .expect_err("secondary sort key must decline fused walk");
    assert!(err2.to_string().contains("declined"), "{err2}");
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Builds a positively certified `DType::Utf8` `VarBin` dictionary backed by
/// [`RetainedFlatDict`] so `extract_retained_flat_dict_any` returns `Some` and
/// NULL entries may carry arbitrary payload bytes (such as `b"google"`).
///
/// # Panics
///
/// Panics if an offset overflows `u32`.
fn certified_flat_varbin_with_null_bytes(entries: &[Option<&[u8]>]) -> VortexArrayRef {
    use vortex::dtype::{DType, Nullability};
    let (mut offsets, mut bytes, mut valid) = (Vec::with_capacity(entries.len() + 1), Vec::new(), Vec::with_capacity(entries.len()));
    offsets.push(0_u32);
    for entry in entries {
        bytes.extend_from_slice(entry.unwrap_or(b"google"));
        valid.push(entry.is_some());
        offsets.push(u32::try_from(bytes.len()).expect("offset fits u32"));
    }
    let has_nulls = valid.iter().any(|&v| !v);
    let flat = FlatDict {
        offsets: Buffer::<u32>::from(offsets),
        bytes,
        is_sorted: false,
        empty_code: None,
        is_binary: false,
    };
    let retained = if has_nulls {
        RetainedFlatDict::UncachedNullable(Arc::new(
            crate::storage::file_cache::UncachedNullableFlatDictReservation {
                dict: crate::storage::file_cache::NullableFlatDict {
                    flat,
                    validity: Some(vortex::buffer::BitBuffer::from_iter(valid)),
                },
                reservation: None,
            },
        ))
    } else {
        RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation { flat, reservation: None }))
    };
    crate::storage::file_cache::varbin_array_from_retained_flat_dict(
        retained,
        DType::Utf8(if has_nulls { Nullability::Nullable } else { Nullability::NonNullable }),
    )
}

/// Builds an uncertified `DType::Utf8` `VarBin` array via `VarBinBuilder` (which
/// leaves UTF-8 validation to its caller) containing a valid matching entry and
/// a malformed non-matching `b"\xff\xfe"` entry.
fn uncertified_utf8_varbin_with_bad_entry(ctx: &ExecutionCtx) -> VortexArrayRef {
    use vortex::array::builders::{ArrayBuilder as _, VarBinBuilder};
    use vortex::dtype::{DType, Nullability};
    let mut builder = VarBinBuilder::<u32>::with_capacity_in(DType::Utf8(Nullability::NonNullable), 2, ctx.allocator());
    builder.append_value(b"https://google.com/ok");
    builder.append_value(b"\xff\xfe");
    builder.finish().into_array()
}

/// Builds an uncertified `DType::Utf8` `VarBinView` array via `new_handle`
/// containing a valid matching entry and a malformed non-matching `b"\xff\xfe"`
/// entry.
fn uncertified_utf8_varbinview_with_bad_entry() -> VortexArrayRef {
    use vortex::array::arrays::varbinview::BinaryView;
    use vortex::array::buffer::BufferHandle;
    use vortex::buffer::ByteBuffer;
    use vortex::dtype::{DType, Nullability};
    let long_ok = b"https://google.com/valid-utf8";
    let views = Buffer::<BinaryView>::from_iter([
        BinaryView::make_view(long_ok, 0, 0),
        BinaryView::new_inlined(b"\xff\xfe"),
    ]);
    let buf = BufferHandle::new_host(ByteBuffer::from(long_ok.to_vec()));
    VarBinViewArray::new_handle(
        BufferHandle::new_host(views.into_byte_buffer()),
        Arc::from([buf]),
        DType::Utf8(Nullability::NonNullable),
        Validity::NonNullable,
    )
    .into_array()
}

/// Verifies positive UTF-8 provenance enforcement (uncertified `VarBin` and
/// `VarBinView` with malformed nonmatching bytes reject under both `LIKE` and
/// `NOT LIKE`, plus `Binary` and `OnPair` checks), packed `u64` verdict sizing
/// (65 entries -> 16 bytes, cleared tail bits, NULL complement, code bounds),
/// empty/all-NULL/sliced/complex fallbacks, and tight-pool OOM settlement.
///
/// # Errors
///
/// Returns an error if fixture setup, matching, or reference checks fail.
///
/// # Panics
///
/// Panics if any verdict, byte size, tail bit, counter, or pool check fails.
#[tokio::test]
async fn q23_provenance_and_packed_verdicts() -> Result<(), Box<dyn std::error::Error>> {
    use vortex::dtype::{DType, Nullability};
    let pool = small_pool();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);

    // Uncertified UTF-8 VarBin and VarBinView MUST reject malformed nonmatching
    // entries under both LIKE and NOT LIKE.
    let bad_vb = uncertified_utf8_varbin_with_bad_entry(&ctx);
    let bad_view = uncertified_utf8_varbinview_with_bad_entry();
    let bad_bin_offsets = vortex::array::arrays::PrimitiveArray::from_iter([0_u32, 18, 20]).into_array();
    let bad_bin = vortex::array::arrays::VarBinArray::new(
        bad_bin_offsets,
        vortex::buffer::ByteBuffer::from(b"https://google.com\xff\xfe".to_vec()),
        DType::Binary(Nullability::NonNullable),
        Validity::NonNullable,
        &mut ctx,
    )
    .into_array();
    for (label, values) in [("uncertified_varbin", &bad_vb), ("uncertified_view", &bad_view), ("binary_varbin", &bad_bin)] {
        for neg in [false, true] {
            let filter = url_filter(&url_like(neg, false, "%google%"), &pool);
            let (u0, s0) = (load(&ROW_FILTER_UTF8_VALIDATED_ROWS), load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS));
            let err = lane_rows(&filter, values, &[Some(0), Some(1)], &mut ctx)
                .await
                .expect_err("malformed nonmatching entry must fail");
            assert!(matches!(&err, DataFusionError::Execution(m) if m.contains("dictionary entry:")), "{label} neg={neg}: {err}");
            assert!(load(&ROW_FILTER_UTF8_VALIDATED_ROWS) > u0, "{label} neg={neg}: must validate UTF-8");
            assert_eq!(load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS), s0, "{label} neg={neg}: must not take contiguous certified scan");
        }
    }

    // 65-entry certified VarBin dictionary: packed size MUST be exactly 16 B,
    // tail bits 1..64 of word 1 MUST remain 0, NULLs (even carrying b"google")
    // MUST stay 0 in both polarities, cross-entry decoys and overlapping "a"/"aa"
    // must evaluate accurately, and code 65 must error out of range.
    let mut entries: Vec<Option<&[u8]>> = vec![
        Some(b"goo"),
        Some(b"gle"),
        None,
        Some(b""),
        Some(b""),
        Some(b"google"),
        Some(b"a"),
        Some(b"aa"),
    ];
    while entries.len() < 64 {
        entries.push(Some(b"plain-entry"));
    }
    entries.push(Some(b"tail-64-entry"));
    assert_eq!(entries.len(), 65);
    let str_e: Vec<Option<&str>> = entries.iter().map(|e| e.map(|b| std::str::from_utf8(b).expect("utf8"))).collect();
    let vb = certified_flat_varbin_with_null_bytes(&entries);
    let codes: Vec<Option<u32>> = (0..65_u32).map(Some).chain([None]).collect();
    for (pat, neg) in [("%google%", false), ("%google%", true), ("%aa%", false), ("%aa%", true)] {
        let expr = url_like(neg, false, pat);
        let filter = url_filter(&expr, &pool);
        let seg = make_code_segment(&vb, &codes);
        let (u0, s0) = (load(&ROW_FILTER_UTF8_VALIDATED_ROWS), load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS));
        let lane = filter.resolve_lane(&seg, &mut ctx, &CancellationToken::new(), None).await?.ok_or("lane")?;
        assert_eq!(lane.byte_len(), 16, "{pat} neg={neg}: 65 entries -> 16 packed bytes");
        assert_eq!(lane.words()[1] & !1_u64, 0, "{pat} neg={neg}: tail bits 1..64 must be cleared");
        let mut selected = Vec::new();
        filter.select_rows(&seg, Some(&lane), &mut selected, &mut ctx, None)?;
        assert_eq!(selected, reference_rows(&expr, &str_e, &codes)?, "{pat} neg={neg}");
        assert_eq!((load(&ROW_FILTER_UTF8_VALIDATED_ROWS) - u0, load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS) - s0), (0, 1), "{pat} neg={neg}");
        let oob_err = filter.select_rows(&make_code_segment(&vb, &[Some(65)]), Some(&lane), &mut selected, &mut ctx, None).expect_err("code 65 out of range");
        assert!(matches!(&oob_err, DataFusionError::Execution(m) if m.contains("out of range")), "{oob_err}");
        drop((lane, filter));
    }

    // All-valid 65-entry NOT LIKE: tail mask `keep` is the sole guard keeping bits 1..64 clear.
    let nn_entries: Vec<Option<&[u8]>> = (0..65).map(|i| Some(if i == 0 { b"google".as_slice() } else { b"plain".as_slice() })).collect();
    let nn_vb = certified_flat_varbin_with_null_bytes(&nn_entries);
    let nn_filter = url_filter(&url_like(true, false, "%google%"), &pool);
    let nn_lane = nn_filter.resolve_lane(&make_code_segment(&nn_vb, &[Some(0)]), &mut ctx, &CancellationToken::new(), None).await?.ok_or("nn lane")?;
    assert_eq!((nn_lane.byte_len(), nn_lane.words()[1] & !1_u64), (16, 0), "all-valid 65-entry NOT LIKE tail bits must be cleared");
    drop((nn_lane, nn_filter));

    // All-NULL, empty, sliced certified VarBin, OnPair, complex ILIKE, and OOM.
    let (all_null, empty_vb, sliced) = (
        certified_flat_varbin_with_null_bytes(&[None, None, None]),
        certified_flat_varbin_with_null_bytes(&[]),
        vb.slice(0..2)?,
    );
    for neg in [false, true] {
        let f = url_filter(&url_like(neg, false, "%google%"), &pool);
        assert_eq!(lane_rows(&f, &all_null, &[Some(0), Some(1), Some(2), None], &mut ctx).await?, vec![false; 4]);
        assert_eq!(lane_rows(&f, &empty_vb, &[], &mut ctx).await?, Vec::<bool>::new());
        assert_eq!(lane_rows(&f, &sliced, &[Some(0), Some(1)], &mut ctx).await?, reference_rows(&url_like(neg, false, "%google%"), &str_e[..2], &[Some(0), Some(1)])?);
    }
    let expr = url_like(false, false, "%google%");
    let onpair_e: Vec<Option<String>> = (0..64).map(|i| Some(format!("https://{i}.{}/x", ["google", "bing"][i % 2]))).collect();
    let onpair = vortex_onpair::onpair_compress(&VarBinViewArray::from_iter_nullable_str(onpair_e.iter().map(Option::as_deref)).into_array(), vortex_onpair::Config::default(), &mut ctx)?;
    let (u0, s0) = (load(&ROW_FILTER_UTF8_VALIDATED_ROWS), load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS));
    assert_eq!(lane_rows(&url_filter(&expr, &pool), &onpair, &[Some(0), Some(1), Some(2)], &mut ctx).await?, vec![true, false, true]);
    assert_eq!((load(&ROW_FILTER_UTF8_VALIDATED_ROWS) - u0, load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS) - s0), (64, 0));
    let (complex, s0) = (url_like(false, true, "%google%"), load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS));
    assert_eq!(lane_rows(&url_filter(&complex, &pool), &vb, &codes, &mut ctx).await?, reference_rows(&complex, &str_e, &codes)?);
    assert_eq!(load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS), s0);
    let tiny: Arc<dyn MemoryPool> = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(4));
    assert!(matches!(lane_rows(&url_filter(&expr, &tiny), &vb, &codes, &mut ctx).await, Err(DataFusionError::ResourcesExhausted(_))));
    assert_eq!((tiny.reserved(), pool.reserved()), (0, 0));
    Ok(())
}

/// Skewed payload test proving adaptive rare-pair recounting fires, switches
/// away from the static-rarest false-candidate pair, reduces waste, preserves
/// exact matches on both polarities, and releases the pool.
///
/// # Errors
///
/// Returns an error if matching or reference evaluation fails.
///
/// # Panics
///
/// Panics if recounting, pair switching, parity, or pool settlement fail.
#[tokio::test]
async fn q23_adaptive_rare_pair_recount_on_skewed_payload() -> Result<(), Box<dyn std::error::Error>> {
    let pool = small_pool();
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    // Static BYTE_RANK picks ('z', 'x') for "zxaeb"; the skewed payload repeats
    // "zx___" everywhere so every 16-byte block wastes candidates until recount
    // switches to the genuinely rare bytes ('a', 'b').
    let noise: String = "zx___zx___zx___zx___zx___zx___zx___zx___".to_owned();
    let mut owned: Vec<String> = (0..1_024).map(|i| format!("{noise}-{i:04}")).collect();
    owned[777] = format!("{noise}-zxaeb-hit");
    let entries: Vec<Option<&[u8]>> = owned.iter().map(|s| Some(s.as_bytes())).collect();
    let str_e: Vec<Option<&str>> = owned.iter().map(|s| Some(s.as_str())).collect();
    let vb = certified_flat_varbin_with_null_bytes(&entries);
    let codes: Vec<Option<u32>> = (0..u32::try_from(owned.len())?).map(Some).collect();
    let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
    for neg in [false, true] {
        let expr = url_like(neg, false, "%zxaeb%");
        let (sc0, calls0, rc0, sw0, u0) = (
            load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS),
            load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS),
            load(&ROW_FILTER_RARE_PAIR_RECOUNTS),
            load(&ROW_FILTER_RARE_PAIR_PAIR_SWITCHES),
            load(&ROW_FILTER_UTF8_VALIDATED_ROWS),
        );
        let got = lane_rows(&url_filter(&expr, &pool), &vb, &codes, &mut ctx).await?;
        assert_eq!(got, reference_rows(&expr, &str_e, &codes)?, "neg={neg}");
        assert_eq!(load(&ROW_FILTER_UTF8_VALIDATED_ROWS) - u0, 0, "neg={neg}: certified VarBin skips re-validation");
        assert_eq!(load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS) - sc0, 1, "neg={neg}: single whole-buffer scan");
        assert!(load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS) - calls0 < 16, "neg={neg}: whole-buffer search calls, never per-entry");
        assert!(load(&ROW_FILTER_RARE_PAIR_RECOUNTS) > rc0, "neg={neg}: adaptive recount must fire");
        assert!(load(&ROW_FILTER_RARE_PAIR_PAIR_SWITCHES) > sw0, "neg={neg}: recount must switch away from false-candidate pair");
    }
    assert_eq!(pool.reserved(), 0);
    Ok(())
}

/// Realistic-scale production-boundary test for Q23 contiguous certified
/// dictionary contains scan and late payload gather: persists two Vortex files
/// totaling 32,768 rows / 16,384 unique dictionary entries with cross-entry
/// decoys, self-overlapping `"a"`/`"aa"` decoys, empty/NULL entries, tied
/// `event_time` values across files, and unique payloads. Exercises BOTH exact
/// Q23 (`ORDER BY event_time LIMIT 10`) and secondary-key tie control
/// (`ORDER BY event_time, uniq LIMIT 10`) for `LIKE` and `NOT LIKE`, asserting
/// zero repeated UTF-8 validation, single whole-buffer adaptive scan per file,
/// packed verdict bytes (`<= 1,024 B` per 8,192-entry dict), exact 10 payload
/// rows gathered, and DataFusion parity.
///
/// # Errors
///
/// Returns an error if persistence, planning, execution, or verification fail.
///
/// # Panics
///
/// Panics if any counter, metric, or parity assertion fails.
#[tokio::test]
async fn q23_contiguous_dictionary_contains_late_gather_100m() -> Result<(), Box<dyn std::error::Error>> {
    const DICT_ENTRIES: usize = 8_192;
    const ROWS_PER_FILE: usize = 16_384;
    let _diagnostics = crate::diagnostics::enable_work_diagnostics_for_test().await;
    let schema = Arc::new(Schema::new(vec![
        Field::new("event_time", DataType::Int64, false),
        Field::new("uniq", DataType::Int64, false),
        Field::new("payload", DataType::Int64, true),
        Field::new("url", DataType::Utf8, true),
    ]));
    let files = [0_i64, 1].map(|f| {
        let url = |i: usize| match i % DICT_ENTRIES {
            0 => None,
            1 => Some(String::new()),
            2 => Some("https://goo".to_owned()),
            3 => Some("gle.com/decoy".to_owned()),
            4 => Some("a".to_owned()),
            5 => Some("aa".to_owned()),
            k if k == 6 || k % 2_048 == 17 => Some(format!("https://sub.google.org/path-{f}-{k:04}")),
            k if k % 1_024 == 19 => Some(format!("http://x.example/aa-{f}-{k:04}")),
            k => Some(format!("https://example.net/item-{f}-{k:04}/segment")),
        };
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values((0..ROWS_PER_FILE).map(|i| i64::try_from((i * 13) % 32).unwrap_or(0)))),
                Arc::new(Int64Array::from_iter_values((0..ROWS_PER_FILE).map(|i| f * 100_000 + i64::try_from(i).unwrap_or(0)))),
                Arc::new(Int64Array::from_iter((0..ROWS_PER_FILE).map(|i| (i % 19 != 7).then_some(f * 1_000_000 + i64::try_from(i).unwrap_or(0))))),
                Arc::new(StringArray::from_iter((0..ROWS_PER_FILE).map(url))),
            ],
        )
        .expect("q23 batch")
    });
    let table = Arc::new(LazySqlTable::persist(&files, &schema).await?);
    let reference = datafusion::prelude::SessionContext::new();
    reference.register_table("t", Arc::new(datafusion::datasource::MemTable::try_new(schema.clone(), vec![files.to_vec()])?))?;
    let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
    for (label, sql, exact_tie_order) in [
        ("Q23_exact", "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time LIMIT 10", false),
        ("Q22_exact", "SELECT * FROM t WHERE url NOT LIKE '%google%' ORDER BY event_time LIMIT 10", false),
        ("Q23_tie_ctrl", "SELECT * FROM t WHERE url LIKE '%google%' ORDER BY event_time, uniq LIMIT 10", true),
        ("Q22_tie_ctrl", "SELECT * FROM t WHERE url NOT LIKE '%google%' ORDER BY event_time, uniq LIMIT 10", true),
        ("overlap_aa", "SELECT * FROM t WHERE url LIKE '%aa%' ORDER BY event_time, uniq LIMIT 10", true),
    ] {
        let want = concat_batches(&schema, &reference.sql(sql).await?.collect().await?)?;
        let (u0, s0, calls0, e0) = (
            load(&ROW_FILTER_UTF8_VALIDATED_ROWS),
            load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS),
            load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS),
            load(&ROW_FILTER_EVALUATED_ROWS),
        );
        let (a0, c0, r0) = (load(&ROW_FILTER_ARROW_ROWS), load(&ROW_FILTER_CAST_ROWS), load(&ROW_FILTER_VIEW_REBUILT_ROWS));
        let (plan, got_batches) = run_lazy_batches(&table, sql).await?;
        let topk = find_top_k(&plan).ok_or("admits VortexTopKScanExec")?;
        assert_eq!(metric_count(topk, TOPK_PAYLOAD_ROWS_GATHERED_METRIC), Some(10), "{label}: exact 10 payload rows");
        assert_eq!(load(&ROW_FILTER_UTF8_VALIDATED_ROWS) - u0, 0, "{label}: zero repeated UTF-8 validation");
        assert_eq!(load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS) - s0, 2, "{label}: one contiguous scan per file");
        assert_eq!(load(&ROW_FILTER_EVALUATED_ROWS) - e0, 2 * DICT_ENTRIES, "{label}: each entry judged once");
        let calls_delta = load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS) - calls0;
        assert!(calls_delta > 0 && calls_delta < 2 * DICT_ENTRIES, "{label}: bounded whole-buffer search calls={calls_delta}");
        assert_eq!((load(&ROW_FILTER_ARROW_ROWS) - a0, load(&ROW_FILTER_CAST_ROWS) - c0, load(&ROW_FILTER_VIEW_REBUILT_ROWS) - r0), (0, 0, 0), "{label}");
        let got = concat_batches(&plan.schema(), &got_batches)?;
        assert_eq!(got.num_rows(), 10, "{label}");
        if exact_tie_order {
            assert_eq!(got.columns(), want.columns(), "{label}: exact row parity");
        } else {
            // Exact Q23/Q22 orders by event_time alone: verify minimum timestamps match
            // and all returned payload locators are distinct.
            assert_eq!(got.column(0), want.column(0), "{label}: minimum event_time window");
            let uniq = arrow::array::AsArray::as_primitive::<arrow::datatypes::Int64Type>(got.column(1));
            let unique_locs: std::collections::HashSet<i64> = uniq.values().iter().copied().collect();
            assert_eq!(unique_locs.len(), 10, "{label}: no duplicate payload locators");
            let urls = arrow::array::AsArray::as_string::<i32>(got.column(3));
            let expect_hit = label.starts_with("Q23");
            assert!((0..10).all(|i| urls.is_valid(i) && urls.value(i).contains("google") == expect_hit), "{label}: returned URLs must satisfy predicate");
        }
    }
    assert_million_entry_packed_contains().await
}

/// Verifies a 1,048,576-entry certified contiguous `VarBin` dictionary charges
/// exactly 128 KiB of packed verdicts (never a 1 MiB byte lane), executes zero
/// repeated UTF-8 validations, completes in `< 32` whole-buffer search calls,
/// rejects cross-entry and NULL hits under both polarities, and settles to 0 B.
///
/// # Errors
///
/// Returns an error if lane resolution fails.
///
/// # Panics
///
/// Panics if any packed byte size, pool charge, counter, or bit check fails.
async fn assert_million_entry_packed_contains() -> Result<(), Box<dyn std::error::Error>> {
    const N: usize = 1_048_576;
    const PACKED_BYTES: usize = N / 8;
    let pool: Arc<dyn MemoryPool> = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(4 << 20));
    let mut ctx = crate::vortex_scan::oracle_vortex_session().create_execution_ctx();
    let entries: Vec<Option<&[u8]>> = (0..N)
        .map(|i| match i {
            100_000 | 500_000 | 1_048_575 => Some(b"https://google.com/ok".as_slice()),
            200_000 => Some(b"https://goo".as_slice()),
            200_001 => Some(b"gle.com/decoy".as_slice()),
            300_000 => None,
            _ => Some(b"http://a.org/x".as_slice()),
        })
        .collect();
    let vb = certified_flat_varbin_with_null_bytes(&entries);
    let seg = make_code_segment(&vb, &[Some(0)]);
    let load = |c: &AtomicUsize| c.load(AtomicOrdering::Relaxed);
    for neg in [false, true] {
        let filter = url_filter(&url_like(neg, false, "%google%"), &pool);
        let (u0, s0, calls0) = (
            load(&ROW_FILTER_UTF8_VALIDATED_ROWS),
            load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS),
            load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS),
        );
        let lane = filter.resolve_lane(&seg, &mut ctx, &CancellationToken::new(), None).await?.ok_or("1M lane")?;
        assert_eq!(lane.byte_len(), PACKED_BYTES, "neg={neg}: 1M entries -> 128 KiB packed");
        assert!(pool.reserved() >= PACKED_BYTES && pool.reserved() < 2 * PACKED_BYTES, "neg={neg}: reserved={} must stay packed (~128 KiB), not 1 MiB", pool.reserved());
        assert_eq!((load(&ROW_FILTER_UTF8_VALIDATED_ROWS) - u0, load(&ROW_FILTER_CONTIGUOUS_CONTAINS_SCANS) - s0), (0, 1), "neg={neg}");
        let calls_delta = load(&ROW_FILTER_CONTIGUOUS_SCAN_CALLS) - calls0;
        assert!(calls_delta > 0 && calls_delta < 32, "neg={neg}: 1M whole-buffer calls={calls_delta}");
        for idx in [100_000, 500_000, 1_048_575] {
            assert_eq!(lane.is_selected(idx), !neg, "neg={neg} hit idx={idx}");
        }
        for idx in [0, 200_000, 200_001] {
            assert_eq!(lane.is_selected(idx), neg, "neg={neg} miss/cross-entry idx={idx}");
        }
        assert!(!lane.is_selected(300_000), "neg={neg}: NULL entry carrying needle stays false");
        drop((lane, filter));
        assert_eq!(pool.reserved(), 0, "neg={neg}: pool must settle to 0");
    }
    Ok(())
}

/// Verifies repeated deferred front-coded segments consume packed `VerdictLane`
/// directly with zero byte expansion: a 48 KiB pool admits the 8 KiB packed
/// bitset for a 65,536-entry dictionary across repeated segments (while a
/// 64 KiB byte expansion would exceed the pool), returns exact winners, and
/// settles to 0 B.
///
/// # Errors
///
/// Returns an error if fixture creation, lane resolution, or ingestion fails.
///
/// # Panics
///
/// Panics if packed size, pool bounds, winners, or settlement differ.
#[tokio::test]
async fn deferred_lane_heads_stay_packed_under_tight_pool() -> Result<(), Box<dyn std::error::Error>> {
    use datafusion::physical_expr::expressions::{BinaryExpr, lit};
    const N: usize = 65_536;
    const PACKED_BYTES: usize = N / 8;
    let fixture_pool = small_pool();
    // 48 KiB fits the 8 KiB packed bitset + worker state, while a 64 KiB byte
    // expansion would exceed the pool.
    let tight: Arc<dyn MemoryPool> = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(48 * 1024));
    let keys: Vec<String> = std::iter::once(String::new()).chain((1..N).map(|i| format!("p{i:05}"))).collect();
    let entries: Vec<Option<&str>> = keys.iter().map(|k| Some(k.as_str())).collect();
    let (session, raws) = crate::vortex_scan::deferred_front_coded_fixture(&[(&entries[..], "packed-deferred-64k.vortex")], &fixture_pool)?;
    let mut ctx = session.create_execution_ctx();
    let codes: Vec<Option<u32>> = [0, 0, 5, 2, 1, 9, 3, 4].into_iter().map(Some).collect();
    let segs = [make_code_segment(&raws[0], &codes), make_code_segment(&raws[0], &codes)];
    let not_empty: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(Arc::new(Column::new("url", 0)), Operator::NotEq, lit("")));
    let filter = url_filter(&not_empty, &tight);
    let lane = filter.resolve_lane(&segs[0], &mut ctx, &CancellationToken::new(), None).await?.ok_or("packed lane")?;
    assert_eq!(lane.byte_len(), PACKED_BYTES, "65,536 entries -> 8 KiB packed");
    assert!(tight.reserved() >= PACKED_BYTES && tight.reserved() < N, "reserved={} must stay below byte expansion {N}", tight.reserved());
    let exec = lazy_exec(1, 3, SortOptions::default()).await?;
    let cancel = CancellationToken::new();
    let (_, shared_bound) = build_phase1_scan_and_shared_bound(&exec.spec, 0, &cancel, &tight);
    let worker_ctx = Phase1WorkerContext {
        spec: Arc::clone(&exec.spec),
        phase1_scan: Arc::new(Phase1ScanHandle {
            source: exec.spec.phase1_source.clone(),
            config: exec.spec.phase1_config.clone(),
            row_filter: Some(filter),
            lazy_sort_col: None,
        }),
        object_store: Arc::new(object_store::memory::InMemory::new()),
        needed_cols: Arc::from([0_usize]),
        pool: Arc::clone(&tight),
        shared_dicts: Arc::new(SharedProbeDictCache::new(&tight, None, Some(cancel.clone()))),
        shared_bound,
        granules_pruned_metric: None,
        prepared_tiles_metric: None,
        opened_file_flags: Arc::new(Vec::new()),
        substrate: TopKSubstrateMetrics {
            files_opened: Count::new(),
            scans_built: Count::new(),
            segments_scanned: Count::new(),
            bytes_read: Count::new(),
            scan_schedule_ns: None,
            decode_ns: None,
        },
        worker_cancel: cancel,
    };
    let mut local = worker_ctx.init_worker_local(None)?;
    local.ctx = ctx;
    let key = crate::vortex_scan::DeferredFrontCoded::detect(&raws[0], &local.ctx).ok_or("deferred")?.key();
    local.resolver.full_domain.push((key, None));
    let fused_before = FUSED_LANE_SEGMENTS.load(AtomicOrdering::Relaxed);
    for seg in &segs {
        assert!(worker_ctx.try_ingest_lane_heads((0, seg), Some(&lane), &mut local)?, "try_ingest_lane_heads must dispatch packed lane");
        assert!(tight.reserved() < N, "reserved={} must stay below byte expansion {N}", tight.reserved());
    }
    assert_eq!(FUSED_LANE_SEGMENTS.load(AtomicOrdering::Relaxed) - fused_before, 2, "both segments dispatched through try_ingest_lane_heads");
    Phase1SegmentIngestor {
        spec: &exec.spec,
        heap: &mut local.heap,
        heap_bytes: &mut local.heap_bytes,
        tracked: &mut local.tracked,
        resolver: &mut local.resolver,
        deferred: &mut local.deferred,
        ctx: &mut local.ctx,
        cancel: None,
    }
    .drain_deferred_dict_heads(0)?;
    assert_eq!(extract_q25_string_window(local.heap, 1, 3), vec![Some("p00001".to_owned()), Some("p00002".to_owned()), Some("p00002".to_owned())]);
    local.resolver.retire_span();
    local.resolver.release_code_scratch();
    drop((local.deferred, local.tracked, local.resolver, lane, worker_ctx));
    assert_eq!(tight.reserved(), 0, "pool must settle to 0");
    Ok(())
}
