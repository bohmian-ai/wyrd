//! Bifrost Gate — the server-independent auth, transport-limit, and routing boundary.

/// Registry resolution of the Cards an unbound writer may attribute
/// evidence to, shared by ingest and OTLP admission.
pub mod attribution;
pub mod auth;
pub mod error;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::tables::identity::ContentHasher;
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
    CanonicalIngress, DecodedOtlp, IngressPayload, OtlpDecodeOwner, Scribe, ScribeIngressFrame,
};
pub use crate::gate::auth::{AuthContext, IngestAuthInterceptor, WYRD_REQUEST_ID_METADATA};
pub use crate::gate::error::IngestError;
pub use crate::limits::{IngestLimits, OtlpWireLimits};

use crate::namespaces::BifrostNamespace;
use crate::oracle::{
    AuthorizedQueryContext, OracleQueryDispatch, OracleQueryStream, QueryStreamLifecycle,
};
pub use crate::otlp_contract::{IngestOutcome, LogsOutcome, MetricsOutcome};
use crate::tables::identity::logical_data_identity;
use crate::tables::{
    ApprovalsTable, CallsTable, DeliveriesTable, DomainTable, EvidenceTable, ExecutionEventsTable,
    ExecutionHistoryTable, ExecutionInputsTable, ExecutionOutputsTable, ExecutionsTable,
    ObjectsTable, PullRequestReviewsTable, ResultsTable, RumEventsTable, SeriesTable, TableError,
};
use wyrd_runtime::principal::CardAttribution;
use wyrd_spec::auth::Attribution;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::DataTenantId;
use wyrd_spec::vala::api::{AuditDetail, AuditEvent, AuditOutcome, BifrostQueryRequest};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::{SpanId, TableVersion, TraceId};
use wyrd_tonic::otlp::logs_input::LogInput;
use wyrd_tonic::otlp::traces_input::TraceInput;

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
    logical_digest: &crate::tables::identity::ContentDigest,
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

    /// Reports whether this Gate has a query dispatcher configured.
    #[must_use]
    pub fn has_query_dispatch(&self) -> bool {
        self.query.is_some()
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
        authorize_write_with_audit(audit.as_ref(), auth, table, || async move {
            let scribe = self.scribe.as_ref().ok_or(IngestError::IngressClosed)?;
            scribe
                .resolve_write_table(auth.tenant, table)
                .await
                .map_err(IngestError::from_scribe)
        })
        .await
    }

    /// Returns the non-blocking audit sink attached to this Gate, if any.
    #[must_use]
    pub fn audit_sink(&self) -> Option<Arc<A>> {
        self.audit.clone()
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

/// Whether `table` is a server-owned or reserved built-in table that public
/// ingest and bulk-load paths must refuse.
#[must_use]
pub(crate) fn is_reserved_write_table(table: &TableRef) -> bool {
    table.namespace == BifrostNamespace::Audit
        || is_verification_result_table(table)
        || (table.namespace == BifrostNamespace::Gateway && table.name == CallsTable::NAME)
        || (table.namespace == BifrostNamespace::Storage && table.name == ObjectsTable::NAME)
        || table.namespace == BifrostNamespace::Experiments
        || (table.namespace == BifrostNamespace::Rum && table.name == RumEventsTable::NAME)
        || (table.namespace == BifrostNamespace::Github
            && table.name == PullRequestReviewsTable::NAME)
        || (table.namespace == BifrostNamespace::Metrics && table.name == SeriesTable::NAME)
}

/// Evaluates the exact Gate write-authorization checks (`BifrostRecord::Write`
/// operation check, reserved/system table refusal, and table-scoped RBAC check)
/// and stages the decision onto `audit` without blocking.
///
/// The `resolve_table_uid` closure is invoked only after the coarse permission
/// and reserved-table checks pass. An unresolvable table (such as
/// `TableNotFound`) returns before staging an audit decision.
///
/// # Errors
///
/// Returns [`IngestError::RbacDenied`], [`IngestError::ReservedBuiltinWriteDenied`],
/// or any destination-resolution error returned by `resolve_table_uid`.
pub(crate) async fn authorize_write_with_audit<A, F, Fut>(
    audit: &A,
    auth: &AuthContext,
    table: &TableRef,
    resolve_table_uid: F,
) -> Result<(), IngestError>
where
    A: GateAudit + ?Sized,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<crate::catalog::TableUid, IngestError>>,
{
    let principal = &auth.principal;
    let check = |required: &wyrd_runtime::Permission| {
        wyrd_runtime::RbacCheck
            .check(principal, required)
            .into_result()
            .map_err(IngestError::from_rbac)
    };
    let decision = if !principal.effective_permissions.covers_operation(
        &wyrd_runtime::Resource::BifrostRecord,
        &wyrd_runtime::Action::Write,
    ) {
        check(&wyrd_runtime::Permission::bifrost_record_write())
    } else if is_reserved_write_table(table) {
        Err(IngestError::ReservedBuiltinWriteDenied { table: table.fqn() })
    } else {
        let table_uid = resolve_table_uid().await?;
        check(&wyrd_runtime::Permission {
            resource: wyrd_runtime::Resource::BifrostRecord,
            action: wyrd_runtime::Action::Write,
            scope: table.permission_scope(&table_uid),
        })
    };
    let outcome = if decision.is_ok() {
        AuditOutcome::Allowed
    } else {
        AuditOutcome::Denied
    };
    audit.stage_write_decision(auth, &table.fqn(), outcome);
    decision
}

/// Whether `table` is one of the verification tables only the server's internal
/// writer writes: the execution lifecycle and its history, the result, input,
/// output and event tables ordinary servers still serve from, and evidence,
/// approvals and deliveries.
///
/// The set is closed and owned by the table definitions themselves, so a
/// renamed result table cannot silently fall out of the reservation.
fn is_verification_result_table(table: &TableRef) -> bool {
    [
        (ExecutionsTable::NAMESPACE, ExecutionsTable::NAME),
        (
            ExecutionHistoryTable::NAMESPACE,
            ExecutionHistoryTable::NAME,
        ),
        (ResultsTable::NAMESPACE, ResultsTable::NAME),
        (ExecutionInputsTable::NAMESPACE, ExecutionInputsTable::NAME),
        (
            ExecutionOutputsTable::NAMESPACE,
            ExecutionOutputsTable::NAME,
        ),
        (ExecutionEventsTable::NAMESPACE, ExecutionEventsTable::NAME),
        (EvidenceTable::NAMESPACE, EvidenceTable::NAME),
        (ApprovalsTable::NAMESPACE, ApprovalsTable::NAME),
        (DeliveriesTable::NAMESPACE, DeliveriesTable::NAME),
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
mod tests;
