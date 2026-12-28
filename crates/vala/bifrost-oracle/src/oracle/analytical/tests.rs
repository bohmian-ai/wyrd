use std::sync::atomic::{AtomicUsize, Ordering};

/// A query's planning session optimizes its logical plan under the
/// distributed planner's own settings, so an uncorrelated scalar subquery
/// is already a join when the distributed planner builds the root.
///
/// The distributed planner disables physical uncorrelated scalar
/// subqueries; a logical plan optimized under any other setting keeps the
/// subquery, and the planner then refuses to build it.
///
/// # Panics
///
/// Panics if the logical plan keeps the subquery or the root does not
/// build.
#[tokio::test]
async fn the_planning_session_rewrites_scalar_subqueries_before_the_distributed_build() {
    let fixture = GraphFixture::new(Utc::now());
    let handle = fixture.execution_handle();
    let planning = SessionContext::new_with_state(
        handle
            .planning_state(SessionContext::new().state())
            .expect("the planning state composes"),
    );
    let (schema, batch) = fixture_batch();
    planning
        .register_table(
            "events",
            Arc::new(
                datafusion::datasource::MemTable::try_new(schema, vec![vec![batch]])
                    .expect("the table builds"),
            ),
        )
        .expect("the table registers");
    let logical = planning
        .sql("SELECT value FROM events WHERE value = (SELECT max(value) FROM events)")
        .await
        .expect("the statement plans")
        .into_optimized_plan()
        .expect("the plan optimizes");
    assert!(
        !logical.display_indent().to_string().contains("<subquery>"),
        "{}",
        logical.display_indent()
    );

    handle
        .bind_planning_workers(&planning, &[])
        .expect("no remote workers bind");
    let state = planning.state();
    state
        .query_planner()
        .create_physical_plan(&logical, &state)
        .await
        .expect("the distributed planner builds the root");
}

/// Distributed rewrites retain executable ordering and distribution
/// requirements, including the per-task scans hidden behind leaf variants.
///
/// Uses real Parquet metadata and the pinned planner without opening peer
/// channels. Every query must actually distribute before it is checked.
///
/// # Panics
/// Panics if fixtures, planning, or final physical properties are invalid.
#[tokio::test]
async fn distributed_rewrites_preserve_physical_requirements() {
    use datafusion::common::tree_node::TreeNode as _;
    use datafusion::physical_optimizer::sanity_checker::check_plan_tree_sanity;
    use datafusion::prelude::ParquetReadOptions;
    use datafusion_distributed::{DistributedExec, DistributedLeafExec};
    use parquet::arrow::ArrowWriter;

    let directory = tempfile::tempdir().expect("the Parquet directory opens");
    let (schema, batch) = fixture_batch();
    for index in 0..3 {
        let file = std::fs::File::create(directory.path().join(format!("{index}.parquet")))
            .expect("the Parquet file opens");
        let mut writer = ArrowWriter::try_new(file, Arc::clone(&schema), None)
            .expect("the Parquet writer opens");
        writer.write(&batch).expect("the batch writes");
        writer.close().expect("the Parquet footer writes");
    }

    let mut config = crate::resources::OracleSessionShape::new(4).session_config();
    config.set_distributed_worker_resolver(AnalyticalWorkerResolver {
        urls: (1..=3)
            .map(|port| Url::parse(&format!("http://127.0.0.1:{port}")).expect("fixture URL"))
            .collect(),
    });
    config
        .set_distributed_file_scan_config_bytes_per_partition(1)
        .expect("the small scan requests multiple tasks");
    config
        .set_distributed_children_isolator_unions(false)
        .expect("Oracle's union configuration applies");
    let state = super::super::live::LiveUnionBoundary::install(
        SessionStateBuilder::new()
            .with_default_features()
            .with_config(config),
    )
    .with_distributed_planner()
    .build();
    let context = SessionContext::new_with_state(state);
    context
        .register_parquet(
            "rewrite_input",
            directory
                .path()
                .to_str()
                .expect("the temporary path is UTF-8"),
            ParquetReadOptions::default(),
        )
        .await
        .expect("the Parquet table registers");

    for sql in [
        "SELECT value FROM rewrite_input ORDER BY value",
        "SELECT value FROM rewrite_input ORDER BY value LIMIT 2 OFFSET 1",
        "SELECT value, count(*) FROM rewrite_input GROUP BY value ORDER BY value",
        "SELECT a.value FROM rewrite_input a JOIN rewrite_input b ON a.value = b.value ORDER BY a.value",
        "SELECT value FROM rewrite_input UNION ALL SELECT value FROM rewrite_input ORDER BY value LIMIT 2",
        "SELECT value, row_number() OVER (ORDER BY value) FROM rewrite_input ORDER BY value",
    ] {
        let plan = context
            .sql(sql)
            .await
            .expect("the SQL plans")
            .create_physical_plan()
            .await
            .expect("distributed rewriting succeeds");
        assert!(
            plan.is::<DistributedExec>(),
            "must exercise distribution: {sql}"
        );
        let options = context.copied_config().options().clone();
        check_plan_tree_sanity(&plan, &options.optimizer).unwrap_or_else(|error| {
            panic!("invalid distributed plan for {sql}: {error}");
        });
        let mut variants = 0;
        plan.apply(|node| {
            if let Some(leaf) = node.downcast_ref::<DistributedLeafExec>() {
                for variant in leaf.variants() {
                    check_plan_tree_sanity(variant, &options.optimizer)?;
                    variants += 1;
                }
            }
            Ok(TreeNodeRecursion::Continue)
        })
        .unwrap_or_else(|error| panic!("invalid task variant for {sql}: {error}"));
        assert!(variants > 1, "must inspect multiple task variants: {sql}");
    }
}

/// `state` as the planning session a leader builds distributed plans in, with
/// three workers and one task for each byte a file scan reads.
///
/// # Panics
/// Panics when the session cannot be composed.
pub(in crate::oracle) fn planning_session(
    state: datafusion::execution::SessionState,
) -> SessionContext {
    let handle = GraphFixture::new(Utc::now()).execution_handle();
    let mut state = handle.planning_state(state).expect("the session composes");
    let config = state.config_mut();
    config.set_distributed_worker_resolver(AnalyticalWorkerResolver {
        urls: (1..=3)
            .map(|port| Url::parse(&format!("http://127.0.0.1:{port}")).expect("fixture URL"))
            .collect(),
    });
    config
        .set_distributed_file_scan_config_bytes_per_partition(1)
        .expect("a small scan spreads");
    SessionContext::new_with_state(state)
}

/// Names one full-grant execution over `runtime` for fixtures that do not vary the grant.
fn fixture_execution(runtime: Arc<RuntimeEnv>) -> OracleExecution {
    OracleExecution::new(runtime, crate::resources::ORACLE_PARTITION_MEMORY_BYTES, 4)
}

use crate::resources::{OracleResourceRequest, OracleResources};

use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::common::Result as DataFusionResult;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::memory::MemorySourceConfig;
use datafusion::execution::SessionStateBuilder;
use datafusion::execution::memory_pool::GreedyMemoryPool;
use datafusion::execution::runtime_env::{RuntimeEnv, RuntimeEnvBuilder};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::physical_expr::{EquivalenceProperties, Partitioning, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType, SchedulingType};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, ExecutionPlanProperties, PlanProperties,
};
use datafusion_distributed::{
    ExecuteTaskRequest, MaybeEncoded, ProducerHead, SetPlanRequest, TaskKey, Worker,
};
use futures_util::StreamExt;
use futures_util::stream;
use url::Url;
use wyrd_spec::DataTenantId;

use super::*;
use wyrd_spec::vala::api::QueryClass;

/// Counts batches only as the *caller* drives the returned stream.
///
/// The upstream worker returns its per-partition streams to the caller
/// instead of spawning them, so nothing this operator produces may be
/// observable until the caller polls. The counter makes that difference
/// visible: if upstream ever detached the work, the pre-poll assertion in
/// the extension proof would see a nonzero count.
#[derive(Debug)]
struct PollObservedExec {
    /// The wrapped source whose batches are counted.
    input: Arc<dyn ExecutionPlan>,
    /// Batches yielded to the caller so far, across all partitions.
    yielded: Arc<AtomicUsize>,
    /// Cached properties mirroring the wrapped source.
    properties: Arc<PlanProperties>,
}

impl PollObservedExec {
    /// Wraps one source with a caller-driven batch counter.
    fn new(input: Arc<dyn ExecutionPlan>, yielded: Arc<AtomicUsize>) -> Self {
        let partitions = input.output_partitioning().partition_count();
        let properties = Arc::new(
            PlanProperties::new(
                EquivalenceProperties::new(input.schema()),
                Partitioning::UnknownPartitioning(partitions),
                EmissionType::Incremental,
                Boundedness::Bounded,
            )
            .with_scheduling_type(SchedulingType::Cooperative),
        );
        Self {
            input,
            yielded,
            properties,
        }
    }
}

impl DisplayAs for PollObservedExec {
    /// Renders the counting boundary.
    fn fmt_as(
        &self,
        _format: DisplayFormatType,
        formatter: &mut fmt::Formatter<'_>,
    ) -> fmt::Result {
        write!(formatter, "PollObservedExec")
    }
}

impl ExecutionPlan for PollObservedExec {
    /// Owns no physical expression.
    ///
    /// # Errors
    /// Never returns an error; the signature is fixed by the trait.
    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    /// Returns the stable operator name.
    fn name(&self) -> &'static str {
        "PollObservedExec"
    }

    /// Returns the cached properties mirroring the wrapped source.
    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    /// Returns the wrapped source as the sole child.
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        vec![&self.input]
    }

    /// Rebuilds the counter around exactly one replacement child.
    ///
    /// # Errors
    /// Returns a plan error unless exactly one child is supplied.
    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let [input] = children
            .try_into()
            .map_err(|_| DataFusionError::Plan("PollObservedExec requires one child".to_owned()))?;
        Ok(Arc::new(Self::new(input, Arc::clone(&self.yielded))))
    }

    /// Returns a stream that counts a batch only when the caller pulls it.
    ///
    /// # Errors
    /// Returns whatever the wrapped source's execution returns.
    fn execute(
        &self,
        partition: usize,
        task: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let schema = self.schema();
        let yielded = Arc::clone(&self.yielded);
        let input = self.input.execute(partition, task)?;
        let counted = input.map(move |batch| {
            if batch.is_ok() {
                yielded.fetch_add(1, Ordering::SeqCst);
            }
            batch
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, counted)))
    }
}

/// Builds the two-row fixture batch and its schema.
fn fixture_batch() -> (SchemaRef, RecordBatch) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![7_i64, 9]))],
    )
    .expect("the fixture batch matches its own schema");
    (schema, batch)
}

/// Builds a single-partition in-memory source wrapped in the poll counter.
fn fixture_plan(yielded: Arc<AtomicUsize>) -> Arc<dyn ExecutionPlan> {
    let (schema, batch) = fixture_batch();
    let source = MemorySourceConfig::try_new_exec(&[vec![batch]], schema, None)
        .expect("a single-partition memory source accepts one matching batch");
    Arc::new(PollObservedExec::new(source, yielded))
}

/// Builds a query-owned runtime distinguishable from any process default.
fn query_owned_runtime() -> Arc<RuntimeEnv> {
    RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024)))
        .build()
        .map(Arc::new)
        .expect("a bounded query runtime is constructible")
}

/// Builds the upstream task key naming one stage task of a Wyrd graph.
///
/// The upstream cache is keyed by a bare UUID, and this is the only value
/// Wyrd ever supplies for it, so two Wyrd graphs can never collide there.
fn task_key_for(key: AnalyticalGraphKey) -> TaskKey {
    TaskKey {
        query_id: key.datafusion_query_id.as_uuid(),
        stage_id: 0,
        task_number: 0,
    }
}

/// Builds the upstream set-plan request for one graph and fixture plan.
fn set_plan_request(key: AnalyticalGraphKey, plan: Arc<dyn ExecutionPlan>) -> SetPlanRequest {
    SetPlanRequest {
        task_key: task_key_for(key),
        task_count: 1,
        plan: MaybeEncoded::Decoded(plan),
        work_unit_feed_declarations: Vec::new(),
        target_worker_url: Url::parse("http://follower.invalid")
            .expect("the fixture worker URL parses"),
        query_start_time_ns: 0,
    }
}

/// Drains caller-owned partition streams into the fixture's row values.
///
/// # Panics
///
/// Panics when a stream fails or its column is not the fixture's Int64.
async fn collect_fixture_rows(streams: Vec<SendableRecordBatchStream>) -> Vec<i64> {
    let mut rows = Vec::new();
    for stream in streams {
        let batches = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<DataFusionResult<Vec<_>>>()
            .expect("the caller-owned stream yields the fixture batches");
        for batch in batches {
            let column = batch
                .column_by_name("value")
                .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
                .expect("the fixture column decodes as a native Arrow Int64 array");
            rows.extend_from_slice(column.values());
        }
    }
    rows
}

/// Builds the egress owner a session fixture needs but never exercises.
///
/// The peer directory is empty, so a fixture that unexpectedly opens an
/// outbound stage channel fails to resolve a minter rather than emitting an
/// unsigned request.
fn fixture_egress() -> Arc<AnalyticalStageEgress> {
    Arc::new(AnalyticalStageEgress::new(
        NodeId::new(Uuid::from_u128(0)),
        0,
        chrono::Duration::seconds(30),
        BifrostPeerTls::unreachable_for_test(),
    ))
}

/// Records `graph` on `egress` as authorized for the fixture tenant, as
/// stage ingress does before any of the graph's sessions is built.
///
/// # Panics
///
/// Panics when the egress refuses the fixture claims.
fn record_fixture_tenant(egress: &AnalyticalStageEgress, graph: AnalyticalGraphKey) {
    let tenant = *super::super::exec::tests::FIXTURE_TENANT;
    let claims = super::super::peer::StageTicketClaims {
        tenant_id: tenant.as_uuid().as_bytes().to_vec(),
        ..Default::default()
    };
    egress
        .record(
            graph,
            &AuthorizedStage {
                claims,
                tenant_id: tenant,
            },
        )
        .expect("the fixture claims record");
}

/// The warehouse store a fixture node's stage scans read through; no
/// fixture here reads a file, so the root is never touched.
fn fixture_objects() -> Arc<BifrostIcebergStorage> {
    super::super::exec::tests::warehouse_objects(&std::env::temp_dir())
}

/// The pinned upstream worker retains all three seams Wyrd's handle needs.
///
/// This is the feasibility gate for the whole Analytical path. It fails if
/// upstream ever stops handing Wyrd:
///
/// 1. the stage operation's **headers**, before a plan is decoded, so a
///    Wyrd-signed ticket can be the authority for follower work;
/// 2. a **session-construction hook** whose runtime wins over the worker's
///    process runtime, so every follower descendant charges the query's own
///    memory pool and spill limit; and
/// 3. the task's **streams and task context returned to the caller** rather
///    than detached, so Wyrd's supervisor can join every descendant.
///
/// # Panics
///
/// Panics when any of the three seams no longer holds, which means the
/// pinned upstream revision can no longer host Wyrd's Analytical path.
#[tokio::test]
async fn upstream_stage_hooks_retain_authority_runtime_and_futures() {
    let registry = Arc::new(AnalyticalRuntimeRegistry::new());
    let key = AnalyticalGraphKey::new(
        PublicQueryId::from_uuid(Uuid::new_v4()),
        DataFusionQueryId::allocate(),
    );
    let query_runtime = query_owned_runtime();
    let graph = fixture_execution(Arc::clone(&query_runtime));
    registry
        .register(key, graph.clone())
        .expect("the authorized graph registers its query-owned material");

    // Seam 2 preconditions: the worker's process runtime is a *different*
    // owner, so a passing assertion below cannot be an accident.
    let process_runtime = Arc::new(RuntimeEnv::default());
    assert!(
        !Arc::ptr_eq(&process_runtime, &query_runtime),
        "the fixture must distinguish the process runtime from the query runtime"
    );
    let egress = fixture_egress();
    record_fixture_tenant(&egress, key);
    let worker = Worker::from_session_builder(AnalyticalSessionBuilder::new(
        Arc::clone(&registry),
        egress,
        fixture_objects(),
    ))
    .with_runtime_env(Arc::clone(&process_runtime));

    // Seam 1: Wyrd's own headers are the only thing that names the graph,
    // and they reach the worker before the plan is decoded.
    let yielded = Arc::new(AtomicUsize::new(0));
    let metrics_stream = worker
        .coordinator_channel(
            key.to_headers(),
            set_plan_request(key, fixture_plan(Arc::clone(&yielded))),
            stream::empty().boxed(),
        )
        .await
        .expect("the authorized stage sets its plan");

    let (streams, task_ctx) = worker
        .execute_task(ExecuteTaskRequest {
            task_key: task_key_for(key),
            target_partition_start: 0,
            target_partition_end: 1,
            producer_head: ProducerHead::None,
        })
        .await
        .expect("the authorized stage executes its task");

    // Seam 2: the follower descendant's task context carries the *query's*
    // runtime, not the worker's process runtime.
    assert!(
        Arc::ptr_eq(&task_ctx.runtime_env(), &query_runtime),
        "the follower task must execute on the query-owned runtime"
    );
    assert!(
        !Arc::ptr_eq(&task_ctx.runtime_env(), &process_runtime),
        "the follower task must not fall back to the worker process runtime"
    );

    // Seam 3: the returned streams are the caller's. Nothing has been
    // produced yet, because nothing has polled them.
    assert_eq!(streams.len(), 1, "one partition was requested");
    assert_eq!(
        yielded.load(Ordering::SeqCst),
        0,
        "upstream must not detach the task; no batch may exist before the caller polls"
    );

    let rows = collect_fixture_rows(streams).await;
    assert_eq!(rows, vec![7, 9], "the caller drove the task to completion");
    assert_eq!(
        yielded.load(Ordering::SeqCst),
        1,
        "exactly the caller's polling produced the fixture batch"
    );
    drop(metrics_stream);

    // Seam 1, negative: an unregistered graph cannot execute at all. This
    // is what makes attempt invalidation and sibling-graph isolation
    // enforceable at the session boundary.
    let sibling = AnalyticalGraphKey::new(key.public_query_id, DataFusionQueryId::allocate());
    let sibling_error = worker
        .coordinator_channel(
            sibling.to_headers(),
            set_plan_request(sibling, fixture_plan(Arc::new(AtomicUsize::new(0)))),
            stream::empty().boxed(),
        )
        .await
        .err()
        .expect("a sibling graph under the same public query cannot execute");
    assert!(
        sibling_error.to_string().contains("no query-owned runtime"),
        "the refusal must name the missing query-owned runtime, got: {sibling_error}"
    );
}

/// Wyrd's own runtime installation is what wins, independent of upstream.
///
/// Attributes a regression in the extension proof: if this passes while the
/// proof fails, upstream changed; if both fail, Wyrd's installation broke.
///
/// # Panics
///
/// Panics when the installed runtime is not the query-owned one.
#[test]
fn analytical_graph_runtime_installation_overrides_the_process_runtime() {
    let query_runtime = query_owned_runtime();
    let graph = fixture_execution(Arc::clone(&query_runtime));
    let state = install_graph_runtime(
        SessionStateBuilder::new()
            .with_default_features()
            .with_runtime_env(Arc::new(RuntimeEnv::default())),
        &graph,
    );
    assert!(Arc::ptr_eq(state.runtime_env(), &query_runtime));
}

/// Both identities are required, and neither substitutes for the other.
///
/// # Panics
///
/// Panics when a half-named graph resolves or when the round trip loses an
/// identity.
#[test]
fn analytical_graph_key_requires_both_query_identities() {
    let key = AnalyticalGraphKey::new(
        PublicQueryId::from_uuid(Uuid::new_v4()),
        DataFusionQueryId::allocate(),
    );
    let headers = key.to_headers();
    assert_eq!(
        AnalyticalGraphKey::from_headers(&headers).expect("both identities round-trip"),
        key
    );

    let mut public_only = HeaderMap::new();
    public_only.insert(
        PUBLIC_QUERY_ID_HEADER,
        key.public_query_id
            .to_string()
            .parse()
            .expect("a UUID is a valid header value"),
    );
    assert!(
        AnalyticalGraphKey::from_headers(&public_only).is_err(),
        "a stage operation naming only the public query is refused"
    );

    let mut private_only = HeaderMap::new();
    private_only.insert(
        DATAFUSION_QUERY_ID_HEADER,
        key.datafusion_query_id
            .to_string()
            .parse()
            .expect("a UUID is a valid header value"),
    );
    assert!(
        AnalyticalGraphKey::from_headers(&private_only).is_err(),
        "a stage operation naming only the private graph is refused"
    );
}

/// A graph has exactly one attempt, and no successor is representable.
///
/// # Panics
///
/// Panics when a successor attempt becomes representable.
#[test]
fn analytical_attempt_number_permits_exactly_one_attempt() {
    assert_eq!(AnalyticalAttemptNumber::ZERO.as_u8(), 0);
    assert_eq!(
        AnalyticalAttemptNumber::from_u8(0),
        Some(AnalyticalAttemptNumber::ZERO)
    );
    assert_eq!(AnalyticalAttemptNumber::from_u8(1), None);
    assert_eq!(AnalyticalAttemptNumber::from_u8(2), None);
}

/// A stage authority that enforces exactly the production binding rules.
///
/// Only signature custody is fixture-owned: the presented claims are decoded
/// and run through [`StageTicketClaims::verify_binding`], so a mutated
/// identity is refused here for the same reason the server authority would
/// refuse it. Fields the binding does not cover — the participant cut and the
/// absolute deadline — pass through verbatim, which is exactly the authority
/// the graph lease must retain for itself.
#[derive(Debug)]
struct VerifyingStageAuthority;

#[async_trait]
impl OracleStageAuthority for VerifyingStageAuthority {
    /// Verifies the presented claims bind the exact received bytes.
    ///
    /// # Errors
    /// Returns the production refusal for any bound-field mismatch.
    async fn authorize_stage(
        &self,
        context: &wyrd_spec::vala::api::PeerContext,
        binding: &super::super::peer::StageBinding,
        body: &[u8],
        _now: DateTime<Utc>,
    ) -> Result<AuthorizedStage, super::super::peer::PeerSecurityError> {
        let claims = <super::super::peer::StageTicketClaims as prost::Message>::decode(
            context.claims_bytes.as_slice(),
        )
        .map_err(|_| super::super::peer::PeerSecurityError::Claims)?;
        let digest = super::super::peer::stage_body_digest(body)?;
        claims.verify_binding(binding, &digest)?;
        Ok(AuthorizedStage {
            claims,
            tenant_id: binding.tenant_id,
        })
    }
}

/// Builds one live Oracle role owner from an injected resource observation.
///
/// This is the production composition stage, not a stub: the returned owner
/// issues real admitted query envelopes whose nested children the graph
/// lease must return.
///
/// # Panics
///
/// Panics when the injected observation cannot compose an Oracle role.
pub(crate) fn fixture_oracle_role() -> OracleResources {
    let snapshot = crate::resources::SystemResourceSnapshot {
        memory_limit_bytes: 4 * 1024 * 1024 * 1024,
        effective_cpu: 8,
        scratch_capacity_bytes: 2 * 1024 * 1024 * 1024,
        scratch_available_bytes: 2 * 1024 * 1024 * 1024,
        memory_source: crate::resources::ResourceSource::Injected,
        cpu_source: crate::resources::ResourceSource::Injected,
    };
    let policy = crate::resources::BifrostResourcePolicy {
        roles: [crate::resources::BifrostRole::Oracle]
            .into_iter()
            .collect(),
        process_memory_limit_bytes: None,
        server_memory_min_bytes: None,
        bifrost_memory_limit_bytes: None,
        scratch_limit_bytes: None,
        effective_cpu: None,
        scribe_workers: crate::resources::ScribeWorkerOverrides::default(),
        oracle_query_slot_limit: None,
        oracle_partition_scan_bytes: None,
        scratch_root: None,
        volume_roots: None,
    };
    crate::resources::BifrostRuntimeResources::from_snapshot(snapshot, policy)
        .expect("an injected Oracle observation composes the production root")
        .compose_roles()
        .expect("role composition is issued from an unpoisoned root")
        .oracle()
        .expect("the Oracle role is active in this policy")
}

/// One stage message's complete signed identity, mutable field by field.
///
/// Every field a graph lease must retain is settable here, so a test can
/// substitute exactly one and assert the refusal is attributable to it.
#[derive(Debug, Clone)]
struct StageMessage {
    /// Governed operation this message carries.
    operation: StageOperationV1,
    /// Presenting coordinator's node identity.
    source_node_id: NodeId,
    /// Presenting coordinator's role fence.
    source_fence: u64,
    /// Authenticated data tenant of the graph.
    tenant_id: DataTenantId,
    /// Two-identity graph the operation belongs to.
    graph: AnalyticalGraphKey,
    /// Pinned snapshot digest of the graph's cut.
    snapshot_digest: String,
    /// Graph-local stage ordinal.
    stage_id: u32,
    /// Stage-local task ordinal.
    task_id: Option<u32>,
    /// Attempt ordinal within the graph.
    attempt: u32,
    /// Reservation the graph executes under.
    reservation_id: String,
    /// Permission digest resolved for the query.
    permission_digest: String,
    /// Absolute wall-clock deadline of the whole graph.
    absolute_deadline_ms: i64,
    /// Immutable destination participant cut carried by the ticket.
    participants: Vec<super::super::peer::StageParticipantV1>,
}

/// Everything one graph-lease owner test needs to send authorized stages.
struct GraphFixture {
    /// The follower ingress under test.
    ingress: Arc<AnalyticalStageIngress>,
    /// Reservation owner the ingress activates graph leases from.
    reservations: Arc<ReservationRegistry>,
    /// Node supervisor owning registered graphs and attempts.
    supervisor: Arc<AnalyticalSupervisor>,
    /// This follower's own node identity.
    node_id: NodeId,
    /// This follower's own role fence.
    fence: u64,
    /// The graph every fixture message names.
    graph: AnalyticalGraphKey,
    /// Tenant every fixture message is authenticated for.
    tenant_id: DataTenantId,
    /// The reserving leader's node identity, absent from the cut.
    leader_node_id: NodeId,
    /// The reserving leader's role fence.
    leader_fence: u64,
    /// Grant the leader holds on this follower for the graph.
    reservation_id: ReservationId,
    /// The follower-side grant, held open as the leader's stream would be.
    grant: Option<super::super::dispatcher::HeldGraphGrant>,
    /// Immutable destination cut, which never names the leader.
    participants: Vec<super::super::peer::StageParticipantV1>,
    /// Absolute deadline every fixture message carries.
    deadline_ms: i64,
}

impl GraphFixture {
    /// Composes a follower ingress holding one live graph reservation.
    ///
    /// # Panics
    ///
    /// Panics when the Oracle role or reservation cannot be
    /// composed, which would make every assertion below vacuous.
    fn new(now: DateTime<Utc>) -> Self {
        Self::with_deadline(now, now + chrono::Duration::seconds(60))
    }

    /// Composes the same fixture whose graph carries an exact deadline.
    ///
    /// The signed absolute deadline is the only bound an `ExecuteTask`-first
    /// graph has, so a test that proves that bound has to choose it.
    ///
    /// # Panics
    ///
    /// Panics when the Oracle role or reservation cannot be
    /// composed, which would make every assertion below vacuous.
    fn with_deadline(now: DateTime<Utc>, deadline: DateTime<Utc>) -> Self {
        let node_id = NodeId::new(Uuid::from_u128(2));
        let fence = 7;
        let supervisor = Arc::new(AnalyticalSupervisor::new());
        let reservations = Arc::new(ReservationRegistry::new(4, 16));
        let ingress = AnalyticalStageIngress::new(AnalyticalStageIngressConfig {
            node_id,
            oracle_fence: fence,
            authority: Arc::new(VerifyingStageAuthority),
            supervisor: Arc::clone(&supervisor),
            reservations: Arc::clone(&reservations),
            egress: fixture_egress(),
            objects: fixture_objects(),
            workloads: fixture_oracle_role().workloads().clone(),
        });
        let graph = AnalyticalGraphKey::new(
            PublicQueryId::from_uuid(Uuid::from_u128(11)),
            DataFusionQueryId::from_uuid(Uuid::from_u128(12)),
        );
        let leader_node_id = NodeId::new(Uuid::from_u128(1));
        let leader_fence = 3;
        let resources = fixture_oracle_role()
            .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
            .expect("an idle Oracle admits one analytical query");
        let grant = reservations
            .hold(
                &ReserveNodeSlotsRequest {
                    query_id: QueryId::new(graph.public_query_id.as_uuid()),
                    leader_node_id,
                    leader_fencing_token: leader_fence,
                    expires_at: deadline,
                    graph: AnalyticalGraphRef {
                        public_query_id: graph.public_query_id.as_uuid(),
                        datafusion_query_id: graph.datafusion_query_id.as_uuid(),
                    },
                },
                now,
                Box::new(resources),
            )
            .expect("an idle follower holds one graph grant");
        let reservation = grant.reservation();
        // The cut names the middle-stage participants only. The reserving
        // leader is deliberately absent from it, which is what makes the two
        // source-authorization branches independently observable.
        let participants = vec![
            super::super::peer::StageParticipantV1 {
                node_id: Uuid::from_u128(2).as_bytes().to_vec(),
                fence: 7,
                address: "https://follower-a.invalid/".to_owned(),
                reservation_id: reservation.reservation_id.as_uuid().to_string(),
            },
            super::super::peer::StageParticipantV1 {
                node_id: Uuid::from_u128(4).as_bytes().to_vec(),
                fence: 9,
                address: "https://follower-b.invalid/".to_owned(),
                reservation_id: Uuid::from_u128(44).to_string(),
            },
        ];
        Self {
            ingress,
            reservations,
            supervisor,
            node_id,
            fence,
            graph,
            tenant_id: DataTenantId::new_v7(),
            leader_node_id,
            leader_fence,
            reservation_id: reservation.reservation_id,
            grant: Some(grant),
            participants,
            deadline_ms: deadline.timestamp_millis(),
        }
    }

    /// Reserves one more graph on the same follower and names its message.
    ///
    /// The second graph shares this fixture's ingress, driver, and settlement
    /// queue, which is the only way a test can observe how one graph's
    /// settlement affects another's.
    ///
    /// # Panics
    ///
    /// Panics when the follower cannot admit a second graph grant.
    fn sibling(
        &self,
        now: DateTime<Utc>,
        deadline: DateTime<Utc>,
    ) -> (
        AnalyticalGraphKey,
        StageMessage,
        super::super::dispatcher::HeldGraphGrant,
    ) {
        let graph = AnalyticalGraphKey::new(
            PublicQueryId::from_uuid(Uuid::from_u128(21)),
            DataFusionQueryId::from_uuid(Uuid::from_u128(22)),
        );
        let resources = fixture_oracle_role()
            .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
            .expect("an idle Oracle admits one analytical query");
        let grant = self
            .reservations
            .hold(
                &ReserveNodeSlotsRequest {
                    query_id: QueryId::new(graph.public_query_id.as_uuid()),
                    leader_node_id: self.leader_node_id,
                    leader_fencing_token: self.leader_fence,
                    expires_at: deadline,
                    graph: AnalyticalGraphRef {
                        public_query_id: graph.public_query_id.as_uuid(),
                        datafusion_query_id: graph.datafusion_query_id.as_uuid(),
                    },
                },
                now,
                Box::new(resources),
            )
            .expect("an idle follower holds a second graph grant");
        let reservation = grant.reservation();
        let mut message = self.leader_message(StageOperationV1::ExecuteTask);
        message.graph = graph;
        message.reservation_id = reservation.reservation_id.as_uuid().to_string();
        message.absolute_deadline_ms = deadline.timestamp_millis();
        (graph, message, grant)
    }

    /// Composes this node's production Analytical handle over the fixture.
    ///
    /// The same owners the follower ingress already uses, so the handle's
    /// health is a projection of this fixture's real graph state rather
    /// than of a second, parallel inventory.
    ///
    /// # Panics
    ///
    /// Panics when the fixture's Oracle role cannot be composed.
    fn execution_handle(&self) -> AnalyticalExecutionHandle {
        self.execution_handle_with(None)
    }

    /// Composes the same handle over an exact peer transport directory.
    ///
    /// A leader only reserves, releases, or loses a peer through this
    /// directory, so a test that injects peer loss chooses it here.
    ///
    /// # Panics
    ///
    /// Panics when the fixture's Oracle role cannot be composed.
    fn execution_handle_with(
        &self,
        peer_transports: Option<Arc<super::super::dispatcher::OraclePeerTransportDirectory>>,
    ) -> AnalyticalExecutionHandle {
        AnalyticalExecutionHandle::new(
            AnalyticalExecutionOwners {
                worker: Arc::clone(&self.ingress),
                supervisor: Arc::clone(&self.supervisor),
                peer_transports,
            },
            AnalyticalExecutionConfig {
                node_id: self.node_id,
                oracle_fence: self.fence,
                ticket_ttl: chrono::Duration::seconds(30),
                peer_tls: BifrostPeerTls::unreachable_for_test(),
                file_scan_bytes_per_task: None,
            },
        )
    }

    /// Builds the message the reserving leader presents to activate the graph.
    fn leader_message(&self, operation: StageOperationV1) -> StageMessage {
        StageMessage {
            operation,
            source_node_id: self.leader_node_id,
            source_fence: self.leader_fence,
            tenant_id: self.tenant_id,
            graph: self.graph,
            snapshot_digest: "fixture-snapshot".to_owned(),
            stage_id: 0,
            task_id: match operation {
                StageOperationV1::SetPlan => None,
                StageOperationV1::ExecuteTask => Some(0),
            },
            attempt: 0,
            reservation_id: self.reservation_id.as_uuid().to_string(),
            permission_digest: "fixture-permissions".to_owned(),
            absolute_deadline_ms: self.deadline_ms,
            participants: self.participants.clone(),
        }
    }

    /// Sends one signed stage message through the production ingress path.
    ///
    /// # Errors
    ///
    /// Returns whatever the ingress refuses the message with.
    async fn send(
        &self,
        message: &StageMessage,
        now: DateTime<Utc>,
    ) -> Result<AnalyticalAttemptKey, BifrostError> {
        let identity = StageWireIdentity {
            source_node_id: message.source_node_id,
            source_fence: message.source_fence,
            tenant_id: message.tenant_id,
            graph: message.graph,
            snapshot_digest: message.snapshot_digest.clone(),
            stage_id: message.stage_id,
            task_id: message.task_id,
            attempt: message.attempt,
            reservation_id: message.reservation_id.clone(),
            permission_digest: message.permission_digest.clone(),
        };
        let mut headers = HeaderMap::new();
        identity
            .write(&mut headers)
            .expect("fixture identity must encode");
        let body = b"fixture-stage-body";
        let binding = identity.to_binding(message.operation, self.node_id, self.fence);
        let claims = super::super::peer::StageTicketClaims::for_binding(
            &binding,
            super::super::peer::stage_body_digest(body).expect("fixture body must digest"),
            message.absolute_deadline_ms,
            0,
            message.participants.clone(),
        );
        let context = claims
            .to_context(message.operation)
            .expect("fixture context must encode");
        super::super::analytical_transport::write_context(&mut headers, &context)
            .expect("fixture context must encode");
        self.ingress
            .authorize_stage_message(message.operation, &headers, body, now)
            .await
    }
}

/// Builds one attempt identity with the fixture's shared digests.
///
/// The two identities are what a graph is keyed by, so a lease test varies
/// them per case while the digests stay fixed.
fn fixture_attempt(public: u128, datafusion: u128) -> AnalyticalAttemptContext {
    AnalyticalAttemptContext {
        public_query_id: PublicQueryId::from_uuid(Uuid::from_u128(public)),
        datafusion_query_id: DataFusionQueryId::from_uuid(Uuid::from_u128(datafusion)),
        snapshot_digest: "fixture-snapshot".to_owned(),
        permission_digest: "fixture-permissions".to_owned(),
    }
}

/// Builds the planning session configuration a leader plans with.
///
/// Production retains the config its physical root was built with, so a
/// lease test hands `lease_session` the same shape rather than letting the
/// handle invent one.
fn min_grant_lease_config() -> datafusion::prelude::SessionConfig {
    crate::resources::OracleSessionShape::new(
        crate::resources::partitioning::ORACLE_MIN_TARGET_PARTITIONS,
    )
    .session_config()
}

/// Builds one authenticated Analytical context for a leasing fixture.
///
/// # Panics
///
/// Panics when `AuthorizedQueryContext::try_new` refuses the fixture User
/// principal's internal `bifrost_query_read` request.
fn context_for_leasing() -> AuthorizedQueryContext {
    let tenant = DataTenantId::new_v7();
    AuthorizedQueryContext::try_new(
        wyrd_runtime::Principal::new(
            wyrd_runtime::PrincipalId::new(Uuid::now_v7()),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            wyrd_runtime::permission::PermissionSet::default(),
        ),
        tenant,
        wyrd_spec::request_id::RequestId::now_v7(),
        None,
        wyrd_spec::vala::api::AuthMethod::Internal,
        wyrd_runtime::Permission::bifrost_query_read(),
    )
    .expect("the fixture principal authorizes one analytical read")
}

/// Proves the leased envelope moved exactly once and is not shared.
///
/// Two things make the transfer safe rather than merely convenient: the
/// guard it came from can no longer hand it out, and the next query still
/// gets a pool of its own.
///
/// # Panics
///
/// Panics when the guard still holds an envelope or a second query is
/// issued the same pool.
fn assert_envelope_moved_once(
    oracle: &OracleResources,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    admitted: &mut super::super::admission::AdmittedQueryGuard,
) {
    assert!(
        admitted.take_query_resources().is_none(),
        "the admitted guard has no second envelope to hand out"
    );
    let other = oracle
        .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
        .expect("an idle Oracle admits a second analytical query");
    assert!(
        !Arc::ptr_eq(pool, other.execution().memory_pool()),
        "distinct queries never share one DataFusion pool"
    );
}

/// Leases one leader attempt over a transport accepting `accepted` reserves.
///
/// Returns the admitted guard, the attempt ownership, and the transport, so
/// a caller can inject peer loss and then observe exactly what was issued.
///
/// # Panics
///
/// Panics when the fixture cannot admit or lease, which would make every
/// assertion built on the returned ownership vacuous.
fn lease_over_lossy_peers(
    fixture: &GraphFixture,
    oracle: &OracleResources,
    accepted: usize,
) -> Box<(
    super::super::admission::AdmittedQueryGuard,
    AnalyticalAttemptOwnership,
    Arc<ReservingTransport>,
)> {
    lease_over_lossy_peers_until(
        fixture,
        oracle,
        accepted,
        tokio::time::Instant::now() + Duration::from_mins(1),
    )
}

/// Leases one leader attempt whose graph is bounded by `deadline`.
///
/// Separated from the ordinary helper so a test can prove that an
/// unanswerable peer is interrupted by the envelope's own bound rather than
/// by a timer this fixture invented.
///
/// # Panics
///
/// Panics when the fixture cannot admit or lease, which would make every
/// assertion built on the returned ownership vacuous.
fn lease_over_lossy_peers_until(
    fixture: &GraphFixture,
    oracle: &OracleResources,
    accepted: usize,
    deadline: tokio::time::Instant,
) -> Box<(
    super::super::admission::AdmittedQueryGuard,
    AnalyticalAttemptOwnership,
    Arc<ReservingTransport>,
)> {
    let now = Utc::now();
    let expires_at = now + chrono::Duration::seconds(60);
    let transport = Arc::new(ReservingTransport::new(accepted));
    transport.lose_refused_peers();
    let directory = Arc::new(
        super::super::dispatcher::OraclePeerTransportDirectory::new_for_test(
            fixture.node_id,
            Arc::clone(&transport) as Arc<dyn super::super::dispatcher::OraclePeerTransport>,
        ),
    );
    let handle = fixture.execution_handle_with(Some(directory));
    let resources = oracle
        .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
        .expect("an idle Oracle admits one analytical query");
    let (mut admitted, _shared, _cancel) = super::super::admission::admitted_guard_for_test();
    admitted.install_query_resources_for_test(resources);
    let attempt = fixture_attempt(201, 202);
    let cut = super::super::participant_cut::tests::analytical_cut(
        now,
        fixture.node_id.as_uuid().as_u128(),
        expires_at,
    );
    let (session, ownership) = handle
        .lease_session(super::AnalyticalLeaseInputs {
            attempt: &attempt,
            cut: &cut,
            context: &context_for_leasing(),
            admitted: &mut admitted,
            config: min_grant_lease_config(),
            deadline,
        })
        .expect("the leader leases one session from its admitted envelope");
    drop(session);
    Box::new((admitted, ownership, transport))
}

/// Peer loss after selection is terminal, and no successor attempt exists.
///
/// Two orders matter and are proven separately: peer loss before any result
/// frame has left, and peer loss after one has. Neither may produce a second
/// attempt, a second round of participant reservations, or a terminal that
/// leaves the query's ownership behind. The retry ordinal, the retry
/// entry point, and the `retried` telemetry outcome are all gone, so "one
/// attempt" is a property of the types rather than of a caller's restraint.
///
/// # Panics
///
/// Panics when a successor is reachable or a terminal strands ownership.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_loss_is_one_terminal_attempt() {
    assert_eq!(
        AnalyticalAttemptNumber::from_u8(1),
        None,
        "no successor attempt ordinal is representable"
    );
    assert!(
        !AnalyticalAttemptOutcome::ALL
            .iter()
            .any(|outcome| outcome.as_str() == "retried"),
        "no retry terminal outcome remains to be counted"
    );

    // One boxed future slot is reused by both cases so two live fixtures
    // never share one debug-build frame.
    for accepted in [0_usize, 2] {
        Box::pin(assert_peer_loss_is_terminal(accepted)).await;
    }
}

/// Proves one peer-loss ordering ends in exactly one failed terminal.
///
/// `accepted` chooses the ordering: zero refuses the first reservation, so
/// the loss lands before any result frame; two accepts the whole cut, so
/// the attempt is egressed before it is lost. Neither may produce a second
/// attempt or a second round of reservations.
///
/// # Panics
///
/// Panics when the loss is not terminal, a successor round is issued, or
/// the terminal strands ownership.
async fn assert_peer_loss_is_terminal(accepted: usize) {
    let fixture = GraphFixture::new(Utc::now());
    let oracle = fixture_oracle_role();
    let leased = lease_over_lossy_peers(&fixture, &oracle, accepted);
    let (admitted, mut ownership, transport) = *leased;
    let published = Box::pin(ownership.publish_participants()).await;
    if accepted == 0 {
        assert!(
            matches!(published, Err(BifrostError::QueryAdmissionRejected)),
            "peer loss before dispatch refuses the attempt outright"
        );
        assert!(
            !ownership.egressed(),
            "no result frame left before the peer was lost"
        );
    } else {
        published.expect("every addressed follower accepted its reservation");
        ownership.record_egress();
        assert!(ownership.egressed(), "one result frame has left this query");
    }
    Box::pin(assert_terminal_returns_everything(
        &fixture, &oracle, admitted, ownership,
    ))
    .await;
    assert_eq!(
        transport.reserves().len(),
        if accepted == 0 { 1 } else { 2 },
        "a lost peer starts no successor round of reservations"
    );
}

/// Settles one failed attempt and proves nothing survives it.
///
/// # Panics
///
/// Panics when the terminal is refused, a successor becomes spawnable, or
/// the graph or query envelope is left charged.
async fn assert_terminal_returns_everything(
    fixture: &GraphFixture,
    oracle: &OracleResources,
    admitted: super::super::admission::AdmittedQueryGuard,
    ownership: AnalyticalAttemptOwnership,
) {
    let key = ownership.key();
    ownership
        .settle(AnalyticalAttemptOutcome::Failed)
        .await
        .expect("a lost peer settles this attempt exactly once");
    drop(admitted);
    assert!(
        fixture.supervisor.spawn_attempt(key).is_err(),
        "the settled graph admits no further attempt"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "one terminal releases the graph"
    );
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        0,
        "one terminal returns the query envelope to the process root"
    );
}

/// Names one stage of the graph the settlement sequence never joins.
fn stray_attempt_key(graph: AnalyticalGraphKey) -> AnalyticalAttemptKey {
    AnalyticalAttemptKey::new(
        graph.public_query_id,
        graph.datafusion_query_id,
        StageId::new(1),
        Some(TaskId::new(0)),
        AnalyticalAttemptNumber::ZERO,
    )
}

/// The stream-owned lifecycle settles every leader graph it owns.
///
/// Three properties are proven together because they are one design: the
/// lifecycle is owned by the leader's ownership value and nothing else, so
/// dropping that value revokes every follower grant and aborts every local
/// driver before the drop returns, leaving only the envelope to a bounded
/// release; successful cleanup releases the attempt, every participant
/// grant, and the graph exactly once before the graph entry is removed and
/// success is returned; and a cleanup that cannot be confirmed retains
/// every owner in the `Draining` entry, returns a failure instead of a
/// success, and removes readiness.
///
/// # Panics
///
/// Panics when a dropped owner leaves a follower or driver live, when a
/// settled graph strands an owner, or when a failed cleanup reports
/// success or leaves the node advertising readiness.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leader_lifecycle_settles_every_owner_and_retains_failure() {
    Box::pin(assert_success_releases_every_owner_once()).await;
    Box::pin(assert_owner_drop_revokes_before_returning()).await;
    Box::pin(assert_cleanup_failure_retains_draining_ownership()).await;
    Box::pin(assert_an_idle_graph_past_the_deadline_is_released()).await;
}

/// Successful cleanup releases every owner once, then removes the graph.
///
/// # Panics
///
/// Panics when settlement strands an owner, releases a reservation twice,
/// or removes the graph before its owners were returned.
async fn assert_success_releases_every_owner_once() {
    let fixture = GraphFixture::new(Utc::now());
    let oracle = fixture_oracle_role();
    let leased = lease_over_lossy_peers(&fixture, &oracle, 2);
    let (admitted, mut ownership, transport) = *leased;
    ownership
        .publish_participants()
        .await
        .expect("every addressed follower accepted its reservation");
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        1,
        "the graph is live while its attempt still owns it"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_attempts()
            .expect("the supervisor reports live attempts"),
        1,
        "the leader attempt is live while its lifecycle still owns it"
    );
    let release = ownership
        .settle(AnalyticalAttemptOutcome::Success)
        .await
        .expect("successful cleanup publishes a success settlement");
    assert_eq!(
        release.outcome,
        AnalyticalAttemptOutcome::Success,
        "the settlement carries the outcome the stream settled with"
    );
    assert_eq!(
        transport.releases().len(),
        2,
        "each accepted reservation is returned exactly once"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_attempts()
            .expect("the supervisor reports live attempts"),
        0,
        "the attempt is joined before the graph is removed"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "successful cleanup removes the graph entry"
    );
    assert_eq!(
        fixture
            .supervisor
            .draining_graphs()
            .expect("the supervisor reports retained cleanup"),
        0,
        "a settled graph retains no cleanup"
    );
    drop(admitted);
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        0,
        "the query envelope returns to the process root exactly once"
    );
}

/// Dropping the owner revokes every follower before it returns.
///
/// The raw drop path: no settle and no await. Every follower grant must be
/// closed, the attempt abandoned, the graph
/// cancelled and refusing new work, all observable the instant `drop`
/// returns — which is what lets the leader stream release its active-read
/// claim right after. Only the envelope is returned afterwards.
///
/// # Panics
///
/// Panics when anything revocable is still live after the drop returns,
/// or when the envelope and its admission are not returned.
async fn assert_owner_drop_revokes_before_returning() {
    let fixture = GraphFixture::new(Utc::now());
    let oracle = fixture_oracle_role();
    let leased = lease_over_lossy_peers(&fixture, &oracle, 2);
    let (admitted, mut ownership, transport) = *leased;
    ownership
        .publish_participants()
        .await
        .expect("every addressed follower accepted its reservation");
    let graph = ownership.key().graph();
    let cancel = ownership.cancellation().clone();
    assert!(
        ownership.retain_admission(admitted).is_ok(),
        "the live graph takes this query's admission permit"
    );

    drop(ownership);
    assert_eq!(
        transport.releases().len(),
        2,
        "every follower grant is closed before the drop returns"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_attempts()
            .expect("the supervisor reports live attempts"),
        0,
        "the attempt is abandoned before the drop returns"
    );
    assert!(
        cancel.is_cancelled(),
        "the attempt's descendants are cancelled"
    );
    assert!(
        fixture.supervisor.ensure_graph_active(graph).is_err(),
        "the dropped graph admits no new work"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "the dropped graph is released before the drop returns"
    );
    assert_eq!(
        fixture
            .supervisor
            .draining_graphs()
            .expect("the supervisor reports retained cleanup"),
        0,
        "an idle dropped graph retains nothing"
    );
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        0,
        "a dropped owner still returns the query envelope"
    );
    assert_eq!(
        transport.releases().len(),
        2,
        "each follower grant was closed exactly once"
    );
}

/// Cleanup that cannot be confirmed retains ownership and fails readiness.
///
/// # Panics
///
/// Panics when a failed cleanup publishes success, releases the graph, or
/// leaves the node advertising readiness.
async fn assert_cleanup_failure_retains_draining_ownership() {
    let fixture = GraphFixture::new(Utc::now());
    let oracle = fixture_oracle_role();
    let leased = lease_over_lossy_peers(&fixture, &oracle, 2);
    let (admitted, mut ownership, _transport) = *leased;
    ownership
        .publish_participants()
        .await
        .expect("every addressed follower accepted its reservation");
    // A stage the settlement sequence cannot reach: it is not this graph's
    // own attempt, so joining that attempt leaves it live and the graph
    // cannot be confirmed released.
    let graph = ownership.key().graph();
    let stray = fixture
        .supervisor
        .spawn_attempt(stray_attempt_key(graph))
        .expect("an active graph admits one more stage");
    let error = ownership
        .settle(AnalyticalAttemptOutcome::Success)
        .await
        .expect_err("a cleanup failure prevents a success terminal");
    assert!(
        matches!(error, BifrostError::Internal { .. }),
        "an unconfirmed cleanup is reported, not logged and ignored: {error:?}"
    );
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        1,
        "a failed cleanup retains the graph rather than releasing it"
    );
    assert_eq!(
        fixture
            .supervisor
            .draining_graphs()
            .expect("the supervisor reports retained cleanup"),
        1,
        "the retained graph is visible as draining"
    );
    assert!(
        fixture
            .supervisor
            .graph_settlement_failure(graph)
            .expect("the supervisor reports why cleanup failed")
            .is_some(),
        "the retained graph names why its cleanup could not be confirmed"
    );
    assert!(
        !fixture.execution_handle().is_healthy(),
        "a node retaining an unsettled graph does not advertise readiness"
    );
    drop(stray);
    let inspection = fixture
        .supervisor
        .shutdown()
        .expect("shutdown reaches the retained residue");
    assert_eq!(
        (inspection.graphs_released, inspection.graphs_retained),
        (0, 1),
        "shutdown reports the retained graph as residue instead of sweeping it"
    );
    drop(admitted);
}

/// An idle graph whose query ended by its deadline releases cleanly.
///
/// A query that ends by its deadline begins cleanup at or after that
/// instant. Nothing is left to wait for at release, so the deadline having
/// passed cannot turn a clean cleanup into retained residue.
///
/// # Panics
///
/// Panics when the settlement fails or leaves the graph retained.
async fn assert_an_idle_graph_past_the_deadline_is_released() {
    let fixture = GraphFixture::new(Utc::now());
    let oracle = fixture_oracle_role();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
    // Nothing is ever reserved: the only owner this settlement has left to
    // release is the envelope itself.
    let leased = lease_over_lossy_peers_until(&fixture, &oracle, 0, deadline);
    let (admitted, ownership, _transport) = *leased;
    tokio::time::sleep_until(deadline + Duration::from_millis(30)).await;
    ownership
        .settle(AnalyticalAttemptOutcome::Cancelled)
        .await
        .expect("an idle graph releases after its deadline");
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "the released graph is removed"
    );
    assert_eq!(
        fixture
            .supervisor
            .draining_graphs()
            .expect("the supervisor reports retained cleanup"),
        0,
        "nothing is retained, so readiness is unaffected"
    );
    drop(admitted);
}

/// A leader query owns exactly one envelope, and its graph is that pool.
///
/// Everything the leader builds after admission — the registered graph, its
/// `RuntimeEnv`, and the session `DataFusion` plans and exchanges allocate
/// from — has to resolve to the single pool the admitted guard already paid
/// for. A second acquisition anywhere on that path would double-charge the
/// process governor for one query, so this proves the envelope is
/// transferred rather than re-acquired, that the transfer is exactly once,
/// and that a different query still gets a different pool.
///
/// # Panics
///
/// Panics when the fixture cannot admit, lease, or settle, which would make
/// every ownership assertion below vacuous.
/// Asserts that a cancelled analytical lease releases both its supervisor
/// graph entry and its process-root analytical query count cleanly.
///
/// # Panics
///
/// Panics if settlement fails or any graph/envelope count remains non-zero.
async fn settle_and_assert_analytical_released(
    fixture: &GraphFixture,
    oracle: &crate::resources::OracleResources,
    ownership: AnalyticalAttemptOwnership,
    admitted: super::super::admission::AdmittedQueryGuard,
) {
    ownership
        .settle(AnalyticalAttemptOutcome::Cancelled)
        .await
        .expect("a cancelled leader attempt settles its graph");
    drop(admitted);
    assert_eq!(
        fixture
            .supervisor
            .live_graphs()
            .expect("the supervisor reports live graphs"),
        0,
        "settlement releases the graph that owned the envelope"
    );
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        0,
        "the transferred envelope returns to the process root exactly once"
    );
}

#[tokio::test]
async fn analytical_graph_reuses_one_query_pool_per_process() {
    let now = Utc::now();
    let deadline = now + chrono::Duration::seconds(60);
    let fixture = GraphFixture::new(now);
    let handle = fixture.execution_handle();
    let oracle = fixture_oracle_role();

    let resources = oracle
        .try_acquire_query(OracleResourceRequest::for_class(QueryClass::Analytical, 8))
        .expect("an idle Oracle admits one analytical query");
    let pool = Arc::clone(resources.execution().memory_pool());
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        1,
        "admission charges the process root exactly one analytical envelope"
    );

    let (mut admitted, _shared, _cancel) = super::super::admission::admitted_guard_for_test();
    admitted.install_query_resources_for_test(resources);
    let attempt = fixture_attempt(101, 102);
    let cut = super::super::participant_cut::tests::analytical_cut(
        now,
        fixture.node_id.as_uuid().as_u128(),
        deadline,
    );
    let context = context_for_leasing();
    let (session, ownership) = handle
        .lease_session(super::AnalyticalLeaseInputs {
            attempt: &attempt,
            cut: &cut,
            context: &context,
            admitted: &mut admitted,
            config: min_grant_lease_config(),
            deadline: tokio::time::Instant::now() + Duration::from_mins(1),
        })
        .expect("the leader leases one session from its admitted envelope");

    // Leasing is a transfer, not an acquisition: the root still sees one.
    assert_eq!(
        oracle
            .snapshot()
            .expect("the fixture root reports live ownership")
            .oracle_analytical_queries,
        1,
        "leasing a session must not admit a second leader envelope"
    );
    let graph = AnalyticalGraphKey::new(attempt.public_query_id, attempt.datafusion_query_id);
    let installed = fixture
        .supervisor
        .graph_runtime(graph)
        .expect("the leased graph is registered")
        .runtime()
        .memory_pool
        .clone();
    assert!(
        Arc::ptr_eq(&pool, &installed),
        "the registered graph installs the admitted envelope's own pool"
    );
    assert!(
        Arc::ptr_eq(&pool, &session.runtime_env().memory_pool),
        "the leader session plans and exchanges against that same pool"
    );

    // Operators and exchanges share one counter, so an allocation made
    // through the session is visible on the graph's pool.
    let consumer = datafusion::execution::memory_pool::MemoryConsumer::new("fixture-exchange");
    let reservation = consumer.register(&session.runtime_env().memory_pool);
    reservation
        .try_grow(4096)
        .expect("the admitted grant covers a small exchange allocation");
    assert!(
        installed.reserved() >= 4096,
        "an allocation made through the session is charged to the graph's pool"
    );

    assert_envelope_moved_once(&oracle, &pool, &mut admitted);

    drop(reservation);
    drop(session);
    settle_and_assert_analytical_released(&fixture, &oracle, ownership, admitted).await;
}

include!("tests/ingress_and_reservations.rs");
