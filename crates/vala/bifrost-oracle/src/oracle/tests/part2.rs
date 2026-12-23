/// Builds an inner `CollectLeft` `HashJoinExec` over two identical
/// `row_count`-row in-memory sources on column `id`.
///
/// # Panics
///
/// Panics if the schema batch, memory sources, or `HashJoinExec` cannot be
/// constructed.
fn build_collect_left_hash_join_fixture(row_count: i64) -> Arc<dyn ExecutionPlan> {
    use arrow::array::Int64Array;
    use datafusion::common::JoinType;
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::physical_expr::expressions::Column as PhysColumn;
    use datafusion::physical_plan::joins::{HashJoinExec, PartitionMode};

    let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
        "id",
        arrow::datatypes::DataType::Int64,
        false,
    )]));
    let ids: Vec<i64> = (0..row_count).collect();
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
        .expect("batch");
    let left: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(
        MemorySourceConfig::try_new(&[vec![batch.clone()]], Arc::clone(&schema), None)
            .expect("left source"),
    );
    let right: Arc<dyn ExecutionPlan> = DataSourceExec::from_data_source(
        MemorySourceConfig::try_new(&[vec![batch]], Arc::clone(&schema), None)
            .expect("right source"),
    );
    let on: Vec<(
        Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    )> = vec![(
        Arc::new(PhysColumn::new("id", 0)),
        Arc::new(PhysColumn::new("id", 0)),
    )];
    Arc::new(
        HashJoinExec::try_new(
            left,
            right,
            on,
            None,
            &JoinType::Inner,
            None,
            PartitionMode::CollectLeft,
            datafusion::common::NullEquality::NullEqualsNothing,
            false,
        )
        .expect("hash join"),
    )
}

/// Builds a `TaskContext` backed by a [`datafusion::execution::memory_pool::GreedyMemoryPool`]
/// of `limit_bytes` and returns both the pool handle and task context.
///
/// # Panics
///
/// Panics if the `RuntimeEnv` cannot be built.
fn task_ctx_with_greedy_pool(
    limit_bytes: usize,
) -> (
    Arc<datafusion::execution::memory_pool::GreedyMemoryPool>,
    Arc<datafusion::execution::TaskContext>,
) {
    use datafusion::execution::TaskContext;
    use datafusion::execution::memory_pool::GreedyMemoryPool;
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;

    let pool = Arc::new(GreedyMemoryPool::new(limit_bytes));
    let runtime = Arc::new(
        RuntimeEnvBuilder::new()
            .with_memory_pool(
                Arc::clone(&pool) as Arc<dyn datafusion::execution::memory_pool::MemoryPool>
            )
            .build()
            .expect("runtime"),
    );
    let task_ctx = Arc::new(TaskContext::default().with_runtime(runtime));
    (pool, task_ctx)
}

/// Executing restored instances of a cached `HashJoinExec` (`CollectLeft`)
/// never executes or mutates the cached template itself, and both normal
/// completion and early cancellation return query memory-pool reservations
/// to baseline while the cache entry stays populated.
///
/// # Panics
///
/// Panics if the join returns unexpected rows, the cached template retains
/// execution metrics, or memory reservations leak after completion or
/// cancellation.
#[tokio::test]
async fn physical_plan_cache_never_executes_template_and_releases_join_reservations() {
    use datafusion::execution::memory_pool::MemoryPool as _;
    use futures_util::StreamExt as _;

    let oracle_resources = crate::resources::OracleResources::for_test();
    let planner = OraclePlanner::new(OracleConfig::default())
        .with_metadata_resources(oracle_resources.metadata());
    let objects = exec::tests::fixture_objects();
    let tenant = DataTenantId::new_v7();
    let table_uid = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());
    let join = build_collect_left_hash_join_fixture(1_024);

    let template = prepare_cached_physical_plan(&join, Vec::new(), 1, 0, false)
        .expect("hash join is cacheable");
    let initial_exec = restore_cached_physical_plan(&template, &objects, tenant)
        .expect("restore initial execution instance");
    let key = planner::PhysicalPlanCacheKey {
        tenant_id: tenant,
        sql: "SELECT l.id FROM bifrost.traces.spans l JOIN bifrost.traces.spans r ON l.id = r.id"
            .to_owned(),
        params: Vec::new(),
        snapshots: vec![(table_uid, 0, Some(1))],
        verification_scope: planner::VerificationRowScope::NotApplicable,
        service_population: planner::ServicePopulationScope::None,
        row_limit: None,
        partition_cap: 1,
    };
    planner.put_physical_plan(key.clone(), template);

    let (pool, task_ctx) = task_ctx_with_greedy_pool(64 * 1024 * 1024);

    // 1. Initial miss executes the restored copy (not the cached template) to completion.
    let mut stream = initial_exec
        .execute(0, Arc::clone(&task_ctx))
        .expect("execute restored join");
    let mut total_rows = 0_usize;
    while let Some(batch) = stream.next().await {
        total_rows += batch.expect("join batch").num_rows();
    }
    drop(stream);
    drop(initial_exec);
    assert_eq!(total_rows, 1_024, "join must emit all matching rows");
    assert_eq!(
        pool.reserved(),
        0,
        "query memory pool reservations must return to 0 after completion while cache stays populated"
    );

    // The cached template itself was never executed and holds zero output rows.
    let cached = planner
        .get_physical_plan(&key)
        .expect("template remains cached");
    assert_eq!(
        cached
            .template
            .plan
            .metrics()
            .and_then(|m| m.output_rows())
            .unwrap_or(0),
        0,
        "cached physical template must remain clean and unexecuted"
    );

    // 2. Subsequent hit cancelled mid-stream also returns memory reservations to 0.
    let hit_exec = restore_cached_physical_plan(&cached.template, &objects, tenant)
        .expect("restore hit execution instance");
    let mut hit_stream = hit_exec
        .execute(0, Arc::clone(&task_ctx))
        .expect("execute hit join");
    let first = hit_stream.next().await;
    assert!(first.is_some(), "hit stream yields at least one batch");
    drop(hit_stream);
    drop(hit_exec);
    assert_eq!(
        pool.reserved(),
        0,
        "query memory pool reservations must return to 0 after cancellation while cache stays populated"
    );
    assert!(
        planner.get_physical_plan(&key).is_some(),
        "cache entry remains populated after completion and cancellation"
    );
}

/// A narrow projection over large Vortex files preserves its exact
/// `cache_writes == true` admission decision across physical plan caching
/// and restoration, rather than falling back to summing total file sizes;
/// conversely, `cache_writes == false` is also preserved verbatim.
///
/// # Panics
///
/// Panics if the cached leaf or restored `VortexSource` alters the
/// original `cache_writes` decision.
#[test]
fn physical_plan_cache_preserves_narrow_projection_cache_writes_on_hit() {
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::physical_plan::{FileScanConfig, FileScanConfigBuilder};
    use datafusion::datasource::physical_plan::FileSource as _;
    use datafusion::datasource::source::DataSourceExec;
    use datafusion::execution::object_store::ObjectStoreUrl;

    let objects = exec::tests::fixture_objects();
    let tenant = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
        "id",
        arrow::datatypes::DataType::Int64,
        false,
    )]));

    let build_vortex_exec = |cache_writes: bool, file_size: u64| -> Arc<dyn ExecutionPlan> {
        let source = vortex_scan::vortex_source_with_options(
            &exec::HotObjects::Warehouse(Arc::clone(&objects)),
            tenant,
            &schema,
            cache_writes,
            Some(1),
        );
        exec::record_pre_pruned_metrics(source.as_ref(), 2, 1, 36_808);
        let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
            .with_file(PartitionedFile::new("warehouse/huge.vortex", file_size))
            .build();
        DataSourceExec::from_data_source(config)
    };

    // 1. Narrow projection over a 10 GiB file with cache_writes == true.
    let huge_file_bytes = 10_u64 * 1024 * 1024 * 1024;
    let narrow_exec = build_vortex_exec(true, huge_file_bytes);
    let template = prepare_cached_physical_plan(&narrow_exec, Vec::new(), 1, 0, false)
        .expect("vortex scan is cacheable");
    assert_eq!(template.vortex_leaves.len(), 1);
    assert!(
        template.vortex_leaves[0].cache_writes,
        "narrow projection must preserve cache_writes == true despite huge total file size"
    );
    assert_eq!(
        template.vortex_leaves[0].pruned_page_index_rows, 36_808,
        "cached vortex leaf must preserve pre-pruned page_index_rows_pruned"
    );
    let restored =
        restore_cached_physical_plan(&template, &objects, tenant).expect("restore vortex scan");
    let restored_exec = (restored.as_ref() as &dyn std::any::Any)
        .downcast_ref::<DataSourceExec>()
        .expect("DataSourceExec");
    let restored_config = (restored_exec.data_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<FileScanConfig>()
        .expect("FileScanConfig");
    let restored_vortex = (restored_config.file_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<vortex_datafusion::VortexSource>()
        .expect("VortexSource");
    assert_eq!(
        extract_pre_pruned_metrics(restored_vortex.metrics()),
        (2, 1, 36_808),
        "restored VortexSource must preserve stats, bloom, and page_index_rows_pruned counts"
    );
    assert_eq!(
        vortex_scan::source_cache_writes(restored_vortex),
        Some(true),
        "restored VortexSource must preserve cache_writes == true"
    );

    // 2. Wide scan over a small file with cache_writes == false also preserves false.
    let wide_exec = build_vortex_exec(false, 4096);
    let template_false = prepare_cached_physical_plan(&wide_exec, Vec::new(), 1, 0, false)
        .expect("vortex scan is cacheable");
    assert_eq!(template_false.vortex_leaves.len(), 1);
    assert!(
        !template_false.vortex_leaves[0].cache_writes,
        "cache_writes == false must be preserved verbatim"
    );
    let restored_false = restore_cached_physical_plan(&template_false, &objects, tenant)
        .expect("restore vortex scan");
    let restored_exec = (restored_false.as_ref() as &dyn std::any::Any)
        .downcast_ref::<DataSourceExec>()
        .expect("DataSourceExec");
    let restored_config = (restored_exec.data_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<FileScanConfig>()
        .expect("FileScanConfig");
    let restored_vortex = (restored_config.file_source().as_ref() as &dyn std::any::Any)
        .downcast_ref::<vortex_datafusion::VortexSource>()
        .expect("VortexSource");
    assert_eq!(
        vortex_scan::source_cache_writes(restored_vortex),
        Some(false),
        "restored VortexSource must preserve cache_writes == false"
    );
}

/// Bound values replace `$n` placeholders as literals, so SQL text inside a
/// value stays data, and a placeholder without a value is refused at
/// planning with the repairable invalid-query code.
///
/// # Panics
///
/// Panics when a bound query fails to plan, the bound text is not a plan
/// literal, or an unbound placeholder plans.
#[tokio::test]
async fn bound_values_replace_placeholders_as_data() {
    let context = payload_context(&[Permission::bifrost_query_read()]);
    let session = payload_session();
    let sql = "SELECT call_id FROM bifrost.gateway.calls WHERE call_id = $1";
    let hostile = "x'; DROP TABLE t; --";
    let plan = match Oracle::plan_logical(
        &session,
        &context,
        &statement(sql),
        &[QueryParam::String(hostile.to_owned())],
        None,
    )
    .await
    {
        Ok(plan) => plan,
        Err(error) => panic!("bound query was refused: {error}"),
    };
    let shown = plan.display_indent().to_string();
    assert!(
        shown.contains(hostile),
        "bound text is not a literal: {shown}"
    );
    assert!(matches!(
        Oracle::plan_logical(&session, &context, &statement(sql), &[], None).await,
        Err(OracleExecutionError::Public(
            BifrostError::QueryInvalidSql { .. }
        ))
    ));
}

/// Proves metadata reads need only scoped query authority while any SQL or
/// typed plan reaching gateway payload columns also needs payload-read
/// authority, and other tables' sensitive columns stay ungated.
///
/// # Panics
///
/// Panics when a metadata read is refused, a payload read plans without
/// payload authority, or payload authority fails to admit it.
#[tokio::test]
async fn gateway_payload_columns_require_payload_read_authority() {
    let metadata = payload_context(&[Permission::bifrost_query_read()]);
    let payload = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::gateway_payload_read(),
    ]);
    let session = payload_session();
    for sql in [
        "SELECT call_id, outcome FROM bifrost.gateway.calls",
        "SELECT count(*) FROM bifrost.gateway.calls",
        "SELECT * FROM bifrost.logs.records",
    ] {
        if let Err(error) =
            Oracle::plan_logical(&session, &metadata, &statement(sql), &[], None).await
        {
            panic!("metadata read {sql} was refused: {error}");
        }
    }
    for sql in [
        "SELECT request_payload FROM bifrost.gateway.calls",
        "SELECT * FROM bifrost.gateway.calls",
        "SELECT call_id FROM bifrost.gateway.calls WHERE response_payload IS NOT NULL",
        "SELECT count(*) FROM bifrost.logs.records WHERE EXISTS \
         (SELECT 1 FROM bifrost.gateway.calls WHERE request_payload IS NOT NULL)",
    ] {
        assert!(
            matches!(
                Oracle::plan_logical(&session, &metadata, &statement(sql), &[], None).await,
                Err(OracleExecutionError::Public(BifrostError::QueryForbidden))
            ),
            "{sql} reached payload without authority"
        );
        if let Err(error) =
            Oracle::plan_logical(&session, &payload, &statement(sql), &[], None).await
        {
            panic!("payload authority was refused for {sql}: {error}");
        }
    }

    let typed = |sql: &'static str| {
        let session = &session;
        async move {
            let plan = session
                .sql(sql)
                .await
                .expect("typed plan lowers")
                .into_unoptimized_plan();
            SessionContext::new()
                .state()
                .optimize(&plan)
                .expect("typed plan optimizes")
        }
    };
    authorize_payload_columns(
        &metadata,
        &typed("SELECT call_id FROM bifrost.gateway.calls").await,
    )
    .expect("typed metadata projection is admitted");
    assert!(matches!(
        authorize_payload_columns(
            &metadata,
            &typed("SELECT response_payload FROM bifrost.gateway.calls").await
        ),
        Err(BifrostError::QueryForbidden)
    ));
}

/// Proves execution read at any scope admits the managed verification
/// tables and no other table, while a table grant still admits only its
/// own table.
///
/// # Panics
///
/// Panics when a table is admitted or refused against these grants.
#[test]
fn execution_read_admits_only_managed_verification_tables() {
    use crate::namespaces::BifrostNamespace;
    use wyrd_runtime::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    let tenant = DataTenantId::new_v7();
    let resolved = |namespace, name: &str| {
        let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, name)))
            .expect("tenant table binding");
        vec![(binding, TableUid::from_bytes([7; 16]))]
    };
    let context = |permissions: &[Permission]| {
        let mut context = payload_context(permissions);
        context.principal.tenant_id = tenant;
        context.data_tenant_id = tenant;
        context
    };
    let family = context(
        &[Permission::executions_read_any().at(PermissionScope::Card(
            CardPermissionScope::family(
                CardKind::Repository,
                CardName::new("payments").expect("name"),
            ),
        ))],
    );
    let results = resolved(BifrostNamespace::Verification, "results");
    let logs = resolved(BifrostNamespace::Logs, "records");
    authorize_resolved_tables(&family, &results)
        .expect("execution read admits the verification table");
    authorize_resolved_tables(
        &family,
        &resolved(BifrostNamespace::Github, "pull_request_reviews"),
    )
    .expect("execution read admits the PR review generations");
    for denied in [logs.clone(), resolved(BifrostNamespace::Github, "other")] {
        assert!(matches!(
            authorize_resolved_tables(&family, &denied),
            Err(BifrostError::QueryForbidden)
        ));
    }
    let table = context(&[Permission::bifrost_query_read()]);
    authorize_resolved_tables(&table, &logs).expect("the query grant admits its table");
    authorize_resolved_tables(&table, &results)
        .expect("the query grant admits the table, whose rows stay filtered");
    assert!(matches!(
        authorize_resolved_tables(&context(&[]), &results),
        Err(BifrostError::QueryForbidden)
    ));
}

/// Proves only the tenant SYSTEM principal reaches executed query
/// profiles: a tenant admin holding tenant-wide query read is refused.
///
/// # Panics
///
/// Panics when a non-SYSTEM principal is admitted or SYSTEM is refused.
#[test]
fn executed_query_profiles_admit_only_the_system_principal() {
    use crate::namespaces::BifrostNamespace;
    use wyrd_runtime::PrincipalKind;

    let tenant = DataTenantId::new_v7();
    let binding = TenantTableBinding::resolve((
        tenant,
        TableRef::new(BifrostNamespace::Audit, "query_profiles"),
    ))
    .expect("tenant table binding");
    let profiles = vec![(binding, TableUid::from_bytes([7; 16]))];
    let mut context = payload_context(&[Permission::bifrost_query_read()]);
    context.principal.tenant_id = tenant;
    context.data_tenant_id = tenant;
    context.principal.kind = PrincipalKind::TenantAdmin;

    assert!(matches!(
        authorize_resolved_tables(&context, &profiles),
        Err(BifrostError::QueryForbidden)
    ));
    context.principal.kind = PrincipalKind::System;
    authorize_resolved_tables(&context, &profiles).expect("SYSTEM reads executed profiles");
}

/// A request's row limit bounds the executed root itself: an ordered
/// read becomes a top-k sort, a grouped read is limited, and a
/// smaller authored limit stays smaller. Without one the plan is unbounded.
///
/// # Panics
///
/// Panics when a statement cannot be planned or its root does not carry
/// the expected bound.
#[tokio::test]
async fn row_limit_bounds_the_executed_root() {
    let session = payload_session();
    let context = payload_context(&[Permission::bifrost_query_read()]);
    let root = |sql: &'static str, limit: Option<u32>| {
        let (session, context) = (&session, &context);
        async move {
            let logical = Oracle::plan_logical(session, context, &statement(sql), &[], limit)
                .await
                .expect("plans");
            let root = Oracle::plan_physical(session, &logical)
                .await
                .expect("physical root");
            format!(
                "{}\n{}",
                logical.display_indent(),
                datafusion::physical_plan::displayable(root.as_ref()).indent(false)
            )
        }
    };
    let ordered = "SELECT severity_text FROM bifrost.logs.records ORDER BY severity_number DESC";
    let shown = root(ordered, Some(100)).await;
    assert!(shown.contains("TopK(fetch=100)"), "{shown}");
    let shown = root(ordered, None).await;
    assert!(!shown.contains("fetch="), "{shown}");
    let shown = root(
        "SELECT severity_text, count(*) AS n FROM bifrost.logs.records GROUP BY severity_text",
        Some(100),
    )
    .await;
    assert!(shown.contains("Limit: skip=0, fetch=100"), "{shown}");
    let shown = root(
        "SELECT severity_text FROM bifrost.logs.records ORDER BY severity_number LIMIT 5",
        Some(100),
    )
    .await;
    assert!(
        shown.contains("fetch=5") && !shown.contains("fetch=100"),
        "{shown}"
    );
}

/// Proves a Service-scoped read sees only the selected population in every
/// scan.
///
/// # Panics
/// Builds the in-memory `bifrost.bifrost` fixture session used by
/// [`service_scoped_reads_see_only_the_selected_population`].
fn service_scope_fixture_session(
    service: &str,
    other_service: &str,
    component: &str,
    other_component: &str,
) -> SessionContext {
    use datafusion::arrow::array::StringArray;
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::catalog::{
        CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
    };
    use wyrd_spec::vala::managed_columns::{SERVICE_NAME, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};

    let provider = MemorySchemaProvider::new();
    for (name, column, values) in [
        (
            "spans",
            WORKLOAD_CARD_UID,
            vec![service, other_service, service],
        ),
        (
            "events",
            SUBJECT_CARD_UID,
            vec![component, other_component, component],
        ),
        (
            "named",
            SERVICE_NAME,
            vec!["checkout", "search", "checkout"],
        ),
        ("plain", "id_copy", vec!["x", "y", "z"]),
    ] {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new(column, DataType::Utf8, true),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["1", "2", "3"])),
                Arc::new(StringArray::from(values)),
            ],
        )
        .expect("fixture batch builds");
        let table = datafusion::datasource::MemTable::try_new(schema, vec![vec![batch]])
            .expect("fixture table builds");
        provider
            .register_table(name.to_owned(), Arc::new(table))
            .expect("table registers");
    }
    let both = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, false),
        Field::new(WORKLOAD_CARD_UID, DataType::Utf8, true),
        Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&both),
        vec![
            Arc::new(StringArray::from(vec!["1", "2", "3", "4"])),
            Arc::new(StringArray::from(vec![
                Some(service),
                Some(other_service),
                Some(other_service),
                None,
            ])),
            Arc::new(StringArray::from(vec![
                other_component,
                component,
                other_component,
                component,
            ])),
        ],
    )
    .expect("fixture batch builds");
    provider
        .register_table(
            "records".to_owned(),
            Arc::new(
                datafusion::datasource::MemTable::try_new(both, vec![vec![batch]])
                    .expect("fixture table builds"),
            ),
        )
        .expect("table registers");
    let catalog = MemoryCatalogProvider::new();
    catalog
        .register_schema("bifrost", Arc::new(provider))
        .expect("schema registers");
    let session = SessionContext::new();
    session.register_catalog("bifrost", Arc::new(catalog));
    session
}

/// Executes one logically planned query and returns its sorted first column.
async fn collect_scoped_first_column(
    session: &SessionContext,
    context: AuthorizedQueryContext,
    sql: &str,
) -> Vec<String> {
    use datafusion::arrow::array::{Array, AsArray};
    use datafusion::arrow::datatypes::Int64Type;

    let plan = Oracle::plan_logical(session, &context, &statement(sql), &[], None)
        .await
        .unwrap_or_else(|error| panic!("{sql} plans: {error}"));
    let batches = session
        .execute_logical_plan(plan)
        .await
        .expect("plan executes")
        .collect()
        .await
        .expect("plan collects");
    let mut values = Vec::new();
    for batch in &batches {
        let column = batch.column(0);
        for index in 0..column.len() {
            values.push(match column.as_string_opt::<i32>() {
                Some(text) => text.value(index).to_owned(),
                None => column.as_primitive::<Int64Type>().value(index).to_string(),
            });
        }
    }
    values.sort();
    values
}

///
/// Panics when a scoped read returns a row outside the population or an
/// unsupported scan is admitted.
#[tokio::test]
async fn service_scoped_reads_see_only_the_selected_population() {
    use wyrd_spec::analytics::ResolvedPopulation;
    use wyrd_spec::ids::CardUid;

    const SERVICE: &str = "01927b4c-0000-7000-8000-0000000000a1";
    const OTHER_SERVICE: &str = "01927b4c-0000-7000-8000-0000000000a2";
    const COMPONENT: &str = "01927b4c-0000-7000-8000-0000000000b1";
    const OTHER_COMPONENT: &str = "01927b4c-0000-7000-8000-0000000000b2";
    let session =
        service_scope_fixture_session(SERVICE, OTHER_SERVICE, COMPONENT, OTHER_COMPONENT);

    let population = ResolvedPopulation::Exact {
        service: serde_json::from_value(serde_json::json!({
            "kind": "Service", "name": "checkout", "version": "1.0.0"
        }))
        .expect("service reference"),
        service_uid: CardUid::new(SERVICE).expect("uid"),
        component_uids: vec![CardUid::new(COMPONENT).expect("uid")],
    };
    let scoped = || {
        payload_context(&[Permission::bifrost_query_read()]).scoped_to(Some(population.clone()))
    };

    for (sql, expected) in [
        ("SELECT id FROM bifrost.bifrost.spans", vec!["1", "3"]),
        ("SELECT id FROM bifrost.bifrost.events", vec!["1", "3"]),
        ("SELECT count(*) FROM bifrost.bifrost.spans", vec!["2"]),
        (
            "SELECT id FROM bifrost.bifrost.records",
            vec!["1", "2", "4"],
        ),
        (
            "SELECT id FROM bifrost.bifrost.spans WHERE workload_card_uid <> '01927b4c-0000-7000-8000-0000000000a1'",
            vec![],
        ),
        (
            "WITH recent AS (SELECT id FROM bifrost.bifrost.spans) SELECT id FROM recent",
            vec!["1", "3"],
        ),
        (
            "SELECT s.id FROM bifrost.bifrost.spans s JOIN bifrost.bifrost.events e ON s.id = e.id",
            vec!["1", "3"],
        ),
        (
            "SELECT id FROM bifrost.bifrost.events WHERE id IN (SELECT id FROM bifrost.bifrost.spans)",
            vec!["1", "3"],
        ),
    ] {
        assert_eq!(
            collect_scoped_first_column(&session, scoped(), sql).await,
            expected,
            "{sql}"
        );
    }
    assert_eq!(
        collect_scoped_first_column(
            &session,
            payload_context(&[Permission::bifrost_query_read()]),
            "SELECT id FROM bifrost.bifrost.spans",
        )
        .await,
        vec!["1", "2", "3"],
        "an unscoped read keeps every row"
    );
    for sql in [
        "SELECT id FROM bifrost.bifrost.plain",
        "SELECT s.id FROM bifrost.bifrost.spans s JOIN bifrost.bifrost.plain p ON s.id = p.id",
    ] {
        assert!(
            matches!(
                Oracle::plan_logical(&session, &scoped(), &statement(sql), &[], None).await,
                Err(OracleExecutionError::Public(
                    BifrostError::QueryPopulationUnsupported
                ))
            ),
            "{sql} must be refused, not unscoped"
        );
    }

    assert_family_scoped_reads(&session).await;
}

/// Verifies `ResolvedPopulation::Family` service scoping and unsupported-table
/// refusals against the fixture session.
async fn assert_family_scoped_reads(session: &SessionContext) {
    use wyrd_spec::analytics::ResolvedPopulation;

    let family = || {
        payload_context(&[Permission::bifrost_query_read()]).scoped_to(Some(
            ResolvedPopulation::Family {
                service_name: "checkout".to_owned(),
            },
        ))
    };
    for (sql, expected) in [
        ("SELECT id FROM bifrost.bifrost.named", vec!["1", "3"]),
        (
            "SELECT id FROM bifrost.bifrost.named WHERE service_name = 'search'",
            vec![],
        ),
        (
            "WITH n AS (SELECT id FROM bifrost.bifrost.named) SELECT id FROM n WHERE id IN (SELECT id FROM bifrost.bifrost.named)",
            vec!["1", "3"],
        ),
        ("SELECT count(*) FROM bifrost.bifrost.named", vec!["2"]),
    ] {
        assert_eq!(
            collect_scoped_first_column(session, family(), sql).await,
            expected,
            "{sql}"
        );
    }
    for sql in [
        "SELECT id FROM bifrost.bifrost.spans",
        "SELECT n.id FROM bifrost.bifrost.named n JOIN bifrost.bifrost.plain p ON n.id = p.id",
    ] {
        assert!(
            matches!(
                Oracle::plan_logical(session, &family(), &statement(sql), &[], None).await,
                Err(OracleExecutionError::Public(
                    BifrostError::QueryPopulationUnsupported
                ))
            ),
            "{sql} must be refused, not unscoped"
        );
    }
}

/// A session whose `bifrost.verification.results` and `.evidence` hold
/// one row under each of two Repository families, `payments` and
/// `other`, plus one row with no trusted parent. Each row's `detail` is a
/// Variant document naming its own head commit.
///
/// # Panics
///
/// Panics when the fixture tables cannot be built.
/// Field metadata the fixture's `result_id` carries, standing in for the
/// extension tag a Variant column needs to decode.
const VARIANT_TAG: (&str, &str) = ("ARROW:extension:name", "arrow.parquet.variant");

/// A restricted reader's masked columns keep their field metadata, so an
/// extension-typed column such as a Variant still decodes.
///
/// # Panics
/// Panics when the plan fails or drops the column's metadata.
#[tokio::test]
async fn masked_verification_columns_keep_their_metadata() {
    use wyrd_runtime::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::CardName;

    let family = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::executions_read_any().at(PermissionScope::Card(CardPermissionScope::family(
            CardKind::Repository,
            CardName::new("payments").expect("name"),
        ))),
    ]);
    let session = verification_session();
    let plan = Oracle::plan_logical(
        &session,
        &family,
        &statement("SELECT result_id FROM bifrost.verification.results"),
        &[],
        None,
    )
    .await
    .expect("plan builds");
    let field = plan.schema().field(0);
    assert_eq!(
        field.metadata().get(VARIANT_TAG.0).map(String::as_str),
        Some(VARIANT_TAG.1),
        "{field:?}"
    );
}

pub(super) fn verification_session() -> SessionContext {
    use datafusion::arrow::array::StringArray;
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::catalog::{
        CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
    };
    use wyrd_spec::vala::managed_columns::{SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME};

    let documents: datafusion::arrow::array::ArrayRef = Arc::new(StringArray::from(vec![
        r#"{"head":{"sha":"a1"}}"#,
        r#"{"head":{"sha":"a2"}}"#,
        r#"{"head":{"sha":"a3"}}"#,
    ]));
    let detail: datafusion::arrow::array::ArrayRef =
        parquet_variant_compute::json_to_variant(&documents)
            .expect("fixture documents encode")
            .into();
    let schema = Arc::new(Schema::new(vec![
        Field::new("result_id", DataType::Utf8, false).with_metadata(
            std::collections::HashMap::from([(VARIANT_TAG.0.to_owned(), VARIANT_TAG.1.to_owned())]),
        ),
        Field::new(SUBJECT_KIND, DataType::Utf8, true),
        Field::new(SUBJECT_NAME, DataType::Utf8, true),
        Field::new(SUBJECT_CARD_UID, DataType::Utf8, true),
        Field::new("detail", detail.data_type().clone(), true).with_metadata(
            wyrd_types::variant::variant_field("detail", true)
                .metadata()
                .clone(),
        ),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["p1", "o1", "u1"])),
            Arc::new(StringArray::from(vec![
                Some("Repository"),
                Some("Repository"),
                None,
            ])),
            Arc::new(StringArray::from(vec![
                Some("payments"),
                Some("other"),
                None,
            ])),
            Arc::new(StringArray::from(vec![
                Some("01927b4c-0000-7000-8000-000000000001"),
                Some("01927b4c-0000-7000-8000-000000000002"),
                None,
            ])),
            detail,
        ],
    )
    .expect("fixture batch builds");
    let provider = MemorySchemaProvider::new();
    for name in ["results", "evidence"] {
        let table = datafusion::datasource::MemTable::try_new(
            Arc::clone(&schema),
            vec![vec![batch.clone()]],
        )
        .expect("fixture table builds");
        provider
            .register_table(name.to_owned(), Arc::new(table))
            .expect("table registers");
    }
    let catalog = MemoryCatalogProvider::new();
    catalog
        .register_schema("verification", Arc::new(provider))
        .expect("schema registers");
    let session = SessionContext::new();
    session.register_catalog("bifrost", Arc::new(catalog));
    session
}

/// Plans and executes `sql` under `context`, returning the sorted stringified
/// values of the first output column.
///
/// # Panics
///
/// Panics if planning, execution, or collection fails.
async fn query_sorted_first_column(
    session: &SessionContext,
    context: &AuthorizedQueryContext,
    sql: &str,
) -> Vec<String> {
    use datafusion::arrow::array::{Array, AsArray};

    let plan = Oracle::plan_logical(session, context, &statement(sql), &[], None)
        .await
        .unwrap_or_else(|error| panic!("{sql} plans: {error}"));
    let batches = session
        .execute_logical_plan(plan)
        .await
        .expect("plan executes")
        .collect()
        .await
        .expect("plan collects");
    let mut values = Vec::new();
    for batch in &batches {
        let column = batch.column(0);
        for index in 0..column.len() {
            values.push(match column.as_string_opt::<i32>() {
                Some(text) => text.value(index).to_owned(),
                None => column
                    .as_primitive::<datafusion::arrow::datatypes::Int64Type>()
                    .value(index)
                    .to_string(),
            });
        }
    }
    values.sort();
    values
}

/// Asserts that a card-family reader sees only `payments` rows across direct
/// scans, predicates, joins, subqueries, CTEs, and Variant projections.
///
/// # Panics
///
/// Panics when any query returns unexpected rows.
async fn assert_family_card_scope_queries(
    session: &SessionContext,
    family: &AuthorizedQueryContext,
) {
    for (sql, expected) in [
        (
            "SELECT result_id FROM bifrost.verification.results",
            vec!["p1"],
        ),
        (
            "SELECT result_id FROM bifrost.verification.results WHERE subject_name = 'other'",
            vec![],
        ),
        (
            "SELECT count(*) FROM bifrost.verification.results",
            vec!["1"],
        ),
        (
            "SELECT r.result_id FROM bifrost.verification.results r \
             JOIN bifrost.verification.evidence e ON r.result_id = e.result_id",
            vec!["p1"],
        ),
        (
            "SELECT result_id FROM bifrost.verification.results WHERE result_id IN \
             (SELECT result_id FROM bifrost.verification.evidence)",
            vec!["p1"],
        ),
        (
            "WITH all_rows AS (SELECT * FROM bifrost.verification.evidence) \
             SELECT result_id FROM all_rows",
            vec!["p1"],
        ),
        (
            "SELECT result_id FROM bifrost.verification.results WHERE \
             CAST(CASE WHEN subject_name = 'other' THEN 'hidden' ELSE '1' END AS BIGINT) = 1",
            vec!["p1"],
        ),
    ] {
        assert_eq!(
            query_sorted_first_column(session, family, sql).await,
            expected,
            "{sql}"
        );
    }
    // A Variant read by key plans and executes over the masked column,
    // directly, under a table alias and inside a joined subquery.
    for sql in [
        "SELECT detail -> 'head' ->> 'sha' FROM bifrost.verification.results",
        "SELECT r.detail -> 'head' ->> 'sha' FROM bifrost.verification.results r",
        "SELECT variant_get_text(detail -> 'head', 'sha') FROM bifrost.verification.results",
        "SELECT s.sha FROM bifrost.verification.results r LEFT JOIN \
         (SELECT e.result_id, e.detail -> 'head' ->> 'sha' AS sha \
         FROM bifrost.verification.evidence e) s ON s.result_id = r.result_id",
    ] {
        assert_eq!(
            query_sorted_first_column(session, family, sql).await,
            vec!["a1"],
            "{sql}"
        );
    }
}

/// Proves managed verification rows are filtered by the reader's
/// execution read before any user expression: a `payments` family reader
/// sees and counts only payments rows through direct scans, predicates
/// naming the other family, joins, subqueries and aggregation; an
/// exact-version reader sees only its UID; a reader without execution read
/// sees nothing even with the table grant; tenant-wide read sees every
/// row with a known parent. A predicate that would fail on a hidden row's
/// values never sees them, so it cannot reveal the row by failing.
///
/// # Panics
///
/// Panics when any query returns a row outside the reader's visibility.
#[tokio::test]
async fn verification_rows_are_filtered_by_the_readers_card_scope() {
    use wyrd_runtime::CardPermissionScope;
    use wyrd_spec::envelope::CardKind;
    use wyrd_spec::ids::{CardName, CardUid};

    let payments = || CardName::new("payments").expect("name");
    let family = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::executions_read_any().at(PermissionScope::Card(CardPermissionScope::family(
            CardKind::Repository,
            payments(),
        ))),
    ]);
    let exact = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::executions_read_any().at(PermissionScope::Card(CardPermissionScope::version(
            CardKind::Repository,
            payments(),
            CardUid::new("01927b4c-0000-7000-8000-000000000001").expect("uid"),
        ))),
    ]);
    let table_only = payload_context(&[Permission::bifrost_query_read()]);
    let tenant_wide = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::executions_read_any(),
    ]);
    let session = verification_session();

    assert_family_card_scope_queries(&session, &family).await;
    assert_eq!(
        query_sorted_first_column(
            &session,
            &exact,
            "SELECT result_id FROM bifrost.verification.results"
        )
        .await,
        vec!["p1"]
    );
    assert_eq!(
        query_sorted_first_column(
            &session,
            &table_only,
            "SELECT count(*) FROM bifrost.verification.results"
        )
        .await,
        vec!["0"]
    );
    assert_eq!(
        query_sorted_first_column(
            &session,
            &tenant_wide,
            "SELECT result_id FROM bifrost.verification.results"
        )
        .await,
        vec!["o1", "p1"]
    );
}

/// Builds one Bifrost table scope for the supplied schema and UID.
fn table_scope(schema: &str, uid: uuid::Uuid) -> PermissionScope {
    PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
        catalog: "bifrost".to_owned(),
        schema: schema.to_owned(),
        table_uid: uid,
    }))
}

/// Proves the peer-verified digest binds both axes of the coordinator's
/// decision: the operation and the exact, order-independent approved table set.
#[test]
fn scoped_permission_digest_binds_the_authorized_table_set() {
    let permission = Permission::bifrost_query_read();
    let logs = table_scope("logs", uuid::Uuid::from_u128(1));
    let traces = table_scope("traces", uuid::Uuid::from_u128(2));

    let one = scoped_permission_digest(&permission, std::slice::from_ref(&logs))
        .expect("one-table digest");
    let widened =
        scoped_permission_digest(&permission, &[logs.clone(), traces]).expect("two-table digest");

    assert_ne!(
        one, widened,
        "adding a table to the approved set must change the digest a peer verifies"
    );

    // Order is not authority: the same set digests identically either way.
    let forward = scoped_permission_digest(
        &permission,
        &[
            table_scope("logs", uuid::Uuid::from_u128(1)),
            table_scope("traces", uuid::Uuid::from_u128(2)),
        ],
    )
    .expect("ordered digest");
    let reversed = scoped_permission_digest(
        &permission,
        &[
            table_scope("traces", uuid::Uuid::from_u128(2)),
            table_scope("logs", uuid::Uuid::from_u128(1)),
        ],
    )
    .expect("reordered digest");
    assert_eq!(forward, reversed);

    // The operation axis is bound too, not only the objects.
    let narrower = scoped_permission_digest(
        &Permission {
            resource: wyrd_runtime::Resource::BifrostQuery,
            action: wyrd_runtime::Action::Read,
            scope: logs.clone(),
        },
        std::slice::from_ref(&logs),
    )
    .expect("scoped-permission digest");
    assert_ne!(one, narrower);
}

use chrono::Utc;
use std::sync::atomic::AtomicUsize;
use wyrd_spec::vala::api::{ClusterCapabilities, ClusterRole};

/// Analytical worker selection is bounded by configuration and stable per query.
///
/// The cut is the only place fan-out is decided, so this pins three facts at
/// once: the leader plus at most the leader's advertised
/// `max_workers_per_query` remotes survive, the same query identity always
/// selects the same remotes, and a zero bound leaves the leader alone for
/// local execution. It also pins class eligibility — a replica that does not
/// advertise Analytical is never selected, because rotating onto one would
/// fail a query a capable replica could have served.
///
/// # Panics
///
/// Panics when a fixture snapshot does not freeze into a cut.
#[test]
fn analytical_worker_selection_is_bounded_and_stable() {
    let now = Utc::now();
    let deadline = now + chrono::Duration::seconds(5);
    let leader = NodeId::new(uuid::Uuid::from_u128(1));
    let snapshot = |max_workers: u32| {
        ClusterSnapshot::observed(
            (1..=5u64)
                .map(|node| {
                    let mut role = lease(u128::from(node), ClusterRole::Oracle, node);
                    if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities {
                        capabilities.supported_classes = vec![QueryClass::Analytical];
                        capabilities.max_workers_per_query = max_workers;
                    }
                    role
                })
                .collect(),
            now,
        )
    };
    let freeze = |query: u128, max_workers: u32| {
        OracleQueryAttemptCut::try_from_snapshot(
            &snapshot(max_workers),
            QueryId::new(uuid::Uuid::from_u128(query)),
            leader,
            QueryClass::Analytical,
            deadline,
            now,
            Duration::from_secs(15),
        )
        .expect("the five-Oracle fixture freezes one cut")
    };
    let selected = |cut: &OracleQueryAttemptCut| {
        cut.oracles()
            .iter()
            .map(|participant| participant.node_id)
            .collect::<Vec<_>>()
    };

    let bounded = freeze(7, 2);
    assert_eq!(
        bounded.oracles().len(),
        3,
        "the bound covers remotes only; the leader is always retained"
    );
    assert!(
        selected(&bounded).contains(&leader),
        "the leader must survive its own selection"
    );
    assert_eq!(
        selected(&bounded),
        selected(&freeze(7, 2)),
        "one query identity must select one remote set on every node"
    );
    assert!(
        selected(&bounded).windows(2).all(|pair| pair[0] < pair[1]),
        "selection must preserve the canonical node-identity order"
    );

    let local_only = freeze(7, 0);
    assert_eq!(
        selected(&local_only),
        vec![leader],
        "a zero bound means local execution only"
    );

    let rotated = (0..5u128)
        .map(|query| selected(&freeze(query, 1)))
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        rotated.len() > 1,
        "attempt identity must rotate the starting position across replicas"
    );
}

/// Bounded selection never lands on a replica that cannot admit Analytical.
///
/// A remote only ever runs an Analytical fragment, so a rotation that landed
/// on a replica whose local split disabled the class would fail a query a
/// capable replica could have served.
///
/// # Panics
///
/// Panics when an incapable replica is selected.
#[test]
fn analytical_worker_selection_skips_class_incapable_replicas() {
    let now = Utc::now();
    let deadline = now + chrono::Duration::seconds(5);
    let leader = NodeId::new(uuid::Uuid::from_u128(1));
    // Only nodes 1 and 2 can admit Analytical work.
    let mixed = ClusterSnapshot::observed(
        (1..=5u64)
            .map(|node| {
                let mut role = lease(u128::from(node), ClusterRole::Oracle, node);
                if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities {
                    capabilities.supported_classes = if node <= 2 {
                        vec![QueryClass::Interactive, QueryClass::Analytical]
                    } else {
                        vec![QueryClass::Interactive]
                    };
                    capabilities.max_workers_per_query = 1;
                }
                role
            })
            .collect(),
        now,
    );
    for query in 0..8u128 {
        let cut = OracleQueryAttemptCut::try_from_snapshot(
            &mixed,
            QueryId::new(uuid::Uuid::from_u128(query)),
            leader,
            QueryClass::Analytical,
            deadline,
            now,
            Duration::from_secs(15),
        )
        .expect("the mixed-capability fixture freezes one cut");
        assert_eq!(
            cut.oracles()
                .iter()
                .map(|participant| participant.node_id)
                .collect::<Vec<_>>(),
            vec![leader, NodeId::new(uuid::Uuid::from_u128(2))],
            "only the one Analytical-capable remote is ever selected"
        );
    }
}

/// Returns the four `DataFusionError` wrappers that must not leak internal
/// context or obscure repairable caller-fault errors.
fn datafusion_error_wrappings() -> [fn(DataFusionError) -> DataFusionError; 4] {
    [
        std::convert::identity,
        |error| {
            DataFusionError::Context(
                "private context".to_owned(),
                Box::new(error.with_diagnostic(
                    datafusion::common::diagnostic::Diagnostic::new_error(
                        "private diagnostic",
                        None,
                    ),
                )),
            )
        },
        |error| {
            DataFusionError::Collection(vec![
                error,
                DataFusionError::Plan("second failure".to_owned()),
            ])
        },
        |error| DataFusionError::Shared(Arc::new(error)),
    ]
}

/// Asserts that each repairable caller-fault error maps cleanly through `wrap`
/// for both SQL and physical planning.
///
/// # Panics
///
/// Panics when a wrapped input error maps to anything other than its expected
/// `QueryInvalidSql` detail.
fn assert_wrapped_caller_fault_cases(wrap: fn(DataFusionError) -> DataFusionError) {
    /// One caller-fault case: how to build the planner error, and the detail
    /// the caller must receive for it.
    type Case = (fn() -> DataFusionError, &'static str);

    let cases: [Case; 3] = [
        (
            || DataFusionError::Plan("unknown function".to_owned()),
            "Error during planning: unknown function",
        ),
        (
            || {
                DataFusionError::SchemaError(
                    Box::new(datafusion::common::SchemaError::DuplicateUnqualifiedField {
                        name: "value".to_owned(),
                    }),
                    Box::new(None),
                )
            },
            "Schema error: Schema contains duplicate unqualified field name value",
        ),
        (
            || DataFusionError::NotImplemented("unsupported shape".to_owned()),
            "This feature is not implemented: unsupported shape",
        ),
    ];
    for (error, message) in cases {
        let physical = wrap(error());
        assert_eq!(
            map_sql_planning_error(&wrap(error())),
            BifrostError::QueryInvalidSql {
                detail: message.to_owned(),
            }
        );
        assert_eq!(
            map_query_planning_error(&physical),
            BifrostError::QueryInvalidSql {
                detail: PHYSICAL_PLANNING_REFUSAL.to_owned(),
            }
        );
    }
}

/// Planning input errors are repairable 400s through every dependency
/// wrapper: SQL planning carries the planner's own message, physical
/// planning one fixed repair action, and neither carries wrapper text.
///
/// # Panics
///
/// Panics when a wrapped input error maps to anything but its invalid-SQL
/// detail, an internal, collected, or bare plan error to anything but the
/// opaque execution failure, or a wrapped exhaustion to anything but the
/// resources-exhausted error.
#[test]
fn datafusion_query_rejections_are_safe_and_actionable() {
    for wrap in datafusion_error_wrappings() {
        assert_wrapped_caller_fault_cases(wrap);
    }
    for internal in [
        DataFusionError::Internal("private".to_owned()),
        DataFusionError::Collection(vec![DataFusionError::Execution("private".to_owned())]),
    ] {
        assert_eq!(
            map_sql_planning_error(&internal),
            BifrostError::QueryExecutionFailed
        );
        assert_eq!(
            map_query_planning_error(&internal),
            BifrostError::QueryExecutionFailed
        );
    }
    assert_eq!(
        map_datafusion_error(&DataFusionError::Plan("private".to_owned())),
        BifrostError::QueryExecutionFailed
    );
    let exhausted = DataFusionError::Context(
        "private".to_owned(),
        Box::new(DataFusionError::ResourcesExhausted("private".to_owned())),
    );
    assert_eq!(
        map_query_planning_error(&exhausted),
        BifrostError::QueryResourcesExhausted
    );
    assert_eq!(
        map_sql_planning_error(&exhausted),
        BifrostError::QueryResourcesExhausted
    );
}

/// Only eligible live-tail loss becomes degraded.
#[test]
fn eligible_source_loss_obeys_parent_terminal_matrix() {
    let eligible = dispatcher::DispatchError::EligibleSourceLoss {
        cause: dispatcher::EligibleSourceLossCause::ProviderResolution,
    };
    assert!(follower_source_loss_degrades(
        &eligible,
        &[QuerySource::LiveTail],
    ));
    assert!(!follower_source_loss_degrades(
        &eligible,
        &[QuerySource::Iceberg],
    ));
    assert!(!follower_source_loss_degrades(
        &eligible,
        &[QuerySource::HotSealed],
    ));
    for error in [
        dispatcher::DispatchError::Unavailable,
        dispatcher::DispatchError::Capacity,
        dispatcher::DispatchError::Terminal,
        dispatcher::DispatchError::StaleObject,
        dispatcher::DispatchError::FileNotFound,
    ] {
        assert!(!follower_source_loss_degrades(
            &error,
            &[QuerySource::LiveTail],
        ));
    }
}

/// Typed `DataFusion` resource exhaustion under a wrapper is classified
/// structurally as admitted-query resource exhaustion, not admission.
#[test]
fn datafusion_resource_exhaustion_maps_to_query_resources_exhausted() {
    let exhausted = datafusion::error::DataFusionError::ResourcesExhausted(
        "message intentionally contains no capacity keyword".to_owned(),
    );
    let error = datafusion::error::DataFusionError::Context(
        "physical plan wrapper".to_owned(),
        Box::new(exhausted),
    );
    assert_eq!(
        map_datafusion_error(&error),
        BifrostError::QueryResourcesExhausted
    );
}

/// Stale replanning accepts only an exact typed storage not-found cause.
#[test]
fn stale_iceberg_replan_rejects_string_only_not_found_messages() {
    let typed_non_iceberg = datafusion::error::DataFusionError::External(Box::new(
        std::io::Error::from(std::io::ErrorKind::NotFound),
    ));
    assert!(!is_stale_iceberg_object_error(&typed_non_iceberg));

    let typed_iceberg =
        exec::iceberg_datafusion_error(std::io::Error::from(std::io::ErrorKind::NotFound));
    assert!(is_stale_iceberg_object_error(&typed_iceberg));

    let text_only =
        datafusion::error::DataFusionError::Execution("404 parquet object not found".to_owned());
    assert!(!is_stale_iceberg_object_error(&text_only));
}

/// Synthetic first-batch owner exposing cleanup and final-drop observations.
struct FirstBatchOwner {
    /// Stable identity proving the ready path returns the same owner.
    id: usize,
    /// Number of one-shot cleanup operations that consumed this owner.
    cleanups: Arc<AtomicUsize>,
    /// Number of owners whose final destructor ran.
    drops: Arc<AtomicUsize>,
}

impl Drop for FirstBatchOwner {
    /// Records final owner destruction after cleanup or caller release.
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

/// Consumes a synthetic owner and returns the preserved timeout error.
///
/// # Errors
///
/// Always returns [`BifrostError::QueryTimeout`] after consuming the owner.
async fn release_first_batch_owner(
    owner: FirstBatchOwner,
) -> Result<(u8, FirstBatchOwner), BifrostError> {
    owner.cleanups.fetch_add(1, Ordering::SeqCst);
    drop(owner);
    Err(BifrostError::QueryTimeout)
}

/// A pending first batch consumes its owner through cleanup and preserves timeout.
#[tokio::test]
async fn first_batch_timeout_releases_owner_and_preserves_query_timeout() {
    let cleanups = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = FirstBatchOwner {
        id: 7,
        cleanups: Arc::clone(&cleanups),
        drops: Arc::clone(&drops),
    };
    let deadline = Instant::now()
        .checked_sub(Duration::from_millis(1))
        .expect("test deadline remains representable");
    let result = await_first_batch_or_release(
        deadline,
        std::future::pending::<u8>(),
        owner,
        release_first_batch_owner,
    )
    .await;
    assert!(matches!(result, Err(BifrostError::QueryTimeout)));
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

/// A ready first batch transfers the same owner without invoking cleanup.
#[tokio::test]
async fn first_batch_ready_transfers_owner_without_cleanup() {
    let cleanups = Arc::new(AtomicUsize::new(0));
    let drops = Arc::new(AtomicUsize::new(0));
    let owner = FirstBatchOwner {
        id: 11,
        cleanups: Arc::clone(&cleanups),
        drops: Arc::clone(&drops),
    };
    let (value, owner) = await_first_batch_or_release(
        Instant::now() + Duration::from_secs(1),
        std::future::ready(23_u8),
        owner,
        release_first_batch_owner,
    )
    .await
    .expect("ready batch preserves ownership");
    assert_eq!(value, 23);
    assert_eq!(owner.id, 11);
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    drop(owner);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

/// Keeps stateful Oracle owners and bounded dispatch orchestration out of the façade.
#[test]
fn oracle_owner_workflows_remain_in_focused_modules() {
    let facade = include_str!("../mod.rs");
    for forbidden in [
        ["struct ", "OraclePlanner"].concat(),
        ["struct ", "OracleAdmission"].concat(),
        ["struct ", "OracleQueryStream"].concat(),
        ["async fn ", "dispatch_fragment_attempts"].concat(),
    ] {
        assert!(
            !facade.contains(&forbidden),
            "stateful owner workflow returned to oracle/mod.rs: {forbidden}"
        );
    }
    for (owner, owner_name) in [
        (include_str!("../planner.rs"), "OraclePlanner"),
        (include_str!("../admission.rs"), "OracleAdmission"),
        (include_str!("../query_stream.rs"), "OracleQueryStream"),
    ] {
        let declaration = ["struct ", owner_name].concat();
        assert!(owner.contains(&declaration), "missing owner: {declaration}");
    }
}

/// The synchronous floor rejects empty, multi-statement, and non-SELECT SQL.
#[test]
fn query_floor_rejects_non_selects() {
    let planner = OraclePlanner::new(OracleConfig::default());
    for sql in ["", "UPDATE x SET y = 1", "SELECT 1; SELECT 2"] {
        let request = BifrostQueryRequest {
            sql: sql.to_owned(),
            params: Vec::new(),
            deadline_ms: None,
            row_limit: None,
            profile: false,
        };
        assert!(
            planner
                .check_floor(&request)
                .and_then(|()| parse_select(&request.sql))
                .is_err()
        );
    }
}

/// One plain or analyzed explanation of one SELECT is accepted with the
/// SELECT's own tables, and every other explanation is invalid SQL.
///
/// # Panics
///
/// Panics when an explained SELECT is refused, its tables differ from the
/// SELECT's, or an unsupported explanation is accepted or refused with
/// another error.
#[test]
fn query_floor_accepts_one_explained_select() {
    let select = "WITH recent AS (SELECT * FROM bifrost.bifrost.spans) \
                  SELECT * FROM recent JOIN bifrost.bifrost.observations o ON true \
                  WHERE o.name = $1";
    let (_, expected) = parse_select(select).expect("SELECT validates");
    for (sql, mode) in [
        (format!("EXPLAIN {select}"), Some(Explanation::Plan)),
        (
            format!("explain analyze {select}"),
            Some(Explanation::Analyze),
        ),
        (select.to_owned(), None),
    ] {
        let (statement, tables) = parse_select(&sql).unwrap_or_else(|error| {
            panic!("{sql} must validate: {error}");
        });
        assert_eq!(tables, expected, "{sql} reads the SELECT's tables");
        assert_eq!(Explanation::of(&statement), mode, "{sql}");
    }
    for sql in [
        "EXPLAIN VERBOSE SELECT * FROM bifrost.bifrost.spans",
        "EXPLAIN ANALYZE VERBOSE SELECT * FROM bifrost.bifrost.spans",
        "EXPLAIN FORMAT TREE SELECT * FROM bifrost.bifrost.spans",
        "EXPLAIN EXPLAIN SELECT * FROM bifrost.bifrost.spans",
        "EXPLAIN UPDATE bifrost.bifrost.spans SET name = 'x'",
        "EXPLAIN DELETE FROM bifrost.bifrost.spans",
        "EXPLAIN CREATE TABLE bifrost.bifrost.t (n INT)",
        "EXPLAIN SELECT 1",
        "EXPLAIN SELECT * FROM bifrost.bifrost.spans; SELECT 1",
    ] {
        assert!(
            matches!(parse_select(sql), Err(BifrostError::QueryInvalidSql { .. })),
            "{sql} must be invalid SQL"
        );
    }
}

/// Plan text keeps each file listing's group count and drops its object keys.
#[test]
fn explained_plans_redact_object_locators() {
    let plan = "DataSourceExec: file_groups={2 groups: [[tenants/t/a.parquet], \
                [tenants/t/b.parquet:0..10]]}, projection=[id]\n  \
                DataSourceExec: file_groups={1 group: [[tenants/t/c.parquet]]}";
    assert_eq!(
        redact_locators(plan),
        "DataSourceExec: file_groups={2 groups}, projection=[id]\n  \
         DataSourceExec: file_groups={1 group}"
    );
    assert_eq!(
        redact_locators("x file_groups={1 group: [[tenants/t/c"),
        "x file_groups={}"
    );
    assert_eq!(
        redact_locators("ProjectionExec: expr=[id]"),
        "ProjectionExec: expr=[id]"
    );
}

/// The SQL parser accepts a complete query and extracts its canonical tables.
///
/// # Panics
///
/// Panics when the CTE-and-join query is refused or its extracted tables are
/// not exactly `observations` and `spans` in sorted order, with the CTE alias
/// excluded.
#[test]
fn query_floor_extracts_joined_and_cte_tables() {
    let (_, tables) = parse_select(
        "WITH recent AS (SELECT * FROM bifrost.bifrost.spans) \
         SELECT * FROM recent JOIN bifrost.bifrost.observations o ON true",
    )
    .expect("complete SELECT is accepted");
    assert_eq!(
        tables.iter().map(TableRef::fqn).collect::<Vec<_>>(),
        vec![
            "bifrost.bifrost.observations".to_owned(),
            "bifrost.bifrost.spans".to_owned(),
        ]
    );
}

/// Validates `sql` once on each of a run of small thread stacks.
///
/// The parser grows its stack only at guarded functions, so whether an
/// unguarded stretch overruns depends on how much stack is left when it
/// starts. Stepping the stack size moves that offset across the parser's
/// whole guard margin; each run parses, resolves the statement's tables and
/// drops it on the small stack.
///
/// # Panics
///
/// Panics when a thread cannot start or its validation panics. A stack
/// overrun ends the test process instead.
fn validate_on_constrained_stacks(sql: &str) -> Vec<Result<Vec<String>, BifrostError>> {
    const KIB: usize = 1024;
    (192 * KIB..=448 * KIB)
        .step_by(4 * KIB)
        .map(|stack| {
            let sql = sql.to_owned();
            std::thread::Builder::new()
                .stack_size(stack)
                .spawn(move || {
                    parse_select(&sql).map(|(_, tables)| tables.iter().map(TableRef::fqn).collect())
                })
                .expect("parser thread starts")
                .join()
                .expect("validation returns instead of panicking")
        })
        .collect()
}

/// `depth` SELECTs, each reading the one inside it as a derived table.
fn nested_derived_tables(depth: usize) -> String {
    (0..depth).fold(
        "SELECT n FROM bifrost.bifrost.spans".to_owned(),
        |inner, level| format!("SELECT n FROM ({inner}) AS t{level}"),
    )
}

/// The Verify discovery query that once overran the parser's stack
/// validates on every constrained stack and reads its three tables.
///
/// # Panics
///
/// Panics when any stack size refuses the query or resolves other tables.
#[test]
fn nested_verify_discovery_query_validates_on_constrained_stacks() {
    for tables in validate_on_constrained_stacks(include_str!("../verify_discovery_nested.sql")) {
        assert_eq!(
            tables.expect("the discovery query validates"),
            [
                "bifrost.verification.execution_events",
                "bifrost.verification.execution_inputs",
                "bifrost.verification.results",
            ]
        );
    }
}

/// Derived tables and parenthesized joins nested below the parser's
/// recursion limit validate on every constrained stack.
///
/// # Panics
///
/// Panics when any stack size refuses either query.
#[test]
fn nested_derived_tables_and_joins_validate_on_constrained_stacks() {
    let joins = (0..12).fold("bifrost.bifrost.spans s".to_owned(), |inner, level| {
        format!("({inner} JOIN bifrost.bifrost.observations o{level} ON true)")
    });
    for sql in [nested_derived_tables(12), format!("SELECT 1 FROM {joins}")] {
        for tables in validate_on_constrained_stacks(&sql) {
            tables.unwrap_or_else(|error| panic!("{sql} must validate: {error}"));
        }
    }
}

/// Nesting past the parser's recursion limit, and malformed SQL, are
/// refused as invalid SQL on every constrained stack; neither ends the
/// process.
///
/// # Panics
///
/// Panics when any stack size accepts either query or refuses it with
/// another error.
#[test]
fn over_nested_and_malformed_sql_are_refused_on_constrained_stacks() {
    let malformed = format!("{} WHERE", nested_derived_tables(12));
    for sql in [nested_derived_tables(200), malformed] {
        for refusal in validate_on_constrained_stacks(&sql) {
            assert!(
                matches!(refusal, Err(BifrostError::QueryInvalidSql { .. })),
                "{sql} must be invalid SQL, got {refusal:?}"
            );
        }
    }
}

/// Late execution failure produces one closed failed terminal carrying
/// the catalog error's exact problem.
#[test]
fn late_failure_terminal_is_closed_and_non_success() {
    let error = BifrostError::VariantNumericOutOfRange {
        field: "parse_json".to_owned(),
        row: 2,
        path: "/n".to_owned(),
        numeric_kind: "integer".to_owned(),
    };
    let terminal = failed_terminal(error.clone(), 17);
    assert_eq!(terminal.outcome, QueryTerminalOutcome::Failed);
    assert_eq!(terminal.row_count, 17);
    assert!(terminal.validate().is_ok());
    assert_eq!(
        terminal.error,
        Some(Box::new(WyrdError::from(error).problem()))
    );
}

/// A benchmark server records scan facts for an answered query only, so
/// a failed one opens no scan series.
///
/// # Panics
///
/// Panics when the recorder does not install or a failed query records
/// a scan.
#[test]
fn benchmark_scans_record_answered_queries_only() {
    wyrd_benchmark::install().expect("the only recorder");
    for outcome in ["failed", "success"] {
        let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
        query.start_stream();
        query.finish(outcome);
    }
    let scans = wyrd_benchmark::snapshot().scans;
    assert_eq!(scans.len(), 1, "{scans:?}");
    assert_eq!((scans[0].outcome.as_str(), scans[0].count), ("success", 1));
}

/// The standard recorder observes the canonical failed stream labels.
#[test]
fn oracle_terminal_metric_records_closed_label_delta() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    metrics::with_local_recorder(&recorder, || {
        let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
        query.start_stream();
        query.finish("failed");
    });
    let snapshot = recorder.snapshot();
    let observed = snapshot.histograms.iter().any(|(series, _)| {
        series.starts_with("oracle_query_duration_seconds{")
            && series.contains("outcome=\"failed\"")
    });
    assert!(
        observed,
        "canonical stream metric was not recorded: {snapshot:?}"
    );
}

/// Fills the remaining governed memory root with a second query, asserts that
/// a third query is refused by the root, and releases both temporary queries.
///
/// # Panics
///
/// Panics if either query cannot be admitted, the second query cannot claim
/// its grant, or the third query's excess growth is not refused.
fn exercise_governed_root_refusal(oracle: &crate::resources::OracleResources) {
    let filler = oracle
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            QueryClass::Interactive,
            8,
        ))
        .expect("a second query is admitted beneath the slot ledger");
    let filler_pool = Arc::clone(filler.execution().memory_pool());
    let filler_consumer = datafusion::execution::memory_pool::MemoryConsumer::new("metrics-filler")
        .register(&filler_pool);
    filler_consumer
        .try_grow(filler.execution().granted_memory_bytes())
        .expect("the second query's full grant is still fundable");

    let refused = oracle
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            QueryClass::Interactive,
            8,
        ))
        .expect("a third query is admitted beneath the slot ledger");
    let refused_pool = Arc::clone(refused.execution().memory_pool());
    let refused_consumer =
        datafusion::execution::memory_pool::MemoryConsumer::new("metrics-refusal")
            .register(&refused_pool);
    assert!(
        refused_consumer.try_grow(1).is_err(),
        "growth beyond the governed root must be refused"
    );
    drop(refused_consumer);
    drop(refused);
    drop(filler_consumer);
    drop(filler);
}

/// Freezes one three-node Analytical cut capped at two remote workers so the
/// selected-worker histogram is exercised.
///
/// # Panics
///
/// Panics if the fixture cut cannot be frozen.
fn freeze_fixture_analytical_cut() {
    let now = Utc::now();
    let leader = NodeId::new(uuid::Uuid::from_u128(1));
    let analytical = ClusterSnapshot::observed(
        (1..=3u64)
            .map(|node| {
                let mut role =
                    participant_cut::tests::lease(u128::from(node), ClusterRole::Oracle, node);
                if let ClusterCapabilities::OracleV1(capabilities) = &mut role.capabilities {
                    capabilities.max_workers_per_query = 2;
                }
                role
            })
            .collect(),
        now,
    );
    OracleQueryAttemptCut::try_from_snapshot(
        &analytical,
        QueryId::new(uuid::Uuid::from_u128(7)),
        leader,
        QueryClass::Analytical,
        now + chrono::Duration::seconds(5),
        now,
        Duration::from_secs(15),
    )
    .expect("the fixture freezes one analytical cut");
}

/// Drives every locally observable Oracle capacity signal exactly once.
///
/// Ordering is the point: the governed root is filled by real fallible
/// growth so a later growth is refused by the pod rather than by a query's
/// own ceiling, the filler is then released and the first query grows
/// infallibly past its grant, and one Analytical cut records its bounded
/// worker selection. Returns `memory_used` read from `recorder` immediately
/// before and after that infallible growth.
///
/// # Panics
///
/// Panics when the fixture cannot admit a query, when a growth the pod can
/// still fund is refused, or when a growth beyond the root is admitted.
fn drive_local_capacity_series(recorder: &wyrd_bench::BenchmarkRecorder) -> (f64, f64) {
    let memory_used = || {
        recorder
            .snapshot()
            .gauges
            .get("bifrost_oracle_local_bytes{kind=\"memory_used\"}")
            .copied()
            .unwrap_or_default()
    };
    let roles = crate::resources::BifrostRuntimeResources::composed_for_test(
        512 * 1024 * 1024,
        8 * 1024 * 1024 * 1024,
        [crate::resources::BifrostRole::Oracle],
    );
    let oracle = roles.oracle().expect("Oracle capability");
    let admitted = oracle
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            QueryClass::Interactive,
            8,
        ))
        .expect("one interactive query is admitted");

    let pool = Arc::clone(admitted.execution().memory_pool());
    let consumer =
        datafusion::execution::memory_pool::MemoryConsumer::new("metrics-governed").register(&pool);
    consumer
        .try_grow(admitted.execution().granted_memory_bytes())
        .expect("the first query's full grant is fundable");

    // A second query fills the remaining governed root exactly, so the
    // third query's growth is refused by the pod root rather than by
    // its own ceiling. That is the counter an operator alerts on.
    exercise_governed_root_refusal(&oracle);

    // The first query has already governed its whole grant, so the path
    // DataFusion does not let fail charges the excess as infallible bytes,
    // which `memory_used` still counts.
    let before_infallible = memory_used();
    consumer.grow(admitted.execution().granted_memory_bytes());
    let after_infallible = memory_used();

    // One real Analytical cut is what records the selected-worker count.
    freeze_fixture_analytical_cut();

    drop(consumer);
    drop(admitted);
    (before_infallible, after_infallible)
}

/// Oracle capacity metrics describe this pod only, with closed labels.
///
/// A real admitted query is what publishes them, so this drives one through
/// the shared root and asserts exactly the four local memory and slot
/// series the emitter owns appear — and that no series claims a
/// cluster-wide quota or a delegated, leased, renewed, or overdrawn
/// allocation.
///
/// The three signals an operator diagnosing saturation actually needs are
/// driven rather than assumed: a governed refusal, `memory_used` rising
/// through the infallible path, and the selected-worker count of a real
/// Analytical cut. A registered-but-never-exercised series would look
/// identical to one that can no longer be produced.
///
/// # Panics
///
/// Panics when the fixture cannot admit a query or a series is missing,
/// unbounded, or forbidden.
#[test]
fn oracle_metrics_describe_only_local_capacity() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let (before_infallible, after_infallible) =
        metrics::with_local_recorder(&recorder, || drive_local_capacity_series(&recorder));
    let snapshot = recorder.snapshot();
    let expected = std::collections::BTreeSet::from([
        "bifrost_oracle_local_bytes{kind=\"memory_limit\"}",
        "bifrost_oracle_local_bytes{kind=\"memory_used\"}",
        "bifrost_oracle_local_slot_units{kind=\"limit\"}",
        "bifrost_oracle_local_slot_units{kind=\"used\"}",
    ]);
    let exported: std::collections::BTreeSet<&str> = snapshot
        .gauges
        .keys()
        .map(String::as_str)
        .filter(|series| {
            series.starts_with("bifrost_oracle_local_bytes{")
                || series.starts_with("bifrost_oracle_local_slot_units{")
        })
        .collect();
    assert_eq!(exported, expected, "exactly four local capacity series");
    assert!(
        snapshot.counters.keys().any(|series| {
            series.starts_with("bifrost_resource_acquisitions_total{")
                && series.contains("role=\"oracle\"")
                && series.contains("result=\"refused\"")
        }),
        "a governed memory refusal must be counted: {snapshot:?}"
    );
    assert!(
        after_infallible > before_infallible,
        "infallible growth must raise memory_used: {before_infallible} -> {after_infallible}"
    );
    let workers = snapshot
        .histograms
        .get("bifrost_oracle_selected_workers")
        .expect("an Analytical cut records its selected-worker count");
    assert_eq!(
        (workers.count, workers.max),
        (1, 2),
        "the cut selects exactly its two remote workers: {snapshot:?}"
    );
    // The released query returns every local unit it charged, so a stale
    // gauge would be indistinguishable from a leaked one.
    assert_eq!(
        snapshot
            .gauges
            .get("bifrost_oracle_local_slot_units{kind=\"used\"}"),
        Some(&0.0)
    );
    assert_eq!(
        snapshot
            .gauges
            .get("bifrost_oracle_local_bytes{kind=\"memory_used\"}"),
        Some(&0.0)
    );
    let families = snapshot
        .gauges
        .keys()
        .chain(snapshot.counters.keys())
        .chain(snapshot.histograms.keys());
    for series in families {
        for forbidden in ["delegated", "_lease", "renewal", "overdraft", "quota"] {
            assert!(
                !series.contains(forbidden),
                "series {series} names the removed {forbidden} model"
            );
        }
        // Bounded cardinality: the only labels this owner emits come from
        // closed domains, so no series may carry an identity value.
        for identity in ["tenant=", "query=", "node=", "table=", "path="] {
            assert!(
                !series.contains(identity),
                "series {series} carries the unbounded label {identity}"
            );
        }
    }
}

/// Oracle construction publishes every closed idle query, slot, and
/// Analytical in-flight gauge series.
///
/// The Analytical attempt and exchange gauges are registered at zero by the
/// same owner, so a scrape taken before any distributed work exists still
/// carries the series a terminal-cleanup alert compares against.
#[test]
fn oracle_telemetry_registers_closed_idle_gauges() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    OracleTelemetry::register();
    let expected = [
        "oracle_queries_active{class=\"interactive\"}",
        "oracle_queries_active{class=\"analytical\"}",
        "oracle_queries_queued{class=\"interactive\"}",
        "oracle_queries_queued{class=\"analytical\"}",
        "bifrost_oracle_analytical_attempts_active",
    ];
    let initial = recorder.snapshot();
    assert_eq!(initial.gauges.len(), expected.len());
    for series in expected {
        assert_eq!(initial.gauges.get(series), Some(&0.0), "{series}");
    }

    {
        for query_class in [QueryClass::Interactive, QueryClass::Analytical] {
            drop(OracleTelemetry::start_query(query_class));
        }
    }

    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .gauges
            .keys()
            .filter(|series| {
                series.starts_with("oracle_queries_active{")
                    || series.starts_with("oracle_queries_queued{")
            })
            .count(),
        4
    );
    for series in expected {
        assert_eq!(snapshot.gauges.get(series), Some(&0.0), "{series}");
    }
}

/// The active gauge counts admitted work only.
///
/// A query that is classified but never admitted leaves
/// `oracle_queries_active` untouched; an admitted query raises it once,
/// however often admission is reported, and its drop returns it to zero.
///
/// # Panics
///
/// Panics when a pre-admission query is counted as active or an admitted
/// query does not settle the gauge.
#[test]
fn oracle_active_gauge_counts_only_admitted_queries() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let active = "oracle_queries_active{class=\"interactive\"}";
    let waiting = OracleTelemetry::start_query(QueryClass::Interactive);
    assert_eq!(recorder.snapshot().gauges.get(active), None);
    drop(waiting);
    assert_eq!(recorder.snapshot().gauges.get(active), None);

    let mut admitted = OracleTelemetry::start_query(QueryClass::Interactive);
    admitted.admitted();
    admitted.admitted();
    assert_eq!(recorder.snapshot().gauges.get(active), Some(&1.0));
    drop(admitted);
    assert_eq!(recorder.snapshot().gauges.get(active), Some(&0.0));
}

/// Stream payload counters retain exact rows and Arrow IPC bytes for every
/// closed lifecycle outcome, including cancellation and client drop.
#[test]
fn oracle_stream_payload_metrics_close_each_outcome() {
    let recorder = wyrd_bench::BenchmarkRecorder::new();
    metrics::with_local_recorder(&recorder, || {
        for outcome in ["success", "failed"] {
            let mut query = OracleTelemetry::start_query(QueryClass::Analytical);
            query.start_stream();
            query.record_payload(0, 7);
            query.record_payload(3, 11);
            query.finish(outcome);
        }

        let mut cancelled = OracleTelemetry::start_query(QueryClass::Analytical);
        cancelled.start_stream();
        cancelled.record_payload(3, 18);
        cancelled
            .cancellation_marker()
            .store(true, Ordering::Release);
        drop(cancelled);

        let mut dropped = OracleTelemetry::start_query(QueryClass::Analytical);
        dropped.start_stream();
        dropped.record_payload(3, 18);
        drop(dropped);
    });

    let snapshot = recorder.snapshot();
    let rows = snapshot
        .counters
        .iter()
        .find(|(series, _)| series.as_str() == "oracle_query_rows_total{class=\"analytical\"}")
        .map(|(_, value)| *value)
        .unwrap_or_default();
    let bytes = snapshot
        .counters
        .iter()
        .find(|(series, _)| {
            series.as_str() == "oracle_query_bytes_returned_total{class=\"analytical\"}"
        })
        .map(|(_, value)| *value)
        .unwrap_or_default();
    assert_eq!(rows, 12);
    assert_eq!(bytes, 72);
}

/// Proves that `scoped_permission_digest`'s direct SHA-256 fast path
/// produces byte-identical digests to the canonical `serde_json` +
/// whitespace-normalized reference across empty, single-table, multi-table,
/// schema, and alternate-permission inputs.
///
/// # Panics
///
/// Panics if any digest differs by even one byte from the `serde_json`
/// reference implementation.
#[test]
fn scoped_permission_digest_matches_serde_json_reference() {
    let reference = |permission: &Permission, scopes: &[PermissionScope]| -> QueryAuditDigest {
        let mut rendered = scopes
            .iter()
            .map(|scope| serde_json::to_string(scope).expect("scope json"))
            .collect::<Vec<_>>();
        rendered.sort_unstable();
        let permission_json = serde_json::to_string(permission).expect("permission json");
        audit_digest(&format!("{permission_json}\n{}", rendered.join("\n")))
            .expect("reference digest")
    };

    let table_a = PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
        catalog: "bifrost".to_owned(),
        schema: "events".to_owned(),
        table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0001),
    }));
    let table_b = PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
        catalog: "bifrost".to_owned(),
        schema: "gateway".to_owned(),
        table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0002),
    }));
    let schema_scope = PermissionScope::Bifrost(BifrostPermissionScope::Schema(
        wyrd_runtime::BifrostSchemaScope {
            catalog: "bifrost".to_owned(),
            schema: "logs".to_owned(),
        },
    ));
    let escaped_table =
        PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
            catalog: "bi\"frost".to_owned(),
            schema: "with space".to_owned(),
            table_uid: uuid::Uuid::from_u128(0x0195_0000_0000_7000_8000_0000_0000_0003),
        }));

    let read = Permission::bifrost_query_read();
    let payload = Permission::gateway_payload_read();
    let cases: Vec<(&Permission, Vec<PermissionScope>)> = vec![
        (&read, vec![]),
        (&read, vec![table_a.clone()]),
        (&read, vec![table_b.clone(), table_a.clone()]),
        (&read, vec![schema_scope]),
        (&read, vec![escaped_table]),
        (&payload, vec![table_a]),
    ];

    for (permission, scopes) in cases {
        let actual =
            scoped_permission_digest(permission, &scopes).expect("scoped permission digest");
        let expected = reference(permission, &scopes);
        assert_eq!(
            actual, expected,
            "digest mismatch for permission={permission:?} scopes={scopes:?}"
        );
    }
}
