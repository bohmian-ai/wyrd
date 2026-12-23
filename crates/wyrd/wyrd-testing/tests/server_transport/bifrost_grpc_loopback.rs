//! Loopback tonic-server tests for `wyrd_client::bifrost::BifrostGrpcTransport`
//! retry, timeout, ambiguity retention, and renewable-credential refresh.
//!
//! Relocated out of `wyrd-client` so `wyrd-client` does not pull in server-side
//! `wyrd-tonic/server` (and `axum`) for library tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use arrow::array::Int64Array;
use arrow::record_batch::RecordBatch;
use arrow_schema::{DataType, Field, Schema};
use secrecy::SecretString;
use tokio::sync::Mutex;
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::bifrost::{
    Bifrost, BifrostClientError, BifrostGrpcTransport, BifrostTransportConfig, IngestTransport,
    WriterTable,
};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::credential::{
    AccessTokenSource, MintedAccessToken, ResolvedCredential,
};
use wyrd_client::transport::{GrpcConfig, HttpConfig, HttpTransport};
use wyrd_queue::{
    ClientByteBudget, ClientByteGuard, OwnedIpcBytes, ProducerTrace, QueueConfig, SealedBatch,
    SinkError, WyrdQueueError,
};
use wyrd_spec::auth::SecretBearer;
use wyrd_spec::error::WyrdError;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::trace::TraceContext;
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::ids::TableVersion;
use wyrd_tonic::error::wyrd_error_to_status;
use wyrd_tonic::tonic::metadata::MetadataValue;
use wyrd_tonic::tonic::transport::Server;
use wyrd_tonic::tonic::transport::server::TcpIncoming;
use wyrd_tonic::tonic::{Request, Response, Status};
use wyrd_tonic::wyrd::v1::bifrost_ingest_service_server::{
    BifrostIngestService, BifrostIngestServiceServer,
};
use wyrd_tonic::wyrd::v1::{InsertBatchRequest, InsertBatchResponse, ProducerTraceContext};

/// Renders `error` through the server's own gRPC problem producer.
fn refusal(error: BifrostError) -> Status {
    wyrd_error_to_status(WyrdError::from(error), None)
}

/// Serves `service` on an ephemeral loopback port and returns its address
/// with the server task.
async fn serve_ingest<S: BifrostIngestService>(
    service: S,
) -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<Result<(), wyrd_tonic::tonic::transport::Error>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test port binds");
    let address = listener.local_addr().expect("test address resolves");
    let server = tokio::spawn(
        Server::builder()
            .add_service(BifrostIngestServiceServer::new(service))
            .serve_with_incoming(TcpIncoming::from(listener)),
    );
    (address, server)
}

/// Scripted real gRPC service that returns busy, ACK, then permanent capacity.
#[derive(Clone, Default)]
struct ScriptedIngest {
    batch_ids: Arc<Mutex<Vec<Vec<u8>>>>,
    request_ids: Arc<Mutex<Vec<String>>>,
    producers: Arc<Mutex<Vec<Vec<ProducerTraceContext>>>>,
    attempts: Arc<AtomicUsize>,
    always_busy: Arc<AtomicBool>,
}

#[wyrd_tonic::tonic::async_trait]
impl BifrostIngestService for ScriptedIngest {
    async fn insert_batch(
        &self,
        request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        let request_id = request
            .metadata()
            .get("wyrd-request-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.request_ids.lock().await.push(request_id);
        let request = request.into_inner();
        self.producers
            .lock()
            .await
            .push(request.producer_trace_contexts.clone());
        self.batch_ids
            .lock()
            .await
            .push(request.wyrd_batch_id.to_vec());
        let attempt = self.attempts.fetch_add(1, Ordering::AcqRel);
        match if self.always_busy.load(Ordering::Acquire) {
            0
        } else {
            attempt
        } {
            0 => {
                let mut status = refusal(BifrostError::IngestBusy {
                    table: "events".to_owned(),
                });
                status
                    .metadata_mut()
                    .insert("retry-after-ms", MetadataValue::from_static("1000"));
                Err(status)
            }
            1 => Ok(Response::new(InsertBatchResponse {
                wyrd_batch_id: request.wyrd_batch_id,
            })),
            _ => Err(refusal(BifrostError::WalDiskFull)),
        }
    }
}

/// Seals one queue-owned batch so the test drives the real transport door.
fn sealed_batch(budget: &ClientByteBudget, bytes: Vec<u8>) -> SealedBatch<ClientByteGuard> {
    let guard = budget
        .reserve(bytes.len())
        .expect("test frame fits the budget");
    SealedBatch {
        table: "events".to_owned(),
        table_version: TableVersion::INITIAL,
        batch_id: Uuid::now_v7().into_bytes(),
        frame: OwnedIpcBytes::new(bytes, guard),
        rows: 1,
        request_id: None,
        producer_traces: Vec::new(),
    }
}

/// Stable busy retries while every other capacity status terminalizes, and
/// a sink that stays busy settles terminally after exactly the configured
/// attempts under one UUID, request ID, and set of producer contexts.
#[tokio::test]
async fn ingest_busy_retries_same_batch_and_permanent_capacity_is_terminal() {
    let service = ScriptedIngest::default();
    let (address, server) = serve_ingest(service.clone()).await;

    let config = ClientConfig {
        grpc: GrpcConfig {
            endpoint: format!("http://{address}"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from("test-token")),
    )
    .expect("test auth builds");
    let http = HttpTransport::new(&config.http, auth.clone()).expect("test HTTP layer builds");
    let client = WyrdClient::from_parts(auth, http, config.grpc);
    let transport = BifrostGrpcTransport::connect_with_config(
        &client,
        BifrostTransportConfig::with_max_frame_retries(3),
    )
    .await
    .expect("real test gRPC transport connects");
    let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
    let request_id = RequestId::now_v7();
    let producer = TraceContext {
        trace_id: "0af7651916cd43dd8448eb211c80319c".to_owned(),
        span_id: "b7ad6b7169203331".to_owned(),
        trace_flags: 1,
        trace_state: "wyrd=producer".to_owned(),
    };
    let retried = SealedBatch {
        request_id: Some(request_id.clone()),
        producer_traces: vec![Arc::new(
            ProducerTrace::charged(&budget, producer).expect("context bytes fit"),
        )],
        ..sealed_batch(&budget, vec![1, 2, 3])
    };
    let batch_id = retried.batch_id;
    transport
        .insert_batch(&retried)
        .await
        .expect("stable busy retries to concrete ACK");
    let observed = service.batch_ids.lock().await.clone();
    assert_eq!(observed, vec![batch_id.to_vec(), batch_id.to_vec()]);
    assert_eq!(
        *service.request_ids.lock().await,
        vec![request_id.to_string(), request_id.to_string()],
        "every retry carries the batch's originating request"
    );
    let sent = ProducerTraceContext {
        trace_id: hex::decode("0af7651916cd43dd8448eb211c80319c").expect("hex"),
        span_id: hex::decode("b7ad6b7169203331").expect("hex"),
        trace_flags: 1,
        trace_state: "wyrd=producer".to_owned(),
    };
    assert_eq!(
        *service.producers.lock().await,
        vec![vec![sent.clone()], vec![sent]],
        "every retry carries the batch's sealed producer contexts"
    );

    let terminal = transport
        .insert_batch(&sealed_batch(&budget, vec![4]))
        .await
        .expect_err("permanent capacity terminalizes without retry");
    assert_ne!(terminal.error().code(), "WYRD_VALA_429_INGEST_BUSY");
    assert!(
        matches!(terminal, SinkError::Terminal(_)),
        "permanent capacity must not ask the queue to retry: {terminal:?}"
    );
    assert_eq!(service.attempts.load(Ordering::Acquire), 3);

    service.always_busy.store(true, Ordering::Release);
    let exhausting = BifrostGrpcTransport::connect_with_config(
        &client,
        BifrostTransportConfig::with_max_frame_retries(1),
    )
    .await
    .expect("real test gRPC transport connects");
    let exhausted = SealedBatch {
        request_id: Some(request_id.clone()),
        ..sealed_batch(&budget, vec![5])
    };
    let error = exhausting
        .insert_batch(&exhausted)
        .await
        .expect_err("a sink that stays busy exhausts the retry budget");
    assert!(
        matches!(&error, SinkError::Retryable(error) if error.code() == "WYRD_VALA_429_INGEST_BUSY"),
        "exhaustion asks the queue to retain the batch with the last refusal: {error:?}"
    );
    assert_eq!(
        service.attempts.load(Ordering::Acquire),
        5,
        "one retry only"
    );
    assert_eq!(
        service.batch_ids.lock().await[3..],
        [exhausted.batch_id.to_vec(), exhausted.batch_id.to_vec()]
    );
    assert_eq!(
        service.request_ids.lock().await[3..],
        [request_id.to_string(), request_id.to_string()]
    );
    drop((retried, exhausted));
    assert_eq!(
        budget.used_bytes(),
        0,
        "settled batches release their bytes"
    );
    server.abort();
}

/// Real gRPC service that counts each attempt and never answers it, so the
/// client's per-call deadline ends every call.
#[derive(Clone, Default)]
struct HeldIngest {
    attempts: Arc<AtomicUsize>,
}

#[wyrd_tonic::tonic::async_trait]
impl BifrostIngestService for HeldIngest {
    async fn insert_batch(
        &self,
        _request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        std::future::pending().await
    }
}

/// Sends one one-row batch through a real facade authenticated by `credential`
/// against `service`, whose producer asks for a 1 ms send deadline, then shuts
/// the facade down.
async fn retain_held_batch<S: BifrostIngestService>(
    service: S,
    attempts: &AtomicUsize,
    credential: ResolvedCredential,
    http_timeout_ms: u64,
) -> (usize, Vec<u64>, Arc<AuthMiddleware>) {
    let (address, server) = serve_ingest(service).await;

    let config = ClientConfig {
        grpc: GrpcConfig {
            endpoint: format!("http://{address}"),
            connect_retries: 0,
            timeout_ms: 50,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            timeout_ms: http_timeout_ms,
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(&config, credential).expect("test auth builds");
    let http = HttpTransport::new(&config.http, auth.clone()).expect("test HTTP layer builds");
    let client = WyrdClient::from_parts(Arc::clone(&auth), http, config.grpc);
    let bifrost = Bifrost::assemble_for_test(
        &client,
        None,
        QueueConfig {
            linger_ms: 60_000,
            flush_timeout_ms: 1,
            ..QueueConfig::default()
        },
    )
    .await
    .expect("real test gRPC transport connects");
    let losses = Arc::new(Mutex::new(Vec::new()));
    bifrost.observe_losses({
        let losses = Arc::clone(&losses);
        move |rows| {
            losses
                .try_lock()
                .expect("loss observer is uncontended")
                .push(rows);
        }
    });

    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1]))])
        .expect("test batch builds");
    bifrost
        .enqueue_batch(
            &WriterTable::new_for_test("events", schema, TableVersion::INITIAL),
            batch,
            None,
        )
        .expect("batch admitted");
    match bifrost.flush().await {
        Ok(())
        | Err(BifrostClientError::Queue(
            WyrdQueueError::Sink(WyrdError::ServiceUnavailable { .. })
            | WyrdQueueError::FlushTimeout,
        )) => {}
        Err(error) => panic!("unexpected flush failure: {error}"),
    }
    let flushed = attempts.load(Ordering::Acquire);
    let metrics = bifrost.metrics();
    assert!(metrics.owned_bytes > 0, "ambiguity retains the batch bytes");
    assert!(metrics.live_batches >= 1, "ambiguity retains the batch");
    assert_eq!(
        metrics.retry_entries, 1,
        "the oldest ambiguity holds the retry slot"
    );

    bifrost
        .shutdown()
        .await
        .expect_err("an unacknowledged batch is not drained");
    server.abort();
    let losses = losses.lock().await.clone();
    (flushed, losses, auth)
}

#[tokio::test]
async fn held_calls_exhaust_one_transport_budget_then_retain() {
    let service = HeldIngest::default();
    let attempts = Arc::clone(&service.attempts);
    let (flushed, losses, _auth) = retain_held_batch(
        service,
        &attempts,
        ResolvedCredential::BearerToken(SecretString::from("test-token")),
        HttpConfig::default().timeout_ms,
    )
    .await;
    let configured = BifrostTransportConfig::default().max_frame_retries as usize + 1;
    assert!(
        (configured..2 * configured).contains(&flushed),
        "one attempt set: {flushed}"
    );
    assert!(losses.is_empty(), "ambiguity is not a loss: {losses:?}");
}

/// Real gRPC service refusing the first minted credential as unauthenticated
/// and holding every later attempt open until the client's per-call deadline.
#[derive(Clone, Default)]
struct RefreshHeldIngest {
    attempts: Arc<AtomicUsize>,
}

#[wyrd_tonic::tonic::async_trait]
impl BifrostIngestService for RefreshHeldIngest {
    async fn insert_batch(
        &self,
        request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        if request
            .metadata()
            .get("x-wyrd-access-token")
            .is_some_and(|token| token == "Bearer token-1")
        {
            return Err(Status::unauthenticated("stale credential"));
        }
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_refresh_spends_one_transport_budget_then_retains() {
    let service = RefreshHeldIngest::default();
    let attempts = Arc::clone(&service.attempts);
    let source = Arc::new(SequencedSource {
        minted: AtomicUsize::new(0),
        refresh_delay: Duration::from_millis(200),
    });
    let (flushed, losses, _auth) = retain_held_batch(
        service,
        &attempts,
        ResolvedCredential::Renewable(source.clone()),
        HttpConfig::default().timeout_ms,
    )
    .await;
    let attempt_set = BifrostTransportConfig::default().max_frame_retries as usize + 2;
    assert_eq!(
        source.minted.load(Ordering::Acquire),
        2,
        "one forced refresh"
    );
    assert!(
        (2..=attempt_set).contains(&flushed),
        "the refusal is resent within one attempt set: {flushed}"
    );
    assert!(losses.is_empty(), "ambiguity is not a loss: {losses:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_mint_spends_one_transport_budget_then_retains() {
    let service = HeldIngest::default();
    let attempts = Arc::clone(&service.attempts);
    let (release, held) = std::sync::mpsc::sync_channel::<()>(0);
    let source = Arc::new(HeldSource {
        minted: AtomicUsize::new(0),
        held: std::sync::Mutex::new(held),
    });
    let (flushed, losses, auth) = tokio::time::timeout(
        Duration::from_secs(30),
        retain_held_batch(
            service,
            &attempts,
            ResolvedCredential::Renewable(source.clone()),
            50,
        ),
    )
    .await
    .expect("a blocked mint cannot hold the flush and shutdown");
    assert_eq!(
        source.minted.load(Ordering::Acquire),
        1,
        "shutdown reuses the one running mint"
    );
    assert_eq!(flushed, 0, "no RPC attempt starts");
    assert!(losses.is_empty(), "ambiguity is not a loss: {losses:?}");

    drop(release);
    auth.bearer()
        .await
        .expect("the released mint serves the next caller");
    assert_eq!(source.minted.load(Ordering::Acquire), 1);
    auth.force_refresh()
        .await
        .expect("a later renewable refresh completes");
    assert_eq!(source.minted.load(Ordering::Acquire), 2);
}

struct HeldSource {
    minted: AtomicUsize,
    held: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl AccessTokenSource for HeldSource {
    fn identity(&self) -> &'static str {
        "held-test-source"
    }

    fn mint(&self) -> Result<MintedAccessToken, wyrd_client::error::WyrdClientError> {
        self.minted.fetch_add(1, Ordering::AcqRel);
        let _released = self.held.lock().expect("release receiver locks").recv();
        Ok(MintedAccessToken {
            access_token: SecretBearer::new("held-token".to_owned()),
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(900),
            tenant: None,
        })
    }
}

struct SequencedSource {
    minted: AtomicUsize,
    refresh_delay: Duration,
}

impl AccessTokenSource for SequencedSource {
    fn identity(&self) -> &'static str {
        "sequenced-test-source"
    }

    fn mint(&self) -> Result<MintedAccessToken, wyrd_client::error::WyrdClientError> {
        let ordinal = self.minted.fetch_add(1, Ordering::AcqRel) + 1;
        if ordinal > 1 {
            std::thread::sleep(self.refresh_delay);
        }
        Ok(MintedAccessToken {
            access_token: SecretBearer::new(format!("token-{ordinal}")),
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(900),
            tenant: None,
        })
    }
}

#[derive(Clone, Default)]
struct RefreshGatedIngest {
    tokens: Arc<Mutex<Vec<String>>>,
}

#[wyrd_tonic::tonic::async_trait]
impl BifrostIngestService for RefreshGatedIngest {
    async fn insert_batch(
        &self,
        request: Request<InsertBatchRequest>,
    ) -> Result<Response<InsertBatchResponse>, Status> {
        let token = request
            .metadata()
            .get("x-wyrd-access-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.tokens.lock().await.push(token.clone());
        if token == "Bearer token-2" {
            Ok(Response::new(InsertBatchResponse {
                wyrd_batch_id: request.into_inner().wyrd_batch_id,
            }))
        } else {
            Err(Status::unauthenticated("stale credential"))
        }
    }
}

#[tokio::test]
async fn unauthenticated_refusal_forces_one_shared_refresh_and_resends() {
    let service = RefreshGatedIngest::default();
    let (address, server) = serve_ingest(service.clone()).await;

    let exchange = wiremock::MockServer::start().await;
    for token in ["token-1", "token-2"] {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": token,
                    "token_type": "Bearer",
                    "expires_in": 900,
                })),
            )
            .up_to_n_times(1)
            .mount(&exchange)
            .await;
    }
    let config = ClientConfig {
        grpc: GrpcConfig {
            endpoint: format!("http://{address}"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        ..ClientConfig::default()
    };
    let source = Arc::new(SequencedSource {
        minted: AtomicUsize::new(0),
        refresh_delay: Duration::ZERO,
    });
    let auth = AuthMiddleware::new(&config, ResolvedCredential::Renewable(source.clone()))
        .expect("test auth builds");
    let http = HttpTransport::new(&config.http, auth.clone()).expect("test HTTP layer builds");
    let client = WyrdClient::from_parts(auth, http, config.grpc);
    let transport = BifrostGrpcTransport::connect(&client)
        .await
        .expect("real test gRPC transport connects");
    let budget = ClientByteBudget::new(QueueConfig::DEFAULT_CLIENT_BYTE_LIMIT);
    transport
        .insert_batch(&sealed_batch(&budget, vec![1]))
        .await
        .expect("refreshed credential acknowledges");
    assert_eq!(source.minted.load(Ordering::Acquire), 2);
    assert_eq!(
        *service.tokens.lock().await,
        vec!["Bearer token-1".to_owned(), "Bearer token-2".to_owned()]
    );
    server.abort();
}
