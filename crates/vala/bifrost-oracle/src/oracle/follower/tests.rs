//! Authenticated preflight and role-local provider behavior proofs.

use crate::scribe::tail_rpc::fixtures::StagedGenerationFixture;
use crate::scribe::wal::WalLsn;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Builds a non-spilling execution over a pool bounded to `granted_memory_bytes`.
///
/// # Panics
/// Panics when `DataFusion` cannot construct the bounded runtime.
fn bounded_execution(
    granted_memory_bytes: usize,
    target_partitions: usize,
) -> crate::resources::OracleExecution {
    crate::resources::OracleExecution::new(
        crate::resources::spill::build_query_runtime(
            None,
            Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                granted_memory_bytes,
            )),
            0,
        )
        .expect("governed follower runtime")
        .0,
        granted_memory_bytes,
        target_partitions,
    )
}

use crate::scribe::memtable::Memtable;
use crate::scribe::seal_key::SealKey;
use crate::scribe::wal::ScribeAppendMeta;
use crate::stream_identity::WriterEpoch;
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use datafusion::execution::context::SessionContext;
use datafusion::execution::session_state::SessionStateBuilder;
use datafusion::physical_plan::{ExecutionPlanProperties, collect};
use datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec;
use wyrd_spec::vala::api::{PeerContext, ScribeProviderCut};

use super::*;
use crate::oracle::codec::RemoteSourcePlaceholderExec;

/// Builds one otherwise-valid Scribe provider cut for focused tests.
fn cut() -> ScribeProviderCut {
    ScribeProviderCut {
        writer_epoch: 2,
        start_partition: crate::test_support::day_partition(2026, 8, 19).to_wire(),
        end_partition: crate::test_support::day_partition(2026, 8, 19).to_wire(),
        capture_id: uuid::Uuid::nil(),
    }
}

/// Query identity the focused resolver tests resolve under.
fn test_query_id() -> uuid::Uuid {
    uuid::Uuid::from_u128(1)
}

/// A registered table of `schema`, as a retained capture carries it.
///
/// # Panics
/// Panics when the fixture table is not a Bifrost one.
fn table_of(schema: &SchemaRef) -> RegisteredTable {
    let table = TableRef::new(crate::namespaces::BifrostNamespace::Logs, "records");
    let binding = crate::catalog::TenantTableBinding::resolve((DataTenantId::new_v7(), table))
        .expect("a fixture binding");
    RegisteredTable::for_test(binding, Arc::clone(schema))
}

/// Retains a live capture of the assignment's table on `tail` for
/// [`test_query_id`] and returns the assignment reading that capture.
///
/// # Panics
/// Panics when the capture cannot be taken.
async fn reading_capture(
    tail: &FetchLiveTailService,
    mut assignment: FollowerScanAssignment,
) -> FollowerScanAssignment {
    // Listing takes the discovery wire spelling, without the `bifrost.` root.
    let listed = crate::scribe::tail_rpc::binding_from_wire(&TenantTableBinding {
        namespace: assignment
            .binding
            .namespace
            .trim_start_matches("bifrost.")
            .to_owned(),
        ..assignment.binding.clone()
    })
    .expect("a Bifrost binding");
    let capture = tail
        .capture_active_streams(
            crate::scribe::tail_rpc::fixtures::registered(listed),
            &crate::scan_sizing::ScanScope::default(),
            test_query_id(),
            crate::scribe::tail_rpc::fixtures::permission_digest(),
            std::time::SystemTime::now() + std::time::Duration::from_secs(60),
        )
        .await
        .expect("the live capture is taken");
    if let Some(cut) = assignment.scribe_provider_cut.as_mut() {
        cut.capture_id = capture.capture_id.unwrap_or_default();
    }
    assignment
}

/// Derives the production identity-bound scan ID for one local test stream.
fn local_scribe_scan_id(binding: &TenantTableBinding, stream: StreamIdentity) -> String {
    super::super::scribe_follower_scan_id(
        &format!("{}.{}", binding.namespace, binding.table),
        wyrd_spec::vala::api::NodeId::new(stream.node_id.as_uuid()),
        u64::try_from(stream.writer_epoch.as_i64()).expect("positive test writer epoch"),
    )
}

/// Resolver whose call counter proves the complete preflight gate precedes IO.
#[derive(Debug)]
struct CountingResolver {
    /// Number of provider-construction calls.
    calls: Arc<AtomicUsize>,
    /// Schema returned by the isolated provider.
    schema: SchemaRef,
}

/// Tail source that records the exact single request received by the resolver.
#[derive(Debug)]
struct RecordingTail {
    /// Local stream incarnation.
    stream: StreamIdentity,
    /// Captured requests, expected to contain exactly one member.
    requests: Arc<std::sync::Mutex<Vec<FetchLiveTailRequest>>>,
    /// Active and unretired immutable cohorts returned by the snapshot seam.
    batches: Vec<crate::scribe::memtable::LiveBatch>,
}

#[async_trait]
impl LiveTailSource for RecordingTail {
    /// Returns the configured test stream.
    fn stream(&self) -> StreamIdentity {
        self.stream
    }

    /// Records the unchanged request shape and returns the configured live cohort.
    ///
    /// # Errors
    /// This focused source is infallible.
    async fn open(
        &self,
        request: FetchLiveTailRequest,
    ) -> Result<LiveTailBatches, FollowerResolutionError> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request);
        Ok(LiveTailBatches::from_snapshot(self.batches.clone()))
    }
}

#[async_trait]
impl FollowerSourceResolver for CountingResolver {
    /// Returns one isolated empty provider after recording resolution.
    ///
    /// # Errors
    /// This focused resolver is infallible.
    async fn resolve(
        &self,
        _target_role: ClusterRole,
        _query_id: uuid::Uuid,
        assignment: &FollowerScanAssignment,
        _table: &RegisteredTable,
        _payload: &RemoteScanPayload,
        _session: &SessionState,
    ) -> Result<ResolvedFollowerSource, FollowerResolutionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let required_schema = signed_closure_schema(self.schema.as_ref(), assignment)?;
        Ok(ResolvedFollowerSource {
            plan: Arc::new(datafusion::physical_plan::empty::EmptyExec::new(
                required_schema,
            )),
            full_schema: Arc::clone(&self.schema),
        })
    }
}

/// Preflight records each placeholder's payload, with its signed filter,
/// under that placeholder's scan identity.
///
/// # Panics
///
/// Panics when the plan cannot be encoded, preflight refuses it, or the
/// filter is not recorded for the scan.
#[test]
fn preflight_records_each_placeholder_payload() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        true,
    )]));
    let predicate = Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
        datafusion::physical_expr::expressions::col("value", &schema).expect("value column"),
        datafusion::logical_expr::Operator::Eq,
        datafusion::physical_expr::expressions::lit(2_i64),
    ));
    let placeholder = RemoteSourcePlaceholderExec::new(
        "scan",
        super::super::assignment_schema_fingerprint(schema.as_ref()),
        schema,
    )
    .with_requirements(Some(predicate), None)
    .expect("filtered placeholder");
    let bytes = physical_plan_to_bytes_with_extension_codec(
        Arc::new(placeholder),
        &OraclePhysicalExtensionCodec::encoder(),
    )
    .expect("encoded plan");
    let root = PhysicalPlanNode::decode(bytes.as_ref()).expect("decoded plan node");
    let mut payloads = HashMap::new();

    PhysicalPlanFollower::<CountingResolver>::collect_extensions(&root, &mut payloads)
        .expect("preflight accepts the filtered placeholder");

    assert!(payloads["scan"].filter.is_some());
}

/// Creates one valid Scribe-role request and its exact authenticated facts.
///
/// # Errors
/// Returns a plan error if the extension leaf cannot be serialized.
fn scribe_request() -> datafusion::common::Result<(ExecuteFragmentRequest, TenantTableBinding)> {
    let tenant_id = DataTenantId::new_v7();
    let binding = TenantTableBinding {
        tenant_id,
        namespace: "bifrost.logs".to_owned(),
        table: "records".to_owned(),
    };
    // The closure a leader would sign for `SELECT value FROM ...`.
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        true,
    )]));
    let fingerprint = super::super::assignment_schema_fingerprint(schema.as_ref());
    let bytes = physical_plan_to_bytes_with_extension_codec(
        Arc::new(RemoteSourcePlaceholderExec::new(
            "scan",
            &fingerprint,
            schema,
        )),
        &OraclePhysicalExtensionCodec::encoder(),
    )?
    .to_vec();
    let leader_fence = OracleRoleFence {
        node_id: wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()),
        role: ClusterRole::Oracle,
        fencing_token: 11,
    };
    let target_fence = OracleRoleFence {
        node_id: wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()),
        role: ClusterRole::Scribe,
        fencing_token: cut().writer_epoch,
    };
    Ok((
        ExecuteFragmentRequest {
            context: PeerContext {
                claims_bytes: vec![1],
            },
            physical_plan_bytes: bytes.clone(),
            reservation_id: ReservationId::new(uuid::Uuid::now_v7()),
            leader_fence,
            target_fence,
            assignments: vec![FollowerScanAssignment {
                scan_id: "scan".to_owned(),
                binding: binding.clone(),
                scribe_provider_cut: Some(cut()),
                schema_fingerprint: fingerprint,
                required_columns: vec!["value".to_owned()],
            }],
            plan_fingerprint: physical_plan_fingerprint(&bytes),
        },
        binding,
    ))
}

/// Builds the authenticated context tied exactly to a request.
fn authenticated<'a>(
    request: &'a ExecuteFragmentRequest,
    binding: &'a TenantTableBinding,
) -> AuthenticatedFollowerContext<'a> {
    AuthenticatedFollowerContext {
        tenant_id: binding.tenant_id,
        table_binding: binding,
        reservation_id: &request.reservation_id,
        leader_fence: request.leader_fence.clone(),
        local_fence: request.target_fence.clone(),
        query_id: test_query_id(),
        table: Arc::new(table_of(&Arc::new(arrow::datatypes::Schema::empty()))),
    }
}

/// The local identity fetches hot data while a sibling placeholder resolves empty.
///
/// # Panics
///
/// Panics when either assignment fails to resolve, when the local identity does
/// not fetch the hot stream exactly once, or when the sibling placeholder
/// fetches it again.
#[tokio::test]
async fn scribe_provider_executes_only_its_identity_bound_scan() {
    let tenant_id = DataTenantId::new_v7();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::from_u128(11)),
        WriterEpoch::new(2),
    );
    let tail = Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    });
    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Utf8,
        true,
    )]));
    let fingerprint = super::super::assignment_schema_fingerprint(schema.as_ref());
    let resolver = ScribeTailResolver::over(tail);
    let binding = TenantTableBinding {
        tenant_id,
        namespace: "bifrost.logs".to_owned(),
        table: "records".to_owned(),
    };
    let assignment = |scan_id| FollowerScanAssignment {
        scan_id,
        binding: binding.clone(),
        scribe_provider_cut: Some(cut()),
        schema_fingerprint: fingerprint.clone(),
        required_columns: vec!["event_time".to_owned()],
    };
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment(local_scribe_scan_id(&binding, stream)),
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("the exact local identity resolves its hot provider");
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1
    );
    let sibling = super::super::scribe_follower_scan_id(
        "bifrost.logs.records",
        wyrd_spec::vala::api::NodeId::new(uuid::Uuid::from_u128(12)),
        3,
    );
    resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment(sibling),
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("a sibling placeholder resolves as an explicit empty provider");
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1,
        "the sibling placeholder must not fetch the local hot stream"
    );
}

/// Scribe resolution keeps the cause class the dispatch decision needs.
///
/// A cut for another writer epoch is source loss, a fingerprint that
/// differs from the authenticated schema is a fault that never reaches the
/// tail, and live-read open failures keep their incarnation or fault
/// class instead of collapsing into one message.
///
/// # Panics
/// Panics when a class differs or a refused assignment reaches the tail.
#[tokio::test]
async fn scribe_resolution_failures_keep_their_class() {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::from_u128(11)),
        WriterEpoch::new(2),
    );
    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Utf8,
        true,
    )]));
    let resolver = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    }));
    let binding = TenantTableBinding {
        tenant_id: DataTenantId::new_v7(),
        namespace: "bifrost.logs".to_owned(),
        table: "records".to_owned(),
    };
    let assignment = FollowerScanAssignment {
        scan_id: local_scribe_scan_id(&binding, stream),
        binding: binding.clone(),
        scribe_provider_cut: Some(cut()),
        schema_fingerprint: super::super::assignment_schema_fingerprint(schema.as_ref()),
        required_columns: vec!["event_time".to_owned()],
    };
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();

    let mut other_epoch = assignment.clone();
    if let Some(cut) = other_epoch.scribe_provider_cut.as_mut() {
        cut.writer_epoch += 1;
    }
    let mut other_schema = assignment.clone();
    other_schema.schema_fingerprint = super::super::assignment_schema_fingerprint(&Schema::new(
        vec![Field::new("other", DataType::Utf8, false)],
    ));
    let mut other_column = assignment.clone();
    other_column.required_columns = vec!["other".to_owned()];
    for (refused, expected) in [
        (other_epoch, "source loss"),
        (other_schema, "refused"),
        (other_column, "refused"),
    ] {
        let class = match resolver
            .resolve(
                ClusterRole::Scribe,
                test_query_id(),
                &refused,
                &table_of(&schema),
                &RemoteScanPayload::default(),
                &session,
            )
            .await
        {
            Err(FollowerResolutionError::SourceLoss(_)) => "source loss",
            Err(FollowerResolutionError::Refused(_)) => "refused",
            Err(FollowerResolutionError::Fault(_)) => "fault",
            Ok(_) => "resolved",
        };
        assert_eq!(class, expected);
    }
    assert!(
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "a refused assignment must never reach the live tail"
    );

    assert!(matches!(
        live_open_error(&ScribeError::StreamMismatch {
            requested: stream,
            actual: stream,
        }),
        FollowerResolutionError::SourceLoss(_)
    ));
    assert!(matches!(
        live_open_error(&ScribeError::Internal {
            detail: "staged schema".to_owned(),
        }),
        FollowerResolutionError::Fault(_)
    ));
}

/// A Scribe assignment resolves through its role-local provider exactly once.
///
/// # Panics
/// Panics if the canonical request cannot be built or the validated plan
/// cannot decode and execute.
#[tokio::test]
async fn role_local_providers_are_isolated_and_consumed_once() {
    prove_role_local_providers_are_isolated_and_consumed_once().await;
}

/// Exercises one complete role-local provider resolution and execution.
async fn prove_role_local_providers_are_isolated_and_consumed_once() {
    let (request, binding) = scribe_request().expect("valid Scribe request");
    let calls = Arc::new(AtomicUsize::new(0));
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        true,
    )]));
    let follower = PhysicalPlanFollower::new(CountingResolver {
        calls: Arc::clone(&calls),
        schema,
    });
    let stream = follower
        .execute(
            &request,
            authenticated(&request, &binding),
            &bounded_execution(1024 * 1024, 1),
        )
        .await
        .expect("validated provider decodes and executes");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(follower.preflight_count(), 2);
    assert_eq!(stream.split().0.schema().fields().len(), 1);
}

/// Proves a follower refuses empty fragments and that its partition count
/// and sort-merge reservation come from one
/// [`OracleSessionShape`](crate::resources::OracleSessionShape) built from
/// this node's own admission, never from a value the requesting peer
/// supplied.
///
/// # Panics
///
/// Panics when a fragment with a Scribe cut is refused, a cut-less fragment or
/// an empty assignment set is accepted, or the admitted shape or session's
/// `target_partitions` differs from the admitted eight partitions.
#[test]
fn admitted_session_shape_contract() {
    let assignment = |cut: bool| FollowerScanAssignment {
        scan_id: "shape-contract-scan".to_owned(),
        binding: TenantTableBinding {
            tenant_id: DataTenantId::new_v7(),
            namespace: "bifrost.bifrost".to_owned(),
            table: "events".to_owned(),
        },
        scribe_provider_cut: cut.then(self::cut),
        schema_fingerprint: "shape".to_owned(),
        required_columns: vec!["event_time".to_owned()],
    };

    require_scannable_work(&[assignment(true)]).expect("scannable fragment");
    assert!(
        require_scannable_work(&[assignment(false)]).is_err(),
        "a fragment with no scannable work is a contract failure"
    );
    assert!(
        require_scannable_work(&[]).is_err(),
        "an empty assignment set is a contract failure"
    );

    let granted = crate::resources::ORACLE_PARTITION_MEMORY_BYTES;
    let execution = bounded_execution(granted, 8);
    assert_eq!(
        execution.shape(),
        crate::resources::OracleSessionShape::new(8)
    );
    let (state, _context) = request_session(&execution);
    assert_eq!(state.config().options().execution.target_partitions, 8);
}

/// Every follower session enables Parquet-level predicate and index
/// pushdown, so a closed leaf predicate actually prunes row groups and
/// pages at the reader rather than only being re-applied by the
/// residual `FilterExec` `DataFusion` keeps above the provider.
#[tokio::test]
async fn oracle_reader_session_options_contract() {
    let (state, _context) = request_session(&bounded_execution(1024, 1));
    let parquet_options = &state.config().options().execution.parquet;
    assert!(parquet_options.pushdown_filters);
    assert!(parquet_options.reorder_filters);
    assert!(parquet_options.bloom_filter_on_read);
    assert!(parquet_options.enable_page_index);
}

/// Proves every Oracle follower request gets its own task context, and
/// that each one executes on its admitted execution's governed runtime.
///
/// The planning state is a clone of the process template and so shares
/// its session id; only the task context carries the grant's runtime.
///
/// # Panics
/// Panics if either independent request fails provider resolution, native
/// decode, unsupported-operator preflight, or stream construction.
#[tokio::test]
async fn oracle_resolver_builds_fresh_request_local_context() {
    let execution = bounded_execution(1024, 1);
    let (_, first_context) = request_session(&execution);
    let (_, second_context) = request_session(&execution);
    assert!(!Arc::ptr_eq(&first_context, &second_context));
    for context in [&first_context, &second_context] {
        assert!(Arc::ptr_eq(&context.runtime_env(), execution.runtime()));
    }
    prove_role_local_providers_are_isolated_and_consumed_once().await;
    prove_role_local_providers_are_isolated_and_consumed_once().await;
    assert_complete_preflight_matrix().await;
}

/// Builds every request mutation a follower decode must refuse.
///
/// The cases cover each independent authority the decode checks: a physical
/// plan whose join loses a child, a plan fingerprinted by a peer built from
/// another `DataFusion` revision, a reservation the leader never issued, an
/// assignment whose namespace, table, or tenant does not match the
/// authenticated binding, a fence naming the wrong role or a stale token, an
/// missing Scribe provider cut, an unknown scan id, a wrong schema
/// fingerprint, a duplicated assignment, and undecodable plan bytes. Each
/// case mutates exactly one field so a refusal cannot be attributed to a
/// second defect.
///
/// # Panics
///
/// Panics if the fixture request has no assignments to mutate.
fn malformed_follower_requests(
    request: &ExecuteFragmentRequest,
    first: &PhysicalPlanNode,
) -> Vec<ExecuteFragmentRequest> {
    let mut malformed = Vec::new();
    let mut case = request.clone();
    case.physical_plan_bytes = PhysicalPlanNode {
        physical_plan_type: Some(PhysicalPlanType::HashJoin(Box::new(
            datafusion_proto::protobuf::HashJoinExecNode {
                left: Some(Box::new(first.clone())),
                ..Default::default()
            },
        ))),
    }
    .encode_to_vec();
    case.plan_fingerprint = physical_plan_fingerprint(&case.physical_plan_bytes);
    malformed.push(case);
    let mut case = request.clone();
    case.plan_fingerprint = super::super::codec::physical_plan_fingerprint_at(
        "another-revision",
        &case.physical_plan_bytes,
    );
    malformed.push(case);
    let mut case = request.clone();
    case.reservation_id = ReservationId::new(uuid::Uuid::now_v7());
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].binding.namespace = "bifrost.traces".to_owned();
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].binding.table = "other".to_owned();
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].binding.tenant_id = DataTenantId::new_v7();
    malformed.push(case);
    let mut case = request.clone();
    case.target_fence.role = ClusterRole::Oracle;
    malformed.push(case);
    let mut case = request.clone();
    case.target_fence.fencing_token += 1;
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].scribe_provider_cut = None;
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].scan_id = "unknown".to_owned();
    malformed.push(case);
    let mut case = request.clone();
    case.assignments[0].schema_fingerprint = "sha256:wrong".to_owned();
    malformed.push(case);
    let mut case = request.clone();
    case.assignments.push(case.assignments[0].clone());
    malformed.push(case);
    let mut case = request.clone();
    case.physical_plan_bytes = vec![0];
    case.plan_fingerprint = physical_plan_fingerprint(&case.physical_plan_bytes);
    malformed.push(case);
    malformed
}

/// Builds the Scribe cohort fixture: two frozen generations plus a live one.
///
/// Two rows are inserted and frozen individually so the memtable holds two
/// distinct unretired immutable generations, then a third row is left in the
/// active generation. This is the exact shape the resolver must project in
/// full — active plus every unretired immutable — so a resolver that
/// returned only the active generation, or only the newest immutable one,
/// would be caught.
///
/// # Panics
///
/// Panics if any insert or freeze fails, which would mean the fixture no
/// longer has the cohort shape the test asserts against.
fn scribe_cohort_memtable(
    tenant_id: DataTenantId,
    day: TimePartition,
    schema: &Arc<Schema>,
) -> (SealKey, Arc<Memtable>) {
    let schema = Arc::clone(schema);
    let batch = |value: &str| {
        arrow::record_batch::RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vec![value]))],
        )
        .expect("valid cohort batch")
    };
    let table = TableRef::parse_fqn("bifrost.logs.records").expect("canonical table");
    let key = SealKey::new(tenant_id, table, day);
    let memtable = Arc::new(Memtable::new());
    let meta = |lsn| ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 1,
        wal_lsn_min: WalLsn::new(lsn),
        wal_lsn_max: WalLsn::new(lsn),
        seal_key: key.to_string(),
    };
    memtable
        .insert(&key, meta(7), batch("immutable-one"))
        .expect("first immutable row inserts");
    memtable
        .freeze(&key)
        .expect("first immutable generation freezes");
    memtable
        .insert(&key, meta(8), batch("immutable-two"))
        .expect("second immutable row inserts");
    memtable
        .freeze(&key)
        .expect("second immutable generation freezes");
    memtable
        .insert(&key, meta(9), batch("active"))
        .expect("active row inserts");
    (key, memtable)
}

/// The Scribe resolver projects the complete active-plus-unretired snapshot cohort.
///
/// # Panics
/// Panics if canonical fixture construction, Memtable generation freezing,
/// provider resolution, or cohort execution violates its test invariant.
#[tokio::test]
async fn scribe_provider_is_active_plus_all_unretired_immutable() {
    let tenant_id = DataTenantId::new_v7();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "event_time",
        DataType::Utf8,
        true,
    )]));
    let day = crate::test_support::day_partition(2026, 8, 19);
    let (_key, memtable) = scribe_cohort_memtable(tenant_id, day, &schema);
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::now_v7()),
        WriterEpoch::new(2),
    );
    let service = Arc::new(FetchLiveTailService::new(stream, memtable));
    let resolver = ScribeTailResolver::over(service);
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let binding = TenantTableBinding {
        tenant_id,
        namespace: "bifrost.logs".to_owned(),
        table: "records".to_owned(),
    };
    let provider = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &reading_capture(
                &resolver.tail,
                FollowerScanAssignment {
                    scan_id: local_scribe_scan_id(&binding, stream),
                    binding,
                    scribe_provider_cut: Some(cut()),
                    schema_fingerprint: super::super::assignment_schema_fingerprint(
                        schema.as_ref(),
                    ),
                    // The resolver now projects the assignment's own
                    // closure, so this fixture names the single column its
                    // memtable schema actually carries.
                    required_columns: vec!["event_time".to_owned()],
                },
            )
            .await,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("snapshot cohort resolves");
    let rows = collect(provider.plan, Arc::new(TaskContext::default()))
        .await
        .expect("snapshot cohort executes");
    let mut cohort = rows
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("cohort preserves its authenticated schema")
                .iter()
                .flatten()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    cohort.sort();
    assert_eq!(cohort, vec!["active", "immutable-one", "immutable-two"]);
}

/// The four-column closure fixture schema shared by the Scribe follower owner.
///
/// `unused_payload` is the wide column no part of the query requests, so a
/// resolver that ignores the signed closure is visible in the resolved
/// schema rather than only in byte counters.
fn closure_fixture_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("unused_payload", DataType::Utf8, true),
        Field::new("duration_ms", DataType::Int64, true),
        Field::new("status_code", DataType::Utf8, true),
    ]))
}

/// Builds a memtable holding one ERROR row and one OK row at that schema.
///
/// Both rows are inserted into the active generation: this owner is about
/// projection and predicate application, not generation retirement, which
/// [`scribe_provider_is_active_plus_all_unretired_immutable`] already pins.
///
/// # Panics
///
/// Panics if the fixture rows cannot be built or inserted, which would mean
/// the memtable no longer has the shape this owner asserts against.
fn closure_fixture_memtable(
    tenant_id: DataTenantId,
    day: TimePartition,
    schema: &Arc<Schema>,
) -> (SealKey, Arc<Memtable>) {
    use arrow::array::Int64Array;

    let table = TableRef::parse_fqn("bifrost.traces.spans").expect("canonical table");
    let key = SealKey::new(tenant_id, table, day);
    let memtable = Arc::new(Memtable::new());
    let batch = arrow::record_batch::RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(StringArray::from(vec!["wide-error", "wide-ok"])),
            Arc::new(Int64Array::from(vec![41_i64, 97_i64])),
            Arc::new(StringArray::from(vec![
                "STATUS_CODE_ERROR",
                "STATUS_CODE_OK",
            ])),
        ],
    )
    .expect("closure fixture batch");
    let meta = ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 2,
        wal_lsn_min: WalLsn::new(7),
        wal_lsn_max: WalLsn::new(7),
        seal_key: key.to_string(),
    };
    memtable
        .insert(&key, meta, batch)
        .expect("closure fixture rows insert");
    (key, memtable)
}

/// Builds one Scribe assignment carrying the signed closure.
fn closure_assignment(
    scan_id: String,
    binding: TenantTableBinding,
    schema: &Schema,
    required_columns: Vec<String>,
    schema_fingerprint: String,
) -> FollowerScanAssignment {
    let _ = schema;
    FollowerScanAssignment {
        scan_id,
        binding,
        scribe_provider_cut: Some(cut()),
        schema_fingerprint,
        required_columns,
    }
}

/// Returns the tenant-scoped binding the closure fixtures resolve against.
fn closure_fixture_binding(tenant_id: DataTenantId) -> TenantTableBinding {
    TenantTableBinding {
        tenant_id,
        namespace: "bifrost.traces".to_owned(),
        table: "spans".to_owned(),
    }
}

/// Returns the signed closure for
/// `SELECT duration_ms ... WHERE status_code = 'STATUS_CODE_ERROR'`: the
/// requested output and the predicate-only column, in closure order.
fn signed_closure() -> Vec<String> {
    vec!["duration_ms".to_owned(), "status_code".to_owned()]
}

/// Returns one plan's output field names in closure order.
fn plan_column_names(plan: &Arc<dyn ExecutionPlan>) -> Vec<String> {
    plan.schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
}

/// Stands up the Scribe live-tail resolver the closure owner interrogates.
///
/// Returns the owning tenant, the complete fixture schema, the writer
/// stream whose identity names the local scan id, and a resolver backed by
/// a real `FetchLiveTailService` over the seeded memtable. Keeping this
/// construction here leaves the owning test to assert only closure
/// behavior.
///
/// # Panics
/// Panics if the Scribe role capability cannot be composed, since role
/// composition is not the behavior under test.
fn closure_fixture_resolver() -> (
    DataTenantId,
    Arc<Schema>,
    StreamIdentity,
    ScribeTailResolver,
) {
    let tenant_id = DataTenantId::new_v7();
    let schema = closure_fixture_schema();
    let day = crate::test_support::day_partition(2026, 8, 19);
    let (_key, memtable) = closure_fixture_memtable(tenant_id, day, &schema);
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::now_v7()),
        WriterEpoch::new(2),
    );
    let service = Arc::new(FetchLiveTailService::new(stream, memtable));
    let resolver = ScribeTailResolver::over(service);
    (tenant_id, schema, stream, resolver)
}

/// The Scribe follower fetches and exposes exactly the signed closure, at a
/// non-zero ordinal, and validates the full schema before any source IO.
///
/// This is the production live-tail leaf for
/// `SELECT duration_ms ... WHERE status_code = 'STATUS_CODE_ERROR'`. Two
/// distinct properties are pinned together because they are one contract:
///
/// 1. the fetch request carries the fields `assignment.required_columns`
///    names, in order, so the memtable projects at the source;
/// 2. the resolved leaf — and the non-owning empty branch, which produces
///    no rows at all — declares that same closure schema, so the serialized
///    plan's `Column` indices are closure indices on every branch.
///
/// The refusal half of the contract — an assignment whose *full* schema
/// fingerprint does not match — is pinned by
/// `scribe_provider_refuses_a_mismatched_full_schema_fingerprint`.
///
/// `duration_ms` sits at closure ordinal 0 but complete-schema ordinal 1,
/// so a leaf that declares the closure while returning complete-schema rows
/// would read the wrong column rather than merely a wide one.
///
/// # Panics
///
/// Panics if resolution, execution, or the recorded request violates the
/// closure contract this owner pins.
/// Verifies that a recording Scribe resolver forwards `closure` unchanged on
/// its single live-tail fetch request.
///
/// # Panics
///
/// Panics if resolution fails or the recorded fetch fields differ from
/// `closure`.
async fn assert_recording_tail_forwards_closure(
    stream: StreamIdentity,
    binding: TenantTableBinding,
    schema: &SchemaRef,
    closure: &[String],
    fingerprint: String,
    session: &SessionState,
) {
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recording = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    }));
    let assignment = closure_assignment(
        local_scribe_scan_id(&binding, stream),
        binding,
        schema.as_ref(),
        closure.to_vec(),
        fingerprint,
    );
    recording
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(schema),
            &RemoteScanPayload::default(),
            session,
        )
        .await
        .expect("the recording source resolves the same signed closure");
    let recorded = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(recorded.len(), 1, "exactly one live-tail fetch is issued");
    assert_eq!(
        recorded[0]
            .required_fields
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>(),
        closure,
        "the fetch request forwards the signed closure unchanged"
    );
}

#[tokio::test]
async fn scribe_provider_projects_a_nonzero_ordinal() {
    use arrow::array::Int64Array;

    let (tenant_id, schema, stream, resolver) = closure_fixture_resolver();
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let binding = closure_fixture_binding(tenant_id);
    let closure = signed_closure();
    let fingerprint = super::super::assignment_schema_fingerprint(schema.as_ref());

    let owned = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &reading_capture(
                &resolver.tail,
                closure_assignment(
                    local_scribe_scan_id(&binding, stream),
                    binding.clone(),
                    schema.as_ref(),
                    closure.clone(),
                    fingerprint.clone(),
                ),
            )
            .await,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("signed closure resolves");
    assert_eq!(
        plan_column_names(&owned.plan),
        closure,
        "the live-tail leaf exposes exactly the signed closure"
    );

    let rows = collect(owned.plan, Arc::new(TaskContext::default()))
        .await
        .expect("closure cohort executes");
    let durations = rows
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("closure ordinal 0 is duration_ms")
                .iter()
                .flatten()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        durations,
        vec![41_i64, 97],
        "every row reads its duration from closure ordinal 0"
    );

    // The non-owning branch produces no rows but must still declare the
    // same closure schema as the owning branch.
    let unowned = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &closure_assignment(
                "bifrost.traces.spans:scribe:someone-else".to_owned(),
                binding.clone(),
                schema.as_ref(),
                closure.clone(),
                fingerprint.clone(),
            ),
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("a non-owning assignment resolves to an empty branch");
    assert_eq!(
        plan_column_names(&unowned.plan),
        closure,
        "the empty branch declares the same closure schema"
    );

    // Property 1: the fetch request carries the signed closure's fields in
    // order, so the memtable projects at the source instead of the plan
    // above discarding wide columns later.
    assert_recording_tail_forwards_closure(
        stream,
        binding,
        &schema,
        &closure,
        fingerprint,
        &session,
    )
    .await;
}

/// The Scribe resolver plans the signed filter over the closure and hands
/// it to the live read as its pruning; without a filter it asks for none.
///
/// # Panics
///
/// Panics when resolution fails or the recorded requests carry the wrong
/// pruning.
#[tokio::test]
async fn scribe_provider_forwards_the_signed_filter_as_pruning() {
    let (tenant_id, schema, stream, _) = closure_fixture_resolver();
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let binding = closure_fixture_binding(tenant_id);
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recording = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    }));
    let assignment = closure_assignment(
        local_scribe_scan_id(&binding, stream),
        binding,
        schema.as_ref(),
        signed_closure(),
        super::super::assignment_schema_fingerprint(schema.as_ref()),
    );
    let closure = signed_closure_schema(schema.as_ref(), &assignment).expect("closure");
    let filter = datafusion_proto::physical_plan::to_proto::serialize_physical_expr(
        &(Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            datafusion::physical_expr::expressions::col("duration_ms", &closure)
                .expect("duration column"),
            datafusion::logical_expr::Operator::Eq,
            datafusion::physical_expr::expressions::lit(97_i64),
        )) as Arc<dyn datafusion::physical_expr::PhysicalExpr>),
        &OraclePhysicalExtensionCodec::encoder(),
    )
    .expect("encoded filter");
    let filtered = RemoteScanPayload {
        filter: Some(filter),
        ..RemoteScanPayload::default()
    };

    for payload in [&filtered, &RemoteScanPayload::default()] {
        recording
            .resolve(
                ClusterRole::Scribe,
                test_query_id(),
                &assignment,
                &table_of(&schema),
                payload,
                &session,
            )
            .await
            .expect("the recording source resolves");
    }
    let recorded = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    assert_eq!(
        recorded
            .iter()
            .map(|request| request.pruning.is_some())
            .collect::<Vec<_>>(),
        vec![true, false]
    );
}

/// A Variant path's ordered outputs and exact filter, encoded by the
/// leader's placeholder, reach the Scribe's live read planned over the
/// signed closure, and the leaf exposes exactly those outputs. Repeated
/// outputs keep their order, a filter-only COUNT exposes zero columns,
/// and requirements that do not plan over the closure refuse before the
/// empty tail is opened, including a column outside it nested under a
/// null test in the filter or an output, or a bare one as a filter.
///
/// # Panics
///
/// Panics when a fixture cannot be planned or encoded, resolution
/// differs from the above, or a refused payload reaches the tail.
/// Encodes placeholder scan requirements through [`OraclePhysicalExtensionCodec`]
/// exactly as the leader placeholder sends them.
///
/// # Panics
///
/// Panics when placeholder encoding or preflight decoding fails.
fn encode_placeholder_requirements(
    fingerprint: &str,
    closure: &SchemaRef,
    filter: Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>>,
    outputs: Option<datafusion::physical_expr::projection::ProjectionExprs>,
) -> RemoteScanPayload {
    let placeholder = RemoteSourcePlaceholderExec::new("scan", fingerprint, Arc::clone(closure))
        .with_requirements(filter, outputs)
        .expect("requirements plan over the closure");
    let bytes = physical_plan_to_bytes_with_extension_codec(
        Arc::new(placeholder),
        &OraclePhysicalExtensionCodec::encoder(),
    )
    .expect("encoded plan");
    let Some(PhysicalPlanType::Extension(extension)) = PhysicalPlanNode::decode(bytes.as_ref())
        .expect("decoded plan node")
        .physical_plan_type
    else {
        panic!("the placeholder encodes as the extension");
    };
    OraclePhysicalExtensionCodec::preflight_extension(&extension.node).expect("payload decodes")
}

/// Builds malformed or off-closure [`RemoteScanPayload`] cases that must refuse
/// before the live tail is opened.
///
/// # Panics
///
/// Panics if test fixture expression serialization fails.
fn refused_variant_requirement_payloads(
    fingerprint: &str,
    closure: &SchemaRef,
    non_bool_expr: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) -> Vec<RemoteScanPayload> {
    use datafusion::physical_expr::projection::ProjectionExprs;

    let wire = |expr: Arc<dyn datafusion::physical_expr::PhysicalExpr>| {
        datafusion_proto::physical_plan::to_proto::serialize_physical_expr(
            &expr,
            &OraclePhysicalExtensionCodec::encoder(),
        )
        .expect("encoded expression")
    };
    let outside = || -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
        Arc::new(datafusion::physical_expr::expressions::Column::new(
            "unused_payload",
            2,
        ))
    };
    let null_test = || -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
        Arc::new(datafusion::physical_expr::expressions::IsNullExpr::new(
            outside(),
        ))
    };
    let off_closure = RemoteScanPayload {
        outputs: Some(crate::oracle::codec::RemoteScanOutputs {
            exprs: vec![wire(outside())],
            names: vec!["leak".to_owned()],
        }),
        ..RemoteScanPayload::default()
    };
    let not_boolean =
        encode_placeholder_requirements(fingerprint, closure, Some(non_bool_expr), None);
    let misaligned = RemoteScanPayload {
        outputs: Some(crate::oracle::codec::RemoteScanOutputs {
            names: vec!["r".to_owned()],
            ..encode_placeholder_requirements(
                fingerprint,
                closure,
                None,
                Some(ProjectionExprs::new([])),
            )
            .outputs
            .expect("outputs")
        }),
        ..RemoteScanPayload::default()
    };
    let bare_filter = RemoteScanPayload {
        filter: Some(wire(outside())),
        outputs: Some(crate::oracle::codec::RemoteScanOutputs::default()),
        ..RemoteScanPayload::default()
    };
    let nested_filter = RemoteScanPayload {
        filter: Some(wire(null_test())),
        ..RemoteScanPayload::default()
    };
    let nested_output = RemoteScanPayload {
        outputs: Some(crate::oracle::codec::RemoteScanOutputs {
            exprs: vec![wire(null_test())],
            names: vec!["leak".to_owned()],
        }),
        ..RemoteScanPayload::default()
    };
    vec![
        off_closure,
        not_boolean,
        misaligned,
        bare_filter,
        nested_filter,
        nested_output,
    ]
}

/// Asserts that accepted scalar and filter-only count Variant requirements
/// arrived on the recorded [`FetchLiveTailRequest`]s in exact order.
///
/// # Panics
///
/// Panics if any recorded requirement, filter, pruning flag, or field list
/// differs from the signed closure expectations.
fn assert_recorded_variant_requirements(
    recorded: &[FetchLiveTailRequest],
    region_sql: &str,
    value_sql: &str,
    filter_sql: &str,
) {
    assert_eq!(recorded.len(), 2, "each resolution opens the tail once");
    let received = |index: usize| {
        recorded[index]
            .requirements
            .clone()
            .expect("requirements reach the live read")
    };
    let scalar_requirements = received(0);
    assert_eq!(
        scalar_requirements
            .outputs
            .iter()
            .map(|output| (output.alias.as_str(), output.expr.to_string()))
            .collect::<Vec<_>>(),
        [
            ("r", region_sql.to_owned()),
            ("v", value_sql.to_owned()),
            ("r2", region_sql.to_owned())
        ],
        "ordered outputs arrive planned over the closure"
    );
    assert_eq!(
        scalar_requirements.filter.as_ref().map(ToString::to_string),
        Some(filter_sql.to_owned()),
        "the exact filter arrives unchanged"
    );
    assert!(recorded[0].pruning.is_some(), "the filter also prunes");
    assert_eq!(received(1).outputs.iter().count(), 0);
    assert_eq!(
        recorded[0]
            .required_fields
            .iter()
            .map(|field| field.name().as_str())
            .collect::<Vec<_>>(),
        ["attrs", "value"],
        "the live read still selects the signed closure"
    );
}

/// Variant-schema recording resolver, assignment, closure schema, and
/// fingerprint fixture tuple.
type VariantRequirementsFixture = (
    ScribeTailResolver<RecordingTail>,
    Arc<std::sync::Mutex<Vec<FetchLiveTailRequest>>>,
    FollowerScanAssignment,
    SchemaRef,
    RegisteredTable,
);

/// Builds the Variant-schema recording resolver, assignment, and closure
/// fixture used by [`learned_variant_requirements_reach_memory`].
///
/// # Panics
///
/// Panics if closure schema derivation fails.
fn variant_requirements_fixture() -> VariantRequirementsFixture {
    let schema = Arc::new(Schema::new(vec![
        Field::new("unused_payload", DataType::Utf8, true),
        Field::new("value", DataType::Int64, false),
        wyrd_types::variant::variant_field("attrs", true),
    ]));
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::now_v7()),
        WriterEpoch::new(2),
    );
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recording = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    }));
    let binding = closure_fixture_binding(DataTenantId::new_v7());
    let fingerprint = super::super::assignment_schema_fingerprint(schema.as_ref());
    let assignment = closure_assignment(
        local_scribe_scan_id(&binding, stream),
        binding,
        schema.as_ref(),
        vec!["attrs".to_owned(), "value".to_owned()],
        fingerprint,
    );
    let closure = signed_closure_schema(schema.as_ref(), &assignment).expect("closure");
    (recording, requests, assignment, closure, table_of(&schema))
}

#[tokio::test]
async fn learned_variant_requirements_reach_memory() {
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};

    let (recording, requests, assignment, closure, table) = variant_requirements_fixture();
    let fingerprint = assignment.schema_fingerprint.clone();
    let context = SessionContext::new();
    let df_schema =
        datafusion::common::DFSchema::try_from(Arc::clone(&closure)).expect("closure schema");
    let plan = |sql: &str| {
        context
            .create_physical_expr(
                context
                    .parse_sql_expr(sql, &df_schema)
                    .expect("expression parses"),
                &df_schema,
            )
            .expect("expression plans")
    };
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let region = plan("attrs ->> 'region'");
    let filter = plan("attrs ->> 'region' = 'eu-west'");
    let value_expr = plan("value");

    let scalar = recording
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table,
            &encode_placeholder_requirements(
                &fingerprint,
                &closure,
                Some(Arc::clone(&filter)),
                Some(ProjectionExprs::new([
                    ProjectionExpr::new(Arc::clone(&region), "r"),
                    ProjectionExpr::new(Arc::clone(&value_expr), "v"),
                    ProjectionExpr::new(Arc::clone(&region), "r2"),
                ])),
            ),
            &session,
        )
        .await
        .expect("covered requirements resolve");
    let count = recording
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table,
            &encode_placeholder_requirements(
                &fingerprint,
                &closure,
                Some(Arc::clone(&filter)),
                Some(ProjectionExprs::new([])),
            ),
            &session,
        )
        .await
        .expect("a filter-only COUNT resolves");
    let recorded = requests
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    assert_eq!(plan_column_names(&scalar.plan), ["r", "v", "r2"]);
    assert_eq!(scalar.plan.schema().field(1).data_type(), &DataType::Int64);
    assert_eq!(count.plan.schema().fields().len(), 0);
    assert_recorded_variant_requirements(
        &recorded,
        &region.to_string(),
        &value_expr.to_string(),
        &filter.to_string(),
    );

    for refused in refused_variant_requirement_payloads(&fingerprint, &closure, value_expr) {
        let resolved = recording
            .resolve(
                ClusterRole::Scribe,
                test_query_id(),
                &assignment,
                &table,
                &refused,
                &session,
            )
            .await;
        assert!(
            matches!(resolved, Err(FollowerResolutionError::Refused(_))),
            "requirements outside the closure refuse"
        );
    }
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        2,
        "a refused payload never opens the tail"
    );
}

/// A mismatched *full* schema fingerprint refuses before any source IO.
///
/// The closure a leader signs narrows the columns a leaf returns; it never
/// narrows the identity the leaf authenticates against. This owner pins the
/// negative half of that rule: when the assignment's complete-schema
/// fingerprint disagrees with the follower's pinned schema, resolution
/// refuses, and the live-tail service is never asked for a single batch, so
/// a forged or stale assignment cannot cause a read at all.
///
/// # Panics
///
/// Panics if resolution accepts the mismatch or if the live-tail source was
/// touched despite the refusal.
#[tokio::test]
async fn scribe_provider_refuses_a_mismatched_full_schema_fingerprint() {
    let (tenant_id, schema, stream, _resolver) = closure_fixture_resolver();
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let binding = closure_fixture_binding(tenant_id);
    let closure = signed_closure();

    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let counting = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::clone(&requests),
        batches: Vec::new(),
    }));
    assert!(
        counting
            .resolve(
                ClusterRole::Scribe,
                test_query_id(),
                &closure_assignment(
                    local_scribe_scan_id(&binding, stream),
                    binding,
                    schema.as_ref(),
                    closure,
                    "sha256:wrong".to_owned(),
                ),
                &table_of(&schema),
                &RemoteScanPayload::default(),
                &session,
            )
            .await
            .is_err(),
        "a mismatched full-schema fingerprint refuses resolution"
    );
    assert_eq!(
        requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        0,
        "the live-tail source is never touched by a refused assignment"
    );
}

/// Captures and resolves the staged-generation fixture's own Scribe
/// assignment, returning the plan and the capture it reads.
///
/// The fixture's generation is marked durable first, so its rows are
/// served only by its staged runs and the resolved leaf must read them.
///
/// # Panics
/// Panics when the fixture cannot be marked durable or resolution fails.
async fn resolve_staged_fixture(
    fixture: &StagedGenerationFixture,
    service: Arc<FetchLiveTailService>,
    session: &SessionState,
) -> (Arc<dyn ExecutionPlan>, uuid::Uuid) {
    fixture
        .memtable
        .complete_staged(fixture.generation.get(), fixture.member)
        .expect("the shard marks the generation durable");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let stream = service.stream();
    let binding = TenantTableBinding {
        tenant_id: fixture.key.tenant,
        namespace: "bifrost.bifrost".to_owned(),
        table: "events".to_owned(),
    };
    let request = crate::scribe::tail_rpc::fixtures::captured(
        &service,
        &FetchLiveTailRequest {
            query_id: test_query_id(),
            ..fixture.request.clone()
        },
    )
    .await;
    let resolver = ScribeTailResolver::over(service);
    let assignment = FollowerScanAssignment {
        scan_id: local_scribe_scan_id(&binding, stream),
        binding,
        scribe_provider_cut: Some(ScribeProviderCut {
            writer_epoch: u64::try_from(stream.writer_epoch.as_i64())
                .expect("positive fixture epoch"),
            start_partition: fixture.request.start_partition.to_wire(),
            end_partition: fixture.request.end_partition.to_wire(),
            capture_id: request.capture_id,
        }),
        schema_fingerprint: super::super::assignment_schema_fingerprint(schema.as_ref()),
        required_columns: vec!["value".to_owned()],
    };
    let plan = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            session,
        )
        .await
        .expect("the staged assignment resolves")
        .plan;
    (plan, request.capture_id)
}

/// A selective filter prunes the staged Vortex run's non-matching zones.
///
/// The staged run holds `[1, 2, 3]`, one row per zone. A `value = 2`
/// `FilterExec` over the resolved Scribe leaf, pushed into its scan by
/// `DataFusion`'s own `FilterPushdown`, must return only `2`, evaluated
/// by the scan itself rather than decoded whole and filtered after. The
/// follower footer's evidence opens the run once, counts its bytes, and
/// reports its one split scanned and the other two zones' rows pruned
/// inside it, as page-index rows.
///
/// # Panics
/// Panics when resolution or execution fails, the wrong rows survive, the
/// filter does not run natively, or the scan evidence differs.
#[tokio::test]
async fn scribe_staged_scan_prunes_non_matching_row_groups() {
    use datafusion::physical_optimizer::PhysicalOptimizerRule as _;

    let fixture = crate::scribe::tail_rpc::fixtures::staged_generation_fixture_with_runs(1);
    let service = Arc::clone(&fixture.service);
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::for_test().session_config(),
    )
    .state();
    let (leaf, _) = resolve_staged_fixture(&fixture, service, &session).await;
    let predicate = datafusion::physical_expr::expressions::binary(
        Arc::new(datafusion::physical_expr::expressions::Column::new(
            "value", 0,
        )),
        datafusion::logical_expr::Operator::Eq,
        datafusion::physical_expr::expressions::lit(2_i64),
        &leaf.schema(),
    )
    .expect("value = 2");
    let plan = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
        .optimize(
            Arc::new(
                datafusion::physical_plan::filter::FilterExec::try_new(predicate, leaf)
                    .expect("filter plans"),
            ),
            session.config_options(),
        )
        .expect("filter pushdown");
    let evidence = FollowerScanEvidence(super::super::exec::OracleQueryScanStats::from_plan(
        plan.as_ref(),
    ));
    let rows = collect(Arc::clone(&plan), Arc::new(TaskContext::default()))
        .await
        .expect("the staged scan executes");
    assert!(
        crate::vortex::tests::filter_in_vortex_scan(plan.as_ref()),
        "the filter runs in the staged scan"
    );
    let values = rows
        .iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64 value column")
                .values()
                .to_vec()
        })
        .collect::<Vec<_>>();
    assert_eq!(values, vec![2], "only the matching staged row survives");
    let stats = evidence.finalize();
    assert_eq!(stats.files_scanned, 1, "the staged run is opened once");
    assert!(
        stats.bytes_scanned.is_some_and(|bytes| bytes > 0),
        "the staged run's bytes reach the footer evidence"
    );
    assert_eq!(stats.row_groups_scanned, 1, "the run's one split can match");
    assert_eq!(stats.row_groups_pruned, 0, "the split is kept");
    assert_eq!(
        stats.rows_pruned_page_index, 2,
        "the other zones' rows are skipped inside the split"
    );
}

/// The staged lease lives exactly as long as the Scribe leaf reading it
/// or the query's retained capture.
///
/// The generation is staged as two runs. A stream that yielded its first
/// batch keeps the lease; dropping the stream and the plan leaves only the
/// retained capture's, and releasing the capture frees it at once.
///
/// # Panics
/// Panics when the stream fails or the lease outlives the dropped read.
#[tokio::test]
async fn a_dropped_staged_scan_releases_its_lease_immediately() {
    let fixture = crate::scribe::tail_rpc::fixtures::staged_generation_fixture_with_runs(2);
    let service = Arc::clone(&fixture.service);
    // One partition, so the stream is the leaf's own rather than a
    // coalescing stream whose spawned partition tasks end asynchronously.
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::new(1).session_config(),
    )
    .state();
    let (plan, capture_id) = resolve_staged_fixture(&fixture, Arc::clone(&service), &session).await;
    let leases = || {
        fixture
            .registry
            .leases(&fixture.key, fixture.generation)
            .expect("registry is readable")
    };
    assert_eq!(leases(), 1, "the resolved leaf holds the lease");
    let mut stream = execute_stream(Arc::clone(&plan), Arc::new(TaskContext::default()))
        .expect("the staged scan executes");
    let first = futures_util::StreamExt::next(&mut stream)
        .await
        .expect("the staged scan yields")
        .expect("the staged run reads");
    assert!(first.num_rows() > 0);
    assert_eq!(leases(), 1, "an open stream keeps the lease");
    drop(stream);
    drop(plan);
    assert_eq!(leases(), 1, "the retained capture keeps the lease");
    let wire = TenantTableBinding {
        tenant_id: fixture.key.tenant,
        namespace: "bifrost".to_owned(),
        table: "events".to_owned(),
    };
    service
        .release_capture(&wire, test_query_id(), capture_id)
        .expect("the capture is released");
    assert_eq!(leases(), 0, "releasing the capture releases the lease");
}

/// Returns the partition count each live source under `plan` advertises.
///
/// Walks past a mixed `UnionExec` to the memory and staged leaves, in the
/// order the resolver built them.
fn live_source_partitions(plan: &Arc<dyn ExecutionPlan>) -> Vec<usize> {
    if plan.children().is_empty() {
        return vec![plan.output_partitioning().partition_count()];
    }
    plan.children()
        .into_iter()
        .flat_map(live_source_partitions)
        .collect()
}

/// Returns every value of each batch's first column, which must be `Int64`.
///
/// # Panics
/// Panics when a batch's first column is not `Int64`.
fn first_int64_values(rows: &[RecordBatch]) -> Vec<i64> {
    rows.iter()
        .flat_map(|batch| {
            batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("first column is Int64")
                .values()
                .to_vec()
        })
        .collect()
}

/// Each live source reads at its own partition count and every row once.
///
/// At four target partitions, an empty snapshot and a one-batch memtable
/// cut each earn one memtable partition, as their bytes fall under one
/// scan chunk, and a small staged run reads as one partition by
/// `DataFusion`'s scan rules. Draining every partition returns
/// each row exactly once; the query predicate is the fragment's own
/// `FilterExec`, not the resolver's.
///
/// # Panics
/// Panics when resolution or execution fails, a source advertises a
/// different partition count, or the drained rows are not exactly once.
/// Appends one single-row synthetic batch with the given `lsn` and `seal_key`
/// into `memtable`.
///
/// # Panics
///
/// Panics if memtable insertion fails.
fn insert_single_row_memtable_batch(
    memtable: &Memtable,
    key: &SealKey,
    lsn: u64,
    batch: RecordBatch,
) {
    memtable
        .insert(
            key,
            ScribeAppendMeta {
                batch_id: *uuid::Uuid::now_v7().as_bytes(),
                schema_fingerprint: [0; 32],
                data_digest: [0; 16],
                data_len: 0,
                payload_digest: [0; 16],
                payload_len: 0,
                slice_index: 0,
                slice_count: 1,
                rows_accepted: 1,
                wal_lsn_min: WalLsn::new(lsn),
                wal_lsn_max: WalLsn::new(lsn),
                seal_key: key.to_string(),
            },
            batch,
        )
        .expect("single-row batch inserts");
}

#[tokio::test]
async fn scribe_live_sources_read_every_row_once_at_their_partition_count() {
    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::new(4).session_config(),
    )
    .state();

    // One memtable batch.
    let (tenant_id, schema, stream, resolver) = closure_fixture_resolver();
    let binding = closure_fixture_binding(tenant_id);
    let fingerprint = super::super::assignment_schema_fingerprint(schema.as_ref());
    let assignment = reading_capture(
        &resolver.tail,
        closure_assignment(
            local_scribe_scan_id(&binding, stream),
            binding,
            schema.as_ref(),
            signed_closure(),
            fingerprint,
        ),
    )
    .await;
    let plan = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("the one-batch cut resolves")
        .plan;
    assert_eq!(live_source_partitions(&plan), vec![1]);
    let rows = collect(plan, Arc::new(TaskContext::default()))
        .await
        .expect("the one-batch cut executes");
    let mut values = first_int64_values(&rows);
    values.sort_unstable();
    assert_eq!(
        values,
        vec![41, 97],
        "every memtable row is read exactly once"
    );

    // An empty snapshot.
    let empty = ScribeTailResolver::over(Arc::new(RecordingTail {
        stream,
        requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        batches: Vec::new(),
    }));
    let plan = empty
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("the empty cut resolves")
        .plan;
    assert_eq!(live_source_partitions(&plan), vec![1]);
    let rows = collect(plan, Arc::new(TaskContext::default()))
        .await
        .expect("the empty cut executes");
    assert_eq!(rows.iter().map(RecordBatch::num_rows).sum::<usize>(), 0);

    // A mixed cut: staged runs `[1, 2, 3]` plus one newer memtable batch.
    let fixture = crate::scribe::tail_rpc::fixtures::staged_generation_fixture_with_runs(1);
    let newer = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )])),
        vec![Arc::new(Int64Array::from(vec![10_i64]))],
    )
    .expect("newer memtable batch");
    insert_single_row_memtable_batch(&fixture.memtable, &fixture.key, 2, newer);
    let service = Arc::clone(&fixture.service);
    let (plan, _) = resolve_staged_fixture(&fixture, service, &session).await;
    assert_eq!(live_source_partitions(&plan), vec![1, 1]);
    let rows = collect(plan, Arc::new(TaskContext::default()))
        .await
        .expect("the mixed cut executes");
    let mut values = first_int64_values(&rows);
    values.sort_unstable();
    assert_eq!(values, vec![1, 2, 3, 10], "every row is read exactly once");
}

/// Opening a multi-batch memtable capture evaluates none of its rows:
/// resolving the follower's leaf retains the captured batches, and each
/// one is evaluated only when the source's stream needs its rows, so a
/// consumer that stops after the first batch never evaluates the rest.
/// The session's batch size is the first batch's two rows, so one pull
/// fills its output batch from that batch alone.
///
/// # Panics
/// Panics when resolution or the first pull fails, or when opening or a
/// pull examines rows the consumer did not request.
#[tokio::test]
async fn opening_a_memtable_capture_evaluates_no_row_until_pulled() {
    use crate::scribe::memtable::live_scan_for_test;
    use futures_util::StreamExt as _;

    let session = SessionContext::new_with_config(
        crate::resources::OracleSessionShape::new(1).session_config(),
    )
    .state();
    let tenant_id = DataTenantId::new_v7();
    let schema = closure_fixture_schema();
    let day = crate::test_support::day_partition(2026, 8, 19);
    let (key, memtable) = closure_fixture_memtable(tenant_id, day, &schema);
    for (lsn, duration) in [(8, 113_i64), (9, 127_i64)] {
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(StringArray::from(vec!["later"])),
                Arc::new(Int64Array::from(vec![duration])),
                Arc::new(StringArray::from(vec!["STATUS_CODE_OK"])),
            ],
        )
        .expect("later batch");
        insert_single_row_memtable_batch(&memtable, &key, lsn, batch);
    }
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::now_v7()),
        WriterEpoch::new(2),
    );
    let resolver = ScribeTailResolver::over(Arc::new(FetchLiveTailService::new(stream, memtable)));
    let binding = closure_fixture_binding(tenant_id);
    let assignment = reading_capture(
        &resolver.tail,
        closure_assignment(
            local_scribe_scan_id(&binding, stream),
            binding,
            schema.as_ref(),
            signed_closure(),
            super::super::assignment_schema_fingerprint(schema.as_ref()),
        ),
    )
    .await;

    let before = live_scan_for_test();
    let plan = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("the three-batch cut resolves")
        .plan;
    assert_eq!(live_scan_for_test().0, before.0, "opening examines no row");

    let two_rows = TaskContext::default()
        .with_session_config(datafusion::prelude::SessionConfig::new().with_batch_size(2));
    let mut rows = plan
        .execute(0, Arc::new(two_rows))
        .expect("the memtable partition opens");
    let first = rows
        .next()
        .await
        .expect("a first batch")
        .expect("the first batch evaluates");
    assert_eq!(first_int64_values(&[first]), vec![41, 97]);
    assert_eq!(
        live_scan_for_test().0 - before.0,
        2,
        "the first pull examines only the first batch"
    );
    drop(rows);
    drop(plan);
    assert_eq!(
        live_scan_for_test().0 - before.0,
        2,
        "dropping the stream evaluates no later batch"
    );
}

/// A resolved memtable leaf reads the capture it opened, not the
/// memtable's current state: a batch appended after resolution, before
/// any row is pulled, is not in the answer.
///
/// # Panics
/// Panics when resolution, the append or execution fails, or when the
/// answer differs from the captured rows.
#[tokio::test]
async fn a_memtable_leaf_keeps_its_capture_through_later_writes() {
    let session = SessionContext::new().state();
    let tenant_id = DataTenantId::new_v7();
    let schema = closure_fixture_schema();
    let day = crate::test_support::day_partition(2026, 8, 19);
    let (key, memtable) = closure_fixture_memtable(tenant_id, day, &schema);
    let stream = StreamIdentity::new(
        crate::stream_identity::NodeId::new(uuid::Uuid::now_v7()),
        WriterEpoch::new(2),
    );
    let resolver = ScribeTailResolver::over(Arc::new(FetchLiveTailService::new(
        stream,
        Arc::clone(&memtable),
    )));
    let binding = closure_fixture_binding(tenant_id);
    let assignment = reading_capture(
        &resolver.tail,
        closure_assignment(
            local_scribe_scan_id(&binding, stream),
            binding,
            schema.as_ref(),
            signed_closure(),
            super::super::assignment_schema_fingerprint(schema.as_ref()),
        ),
    )
    .await;
    let plan = resolver
        .resolve(
            ClusterRole::Scribe,
            test_query_id(),
            &assignment,
            &table_of(&schema),
            &RemoteScanPayload::default(),
            &session,
        )
        .await
        .expect("the capture resolves")
        .plan;

    let later = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec!["later"])),
            Arc::new(Int64Array::from(vec![113_i64])),
            Arc::new(StringArray::from(vec!["STATUS_CODE_OK"])),
        ],
    )
    .expect("later batch");
    let meta = ScribeAppendMeta {
        batch_id: *uuid::Uuid::now_v7().as_bytes(),
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 1,
        wal_lsn_min: WalLsn::new(8),
        wal_lsn_max: WalLsn::new(8),
        seal_key: key.to_string(),
    };
    memtable
        .insert(&key, meta, later)
        .expect("the later batch inserts");
    let rows = collect(plan, Arc::new(TaskContext::default()))
        .await
        .expect("the capture executes");

    let mut values = first_int64_values(&rows);
    values.sort_unstable();
    assert_eq!(values, vec![41, 97], "only the captured rows");
}

/// Every authenticated request-component contradiction fails before resolution.
///
/// # Panics
/// Panics if the canonical physical-plan fixtures cannot be encoded or decoded.
pub(crate) async fn assert_complete_preflight_matrix() {
    let (request, binding) = scribe_request().expect("valid Scribe request");
    let calls = Arc::new(AtomicUsize::new(0));
    let follower = PhysicalPlanFollower::new(CountingResolver {
        calls: Arc::clone(&calls),
        schema: Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            true,
        )])),
    });
    let first = PhysicalPlanNode::decode(request.physical_plan_bytes.as_slice())
        .expect("first extension decodes");
    let second_bytes = physical_plan_to_bytes_with_extension_codec(
        Arc::new(RemoteSourcePlaceholderExec::new(
            "scan-two",
            &request.assignments[0].schema_fingerprint,
            Arc::new(Schema::new(vec![Field::new(
                "value",
                DataType::Int64,
                true,
            )])),
        )),
        &OraclePhysicalExtensionCodec::encoder(),
    )
    .expect("second extension encodes");
    let second = PhysicalPlanNode::decode(second_bytes.as_ref()).expect("second extension decodes");
    let mut multiple = request.clone();
    multiple.assignments.push(FollowerScanAssignment {
        scan_id: "scan-two".to_owned(),
        ..multiple.assignments[0].clone()
    });
    multiple.physical_plan_bytes = PhysicalPlanNode {
        physical_plan_type: Some(PhysicalPlanType::Union(
            datafusion_proto::protobuf::UnionExecNode {
                inputs: vec![first.clone(), second],
            },
        )),
    }
    .encode_to_vec();
    multiple.plan_fingerprint = physical_plan_fingerprint(&multiple.physical_plan_bytes);
    assert!(
        follower
            .preflight(&multiple, &authenticated(&request, &binding))
            .is_ok()
    );
    let malformed = malformed_follower_requests(&request, &first);
    for case in malformed {
        let state = SessionStateBuilder::new().with_default_features().build();
        assert!(
            follower
                .decode(
                    &case,
                    authenticated(&request, &binding),
                    &state,
                    &TaskContext::default()
                )
                .await
                .is_err()
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(follower.effect_counts(), (0, 0, 0, 0));
}
