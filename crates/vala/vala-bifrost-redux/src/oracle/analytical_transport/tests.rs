use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use prost::Message as _;
use tower::Service as _;

use super::super::analytical::{AnalyticalStageIngressConfig, DataFusionQueryId, PublicQueryId};
use super::super::peer::AuthorizedStage;
use super::*;

/// Builds one https destination entry for a cut fixture.
fn destination(port: u16, node: u128, fence: u64) -> (Url, AnalyticalDestination) {
    (
        Url::parse(&format!("https://127.0.0.1:{port}/")).expect("fixture endpoint parses"),
        AnalyticalDestination {
            node_id: NodeId::new(Uuid::from_u128(node)),
            fence,
            reservation_id: format!("reservation-{node}"),
        },
    )
}

/// Reports whether two frozen destinations name the same identity.
fn same_destination(left: Option<AnalyticalDestination>, right: &AnalyticalDestination) -> bool {
    left.is_some_and(|left| {
        left.node_id == right.node_id
            && left.fence == right.fence
            && left.reservation_id == right.reservation_id
    })
}

/// A frozen cut is the complete and only addressable destination set.
///
/// Locks the three properties the immutability claim rests on: a cut round
/// trips through its signed wire form unchanged, an endpoint outside it
/// resolves to nothing at all rather than to a live lookup, and a plaintext
/// endpoint never enters a cut in either direction. The last is what keeps
/// a coordinator from being talked down to an unauthenticated channel by
/// the contents of a ticket it received.
#[test]
fn a_frozen_cut_is_the_only_addressable_destination_set() {
    let (url, identity) = destination(50052, 1, 4);
    let cut = AnalyticalParticipantCut::freeze(HashMap::from([(url.clone(), identity.clone())]))
        .expect("an https cut freezes");

    assert!(same_destination(cut.destination(&url), &identity));
    assert_eq!(cut.urls(), vec![url.clone()]);
    let outside = Url::parse("https://127.0.0.1:50053/").expect("fixture endpoint parses");
    assert!(
        cut.destination(&outside).is_none(),
        "an endpoint outside the cut must resolve to no destination"
    );

    let adopted = AnalyticalParticipantCut::adopt(cut.wire()).expect("a signed cut is adopted");
    assert!(same_destination(adopted.destination(&url), &identity));
    assert!(
        adopted.destination(&outside).is_none(),
        "adoption must not widen the cut it received"
    );

    let plaintext =
        Url::parse("http://127.0.0.1:50052/").expect("fixture plaintext endpoint parses");
    assert!(
        AnalyticalParticipantCut::freeze(HashMap::from([(plaintext, identity.clone())])).is_err(),
        "a plaintext endpoint must never enter a frozen cut"
    );
    assert!(
        AnalyticalParticipantCut::adopt(&[StageParticipantV1 {
            node_id: Uuid::from_u128(1).as_bytes().to_vec(),
            fence: 4,
            address: "http://127.0.0.1:50052/".to_owned(),
            reservation_id: identity.reservation_id,
        }])
        .is_err(),
        "a plaintext endpoint must never be adopted from a ticket"
    );
}

/// A cut's signed form depends on its membership, never on iteration order.
///
/// The wire form is signed, so two coordinators that froze the same
/// participants must produce byte-identical claims; a `HashMap` iteration
/// order leaking into the signature would make an otherwise identical
/// ticket verify or not by chance.
#[test]
fn a_frozen_cut_encodes_independently_of_iteration_order() {
    let entries = [
        destination(50052, 1, 4),
        destination(50053, 2, 5),
        destination(50054, 3, 6),
    ];
    let forward =
        AnalyticalParticipantCut::freeze(entries.iter().cloned().collect()).expect("freezes");
    let reversed =
        AnalyticalParticipantCut::freeze(entries.iter().rev().cloned().collect()).expect("freezes");
    assert_eq!(forward.wire(), reversed.wire());
}

/// A cut larger than the addressable bound is refused in both directions.
///
/// The bound exists so a forged claim cannot grow a receiver's destination
/// table without limit, which only holds if the freezing side is bounded
/// too — otherwise a coordinator could mint what no receiver may adopt.
#[test]
fn a_cut_beyond_the_participant_bound_is_refused() {
    let oversized = (0..=MAX_STAGE_PARTICIPANTS)
        .map(|index| {
            destination(
                50052 + u16::try_from(index).expect("fixture index fits a port offset"),
                u128::try_from(index).expect("fixture index fits a node identity") + 1,
                4,
            )
        })
        .collect::<HashMap<_, _>>();
    assert!(
        AnalyticalParticipantCut::freeze(oversized.clone()).is_err(),
        "an oversized cut must not freeze"
    );
    let wire = oversized
        .into_iter()
        .map(|(url, destination)| StageParticipantV1 {
            node_id: destination.node_id.as_uuid().as_bytes().to_vec(),
            fence: destination.fence,
            reservation_id: destination.reservation_id,
            address: url.to_string(),
        })
        .collect::<Vec<_>>();
    assert!(
        AnalyticalParticipantCut::adopt(&wire).is_err(),
        "an oversized cut must not be adopted"
    );
}

/// gRPC path of upstream's worker metadata call.
///
/// Named here rather than in production code because nothing in production
/// dispatches on it: it carries no graph identity and no query work, so it
/// takes no stage ticket and falls through the governed-path table's
/// fail-closed arm like any other unrecognized method.
const WORKER_INFO_PATH: &str = "/worker.WorkerService/GetWorkerInfo";

/// Only the two stage-carrying gRPC paths are governed; every other path,
/// upstream's worker-metadata call included, is refused.
///
/// Pins the fail-closed direction of the path table: a method this layer
/// does not understand must resolve to no operation, because an
/// unrecognized path cannot be bound to a stage ticket and therefore
/// cannot be authorized. Worker metadata is named explicitly because it is
/// the one real upstream method that legitimately carries no graph
/// identity; it still reaches a follower only through the mTLS peer plane,
/// like every other east-west call.
#[test]
fn governed_operation_names_only_the_two_stage_paths() {
    assert_eq!(
        governed_operation(COORDINATOR_CHANNEL_PATH),
        Some(StageOperationV1::SetPlan)
    );
    assert_eq!(
        governed_operation(EXECUTE_TASK_PATH),
        Some(StageOperationV1::ExecuteTask)
    );
    assert_eq!(governed_operation(WORKER_INFO_PATH), None);
    assert_eq!(governed_operation("/unknown.Service/Method"), None);
}
/// Body chunks a fixture request delivers before it ends.
#[derive(Debug)]
struct ChunkBody {
    /// Remaining data chunks, delivered one per poll.
    chunks: VecDeque<Bytes>,
    /// When set, the body yields this error instead of ending.
    fails: bool,
    /// When set, the body ends with a trailers frame instead of data.
    trailers: bool,
}

impl ChunkBody {
    /// Builds a body that delivers `chunks` and then ends cleanly.
    fn new(chunks: Vec<Bytes>) -> Self {
        Self {
            chunks: chunks.into(),
            fails: false,
            trailers: false,
        }
    }

    /// Builds a body that delivers `chunks` and then errors.
    fn failing(chunks: Vec<Bytes>) -> Self {
        Self {
            chunks: chunks.into(),
            fails: true,
            trailers: false,
        }
    }

    /// Builds a body that delivers `chunks` and then sends trailers.
    fn with_trailers(chunks: Vec<Bytes>) -> Self {
        Self {
            chunks: chunks.into(),
            fails: false,
            trailers: true,
        }
    }
}

impl Body for ChunkBody {
    type Data = Bytes;
    type Error = std::io::Error;

    /// Yields the next retained chunk, then the configured terminal frame.
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(chunk) = self.chunks.pop_front() {
            return Poll::Ready(Some(Ok(Frame::data(chunk))));
        }
        if self.fails {
            self.fails = false;
            return Poll::Ready(Some(Err(std::io::Error::other("fixture body failed"))));
        }
        if self.trailers {
            self.trailers = false;
            return Poll::Ready(Some(Ok(Frame::trailers(HeaderMap::new()))));
        }
        Poll::Ready(None)
    }

    /// Reports end-of-stream once no chunk or terminal frame remains.
    fn is_end_stream(&self) -> bool {
        self.chunks.is_empty() && !self.fails && !self.trailers
    }
}

/// A body that never produces a frame, standing in for a stalled peer.
#[derive(Debug)]
struct PendingBody;

impl Body for PendingBody {
    type Data = Bytes;
    type Error = std::io::Error;

    /// Never resolves, so a caller that drops the future cancels mid-buffer.
    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Poll::Pending
    }

    /// A stalled body has not ended.
    fn is_end_stream(&self) -> bool {
        false
    }
}

/// Records whether upstream was reached and with which bytes.
#[derive(Debug, Default)]
struct UpstreamProbe {
    /// Set once the inner service is polled at all.
    reached: AtomicBool,
    /// Number of governed messages the inner service actually decoded.
    messages: AtomicUsize,
}

/// Fixture stand-in for upstream's own generated worker service.
///
/// It performs the first thing upstream would: reading the request body and
/// decoding a framed message. Every ordering assertion in this module is a
/// statement about whether this ran.
#[derive(Clone)]
struct RecordingUpstream {
    /// Shared observation of what upstream saw.
    probe: Arc<UpstreamProbe>,
    /// Bytes upstream reassembled from the forwarded body.
    seen: Arc<std::sync::Mutex<Vec<u8>>>,
}

impl StageUpstream for RecordingUpstream {
    /// The fixture upstream is graph-independent: it serves every graph.
    ///
    /// Per-graph resolution is proved by the production resolver's own
    /// tests; this fixture exists to observe what upstream was handed, so
    /// resolving it away would erase the observation.
    fn for_graph(&self, _graph: &AnalyticalGraphKey) -> Option<Self> {
        Some(self.clone())
    }
}

impl<B> tower::Service<Request<B>> for RecordingUpstream
where
    B: Body<Data = Bytes> + Send + 'static,
{
    type Response = Response<()>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// The fixture upstream is always ready.
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    /// Drains the forwarded body and records the bytes upstream would decode.
    fn call(&mut self, request: Request<B>) -> Self::Future {
        self.probe.reached.store(true, Ordering::SeqCst);
        let probe = Arc::clone(&self.probe);
        let seen = Arc::clone(&self.seen);
        let body = request.into_body();
        Box::pin(async move {
            let mut body = std::pin::pin!(body);
            let mut collected = Vec::new();
            while let Some(frame) = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await {
                let Ok(frame) = frame else { break };
                if let Ok(data) = frame.into_data() {
                    collected.extend_from_slice(&data);
                }
            }
            probe.messages.fetch_add(1, Ordering::SeqCst);
            *seen.lock().expect("fixture upstream lock is uncontended") = collected;
            Ok(Response::new(()))
        })
    }
}

/// Composes one injected, idle Oracle role for fixture graph reservations.
///
/// Injected rather than observed so the reservation this fixture takes is
/// the same on every machine.
///
/// # Panics
///
/// Panics when the injected observation cannot compose an active Oracle role.
fn fixture_oracle_role() -> crate::resources::OracleResources {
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

/// A stage authority that enforces exactly the real binding and digest rules.
///
/// It is not a permissive stub: it recomputes the body digest and runs the
/// production [`StageTicketClaims::verify_binding`], so a substituted body or
/// a tampered identity is refused here for the same reason it would be in
/// the server authority. Only durable audit is fixture-owned.
struct FixtureAuthority {
    /// Number of authorization attempts observed.
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl crate::oracle::peer::OracleStageAuthority for FixtureAuthority {
    /// Verifies the presented claims bind the exact received bytes.
    async fn authorize_stage(
        &self,
        context: &PeerContext,
        binding: &StageBinding,
        body: &[u8],
        _now: DateTime<Utc>,
    ) -> Result<AuthorizedStage, PeerSecurityError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let claims = StageTicketClaims::decode(context.claims_bytes.as_slice())
            .map_err(|_| PeerSecurityError::Claims)?;
        let digest = stage_body_digest(body)?;
        claims.verify_binding(binding, &digest)?;
        Ok(AuthorizedStage {
            claims,
            tenant_id: binding.tenant_id,
        })
    }
}

/// Everything one layer test needs to send an authorized stage operation.
struct Fixture {
    /// The follower ingress under test.
    ingress: Arc<AnalyticalStageIngress>,
    /// Shared count of authorization attempts.
    authority_calls: Arc<AtomicUsize>,
    /// This follower's own node identity.
    node_id: NodeId,
    /// This follower's own role fence.
    fence: u64,
    /// The identity every fixture operation carries.
    identity: StageWireIdentity,
    /// The follower-side grant, held open as the leader's stream would be.
    _grant: super::super::dispatcher::HeldGraphGrant,
}

impl Fixture {
    /// Builds a follower ingress over a live Oracle role and fixture authority.
    ///
    /// # Panics
    ///
    /// Panics when the injected observation cannot compose an Oracle role.
    fn new() -> Self {
        let authority_calls = Arc::new(AtomicUsize::new(0));
        let node_id = NodeId::new(Uuid::from_u128(2));
        let reservations = Arc::new(super::super::dispatcher::ReservationRegistry::new(4, 16));
        let graph = AnalyticalGraphKey::new(
            PublicQueryId::from_uuid(Uuid::from_u128(11)),
            DataFusionQueryId::from_uuid(Uuid::from_u128(12)),
        );
        // The adapter forwards a message only once the follower has taken
        // exact ownership of the graph, and ownership comes from a held
        // grant. Holding one here keeps this a transport test rather than a
        // test of an unreachable, ownerless graph.
        let grant = reservations
            .hold(
                &wyrd_spec::vala::api::ReserveNodeSlotsRequest {
                    query_id: wyrd_spec::vala::api::QueryId::new(graph.public_query_id.as_uuid()),
                    leader_node_id: NodeId::new(Uuid::from_u128(1)),
                    leader_fencing_token: 3,
                    expires_at: Utc::now() + chrono::Duration::seconds(60),
                    graph: wyrd_spec::vala::api::AnalyticalGraphRef {
                        public_query_id: graph.public_query_id.as_uuid(),
                        datafusion_query_id: graph.datafusion_query_id.as_uuid(),
                    },
                },
                Utc::now(),
                Box::new(
                    fixture_oracle_role()
                        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
                            wyrd_spec::vala::api::QueryClass::Analytical,
                            8,
                        ))
                        .expect("an idle Oracle admits one analytical query"),
                ),
            )
            .expect("an idle follower holds one graph grant");
        let reservation = grant.reservation();
        let ingress = AnalyticalStageIngress::new(AnalyticalStageIngressConfig {
            node_id,
            oracle_fence: 7,
            authority: Arc::new(FixtureAuthority {
                calls: Arc::clone(&authority_calls),
            }),
            supervisor: Arc::new(super::super::analytical_supervisor::AnalyticalSupervisor::new()),
            reservations: Arc::clone(&reservations),
            egress: Arc::new(crate::oracle::analytical::AnalyticalStageEgress::new(
                node_id,
                7,
                chrono::Duration::seconds(30),
                BifrostPeerTls::unreachable_for_test(),
            )),
            objects: crate::oracle::exec::tests::warehouse_objects(&std::env::temp_dir()),
            workloads: fixture_oracle_role().workloads().clone(),
        });
        let identity = StageWireIdentity {
            source_node_id: NodeId::new(Uuid::from_u128(1)),
            source_fence: 3,
            tenant_id: DataTenantId::new_v7(),
            graph,
            snapshot_digest: "fixture-snapshot".to_owned(),
            stage_id: 0,
            task_id: None,
            attempt: 0,
            reservation_id: reservation.reservation_id.as_uuid().to_string(),
            permission_digest: "fixture-permissions".to_owned(),
        };
        Self {
            ingress,
            authority_calls,
            node_id,
            fence: 7,
            identity,
            _grant: grant,
        }
    }

    /// Builds a governed `SetPlan` request whose ticket binds `bound`.
    ///
    /// Passing a `bound` that differs from the body's own bytes is exactly
    /// the substitution attack the digest exists to refuse.
    ///
    /// # Panics
    ///
    /// Panics when the fixture identity or ticket cannot be encoded.
    fn request<B>(&self, bound: &[u8], body: B) -> Request<B> {
        let mut request = Request::builder()
            .uri(COORDINATOR_CHANNEL_PATH)
            .body(body)
            .expect("fixture request must build");
        self.identity
            .write(request.headers_mut())
            .expect("fixture identity must encode");
        let binding = self
            .identity
            .to_binding(StageOperationV1::SetPlan, self.node_id, self.fence);
        let claims = StageTicketClaims::for_binding(
            &binding,
            stage_body_digest(bound).expect("fixture body must digest"),
            0,
            0,
            Vec::new(),
        );
        let context = claims
            .to_context(StageOperationV1::SetPlan)
            .expect("fixture context must encode");
        write_context(request.headers_mut(), &context).expect("fixture context must encode");
        request
    }

    /// Builds the layered service under test over a recording upstream.
    fn service(&self) -> (AnalyticalStageAuth<RecordingUpstream>, Arc<UpstreamProbe>) {
        let probe = Arc::new(UpstreamProbe::default());
        let upstream = RecordingUpstream {
            probe: Arc::clone(&probe),
            seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let service = AnalyticalStageAuthLayer::new(Arc::clone(&self.ingress)).layer(upstream);
        (service, probe)
    }
}

/// Frames `payload` as one uncompressed gRPC message.
fn framed(payload: &[u8]) -> Bytes {
    let mut message = Vec::with_capacity(payload.len() + GRPC_PREFIX_BYTES);
    message.push(0);
    let length = u32::try_from(payload.len()).expect("test payloads are far below 4 GiB");
    message.extend_from_slice(&length.to_be_bytes());
    message.extend_from_slice(payload);
    Bytes::from(message)
}

/// A message split across HTTP/2 data frames reassembles byte for byte.
///
/// The prefix itself is split, which is the case a reader that assumes the
/// five-byte header arrives whole gets wrong.
#[tokio::test]
async fn stage_reader_assembles_a_message_split_across_data_frames() {
    let message = framed(b"distributed-subplan");
    let follow = Bytes::from_static(b"next-message-head");
    let mut body = ChunkBody::new(vec![
        message.slice(0..2),
        message.slice(2..7),
        Bytes::from([message.slice(7..).to_vec(), follow.to_vec()].concat()),
    ]);
    let (assembled, replay) = read_first_message(&mut body, MAX_STAGE_BODY_BYTES)
        .await
        .expect("a fragmented message must reassemble");
    assert_eq!(assembled, message);
    assert_eq!(replay.len(), 2, "the message and its leftover both replay");
    let replayed: Vec<u8> = replay.iter().flat_map(|chunk| chunk.to_vec()).collect();
    assert_eq!(
        replayed,
        [message.to_vec(), follow.to_vec()].concat(),
        "replay must reproduce every consumed byte in wire order"
    );
}

/// An oversized declared length is refused the moment the prefix completes.
#[tokio::test]
async fn stage_reader_refuses_an_oversized_message_before_buffering_it() {
    let mut reader = StageMessageReader::new(1_024);
    let mut prefix = vec![0_u8];
    prefix.extend_from_slice(&2_000_u32.to_be_bytes());
    assert!(matches!(
        reader.push(&prefix),
        Err(StageFramingError::Oversized)
    ));
    let mut incremental = StageMessageReader::new(1_024);
    let mut undeclared = vec![0_u8];
    undeclared.extend_from_slice(&4_000_000_u32.to_be_bytes());
    assert!(
        matches!(
            incremental.push(&undeclared),
            Err(StageFramingError::Oversized)
        ),
        "the bound is enforced from the declared length, never after collection"
    );
}

/// A body that ends mid-message is incomplete, not a short message.
#[tokio::test]
async fn stage_reader_refuses_a_body_that_ends_mid_message() {
    let message = framed(b"truncated-subplan");
    let mut body = ChunkBody::new(vec![message.slice(0..8)]);
    assert!(matches!(
        read_first_message(&mut body, MAX_STAGE_BODY_BYTES).await,
        Err(StageFramingError::Incomplete)
    ));
}

/// Trailers or a body error before a complete message are both refusals.
#[tokio::test]
async fn stage_reader_refuses_trailers_and_body_errors_before_a_message() {
    let message = framed(b"partial");
    let mut trailing = ChunkBody::with_trailers(vec![message.slice(0..4)]);
    assert!(matches!(
        read_first_message(&mut trailing, MAX_STAGE_BODY_BYTES).await,
        Err(StageFramingError::Incomplete)
    ));
    let mut failing = ChunkBody::failing(vec![message.slice(0..4)]);
    assert!(matches!(
        read_first_message(&mut failing, MAX_STAGE_BODY_BYTES).await,
        Err(StageFramingError::BodyFailed)
    ));
}

/// A coordinator channel keeps streaming after its buffered `SetPlan`.
#[tokio::test]
async fn replay_body_emits_buffered_bytes_before_the_live_remainder() {
    let message = framed(b"set-plan");
    let live = Bytes::from_static(b"work-unit");
    let mut body = ChunkBody::new(vec![message.clone(), live.clone()]);
    let (assembled, replay) = read_first_message(&mut body, MAX_STAGE_BODY_BYTES)
        .await
        .expect("the first message must be read");
    assert_eq!(assembled, message);
    let mut replayed = std::pin::pin!(ReplayBody::new(replay, body));
    let mut delivered = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| replayed.as_mut().poll_frame(cx)).await {
        let frame = frame.expect("the fixture remainder must not error");
        if let Ok(data) = frame.into_data() {
            delivered.extend_from_slice(&data);
        }
    }
    assert_eq!(
        delivered,
        [message.to_vec(), live.to_vec()].concat(),
        "the live remainder must follow the replayed head untouched"
    );
}

/// An authorized operation reaches upstream carrying the exact bound bytes.
#[tokio::test]
async fn stage_auth_forwards_the_exact_authorized_message_to_upstream() {
    let fixture = Fixture::new();
    let message = framed(b"authorized-subplan");
    let (mut service, probe) = fixture.service();
    let request = fixture.request(
        &message,
        ChunkBody::new(vec![message.slice(0..3), message.slice(3..)]),
    );
    let response = service
        .call(request)
        .await
        .expect("the fixture upstream is infallible");
    assert_eq!(response.status(), http::StatusCode::OK);
    assert!(probe.reached.load(Ordering::SeqCst));
    assert_eq!(fixture.authority_calls.load(Ordering::SeqCst), 1);
}

/// A valid ticket over different bytes cannot authorize the bytes sent.
#[tokio::test]
async fn stage_auth_refuses_a_substituted_body_under_a_valid_ticket() {
    let fixture = Fixture::new();
    let bound = framed(b"the-signed-subplan");
    let substituted = framed(b"an-attacker-subplan");
    let (mut service, probe) = fixture.service();
    let request = fixture.request(&bound, ChunkBody::new(vec![substituted]));
    let response = service
        .call(request)
        .await
        .expect("the fixture upstream is infallible");
    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("grpc-status")
            .map(|value| value.to_str().unwrap_or_default().to_owned()),
        Some("7".to_owned()),
        "a substituted body must be refused as permission denied"
    );
    assert!(
        !probe.reached.load(Ordering::SeqCst),
        "refusal must precede upstream's decoder, task cache, provider, and IO"
    );
}

/// An ungoverned method never reaches upstream at all.
#[tokio::test]
async fn stage_auth_refuses_an_unsupported_method_without_calling_upstream() {
    let fixture = Fixture::new();
    let (mut service, probe) = fixture.service();
    let mut request = fixture.request(&framed(b"plan"), ChunkBody::new(vec![framed(b"plan")]));
    *request.uri_mut() = WORKER_INFO_PATH
        .parse()
        .expect("the worker info path must parse");
    let _response = service
        .call(request)
        .await
        .expect("the fixture upstream is infallible");
    assert!(!probe.reached.load(Ordering::SeqCst));
    assert_eq!(
        fixture.authority_calls.load(Ordering::SeqCst),
        0,
        "an ungoverned method fails closed without consuming a ticket"
    );
}

/// Malformed framing is refused before authorization or upstream.
#[tokio::test]
async fn stage_auth_refuses_malformed_framing_before_authorization() {
    let fixture = Fixture::new();
    let (mut service, probe) = fixture.service();
    let mut oversized = vec![0_u8];
    let over_limit =
        u32::try_from(MAX_STAGE_BODY_BYTES).expect("the stage body bound is far below 4 GiB") + 1;
    oversized.extend_from_slice(&over_limit.to_be_bytes());
    let request = fixture.request(
        &framed(b"plan"),
        ChunkBody::new(vec![Bytes::from(oversized)]),
    );
    let _response = service
        .call(request)
        .await
        .expect("the fixture upstream is infallible");
    assert!(!probe.reached.load(Ordering::SeqCst));
    assert_eq!(fixture.authority_calls.load(Ordering::SeqCst), 0);
}

/// Cancellation while buffering reaches neither the authority nor upstream.
#[tokio::test]
async fn stage_auth_cancelled_while_buffering_reaches_nothing() {
    let fixture = Fixture::new();
    let (mut service, probe) = fixture.service();
    let request = fixture.request(&framed(b"plan"), PendingBody);
    let call = service.call(request);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), call)
            .await
            .is_err(),
        "a stalled peer must leave the call pending rather than admit it"
    );
    assert!(!probe.reached.load(Ordering::SeqCst));
    assert_eq!(fixture.authority_calls.load(Ordering::SeqCst), 0);
}
