//! Generated-tonic adapter for private Oracle peer execution.
//!
//! Mounted only on the mTLS peer listener, which admits cluster members by
//! certificate. Each handler checks its typed context against this receiver's
//! own identity, fence, clock, and received bytes before any decode or IO.

use std::pin::Pin;
use std::sync::Arc;

use arrow::datatypes::SchemaRef;
use bifrost_oracle::catalog::RegisteredTable;
use bifrost_oracle::oracle::dispatcher::{
    AttemptEncoder, DispatchError, EligibleSourceLossCause, LiveFrame, NativeOutputTally,
    OraclePeerTransport, PEER_PROTOCOL_VERSION, WorkerAttemptStream,
};
use bifrost_oracle::oracle::follower::{
    AuthenticatedFollowerContext, FollowerResolutionError, PhysicalPlanFollowerError,
    authenticated_preflight,
};
use bifrost_oracle::oracle::peer::{
    PeerSecurityAudit, PeerTicketClaims, PeerTicketVerifier, ReservationBinding,
    ReservationOperationV1,
};
use bifrost_oracle::scribe::tail_rpc::{CaptureRefusal, FetchLiveTailService};
use datafusion::error::DataFusionError;
use futures_util::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;
use wyrd_runtime::resources::Workload;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::BifrostSecurityViolationKind;
use wyrd_spec::vala::api::{ClusterRole, ExecuteFragmentRequest, FollowerScanAssignment};
use wyrd_tonic::private_conversion::PrivateConversionError;
use wyrd_tonic::prost::Message;
use wyrd_tonic::tonic::{Request, Response, Status};
use wyrd_tonic::wyrd::v1::oracle_peer_service_server::{
    OraclePeerService, OraclePeerServiceServer,
};
use wyrd_tonic::wyrd::v1::{self as proto, ForwardQueryRequest, ReserveNodeSlotsRequest};

use crate::state::{Bifrost, Scribe};

/// Private tonic service retaining one fenced worker runtime.
pub struct OraclePeerGrpc {
    /// One published Bifrost facade owning every selectable peer capability.
    bifrost: Arc<Bifrost>,
    /// The server's shutdown token; cancelling it ends open fragment streams.
    ///
    /// Graceful serving waits for in-flight streams, and a paused or slow
    /// reader would otherwise hold a stopping pod's fragment open until the
    /// leader's deadline. Ending it as unavailable lets the leader fail or
    /// degrade the read at once, as it would for a pod that died.
    shutdown: CancellationToken,
}

/// One fault a test-tier journey injects into the next Scribe fragment.
///
/// Each drives a live-read failure at the Scribe boundary that owns it, so
/// Oracle's terminal decision is observed against the real frames a peer
/// would send rather than a leader-side simulation.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ScribeFragmentFault {
    /// Refuse the fragment as unavailable before it produces any frame.
    UnavailableBeforeRows = 1,
    /// Fail the stream as unavailable right after its first batch frame.
    UnavailableAfterFirstBatch = 2,
    /// End an otherwise complete stream without its footer.
    OmitFooter = 3,
    /// Reject the fragment's peer ticket as a trust-boundary failure.
    RejectTicket = 4,
    /// Refuse the fragment's follower lease as a capacity fault.
    CapacityRefused = 5,
}

/// The armed fault, `0` when none; consumed by exactly one Scribe fragment.
#[cfg(any(test, feature = "test-support"))]
static SCRIBE_FRAGMENT_FAULT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Arms `fault` for the next Scribe fragment executed in this process.
///
/// The arming is process-wide and consumed once, so a journey arms it only
/// while a single Scribe serves the queried table.
#[cfg(any(test, feature = "test-support"))]
pub fn arm_scribe_fragment_fault_for_test(fault: ScribeFragmentFault) {
    SCRIBE_FRAGMENT_FAULT.store(fault as u8, std::sync::atomic::Ordering::Release);
}

/// Takes the armed fault, leaving none armed.
#[cfg(any(test, feature = "test-support"))]
fn take_scribe_fragment_fault() -> Option<ScribeFragmentFault> {
    match SCRIBE_FRAGMENT_FAULT.swap(0, std::sync::atomic::Ordering::AcqRel) {
        1 => Some(ScribeFragmentFault::UnavailableBeforeRows),
        2 => Some(ScribeFragmentFault::UnavailableAfterFirstBatch),
        3 => Some(ScribeFragmentFault::OmitFooter),
        4 => Some(ScribeFragmentFault::RejectTicket),
        5 => Some(ScribeFragmentFault::CapacityRefused),
        _ => None,
    }
}

/// Synchronization gate that holds one named Scribe participant immediately
/// before injecting its armed [`ScribeFragmentFault`].
///
/// The gate lets a multi-sibling journey witness a sibling participant's
/// retained capture during the same query attempt before releasing the target
/// participant to fail.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct ScribeFragmentFaultGate {
    /// Target Scribe node expected to claim this gated fault.
    target_node: wyrd_spec::vala::api::NodeId,
    /// Fault injected once [`Self::release`] unblocks the participant.
    fault: ScribeFragmentFault,
    /// Whether the target participant has reached [`Self::hold`].
    entered: std::sync::atomic::AtomicBool,
    /// Whether the test harness has released the target participant to fail.
    released: std::sync::atomic::AtomicBool,
    /// Wakes the test harness once the target participant enters [`Self::hold`].
    entered_notify: tokio::sync::Notify,
    /// Wakes the parked participant once [`Self::release`] is called.
    release_notify: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-support"))]
impl ScribeFragmentFaultGate {
    /// Creates an armed, unentered gate targeting `target_node` with `fault`.
    #[must_use]
    fn new(target_node: wyrd_spec::vala::api::NodeId, fault: ScribeFragmentFault) -> Self {
        Self {
            target_node,
            fault,
            entered: std::sync::atomic::AtomicBool::new(false),
            released: std::sync::atomic::AtomicBool::new(false),
            entered_notify: tokio::sync::Notify::new(),
            release_notify: tokio::sync::Notify::new(),
        }
    }

    /// Waits until the target Scribe participant has reached the pre-fault hold point.
    pub async fn wait_entered(&self) {
        loop {
            let entered = self.entered_notify.notified();
            if self.entered.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            entered.await;
        }
    }

    /// Releases the parked participant so it injects its configured fault.
    pub fn release(&self) {
        self.released
            .store(true, std::sync::atomic::Ordering::Release);
        self.release_notify.notify_waiters();
    }

    /// Marks the target participant as entered and waits until [`Self::release`].
    async fn hold(&self) {
        let released = self.release_notify.notified();
        tokio::pin!(released);
        self.entered
            .store(true, std::sync::atomic::Ordering::Release);
        self.entered_notify.notify_waiters();
        if self.released.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        released.await;
    }
}

/// Process-wide node-targeted gated fault consumed once by the matching Scribe.
#[cfg(any(test, feature = "test-support"))]
static GATED_SCRIBE_FRAGMENT_FAULT: std::sync::OnceLock<
    std::sync::Mutex<Option<Arc<ScribeFragmentFaultGate>>>,
> = std::sync::OnceLock::new();

/// Arms `fault` for the next Scribe fragment executed on `target_node`,
/// holding that participant on the returned [`ScribeFragmentFaultGate`]
/// immediately before injecting the failure.
///
/// Fragments executed on any other Scribe node leave this gate intact and
/// proceed normally, allowing a test to observe a sibling capture in the same
/// query attempt before releasing the failure.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn arm_gated_scribe_fragment_fault_for_test(
    target_node: wyrd_spec::vala::api::NodeId,
    fault: ScribeFragmentFault,
) -> Arc<ScribeFragmentFaultGate> {
    let gate = Arc::new(ScribeFragmentFaultGate::new(target_node, fault));
    let cell = GATED_SCRIBE_FRAGMENT_FAULT.get_or_init(|| std::sync::Mutex::new(None));
    *cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&gate));
    gate
}

/// Claims the armed gated fault when its target matches `local_node`.
#[cfg(any(test, feature = "test-support"))]
fn take_gated_scribe_fragment_fault(
    local_node: wyrd_spec::vala::api::NodeId,
) -> Option<Arc<ScribeFragmentFaultGate>> {
    let cell = GATED_SCRIBE_FRAGMENT_FAULT.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard
        .as_ref()
        .is_some_and(|gate| gate.target_node == local_node)
    {
        guard.take()
    } else {
        None
    }
}

/// Starts one Scribe attempt before polling any result batch, including an empty stream.
fn start_scribe_attempt(
    encoder: &mut AttemptEncoder,
    schema: arrow::datatypes::SchemaRef,
) -> Result<wyrd_spec::vala::api::WorkerAttemptFrame, DispatchError> {
    encoder.start(schema).map_err(|_| DispatchError::Terminal)
}

impl OraclePeerGrpc {
    /// Creates the adapter around the retained worker runtime.
    ///
    /// `shutdown` is the server's shutdown token: once cancelled, every open
    /// fragment stream this adapter serves ends as unavailable.
    #[must_use]
    pub const fn new(bifrost: Arc<Bifrost>, shutdown: CancellationToken) -> Self {
        Self { bifrost, shutdown }
    }

    /// Returns the generated tonic server wrapper.
    #[must_use]
    pub fn into_server(self) -> OraclePeerServiceServer<Self> {
        OraclePeerServiceServer::new(self)
    }

    /// Stages one scrubbed denial on the system audit chain without waiting.
    ///
    /// # Errors
    ///
    /// Returns `Unavailable` when this node composes no peer capability, so
    /// there is no security auditor to stage on.
    fn audit_denial(&self, violation: BifrostSecurityViolationKind) -> Result<(), Status> {
        self.security_audit()?
            .stage_unverified_ticket_rejection(violation);
        Ok(())
    }

    /// Selects the exact role-owned peer security audit without constructing an aggregate.
    fn security_audit(&self) -> Result<Arc<dyn PeerSecurityAudit>, Status> {
        if let Some(oracle) = self.bifrost.oracle() {
            return Ok(oracle.peer().security_audit());
        }
        self.bifrost
            .scribe()
            .map(|scribe| scribe.fragment_security_audit())
            .ok_or_else(|| Status::unavailable("Bifrost peer capability is not configured"))
    }

    /// Authorizes one reservation operation before any capacity state changes.
    ///
    /// The context is detached from the request first, so the digest is taken
    /// over exactly the encoding the leader bound: the request with its context
    /// field cleared. Everything the follower compares against — its own node
    /// identity, its own current fence, the leader identity the cluster
    /// confirmed live — is derived here rather than read from the message.
    ///
    /// # Errors
    ///
    /// Returns `FailedPrecondition` when no Oracle role owns this node's
    /// reservation authority, `Unauthenticated` when no context is presented,
    /// and `PermissionDenied` for a context that is malformed, misbound,
    /// or expired. The refusal is staged for audit before it returns.
    fn authorize_reservation<T: Message>(
        &self,
        operation: ReservationOperationV1,
        context_free: &T,
        context: Option<proto::PeerContext>,
        leader_node_id: wyrd_spec::vala::api::NodeId,
        leader_fence: u64,
        query_id: uuid::Uuid,
    ) -> Result<(), Status> {
        let oracle = self
            .bifrost
            .oracle()
            .ok_or_else(|| Status::failed_precondition("Oracle role is not configured"))?;
        let Some(context) = context else {
            self.audit_denial(BifrostSecurityViolationKind::PeerSignature)?;
            return Err(Status::unauthenticated(
                "Bifrost peer reservation context is absent",
            ));
        };
        let context = wyrd_spec::vala::api::PeerContext::try_from(context).map_err(|_| {
            Status::permission_denied("Bifrost peer reservation context is invalid")
        })?;
        let registered = oracle.registered_role();
        let binding = ReservationBinding {
            operation,
            source_node_id: leader_node_id,
            source_fence: leader_fence,
            destination_node_id: registered.key.node_id,
            destination_fence: registered.fencing_token,
            query_id,
        };
        oracle
            .peer()
            .authority()
            .verify_reservation(
                &context,
                &binding,
                &context_free.encode_to_vec(),
                chrono::Utc::now(),
            )
            .map(|_| ())
            .map_err(|_| Status::permission_denied("Bifrost peer reservation is not authorized"))
    }
}

/// In-process executor for fragments that target this process's own Scribe.
///
/// The private gRPC service and this process's own Oracle both run Scribe
/// fragments through it, so the fence, context, and claims checks exist once.
/// It yields Arrow batches and an in-process completion; only the gRPC
/// service encodes them into attempt frames for a remote leader.
pub struct ScribeFragmentExecutor {
    /// Local Scribe owner whose fence, verifier, and resources serve fragments.
    scribe: Arc<Scribe>,
    /// Judge of what a fragment may read, and auditor of its refusals.
    authority: FragmentAuthority,
}

impl ScribeFragmentExecutor {
    /// Creates the executor over this process's Scribe owner.
    #[must_use]
    pub fn new(scribe: Arc<Scribe>) -> Self {
        let authority = FragmentAuthority {
            tail: scribe.tail_service(),
            audit: scribe.fragment_security_audit(),
        };
        Self { scribe, authority }
    }

    /// Executes one Scribe-targeted physical fragment under Scribe's own fence and resources.
    ///
    /// Checks the target fence, verifies the typed peer context, validates
    /// its claims and assignment-authority digest against the request and
    /// matches every assignment to a capture this Scribe retains under the
    /// same permission digest, then
    /// charges a follower lease and returns the result schema with a stream
    /// of the result batches, closed by one [`LiveFrame::Complete`] carrying
    /// the authenticated plan fingerprint, the delivered row and native byte
    /// totals, and the follower's scan evidence.
    ///
    /// # Errors
    /// Returns [`DispatchError::Terminal`] for a fence, context, claims,
    /// capture, or preflight mismatch, or an assignment that contradicts the
    /// registered table, each staged once for audit, and the follower's start
    /// classification otherwise.
    #[tracing::instrument(name = "bifrost.scribe.fragment", skip_all)]
    pub async fn execute(
        &self,
        request: ExecuteFragmentRequest,
    ) -> Result<(SchemaRef, WorkerAttemptStream), DispatchError> {
        let scribe = &self.scribe;
        let local_role = scribe.scribe_registered_role();
        if request.target_fence.role != ClusterRole::Scribe
            || request.target_fence.node_id != local_role.key.node_id
            || request.target_fence.fencing_token != local_role.fencing_token
            || request.reservation_id.as_uuid() != uuid::Uuid::nil()
        {
            tracing::error!(
                target_role = ?request.target_fence.role,
                target_node = %request.target_fence.node_id.as_uuid(),
                local_node = %local_role.key.node_id.as_uuid(),
                target_fence = request.target_fence.fencing_token,
                local_fence = local_role.fencing_token,
                reservation_is_nil = request.reservation_id.as_uuid().is_nil(),
                "Scribe fragment target does not match the local owner"
            );
            return Err(self.authority.refuse(
                None,
                BifrostSecurityViolationKind::PeerFence,
                "target is not this Scribe",
            ));
        }
        #[cfg(any(test, feature = "test-support"))]
        let gated_fault = take_gated_scribe_fragment_fault(local_role.key.node_id);
        #[cfg(any(test, feature = "test-support"))]
        let fault = gated_fault
            .as_ref()
            .map(|gate| gate.fault)
            .or_else(take_scribe_fragment_fault);
        #[cfg(any(test, feature = "test-support"))]
        match fault {
            Some(ScribeFragmentFault::UnavailableBeforeRows) => {
                if let Some(gate) = &gated_fault {
                    gate.hold().await;
                }
                return Err(DispatchError::Unavailable);
            }
            Some(ScribeFragmentFault::RejectTicket) => {
                if let Some(gate) = &gated_fault {
                    gate.hold().await;
                }
                tracing::error!("Scribe peer ticket verification failed (injected)");
                return Err(DispatchError::Terminal);
            }
            Some(ScribeFragmentFault::CapacityRefused) => {
                if let Some(gate) = &gated_fault {
                    gate.hold().await;
                }
                return Err(DispatchError::Capacity);
            }
            _ => {}
        }
        let verifier: Arc<dyn PeerTicketVerifier> = scribe.fragment_verifier();
        let verified = verifier
            .verify_peer_ticket(
                &request.context,
                local_role.key.node_id,
                local_role.fencing_token,
                chrono::Utc::now(),
            )
            .await
            .map_err(|error| {
                tracing::error!(?error, "Scribe peer context verification failed");
                DispatchError::Terminal
            })?;
        let malformed = || {
            self.authority.refuse(
                None,
                BifrostSecurityViolationKind::PeerSignature,
                "claims do not decode",
            )
        };
        let claims = PeerTicketClaims::decode(verified.0.as_slice()).map_err(|_| malformed())?;
        let tenant_id = uuid::Uuid::from_slice(&claims.tenant_id)
            .ok()
            .and_then(|tenant| DataTenantId::new(tenant).ok())
            .ok_or_else(|| {
                self.authority.refuse(
                    None,
                    BifrostSecurityViolationKind::PeerTenant,
                    "claims name no tenant",
                )
            })?;
        let query_id = uuid::Uuid::from_slice(&claims.query_id).map_err(|_| malformed())?;
        if claims.protocol_version != PEER_PROTOCOL_VERSION
            || claims.leader_node_id.as_slice() != request.leader_fence.node_id.as_uuid().as_bytes()
            || claims.leader_fence != request.leader_fence.fencing_token
            || claims.worker_fence != local_role.fencing_token
            || claims.fragment_digest != request.plan_fingerprint
            || claims.manifest_digest != request.plan_fingerprint
            || request.assignments.is_empty()
            || request.assignments.iter().any(|assignment| {
                assignment.binding.tenant_id != tenant_id
                    || format!(
                        "{}.{}",
                        assignment.binding.namespace, assignment.binding.table
                    ) != claims.binding
                    || assignment.scribe_provider_cut.is_none()
            })
        {
            return Err(self.authority.refuse(
                None,
                BifrostSecurityViolationKind::PeerFragment,
                "claims do not describe the request",
            ));
        }
        // Recomputed last, before any provider or tail I/O: the context names
        // the projection closure the leader intended, and
        // this proves it matches what this Scribe worker actually received.
        match bifrost_oracle::oracle::peer::assignment_authority_digest_for(&request.assignments) {
            Ok(recomputed) if recomputed == claims.assignment_authority_digest => {}
            _ => {
                return Err(self.authority.refuse(
                    None,
                    BifrostSecurityViolationKind::PeerAssignmentAuthority,
                    "assignments differ from the claims",
                ));
            }
        }
        let table = self.authority.captured_table(
            tenant_id,
            query_id,
            &claims.permission_digest,
            &request.assignments,
        )?;
        let binding = request
            .assignments
            .first()
            .map(|assignment| assignment.binding.clone())
            .ok_or(DispatchError::Terminal)?;
        let authenticated = AuthenticatedFollowerContext {
            tenant_id,
            table_binding: &binding,
            reservation_id: &request.reservation_id,
            leader_fence: request.leader_fence.clone(),
            local_fence: request.target_fence.clone(),
            query_id,
            table,
        };
        authenticated_preflight(&request, &authenticated).map_err(|error| {
            tracing::error!(?error, "Scribe physical follower rejected the request");
            self.authority.refuse(
                Some(tenant_id),
                BifrostSecurityViolationKind::PeerFragment,
                "request fails its preflight",
            )
        })?;
        // The Scribe follower runs the local partition count its own pod plan
        // derives, under its pool ceiling. Bytes are charged only as it grows.
        // It never spills: a Scribe node owns no governed Oracle spill
        // directory.
        let follower = scribe
            .resources()
            .follower_execution(bifrost_oracle::resources::ORACLE_PARTITION_MEMORY_BYTES)
            .map_err(|error| {
                tracing::error!(%error, "Scribe follower execution could not be built");
                DispatchError::Terminal
            })?;
        // Decode, execution start, and every batch poll are this tenant's
        // Bifrost CPU work on the pod's shared lanes, so DataFusion tasks they
        // spawn inherit the lane context; no lane is held between polls.
        let resources = scribe.resources();
        let workloads = resources.workloads();
        let operation = workloads.begin(Workload::Bifrost, Some(tenant_id), None);
        let (lanes, context) = (workloads.lanes().clone(), operation.context());
        let execution = lanes
            .laned(
                context,
                scribe
                    .fragment_follower()
                    .execute(&request, authenticated, &follower),
            )
            .await
            .map_err(|error| {
                tracing::warn!(?error, "Scribe physical follower could not start");
                self.authority.start_failure(tenant_id, &error)
            })?;
        scribe.record_fragment_execution(&request.physical_plan_bytes);
        // Split now, finalize after drain: the scan counters are written during
        // execution, and the leader has no physical scan of its own to report.
        let (mut batches, scan_evidence) = execution.split();
        let schema = batches.schema();
        let scribe_owner = Arc::clone(scribe);
        let plan_fingerprint = request.plan_fingerprint;
        let output = async_stream::try_stream! {
            let _operation = operation;
            let mut tally = NativeOutputTally::default();
            while let Some(batch) = lanes.laned(context, batches.next()).await {
                let batch = batch.map_err(|error| {
                    // The classification below keeps only a closed outcome, so
                    // without this the cause of a failed hot-tail fragment is
                    // lost entirely and the leader sees a bare `Unavailable`.
                    // The Oracle follower stream logs its own cause the same
                    // way; this is the Scribe half of that pair.
                    tracing::warn!(?error, "Scribe follower execution stream failed");
                    scribe_stream_error(&error)
                })?;
                tally.record(&batch)?;
                yield LiveFrame::Batch(batch);
                #[cfg(any(test, feature = "test-support"))]
                if fault == Some(ScribeFragmentFault::UnavailableAfterFirstBatch) {
                    if let Some(gate) = &gated_fault {
                        gate.hold().await;
                    }
                    Err(DispatchError::Unavailable)?;
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            if fault == Some(ScribeFragmentFault::OmitFooter) {
                if let Some(gate) = &gated_fault {
                    gate.hold().await;
                }
                return;
            }
            scribe_owner.record_fragment_footer(tally.rows());
            yield tally.complete(plan_fingerprint, scan_evidence.finalize());
        };
        Ok((schema, Box::pin(output)))
    }
}

/// Judges Scribe fragments by the captures this Scribe retains and stages each
/// refusal once, on the tenant that retained state has bound.
struct FragmentAuthority {
    /// Live source holding the captures listings were admitted for.
    tail: Arc<FetchLiveTailService>,
    /// Sink for security refusals.
    audit: Arc<dyn PeerSecurityAudit>,
}

impl FragmentAuthority {
    /// Stages one refused fragment for audit and returns the closed outcome its
    /// leader sees, which names no reason.
    ///
    /// `tenant` is the tenant this Scribe's own state has bound, if any; a
    /// tenant only the request names is left out, so a peer cannot write into
    /// a foreign tenant's audit chain.
    fn refuse(
        &self,
        tenant: Option<DataTenantId>,
        violation: BifrostSecurityViolationKind,
        reason: &'static str,
    ) -> DispatchError {
        tracing::error!(?violation, reason, "Scribe refused a peer fragment");
        match tenant {
            Some(tenant) => self
                .audit
                .stage_verified_ticket_violation(tenant, violation),
            None => self.audit.stage_unverified_ticket_rejection(violation),
        }
        DispatchError::Terminal
    }

    /// Returns the table every assignment reads, from the captures this Scribe
    /// retains for the query.
    ///
    /// Listing decided what the query may read and which registered table that
    /// is, so a fragment proves only that it reads those captures under the
    /// same boundary. Nothing is evaluated or looked up again. The first
    /// capture matched binds the tenant that later refusals are audited on.
    ///
    /// # Errors
    /// Refuses a capture this Scribe does not retain for the query and table,
    /// and one taken under another permission digest.
    fn captured_table(
        &self,
        tenant: DataTenantId,
        query_id: uuid::Uuid,
        permission_digest: &str,
        assignments: &[FollowerScanAssignment],
    ) -> Result<Arc<RegisteredTable>, DispatchError> {
        let mut table: Option<Arc<RegisteredTable>> = None;
        for assignment in assignments {
            let retained = assignment
                .scribe_provider_cut
                .as_ref()
                .ok_or(CaptureRefusal::NotRetained)
                .and_then(|cut| {
                    self.tail.retained_table(
                        &assignment.binding,
                        query_id,
                        cut.capture_id,
                        permission_digest,
                    )
                })
                .map_err(|refusal| {
                    let violation = BifrostSecurityViolationKind::PeerAssignmentAuthority;
                    match refusal {
                        CaptureRefusal::NotRetained => self.refuse(
                            table.as_ref().map(|table| table.binding().tenant),
                            violation,
                            "capture is not retained",
                        ),
                        // The capture itself belongs to this tenant.
                        CaptureRefusal::Authority => self.refuse(
                            Some(tenant),
                            violation,
                            "capture was taken under another authority",
                        ),
                    }
                })?;
            table.get_or_insert(retained);
        }
        table.ok_or_else(|| {
            self.refuse(
                None,
                BifrostSecurityViolationKind::PeerFragment,
                "fragment has no assignment",
            )
        })
    }

    /// Maps a follower failure before its stream exists to its dispatch outcome.
    ///
    /// An assignment that contradicts the receiver's own registered table is a
    /// security refusal, audited on `tenant`, which the retained capture has
    /// bound. Only a source gone from this incarnation is live-source loss,
    /// which the leader may degrade before rows. Every other fault is
    /// operational: it fails the query and stages no audit.
    fn start_failure(
        &self,
        tenant: DataTenantId,
        error: &PhysicalPlanFollowerError,
    ) -> DispatchError {
        match error {
            PhysicalPlanFollowerError::Resolution(FollowerResolutionError::Refused(_)) => self
                .refuse(
                    Some(tenant),
                    BifrostSecurityViolationKind::PeerAssignmentAuthority,
                    "assignment contradicts the registered table",
                ),
            PhysicalPlanFollowerError::Resolution(FollowerResolutionError::SourceLoss(_)) => {
                DispatchError::EligibleSourceLoss {
                    cause: EligibleSourceLossCause::ProviderResolution,
                }
            }
            PhysicalPlanFollowerError::Resolution(FollowerResolutionError::Fault(_))
            | PhysicalPlanFollowerError::Execution(_)
            | PhysicalPlanFollowerError::Preflight(_)
            | PhysicalPlanFollowerError::PostResolutionDecode(_) => DispatchError::Terminal,
        }
    }
}

#[async_trait::async_trait]
impl OraclePeerTransport for ScribeFragmentExecutor {
    /// Scribe fragments are never granted; only Analytical graphs hold grants.
    ///
    /// # Errors
    /// Always returns [`DispatchError::Terminal`].
    async fn reserve(
        &self,
        _worker: wyrd_spec::vala::api::NodeId,
        _request: wyrd_spec::vala::api::ReserveNodeSlotsRequest,
    ) -> Result<
        Result<
            bifrost_oracle::oracle::dispatcher::ParticipantGrant,
            wyrd_spec::vala::api::ReservationRejected,
        >,
        DispatchError,
    > {
        Err(DispatchError::Terminal)
    }

    /// Executes the fragment in-process through [`Self::execute`].
    ///
    /// # Errors
    /// Returns the same failures as [`Self::execute`].
    async fn execute(
        &self,
        _worker: wyrd_spec::vala::api::NodeId,
        request: ExecuteFragmentRequest,
    ) -> Result<WorkerAttemptStream, DispatchError> {
        ScribeFragmentExecutor::execute(self, request)
            .await
            .map(|(_, stream)| stream)
    }
}

#[wyrd_tonic::tonic::async_trait]
impl OraclePeerService for OraclePeerGrpc {
    /// Worker attempt stream retaining the running slot until EOF or cancellation.
    type ExecuteFragmentStream =
        Pin<Box<dyn Stream<Item = Result<proto::WorkerAttemptFrame, Status>> + Send>>;
    /// Public-query frames proxied from the selected local Oracle.
    type ForwardQueryStream = crate::grpc_stream::QueryGrpcStream;
    /// One graph grant, held for exactly as long as this stream stays open.
    type ReserveSlotsStream =
        Pin<Box<dyn Stream<Item = Result<proto::ReserveNodeSlotsResponse, Status>> + Send>>;

    /// Admits or refuses one graph grant, then holds it on the open stream.
    ///
    /// The first message is the verdict: `Pending` with the grant identity, or
    /// `Rejected` with a retry hint, after which a refusal's stream ends. An
    /// admitted grant is held by the stream itself, so it ends — releasing
    /// its envelope and cancelling any graph built on it — the moment the
    /// leader drops the stream, the query's absolute deadline passes, or this
    /// server begins shutting down. Nothing else releases it.
    ///
    /// # Errors
    /// Returns a context, fence, or conversion status before any capacity is
    /// charged.
    async fn reserve_slots(
        &self,
        request: Request<ReserveNodeSlotsRequest>,
    ) -> Result<Response<Self::ReserveSlotsStream>, Status> {
        let mut wire = request.into_inner();
        let context = wire.context.take();
        let request = wyrd_spec::vala::api::ReserveNodeSlotsRequest::try_from(wire.clone())
            .map_err(conversion_status)?;
        // Fence liveness first, then the typed context, and only then any
        // capacity change: an unauthorized reserve must not charge the
        // follower even transiently.
        if self
            .bifrost
            .oracle()
            .ok_or_else(|| Status::failed_precondition("Oracle role is not configured"))?
            .cluster()
            .validate_live_oracle(request.leader_node_id, request.leader_fencing_token)
            .await
            .is_err()
        {
            self.audit_denial(BifrostSecurityViolationKind::PeerFence)?;
            return Err(Status::permission_denied("Oracle peer fence is not live"));
        }
        self.authorize_reservation(
            ReservationOperationV1::ReserveSlots,
            &wire,
            context,
            request.leader_node_id,
            request.leader_fencing_token,
            request.query_id.as_uuid(),
        )?;
        let worker = self
            .bifrost
            .oracle_peer_service()
            .ok_or_else(|| Status::failed_precondition("Oracle role is not configured"))?
            .worker();
        let grant = match worker.reserve(&request) {
            Ok(grant) => grant,
            Err(rejected) => {
                let verdict: proto::ReserveNodeSlotsResponse =
                    wyrd_spec::vala::api::ReserveNodeSlotsResponse::Rejected(rejected).into();
                return Ok(Response::new(Box::pin(futures_util::stream::once(
                    async move { Ok(verdict) },
                ))));
            }
        };
        let verdict: proto::ReserveNodeSlotsResponse =
            wyrd_spec::vala::api::ReserveNodeSlotsResponse::Pending(grant.reservation()).into();
        // The deadline is the backstop for a leader that vanished without its
        // connection closing; an ordinary leader ends the grant far sooner.
        let remaining = (request.expires_at - chrono::Utc::now())
            .to_std()
            .unwrap_or_default();
        let shutdown = self.shutdown.clone();
        let held = async_stream::stream! {
            yield Ok(verdict);
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = tokio::time::sleep(remaining) => {}
            }
            drop(grant);
        };
        Ok(Response::new(Box::pin(held)))
    }

    /// Executes one verified Scribe fragment and streams a footer-terminated attempt.
    ///
    /// Only Scribe owns fragment work: Oracle peers exchange Analytical stages,
    /// so an Oracle-target fragment is refused before any decode. The
    /// executor's batches are encoded here, and only here, into Arrow IPC
    /// attempt frames: the schema first, each batch in order, then the footer
    /// built from the in-process completion. Server shutdown ends an open
    /// stream with an unavailable status instead of waiting for its reader.
    ///
    /// # Errors
    /// Returns a conversion, security, or execution status, and a
    /// permission-denied status for an Oracle-target fragment. A request this
    /// adapter refuses itself is staged for audit first.
    async fn execute_fragment(
        &self,
        request: Request<proto::ExecuteFragmentRequest>,
    ) -> Result<Response<Self::ExecuteFragmentStream>, Status> {
        let request = ExecuteFragmentRequest::try_from(request.into_inner()).or_else(|error| {
            self.audit_denial(BifrostSecurityViolationKind::PeerSignature)?;
            Err(conversion_status(error))
        })?;
        let plan_fingerprint = request.plan_fingerprint.clone();
        let (schema, mut stream) = match request.target_fence.role {
            // Oracle peers exchange Analytical stages, never fragments.
            ClusterRole::Oracle => {
                tracing::warn!("Oracle-target fragment refused: Oracle peers run no fragments");
                self.audit_denial(BifrostSecurityViolationKind::PeerAudience)?;
                Err(DispatchError::Terminal)
            }
            ClusterRole::Scribe => {
                if let Some(scribe) = self.bifrost.scribe() {
                    ScribeFragmentExecutor::new(Arc::clone(scribe))
                        .execute(request)
                        .await
                } else {
                    tracing::error!("Scribe fragment reached a process without the Scribe owner");
                    self.audit_denial(BifrostSecurityViolationKind::PeerAudience)?;
                    Err(DispatchError::Terminal)
                }
            }
        }
        .map_err(dispatch_status)?;
        let shutdown = self.shutdown.clone();
        let output = async_stream::try_stream! {
            let mut encoder = AttemptEncoder::default();
            yield start_scribe_attempt(&mut encoder, schema).map_err(dispatch_status)?.into();
            loop {
                let next = tokio::select! {
                    () = shutdown.cancelled() => None,
                    frame = stream.next() => Some(frame),
                };
                let frame = next.ok_or_else(|| dispatch_status(DispatchError::Unavailable))?;
                let Some(frame) = frame else { break };
                match frame.map_err(dispatch_status)? {
                    LiveFrame::Batch(batch) => {
                        let (schema, batch) = encoder
                            .encode(&batch)
                            .map_err(|_| dispatch_status(DispatchError::Terminal))?;
                        if let Some(schema) = schema {
                            yield schema.into();
                        }
                        yield batch.into();
                    }
                    LiveFrame::Complete(completion) => {
                        yield encoder
                            .finish_physical(&plan_fingerprint, completion.scan_stats)
                            .map_err(|_| dispatch_status(DispatchError::Terminal))?
                            .into();
                        return;
                    }
                    LiveFrame::Wire(_) => Err(dispatch_status(DispatchError::Terminal))?,
                }
            }
        };
        Ok(Response::new(Box::pin(output)))
    }

    /// Checks one forwarding context and executes its exact local leader cut.
    ///
    /// # Errors
    /// Returns context, policy, fence, deadline, or query status before a
    /// response stream is published.
    async fn forward_query(
        &self,
        request: Request<ForwardQueryRequest>,
    ) -> Result<Response<Self::ForwardQueryStream>, Status> {
        let context = request
            .into_inner()
            .context
            .ok_or_else(|| Status::invalid_argument("forwarding context is required"))?;
        let context = wyrd_spec::vala::api::PeerContext::try_from(context)
            .map_err(|_| Status::invalid_argument("forwarding context is invalid"))?;
        self.bifrost
            .gate()
            .ensure_query_open()
            .map_err(|error| crate::grpc_stream::query_status(error.into()))?;
        let forwarder = self
            .bifrost
            .query_forwarder()
            .ok_or(wyrd_spec::vala::error::BifrostError::OracleRoleUnavailable)
            .map_err(|error| crate::grpc_stream::query_status(error.into()))?;
        #[cfg(any(test, feature = "test-support"))]
        forwarder.silent_peer_for_test().hold_if_armed().await;
        let stream = forwarder
            .accept(context)
            .await
            .map_err(|error| crate::grpc_stream::query_status(error.into()))?;
        Ok(crate::grpc_stream::query_stream_response(stream))
    }
}

/// Maps malformed private fields without revealing runtime state.
fn conversion_status(error: PrivateConversionError) -> Status {
    Status::invalid_argument(error.to_string())
}

/// Maps peer pressure, retryable failures, and terminal contract failures separately.
fn dispatch_status(error: DispatchError) -> Status {
    match error {
        DispatchError::Unavailable => Status::unavailable(error.to_string()),
        DispatchError::EligibleSourceLoss { .. } => Status::failed_precondition(error.to_string()),
        DispatchError::Capacity => Status::resource_exhausted(error.to_string()),
        DispatchError::StaleObject | DispatchError::FileNotFound => {
            Status::not_found(error.to_string())
        }
        DispatchError::Terminal => Status::permission_denied(error.to_string()),
        // Distinct from `permission_denied` so the leader can recover the
        // tenant-isolation reason; see `execution_status_error`.
        DispatchError::TenantInvariant => Status::aborted(error.to_string()),
    }
}

/// Maps a failure inside an open Scribe follower stream to its dispatch outcome.
///
/// The stream reads this node's own memtable and staged runs, so a failure is
/// a local fault rather than loss of a remote source: it is terminal at any
/// row. Stale-object and tenant-invariant failures keep their own classes.
fn scribe_stream_error(error: &DataFusionError) -> DispatchError {
    if bifrost_oracle::oracle::is_stale_iceberg_object_error(error) {
        DispatchError::StaleObject
    } else if bifrost_oracle::oracle::is_tenant_invariant_error(error) {
        DispatchError::TenantInvariant
    } else {
        DispatchError::Terminal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::datatypes::{DataType, Field, Schema};
    use bifrost_oracle::scribe::tail_rpc::fixtures;
    use wyrd_spec::vala::api::{ScribeProviderCut, TenantTableBinding};

    use super::super::peer_authority::tests::{AuditCall, RecordingPeerAudit};

    /// Builds the authority over `tail` and the audit its refusals land in.
    fn authority(tail: &Arc<FetchLiveTailService>) -> (FragmentAuthority, Arc<RecordingPeerAudit>) {
        let audit = Arc::new(RecordingPeerAudit::default());
        let authority = FragmentAuthority {
            tail: Arc::clone(tail),
            audit: audit.clone(),
        };
        (authority, audit)
    }

    /// Takes the audits staged since the last call.
    ///
    /// # Panics
    /// Panics when the recording is poisoned.
    fn staged(audit: &RecordingPeerAudit) -> Vec<AuditCall> {
        std::mem::take(&mut *audit.calls.lock().expect("audit mutex"))
    }

    /// A missing capture is audited once: on the system chain while nothing
    /// this Scribe retains has bound a tenant, and on the tenant of the
    /// capture an earlier assignment matched once one has.
    ///
    /// # Panics
    /// Panics when a missing capture is accepted or audited otherwise.
    #[tokio::test]
    async fn a_missing_capture_is_audited_on_the_tenant_already_bound() {
        let fixture = fixtures::staged_generation_fixture();
        let request = fixtures::captured(&fixture.service, &fixture.request).await;
        let tenant = request.binding.tenant;
        let (authority, audit) = authority(&fixture.service);
        let digest = fixtures::permission_digest();
        let partition = request.start_partition.to_wire();
        let reading = |capture_id| FollowerScanAssignment {
            scan_id: "scan".to_owned(),
            binding: TenantTableBinding {
                tenant_id: tenant,
                namespace: "bifrost".to_owned(),
                table: request.binding.table_ref.name.clone(),
            },
            scribe_provider_cut: Some(ScribeProviderCut {
                writer_epoch: 1,
                start_partition: partition,
                end_partition: partition,
                capture_id,
            }),
            schema_fingerprint: "fingerprint".to_owned(),
            required_columns: vec!["value".to_owned()],
        };
        let judge = |assignments: &[FollowerScanAssignment]| {
            authority.captured_table(tenant, request.query_id, digest.as_str(), assignments)
        };
        let (retained, missing) = (reading(request.capture_id), reading(uuid::Uuid::now_v7()));

        assert!(judge(std::slice::from_ref(&retained)).is_ok());
        assert_eq!(staged(&audit), []);
        for (assignments, bound) in [
            ([missing.clone(), retained.clone()], None),
            ([retained, missing], Some(tenant)),
        ] {
            assert!(matches!(judge(&assignments), Err(DispatchError::Terminal)));
            assert_eq!(
                staged(&audit),
                [(bound, BifrostSecurityViolationKind::PeerAssignmentAuthority)]
            );
        }
    }

    /// Only source loss degrades a Scribe fragment and only an assignment that
    /// contradicts the registered table is audited, once, on the bound tenant.
    ///
    /// Resolution classes decided at the Scribe open survive to the dispatch
    /// outcome: a changed incarnation is eligible source loss, and a refused
    /// schema or projection and a local fault are terminal. A failure inside the open local stream is
    /// terminal rather than unavailable.
    ///
    /// # Panics
    ///
    /// Panics when any class maps to a different dispatch outcome or audit.
    #[test]
    fn scribe_fragment_failure_classes_survive_to_dispatch() {
        use PhysicalPlanFollowerError as Failure;

        let fixture = fixtures::staged_generation_fixture();
        let (authority, audit) = authority(&fixture.service);
        let tenant = DataTenantId::new_v7();
        let detail = || "detail".to_owned();

        let refused = Failure::Resolution(FollowerResolutionError::Refused(detail()));
        assert!(matches!(
            authority.start_failure(tenant, &refused),
            DispatchError::Terminal
        ));
        assert_eq!(
            staged(&audit),
            [(
                Some(tenant),
                BifrostSecurityViolationKind::PeerAssignmentAuthority
            )]
        );

        let gone = Failure::Resolution(FollowerResolutionError::SourceLoss(detail()));
        assert!(matches!(
            authority.start_failure(tenant, &gone),
            DispatchError::EligibleSourceLoss { .. }
        ));
        for fault in [
            Failure::Resolution(FollowerResolutionError::Fault(detail())),
            Failure::Execution(detail()),
            Failure::PostResolutionDecode(detail()),
        ] {
            assert!(matches!(
                authority.start_failure(tenant, &fault),
                DispatchError::Terminal
            ));
        }
        assert_eq!(staged(&audit), []);
        assert!(matches!(
            scribe_stream_error(&DataFusionError::Execution("staged decode".to_owned())),
            DispatchError::Terminal
        ));
    }

    /// Proves the private tonic boundary preserves only stale-object failures as not-found.
    #[test]
    fn stale_object_dispatch_status_is_not_found() {
        let stale = dispatch_status(DispatchError::StaleObject);
        let outage = dispatch_status(DispatchError::Unavailable);

        assert_eq!(stale.code(), wyrd_tonic::tonic::Code::NotFound);
        assert_eq!(outage.code(), wyrd_tonic::tonic::Code::Unavailable);
    }

    /// An explicit-empty Scribe result still emits schema then a complete zero-row footer.
    #[test]
    fn empty_scribe_attempt_emits_schema_and_complete_footer() {
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Utf8,
            false,
        )]));
        let mut encoder = AttemptEncoder::default();
        let schema_frame = start_scribe_attempt(&mut encoder, schema).expect("schema starts");
        let footer_frame = encoder
            .finish_physical(
                "empty-scribe-plan",
                wyrd_spec::vala::api::WorkerScanStats::default(),
            )
            .expect("empty result completes");
        assert!(matches!(
            schema_frame,
            wyrd_spec::vala::api::WorkerAttemptFrame::Schema(_)
        ));
        assert!(matches!(
            &footer_frame,
            wyrd_spec::vala::api::WorkerAttemptFrame::Footer(footer)
                if footer.completed && footer.row_count == 0
        ));
    }
}
