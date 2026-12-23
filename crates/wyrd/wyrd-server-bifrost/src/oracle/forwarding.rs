//! Ready-Oracle selection and private mTLS query forwarding.

use std::future::Future;
use std::sync::Arc;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bifrost_oracle::cluster::BifrostPeerTls;
use bifrost_oracle::cluster::{ClusterRegistry, ClusterSnapshot};
use bifrost_oracle::oracle::{
    AuthorizedQueryContext, Oracle, OracleConfig, OraclePlanner, OracleQueryStream, ParsedQuery,
    QueryIpcDecoder,
};
use futures_util::StreamExt;
#[cfg(any(test, feature = "test-support"))]
use tokio::sync::watch::{Sender, error::RecvError};
use wyrd_runtime::Permission;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::{BifrostQueryRequest, NodeId, PeerContext, QueryClass};
use wyrd_spec::vala::error::BifrostError;
use wyrd_tonic::query_conversion::QueryStreamConverter;
use wyrd_tonic::tonic::transport::Channel;
use wyrd_tonic::tonic::{Request, Status};
use wyrd_tonic::wyrd::v1::ForwardQueryRequest;
use wyrd_tonic::wyrd::v1::oracle_peer_service_client::OraclePeerServiceClient;

use super::peer_authority::{ForwardQueryClaims, OraclePeerAuthority};

/// Maximum time a forwarding envelope remains presentable to its selected peer.
const FORWARD_ENVELOPE_TTL: chrono::Duration = chrono::Duration::seconds(15);
/// Maximum encoded query batch accepted from the private forwarding stream.
const MAX_FORWARDED_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// One already-connected remote Oracle selected before any request bytes are delivered.
struct ConnectedOracle {
    /// Connected tonic client that has not yet received the forwarding request.
    client: OraclePeerServiceClient<Channel>,
}

/// Canonical owner for ingress classification, ready-Oracle selection, and forwarding.
pub struct ReadyOracleForwarder {
    /// Current-ready membership authority captured once per query.
    cluster: Arc<ClusterRegistry>,
    /// Local Oracle leader operation, when this replica owns Oracle.
    local_oracle: Option<Arc<Oracle>>,
    /// Stable physical node identity.
    local_node_id: NodeId,
    /// Exact local Oracle fence, absent on non-Oracle replicas.
    local_fence: Option<u64>,
    /// Cluster mTLS identity; absent for a process-local node with no peers.
    tls: Option<BifrostPeerTls>,
    /// Receiver-side envelope checks against this node's own fence and clock.
    authority: Arc<OraclePeerAuthority>,
    /// Side-effect-free ingress classification owner.
    planner: OraclePlanner,
    /// Process workload registry whose CPU lanes ingress parsing runs on.
    workloads: wyrd_runtime::resources::WorkloadManager,
    /// Test-only switch that makes this replica a silent forwarding peer.
    #[cfg(any(test, feature = "test-support"))]
    silent_peer: SilentForwardPeer,
}

/// Test-only switch that stops inbound forwarded queries before any response.
///
/// When armed, the private peer handler parks each forwarded envelope forever
/// before acceptance, so the replica behaves as a connected peer that never
/// answers. The counters let a journey prove that exactly one envelope arrived
/// and that the ingress cancelled the wait rather than leaving it parked.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct SilentForwardPeer {
    /// Whether newly arriving envelopes are parked.
    armed: AtomicBool,
    /// Parked `(arrived, abandoned)` envelope counts, observable by waiters.
    counts: Sender<(usize, usize)>,
}

#[cfg(any(test, feature = "test-support"))]
impl SilentForwardPeer {
    /// Creates a disarmed switch with zero counts.
    fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            counts: Sender::new((0, 0)),
        }
    }

    /// Arms or disarms parking for envelopes that arrive afterwards.
    pub fn set_armed(&self, armed: bool) {
        self.armed.store(armed, Ordering::SeqCst);
    }

    /// Returns how many envelopes were parked and how many of those were dropped.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        *self.counts.borrow()
    }

    /// Waits until at least `abandoned` parked envelopes have been dropped.
    ///
    /// # Errors
    /// Returns an error only if the switch is dropped while waiting.
    pub async fn wait_abandoned(&self, abandoned: usize) -> Result<(), RecvError> {
        self.counts
            .subscribe()
            .wait_for(|counts| counts.1 >= abandoned)
            .await
            .map(|_| ())
    }

    /// Parks forever when armed; returns immediately otherwise.
    ///
    /// The caller's future is cancelled when the peer transport drops the
    /// request, which records the envelope as abandoned.
    pub(crate) async fn hold_if_armed(&self) {
        /// Counts the parked envelope as abandoned when its handler is dropped.
        struct Abandon<'a>(
            /// Shared counts channel whose abandoned total this guard bumps
            /// on drop, which is how a cancelled parked handler is observed.
            &'a Sender<(usize, usize)>,
        );
        impl Drop for Abandon<'_> {
            /// Records cancellation of the parked handler.
            fn drop(&mut self) {
                self.0.send_modify(|counts| counts.1 += 1);
            }
        }
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        self.counts.send_modify(|counts| counts.0 += 1);
        let _abandon = Abandon(&self.counts);
        std::future::pending::<()>().await;
    }
}

/// Presents the cluster-aware forwarder as the Gate's one SQL dispatch seam.
///
/// Gate owns authentication, admission closure, and request accounting; role
/// selection, envelope construction, fencing, and peer transport stay here, on the
/// server tier that owns Wyrd auth, tenancy, and audit.
#[async_trait::async_trait]
impl bifrost_oracle::oracle::OracleQueryDispatch for ReadyOracleForwarder {
    /// Forwards one authorized SQL request to the selected ready Oracle.
    ///
    /// # Errors
    ///
    /// Returns the stable validation, catalog, role, transport, security,
    /// admission, timeout, or execution failure produced by [`Self::forward`].
    async fn dispatch_sql(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError> {
        Box::pin(self.forward(context, request)).await
    }
}

/// Explicit dependencies consumed by the one ready-Oracle forwarding owner.
pub struct ReadyOracleForwarderInputs {
    /// Current-ready membership authority.
    pub cluster: Arc<ClusterRegistry>,
    /// Local Oracle leader operation, when selected on this replica.
    pub local_oracle: Option<Arc<Oracle>>,
    /// Stable physical node identity.
    pub local_node_id: NodeId,
    /// Exact local Oracle fence, when selected.
    pub local_fence: Option<u64>,
    /// Cluster mTLS identity; absent for a process-local node.
    pub tls: Option<BifrostPeerTls>,
    /// Receiver-side envelope checks.
    pub authority: Arc<OraclePeerAuthority>,
    /// Query floor, classification, and boot-resolved default deadline.
    pub config: OracleConfig,
    /// Process workload registry whose CPU lanes ingress parsing runs on.
    pub workloads: wyrd_runtime::resources::WorkloadManager,
}

impl ReadyOracleForwarder {
    /// Composes the one forwarding owner from the shared production dependency graph.
    #[must_use]
    pub fn new(inputs: ReadyOracleForwarderInputs) -> Self {
        let ReadyOracleForwarderInputs {
            cluster,
            local_oracle,
            local_node_id,
            local_fence,
            tls,
            authority,
            config,
            workloads,
        } = inputs;
        Self {
            cluster,
            local_oracle,
            local_node_id,
            local_fence,
            tls,
            authority,
            planner: OraclePlanner::new(config),
            workloads,
            #[cfg(any(test, feature = "test-support"))]
            silent_peer: SilentForwardPeer::new(),
        }
    }

    /// Borrows this replica's test-only silent-peer switch.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub const fn silent_peer_for_test(&self) -> &SilentForwardPeer {
        &self.silent_peer
    }

    /// Routes one already-authenticated public query to an exact ready Oracle.
    ///
    /// The request's deadline is captured first, so it covers the wait for a CPU lane and the
    /// one parse that validates the request, which runs off this async worker. A local leader
    /// executes from that parse; a remote leader receives the unchanged request and validates it
    /// again at its own trust boundary.
    ///
    /// Candidate connections are attempted before the immutable cut is created. Once a local
    /// or connected remote leader is selected and addressed, the request is delivered exactly once;
    /// every delivery-time transport result is terminal and is never retried. The request's
    /// captured deadline also bounds remote delivery until the selected peer first responds.
    ///
    /// # Errors
    /// Returns a closed validation, catalog, role, transport, security, timeout, or execution
    /// failure.
    pub async fn forward(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
    ) -> Result<OracleQueryStream, BifrostError> {
        Self::validate_context(&context)?;
        let duration = self.planner.request_deadline(request.deadline_ms);
        let monotonic_deadline = Instant::now()
            .checked_add(duration)
            .ok_or(BifrostError::QueryTimeout)?;
        let now = chrono::Utc::now();
        let wall_deadline =
            now + chrono::Duration::from_std(duration).map_err(|_| BifrostError::QueryTimeout)?;
        let (request, parsed) = self
            .planner
            .parse_query(
                &self.workloads,
                context.data_tenant_id,
                request,
                monotonic_deadline,
            )
            .await?;
        let snapshot = self.cluster.snapshot();
        let mut candidates = eligible_oracle_candidates(&snapshot);
        if candidates.is_empty() {
            tracing::warn!(
                live_oracles = snapshot.live_oracles().len(),
                "no ready Oracle advertises both query classes; the query is unroutable"
            );
        }
        if let Some(local) = candidates.iter().find(|lease| {
            lease.key.node_id == self.local_node_id
                && self
                    .local_oracle
                    .as_ref()
                    .is_some_and(|oracle| oracle.is_ready())
                && self.local_fence == Some(lease.fencing_token)
        }) {
            let claims = ForwardingAttempt {
                context,
                request,
                now,
                wall_deadline,
            }
            .into_claims((local.key.node_id, local.fencing_token))?;
            // Same process: the context is already authorized here, so it is not
            // encoded only to be decoded again, and the request is not parsed again.
            return self.execute_local(claims, Some(parsed)).await;
        }
        // A remote leader validates the request itself; this parse only refused bad SQL early.
        drop(parsed);
        let remote_candidates = candidates
            .drain(..)
            .filter(|lease| lease.key.node_id != self.local_node_id)
            .map(|candidate| {
                (
                    candidate.key.node_id,
                    candidate.fencing_token,
                    candidate.address.clone(),
                )
            });
        route_remote_once(
            remote_candidates,
            monotonic_deadline,
            ForwardingAttempt {
                context,
                request,
                now,
                wall_deadline,
            },
            |_node_id, address| self.connect(address),
            |claims| {
                claims
                    .to_context()
                    .map_err(|_| BifrostError::QueryPeerSecurity)
            },
            |_leader, client, context| self.forward_remote(ConnectedOracle { client }, context),
        )
        .await
    }

    /// Checks and executes one forwarding envelope on this replica's local Oracle.
    ///
    /// The envelope arrives over the cluster mTLS channel (or in-process) and
    /// carries the ingress replica's already-authorized caller context. This
    /// receiver checks audience, its own current fence, expiry, deadline, and
    /// the carried policy projection before any planning. The elected leader
    /// pins and plans the query itself, so no catalog snapshot travels beside it.
    ///
    /// # Errors
    /// Returns a closed policy, role-fence, deadline, or query failure.
    pub async fn accept(&self, context: PeerContext) -> Result<OracleQueryStream, BifrostError> {
        let fence = self
            .local_fence
            .ok_or(BifrostError::OracleRoleUnavailable)?;
        let claims = self
            .authority
            .verify_forward_query(&context, self.local_node_id, fence, chrono::Utc::now())
            .map_err(|_| BifrostError::QueryPeerSecurity)?;
        self.execute_local(claims, None).await
    }

    /// Runs already-authorized forwarding claims on this replica's local Oracle.
    ///
    /// Both entries reach here: a remote envelope after peer-context verification,
    /// and a same-process selection whose context this node verified itself.
    /// The claims are still checked against this Oracle's audience and fence.
    /// `parsed` is this process's own parse of the claims' request; a remote
    /// envelope carries none, so the Oracle validates and parses its request.
    ///
    /// # Errors
    /// Returns a closed role-fence, deadline, or query failure.
    async fn execute_local(
        &self,
        claims: ForwardQueryClaims,
        parsed: Option<ParsedQuery>,
    ) -> Result<OracleQueryStream, BifrostError> {
        let fence = self
            .local_fence
            .ok_or(BifrostError::OracleRoleUnavailable)?;
        Self::validate_claims(&claims, self.local_node_id, fence)?;
        let oracle = self
            .local_oracle
            .as_ref()
            .ok_or(BifrostError::OracleRoleUnavailable)?;
        let ForwardQueryClaims {
            context,
            request,
            absolute_deadline_ms,
            ..
        } = claims;
        match parsed {
            Some(parsed) => {
                oracle
                    .query_parsed_with_deadline(context, request, parsed, absolute_deadline_ms)
                    .await
            }
            None => {
                oracle
                    .query_sql_with_deadline(context, request, absolute_deadline_ms)
                    .await
            }
        }
    }

    /// Encodes a shortened ingress budget and exercises ordinary acceptance.
    ///
    /// Test-only callers supply an already authorized context; envelope checks,
    /// fencing and Oracle preparation remain production code.
    ///
    /// # Errors
    /// Returns role, encoding, validation or query errors from normal acceptance.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn accept_with_deadline_for_test(
        &self,
        context: AuthorizedQueryContext,
        request: BifrostQueryRequest,
        deadline_ms: i64,
    ) -> Result<OracleQueryStream, BifrostError> {
        let claims = ForwardingAttempt {
            context,
            request,
            now: chrono::Utc::now(),
            wall_deadline: chrono::DateTime::from_timestamp_millis(deadline_ms)
                .ok_or(BifrostError::QueryTimeout)?,
        }
        .into_claims((
            self.local_node_id,
            self.local_fence
                .ok_or(BifrostError::OracleRoleUnavailable)?,
        ))?;
        let context = claims
            .to_context()
            .map_err(|_| BifrostError::QueryPeerSecurity)?;
        self.accept(context).await
    }

    /// Connects one endpoint without sending any query envelope bytes.
    ///
    /// The client lifts tonic's 4 MiB default decode cap: a forwarded query
    /// frame carries one result batch the owning leader already materialized,
    /// and a batch of acknowledged rows can exceed 4 MiB.
    ///
    /// # Errors
    /// Returns peer-security failure for missing or invalid TLS, and role
    /// unavailability when the endpoint cannot be reached.
    async fn connect(
        &self,
        address: String,
    ) -> Result<OraclePeerServiceClient<Channel>, BifrostError> {
        let endpoint = self
            .tls
            .as_ref()
            .ok_or(BifrostError::QueryPeerSecurity)?
            .endpoint(address)
            .map_err(|_| BifrostError::QueryPeerSecurity)?;
        endpoint
            .connect()
            .await
            .map(|channel| {
                OraclePeerServiceClient::new(channel).max_decoding_message_size(usize::MAX)
            })
            .map_err(|_| BifrostError::OracleRoleUnavailable)
    }

    /// Delivers one envelope exactly once over an already-connected mTLS channel.
    ///
    /// # Errors
    /// Returns peer-security failures for invalid response metadata,
    /// the leader's preparation timeout, or an execution failure for other
    /// delivery/stream failures. No delivery failure is retried.
    async fn forward_remote(
        &self,
        mut connected: ConnectedOracle,
        context: PeerContext,
    ) -> Result<OracleQueryStream, BifrostError> {
        let request = Request::new(ForwardQueryRequest {
            context: Some(context.into()),
        });
        let response = connected
            .client
            .forward_query(request)
            .await
            .map_err(forwarded_query_error)?;
        let schema_fingerprint = response
            .metadata()
            .get("x-wyrd-schema-fingerprint")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .ok_or(BifrostError::QueryPeerSecurity)?
            .to_owned();
        // A forwarded stream projects the executing Oracle's own deadline. A
        // missing or unparsable value is a protocol failure rather than a
        // locally invented budget, because the remote leader is the only owner
        // that knows when this query stops.
        let deadline_ms = response
            .metadata()
            .get("x-wyrd-query-deadline-ms")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<i64>().ok())
            .filter(|deadline| *deadline >= 0)
            .ok_or(BifrostError::QueryPeerSecurity)?;
        let mut wire = response.into_inner();
        let frames = async_stream::stream! {
            let mut converter = QueryStreamConverter::new();
            let mut ipc = ForwardedQueryIpc::new();
            while let Some(frame) = wire.next().await {
                let Ok(frame) = frame else {
                    yield Err(BifrostError::QueryExecutionFailed);
                    break;
                };
                let counted = match frame.frame.as_ref() {
                    Some(wyrd_tonic::wyrd::v1::query_stream_frame::Frame::Schema(schema)) => {
                        ipc.accept_schema(&schema.arrow_ipc_schema).map(|()| None)
                    }
                    Some(wyrd_tonic::wyrd::v1::query_stream_frame::Frame::Batch(batch)) => {
                        ipc.batch_rows(&batch.arrow_ipc_batch).map(Some)
                    }
                    Some(wyrd_tonic::wyrd::v1::query_stream_frame::Frame::Terminal(terminal)) => {
                        // An empty end-of-stream is the converter's contract to
                        // judge; a present one must be a valid stream close.
                        ipc.close(&terminal.arrow_ipc_eos).map(|()| None)
                    }
                    None => Ok(None),
                };
                let batch_rows = match counted {
                    Ok(rows) => rows,
                    Err(error) => {
                        yield Err(error);
                        break;
                    }
                };
                match converter.convert(frame, batch_rows) {
                    Ok(frame) => yield Ok(frame),
                    Err(_) => {
                        yield Err(BifrostError::QueryPeerSecurity);
                        break;
                    }
                }
            }
        };
        Ok(OracleQueryStream::from_forwarded(
            schema_fingerprint,
            deadline_ms,
            Box::pin(frames),
            tokio_util::sync::CancellationToken::new(),
        ))
    }

    /// Validates the carried public-caller policy projection.
    fn validate_context(context: &AuthorizedQueryContext) -> Result<(), BifrostError> {
        if context.principal.tenant_id != context.data_tenant_id
            || context.permission != Permission::bifrost_query_read()
            || !context.principal.effective_permissions.reads_bifrost()
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        Ok(())
    }

    /// Validates every redundant cut/envelope binding before local leadership begins.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryPeerSecurity`] when a binding does not match
    /// this node, and [`BifrostError::QueryTimeout`] when an authentic claim's
    /// deadline has already passed.
    fn validate_claims(
        claims: &ForwardQueryClaims,
        local_node_id: NodeId,
        local_fence: u64,
    ) -> Result<(), BifrostError> {
        Self::validate_context(&claims.context)?;
        claims
            .request
            .validate()
            .map_err(|_| BifrostError::QueryPeerSecurity)?;
        if claims.audience != local_node_id
            || claims.worker_fence != local_fence
            || uuid::Uuid::parse_str(claims.context.request_id.as_str()).is_err()
        {
            return Err(BifrostError::QueryPeerSecurity);
        }
        if claims.absolute_deadline_ms <= chrono::Utc::now().timestamp_millis() {
            return Err(BifrostError::QueryTimeout);
        }
        Ok(())
    }
}

/// Restores a remote Oracle's typed query error from its gRPC response.
fn forwarded_query_error(status: Status) -> BifrostError {
    if status.code() == wyrd_tonic::tonic::Code::DeadlineExceeded {
        return BifrostError::QueryTimeout;
    }
    match wyrd_client::error::from_grpc_status(&status) {
        WyrdError::Vala { error } => error,
        _ => BifrostError::QueryExecutionFailed,
    }
}

/// Returns ready Oracle leases in stable snapshot order.
///
/// The class is derived from the physical root the elected leader builds, which
/// is after selection, so a candidate must advertise both classes to be routable.
fn eligible_oracle_candidates(
    snapshot: &ClusterSnapshot,
) -> Vec<wyrd_spec::vala::api::ClusterRoleLease> {
    let mut candidates = snapshot
        .live_oracles()
        .into_iter()
        .filter(|lease| {
            lease.ready
                && match &lease.capabilities {
                    wyrd_spec::vala::api::ClusterCapabilities::OracleV1(capabilities) => {
                        capabilities
                            .supported_classes
                            .contains(&QueryClass::Interactive)
                            && capabilities
                                .supported_classes
                                .contains(&QueryClass::Analytical)
                    }
                    wyrd_spec::vala::api::ClusterCapabilities::ScribeV1(_) => false,
                }
                && lease.fencing_token > 0
        })
        .cloned()
        .collect::<Vec<_>>();
    candidates.sort_by_key(|lease| lease.key.node_id);
    candidates
}

/// Connects to at most two immutable-snapshot candidates before any envelope delivery.
async fn connect_before_delivery<T, I, F, Fut>(
    candidates: I,
    deadline: Instant,
    mut connect: F,
) -> Result<((NodeId, u64), T), BifrostError>
where
    I: IntoIterator<Item = (NodeId, u64, String)>,
    F: FnMut(NodeId, String) -> Fut,
    Fut: Future<Output = Result<T, BifrostError>>,
{
    for (node_id, fencing_token, address) in candidates.into_iter().take(2) {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or(BifrostError::QueryTimeout)?;
        if let Ok(Ok(connected)) = tokio::time::timeout(remaining, connect(node_id, address)).await
        {
            return Ok(((node_id, fencing_token), connected));
        }
    }
    Err(BifrostError::OracleRoleUnavailable)
}

/// Owns remote selection, same-snapshot envelope construction, and one terminal delivery.
///
/// The one monotonic query `deadline` captured at ingress bounds both candidate
/// connection and the selected delivery through receipt of the peer's first
/// response. On expiry the in-flight delivery future is dropped, cancelling its
/// pending peer call, and no successor is attempted.
///
/// # Errors
/// Returns [`BifrostError::OracleRoleUnavailable`] when no candidate connects,
/// [`BifrostError::QueryTimeout`] when the deadline passes before connection or
/// before delivery returns, or the envelope or delivery failure unchanged.
async fn route_remote_once<C, E, O, I, CF, CFut, EF, DF, DFut>(
    candidates: I,
    deadline: Instant,
    attempt: ForwardingAttempt,
    connect: CF,
    make_envelope: EF,
    deliver: DF,
) -> Result<O, BifrostError>
where
    I: IntoIterator<Item = (NodeId, u64, String)>,
    CF: FnMut(NodeId, String) -> CFut,
    CFut: Future<Output = Result<C, BifrostError>>,
    EF: FnOnce(&ForwardQueryClaims) -> Result<E, BifrostError>,
    DF: FnOnce((NodeId, u64), C, E) -> DFut,
    DFut: Future<Output = Result<O, BifrostError>>,
{
    let (leader, connected) = connect_before_delivery(candidates, deadline, connect).await?;
    let claims = attempt.into_claims(leader)?;
    let envelope = make_envelope(&claims)?;
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .ok_or(BifrostError::QueryTimeout)?;
    tokio::time::timeout(remaining, deliver(leader, connected, envelope))
        .await
        .map_err(|_| BifrostError::QueryTimeout)?
}

/// The caller-supplied inputs one forwarding attempt encodes into its envelope.
///
/// Every field is fixed before a leader is chosen, so they travel as one value
/// through candidate connection and are consumed exactly once when the elected
/// leader is known. Keeping them together also guarantees a retry cannot mix
/// inputs from two different attempts.
pub(crate) struct ForwardingAttempt {
    /// Authenticated caller identity and request id for this attempt.
    pub context: AuthorizedQueryContext,
    /// The query being forwarded, unchanged from ingress.
    pub request: BifrostQueryRequest,
    /// Ingress wall clock, used for envelope TTL and snapshot-age accounting.
    pub now: chrono::DateTime<chrono::Utc>,
    /// One absolute deadline captured at ingress and propagated unchanged.
    pub wall_deadline: chrono::DateTime<chrono::Utc>,
}

impl ForwardingAttempt {
    /// Builds the one envelope payload for the elected leader.
    ///
    /// The envelope binds authorization only: audience, leader fence, expiry,
    /// the authenticated context, the unchanged request body, and the absolute
    /// deadline. The leader pins its own participant cut.
    ///
    /// # Errors
    /// Returns [`BifrostError::QueryPeerSecurity`] when the request id is not a
    /// UUID.
    fn into_claims(self, leader: (NodeId, u64)) -> Result<ForwardQueryClaims, BifrostError> {
        let Self {
            context,
            request,
            now,
            wall_deadline,
        } = self;
        if uuid::Uuid::parse_str(context.request_id.as_str()).is_err() {
            return Err(BifrostError::QueryPeerSecurity);
        }
        Ok(ForwardQueryClaims {
            protocol_version: 1,
            audience: leader.0,
            worker_fence: leader.1,
            expires_at_ms: (now + FORWARD_ENVELOPE_TTL)
                .min(wall_deadline)
                .timestamp_millis(),
            context,
            request,
            absolute_deadline_ms: wall_deadline.timestamp_millis(),
        })
    }
}

/// Stateful Arrow IPC reader for one forwarded query stream.
///
/// A forwarded stream carries the leader's single split IPC stream: one schema
/// prefix, one bare delta per batch, and one end-of-stream delta on the
/// terminal. Row counts therefore cannot be recovered from a batch fragment in
/// isolation, so the forwarder retains one decoder for the whole stream and
/// charges the per-fragment byte ceiling before feeding it.
struct ForwardedQueryIpc {
    /// Decoder retaining schema and dictionary state across fragments.
    decoder: QueryIpcDecoder,
}

impl ForwardedQueryIpc {
    /// Creates a reader positioned before the required schema fragment.
    fn new() -> Self {
        Self {
            decoder: QueryIpcDecoder::new(),
        }
    }

    /// Consumes the stream's single schema fragment.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the fragment exceeds
    /// the forwarded ceiling, is not exactly one schema message, or repeats.
    fn accept_schema(&mut self, bytes: &[u8]) -> Result<(), BifrostError> {
        Self::check_bounds(bytes)?;
        self.decoder
            .accept_schema(bytes)
            .map(|_schema| ())
            .map_err(|_| BifrostError::QueryExecutionFailed)
    }

    /// Counts rows in one bounded batch fragment before protocol conversion.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when the fragment exceeds
    /// the forwarded ceiling, does not decode to exactly one batch of the
    /// stream schema, or its row count overflows `u64`.
    fn batch_rows(&mut self, bytes: &[u8]) -> Result<u64, BifrostError> {
        Self::check_bounds(bytes)?;
        let batch = self
            .decoder
            .accept_batch(bytes)
            .map_err(|_| BifrostError::QueryExecutionFailed)?;
        u64::try_from(batch.num_rows()).map_err(|_| BifrostError::QueryExecutionFailed)
    }

    /// Consumes the terminal's end-of-stream delta when it carries one.
    ///
    /// An empty delta is left to the shared converter, which owns the rule that
    /// a successful terminal must close its stream and a failed one must not.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] when a present delta is
    /// not a valid close for this stream.
    fn close(&mut self, bytes: &[u8]) -> Result<(), BifrostError> {
        if bytes.is_empty() {
            return Ok(());
        }
        Self::check_bounds(bytes)?;
        self.decoder
            .accept_eos(bytes)
            .map_err(|_| BifrostError::QueryExecutionFailed)
    }

    /// Refuses any fragment larger than the forwarded per-fragment ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`BifrostError::QueryExecutionFailed`] for an oversized fragment.
    fn check_bounds(bytes: &[u8]) -> Result<(), BifrostError> {
        if bytes.len() > MAX_FORWARDED_BATCH_BYTES {
            return Err(BifrostError::QueryExecutionFailed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;
    use wyrd_runtime::permission::PermissionSet;
    use wyrd_runtime::{Principal, PrincipalKind};
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{
        AuthMethod, ClusterCapabilities, ClusterNodeKey, ClusterRole, ClusterRoleLease,
        OracleCapabilitiesV1,
    };

    /// A remote RBAC denial remains a denial after crossing gRPC.
    #[test]
    fn forwarded_query_error_preserves_query_forbidden() {
        let status = crate::grpc_stream::query_status(BifrostError::QueryForbidden.into());
        assert!(matches!(
            forwarded_query_error(status),
            BifrostError::QueryForbidden
        ));
    }

    /// An authentic envelope whose deadline has passed is a timeout, while a
    /// mismatched audience stays a peer-security refusal.
    #[test]
    fn expired_claims_time_out_and_foreign_claims_stay_refused() {
        let now = chrono::Utc::now();
        let node = NodeId::new(uuid::Uuid::from_u128(7));
        let (context, request) = query_input();
        let expired = ForwardingAttempt {
            context,
            request,
            now,
            wall_deadline: now - chrono::Duration::milliseconds(1),
        }
        .into_claims((node, 9))
        .expect("claims build");
        assert!(matches!(
            ReadyOracleForwarder::validate_claims(&expired, node, 9),
            Err(BifrostError::QueryTimeout)
        ));
        let foreign = NodeId::new(uuid::Uuid::from_u128(8));
        assert!(matches!(
            ReadyOracleForwarder::validate_claims(&expired, foreign, 9),
            Err(BifrostError::QueryPeerSecurity)
        ));
    }

    /// Encodes one split query IPC stream exactly as the leader emits it.
    ///
    /// Returns the schema fragment, one bare fragment per written batch, and
    /// the end-of-stream fragment carried by the terminal frame.
    ///
    /// # Panics
    ///
    /// Panics when the fixture batches cannot be encoded.
    fn split_ipc_stream(batches: &[&[i64]]) -> (Vec<u8>, Vec<Vec<u8>>, Vec<u8>) {
        use arrow::array::Int64Array;
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;

        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let mut writer = arrow::ipc::writer::StreamWriter::try_new(Vec::new(), schema.as_ref())
            .expect("schema writer starts");
        let prefix = std::mem::take(writer.get_mut());
        let fragments = batches
            .iter()
            .map(|values| {
                let batch = RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(values.to_vec()))],
                )
                .expect("fixture batch is valid");
                writer.write(&batch).expect("fixture batch writes");
                std::mem::take(writer.get_mut())
            })
            .collect();
        writer.finish().expect("fixture writer finishes");
        (prefix, fragments, std::mem::take(writer.get_mut()))
    }

    /// Forwarding counts rows through one stateful decoder for the whole stream.
    ///
    /// A forwarded batch fragment carries no schema of its own, so the
    /// forwarder must retain the leader's stream state, refuse fragments that
    /// arrive out of order or oversized, and accept the terminal close.
    #[test]
    fn stateful_ipc_decoder_contract() {
        let (prefix, fragments, eos) = split_ipc_stream(&[&[1, 2], &[3]]);

        let mut ipc = ForwardedQueryIpc::new();
        assert!(
            ipc.batch_rows(&fragments[0]).is_err(),
            "a batch fragment before the schema is refused"
        );

        let mut ipc = ForwardedQueryIpc::new();
        ipc.accept_schema(&prefix)
            .expect("schema fragment accepted");
        assert!(
            ipc.accept_schema(&prefix).is_err(),
            "a forwarded stream carries exactly one schema"
        );
        assert_eq!(ipc.batch_rows(&fragments[0]).expect("first fragment"), 2);
        assert_eq!(ipc.batch_rows(&fragments[1]).expect("second fragment"), 1);
        ipc.close(&eos).expect("terminal end-of-stream accepted");
        assert!(
            ipc.close(&eos).is_err(),
            "a forwarded stream closes exactly once"
        );

        let mut ipc = ForwardedQueryIpc::new();
        ipc.accept_schema(&prefix)
            .expect("schema fragment accepted");
        assert!(
            ipc.batch_rows(&vec![0; MAX_FORWARDED_BATCH_BYTES + 1])
                .is_err(),
            "an oversized fragment is refused before decoding"
        );

        let mut ipc = ForwardedQueryIpc::new();
        ipc.accept_schema(&prefix)
            .expect("schema fragment accepted");
        ipc.close(&Vec::new())
            .expect("an absent end-of-stream is left to the converter");
    }

    /// Builds one ready Oracle lease with deterministic snapshot ordering.
    fn oracle_lease(ordinal: u128, fencing_token: u64) -> ClusterRoleLease {
        let now = chrono::Utc::now();
        ClusterRoleLease {
            key: ClusterNodeKey {
                node_id: NodeId::new(uuid::Uuid::from_u128(ordinal)),
                role: ClusterRole::Oracle,
            },
            address: format!("http://127.0.0.1:{}", 20_000 + ordinal),
            fencing_token,
            capability_version: 1,
            capabilities: ClusterCapabilities::OracleV1(OracleCapabilitiesV1 {
                storage_protocol_version: 1,
                cpu_cores: 2.0,
                memory_budget_bytes: 1024,
                cpu_cores_per_slot: 1.0,
                memory_bytes_per_slot: 512,
                raw_slots: 2,
                usable_slots: 2,
                supported_classes: vec![QueryClass::Interactive, QueryClass::Analytical],
                max_workers_per_query: 2,
            }),
            ready: true,
            started_at: now,
            heartbeat_at: now,
        }
    }

    /// Builds one valid authenticated query envelope input.
    ///
    /// # Panics
    ///
    /// Panics when `AuthorizedQueryContext::try_new` refuses the tenant-bound
    /// principal holding `bifrost_query_read`.
    fn query_input() -> (AuthorizedQueryContext, BifrostQueryRequest) {
        let tenant = wyrd_spec::DataTenantId::new_v7();
        let permission = Permission::bifrost_query_read();
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter([permission.clone()]),
        );
        let context = AuthorizedQueryContext::try_new(
            principal,
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            permission,
        )
        .expect("tenant-bound query context");
        let request = BifrostQueryRequest {
            params: Vec::new(),
            sql: "SELECT value FROM bifrost.bifrost.events".to_owned(),
            deadline_ms: Some(5_000),
            profile: false,
            row_limit: None,
        };
        (context, request)
    }

    /// O2 retries only proven pre-delivery connect failure and never ambiguous delivery.
    #[tokio::test]
    async fn ready_oracle_forwarding_retry_boundary_is_causal_and_one_cut() {
        let observed_at = chrono::Utc::now();
        let leases = vec![
            oracle_lease(1, 11),
            oracle_lease(2, 22),
            oracle_lease(3, 33),
        ];
        let snapshot = ClusterSnapshot::observed(leases.clone(), observed_at);
        let candidates = || {
            eligible_oracle_candidates(&snapshot)
                .into_iter()
                .map(|lease| (lease.key.node_id, lease.fencing_token, lease.address))
        };
        let first = leases[0].key.node_id;
        let second = leases[1].key.node_id;
        let wall_deadline = observed_at + chrono::Duration::seconds(5);
        let connect_order = Arc::new(Mutex::new(Vec::new()));
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let (context, request) = query_input();
        route_remote_once(
            candidates(),
            Instant::now() + Duration::from_secs(1),
            ForwardingAttempt {
                context,
                request,
                now: observed_at,
                wall_deadline,
            },
            {
                let connect_order = Arc::clone(&connect_order);
                move |node_id, _address| {
                    connect_order
                        .lock()
                        .expect("connect-order lock")
                        .push(node_id);
                    async move {
                        if node_id == first {
                            Err(BifrostError::OracleRoleUnavailable)
                        } else {
                            Ok(())
                        }
                    }
                }
            },
            |claims| Ok(claims.clone()),
            {
                let delivered = Arc::clone(&delivered);
                move |leader, (), envelope: ForwardQueryClaims| {
                    delivered.lock().expect("delivery lock").push((
                        leader,
                        envelope.audience,
                        envelope.worker_fence,
                    ));
                    async { Ok(()) }
                }
            },
        )
        .await
        .expect("second pre-delivery candidate receives the one envelope");
        assert_eq!(
            *connect_order.lock().expect("connect-order lock"),
            vec![first, second],
            "the third snapshot candidate is outside the two-connect ceiling"
        );
        {
            let delivered = delivered.lock().expect("delivery lock");
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0].0, (second, 22));
            assert_eq!((delivered[0].1, delivered[0].2), (second, 22));
        }

        let ambiguous_connect_order = Arc::new(Mutex::new(Vec::new()));
        let ambiguous_deliveries = Arc::new(Mutex::new(Vec::new()));
        let (context, request) = query_input();
        let error = route_remote_once(
            candidates(),
            Instant::now() + Duration::from_secs(1),
            ForwardingAttempt {
                context,
                request,
                now: observed_at,
                wall_deadline,
            },
            {
                let ambiguous_connect_order = Arc::clone(&ambiguous_connect_order);
                move |node_id, _address| {
                    ambiguous_connect_order
                        .lock()
                        .expect("ambiguous connect-order lock")
                        .push(node_id);
                    async { Ok(()) }
                }
            },
            |claims| Ok(claims.clone()),
            {
                let ambiguous_deliveries = Arc::clone(&ambiguous_deliveries);
                move |leader, (), envelope: ForwardQueryClaims| {
                    ambiguous_deliveries
                        .lock()
                        .expect("ambiguous delivery lock")
                        .push((leader, envelope.audience));
                    async { Err::<(), _>(BifrostError::QueryExecutionFailed) }
                }
            },
        )
        .await;
        assert!(matches!(error, Err(BifrostError::QueryExecutionFailed)));
        assert_eq!(
            *ambiguous_connect_order
                .lock()
                .expect("ambiguous connect-order lock"),
            vec![first],
            "delivery ambiguity cannot connect another candidate"
        );
        assert_eq!(
            ambiguous_deliveries
                .lock()
                .expect("ambiguous delivery lock")
                .len(),
            1,
            "the one envelope is delivered once and never replayed"
        );
        assert_eq!(
            ambiguous_deliveries
                .lock()
                .expect("ambiguous delivery lock")[0]
                .0,
            (first, 11)
        );
    }

    /// Records whether a pending delivery future was dropped rather than completed.
    struct DropProbe(
        /// Flag set when the probe drops; the test reads it to prove expiry
        /// cancelled the in-flight delivery instead of leaving it pending.
        Arc<AtomicBool>,
    );

    impl Drop for DropProbe {
        /// Marks the owning delivery wait as cancelled.
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A connected peer that never answers cannot hold delivery past the query deadline.
    ///
    /// Paused time advances only once every task is idle on a timer, so the
    /// test is deterministic: the silent delivery is cancelled with the typed
    /// timeout, exactly one envelope was delivered, and no other candidate is
    /// connected afterwards.
    ///
    /// # Panics
    ///
    /// Panics if expiry is not a typed query timeout, the delivery future is
    /// not dropped, more than one envelope is delivered, or a successor
    /// candidate is connected.
    #[tokio::test(start_paused = true)]
    async fn silent_selected_delivery_times_out_once_and_is_cancelled() {
        let observed_at = chrono::Utc::now();
        let leases = vec![oracle_lease(1, 11), oracle_lease(2, 22)];
        let snapshot = ClusterSnapshot::observed(leases, observed_at);
        let connects = Arc::new(Mutex::new(0_usize));
        let deliveries = Arc::new(Mutex::new(0_usize));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (context, request) = query_input();
        let error = route_remote_once(
            eligible_oracle_candidates(&snapshot)
                .into_iter()
                .map(|lease| (lease.key.node_id, lease.fencing_token, lease.address)),
            Instant::now() + Duration::from_millis(50),
            ForwardingAttempt {
                context,
                request,
                now: observed_at,
                wall_deadline: observed_at + chrono::Duration::milliseconds(50),
            },
            {
                let connects = Arc::clone(&connects);
                move |_node_id, _address| {
                    *connects.lock().expect("connect lock") += 1;
                    async { Ok(()) }
                }
            },
            |claims| Ok(claims.clone()),
            {
                let deliveries = Arc::clone(&deliveries);
                let cancelled = Arc::clone(&cancelled);
                move |_leader, (), _envelope: ForwardQueryClaims| {
                    *deliveries.lock().expect("delivery lock") += 1;
                    async move {
                        let _probe = DropProbe(cancelled);
                        std::future::pending::<Result<(), BifrostError>>().await
                    }
                }
            },
        )
        .await;
        assert!(matches!(error, Err(BifrostError::QueryTimeout)));
        assert!(
            cancelled.load(Ordering::SeqCst),
            "expiry drops the in-flight delivery wait"
        );
        assert_eq!(*deliveries.lock().expect("delivery lock"), 1);
        assert_eq!(
            *connects.lock().expect("connect lock"),
            1,
            "a timed-out delivery starts no successor"
        );
    }
}
