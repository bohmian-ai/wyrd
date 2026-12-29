//! Process-level gRPC ingest smoke tests.
//!
//! Stands up `build_app_grpc` + `serve_grpc` and proves the C1 ingest auth
//! seam works correctly: an unauthenticated stream is rejected, and a valid
//! token passes auth (the empty stream then terminates without an Unauthenticated
//! error). Reuses the same key/verifier setup as `router_smoke.rs`.

use arrow::array::{ArrayRef, Int64Array, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::PgPool;
use uuid::Uuid;

use bifrost_oracle::catalog::{CompactionRegistration, TableRef, TableUid};
use bifrost_oracle::contracts::{IngressPayload, Scribe, ScribeIngressFrame};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::oracle::boundary::AuthorizationBoundary;
use bifrost_oracle::scan_sizing::ScanScope;
use bifrost_oracle::schema::fingerprint::SchemaFingerprint as ReduxSchemaFingerprint;
use bifrost_oracle::scribe::{replay::replay_wal_directory, tail_rpc::TonicTailReadTransport};
use bifrost_oracle::stream_identity::StreamIdentity;
use bifrost_oracle::tables::{DomainTable, verification::ExecutionsTable};
use bytes::Bytes;
use chrono::Utc;
use tokio_util::sync::CancellationToken;
use vala_sql::TenantConn;
use wyrd_auth::seed::seed_builtin_roles_for_tenant;
use wyrd_runtime::{
    BifrostPermissionScope, BifrostTableScope, PermissionScope, PermissionSet, Principal,
    PrincipalId, PrincipalKind,
};
use wyrd_server::AppState;
use wyrd_server::grpc::{GrpcRouterConfig, build_app_grpc, build_peer_grpc, serve_grpc};
use wyrd_server_auth::{SystemReadAuthority, SystemReadAuthorityError};
use wyrd_server_bifrost::oracle::TailListing;
use wyrd_spec::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{NodeId, TenantTableBinding};
use wyrd_testing::{Bootstrap, WyrdTestServer};
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
use wyrd_tonic::otlp::logs::v1::ResourceLogs;
use wyrd_tonic::otlp::logs_service::ExportLogsServiceRequest;
use wyrd_tonic::otlp::logs_service::logs_service_client::LogsServiceClient;
use wyrd_tonic::otlp::metrics::v1::ResourceMetrics;
use wyrd_tonic::otlp::metrics_service::ExportMetricsServiceRequest;
use wyrd_tonic::otlp::metrics_service::metrics_service_client::MetricsServiceClient;
use wyrd_tonic::otlp::resource::v1::Resource;
use wyrd_tonic::otlp::trace::v1::ResourceSpans;
use wyrd_tonic::otlp::trace_service::ExportTraceServiceRequest;
use wyrd_tonic::otlp::trace_service::trace_service_client::TraceServiceClient;
use wyrd_tonic::tonic::transport::Channel;
use wyrd_tonic::tonic::{Code, Request, Status};
use wyrd_tonic::tonic_health::server::health_reporter;
use wyrd_tonic::wyrd::v1::bifrost_ingest_service_client::BifrostIngestServiceClient;
use wyrd_tonic::wyrd::v1::scribe_tail_service_client::ScribeTailServiceClient;
use wyrd_tonic::wyrd::v1::{InsertBatchRequest, ProducerTraceContext};

/// Seed one additional data tenant through the composed fixture's operator.
///
/// # Panics
/// Panics when the fixture cannot seed the requested tenant.
async fn seed_tenant(server: &WyrdTestServer, tenant: DataTenantId, slug: &str) {
    server
        .pg_fixture()
        .seed_additional_tenant_with_uuid(tenant, slug)
        .await
        .expect("fixture seeds the requested tenant");
    server
        .ensure_builtin_tables_for_test(tenant)
        .await
        .expect("the seeded tenant receives every built-in table");
}

/// Signs in a new User of `tenant` holding the tenant-wide built-in `roles`.
///
/// # Panics
///
/// Panics when the User cannot be created or signed in.
async fn mint_user_jwt(server: &WyrdTestServer, tenant: DataTenantId, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user_in_tenant(tenant, &format!("ingest-{}", uuid::Uuid::now_v7()), roles)
        .await
        .expect("user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    jwt
}

/// Builds two logical rows of the private-tail fixture.
///
/// The fixture table declares no time column, so both rows partition on the
/// one `wyrd_ingested_at` Scribe stamps on their request and share one live
/// partition.
fn non_empty_tail_batch() -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![11, 22]))])
        .expect("private-tail fixture batch is valid")
}

/// The caller-owned logical table the private-tail fixtures read.
///
/// `bifrost.bifrost` is a control namespace with no registrable table, and the
/// Scribe catalog owner refuses an unregistered logical frame. A caller-owned
/// `bifrost.datasets` table is the only registrable shape for a fixture schema,
/// so the tail fixtures seed and read this one.
const TAIL_TABLE: &str = "tail_events";

/// Names the private-tail fixture table for `tenant` on the discovery wire.
fn tail_binding(tenant: DataTenantId) -> TenantTableBinding {
    TenantTableBinding {
        tenant_id: tenant,
        namespace: "datasets".to_owned(),
        table: TAIL_TABLE.to_owned(),
    }
}

/// The authority of a reader of `tenant`'s tail table as `state`'s catalog
/// registers it.
///
/// # Panics
///
/// Panics when the server exposes no catalog or the table is not registered.
async fn tail_authority(state: &AppState, tenant: DataTenantId) -> AuthorizationBoundary {
    let table = TableRef::new(BifrostNamespace::Datasets, TAIL_TABLE);
    let table_uid = state
        .bifrost_catalog()
        .expect("composed server exposes its Bifrost catalog")
        .table_uid(&table, tenant)
        .await
        .expect("the tail table is registered");
    AuthorizationBoundary::for_test(tenant, &[(table, table_uid)])
}

/// Names one listing of `binding` under `authorization`, addressed to the
/// Scribe `stream` identifies.
///
/// # Panics
///
/// Panics when the fixture epoch is negative.
fn tail_listing<'a>(
    stream: StreamIdentity,
    binding: &'a TenantTableBinding,
    scope: &'a ScanScope,
    authorization: &'a AuthorizationBoundary,
) -> TailListing<'a> {
    TailListing {
        node_id: NodeId::new(stream.node_id.as_uuid()),
        fence: u64::try_from(stream.writer_epoch.as_i64()).expect("a non-negative epoch"),
        binding,
        scope,
        query_id: uuid::Uuid::new_v4(),
        authorization,
        expires_at: std::time::SystemTime::now() + Duration::from_secs(30),
    }
}

/// Creates the server-verified identity used to seed the embedded Scribe.
fn test_principal(tenant: DataTenantId) -> Principal {
    Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        PermissionSet::new(),
    )
}

/// Registers the tail fixture table of `tenant`.
///
/// # Panics
///
/// Panics if the composed server exposes no Bifrost catalog or refuses the
/// registration.
async fn register_tail_table(state: &AppState, tenant: DataTenantId) {
    state
        .bifrost_catalog()
        .expect("composed server exposes its Bifrost catalog")
        .register_dataset(
            tenant,
            wyrd_spec::auth::Attribution::unresolved(),
            TableRef::new(BifrostNamespace::Datasets, TAIL_TABLE),
            vec![Field::new("value", DataType::Int64, false)],
            None,
            CompactionRegistration::default(),
        )
        .await
        .expect("tail fixture dataset registers for the authenticated tenant");
}

/// Seeds two logical rows through the production embedded Scribe boundary.
///
/// The frame is the one a transport request would carry: an authenticated
/// tenant, the Gate-owned allow/success audit event, the `value`-only source
/// fingerprint, and the measured wire size.
///
/// # Panics
///
/// Panics if the composed server exposes no Bifrost catalog or Scribe, if
/// dataset registration fails, or if Scribe does not admit both rows.
async fn seed_tail_rows(state: &AppState, tenant: DataTenantId) {
    register_tail_table(state, tenant).await;
    let rows = non_empty_tail_batch();
    let principal = test_principal(tenant);
    let table = TableRef::new(BifrostNamespace::Datasets, TAIL_TABLE);
    let request_id = RequestId::now_v7();
    let measured_wire_bytes = rows.get_array_memory_size();
    let admission = Scribe::ingest_frame(
        state
            .bifrost_ingest()
            .expect("embedded state retains Scribe")
            .scribe()
            .as_ref(),
        ScribeIngressFrame {
            attributed_cards: None,
            dimensions: None,
            authenticated_tenant: tenant,
            workload: principal.workload_uid.clone(),
            attribution: wyrd_spec::auth::Attribution::direct(principal.id).into(),
            principal,
            table,
            expected_schema_fingerprint: Some(ReduxSchemaFingerprint::from_arrow_schema(
                &Schema::new(vec![Field::new("value", DataType::Int64, false)]),
            )),
            table_version: None,
            request_id,
            batch_id: uuid::Uuid::now_v7(),
            measured_wire_bytes,
            payload: IngressPayload::Canonical(
                bifrost_oracle::contracts::CanonicalIngress::unreserved(vec![rows]),
            ),
        },
    )
    .await
    .expect("embedded Scribe admits two logical rows");
    assert_eq!(admission.rows_accepted, 2);
}

fn empty_request() -> InsertBatchRequest {
    InsertBatchRequest {
        table: String::new(),
        arrow_ipc: Bytes::default(),
        wyrd_batch_id: uuid::Uuid::now_v7().as_bytes().to_vec().into(),
        table_version: 1,
        producer_trace_contexts: Vec::new(),
    }
}

/// Encodes one non-empty logical batch for the public native ingress regression.
///
/// # Panics
///
/// Panics when the fixed Arrow batch or IPC stream cannot be constructed.
fn valid_arrow_ipc() -> Vec<u8> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![11_i64, 22_i64]))],
    )
    .expect("valid ingress batch");
    let mut bytes = Vec::new();
    let mut writer =
        StreamWriter::try_new(&mut bytes, schema.as_ref()).expect("IPC writer initializes");
    writer.write(&batch).expect("IPC batch writes");
    writer.finish().expect("IPC stream finishes");
    bytes
}

async fn bind_free_loopback() -> SocketAddr {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind probe listener");
    let addr = probe.local_addr().expect("probe local addr");
    drop(probe);
    addr
}

/// Serves this state's private peer router and returns its address with the
/// authority every client dial must chain to.
///
/// `ScribeTailService` is mounted only on the mutually authenticated peer
/// plane, so a tail contract can only be exercised through a real peer
/// listener. The certificate authority is minted per call: the router is built
/// here rather than taken from a bound server, so nothing else trusts it.
async fn serve_peer_grpc(
    state: &AppState,
) -> (
    SocketAddr,
    CancellationToken,
    wyrd_testing::bifrost::peer_ca::BifrostPeerCa,
) {
    let authority = wyrd_testing::bifrost::peer_ca::BifrostPeerCa::generate(
        wyrd_server_foundation::PEER_SERVER_NAME,
    )
    .expect("peer certificate authority mints");
    let leaf = authority
        .issue_leaf("peer-listener")
        .expect("peer leaf issues");
    let tls = wyrd_tonic::server::MutualTlsServerConfig::from_pem(
        leaf.certificate_pem().as_bytes(),
        leaf.private_key_pem().as_bytes(),
        authority.ca_certificate_pem().as_bytes(),
    );
    let router = build_peer_grpc(state, tls)
        .expect("peer router builds")
        .expect("an API-serving target mounts the peer plane");
    let bind = bind_free_loopback().await;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move { serve_grpc(router, bind, token).await });
    (bind, shutdown, authority)
}

/// Dials a served peer listener as an authorized member of its trust domain.
async fn connect_peer_channel(
    addr: SocketAddr,
    authority: &wyrd_testing::bifrost::peer_ca::BifrostPeerCa,
) -> Channel {
    let leaf = authority
        .issue_leaf("peer-client")
        .expect("client leaf issues");
    let endpoint = wyrd_tonic::transport::mutually_authenticated_tls_endpoint(
        format!("https://{addr}"),
        authority.ca_certificate_pem().as_bytes(),
        authority.server_name().to_owned(),
        leaf.certificate_pem().as_bytes(),
        leaf.private_key_pem().as_bytes(),
    )
    .expect("mutually authenticated endpoint builds");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match endpoint.clone().connect().await {
            Ok(channel) => return channel,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "peer listener never accepted a dial: {error}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}

async fn connect_channel(addr: SocketAddr) -> Channel {
    let url = format!("http://{addr}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Channel::from_shared(url.clone())
            .expect("endpoint parses")
            .connect()
            .await
        {
            Ok(channel) => return channel,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "gRPC channel never connected within 5s: {error}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn connect_grpc(addr: SocketAddr) -> BifrostIngestServiceClient<Channel> {
    BifrostIngestServiceClient::new(connect_channel(addr).await)
}

/// Builds a valid resource whose encoded body is bulky but transport-admissible.
///
/// The size must clear two independent ceilings for this fixture to prove what
/// it claims. Byte-weighted transport admission runs at the server edge, ahead
/// of authentication, and refuses an encoded body larger than the composed
/// aggregate reserve with `ResourceExhausted` — a refusal that would mask the
/// authentication decision under test. Sizing the payload from the live
/// admission bounds keeps the body large enough that decoding it would be
/// visible work, while guaranteeing the request reaches the authenticator.
fn near_cap_resource(payload_bytes: usize) -> Resource {
    Resource {
        attributes: vec![KeyValue {
            key: "payload".to_owned(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("x".repeat(payload_bytes))),
            }),
        }],
        dropped_attributes_count: 0,
        entity_refs: Vec::new(),
    }
}

/// Proves outer authentication rejects every signal before codec or Scribe work.
#[tokio::test]
async fn otlp_unauthenticated_precedes_decode() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    let (_, health_service) = health_reporter();
    let router = build_app_grpc(
        state,
        health_service,
        GrpcRouterConfig {
            reflection_enabled: false,
            tls_identity: None,
            tenant_spans: None,
        },
    )
    .expect("gRPC router builds");
    let bind = bind_free_loopback().await;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move { serve_grpc(router, bind, token).await });
    let channel = connect_channel(bind).await;
    wyrd_server::grpc::reset_otlp_codec_activity();
    let admission = state.bifrost.transport_admission();
    let payload_bytes = admission.limit_bytes().min(admission.message_limit_bytes()) / 2;
    assert!(
        payload_bytes > 0,
        "the composed transport reserve must admit a non-empty encoded body"
    );

    let trace = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(near_cap_resource(payload_bytes)),
            ..ResourceSpans::default()
        }],
    };
    let trace_status = TraceServiceClient::new(channel.clone())
        .export(Request::new(trace))
        .await
        .expect_err("missing trace auth must win");
    assert_eq!(trace_status.code(), Code::Unauthenticated);

    let metrics = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(near_cap_resource(payload_bytes)),
            ..ResourceMetrics::default()
        }],
    };
    let mut metrics_request = Request::new(metrics);
    metrics_request.metadata_mut().insert(
        "authorization",
        "Bearer invalid"
            .parse()
            .expect("static invalid token metadata"),
    );
    let metrics_status = MetricsServiceClient::new(channel.clone())
        .export(metrics_request)
        .await
        .expect_err("invalid metrics auth must win");
    assert_eq!(metrics_status.code(), Code::Unauthenticated);

    let logs = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(near_cap_resource(payload_bytes)),
            ..ResourceLogs::default()
        }],
    };
    let logs_status = LogsServiceClient::new(channel)
        .export(Request::new(logs))
        .await
        .expect_err("missing logs auth must win");
    assert_eq!(logs_status.code(), Code::Unauthenticated);

    shutdown.cancel();
    let activity = wyrd_server::grpc::snapshot_otlp_codec_activity();
    assert_eq!(activity.preflight, 0);
    assert_eq!(activity.decode, 0);
    assert_eq!(activity.scribe_reservation, 0);

    server.shutdown().await.expect("server shuts down");
}

#[tokio::test]
async fn ingest_unauthenticated_is_rejected() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    let (_, health_service) = health_reporter();
    let router = build_app_grpc(
        state,
        health_service,
        GrpcRouterConfig {
            reflection_enabled: false,
            tls_identity: None,
            tenant_spans: None,
        },
    )
    .expect("gRPC router builds with token verifier");

    let bind = bind_free_loopback().await;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move { serve_grpc(router, bind, token).await });

    let mut client = connect_grpc(bind).await;
    let status = client
        .insert_batch(Request::new(empty_request()))
        .await
        .expect_err("unauthenticated ingest must be rejected");

    shutdown.cancel();

    assert_eq!(
        status.code(),
        Code::Unauthenticated,
        "missing token must yield Unauthenticated; got: {status:?}"
    );

    server.shutdown().await.expect("server shuts down");
}

/// A well-formed token for the fixture tenant reaches the ingest service.
///
/// The negative sibling proves a missing token is refused; this one pins the
/// other side, so a revocation or tenant-admission change cannot start
/// rejecting every valid caller while the refusal test still passes.
///
/// # Panics
/// Panics when the test server fails to start, seed its tenant, build its
/// gRPC router, bind its listener, or shut down, and when a valid token is
/// answered with `Unauthenticated`.
#[tokio::test]
async fn ingest_valid_token_is_not_rejected_as_unauthenticated() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    // The fixture's own tenant, so any refusal past verification is about the
    // request rather than a tenant the fixture never provisioned.
    let tenant = server.data_tenant_id();
    let jwt = mint_user_jwt(&server, tenant, &[]).await;

    let (_, health_service) = health_reporter();
    let router = build_app_grpc(
        state,
        health_service,
        GrpcRouterConfig {
            reflection_enabled: false,
            tls_identity: None,
            tenant_spans: None,
        },
    )
    .expect("gRPC router builds with token verifier");

    let bind = bind_free_loopback().await;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move { serve_grpc(router, bind, token).await });

    let mut client = connect_grpc(bind).await;
    let mut request = Request::new(empty_request());
    request.metadata_mut().insert(
        "x-wyrd-access-token",
        format!("Bearer {jwt}").parse().expect("metadata value"),
    );

    let result = client.insert_batch(request).await;
    shutdown.cancel();

    match result {
        Ok(_) => {}
        Err(status) => {
            assert_ne!(
                status.code(),
                Code::Unauthenticated,
                "valid token must not yield Unauthenticated; got: {status:?}"
            );
        }
    }

    server.shutdown().await.expect("server shuts down");
}

/// Seeds a fresh tenant holding logical dataset `table_name`, serves the
/// application gRPC router, and sends it one valid Arrow batch carrying
/// `producers` as an admin of that tenant.
///
/// # Errors
/// Returns the router's refusal of the batch.
///
/// # Panics
/// Panics when seeding, dataset registration, or the router fails, or the
/// acknowledgement names another batch.
async fn ingest_logical_batch(
    server: &WyrdTestServer,
    table_name: &str,
    producers: Vec<ProducerTraceContext>,
) -> Result<(), Status> {
    let tenant = DataTenantId::new_v7();
    register_logical_dataset(server, tenant, table_name).await;
    insert_logical_batch(server, tenant, table_name, producers).await
}

/// Seeds `tenant` holding logical dataset `table_name`.
///
/// # Panics
/// Panics when seeding or dataset registration fails.
async fn register_logical_dataset(server: &WyrdTestServer, tenant: DataTenantId, table_name: &str) {
    let state = server.state();
    seed_tenant(server, tenant, table_name).await;
    let mut tenant_conn = TenantConn::acquire(state.postgres.app_pool(), tenant)
        .await
        .expect("tenant role seed connection");
    seed_builtin_roles_for_tenant(&mut tenant_conn, tenant)
        .await
        .expect("built-in roles seed for ingress principal");
    tenant_conn.commit().await.expect("role seed commits");
    state
        .bifrost_catalog()
        .expect("composed server exposes its Bifrost catalog")
        .register_dataset(
            tenant,
            wyrd_spec::auth::Attribution::unresolved(),
            TableRef::new(BifrostNamespace::Datasets, table_name),
            vec![Field::new("value", DataType::Int64, false)],
            None,
            CompactionRegistration::default(),
        )
        .await
        .expect("logical dataset registers for the authenticated tenant");
}

/// Serves the application gRPC router and sends it one valid Arrow batch for
/// `tenant`'s logical dataset `table_name`, carrying `producers`, as an admin
/// of that tenant.
///
/// # Errors
/// Returns the router's refusal of the batch.
///
/// # Panics
/// Panics when the router fails or the acknowledgement names another batch.
async fn insert_logical_batch(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    table_name: &str,
    producers: Vec<ProducerTraceContext>,
) -> Result<(), Status> {
    let state = server.state();
    let jwt = mint_user_jwt(server, tenant, &["admin"]).await;
    let batch_id = uuid::Uuid::now_v7();

    let (_, health_service) = health_reporter();
    let router = build_app_grpc(
        state,
        health_service,
        GrpcRouterConfig {
            reflection_enabled: false,
            tls_identity: None,
            tenant_spans: None,
        },
    )
    .expect("gRPC router builds with token verifier");
    let bind = bind_free_loopback().await;
    let shutdown = CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move { serve_grpc(router, bind, token).await });

    let mut request = Request::new(InsertBatchRequest {
        table: format!("bifrost.datasets.{table_name}"),
        arrow_ipc: valid_arrow_ipc().into(),
        wyrd_batch_id: batch_id.as_bytes().to_vec().into(),
        table_version: 1,
        producer_trace_contexts: producers,
    });
    request.metadata_mut().insert(
        "x-wyrd-access-token",
        format!("Bearer {jwt}").parse().expect("metadata value"),
    );
    let response = connect_grpc(bind).await.insert_batch(request).await;
    shutdown.cancel();
    assert_eq!(
        response?.into_inner().wyrd_batch_id.as_ref(),
        batch_id.as_bytes()
    );
    Ok(())
}

/// Routes valid Arrow IPC through Gate, Scribe catalog resolution, and durable WAL ACK.
///
/// # Panics
///
/// Panics when fixture construction, authenticated ingress, shutdown, WAL
/// replay, or the durability assertions fail.
#[tokio::test]
async fn embedded_ingest_resolves_catalog_and_durably_acknowledges_arrow() {
    const TABLE_NAME: &str = "embedded_ingress_catalog";
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    ingest_logical_batch(&server, TABLE_NAME, Vec::new())
        .await
        .expect("valid logical ingress reaches Scribe and is durably acknowledged");

    // The ACK is returned only after the WAL fsync, so the accepted record is
    // already on disk. Replay before draining Scribe: a graceful shutdown
    // flushes and publishes every accepted generation and seals its LSNs, and
    // replay suppresses sealed records, so a post-shutdown replay is correctly
    // empty and proves nothing about the acknowledged append.
    let replayed = replay_wal_directory(
        server
            .scribe_wal_root_for_test()
            .expect("Scribe-composed server owns a WAL root"),
    )
    .expect("acknowledged WAL replays");
    let accepted = replayed
        .values()
        .find(|stream| stream.seal_key.table.name == TABLE_NAME)
        .unwrap_or_else(|| {
            let replayed_tables = replayed
                .values()
                .map(|stream| stream.seal_key.table.fqn())
                .collect::<Vec<_>>();
            panic!(
                "catalog-resolved logical table has durable WAL state; replayed: {replayed_tables:?}"
            )
        });
    assert_eq!(accepted.data_records.len(), 1);

    state
        .bifrost_ingest()
        .expect("fixture retains Scribe")
        .scribe()
        .shutdown(Instant::now() + Duration::from_secs(1))
        .await;

    server.shutdown().await.expect("server shuts down");
}

/// While process pressure is critical, a public append is refused with
/// Scribe's existing busy answer before Scribe accepts any of it, and once
/// pressure recovers a public append is durably acknowledged again.
///
/// # Panics
/// Panics when pressure is not critical, the pressured append is accepted or
/// refused with another answer, or the recovered append is not acknowledged.
#[tokio::test]
async fn critical_pressure_refuses_public_appends_until_it_recovers() {
    use wyrd_runtime::resources::PressureState;
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let workloads = server.state().resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);

    let refused = ingest_logical_batch(&server, "pressured_append", Vec::new())
        .await
        .expect_err("a public append is refused under critical pressure");
    assert_eq!(
        refused.code(),
        Code::ResourceExhausted,
        "the refusal is Scribe's busy answer: {refused:?}"
    );

    overcommitted.set(0);
    assert_ne!(workloads.sample(0).state, PressureState::Critical);
    ingest_logical_batch(&server, "recovered_append", Vec::new())
        .await
        .expect("a public append is acknowledged once pressure recovers");
    server.shutdown().await.expect("server shuts down");
}

/// Sets `tenant`'s own resource `rules` and publishes `used_bytes` as its
/// measured ingress and standalone object bytes.
///
/// # Panics
/// Panics when the rules do not decode or the usage cannot be published.
async fn tenant_usage(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    rules: serde_json::Value,
    used_bytes: u64,
) {
    let state = server.state();
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            tenant,
            &serde_json::from_value(rules).expect("valid resource rules"),
            used_bytes,
        )
        .await;
}

/// Posts one OTLP/HTTP JSON span for `tenant` as an admin of that tenant and
/// returns the answer's status and body.
///
/// # Panics
/// Panics when the request cannot be built or the route does not answer.
async fn post_otlp_span(server: &WyrdTestServer, tenant: DataTenantId) -> (u16, serde_json::Value) {
    let jwt = mint_user_jwt(server, tenant, &["admin"]).await;
    let span = serde_json::json!({ "resourceSpans": [{
        "resource": { "attributes": [
            { "key": "service.name", "value": { "stringValue": "budget" } }
        ] },
        "scopeSpans": [{ "spans": [{
            "traceId": "5b8efff798038103d269b633813fc60c",
            "spanId": "eee19b7ec3c1b174",
            "name": "budgeted",
            "kind": 1,
            "startTimeUnixNano": Utc::now().timestamp_nanos_opt().expect("now fits").to_string(),
            "endTimeUnixNano": Utc::now().timestamp_nanos_opt().expect("now fits").to_string(),
        }] }],
    }] });
    let response = server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::post("/v1/traces")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(span.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("route answers");
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// The fully qualified tables holding acknowledged WAL records of `tenant`.
///
/// # Panics
/// Panics when the server has no WAL root or the WAL does not replay.
fn acknowledged_tables(server: &WyrdTestServer, tenant: DataTenantId) -> Vec<String> {
    replay_wal_directory(
        server
            .scribe_wal_root_for_test()
            .expect("Scribe owns a WAL root"),
    )
    .expect("acknowledged WAL replays")
    .values()
    .filter(|stream| stream.seal_key.tenant == tenant && !stream.data_records.is_empty())
    .map(|stream| stream.seal_key.table.fqn())
    .collect()
}

/// An exhausted ingress `reject` budget refuses a public native append and
/// an OTLP export at the shared Gate before Scribe acknowledges any row,
/// with the typed budget refusal on each transport; an exhausted
/// `allow_and_report` budget admits both.
///
/// # Panics
/// Panics when a refused write is acknowledged or refused with another
/// answer, or a tracking-budget write is refused.
#[tokio::test]
async fn exhausted_ingress_budget_refuses_public_appends_at_the_gate() {
    const TABLE_NAME: &str = "budgeted_append";
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant = DataTenantId::new_v7();
    register_logical_dataset(&server, tenant, TABLE_NAME).await;
    let rules = |action: &str| {
        serde_json::json!({ "bifrost_ingress": {
            "period": "calendar_day_utc", "bytes": 10, "on_exhaustion": action,
        } })
    };
    tenant_usage(&server, tenant, rules("reject"), 10).await;

    let refused = insert_logical_batch(&server, tenant, TABLE_NAME, Vec::new())
        .await
        .expect_err("a native append is refused");
    assert_eq!(refused.code(), Code::ResourceExhausted, "{refused:?}");
    assert!(
        refused.message().contains("budget"),
        "the refusal names the budget: {refused:?}"
    );
    let (status, problem) = post_otlp_span(&server, tenant).await;
    assert_eq!(status, 429, "{problem}");
    assert_eq!(problem["code"], "WYRD_USAGE_429_BUDGET_EXCEEDED");
    let violation = &problem["details"]["violations"][0];
    assert_eq!(violation["resource"], "bifrost_ingress");
    assert_eq!(violation["period"], "calendar_day_utc");
    assert_eq!(violation["used_bytes"], 10);
    let acknowledged = acknowledged_tables(&server, tenant);
    assert!(
        !acknowledged
            .iter()
            .any(|table| table.ends_with(TABLE_NAME) || table.ends_with("traces.spans")),
        "no refused row is acknowledged: {acknowledged:?}"
    );

    tenant_usage(&server, tenant, rules("allow_and_report"), 10).await;
    insert_logical_batch(&server, tenant, TABLE_NAME, Vec::new())
        .await
        .expect("a tracking budget admits a native append");
    let (status, problem) = post_otlp_span(&server, tenant).await;
    assert_eq!(
        status, 200,
        "a tracking budget admits an OTLP export: {problem}"
    );
    let acknowledged = acknowledged_tables(&server, tenant);
    for suffix in [TABLE_NAME, "traces.spans"] {
        assert!(
            acknowledged.iter().any(|table| table.ends_with(suffix)),
            "{suffix} is acknowledged: {acknowledged:?}"
        );
    }
    server.shutdown().await.expect("server shuts down");
}

/// The Gate write span is the CONSUMER of a queued batch: it links each valid
/// producer context the batch carries, in order, and skips a malformed one
/// without refusing the batch's rows.
///
/// # Panics
/// Panics when telemetry, the server, or ingestion fails, or the write span's
/// links differ from the valid producer contexts.
#[tokio::test]
async fn batch_ingest_span_links_each_producer_context() {
    let (_telemetry, traces) =
        wyrd_server::install_capture_runtime(wyrd_telemetry::TelemetryConfig::default())
            .expect("production-shaped telemetry installs");
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let producer = |trace: u8, span: u8| ProducerTraceContext {
        trace_id: vec![trace; 16],
        span_id: vec![span; 8],
        trace_flags: 1,
        trace_state: String::new(),
    };
    let checkpoint = traces.checkpoint();

    ingest_logical_batch(
        &server,
        "linked_producers",
        vec![
            producer(0xaa, 0x01),
            producer(0xbb, 0),
            producer(0xcc, 0x02),
        ],
    )
    .await
    .expect("a malformed producer context never refuses the batch");

    let spans = traces.finished_since(checkpoint);
    let write = spans
        .iter()
        .find(|span| span.name == "bifrost.gate.write")
        .unwrap_or_else(|| panic!("the batch is written under the Gate span: {spans:#?}"));
    assert_eq!(write.kind, "Consumer", "{write:#?}");
    assert_eq!(
        write.links,
        [
            ("aa".repeat(16), "01".repeat(8)),
            ("cc".repeat(16), "02".repeat(8)),
        ],
        "{write:#?}"
    );
    server.shutdown().await.expect("server shuts down");
}

/// The seeded live partition is listed alike through the mTLS generated-tonic
/// client and by the server's own Oracle, which skips the RPC.
///
/// # Panics
/// Panics if discovery fails or names another stream than the local Scribe.
#[tokio::test]
async fn scribe_tail_tonic_lists_seeded_partition() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    let tenant = server.data_tenant_id();
    seed_tail_rows(state, tenant).await;
    let scribe = state
        .bifrost_ingest()
        .expect("embedded state retains Scribe");
    let stream = scribe.tail_service().stream();

    let (bind, shutdown, authority) = serve_peer_grpc(state).await;
    let remote = TonicTailReadTransport::new(ScribeTailServiceClient::new(
        connect_peer_channel(bind, &authority).await,
    ));
    let (binding, scope) = (tail_binding(tenant), ScanScope::default());
    let boundary = tail_authority(state, tenant).await;
    let listing = tail_listing(stream, &binding, &scope, &boundary);
    let listed = [
        remote
            .list_active_streams(listing.to_wire().expect("the listing encodes"))
            .await,
        scribe
            .tail_admission()
            .list(tail_listing(stream, &binding, &scope, &boundary))
            .await,
    ];
    for capture in listed {
        let capture = capture.expect("authorized discovery lists the seeded partition");
        let [listed] = capture.streams.as_slice() else {
            panic!("one live partition holds the seeded rows: {capture:?}");
        };
        assert_eq!(listed.stream.node_id.as_uuid(), stream.node_id.as_uuid());
        assert_eq!(
            listed.stream.writer_epoch,
            u64::try_from(stream.writer_epoch.as_i64()).expect("a non-negative epoch")
        );
        assert!(capture.capture_id.is_some(), "the listed rows are retained");
    }
    shutdown.cancel();

    server.shutdown().await.expect("server shuts down");
}

/// A listing reads the one registered table its authority covers. The peer
/// certificate only reaches the endpoint: it opens no table by itself.
///
/// An authorized listing of an idle table reports the table's revision and
/// retains nothing. A table that is not registered, another tenant's table and
/// a request without its context are refused before anything is captured.
///
/// # Panics
/// Panics when an authorized listing fails or names another tenant's
/// partitions, or a refused one is answered or reaches a capture.
#[tokio::test]
async fn scribe_tail_listing_trusts_the_peer_and_scopes_to_the_table() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let state = server.state();
    let owner_tenant = DataTenantId::new_v7();
    let other_tenant = DataTenantId::new_v7();
    seed_tenant(&server, owner_tenant, "tail-owner").await;
    seed_tenant(&server, other_tenant, "tail-other").await;
    seed_tail_rows(state, owner_tenant).await;
    register_tail_table(state, other_tenant).await;
    let tail = state
        .bifrost_ingest()
        .expect("embedded state retains Scribe")
        .tail_service();

    let (bind, shutdown, authority) = serve_peer_grpc(state).await;
    let mut client = ScribeTailServiceClient::new(connect_peer_channel(bind, &authority).await);
    let scope = ScanScope::default();
    let owner = tail_authority(state, owner_tenant).await;
    let other = tail_authority(state, other_tenant).await;
    let wire = |binding: &TenantTableBinding, boundary: &AuthorizationBoundary| {
        tail_listing(tail.stream(), binding, &scope, boundary)
            .to_wire()
            .expect("the listing encodes")
    };

    let seeded = client
        .list_active_streams(wire(&tail_binding(owner_tenant), &owner))
        .await
        .expect("the owner's table is listed")
        .into_inner();
    assert_eq!(seeded.streams.len(), 1, "the seeded partition is listed");
    assert_eq!(tail.retained_captures_for_test(), 1);

    let idle = client
        .list_active_streams(wire(&tail_binding(other_tenant), &other))
        .await
        .expect("a registered idle table is listed")
        .into_inner();
    assert!(
        idle.streams.is_empty(),
        "another tenant's rows never appear"
    );
    assert!(idle.capture_id.is_empty());
    assert_eq!(tail.retained_captures_for_test(), 1);

    let unregistered = TenantTableBinding {
        table: "tail_events_absent".to_owned(),
        ..tail_binding(owner_tenant)
    };
    let absent = AuthorizationBoundary::for_test(
        owner_tenant,
        &[(
            TableRef::new(BifrostNamespace::Datasets, &unregistered.table),
            TableUid::from_bytes([1; 16]),
        )],
    );
    let mut bare = wire(&tail_binding(owner_tenant), &owner);
    bare.context = None;
    let attempts = tail.capture_attempts_for_test();
    for (refused, request) in [
        ("an unregistered table", wire(&unregistered, &absent)),
        (
            "another tenant's table",
            wire(&tail_binding(owner_tenant), &other),
        ),
        ("a certificate alone", bare),
    ] {
        let status = client
            .list_active_streams(request)
            .await
            .expect_err("the listing is refused");
        assert_eq!(status.code(), Code::PermissionDenied, "{refused}");
        assert_eq!(
            status.message(),
            "tail authorization failed: tail listing is not authorized"
        );
    }
    assert_eq!(tail.capture_attempts_for_test(), attempts);
    shutdown.cancel();

    server.shutdown().await.expect("server shuts down");
}

/// Encodes one well-formed `bifrost.verification.executions` row with `subject_card_uid`.
///
/// Carries every authored column of the built-in result table, taken from
/// [`ExecutionsTable::arrow_fields`] so the row tracks the canonical declaration:
/// a completed passing result, every optional column
/// null, and `subject_card_uid` in the correlation column.
///
/// # Panics
///
/// Panics when the fixed Arrow batch or IPC stream cannot be constructed.
fn verification_result_ipc(subject_card_uid: &str) -> Vec<u8> {
    let mut fields = ExecutionsTable::arrow_fields();
    fields.push(Field::new("subject_card_uid", DataType::Utf8, true));
    let now = Utc::now().timestamp_micros();
    let columns: Vec<ArrayRef> = fields
        .iter()
        .map(|field| match (field.name().as_str(), field.data_type()) {
            ("result_id" | "execution_id" | "verifier_card_uid", _) => {
                Arc::new(StringArray::from(vec![uuid::Uuid::now_v7().to_string()])) as ArrayRef
            }
            ("lifecycle_version", _) => Arc::new(Int64Array::from(vec![1])),
            ("origin", _) => Arc::new(StringArray::from(vec!["public"])),
            ("status", _) => Arc::new(StringArray::from(vec!["completed"])),
            ("verdict", _) => Arc::new(StringArray::from(vec!["passed"])),
            ("verifier_version", _) => Arc::new(StringArray::from(vec!["1.0.0"])),
            (
                "admission_at" | "effective_at" | "recorded_at" | "started_at" | "ended_at",
                data_type,
            ) => Arc::new(
                TimestampMicrosecondArray::from(vec![now]).with_data_type(data_type.clone()),
            ),
            ("subject_card_uid", _) => Arc::new(StringArray::from(vec![subject_card_uid])),
            (_, data_type) => arrow::array::new_null_array(data_type, 1),
        })
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns)
        .expect("valid verification result batch");
    let mut bytes = Vec::new();
    let mut writer =
        StreamWriter::try_new(&mut bytes, schema.as_ref()).expect("IPC writer initializes");
    writer.write(&batch).expect("IPC batch writes");
    writer.finish().expect("IPC stream finishes");
    bytes
}

/// Sends one native Arrow insert to `table` under `jwt`.
///
/// # Errors
///
/// Returns the gRPC status the server answers with when it refuses the write.
///
/// # Panics
///
/// Panics when the bearer metadata cannot be encoded.
async fn insert_as(
    addr: SocketAddr,
    jwt: &str,
    table: &str,
    arrow_ipc: Vec<u8>,
) -> Result<(), Status> {
    let mut request = Request::new(InsertBatchRequest {
        table: table.to_owned(),
        arrow_ipc: arrow_ipc.into(),
        wyrd_batch_id: uuid::Uuid::now_v7().as_bytes().to_vec().into(),
        table_version: 1,
        producer_trace_contexts: Vec::new(),
    });
    request.metadata_mut().insert(
        "x-wyrd-access-token",
        format!("Bearer {jwt}").parse().expect("metadata value"),
    );
    connect_grpc(addr)
        .await
        .insert_batch(request)
        .await
        .map(|_| ())
}

/// One served tenant whose reserved result tables are provisioned.
///
/// Result-table tests share this real path: an in-process server with a
/// seeded tenant, its provisioned SYSTEM principal, the reserved result table
/// provisioned, and a public gRPC listener. Its fields let each test write
/// over gRPC and read the retained audit decisions and replayed WAL.
struct ResultTableHarness {
    /// Composed server whose Scribe, WAL, and retained audit are under test.
    server: WyrdTestServer,
    /// Tenant every write belongs to.
    tenant: DataTenantId,
    /// Persisted SYSTEM principal identity, an attribution identity only.
    system: Uuid,
    /// Loopback address of the public gRPC listener.
    bind: SocketAddr,
    /// Cancels the gRPC listener on shutdown.
    shutdown: CancellationToken,
    /// Migrator pool used only for assertions over the Bifrost catalog.
    assertion_pool: PgPool,
}

impl ResultTableHarness {
    /// Starts the server, seeds a new tenant named `slug` with its built-in
    /// roles and SYSTEM principal, provisions the result table, and serves
    /// gRPC.
    ///
    /// # Panics
    ///
    /// Panics when any fixture, provisioning, or listener step fails.
    async fn start(slug: &str) -> Self {
        let server = WyrdTestServer::start_in_process()
            .await
            .expect("test server starts");
        let state = server.state();
        let tenant = DataTenantId::new_v7();
        seed_tenant(&server, tenant, slug).await;
        let mut conn = wyrd_sql::TenantConn::acquire(state.postgres.app_pool(), tenant)
            .await
            .expect("tenant connection opens");
        seed_builtin_roles_for_tenant(&mut conn, tenant)
            .await
            .expect("built-in roles seed");
        let system = wyrd_sql::queries::auth::provision_system_principal(
            &mut conn,
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("system principal provisions");
        conn.commit().await.expect("provisioning commits");
        server
            .ensure_builtin_table_for_test(tenant, "verification", "executions")
            .await
            .expect("result table provisions");
        let assertion_pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("fixture exposes a migrator assertion pool");

        let (_, health_service) = health_reporter();
        let router = build_app_grpc(
            state,
            health_service,
            GrpcRouterConfig {
                reflection_enabled: false,
                tls_identity: None,
                tenant_spans: None,
            },
        )
        .expect("gRPC router builds with token verifier");
        let bind = bind_free_loopback().await;
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        tokio::spawn(async move { serve_grpc(router, bind, token).await });
        Self {
            server,
            tenant,
            system,
            bind,
            shutdown,
            assertion_pool,
        }
    }

    /// Retained `bifrost.record.write` decisions of the fresh tenant, in
    /// decision order.
    ///
    /// Each row is `(principal kind, resource, outcome)`. The tenant is created
    /// by [`Self::start`], so every retained write decision belongs to the test.
    ///
    /// # Panics
    ///
    /// Panics when retained audit cannot be read or a decision names a
    /// permission other than `bifrost:record:write`.
    async fn write_decisions(&self) -> Vec<(String, String, String)> {
        self.server
            .await_audit_retained()
            .await
            .expect("audit is retained");
        self.server
            .retained_audit_records(
                self.tenant,
                "sub_principal_kind, resource, permission, outcome",
                "operation = 'bifrost.record.write'",
            )
            .await
            .expect("retained write decisions")
            .into_iter()
            .map(|record| {
                let mut fields = record.into_iter().map(Option::unwrap_or_default);
                let mut next = || fields.next().unwrap_or_default();
                let (kind, resource, permission, outcome) = (next(), next(), next(), next());
                assert_eq!(permission, "bifrost:record:write");
                (kind, resource, outcome)
            })
            .collect()
    }

    /// Asserts the retained write decisions equal `expected` and the
    /// acknowledged WAL holds no verification result record.
    ///
    /// # Panics
    ///
    /// Panics when the retained decisions differ from `expected` or the
    /// acknowledged WAL replays any `executions` or `execution_history` record.
    async fn assert_only_denials_and_no_durable_result(
        &self,
        expected: Vec<(String, String, String)>,
    ) {
        assert_eq!(self.write_decisions().await, expected);
        let replayed = replay_wal_directory(
            self.server
                .scribe_wal_root_for_test()
                .expect("Scribe-composed server owns a WAL root"),
        )
        .expect("acknowledged WAL replays");
        let durable_results = replayed
            .values()
            .filter(|stream| {
                ["executions", "execution_history"].contains(&stream.seal_key.table.name.as_str())
            })
            .map(|stream| stream.data_records.len())
            .sum::<usize>();
        assert_eq!(durable_results, 0, "no refused result write became durable");
    }

    /// Drains Scribe, stops the listener, and shuts the server down.
    ///
    /// # Panics
    ///
    /// Panics when the fixture no longer retains Scribe or shutdown fails.
    async fn shutdown(self) {
        self.server
            .state()
            .bifrost_ingest()
            .expect("fixture retains Scribe")
            .scribe()
            .shutdown(Instant::now() + Duration::from_secs(1))
            .await;
        self.shutdown.cancel();
        self.server.shutdown().await.expect("server shuts down");
    }
}

/// Exchanges a new record-writing Service of `tenant` for its token: the
/// built-in `workload` role grants `bifrost_record:write` tenant-wide.
///
/// # Panics
///
/// Panics when the Service cannot be created or its key exchanged.
async fn mint_record_writer_jwt(server: &WyrdTestServer, tenant: DataTenantId) -> String {
    let Bootstrap::Machine { api_key, .. } = server
        .bootstrap_service_in_tenant(tenant, "record-writer", &["workload"])
        .await
        .expect("service bootstraps")
    else {
        panic!("service bootstrap returned a non-machine principal");
    };
    server
        .exchange_api_key(&api_key)
        .await
        .expect("the record writer's key exchanges")
}

/// No public writer reaches a verification result table over gRPC.
///
/// Results are written only by the server's internal capture writer, which
/// never passes Gate. A wildcard administrator and a record-writing
/// card-free service are each refused every one of the three result tables
/// with Gate's reserved-table refusal, each refusal stages exactly one denied
/// decision carrying the true principal kind, and nothing reaches the WAL.
///
/// # Panics
///
/// Panics when any write is admitted or answered with another code or
/// message, when the retained decisions differ from one denial per write in
/// order, or when a result row becomes durable.
#[tokio::test]
async fn public_result_writes_are_refused_over_grpc() {
    let harness = ResultTableHarness::start("public-result-writes").await;
    let service_jwt = mint_record_writer_jwt(&harness.server, harness.tenant).await;
    let writers = [
        (
            "user",
            mint_user_jwt(&harness.server, harness.tenant, &["admin"]).await,
        ),
        ("service", service_jwt),
    ];
    let mut expected = Vec::new();
    for table in [
        "bifrost.verification.executions",
        "bifrost.verification.execution_history",
    ] {
        for (kind, jwt) in &writers {
            let refused = insert_as(
                harness.bind,
                jwt,
                table,
                verification_result_ipc(&Uuid::now_v7().to_string()),
            )
            .await
            .expect_err("a public result write is refused");
            assert_eq!(
                refused.code(),
                Code::PermissionDenied,
                "{kind} on {table}: {refused:?}"
            );
            assert!(
                refused.message().contains("reserved built-in table"),
                "{kind} on {table} answers the reserved-table refusal: {refused:?}"
            );
            expected.push(((*kind).to_owned(), table.to_owned(), "denied".to_owned()));
        }
    }
    harness
        .assert_only_denials_and_no_durable_result(expected)
        .await;

    harness.shutdown().await;
}

/// The tokenless SYSTEM read authority reads only the tables it names.
///
/// Resolving needs the tenant's SYSTEM principal; without one it is refused.
/// Naming a table the tenant never registered yields no grant. The
/// observation table is a built-in the tenant was provisioned with, so before
/// any observation the authority already holds exactly
/// `bifrost_query:read` on that table's UID under the SYSTEM principal kind
/// with an empty Card scope; Oracle admits its read of the observation table
/// with an audited read decision and refuses, with an audited denial, a read
/// of another table.
///
/// # Panics
///
/// Panics when resolution succeeds without a principal, the authority carries
/// other authority, or either query or its retained audit decision differs from
/// the expected one.
#[tokio::test]
async fn system_read_authority_reads_only_the_named_table() {
    let harness = ResultTableHarness::start("system-read-authority").await;
    let state = harness.server.state();
    let observations = [TableRef::new(BifrostNamespace::Drift, "observations")];
    let unregistered_table = [TableRef::new(BifrostNamespace::Datasets, "unregistered")];
    let system = Some(PrincipalId::new(harness.system));
    let resolve = |principal: Option<PrincipalId>| {
        SystemReadAuthority::resolve(
            &state.bifrost,
            &state.postgres,
            harness.tenant,
            principal,
            &observations,
        )
    };
    assert!(
        matches!(
            resolve(None).await,
            Err(SystemReadAuthorityError::SystemPrincipalMissing)
        ),
        "no SYSTEM principal means no read authority"
    );
    let unregistered = SystemReadAuthority::resolve(
        &state.bifrost,
        &state.postgres,
        harness.tenant,
        system,
        &unregistered_table,
    )
    .await
    .expect("authority resolves");
    assert!(
        unregistered
            .context()
            .principal
            .effective_permissions
            .is_empty(),
        "an unregistered table means nothing to read"
    );

    // The tenant was provisioned with every built-in, so the observation table
    // already exists without any write.
    let authority = resolve(system).await.expect("authority resolves");
    let table_uid: Vec<u8> = sqlx::query_scalar(
        "SELECT table_uid FROM vala.bifrost_tables \
         WHERE data_tenant_id = $1 AND fqn = 'bifrost.drift.observations'",
    )
    .bind(harness.tenant.as_uuid())
    .fetch_one(&harness.assertion_pool)
    .await
    .expect("observation table UID reads");
    let principal = &authority.context().principal;
    assert_eq!(principal.id.as_uuid(), harness.system);
    assert!(matches!(&principal.kind, PrincipalKind::System));
    assert_eq!(
        principal.card_access,
        wyrd_spec::auth::CardAccess::Scoped { cards: Vec::new() }
    );
    assert_eq!(
        principal.effective_permissions,
        PermissionSet::from_iter([wyrd_runtime::Permission {
            scope: PermissionScope::Bifrost(BifrostPermissionScope::Table(BifrostTableScope {
                catalog: "bifrost".to_owned(),
                schema: "drift".to_owned(),
                table_uid: Uuid::from_slice(&table_uid).expect("16-byte table UID"),
            })),
            ..wyrd_runtime::Permission::bifrost_query_read()
        }])
        .into(),
    );

    let query = |sql: &str| {
        let caller = wyrd_server_bifrost::AuthorizedQueryRunner::new(
            Arc::clone(&state.bifrost),
            authority.context().clone(),
            CancellationToken::new(),
        );
        let request = wyrd_spec::vala::api::BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
            profile: false,
            row_limit: None,
        };
        async move { caller.run(request).await }
    };
    query("SELECT COUNT(*) AS n FROM bifrost.drift.observations")
        .await
        .expect("the authority reads its observation table");
    let denied = query("SELECT COUNT(*) AS n FROM bifrost.verification.executions")
        .await
        .expect_err("the authority is refused another table");
    assert_eq!(
        denied.code(),
        wyrd_spec::error::WyrdError::from(wyrd_spec::vala::error::BifrostError::QueryForbidden)
            .code(),
        "{denied:?}"
    );

    let predicate = format!(
        "sub_principal_id = '{}' \
         AND operation IN ('bifrost.query.read_decision', 'vala.query.sync')",
        harness.system
    );
    harness
        .server
        .await_retained_audit_count(harness.tenant, &predicate, 2)
        .await
        .expect("both read decisions are retained");
    let mut decisions: Vec<(String, String)> = harness
        .server
        .retained_audit_records(harness.tenant, "operation, outcome", &predicate)
        .await
        .expect("retained read decisions")
        .into_iter()
        .map(|record| {
            let mut fields = record.into_iter().map(Option::unwrap_or_default);
            (
                fields.next().unwrap_or_default(),
                fields.next().unwrap_or_default(),
            )
        })
        .collect();
    decisions.sort();
    assert_eq!(
        decisions,
        vec![
            (
                "bifrost.query.read_decision".to_owned(),
                "allowed".to_owned()
            ),
            ("vala.query.sync".to_owned(), "denied".to_owned()),
        ]
    );

    harness.shutdown().await;
}

/// A result write whose token names a forged tenant is refused before any
/// decision or durable write.
///
/// Gate derives the tenant only from the signed token claim; there is no wire
/// tenant to forge. Rewriting an administrator token's `principal.tenant_id`
/// to another tenant or to the system owner, or stripping its signature,
/// breaks verification, so each attempt answers `Unauthenticated`, stages no
/// write decision in the real tenant, and nothing reaches the WAL.
///
/// # Panics
///
/// Panics when the token cannot be decoded or re-encoded, when a forged write
/// is admitted or answered with another code, or when any decision or result
/// row is recorded.
#[tokio::test]
async fn forged_tenant_result_writes_are_refused() {
    use base64::Engine as _;
    let harness = ResultTableHarness::start("result-forged-tenant").await;
    let foreign = DataTenantId::new_v7();
    seed_tenant(&harness.server, foreign, "result-forged-foreign").await;
    let admin_jwt = mint_user_jwt(&harness.server, harness.tenant, &["admin"]).await;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let parts: Vec<&str> = admin_jwt.split('.').collect();
    let [header, payload, signature] = parts.as_slice() else {
        panic!("the administrator token is a compact JWS");
    };
    let forge = |tenant: DataTenantId| {
        let mut claims: serde_json::Value = serde_json::from_slice(
            &engine
                .decode(payload)
                .expect("the token payload is base64url"),
        )
        .expect("the token payload is JSON");
        claims["principal"]["tenant_id"] = serde_json::json!(tenant.to_string());
        let forged = engine.encode(serde_json::to_vec(&claims).expect("claims encode"));
        format!("{header}.{forged}.{signature}")
    };
    let attempts = [
        ("foreign tenant", forge(foreign)),
        ("system owner", forge(DataTenantId::SYSTEM_OWNER)),
        ("unsigned", format!("{header}.{payload}.")),
    ];
    for (label, jwt) in attempts {
        let refused = insert_as(
            harness.bind,
            &jwt,
            "bifrost.verification.executions",
            verification_result_ipc(&Uuid::now_v7().to_string()),
        )
        .await
        .expect_err("a forged tenant is refused");
        assert_eq!(
            refused.code(),
            Code::Unauthenticated,
            "{label}: {refused:?}"
        );
    }
    harness
        .assert_only_denials_and_no_durable_result(vec![])
        .await;

    harness.shutdown().await;
}
