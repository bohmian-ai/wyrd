//! Peer receiver context checks on the mTLS-only private plane.

use std::sync::Arc;

use bifrost_oracle::catalog::{BifrostCatalog, TableRef, reset_metadata_reads_for_test};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::assignment_schema_fingerprint;
use bifrost_oracle::oracle::boundary::AuthorizationBoundary;
use bifrost_oracle::oracle::codec::{
    OraclePhysicalExtensionCodec, RemoteSourcePlaceholderExec, physical_plan_fingerprint,
};
use bifrost_oracle::oracle::dispatcher::PEER_PROTOCOL_VERSION;
use bifrost_oracle::oracle::peer::{
    PeerTicketClaims, ReservationBinding, assignment_authority_digest_for, reservation_body_digest,
};
use bifrost_oracle::scribe::tail_rpc::{TailCapture, TailReadError, TonicTailReadTransport};
use datafusion::common::DFSchema;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::prelude::SessionContext;
use datafusion_proto::bytes::physical_plan_to_bytes_with_extension_codec;
use wyrd_server_bifrost::oracle::TailListing;
use wyrd_server_foundation::ServerTarget;
use wyrd_spec::vala::api::{
    ClusterRole, ExecuteFragmentRequest, FollowerScanAssignment, NodeId, OracleRoleFence,
    PeerContext, ReservationId, ScribeProviderCut, TenantTableBinding,
};
use wyrd_tonic::prost::Message as _;
use wyrd_tonic::tonic;
use wyrd_tonic::wyrd::v1 as proto;
use wyrd_tonic::wyrd::v1::oracle_peer_service_client::OraclePeerServiceClient;
use wyrd_tonic::wyrd::v1::scribe_tail_service_client::ScribeTailServiceClient;

use super::support::{
    DialIdentity, PeerDial, PeerJourneyError, ReservationPlane, proto_with_context, reserve,
    stamped,
};
use crate::peer_cluster::{PeerCluster, PeerProbeFraming, PeerProbePlan, PeerProbeService};

/// A cluster member reaches both private adapters, and every operation it
/// sends is still checked against the receiver's own state before any
/// capacity moves: a forged, stale, expired, incompatible, or substituted
/// reservation context is refused while the correct one is accepted.
///
/// # Panics
///
/// Panics when any scenario in the table fails, naming the scenario.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn peer_context_refusals() {
    prove_peer_context_refusals()
        .await
        .expect("peer context journey");
}

/// Drives every receiver-context scenario against one live topology.
///
/// # Errors
///
/// Returns the first scenario failure, which names the claim that broke.
async fn prove_peer_context_refusals() -> Result<(), PeerJourneyError> {
    // Two Oracles so one pod calls another over the real peer listener, and
    // one Scribe so the topology owns a catalog and a tail source exactly as a
    // deployment that serves queries does.
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let destination = cluster.advertise_addr(1).await?;

    a_cluster_member_reaches_both_adapters(&cluster, &destination).await?;
    first_frame_layout_does_not_change_admission(&cluster, &destination).await?;
    let plane = ReservationPlane::observe(&cluster).await?;
    an_abandoned_grant_returns_the_follower_to_baseline(&cluster, &plane).await?;
    every_bound_identity_must_match(&cluster, &plane).await?;
    worker_discovery_is_always_refused(&cluster, &plane).await?;
    a_foreign_tenant_context_reads_no_scribe_rows(&cluster, &plane).await?;
    a_scribe_fragment_waits_for_a_shared_cpu_lane(&cluster, &plane).await?;

    cluster.shutdown().await?;
    Ok(())
}

/// Every private adapter this target serves.
const ADAPTERS: [PeerProbeService; 2] = [
    PeerProbeService::OraclePeer,
    PeerProbeService::AnalyticalWorker,
];

/// A certificate from the cluster authority reaches the body on both adapters.
///
/// mTLS is the only peer trust, so admission is observed as a body poll: the
/// request reached the plane that decodes and checks its typed context. The
/// verdict itself cannot carry the claim, because this probe deliberately
/// carries no operation context and each adapter refuses it after reading it.
/// The poll counter is process-wide; the idle topology sends no peer traffic
/// of its own, so the only request that can advance it is this probe.
///
/// # Errors
///
/// Returns a message naming the adapter that never reached a body.
async fn a_cluster_member_reaches_both_adapters(
    cluster: &PeerCluster,
    destination: &str,
) -> Result<(), PeerJourneyError> {
    for adapter in &ADAPTERS {
        let before = cluster.peer_body_polls();
        cluster
            .probe(&PeerProbePlan::own(destination).against(adapter.clone()))
            .await?;
        if cluster.peer_body_polls() == before {
            return Err(
                format!("{adapter:?} admitted a cluster member without reaching a body").into(),
            );
        }
    }
    Ok(())
}

/// A split or coalesced first frame is admitted exactly as a whole one is.
///
/// HTTP/2 never promises that a gRPC header arrives alone in its own DATA
/// frame, so a private listener that authenticates before decoding must not
/// acquire a different verdict from the same identity because of layout.
///
/// # Errors
///
/// Returns a message naming the layout whose verdict diverged.
async fn first_frame_layout_does_not_change_admission(
    cluster: &PeerCluster,
    destination: &str,
) -> Result<(), PeerJourneyError> {
    let baseline = cluster.probe(&PeerProbePlan::own(destination)).await?;
    for framing in [PeerProbeFraming::SplitHeader, PeerProbeFraming::Coalesced] {
        let outcome = cluster
            .probe(&PeerProbePlan::own(destination).framed(framing))
            .await?;
        if outcome != baseline {
            return Err(format!(
                "a {framing:?} first frame answered {outcome}, but a whole frame answered {baseline}"
            )
            .into());
        }
    }
    Ok(())
}

/// A leader that admits a grant and abandons its plan leaves the follower clean.
///
/// The correct context is the baseline that makes every refusal below
/// attributable to its one deviation. It is also the exact shape of an
/// abandoned plan: the leader opens the grant stream, receives `Pending`, and
/// never sends a stage. While the stream is open the follower holds the grant
/// and its query envelope; the moment the stream closes the follower must
/// return to its pre-grant baseline — no held grant, no query runtime or
/// governed memory, no spill directory — without waiting for the grant's
/// query deadline, which is set far beyond the observation bound.
///
/// # Errors
///
/// Returns a message when the follower refuses the correct context, does not
/// hold the grant and its envelope on the open stream, or does not return to
/// its baseline promptly after the close.
async fn an_abandoned_grant_returns_the_follower_to_baseline(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    let ownership_before = cluster.ownership_snapshot(1)?;
    let spill_before = cluster
        .server(1)?
        .oracle_runtime_inspection()?
        .spill_directories;
    let query_id = uuid::Uuid::new_v4();
    let request = proto::ReserveNodeSlotsRequest::decode(
        stamped(
            plane.reserve_request(query_id),
            &plane.reserve_binding(query_id),
            |_| {},
        )?
        .as_slice(),
    )?;
    let mut client = OraclePeerServiceClient::new(
        PeerDial::member(cluster.peer_ca(), cluster.peer_addr(1)?)
            .connect()
            .await?,
    );
    let mut grant = client
        .reserve_slots(request)
        .await
        .map_err(|status| format!("a correct reserve context was refused with {status}"))?
        .into_inner();
    let accepted = grant
        .message()
        .await
        .map_err(|status| format!("the grant stream failed before its verdict: {status}"))?
        .ok_or("the grant stream closed before its verdict")?;
    let Some(proto::reserve_node_slots_response::Outcome::Pending(_)) = accepted.outcome else {
        return Err(format!("a correct reserve context was not held: {accepted:?}").into());
    };
    let held = cluster.ownership_snapshot(1)?;
    if held.held_grants != ownership_before.held_grants + 1
        || held.root_analytical_queries != ownership_before.root_analytical_queries + 1
    {
        return Err(format!(
            "the open stream does not hold exactly one grant and its envelope: {held:?}"
        )
        .into());
    }

    // The abandonment: the leader drops its stream and sends nothing else.
    drop(grant);
    let deadline = tokio::time::Instant::now() + GRANT_CLOSE_DEADLINE;
    loop {
        let ownership = cluster.ownership_snapshot(1)?;
        let spill = cluster
            .server(1)?
            .oracle_runtime_inspection()?
            .spill_directories;
        if ownership == ownership_before && spill == spill_before {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "after its leader abandoned the grant the follower holds {ownership:?} with \
                 {spill} spill directories, not its {ownership_before:?} with {spill_before}"
            )
            .into());
        }
        tokio::time::sleep(GRANT_CLOSE_POLL).await;
    }
}

/// Bound on the follower observing a closed grant stream.
///
/// A stream close reaches the follower as an HTTP/2 reset within one round
/// trip, so this is generous by orders of magnitude and far below the grant's
/// own query deadline, which would otherwise be what freed it.
const GRANT_CLOSE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Interval between ownership reads while a stream close propagates.
const GRANT_CLOSE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Whether a probe outcome is a context refusal rather than an admission.
fn is_refusal(outcome: &str) -> bool {
    outcome == "PermissionDenied" || outcome == "Unauthenticated"
}

/// One field-level change applied to an otherwise correct reservation binding.
///
/// Boxed so the deviation table can hold closures that capture different
/// values while staying one homogeneous list of attributable single-field
/// changes.
type BindingDeviation = Box<dyn Fn(&mut ReservationBinding)>;

/// Every field a context binds must match the receiver's own derivation.
///
/// Each case changes exactly one value away from the correct context, so each
/// refusal is attributable: nothing here is refused because two things were
/// wrong at once. The expired and incompatible-version cases are claims-level
/// deviations; the rest change the binding the context was built from.
///
/// # Errors
///
/// Returns a message naming the deviation the follower accepted.
async fn every_bound_identity_must_match(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    let foreign = uuid::Uuid::new_v4();
    let deviations: Vec<(&str, BindingDeviation)> = vec![
        (
            "a context addressed to another follower",
            Box::new(move |binding: &mut ReservationBinding| {
                binding.destination_node_id = NodeId::new(foreign);
            }),
        ),
        (
            "a context carrying a stale follower fence",
            Box::new(|binding: &mut ReservationBinding| {
                binding.destination_fence = binding.destination_fence.wrapping_add(1);
            }),
        ),
        (
            "a context claiming another leader",
            Box::new(move |binding: &mut ReservationBinding| {
                binding.source_node_id = NodeId::new(foreign);
            }),
        ),
        (
            "a context carrying a stale leader fence",
            Box::new(|binding: &mut ReservationBinding| {
                binding.source_fence = binding.source_fence.wrapping_add(1);
            }),
        ),
        (
            "a context built for another query",
            Box::new(move |binding: &mut ReservationBinding| {
                binding.query_id = foreign;
            }),
        ),
    ];
    for (description, deviate) in deviations {
        let query_id = uuid::Uuid::new_v4();
        let mut binding = plane.reserve_binding(query_id);
        deviate(&mut binding);
        let payload = stamped(plane.reserve_request(query_id), &binding, |_| {})?;
        let outcome = reserve(cluster, &plane.destination, payload).await?;
        if !is_refusal(&outcome) {
            return Err(format!("{description} was answered with {outcome}").into());
        }
    }

    let claim_deviations: [(&str, ClaimsDeviation); 3] = [
        ("an expired context", |claims| {
            claims.expires_at_ms =
                (chrono::Utc::now() - chrono::Duration::seconds(1)).timestamp_millis();
        }),
        (
            "a context from an incompatible protocol version",
            |claims| {
                claims.protocol_version = claims.protocol_version.wrapping_add(1);
            },
        ),
        (
            "a context for an operation this entry point does not implement",
            |claims| {
                claims.operation = claims.operation.wrapping_add(1);
            },
        ),
    ];
    for (description, deviate) in claim_deviations {
        let query_id = uuid::Uuid::new_v4();
        let payload = stamped(
            plane.reserve_request(query_id),
            &plane.reserve_binding(query_id),
            deviate,
        )?;
        let outcome = reserve(cluster, &plane.destination, payload).await?;
        if !is_refusal(&outcome) {
            return Err(format!("{description} was answered with {outcome}").into());
        }
    }

    // A correct context presented on a substituted request: every identity
    // still matches, and only the body digest does not.
    let query_id = uuid::Uuid::new_v4();
    let request = plane.reserve_request(query_id);
    let digest = reservation_body_digest(&request.encode_to_vec())
        .map_err(|error| format!("reserve body digest: {error}"))?;
    let mut substituted = proto_with_context(request, &plane.reserve_binding(query_id), digest);
    substituted.expires_at_unix_ms -= 1;
    let outcome = reserve(cluster, &plane.destination, substituted.encode_to_vec()).await?;
    if !is_refusal(&outcome) {
        return Err(format!("a substituted request body was answered with {outcome}").into());
    }
    Ok(())
}

/// Scribe pod in [`prove_peer_context_refusals`]'s topology.
const SCRIBE_POD: usize = 2;

/// A Scribe fragment whose context names another tenant reads nothing.
///
/// The leader's context is unsigned, so the receiver's comparison of the
/// context tenant with the tenant of every assignment it received is the only
/// thing keeping one tenant's hot tail away from another. The same live
/// fragment is sent twice over the Scribe's real peer listener: once with the
/// correct context, which executes, and once with only the context tenant
/// changed, which must be refused before the fragment executes or a row is
/// streamed.
///
/// # Errors
///
/// Returns a message when the correct fragment does not execute, or the
/// foreign-tenant fragment is answered or executes.
async fn a_foreign_tenant_context_reads_no_scribe_rows(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    let fragment = ScribeFragment::live(cluster, plane, "peer_tenant_probe").await?;
    let mut client = OraclePeerServiceClient::new(
        PeerDial::member(cluster.peer_ca(), cluster.peer_addr(SCRIBE_POD)?)
            .connect()
            .await?,
    );

    let before = cluster.scribe_fragments(SCRIBE_POD)?;
    let mut accepted = client
        .execute_fragment(fragment.request(cluster.tenant().as_uuid())?)
        .await
        .map_err(|status| format!("a correct Scribe fragment was refused with {status}"))?
        .into_inner();
    let mut frames = 0_usize;
    while let Some(frame) = accepted.message().await? {
        drop(frame);
        frames += 1;
    }
    if frames == 0 || cluster.scribe_fragments(SCRIBE_POD)? != before + 1 {
        return Err("a correct Scribe fragment did not execute".into());
    }

    let before = cluster.scribe_fragments(SCRIBE_POD)?;
    match client
        .execute_fragment(fragment.request(uuid::Uuid::now_v7())?)
        .await
    {
        Err(status) if status.code() == tonic::Code::PermissionDenied => {}
        Err(status) => {
            return Err(format!("a foreign-tenant fragment failed with {status}").into());
        }
        Ok(_) => return Err("a foreign-tenant fragment opened a row stream".into()),
    }
    if cluster.scribe_fragments(SCRIBE_POD)? != before {
        return Err("a foreign-tenant fragment executed on the Scribe".into());
    }
    Ok(())
}

/// A verified Scribe fragment is CPU work on the receiving pod's shared
/// lanes: while other work holds every lane there, the fragment's decode and
/// execution queue as that tenant's Bifrost work and nothing executes; once
/// the lanes are released the fragment executes and streams its rows.
///
/// # Errors
///
/// Returns a message when the fragment executes or finishes while every lane
/// is held, never queues for one, or does not finish once they are released.
async fn a_scribe_fragment_waits_for_a_shared_cpu_lane(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    use wyrd_runtime::resources::Workload;

    let fragment = ScribeFragment::live(cluster, plane, "peer_lane_probe").await?;
    let mut client = OraclePeerServiceClient::new(
        PeerDial::member(cluster.peer_ca(), cluster.peer_addr(SCRIBE_POD)?)
            .connect()
            .await?,
    );
    let workloads = cluster
        .server(SCRIBE_POD)?
        .state()
        .resources
        .workloads()
        .clone();
    let lanes = workloads.lanes().free();
    let gateway = workloads.begin(Workload::Gateway, None, None);
    let mut held = Vec::new();
    for _ in 0..lanes {
        held.push(workloads.lanes().acquire(gateway.context()).await);
    }
    let before = cluster.scribe_fragments(SCRIBE_POD)?;
    let request = fragment.request(cluster.tenant().as_uuid())?;
    let mut fragment = std::pin::pin!(async move {
        let mut stream = client.execute_fragment(request).await?.into_inner();
        let mut frames = 0_usize;
        while stream.message().await?.is_some() {
            frames += 1;
        }
        Ok::<_, tonic::Status>(frames)
    });
    let queued = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            tokio::select! {
                _ = &mut fragment => return false,
                () = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                    if workloads.lanes().waiting() > 0 {
                        return true;
                    }
                }
            }
        }
    })
    .await;
    if queued != Ok(true) {
        return Err("the Scribe fragment never queued for a held CPU lane".into());
    }
    if tokio::time::timeout(std::time::Duration::from_millis(500), &mut fragment)
        .await
        .is_ok()
        || cluster.scribe_fragments(SCRIBE_POD)? != before
    {
        return Err("the Scribe fragment executed while other work held every CPU lane".into());
    }
    held.clear();
    let frames = tokio::time::timeout(std::time::Duration::from_secs(30), fragment)
        .await
        .map_err(|_| "the Scribe fragment did not finish once the CPU lanes were released")?
        .map_err(|status| format!("the released Scribe fragment failed with {status}"))?;
    if frames == 0 || cluster.scribe_fragments(SCRIBE_POD)? != before + 1 {
        return Err("the released Scribe fragment did not execute".into());
    }
    Ok(())
}

/// Struct and Variant leaf predicates, including `IN`, cross the peer plane
/// inside the fragment plan and execute on the Scribe that receives them, and
/// any change to the plan the leader signed is refused before it executes.
///
/// # Panics
///
/// Panics when any claim in the journey fails, naming the claim.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn leaf_predicates_round_trip_and_execute() {
    prove_leaf_predicates_round_trip_and_execute()
        .await
        .expect("leaf predicate journey");
}

/// Drives the leaf predicate journey against one live topology.
///
/// The leader's predicate travels as a `FilterExec` above the live
/// placeholder, encoded by `datafusion-proto`, over the real mTLS peer
/// listener; the Scribe decodes it, pushes it into its staged scan with
/// `DataFusion`'s own `FilterPushdown`, and filters its live rows with it.
/// Exact ids prove both leaves decoded to the predicate the leader planned. A
/// one-byte literal change under the leader's signed fragment digest, the
/// previous protocol version, and a dial without a client certificate each
/// leave the Scribe's fragment-execution counter where it was.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_leaf_predicates_round_trip_and_execute() -> Result<(), PeerJourneyError> {
    use arrow::datatypes::{DataType, Field, Fields};

    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let plane = ReservationPlane::observe(&cluster).await?;
    let table = "peer_leaf_predicates";
    let attrs = Fields::from(vec![Field::new("kind", DataType::Utf8, false)]);
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("attrs", DataType::Struct(attrs.clone()), false),
        wyrd_types::variant::variant_field("doc", false),
    ]));
    cluster
        .register_table_with(
            SCRIBE_POD,
            table,
            schema
                .fields()
                .iter()
                .map(|field| field.as_ref().clone())
                .collect(),
        )
        .await?;
    let kinds = ["a", "a", "b", "c", "c"];
    let docs: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from(vec![
        r#"{"n":1}"#,
        r#"{"n":2}"#,
        r#"{"n":2}"#,
        r#"{"n":2}"#,
        r#"{"n":3}"#,
    ]));
    let docs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&docs)?.into();
    let rows = arrow::record_batch::RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(arrow::array::Int64Array::from(vec![0_i64, 1, 2, 3, 4])),
            Arc::new(arrow::array::StructArray::try_new(
                attrs,
                vec![Arc::new(arrow::array::StringArray::from(kinds.to_vec()))],
                None,
            )?),
            arrow::compute::cast(&docs, &wyrd_types::variant::variant_storage_type())?,
        ],
    )?;
    cluster.ingest_live_batch(SCRIBE_POD, table, &rows).await?;

    // attrs.kind IN ('a', 'c') AND doc.n = 2 selects ids 1 and 3 alone.
    let columns = ["id", "attrs", "doc"];
    let table_ref = TableRef::new(BifrostNamespace::Bifrost, table);
    let fragment = ScribeFragment::over(
        &cluster,
        &plane,
        &table_ref,
        &columns,
        Some("attrs['kind'] IN ('a', 'c') AND (doc ->> 'n')::bigint = 2"),
    )
    .await?;
    let tenant = cluster.tenant().as_uuid();
    let mut client = OraclePeerServiceClient::new(
        PeerDial::member(cluster.peer_ca(), cluster.peer_addr(SCRIBE_POD)?)
            .connect()
            .await?,
    );

    let request = fragment.request(tenant)?;
    executes(
        &cluster,
        &mut client,
        "a correct leaf fragment",
        request,
        &[1, 3],
    )
    .await?;

    // One byte of one literal: 'a' becomes 'b' after the leader signed. The
    // request's own fingerprint is recomputed, so only the signed fragment
    // digest can catch it.
    let altered = ScribeFragment::over(
        &cluster,
        &plane,
        &table_ref,
        &columns,
        Some("attrs['kind'] IN ('b', 'c') AND (doc ->> 'n')::bigint = 2"),
    )
    .await?;
    let mut tampered = fragment.request(tenant)?;
    tampered.physical_plan_bytes = altered.plan;
    tampered.plan_fingerprint = altered.fingerprint;
    let refusals = [
        ("a fragment whose signed plan changed by one byte", tampered),
        (
            "a fragment from the previous protocol version",
            fragment.request_with(tenant, |claims| {
                claims.protocol_version = PEER_PROTOCOL_VERSION - 1;
            })?,
        ),
    ];
    refuse_each(&cluster, &mut client, refusals).await?;

    // No client certificate: the peer plane must never read the body.
    let before = (
        cluster.scribe_fragments(SCRIBE_POD)?,
        cluster.peer_body_polls(),
    );
    if let Ok(channel) = PeerDial::member(cluster.peer_ca(), cluster.peer_addr(SCRIBE_POD)?)
        .with_identity(DialIdentity::Anonymous)
        .connect()
        .await
        && OraclePeerServiceClient::new(channel)
            .execute_fragment(fragment.request(tenant)?)
            .await
            .is_ok()
    {
        return Err("an anonymous origin opened a row stream".into());
    }
    if (
        cluster.scribe_fragments(SCRIBE_POD)?,
        cluster.peer_body_polls(),
    ) != before
    {
        return Err("an anonymous origin reached the fragment body".into());
    }

    cluster.shutdown().await?;
    Ok(())
}

/// Sends each request to the Scribe and requires it to refuse it unexecuted.
///
/// # Errors
///
/// Returns a message naming the first request that is not refused as
/// unauthorized, or that executes.
async fn refuse_each(
    cluster: &PeerCluster,
    client: &mut OraclePeerServiceClient<tonic::transport::Channel>,
    requests: impl IntoIterator<Item = (&str, proto::ExecuteFragmentRequest)>,
) -> Result<(), PeerJourneyError> {
    for (description, request) in requests {
        let before = cluster.scribe_fragments(SCRIBE_POD)?;
        match client.execute_fragment(request).await {
            Err(status) if status.code() == tonic::Code::PermissionDenied => {}
            Err(status) => return Err(format!("{description} failed with {status}").into()),
            Ok(_) => return Err(format!("{description} opened a row stream").into()),
        }
        if cluster.scribe_fragments(SCRIBE_POD)? != before {
            return Err(format!("{description} executed on the Scribe").into());
        }
    }
    Ok(())
}

/// A Scribe judges a listing before it captures anything, resolves a table it
/// has nothing cached of with one catalog statement there, and reads that
/// capture's fragments without another, for no authority but the listing's.
///
/// # Panics
///
/// Panics when any claim in the journey fails, naming the claim.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn a_listing_settles_what_its_fragments_reuse() {
    prove_a_listing_settles_what_its_fragments_reuse()
        .await
        .expect("listing and fragment journey");
}

/// Drives the listing journey against one live topology with two Scribes, one
/// of which never writes.
///
/// Every request crosses the real peer listener, and every statement a Scribe
/// issues inside a listing or a fragment is counted, whatever it reads.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn prove_a_listing_settles_what_its_fragments_reuse() -> Result<(), PeerJourneyError> {
    let cluster = PeerCluster::start(&[
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostQuery,
        ServerTarget::BifrostIngest,
        ServerTarget::BifrostIngest,
    ])
    .await?;
    let plane = ReservationPlane::observe(&cluster).await?;
    fragments_reuse_what_the_listing_resolved(&cluster, &plane).await?;
    refused_listings_capture_nothing(&cluster).await?;
    an_idle_scribe_keeps_the_uid_across_a_publication(&cluster).await?;
    cluster.shutdown().await?;
    Ok(())
}

/// A cold listing costs one statement and its fragments none, a warm one
/// neither, and a capture whose cut was dropped before its first fragment
/// costs that fragment one. Every fragment returns the live rows.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn fragments_reuse_what_the_listing_resolved(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    let table = TableRef::new(BifrostNamespace::Bifrost, "peer_uncached_probe");
    let tenant = cluster.tenant();
    // Writes the live rows; its own listing is setup.
    ScribeFragment::live(cluster, plane, &table.name).await?;
    let catalog = catalog(cluster)?;
    let mut client = OraclePeerServiceClient::new(
        PeerDial::member(cluster.peer_ca(), cluster.peer_addr(SCRIBE_POD)?)
            .connect()
            .await?,
    );
    let build = || ScribeFragment::over(cluster, plane, &table, &["id"], None);

    catalog.evict_current_definition(&table, tenant);
    catalog.evict_cut(tenant, &table);
    let (cold, listed) = ScribeCall::observe(cluster, LISTING, build()).await?;
    listed.cost(1, "a cold listing")?;
    let (warm, listed) = ScribeCall::observe(cluster, LISTING, build()).await?;
    listed.cost(0, "a warm listing")?;
    for (description, fragment) in [
        ("a cold capture's first fragment", &cold),
        ("a cold capture's repeated fragment", &cold),
        ("a warm capture's fragment", &warm),
    ] {
        let request = fragment.request(tenant.as_uuid())?;
        let run = executes(cluster, &mut client, description, request, &LIVE_IDS);
        let ((), read) = ScribeCall::observe(cluster, FRAGMENT, run).await?;
        read.cost(0, description)?;
    }

    // The UID alone is left: the listing needs no more, and the fragment's
    // schema is the first use of a cut.
    catalog.evict_current_definition(&table, tenant);
    build().await?;
    catalog.evict_cut(tenant, &table);
    let (known, listed) = ScribeCall::observe(cluster, LISTING, build()).await?;
    listed.cost(0, "a listing of a known UID")?;
    for (description, statements) in [
        ("the first fragment of a known UID", 1),
        ("its repeated fragment", 0),
    ] {
        let request = known.request(tenant.as_uuid())?;
        let run = executes(cluster, &mut client, description, request, &LIVE_IDS);
        let ((), read) = ScribeCall::observe(cluster, FRAGMENT, run).await?;
        read.cost(statements, description)?;
    }

    refused_fragments_stop_at_their_check(cluster, &mut client, &cold, &table).await
}

/// A fragment naming another authority than its capture's is refused before
/// its plan is decoded or a provider resolved, and one naming a column the
/// table lacks is refused by the resolver. Each is refused once, for no
/// statement.
///
/// A plan that does not decode tells the order apart: under the capture's own
/// authority it fails as a plan, and under another it is never looked at.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn refused_fragments_stop_at_their_check(
    cluster: &PeerCluster,
    client: &mut OraclePeerServiceClient<tonic::transport::Channel>,
    valid: &ScribeFragment,
    table: &TableRef,
) -> Result<(), PeerJourneyError> {
    let tenant = cluster.tenant().as_uuid();
    let follower = cluster
        .server(SCRIBE_POD)?
        .state()
        .bifrost_ingest()
        .ok_or("the Scribe pod composes no Scribe")?
        .fragment_follower();
    // Another principal's boundary, itself complete, under a request that is
    // otherwise the valid one.
    let mut other = authority(cluster, table).await?;
    other.revision = Some(2);
    let substituted = ScribeFragment {
        permission_digest: other.digest()?.as_str().to_owned(),
        ..valid.clone()
    };
    let undecodable = |fragment: &ScribeFragment| {
        let plan = b"not a plan".to_vec();
        ScribeFragment {
            fingerprint: physical_plan_fingerprint(&plan),
            plan,
            ..fragment.clone()
        }
    };
    let mut absent = valid.clone();
    absent.assignment.required_columns = vec!["absent".to_owned()];

    let authority = "capture was taken under another authority";
    for (description, fragment, reason, resolutions) in [
        (
            "an undecodable plan",
            undecodable(valid),
            "request fails its preflight",
            0,
        ),
        (
            "an undecodable plan under another authority",
            undecodable(&substituted),
            authority,
            0,
        ),
        (
            "a capture read under another authority",
            substituted,
            authority,
            0,
        ),
        (
            "a column the table lacks",
            absent,
            "assignment contradicts the registered table",
            1,
        ),
    ] {
        let before = follower.effect_counts();
        let request = fragment.request(tenant)?;
        let run = refuse_each(cluster, client, [(description, request)]);
        let ((), refused) = ScribeCall::observe(cluster, FRAGMENT, run).await?;
        refused.cost(0, description)?;
        if refused.refusals != [reason] {
            return Err(format!("{description} was refused as {:?}", refused.refusals).into());
        }
        let expected = (before.0 + resolutions, before.1, before.2, before.3);
        if follower.effect_counts() != expected {
            return Err(format!("{description} got past its check").into());
        }
    }

    // The same counters move for the valid fragment.
    let before = follower.effect_counts();
    let request = valid.request(tenant)?;
    executes(cluster, client, "the valid fragment", request, &LIVE_IDS).await?;
    let after = follower.effect_counts();
    if (after.0, after.1) != (before.0 + 1, before.1 + 1) {
        return Err("a valid fragment was not resolved and decoded once".into());
    }
    Ok(())
}

/// A listing this Scribe can refuse on its own evidence costs no statement,
/// one naming another UID costs the lookup alone, and an authorized listing of
/// a table with nothing live costs that lookup, opens no document and retains
/// nothing. Neither refusal reaches a capture.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn refused_listings_capture_nothing(cluster: &PeerCluster) -> Result<(), PeerJourneyError> {
    let table = TableRef::new(BifrostNamespace::Bifrost, "peer_uncached_probe");
    let idle = TableRef::new(BifrostNamespace::Bifrost, "peer_empty_probe");
    cluster.register_table(SCRIBE_POD, &idle.name).await?;
    let tenant = cluster.tenant();
    let catalog = catalog(cluster)?;
    let tail = cluster
        .server(SCRIBE_POD)?
        .state()
        .bifrost_ingest()
        .ok_or("the Scribe pod composes no Scribe")?
        .tail_service();
    let mut incomplete = authority(cluster, &table).await?;
    incomplete.ceilings.clear();
    let other = oracle_catalog(cluster)?.table_uid(&idle, tenant).await?;
    let substituted = AuthorizationBoundary::for_test(tenant, &[(table.clone(), other)]);

    for (description, boundary, statements) in [
        ("a listing under an incomplete boundary", incomplete, 0),
        ("a listing of another table of this name", substituted, 1),
    ] {
        catalog.evict_current_definition(&table, tenant);
        catalog.evict_cut(tenant, &table);
        let attempts = tail.capture_attempts_for_test();
        let refused = async {
            match list(cluster, SCRIBE_POD, &table, &boundary, uuid::Uuid::new_v4()).await? {
                Err(TailReadError::Authorization { .. }) => Ok(()),
                other => Err(format!("{description} ended with {other:?}").into()),
            }
        };
        let ((), refused) = ScribeCall::observe(cluster, LISTING, refused).await?;
        refused.cost(statements, description)?;
        if tail.capture_attempts_for_test() != attempts {
            return Err(format!("{description} captured live state").into());
        }
    }

    let boundary = authority(cluster, &idle).await?;
    catalog.evict_current_definition(&idle, tenant);
    catalog.evict_cut(tenant, &idle);
    reset_metadata_reads_for_test();
    let listing =
        async { Ok(list(cluster, SCRIBE_POD, &idle, &boundary, uuid::Uuid::new_v4()).await??) };
    let (empty, listed) = ScribeCall::observe(cluster, LISTING, listing).await?;
    listed.cost(1, "a cold listing of an idle table")?;
    let documents = reset_metadata_reads_for_test();
    if !empty.streams.is_empty() || empty.capture_id.is_some() || documents != 0 {
        return Err(
            format!("an idle table listed {empty:?} and read {documents} documents").into(),
        );
    }
    Ok(())
}

/// A Scribe that never writes a table lists it for no statement after another
/// Scribe publishes to it: the notification drops the cut and leaves the UID.
///
/// # Errors
///
/// Returns the first claim that broke.
async fn an_idle_scribe_keeps_the_uid_across_a_publication(
    cluster: &PeerCluster,
) -> Result<(), PeerJourneyError> {
    let table = TableRef::new(BifrostNamespace::Bifrost, "peer_published_probe");
    cluster.register_table(SCRIBE_POD, &table.name).await?;
    let tenant = cluster.tenant();
    let boundary = authority(cluster, &table).await?;
    let idle = cluster
        .server(IDLE_POD)?
        .state()
        .bifrost_catalog()
        .ok_or("the idle Scribe pod composes no catalog")?;
    idle.evict_current_definition(&table, tenant);
    idle.evict_cut(tenant, &table);
    let listing = async || -> Result<_, PeerJourneyError> {
        Ok(list(cluster, IDLE_POD, &table, &boundary, uuid::Uuid::new_v4()).await??)
    };
    let (_, first) = ScribeCall::observe(cluster, LISTING, listing()).await?;
    first.cost(1, "an idle Scribe's first listing")?;

    // The cut the idle node caches is served until the publication's own
    // notification drops it, so a changed one proves that it arrived.
    let tables = std::slice::from_ref(&table);
    let before = idle.read_cut_cached(tenant, tables, None).await?;
    cluster
        .ingest_rows(SCRIBE_POD, &table.name, 0, 8, 2)
        .await?;
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while idle.read_cut_cached(tenant, tables, None).await?[0].publication_revisions
            == before[0].publication_revisions
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Ok::<_, PeerJourneyError>(())
    })
    .await??;
    idle.evict_cut(tenant, &table);
    let (_, published) = ScribeCall::observe(cluster, LISTING, listing()).await?;
    published.cost(0, "an idle Scribe's listing after a publication")
}

/// Span of one listing on the receiving Scribe.
const LISTING: &str = "bifrost.scribe.listing";
/// Span of one fragment on the receiving Scribe.
const FRAGMENT: &str = "bifrost.scribe.fragment";
/// Ids of the rows [`ScribeFragment::live`] leaves live.
const LIVE_IDS: [i64; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
/// Second Scribe pod of a two-Scribe topology, which writes nothing.
const IDLE_POD: usize = SCRIBE_POD + 1;

/// What a Scribe recorded while it served one listing or fragment.
struct ScribeCall {
    /// Every SQL statement issued inside the call.
    statements: Vec<String>,
    /// Stated reason of every refusal inside the call.
    refusals: Vec<String>,
}

impl ScribeCall {
    /// Runs `call`, which makes exactly one request handled in a span named
    /// `name`, and returns its value with what the Scribe recorded inside that
    /// span and every span under it.
    ///
    /// A span keeps its first events only, and `DataFusion`'s fill the
    /// request's own once the follower builds its session. A statement issued
    /// while a schema resolves precedes that.
    ///
    /// # Errors
    ///
    /// Returns the failure of `call`, or a message when the window holds no
    /// such span or several.
    async fn observe<T>(
        cluster: &PeerCluster,
        name: &str,
        call: impl Future<Output = Result<T, PeerJourneyError>>,
    ) -> Result<(T, Self), PeerJourneyError> {
        let window = cluster.telemetry().checkpoint()?;
        let value = call.await?;
        let spans = cluster.telemetry().delta_since(&window)?.spans;
        let mut requests = spans.iter().filter(|span| span.name == name);
        let (Some(request), None) = (requests.next(), requests.next()) else {
            return Err(format!("the window holds no single {name}").into());
        };
        let mut observed = Self {
            statements: Vec::new(),
            refusals: Vec::new(),
        };
        let mut open = vec![request];
        while let Some(span) = open.pop() {
            for event in &span.events {
                if event
                    .attributes
                    .get("target")
                    .is_some_and(|at| at == "sqlx::query")
                {
                    observed
                        .statements
                        .extend(event.attributes.get("summary").cloned());
                }
                observed
                    .refusals
                    .extend(event.attributes.get("reason").cloned());
            }
            open.extend(
                spans
                    .iter()
                    .filter(|child| child.parent_span_id == span.span_id),
            );
        }
        Ok((value, observed))
    }

    /// Requires the call to have issued exactly `statements` statements.
    ///
    /// # Errors
    ///
    /// Returns a message naming the call `description` and what it issued.
    fn cost(&self, statements: usize, description: &str) -> Result<(), PeerJourneyError> {
        if self.statements.len() == statements {
            return Ok(());
        }
        Err(format!("{description} cost {:?}, not {statements}", self.statements).into())
    }
}

/// Returns the catalog of the Scribe pod that writes.
///
/// # Errors
///
/// Returns a message when the pod is not running or composes no catalog.
fn catalog(cluster: &PeerCluster) -> Result<&Arc<BifrostCatalog>, PeerJourneyError> {
    let catalog = cluster.server(SCRIBE_POD)?.state().bifrost_catalog();
    Ok(catalog.ok_or("the Scribe pod composes no catalog")?)
}

/// Returns an Oracle pod's catalog, which a leader's facts are read from so
/// that no Scribe's cache is warmed.
///
/// # Errors
///
/// Returns a message when the pod is not running or composes no catalog.
fn oracle_catalog(cluster: &PeerCluster) -> Result<&Arc<BifrostCatalog>, PeerJourneyError> {
    let catalog = cluster.server(0)?.state().bifrost_catalog();
    Ok(catalog.ok_or("the Oracle pod composes no catalog")?)
}

/// Returns the boundary of a user who may read every row of `table`.
///
/// # Errors
///
/// Returns the failure to resolve the table's UID.
async fn authority(
    cluster: &PeerCluster,
    table: &TableRef,
) -> Result<AuthorizationBoundary, PeerJourneyError> {
    let tenant = cluster.tenant();
    let table_uid = oracle_catalog(cluster)?.table_uid(table, tenant).await?;
    let source = (table.clone(), table_uid);
    Ok(AuthorizationBoundary::for_test(tenant, &[source]))
}

/// Names `table` of the cluster's tenant as a listing and an assignment do.
fn wire_binding(cluster: &PeerCluster, table: &TableRef) -> TenantTableBinding {
    let namespace = table.namespace.as_str();
    TenantTableBinding {
        tenant_id: cluster.tenant(),
        namespace: namespace
            .strip_prefix("bifrost.")
            .unwrap_or(namespace)
            .to_owned(),
        table: table.name.clone(),
    }
}

/// Lists `table` on the Scribe pod `index` for `query_id` as an Oracle does,
/// over the real peer listener, and returns the Scribe's answer.
///
/// # Errors
///
/// Returns a message when the pod composes no Scribe or cannot be dialed.
async fn list(
    cluster: &PeerCluster,
    index: usize,
    table: &TableRef,
    authorization: &AuthorizationBoundary,
    query_id: uuid::Uuid,
) -> Result<Result<TailCapture, TailReadError>, PeerJourneyError> {
    let stream = cluster
        .server(index)?
        .state()
        .bifrost_ingest()
        .ok_or("the Scribe pod composes no Scribe")?
        .tail_service()
        .stream();
    let request = TailListing {
        node_id: NodeId::new(stream.node_id.as_uuid()),
        fence: u64::try_from(stream.writer_epoch.as_i64())?,
        binding: &wire_binding(cluster, table),
        scope: &bifrost_oracle::scan_sizing::ScanScope::default(),
        query_id,
        authorization,
        expires_at: std::time::SystemTime::now() + std::time::Duration::from_secs(60),
    }
    .to_wire()?;
    let channel = PeerDial::member(cluster.peer_ca(), cluster.peer_addr(index)?)
        .connect()
        .await?;
    Ok(
        TonicTailReadTransport::new(ScribeTailServiceClient::new(channel))
            .list_active_streams(request)
            .await,
    )
}

/// Sends `request` to the Scribe and requires it to execute once and return
/// exactly the rows whose sorted `id` values are `expected`.
///
/// # Errors
///
/// Returns a message naming the request when it is refused, not executed, or
/// returns other rows.
async fn executes(
    cluster: &PeerCluster,
    client: &mut OraclePeerServiceClient<tonic::transport::Channel>,
    description: &str,
    request: proto::ExecuteFragmentRequest,
    expected: &[i64],
) -> Result<(), PeerJourneyError> {
    let before = cluster.scribe_fragments(SCRIBE_POD)?;
    let mut stream = client
        .execute_fragment(request)
        .await
        .map_err(|status| format!("{description} was refused with {status}"))?
        .into_inner();
    // Each batch frame is one self-contained Arrow IPC stream.
    let mut ids = Vec::new();
    while let Some(frame) = stream.message().await? {
        let Some(proto::worker_attempt_frame::Frame::ArrowIpcBatch(bytes)) = frame.frame else {
            continue;
        };
        for batch in arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(bytes), None)? {
            let batch = batch?;
            let column = batch
                .column_by_name("id")
                .and_then(|column| column.as_any().downcast_ref::<arrow::array::Int64Array>())
                .ok_or("the worker batch carries no Int64 id column")?;
            ids.extend(column.values().iter().copied());
        }
    }
    ids.sort_unstable();
    if ids != expected {
        return Err(format!("{description} returned ids {ids:?}, not {expected:?}").into());
    }
    if cluster.scribe_fragments(SCRIBE_POD)? != before + 1 {
        return Err(format!("{description} did not execute").into());
    }
    Ok(())
}

/// One live Scribe fragment built exactly as an Oracle leader builds it.
#[derive(Clone)]
struct ScribeFragment {
    /// The fragment's single hot-provider assignment, owned by the real tenant.
    assignment: FollowerScanAssignment,
    /// Encoded placeholder plan the Scribe decodes.
    plan: Vec<u8>,
    /// Fingerprint of `plan`, bound by the context and the footer.
    fingerprint: String,
    /// Leader Oracle incarnation the fragment claims to come from.
    leader: OracleRoleFence,
    /// Scribe incarnation serving the live stream.
    target: OracleRoleFence,
    /// Query the Scribe retained the fragment's capture for.
    query_id: uuid::Uuid,
    /// Digest of the boundary the capture was taken under.
    permission_digest: String,
}

impl ScribeFragment {
    /// Registers `table`, leaves rows live on the Scribe, and builds the
    /// fragment for the one partition the Scribe reports.
    ///
    /// # Errors
    ///
    /// Returns a message when the table cannot be written, the Scribe reports
    /// no live partition, or the plan cannot be encoded.
    async fn live(
        cluster: &PeerCluster,
        plane: &ReservationPlane,
        table: &str,
    ) -> Result<Self, PeerJourneyError> {
        cluster.register_table(SCRIBE_POD, table).await?;
        cluster.ingest_live_rows(SCRIBE_POD, table, 0, 8, 2).await?;
        let table = TableRef::new(BifrostNamespace::Bifrost, table);
        Self::over(cluster, plane, &table, &["id"], None).await
    }

    /// Lists an already written `table` on the Scribe over the peer listener
    /// and builds the fragment for its one live partition, reading `columns`
    /// under the SQL `predicate`, when one is given.
    ///
    /// `columns` is the signed projection closure, so it must name every
    /// predicate column; the encoded placeholder exposes exactly those
    /// columns. A predicate ships as the leader's live leaf ships one: a
    /// `FilterExec` planned by a default `DataFusion` session above the
    /// placeholder.
    ///
    /// # Errors
    ///
    /// Returns a message when the Scribe reports no live partition, a column
    /// is absent from the table, the predicate does not plan, or the plan
    /// cannot be encoded.
    async fn over(
        cluster: &PeerCluster,
        plane: &ReservationPlane,
        table: &TableRef,
        columns: &[&str],
        predicate: Option<&str>,
    ) -> Result<Self, PeerJourneyError> {
        let authorization = authority(cluster, table).await?;
        let query_id = uuid::Uuid::new_v4();
        let capture = list(cluster, SCRIBE_POD, table, &authorization, query_id).await??;
        let listed = capture
            .streams
            .into_iter()
            .next()
            .ok_or("the Scribe reports no live partition")?;
        let capture_id = capture.capture_id.ok_or("nothing was captured")?;
        let (partition, stream) = (listed.time_partition, listed.stream);
        let binding = wire_binding(cluster, table);
        let schema = oracle_catalog(cluster)?
            .assignment_schema(table, cluster.tenant())
            .await?;
        let schema_fingerprint = assignment_schema_fingerprint(&schema);
        let indices = columns
            .iter()
            .map(|column| schema.index_of(column))
            .collect::<Result<Vec<_>, _>>()?;
        let projected = Arc::new(schema.project(&indices)?);
        let scan_id = format!(
            "oracle:{}.{}:scribe:{}:{}:live",
            binding.namespace,
            binding.table,
            stream.node_id.as_uuid(),
            stream.writer_epoch
        );
        let mut plan: Arc<dyn ExecutionPlan> = Arc::new(RemoteSourcePlaceholderExec::new(
            scan_id.clone(),
            schema_fingerprint.clone(),
            Arc::clone(&projected),
        ));
        if let Some(sql) = predicate {
            let session = SessionContext::new();
            let schema = DFSchema::try_from(projected.as_ref().clone())?;
            let predicate =
                session.create_physical_expr(session.parse_sql_expr(sql, &schema)?, &schema)?;
            plan = Arc::new(FilterExec::try_new(predicate, plan)?);
        }
        let plan = physical_plan_to_bytes_with_extension_codec(
            plan,
            &OraclePhysicalExtensionCodec::encoder(),
        )?
        .to_vec();
        Ok(Self {
            fingerprint: physical_plan_fingerprint(&plan),
            plan,
            assignment: FollowerScanAssignment {
                scan_id,
                binding,
                scribe_provider_cut: Some(ScribeProviderCut {
                    writer_epoch: stream.writer_epoch,
                    start_partition: partition,
                    end_partition: partition,
                    capture_id,
                }),
                schema_fingerprint,
                required_columns: columns.iter().map(|column| (*column).to_owned()).collect(),
            },
            leader: OracleRoleFence {
                node_id: NodeId::new(plane.leader_node_id),
                role: ClusterRole::Oracle,
                fencing_token: plane.leader_fence,
            },
            target: OracleRoleFence {
                node_id: stream.node_id,
                role: ClusterRole::Scribe,
                fencing_token: stream.writer_epoch,
            },
            query_id,
            permission_digest: authorization.digest()?.as_str().to_owned(),
        })
    }

    /// Encodes the fragment with a context naming `context_tenant`.
    ///
    /// Every other claim is the leader's own, so a refusal is attributable to
    /// the tenant alone.
    ///
    /// # Errors
    ///
    /// Returns the assignment-authority digest failure unchanged.
    fn request(
        &self,
        context_tenant: uuid::Uuid,
    ) -> Result<proto::ExecuteFragmentRequest, PeerJourneyError> {
        self.request_with(context_tenant, |_| {})
    }

    /// Encodes the fragment as [`Self::request`] does, then applies `deviate`
    /// to the leader's claims before they are serialized.
    ///
    /// # Errors
    ///
    /// Returns the assignment-authority digest failure unchanged.
    fn request_with(
        &self,
        context_tenant: uuid::Uuid,
        deviate: fn(&mut PeerTicketClaims),
    ) -> Result<proto::ExecuteFragmentRequest, PeerJourneyError> {
        let assignments = vec![self.assignment.clone()];
        let deadline = (chrono::Utc::now() + chrono::Duration::seconds(30)).timestamp_millis();
        let mut claims = PeerTicketClaims {
            protocol_version: PEER_PROTOCOL_VERSION,
            audience: self.target.node_id.as_uuid().as_bytes().to_vec(),
            worker_fence: self.target.fencing_token,
            leader_node_id: self.leader.node_id.as_uuid().as_bytes().to_vec(),
            leader_fence: self.leader.fencing_token,
            query_id: self.query_id.as_bytes().to_vec(),
            tenant_id: context_tenant.as_bytes().to_vec(),
            expires_at_ms: deadline,
            execution_deadline_unix_ms: deadline,
            binding: format!(
                "{}.{}",
                self.assignment.binding.namespace, self.assignment.binding.table
            ),
            fragment_digest: self.fingerprint.clone(),
            manifest_digest: self.fingerprint.clone(),
            projection_digest: self.fingerprint.clone(),
            permission_digest: self.permission_digest.clone(),
            assignment_authority_digest: assignment_authority_digest_for(&assignments)
                .map_err(|error| format!("assignment-authority digest: {error:?}"))?,
        };
        deviate(&mut claims);
        Ok(ExecuteFragmentRequest {
            context: PeerContext {
                claims_bytes: claims.encode_to_vec(),
            },
            physical_plan_bytes: self.plan.clone(),
            reservation_id: ReservationId::new(uuid::Uuid::nil()),
            leader_fence: self.leader.clone(),
            target_fence: self.target.clone(),
            assignments,
            plan_fingerprint: self.fingerprint.clone(),
        }
        .into())
    }
}

/// One claims-level change applied after an otherwise correct context is built.
type ClaimsDeviation = fn(&mut bifrost_oracle::oracle::peer::ReservationTicketClaims);

/// Worker discovery is refused on the private plane and has no internal caller.
///
/// The path carries no graph identity, so it can be bound to no ticket and
/// authorized by nothing. Wyrd pins one worker build across a topology, so
/// there is nothing to discover; the coordinator side refuses to originate the
/// call and the listener refuses to answer it.
///
/// # Errors
///
/// Returns a message when the private listener answers the call.
async fn worker_discovery_is_always_refused(
    cluster: &PeerCluster,
    plane: &ReservationPlane,
) -> Result<(), PeerJourneyError> {
    let outcome = cluster
        .probe(
            &PeerProbePlan::own(&plane.destination).on_path("/worker.WorkerService/GetWorkerInfo"),
        )
        .await?;
    if outcome == "Ok" {
        return Err("worker discovery was answered on the private peer plane".into());
    }
    Ok(())
}
