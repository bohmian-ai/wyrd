/// Returns the first [`FusedDictGroupExec`] found in `plan`.
fn find_offset_test_dict_exec(plan: &Arc<dyn ExecutionPlan>) -> Option<Arc<FusedDictGroupExec>> {
    if let Some(exec) = plan.downcast_ref::<FusedDictGroupExec>() {
        return Some(Arc::new(
            FusedDictGroupExec::from_spec((**exec.spec()).clone())
                .with_top_k(exec.top_k())
                .with_top_k_offset(exec.top_k_offset())
                .with_having_count_floor(exec.having_count_floor()),
        ));
    }
    for child in plan.children() {
        if let Some(found) = find_offset_test_dict_exec(child) {
            return Some(found);
        }
    }
    None
}

/// Returns `(found_exec, rewritten_plan)` after attaching `hooks` to every
/// [`FusedDictGroupExec`] inside `plan`, preserving all planner-rewritten fields.
///
/// # Panics
///
/// Panics if replacing a rewritten node's children fails.
fn attach_offset_test_hooks(
    plan: &Arc<dyn ExecutionPlan>,
    hooks: &DictExecTestHooks,
) -> (Option<Arc<FusedDictGroupExec>>, Arc<dyn ExecutionPlan>) {
    if let Some(exec) = plan.downcast_ref::<FusedDictGroupExec>() {
        let hooked = Arc::new(
            FusedDictGroupExec::from_spec((**exec.spec()).clone())
                .with_top_k(exec.top_k())
                .with_top_k_offset(exec.top_k_offset())
                .with_having_count_floor(exec.having_count_floor())
                .with_test_hooks(hooks.clone()),
        );
        return (Some(Arc::clone(&hooked)), hooked);
    }
    let children = plan.children();
    if children.is_empty() {
        return (None, Arc::clone(plan));
    }
    let mut found = None;
    let mut new_children = Vec::with_capacity(children.len());
    for child in children {
        let (child_found, rewritten_child) = attach_offset_test_hooks(child, hooks);
        if found.is_none() {
            found = child_found;
        }
        new_children.push(rewritten_child);
    }
    let rebuilt = plan
        .clone()
        .replace_children(
            new_children,
            datafusion::physical_plan::execution_plan::ReplaceChildrenOptions::new(
                datafusion::physical_plan::execution_plan::ChildrenPropertiesMode::Recompute,
            ),
        )
        .expect("replace children for test hooks");
    (found, rebuilt)
}

/// Finds the first [`GlobalLimitExec`] in `plan`.
fn find_offset_test_global_limit(plan: &Arc<dyn ExecutionPlan>) -> Option<(usize, Option<usize>)> {
    if let Some(glim) = plan.downcast_ref::<GlobalLimitExec>() {
        return Some((glim.skip(), glim.fetch()));
    }
    for child in plan.children() {
        if let Some(found) = find_offset_test_global_limit(child) {
            return Some(found);
        }
    }
    None
}

/// Finds the first [`SortExec`] fetch bound in `plan`.
fn find_offset_test_sort_fetch(plan: &Arc<dyn ExecutionPlan>) -> Option<usize> {
    use datafusion::physical_plan::sorts::sort::SortExec;
    if let Some(sort) = plan.downcast_ref::<SortExec>() {
        return sort.fetch();
    }
    for child in plan.children() {
        if let Some(found) = find_offset_test_sort_fetch(child) {
            return Some(found);
        }
    }
    None
}

/// Writes `all_rows` via the shared [`write_survivor_vortex_files`] helper and
/// returns `(rel_path, byte_len)` pairs readable from `dir_path`.
///
/// # Panics
///
/// Panics if writing fixture files fails or a file size overflows `usize`.
async fn upload_offset_test_files(
    dir_path: &std::path::Path,
    schema: &SchemaRef,
    all_rows: Vec<Option<String>>,
) -> Vec<(String, usize)> {
    write_survivor_vortex_files(dir_path, schema, all_rows)
        .await
        .into_iter()
        .flat_map(FileGroup::into_inner)
        .map(|pf| {
            (
                pf.object_meta.location.to_string(),
                usize::try_from(pf.object_meta.size).expect("file size fits usize"),
            )
        })
        .collect()
}

/// Builds a two-column schema `(url, url2)` for multi-key refusal testing.
fn upload_two_col_offset_test_schema() -> SchemaRef {
    let f1 = Field::new("url", DataType::Utf8, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "20".to_owned(),
    )]));
    let f2 = Field::new("url2", DataType::Utf8, true).with_metadata(HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        "21".to_owned(),
    )]));
    Arc::new(Schema::new(vec![f1, f2]))
}

/// Compiles `sql` over `files` using DataFusion, returning both the unfused
/// reference plan and the `fuse_vortex_plans`-rewritten plan.
///
/// # Panics
///
/// Panics if table registration or SQL planning fails.
async fn plan_offset_sql(
    warehouse: &Arc<BifrostIcebergStorage>,
    schema: &SchemaRef,
    files: &[(String, usize)],
    sql: &str,
    target_partitions: usize,
) -> (Arc<dyn ExecutionPlan>, Arc<dyn ExecutionPlan>) {
    let tenant = *crate::test_fixtures::FIXTURE_TENANT;
    let cfg = SessionConfig::new().with_target_partitions(target_partitions);
    let ctx = datafusion::prelude::SessionContext::new_with_config(cfg);
    let table = Arc::new(crate::test_fixtures::HotVortexFilesTable::new(
        Arc::clone(schema),
        Arc::clone(warehouse),
        tenant,
        files.to_vec(),
    ));
    ctx.register_table("t", table).expect("register table");
    let baseline = ctx
        .sql(sql)
        .await
        .expect("sql df")
        .create_physical_plan()
        .await
        .expect("physical plan");
    let fused = crate::fused::planner::fuse_vortex_plans(Arc::clone(&baseline));
    (baseline, fused)
}

/// Executes `plan` with a fresh attempt token and memory pool, returning the
/// emitted batches.
///
/// # Panics
///
/// Panics if runtime construction or plan execution fails.
async fn collect_offset_plan(
    plan: Arc<dyn ExecutionPlan>,
    pool: Arc<dyn MemoryPool>,
    target_partitions: usize,
) -> Vec<RecordBatch> {
    let grant = crate::attempt::ExecutionAttempt::new(CancellationToken::new());
    crate::vortex_scan::bind_plan_attempt_context(
        plan.as_ref(),
        Some(grant.cancellation().clone()),
        Some(Arc::clone(&pool)),
    );
    let cfg = SessionConfig::new().with_target_partitions(target_partitions);
    let task_ctx = crate::attempt::bind_test_attempt(cfg, pool, grant);
    collect(plan, task_ctx).await.expect("collect plan")
}

/// Verifies Q38 single-key count-DESC deep-offset rendering through the real
/// SQL/DataFusion physical plan (`fuse_vortex_plans` + `FusedDictGroupExec` +
/// `FrontLight`).
///
/// Proves:
/// - `skip + fetch` (`1010`) candidates are retained through full aggregation
///   and cutoff tie resolution across 64 radix partitions
/// - outer `GlobalLimitExec` is rewritten to `skip == 0, fetch == Some(10)`
///   and outer `SortExec` fetch is rewritten to `Some(10)`
/// - rendered dictionary entries equal `10` (not `1010`) and `output_rows == 10`
/// - exact count-slice parity and ground-truth key->count accuracy against
///   unfused reference execution
/// - clean `pool.reserved() == 0` settlement
///
/// # Panics
///
/// Panics if planning, execution, parity, work-budget, or reservation checks fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q38_count_offset_render_visible_winners_100m() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let (all_rows, expected_counts) = build_survivor_dataset();
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));
    let files = upload_offset_test_files(dir.path(), &schema, all_rows).await;

    let sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC LIMIT 10 OFFSET 1000";
    let (baseline, fused) = plan_offset_sql(&warehouse, &schema, &files, sql, 4).await;

    assert_eq!(
        find_offset_test_global_limit(&fused),
        Some((0, Some(10))),
        "outer GlobalLimitExec must have skip rewritten to 0 so offset is consumed once"
    );
    assert_eq!(
        find_offset_test_sort_fetch(&fused),
        Some(10),
        "outer SortExec fetch must shrink from 1010 to 10"
    );

    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let (hooked_exec, hooked_plan) = attach_offset_test_hooks(&fused, &hooks);
    let hooked_exec = hooked_exec.expect("fused Q38 plan must contain FusedDictGroupExec");
    assert_eq!(
        hooked_exec.top_k(),
        Some(DictTopKSpec {
            limit: 1010,
            count_agg_idx: 0,
            key_tie_break: None,
        })
    );
    assert_eq!(hooked_exec.top_k_offset(), 1000);

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let ref_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let actual_batches = collect_offset_plan(hooked_plan, Arc::clone(&pool), 4).await;
    let ref_batches = collect_offset_plan(baseline, ref_pool, 4).await;

    let actual_rows = extract_survivor_rows(&actual_batches);
    let ref_rows = extract_survivor_rows(&ref_batches);
    assert_eq!(actual_rows.len(), 10, "OFFSET 1000 LIMIT 10 must emit 10 rows");
    assert_eq!(ref_rows.len(), 10);

    let actual_counts: Vec<i64> = actual_rows.iter().map(|(_, c)| *c).collect();
    let ref_counts: Vec<i64> = ref_rows.iter().map(|(_, c)| *c).collect();
    assert_eq!(
        actual_counts, ref_counts,
        "count sequence for OFFSET 1000 LIMIT 10 must match reference SQL exactly"
    );
    for (k, c) in &actual_rows {
        assert_eq!(
            expected_counts.get(k).copied(),
            Some(*c),
            "returned key {k:?} must have exact ground-truth count"
        );
    }

    assert_eq!(
        metrics.payload_resolutions.load(Ordering::Relaxed),
        10,
        "only the 10 surviving visible winners may resolve payloads (not 1,010)"
    );
    assert_eq!(
        metrics.output_payload_renderings.load(Ordering::Relaxed),
        10,
        "only the 10 surviving visible winners may be rendered (not 1,010)"
    );
    assert_eq!(
        metrics.tie_comparison_decodes.load(Ordering::Relaxed),
        0,
        "count-only DESC Top-K without secondary key must perform zero tie decodes"
    );
    assert_eq!(
        metrics.eliminated_output_renderings.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        hooked_exec.metrics().and_then(|m| m.output_rows()),
        Some(10),
        "FusedDictGroupExec must emit only 10 visible rows into Arrow"
    );
    assert!(metrics.radix_partitions.load(Ordering::Relaxed) >= 64);

    drop(actual_batches);
    assert_eq!(pool.reserved(), 0, "memory pool must settle to zero");
}

/// Verifies cutoff-tie preservation across both `skip = 1000` and
/// `limit = 1010` when all rows spanning `[995..1025]` share the exact cutoff
/// count, killing mutations that discard cutoff ties (`>= cutoff` -> `> cutoff`).
///
/// # Panics
///
/// Panics if row count, counts, ground-truth lookup, or render budget fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn q38_count_offset_preserves_cutoff_ties_and_render_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let mut all_rows: Vec<Option<String>> = Vec::new();
    let mut expected_counts: BTreeMap<Option<String>, i64> = BTreeMap::new();
    let mut push = |k: String, cnt: usize| {
        expected_counts.insert(Some(k.clone()), i64::try_from(cnt).expect("i64"));
        for _ in 0..cnt {
            all_rows.push(Some(k.clone()));
        }
    };
    for i in 0..995_usize {
        push(format!("https://wyrd.internal/high/{i:04}"), 100);
    }
    for i in 0..30_usize {
        push(format!("https://wyrd.internal/cutoff/{i:02}"), 50);
    }
    for i in 0..500_usize {
        push(format!("https://wyrd.internal/low/{i:04}"), 1);
    }

    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));
    let files = upload_offset_test_files(dir.path(), &schema, all_rows).await;

    let sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC LIMIT 10 OFFSET 1000";
    let (_, fused) = plan_offset_sql(&warehouse, &schema, &files, sql, 4).await;

    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let (hooked_exec, hooked_plan) = attach_offset_test_hooks(&fused, &hooks);
    let hooked_exec = hooked_exec.expect("FusedDictGroupExec");

    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let batches = collect_offset_plan(hooked_plan, Arc::clone(&pool), 4).await;
    let rows = extract_survivor_rows(&batches);
    assert_eq!(rows.len(), 10, "cutoff tie must still yield 10 rows");
    for (k, c) in &rows {
        assert_eq!(*c, 50, "all 10 rows in [1000..1010] must be cutoff-tied at 50");
        assert_eq!(expected_counts.get(k).copied(), Some(50));
    }
    assert_eq!(
        metrics.payload_resolutions.load(Ordering::Relaxed),
        10,
        "only 10 visible cutoff-tied rows may resolve payloads"
    );
    assert_eq!(
        metrics.output_payload_renderings.load(Ordering::Relaxed),
        10,
        "only 10 visible cutoff-tied rows may be rendered"
    );
    assert_eq!(hooked_exec.metrics().and_then(|m| m.output_rows()), Some(10));
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Verifies projection preservation, `rebind_vortex_source` / `with_new_children`
/// / `reset_state` propagation, and `DisplayAs` formatting of `top_k_offset`.
///
/// # Panics
///
/// Panics if offset propagation or projected output parity fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q38_count_offset_preserves_projection_and_rebind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let (all_rows, expected_counts) = build_survivor_dataset();
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));
    let files = upload_offset_test_files(dir.path(), &schema, all_rows).await;

    let sql = "SELECT 1 AS tag, url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC LIMIT 10 OFFSET 1000";
    let (_, fused) = plan_offset_sql(&warehouse, &schema, &files, sql, 2).await;

    assert_eq!(find_offset_test_global_limit(&fused), Some((0, Some(10))));
    let exec = find_offset_test_dict_exec(&fused).expect("FusedDictGroupExec");
    assert_eq!(exec.top_k_offset(), 1000);
    let rebound = exec.rebind_vortex_source(Arc::new(exec.vortex_source().clone()));
    assert_eq!(rebound.top_k_offset(), 1000);
    assert_eq!(rebound.top_k(), exec.top_k());
    let reset = Arc::clone(&rebound).reset_state().expect("reset_state");
    assert_eq!(
        reset
            .downcast_ref::<FusedDictGroupExec>()
            .expect("FusedDictGroupExec")
            .top_k_offset(),
        1000
    );
    let rebuilt = (Arc::clone(&rebound) as Arc<dyn ExecutionPlan>)
        .replace_children(
            vec![],
            datafusion::physical_plan::execution_plan::ReplaceChildrenOptions::new(
                datafusion::physical_plan::execution_plan::ChildrenPropertiesMode::Recompute,
            ),
        )
        .expect("replace_children");
    assert_eq!(
        rebuilt
            .downcast_ref::<FusedDictGroupExec>()
            .expect("FusedDictGroupExec")
            .top_k_offset(),
        1000
    );
    let display = datafusion::physical_plan::displayable(rebound.as_ref())
        .one_line()
        .to_string();
    assert!(
        display.contains("top_k_offset=1000"),
        "DisplayAs must expose top_k_offset=1000, got: {display}"
    );

    let hooks = DictExecTestHooks::default();
    let metrics = Arc::clone(&hooks.compact_render_metrics);
    let (_, hooked_plan) = attach_offset_test_hooks(&fused, &hooks);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let batches = collect_offset_plan(hooked_plan, Arc::clone(&pool), 2).await;
    let total_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(total_rows, 10);
    for b in &batches {
        assert_eq!(b.num_columns(), 3, "pure literal projection must be preserved");
        let tags = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("tag col");
        let urls = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("url col");
        let cnts = b
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt col");
        for i in 0..b.num_rows() {
            assert_eq!(tags.value(i), 1);
            let k = (!urls.is_null(i)).then(|| urls.value(i).to_owned());
            assert_eq!(expected_counts.get(&k).copied(), Some(cnts.value(i)));
        }
    }
    assert_eq!(metrics.payload_resolutions.load(Ordering::Relaxed), 10);
    assert_eq!(metrics.output_payload_renderings.load(Ordering::Relaxed), 10);
    drop(batches);
    assert_eq!(pool.reserved(), 0);
}

/// Uploads a minimal two-column `(url, url2)` Vortex file for multi-key
/// grouping refusal testing.
///
/// # Panics
///
/// Panics if batch construction, Vortex sealing, or upload fails.
async fn upload_two_col_offset_file(
    warehouse: &Arc<BifrostIcebergStorage>,
) -> (SchemaRef, Vec<(String, usize)>) {
    let two_schema = upload_two_col_offset_test_schema();
    let rb = RecordBatch::try_new(
        Arc::clone(&two_schema),
        vec![
            Arc::new(StringArray::from(vec![Some("a"), Some("b")])),
            Arc::new(StringArray::from(vec![Some("x"), Some("y")])),
        ],
    )
    .expect("two-col batch");
    let two_rel = "q38_two_col.vortex";
    let tenant = *crate::test_fixtures::FIXTURE_TENANT;
    let two_bytes = tokio::task::spawn_blocking(move || {
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            rb.schema_ref(),
            two_rel,
            crate::vortex::VortexWriterOptions::default(),
        )
        .expect("writer");
        writer.write(&rb).expect("write");
        writer.finish(tenant, None).expect("seal").2
    })
    .await
    .expect("join");
    let two_len = two_bytes.len();
    warehouse
        .storage()
        .objects()
        .put(&object_store::path::Path::from(two_rel), two_bytes.into())
        .await
        .expect("put two-col");
    (two_schema, vec![(two_rel.to_owned(), two_len)])
}

/// Verifies `OFFSET >= total_groups`, strict planner refusals (`HAVING`,
/// secondary sort key, multi-key grouping, `skip == 0`), and explicit internal
/// refusal when an invalid `top_k_offset > 0` contract bypasses the planner.
///
/// # Panics
///
/// Panics if any refusal or empty-result assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn q38_count_offset_edge_cases_and_refusals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let schema = survivor_input_schema();
    let (all_rows, _) = build_survivor_dataset();
    let storage = BifrostStorage::for_test(dir.path(), true);
    let warehouse = Arc::new(BifrostIcebergStorage::new(
        Arc::clone(&storage),
        &format!("file://{}", dir.path().display()),
    ));
    let files = upload_offset_test_files(dir.path(), &schema, all_rows).await;

    // OFFSET >= total_groups emits 0 rows and renders 0 payloads.
    let empty_sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC LIMIT 10 OFFSET 10000";
    let (_, empty_fused) = plan_offset_sql(&warehouse, &schema, &files, empty_sql, 2).await;
    let empty_hooks = DictExecTestHooks::default();
    let empty_metrics = Arc::clone(&empty_hooks.compact_render_metrics);
    let (empty_exec, empty_plan) = attach_offset_test_hooks(&empty_fused, &empty_hooks);
    let empty_exec = empty_exec.expect("FusedDictGroupExec");
    assert_eq!(empty_exec.top_k_offset(), 10000);
    let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
    let empty_batches = collect_offset_plan(empty_plan, Arc::clone(&pool), 2).await;
    let empty_rows: usize = empty_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(empty_rows, 0);
    assert_eq!(
        empty_metrics.payload_resolutions.load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        empty_metrics
            .output_payload_renderings
            .load(Ordering::Relaxed),
        0
    );

    // HAVING refusal: offset stays on outer GlobalLimitExec.
    let having_sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url HAVING COUNT(*) > 5 ORDER BY page_views DESC LIMIT 10 OFFSET 1000";
    let (_, having_fused) = plan_offset_sql(&warehouse, &schema, &files, having_sql, 2).await;
    assert_eq!(find_offset_test_global_limit(&having_fused), Some((1000, Some(10))));
    if let Some(exec) = find_offset_test_dict_exec(&having_fused) {
        assert_eq!(exec.top_k_offset(), 0, "HAVING must refuse offset pushdown");
    }

    // Secondary sort key refusal: offset stays on outer GlobalLimitExec.
    let sec_sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC, url ASC LIMIT 10 OFFSET 1000";
    let (_, sec_fused) = plan_offset_sql(&warehouse, &schema, &files, sec_sql, 2).await;
    assert_eq!(find_offset_test_global_limit(&sec_fused), Some((1000, Some(10))));
    let sec_exec = find_offset_test_dict_exec(&sec_fused).expect("FusedDictGroupExec");
    assert_eq!(sec_exec.top_k_offset(), 0, "secondary sort key must refuse offset pushdown");

    // skip == 0 refusal: offset pushdown stays inactive.
    let zero_sql = "SELECT url, COUNT(*) AS page_views FROM t GROUP BY url ORDER BY page_views DESC LIMIT 10 OFFSET 0";
    let (_, zero_fused) = plan_offset_sql(&warehouse, &schema, &files, zero_sql, 2).await;
    let zero_exec = find_offset_test_dict_exec(&zero_fused).expect("FusedDictGroupExec");
    assert_eq!(zero_exec.top_k_offset(), 0, "skip == 0 must not activate offset pushdown");

    // Multi-key grouping refusal.
    let (two_schema, two_files) = upload_two_col_offset_file(&warehouse).await;
    let multi_sql = "SELECT url, url2, COUNT(*) AS page_views FROM t GROUP BY url, url2 ORDER BY page_views DESC LIMIT 10 OFFSET 1";
    let (_, multi_fused) = plan_offset_sql(&warehouse, &two_schema, &two_files, multi_sql, 2).await;
    if let Some(glim) = find_offset_test_global_limit(&multi_fused) {
        assert_eq!(glim, (1, Some(10)));
    }
    assert!(
        find_offset_test_dict_exec(&multi_fused).is_none(),
        "multi-key grouping must not fuse into FusedDictGroupExec"
    );

    // Direct invalid contract bypass must return an explicit error, never ignore offset.
    let invalid_exec: Arc<dyn ExecutionPlan> = Arc::new(
        FusedDictGroupExec::from_spec((**empty_exec.spec()).clone())
            .with_top_k(Some(DictTopKSpec {
                limit: 20,
                count_agg_idx: 0,
                key_tie_break: Some((false, false)),
            }))
            .with_top_k_offset(10),
    );
    let err = collect(invalid_exec, make_survivor_task_ctx(dir.path(), pool))
        .await
        .expect_err("secondary sort key with top_k_offset > 0 must error explicitly");
    assert!(
        err.to_string().contains("top_k_offset > 0"),
        "unexpected error: {err}"
    );
}
