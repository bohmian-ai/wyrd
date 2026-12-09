//! Bifrost Gate — the server-independent auth, transport-limit, and routing boundary.

/// Registry resolution of the Cards an unbound writer may attribute
/// evidence to, shared by ingest and OTLP admission.
pub mod attribution;
pub mod auth;
pub mod error;
pub mod limits;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::scribe::wal::ContentHasher;
use arrow::record_batch::RecordBatch;
use tracing::Instrument;
use uuid::Uuid;
use wyrd_auth_verify::VerifiedToken;
use wyrd_runtime::PermissionCheck;
use wyrd_runtime::audit::AuditStage;
use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
use wyrd_tonic::otlp::metrics_service::ExportMetricsServiceRequest;
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
use wyrd_tonic::tonic::metadata::MetadataMap;
use wyrd_tonic::tonic::{Request, Response, Status};
use wyrd_tonic::wyrd::v1::bifrost_ingest_service_server::{
    BifrostIngestService, BifrostIngestServiceServer,
};
use wyrd_tonic::wyrd::v1::{InsertBatchRequest, InsertBatchResponse, ProducerTraceContext};

use crate::catalog::TableRef;
use crate::contracts::{
    CanonicalIngress, DecodedOtlp, IngressPayload, OracleQueryDispatch, OtlpDecodeOwner, Scribe,
    ScribeIngressFrame,
};
pub use crate::gate::auth::{AuthContext, IngestAuthInterceptor, WYRD_REQUEST_ID_METADATA};
pub use crate::gate::error::IngestError;
pub use crate::gate::limits::{IngestLimits, OtlpWireLimits};

use crate::namespaces::BifrostNamespace;
use crate::oracle::{AuthorizedQueryContext, OracleQueryStream, QueryStreamLifecycle};
pub use crate::otlp_contract::{IngestOutcome, LogsOutcome, MetricsOutcome};
use crate::scribe::preprocess::logical_data_identity;
use crate::tables::logs::LogInput;
use crate::tables::traces::TraceInput;
use crate::tables::{
    ApprovalsTable, CallsTable, DomainTable, EvidenceTable, ExecutionEventsTable,
    ExecutionInputsTable, ExecutionOutputsTable, ObjectsTable, PullRequestReviewsTable,
    ResultsTable, RumEventsTable, SeriesTable, TableError,
};
use wyrd_runtime::principal::CardAttribution;
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::{AuditDetail, AuditEvent, AuditOutcome, BifrostQueryRequest};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::{SpanId, TableVersion, TraceId};

/// One OTLP export authorized, attributed, and projected, owning its batch.
///
/// Returned by [`Gate::prepare_trace_input`] or [`Gate::prepare_log_input`]
/// and consumed by [`Gate::dispatch_prepared`]; `O` is the signal's
/// partial-success outcome.
#[derive(Debug)]
pub struct PreparedExport<O> {
    /// The table the batch lands in.
    table: TableRef,
    /// The accepted records' canonical batch.
    batch: RecordBatch,
    /// The partial-success outcome.
    outcome: O,
    /// The Cards the export is attributed to.
    attributed: Option<Vec<wyrd_spec::ids::CardUid>>,
}

/// Maps a canonical OTLP projection failure to its ingest refusal.
///
/// Output past the expanded-data limit is the caller's oversized request and
/// becomes [`IngestError::PayloadTooLarge`]; any other projection failure is a
/// defect in the projector and stays internal.
fn projection_error(signal: &str, error: &TableError) -> IngestError {
    match *error {
        TableError::OutputTooLarge { bytes, limit } => IngestError::PayloadTooLarge {
            bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
            limit: u64::try_from(limit).unwrap_or(u64::MAX),
        },
        TableError::Internal(_) => {
            IngestError::Internal(format!("{signal} projection failed: {error}"))
        }
    }
}
/// Record the bounded-cardinality Gate request families used by D24, and
/// a write's server time through [`wyrd_benchmark::record_timing`] at
/// boundary `bifrost.gate.write` under the current span's benchmark
/// classification, in place of its duration histogram, so a benchmark
/// counts it once; no benchmark reads a query's Gate time, so it records
/// none.
fn record_gate_request(operation: &'static str, outcome: &'static str, elapsed: Duration) {
    metrics::counter!("bifrost_gate_requests_total", "operation" => operation, "outcome" => outcome)
        .increment(1);
    if operation == "write" && wyrd_benchmark::enabled() {
        wyrd_benchmark::record_timing(
            &tracing::Span::current(),
            "bifrost.gate.write",
            outcome,
            elapsed,
            None,
        );
        return;
    }
    metrics::histogram!(
        "bifrost_gate_request_duration_seconds",
        "operation" => operation,
        "outcome" => outcome
    )
    .record(elapsed.as_secs_f64());
}

/// Record one typed Gate rejection without exposing request identity.
fn record_gate_rejection(operation: &'static str, reason: &'static str) {
    metrics::counter!("bifrost_gate_rejections_total", "operation" => operation, "reason" => reason)
        .increment(1);
}

/// Records one refused native write against the one Gate rejection taxonomy.
///
/// The projection lives on [`IngestError::rejection_reason`], so no call site
/// restates it. A refusal the projection declines to classify is a Wyrd
/// internal failure and is deliberately left out of the rejection family: a
/// server defect must not inflate the caller-attributed rejection rate.
fn record_write_rejection(error: &IngestError) {
    if let Some(reason) = error.rejection_reason() {
        record_gate_rejection("write", reason);
    }
}

/// Derives the deterministic OTLP batch identity used for retry suppression.
///
/// OTLP is at-least-once and carries no request idempotency key, so a retried
/// export must be recognized by what it accepted rather than by transport
/// metadata. The identity is the XXH3-128 of a domain separator, the
/// authenticated tenant, the verified publisher's subject and current actor
/// (the pair Scribe stamps on the rows), the logical table FQN,
/// the accepted `context` — workload root and deployment environment — that
/// the shared dimensions are stamped from, and the canonical batch's logical
/// Arrow digest from [`logical_data_identity`], which binds the batch's accepted
/// correlation columns. The logical digest omits the per-request managed
/// columns (request id, ingest time) that change across a legitimate retry,
/// so a genuine replay still converges;
/// binding the publisher pair and the correlation columns keeps two authorized
/// publishers in one tenant, including two actors for one subject, from
/// collapsing an identical user payload onto one fence and losing the second
/// publisher's attribution. Scoping by tenant and
/// table keeps identity from correlating across either boundary.
///
/// The XXH3-128 digest is stamped with the RFC 9562 variant and UUID version
/// 8, the version for custom layouts: the id has no timestamp, and version 8
/// marks it as content-derived. Native ingest accepts only version 7 client
/// ids, so a version 8 id can only come from here, and Scribe recognises its
/// retries by id alone ([`crate::scribe::preprocess::is_content_derived`]).
/// Scribe's WAL and Postgres commit fence then own the duplicate decision: a
/// repeat returns `AlreadyCommitted`.
#[must_use]
fn otlp_batch_id(
    tenant: DataTenantId,
    publisher: Attribution,
    context: [Option<&str>; 2],
    table: &TableRef,
    logical_digest: &crate::scribe::wal::ContentDigest,
) -> Uuid {
    let mut digest = ContentHasher::new();
    digest.update(b"wyrd.otlp.batch-id.v1");
    digest.update(tenant.as_uuid().as_bytes());
    digest.update(publisher.sub_principal_id.as_uuid().as_bytes());
    digest.update(publisher.act_principal_id.as_uuid().as_bytes());
    // The accepted context stamps the workload and the shared dimensions, so
    // a replay under another root or environment is another batch. Each part
    // is length-prefixed so adjacent values cannot run together.
    for context in context {
        let context = context.unwrap_or_default();
        digest.update((context.len() as u64).to_be_bytes());
        digest.update(context.as_bytes());
    }
    digest.update(table.fqn().as_bytes());
    digest.update(logical_digest);
    let mut bytes = digest.finish();
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Owns exactly one terminal Gate request metric across return or cancellation.
struct GateRequestLifecycle {
    /// Closed D24 operation label for this request.
    operation: &'static str,
    /// Monotonic request start used by the duration owner.
    started: std::time::Instant,
    /// Whether a normal return already emitted the terminal metric.
    completed: bool,
    /// Active-request gauge drained on every terminal path.
    active: metrics::Gauge,
}

impl GateRequestLifecycle {
    /// Begin one request lifecycle at the transport entry point.
    fn begin(operation: &'static str) -> Self {
        let active = metrics::gauge!("bifrost_gate_active_requests", "operation" => operation);
        active.increment(1.0);
        Self {
            operation,
            started: std::time::Instant::now(),
            completed: false,
            active,
        }
    }

    /// Emit the normal terminal outcome and disarm cancellation-on-drop.
    fn complete(mut self, outcome: &'static str) {
        record_gate_request(self.operation, outcome, self.started.elapsed());
        self.completed = true;
    }
}

impl Drop for GateRequestLifecycle {
    /// Emit cancellation when the transport drops the in-flight service future.
    fn drop(&mut self) {
        if !self.completed {
            record_gate_request(self.operation, "cancelled", self.started.elapsed());
        }
        self.active.decrement(1.0);
    }
}

/// Describe and initialize the closed Gate metric families at process boot.
///
/// Every series this owner can ever emit is published at zero here. A
/// Prometheus counter appears in a render only after a handle exists for its
/// exact label set, so a terminal or refusal that never occurred in a scrape
/// window would otherwise leave a hole rather than a zero. Qualification reads
/// each family as a closed cross product, so an absent series and a zero series
/// must not be distinguishable. The server calls this immediately after the
/// global recorder is live; registering earlier would emit into the no-op
/// recorder and be lost.
pub fn initialize_gate_metrics() {
    metrics::describe_counter!(
        "bifrost_gate_requests_total",
        "Total Bifrost Gate requests by operation and terminal outcome."
    );
    metrics::describe_histogram!(
        "bifrost_gate_request_duration_seconds",
        metrics::Unit::Seconds,
        "Bifrost Gate request duration by operation and terminal outcome."
    );
    metrics::describe_counter!(
        "bifrost_gate_query_streams_total",
        "Total Bifrost Gate query streams by terminal outcome."
    );
    metrics::describe_histogram!(
        "bifrost_gate_query_stream_duration_seconds",
        metrics::Unit::Seconds,
        "Bifrost Gate query-stream duration by terminal outcome."
    );
    metrics::describe_gauge!(
        "bifrost_gate_active_streams",
        "Current authorized and admitted Bifrost Gate query streams."
    );
    metrics::describe_gauge!(
        "bifrost_gate_active_requests",
        "Current Bifrost Gate requests by closed operation."
    );
    metrics::describe_counter!(
        "bifrost_gate_rejections_total",
        "Total rejected Bifrost Gate requests by operation and closed reason."
    );
    for operation in ["write", "query"] {
        metrics::gauge!("bifrost_gate_active_requests", "operation" => operation).set(0.0);
        for outcome in ["success", "rejected", "failed", "cancelled"] {
            metrics::counter!(
                "bifrost_gate_requests_total",
                "operation" => operation,
                "outcome" => outcome
            )
            .increment(0);
        }
        for reason in crate::gate::error::GATE_REJECTION_REASONS {
            metrics::counter!(
                "bifrost_gate_rejections_total",
                "operation" => operation,
                "reason" => reason
            )
            .increment(0);
        }
    }
    for outcome in ["success", "degraded", "rejected", "failed", "cancelled"] {
        metrics::counter!("bifrost_gate_query_streams_total", "outcome" => outcome).increment(0);
    }
    metrics::gauge!("bifrost_gate_active_streams", "operation" => "query").set(0.0);
}

/// Non-blocking sink for the write-authorization decisions Gate reaches.
///
/// Gate evaluates and enforces the RBAC permission itself; the sink only
/// stages the decision and returns. Permissions block, audits do not: a
/// decision that fails to commit is retried by the outbox and never refuses or
/// delays the write.
///
/// [`Gate`] is parameterized over the sink, so the server composes its process
/// [`AuditStage`] and crate-local tests compose their recording double, both
/// statically.
pub trait GateAudit: Send + Sync {
    /// Stages one `bifrost_record:write` decision for `auth` on `resource`.
    fn stage_write_decision(&self, auth: &AuthContext, resource: &str, outcome: AuditOutcome);
}

impl<T: AuditStage> GateAudit for T {
    /// Stages the decision for the caller's tenant.
    ///
    /// The row is attributed to the verified subject/actor pair — the
    /// principal a delegated token acts for and its current actor — and the
    /// credential the principal authenticated with,
    /// when it has one, and, when the token carries a non-empty
    /// delegation chain, names its actors through the same
    /// [`AuditDetail::DelegationAttribution`] projection HTTP and Oracle audit
    /// use. A direct call keeps no detail.
    fn stage_write_decision(&self, auth: &AuthContext, resource: &str, outcome: AuditOutcome) {
        let mut event = AuditEvent::new(
            auth.request_id.clone(),
            None,
            "bifrost.record.write".to_owned(),
            resource.to_owned(),
            None,
            auth.attribution(),
            auth.principal.kind.tag(),
            "bifrost:record:write".to_owned(),
            outcome,
        )
        .with_credential_id(auth.principal.credential_id);
        if !auth.delegation_chain.is_empty() {
            event = event.with_detail(AuditDetail::DelegationAttribution {
                delegation_chain: wyrd_runtime::audit_delegation_chain(&auth.delegation_chain),
            });
        }
        self.stage(auth.tenant, event);
    }
}

/// The server's new-work admission for one tenant's Bifrost ingress: `Ok`
/// admits, `Err` is the public refusal Gate returns unchanged.
///
/// Gate asks it once per new public write, after authorization and before
/// the write reaches Scribe; replay, recovery and server-internal producers
/// never pass through it.
pub type IngressAdmission = Arc<
    dyn Fn(DataTenantId) -> futures_util::future::BoxFuture<'static, Result<(), WyrdError>>
        + Send
        + Sync,
>;

/// The concrete Bifrost write boundary.
///
/// Gate owns authentication, request bounds, and transport response ordering.
/// The Scribe dependency is mandatory at construction.
///
/// `A` is the non-blocking audit sink this Gate stages write decisions on.
/// There is one production sink and one test sink, so the choice is made
/// statically by the composition root rather than through runtime dispatch.
pub struct Gate<A: GateAudit + 'static> {
    /// Optional durable write capability; absent on a query-only replica.
    scribe: Option<Arc<dyn Scribe>>,
    /// Optional SQL dispatch seam reaching an Oracle this Gate does not own.
    query: Option<Arc<dyn OracleQueryDispatch>>,
    /// Tenant registry resolving unbound writers' Card attribution, when
    /// composed; without it an unbound writer's `card_uid` is refused.
    cards: Option<attribution::CardRegistry>,
    /// Non-blocking sink for write-authorization decisions.
    ///
    /// Absent only where no Scribe is attached: a Gate that cannot write also
    /// reaches no write decision. Every ingest path refuses as an internal
    /// composition defect when it is missing.
    audit: Option<Arc<A>>,
    /// Immutable transport and typed-ingress bounds.
    limits: IngestLimits,
    /// Shared bearer-token verification adapter for every public transport.
    auth: IngestAuthInterceptor,
    /// Shared admission closure observed by ingest and query alike.
    closed: Arc<AtomicBool>,
    /// The attached Scribe's ingress lane, which Gate asks to admit each new
    /// public write as Bifrost work before accepting it; absent with no
    /// production Scribe.
    fresh: Option<crate::scribe::execution_lanes::ScribeIngressCpuPool>,
    /// The server's tenant budget admission each new public write passes;
    /// absent, writes are not budgeted.
    admission: Option<IngressAdmission>,
}

impl<A: GateAudit + 'static> Clone for Gate<A> {
    /// Share one Gate across transports without cloning its dependencies.
    ///
    /// Every field is either an `Arc` handle or an immutable bound, so a clone
    /// observes the same Scribe, the same audit sink, and the same admission
    /// flag. It is written by hand because the audit sink is shared through its
    /// `Arc` and is not required to be `Clone` itself.
    fn clone(&self) -> Self {
        Self {
            scribe: self.scribe.clone(),
            query: self.query.clone(),
            cards: self.cards.clone(),
            audit: self.audit.clone(),
            limits: self.limits,
            auth: self.auth.clone(),
            closed: Arc::clone(&self.closed),
            fresh: self.fresh.clone(),
            admission: self.admission.clone(),
        }
    }
}

impl<A: GateAudit + 'static> Gate<A> {
    /// Requests an exact root-backed decode child from Scribe for the adapter.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::IngressClosed`] when lifecycle shutdown already
    /// closed this Gate or Scribe is absent, and a stable ingress refusal when
    /// the ingress envelope is occupied or Scribe resource accounting fails
    /// while reserving the preflighted typed-request capacity. The closure
    /// check runs before any reservation, so a draining replica never holds
    /// Scribe memory for a request it will refuse.
    pub fn reserve_otlp_decode(&self, bytes: usize) -> Result<OtlpDecodeOwner, IngestError> {
        if self.is_closed() {
            return Err(IngestError::IngressClosed);
        }
        self.scribe
            .as_ref()
            .ok_or(IngestError::IngressClosed)?
            .reserve_otlp_decode(bytes)
            .map_err(IngestError::from_scribe)
    }

    /// Returns the immutable OTLP limits shared with the server decode adapter.
    #[must_use]
    pub const fn otlp_wire_limits(&self) -> OtlpWireLimits {
        self.limits.otlp
    }

    /// Returns the ingest wire ceiling, applied exactly as both the ingest gRPC
    /// decoded-message ceiling and the ingest HTTP body ceiling.
    #[must_use]
    pub const fn otlp_decoding_message_size(&self) -> usize {
        self.limits.max_frame_bytes
    }

    /// Construct a Gate with a required Scribe capability.
    #[must_use]
    pub fn with_scribe(
        scribe: Arc<crate::scribe::ScribeImpl>,
        auth: IngestAuthInterceptor,
        limits: IngestLimits,
    ) -> Self {
        initialize_gate_metrics();
        Self {
            fresh: Some(scribe.ingress_cpu_pool()),
            scribe: Some(scribe),
            query: None,
            cards: None,
            audit: None,
            limits,
            auth,
            closed: Arc::new(AtomicBool::new(false)),
            admission: None,
        }
    }

    /// Constructs a Gate around one crate-local ingress test double.
    #[cfg(test)]
    fn with_test_scribe(
        scribe: Arc<dyn Scribe>,
        auth: IngestAuthInterceptor,
        limits: IngestLimits,
    ) -> Self {
        initialize_gate_metrics();
        Self {
            scribe: Some(scribe),
            query: None,
            cards: None,
            audit: None,
            limits,
            auth,
            closed: Arc::new(AtomicBool::new(false)),
            fresh: None,
            admission: None,
        }
    }

    /// Constructs a stable Gate whose ingest role is intentionally unavailable.
    ///
    /// Authentication remains active on this Gate. Authorized ingest reaches the
    /// closed role check and receives the stable unavailable response without a
    /// WAL allocation.
    #[must_use]
    pub fn without_scribe(auth: IngestAuthInterceptor, limits: IngestLimits) -> Self {
        initialize_gate_metrics();
        Self {
            scribe: None,
            query: None,
            cards: None,
            audit: None,
            limits,
            auth,
            closed: Arc::new(AtomicBool::new(false)),
            fresh: None,
            admission: None,
        }
    }

    /// Attaches the seam through which this Gate dispatches public SQL.
    ///
    /// The dispatcher owns role selection. A Gate without one refuses every
    /// query with [`BifrostError::OracleRoleUnavailable`], which is how an
    /// ingest-only replica is expressed.
    #[must_use]
    pub fn with_query_dispatch(mut self, query: Arc<dyn OracleQueryDispatch>) -> Self {
        self.query = Some(query);
        self
    }

    /// Attaches the server's tenant budget admission, which every new public
    /// native or OTLP write passes before it reaches Scribe.
    #[must_use]
    pub fn with_ingress_admission(mut self, admission: IngressAdmission) -> Self {
        self.admission = Some(admission);
        self
    }

    /// Asks the attached admission whether `tenant` may write new Bifrost
    /// data now.
    ///
    /// # Errors
    /// Returns [`IngestError::PolicyRefused`] carrying the admission's
    /// refusal unchanged.
    async fn admit_ingress(&self, tenant: DataTenantId) -> Result<(), IngestError> {
        match &self.admission {
            Some(admit) => admit(tenant).await.map_err(IngestError::PolicyRefused),
            None => Ok(()),
        }
    }

    /// Attaches the tenant registry unbound writers' Card attribution
    /// resolves against.
    #[must_use]
    pub fn with_card_registry(mut self, cards: attribution::CardRegistry) -> Self {
        self.cards = Some(cards);
        self
    }

    /// Resolves the Cards one frame may attribute to.
    ///
    /// `cards` collects the frame's distinct Card UIDs. An unbound writer's
    /// UIDs resolve through the registry when one is composed; a scoped
    /// writer's signed scope governs. The result falls back to that signed
    /// scope, and `None` refuses every attributed row downstream.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::WorkloadContextRequired`] when a rootless
    /// family-restricted account names any Card, and the registry's
    /// validation or unavailability error.
    async fn attributed_cards(
        &self,
        auth: &AuthContext,
        cards: impl FnOnce() -> Vec<wyrd_spec::ids::CardUid>,
    ) -> Result<Option<Vec<wyrd_spec::ids::CardUid>>, IngestError> {
        if let CardAttribution::RootRequired(_) = auth.principal.card_attribution() {
            return if cards().is_empty() {
                Ok(None)
            } else {
                Err(IngestError::WorkloadContextRequired)
            };
        }
        let attributed = match &self.cards {
            Some(registry) => registry.attributed_cards(auth, cards).await?,
            None => None,
        };
        Ok(attributed.or_else(|| auth.principal.card_scope().map(<[_]>::to_vec)))
    }

    /// Resolves the shared-dimension context of one frame whose rows may name
    /// `subjects`, or `None` where no registry is composed.
    ///
    /// # Errors
    ///
    /// Returns the registry's unavailability error.
    async fn frame_dimensions(
        &self,
        auth: &AuthContext,
        subjects: Option<&[wyrd_spec::ids::CardUid]>,
    ) -> Result<Option<crate::tables::FrameDimensions>, IngestError> {
        match &self.cards {
            Some(registry) => registry
                .frame_dimensions(auth, subjects.unwrap_or_default())
                .await
                .map(Some),
            None => Ok(None),
        }
    }

    /// Attaches the sink every write decision is staged on.
    ///
    /// A Gate with a Scribe but no sink refuses every write as an internal
    /// composition defect. The sink's type is fixed by `A`
    /// at the composition root, so no call here selects an implementation at
    /// runtime.
    #[must_use]
    pub fn with_audit(mut self, audit: Arc<A>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Evaluates the table-scoped write permission and stages the decision.
    ///
    /// The verification result tables and `bifrost.gateway.calls` are written
    /// only by the server's internal writer, which never passes Gate, so every
    /// public write to them is refused. Every allowed or denied decision is
    /// staged on the audit sink without waiting, then the verdict is enforced.
    ///
    /// # Errors
    ///
    /// Returns the permission or reserved-table refusal, a mapped destination
    /// error when the table cannot be resolved, or [`IngestError::Internal`]
    /// when the Gate was composed without an audit sink.
    async fn authorize_record_write(
        &self,
        auth: &AuthContext,
        table: &TableRef,
    ) -> Result<(), IngestError> {
        let audit = self
            .audit
            .as_ref()
            .ok_or_else(|| IngestError::Internal("gate has no audit sink".to_owned()))?;
        let decision = self.record_write_verdict(auth, table).await?;
        let outcome = if decision.is_ok() {
            AuditOutcome::Allowed
        } else {
            AuditOutcome::Denied
        };
        audit.stage_write_decision(auth, &table.fqn(), outcome);
        decision
    }

    /// Reaches the write verdict for one destination without recording it.
    ///
    /// The checks run cheapest first. A principal holding `BifrostRecord`
    /// `Write` under no scope at all is refused before any catalog work. The
    /// four server-owned verification tables, the exact `bifrost.gateway.calls`
    /// and `bifrost.storage.objects` tables, and `bifrost.metrics.series`,
    /// which Scribe derives from admitted points, are written only by the
    /// server, never through Gate, so every public principal, a wildcard holder
    /// included, is refused next; the rest of `bifrost.gateway` is not reserved. Otherwise Scribe resolves the tenant's registered table UID and the principal must
    /// hold `BifrostRecord` `Write` covering that exact table object scope.
    ///
    /// # Errors
    ///
    /// The outer error is an unresolvable destination, which is not a
    /// decision: [`IngestError::IngressClosed`] without a Scribe, or the mapped
    /// Scribe failure. The inner result is the decision itself.
    async fn record_write_verdict(
        &self,
        auth: &AuthContext,
        table: &TableRef,
    ) -> Result<Result<(), IngestError>, IngestError> {
        let principal = &auth.principal;
        let check = |required: &wyrd_runtime::Permission| {
            wyrd_runtime::RbacCheck
                .check(principal, required)
                .into_result()
                .map_err(IngestError::from_rbac)
        };
        if !principal.effective_permissions.covers_operation(
            &wyrd_runtime::Resource::BifrostRecord,
            &wyrd_runtime::Action::Write,
        ) {
            return Ok(check(&wyrd_runtime::Permission::bifrost_record_write()));
        }
        if is_verification_result_table(table)
            || (table.namespace == BifrostNamespace::Gateway && table.name == CallsTable::NAME)
            || (table.namespace == BifrostNamespace::Storage && table.name == ObjectsTable::NAME)
            || table.namespace == BifrostNamespace::Experiments
            || (table.namespace == BifrostNamespace::Rum && table.name == RumEventsTable::NAME)
            || (table.namespace == BifrostNamespace::Github
                && table.name == PullRequestReviewsTable::NAME)
            || (table.namespace == BifrostNamespace::Metrics && table.name == SeriesTable::NAME)
        {
            return Ok(Err(IngestError::ReservedBuiltinWriteDenied {
                table: table.fqn(),
            }));
        }
        let scribe = self.scribe.as_ref().ok_or(IngestError::IngressClosed)?;
        let table_uid = scribe
            .resolve_write_table(auth.tenant, table)
            .await
            .map_err(IngestError::from_scribe)?;
        Ok(check(&wyrd_runtime::Permission {
            resource: wyrd_runtime::Resource::BifrostRecord,
            action: wyrd_runtime::Action::Write,
            scope: table.permission_scope(&table_uid),
        }))
    }

    /// Stop accepting new ingest requests.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            tracing::info!("bifrost gate closed");
        }
    }

    /// Reports whether lifecycle shutdown has closed new Gate work.
    ///
    /// This test-tier probe observes the same atomic checked by ingest request
    /// admission without exposing a second mutable shutdown path.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn is_closed_for_test(&self) -> bool {
        self.is_closed()
    }

    /// Reads the one shared admission-closure flag.
    ///
    /// Ingest admission, query admission, and OTLP decode reservation all
    /// consult this single atomic so `close()` cannot leave one public surface
    /// admitting while another refuses.
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Refuses new ingest once the Gate is closed, Scribe is not ready, or
    /// process pressure pauses new Bifrost work.
    ///
    /// Only public writes pass here; server outboxes deliver accepted work to
    /// Scribe directly, so they keep draining under pressure.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::IngressClosed`] after `close()` and while the
    /// local Scribe is absent or still recovering, and
    /// [`IngestError::IngestBusy`] while pressure pauses new Bifrost work.
    fn ensure_open(&self) -> Result<(), IngestError> {
        if self.is_closed() {
            return Err(IngestError::IngressClosed);
        }
        if !self.scribe.as_ref().is_some_and(|scribe| scribe.is_ready()) {
            return Err(IngestError::IngressClosed);
        }
        if let Some(fresh) = &self.fresh {
            fresh.admit(None).map_err(IngestError::from_scribe)?;
        }
        Ok(())
    }

    /// Refuses new query admission once lifecycle shutdown has closed the Gate.
    ///
    /// Unlike [`Self::ensure_open`], this consults only the shared closure
    /// flag: a query-serving replica has no Scribe and must still admit reads
    /// until it begins draining.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] after `close()`.
    pub fn ensure_query_open(&self) -> Result<(), BifrostError> {
        if self.is_closed() {
            return Err(BifrostError::OracleRoleUnavailable);
        }
        Ok(())
    }

    /// Verify one request's bearer and refuse it once the Gate has closed.
    ///
    /// Records the auth attempt, resolution latency, and rejection metrics
    /// around the shared synchronous verifier.
    ///
    /// # Errors
    /// Returns the verifier's [`IngestError::Unauthenticated`] refusal, or the
    /// ingress-closed refusal when lifecycle shutdown already closed the Gate.
    fn authenticate(&self, metadata: &MetadataMap) -> Result<AuthContext, IngestError> {
        let started = std::time::Instant::now();
        match self.auth.authenticate(metadata) {
            Ok(auth) => {
                metrics::histogram!("bifrost_gate_resolution_seconds", "stage" => "auth")
                    .record(started.elapsed().as_secs_f64());
                self.ensure_open()?;
                Ok(auth)
            }
            Err(error) => {
                metrics::counter!("bifrost_gate_frames_total", "status" => "rejected").increment(1);
                Err(error)
            }
        }
    }

    /// Authenticates one server-owned OTLP adapter request before tonic codec work.
    ///
    /// The outer service invokes this before `Grpc::unary`, preflight, decode
    /// reservation, or typed construction. Gate retains authentication and
    /// readiness authority while the adapter owns protobuf framing.
    ///
    /// # Errors
    ///
    /// Returns the stable authentication or ingress-closed refusal produced by
    /// the ordinary generated-service path.
    pub fn authenticate_otlp_metadata(
        &self,
        metadata: &MetadataMap,
    ) -> Result<AuthContext, IngestError> {
        self.authenticate(metadata)
    }

    /// Admit one request whose caller the hosting server already verified,
    /// before tonic codec work.
    ///
    /// The server authenticated a stock exporter's API key, or narrowed a
    /// bearer to its selected workload root, which store-free Gate
    /// verification cannot do. Gate keeps its readiness authority and builds
    /// the same [`AuthContext`] a bearer would yield.
    ///
    /// # Errors
    ///
    /// Returns the ingress-closed refusal when the Gate is closed or its
    /// Scribe is not ready.
    pub fn admit_verified(
        &self,
        verified: VerifiedToken,
        metadata: &MetadataMap,
    ) -> Result<AuthContext, IngestError> {
        self.ensure_open()?;
        Ok(AuthContext::from_verified(verified, metadata))
    }

    /// Mount the Gate on the shared tonic router.
    #[must_use]
    pub fn into_server(self) -> BifrostIngestServiceServer<Self> {
        let size = self.limits.max_frame_bytes;
        BifrostIngestServiceServer::new(self).max_decoding_message_size(size)
    }

    /// Dispatches one authorized public SQL request through the query seam.
    ///
    /// Gate owns the closed request lifecycle, admission closure, and stream
    /// accounting; the attached [`OracleQueryDispatch`] owns role selection and
    /// may execute locally, forward to a fenced peer, or refuse. The Gate
    /// stream lifecycle is attached to the returned stream after dispatch, so
    /// local and forwarded execution are accounted identically.
    ///
    /// The lifecycle's `bifrost.gate.query.stream` span is the query's top
    /// operation: dispatch runs in its `bifrost.gate.query` child, and the
    /// returned stream is polled inside it until the terminal frame or client
    /// drop, so Oracle planning, remote fragments, and terminal cleanup all
    /// belong to one trace.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::OracleRoleUnavailable`] before any accounting
    /// when this Gate is closed or has no query dispatcher, otherwise returns
    /// the dispatcher's stable query errors.
    pub async fn query_sql(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError> {
        self.ensure_query_open()?;
        let request_lifecycle = GateRequestLifecycle::begin("query");
        let Some(dispatch) = &self.query else {
            metrics::counter!(
                "bifrost_gate_role_unavailable_total",
                "required_role" => "oracle",
                "reason" => "not_configured"
            )
            .increment(1);
            record_gate_rejection("query", "role_unavailable");
            request_lifecycle.complete("rejected");
            return Err(BifrostError::OracleRoleUnavailable);
        };
        metrics::gauge!("bifrost_gate_active_streams", "operation" => "query").increment(1.0);
        let lifecycle = Arc::new(QueryStreamLifecycle::new(|outcome, elapsed| {
            metrics::counter!("bifrost_gate_query_streams_total", "outcome" => outcome)
                .increment(1);
            metrics::histogram!("bifrost_gate_query_stream_duration_seconds", "outcome" => outcome)
                .record(elapsed.as_secs_f64());
            metrics::gauge!("bifrost_gate_active_streams", "operation" => "query").decrement(1.0);
        }));
        let result = dispatch
            .dispatch_sql(context, request)
            .instrument(tracing::info_span!(
                parent: lifecycle.span(),
                "bifrost.gate.query",
                operation = "query"
            ))
            .await
            .map(|stream| stream.with_gate_lifecycle(Arc::clone(&lifecycle)));
        let rejection = match &result {
            Err(BifrostError::QueryAdmissionRejected) => Some("oracle_admission"),
            Err(BifrostError::QueryQueueFull) => Some("oracle_queue_full"),
            _ => None,
        };
        if let Some(reason) = rejection {
            record_gate_rejection("query", reason);
            lifecycle.finish("rejected");
            request_lifecycle.complete("rejected");
        } else if result.is_err() {
            lifecycle.finish("failed");
            request_lifecycle.complete("failed");
        } else {
            request_lifecycle.complete("success");
        }
        result
    }

    /// Routes one adapter-decoded trace export and its move-only owner.
    ///
    /// # Errors
    ///
    /// Returns authorization, request-limit, Scribe, or outcome-shape errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn ingest_decoded_resource_spans(
        &self,
        auth: &AuthContext,
        decoded: DecodedOtlp<ExportTraceServiceRequest>,
    ) -> Result<IngestOutcome, IngestError> {
        let prepared = self
            .prepare_trace_input(
                auth,
                &TraceInput::from_generated(&decoded.request.resource_spans),
            )
            .await?;
        // The generated request is no longer read; free its backing before
        // Scribe adopts the decode owner and charges the projected Arrow.
        drop(decoded.request);
        self.dispatch_export(auth, prepared, decoded.wire_bytes, decoded.owner)
            .await
    }

    /// Authorize, attribute, and project one flattened trace export.
    ///
    /// This is the first half of trace ingest for a decoder whose input
    /// borrows its transport buffer: the returned batch owns its data, so the
    /// caller releases the input and buffer before
    /// [`Self::dispatch_prepared`] hands the batch to Scribe. Card attribution
    /// reads every span, including spans projection then rejects.
    ///
    /// # Errors
    ///
    /// Returns authorization, attribution, or projection errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn prepare_trace_input(
        &self,
        auth: &AuthContext,
        input: &TraceInput<'_>,
    ) -> Result<PreparedExport<IngestOutcome>, IngestError> {
        let table = TableRef::new(BifrostNamespace::Traces, "spans");
        self.ensure_open()?;
        self.authorize_record_write(auth, &table).await?;
        let attributed = self
            .attributed_cards(auth, || attribution::span_card_uids(input))
            .await?;
        let (batch, outcome) = crate::tables::traces::project_trace_input(
            input,
            attributed.as_deref(),
            self.limits.expanded_bytes(),
        )
        .map_err(|error| projection_error("trace", &error))?;
        Ok(PreparedExport {
            table,
            batch,
            outcome,
            attributed,
        })
    }

    /// Hand one prepared export and its decode owner to Scribe.
    ///
    /// `wire_bytes` is the export's encoded size. Returns the partial-success
    /// outcome projection produced.
    ///
    /// # Errors
    ///
    /// Returns request-limit or Scribe errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn dispatch_prepared<O>(
        &self,
        auth: &AuthContext,
        prepared: PreparedExport<O>,
        wire_bytes: usize,
        owner: OtlpDecodeOwner,
    ) -> Result<O, IngestError> {
        self.dispatch_export(auth, prepared, wire_bytes, Some(owner))
            .await
    }

    /// Dispatch a prepared export with its optional decode owner.
    ///
    /// # Errors
    ///
    /// Returns request-limit or Scribe errors.
    async fn dispatch_export<O>(
        &self,
        auth: &AuthContext,
        prepared: PreparedExport<O>,
        wire_bytes: usize,
        owner: Option<OtlpDecodeOwner>,
    ) -> Result<O, IngestError> {
        self.dispatch_canonical(
            auth,
            prepared.table,
            wire_bytes,
            prepared.batch,
            owner,
            prepared.attributed,
        )
        .await?;
        Ok(prepared.outcome)
    }

    /// Routes one adapter-decoded metrics export and its move-only owner.
    ///
    /// # Errors
    ///
    /// Returns authorization, request-limit, Scribe, or outcome-shape errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn ingest_decoded_resource_metrics(
        &self,
        auth: &AuthContext,
        decoded: DecodedOtlp<ExportMetricsServiceRequest>,
    ) -> Result<MetricsOutcome, IngestError> {
        self.ensure_open()?;
        self.authorize_record_write(auth, &TableRef::new(BifrostNamespace::Metrics, "points"))
            .await?;
        let attributed = self
            .attributed_cards(auth, || attribution::metric_card_uids(&decoded.request))
            .await?;
        let (batch, outcome) = crate::tables::metrics::project_resource_metrics(
            &decoded.request.resource_metrics,
            attributed.as_deref(),
            self.limits.expanded_bytes(),
        )
        .map_err(|error| projection_error("metric", &error))?;
        // The generated request is no longer read; free its backing before
        // Scribe adopts the decode owner and charges the projected Arrow.
        drop(decoded.request);
        self.dispatch_canonical(
            auth,
            TableRef::new(BifrostNamespace::Metrics, "points"),
            decoded.wire_bytes,
            batch,
            decoded.owner,
            attributed,
        )
        .await?;
        Ok(outcome)
    }

    /// Routes one adapter-decoded log export and its move-only owner.
    ///
    /// # Errors
    ///
    /// Returns authorization, request-limit, Scribe, or outcome-shape errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn ingest_decoded_resource_logs(
        &self,
        auth: &AuthContext,
        decoded: DecodedOtlp<ExportLogsServiceRequest>,
    ) -> Result<LogsOutcome, IngestError> {
        let prepared = self
            .prepare_log_input(
                auth,
                &LogInput::from_generated(&decoded.request.resource_logs),
            )
            .await?;
        // The generated request is no longer read; free its backing before
        // Scribe adopts the decode owner and charges the projected Arrow.
        drop(decoded.request);
        self.dispatch_export(auth, prepared, decoded.wire_bytes, decoded.owner)
            .await
    }

    /// Authorize, attribute, and project one flattened log export.
    ///
    /// The log counterpart of [`Self::prepare_trace_input`]: the returned
    /// batch owns its data, so the caller releases the input and buffer before
    /// [`Self::dispatch_prepared`]. Card attribution reads every record,
    /// including records projection then rejects.
    ///
    /// # Errors
    ///
    /// Returns authorization, attribution, or projection errors.
    #[tracing::instrument(skip_all, fields(tenant = %auth.tenant, request_id = %auth.request_id))]
    pub async fn prepare_log_input(
        &self,
        auth: &AuthContext,
        input: &LogInput<'_>,
    ) -> Result<PreparedExport<LogsOutcome>, IngestError> {
        let table = TableRef::new(BifrostNamespace::Logs, "records");
        self.ensure_open()?;
        self.authorize_record_write(auth, &table).await?;
        let attributed = self
            .attributed_cards(auth, || attribution::log_card_uids(input))
            .await?;
        let (batch, outcome) = crate::tables::logs::project_log_input(
            input,
            attributed.as_deref(),
            self.limits.expanded_bytes(),
        )
        .map_err(|error| projection_error("log", &error))?;
        Ok(PreparedExport {
            table,
            batch,
            outcome,
            attributed,
        })
    }

    /// Routes one projected canonical OTLP batch to Scribe under retry
    /// suppression.
    ///
    /// The accepted rows are what identifies the request: [`otlp_batch_id`]
    /// derives a deterministic `wyrd_batch_id` from the authenticated tenant,
    /// the verified subject/actor pair, the table, and the batch's logical and correlation
    /// content, so an at-least-once exporter replaying the same export reaches
    /// Scribe's durable fence and commits exactly once, while a different
    /// authenticated publisher or different accepted correlation attribution
    /// gets its own fence and its own correctly attributed rows. An empty
    /// batch — every record of the request was rejected by projection — is a
    /// no-op that never reaches Scribe.
    ///
    /// # Errors
    ///
    /// Returns [`IngestError::IngressClosed`] when ingress is closing,
    /// [`IngestError::PayloadTooLarge`] when the measured frame exceeds the
    /// configured limit, and the mapped Scribe failure for a refused
    /// validation, admission, or durable append.
    #[tracing::instrument(
        skip_all,
        fields(tenant = %auth.tenant, table = %table, request_id = %auth.request_id,
               wire_bytes = measured_wire_bytes)
    )]
    async fn dispatch_canonical(
        &self,
        auth: &AuthContext,
        table: TableRef,
        measured_wire_bytes: usize,
        batch: RecordBatch,
        owner: Option<OtlpDecodeOwner>,
        attributed_cards: Option<Vec<wyrd_spec::ids::CardUid>>,
    ) -> Result<(), IngestError> {
        self.ensure_open()?;
        if measured_wire_bytes > self.limits.max_frame_bytes {
            return Err(IngestError::PayloadTooLarge {
                bytes: u64::try_from(measured_wire_bytes).unwrap_or(u64::MAX),
                limit: u64::try_from(self.limits.max_frame_bytes).unwrap_or(u64::MAX),
            });
        }
        if batch.num_rows() == 0 {
            return Ok(());
        }
        self.admit_ingress(auth.tenant).await?;
        let (logical_digest, _) =
            logical_data_identity(&batch).map_err(IngestError::from_scribe)?;
        let batch_id = otlp_batch_id(
            auth.tenant,
            auth.attribution(),
            [
                auth.workload().map(wyrd_spec::ids::CardUid::as_str),
                auth.deployment_environment.as_deref(),
            ],
            &table,
            &logical_digest,
        );
        let dimensions = self
            .frame_dimensions(auth, attributed_cards.as_deref())
            .await?;
        let payload = IngressPayload::Canonical(match owner {
            Some(owner) => CanonicalIngress::new(vec![batch], owner),
            None => CanonicalIngress::unreserved(vec![batch]),
        });
        let scribe = self.scribe.as_ref().ok_or(IngestError::IngressClosed)?;
        scribe
            .ingest_frame(ScribeIngressFrame {
                principal: auth.principal.clone(),
                attribution: auth.attribution().into(),
                workload: auth.workload().cloned(),
                authenticated_tenant: auth.tenant,
                attributed_cards,
                dimensions,
                table,
                expected_schema_fingerprint: None,
                table_version: None,
                request_id: auth.request_id.clone(),
                batch_id,
                measured_wire_bytes,
                payload,
            })
            .await
            .map_err(IngestError::from_scribe)?;
        Ok(())
    }

    /// Authorizes and routes one bounded native batch to Scribe.
    ///
    /// Once validation and admission reach Scribe, the durable append runs in
    /// its own task so a transport deadline cannot cancel the WAL decision.
    /// The caller still awaits that decision when connected; after cancellation,
    /// a retry with the same batch ID observes Scribe's durable dedup result.
    ///
    /// # Errors
    ///
    /// Returns a stable validation, authorization, admission, persistence, or
    /// task-failure error. Transport cancellation can make the result ambiguous
    /// to the caller, but does not revoke an already-dispatched durable append.
    #[tracing::instrument(
        skip_all,
        fields(
            tenant = %auth.tenant,
            table = %frame.table,
            request_id = %auth.request_id,
            batch_id = tracing::field::Empty
        )
    )]
    async fn dispatch_native_frame(
        &self,
        limits: &IngestLimits,
        auth: &AuthContext,
        frame: InsertBatchRequest,
    ) -> Result<u64, IngestError> {
        if let Ok(batch_id) = uuid::Uuid::from_slice(&frame.wyrd_batch_id) {
            tracing::Span::current().record("batch_id", tracing::field::display(batch_id));
        }
        self.ensure_open()?;
        let resolution_started = std::time::Instant::now();
        metrics::counter!("bifrost_gate_frame_bytes_total")
            .increment(u64::try_from(frame.arrow_ipc.len()).unwrap_or(u64::MAX));
        if frame.arrow_ipc.len() > limits.max_frame_bytes {
            metrics::counter!("bifrost_gate_frames_total", "status" => "rejected").increment(1);
            return Err(IngestError::PayloadTooLarge {
                bytes: frame.arrow_ipc.len() as u64,
                limit: limits.max_frame_bytes as u64,
            });
        }
        let batch_id: [u8; 16] = frame.wyrd_batch_id.as_ref().try_into().map_err(|_| {
            IngestError::RequestValidation("wyrd_batch_id must be exactly 16 bytes".to_owned())
        })?;
        let batch_id = uuid::Uuid::from_bytes(batch_id);
        if batch_id.get_version() != Some(uuid::Version::SortRand) {
            return Err(IngestError::RequestValidation(
                "wyrd_batch_id must be UUIDv7".to_owned(),
            ));
        }
        let table_version = TableVersion::new(frame.table_version).map_err(|_| {
            IngestError::RequestValidation(
                "table_version must be the positive version a describe or register returned"
                    .to_owned(),
            )
        })?;
        let (namespace, name) = resolve_fqn(&frame.table)?;
        if namespace == BifrostNamespace::Audit {
            return Err(IngestError::ReservedBuiltinWriteDenied { table: frame.table });
        }
        let table = TableRef::new(namespace, name);
        self.authorize_record_write(auth, &table).await?;
        self.admit_ingress(auth.tenant).await?;
        let attributed_cards = self
            .attributed_cards(auth, || attribution::native_card_uids(&frame.arrow_ipc))
            .await?;
        let dimensions = self
            .frame_dimensions(auth, attributed_cards.as_deref())
            .await?;
        let scribe = self.scribe.as_ref().ok_or(IngestError::IngressClosed)?;
        let ingress = ScribeIngressFrame {
            principal: auth.principal.clone(),
            attribution: auth.attribution().into(),
            workload: auth.workload().cloned(),
            authenticated_tenant: auth.tenant,
            attributed_cards,
            dimensions,
            table,
            expected_schema_fingerprint: None,
            table_version: Some(table_version),
            request_id: auth.request_id.clone(),
            batch_id,
            measured_wire_bytes: frame.arrow_ipc.len(),
            payload: IngressPayload::ArrowIpc(frame.arrow_ipc),
        };
        // The durable Scribe write stays inside this request future on purpose.
        // Detaching it onto its own task would orphan the admission owner when a
        // transport drops the handler: the spawned task keeps its admission slot
        // and ingress bytes while nothing observes its terminal. Awaiting inline
        // makes the admission guard drop with the cancelled request.
        let admission = scribe.ingest_frame(ingress).await.map_err(|error| {
            metrics::counter!("bifrost_gate_frames_total", "status" => "rejected").increment(1);
            IngestError::from_scribe(error)
        })?;
        metrics::counter!("bifrost_gate_frames_total", "status" => "accepted").increment(1);
        metrics::histogram!("bifrost_gate_resolution_seconds")
            .record(resolution_started.elapsed().as_secs_f64());
        Ok(admission.rows_accepted)
    }
}

/// Whether `table` is one of the verification result, input, or event tables
/// only the server's internal writer writes.
///
/// The set is closed and owned by the table definitions themselves, so a
/// renamed result table cannot silently fall out of the reservation.
fn is_verification_result_table(table: &TableRef) -> bool {
    [
        (ResultsTable::NAMESPACE, ResultsTable::NAME),
        (ExecutionInputsTable::NAMESPACE, ExecutionInputsTable::NAME),
        (
            ExecutionOutputsTable::NAMESPACE,
            ExecutionOutputsTable::NAME,
        ),
        (ExecutionEventsTable::NAMESPACE, ExecutionEventsTable::NAME),
        (EvidenceTable::NAMESPACE, EvidenceTable::NAME),
        (ApprovalsTable::NAMESPACE, ApprovalsTable::NAME),
    ]
    .into_iter()
    .any(|(namespace, name)| {
        BifrostNamespace::from_domain_namespace(namespace) == Some(table.namespace)
            && table.name == name
    })
}

/// Resolves one validated public table name into its closed namespace and local name.
///
/// # Errors
/// Returns a stable request-validation error for an unknown namespace.
pub fn resolve_fqn(fqn: &str) -> Result<(BifrostNamespace, String), IngestError> {
    BifrostNamespace::split_fqn(fqn)
        .ok_or_else(|| IngestError::RequestValidation(format!("unrecognized table fqn: {fqn}")))
}

#[wyrd_tonic::tonic::async_trait]
impl<A: GateAudit + 'static> BifrostIngestService for Gate<A> {
    /// Write one native batch inside its `bifrost.gate.write` CONSUMER span.
    ///
    /// The span is linked to the batch's producer spans before it starts, so
    /// a batch linking a sampled producer reaches that producer's tenant as a
    /// linked trace even though the queue sent no `traceparent`.
    ///
    /// # Errors
    ///
    /// As [`Gate::write_batch`].
    async fn insert_batch(
        &self,
        request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        let span = tracing::info_span!(
            "bifrost.gate.write",
            otel.kind = "consumer",
            messaging.system = "bifrost",
            messaging.operation.type = "process",
            operation = "write",
            outcome = tracing::field::Empty,
        );
        for (trace_id, span_id, sampled) in
            producer_links(&request.get_ref().producer_trace_contexts)
        {
            wyrd_telemetry::link_remote_span(&span, &trace_id, &span_id, sampled);
        }
        self.write_batch(request).instrument(span).await
    }
}

impl<A: GateAudit + 'static> Gate<A> {
    /// Authenticate, validate, and dispatch one native batch, recording the
    /// request outcome on the current span.
    ///
    /// A caller the hosting server already narrowed to its selected root
    /// arrives as an [`auth::ResolvedCaller`] extension and is admitted as
    /// verified; any other request's bearer is verified here.
    ///
    /// # Errors
    ///
    /// Returns the canonical ingest status for an authentication, validation,
    /// or dispatch failure; Scribe admission pressure is `ResourceExhausted`.
    async fn write_batch(
        &self,
        request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        let lifecycle = GateRequestLifecycle::begin("write");
        let result: Result<Response<InsertBatchResponse>, Status> = async {
            let auth = match request.extensions().get::<auth::ResolvedCaller>() {
                Some(auth::ResolvedCaller(verified)) => {
                    self.admit_verified(verified.clone(), request.metadata())
                }
                None => self.authenticate(request.metadata()),
            }
            .and_then(|auth| auth.with_request_environment(request.metadata()))
            .inspect_err(|_| record_gate_rejection("write", "auth"))
            .map_err(Status::from)?;
            let frame = request.into_inner();
            validate_batch(&frame, &self.limits)
                .inspect_err(record_write_rejection)
                .map_err(Status::from)?;
            self.dispatch_native_frame(&self.limits, &auth, frame.clone())
                .await
                .inspect_err(|error| {
                    record_write_rejection(error);
                })
                .map_err(Status::from)?;
            let mut response = Response::new(InsertBatchResponse {
                wyrd_batch_id: frame.wyrd_batch_id,
            });
            if let Ok(value) = auth.request_id.as_str().parse() {
                response
                    .metadata_mut()
                    .insert(WYRD_REQUEST_ID_METADATA, value);
            }
            Ok(response)
        }
        .await;
        // Scribe admission pressure is projected as ResourceExhausted (429)
        // by the canonical ingest error mapping. Count that response as one
        // rejected write request at this outer lifecycle owner, immediately
        // before returning to the transport. Keeping the accounting here
        // avoids a second increment in the Gate→Scribe seam.
        let outcome = ingest_request_outcome(&result);
        tracing::Span::current().record("outcome", outcome);
        if let Err(status) = &result
            && outcome == "failed"
        {
            tracing::warn!(code = ?status.code(), error = %status.message(), "Bifrost write failed");
        }
        lifecycle.complete(outcome);
        result
    }
}

/// Classify one completed native write request for the bounded D24 metric.
///
/// The transport status is already the canonical projection of the Gate
/// taxonomy. Resource exhaustion includes Scribe's explicit admission/busy
/// response, so it is a rejection rather than an internal failure.
fn ingest_request_outcome(result: &Result<Response<InsertBatchResponse>, Status>) -> &'static str {
    match result {
        Ok(_) => "success",
        Err(status) if status.code() == wyrd_tonic::tonic::Code::Cancelled => "cancelled",
        Err(status)
            if matches!(
                status.code(),
                wyrd_tonic::tonic::Code::PermissionDenied
                    | wyrd_tonic::tonic::Code::ResourceExhausted
            ) =>
        {
            "rejected"
        }
        Err(_) => "failed",
    }
}

/// Validates one native Arrow ingress envelope before provider or Scribe IO.
///
/// # Errors
/// Returns a stable request-validation or payload-limit error.
pub fn validate_batch(
    frame: &InsertBatchRequest,
    limits: &IngestLimits,
) -> Result<(), IngestError> {
    if frame.table.is_empty() || frame.wyrd_batch_id.len() != 16 {
        return Err(IngestError::RequestValidation(
            "table and exactly 16-byte wyrd_batch_id are required on every frame".to_owned(),
        ));
    }
    let batch_id = uuid::Uuid::from_bytes(
        frame
            .wyrd_batch_id
            .as_ref()
            .try_into()
            .map_err(|_| IngestError::RequestValidation("invalid batch id".to_owned()))?,
    );
    if batch_id.get_version() != Some(uuid::Version::SortRand) {
        return Err(IngestError::RequestValidation(
            "wyrd_batch_id must be UUIDv7".to_owned(),
        ));
    }
    if frame.arrow_ipc.len() > limits.max_frame_bytes {
        return Err(IngestError::PayloadTooLarge {
            bytes: frame.arrow_ipc.len() as u64,
            limit: limits.max_frame_bytes as u64,
        });
    }
    Ok(())
}

/// The producer spans one ingest batch links to, in the frame's order, each
/// with whether its producer sampled it.
///
/// Only the first [`wyrd_queue::MAX_PRODUCER_TRACES`] entries are read. An
/// entry whose ids are not a nonzero 16-byte trace id and 8-byte span id, or
/// whose flags exceed one byte, is skipped: producer contexts describe the
/// batch's causes and never decide whether its rows are accepted.
fn producer_links(contexts: &[ProducerTraceContext]) -> Vec<(TraceId, SpanId, bool)> {
    contexts
        .iter()
        .take(wyrd_queue::MAX_PRODUCER_TRACES)
        .filter_map(|context| {
            let flags = u8::try_from(context.trace_flags).ok()?;
            let trace_id =
                TraceId::from_bytes(<[u8; 16]>::try_from(&context.trace_id[..]).ok()?).ok()?;
            let span_id =
                SpanId::from_bytes(<[u8; 8]>::try_from(&context.span_id[..]).ok()?).ok()?;
            Some((trace_id, span_id, flags & 1 == 1))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::limits::IngestLimits;
    use super::{AuditOutcome, AuthContext, Gate, GateAudit, IngestError};
    use crate::catalog::{TableRef, TableUid};
    use crate::contracts::{DecodedOtlp, FrameAdmission, Scribe, ScribeError, ScribeIngressFrame};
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
                    "Total rejected Bifrost Gate requests by operation and closed reason."
                        .to_owned(),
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
        resource.scope_spans[0].spans[0].attributes =
            vec![wyrd_tonic::otlp::common::v1::KeyValue {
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
    impl crate::contracts::OracleQueryDispatch for TestQueryDispatch {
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
            wyrd_runtime::runtime()
                .block_on(unconfigured.query_sql(query_context(), query_request()))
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
            snapshot.counters.get(
                "bifrost_gate_rejections_total{operation=\"query\",reason=\"role_unavailable\"}"
            ),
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
            "bifrost.verification.results",
            "bifrost.verification.execution_inputs",
            "bifrost.verification.execution_outputs",
            "bifrost.verification.execution_events",
            "bifrost.verification.evidence",
            "bifrost.verification.approvals",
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
            super::validate_batch(&frame(uuid::Uuid::now_v7().as_bytes().to_vec()), &limits)
                .is_ok()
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
}

#[cfg(test)]
/// Covers the derived OTLP retry identity and the boundaries it must not cross.
mod otlp_batch_id_tests {
    use std::sync::Arc;

    use arrow::array::{Int32Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::ids::DataTenantId;
    use wyrd_spec::vala::RUN_ID;

    use super::{TableRef, otlp_batch_id};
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
            let (logical_digest, _) = super::logical_data_identity(&batch(values, run))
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
