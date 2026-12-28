use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{AuditOutcome, AuthContext, Gate, GateAudit, IngestError};
use crate::catalog::{TableRef, TableUid};
use crate::contracts::{DecodedOtlp, FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
use crate::limits::IngestLimits;
use crate::namespaces::BifrostNamespace;
use arrow::array::Array as _;
use arrow::record_batch::RecordBatch;
use async_trait::async_trait;
use futures_util::StreamExt as _;
use wyrd_runtime::{
    Action, Permission, PermissionScope, PermissionSet, Principal, PrincipalKind, Resource,
};
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::QueryStreamFrame;
use wyrd_spec::vala::error::BifrostError;
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;

/// One exact Gate family description captured during owner initialization.
type GateMetricDescription = (String, String, Option<metrics::Unit>, String);

/// Recorder that observes boot descriptions while retaining normal metric behavior.
#[derive(Debug, Default)]
struct GateBootRecorder {
    /// Standard recorder used to verify family registration and initial values.
    metrics: wyrd_bench::BenchmarkRecorder,
    /// Exact kind, family, unit, and help text emitted during initialization.
    descriptions: Mutex<Vec<GateMetricDescription>>,
}

impl metrics::Recorder for GateBootRecorder {
    /// Retain one counter description exactly as emitted at boot.
    fn describe_counter(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.descriptions
            .lock()
            .expect("description registry")
            .push((
                "counter".to_owned(),
                key.as_str().to_owned(),
                unit,
                description.to_string(),
            ));
    }

    /// Retain one gauge description exactly as emitted at boot.
    fn describe_gauge(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.descriptions
            .lock()
            .expect("description registry")
            .push((
                "gauge".to_owned(),
                key.as_str().to_owned(),
                unit,
                description.to_string(),
            ));
    }

    /// Retain one histogram description exactly as emitted at boot.
    fn describe_histogram(
        &self,
        key: metrics::KeyName,
        unit: Option<metrics::Unit>,
        description: metrics::SharedString,
    ) {
        self.descriptions
            .lock()
            .expect("description registry")
            .push((
                "histogram".to_owned(),
                key.as_str().to_owned(),
                unit,
                description.to_string(),
            ));
    }

    /// Delegate counter registration to the behavioral recorder.
    fn register_counter(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Counter {
        metrics::Recorder::register_counter(&self.metrics, key, metadata)
    }

    /// Delegate gauge registration to the behavioral recorder.
    fn register_gauge(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Gauge {
        metrics::Recorder::register_gauge(&self.metrics, key, metadata)
    }

    /// Delegate histogram registration to the behavioral recorder.
    fn register_histogram(
        &self,
        key: &metrics::Key,
        metadata: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Recorder::register_histogram(&self.metrics, key, metadata)
    }
}

/// D24 describes every Gate family at boot and registers the active gauge.
///
/// # Panics
///
/// Panics when a required description, canonical help text, terminal label,
/// or the initialized query gauge is absent.
#[test]
fn d24_gate_metric_families_are_described_and_registered_at_boot() {
    let recorder = GateBootRecorder::default();
    metrics::with_local_recorder(&recorder, super::initialize_gate_metrics);
    assert_eq!(
        *recorder.descriptions.lock().expect("description registry"),
        [
            (
                "counter".to_owned(),
                "bifrost_gate_requests_total".to_owned(),
                None,
                "Total Bifrost Gate requests by operation and terminal outcome.".to_owned(),
            ),
            (
                "histogram".to_owned(),
                "bifrost_gate_request_duration_seconds".to_owned(),
                Some(metrics::Unit::Seconds),
                "Bifrost Gate request duration by operation and terminal outcome.".to_owned(),
            ),
            (
                "counter".to_owned(),
                "bifrost_gate_query_streams_total".to_owned(),
                None,
                "Total Bifrost Gate query streams by terminal outcome.".to_owned(),
            ),
            (
                "histogram".to_owned(),
                "bifrost_gate_query_stream_duration_seconds".to_owned(),
                Some(metrics::Unit::Seconds),
                "Bifrost Gate query-stream duration by terminal outcome.".to_owned(),
            ),
            (
                "gauge".to_owned(),
                "bifrost_gate_active_streams".to_owned(),
                None,
                "Current authorized and admitted Bifrost Gate query streams.".to_owned(),
            ),
            (
                "gauge".to_owned(),
                "bifrost_gate_active_requests".to_owned(),
                None,
                "Current Bifrost Gate requests by closed operation.".to_owned(),
            ),
            (
                "counter".to_owned(),
                "bifrost_gate_rejections_total".to_owned(),
                None,
                "Total rejected Bifrost Gate requests by operation and closed reason.".to_owned(),
            ),
        ]
    );
    assert_eq!(
        recorder
            .metrics
            .snapshot()
            .gauges
            .get("bifrost_gate_active_streams{operation=\"query\"}"),
        Some(&0.0)
    );
    let snapshot = recorder.metrics.snapshot();
    for operation in ["write", "query"] {
        for outcome in ["success", "rejected", "failed", "cancelled"] {
            assert_eq!(
                snapshot.counters.get(&format!(
                    "bifrost_gate_requests_total{{operation=\"{operation}\",outcome=\"{outcome}\"}}"
                )),
                Some(&0)
            );
        }
    }
    for outcome in ["success", "rejected", "failed", "cancelled"] {
        assert_eq!(
            snapshot.counters.get(&format!(
                "bifrost_gate_query_streams_total{{outcome=\"{outcome}\"}}"
            )),
            Some(&0)
        );
    }
}

/// Admission pressure is counted once as a rejected write request.
#[test]
fn admission_status_maps_to_one_rejected_write_outcome() {
    let status = wyrd_tonic::tonic::Status::new(
        wyrd_tonic::tonic::Code::ResourceExhausted,
        "ingest writer busy",
    );
    let result: Result<
        wyrd_tonic::tonic::Response<wyrd_tonic::wyrd::v1::InsertBatchResponse>,
        wyrd_tonic::tonic::Status,
    > = Err(status);
    assert_eq!(super::ingest_request_outcome(&result), "rejected");
}

struct TestScribe;

#[async_trait]
impl crate::contracts::Scribe for TestScribe {
    fn is_ready(&self) -> bool {
        true
    }

    /// Records one owner-backed frame accepted by the Gate test double.
    ///
    /// # Errors
    ///
    /// This test implementation is infallible after its frame assertions;
    /// assertion failures panic rather than returning [`ScribeError`].
    async fn ingest_frame(
        &self,
        frame: crate::contracts::ScribeIngressFrame,
    ) -> Result<crate::contracts::FrameAdmission, crate::contracts::ScribeError> {
        let _ = frame;
        Ok(crate::contracts::FrameAdmission {
            batch_id: uuid::Uuid::now_v7(),
            rows_accepted: 0,
            receipt_micros: 0,
            first_commit: true,
        })
    }

    /// Resolves every destination to one fixed registered identity.
    ///
    /// # Errors
    ///
    /// This test implementation never fails.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, crate::contracts::ScribeError> {
        Ok(TableUid::from_bytes([7; 16]))
    }
}

struct NotReadyScribe;

#[async_trait]
impl crate::contracts::Scribe for NotReadyScribe {
    fn is_ready(&self) -> bool {
        false
    }

    async fn ingest_frame(
        &self,
        _frame: crate::contracts::ScribeIngressFrame,
    ) -> Result<crate::contracts::FrameAdmission, crate::contracts::ScribeError> {
        panic!("a not-ready Scribe must be rejected by Gate first");
    }

    /// Refuses resolution because Gate must reject a not-ready Scribe first.
    ///
    /// # Errors
    ///
    /// Never returns; reaching it panics the owning test.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, crate::contracts::ScribeError> {
        panic!("a not-ready Scribe must be rejected by Gate first");
    }
}

/// Recording [`GateAudit`] double standing in for the tenant-scoped writer.
///
/// Gate refuses every write when composed without a sink, so a Gate under test needs a
/// sink before any authorization path is reachable at all. This keeps the
/// decisions in memory so a test can assert what was recorded.
struct RecordingAudit {
    /// Every recorded decision as `(resource, outcome)`, in append order.
    decisions: Mutex<Vec<(String, AuditOutcome)>>,
}

impl RecordingAudit {
    /// Builds one empty sink.
    fn new() -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(Vec::new()),
        })
    }

    /// Copies the recorded decisions out for assertion.
    ///
    /// # Panics
    /// Panics when a recording thread poisoned the decision lock.
    fn decisions(&self) -> Vec<(String, AuditOutcome)> {
        self.decisions
            .lock()
            .expect("recording audit lock is uncontended")
            .clone()
    }
}

impl GateAudit for RecordingAudit {
    /// Records the decision in memory, in staging order.
    fn stage_write_decision(&self, _auth: &AuthContext, resource: &str, outcome: AuditOutcome) {
        self.decisions
            .lock()
            .expect("recording audit lock is uncontended")
            .push((resource.to_owned(), outcome));
    }
}

struct CountingScribe {
    calls: Arc<AtomicUsize>,
    /// Row count of every canonical batch Gate handed to Scribe, in order.
    rows: Arc<Mutex<Vec<usize>>>,
    /// `card_uid` value of every handed row, in accepted order.
    card_uids: Arc<Mutex<Vec<Option<String>>>>,
}

impl CountingScribe {
    /// Builds one counting double sharing `calls` and its own row log.
    fn new(calls: Arc<AtomicUsize>) -> Self {
        Self {
            calls,
            rows: Arc::new(Mutex::new(Vec::new())),
            card_uids: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait]
impl crate::contracts::Scribe for CountingScribe {
    fn is_ready(&self) -> bool {
        true
    }

    /// Records one owner-backed frame accepted by the counting test double.
    ///
    /// # Errors
    ///
    /// This implementation returns no error after the frame invariants
    /// succeed; invariant violations panic in the test that owns it.
    ///
    /// # Panics
    ///
    /// Panics when the frame's tenant differs from its principal's, its table
    /// is not `bifrost.traces.spans`, it carries a schema fingerprint, its
    /// payload is not an owner-backed canonical batch, or a `subject_card_uid`
    /// column is missing, not Utf8, unparseable, or outside the signed scope,
    /// and when a row or card log lock is poisoned.
    async fn ingest_frame(
        &self,
        frame: crate::contracts::ScribeIngressFrame,
    ) -> Result<crate::contracts::FrameAdmission, crate::contracts::ScribeError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(frame.authenticated_tenant, frame.principal.tenant_id);
        assert_eq!(frame.table.fqn(), "bifrost.traces.spans");
        assert!(frame.expected_schema_fingerprint.is_none());
        let crate::contracts::IngressPayload::Canonical(canonical) = &frame.payload else {
            panic!("Gate must hand Scribe validated canonical batches");
        };
        assert!(canonical.owner.is_some(), "Gate must move its decode owner");
        self.rows
            .lock()
            .expect("row log is not poisoned")
            .extend(canonical.batches.iter().map(RecordBatch::num_rows));
        let scope = frame.attributed_cards.as_deref();
        let mut handed = self.card_uids.lock().expect("card log is not poisoned");
        for batch in &canonical.batches {
            let column = batch
                .column_by_name("subject_card_uid")
                .expect("a canonical signal batch carries its correlation column")
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("subject_card_uid is Utf8");
            for row in 0..column.len() {
                if column.is_null(row) {
                    handed.push(None);
                    continue;
                }
                let raw = column.value(row);
                let uid = wyrd_spec::ids::CardUid::from_str(raw)
                    .expect("Gate must only hand Scribe parseable UIDs");
                assert!(
                    scope.is_some_and(|scope| scope.contains(&uid)),
                    "Gate must not hand Scribe a UID outside the signed scope"
                );
                handed.push(Some(raw.to_owned()));
            }
        }
        Ok(crate::contracts::FrameAdmission {
            batch_id: uuid::Uuid::now_v7(),
            rows_accepted: 0,
            receipt_micros: 0,
            first_commit: true,
        })
    }

    /// Resolves every destination to one fixed registered identity.
    ///
    /// # Errors
    ///
    /// This test implementation never fails.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, crate::contracts::ScribeError> {
        Ok(TableUid::from_bytes([7; 16]))
    }
}

/// Scribe double that resolves every destination to one chosen UID and
/// counts how far Gate let each write travel.
struct ResolvingScribe {
    /// Registered identity every destination resolves to.
    table_uid: TableUid,
    /// Destination resolutions Gate requested.
    resolved: AtomicUsize,
    /// Frames Gate handed on after authorization.
    ingested: AtomicUsize,
}

impl ResolvingScribe {
    /// Builds one double resolving to `table_uid`.
    fn new(table_uid: TableUid) -> Arc<Self> {
        Arc::new(Self {
            table_uid,
            resolved: AtomicUsize::new(0),
            ingested: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl crate::contracts::Scribe for ResolvingScribe {
    /// Counts one authorized frame.
    ///
    /// # Errors
    ///
    /// This test implementation never fails.
    async fn ingest_frame(
        &self,
        _frame: crate::contracts::ScribeIngressFrame,
    ) -> Result<crate::contracts::FrameAdmission, crate::contracts::ScribeError> {
        self.ingested.fetch_add(1, Ordering::Relaxed);
        Ok(crate::contracts::FrameAdmission {
            batch_id: uuid::Uuid::now_v7(),
            rows_accepted: 0,
            receipt_micros: 0,
            first_commit: true,
        })
    }

    /// Counts one resolution and answers the configured identity.
    ///
    /// # Errors
    ///
    /// This test implementation never fails.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, crate::contracts::ScribeError> {
        self.resolved.fetch_add(1, Ordering::Relaxed);
        Ok(self.table_uid)
    }
}

/// One producer context on the wire with `trace` and `span` filling its
/// ids and the sampled flag set.
fn producer(trace: &[u8], span: &[u8]) -> wyrd_tonic::wyrd::v1::ProducerTraceContext {
    wyrd_tonic::wyrd::v1::ProducerTraceContext {
        trace_id: trace.to_vec(),
        span_id: span.to_vec(),
        trace_flags: 1,
        trace_state: String::new(),
    }
}

/// Malformed producer contexts and those past the bound are skipped, and
/// the valid ones link in the frame's order.
#[test]
fn producer_links_skip_malformed_and_excess_contexts() {
    let mut wide_flags = producer(&[2; 16], &[2; 8]);
    wide_flags.trace_flags = 256;
    let mut contexts = vec![
        producer(&[1; 16], &[1; 8]),
        producer(&[0; 16], &[1; 8]),
        producer(&[1; 16], &[0; 8]),
        producer(&[1; 15], &[1; 8]),
        producer(&[1; 16], &[1; 9]),
        wide_flags,
        producer(&[3; 16], &[3; 8]),
    ];
    contexts.extend((0..wyrd_queue::MAX_PRODUCER_TRACES).map(|_| producer(&[4; 16], &[4; 8])));

    let links = super::producer_links(&contexts);

    let ids: Vec<_> = links
        .iter()
        .map(|(trace, span, _)| (trace.as_bytes()[0], span.as_bytes()[0]))
        .collect();
    let mut expected = vec![(1, 1), (3, 3)];
    expected.resize(wyrd_queue::MAX_PRODUCER_TRACES - 5, (4, 4));
    assert_eq!(ids, expected);
}

/// One native frame for `table` carrying a fresh `UUIDv7` batch identity.
fn native_frame(table: &str) -> wyrd_tonic::wyrd::v1::InsertBatchRequest {
    wyrd_tonic::wyrd::v1::InsertBatchRequest {
        table: table.to_owned(),
        wyrd_batch_id: uuid::Uuid::now_v7().as_bytes().to_vec().into(),
        arrow_ipc: Vec::new().into(),
        producer_trace_contexts: Vec::new(),
        table_version: 1,
    }
}

/// One authenticated context for `id` of `kind` holding exactly `permissions`.
fn context_with(
    id: PrincipalId,
    kind: PrincipalKind,
    permissions: impl IntoIterator<Item = Permission>,
) -> AuthContext {
    let tenant = DataTenantId::new_v7();
    AuthContext {
        principal: Principal::new(id, kind, tenant, PermissionSet::from_iter(permissions)),
        tenant,
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        deployment_environment: None,
    }
}

/// A random registered table identity.
fn random_uid() -> TableUid {
    TableUid::from_bytes(*uuid::Uuid::now_v7().as_bytes())
}

/// One user context in a fresh tenant, granted wildcard `bifrost_record_write`
/// only when `with_permission` is set, so a Gate test can drive both the allowed
/// and the RBAC-denied path.
fn auth_context(with_permission: bool) -> AuthContext {
    let tenant = DataTenantId::new_v7();
    let permissions = if with_permission {
        PermissionSet::from_iter([Permission::bifrost_record_write()])
    } else {
        PermissionSet::new()
    };
    let principal = Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        permissions,
    );
    AuthContext {
        principal,
        tenant,
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        deployment_environment: None,
    }
}

/// One authenticated context whose principal carries the shared signed scope.
///
/// Card correlation is only assertable from a signed scope, so a Gate test
/// that exercises `wyrd.card_uid` needs a service principal rather than the
/// plain user `auth_context` builds.
fn scoped_auth_context() -> AuthContext {
    let principal = crate::test_support::scoped_service(
        crate::tables::signal::correlation_fixture::scope(),
        PermissionSet::from_iter([Permission::bifrost_record_write()]),
    );
    let tenant = principal.tenant_id;
    AuthContext {
        principal,
        tenant,
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        deployment_environment: None,
    }
}

/// One valid span carrying `card_uid` as its record correlation attribute.
fn span_resource_with_card(
    index: u8,
    card_uid: &str,
) -> wyrd_tonic::otlp::trace::v1::ResourceSpans {
    let mut resource = span_resource(index, true);
    resource.scope_spans[0].spans[0].attributes = vec![wyrd_tonic::otlp::common::v1::KeyValue {
        key: "wyrd.card_uid".to_owned(),
        value: Some(wyrd_tonic::otlp::common::v1::AnyValue {
            value: Some(wyrd_tonic::otlp::common::v1::any_value::Value::StringValue(
                card_uid.to_owned(),
            )),
        }),
    }];
    resource
}

/// Couples one trace fixture to a real root-backed decode owner.
fn decoded_trace(request: ExportTraceServiceRequest) -> DecodedOtlp<ExportTraceServiceRequest> {
    DecodedOtlp::new(request, 0, crate::scribe::otlp_decode_owner_for_test(1))
}

fn test_interceptor() -> super::auth::IngestAuthInterceptor {
    let mut keys = std::collections::HashMap::new();
    keys.insert(
        wyrd_auth_verify::Kid::new("test").expect("test kid is valid"),
        Arc::new(
            wyrd_auth_verify::public_key_from_pem(
                b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n",
            )
            .expect("test key is valid"),
        ),
    );
    let verifier = wyrd_auth_verify::TokenVerifier::new(
        keys,
        "wyrd",
        wyrd_auth_verify::WyrdAuthVerifySettings::default(),
    );
    super::auth::ingest_auth_interceptor(Arc::new(verifier))
}

/// Gate composes from injected seams without any server boot.
///
/// Construction is the only thing under test: the Scribe, interceptor, and
/// audit sink are all supplied directly, so a composition change that
/// started requiring server state fails here rather than in a journey.
#[test]
fn gate_constructs_with_injected_seams_without_server_boot() {
    let mut keys = std::collections::HashMap::new();
    keys.insert(
        wyrd_auth_verify::Kid::new("test").expect("test kid is valid"),
        Arc::new(
            wyrd_auth_verify::public_key_from_pem(
                b"-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAWhCX9H41EwSjJJI1E6X3z5fTKyCZ3v2DsJluJ+DZ8Vw=\n-----END PUBLIC KEY-----\n",
            )
            .expect("test key is valid"),
        ),
    );
    let verifier = wyrd_auth_verify::TokenVerifier::new(
        keys,
        "wyrd",
        wyrd_auth_verify::WyrdAuthVerifySettings::default(),
    );
    let _gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(TestScribe),
        crate::gate::auth::ingest_auth_interceptor(Arc::new(verifier)),
        IngestLimits::default(),
    );
}

/// Gate records the write decision before it admits or refuses the write.
///
/// Two halves share one test because they are the same invariant seen from
/// both sides. A Gate composed with no sink must refuse before it even evaluates the
/// permission, so an unrecorded write never reaches Scribe. A Gate with a
/// sink must have the refusal already in the sink by the time the caller
/// sees it, and still hand Scribe nothing.
#[tokio::test]
async fn gate_enforces_bifrost_record_write() {
    let scribe_calls = Arc::new(AtomicUsize::new(0));
    // A Gate composed without a sink refuses before evaluating a decision,
    // so an unrecorded write never reaches Scribe.
    let unrecorded = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(CountingScribe::new(Arc::clone(&scribe_calls))),
        test_interceptor(),
        IngestLimits::default(),
    );
    let error = unrecorded
        .ingest_decoded_resource_spans(
            &auth_context(true),
            decoded_trace(ExportTraceServiceRequest::default()),
        )
        .await
        .expect_err("a Gate composed without an audit sink must refuse");
    assert!(matches!(error, IngestError::Internal(_)));
    assert_eq!(scribe_calls.load(Ordering::Relaxed), 0);

    let audit = RecordingAudit::new();
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(CountingScribe::new(Arc::clone(&scribe_calls))),
        test_interceptor(),
        IngestLimits::default(),
    )
    .with_audit(Arc::clone(&audit));

    let error = gate
        .ingest_decoded_resource_spans(
            &auth_context(false),
            decoded_trace(ExportTraceServiceRequest::default()),
        )
        .await
        .expect_err("permission must be denied");
    assert!(matches!(error, IngestError::RbacDenied { .. }));
    assert_eq!(scribe_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        audit
            .decisions()
            .iter()
            .map(|decision| decision.1)
            .collect::<Vec<_>>(),
        vec![AuditOutcome::Denied],
        "the refusal is recorded before it is returned"
    );
}

/// Proves the server-written gateway call and storage object tables are
/// reserved to server capture: a public write by even a wildcard holder
/// is refused before Scribe resolves anything, and each refusal is
/// recorded against the table it targeted.
///
/// # Panics
///
/// Panics when a write is admitted, reaches Scribe, or is not recorded
/// as denied.
#[tokio::test]
async fn gate_reserves_server_capture_tables() {
    for table in ["bifrost.gateway.calls", "bifrost.storage.objects"] {
        let scribe = ResolvingScribe::new(random_uid());
        let audit = RecordingAudit::new();
        let gate = Gate::<RecordingAudit>::with_test_scribe(
            Arc::clone(&scribe) as Arc<dyn crate::contracts::Scribe>,
            test_interceptor(),
            IngestLimits::default(),
        )
        .with_audit(Arc::clone(&audit));
        let limits = IngestLimits::default();
        let wildcard = [Permission {
            resource: Resource::Wildcard,
            action: Action::Wildcard,
            scope: PermissionScope::All,
        }];

        let context = context_with(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            wildcard,
        );
        let error = gate
            .dispatch_native_frame(&limits, &context, native_frame(table))
            .await
            .expect_err("no public principal writes a reserved table");
        assert!(matches!(
            error,
            IngestError::ReservedBuiltinWriteDenied { .. }
        ));
        assert_eq!(scribe.resolved.load(Ordering::Relaxed), 0);
        assert_eq!(scribe.ingested.load(Ordering::Relaxed), 0);
        assert_eq!(
            audit.decisions(),
            vec![(table.to_owned(), AuditOutcome::Denied)]
        );
    }
}

/// A table-scoped record write is authorized against the resolved UID.
///
/// The same grant is refused when the destination resolves to another
/// registration, while the rest of `bifrost.gateway` stays unreserved for an
/// ordinary wildcard writer.
///
/// # Panics
///
/// Panics when the foreign-UID write is admitted or refused with anything but
/// `RbacDenied`, reaches Scribe, the exact-UID or wildcard write is refused, or
/// Scribe does not ingest exactly those two frames.
#[tokio::test]
async fn gate_authorizes_record_writes_against_the_resolved_table_uid() {
    let granted = random_uid();
    let scoped = context_with(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        [Permission {
            resource: Resource::BifrostRecord,
            action: Action::Write,
            scope: TableRef::new(BifrostNamespace::Traces, "spans").permission_scope(&granted),
        }],
    );
    let limits = IngestLimits::default();
    let gate_resolving_to = |table_uid| {
        let scribe = ResolvingScribe::new(table_uid);
        let gate = Gate::<RecordingAudit>::with_test_scribe(
            Arc::clone(&scribe) as Arc<dyn crate::contracts::Scribe>,
            test_interceptor(),
            IngestLimits::default(),
        )
        .with_audit(RecordingAudit::new());
        (gate, scribe)
    };

    let (gate, scribe) = gate_resolving_to(random_uid());
    let error = gate
        .dispatch_native_frame(&limits, &scoped, native_frame("bifrost.traces.spans"))
        .await
        .expect_err("a grant for another registration does not cover this one");
    assert!(matches!(error, IngestError::RbacDenied { .. }));
    assert_eq!(scribe.ingested.load(Ordering::Relaxed), 0);

    let (gate, scribe) = gate_resolving_to(granted);
    gate.dispatch_native_frame(&limits, &scoped, native_frame("bifrost.traces.spans"))
        .await
        .expect("the grant covers its exact registration");
    let wildcard = context_with(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        [Permission::bifrost_record_write()],
    );
    gate.dispatch_native_frame(&limits, &wildcard, native_frame("bifrost.gateway.other"))
        .await
        .expect("only the exact call table is reserved");
    assert_eq!(scribe.ingested.load(Ordering::Relaxed), 2);
}

/// Authentication runs before Gate reads anything from the request.
///
/// An unauthenticated caller is refused on metadata alone, so no frame body
/// and no audit sink is needed to reach the refusal.
#[tokio::test]
async fn gate_authenticates_before_reading_frames() {
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(TestScribe),
        test_interceptor(),
        IngestLimits::default(),
    );
    let metadata = wyrd_tonic::tonic::metadata::MetadataMap::new();
    assert!(gate.authenticate(&metadata).is_err());
}

/// One valid span in `resource_spans` position `index`, or an invalid one.
///
/// An invalid span carries a truncated trace id, which the canonical trace
/// projection rejects whole while accepting its siblings.
fn span_resource(index: u8, valid: bool) -> wyrd_tonic::otlp::trace::v1::ResourceSpans {
    wyrd_tonic::otlp::trace::v1::ResourceSpans {
        scope_spans: vec![wyrd_tonic::otlp::trace::v1::ScopeSpans {
            spans: vec![wyrd_tonic::otlp::trace::v1::Span {
                trace_id: if valid {
                    vec![index; 16]
                } else {
                    vec![index; 3]
                },
                span_id: vec![index; 8],
                name: format!("span-{index}"),
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                ..wyrd_tonic::otlp::trace::v1::Span::default()
            }],
            ..wyrd_tonic::otlp::trace::v1::ScopeSpans::default()
        }],
        ..wyrd_tonic::otlp::trace::v1::ResourceSpans::default()
    }
}

/// Gate projects a mixed OTLP export into exactly the accepted rows (S1).
///
/// Scribe receives one canonical batch whose row count equals the accepted
/// span count, so the ordinals it stamps form one contiguous range starting
/// at zero with no gap left by a rejected span. A span whose `wyrd.card_uid`
/// lies outside the principal's signed scope, or carries a Card reference
/// instead of a UID, is one more rejected sibling rather than a
/// whole-request refusal: its valid siblings still store, and the returned
/// partial-success counts stay exact.
#[tokio::test]
async fn mixed_otlp_projection_assigns_only_accepted_contiguous_ordinals() {
    use crate::tables::signal::correlation_fixture;

    let scribe_calls = Arc::new(AtomicUsize::new(0));
    let scribe = Arc::new(CountingScribe::new(Arc::clone(&scribe_calls)));
    let rows = Arc::clone(&scribe.rows);
    let card_uids = Arc::clone(&scribe.card_uids);
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        scribe,
        test_interceptor(),
        IngestLimits::default(),
    )
    .with_audit(RecordingAudit::new());

    let outcome = gate
        .ingest_decoded_resource_spans(
            &scoped_auth_context(),
            decoded_trace(ExportTraceServiceRequest {
                resource_spans: vec![
                    span_resource(1, true),
                    span_resource(2, false),
                    span_resource_with_card(3, correlation_fixture::IN_SCOPE),
                    span_resource_with_card(4, correlation_fixture::OUT_OF_SCOPE),
                    span_resource_with_card(5, correlation_fixture::REFERENCE_TEXT),
                    span_resource(6, true),
                ],
            }),
        )
        .await
        .expect("Gate must route without consulting its catalog adapter");

    assert_eq!(
        (outcome.accepted_spans, outcome.rejected_spans),
        (3, 3),
        "an unauthorized correlation rejects only its own span"
    );
    assert!(outcome.rejection_message.is_some());
    assert_eq!(scribe_calls.load(Ordering::Relaxed), 1);
    assert_eq!(*rows.lock().expect("row log is not poisoned"), vec![3]);
    assert_eq!(
        *card_uids.lock().expect("card log is not poisoned"),
        vec![None, Some(correlation_fixture::IN_SCOPE.to_owned()), None,],
        "only accepted rows reach Scribe, in request order"
    );
}

/// An export with no accepted span never reaches Scribe (S1).
///
/// Gate still returns the projection's own partial-success outcome, so the
/// OTLP caller observes its rejections unchanged.
#[tokio::test]
async fn all_invalid_otlp_returns_existing_outcome_without_scribe() {
    let scribe_calls = Arc::new(AtomicUsize::new(0));
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(CountingScribe::new(Arc::clone(&scribe_calls))),
        test_interceptor(),
        IngestLimits::default(),
    )
    .with_audit(RecordingAudit::new());

    let outcome = gate
        .ingest_decoded_resource_spans(
            &auth_context(true),
            decoded_trace(ExportTraceServiceRequest {
                resource_spans: vec![span_resource(1, false), span_resource(2, false)],
            }),
        )
        .await
        .expect("a fully rejected export is a successful partial response");

    assert_eq!((outcome.accepted_spans, outcome.rejected_spans), (0, 2));
    assert!(outcome.rejection_message.is_some());
    assert_eq!(scribe_calls.load(Ordering::Relaxed), 0);
}

/// A closed Gate refuses new work before it hands anything to Scribe.
///
/// Shutdown must not leave a window where an admitted request still reserves
/// Scribe capacity, so the closure check is asserted through the Scribe call
/// count rather than through the returned error alone.
#[tokio::test]
async fn close_rejects_new_work_before_scribe_handoff() {
    let scribe_calls = Arc::new(AtomicUsize::new(0));
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(CountingScribe::new(Arc::clone(&scribe_calls))),
        test_interceptor(),
        IngestLimits::default(),
    );
    gate.close();

    let error = gate
        .ingest_decoded_resource_spans(
            &auth_context(true),
            decoded_trace(ExportTraceServiceRequest::default()),
        )
        .await
        .expect_err("closed Gate must reject new work");
    assert!(matches!(error, IngestError::IngressClosed));
    assert_eq!(scribe_calls.load(Ordering::Relaxed), 0);
}

/// Gate fails closed while its local Scribe is still recovering.
///
/// The refusal must come from the readiness check rather than from the
/// Scribe call itself, so the double panics if it is ever reached.
#[tokio::test]
async fn gate_rejects_ingest_when_scribe_recovery_is_incomplete() {
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(NotReadyScribe),
        test_interceptor(),
        IngestLimits::default(),
    );

    let error = gate
        .ingest_decoded_resource_spans(
            &auth_context(true),
            decoded_trace(ExportTraceServiceRequest::default()),
        )
        .await
        .expect_err("Gate must fail closed while Scribe recovery is incomplete");
    assert!(matches!(error, IngestError::IngressClosed));
}

/// Test double standing in for the server-tier SQL dispatch owner.
///
/// It records that Gate reached the seam and returns either a synthetic
/// stream that emits one successful terminal, or a stable refusal, so the
/// Gate-side accounting can be asserted without an Oracle.
struct TestQueryDispatch {
    /// Number of times Gate handed a request across the seam.
    calls: Arc<AtomicUsize>,
    /// Refusal returned instead of a stream, when set.
    refusal: Option<BifrostError>,
}

#[async_trait]
impl crate::oracle::OracleQueryDispatch for TestQueryDispatch {
    /// Records one dispatch and returns the configured stream or refusal.
    ///
    /// # Errors
    ///
    /// Returns the configured [`BifrostError`] when this double was built
    /// to refuse.
    async fn dispatch_sql(
        &self,
        _context: crate::oracle::AuthorizedQueryContext,
        _request: wyrd_spec::vala::api::BifrostQueryRequest,
    ) -> Result<crate::oracle::OracleQueryStream, BifrostError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if let Some(error) = &self.refusal {
            return Err(error.clone());
        }
        let frames = futures_util::stream::iter([Ok(QueryStreamFrame::Terminal(
            wyrd_spec::vala::api::QueryTerminalFrame {
                outcome: wyrd_spec::vala::api::QueryTerminalOutcome::Success,
                query_class: wyrd_spec::vala::api::QueryClass::Interactive,
                row_count: 0,
                warnings: Vec::new(),
                source_completion: Vec::new(),
                error: None,
                arrow_ipc_eos: vec![0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0],
                profile: None,
            },
        ))]);
        Ok(crate::oracle::OracleQueryStream::test_new(
            "seam".to_owned(),
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ))
    }
}

/// Builds one authorized query context without a server or Postgres.
fn query_context() -> crate::oracle::AuthorizedQueryContext {
    let auth = auth_context(true);
    crate::oracle::AuthorizedQueryContext {
        principal: auth.principal,
        data_tenant_id: auth.tenant,
        request_id: auth.request_id,
        trace_id: None,
        auth_method: wyrd_spec::vala::api::AuthMethod::Jwt,
        permission: wyrd_runtime::Permission::bifrost_query_read(),
        delegation_chain: auth.delegation_chain,
        served_subject: None,
        executed_by: None,
        population: None,
    }
}

/// Builds one minimal well-formed public SQL request.
fn query_request() -> wyrd_spec::vala::api::BifrostQueryRequest {
    wyrd_spec::vala::api::BifrostQueryRequest {
        sql: "SELECT 1".to_owned(),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// Builds a query-only Gate: no Scribe, optionally one dispatch seam.
fn query_gate(dispatch: Option<Arc<TestQueryDispatch>>) -> Gate<RecordingAudit> {
    let gate = Gate::without_scribe(test_interceptor(), IngestLimits::default());
    match dispatch {
        Some(dispatch) => gate.with_query_dispatch(dispatch),
        None => gate,
    }
}

/// Gate owns the whole query request lifecycle around the dispatch seam.
///
/// # Panics
///
/// Panics when a refusal reaches stream accounting, when a dispatched
/// stream does not carry the Gate lifecycle, or when either path fails to
/// settle exactly one terminal request outcome.
#[test]
fn query_dispatch_seam_owns_the_request_lifecycle() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let calls = Arc::new(AtomicUsize::new(0));

    let unconfigured = query_gate(None);
    let error = metrics::with_local_recorder(&recorder, || {
        wyrd_runtime::runtime().block_on(unconfigured.query_sql(query_context(), query_request()))
    })
    .expect_err("a Gate with no dispatch seam must refuse");
    assert!(matches!(error, BifrostError::OracleRoleUnavailable));
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_gate_requests_total{operation=\"query\",outcome=\"rejected\"}"),
        Some(&1)
    );
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_gate_rejections_total{operation=\"query\",reason=\"role_unavailable\"}"),
        Some(&1)
    );
    assert_eq!(
        snapshot
            .gauges
            .get("bifrost_gate_active_streams{operation=\"query\"}"),
        None,
        "a refusal before dispatch must not touch stream accounting"
    );

    let dispatched = query_gate(Some(Arc::new(TestQueryDispatch {
        calls: Arc::clone(&calls),
        refusal: None,
    })));
    metrics::with_local_recorder(&recorder, || {
        wyrd_runtime::runtime().block_on(async {
            let stream = dispatched
                .query_sql(query_context(), query_request())
                .await
                .expect("the seam returns an admitted stream");
            let mut frames = stream.frames;
            while frames.next().await.is_some() {}
        });
    });
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_gate_requests_total{operation=\"query\",outcome=\"success\"}"),
        Some(&1)
    );
    assert_eq!(
        snapshot
            .counters
            .get("bifrost_gate_query_streams_total{outcome=\"success\"}"),
        Some(&1),
        "the dispatched stream must carry the Gate stream lifecycle"
    );
}

/// A closed Gate refuses queries even with no Scribe present.
#[tokio::test]
async fn closed_gate_refuses_queries_without_a_scribe() {
    let calls = Arc::new(AtomicUsize::new(0));
    let gate = query_gate(Some(Arc::new(TestQueryDispatch {
        calls: Arc::clone(&calls),
        refusal: None,
    })));
    gate.close();

    assert!(matches!(
        gate.ensure_query_open(),
        Err(BifrostError::OracleRoleUnavailable)
    ));
    let error = gate
        .query_sql(query_context(), query_request())
        .await
        .expect_err("a closed Gate must refuse queries");
    assert!(matches!(error, BifrostError::OracleRoleUnavailable));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "a closed Gate must refuse before reaching the dispatch seam"
    );
}

/// A closed Gate refuses OTLP decode before reserving Scribe memory.
#[test]
fn closed_gate_refuses_otlp_decode_before_reserving() {
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(NotReadyScribe),
        test_interceptor(),
        IngestLimits::default(),
    );
    gate.close();

    let error = gate
        .reserve_otlp_decode(1024)
        .expect_err("a closed Gate must refuse decode reservation");
    assert!(matches!(error, IngestError::IngressClosed));
}

/// Every write refusal records exactly the label the one taxonomy projects.
///
/// # Panics
///
/// Panics when a variant records a different label than
/// [`IngestError::rejection_reason`] projects, or when an internal failure
/// is attributed to the caller.
#[test]
fn insert_batch_uses_the_one_rejection_taxonomy() {
    let cases = [
        IngestError::Unauthenticated("no bearer".to_owned()),
        IngestError::PrincipalUnresolved,
        IngestError::RbacDenied {
            detail: "bifrost:record:write denied".to_owned(),
        },
        IngestError::ReservedBuiltinWriteDenied {
            table: "bifrost.audit.events".to_owned(),
        },
        IngestError::RequestValidation("bad batch id".to_owned()),
        IngestError::Decode("truncated frame".to_owned()),
        IngestError::PayloadTooLarge { bytes: 2, limit: 1 },
        IngestError::TableNotFound {
            table: "bifrost.traces.absent".to_owned(),
        },
        IngestError::IngressClosed,
        IngestError::WalDiskFull,
    ];
    for error in cases {
        let recorder = wyrd_bench::BenchmarkRecorder::default();
        metrics::with_local_recorder(&recorder, || super::record_write_rejection(&error));
        let reason = error
            .rejection_reason()
            .expect("every case is a caller-attributed rejection");
        assert_eq!(
            recorder.snapshot().counters.get(&format!(
                "bifrost_gate_rejections_total{{operation=\"write\",reason=\"{reason}\"}}"
            )),
            Some(&1),
            "{error} must record exactly its projected reason"
        );
    }

    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let internal = IngestError::Internal("wyrd defect".to_owned());
    metrics::with_local_recorder(&recorder, || super::record_write_rejection(&internal));
    assert!(
        recorder.snapshot().counters.is_empty(),
        "a server defect must not be attributed to the caller"
    );
}

/// One refusal advances only its own reason label.
///
/// # Panics
///
/// Panics when the projected series does not advance by exactly one or an
/// unrelated reason moves.
#[test]
fn gate_rejection_increments_only_the_projected_reason() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    let error = IngestError::TableNotFound {
        table: "bifrost.bifrost/absent".to_owned(),
    };
    let reason = error
        .rejection_reason()
        .expect("a table-not-found refusal is a caller-attributed rejection");
    metrics::with_local_recorder(&recorder, || {
        super::initialize_gate_metrics();
        super::record_write_rejection(&error);
    });

    let snapshot = recorder.snapshot();
    assert_eq!(
        snapshot.counters.get(&format!(
            "bifrost_gate_rejections_total{{operation=\"write\",reason=\"{reason}\"}}"
        )),
        Some(&1),
        "the projected reason must advance by exactly one"
    );
    for other in crate::gate::error::GATE_REJECTION_REASONS {
        if other == reason {
            continue;
        }
        assert_eq!(
            snapshot.counters.get(&format!(
                "bifrost_gate_rejections_total{{operation=\"write\",reason=\"{other}\"}}"
            )),
            Some(&0),
            "an unrelated reason must not move"
        );
    }
}

/// Boot publishes the whole closed rejection table at zero.
///
/// # Panics
///
/// Panics when any `operation` x `reason` pair is absent from the
/// initialized registry, which would make an absent series and a zero
/// series indistinguishable to a scrape.
#[test]
fn initialize_gate_metrics_zero_registers_the_closed_rejection_table() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, super::initialize_gate_metrics);

    let snapshot = recorder.snapshot();
    for operation in ["write", "query"] {
        for reason in crate::gate::error::GATE_REJECTION_REASONS {
            assert_eq!(
                snapshot.counters.get(&format!(
                    "bifrost_gate_rejections_total{{operation=\"{operation}\",reason=\"{reason}\"}}"
                )),
                Some(&0),
                "missing seeded rejection series for {operation}/{reason}"
            );
        }
    }
}

/// Build an authenticated context for `kind` holding `permissions`.
///
/// The verification-result matrix tests vary kind and authority
/// independently, so the principal shape is a parameter rather than one of
/// the fixed contexts above.
fn kind_context(kind: PrincipalKind, permissions: PermissionSet) -> AuthContext {
    let tenant = DataTenantId::new_v7();
    AuthContext {
        principal: Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            kind,
            tenant,
            permissions,
        ),
        tenant,
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        deployment_environment: None,
    }
}

/// A family-restricted Service account authenticated without a selected
/// root has no signed Card access, so any frame naming a Card is refused
/// as needing workload context rather than attributed or scope-denied,
/// while a frame naming no Card passes attribution unattributed.
///
/// # Panics
/// Panics when the static family name is invalid, a Card-naming frame is
/// attributed or refused with another error than `WorkloadContextRequired`,
/// or a frame naming no Card fails or comes back attributed.
#[tokio::test]
async fn rootless_family_account_needs_a_root_to_attribute_cards() {
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(TestScribe),
        test_interceptor(),
        IngestLimits::default(),
    );
    let mut auth = kind_context(
        PrincipalKind::Service,
        PermissionSet::from_iter([Permission::bifrost_record_write()]),
    );
    auth.principal = auth.principal.with_card_access(
        wyrd_spec::auth::CardAccess::RootRequired {
            restriction: wyrd_spec::auth::FamilyRestriction::Family(
                wyrd_spec::auth::WorkloadFamily {
                    kind: wyrd_spec::auth::WorkloadKind::Service,
                    name: wyrd_spec::ids::CardName::new("checkout").expect("static name"),
                },
            ),
        },
        None,
    );

    let error = gate
        .attributed_cards(&auth, crate::tables::signal::correlation_fixture::scope)
        .await
        .expect_err("a rootless family account cannot attribute a Card");
    assert!(matches!(error, IngestError::WorkloadContextRequired));
    assert!(
        gate.attributed_cards(&auth, Vec::new)
            .await
            .expect("a frame naming no Card needs no root")
            .is_none()
    );
}

/// Every public write to the server-owned verification tables, to
/// `bifrost.metrics.series` and to `bifrost.github.pull_request_reviews` is
/// refused as reserved, for every principal kind — a SYSTEM principal and
/// a wildcard administrator included — before Scribe, with exactly one
/// denied decision, because only the server writes them: its internal
/// writer the verification tables, Scribe the series rows it derives from
/// admitted points, and the GitHub owner the review history.
///
/// # Panics
/// Panics when a write is admitted, refused with another error, reaches
/// Scribe, or records anything other than one denied decision.
#[tokio::test]
async fn public_result_table_writes_are_refused_for_every_principal() {
    let wildcard = || PermissionSet::from_iter([Permission::wildcard()]);
    let principals = [
        ("user", auth_context(true)),
        (
            "wildcard admin",
            kind_context(PrincipalKind::TenantAdmin, wildcard()),
        ),
        (
            "card-free service",
            kind_context(
                PrincipalKind::Service,
                PermissionSet::from_iter([Permission::bifrost_record_write()]),
            ),
        ),
        ("card-bound service", scoped_auth_context()),
        ("system", kind_context(PrincipalKind::System, wildcard())),
    ];
    for table in [
        "bifrost.verification.executions",
        "bifrost.verification.execution_history",
        "bifrost.verification.results",
        "bifrost.verification.execution_inputs",
        "bifrost.verification.execution_outputs",
        "bifrost.verification.execution_events",
        "bifrost.verification.evidence",
        "bifrost.verification.approvals",
        "bifrost.verification.deliveries",
        "bifrost.metrics.series",
        "bifrost.github.pull_request_reviews",
    ] {
        for (label, auth) in &principals {
            let scribe_calls = Arc::new(AtomicUsize::new(0));
            let audit = RecordingAudit::new();
            let gate = Gate::<RecordingAudit>::with_test_scribe(
                Arc::new(AnyTableScribe(Arc::clone(&scribe_calls))),
                test_interceptor(),
                IngestLimits::default(),
            )
            .with_audit(Arc::clone(&audit));
            let frame = wyrd_tonic::wyrd::v1::InsertBatchRequest {
                table: table.to_owned(),
                wyrd_batch_id: uuid::Uuid::now_v7().as_bytes().to_vec().into(),
                arrow_ipc: Vec::new().into(),
                producer_trace_contexts: Vec::new(),
                table_version: 1,
            };

            let result = gate
                .dispatch_native_frame(&IngestLimits::default(), auth, frame)
                .await;

            assert!(
                matches!(
                    &result,
                    Err(IngestError::ReservedBuiltinWriteDenied { table: denied })
                        if denied == table
                ),
                "{label} on {table}: {result:?}"
            );
            assert_eq!(
                scribe_calls.load(Ordering::Relaxed),
                0,
                "{label} on {table}"
            );
            assert_eq!(
                audit.decisions(),
                vec![(table.to_owned(), AuditOutcome::Denied)],
                "{label} on {table} records exactly one denied decision"
            );
        }
    }
}

/// A native frame whose table version is zero or negative is refused as a
/// request validation error before authorization or Scribe sees it.
///
/// # Panics
///
/// Panics when a non-positive version is admitted, refused with any other
/// error, audited, or reaches Scribe.
#[tokio::test]
async fn non_positive_table_version_is_refused_before_authorization() {
    for table_version in [0, -1, i64::MIN] {
        let scribe_calls = Arc::new(AtomicUsize::new(0));
        let audit = RecordingAudit::new();
        let gate = Gate::<RecordingAudit>::with_test_scribe(
            Arc::new(AnyTableScribe(Arc::clone(&scribe_calls))),
            test_interceptor(),
            IngestLimits::default(),
        )
        .with_audit(Arc::clone(&audit));
        let frame = wyrd_tonic::wyrd::v1::InsertBatchRequest {
            table: "bifrost.datasets.events".to_owned(),
            wyrd_batch_id: uuid::Uuid::now_v7().as_bytes().to_vec().into(),
            arrow_ipc: Vec::new().into(),
            producer_trace_contexts: Vec::new(),
            table_version,
        };

        let result = gate
            .dispatch_native_frame(&IngestLimits::default(), &scoped_auth_context(), frame)
            .await;

        assert!(
            matches!(&result, Err(IngestError::RequestValidation(message))
                if message.contains("table_version")),
            "{table_version}: {result:?}"
        );
        assert_eq!(scribe_calls.load(Ordering::Relaxed), 0);
        assert!(audit.decisions().is_empty());
    }
}

/// Scribe double that admits a frame for any table and counts admissions.
///
/// The result-table matrix drives native frames at several tables, which
/// the traces-only [`CountingScribe`] would reject by assertion.
struct AnyTableScribe(Arc<AtomicUsize>);

#[async_trait]
impl Scribe for AnyTableScribe {
    fn is_ready(&self) -> bool {
        true
    }

    /// Give the Gate a registered identity for any test destination.
    ///
    /// # Errors
    /// This test implementation never returns an error.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, ScribeError> {
        Ok(TableUid::from_bytes([7; 16]))
    }

    /// Counts one admitted frame without inspecting its payload.
    ///
    /// # Errors
    ///
    /// This test implementation never returns an error.
    async fn ingest_frame(
        &self,
        _frame: ScribeIngressFrame,
    ) -> Result<FrameAdmission, ScribeError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(FrameAdmission {
            batch_id: uuid::Uuid::now_v7(),
            rows_accepted: 0,
            receipt_micros: 0,
            first_commit: true,
        })
    }
}

/// Native batch identity acceptance is unchanged in both directions.
///
/// # Panics
///
/// Panics when a 16-byte non-UUIDv7 identity is admitted, a short identity
/// is admitted, or a valid `UUIDv7` is refused.
#[test]
fn batch_identity_acceptance_is_unchanged() {
    let limits = IngestLimits::default();
    let frame = |batch_id: Vec<u8>| wyrd_tonic::wyrd::v1::InsertBatchRequest {
        table: "bifrost.traces.spans".to_owned(),
        wyrd_batch_id: batch_id.into(),
        arrow_ipc: Vec::new().into(),
        producer_trace_contexts: Vec::new(),
        table_version: 1,
    };

    let uuid_v4 = uuid::Uuid::new_v4();
    assert!(matches!(
        super::validate_batch(&frame(uuid_v4.as_bytes().to_vec()), &limits),
        Err(IngestError::RequestValidation(_)),
    ));
    assert!(matches!(
        super::validate_batch(&frame(vec![0_u8; 15]), &limits),
        Err(IngestError::RequestValidation(_))
    ));
    assert!(
        super::validate_batch(&frame(uuid::Uuid::now_v7().as_bytes().to_vec()), &limits).is_ok()
    );
}

/// Scribe double whose admission, the write's durable append, takes
/// 30 ms.
struct SlowScribe;

#[async_trait]
impl Scribe for SlowScribe {
    /// Always ready, so the Gate admits the write and its slow append
    /// is the only delay.
    fn is_ready(&self) -> bool {
        true
    }

    /// Give the Gate a registered identity for any test destination.
    ///
    /// # Errors
    /// This test implementation never returns an error.
    async fn resolve_write_table(
        &self,
        _tenant: DataTenantId,
        _table: &TableRef,
    ) -> Result<TableUid, ScribeError> {
        Ok(TableUid::from_bytes([7; 16]))
    }

    /// Admits the frame after 30 ms.
    ///
    /// # Errors
    /// This test implementation never returns an error.
    async fn ingest_frame(
        &self,
        _frame: ScribeIngressFrame,
    ) -> Result<FrameAdmission, ScribeError> {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        Ok(FrameAdmission {
            batch_id: uuid::Uuid::now_v7(),
            rows_accepted: 0,
            receipt_micros: 0,
            first_commit: true,
        })
    }
}

/// A native write's `bifrost.gate.write` observation runs until Scribe
/// admitted it durably, so a 30 ms append is inside it; a write refused
/// before Scribe is its own `failed` observation; the request counter
/// counts both and no duration histogram counts either again.
///
/// # Panics
/// Panics when an outcome, count, or elapsed bound is wrong.
#[tokio::test]
async fn histogram_write_boundary_includes_durable_append() {
    use wyrd_benchmark as timing;

    timing::install().expect("the benchmark recorder installs");
    let before = timing::snapshot();
    let gate = Gate::<RecordingAudit>::with_test_scribe(
        Arc::new(SlowScribe),
        test_interceptor(),
        IngestLimits::default(),
    )
    .with_audit(RecordingAudit::new());
    let caller = context_with(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        [Permission::bifrost_record_write()],
    );
    let request = |table_version| {
        let mut request =
            wyrd_tonic::tonic::Request::new(wyrd_tonic::wyrd::v1::InsertBatchRequest {
                table_version,
                ..native_frame("bifrost.datasets.events")
            });
        request.extensions_mut().insert(super::auth::ResolvedCaller(
            wyrd_auth_verify::VerifiedToken {
                principal: caller.principal.clone(),
                delegation_chain: Vec::new(),
                permission_ceiling: None,
                exp: chrono::Utc::now() + chrono::Duration::hours(1),
                iat: chrono::Utc::now(),
            },
        ));
        request
    };
    gate.write_batch(request(1))
        .await
        .expect("the write is admitted");
    assert!(gate.write_batch(request(0)).await.is_err());
    let interval = timing::snapshot().since(&before).expect("one process");
    let series = |outcome: &str| {
        interval
            .series
            .iter()
            .find(|series| series.boundary == "bifrost.gate.write" && series.outcome == outcome)
            .unwrap_or_else(|| panic!("no {outcome} series: {:?}", interval.series))
    };
    assert_eq!(series("success").count, 1);
    let lowest = series("success")
        .elapsed
        .quantile(0.0)
        .expect("one observation")
        .lowest;
    assert!(
        lowest >= 29_000_000,
        "through the durable append: {lowest} ns"
    );
    assert_eq!(series("failed").count, 1);
    assert!(
        interval
            .histogram(
                "bifrost_gate_request_duration_seconds",
                &[("operation", "write")]
            )
            .is_err(),
        "the duration histogram would count each timed write twice"
    );
    assert_eq!(
        interval.counter("bifrost_gate_requests_total", &[("operation", "write")]),
        Some(2),
        "the request counter still counts both writes"
    );
}

/// Query request lifecycles emit one exact terminal and drain active work.
#[test]
fn query_request_lifecycle_reconciles_exact_terminal_outcomes() {
    let recorder = wyrd_bench::BenchmarkRecorder::default();
    metrics::with_local_recorder(&recorder, || {
        for outcome in ["success", "rejected", "failed"] {
            let lifecycle = super::GateRequestLifecycle::begin("query");
            while lifecycle.started.elapsed().as_micros() == 0 {
                std::hint::spin_loop();
            }
            lifecycle.complete(outcome);
        }
        let cancelled = super::GateRequestLifecycle::begin("query");
        while cancelled.started.elapsed().as_micros() == 0 {
            std::hint::spin_loop();
        }
        drop(cancelled);
    });
    let snapshot = recorder.snapshot();
    for outcome in ["success", "rejected", "failed", "cancelled"] {
        assert_eq!(
            snapshot.counters.get(&format!(
                "bifrost_gate_requests_total{{operation=\"query\",outcome=\"{outcome}\"}}"
            )),
            Some(&1)
        );
        assert_eq!(
            snapshot
                .histograms
                .get(&format!(
                    "bifrost_gate_request_duration_seconds{{operation=\"query\",outcome=\"{outcome}\"}}"
                ))
                .map(|histogram| histogram.count),
            Some(1)
        );
    }
    assert_eq!(
        snapshot
            .gauges
            .get("bifrost_gate_active_requests{operation=\"query\"}"),
        Some(&0.0)
    );
}

/// Covers the derived OTLP retry identity and the boundaries it must not cross.
mod otlp_batch_id_tests {
    use std::sync::Arc;

    use arrow::array::{Int32Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::DataTenantId;
    use wyrd_spec::vala::RUN_ID;

    use super::super::{TableRef, otlp_batch_id};
    use crate::namespaces::BifrostNamespace;

    /// Builds one canonical-shaped batch carrying `values` under `run`.
    ///
    /// The batch pairs an ordinary user column with the `run_id` correlation
    /// column the OTLP projection emits, because those two travel different
    /// paths into the identity: user content through the logical Arrow digest,
    /// correlation through the attribution digest that the logical one omits.
    ///
    /// # Panics
    ///
    /// Panics when the fixture arrays do not match the schema it declares,
    /// which is a defect in this fixture rather than in the code under test.
    fn batch(values: &[i32], run: Option<&str>) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("v", DataType::Int32, false),
            Field::new(RUN_ID, DataType::Utf8, true),
        ]));
        let runs = StringArray::from(vec![run; values.len()]);
        RecordBatch::try_new(
            schema,
            vec![Arc::new(Int32Array::from(values.to_vec())), Arc::new(runs)],
        )
        .expect("the fixture batch matches its schema")
    }

    /// The derived OTLP identity is stable per tenant, table, payload, and
    /// authenticated attribution.
    ///
    /// Retry suppression depends on a repeated export converging on one
    /// `wyrd_batch_id`, and on any other tenant, table, row order, payload,
    /// verified publisher subject or current actor, accepted workload root or
    /// environment, or accepted correlation
    /// attribution diverging so identity never correlates across those
    /// boundaries and two authorized publishers never collapse onto one fence. The value must also remain a
    /// `UUIDv7`, which is the contract the native ingest path validates.
    ///
    /// # Panics
    ///
    /// Panics when a repeat diverges, when a distinct input converges, or when
    /// the derived value is not a `UUIDv7`.
    #[test]
    fn derived_identity_is_stable_per_tenant_table_and_payload() {
        let tenant = DataTenantId::new_v7();
        let other_tenant = DataTenantId::new_v7();
        let subject = PrincipalId::new(uuid::Uuid::now_v7());
        let principal = Attribution::direct(subject);
        let other_principal = Attribution::direct(PrincipalId::new(uuid::Uuid::now_v7()));
        let actor = Attribution::new(subject, PrincipalId::new(uuid::Uuid::now_v7()));
        let other_actor = Attribution::new(subject, PrincipalId::new(uuid::Uuid::now_v7()));
        let spans = TableRef::new(BifrostNamespace::Traces, "spans");
        let records = TableRef::new(BifrostNamespace::Logs, "records");
        let in_context = |context, tenant, principal, table: &TableRef, values: &[i32], run| {
            let (logical_digest, _) = super::super::logical_data_identity(&batch(values, run))
                .expect("the fixture batch has a logical identity");
            otlp_batch_id(tenant, principal, context, table, &logical_digest)
        };
        let id = |tenant, principal, table: &TableRef, values: &[i32], run| {
            in_context([None, None], tenant, principal, table, values, run)
        };
        let root = uuid::Uuid::now_v7().to_string();

        let baseline = id(tenant, principal, &spans, &[1, 2, 3], Some("run-a"));
        assert_eq!(
            baseline,
            id(tenant, principal, &spans, &[1, 2, 3], Some("run-a")),
            "a replayed logical batch keeps one identity"
        );
        let delegated = id(tenant, actor, &spans, &[1, 2, 3], Some("run-a"));
        assert_eq!(
            delegated,
            id(tenant, actor, &spans, &[1, 2, 3], Some("run-a")),
            "a replayed delegated batch keeps one identity"
        );
        assert_eq!(
            baseline.get_version(),
            Some(uuid::Version::Custom),
            "the derived identity is marked UUIDv8, content-derived"
        );
        assert!(crate::scribe::preprocess::is_content_derived(baseline));
        assert!(!crate::scribe::preprocess::is_content_derived(
            uuid::Uuid::now_v7()
        ));
        for divergent in [
            id(other_tenant, principal, &spans, &[1, 2, 3], Some("run-a")),
            id(tenant, other_principal, &spans, &[1, 2, 3], Some("run-a")),
            delegated,
            id(tenant, principal, &records, &[1, 2, 3], Some("run-a")),
            id(tenant, principal, &spans, &[3, 2, 1], Some("run-a")),
            id(tenant, principal, &spans, &[1, 2, 4], Some("run-a")),
            id(tenant, principal, &spans, &[1, 2, 3], Some("run-b")),
            id(tenant, principal, &spans, &[1, 2, 3], None),
            in_context(
                [Some(&root), None],
                tenant,
                principal,
                &spans,
                &[1, 2, 3],
                Some("run-a"),
            ),
            in_context(
                [None, Some("prod")],
                tenant,
                principal,
                &spans,
                &[1, 2, 3],
                Some("run-a"),
            ),
            in_context(
                [Some("prod"), None],
                tenant,
                principal,
                &spans,
                &[1, 2, 3],
                Some("run-a"),
            ),
        ] {
            assert_ne!(
                baseline, divergent,
                "a different tenant, publisher, workload root, environment, table, row \
             order, payload, or accepted correlation attribution is a different batch"
            );
        }
        assert_ne!(
            delegated,
            id(tenant, other_actor, &spans, &[1, 2, 3], Some("run-a")),
            "two current actors for one subject are different publishers"
        );
    }
}
