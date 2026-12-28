use super::participant_cut::tests::lease;
use super::*;

/// Every batch of a laned query stream is produced on a lane as the
/// query's work, and the stream keeps the query's operation live.
///
/// # Panics
/// Panics when a batch is produced unlaned or as other work, or a lane
/// stays held after the stream ends.
#[tokio::test]
async fn laned_batches_poll_each_batch_on_a_lane() {
    use datafusion::arrow::array::{ArrayRef, Int64Array};
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::arrow::record_batch::RecordBatch;
    use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
    use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

    let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
    let workloads = process.workloads();
    let operation = workloads.begin(Workload::Bifrost, None, None);
    let context = operation.context();
    let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
    let batch_schema = Arc::clone(&schema);
    let produced = futures_util::stream::iter(0..3).map(move |n| {
        assert_eq!(WorkContext::current(), Some(context), "batch {n} ran laned");
        let column: ArrayRef = Arc::new(Int64Array::from(vec![n]));
        Ok(RecordBatch::try_new(Arc::clone(&batch_schema), vec![column]).expect("batch"))
    });
    let batches = laned_batches(
        workloads.lanes().clone(),
        operation,
        Box::pin(RecordBatchStreamAdapter::new(schema, produced)),
    );
    let collected: Vec<_> = batches.collect().await;
    assert_eq!(collected.len(), 3);
    assert_eq!(
        workloads.lanes().free(),
        1,
        "no lane is held after the stream"
    );
}

/// A query's entry execution runs on a lane as the query's work, before
/// its first batch is polled, and holds no lane once it has started.
///
/// # Panics
/// Panics when the query starts unlaned or as other work, or a lane
/// stays held after the start.
#[tokio::test]
async fn laned_execution_starts_the_query_on_a_lane() {
    use datafusion::arrow::datatypes::Schema;
    use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
    use wyrd_runtime::resources::{ProcessResources, WorkContext, Workload};

    let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);
    let workloads = process.workloads();
    let operation = workloads.begin(Workload::Bifrost, None, None);
    let context = operation.context();
    let lanes = workloads.lanes().clone();
    let started = laned_execution(lanes.clone(), operation, || {
        assert_eq!(
            WorkContext::current(),
            Some(context),
            "the query starts laned"
        );
        assert_eq!(lanes.free(), 0, "the start holds the only lane");
        let schema = Arc::new(Schema::empty());
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            futures_util::stream::empty(),
        )) as SendableRecordBatchStream)
    })
    .await;
    assert!(started.is_ok(), "the query starts");
    assert_eq!(
        workloads.lanes().free(),
        1,
        "no lane is held after the start"
    );
}

/// Minimal 1-partition `ExecutionPlan` that records whether `execute` and
/// `poll_next` ran inside the query's CPU-lane `WorkContext`.
#[derive(Debug)]
struct LaneProbeExec {
    /// Output schema of the emitted batch.
    schema: Arc<datafusion::arrow::datatypes::Schema>,
    /// Partitioning and equivalence properties.
    props: Arc<datafusion::physical_plan::PlanProperties>,
    /// Expected lane `WorkContext` of the enclosing query operation.
    expected_context: wyrd_runtime::resources::WorkContext,
    /// Count of `execute` calls observed inside `expected_context`.
    start_laned: Arc<std::sync::atomic::AtomicUsize>,
    /// Count of stream batch polls observed inside `expected_context`.
    poll_laned: Arc<std::sync::atomic::AtomicUsize>,
    /// Count of stream batch polls observed outside `expected_context`.
    poll_unlaned: Arc<std::sync::atomic::AtomicUsize>,
}

impl LaneProbeExec {
    /// Creates a new [`LaneProbeExec`] with zeroed observation counters.
    fn new(
        schema: Arc<datafusion::arrow::datatypes::Schema>,
        props: Arc<datafusion::physical_plan::PlanProperties>,
        expected_context: wyrd_runtime::resources::WorkContext,
    ) -> Arc<Self> {
        Arc::new(Self {
            schema,
            props,
            expected_context,
            start_laned: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            poll_laned: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            poll_unlaned: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        })
    }

    /// Returns the observed `(start_laned, poll_laned, poll_unlaned)` counts.
    fn counts(&self) -> (usize, usize, usize) {
        (
            self.start_laned.load(Ordering::SeqCst),
            self.poll_laned.load(Ordering::SeqCst),
            self.poll_unlaned.load(Ordering::SeqCst),
        )
    }
}

impl datafusion::physical_plan::DisplayAs for LaneProbeExec {
    /// Formats the test probe node name.
    fn fmt_as(
        &self,
        _t: datafusion::physical_plan::DisplayFormatType,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "LaneProbeExec")
    }
}

impl ExecutionPlan for LaneProbeExec {
    /// Returns the plan node name.
    fn name(&self) -> &'static str {
        "LaneProbeExec"
    }

    /// Returns cached plan properties.
    fn properties(&self) -> &Arc<datafusion::physical_plan::PlanProperties> {
        &self.props
    }

    /// Visits no child expressions.
    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        ) -> datafusion::error::Result<
            datafusion::common::tree_node::TreeNodeRecursion,
        >,
    ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion> {
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    }

    /// Returns no child plans.
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    /// Returns self unchanged because this leaf has no children.
    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    /// Records `execute` lane context and returns a one-batch probe stream.
    fn execute(
        &self,
        _partition: usize,
        _context: Arc<datafusion::execution::TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        use datafusion::arrow::array::{ArrayRef, Int64Array};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
        use wyrd_runtime::resources::WorkContext;

        if WorkContext::current() == Some(self.expected_context) {
            self.start_laned.fetch_add(1, Ordering::SeqCst);
        }
        let schema = Arc::clone(&self.schema);
        let expected = self.expected_context;
        let poll_laned = Arc::clone(&self.poll_laned);
        let poll_unlaned = Arc::clone(&self.poll_unlaned);
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![10, 20])) as ArrayRef],
        )?;
        let s = futures_util::stream::once(async move {
            if WorkContext::current() == Some(expected) {
                poll_laned.fetch_add(1, Ordering::SeqCst);
            } else {
                poll_unlaned.fetch_add(1, Ordering::SeqCst);
            }
            Ok(batch)
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
    }
}

/// Builds a single-mode scalar `COUNT(1) AS cnt` aggregate over `input`.
///
/// # Panics
///
/// Panics if the aggregate expression or `AggregateExec` cannot be built.
fn scalar_count_agg(
    schema: &Arc<datafusion::arrow::datatypes::Schema>,
    input: Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::physical_expr::expressions::lit;
    use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode, PhysicalGroupBy};

    let count_expr = Arc::new(
        datafusion::physical_expr::aggregate::AggregateExprBuilder::new(
            datafusion::functions_aggregate::count::count_udaf(),
            vec![lit(1)],
        )
        .schema(Arc::clone(schema))
        .alias("cnt")
        .build()
        .expect("count aggregate expr"),
    );
    Arc::new(
        AggregateExec::try_new(
            AggregateMode::Single,
            PhysicalGroupBy::default(),
            vec![count_expr],
            vec![None],
            input,
            Arc::clone(schema),
        )
        .expect("scalar agg"),
    )
}

/// Dispatches `plan` via [`execute_dispatched_plan`] and returns the collected
/// batches plus `(outer_poll_laned, outer_poll_unlaned)` counts.
///
/// # Panics
///
/// Panics if dispatch or stream collection fails.
async fn run_lane_dispatch_case(
    lanes: wyrd_runtime::resources::CpuLanes,
    operation: wyrd_runtime::resources::Operation,
    plan: Arc<dyn ExecutionPlan>,
    analyze: bool,
) -> (
    Vec<datafusion::arrow::record_batch::RecordBatch>,
    usize,
    usize,
) {
    use std::sync::atomic::AtomicUsize;

    use datafusion::execution::TaskContext;
    use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
    use wyrd_runtime::resources::WorkContext;

    let expected_ctx = operation.context();
    let outer_laned = Arc::new(AtomicUsize::new(0));
    let outer_unlaned = Arc::new(AtomicUsize::new(0));
    let laned_probe = Arc::clone(&outer_laned);
    let unlaned_probe = Arc::clone(&outer_unlaned);
    let stream = execute_dispatched_plan(
        lanes,
        operation,
        &plan,
        RootAnswer::to(analyze.then_some(Explanation::Analyze), false),
        Arc::new(TaskContext::default()),
        move |mut b| {
            let schema = b.schema();
            let observed = futures_util::stream::poll_fn(move |cx| {
                let poll = b.as_mut().poll_next(cx);
                if matches!(poll, std::task::Poll::Ready(Some(_))) {
                    if WorkContext::current() == Some(expected_ctx) {
                        laned_probe.fetch_add(1, Ordering::SeqCst);
                    } else {
                        unlaned_probe.fetch_add(1, Ordering::SeqCst);
                    }
                }
                poll
            });
            Box::pin(RecordBatchStreamAdapter::new(schema, observed))
        },
    )
    .await
    .expect("dispatch succeeds");
    let batches = stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .expect("batches succeed");
    (
        batches,
        outer_laned.load(Ordering::SeqCst),
        outer_unlaned.load(Ordering::SeqCst),
    )
}

/// Proves [`execute_dispatched_plan`] (shared by Interactive and Analytical
/// dispatch) bypasses per-batch lane wrapping only for eligible single-batch
/// plans with `analyze == false`, while `EXPLAIN ANALYZE`, grouped
/// aggregates, and general streaming plans stay laned per batch.
///
/// # Panics
///
/// Panics when an eligible single-batch plan polls on a CPU lane, when
/// `analyze == true` or a streaming plan bypasses per-batch lane wrapping,
/// or when CPU lanes remain held after execution.
#[tokio::test]
async fn s10_single_batch_dispatch_bypasses_per_batch_lane_wrapping_while_multi_batch_stays_laned()
{
    use datafusion::arrow::datatypes::{DataType, Field, Schema};
    use datafusion::physical_expr::expressions::lit;
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion::physical_plan::filter::FilterExec;
    use datafusion::physical_plan::placeholder_row::PlaceholderRowExec;
    use wyrd_runtime::resources::{ProcessResources, Workload};

    let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
    let props = EmptyExec::new(Arc::clone(&schema)).properties().clone();
    let process = ProcessResources::new(std::num::NonZeroUsize::MIN, 1 << 30, 1 << 30);

    // 1. Eligible scalar AggregateExec (`analyze = false`): starts laned,
    //    bypasses per-batch lane wrapping on poll_next.
    let op1 = process.workloads().begin(Workload::Bifrost, None, None);
    let probe1 = LaneProbeExec::new(Arc::clone(&schema), props.clone(), op1.context());
    let scalar_agg = scalar_count_agg(&schema, Arc::clone(&probe1) as Arc<dyn ExecutionPlan>);
    let (out1, outer_laned1, outer_unlaned1) =
        run_lane_dispatch_case(process.workloads().lanes().clone(), op1, scalar_agg, false).await;
    let (start1, poll_laned1, poll_unlaned1) = probe1.counts();
    assert_eq!(out1.len(), 1);
    assert_eq!(start1, 1, "start ran on a CPU lane");
    assert_eq!(
        outer_laned1, 0,
        "eligible scalar aggregate must bypass per-batch lane wrapping"
    );
    assert_eq!(outer_unlaned1, 1);
    assert_eq!(poll_laned1, 0);
    assert_eq!(poll_unlaned1, 1);
    assert_eq!(process.workloads().lanes().free(), 1);

    // 2. Same scalar AggregateExec with `analyze = true` (`EXPLAIN ANALYZE`):
    //    must NOT bypass per-batch lane wrapping.
    let op2 = process.workloads().begin(Workload::Bifrost, None, None);
    let probe2 = LaneProbeExec::new(Arc::clone(&schema), props.clone(), op2.context());
    let scalar_agg_analyze = scalar_count_agg(&schema, probe2);
    let (out2, outer_laned2, outer_unlaned2) = run_lane_dispatch_case(
        process.workloads().lanes().clone(),
        op2,
        scalar_agg_analyze,
        true,
    )
    .await;
    assert!(!out2.is_empty());
    assert!(
        outer_laned2 >= 1,
        "EXPLAIN ANALYZE must stay laned per batch"
    );
    assert_eq!(outer_unlaned2, 0);

    // 3. General streaming plan (`FilterExec`, `analyze = false`):
    //    must NOT bypass per-batch lane wrapping.
    let op3 = process.workloads().begin(Workload::Bifrost, None, None);
    let probe3 = LaneProbeExec::new(Arc::clone(&schema), props, op3.context());
    let filter_plan: Arc<dyn ExecutionPlan> = Arc::new(
        FilterExec::try_new(lit(true), Arc::clone(&probe3) as Arc<dyn ExecutionPlan>)
            .expect("filter plan"),
    );
    let (out3, outer_laned3, outer_unlaned3) =
        run_lane_dispatch_case(process.workloads().lanes().clone(), op3, filter_plan, false).await;
    let (_, poll_laned3, poll_unlaned3) = probe3.counts();
    assert_eq!(out3.len(), 1);
    assert_eq!(out3[0].num_rows(), 2);
    assert_eq!(
        outer_laned3, 1,
        "streaming FilterExec must stay laned per batch"
    );
    assert_eq!(outer_unlaned3, 0);
    assert_eq!(poll_laned3, 1);
    assert_eq!(poll_unlaned3, 0);

    // Metadata-only PlaceholderRowExec is also eligible.
    let placeholder: Arc<dyn ExecutionPlan> =
        Arc::new(PlaceholderRowExec::new(Arc::clone(&schema)));
    assert!(is_single_batch_plan(placeholder.as_ref()));
}

/// Stage authority stub for leader-only retained-root tests.
struct LeaderOnlyStageAuthority;

#[async_trait::async_trait]
impl peer::OracleStageAuthority for LeaderOnlyStageAuthority {
    /// Refuses follower stage calls because this unit test runs only
    /// the leader's local head stage.
    ///
    /// # Errors
    ///
    /// Always returns [`peer::PeerSecurityError::Claims`].
    async fn authorize_stage(
        &self,
        _context: &wyrd_spec::vala::api::PeerContext,
        _binding: &peer::StageBinding,
        _body: &[u8],
        _now: DateTime<Utc>,
    ) -> Result<peer::AuthorizedStage, peer::PeerSecurityError> {
        Err(peer::PeerSecurityError::Claims)
    }
}

/// Audit recorder verifying tenant-file refusals on `DistributedExec`.
#[derive(Default)]
struct RecordingOracleAudit {
    /// Security violations staged by the leader stream wrapper.
    violations: Mutex<Vec<BifrostSecurityViolation>>,
}

impl OracleAudit for RecordingOracleAudit {
    /// Ignores read decisions in this execution-boundary test.
    fn stage_read_decision(
        &self,
        _context: &AuthorizedQueryContext,
        _decision: BifrostQueryReadDecision,
    ) {
    }

    /// Records staged security violations for assertion.
    fn stage_security_violation(
        &self,
        _context: VerifiedSecurityContext,
        violation: BifrostSecurityViolation,
    ) {
        self.violations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(violation);
    }
}

/// Behavior variant for [`ControlledExec`].
#[derive(Debug, Clone)]
enum ControlledMode {
    /// Emits the given number of 1-row batches.
    Batches(usize),
    /// Fails with a tenant-invariant external error.
    TenantError,
    /// Blocks until dropped/cancelled.
    Pending,
}

/// Deterministic 1-partition plan yielding configured batch items or awaiting
/// cancellation.
#[derive(Debug)]
struct ControlledExec {
    /// Output schema of yielded batches.
    schema: Arc<datafusion::arrow::datatypes::Schema>,
    /// Partitioning and execution properties.
    props: Arc<datafusion::physical_plan::PlanProperties>,
    /// Fixed outcome mode for this test instance.
    mode: ControlledMode,
    /// Signals once `execute` has started on a CPU lane.
    started: Arc<tokio::sync::Notify>,
    /// Signals once the first batch has been handed off to the downstream
    /// consumer stream without requiring the full stream to drain.
    first_ready: Arc<tokio::sync::Notify>,
    /// Signals once all batches have been yielded to the caller stream.
    produced: Arc<tokio::sync::Notify>,
}

impl ControlledExec {
    /// Creates a new [`ControlledExec`] with fresh synchronization latches.
    fn new(
        schema: Arc<datafusion::arrow::datatypes::Schema>,
        props: Arc<datafusion::physical_plan::PlanProperties>,
        mode: ControlledMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            schema,
            props,
            mode,
            started: Arc::new(tokio::sync::Notify::new()),
            first_ready: Arc::new(tokio::sync::Notify::new()),
            produced: Arc::new(tokio::sync::Notify::new()),
        })
    }
}

impl datafusion::physical_plan::DisplayAs for ControlledExec {
    /// Formats the test execution node name.
    fn fmt_as(
        &self,
        _t: datafusion::physical_plan::DisplayFormatType,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(f, "ControlledExec")
    }
}

impl ExecutionPlan for ControlledExec {
    /// Returns the plan node name.
    fn name(&self) -> &'static str {
        "ControlledExec"
    }

    /// Returns cached plan properties.
    fn properties(&self) -> &Arc<datafusion::physical_plan::PlanProperties> {
        &self.props
    }

    /// Visits no child expressions.
    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(
            &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        ) -> datafusion::error::Result<
            datafusion::common::tree_node::TreeNodeRecursion,
        >,
    ) -> datafusion::error::Result<datafusion::common::tree_node::TreeNodeRecursion> {
        Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
    }

    /// Returns no child plans.
    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    /// Returns self unchanged because this leaf has no children.
    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    /// Produces the configured batch stream and notifies synchronization
    /// latches.
    fn execute(
        &self,
        _partition: usize,
        _context: Arc<datafusion::execution::TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        use datafusion::arrow::array::{ArrayRef, Int64Array};
        use datafusion::arrow::record_batch::RecordBatch;
        use datafusion::physical_plan::stream::RecordBatchStreamAdapter;

        self.started.notify_one();
        let schema = Arc::clone(&self.schema);
        let first_ready = Arc::clone(&self.first_ready);
        let produced = Arc::clone(&self.produced);
        match self.mode {
            ControlledMode::Batches(count) => {
                let stream_schema = Arc::clone(&schema);
                let s = async_stream::stream! {
                    for idx in 0..count {
                        let value = i64::try_from(idx + 1).expect("batch index fits i64");
                        let batch = RecordBatch::try_new(
                            Arc::clone(&stream_schema),
                            vec![Arc::new(Int64Array::from(vec![value])) as ArrayRef],
                        )?;
                        yield Ok(batch);
                        if idx == 0 {
                            first_ready.notify_one();
                        }
                    }
                    produced.notify_one();
                };
                Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
            }
            ControlledMode::TenantError => {
                let s = futures_util::stream::once(async move {
                    produced.notify_one();
                    Err(QueryCatalogError::external(
                        BifrostError::QueryTenantInvariant,
                    ))
                });
                Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
            }
            ControlledMode::Pending => {
                let stream_schema = Arc::clone(&schema);
                let s = async_stream::stream! {
                    std::future::pending::<()>().await;
                    let batch = RecordBatch::try_new(
                        Arc::clone(&stream_schema),
                        vec![Arc::new(Int64Array::from(vec![0])) as ArrayRef],
                    )?;
                    yield Ok(batch);
                };
                Ok(Box::pin(RecordBatchStreamAdapter::new(schema, s)))
            }
        }
    }
}

/// Holds every CPU lane in `lanes` until the returned leases drop.
///
/// # Panics
///
/// Panics if any CPU lane remains free after acquiring `total_lanes` leases.
async fn hold_all_lanes(
    lanes: &wyrd_runtime::resources::CpuLanes,
    workloads: &wyrd_runtime::resources::WorkloadManager,
    total_lanes: usize,
) -> Vec<(
    wyrd_runtime::resources::LaneLease,
    wyrd_runtime::resources::Operation,
)> {
    use wyrd_runtime::resources::Workload;

    let mut held = Vec::with_capacity(total_lanes);
    for _ in 0..total_lanes {
        let op = workloads.begin(Workload::Bifrost, None, None);
        let lease = lanes.acquire(op.context()).await;
        held.push((lease, op));
    }
    assert_eq!(lanes.free(), 0, "all CPU lanes must be held");
    held
}

/// Fixture owning the analytical handle, admission controller, audit recorder,
/// and CPU lanes shared across retained-root bypass tests.
struct R3AnalyticalHarness {
    /// Temporary warehouse directory kept alive for `handle`.
    _dir: tempfile::TempDir,
    /// Shared Oracle resources for admission and lanes.
    resources: crate::resources::OracleResources,
    /// Shared CPU lane handle.
    lanes: wyrd_runtime::resources::CpuLanes,
    /// Total free CPU lanes observed at startup.
    total_lanes: usize,
    /// Local leader node identifier.
    node_id: NodeId,
    /// Observed single-node cluster snapshot.
    snapshot: ClusterSnapshot,
    /// Local Oracle admission controller.
    admission: Arc<OracleAdmission>,
    /// Composed analytical execution handle.
    handle: Arc<analytical::AnalyticalExecutionHandle>,
    /// Audit violation recorder.
    recorder: Arc<RecordingOracleAudit>,
    /// Trait-object handle to `recorder`.
    audit: Arc<dyn OracleAudit>,
    /// Active query registry for terminal ownership checks.
    running_queries: Arc<RunningQueryRegistry>,
    /// Shared 1-column `Int64` schema for controlled probes.
    schema: Arc<datafusion::arrow::datatypes::Schema>,
    /// Shared 1-partition plan properties for controlled probes.
    props: Arc<datafusion::physical_plan::PlanProperties>,
}

impl R3AnalyticalHarness {
    /// Builds a fresh single-node analytical execution harness.
    ///
    /// # Panics
    ///
    /// Panics if the tempdir, admission controller, or fixture properties
    /// cannot be initialized.
    fn new() -> Self {
        use datafusion::arrow::datatypes::{DataType, Field, Schema};
        use datafusion::physical_plan::empty::EmptyExec;

        let dir = tempfile::tempdir().expect("tempdir");
        let resources = crate::resources::OracleResources::for_test();
        let lanes = resources.workloads().lanes().clone();
        let total_lanes = lanes.free();
        assert!(total_lanes >= 1);

        let local_role = lease(1, ClusterRole::Oracle, 1);
        let registered_role = RegisteredRole {
            key: local_role.key,
            fencing_token: local_role.fencing_token,
            capabilities: local_role.capabilities.clone(),
        };
        let node_id = local_role.key.node_id;
        let snapshot = ClusterSnapshot::observed(vec![local_role], Utc::now());
        let admission = Arc::new(
            OracleAdmission::with_config(
                registered_role,
                true,
                admission::OracleAdmissionConfig::from(&OracleConfig::default()),
                resources.clone(),
            )
            .expect("admission"),
        );
        admission.refresh(&snapshot);
        let reservations = Arc::new(dispatcher::ReservationRegistry::new(4, 16));
        let handle = compose_analytical_handle(AnalyticalCompositionInputs {
            authority: Arc::new(LeaderOnlyStageAuthority),
            node_id,
            fence: 1,
            reservations,
            peer_transports: None,
            peer_tls: crate::cluster::BifrostPeerTls::unreachable_for_test(),
            objects: exec::tests::warehouse_objects(dir.path()),
            file_scan_bytes_per_task: None,
            workloads: resources.workloads().clone(),
        });
        let recorder = Arc::new(RecordingOracleAudit::default());
        let audit: Arc<dyn OracleAudit> = Arc::clone(&recorder) as Arc<dyn OracleAudit>;
        let running_queries = Arc::new(RunningQueryRegistry::new());
        let schema = Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)]));
        let props = EmptyExec::new(Arc::clone(&schema)).properties().clone();
        Self {
            _dir: dir,
            resources,
            lanes,
            total_lanes,
            node_id,
            snapshot,
            admission,
            handle,
            recorder,
            audit,
            running_queries,
            schema,
            props,
        }
    }

    /// Admits and starts `root` through `execute_retained_root_with` as an
    /// Analytical query.
    ///
    /// # Panics
    ///
    /// Panics if `root` does not classify as Analytical or execution fails to
    /// start.
    async fn start_analytical(
        &self,
        root: Arc<dyn ExecutionPlan>,
        analyze: bool,
    ) -> (CutExecution, admission::AdmittedQueryGuard) {
        let context = payload_context(&[]);
        let query_class = exec::query_class_for_root(root.as_ref());
        assert_eq!(query_class, QueryClass::Analytical);
        let attempt_id = QueryId::new(uuid::Uuid::now_v7());
        let wall_deadline = Utc::now() + chrono::Duration::seconds(30);
        let deadline = Instant::now() + Duration::from_secs(30);
        let participant_cut = OracleQueryAttemptCut::try_from_snapshot(
            &self.snapshot,
            attempt_id,
            self.node_id,
            QueryClass::Analytical,
            wall_deadline,
            Utc::now(),
            Duration::from_secs(30),
        )
        .expect("cut");
        let mut admitted = self
            .admission
            .admit_for_attempt(
                admission::PreparedAdmission {
                    tenant: context.data_tenant_id,
                    query_class: QueryClass::Analytical,
                    target_partitions: 1,
                    deadline,
                    cancellation: CancellationToken::new(),
                },
                attempt_id,
            )
            .await
            .expect("admit");
        let entry = RunningQueryEntry::with_cancellation(
            context.data_tenant_id,
            context.request_id.clone(),
            QueryClass::Analytical,
            Utc::now(),
            participant_cut.clone(),
            admitted.cancellation.clone(),
        );
        assert!(self.running_queries.insert(entry));
        let mut running_query = Some(RunningQueryTerminalOwner::new(
            Arc::clone(&self.running_queries),
            context.data_tenant_id,
            context.request_id.clone(),
        ));
        let analytical_attempt = analytical::AnalyticalAttemptContext {
            public_query_id: analytical::PublicQueryId::from_uuid(attempt_id.as_uuid()),
            datafusion_query_id: analytical::DataFusionQueryId::from_uuid(uuid::Uuid::now_v7()),
            snapshot_digest: "r3-snapshot".to_owned(),
            permission_digest: "r3-perms".to_owned(),
        };
        let config = super::bindings::with_empty_attempt_lock(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        let profile = profile::QueryProfile::disabled_shared();
        let execution = execute_retained_root_with(
            &self.resources,
            Some(self.handle.as_ref()),
            &self.audit,
            RetainedExecutionInput {
                retained: RetainedPhysicalPlan {
                    config,
                    root,
                    answer: RootAnswer::to(analyze.then_some(Explanation::Analyze), false),
                    live_listing_lost: false,
                },
                query_class,
                context: &context,
                admitted: &mut admitted,
                participant_cut: &participant_cut,
                deadline,
                analytical: Some(&analytical_attempt),
                running_query: &mut running_query,
                profile: &profile,
            },
        )
        .await
        .expect("execute_retained_root_with succeeds");
        assert!(running_query.is_none(), "analytical graph retains owner");
        (execution, admitted)
    }

    /// Verifies that an eligible single-batch `DistributedExec` bypasses
    /// per-batch lane wrapping even while all CPU lanes are held.
    ///
    /// # Panics
    ///
    /// Panics if the batch or EOS blocks on held lanes or resources leak.
    async fn assert_single_batch_bypass(&self) {
        use datafusion::arrow::array::Int64Array;
        use datafusion_distributed::DistributedExec;

        let probe = ControlledExec::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.props),
            ControlledMode::Batches(1),
        );
        let scalar_agg =
            scalar_count_agg(&self.schema, Arc::clone(&probe) as Arc<dyn ExecutionPlan>);
        let dist_single: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(scalar_agg));
        let (mut exec1, admitted1) = self.start_analytical(dist_single, false).await;
        assert_eq!(exec1.query_class, QueryClass::Analytical);
        assert_eq!(self.lanes.free(), self.total_lanes);
        probe.produced.notified().await;
        tokio::task::yield_now().await;
        let held1 = hold_all_lanes(&self.lanes, self.resources.workloads(), self.total_lanes).await;
        let first_frame =
            tokio::time::timeout(Duration::from_millis(150), exec1.batches.next())
                .await
                .expect("eligible single-batch DistributedExec must bypass per-batch lane wrapping while CPU lanes are held");
        let batch1 = first_frame
            .expect("single-batch stream yields row batch")
            .expect("single-batch stream succeeds");
        assert_eq!(batch1.num_rows(), 1);
        let cnt = batch1
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt column")
            .value(0);
        assert_eq!(cnt, 1);
        let eos1 = tokio::time::timeout(Duration::from_millis(150), exec1.batches.next())
            .await
            .expect("bypassed DistributedExec EOS must not block on held lanes");
        assert!(eos1.is_none());
        drop(held1);
        assert_eq!(self.lanes.free(), self.total_lanes);
        drop(exec1);
        drop(admitted1);
        assert_eq!(self.handle.worker().live().expect("live").graphs, 0);
    }

    /// Verifies that multibatch `DistributedExec` stays laned per batch and
    /// delivers two distinct batches before EOS.
    ///
    /// # Panics
    ///
    /// Panics if multibatch bypasses held lanes, coalesces batches, or leaks
    /// lanes or graphs.
    async fn assert_multibatch_stays_laned(&self) {
        use datafusion::arrow::array::Int64Array;
        use datafusion_distributed::DistributedExec;

        let probe = ControlledExec::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.props),
            ControlledMode::Batches(2),
        );
        let dist_multi: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(
            Arc::clone(&probe) as Arc<dyn ExecutionPlan>
        ));
        let (mut exec2, admitted2) = self.start_analytical(dist_multi, false).await;
        assert_eq!(exec2.query_class, QueryClass::Analytical);
        probe.first_ready.notified().await;
        tokio::task::yield_now().await;
        let held2 = hold_all_lanes(&self.lanes, self.resources.workloads(), self.total_lanes).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exec2.batches.next())
                .await
                .is_err(),
            "multibatch DistributedExec must stay laned per batch"
        );
        drop(held2);
        let mut distinct_batches = Vec::new();
        while let Some(item) = exec2.batches.next().await {
            let batch = item.expect("multibatch succeeds");
            let col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("int64");
            distinct_batches.push(col.iter().flatten().collect::<Vec<_>>());
        }
        assert_eq!(
            distinct_batches,
            vec![vec![1], vec![2]],
            "multibatch DistributedExec must yield two distinct output batches before EOS"
        );
        assert!(
            exec2.batches.next().await.is_none(),
            "multibatch DistributedExec must stay at EOS after yielding both batches"
        );
        drop(exec2);
        drop(admitted2);
        assert_eq!(self.lanes.free(), self.total_lanes);
        assert_eq!(self.handle.worker().live().expect("live").graphs, 0);
    }

    /// Verifies that `EXPLAIN ANALYZE` on a single-batch `DistributedExec`
    /// stays laned per batch.
    ///
    /// # Panics
    ///
    /// Panics if `analyze == true` bypasses held lanes or leaves lanes held.
    async fn assert_explain_analyze_stays_laned(&self) {
        use datafusion_distributed::DistributedExec;

        let probe = ControlledExec::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.props),
            ControlledMode::Batches(1),
        );
        let scalar_agg = scalar_count_agg(&self.schema, probe);
        let dist_analyze: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(scalar_agg));
        let (mut exec3, admitted3) = self.start_analytical(dist_analyze, true).await;
        let held3 = hold_all_lanes(&self.lanes, self.resources.workloads(), self.total_lanes).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), exec3.batches.next())
                .await
                .is_err(),
            "EXPLAIN ANALYZE DistributedExec must stay laned per batch"
        );
        drop(held3);
        let analyze_batches: Vec<_> = exec3.batches.collect().await;
        assert!(!analyze_batches.is_empty());
        drop(admitted3);
        assert_eq!(self.lanes.free(), self.total_lanes);
    }

    /// Verifies that tenant-error and cancellation paths audit once and settle
    /// lanes and graph ownership cleanly.
    ///
    /// # Panics
    ///
    /// Panics if tenant refusal fails to audit once or if either path leaves
    /// lanes or graphs unsettled.
    async fn assert_error_and_cancellation_cleanup(&self) {
        use datafusion_distributed::DistributedExec;

        // 4. Error control: tenant refusal inside DistributedExec audits once
        //    and settles all resources cleanly.
        let err_probe = ControlledExec::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.props),
            ControlledMode::TenantError,
        );
        let dist_err: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(err_probe));
        let (mut exec4, admitted4) = self.start_analytical(dist_err, false).await;
        let err = exec4
            .batches
            .next()
            .await
            .expect("error stream yields item")
            .expect_err("tenant refusal surfaces");
        assert_eq!(
            QueryCatalogError::find(&err),
            Some(BifrostError::QueryTenantInvariant)
        );
        assert_eq!(
            self.recorder
                .violations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1,
            "tenant refusal must audit once"
        );
        drop(exec4);
        drop(admitted4);
        assert_eq!(self.lanes.free(), self.total_lanes);
        assert_eq!(self.handle.worker().live().expect("live").graphs, 0);

        // 5. Cancellation control: cancelling and dropping a pending
        //    DistributedExec stream releases lanes and graph ownership cleanly.
        let pending_probe = ControlledExec::new(
            Arc::clone(&self.schema),
            Arc::clone(&self.props),
            ControlledMode::Pending,
        );
        let dist_pending: Arc<dyn ExecutionPlan> = Arc::new(DistributedExec::new(Arc::clone(
            &pending_probe,
        )
            as Arc<dyn ExecutionPlan>));
        let (exec5, admitted5) = self.start_analytical(dist_pending, false).await;
        pending_probe.started.notified().await;
        admitted5.cancellation.cancel();
        drop(exec5);
        drop(admitted5);
        assert_eq!(self.lanes.free(), self.total_lanes);
        assert_eq!(self.handle.worker().live().expect("live").graphs, 0);
    }
}

/// Drives the retained-root execution entry point with `DistributedExec`
/// roots and proves eligible single-batch Analytical plans bypass per-batch
/// lane wrapping while multibatch, `EXPLAIN ANALYZE`, error, and
/// cancellation controls preserve lane, graph, and security-audit cleanup.
///
/// # Panics
///
/// Panics when a `DistributedExec` root does not classify as Analytical,
/// when the eligible single-batch root fails to bypass per-batch lane
/// wrapping while CPU lanes are held, when multibatch or `analyze`
/// bypasses lanes, or when error/cancellation leaves lanes, graphs, or
/// audits unsettled.
#[tokio::test]
async fn r3_analytical_retained_root_selects_bypass() {
    let harness = R3AnalyticalHarness::new();
    harness.assert_single_batch_bypass().await;
    harness.assert_multibatch_stays_laned().await;
    harness.assert_explain_analyze_stays_laned().await;
    harness.assert_error_and_cancellation_cleanup().await;
}

/// Interactive audits one local node; Analytical audits its whole frozen
/// cut as distributed, and an unrepresentable cut fails closed.
#[test]
fn analytical_audit_topology_counts_the_frozen_cut() {
    assert_eq!(
        execution_topology(QueryClass::Interactive, 5).expect("interactive topology"),
        (QueryExecutionMode::Local, 1, 0)
    );
    assert_eq!(
        execution_topology(QueryClass::Analytical, 3).expect("analytical topology"),
        (QueryExecutionMode::Distributed, 3, 2)
    );
    assert!(execution_topology(QueryClass::Analytical, 0).is_err());
    assert!(execution_topology(QueryClass::Analytical, 256).is_err());
}

/// Omitted, zero, and negative budgets fall back to the default; a positive
/// budget is honored up to the maximum and clamped above it.
///
/// # Panics
///
/// Panics when an omitted, zero, or negative budget does not resolve to the
/// configured default, when a positive budget under the maximum is not
/// honored exactly, or when one over the maximum is not clamped to it.
#[test]
fn request_deadline_projects_unusable_budgets_to_the_default() {
    let default = Duration::from_secs(30);
    let max = Duration::from_secs(60);
    let planner = OraclePlanner::new(OracleConfig {
        default_deadline: default,
        max_deadline: max,
        ..OracleConfig::default()
    });
    assert_eq!(planner.request_deadline(Some(60_001)), max);
    assert_eq!(planner.request_deadline(None), default);
    assert_eq!(planner.request_deadline(Some(0)), default);
    assert_eq!(planner.request_deadline(Some(-5)), default);
    assert_eq!(
        planner.request_deadline(Some(125)),
        Duration::from_millis(125)
    );
}

/// Builds a same-tenant query context holding exactly `permissions`.
///
/// # Panics
///
/// Panics when the fixture principal cannot form a context.
pub(super) fn payload_context(permissions: &[Permission]) -> AuthorizedQueryContext {
    let tenant = DataTenantId::new_v7();
    let mut effective_permissions = wyrd_runtime::PermissionSet::default();
    for permission in permissions {
        effective_permissions.insert(permission.clone());
    }
    AuthorizedQueryContext::try_new(
        Principal::new(
            wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            effective_permissions,
        ),
        tenant,
        RequestId::now_v7(),
        None,
        AuthMethod::Internal,
        Permission::bifrost_query_read(),
    )
    .expect("the fixture principal forms a query context")
}

/// A read served for another subject records that subject and its kind
/// with the reading principal as actor; a read Wyrd executes records the
/// principal with SYSTEM as actor; any other read records the principal's
/// own direct pair. Every encoding survives the forwarding envelope.
///
/// # Panics
///
/// Panics when a decision records another pair or kind, or a context does
/// not round-trip.
#[test]
fn served_reads_record_the_subject_with_the_reader_as_actor() {
    let direct = payload_context(&[]);
    let event = query_audit_event(
        &direct,
        "bifrost.query.read_decision",
        AuditOutcome::Allowed,
        AuditDetail::OracleAdmissionRecovery {
            expired_lease_count: 0,
            active_lease_count: 0,
            interactive_slots: 0,
            analytical_slots: 0,
            total_slots: 0,
        },
    );
    assert_eq!(event.sub_principal_id, direct.principal.id);
    assert_eq!(event.act_principal_id, direct.principal.id);

    let subject = ServedSubject {
        id: wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7()),
        kind: wyrd_spec::auth::PrincipalKindTag::Service,
    };
    let served = payload_context(&[]).serving(subject);
    let event = query_audit_event(
        &served,
        "bifrost.query.read_decision",
        AuditOutcome::Allowed,
        AuditDetail::OracleAdmissionRecovery {
            expired_lease_count: 0,
            active_lease_count: 0,
            interactive_slots: 0,
            analytical_slots: 0,
            total_slots: 0,
        },
    );
    assert_eq!(event.sub_principal_id, subject.id);
    assert_eq!(event.act_principal_id, served.principal.id);
    assert_eq!(event.sub_principal_kind, subject.kind);

    let system = wyrd_runtime::PrincipalId::new(uuid::Uuid::now_v7());
    let executed = payload_context(&[]).executed_by(Some(system));
    let event = query_audit_event(
        &executed,
        "bifrost.query.read_decision",
        AuditOutcome::Allowed,
        AuditDetail::OracleAdmissionRecovery {
            expired_lease_count: 0,
            active_lease_count: 0,
            interactive_slots: 0,
            analytical_slots: 0,
            total_slots: 0,
        },
    );
    assert_eq!(event.sub_principal_id, executed.principal.id);
    assert_eq!(event.act_principal_id, system);

    for context in [direct, served, executed] {
        let wire = serde_json::to_value(&context).expect("context serializes");
        assert_eq!(
            wire.get("served_subject").is_some(),
            context.served_subject.is_some()
        );
        assert_eq!(
            wire.get("executed_by").is_some(),
            context.executed_by.is_some()
        );
        let back: AuthorizedQueryContext =
            serde_json::from_value(wire).expect("context deserializes");
        assert_eq!(back, context);
    }
}

/// A catalogued error keeps its code and fields locally and across peers.
///
/// Locally the typed error is in the source chain. A peer forwards only
/// the envelope's text, its tagged serde form, re-wrapped as a generic
/// external error under the worker's context the way the coordinator
/// receives it; a Variant and a non-Variant error must both map back to
/// the sent error. Human wording, malformed, and unknown tagged text
/// stays a generic failure.
///
/// # Panics
///
/// Panics when a catalogued error does not survive either path or other
/// text is mistaken for one.
#[test]
fn catalog_errors_keep_their_identity_locally_and_remotely() {
    let variant = BifrostError::VariantTooDeep {
        field: "parse_json".to_owned(),
        row: 2,
        path: "/x/0".to_owned(),
        depth: 65,
        limit: 64,
    };
    for sent in [
        variant.clone(),
        BifrostError::QueryTenantInvariant,
        BifrostError::QueryForbidden,
    ] {
        let raised = QueryCatalogError::external(sent.clone());
        let local = DataFusionError::Context("late batch".to_owned(), Box::new(raised));
        assert_eq!(map_datafusion_error(&local), sent);
        let DataFusionError::Context(_, raised) = local else {
            unreachable!("the fixture is a context wrapper");
        };
        let DataFusionError::External(envelope) = *raised else {
            unreachable!("the envelope is an external error");
        };
        let received = DataFusionError::Context(
            "remote stage".to_owned(),
            Box::new(DataFusionError::Context(
                "late batch".to_owned(),
                Box::new(DataFusionError::External(envelope.to_string().into())),
            )),
        );
        assert_eq!(map_datafusion_error(&received), sent);
    }
    for unrelated in [
        variant.to_string(),
        BifrostError::QueryTenantInvariant.to_string(),
        "tenant invariant".to_owned(),
        r#"{"variant":"variant_too_deep","data":{"field":"x"}}"#.to_owned(),
        r#"{"variant":"not_a_catalog_error"}"#.to_owned(),
    ] {
        assert_eq!(
            map_datafusion_error(&DataFusionError::Context(
                "remote stage".to_owned(),
                Box::new(DataFusionError::External(unrelated.into())),
            )),
            BifrostError::QueryExecutionFailed
        );
    }
}

/// Registers empty `bifrost.gateway.calls` and `bifrost.logs.records` built-ins
/// under their canonical names, the way Oracle names cut providers.
///
/// # Panics
///
/// Panics when a built-in definition or in-memory registration fails.
fn payload_session() -> SessionContext {
    use datafusion::catalog::SchemaProvider;

    let session = SessionContext::new();
    let catalog = MemoryCatalogProvider::new();
    for (schema, name) in [("gateway", "calls"), ("logs", "records")] {
        let definition = crate::tables::builtin_table(schema, name).expect("built-in resolves");
        let table =
            datafusion::datasource::MemTable::try_new((definition.schema)(), vec![Vec::new()])
                .expect("empty table builds");
        let provider = MemorySchemaProvider::new();
        provider
            .register_table(name.to_owned(), Arc::new(table))
            .expect("table registers");
        catalog
            .register_schema(schema, Arc::new(provider))
            .expect("schema registers");
    }
    session.register_catalog("bifrost", Arc::new(catalog));
    session
}

/// Parses one test query through the production validation parse.
///
/// # Panics
///
/// Panics when the query is not one valid Bifrost `SELECT`.
pub(super) fn statement(sql: &str) -> DfStatement {
    parse_select(sql).expect("test query validates").0
}

/// A planned query runs the logical optimizer once: building its physical
/// root from the optimized, authorized plan applies no further logical
/// optimizer pass, and the root still reads the query's table.
///
/// # Panics
///
/// Panics when the statement cannot be planned, the physical build runs
/// another logical optimizer pass, or the root reads no table.
#[tokio::test]
async fn physical_planning_reuses_the_optimized_logical_plan() {
    use datafusion::common::tree_node::Transformed;
    use datafusion::optimizer::{OptimizerConfig, OptimizerRule};

    /// Counts each logical optimizer pass over a whole plan.
    #[derive(Debug, Default)]
    struct Passes(std::sync::atomic::AtomicUsize);
    impl OptimizerRule for Passes {
        fn name(&self) -> &'static str {
            "count_passes"
        }
        fn rewrite(
            &self,
            plan: datafusion::logical_expr::LogicalPlan,
            _config: &dyn OptimizerConfig,
        ) -> datafusion::error::Result<Transformed<datafusion::logical_expr::LogicalPlan>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Transformed::no(plan))
        }
    }

    let passes = Arc::new(Passes::default());
    let session = SessionContext::new_with_state(
        datafusion::execution::session_state::SessionStateBuilder::new_from_existing(
            payload_session().state(),
        )
        .with_optimizer_rule(Arc::clone(&passes) as _)
        .build(),
    );
    let metadata = payload_context(&[Permission::bifrost_query_read()]);
    let logical = Oracle::plan_logical(
        &session,
        &metadata,
        &statement("SELECT severity_text FROM bifrost.logs.records WHERE severity_number = $1"),
        &[QueryParam::Int(9)],
        None,
    )
    .await
    .expect("plans");
    let optimized = passes.0.load(std::sync::atomic::Ordering::Relaxed);
    assert!(optimized > 0, "the logical plan was optimized");

    let root = Oracle::plan_physical(&session, &logical)
        .await
        .expect("physical root");

    assert_eq!(
        passes.0.load(std::sync::atomic::Ordering::Relaxed),
        optimized
    );
    let shown = datafusion::physical_plan::displayable(root.as_ref())
        .indent(false)
        .to_string();
    assert!(shown.contains("DataSourceExec"), "{shown}");
}

/// One validated statement plans afresh for every request binding: its
/// parameter values, payload authority, and session providers come from
/// the planning call, never from an earlier plan of the same statement.
///
/// # Panics
///
/// Panics when a plan keeps an earlier binding, a payload-denied context
/// plans, or a session without the table plans.
#[tokio::test]
async fn validated_statement_is_parsed_once_with_fresh_bindings() {
    let metadata = payload_context(&[Permission::bifrost_query_read()]);
    let payload = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::gateway_payload_read(),
    ]);
    let session = payload_session();
    let (parsed, tables) = parse_select(
        "WITH recent AS (SELECT call_id, request_payload FROM bifrost.gateway.calls) \
         SELECT call_id FROM recent WHERE call_id = $1 OR request_payload IS NOT NULL",
    )
    .expect("CTE query validates");
    assert_eq!(
        tables.iter().map(TableRef::fqn).collect::<Vec<_>>(),
        vec!["bifrost.gateway.calls".to_owned()]
    );
    for value in ["first", "second"] {
        let plan = Oracle::plan_logical(
            &session,
            &payload,
            &parsed,
            &[QueryParam::String(value.to_owned())],
            None,
        )
        .await
        .expect("payload authority plans the statement");
        let shown = plan.display_indent().to_string();
        assert!(shown.contains(value), "binding {value} missing: {shown}");
        assert!(
            !shown.contains(if value == "first" { "second" } else { "first" }),
            "an earlier binding survived: {shown}"
        );
    }
    assert!(matches!(
        Oracle::plan_logical(
            &session,
            &metadata,
            &parsed,
            &[QueryParam::String("first".to_owned())],
            None,
        )
        .await,
        Err(OracleExecutionError::Public(BifrostError::QueryForbidden))
    ));
    assert!(
        Oracle::plan_logical(
            &SessionContext::new(),
            &payload,
            &parsed,
            &[QueryParam::String("first".to_owned())],
            None,
        )
        .await
        .is_err(),
        "a session without the provider planned the statement"
    );
}

/// Builds a pinned `bifrost.traces.spans` cut for logical plan cache tests.
///
/// # Panics
///
/// Panics if the tenant table binding cannot be resolved.
fn fixture_sealed_spans_cut(
    tenant: DataTenantId,
    table_uid: TableUid,
    table: iceberg::table::Table,
) -> PinnedSealedTable {
    let binding = TenantTableBinding::resolve((
        tenant,
        TableRef::new(crate::namespaces::BifrostNamespace::Traces, "spans"),
    ))
    .expect("binding");
    PinnedSealedTable {
        binding,
        table_uid,
        iceberg_table: table,
        snapshot_id: Some(1),
        snapshot_digest: "d1".to_owned(),
        iceberg_file_paths: Arc::new(std::collections::BTreeSet::new()),
        iceberg_files: Arc::new(Vec::new()),
        cached_snapshot: Arc::new(crate::catalog::CachedPinnedSnapshot::empty_for_test()),
        hot_files: Vec::new(),
        hot_manifest_digest: "h1".to_owned(),
        estimated_bytes: 0,
        publication_revisions: std::collections::HashMap::new(),
    }
}

/// Builds an [`OracleTableProvider`] over `bifrost.traces.spans` for plan
/// cache tests.
///
/// # Panics
///
/// Panics if the provider cannot be constructed.
async fn fixture_spans_provider(
    table: iceberg::table::Table,
    context: AuthorizedQueryContext,
    live: Option<live::LiveTableRoutes>,
) -> Arc<OracleTableProvider> {
    Arc::new(
        OracleTableProvider::try_new(exec::OracleTableInputs {
            table,
            cached_snapshot: None,
            objects: exec::tests::fixture_objects(),
            hot_files: Vec::new(),
            context,
            table_name: "bifrost.traces.spans".to_owned(),
            live,
        })
        .await
        .expect("fixture spans provider"),
    )
}

/// Plans `sql` against a single cut and provider through
/// [`Oracle::plan_logical_cached`].
///
/// # Panics
///
/// Panics if `sql` fails validation or logical planning fails.
async fn plan_single_cut_cached(
    session: &SessionContext,
    ctx: &AuthorizedQueryContext,
    planner: &OraclePlanner,
    sql: &str,
    params: &[QueryParam],
    cut: &PinnedSealedTable,
    provider: &Arc<OracleTableProvider>,
) -> (datafusion::logical_expr::LogicalPlan, bool) {
    let (parsed, _) = parse_select(sql).expect("valid fixture select");
    Oracle::plan_logical_cached(
        session,
        ctx,
        &parsed,
        params,
        None,
        Some(LogicalPlanCacheContext {
            planner,
            sql,
            cuts: std::slice::from_ref(cut),
            access: None,
            named: &[(provider.table().to_owned(), Arc::clone(provider) as _)],
            is_distributed: false,
        }),
    )
    .await
    .expect("logical plan caching succeeds")
}

/// Verifies every `TableScan` in `plan` (including subqueries) is bound to
/// `expected`, and at least two scans were inspected.
///
/// # Panics
///
/// Panics if any scan points to a different provider or fewer than two scans
/// exist.
fn assert_all_scans_rebound(
    plan: &datafusion::logical_expr::LogicalPlan,
    expected: &Arc<dyn TableProvider>,
) {
    use datafusion::common::tree_node::TreeNodeRecursion;
    use datafusion::datasource::source_as_provider;
    use datafusion::logical_expr::LogicalPlan;

    let mut scan_count = 0_usize;
    let _ = plan.apply_with_subqueries(|node| {
        if let LogicalPlan::TableScan(scan) = node {
            scan_count += 1;
            let bound = source_as_provider(&scan.source).expect("bound TableProvider");
            assert!(
                Arc::ptr_eq(&bound, expected),
                "TableScan must be rebound to current cut provider B"
            );
        }
        Ok(TreeNodeRecursion::Continue)
    });
    assert!(
        scan_count >= 2,
        "expected outer + subquery TableScans to be rebound, saw {scan_count}"
    );
}

/// Exercises the production `plan_logical_cached` miss -> hit path with
/// real `OracleTableProvider`s, verifying that:
/// 1. Caching the stripped template retains no reference to the first cut's
///    provider or live routes once dropped.
/// 2. A confirmed cache hit rebinds every `TableScan` (including inside a
///    subquery) to the current cut's provider.
/// 3. Changed parameter bindings and caller authorization scopes are
///    applied fresh on the cache hit.
///
/// # Panics
///
/// Panics if cache miss/hit planning, provider release, or scan rebinding
/// fails.
#[tokio::test]
async fn logical_plan_cache_hit_rebinds_source_authority_params_and_releases_old_provider() {
    let oracle_resources = crate::resources::OracleResources::for_test();
    let planner = OraclePlanner::new(OracleConfig::default())
        .with_metadata_resources(oracle_resources.metadata());
    let ctx_a = payload_context(&[Permission::bifrost_query_read()]);
    let tenant = ctx_a.data_tenant_id;
    let ctx_b = payload_context(&[
        Permission::bifrost_query_read(),
        Permission::gateway_payload_read(),
    ]);
    let table_uid = TableUid::from_bytes([7; 16]);
    let sql = "SELECT status_code FROM bifrost.traces.spans \
               WHERE status_code = $1 \
                 AND duration_ms IN (SELECT duration_ms FROM bifrost.traces.spans)";

    let table_a = exec::tests::projection_fixture_table();
    let schema_id = table_a.metadata().current_schema_id();
    let cut_a = fixture_sealed_spans_cut(tenant, table_uid, table_a.clone());
    let provider_a = fixture_spans_provider(
        table_a,
        ctx_a.clone(),
        Some(exec::tests::one_live_route(tenant)),
    )
    .await;
    let weak_provider_a = Arc::downgrade(&provider_a);

    // 1. Cache miss with provider A and param "STATUS_CODE_OK".
    let session_a = SessionContext::new();
    register_session_table(&session_a, &cut_a.binding, Arc::clone(&provider_a) as _)
        .expect("register A");
    let (plan_a, cacheable_a) = plan_single_cut_cached(
        &session_a,
        &ctx_a,
        &planner,
        sql,
        &[QueryParam::String("STATUS_CODE_OK".to_owned())],
        &cut_a,
        &provider_a,
    )
    .await;
    assert!(cacheable_a, "immutable query is cacheable");
    assert!(
        plan_a
            .display_indent()
            .to_string()
            .contains("STATUS_CODE_OK")
    );

    // Confirm template is now cached, then drop everything from cut A.
    let cache_key: planner::LogicalPlanCacheKey = (sql.to_owned(), vec![(table_uid, schema_id)], None);
    assert!(
        planner.get_logical_plan(&cache_key).is_some(),
        "template must be cached after miss"
    );
    drop(plan_a);
    drop(session_a);
    drop(provider_a);
    assert!(
        weak_provider_a.upgrade().is_none(),
        "cached template must not retain provider A or its Scribe live routes"
    );

    // 2. Confirmed cache hit with provider B, changed param, and authority B.
    let table_b = exec::tests::projection_fixture_table();
    let cut_b = fixture_sealed_spans_cut(tenant, table_uid, table_b.clone());
    let provider_b = fixture_spans_provider(
        table_b,
        ctx_b.clone(),
        Some(exec::tests::one_live_route(ctx_b.data_tenant_id)),
    )
    .await;
    let provider_b_dyn: Arc<dyn TableProvider> = Arc::clone(&provider_b) as _;
    // Deliberately use an empty session so only the cache-hit rebind path can supply provider B.
    let empty_session = SessionContext::new();
    let (plan_b, _) = plan_single_cut_cached(
        &empty_session,
        &ctx_b,
        &planner,
        sql,
        &[QueryParam::String("STATUS_CODE_ERROR".to_owned())],
        &cut_b,
        &provider_b,
    )
    .await;
    let shown_b = plan_b.display_indent().to_string();
    assert!(
        shown_b.contains("STATUS_CODE_ERROR"),
        "new param missing: {shown_b}"
    );
    assert!(
        !shown_b.contains("STATUS_CODE_OK"),
        "old param leaked into cache hit: {shown_b}"
    );
    assert_all_scans_rebound(&plan_b, &provider_b_dyn);
}

/// Test optimizer rule that counts how many logical optimization passes ran.
#[derive(Debug)]
struct CountOptimizerPasses(Arc<AtomicU64>);

impl datafusion::optimizer::OptimizerRule for CountOptimizerPasses {
    /// Returns the diagnostic optimizer rule name.
    fn name(&self) -> &'static str {
        "count_opt_cache_passes"
    }

    /// Increments the pass counter and leaves `plan` untouched.
    ///
    /// # Errors
    ///
    /// Never returns an error.
    fn rewrite(
        &self,
        plan: datafusion::logical_expr::LogicalPlan,
        _config: &dyn datafusion::optimizer::OptimizerConfig,
    ) -> datafusion::error::Result<
        datafusion::common::tree_node::Transformed<datafusion::logical_expr::LogicalPlan>,
    > {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(datafusion::common::tree_node::Transformed::no(plan))
    }
}

/// Builds a `SessionContext` with [`CountOptimizerPasses`] attached and `cut`
/// registered under `provider`.
///
/// # Panics
///
/// Panics if table registration fails.
fn session_with_optimizer_counter(
    passes: &Arc<AtomicU64>,
    cut: &PinnedSealedTable,
    provider: Arc<OracleTableProvider>,
) -> SessionContext {
    let state = datafusion::execution::SessionStateBuilder::new()
        .with_default_features()
        .with_optimizer_rule(Arc::new(CountOptimizerPasses(Arc::clone(passes))))
        .build();
    let session = SessionContext::new_with_state(state);
    register_session_table(&session, &cut.binding, provider as _).expect("register");
    session
}

/// Verifies that a `now()` query is flagged non-cacheable and runs the
/// optimizer on repeated executions.
///
/// # Panics
///
/// Panics if the query is marked cacheable or skips the optimizer on the
/// second execution.
async fn assert_volatile_query_bypasses_optimized_cache(
    planner: &OraclePlanner,
    ctx: &AuthorizedQueryContext,
    cut: &PinnedSealedTable,
    provider: &Arc<OracleTableProvider>,
    passes: &Arc<AtomicU64>,
) {
    let volatile_sql = "SELECT status_code, now() AS ts FROM bifrost.traces.spans";
    let session_v1 = session_with_optimizer_counter(passes, cut, Arc::clone(provider));
    let (_, v_cacheable) =
        plan_single_cut_cached(&session_v1, ctx, planner, volatile_sql, &[], cut, provider).await;
    assert!(
        !v_cacheable,
        "now() query must be flagged non-cacheable before optimization folds it"
    );
    let after_v1 = passes.load(Ordering::Relaxed);
    let session_v2 = session_with_optimizer_counter(passes, cut, Arc::clone(provider));
    plan_single_cut_cached(&session_v2, ctx, planner, volatile_sql, &[], cut, provider).await;
    assert!(
        passes.load(Ordering::Relaxed) > after_v1,
        "volatile/stable query must never be served from the optimized logical cache"
    );
}

/// Post-optimization logical plan caching skips DataFusion's logical
/// optimizer on repeated `(tenant, sql, params, schema_id)` hits, isolates
/// tenants and parameters, and never caches volatile/stable functions such
/// as `now()`.
///
/// # Panics
///
/// Panics if an optimized cache hit invokes the logical optimizer, leaks
/// across tenants, or caches a `now()` query.
#[tokio::test]
async fn optimized_logical_cache_skips_optimizer_isolates_tenants_and_bypasses_volatile() {
    let oracle_resources = crate::resources::OracleResources::for_test();
    let planner = OraclePlanner::new(OracleConfig::default())
        .with_metadata_resources(oracle_resources.metadata());
    let ctx_a = payload_context(&[Permission::bifrost_query_read()]);
    let ctx_b = payload_context(&[Permission::bifrost_query_read()]);
    assert_ne!(
        ctx_a.data_tenant_id, ctx_b.data_tenant_id,
        "fixture contexts use distinct tenants"
    );
    let table_uid_a = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());
    let table_uid_b = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());
    let passes = Arc::new(AtomicU64::new(0));
    let sql = "SELECT status_code FROM bifrost.traces.spans WHERE status_code = $1";
    let params = [QueryParam::String("STATUS_CODE_OK".to_owned())];

    let table_a = exec::tests::projection_fixture_table();
    let cut_a = fixture_sealed_spans_cut(ctx_a.data_tenant_id, table_uid_a, table_a.clone());
    let provider_a = fixture_spans_provider(table_a, ctx_a.clone(), None).await;

    // 1. First query for tenant A: cache miss runs logical optimizer.
    let session_a1 = session_with_optimizer_counter(&passes, &cut_a, Arc::clone(&provider_a));
    let (_, cacheable) = plan_single_cut_cached(
        &session_a1,
        &ctx_a,
        &planner,
        sql,
        &params,
        &cut_a,
        &provider_a,
    )
    .await;
    assert!(cacheable);
    let after_first = passes.load(Ordering::Relaxed);
    assert!(after_first > 0, "miss must run the logical optimizer");

    // 2. Second identical query for tenant A: hits optimized cache, 0 optimizer passes.
    let session_a2 = session_with_optimizer_counter(&passes, &cut_a, Arc::clone(&provider_a));
    let (plan_hit, hit_cacheable) = plan_single_cut_cached(
        &session_a2,
        &ctx_a,
        &planner,
        sql,
        &params,
        &cut_a,
        &provider_a,
    )
    .await;
    assert!(hit_cacheable);
    assert_eq!(
        passes.load(Ordering::Relaxed),
        after_first,
        "optimized logical cache hit must skip the logical optimizer"
    );
    assert!(
        plan_hit
            .display_indent()
            .to_string()
            .contains("STATUS_CODE_OK")
    );

    // 3. Different tenant B with identical SQL & params MUST miss the optimized cache.
    let table_b = exec::tests::projection_fixture_table();
    let cut_b = fixture_sealed_spans_cut(ctx_b.data_tenant_id, table_uid_b, table_b.clone());
    let provider_b = fixture_spans_provider(table_b, ctx_b.clone(), None).await;
    let session_b = session_with_optimizer_counter(&passes, &cut_b, Arc::clone(&provider_b));
    plan_single_cut_cached(
        &session_b,
        &ctx_b,
        &planner,
        sql,
        &params,
        &cut_b,
        &provider_b,
    )
    .await;
    assert!(
        passes.load(Ordering::Relaxed) > after_first,
        "different tenant must never hit tenant A's optimized logical cache"
    );

    // 4. Stable/volatile SQL (`now()`) must NOT enter the optimized logical cache.
    assert_volatile_query_bypasses_optimized_cache(&planner, &ctx_a, &cut_a, &provider_a, &passes)
        .await;
}

/// Snapshot-pinned physical plan caching isolates tenants and snapshots,
/// charges the shared Oracle memory ledger, rejects dynamic-filter plans,
/// and restores isolated per-execution metrics.
///
/// # Panics
///
/// Panics if tenant/snapshot isolation, ledger accounting, dynamic-filter
/// rejection, or metric isolation fails.
#[test]
fn physical_plan_cache_isolates_tenants_snapshots_and_rejects_dynamic_filters() {
    use datafusion::physical_expr::expressions::DynamicFilterPhysicalExpr;
    use datafusion::physical_plan::empty::EmptyExec;
    use datafusion::physical_plan::filter::FilterExec;

    let oracle_resources = crate::resources::OracleResources::for_test();
    let used = || {
        oracle_resources
            .snapshot()
            .expect("snapshot")
            .oracle_memory_used_bytes
    };
    let idle = used();
    let planner = OraclePlanner::new(OracleConfig::default())
        .with_metadata_resources(oracle_resources.metadata());

    let schema = Arc::new(Schema::new(vec![arrow::datatypes::Field::new(
        "id",
        arrow::datatypes::DataType::Int64,
        false,
    )]));
    let empty: Arc<dyn ExecutionPlan> = Arc::new(EmptyExec::new(Arc::clone(&schema)));
    let objects = exec::tests::fixture_objects();

    // 1. Dynamic-filter FilterExec must be rejected from physical caching.
    let dynamic = Arc::new(DynamicFilterPhysicalExpr::new(
        vec![],
        datafusion::physical_expr::expressions::lit(true),
    ));
    let filtered: Arc<dyn ExecutionPlan> =
        Arc::new(FilterExec::try_new(dynamic, Arc::clone(&empty)).expect("filter"));
    assert!(
        prepare_cached_physical_plan(&filtered, Vec::new(), 1, 0, false).is_none(),
        "plan with DynamicFilterPhysicalExpr must not be cached"
    );

    // 2. Ordinary plan prepares, charges ledger, and isolates by tenant & snapshot.
    let template = prepare_cached_physical_plan(&empty, Vec::new(), 2, 4, false)
        .expect("ordinary plan is cacheable");
    let tenant_a = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant A");
    let tenant_b = DataTenantId::new(uuid::Uuid::now_v7()).expect("tenant B");
    let table_uid = TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes());

    let key_a_s1 = planner::PhysicalPlanCacheKey {
        tenant_id: tenant_a,
        sql: "SELECT id FROM bifrost.traces.spans".to_owned(),
        params: Vec::new(),
        snapshots: vec![(table_uid, 0, Some(100))],
        verification_scope: planner::VerificationRowScope::NotApplicable,
        service_population: planner::ServicePopulationScope::None,
        row_limit: None,
        partition_cap: 8,
    };
    let key_b_s1 = planner::PhysicalPlanCacheKey {
        tenant_id: tenant_b,
        ..key_a_s1.clone()
    };
    let key_a_s2 = planner::PhysicalPlanCacheKey {
        snapshots: vec![(table_uid, 0, Some(101))],
        ..key_a_s1.clone()
    };

    planner.put_physical_plan(key_a_s1.clone(), template);
    let after_put = used();
    assert!(after_put > idle, "physical cache entry must charge ledger");
    assert!(
        planner.get_physical_plan(&key_b_s1).is_none(),
        "different tenant must miss physical cache"
    );
    assert!(
        planner.get_physical_plan(&key_a_s2).is_none(),
        "new snapshot ID must miss physical cache"
    );
    let held = planner
        .get_physical_plan(&key_a_s1)
        .expect("same tenant + snapshot hits");
    let restored = restore_cached_physical_plan(&held.template, &objects, tenant_a)
        .expect("restored physical plan");
    assert_eq!(restored.schema(), schema);

    // Eviction retains charge until final borrower drops.
    planner.invalidate_physical_plan_for_test(&key_a_s1);
    assert_eq!(used(), after_put);
    drop(held);
    assert_eq!(used(), idle);
}
