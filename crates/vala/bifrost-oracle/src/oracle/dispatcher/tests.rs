use super::*;
use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema};
use std::sync::atomic::Ordering;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    AnalyticalGraphRef, ClusterCapabilities, ClusterNodeKey, ClusterRole, ClusterRoleLease,
    FollowerScanAssignment, OracleCapabilitiesV1, TenantTableBinding,
};
use wyrd_tonic::tonic::Request;

/// Builds one Oracle lease for deterministic topology resolution cases.
fn topology_lease(
    node_id: NodeId,
    address: &str,
    fence: u64,
    ready: bool,
    heartbeat_at: DateTime<Utc>,
) -> ClusterRoleLease {
    ClusterRoleLease {
        key: ClusterNodeKey {
            node_id,
            role: ClusterRole::Oracle,
        },
        address: address.to_owned(),
        fencing_token: fence,
        capability_version: 1,
        capabilities: ClusterCapabilities::OracleV1(OracleCapabilitiesV1 {
            storage_protocol_version: 1,
            cpu_cores: 1.0,
            memory_budget_bytes: 1,
            cpu_cores_per_slot: 1.0,
            memory_bytes_per_slot: 1,
            raw_slots: 1,
            usable_slots: 1,
            supported_classes: vec![QueryClass::Interactive],
            max_workers_per_query: 1,
        }),
        ready,
        started_at: heartbeat_at,
        heartbeat_at,
    }
}

/// Builds one native physical dispatch fixture for transport-state tests.
fn physical_dispatch_fragment(id: &str) -> PhysicalDispatchFragment {
    let binding = TenantTableBinding {
        tenant_id: DataTenantId::SYSTEM_OWNER,
        namespace: "bifrost.bifrost".to_owned(),
        table: "events".to_owned(),
    };
    PhysicalDispatchFragment {
        physical_plan_bytes: id.as_bytes().to_vec(),
        assignments: vec![FollowerScanAssignment {
            scan_id: format!("{id}-scan"),
            binding: binding.clone(),
            scribe_provider_cut: None,
            // Canonical 64-lowercase-hex placeholder: the assignment-
            // authority digest requires this shape even in fixtures that
            // never exercise object storage.
            schema_fingerprint: "0".repeat(64),
            required_columns: vec!["value".to_owned()],
        }],
        binding,
        target_role: ClusterRole::Oracle,
        plan_fingerprint: id.to_owned(),
        deadline_unix_ms: i64::MAX,
    }
}

/// Classifies every live-routing outcome without IO, sleeps, or secret detail.
#[test]
fn oracle_peer_snapshot_resolver_matrix_is_exact_and_safe() {
    let now = Utc::now();
    let node = NodeId::new(uuid::Uuid::now_v7());
    let candidate = DispatchCandidate {
        node_id: node,
        role: ClusterRole::Oracle,
        worker_fence: 7,
        endpoint: None,
    };
    let matching = ClusterSnapshot::new(vec![topology_lease(
        node,
        "https://worker-a.example:50052",
        7,
        true,
        now,
    )]);
    assert_eq!(
        resolve_snapshot_candidate(&matching, &candidate, true, now),
        Ok("https://worker-a.example:50052")
    );
    assert_eq!(
        resolve_snapshot_candidate(&ClusterSnapshot::default(), &candidate, true, now),
        Err(PeerTopologyMismatch::Missing)
    );
    let unready = ClusterSnapshot::new(vec![topology_lease(
        node,
        "https://worker-a.example:50052",
        7,
        false,
        now,
    )]);
    assert_eq!(
        resolve_snapshot_candidate(&unready, &candidate, true, now),
        Err(PeerTopologyMismatch::Unready)
    );
    let expired = ClusterSnapshot::new(vec![topology_lease(
        node,
        "https://worker-a.example:50052",
        7,
        true,
        now - ChronoDuration::seconds(16),
    )]);
    assert_eq!(
        resolve_snapshot_candidate(&expired, &candidate, true, now),
        Err(PeerTopologyMismatch::Expired)
    );
    let replaced = ClusterSnapshot::new(vec![topology_lease(
        node,
        "https://worker-b.example:50053",
        8,
        true,
        now,
    )]);
    assert_eq!(
        resolve_snapshot_candidate(&replaced, &candidate, true, now),
        Err(PeerTopologyMismatch::Fence)
    );
    assert_eq!(
        resolve_snapshot_candidate(
            &replaced,
            &DispatchCandidate {
                node_id: node,
                role: ClusterRole::Oracle,
                worker_fence: 8,
                endpoint: None,
            },
            true,
            now,
        ),
        Ok("https://worker-b.example:50053")
    );
    let plaintext = ClusterSnapshot::new(vec![topology_lease(
        node,
        "http://worker.example:50052",
        7,
        true,
        now,
    )]);
    assert_eq!(
        resolve_snapshot_candidate(&plaintext, &candidate, true, now),
        Err(PeerTopologyMismatch::PlaintextAddress)
    );
}

/// Every peer-address mismatch maps to the disposition its cause earns.
///
/// This matrix is the pre-RPC half of the partition disposition contract.
/// It is pinned exhaustively because collapsing any row into a terminal
/// outcome fails a whole query for a condition that only one participant
/// experienced, and collapsing the fence row into a degrade would silently
/// answer from a cut that has already moved.
#[test]
fn peer_topology_mismatch_maps_to_its_exact_disposition() {
    for (mismatch, expected) in [
        (PeerTopologyMismatch::PlaintextAddress, "terminal"),
        (PeerTopologyMismatch::Fence, "stale"),
        (PeerTopologyMismatch::Missing, "unavailable"),
        (PeerTopologyMismatch::Unready, "unavailable"),
        (PeerTopologyMismatch::Expired, "unavailable"),
    ] {
        let observed = match dispatch_error_for_topology_mismatch(mismatch) {
            DispatchError::Terminal => "terminal",
            DispatchError::StaleObject => "stale",
            DispatchError::Unavailable => "unavailable",
            DispatchError::FileNotFound => "file_not_found",
            DispatchError::Capacity => "capacity",
            DispatchError::EligibleSourceLoss { .. } => "source_loss",
            DispatchError::TenantInvariant => "tenant_invariant",
        };
        assert_eq!(
            observed, expected,
            "{mismatch:?} must resolve to {expected}"
        );
    }
}

/// An unavailable participant degrades only its own partition.
///
/// Proves the end of the chain the mapping above feeds: a peer that is
/// absent, unready, or past its heartbeat cutoff must leave the remaining
/// participants free to answer instead of failing the query.
#[test]
fn absent_participant_degrades_only_its_partition() {
    for mismatch in [
        PeerTopologyMismatch::Missing,
        PeerTopologyMismatch::Unready,
        PeerTopologyMismatch::Expired,
    ] {
        assert!(
            !matches!(
                dispatch_error_for_topology_mismatch(mismatch),
                DispatchError::Terminal | DispatchError::StaleObject
            ),
            "{mismatch:?} must not fail the whole query"
        );
    }
}

/// Creates one exact graph reservation request.
fn reserve_request(
    query_id: QueryId,
    leader: NodeId,
    fence: FencingToken,
    expires_at: DateTime<Utc>,
) -> ReserveNodeSlotsRequest {
    ReserveNodeSlotsRequest {
        query_id,
        leader_node_id: leader,
        leader_fencing_token: fence,
        expires_at,
        graph: AnalyticalGraphRef {
            public_query_id: query_id.as_uuid(),
            datafusion_query_id: uuid::Uuid::now_v7(),
        },
    }
}

/// Signed execution time remains distinct from the context acceptance window.
///
/// # Panics
///
/// Panics if minting clips the execution budget to the acceptance window or
/// lets a short query outlive its own deadline.
#[test]
fn peer_deadlines_keep_acceptance_and_execution_distinct() {
    let now = Utc::now();
    let node = NodeId::new(uuid::Uuid::now_v7());
    let context = DispatchContext {
        query_id: QueryId::new(uuid::Uuid::now_v7()),
        leader_node_id: node,
        leader_fence: 1,
        tenant_id: uuid::Uuid::now_v7(),
        query_class: QueryClass::Interactive,
        authorization: Arc::default(),
        permission_digest: "permission".to_owned(),
        cancellation: CancellationToken::new(),
        deadline: Instant::now() + std::time::Duration::from_secs(30),
    };
    let candidate = DispatchCandidate {
        node_id: node,
        role: ClusterRole::Oracle,
        worker_fence: 1,
        endpoint: None,
    };
    let accept_until = now + FRAGMENT_CONTEXT_ACCEPTANCE;
    let mut fragment = physical_dispatch_fragment("deadline");
    fragment.deadline_unix_ms = (now + ChronoDuration::seconds(30)).timestamp_millis();
    let claims =
        peer_ticket_claims(&candidate, &context, &fragment, accept_until).expect("signed claims");
    assert_eq!(claims.expires_at_ms, accept_until.timestamp_millis());
    assert_eq!(claims.execution_deadline_unix_ms, fragment.deadline_unix_ms);
    fragment.deadline_unix_ms = (now + ChronoDuration::milliseconds(500)).timestamp_millis();
    let short = peer_ticket_claims(&candidate, &context, &fragment, accept_until)
        .expect("short query claims");
    assert_eq!(short.expires_at_ms, fragment.deadline_unix_ms);
    assert_eq!(short.execution_deadline_unix_ms, fragment.deadline_unix_ms);
}

/// Builds an Oracle capability whose shared slot ledger holds `units` units.
///
/// A reservation's capacity is the graph envelope it holds, charged against
/// the shared governor slot ledger, so a saturation test must saturate that
/// one authority. An explicit slot limit is what makes the ledger a known
/// size.
///
/// # Panics
///
/// Panics when the deterministic plan or role composition fails.
fn slot_limited_oracle(units: usize) -> crate::resources::OracleResources {
    crate::resources::BifrostRuntimeResources::from_snapshot(
        crate::resources::SystemResourceSnapshot {
            memory_limit_bytes: 2 * 1024 * 1024 * 1024,
            effective_cpu: 8,
            scratch_capacity_bytes: 1024 * 1024 * 1024,
            scratch_available_bytes: 1024 * 1024 * 1024,
            memory_source: crate::resources::ResourceSource::Injected,
            cpu_source: crate::resources::ResourceSource::Injected,
        },
        crate::resources::BifrostResourcePolicy {
            roles: std::collections::BTreeSet::from([crate::resources::BifrostRole::Oracle]),
            process_memory_limit_bytes: None,
            server_memory_min_bytes: None,
            bifrost_memory_limit_bytes: None,
            scratch_limit_bytes: None,
            effective_cpu: None,
            scribe_workers: crate::resources::ScribeWorkerOverrides::default(),
            oracle_query_slot_limit: Some(units),
            oracle_partition_scan_bytes: None,
            scratch_root: None,
            volume_roots: None,
        },
    )
    .expect("slot-limited Oracle plan")
    .compose_roles()
    .expect("slot-limited Oracle composition")
    .oracle()
    .expect("composition must enable the Oracle capability")
}

/// Acquires one Interactive graph envelope as a reservation's capacity.
///
/// # Errors
///
/// Returns the shared ledger's refusal when no slot unit is free.
fn graph_envelope(
    oracle: &crate::resources::OracleResources,
) -> Result<Box<crate::resources::OracleQueryResources>, crate::resources::BifrostResourceError> {
    oracle
        .try_acquire_query(crate::resources::OracleResourceRequest::for_class(
            QueryClass::Interactive,
            8,
        ))
        .map(Box::new)
}

/// A held grant returns its envelope the moment its stream's guard drops.
///
/// Nothing expires and nothing waits for a later request: the follower is
/// back at baseline as soon as the leader's stream ends.
///
/// # Panics
///
/// Panics when the grant is not held while its guard lives or any charge
/// survives the guard.
#[test]
fn held_grant_returns_its_envelope_when_its_stream_ends() {
    let oracle = slot_limited_oracle(2);
    let registry = Arc::new(ReservationRegistry::new(2, 2));
    let now = Utc::now();
    let query = QueryId::new(uuid::Uuid::now_v7());
    let leader = NodeId::new(uuid::Uuid::now_v7());
    let grant = registry
        .hold(
            &reserve_request(query, leader, 9, now + ChronoDuration::seconds(30)),
            now,
            graph_envelope(&oracle).expect("envelope"),
        )
        .expect("held grant");
    assert_eq!(registry.held_grants(), 1);
    assert_eq!(oracle.live_slot_units(), 1);
    drop(grant);
    assert_eq!(
        registry.held_grants(),
        0,
        "the stream's end removes the grant"
    );
    assert_eq!(
        oracle.live_slot_units(),
        0,
        "the stream's end returns the charged units"
    );
}

/// A saturated follower refuses at stream accept, before any work.
///
/// Capacity is decided once, when the graph envelope is charged against the
/// shared governor ledger, and a query whose deadline already passed is
/// refused rather than held.
///
/// # Panics
///
/// Panics when a second envelope is admitted past saturation, a past
/// deadline is held, or the stream's end strands the charged unit.
#[test]
fn graph_grant_saturation_refuses_up_front() {
    let oracle = slot_limited_oracle(1);
    let registry = Arc::new(ReservationRegistry::new(1, 2));
    let now = Utc::now();
    let query = QueryId::new(uuid::Uuid::now_v7());
    let leader = NodeId::new(uuid::Uuid::now_v7());
    let grant = registry
        .hold(
            &reserve_request(query, leader, 13, now + ChronoDuration::seconds(2)),
            now,
            graph_envelope(&oracle).expect("envelope"),
        )
        .expect("held grant");
    assert!(
        graph_envelope(&oracle).is_err(),
        "the shared ledger refuses a second envelope up front"
    );
    drop(grant);
    assert!(matches!(
        registry.hold(
            &reserve_request(query, leader, 13, now),
            now,
            graph_envelope(&oracle).expect("freed envelope"),
        ),
        Err(DispatchError::Terminal)
    ));
    assert_eq!(oracle.live_slot_units(), 0, "nothing stays charged");
}

/// A grant's stream ending signals the graph built on it and spends it.
///
/// Activation moves the envelope to the graph and leaves the grant spent,
/// so no second graph can activate from it. Ending the stream cancels the
/// signal the graph keeps, and an activation still in flight when the
/// stream ends drops its envelope instead of restoring a dead grant.
///
/// # Panics
///
/// Panics when a spent grant activates again, the close signal is not
/// raised, or an envelope outlives its grant's stream.
#[test]
fn grant_close_signals_its_graph_and_never_restores_a_dead_grant() {
    let oracle = slot_limited_oracle(2);
    let registry = Arc::new(ReservationRegistry::new(2, 4));
    let now = Utc::now();
    let query = QueryId::new(uuid::Uuid::now_v7());
    let leader = NodeId::new(uuid::Uuid::now_v7());
    let request = reserve_request(query, leader, 3, now + ChronoDuration::seconds(30));
    let grant = registry
        .hold(&request, now, graph_envelope(&oracle).expect("envelope"))
        .expect("held grant");
    let lease = GraphLeaseRequest {
        reservation_id: grant.reservation().reservation_id,
        graph: request.graph,
        query_id: query,
    };
    let activation = registry
        .begin_graph_activation(&lease)
        .expect("first activation");
    let closed = activation.closed();
    let graph_envelope_owner = activation
        .commit(Ok::<_, (Box<_>, BifrostError)>)
        .expect("commit");
    assert!(matches!(
        registry.begin_graph_activation(&lease),
        Err(DispatchError::Terminal)
    ));
    assert!(!closed.is_cancelled());
    drop(grant);
    assert!(closed.is_cancelled(), "the stream's end signals the graph");
    drop(graph_envelope_owner);
    assert_eq!(oracle.live_slot_units(), 0);

    let second = registry
        .hold(&request, now, graph_envelope(&oracle).expect("envelope"))
        .expect("second grant");
    let in_flight = registry
        .begin_graph_activation(&GraphLeaseRequest {
            reservation_id: second.reservation().reservation_id,
            graph: request.graph,
            query_id: query,
        })
        .expect("in-flight activation");
    drop(second);
    in_flight.rollback();
    assert_eq!(registry.held_grants(), 0);
    assert_eq!(
        oracle.live_slot_units(),
        0,
        "an activation that outlived its stream returns nothing to it"
    );
}

/// Only authenticated delivered execution not-found preserves file-loss partiality.
#[test]
fn oracle_tonic_status_preserves_stale_object_classification() {
    assert!(matches!(
        execution_status_error(&Status::not_found("stale pinned object")),
        DispatchError::FileNotFound
    ));
    assert!(matches!(
        status_error(&Status::not_found("missing peer")),
        DispatchError::Terminal
    ));
    assert!(matches!(
        status_error(&Status::unavailable("storage outage")),
        DispatchError::Terminal
    ));
    assert!(matches!(
        status_error(&Status::cancelled("cancelled")),
        DispatchError::Unavailable
    ));
    assert!(matches!(
        status_error(&Status::deadline_exceeded("deadline")),
        DispatchError::Unavailable
    ));
}

/// A live Scribe open refusal separates availability from resource and trust faults.
///
/// Only `Unavailable` may become a degradable live loss; capacity stays a
/// resource fault and a denied ticket stays terminal.
#[test]
fn live_scribe_open_status_separates_availability_from_faults() {
    assert!(matches!(
        live_execution_status_error(&Status::unavailable("scribe outage")),
        DispatchError::Unavailable
    ));
    assert!(matches!(
        live_execution_status_error(&Status::resource_exhausted("follower lease")),
        DispatchError::Capacity
    ));
    assert!(matches!(
        live_execution_status_error(&Status::permission_denied("ticket")),
        DispatchError::Terminal
    ));
    assert!(matches!(
        live_execution_status_error(&Status::aborted("foreign tenant")),
        DispatchError::TenantInvariant
    ));
}

/// A status that ends an already-open worker stream keeps the tenant class.
///
/// The footer tenant proof runs when the stream is first polled, after the
/// schema frame, so its refusal arrives here rather than at open. Folding
/// `Aborted` into availability would let a live read degrade past a
/// tenant refusal and skip the leader's refusal audit.
#[test]
fn open_stream_status_preserves_tenant_refusal() {
    assert!(matches!(
        stream_status_error(&Status::aborted("foreign tenant")),
        DispatchError::TenantInvariant
    ));
    assert!(matches!(
        stream_status_error(&Status::unavailable("scribe outage")),
        DispatchError::Unavailable
    ));
    assert!(matches!(
        stream_status_error(&Status::permission_denied("ticket")),
        DispatchError::Terminal
    ));
}

/// The attempt encoder emits one schema frame, hashes batch payloads in
/// stream order, and seals its running counters into the physical footer.
///
/// The footer's row and byte counters are what the leader validates against
/// the delivered frames, and a mid-stream schema change is the contract
/// violation the leader cannot reconcile, so both are pinned here.
#[test]
fn dispatcher_attempt_encoder_frames_one_schema_then_a_counted_footer() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![1, 2, 3]))],
    )
    .expect("fixture batch");

    let mut encoder = AttemptEncoder::default();
    assert!(matches!(
        encoder.start(Arc::clone(&schema)).expect("schema frame"),
        WorkerAttemptFrame::Schema(_)
    ));
    let (repeated_schema, first) = encoder.encode(&batch).expect("first batch encodes");
    assert!(repeated_schema.is_none());
    assert!(matches!(first, WorkerAttemptFrame::Batch(_)));
    encoder.encode(&batch).expect("second batch encodes");

    let widened = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        true,
    )]));
    let widened_batch =
        RecordBatch::try_new(widened, vec![Arc::new(Int64Array::from(vec![Some(4_i64)]))])
            .expect("widened batch");
    assert_eq!(
        encoder
            .encode(&widened_batch)
            .expect_err("schema is immutable"),
        AttemptEncodeError::Schema
    );

    let footer = encoder
        .finish_physical("plan-fingerprint", WorkerScanStats::default())
        .expect("physical footer");
    let WorkerAttemptFrame::Footer(footer) = footer else {
        panic!("finish_physical yields a footer frame");
    };
    assert_eq!(footer.fragment_id, "plan-fingerprint");
    assert_eq!(footer.manifest_digest.as_str(), "plan-fingerprint");
    assert_eq!(footer.row_count, 6);
    assert!(footer.encoded_bytes > 0);
    assert!(footer.completed);
}

/// An attempt that never produced a schema frame has no footer to finalize.
#[test]
fn dispatcher_attempt_encoder_refuses_a_footer_without_a_schema() {
    assert_eq!(
        AttemptEncoder::default()
            .finish_physical("plan-fingerprint", WorkerScanStats::default())
            .expect_err("an unstarted attempt has no footer"),
        AttemptEncodeError::Empty
    );
}

/// Issues one throwaway CA and the leaf both the peer and dialer present.
///
/// Returns the CA PEM, the leaf certificate PEM, and the leaf key PEM, with
/// the leaf carrying [`PEER_SERVER_NAME`] as its DNS name.
fn peer_pki() -> (String, String, String) {
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    };
    let ca_key = KeyPair::generate().expect("CA key generates");
    let mut ca = CertificateParams::new(Vec::<String>::new()).expect("CA params build");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_pem = ca.self_signed(&ca_key).expect("CA self-signs").pem();
    let issuer = Issuer::new(ca, ca_key);
    let leaf_key = KeyPair::generate().expect("leaf key generates");
    let mut leaf =
        CertificateParams::new(vec![PEER_SERVER_NAME.to_owned()]).expect("leaf params build");
    leaf.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let leaf_pem = leaf
        .signed_by(&leaf_key, &issuer)
        .expect("leaf is signed")
        .pem();
    (ca_pem, leaf_pem, leaf_key.serialize_pem())
}

/// DNS identity every test peer presents and every dial verifies.
const PEER_SERVER_NAME: &str = "peer.bifrost.test";

/// Peer service that refuses every grant at once, which holds no state.
struct RefusingPeer;

#[async_trait]
impl wyrd_tonic::wyrd::v1::oracle_peer_service_server::OraclePeerService for RefusingPeer {
    /// Grant stream type; every grant is refused in one message.
    type ReserveSlotsStream = Pin<
        Box<
            dyn Stream<Item = Result<wyrd_tonic::wyrd::v1::ReserveNodeSlotsResponse, Status>>
                + Send,
        >,
    >;
    /// Unused worker stream type.
    type ExecuteFragmentStream = Pin<
        Box<dyn Stream<Item = Result<wyrd_tonic::wyrd::v1::WorkerAttemptFrame, Status>> + Send>,
    >;
    /// Unused forwarded-query stream type.
    type ForwardQueryStream =
        Pin<Box<dyn Stream<Item = Result<wyrd_tonic::wyrd::v1::QueryStreamFrame, Status>> + Send>>;

    /// Refuses every grant stream with its retry hint and ends it.
    async fn reserve_slots(
        &self,
        _: Request<wyrd_tonic::wyrd::v1::ReserveNodeSlotsRequest>,
    ) -> Result<wyrd_tonic::tonic::Response<Self::ReserveSlotsStream>, Status> {
        let refused = wyrd_tonic::wyrd::v1::ReserveNodeSlotsResponse::from(
            ReserveNodeSlotsResponse::Rejected(ReservationRejected { retry_after_ms: 1 }),
        );
        Ok(wyrd_tonic::tonic::Response::new(Box::pin(
            futures_util::stream::once(async move { Ok(refused) }),
        )))
    }

    /// Refuses execution; the proof never opens a fragment.
    async fn execute_fragment(
        &self,
        _: Request<wyrd_tonic::wyrd::v1::ExecuteFragmentRequest>,
    ) -> Result<wyrd_tonic::tonic::Response<Self::ExecuteFragmentStream>, Status> {
        Err(Status::unimplemented("execute"))
    }

    /// Refuses forwarding; the proof never forwards.
    async fn forward_query(
        &self,
        _: Request<wyrd_tonic::wyrd::v1::ForwardQueryRequest>,
    ) -> Result<wyrd_tonic::tonic::Response<Self::ForwardQueryStream>, Status> {
        Err(Status::unimplemented("forward"))
    }
}

/// Serves [`RefusingPeer`] over mutual TLS and counts accepted connections.
///
/// Returns the `https` endpoint and the accepted-connection counter.
async fn counting_peer(
    ca_pem: &str,
    leaf_pem: &str,
    key_pem: &str,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("peer listener binds");
    let port = listener
        .local_addr()
        .expect("listener has an address")
        .port();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    let incoming = async_stream::stream! {
        loop {
            let accepted = listener.accept().await.map(|(stream, _)| stream);
            counter.fetch_add(1, Ordering::SeqCst);
            yield accepted;
        }
    };
    let mut server =
        wyrd_tonic::server::mutual_tls_server(wyrd_tonic::server::MutualTlsServerConfig::from_pem(
            leaf_pem.as_bytes(),
            key_pem.as_bytes(),
            ca_pem.as_bytes(),
        ))
        .expect("mutual TLS server builds");
    tokio::spawn(
        server
            .add_service(
                wyrd_tonic::wyrd::v1::oracle_peer_service_server::OraclePeerServiceServer::new(
                    RefusingPeer,
                ),
            )
            .serve_with_incoming(incoming),
    );
    (format!("https://127.0.0.1:{port}"), accepted)
}

/// Repeated calls to one ready peer incarnation share one authenticated
/// connection, while a new fence or a new endpoint dials afresh.
///
/// Each step completes a real mutually authenticated RPC, so a reused
/// channel is proven usable rather than merely cached. The TCP accept
/// count on each peer is the connection evidence.
#[tokio::test]
async fn peer_transport_reuses_tls_channel_for_same_ready_node() {
    let (ca_pem, leaf_pem, key_pem) = peer_pki();
    let (first, first_accepts) = counting_peer(&ca_pem, &leaf_pem, &key_pem).await;
    let (second, second_accepts) = counting_peer(&ca_pem, &leaf_pem, &key_pem).await;
    let node = NodeId::new(uuid::Uuid::now_v7());
    let transport = TonicOraclePeerTransport::with_test_tls(
        HashMap::new(),
        BifrostPeerTls::new(
            ca_pem.into_bytes(),
            PEER_SERVER_NAME.to_owned(),
            leaf_pem.into_bytes(),
            secrecy::SecretString::from(key_pem),
        ),
    );
    let candidate = |fence: FencingToken, endpoint: &str| DispatchCandidate {
        node_id: node,
        role: wyrd_spec::vala::api::ClusterRole::Oracle,
        worker_fence: fence,
        endpoint: Some(endpoint.to_owned()),
    };
    let round_trip = |candidate: DispatchCandidate| {
        let transport = &transport;
        async move {
            let refused = transport
                .client(&candidate)
                .await
                .expect("peer is reachable")
                .reserve_slots(wyrd_tonic::wyrd::v1::ReserveNodeSlotsRequest::default())
                .await
                .expect("authenticated grant stream opens")
                .into_inner()
                .message()
                .await
                .expect("authenticated refusal completes");
            assert!(refused.is_some(), "the refusal is one real message");
        }
    };

    for _ in 0..3 {
        round_trip(candidate(1, &first)).await;
    }
    assert_eq!(
        first_accepts.load(Ordering::SeqCst),
        1,
        "one ready incarnation shares one connection"
    );

    round_trip(candidate(2, &first)).await;
    assert_eq!(
        first_accepts.load(Ordering::SeqCst),
        2,
        "a new fence dials a new connection"
    );

    round_trip(candidate(2, &second)).await;
    round_trip(candidate(2, &second)).await;
    assert_eq!(
        second_accepts.load(Ordering::SeqCst),
        1,
        "a new endpoint dials once and reuses"
    );
    assert_eq!(
        first_accepts.load(Ordering::SeqCst),
        2,
        "the relocated peer never reuses the old endpoint"
    );
}
