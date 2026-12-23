//! Governed gateway invocation shared by public handlers and trusted
//! server-internal callers.
//!
//! [`GatewayInvocation::invoke`] is the single pipeline: validate the request,
//! authorize and audit the exact requested model, load one immutable tenant
//! snapshot, plan candidates, authorize and audit every fallback candidate,
//! admit against limits and budgets in process memory, execute through the
//! shared [`GatewayEngine`], and account every attempt. Identity comes only
//! from the verified [`Caller`]; the gateway engine never sees a database
//! handle.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::json;
use serde_json::value::to_raw_value;
use skald_spec::ProviderName;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use wyrd_gateway::{
    AttemptUsage, BatchAction, CallExecution, CallInput, CallPlan, FailureClass,
    GatewayTenantSnapshot, IngressDialect, MediaRequest, RequestJson, ResponseBody,
    ResponseCapture, StreamEnd, UnsupportedRequest, outcome_error_code, outcome_name,
};
use wyrd_runtime::outbox::Reservation;
use wyrd_runtime::principal::CardAttribution;
use wyrd_runtime::resources::{ByteCharge, ByteLedger, Operation, Workload};
use wyrd_runtime::{Permission, PermissionDenyReason, Principal};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, GatewayAccess};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    DeploymentAccess, GatewayAccountingEntryV1, GatewayCallId, GatewayCallOutcome,
    GatewayCallTimingV1, GatewayCaptureMode, GatewayContractError, GatewayFallbackOverride,
    GatewayOperation, GatewayPayloadField, GatewayUsageAmount, ModelRef,
};
use wyrd_spec::ids::{CardUid, ProviderDeploymentName};
use wyrd_spec::request_id::RequestId;
use wyrd_spec::tenant_policy::BudgetedResource;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::api::AuditOutcome;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::RunId;

use super::capture::{
    CallCapture, CallFacts, CaptureDrop, PayloadObjects, error_code, operation_name, record,
    request_content, selects,
};
use super::ledger::{Accounted, Admission, GatewayLedger, LedgerCall};
use super::service::{GatewayAdministration, unavailable};
use super::telemetry::{CallTelemetry, IngressClock, Phase, Wait};
use crate::app::metrics::{
    GATEWAY_ATTEMPT_DURATION_SECONDS, GATEWAY_QUEUE_DELAY_SECONDS,
    GATEWAY_REQUEST_DURATION_SECONDS, GATEWAY_TIME_TO_FIRST_BYTE_SECONDS,
};
use crate::audit;
use crate::components::auth::Caller;
use crate::http::error::permission_deny_reason_to_wyrd;
use crate::scribe_outbox::ScribeSink;
use crate::state::AppState;

/// Audited operation name of every invocation decision.
pub(crate) const OPERATION: &str = "gateway.invoke";

/// `retry_after_seconds` of a call refused for want of a capture slot.
const CAPTURE_RETRY_AFTER_SECONDS: u64 = 1;

/// One governed call as a verified caller submits it.
#[derive(Debug, Clone)]
pub struct GatewayCallRequest {
    /// Requested operation.
    pub operation: GatewayOperation,
    /// Dialect of `body`: `OpenAI` for public routes, or the provider-native
    /// dialect a Skald caller produced.
    pub ingress: IngressDialect,
    /// Exact requested model.
    pub model: ModelRef,
    /// Per-request fallback override replacing every tenant rule.
    pub fallback: Option<GatewayFallbackOverride>,
    /// Operation request body handed to the provider attempt.
    pub body: RequestJson,
    /// Route and uploaded files of an Images or Audio call.
    pub media: Option<MediaRequest>,
    /// Lifecycle action of a Batches call.
    pub batch: Option<BatchAction>,
    /// Deployment the call must reach because it holds the provider state the
    /// call continues; `None` routes normally.
    pub deployment: Option<ProviderDeploymentName>,
    /// Whether the caller asked for an incremental server-sent event answer.
    pub stream: bool,
    /// Largest usage the call can incur, or `None` when unbounded.
    pub usage_bound: Option<Vec<GatewayUsageAmount>>,
    /// Caller deadline measured from admission.
    pub timeout: Duration,
    /// Application Run and Card the call is attributed to; `None` records an
    /// uncorrelated call.
    pub subject: Option<GatewayCallAttribution>,
    /// Prompt provider of an Agent call, which bounds the requested
    /// deployment's adapter before any IO; `None` for a direct client call.
    pub prompt_provider: Option<ProviderName>,
}

/// How a governed call's Run and Card attribution reached the gateway.
///
/// The provenance decides whether admission must authorize the Card: a
/// caller's assertion is checked against its Card attribution scope, while a
/// server-derived attribution names a Card the originating operation already
/// resolved and authorized.
#[derive(Debug, Clone)]
pub enum GatewayCallAttribution {
    /// Asserted by the caller through the `wyrd-run-id` and `wyrd-card-uid`
    /// headers; admission authorizes the Card against the caller.
    Requested(GatewayCallContext),
    /// Derived by the server from an operation that already resolved the
    /// Card in the caller's tenant, such as the subject and optional Run of a
    /// direct verification whose agent check calls a model. Admission records it
    /// as is.
    Resolved(GatewayCallContext),
}

/// The origin one governed call is attributed to, frozen at admission.
///
/// It carries only what the server cannot derive: the owning Service release,
/// the subject Card, the application Run, and the descriptive deployment
/// environment, each independently optional. Readable Service and subject
/// names, versions, and kind are never carried; Scribe derives them from the
/// UIDs when the captured row is delivered, so no request label can relabel a
/// registered identity and every retry resolves the same values.
///
/// Ingress builds it from the verified principal's workload root and the
/// `wyrd-card-uid`, `wyrd-run-id`, and `x-wyrd-deployment-environment`
/// headers; a Verifier execution builds it from its accepted owner, subject,
/// Run, and environment. Admission authorizes a requested subject against the
/// caller before any provider sees the call, and the captured
/// `bifrost.gateway.calls` row records each value, an absent one as null.
#[derive(Debug, Clone, Default)]
pub struct GatewayCallContext {
    /// UID of the exact Service release the call ran for; `None` for a
    /// rootless caller.
    pub workload_card_uid: Option<CardUid>,
    /// UID of the Card the call is attributed to; `None` when the
    /// originating request named no Card.
    pub subject_card_uid: Option<CardUid>,
    /// Application Run the call belongs to; `None` when the originating
    /// request carried no Run.
    pub run_id: Option<RunId>,
    /// Descriptive deployment environment of the originating request or
    /// accepted execution; `None` when unknown. It grants nothing.
    pub deployment_environment: Option<String>,
}

/// Provider answer of a governed call: a completion, or the refusal that
/// ended the call.
#[derive(Debug)]
pub struct GatewayCallResponse {
    /// Logical call identity recorded in the ledger.
    pub call_id: GatewayCallId,
    /// Model the caller requested.
    pub requested: ModelRef,
    /// Model that produced the response.
    pub resolved: ModelRef,
    /// Deployment of the last attempt, which produced the response.
    pub deployment: Option<ProviderDeploymentName>,
    /// Provider HTTP status: `200` for a completion, otherwise the refusing
    /// provider's status.
    pub status: u16,
    /// Operation response bytes or event stream, or the refusal rendered in
    /// the caller's dialect.
    pub body: ResponseBody,
    /// The process memory charge of a buffered `body`, attributed to the
    /// call's operation and returned when the response drops; `None` for a
    /// stream, whose frames are bounded by their channel.
    pub(crate) custody: Option<ByteCharge>,
}

/// A governed call that ended in an error, with whether a provider may have
/// received it.
///
/// Callers that fence non-idempotent provider work keep the fence only when
/// `dispatched` is set.
#[derive(Debug)]
pub(crate) struct CallFailure {
    /// Error returned to the caller.
    pub(crate) error: WyrdError,
    /// Whether a provider may have received the request: an attempt began
    /// dispatch, or the call's outcome can no longer be observed.
    pub(crate) dispatched: bool,
    /// Whether the execution task already recorded the call's terminal
    /// `outcome` on its `gateway.call` span; otherwise [`GatewayInvocation::run`]
    /// records it.
    pub(crate) settled: bool,
}

impl From<WyrdError> for CallFailure {
    /// Marks an error raised before any attempt ran as undispatched.
    fn from(error: WyrdError) -> Self {
        Self {
            error,
            dispatched: false,
            settled: false,
        }
    }
}

impl From<CallFailure> for WyrdError {
    /// Drops the dispatch fact for callers that only report the error.
    fn from(failure: CallFailure) -> Self {
        failure.error
    }
}

/// Dependency-owning handle for governed gateway calls.
pub struct GatewayInvocation<'a> {
    /// Server state carrying authorization, audit, storage, and the engine.
    state: &'a AppState,
    /// When the public request carrying the call reached the server; `None`
    /// for a server-internal call, which records phase telemetry only.
    arrival: Option<std::time::Instant>,
    /// Deadline the caller fixed before waiting for its own admission; `None`
    /// starts the call's relative timeout before preparation.
    bound: Option<Instant>,
    /// Deadline the public ingress fixed before authenticating the request,
    /// which bounds an unbound call's preparation and admission too.
    deadline: Option<Instant>,
    /// The workload the call is admitted as: [`Workload::Gateway`] for a
    /// standalone call, the initiating workload for a nested one.
    workload: Workload,
    /// Prevent payload capture when a nested call contains a referenced rule.
    suppress_payload: bool,
    /// The request body's charge [`Self::parsed`] took from the HTTP body
    /// limit, taken once at admission.
    body: std::sync::Mutex<Option<ByteCharge>>,
}

/// Everything admission fixed for one call, owned so execution and accounting
/// can outlive the caller's future.
struct AdmittedCall {
    /// Logical call identity.
    call_id: GatewayCallId,
    /// Verified tenant.
    tenant: DataTenantId,
    /// Verified subject.
    principal: Principal,
    /// Subject and actor pair the call's ledger entry and capture record.
    attribution: Attribution,
    /// Request that admitted the call, carried into its capture.
    request_id: RequestId,
    /// Immutable admitted configuration, shared with the tenant snapshot cache.
    snapshot: Arc<GatewayTenantSnapshot>,
    /// Price catalog revision active for analytics at admission.
    catalog: Option<Arc<wyrd_gateway::PriceCatalog>>,
    /// Operation request body.
    body: RequestJson,
    /// Route and uploaded files of an Images or Audio call.
    media: Option<MediaRequest>,
    /// Lifecycle action of a Batches call.
    batch: Option<BatchAction>,
    /// Usage bound used for budget reservation.
    usage_bound: Option<Vec<GatewayUsageAmount>>,
    /// Admission time.
    admitted_at: DateTime<Utc>,
    /// Absolute caller deadline.
    deadline: Instant,
    /// Model the caller requested.
    requested: ModelRef,
    /// Authorized Run and Card attribution, carrying the Card's UID.
    subject: Option<GatewayCallContext>,
    /// Context of the call's `gateway.call` span when the call continues a
    /// caller's trace; its captured attempt spans are children of that span.
    trace: Option<TraceContext>,
    /// The Scribe outbox slot admission reserved for the call's capture;
    /// `None` when the admitted policy captures nothing or a bound call found
    /// no free slot, whose capture is then staged unreserved. Dropping it
    /// unused returns the slot.
    capture_slot: Option<Reservation<ScribeSink>>,
    /// The call's admitted process operation, live until the call settles:
    /// its demand under pressure and the owner of the bytes it retains.
    /// Pressure may cancel the call through `cancel` while it runs.
    operation: Operation,
    /// The process memory charge of the request `body`, attributed to
    /// `operation` and returned when the call settles.
    _body_custody: ByteCharge,
}

impl AdmittedCall {
    /// Charges `memory` for a buffered `body` the call materialized and
    /// attributes the charge to the call's operation; a stream's relay
    /// charges each frame it retains instead. The answer is new memory the call would retain, so a charge
    /// memory cannot hold is refused, and the caller discards the answer.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when process memory cannot hold the
    /// buffered answer now.
    fn custody(
        &self,
        memory: &ByteLedger,
        body: &ResponseBody,
    ) -> Result<Option<ByteCharge>, WyrdError> {
        let bytes = match body {
            ResponseBody::Json(answer) => answer.capacity(),
            ResponseBody::Media(answer) => answer.bytes.len(),
            ResponseBody::Events(_) | ResponseBody::MediaStream { .. } => return Ok(None),
        };
        let mut charge = memory
            .try_charge(u64::try_from(bytes).unwrap_or(u64::MAX))
            .map_err(|_| WyrdError::ServiceUnavailable {
                message: "process memory cannot hold the gateway answer now".to_owned(),
                details: json!({ "call_id": self.call_id }),
            })?;
        charge.attribute(&self.operation);
        Ok(Some(charge))
    }

    /// Borrows the ledger's view of this call.
    fn ledger(&self) -> LedgerCall<'_> {
        LedgerCall {
            call_id: self.call_id,
            tenant: self.tenant,
            principal: &self.principal,
            attribution: self.attribution,
            snapshot: &self.snapshot,
            catalog: self.catalog.as_deref(),
            usage_bound: self.usage_bound.as_deref(),
            pricing_context: wyrd_gateway::PricingContext::from_request(
                self.batch.is_some(),
                &self.body,
            ),
            admitted_at: self.admitted_at,
        }
    }
}

impl<'a> GatewayInvocation<'a> {
    /// Borrows invocation dependencies from server state.
    #[must_use]
    pub fn new(state: &'a AppState) -> Self {
        Self {
            state,
            arrival: None,
            bound: None,
            deadline: None,
            workload: Workload::Gateway,
            suppress_payload: false,
            body: std::sync::Mutex::new(None),
        }
    }

    /// Admits the call this handle runs as `workload` work, the workload
    /// that initiated it, such as a verification's Agent model call, so it
    /// shares capacity as part of that work rather than as gateway traffic.
    #[must_use]
    pub(crate) const fn nested(mut self, workload: Workload) -> Self {
        self.workload = workload;
        self
    }

    /// Keep call accounting while excluding content from tenant capture stores.
    #[must_use]
    pub(crate) const fn without_payload(mut self) -> Self {
        self.suppress_payload = true;
        self
    }

    /// Bounds the call this handle runs by `deadline`, an instant its caller
    /// fixed before waiting for its own admission, such as a verification
    /// lane's model-call permit. Snapshot, authorization, and routing that
    /// outlive it refuse the call before the ledger is charged, and a bound
    /// call never waits for a capture slot; an admitted call's provider deadline
    /// is `deadline` itself. A ledger write already started when it passes
    /// still hands off to settlement, and the engine then refuses to start an
    /// attempt.
    #[must_use]
    pub(crate) fn bounded(mut self, deadline: Instant) -> Self {
        self.bound = Some(deadline);
        self
    }

    /// Times the call this handle runs from the arrival of the public
    /// request `clock` timed, recording its `authenticate` and `parse` phases
    /// for `operation` now that the request is decoded and validated; a
    /// request without a clock keeps phase telemetry only.
    ///
    /// The call takes the memory charge of the request body the HTTP body
    /// limit buffered, which the parsed body shares without a copy.
    /// Admission attributes it to the call's operation and the call keeps
    /// it until it settles, so the body counts once, as the call's work,
    /// however long a stream runs. A call without one, such as a nested
    /// call's serialized body, is charged its body's kept text at admission.
    #[must_use]
    pub(crate) fn parsed(
        mut self,
        clock: Option<IngressClock>,
        operation: GatewayOperation,
    ) -> Self {
        self.body = std::sync::Mutex::new(clock.as_ref().and_then(IngressClock::body));
        self.deadline = clock.as_ref().map(IngressClock::deadline);
        self.arrival = clock.map(|clock| clock.parsed(operation));
        self
    }

    /// Runs one governed call for `caller`.
    ///
    /// Authorization of the requested model precedes every other step; each
    /// candidate decision is audited standalone. Admission charges before any
    /// credential or provider work. Execution and settlement run in a task on
    /// the server's gateway tracker, so dropping this future cancels the
    /// in-flight attempt yet still settles its charges, and shutdown drain
    /// waits for that settlement.
    ///
    /// A buffered answer returns once the call is priced, in memory. A
    /// streamed answer returns as soon as the stream opens; once the relay
    /// reports the stream's end, the task settles the call and its completing
    /// attempt to that terminal outcome, time, and usage before accounting,
    /// metrics, and capture. Settlement always follows the answer and logs a
    /// failure it can no longer return.
    ///
    /// A call whose last attempt the provider refused returns that refusal's
    /// status and body rather than an error, so native callers keep provider
    /// error semantics.
    ///
    /// Once the server drains, new calls are refused before authorization.
    /// Dropping this future before the answer cancels the call; once the
    /// answer is returned, a streamed body ends with its terminal error on
    /// drain or deadline instead.
    ///
    /// # Errors
    /// A `deployment` pin restricts the plan to that deployment of the requested
    /// model; a pin no capable deployment matches refuses the call as
    /// unavailable.
    ///
    /// Returns `ServiceUnavailable` while the server drains,
    /// `GatewayInvalidRequest` for an invalid override or timeout or
    /// a request no authorized deployment can represent, the mapped
    /// permission denial for the requested model, `GatewayModelUnavailable` when no
    /// authorized capable candidate exists, the admission rejections of
    /// [`GatewayLedger::admit`], `GatewayDeadlineExceeded` on deadline expiry,
    /// `GatewayUpstreamUnavailable` when every attempt fails, and
    /// `ServiceUnavailable` on storage failure, cancellation, or drain.
    pub async fn invoke(
        &self,
        caller: &Caller,
        request: GatewayCallRequest,
    ) -> Result<GatewayCallResponse, WyrdError> {
        Ok(self
            .run(caller, request, &self.state.shutdown_token)
            .await?)
    }

    /// Runs one governed call exactly as [`Self::invoke`] does, reporting with
    /// each error whether a provider may have received the request.
    ///
    /// The invoke decision is always taken against the snapshot that routes
    /// the call, even when the caller decided earlier against an older one.
    /// The call's cancellation is a child of `cancel`, so an owner that keeps this future alive can still cancel
    /// the call and observe its dispatch evidence; `invoke` passes the server
    /// shutdown token.
    ///
    /// Every error raised before execution starts (drain, validation,
    /// authorization, snapshot, representability, admission) is undispatched.
    /// After execution the call is dispatched when any attempt is billable,
    /// and also when its task ended without answering, since its outcome is
    /// then unknown. Dropping this future after dispatch cancels the call
    /// without reporting.
    ///
    /// Every undispatched failure is counted under its stable error code, which
    /// covers drain, validation, authorization, rate-limit, and budget denials.
    ///
    /// Traced as one `gateway.call` span, tagged with the caller's request ID,
    /// whose authorization, routing,
    /// admission, execution, attempt, translation, accounting, and capture
    /// spans are its descendants. Every call closes with one terminal
    /// `outcome` and, unless it succeeded, a stable `error.code`. The
    /// execution task records the outcome of an executed call; a call refused
    /// before execution, or whose task ended without answering, is recorded
    /// here as `Cancelled` when drain or cancellation made the service
    /// unavailable and `Failed` otherwise. The code is recorded here for a
    /// returned error, or by the execution task for a non-successful call the
    /// caller received as an answer.
    ///
    /// The `gateway.call` span and its descendants are routed to the tenant
    /// under `caller`'s own pair. For a public call that is its request's
    /// pair; an agent-check call the tenant SYSTEM principal makes for a
    /// request's subject is thereby not recorded as that request.
    ///
    /// # Errors
    /// Returns every error of [`Self::invoke`] as a [`CallFailure`].
    #[tracing::instrument(
        name = "gateway.call",
        skip_all,
        fields(
            operation = operation_name(request.operation),
            request_id = %caller.request_id,
            call_id = tracing::field::Empty,
            outcome = tracing::field::Empty,
            error.code = tracing::field::Empty,
        )
    )]
    pub(crate) async fn run(
        &self,
        caller: &Caller,
        request: GatewayCallRequest,
        cancel: &CancellationToken,
    ) -> Result<GatewayCallResponse, CallFailure> {
        wyrd_telemetry::bind_operation_route(wyrd_telemetry::TenantSpanRoute {
            tenant: caller.data_tenant_id,
            attribution: caller.attribution(),
        });
        let operation = operation_name(request.operation);
        let result = self.govern(caller, request, cancel).await;
        if let Err(failure) = &result {
            let span = tracing::Span::current();
            if !failure.settled {
                span.record(
                    "outcome",
                    outcome_name(self.unsettled(&failure.error, cancel)),
                );
            }
            span.record("error.code", failure.error.code());
            if !failure.dispatched {
                metrics::counter!(
                    "wyrd_gateway_refusals_total",
                    "operation" => operation,
                    "code" => failure.error.code()
                )
                .increment(1);
            }
        }
        result
    }

    /// Terminal outcome of a call that failed with `error` before its
    /// execution task settled it: `Cancelled` when drain or cancellation made
    /// the service unavailable, and `Failed` otherwise.
    fn unsettled(&self, error: &WyrdError, cancel: &CancellationToken) -> GatewayCallOutcome {
        let stopped = matches!(error, WyrdError::ServiceUnavailable { .. })
            && (self.state.shutdown_token.is_cancelled() || cancel.is_cancelled());
        if stopped {
            GatewayCallOutcome::Cancelled
        } else {
            GatewayCallOutcome::Failed
        }
    }

    /// Runs one gateway call: admits it on the caller's task, then executes
    /// and settles it on a tracked background [`CallTask`] so accounting and
    /// capture still finish if the caller goes away.
    ///
    /// Latency: the caller waits for admission (see [`Self::admit_call`]),
    /// and the provider attempts. A stream answers when it opens. Settlement
    /// and capture never delay the answer. Dropping this future before the answer cancels the call.
    ///
    /// The call's `answer` point is recorded once the answer, or a refusal
    /// before execution, is in hand here, ready for the response body.
    ///
    /// # Errors
    /// Returns every error of [`Self::invoke`] as a [`CallFailure`]. Errors
    /// from [`Self::admit_call`] are undispatched, and a task that ends
    /// without answering is dispatched but unsettled.
    async fn govern(
        &self,
        caller: &Caller,
        request: GatewayCallRequest,
        cancel: &CancellationToken,
    ) -> Result<GatewayCallResponse, CallFailure> {
        let received = Instant::now();
        let (ingress, stream) = (request.ingress, request.stream);
        let (operation, requested) = (request.operation, request.model.clone());
        let telemetry = CallTelemetry::new(request.operation, stream, self.arrival);
        let call_cancel = cancel.child_token();
        let call_id = GatewayCallId::new_v7();
        let admitted = self
            .admit_call(caller, call_id, request, &telemetry, &call_cancel)
            .await;
        let (call, plan, admission) = match admitted {
            Ok(admitted) => admitted,
            Err(failure) => {
                let outcome = self.unsettled(&failure.error, cancel);
                telemetry.answered(outcome, Duration::ZERO);
                if outcome == GatewayCallOutcome::Cancelled {
                    return Err(failure);
                }
                self.record_refusal(Refusal {
                    caller,
                    call_id,
                    operation,
                    ingress,
                    stream,
                    requested,
                    received,
                    error: &failure.error,
                });
                return Err(failure);
            }
        };
        let cancel_on_drop = call_cancel.clone().drop_guard();
        let (head, answer) = oneshot::channel();
        let spawned = Instant::now();
        telemetry.wait(Wait::Admission, spawned.duration_since(received));
        let task = CallTask {
            state: self.state.clone(),
            call,
            plan,
            admission,
            ingress,
            stream,
            received,
            telemetry,
            spawned,
            call_span: tracing::Span::current(),
            cancel: call_cancel,
        };
        // Each poll of the call's task, where it prepares, translates and
        // decodes, runs on a shared CPU lane as the call's work; a poll that
        // waits on the provider, admission or capture returns its lane.
        let context = task.call.operation.context();
        self.state.gateway.tasks().spawn(
            self.state.resources.workloads().lanes().laned(
                context,
                task.run(head)
                    .instrument(tracing::info_span!("gateway.execute")),
            ),
        );
        let Answer {
            result,
            dispatched,
            outcome,
            upstream,
            sent,
        } = match answer.await {
            Ok(answer) => answer,
            Err(error) => {
                let error = unavailable(error);
                telemetry.answered(self.unsettled(&error, cancel), Duration::ZERO);
                return Err(CallFailure {
                    error,
                    dispatched: true,
                    settled: false,
                });
            }
        };
        telemetry.wait(Wait::Resume, sent.elapsed());
        telemetry.answered(outcome, upstream);
        // The answer reached the caller: a stream now ends on drain, deadline,
        // or its own drop rather than when this future returns.
        cancel_on_drop.disarm();
        result.map_err(|error| CallFailure {
            error,
            dispatched,
            settled: true,
        })
    }

    /// Checks, authorizes, routes, and reserves one call before any provider
    /// sees it.
    ///
    /// Latency: on the request path, with no Postgres wait. The tenant
    /// snapshot is served from the process cache, and [`Self::admit`]
    /// charges process memory. A standalone call whose policy captures
    /// payloads first waits for a Scribe outbox capture slot
    /// ([`Self::capture_slot`]), which is immediate unless the outbox is full;
    /// a [bound](Self::bounded) call takes a free slot without waiting, else
    /// its capture is staged unreserved and may be shed, so capture capacity
    /// never delays it. A call recording metadata alone reserves no slot and
    /// never waits: its row is staged unreserved and, under saturation, shed
    /// and counted as lost. Every invoke-decision audit, here and per fallback
    /// model in [`Self::route`], is staged on the process audit outbox and is
    /// not a request-path round trip.
    ///
    /// Before any reservation the call is admitted as a process operation of
    /// its workload and tenant, waiting while process pressure pauses that
    /// work; pressure may later cancel the call through `cancel`.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` while the server drains or before the
    /// tenant's snapshot is cached (queueing its background load),
    /// `GatewayInvalidRequest` for an invalid fallback override or
    /// out-of-range timeout, the mapped permission denial of the requested
    /// model, `GatewayDeadlineExceeded` when a [bound](Self::bounded) passes
    /// before [`Self::admit`] starts or process pressure stays paused past
    /// the call's deadline, and every error of [`Self::route`],
    /// [`Self::capture_slot`], and [`Self::admit`]. Every one is undispatched.
    ///
    /// The snapshot, authorize, route, and admit phases are recorded on
    /// `telemetry` as each completes.
    async fn admit_call(
        &self,
        caller: &Caller,
        call_id: GatewayCallId,
        mut request: GatewayCallRequest,
        telemetry: &CallTelemetry,
        cancel: &CancellationToken,
    ) -> Result<(AdmittedCall, CallPlan, Admission), CallFailure> {
        tracing::Span::current().record("call_id", tracing::field::display(call_id.as_uuid()));
        if self.state.shutdown_token.is_cancelled() {
            return Err(WyrdError::ServiceUnavailable {
                message: "the server is draining and admits no new gateway call".to_owned(),
                details: json!({}),
            }
            .into());
        }
        if let Some(fallback) = &request.fallback {
            fallback
                .validate_for(&request.model)
                .map_err(invalid_request)?;
        }
        TimeDelta::from_std(request.timeout).map_err(|_| {
            invalid_request(GatewayContractError::new("timeout", "is out of range"))
        })?;
        let tenant = caller.data_tenant_id;
        // One deadline bounds the call from before its preparation: the
        // caller's bound, else its ingress deadline, else its timeout from now.
        let deadline = self
            .bound
            .or(self.deadline)
            .unwrap_or_else(|| Instant::now() + request.timeout);
        let prepared = async {
            let started = std::time::Instant::now();
            let snapshot = GatewayAdministration::new(self.state)
                .snapshot(tenant)
                .await?;
            let snapshot =
                if self.suppress_payload && snapshot.capture.mode == GatewayCaptureMode::Payload {
                    let mut snapshot = (*snapshot).clone();
                    snapshot.capture.mode = GatewayCaptureMode::Metadata;
                    snapshot.capture.payload_fields.clear();
                    Arc::new(snapshot)
                } else {
                    snapshot
                };
            telemetry.since(Phase::Snapshot, started);
            let started = std::time::Instant::now();
            self.decide(caller, OPERATION, &request.model, &snapshot)
                .map_err(permission_deny_reason_to_wyrd)?;
            self.admit_resources(tenant, &request, &snapshot).await?;
            // A caller's own call is owned by its verified workload root; a
            // server-derived context already names its accepted owner.
            let subject = Some(match request.subject.take() {
                Some(GatewayCallAttribution::Resolved(context)) => context,
                requested => GatewayCallContext {
                    workload_card_uid: wyrd_runtime::owning_root(
                        &caller.principal,
                        &caller.delegation_chain,
                    )
                    .cloned(),
                    ..match requested {
                        Some(GatewayCallAttribution::Requested(context)) => {
                            self.attribute(caller, context).await?
                        }
                        _ => GatewayCallContext::default(),
                    }
                },
            });
            telemetry.since(Phase::Authorize, started);
            // A call continuing a caller's trace parents its captured attempts on
            // this `gateway.call` span; an untraced call keeps its own trace.
            let trace = wyrd_telemetry::continued_context();

            let started = std::time::Instant::now();
            let plan = self.route(caller, &request, &snapshot, call_id).await?;
            telemetry.since(Phase::Route, started);
            Ok::<_, CallFailure>((snapshot, subject, trace, plan))
        };
        // The deadline covers this reversible preparation, which a refusal
        // abandons before anything is charged.
        let (snapshot, subject, trace, mut plan) = tokio::time::timeout_at(deadline, prepared)
            .await
            .map_err(|_| expired(call_id))??;

        // Admission is the capture-slot wait and the ledger decision. A
        // bound call, a verification lane's, never waits for capture
        // capacity: it takes a free slot or stages its capture unreserved.
        let started = std::time::Instant::now();
        // Process pressure pauses the call before it holds any reservation;
        // it registers as demand of its workload and tenant meanwhile.
        let operation = tokio::time::timeout_at(
            deadline,
            self.state.resources.workloads().admit(
                self.workload,
                Some(tenant),
                Some(cancel.clone()),
            ),
        )
        .await
        .map_err(|_| expired(call_id))?;
        telemetry.wait(Wait::Pressure, started.elapsed());
        let handed = self
            .body
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // ponytail: a body held only as a decoded tree, never kept as text,
        // is uncharged; every nested caller serializes its body to text.
        let mut body_custody = handed.unwrap_or_else(|| {
            let kept = request.body.text().map_or(0, <[u8]>::len);
            self.state
                .resources
                .memory()
                .charge_infallible(u64::try_from(kept).unwrap_or(u64::MAX))
        });
        body_custody.attribute(&operation);
        let capture_slot = if snapshot.capture.mode != GatewayCaptureMode::Payload {
            None
        } else if self.bound.is_some() {
            self.state.bifrost.scribe_outbox().reserve(1).ok()
        } else {
            let waiting = std::time::Instant::now();
            let slot = self.capture_slot(deadline).await?;
            telemetry.wait(Wait::CaptureSlot, waiting.elapsed());
            Some(slot)
        };

        let admitted_at = Utc::now();
        let mut call = AdmittedCall {
            call_id,
            tenant,
            principal: caller.principal.clone(),
            attribution: caller.attribution(),
            request_id: caller.request_id.clone(),
            snapshot,
            catalog: self.state.gateway.catalogs().active(),
            body: request.body,
            media: request.media,
            batch: request.batch,
            usage_bound: request.usage_bound,
            admitted_at,
            deadline,
            requested: request.model,
            subject,
            trace,
            capture_slot,
            operation,
            _body_custody: body_custody,
        };
        if deadline <= Instant::now() {
            return Err(expired(call_id).into());
        }
        let admission = self.admit(&mut call, &mut plan).await?;
        telemetry.since(Phase::Admit, started);
        Ok((call, plan, admission))
    }

    /// Admits a standalone call's new work against the tenant's resource
    /// budgets before anything is charged or dispatched: its call record is
    /// Bifrost ingress, and a payload capture also stores a standalone object.
    ///
    /// A nested call belongs to work its initiator already admitted, and a
    /// batch retrieval, cancellation or file read or deletion starts no new
    /// work, so neither is checked. Fallback candidates share the tenant's
    /// budgets, so one check covers every candidate.
    ///
    /// # Errors
    /// Returns `WYRD_USAGE_429_BUDGET_EXCEEDED` for an exhausted explicit
    /// `reject` budget, and `ServiceUnavailable` when the policy cannot be
    /// read.
    async fn admit_resources(
        &self,
        tenant: DataTenantId,
        request: &GatewayCallRequest,
        snapshot: &GatewayTenantSnapshot,
    ) -> Result<(), WyrdError> {
        let new_work = request.batch.as_ref().is_none_or(|action| {
            matches!(
                action,
                BatchAction::UploadFile { .. } | BatchAction::CreateBatch
            )
        });
        if self.workload != Workload::Gateway || !new_work {
            return Ok(());
        }
        let resources: &[BudgetedResource] = if snapshot.capture.mode == GatewayCaptureMode::Payload
        {
            &[
                BudgetedResource::BifrostIngress,
                BudgetedResource::ObjectStorage,
            ]
        } else {
            &[BudgetedResource::BifrostIngress]
        };
        self.state.admit(tenant, resources).await
    }

    /// Reserves one Scribe outbox slot for a capturing call's capture,
    /// waiting while the outbox is full.
    ///
    /// This is the call's capture backpressure: a reserved capture is never
    /// shed, so a full outbox slows admission instead. Waiting calls are
    /// admitted in arrival order as Scribe writes free capacity, until
    /// `deadline`.
    ///
    /// # Errors
    /// Returns `GatewayCaptureStagingFull` with `retry_after_seconds` when no
    /// slot is admitted before `deadline`; nothing was charged or dispatched.
    async fn capture_slot(&self, deadline: Instant) -> Result<Reservation<ScribeSink>, WyrdError> {
        let outbox = self.state.bifrost.scribe_outbox();
        outbox
            .reserve_until(1, deadline.into_std())
            .await
            .map_err(|full| {
                tracing::warn!(
                    outbox = full.outbox,
                    admitted = full.admitted,
                    limit = full.limit,
                    unit = full.unit,
                    "gateway call refused: no capture slot before its deadline"
                );
                WyrdError::GatewayCaptureStagingFull {
                    message: "this server had no gateway capture staging capacity before the call's deadline".to_owned(),
                    details: json!({ "retry_after_seconds": CAPTURE_RETRY_AFTER_SECONDS }),
                }
            })
    }

    /// Plans the candidate routes of one call inside a `gateway.route` span.
    ///
    /// Builds the fallback plan from the admitted `snapshot`, applies a pinned
    /// deployment, binds an Agent call's requested deployment to its Prompt
    /// provider's compatible adapters, authorizes every fallback model other
    /// than the requested one, and keeps only candidates that can represent
    /// the request.
    ///
    /// # Errors
    /// Returns `GatewayInvalidRequest` naming `model` when an Agent call's
    /// requested deployment uses an adapter its Prompt provider is not
    /// compatible with, `GatewayInvalidRequest` when no authorized candidate can
    /// represent the request, and `GatewayModelUnavailable` when no authorized
    /// candidate remains. An authorization decision returns no error of its
    /// own: its audit is staged off the request path, so a failed append is
    /// logged and counted rather than surfaced here.
    #[tracing::instrument(name = "gateway.route", level = "debug", skip_all)]
    async fn route(
        &self,
        caller: &Caller,
        request: &GatewayCallRequest,
        snapshot: &GatewayTenantSnapshot,
        call_id: GatewayCallId,
    ) -> Result<CallPlan, CallFailure> {
        let mut plan = CallPlan::new(
            snapshot,
            call_id,
            request.operation,
            request.model.clone(),
            request.fallback.as_ref(),
        );
        if let Some(deployment) = &request.deployment {
            plan.pin(deployment);
        }
        if let Some(provider) = &request.prompt_provider {
            plan.require_compatible_initial(provider)
                .map_err(|error| CallFailure::from(unsupported_request(&error)))?;
        }
        let mut denied = Vec::new();
        for candidate in &plan.candidates {
            if candidate.model != request.model
                && self
                    .decide(caller, OPERATION, &candidate.model, snapshot)
                    .is_err()
            {
                denied.push(candidate.model.clone());
            }
        }
        plan.retain(|model| !denied.contains(model));
        let unsupported = plan
            .retain_representable(
                request.ingress,
                request.stream,
                &request.body,
                request.media.as_ref(),
            )
            .err();
        if plan.candidates.is_empty() {
            return Err(CallFailure::from(match unsupported {
                Some(error) => unsupported_request(&error),
                None => WyrdError::GatewayModelUnavailable {
                    message: "no authorized deployment serves the requested operation".to_owned(),
                    details: json!({}),
                },
            }));
        }
        Ok(plan)
    }

    /// Maps a terminal `execution` of `call` to the caller's answer.
    ///
    /// # Errors
    /// Returns `GatewayDeadlineExceeded` for a timed-out call,
    /// `ServiceUnavailable` for a cancelled call, a refusal body that cannot
    /// be serialized, or a buffered answer process memory cannot hold,
    /// `ServiceUnavailable` when no attempt reached a provider because a
    /// managed secret awaits preparation after a key-service outage, and
    /// `GatewayUpstreamUnavailable` when no attempt otherwise completed.
    fn respond(
        call: &AdmittedCall,
        execution: CallExecution,
        memory: &ByteLedger,
    ) -> Result<GatewayCallResponse, WyrdError> {
        let call_id = call.call_id;
        let (last_model, deployment) = execution
            .attempts
            .last()
            .map(|attempt| (attempt.model.clone(), attempt.deployment.clone()))
            .unzip();
        match (
            execution.outcome,
            execution.response,
            execution.resolved,
            execution.refusal,
        ) {
            (GatewayCallOutcome::Succeeded, Some(body), Some(resolved), _) => {
                Ok(GatewayCallResponse {
                    call_id,
                    requested: call.requested.clone(),
                    resolved,
                    deployment,
                    status: 200,
                    custody: call.custody(memory, &body)?,
                    body,
                })
            }
            (GatewayCallOutcome::Failed, _, _, Some(refusal)) => {
                let body =
                    ResponseBody::Json(to_raw_value(&refusal.body).map_err(unavailable)?.into());
                Ok(GatewayCallResponse {
                    call_id,
                    resolved: last_model.unwrap_or_else(|| call.requested.clone()),
                    requested: call.requested.clone(),
                    deployment,
                    status: refusal.status,
                    custody: call.custody(memory, &body)?,
                    body,
                })
            }
            (GatewayCallOutcome::TimedOut, ..) => Err(WyrdError::GatewayDeadlineExceeded {
                message: "the gateway call exceeded its deadline".to_owned(),
                details: json!({ "call_id": call_id }),
            }),
            (GatewayCallOutcome::Cancelled, ..) => Err(WyrdError::ServiceUnavailable {
                message: "the gateway call was cancelled".to_owned(),
                details: json!({ "call_id": call_id }),
            }),
            (GatewayCallOutcome::Failed, ..) if execution.credential_pending => {
                Err(WyrdError::ServiceUnavailable {
                    message: "gateway managed secret preparation is unavailable".to_owned(),
                    details: json!({ "call_id": call_id, "resource": "credential" }),
                })
            }
            _ => Err(WyrdError::GatewayUpstreamUnavailable {
                message: "no provider attempt completed the gateway call".to_owned(),
                details: json!({ "call_id": call_id }),
            }),
        }
    }

    /// Lists the exact models configured for the caller's tenant that the
    /// caller may invoke, sorted by projection.
    ///
    /// Every distinct deployment model is checked against invoke permission
    /// and each decision is audited under `gateway.models.list`; a denied
    /// model is omitted rather than refused.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` while the server drains or when the tenant
    /// snapshot cannot be loaded.
    pub async fn models(&self, caller: &Caller) -> Result<Vec<ModelRef>, WyrdError> {
        if self.state.shutdown_token.is_cancelled() {
            return Err(WyrdError::ServiceUnavailable {
                message: "the server is draining and admits no new gateway call".to_owned(),
                details: json!({}),
            });
        }
        let snapshot = GatewayAdministration::new(self.state)
            .snapshot(caller.data_tenant_id)
            .await?;
        let listed: BTreeSet<ModelRef> = snapshot
            .deployments
            .iter()
            .flat_map(|deployment| {
                deployment.models.iter().flatten().map(|model| ModelRef {
                    deployment: deployment.name.clone(),
                    model: model.clone(),
                })
            })
            .collect();
        Ok(listed
            .into_iter()
            .filter(|model| {
                self.decide(caller, "gateway.models.list", model, &snapshot)
                    .is_ok()
            })
            .collect())
    }

    /// Checks invoke permission for exactly `model` and stages the decision
    /// under the audited `operation`.
    ///
    /// A `granted` deployment in `snapshot` additionally requires a grant
    /// scoped to its deployment or exact address, so an `all` grant reaches
    /// only `open` deployments. An address whose deployment `snapshot` lacks
    /// is decided as open and later fails as unavailable.
    ///
    /// Returns the verdict; the caller decides whether a denial refuses the
    /// call (requested model), only skips a candidate (fallback), or hides the
    /// model from a listing. The decision row is staged on the process audit
    /// outbox, so no invocation waits on Postgres to record its own decision; a
    /// failed commit is logged, counted under
    /// `outbox_write_failures_total{outbox="audit"}`, and retried, and an
    /// abrupt process loss may drop decisions that had not yet committed.
    ///
    /// # Errors
    /// Returns the deny reason when `caller` may not invoke `model`.
    #[tracing::instrument(
        name = "gateway.authorize",
        level = "debug",
        skip_all,
        fields(operation)
    )]
    pub(crate) fn decide(
        &self,
        caller: &Caller,
        operation: &str,
        model: &ModelRef,
        snapshot: &GatewayTenantSnapshot,
    ) -> Result<(), PermissionDenyReason> {
        let permission = Permission::gateway_invoke(GatewayAccess::Model {
            deployment: model.deployment.clone(),
            model: model.model.clone(),
        });
        let granted = snapshot
            .deployment(&model.deployment)
            .is_some_and(|deployment| deployment.access == DeploymentAccess::Granted);
        let verdict = self
            .state
            .auth
            .permission_check
            .check(&caller.principal, &permission)
            .into_result()
            .and_then(|()| {
                if granted
                    && !caller
                        .principal
                        .effective_permissions
                        .contains_object_scoped(&permission)
                {
                    Err(PermissionDenyReason::Rbac {
                        required: Box::new(permission.clone()),
                        principal: caller.principal.id,
                    })
                } else {
                    Ok(())
                }
            });
        let outcome = if verdict.is_ok() {
            AuditOutcome::Allowed
        } else {
            AuditOutcome::Denied
        };
        let resource = format!("gateway_model:{model}");
        let event = audit::audit_event(
            caller,
            operation,
            &resource,
            &permission.to_string(),
            outcome,
        );
        self.state
            .bifrost
            .scribe_outbox()
            .stage(caller.data_tenant_id, event);
        verdict
    }

    /// Authorizes the Card UID `subject` attributes a call to, when it names
    /// one; a Run alone needs no authorization.
    ///
    /// A scoped caller attributes only to a UID its signed scope carries; a
    /// rootless unrestricted caller may attribute to any registered
    /// observation-target Card of its tenant, read from the registry; a
    /// rootless family-restricted caller attributes to none. Runs before
    /// routing, so a refusal reaches no provider.
    ///
    /// # Errors
    /// Returns `CardScopeDenied` for a UID outside the signed scope or, for an
    /// unbound caller, one naming no registered observation-target Card,
    /// `WorkloadContextRequired` for a rootless restricted caller, and
    /// `ServiceUnavailable` when the registry cannot be read.
    async fn attribute(
        &self,
        caller: &Caller,
        subject: GatewayCallContext,
    ) -> Result<GatewayCallContext, WyrdError> {
        let Some(card_uid) = &subject.subject_card_uid else {
            return Ok(subject);
        };
        let authorized = match caller.principal.card_attribution() {
            CardAttribution::Scoped(scope) => scope.contains(card_uid),
            CardAttribution::RootRequired(_) => {
                return Err(WyrdError::workload_context_required(
                    "the caller is restricted to one workload family and selected no root",
                ));
            }
            CardAttribution::AnyRegistered => {
                self.is_observation_target(caller.data_tenant_id, card_uid)
                    .await?
            }
        };
        if !authorized {
            return Err(BifrostError::CardScopeDenied.into());
        }
        Ok(subject)
    }

    /// Whether `uid` names a registered observation-target Card in `tenant`.
    ///
    /// # Errors
    /// Returns `ServiceUnavailable` when the registry cannot be read.
    async fn is_observation_target(
        &self,
        tenant: DataTenantId,
        uid: &CardUid,
    ) -> Result<bool, WyrdError> {
        Ok(self
            .state
            .gateway
            .snapshots()
            .card_kind(self.state.postgres.wyrd(), tenant, uid)
            .await?
            .is_some_and(|kind| kind.is_observation_target()))
    }

    /// Admits `call` against its limits and budgets.
    ///
    /// Decides in memory against this server's quota usage. When a covering
    /// limit or budget needs the tenant's shared usage view and it is not
    /// loaded or stale, waits within the call's deadline for the one
    /// read-through [`GatewayUsage::ready`] shares, then decides again at a
    /// fresh admission time, so a waited call charges the window and period
    /// it is admitted in.
    ///
    /// # Errors
    /// Returns the admission rejections of [`GatewayLedger::admit`], the
    /// storage error of a failed read-through, and `GatewayDeadlineExceeded`
    /// when the deadline passes while waiting; a rejection charges nothing.
    #[tracing::instrument(name = "gateway.admit", level = "debug", skip_all)]
    async fn admit(
        &self,
        call: &mut AdmittedCall,
        plan: &mut CallPlan,
    ) -> Result<Admission, WyrdError> {
        let usage = self.state.gateway.usage();
        loop {
            if let Some(admission) = GatewayLedger::new(usage).admit(&call.ledger(), plan)? {
                return Ok(admission);
            }
            tokio::time::timeout_at(
                call.deadline,
                usage.ready(self.state.postgres.wyrd(), call.tenant),
            )
            .await
            .map_err(|_| expired(call.call_id))??;
            call.admitted_at = Utc::now();
        }
    }

    /// Terminal facts of `task`'s `execution`, recorded under every capture
    /// policy; `task` supplies the admitted call, ingress dialect, and stream
    /// flag, and `timing` is the call's measured phase and content timing.
    ///
    /// Only a selected response is kept: the adapter's
    /// credential-free projection taken from `execution`, either JSON or
    /// streamed text kept inline, or media bytes (buffered or generated
    /// speech) as a typed object reference whose bytes are collected for
    /// persistence before publication; or a provider refusal, already
    /// scrubbed. Selected buffered or streamed content without a projection,
    /// because it did not decode, exceeded the capture ceiling, or held the
    /// credential, carries [`CaptureDrop::Payload`]. The terminal time is the completing
    /// attempt's. The outcome and error code start as `execution`'s; a
    /// buffered call whose accounting then fails overrides both with its
    /// settled failure. Request content is resolved later by
    /// [`Self::capture`], after the caller has its answer. `custody` is
    /// the charge of a streamed response capture's content, which the facts
    /// carry until the outbox takes it over.
    fn facts(
        task: &CallTask,
        operation: GatewayOperation,
        execution: &mut CallExecution,
        entries: Option<&[GatewayAccountingEntryV1]>,
        custody: Option<ByteCharge>,
        timing: GatewayCallTimingV1,
    ) -> CallFacts {
        let (call, ingress, stream) = (&task.call, task.ingress, task.stream);
        let policy = &call.snapshot.capture;
        let mut objects = PayloadObjects::default();
        let response = if selects(policy, GatewayPayloadField::Response) {
            match (
                execution.capture.take(),
                &execution.response,
                &execution.refusal,
            ) {
                (Some(ResponseCapture::Json(content)), ..) => Ok(Some(content)),
                (Some(ResponseCapture::Media(answer)), ..) => Ok(Some(
                    objects.reference(&answer.content_type, answer.bytes.into()),
                )),
                (None, None, Some(refusal)) => Ok(Some(refusal.body.clone())),
                (None, Some(ResponseBody::Json(_) | ResponseBody::Media(_)), _) => {
                    Err(CaptureDrop::Payload)
                }
                (None, None, None) if stream && execution.resolved.is_some() => {
                    Err(CaptureDrop::Payload)
                }
                _ => Ok(None),
            }
        } else {
            Ok(None)
        };
        CallFacts {
            call_id: call.call_id,
            tenant: call.tenant,
            attribution: call.attribution,
            request_id: call.request_id.clone(),
            operation,
            ingress,
            streaming: stream,
            requested: call.requested.clone(),
            resolved: execution.resolved.clone(),
            started_at: call.admitted_at,
            terminal_at: execution
                .attempts
                .last()
                .map_or_else(Utc::now, |attempt| attempt.terminal_at),
            outcome: execution.outcome,
            error_code: error_code(execution.outcome),
            refused: false,
            timing,
            attempts: execution.attempts.clone(),
            entries: entries.map(<[_]>::to_vec).unwrap_or_default(),
            budget: None,
            policy: policy.clone(),
            subject: call.subject.clone(),
            trace: call.trace.clone(),
            request: None,
            response,
            objects,
            custody,
        }
    }

    /// Projects the record of one terminal call and stages it on the
    /// process Scribe outbox.
    ///
    /// Runs after the caller has its answer; every outcome is counted by
    /// [`record`] and in the tenant's recording health. Request-content
    /// resolution and object get, put, and read-back are bounded by the
    /// admitted call's absolute deadline, so a hung dependency cannot hold
    /// facts, object bytes, or this task past the call; payload work that
    /// fails or is still running when it passes drops only the payload,
    /// releasing what it held, and the row is still staged with both payload
    /// columns null. Staging never waits: it spends the slot admission
    /// reserved for a payload-capturing call, which is never shed, or stages
    /// unreserved, and the outbox owns encoding and delivery. `body` is the
    /// call's request body, moved in so capture redacts and encodes it
    /// without a copy.
    async fn capture(
        state: &AppState,
        call: &AdmittedCall,
        body: RequestJson,
        mut facts: CallFacts,
    ) {
        let tenant = call.tenant;
        let work = async {
            let mut unavailable = None;
            if selects(&facts.policy, GatewayPayloadField::Request) {
                let content =
                    request_content(body.into_tree(), call.media.as_ref(), &mut facts.objects);
                match tokio::time::timeout_at(call.deadline, content).await {
                    Ok(Ok(content)) => facts.request = Some(content),
                    Ok(Err(_)) => unavailable = Some(CaptureDrop::Payload),
                    Err(_) => unavailable = Some(CaptureDrop::Unavailable),
                }
            }
            let mut capture = CallCapture::from_facts(facts)?;
            if let Some(drop) = unavailable {
                capture.drop_payload(drop);
            }
            match tokio::time::timeout_at(call.deadline, capture.persist(state)).await {
                Ok(Ok(())) => {}
                Ok(Err(drop)) => capture.drop_payload(drop),
                Err(_) => capture.drop_payload(CaptureDrop::Unavailable),
            }
            Ok(capture)
        }
        .instrument(tracing::debug_span!("gateway.capture"));
        let result = match work.await {
            Ok(mut capture) => {
                let payload = capture.payload_drop();
                let staged = match (&call.capture_slot, capture.take_custody()) {
                    (Some(slot), Some(custody)) => {
                        slot.stage_charged(tenant, capture, custody);
                        true
                    }
                    (Some(slot), None) => {
                        slot.stage(tenant, capture);
                        true
                    }
                    // The unreserved outbox charges the record itself; the
                    // content's charge returns only once it has.
                    (None, custody) => {
                        let staged = state.bifrost.scribe_outbox().stage(tenant, capture);
                        drop(custody);
                        staged
                    }
                };
                if staged {
                    payload.map_or(Ok(()), Err)
                } else {
                    Err(CaptureDrop::Shed)
                }
            }
            Err(drop) => Err(drop),
        };
        record(state.gateway.recorder(), tenant, call.call_id, result);
    }

    /// Records an authenticated call refused before execution as one
    /// metadata row: refused, failed, with the refusal's stable error code
    /// and no attempts.
    ///
    /// Only a refusal of a tenant whose snapshot is cached is recorded, so a
    /// cold snapshot's `ServiceUnavailable` is not, and recording never loads
    /// one. A warm tenant's enforcement refusal is, including the 503 of
    /// unusable shared usage; drain and caller cancellation are not refusals
    /// and never reach here. The row is staged unreserved without waiting, so
    /// recording never delays the refusal; a shed row is counted as lost.
    fn record_refusal(&self, refusal: Refusal<'_>) {
        let tenant = refusal.caller.data_tenant_id;
        let Some(snapshot) = self.state.gateway.snapshots().cached(tenant) else {
            return;
        };
        let now = Utc::now();
        let facts = CallFacts {
            call_id: refusal.call_id,
            tenant,
            attribution: refusal.caller.attribution(),
            request_id: refusal.caller.request_id.clone(),
            operation: refusal.operation,
            ingress: refusal.ingress,
            streaming: refusal.stream,
            requested: refusal.requested,
            resolved: None,
            started_at: now,
            terminal_at: now,
            outcome: GatewayCallOutcome::Failed,
            error_code: Some(refusal.error.code().to_owned()),
            refused: true,
            timing: GatewayCallTimingV1 {
                admission_ms: Some(millis(refusal.received.elapsed())),
                ..GatewayCallTimingV1::default()
            },
            attempts: Vec::new(),
            entries: Vec::new(),
            budget: None,
            policy: snapshot.capture.clone(),
            subject: None,
            trace: wyrd_telemetry::continued_context(),
            request: None,
            response: Ok(None),
            objects: PayloadObjects::default(),
            custody: None,
        };
        let result = CallCapture::from_facts(facts).and_then(|capture| {
            if self.state.bifrost.scribe_outbox().stage(tenant, capture) {
                Ok(())
            } else {
                Err(CaptureDrop::Shed)
            }
        });
        record(
            self.state.gateway.recorder(),
            tenant,
            refusal.call_id,
            result,
        );
    }

    /// Records the terminal request, attempt, routing, usage, and cost
    /// metrics of one call under closed labels only.
    ///
    /// Request count and duration carry the settled logical-call `outcome`,
    /// which differs from `execution.outcome` when accounting failed after a
    /// completed attempt; attempt and routing metrics keep the provider's
    /// outcome from `execution`.
    ///
    /// Token usage is counted only for the standard `input_tokens` and
    /// `output_tokens` dimensions, and cost only when the ledger priced the
    /// call, so unknown values are never reported as zero.
    fn observe(
        operation: GatewayOperation,
        received: Instant,
        outcome: GatewayCallOutcome,
        execution: &CallExecution,
        entries: Option<&[GatewayAccountingEntryV1]>,
    ) {
        let operation = operation_name(operation);
        let outcome = outcome_name(outcome);
        metrics::counter!("wyrd_gateway_requests_total", "operation" => operation, "outcome" => outcome)
            .increment(1);
        metrics::histogram!(GATEWAY_REQUEST_DURATION_SECONDS, "operation" => operation, "outcome" => outcome)
            .record(received.elapsed().as_secs_f64());
        for attempt in &execution.attempts {
            let outcome = outcome_name(attempt.outcome);
            metrics::counter!("wyrd_gateway_attempts_total", "operation" => operation, "outcome" => outcome)
                .increment(1);
            let seconds = (attempt.terminal_at - attempt.started_at)
                .to_std()
                .map_or(0.0, |elapsed| elapsed.as_secs_f64());
            metrics::histogram!(GATEWAY_ATTEMPT_DURATION_SECONDS, "operation" => operation, "outcome" => outcome)
                .record(seconds);
        }
        let routing = match execution.outcome {
            GatewayCallOutcome::Succeeded if execution.attempts.len() <= 1 => "primary",
            GatewayCallOutcome::Succeeded => "fallback",
            GatewayCallOutcome::Failed => "exhausted",
            GatewayCallOutcome::Cancelled | GatewayCallOutcome::TimedOut => "interrupted",
        };
        metrics::counter!("wyrd_gateway_routing_total", "result" => routing).increment(1);
        let Some(GatewayAccountingEntryV1::CallAccounted {
            normalized_usage,
            cost,
            currency,
            ..
        }) = entries.and_then(<[_]>::last)
        else {
            return;
        };
        for amount in normalized_usage.iter().flatten() {
            let direction = match (amount.dimension.as_str(), amount.unit.as_str()) {
                ("input_tokens", "tokens") => "input",
                ("output_tokens", "tokens") => "output",
                _ => continue,
            };
            if let Ok(tokens) = amount.quantity.as_str().parse::<u64>() {
                metrics::counter!("wyrd_gateway_tokens_total", "operation" => operation, "direction" => direction)
                    .increment(tokens);
            }
        }
        if let (Some(cost), Some(currency)) = (cost, currency)
            && let Ok(value) = cost.as_str().parse::<f64>()
        {
            metrics::histogram!("wyrd_gateway_call_cost", "currency" => currency.as_str().to_owned())
                .record(value);
        }
    }
}

/// An authenticated call refused before execution, as
/// [`GatewayInvocation::record_refusal`] records it.
struct Refusal<'a> {
    /// Verified caller.
    caller: &'a Caller,
    /// The call's identity.
    call_id: GatewayCallId,
    /// Requested operation.
    operation: GatewayOperation,
    /// Dialect the caller spoke.
    ingress: IngressDialect,
    /// Whether the caller asked for a stream.
    stream: bool,
    /// Model the caller requested.
    requested: ModelRef,
    /// Receipt time.
    received: Instant,
    /// The refusal the caller receives.
    error: &'a WyrdError,
}

/// Whole milliseconds of `elapsed`, saturating.
fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// The caller's answer as the execution task hands it over.
struct Answer {
    /// The answer, or the error the caller receives.
    result: Result<GatewayCallResponse, WyrdError>,
    /// Whether any attempt was billable.
    dispatched: bool,
    /// The settled outcome of a buffered call, or the outcome of an opened
    /// stream's head, for the `answer` telemetry point.
    outcome: GatewayCallOutcome,
    /// Provider exchange time the call waited on before this answer.
    upstream: Duration,
    /// When the execution task sent this answer.
    sent: Instant,
}

/// Execution of one admitted call on a tracked `gateway_tasks` task.
///
/// It owns everything the call needs, so accounting and capture finish even
/// if the caller drops. The shutdown drain waits for it.
struct CallTask {
    /// Server state for the engine, ledger, and capture.
    state: AppState,
    /// Admitted call.
    call: AdmittedCall,
    /// Candidate routes admission reserved.
    plan: CallPlan,
    /// Reservations that accounting settles.
    admission: Admission,
    /// Dialect the caller spoke.
    ingress: IngressDialect,
    /// Whether the caller asked for a stream.
    stream: bool,
    /// Receipt time, for queue delay and request duration.
    received: Instant,
    /// The call's phase and handoff telemetry.
    telemetry: CallTelemetry,
    /// When the caller's task spawned this task, after admission.
    spawned: Instant,
    /// The caller's `gateway.call` span, which receives the settled outcome.
    call_span: tracing::Span,
    /// Call cancellation, fired if the caller drops before the answer.
    cancel: CancellationToken,
}

impl CallTask {
    /// Runs the provider attempts, then settles the call as a buffered answer
    /// or an opened stream, sending the answer on `head`.
    ///
    /// Latency: provider attempts are the dominant wait on the request path.
    /// One active-call gauge unit is held until settlement ends.
    async fn run(self, head: oneshot::Sender<Answer>) {
        self.telemetry.wait(Wait::Dispatch, self.spawned.elapsed());
        let _active = ActiveCall::begin();
        metrics::histogram!(
            GATEWAY_QUEUE_DELAY_SECONDS,
            "operation" => operation_name(self.plan.operation)
        )
        .record(self.received.elapsed().as_secs_f64());
        // A relayed stream charges the frames it retains to the call.
        let mut memory = self.state.resources.memory().empty_charge();
        memory.attribute(&self.call.operation);
        let executing = Instant::now();
        let mut execution = self
            .state
            .gateway
            .engine()
            .execute(CallInput {
                tenant: self.call.tenant,
                snapshot: &self.call.snapshot,
                plan: &self.plan,
                body: &self.call.body,
                ingress: self.ingress,
                media: self.call.media.as_ref(),
                batch: self.call.batch.as_ref(),
                stream: self.stream,
                capture: selects(&self.call.snapshot.capture, GatewayPayloadField::Response),
                deadline: self.call.deadline,
                cancel: &self.cancel,
                memory: &memory,
            })
            .await;
        self.telemetry.wait(Wait::Execute, executing.elapsed());
        if !execution.attempts.is_empty() {
            self.telemetry
                .phase(Phase::Credential, execution.timing.credential);
            self.telemetry
                .phase(Phase::Translate, execution.timing.translate);
            let timing = execution.timing;
            self.telemetry.wait(
                Wait::ProviderHeaders,
                timing.until_headers().saturating_sub(timing.body()),
            );
            self.telemetry.wait(Wait::ProviderBody, timing.body());
        }
        let end = match &mut execution.response {
            Some(ResponseBody::Events(events) | ResponseBody::MediaStream { events, .. }) => {
                events.end.take().map(|end| (end, events.handed_off.take()))
            }
            _ => None,
        };
        let dispatched = execution.attempts.iter().any(|attempt| attempt.billable);
        match end {
            None => self.settle_buffered(execution, dispatched, head).await,
            Some((end, handed_off)) => {
                self.settle_stream(execution, end, handed_off, dispatched, head)
                    .await;
            }
        }
    }

    /// Prices and settles a buffered call, answers the caller, then captures
    /// it.
    ///
    /// Latency: pricing and settlement are in memory, before the answer is
    /// sent, so a caller that calls again on its answer never meets its own
    /// concurrency on this server; background work persists the usage, and
    /// no Postgres work delays the answer. Entries that violate
    /// the ledger contract fail the call as `Failed` with that error code,
    /// while attempt and routing evidence keep the provider's outcome.
    /// Capture runs after the answer is sent and never delays it.
    async fn settle_buffered(
        mut self,
        mut execution: CallExecution,
        dispatched: bool,
        head: oneshot::Sender<Answer>,
    ) {
        let settling = std::time::Instant::now();
        let operation = self.plan.operation;
        let upstream = execution.timing.upstream;
        let accounted = Accounted::new(&self.call.ledger(), &self.admission, &execution);
        if let Err(error) = &accounted {
            tracing::error!(call_id = %self.call.call_id.as_uuid(), error = %error, "gateway call accounting failed");
        }
        let entries = accounted
            .as_ref()
            .ok()
            .map(|accounted| accounted.entries.as_slice());
        let timing = GatewayCallTimingV1 {
            admission_ms: Some(millis(self.spawned.duration_since(self.received))),
            provider_wait_ms: (!execution.attempts.is_empty()).then(|| millis(upstream)),
            first_content_ms: None,
            generation_ms: None,
        };
        let mut facts =
            GatewayInvocation::facts(&self, operation, &mut execution, entries, None, timing);
        facts.budget = accounted
            .as_ref()
            .ok()
            .and_then(|accounted| accounted.budget.clone());
        let outcome = match &accounted {
            Ok(_) => execution.outcome,
            Err(error) => {
                facts.outcome = GatewayCallOutcome::Failed;
                facts.error_code = Some(error.code().to_owned());
                GatewayCallOutcome::Failed
            }
        };
        GatewayInvocation::observe(operation, self.received, outcome, &execution, entries);
        record_first_byte(operation, self.received);
        let answer = match accounted {
            Ok(mut accounted) => {
                let started = std::time::Instant::now();
                GatewayLedger::settle(&mut self.admission, &mut accounted);
                self.telemetry.since(Phase::Account, started);
                GatewayInvocation::respond(&self.call, execution, self.state.resources.memory())
            }
            Err(error) => Err(error),
        };
        record_call(&self.call_span, outcome, answer.is_ok());
        self.telemetry.wait(Wait::Settle, settling.elapsed());
        // A dropped caller no longer awaits the answer.
        head.send(Answer {
            result: answer,
            dispatched,
            outcome,
            upstream,
            sent: Instant::now(),
        })
        .ok();
        let started = std::time::Instant::now();
        let body = std::mem::take(&mut self.call.body);
        GatewayInvocation::capture(&self.state, &self.call, body, facts).await;
        self.telemetry.since(Phase::Capture, started);
    }

    /// Answers the caller with the opened stream, waits for the stream to
    /// end, then accounts, observes, and captures the call.
    ///
    /// Latency: the caller gets the stream right away and never waits for
    /// accounting or capture. Output has already reached the caller, so an
    /// accounting failure is only logged. A relay that drops without
    /// reporting its end, as at shutdown, settles the call as `Cancelled`.
    ///
    /// Last of all, once the response body has dropped the stream, the
    /// stream's `end` point is recorded from `handed_off`, the instant its
    /// final frame was taken; this wait is bounded by the call's deadline
    /// and cancellation and never delays accounting or capture.
    async fn settle_stream(
        mut self,
        mut execution: CallExecution,
        end: oneshot::Receiver<StreamEnd>,
        handed_off: Option<oneshot::Receiver<Option<std::time::Instant>>>,
        dispatched: bool,
        head: oneshot::Sender<Answer>,
    ) {
        let settling = std::time::Instant::now();
        let operation = self.plan.operation;
        let resolved = execution.resolved.clone();
        let timing = execution.timing;
        let opened = execution.outcome;
        let mut attempts = std::mem::take(&mut execution.attempts);
        let attempt_span = std::mem::replace(&mut execution.attempt_span, tracing::Span::none());
        record_first_byte(operation, self.received);
        let result =
            GatewayInvocation::respond(&self.call, execution, self.state.resources.memory());
        self.telemetry.wait(Wait::Settle, settling.elapsed());
        head.send(Answer {
            result,
            dispatched,
            outcome: opened,
            upstream: timing.until_headers(),
            sent: Instant::now(),
        })
        .ok();
        let end = end.await.unwrap_or_else(|_| StreamEnd {
            outcome: GatewayCallOutcome::Cancelled,
            terminal_at: Utc::now(),
            usage: AttemptUsage::default(),
            capture: None,
            custody: None,
            last_byte: None,
            first_content: None,
            relay: Duration::ZERO,
        });
        self.telemetry.phase(Phase::Relay, end.relay);
        if let Some(last) = attempts.last_mut() {
            last.outcome = end.outcome;
            last.failure =
                (end.outcome == GatewayCallOutcome::Failed).then_some(FailureClass::AfterOutput);
            last.terminal_at = end.terminal_at;
            last.usage = end.usage;
        }
        let since_receipt =
            |at: std::time::Instant| millis(at.saturating_duration_since(self.received.into_std()));
        let call_timing = GatewayCallTimingV1 {
            admission_ms: Some(millis(self.spawned.duration_since(self.received))),
            provider_wait_ms: Some(millis(timing.until_last_byte(end.last_byte))),
            first_content_ms: end.first_content.map(since_receipt),
            generation_ms: end
                .first_content
                .zip(end.last_byte)
                .map(|(first, last)| millis(last.saturating_duration_since(first))),
        };
        attempt_span.record("outcome", outcome_name(end.outcome));
        match end.outcome {
            GatewayCallOutcome::Succeeded => {}
            GatewayCallOutcome::Failed => {
                attempt_span.record("failure_class", FailureClass::AfterOutput.label());
            }
            GatewayCallOutcome::TimedOut | GatewayCallOutcome::Cancelled => {
                if let Some(code) = outcome_error_code(end.outcome) {
                    attempt_span.record("error.code", code);
                }
            }
        }
        record_call(&self.call_span, end.outcome, true);
        let custody = end.custody;
        let mut accounted = CallExecution {
            outcome: end.outcome,
            response: None,
            resolved,
            attempts,
            refusal: None,
            capture: end.capture,
            attempt_span,
            timing,
            credential_pending: false,
        };
        let mut priced = Accounted::new(&self.call.ledger(), &self.admission, &accounted);
        match &mut priced {
            Ok(priced) => {
                let started = std::time::Instant::now();
                GatewayLedger::settle(&mut self.admission, priced);
                self.telemetry.since(Phase::Account, started);
            }
            Err(error) => {
                tracing::error!(call_id = %self.call.call_id.as_uuid(), error = %error, "gateway call accounting failed");
            }
        }
        let entries = priced.as_ref().ok().map(|priced| priced.entries.as_slice());
        let mut facts = GatewayInvocation::facts(
            &self,
            operation,
            &mut accounted,
            entries,
            custody,
            call_timing,
        );
        facts.budget = priced
            .as_ref()
            .ok()
            .and_then(|priced| priced.budget.clone());
        GatewayInvocation::observe(operation, self.received, end.outcome, &accounted, entries);
        let started = std::time::Instant::now();
        let body = std::mem::take(&mut self.call.body);
        GatewayInvocation::capture(&self.state, &self.call, body, facts).await;
        self.telemetry.since(Phase::Capture, started);
        if let Some(handed_off) = handed_off {
            let handed = tokio::select! {
                handed = tokio::time::timeout_at(self.call.deadline, handed_off) => {
                    handed.ok().and_then(Result::ok).flatten()
                }
                () = self.cancel.cancelled() => None,
            };
            if let Some(handed) = handed {
                self.telemetry
                    .ended(end.outcome, handed, timing.until_last_byte(end.last_byte));
            }
        }
    }
}

/// Records a call's closed terminal `outcome` on its `gateway.call` span, and
/// the stable error code of a non-successful call the caller received as an
/// answer: a provider refusal or an opened stream that ended early.
/// [`GatewayInvocation::run`] records the code of a returned error.
fn record_call(span: &tracing::Span, outcome: GatewayCallOutcome, answered: bool) {
    span.record("outcome", outcome_name(outcome));
    if answered && let Some(code) = error_code(outcome) {
        span.record("error.code", code.as_str());
    }
}

/// Records the time from receipt to the answer reaching the caller: the whole
/// buffered answer, or the opening of a stream.
fn record_first_byte(operation: GatewayOperation, received: Instant) {
    metrics::histogram!(
        GATEWAY_TIME_TO_FIRST_BYTE_SECONDS,
        "operation" => operation_name(operation)
    )
    .record(received.elapsed().as_secs_f64());
}

/// One unit of the active-calls gauge, held by a call's execution task so
/// every terminal path, including cancellation, releases it.
struct ActiveCall;

impl ActiveCall {
    /// Counts one call as active until the returned guard drops.
    fn begin() -> Self {
        metrics::gauge!("wyrd_gateway_active_calls").increment(1.0);
        Self
    }
}

impl Drop for ActiveCall {
    /// Releases this call's unit of the active-calls gauge.
    fn drop(&mut self) {
        metrics::gauge!("wyrd_gateway_active_calls").decrement(1.0);
    }
}

/// Stable rejection of an invalid call request.
pub(crate) fn invalid_request(error: GatewayContractError) -> WyrdError {
    WyrdError::GatewayInvalidRequest {
        message: error.to_string(),
        details: json!({ "field": error.field, "reason": error.reason }),
    }
}

/// The `GatewayDeadlineExceeded` refusal of call `call_id`, whose bound
/// passed before the ledger was charged; no provider saw it.
fn expired(call_id: GatewayCallId) -> WyrdError {
    WyrdError::GatewayDeadlineExceeded {
        message: "the gateway call exceeded its deadline before admission".to_owned(),
        details: json!({ "call_id": call_id }),
    }
}

/// The `GatewayInvalidRequest` refusal of a request no candidate can serve,
/// naming the unsupported member and its reason.
fn unsupported_request(error: &UnsupportedRequest) -> WyrdError {
    WyrdError::GatewayInvalidRequest {
        message: error.to_string(),
        details: json!({ "field": error.field, "reason": error.reason }),
    }
}
