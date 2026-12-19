/// Owns deterministic Parquet bytes used by the terminal-owner hot test.
pub(in crate::oracle) struct HotCausalFixture {
    /// Temporary directory retaining the source file for the fixture lifetime.
    pub(in crate::oracle) _directory: tempfile::TempDir,
    /// Source location supplied to the production hot execution plan.
    pub(in crate::oracle) path: std::path::PathBuf,
    /// Arrow schema used to write and decode the source.
    pub(in crate::oracle) schema: SchemaRef,
    /// Serialized Parquet bytes returned by deterministic reader overrides.
    pub(in crate::oracle) bytes: bytes::Bytes,
}

/// The projection closure is the scan output, in that order, stably
/// deduplicated, and never empty.
///
/// Order is part of the contract, not an implementation detail: the
/// closure is hashed into the assignment-authority digest, so two
/// components deriving the same set in a different order would produce
/// different digests and refuse each other's assignments.
#[test]
fn projection_closure_order_is_stable() {
    let physical_schema = Schema::new(vec![
        Field::new("service_name", DataType::Utf8, true),
        Field::new("duration_ms", DataType::Int64, true),
        Field::new("event_time", DataType::Int64, true),
    ]);
    // Projection-closure order: requested scan output, stably deduplicated.
    let projection = vec![
        physical_schema.index_of("duration_ms").unwrap(),
        physical_schema.index_of("event_time").unwrap(),
        physical_schema.index_of("duration_ms").unwrap(),
    ];
    let closure = required_columns_closure(
        &scan_output_names(&physical_schema, Some(&projection)).expect("valid ordinals"),
        FIXTURE_TIME_COLUMN,
    );
    assert_eq!(
        closure,
        vec!["duration_ms".to_string(), "event_time".to_string()]
    );

    // A `None` projection closes over every table column.
    let full_closure = required_columns_closure(
        &scan_output_names(&physical_schema, None).expect("full projection"),
        FIXTURE_TIME_COLUMN,
    );
    assert_eq!(
        full_closure,
        vec![
            "service_name".to_string(),
            "duration_ms".to_string(),
            "event_time".to_string(),
        ]
    );

    // A `count(*)` scan requests no column, so its closure reads the
    // always-present time column rather than producing zero-column leaves.
    let count_closure = required_columns_closure(
        &scan_output_names(&physical_schema, Some(&Vec::new())).expect("empty projection"),
        FIXTURE_TIME_COLUMN,
    );
    assert_eq!(count_closure, vec!["event_time".to_string()]);
}

/// Only a missing pinned object is classified as a stale-object race; any
/// other storage failure keeps its outage classification.
///
/// This is the seam `iceberg_datafusion_error` uses to decide whether a
/// vanished Iceberg object is retryable state or a genuine backend failure,
/// so both the positive filesystem cause and a negative sibling cause are
/// pinned here.
#[test]
fn oracle_exec_detects_only_not_found_causes_in_an_error_chain() {
    let stale = std::io::Error::from(std::io::ErrorKind::NotFound);
    let outage = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

    assert!(error_chain_contains_not_found(&stale));
    assert!(!error_chain_contains_not_found(&outage));
    assert!(error_chain_contains_not_found(&OracleIcebergStaleObject {
        source: Box::new(std::io::Error::from(std::io::ErrorKind::NotFound)),
    }));
}

/// Rows written into one governed hot fixture for batch-shaping proofs.
///
/// Large enough that a floor-shaped session batch size yields many batches
/// and a maximum-shaped one yields a single batch, which is what separates
/// "reads at the admitted size" from "reads at a fixed constant".
const HOT_BATCH_FIXTURE_ROWS: i64 = 64;

/// Writes one Parquet source of [`HOT_BATCH_FIXTURE_ROWS`] rows in a single
/// row group, so batch counts depend only on the configured batch size.
///
/// # Panics
///
/// Panics when the fixture directory, file, or Parquet writer cannot be
/// created.
fn build_hot_batch_fixture() -> HotCausalFixture {
    let directory = tempfile::tempdir().expect("hot batch fixture directory");
    let path = directory.path().join("hot-batch.parquet");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(
            (0..HOT_BATCH_FIXTURE_ROWS).collect::<Vec<_>>(),
        )) as ArrayRef],
    )
    .expect("hot batch fixture batch");
    let mut writer = parquet::arrow::ArrowWriter::try_new(
        File::create(&path).expect("hot batch fixture file"),
        Arc::clone(&schema),
        Some(fixture_writer_properties(&[])),
    )
    .expect("hot batch fixture writer");
    writer.write(&batch).expect("hot batch fixture write");
    writer.close().expect("hot batch fixture close");
    let bytes = bytes::Bytes::from(std::fs::read(&path).expect("hot batch fixture bytes"));
    HotCausalFixture {
        _directory: directory,
        path,
        schema,
        bytes,
    }
}

/// A warehouse object that vanished after the cut was chosen fails the
/// scan with the typed stale marker, so the query can be retried against
/// a fresh snapshot instead of failing as an outage.
///
/// # Panics
/// Panics when the scan yields a row or fails without the stale marker.
#[tokio::test]
async fn vanished_warehouse_object_fails_as_stale() {
    let root = tempfile::tempdir().expect("stale fixture root");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let scan = fixture_hot_scan(
        root.path(),
        vec![split_file("vanished.parquet", 1024)],
        *FIXTURE_TENANT,
        &schema,
        &crate::resources::OracleSessionShape::for_test().config_options(),
    );
    let error = datafusion::physical_plan::common::collect(
        scan.execute(0, Arc::new(TaskContext::default()))
            .expect("stale fixture stream"),
    )
    .await
    .expect_err("a vanished object must not read");
    assert!(is_stale_iceberg_object_error(&error), "{error}");
}

/// Asserts admission changed no planning knob of the retained shape.
///
/// Admission supplies a runtime, a memory pool, and the execution-time
/// sort-merge reservation only, so target partitions, batch size, and
/// hash-join preference stay exactly as planned.
///
/// # Panics
///
/// Panics when any of those three knobs differs between the two configs.
fn assert_same_session_shape(
    planned: &datafusion::prelude::SessionConfig,
    executed: &datafusion::prelude::SessionConfig,
) {
    assert_eq!(executed.target_partitions(), planned.target_partitions());
    assert_eq!(executed.batch_size(), planned.batch_size());
    assert_eq!(
        executed.options().optimizer.prefer_hash_join,
        planned.options().optimizer.prefer_hash_join
    );
}

/// A whole retained root binds once and reads only its admitted task.
///
/// Split out of [`retained_plan_uses_admitted_task_context_only`] to keep
/// each half readable; it owns the sentinel planning runtime, the empty binding
/// set, and the planning-versus-execution config equality.
///
/// # Panics
///
/// Panics when planning reserves memory, when a mismatched binding is
/// accepted, when the admitted config drifts from the retained shape, or
/// when either pool fails to return to zero.
async fn assert_retained_root_binds_once() {
    // A whole retained root is planned on a sentinel planning runtime and
    // executed on a distinct admitted one. Planning must reach no row
    // source, and execution must charge the admitted pool alone.
    let tenant = wyrd_spec::DataTenantId::new_v7();
    let (provider, _live) = projection_closure_provider(tenant, None).await;

    let shape =
        crate::resources::OracleSessionShape::new(crate::resources::partitioning::ORACLE_MIN_TARGET_PARTITIONS);
    let lock = Arc::new(bifrost_execution::attempt::ExecutionAttemptLock::new());
    let retained_config = shape.session_config().with_extension(Arc::clone(&lock));
    let planning_pool = crate::resources::bounded_memory_pool(1024 * 1024 * 1024);
    let planning = session_with_bounded_pool(retained_config.clone(), Arc::clone(&planning_pool));
    let root = provider
        .scan(&planning.state(), None, &[], None)
        .await
        .expect("retained root plans on the planning session");
    drop(planning);
    assert_eq!(
        planning_pool.reserved(),
        0,
        "planning opens no row source and reserves nothing"
    );

    let bindings = OracleExecutionBindings::new(OracleExecutionBindingInputs {
        grant: crate::oracle::bindings::OracleExecutionGrant::for_test(QueryClass::Interactive),
        live: None,
        degraded: Arc::default(),
    });
    assert!(
        lock.set(bindings.into_attempt().0).is_ok(),
        "a fresh lock binds once"
    );

    let admitted_pool = crate::resources::bounded_memory_pool(1024 * 1024 * 1024);
    let admitted = session_with_bounded_pool(retained_config.clone(), Arc::clone(&admitted_pool));
    let task = admitted.task_ctx();

    assert_same_session_shape(&retained_config, task.session_config());

    let executed = datafusion::physical_plan::collect(Arc::clone(&root), Arc::clone(&task))
        .await
        .expect("the retained root executes on the admitted task");
    assert_eq!(
        executed
            .iter()
            .map(arrow::array::RecordBatch::num_rows)
            .sum::<usize>(),
        0,
        "the unpublished fixture table has no rows"
    );
    assert_eq!(planning_pool.reserved(), 0, "row IO never touches planning");
    assert_eq!(admitted_pool.reserved(), 0, "settlement returns every byte");

    assert_unbound_live_root_refuses(tenant, &shape).await;
    drop(root);
}

/// Builds a `DataFusion` session bound to `config` and an explicit bounded
/// memory pool.
///
/// # Panics
///
/// Panics if the `RuntimeEnv` cannot be constructed.
fn session_with_bounded_pool(
    config: datafusion::prelude::SessionConfig,
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> datafusion::execution::context::SessionContext {
    let runtime = Arc::new(
        datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
            .with_memory_pool(pool)
            .build()
            .expect("bounded test runtime"),
    );
    datafusion::execution::context::SessionContext::new_with_state(
        datafusion::execution::session_state::SessionStateBuilder::new()
            .with_default_features()
            .with_config(config)
            .with_runtime_env(runtime)
            .build(),
    )
}

/// Asserts that a retained root with a governed live leaf refuses execution
/// when run on a session carrying no execution lock.
///
/// # Panics
///
/// Panics if the second root fails to plan or executes without error.
async fn assert_unbound_live_root_refuses(
    tenant: wyrd_spec::DataTenantId,
    shape: &crate::resources::OracleSessionShape,
) {
    let (live_provider, _live) =
        projection_closure_provider(tenant, Some(one_live_route(tenant))).await;
    let unbound_session =
        datafusion::execution::context::SessionContext::new_with_config(shape.session_config());
    let unbound_root = live_provider
        .scan(&unbound_session.state(), None, &[], None)
        .await
        .expect("a second root plans");
    assert!(
        datafusion::physical_plan::collect(unbound_root, unbound_session.task_ctx())
            .await
            .is_err(),
        "an unbound session cannot execute a retained root"
    );
}

/// Builds one pinned, snapshot-free Iceberg table over the closure fixture
/// schema, backed entirely by in-memory storage.
///
/// The table carries no snapshot, so no leaf in this fixture ever reaches
/// object storage; it exists only to give `OracleTableProvider` the exact
/// complete physical schema the projection closure is derived from.
///
/// # Panics
/// Panics if the fixture schema, metadata, or table cannot be constructed,
/// which would mean the fixture no longer has the shape the owner asserts.
pub(in crate::oracle) fn projection_fixture_table() -> iceberg::table::Table {
    use iceberg::spec::TableMetadataBuilder;
    use iceberg::spec::{
        FormatVersion, NestedField, PrimitiveType, Schema as IcebergSchema, SortOrder,
        Type as IcebergType, UnboundPartitionSpec,
    };
    use iceberg::{TableIdent, io::FileIO};

    let optional = |id: i32, name: &str, kind: PrimitiveType| {
        Arc::new(NestedField::optional(
            id,
            name,
            IcebergType::Primitive(kind),
        ))
    };
    let schema = IcebergSchema::builder()
        .with_fields(vec![
            optional(1, "unused_payload", PrimitiveType::String),
            optional(2, "duration_ms", PrimitiveType::Long),
            optional(3, "status_code", PrimitiveType::String),
            Arc::new(NestedField::required(
                4,
                FIXTURE_TIME_COLUMN,
                IcebergType::Primitive(PrimitiveType::Timestamptz),
            )),
        ])
        .build()
        .expect("fixture Iceberg schema");
    let metadata = TableMetadataBuilder::new(
        schema,
        UnboundPartitionSpec::builder()
            .add_partition_field(
                4,
                format!("{FIXTURE_TIME_COLUMN}_hour"),
                iceberg::spec::Transform::Hour,
            )
            .expect("fixture hour partition field")
            .build(),
        SortOrder::unsorted_order(),
        "memory:///projection-fixture".to_owned(),
        FormatVersion::V2,
        HashMap::new(),
    )
    .expect("fixture table metadata builder")
    .build()
    .expect("fixture table metadata")
    .metadata;
    iceberg::table::Table::builder()
        .file_io(FileIO::new_with_memory())
        .metadata(metadata)
        .identifier(TableIdent::from_strs(["traces", "spans"]).expect("fixture identifier"))
        .runtime(iceberg::Runtime::current())
        .build()
        .expect("pinned fixture table")
}

/// Returns every union child's field names, in child and field order.
///
/// # Panics
/// Panics if `plan` is not the `UnionExec` the fixture builds.
fn union_child_column_names(plan: &Arc<dyn ExecutionPlan>) -> Vec<Vec<String>> {
    plan.downcast_ref::<UnionExec>()
        .expect("scan builds a union over its disjoint leaves")
        .children()
        .into_iter()
        .map(|child| {
            child
                .schema()
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect()
        })
        .collect()
}

/// Returns one plan's output field names in order.
fn column_names(plan: &Arc<dyn ExecutionPlan>) -> Vec<String> {
    plan.schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
}

/// Builds the pinned wide-table provider the closure owner scans.
///
/// The table partitions hourly on [`FIXTURE_TIME_COLUMN`], as every
/// Bifrost table partitions on its time column. The live batch carries the
/// full four-column physical schema — `unused_payload`, `duration_ms`,
/// `status_code`, and the time column — with one
/// `STATUS_CODE_ERROR` row and one `STATUS_CODE_OK` row, read as `tenant`. Keeping fixture construction here leaves the owning test to
/// assert only closure behavior.
///
/// # Panics
/// Panics if the authorization context, fixture batch, or provider cannot
/// be constructed, since none of those are the behavior under test.
async fn projection_closure_provider(
    tenant: wyrd_spec::DataTenantId,
    live_routes: Option<crate::oracle::live::LiveTableRoutes>,
) -> (OracleTableProvider, RecordBatch) {
    let principal = Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        wyrd_runtime::PrincipalKind::User,
        tenant,
        PermissionSet::default(),
    );
    let context = AuthorizedQueryContext::try_new(
        principal,
        tenant,
        RequestId::now_v7(),
        None,
        AuthMethod::Internal,
        wyrd_runtime::Permission::bifrost_query_read(),
    )
    .expect("query context");
    let live_schema = Arc::new(Schema::new(vec![
        Field::new("unused_payload", DataType::Utf8, true),
        Field::new("duration_ms", DataType::Int64, true),
        Field::new("status_code", DataType::Utf8, true),
        Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
            false,
        ),
    ]));
    let live = RecordBatch::try_new(
        Arc::clone(&live_schema),
        vec![
            Arc::new(StringArray::from(vec!["wide-a", "wide-b"])) as ArrayRef,
            Arc::new(Int64Array::from(vec![41_i64, 97_i64])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                "STATUS_CODE_ERROR",
                "STATUS_CODE_OK",
            ])) as ArrayRef,
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_700_000_000_000_000_i64; 2])
                    .with_timezone("+00:00"),
            ) as ArrayRef,
        ],
    )
    .expect("live fixture batch");
    let provider = OracleTableProvider::try_new(OracleTableInputs {
        table: projection_fixture_table(),
        cached_snapshot: None,
        objects: fixture_objects(),
        hot_files: Vec::new(),
        context,
        table_name: "bifrost.traces.spans".to_owned(),
        live: live_routes,
    })
    .await
    .expect("pinned fixture provider");
    (provider, live)
}

/// Builds one live Scribe route over the closure fixture's table.
///
/// The route is only planned, never dialed: the closure owner substitutes
/// the live leaf with the fixture rows before execution.
///
/// # Panics
///
/// Panics if the fixed hour boundary is rejected, which is a fixture bug.
pub(in crate::oracle) fn one_live_route(tenant: DataTenantId) -> LiveTableRoutes {
    let binding = wyrd_spec::vala::api::TenantTableBinding {
        tenant_id: tenant,
        namespace: "traces".to_owned(),
        table: "spans".to_owned(),
    };
    LiveTableRoutes {
        captures: crate::oracle::live::LiveCaptures::none_for_test(binding.clone()),
        binding,
        routes: vec![crate::oracle::live::LiveScribeRoute {
            node_id: wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()),
            writer_epoch: 1,
            endpoint: "https://scribe.internal".to_owned(),
            time_partition: wyrd_spec::vala::api::TimePartitionWire::new(
                wyrd_spec::vala::api::TimeGranularityWire::Hour,
                chrono::DateTime::from_timestamp_micros(1_787_493_600_000_000).expect("instant"),
            )
            .expect("hour boundary"),
            bytes: 0,
            capture_id: uuid::Uuid::nil(),
        }],
    }
}

/// One leader-owned closure governs every leaf, the placeholder, and the
/// result.
///
/// This is the production Interactive leader path for
/// `SELECT duration_ms FROM ... WHERE status_code = 'STATUS_CODE_ERROR'`.
/// The scan is asked for the output column and the predicate column,
/// `[duration_ms, status_code]`; it applies no predicate itself, which
/// `DataFusion`'s pushdown places later. `unused_payload` is requested by
/// nobody and must not appear in any leaf; the provider returns every row.
///
/// # Panics
/// Panics if provider construction, scan planning, or execution violates
/// the closure contract this owner pins.
/// A batch is projected to the pinned schema by name whether its fields
/// already sit at their pinned positions or not.
///
/// The positional match is taken only when the field at a position has
/// the pinned name; a reordered batch falls back to the name lookup, and a
/// missing field is still refused.
///
/// # Panics
///
/// Panics if a fixture batch cannot be built or a projection picks a
/// column other than the one its name names.
#[test]
fn project_batch_matches_positions_then_names() {
    let pinned = Arc::new(Schema::new(vec![
        Field::new("duration_ms", DataType::Int64, true),
        Field::new("status_code", DataType::Utf8, true),
    ]));
    let durations = Arc::new(Int64Array::from(vec![41_i64])) as ArrayRef;
    let statuses = Arc::new(StringArray::from(vec!["STATUS_CODE_OK"])) as ArrayRef;
    let ordered = RecordBatch::try_new(
        Arc::clone(&pinned),
        vec![Arc::clone(&durations), Arc::clone(&statuses)],
    )
    .expect("ordered batch");
    let reordered = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("status_code", DataType::Utf8, true),
            Field::new("duration_ms", DataType::Int64, true),
        ])),
        vec![Arc::clone(&statuses), Arc::clone(&durations)],
    )
    .expect("reordered batch");
    for batch in [&ordered, &reordered] {
        let projected = project_batch(batch, Arc::clone(&pinned)).expect("projects");
        assert_eq!(projected.schema(), pinned);
        assert!(Arc::ptr_eq(projected.column(0), &durations));
        assert!(Arc::ptr_eq(projected.column(1), &statuses));
    }
    let missing = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "duration_ms",
            DataType::Int64,
            true,
        )])),
        vec![durations],
    )
    .expect("narrow batch");
    assert!(project_batch(&missing, pinned).is_err());
}

/// Sizing and the physical scan share one file plan per pushed filters.
///
/// A second plan under the same filters returns the memoized plan rather
/// than listing, pruning, and looking footers up again; different filters
/// plan afresh and replace it.
///
/// # Panics
///
/// Panics if the fixture provider cannot plan its files or the memo is
/// not reused exactly when the filters match.
#[tokio::test]
async fn planned_files_are_reused_for_the_same_pushed_filters() {
    use datafusion::execution::context::SessionContext;
    use datafusion::logical_expr::{col, lit};

    let (provider, _) = projection_closure_provider(DataTenantId::new_v7(), None).await;
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let error = [col("status_code").eq(lit("STATUS_CODE_ERROR"))];
    let first = provider
        .planned_files(&session, &error)
        .await
        .expect("first plan");
    let again = provider
        .planned_files(&session, &error)
        .await
        .expect("same filters plan");
    assert!(Arc::ptr_eq(&first, &again));
    let ok = [col("status_code").eq(lit("STATUS_CODE_OK"))];
    let other = provider
        .planned_files(&session, &ok)
        .await
        .expect("other filters plan");
    assert!(!Arc::ptr_eq(&first, &other));
}

#[tokio::test]
async fn projected_leaf_union_outputs_the_requested_closure() {
    use datafusion::execution::context::SessionContext;
    use datafusion::logical_expr::{col, lit};
    use datafusion::physical_plan::collect;

    let tenant = wyrd_spec::DataTenantId::new_v7();
    let (provider, live) = projection_closure_provider(tenant, Some(one_live_route(tenant))).await;

    let public = provider.schema();
    let projection = vec![
        public.index_of("duration_ms").expect("public duration_ms"),
        public.index_of("status_code").expect("public status_code"),
    ];
    let predicate = col("status_code").eq(lit("STATUS_CODE_ERROR"));
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let plan = provider
        .scan(&session, Some(&projection), &[predicate], None)
        .await
        .expect("closure scan plans");

    // The requested columns are the closure, so the source union is the
    // scan itself, with no projection above it.
    let union = Arc::clone(&plan);
    assert!(union.downcast_ref::<UnionExec>().is_some());
    let closure = vec!["duration_ms".to_string(), "status_code".to_string()];
    assert_eq!(column_names(&union), closure);

    // Every union child — the published Iceberg leaf and the live Scribe
    // leaf alike — exposes exactly the closure, in closure order.
    let children = union_child_column_names(&union);
    assert_eq!(children.len(), 2, "published and live leaves both planned");
    for child in &children {
        assert_eq!(child, &closure);
    }

    // One ERROR row and one OK row in, both out. The
    // live leaf's peer stream is substituted by its rows, projected onto
    // the same closure the leaf planned.
    let plan = plan
        .transform_up(|node| {
            if node
                .downcast_ref::<super::super::live::LiveScribeExec>()
                .is_none()
            {
                return Ok(datafusion::common::tree_node::Transformed::no(node));
            }
            OracleTableProvider::projected_memory_source(
                std::slice::from_ref(&live),
                &node.schema(),
            )
            .map(datafusion::common::tree_node::Transformed::yes)
        })
        .expect("live leaf substitutes")
        .data;
    let rows = collect(
        plan,
        crate::oracle::bindings::bind_test_session(
            crate::resources::OracleSessionShape::for_test().session_config(),
            crate::resources::bounded_memory_pool(64 * 1024 * 1024),
            crate::oracle::bindings::OracleExecutionGrant::for_test(QueryClass::Interactive),
        ),
    )
    .await
    .expect("closure plan executes");
    let durations = rows
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("result preserves duration_ms as Int64")
                .iter()
                .flatten()
        })
        .collect::<Vec<_>>();
    assert_eq!(durations, vec![41_i64, 97_i64]);
}

/// The physical root type alone decides the admitted query class.
///
/// Revision 6 removed every pre-planning classifier: a normal `DataFusion`
/// root is Interactive, and only the exact `DistributedExec` root the
/// pinned distributed planner returns is Analytical. Both roots asserted
/// here come from real planning — the ordinary one from `DataFusion`'s own
/// planner and the distributed one from the pinned planner — so the
/// assertion covers exactly the value production derives its class from.
/// Cut, attempt, build-count, terminal, and ownership behavior belong to
/// the public routing journey and are deliberately absent here.
///
/// # Panics
///
/// Panics when either statement cannot be lowered, or when the pinned
/// planner returns no `DistributedExec` root for the grouped fixture.
#[tokio::test]
async fn physical_root_alone_selects_query_class() {
    let ordinary_root = build_grouped_root_fixture(false).await;
    assert!(
        ordinary_root
            .downcast_ref::<datafusion_distributed::DistributedExec>()
            .is_none(),
        "the ordinary planner must not return a distributed root"
    );
    assert_eq!(
        query_class_for_root(ordinary_root.as_ref()),
        QueryClass::Interactive
    );

    let distributed_root = build_grouped_root_fixture(true).await;
    assert!(
        distributed_root
            .downcast_ref::<datafusion_distributed::DistributedExec>()
            .is_some(),
        "the pinned planner must return a distributed root for the grouped fixture"
    );
    assert_eq!(
        query_class_for_root(distributed_root.as_ref()),
        QueryClass::Analytical
    );

    // A distributed subtree that is not the exact root stays Interactive:
    // the class is read from the root alone, never from the tree beneath it.
    let wrapped: Arc<dyn ExecutionPlan> = Arc::new(
        datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec::new(Arc::clone(
            &distributed_root,
        )),
    );
    assert_eq!(
        query_class_for_root(wrapped.as_ref()),
        QueryClass::Interactive
    );
}

/// Builds the grouped `SELECT key, sum(value) FROM rows GROUP BY key`
/// physical root using either the ordinary or distributed `DataFusion`
/// planner.
///
/// # Panics
///
/// Panics when the fixture batches, table registration, or physical plan
/// cannot be built.
async fn build_grouped_root_fixture(distributed: bool) -> Arc<dyn ExecutionPlan> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("key", DataType::Int64, false),
        Field::new("value", DataType::Int64, false),
    ]));
    let batch = |offset: i64| {
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(vec![offset, offset + 1])) as ArrayRef,
                Arc::new(Int64Array::from(vec![offset * 10, offset * 20])) as ArrayRef,
            ],
        )
        .expect("root-class fixture batch")
    };
    let partitions = vec![vec![batch(0)], vec![batch(2)]];
    let session = if distributed {
        let mut config = crate::resources::OracleSessionShape::for_test().session_config();
        datafusion_distributed::DistributedExt::set_distributed_worker_resolver(
            &mut config,
            RootClassWorkers,
        );
        datafusion_distributed::DistributedExt::set_distributed_desired_task_count_handler(
            &mut config,
            RootClassTaskCount,
        );
        let state = <datafusion::execution::session_state::SessionStateBuilder as datafusion_distributed::SessionStateBuilderExt>::with_distributed_planner(
            datafusion::execution::session_state::SessionStateBuilder::new()
                .with_default_features()
                .with_config(config),
        )
        .build();
        datafusion::prelude::SessionContext::new_with_state(state)
    } else {
        datafusion::prelude::SessionContext::new()
    };
    session
        .register_table(
            "rows",
            Arc::new(
                datafusion::datasource::MemTable::try_new(Arc::clone(&schema), partitions)
                    .expect("grouped fixture provider"),
            ),
        )
        .expect("register grouped fixture");
    session
        .sql("SELECT key, sum(value) FROM rows GROUP BY key")
        .await
        .expect("lower grouped statement")
        .create_physical_plan()
        .await
        .expect("build grouped physical root")
}

/// Scan stats count each planned file once, distributed or not.
///
/// Two Parquet files are planned as a plain scan by `DataFusion`'s own
/// planner and as a GROUP BY by the pinned distributed planner, which
/// byte-splits them into per-task ranges. Both counts must equal the two
/// files: neither a split nor a network boundary, which returns its stage
/// plan as a child, may count one file twice. The distributed root
/// retains no local metric set: its bytes and pruning come only from the
/// followers' aggregate.
///
/// # Panics
///
/// Panics when a fixture file cannot be written, either statement cannot
/// be planned, or the pinned planner returns no `DistributedExec` root.
#[tokio::test]
async fn distributed_scan_stats_count_each_file_once() {
    let directory = tempfile::tempdir().expect("range fixture directory");
    let schema: SchemaRef = Arc::new(Schema::new(vec![Field::new("key", DataType::Int64, false)]));
    write_split_fixture(&directory.path().join("a.parquet"), &schema, &[1, 2]);
    write_split_fixture(&directory.path().join("b.parquet"), &schema, &[2, 3]);
    let location = directory.path().to_str().expect("utf-8 fixture path");
    let mut config = crate::resources::OracleSessionShape::for_test().session_config();

    let ordinary = datafusion::prelude::SessionContext::new_with_config(config.clone());
    ordinary
        .register_parquet(
            "rows",
            location,
            datafusion::prelude::ParquetReadOptions::default(),
        )
        .await
        .expect("register ordinary fixture");
    let plain = ordinary
        .sql("SELECT key FROM rows")
        .await
        .expect("lower plain scan")
        .create_physical_plan()
        .await
        .expect("build plain scan");

    datafusion_distributed::DistributedExt::set_distributed_worker_resolver(
        &mut config,
        RootClassWorkers,
    );
    datafusion_distributed::DistributedExt::set_distributed_desired_task_count_handler(
        &mut config,
        RootClassTaskCount,
    );
    let state = <datafusion::execution::session_state::SessionStateBuilder as datafusion_distributed::SessionStateBuilderExt>::with_distributed_planner(
        datafusion::execution::session_state::SessionStateBuilder::new()
            .with_default_features()
            .with_config(config),
    )
    .build();
    let distributed = datafusion::prelude::SessionContext::new_with_state(state);
    distributed
        .register_parquet(
            "rows",
            location,
            datafusion::prelude::ParquetReadOptions::default(),
        )
        .await
        .expect("register distributed fixture");
    let grouped = distributed
        .sql("SELECT key, count(*) FROM rows GROUP BY key")
        .await
        .expect("lower grouped scan")
        .create_physical_plan()
        .await
        .expect("build grouped scan");
    assert_eq!(
        query_class_for_root(grouped.as_ref()),
        QueryClass::Analytical
    );

    let plain = OracleQueryScanStats::from_plan(plain.as_ref());
    let grouped = OracleQueryScanStats::from_plan(grouped.as_ref());
    assert_eq!(plain.files_scanned, 2);
    assert_eq!(grouped.files_scanned, 2);
    assert_eq!(plain.physical_metrics.len(), 1);
    assert!(grouped.physical_metrics.is_empty());
}

/// Forces every leaf stage of the root-class fixture onto two tasks.
///
/// The pinned planner elides a boundary it judges unnecessary, and a two-row
/// in-memory table is always judged unnecessary. Oracle's production planner
/// answers this same handler from the frozen cut rather than from scanned
/// bytes, so answering it here plans the shape production plans instead of
/// forcing an outcome the planner would otherwise refuse.
#[derive(Debug)]
struct RootClassTaskCount;

#[async_trait::async_trait]
impl datafusion_distributed::DesiredTaskCountHandler for RootClassTaskCount {
    /// Requests two tasks for every leaf node and defers on inner nodes.
    ///
    /// # Errors
    ///
    /// Never fails: the count is a constant.
    async fn handle(
        &self,
        ev: datafusion_distributed::DesiredTaskCountEvent<'_>,
    ) -> Option<DataFusionResult<datafusion_distributed::DesiredTaskCountEventResponse>> {
        if ev.plan.children().is_empty() {
            Some(Ok(
                datafusion_distributed::DesiredTaskCountEventResponse::desired(2),
            ))
        } else {
            None
        }
    }
}

/// Frozen worker set the root-class fixture plans its distributed root over.
#[derive(Debug)]
struct RootClassWorkers;

impl datafusion_distributed::WorkerResolver for RootClassWorkers {
    /// Returns two fixed peers so the pinned planner may form a real stage.
    ///
    /// # Errors
    ///
    /// Never fails: both URLs are constant and already valid.
    fn get_urls(&self) -> DataFusionResult<Vec<url::Url>> {
        Ok(vec![
            url::Url::parse("http://worker-0.invalid:50051").expect("fixture worker URL"),
            url::Url::parse("http://worker-1.invalid:50051").expect("fixture worker URL"),
        ])
    }
}

/// Container bounds on a nanosecond time column are injected as
/// nanosecond scalars spanning the whole microsecond interval.
///
/// # Panics
///
/// Panics when the injected bounds are not the widened nanosecond
/// interval in the column's own zone.
#[test]
fn nanosecond_time_bounds_cover_the_microsecond_interval() {
    use datafusion::scalar::ScalarValue;
    let zone: Option<Arc<str>> = Some("+00:00".into());
    let schema = Schema::new(vec![arrow::datatypes::Field::new(
        FIXTURE_TIME_COLUMN,
        DataType::Timestamp(TimeUnit::Nanosecond, zone.clone()),
        false,
    )]);
    let mut statistics = Statistics::new_unknown(&schema);
    set_time_bounds(&mut statistics, &schema, FIXTURE_TIME_COLUMN, 1, 2);
    let column = &statistics.column_statistics[0];
    assert_eq!(
        column.min_value,
        Precision::Exact(ScalarValue::TimestampNanosecond(Some(1_000), zone.clone()))
    );
    assert_eq!(
        column.max_value,
        Precision::Exact(ScalarValue::TimestampNanosecond(Some(2_999), zone))
    );
}

/// An object reader over fixed bytes that records every range batch it
/// is asked for.
struct RecordingReader {
    /// The object's bytes.
    data: Bytes,
    /// Each batch of ranges read, in call order.
    reads: Arc<std::sync::Mutex<Vec<Vec<Range<u64>>>>>,
}

impl RecordingReader {
    /// Records `ranges` and returns their bytes.
    ///
    /// # Panics
    ///
    /// Panics if the record's lock is poisoned or a range is outside the data.
    fn read(&self, ranges: Vec<Range<u64>>) -> Vec<Bytes> {
        let bytes = ranges
            .iter()
            .map(|range| {
                self.data.slice(
                    usize::try_from(range.start).expect("in range")
                        ..usize::try_from(range.end).expect("in range"),
                )
            })
            .collect();
        self.reads.lock().expect("unpoisoned").push(ranges);
        bytes
    }
}

impl AsyncFileReader for RecordingReader {
    /// Reads one recorded range.
    ///
    /// # Errors
    ///
    /// Never fails.
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        let mut bytes = self.read(vec![range]);
        futures_util::future::ready(Ok(bytes.remove(0))).boxed()
    }

    /// Reads one recorded batch of ranges.
    ///
    /// # Errors
    ///
    /// Never fails.
    fn get_byte_ranges(
        &mut self,
        ranges: Vec<Range<u64>>,
    ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
        futures_util::future::ready(Ok(self.read(ranges))).boxed()
    }

    /// Has no footer.
    ///
    /// # Errors
    ///
    /// Always fails.
    fn get_metadata<'a>(
        &'a mut self,
        _options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        futures_util::future::ready(Err(ParquetError::General("no footer".to_owned()))).boxed()
    }
}

/// Proves a warehouse reader serves cached ranges without a store read,
/// reads only the uncached ones of a batch together, and returns every
/// range's bytes in request order.
///
/// # Panics
///
/// Panics when a cached range reaches the store, an uncached one does
/// not, or a range's bytes differ from the object's.
#[tokio::test]
async fn warehouse_reads_serve_cached_ranges_and_read_only_the_rest() {
    let data = Bytes::from_static(b"0123456789abcdef");
    let path = object_store::path::Path::from("tenant/spans/a.parquet");
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    store
        .put(&path, data.clone().into())
        .await
        .expect("the object is stored");
    let cache = Arc::new(RangeCache::new(
        1 << 20,
        crate::resources::OracleResources::for_test().metadata(),
    ));
    let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader = |scanned: &Count| TenantParquetReader {
        inner: Box::new(RecordingReader {
            data: data.clone(),
            reads: Arc::clone(&reads),
        }),
        tenant: DataTenantId::new_v7(),
        ranges: Some(CachedRanges {
            cache: Arc::clone(&cache),
            store: Arc::clone(&store),
            path: path.clone(),
            scanned: scanned.clone(),
            present: false,
        }),
    };
    let scanned = Count::new();
    let mut first = reader(&scanned);
    let read = first
        .get_byte_ranges(vec![0..4, 8..12])
        .await
        .expect("the first read succeeds");
    assert_eq!(read, [data.slice(0..4), data.slice(8..12)]);
    let read = first
        .get_byte_ranges(vec![0..4, 4..8, 8..12])
        .await
        .expect("the second read succeeds");
    assert_eq!(
        read,
        [data.slice(0..4), data.slice(4..8), data.slice(8..12)]
    );
    assert_eq!(
        first.get_bytes(4..8).await.expect("a cached read succeeds"),
        data.slice(4..8)
    );
    assert_eq!(
        *reads.lock().expect("unpoisoned"),
        [vec![0..4, 8..12], std::iter::once(4..8).collect()],
        "only uncached ranges reach the store"
    );
    assert_eq!(scanned.value(), 12, "cache hits count as scanned bytes");

    store.delete(&path).await.expect("the object is removed");
    let error = reader(&Count::new())
        .get_bytes(0..4)
        .await
        .expect_err("a vanished object is not answered from the cache");
    assert!(
        matches!(&error, ParquetError::External(source) if source.is::<OracleIcebergStaleObject>()),
        "a vanished object fails as stale: {error}"
    );
}

/// `vortex_scan_concurrency` returns `1` whenever DataFusion's byte-range
/// repartitioning already fans out across `effective_partitions` (avoiding
/// 2×–4× pipeline over-subscription on compacted files), and enables
/// bounded intra-file concurrency only when files stay unsplit below
/// `repartition_file_min_size` without oversubscribing `effective_partitions`.
///
/// # Panics
///
/// Panics if any concurrency expectation fails.
#[test]
fn vortex_scan_concurrency_avoids_oversubscription_on_repartitioned_scans() {
    let make_files = |count: usize, size_bytes: usize| -> Vec<HotFileSource> {
        (0..count)
            .map(|idx| HotFileSource {
                location: format!("tenant/hits/part-{idx}.vortex"),
                size_bytes,
                row_count: None,
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            })
            .collect()
    };
    let min_split = 10 * 1024 * 1024; // DataFusion default 10 MiB

    // 7 compacted 2 GiB files on 16 cores: FileScanConfig::repartitioned
    // already splits into 16 partitions, so intra-file concurrency must be 1.
    let compacted_7 = make_files(7, 2 * 1024 * 1024 * 1024);
    assert_eq!(vortex_scan_concurrency(&compacted_7, 16, min_split), 1);

    // Single 2 GiB file on 16 cores: also split across 16 partitions.
    let single_2gib = make_files(1, 2 * 1024 * 1024 * 1024);
    assert_eq!(vortex_scan_concurrency(&single_2gib, 16, min_split), 1);

    // Many small files >= effective_partitions: already 1:1 with partitions.
    let many_small = make_files(16, 256 * 1024);
    assert_eq!(vortex_scan_concurrency(&many_small, 16, min_split), 1);

    // Single small file with 1 effective partition: 1.
    let single_small = make_files(1, 256 * 1024);
    assert_eq!(vortex_scan_concurrency(&single_small, 1, min_split), 1);

    // Below repartition_file_min_size with more effective partitions than
    // files: DataFusion keeps 1 partition per file, so bounded intra-file
    // concurrency (1..=4) fills unused cores without oversubscribing.
    assert_eq!(vortex_scan_concurrency(&single_small, 4, min_split), 4);
    let two_small = make_files(2, 256 * 1024);
    assert_eq!(vortex_scan_concurrency(&two_small, 4, min_split), 2);
    // 3 small files on 4 effective partitions: 4 / 3 == 1, avoiding 6
    // oversubscribed pipelines.
    let three_small = make_files(3, 256 * 1024);
    assert_eq!(vortex_scan_concurrency(&three_small, 4, min_split), 1);
    assert_eq!(vortex_scan_concurrency(&[], 16, min_split), 1);
}

/// `should_admit_range_cache_writes` gates `RangeCache` admission on
/// projected compressed segment bytes and admits selective filtered scans
/// whose filter-referenced columns fit within `cache_limit_bytes`.
///
/// # Panics
///
/// Panics if any `RangeCache` write-gate assertion fails.
#[test]
fn should_admit_range_cache_writes_respects_projected_and_filter_column_budgets() {
    let limit_4gib = 4 * 1024 * 1024 * 1024;
    assert!(should_admit_range_cache_writes(0, None, limit_4gib));
    assert!(should_admit_range_cache_writes(
        2 * 1024 * 1024 * 1024,
        None,
        limit_4gib
    ));
    assert!(should_admit_range_cache_writes(
        limit_4gib, None, limit_4gib
    ));
    // Unfiltered scan exceeding limit is rejected.
    assert!(!should_admit_range_cache_writes(
        limit_4gib + 1,
        None,
        limit_4gib
    ));
    // Filtered scan whose total projected bytes exceed limit, but whose
    // filter-referenced columns fit within limit, is admitted.
    assert!(should_admit_range_cache_writes(
        limit_4gib + 1,
        Some(limit_4gib / 4),
        limit_4gib
    ));
    assert!(should_admit_range_cache_writes(
        limit_4gib * 2,
        Some(limit_4gib),
        limit_4gib
    ));
    // Filtered scan whose filter-referenced columns also exceed limit is rejected.
    assert!(!should_admit_range_cache_writes(
        limit_4gib * 2,
        Some(limit_4gib + 1),
        limit_4gib
    ));

    // Constant predicate with no column references produces None so it
    // never bypasses the unfiltered ceiling.
    let schema = Schema::new(vec![
        arrow::datatypes::Field::new("Title", arrow::datatypes::DataType::Utf8, false),
        arrow::datatypes::Field::new("URL", arrow::datatypes::DataType::Utf8, false),
    ]);
    assert!(filter_referenced_schema(&[], &schema, &schema).is_none());
    assert!(filter_referenced_schema(&[lit(true)], &schema, &schema).is_none());
    let filter_schema = filter_referenced_schema(
        &[datafusion::prelude::ident("Title").eq(lit("abc"))],
        &schema,
        &schema,
    )
    .expect("column-referencing filter must yield a filter schema");
    assert_eq!(filter_schema.fields().len(), 1);
    assert_eq!(filter_schema.field(0).name(), "Title");
}
