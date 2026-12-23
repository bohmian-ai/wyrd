//! Native TLS: one public HTTPS listener carries HTTP and native gRPC.
//!
//! A deployment that sets `WYRD_SERVER_TLS_DIR` serves every public request
//! on `WYRD_SERVER_BIND`: browsers and SDK HTTP over `http/1.1` or `h2`, and
//! native gRPC over `h2`, from the certificate it loaded at startup. These
//! journeys drive that listener with real clients trusting only a test CA.

use std::net::SocketAddr;
use std::sync::Arc;

use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use base64::Engine as _;
use bifrost_oracle::catalog::{CreateTableRequest, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use wyrd_testing::bifrost::peer_ca::BifrostPeerCa;
use wyrd_testing::{WyrdTestServer, reserve_loopback_addr};
use wyrd_tonic::tonic::Request;
use wyrd_tonic::wyrd::v1 as proto;
use wyrd_tonic::wyrd::v1::bifrost_ingest_service_client::BifrostIngestServiceClient;
use wyrd_tonic::wyrd::v1::bifrost_query_service_client::BifrostQueryServiceClient;

use super::query::{ServerJourneyError, drain_grpc, request};

/// The DNS name every public test leaf carries.
const PUBLIC_NAME: &str = "localhost";

/// A reqwest client that trusts only `ca_pem` and reaches `PUBLIC_NAME` at
/// `addr`, recording the presented certificate.
///
/// # Errors
/// Returns the first certificate or client construction failure.
fn https_client(
    ca_pem: &str,
    addr: SocketAddr,
    http1_only: bool,
) -> Result<reqwest::Client, ServerJourneyError> {
    let builder = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(ca_pem.as_bytes())?])
        .resolve(PUBLIC_NAME, addr)
        .tls_info(true);
    let builder = if http1_only {
        builder.http1_only()
    } else {
        builder
    };
    Ok(builder.build()?)
}

/// The DER of the first certificate in `pem`.
///
/// # Errors
/// Returns an error when `pem` holds no base64 certificate block.
fn leaf_der(pem: &str) -> Result<Vec<u8>, ServerJourneyError> {
    let body: String = pem
        .lines()
        .skip_while(|line| !line.starts_with("-----BEGIN CERTIFICATE"))
        .skip(1)
        .take_while(|line| !line.starts_with("-----END"))
        .collect();
    Ok(base64::engine::general_purpose::STANDARD.decode(body)?)
}

/// `GET /healthz` over `client`, returning the negotiated version and the
/// certificate the listener presented.
///
/// # Errors
/// Returns the transport error, or an error when the probe is refused or the
/// response carries no TLS information.
async fn probe(
    client: &reqwest::Client,
    port: u16,
) -> Result<(reqwest::Version, Vec<u8>), ServerJourneyError> {
    let response = client
        .get(format!("https://{PUBLIC_NAME}:{port}/healthz"))
        .send()
        .await?
        .error_for_status()?;
    let certificate = response
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .and_then(reqwest::tls::TlsInfo::peer_certificate)
        .ok_or("the response carries no presented certificate")?
        .to_vec();
    Ok((response.version(), certificate))
}

/// One `value` row as an Arrow IPC stream.
///
/// # Errors
/// Returns the Arrow encoding failure.
fn value_ipc(value: i64) -> Result<Vec<u8>, ServerJourneyError> {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![value]))],
    )?;
    let mut bytes = Vec::new();
    let mut writer = StreamWriter::try_new(&mut bytes, &schema)?;
    writer.write(&batch)?;
    writer.finish()?;
    drop(writer);
    Ok(bytes)
}

/// One native TLS listener serves `http/1.1` and `h2` HTTP and native gRPC
/// append and query, refuses plaintext, opens no second public listener, and
/// keeps the peer plane's mutually authenticated identity separate.
///
/// # Panics
/// Panics when any claim of the journey breaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn one_tls_listener_serves_http_and_grpc() {
    prove_one_tls_listener().await.expect("native TLS journey");
}

/// Drives [`one_tls_listener_serves_http_and_grpc`].
///
/// # Errors
/// Returns the first claim that broke.
async fn prove_one_tls_listener() -> Result<(), ServerJourneyError> {
    let scratch = tempfile::tempdir()?;
    let public = BifrostPeerCa::generate(PUBLIC_NAME)?;
    let public_tls =
        wyrd_testing::bifrost::peer_ca::materialize_peer_tls(&public, scratch.path(), "public")?;
    let peer = BifrostPeerCa::generate(wyrd_server_foundation::PEER_SERVER_NAME)?;
    let peer_tls =
        wyrd_testing::bifrost::peer_ca::materialize_peer_tls(&peer, scratch.path(), "peer")?;
    let (http_bind, grpc_bind) = (reserve_loopback_addr()?, reserve_loopback_addr()?);
    let server = WyrdTestServer::builder()
        .with_bind_addrs_for_test(http_bind, grpc_bind)
        .with_server_tls_for_test(&public_tls)
        .with_peer_tls(peer_tls)
        .start_bound()
        .await?;
    let addr = server.bound_addr().ok_or("server is not bound")?;
    let port = addr.port();
    let ca = public.ca_certificate_pem();

    // HTTP over both ALPN protocols, presenting the public leaf.
    let (h1, h1_leaf) = probe(&https_client(ca, addr, true)?, port).await?;
    let (h2, h2_leaf) = probe(&https_client(ca, addr, false)?, port).await?;
    let public_leaf = leaf_der(&std::fs::read_to_string(&public_tls.certificate_path)?)?;
    assert_eq!(
        (h1, h2),
        (reqwest::Version::HTTP_11, reqwest::Version::HTTP_2)
    );
    assert_eq!(h1_leaf, public_leaf);
    assert_eq!(h2_leaf, public_leaf);

    // gRPC rides the same socket; the reserved gRPC port stays closed and
    // the listener refuses plaintext HTTP and plaintext gRPC alike.
    assert_eq!(
        server.grpc_url(),
        Some(format!("https://{addr}")),
        "gRPC is served by the one TLS listener"
    );
    assert!(
        tokio::net::TcpStream::connect(grpc_bind).await.is_err(),
        "native TLS opened a second public listener at {grpc_bind}"
    );
    assert!(
        reqwest::Client::new()
            .get(format!("http://{addr}/healthz"))
            .send()
            .await
            .is_err(),
        "the TLS listener answered plaintext HTTP"
    );
    let plaintext = wyrd_tonic::transport::plaintext_endpoint(format!("http://{addr}"))?;
    let refused = match plaintext.connect().await {
        Ok(channel) => BifrostQueryServiceClient::new(channel)
            .query(Request::new(proto::BifrostQueryRequest::from(request(
                "SELECT 1",
            ))))
            .await
            .is_err(),
        Err(_) => true,
    };
    assert!(refused, "the TLS listener answered plaintext gRPC");

    // Native gRPC append, then query of the appended row, on that listener.
    let tenant = server.data_tenant_id();
    let table = format!("native_tls_{}", uuid::Uuid::now_v7().simple());
    server
        .state()
        .bifrost_catalog()
        .ok_or("server composed no Bifrost catalog")?
        .create_table(CreateTableRequest {
            table: TableRef::new(BifrostNamespace::Bifrost, &table),
            user_fields: vec![Field::new("value", DataType::Int64, false)],
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await?;
    let user = server.bootstrap_user("tls-writer", &["admin"]).await?;
    let bearer = format!("Bearer {}", user.jwt().ok_or("bootstrap minted no JWT")?);
    let channel = wyrd_tonic::transport::authenticated_tls_endpoint(
        format!("https://{addr}"),
        ca.as_bytes(),
        PUBLIC_NAME.to_owned(),
    )?
    .connect()
    .await?;
    let batch_id = uuid::Uuid::now_v7();
    let mut append = Request::new(proto::InsertBatchRequest {
        table: format!("bifrost.bifrost.{table}"),
        arrow_ipc: value_ipc(7)?.into(),
        wyrd_batch_id: batch_id.as_bytes().to_vec().into(),
        table_version: 1,
        producer_trace_contexts: Vec::new(),
    });
    append
        .metadata_mut()
        .insert("x-wyrd-access-token", bearer.parse()?);
    let acknowledged = BifrostIngestServiceClient::new(channel.clone())
        .insert_batch(append)
        .await?
        .into_inner();
    assert_eq!(acknowledged.wyrd_batch_id.as_ref(), batch_id.as_bytes());
    server.flush_bifrost().await?;
    let mut query = Request::new(proto::BifrostQueryRequest::from(request(&format!(
        "SELECT value FROM bifrost.bifrost.{table}"
    ))));
    query
        .metadata_mut()
        .insert("x-wyrd-access-token", bearer.parse()?);
    let (rows, _) = drain_grpc(
        BifrostQueryServiceClient::new(channel)
            .query(query)
            .await?
            .into_inner(),
    )
    .await?;
    assert_eq!(rows, 1, "the appended row is queried back over TLS");

    // The peer plane keeps its own CA and identity: neither listener is
    // trusted under the other's authority.
    let peer_addr: SocketAddr = server
        .peer_url()
        .ok_or("no peer listener")?
        .trim_start_matches("https://")
        .parse()?;
    assert_ne!(peer_addr, addr);
    assert!(
        probe(&https_client(ca, peer_addr, true)?, peer_addr.port())
            .await
            .is_err(),
        "the peer listener presented the public identity"
    );
    assert!(
        probe(&https_client(peer.ca_certificate_pem(), addr, true)?, port)
            .await
            .is_err(),
        "the public listener presented the peer identity"
    );

    server.shutdown().await?;
    Ok(())
}

/// Startup fails on a missing, malformed or mismatched public certificate
/// and key, and a restart serves a replaced leaf; nothing watches the files.
///
/// # Panics
/// Panics when a damaged identity starts or a rotated leaf is not served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn public_tls_material_loads_once_at_startup() {
    Box::pin(prove_public_tls_material())
        .await
        .expect("public TLS material journey");
}

/// Drives [`public_tls_material_loads_once_at_startup`].
///
/// # Errors
/// Returns the first claim that broke.
async fn prove_public_tls_material() -> Result<(), ServerJourneyError> {
    let scratch = tempfile::tempdir()?;
    let public = BifrostPeerCa::generate(PUBLIC_NAME)?;
    let other = public.issue_leaf("other")?;
    for (label, damage) in ["missing-key", "malformed-certificate", "mismatched-key"]
        .into_iter()
        .enumerate()
        .map(|(index, damage)| (format!("damaged-{index}"), damage))
    {
        let tls =
            wyrd_testing::bifrost::peer_ca::materialize_peer_tls(&public, scratch.path(), &label)?;
        match damage {
            "missing-key" => std::fs::remove_file(&tls.private_key_path)?,
            "malformed-certificate" => std::fs::write(&tls.certificate_path, "not a certificate")?,
            _ => std::fs::write(&tls.private_key_path, other.private_key_pem())?,
        }
        let started = WyrdTestServer::builder()
            .with_server_tls_for_test(&tls)
            .start_bound()
            .await;
        if let Ok(server) = started {
            server.shutdown().await?;
            return Err(format!("a server started with a {damage} public identity").into());
        }
    }

    let tls =
        wyrd_testing::bifrost::peer_ca::materialize_peer_tls(&public, scratch.path(), "rotating")?;
    let server = WyrdTestServer::builder()
        .with_server_tls_for_test(&tls)
        .start_bound()
        .await?;
    let addr = server.bound_addr().ok_or("server is not bound")?;
    let (_, served) = probe(
        &https_client(public.ca_certificate_pem(), addr, true)?,
        addr.port(),
    )
    .await?;
    assert_eq!(
        served,
        leaf_der(&std::fs::read_to_string(&tls.certificate_path)?)?
    );

    let renewed = public.issue_leaf("renewed")?;
    std::fs::write(&tls.certificate_path, renewed.certificate_pem())?;
    std::fs::write(&tls.private_key_path, renewed.private_key_pem())?;
    let (_, unchanged) = probe(
        &https_client(public.ca_certificate_pem(), addr, true)?,
        addr.port(),
    )
    .await?;
    assert_eq!(
        unchanged, served,
        "a running server reloaded its certificate"
    );

    let server = server
        .restart_bound(WyrdTestServer::builder().with_server_tls_for_test(&tls))
        .await?;
    let addr = server.bound_addr().ok_or("restarted server is not bound")?;
    let (_, rotated) = probe(
        &https_client(public.ca_certificate_pem(), addr, true)?,
        addr.port(),
    )
    .await?;
    assert_eq!(rotated, leaf_der(renewed.certificate_pem())?);
    server.shutdown().await?;
    Ok(())
}
