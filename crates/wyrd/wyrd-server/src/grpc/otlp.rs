//! Server-owned OTLP gRPC adapters with pre-construction decode ownership.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(debug_assertions)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use bifrost_oracle::contracts::{DecodedOtlp, OtlpDecodeOwner};
use bifrost_oracle::gate::auth::read_or_mint_request_id;
use bifrost_oracle::gate::{AuthContext, IngestError};
use secrecy::SecretString;
use tower::Service;
use wyrd_tonic::error::wyrd_error_to_status;
use wyrd_tonic::otlp::logs_service::ExportLogsServiceResponse;
use wyrd_tonic::otlp::metrics_service::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use wyrd_tonic::otlp::trace_service::ExportTraceServiceResponse;
use wyrd_tonic::prost::Message;
use wyrd_tonic::prost::bytes::{Buf, Bytes};
use wyrd_tonic::tonic::body::Body as TonicBody;
use wyrd_tonic::tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use wyrd_tonic::tonic::codegen::http::{Request as HttpRequest, Response as HttpResponse};
use wyrd_tonic::tonic::codegen::{Body, StdError};
use wyrd_tonic::tonic::metadata::MetadataMap;
use wyrd_tonic::tonic::server::{Grpc, NamedService, UnaryService};
use wyrd_tonic::tonic::{Request, Response, Status};

use crate::AppState;
use crate::http::otlp::{OtlpSignal, decode_refusal, prepare_decoded_logs, prepare_decoded_trace};
use wyrd_auth::exchange_api_key::api_key_invalid;
use wyrd_server_auth::grants::TokenGrants;
use wyrd_server_auth::token::{
    WYRD_ACCESS_TOKEN_HEADER, WYRD_API_KEY_HEADER, WYRD_WORKLOAD_UID_HEADER,
};
use wyrd_server_bifrost::Bifrost;
use wyrd_server_otlp_codec::{
    LogPoolCounts, TracePoolCounts, decode_logs, decode_metrics_protobuf, decode_trace,
    preflight_logs_protobuf, preflight_metrics_protobuf, preflight_trace_protobuf,
};

/// Canonical OTLP trace export route retained from the generated service.
const TRACE_EXPORT_PATH: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";
/// Canonical OTLP trace service name used by tonic routing.
const TRACE_SERVICE_NAME: &str = "opentelemetry.proto.collector.trace.v1.TraceService";
/// Canonical OTLP metrics export route retained from the generated service.
const METRICS_EXPORT_PATH: &str = "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export";
/// Canonical OTLP metrics service name used by tonic routing.
const METRICS_SERVICE_NAME: &str = "opentelemetry.proto.collector.metrics.v1.MetricsService";
/// Canonical OTLP logs export route retained from the generated service.
const LOGS_EXPORT_PATH: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";
/// Canonical OTLP logs service name used by tonic routing.
const LOGS_SERVICE_NAME: &str = "opentelemetry.proto.collector.logs.v1.LogsService";

/// Closed OTLP service set that may consume the configured Scribe decode limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScribeOtlpService {
    /// Trace export service.
    Traces,
    /// Metrics export service.
    Metrics,
    /// Logs export service.
    Logs,
}

/// One boot-frozen decode allowance shared only by the three Scribe OTLP services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScribeOtlpDecodingLimit {
    /// Configured tonic message allowance projected from Gate.
    bytes: usize,
}

impl ScribeOtlpDecodingLimit {
    /// Captures the immutable Gate allowance during service construction.
    fn from_gate(gate: &Bifrost) -> Self {
        Self {
            bytes: gate.gate().otlp_decoding_message_size(),
        }
    }

    /// Returns the shared allowance for one member of the closed OTLP set.
    const fn for_service(self, _service: ScribeOtlpService) -> usize {
        self.bytes
    }
}

/// Bounded debug-build counters used only by transport integration tests.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtlpCodecActivity {
    /// Codec preflight entries.
    pub preflight: usize,
    /// Typed decode construction entries.
    pub decode: usize,
    /// Scribe decode-reservation attempts.
    pub scribe_reservation: usize,
}

#[cfg(debug_assertions)]
static OTLP_PREFLIGHT: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
static OTLP_DECODE: AtomicUsize = AtomicUsize::new(0);
#[cfg(debug_assertions)]
static OTLP_RESERVE: AtomicUsize = AtomicUsize::new(0);

/// Clears bounded debug-build codec counters before an isolated test.
#[cfg(debug_assertions)]
pub fn reset_otlp_codec_activity() {
    OTLP_PREFLIGHT.store(0, Ordering::Release);
    OTLP_DECODE.store(0, Ordering::Release);
    OTLP_RESERVE.store(0, Ordering::Release);
}

/// Snapshots bounded debug-build codec counters after an isolated test.
#[cfg(debug_assertions)]
#[must_use]
pub fn snapshot_otlp_codec_activity() -> OtlpCodecActivity {
    OtlpCodecActivity {
        preflight: OTLP_PREFLIGHT.load(Ordering::Acquire),
        decode: OTLP_DECODE.load(Ordering::Acquire),
        scribe_reservation: OTLP_RESERVE.load(Ordering::Acquire),
    }
}

/// Records a codec stage in debug builds without changing release behavior.
fn record_codec_activity(stage: &str) {
    #[cfg(debug_assertions)]
    match stage {
        "preflight" => OTLP_PREFLIGHT.fetch_add(1, Ordering::Relaxed),
        "decode" => OTLP_DECODE.fetch_add(1, Ordering::Relaxed),
        "reserve" => OTLP_RESERVE.fetch_add(1, Ordering::Relaxed),
        _ => 0,
    };
    #[cfg(not(debug_assertions))]
    let _ = stage;
}

/// Server-owned trace service that installs bounded decode before typed construction.
#[derive(Clone)]
pub(super) struct TraceOtlpGrpcService {
    /// Gate retains authentication and routing authority after adapter decode.
    gate: Arc<Bifrost>,
    /// Per-call authentication, including the OTLP API-key entrance.
    authentication: OtlpGrpcAuthentication,
    /// Boot-frozen decode allowance owned only by Scribe OTLP services.
    decoding_limit: ScribeOtlpDecodingLimit,
}

impl TraceOtlpGrpcService {
    /// Couples the trace adapter to the process Gate selected during boot.
    pub(super) fn new(state: &AppState) -> Self {
        let gate = Arc::clone(&state.bifrost);
        let decoding_limit = ScribeOtlpDecodingLimit::from_gate(&gate);
        Self {
            gate,
            authentication: OtlpGrpcAuthentication {
                state: state.clone(),
            },
            decoding_limit,
        }
    }
}

impl NamedService for TraceOtlpGrpcService {
    const NAME: &'static str = TRACE_SERVICE_NAME;
}

impl<B> Service<HttpRequest<B>> for TraceOtlpGrpcService
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = HttpResponse<TonicBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// The adapter has no independent readiness state beyond its retained Gate.
    ///
    /// # Errors
    ///
    /// This method is infallible because [`Self::Error`] is [`Infallible`].
    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    /// Routes the canonical trace path through the preflighting codec.
    fn call(&mut self, request: HttpRequest<B>) -> Self::Future {
        if request.uri().path() != TRACE_EXPORT_PATH {
            return Box::pin(async move {
                Ok(Status::unimplemented("unknown OTLP trace RPC").into_http())
            });
        }
        let gate = Arc::clone(&self.gate);
        let maximum_message_size = self.decoding_limit.for_service(ScribeOtlpService::Traces);
        let authentication = self.authentication.clone();
        timed("bifrost.otlp.traces", async move {
            let metadata = MetadataMap::from_headers(request.headers().clone());
            let auth = match authentication.authenticate(&metadata).await {
                Ok(auth) => auth,
                Err(status) => return Ok(status.into_http()),
            };
            let method = TraceExportUnary {
                gate: Arc::clone(&gate),
                auth: Some(auth),
            };
            let codec = TraceOtlpCodec { gate };
            let response = Grpc::new(codec)
                .max_decoding_message_size(maximum_message_size)
                .unary(method, request)
                .await;
            Ok(response)
        })
    }
}

/// Boxes one export's service future and records its server time, from the
/// service call through the built response, through
/// [`wyrd_benchmark::record_timing`] at `boundary`: `success` when the
/// response carries no error `grpc-status`, else `failed`. Without benchmark
/// timing it only boxes the future: no clock, span or status is read.
fn timed(
    boundary: &'static str,
    export: impl Future<Output = Result<HttpResponse<TonicBody>, Infallible>> + Send + 'static,
) -> Pin<Box<dyn Future<Output = Result<HttpResponse<TonicBody>, Infallible>> + Send>> {
    if !wyrd_benchmark::enabled() {
        return Box::pin(export);
    }
    let started = std::time::Instant::now();
    let parent = tracing::Span::current();
    Box::pin(async move {
        let response = export.await;
        let outcome = match &response {
            Ok(response) => match response.headers().get("grpc-status") {
                Some(status) if status != "0" => "failed",
                _ => "success",
            },
            Err(never) => match *never {},
        };
        wyrd_benchmark::record_timing(&parent, boundary, outcome, started.elapsed(), None);
        response
    })
}

/// Runs one export's protobuf `decode` and, on success, records its time
/// through [`wyrd_benchmark::record_timing`] at `boundary` under the current
/// request's benchmark classification. Without benchmark timing it only
/// runs `decode`: no clock or span is read.
///
/// # Errors
///
/// Returns `decode`'s error unchanged, unrecorded.
fn timed_decode<T>(
    boundary: &'static str,
    decode: impl FnOnce() -> Result<T, Status>,
) -> Result<T, Status> {
    if !wyrd_benchmark::enabled() {
        return decode();
    }
    let started = std::time::Instant::now();
    let decoded = decode()?;
    wyrd_benchmark::record_timing(
        &tracing::Span::current(),
        boundary,
        "success",
        started.elapsed(),
        None,
    );
    Ok(decoded)
}

/// Unary trace handler that preserves Gate authentication and response semantics.
struct TraceExportUnary {
    /// Gate selected during server boot.
    gate: Arc<Bifrost>,
    /// Call-scoped authentication consumed exactly once before routing.
    auth: Option<bifrost_oracle::gate::AuthContext>,
}

impl UnaryService<OtlpWire<TracePoolCounts>> for TraceExportUnary {
    type Response = ExportTraceServiceResponse;
    type Future =
        Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send + 'static>>;

    /// Consumes call-scoped authentication, decodes and routes the export,
    /// and returns partial success.
    ///
    /// The export is decoded while its wire is held and the wire is released
    /// before Scribe adopts the decode owner.
    fn call(&mut self, request: Request<OtlpWire<TracePoolCounts>>) -> Self::Future {
        let gate = Arc::clone(&self.gate);
        let auth = self.auth.take();
        Box::pin(async move {
            let auth = auth.ok_or_else(|| Status::internal("OTLP authentication was consumed"))?;
            let OtlpWire {
                bytes,
                counts,
                owner,
            } = request.into_inner();
            let wire_bytes = bytes.len();
            let prepared = {
                record_codec_activity("decode");
                let decoded = timed_decode("bifrost.otlp.traces.decode", || {
                    decode_trace(&bytes, counts)
                        .map_err(decode_refusal)
                        .map_err(ingest_status)
                })?;
                prepare_decoded_trace(&decoded, gate.gate(), &auth)
                    .await
                    .map_err(ingest_status)?
            };
            drop(bytes);
            let outcome = gate
                .gate()
                .dispatch_prepared(&auth, prepared, wire_bytes, owner)
                .await
                .map_err(ingest_status)?;
            Ok(Response::new(ExportTraceServiceResponse {
                partial_success: outcome.partial_success(),
            }))
        })
    }
}

/// Per-call OTLP/gRPC authentication shared by the three signal services.
///
/// It runs before any payload byte is decoded. A call carrying an access
/// token, or no credential at all, is verified by Gate exactly as before. A
/// call carrying only `x-wyrd-api-key` is verified through the same
/// [`TokenGrants::api_key_principal`] the OTLP/HTTP routes use, and Gate then
/// admits that principal under its own readiness rules.
#[derive(Clone)]
struct OtlpGrpcAuthentication {
    /// Server state holding Gate, the auth owners, and the runtime store.
    state: AppState,
}

impl OtlpGrpcAuthentication {
    /// Authenticate one OTLP/gRPC call from its metadata.
    ///
    /// The server verifies a bearer, resolves its current authority and
    /// applies any `x-wyrd-workload-uid` selector through
    /// [`authorize_bearer`](super::authorize_bearer), like OTLP/HTTP and
    /// native ingest, and Gate admits the result; an API key is exchanged
    /// under the selected root.
    ///
    /// # Errors
    /// Returns the API-key, bearer, or selector refusal as its canonical gRPC
    /// status, or Gate's authentication or ingress-closed refusal through
    /// [`ingest_status`].
    async fn authenticate(&self, metadata: &MetadataMap) -> Result<AuthContext, Status> {
        let gate = self.state.bifrost.gate();
        let status = |error| wyrd_error_to_status(error, None);
        let workload_uid = wyrd_spec::auth::workload_uid_selector(
            metadata
                .get_all(WYRD_WORKLOAD_UID_HEADER.as_str())
                .iter()
                .map(wyrd_tonic::tonic::metadata::MetadataValue::as_bytes),
        )
        .map_err(status)?;
        let api_key = match metadata.get(WYRD_API_KEY_HEADER.as_str()) {
            Some(api_key) if !metadata.contains_key(WYRD_ACCESS_TOKEN_HEADER.as_str()) => api_key,
            _ => {
                let verified =
                    super::authorize_bearer(&self.state, metadata, workload_uid.as_ref()).await?;
                return gate
                    .admit_verified(verified, metadata)
                    .map_err(ingest_status);
            }
        };
        let api_key = api_key.to_str().map_err(|_| status(api_key_invalid()))?;
        let request_id = read_or_mint_request_id(metadata);
        let verified = TokenGrants::new(
            &self.state.postgres,
            &self.state.auth,
            self.state.bifrost.scribe_outbox(),
            request_id.as_str(),
        )
        .api_key_principal(&SecretString::from(api_key.to_owned()), workload_uid)
        .await
        .map_err(status)?;
        gate.admit_verified(verified, metadata)
            .map_err(ingest_status)
    }
}

/// Projects one ingest error onto its gRPC status at this OTLP edge.
///
/// Every OTLP gRPC refusal answers the caller through here, so an internal
/// failure is reported exactly once before the canonical projection.
fn ingest_status(error: IngestError) -> Status {
    error.report_internal_at_edge();
    Status::from(error)
}

/// Tonic codec whose decoder owns trace preflight and root-backed decode reservation.
struct TraceOtlpCodec {
    /// Gate used only to acquire the Scribe transport-decode child.
    gate: Arc<Bifrost>,
}

impl Codec for TraceOtlpCodec {
    type Encode = ExportTraceServiceResponse;
    type Decode = OtlpWire<TracePoolCounts>;
    type Encoder = OtlpResponseEncoder<ExportTraceServiceResponse>;
    type Decoder = TraceRequestDecoder;

    /// Creates the bounded response encoder.
    fn encoder(&mut self) -> Self::Encoder {
        OtlpResponseEncoder::default()
    }

    /// Creates a decoder that obtains its decode child through routing-only Gate.
    fn decoder(&mut self) -> Self::Decoder {
        TraceRequestDecoder {
            gate: Arc::clone(&self.gate),
        }
    }
}

/// Prost response encoder used by the custom request codec.
struct OtlpResponseEncoder<T> {
    /// Retains the encoded response type without runtime state.
    marker: std::marker::PhantomData<T>,
}

impl<T> Default for OtlpResponseEncoder<T> {
    /// Creates a stateless response encoder.
    fn default() -> Self {
        Self {
            marker: std::marker::PhantomData,
        }
    }
}

impl<T> Encoder for OtlpResponseEncoder<T>
where
    T: Message,
{
    type Item = T;
    type Error = Status;

    /// Encodes one small OTLP response into tonic's bounded output buffer.
    ///
    /// # Errors
    ///
    /// Returns internal status if prost cannot write the response.
    fn encode(&mut self, item: Self::Item, destination: &mut EncodeBuf<'_>) -> Result<(), Status> {
        item.encode(destination)
            .map_err(|error| Status::internal(format!("OTLP response encode failed: {error}")))
    }
}

/// One preflighted export's wire and the capacity reserved for it.
///
/// The handler decodes it, so a borrowed decode can outlive the codec frame.
/// `C` is the signal's preflight pool counts.
struct OtlpWire<C> {
    /// The export's encoded protobuf, split from tonic's frame without a copy.
    bytes: Bytes,
    /// The views and pooled values its borrowed decode holds.
    counts: C,
    /// Capacity reserved from the preflight plan.
    owner: OtlpDecodeOwner,
}

/// Trace protobuf decoder that acquires capacity after wire preflight.
struct TraceRequestDecoder {
    /// Gate used to acquire exactly the preflighted decode capacity.
    gate: Arc<Bifrost>,
}

impl Decoder for TraceRequestDecoder {
    type Item = OtlpWire<TracePoolCounts>;
    type Error = Status;

    /// Preflights a complete tonic message, reserves, then hands its wire to
    /// the handler for decode.
    ///
    /// The tonic decode buffer is contiguous for one unary frame. Refusing a
    /// fragmented view avoids a hidden consolidation allocation.
    ///
    /// # Errors
    ///
    /// Returns invalid argument for malformed or fragmented input and the
    /// Scribe reservation refusal mapped through Gate when ownership cannot be
    /// acquired.
    fn decode(&mut self, source: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        let wire_bytes = source.remaining();
        let bytes = source.chunk();
        if bytes.len() != wire_bytes {
            return Err(Status::invalid_argument(
                "OTLP unary frame is not contiguous",
            ));
        }
        record_codec_activity("preflight");
        let (plan, counts) = preflight_trace_protobuf(
            bytes,
            OtlpSignal::Traces.budget(self.gate.gate().otlp_wire_limits()),
        )
        .map_err(decode_refusal)
        .map_err(ingest_status)?;
        record_codec_activity("reserve");
        let owner = self
            .gate
            .gate()
            .reserve_otlp_decode(plan.reservation_bytes())
            .map_err(ingest_status)?;
        Ok(Some(OtlpWire {
            bytes: source.copy_to_bytes(plan.wire_bytes),
            counts,
            owner,
        }))
    }
}

/// Server-owned metrics service that installs bounded decoding before Prost allocation.
#[derive(Clone)]
pub(super) struct MetricsOtlpGrpcService {
    /// Gate retains authentication and routing authority after adapter decode.
    gate: Arc<Bifrost>,
    /// Per-call authentication, including the OTLP API-key entrance.
    authentication: OtlpGrpcAuthentication,
    /// Boot-frozen decode allowance owned only by Scribe OTLP services.
    decoding_limit: ScribeOtlpDecodingLimit,
}

impl MetricsOtlpGrpcService {
    /// Couples the metrics adapter to the process Gate selected during boot.
    pub(super) fn new(state: &AppState) -> Self {
        let gate = Arc::clone(&state.bifrost);
        let decoding_limit = ScribeOtlpDecodingLimit::from_gate(&gate);
        Self {
            gate,
            authentication: OtlpGrpcAuthentication {
                state: state.clone(),
            },
            decoding_limit,
        }
    }
}

impl NamedService for MetricsOtlpGrpcService {
    const NAME: &'static str = METRICS_SERVICE_NAME;
}

impl<B> Service<HttpRequest<B>> for MetricsOtlpGrpcService
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = HttpResponse<TonicBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// Reports immediate readiness because the retained Gate owns all state.
    ///
    /// # Errors
    ///
    /// This method is infallible because [`Self::Error`] is [`Infallible`].
    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    /// Routes only the canonical metrics export path through the bounded codec.
    fn call(&mut self, request: HttpRequest<B>) -> Self::Future {
        if request.uri().path() != METRICS_EXPORT_PATH {
            return Box::pin(async move {
                Ok(Status::unimplemented("unknown OTLP metrics RPC").into_http())
            });
        }
        let gate = Arc::clone(&self.gate);
        let maximum_message_size = self.decoding_limit.for_service(ScribeOtlpService::Metrics);
        let authentication = self.authentication.clone();
        Box::pin(async move {
            let metadata = MetadataMap::from_headers(request.headers().clone());
            let auth = match authentication.authenticate(&metadata).await {
                Ok(auth) => auth,
                Err(status) => return Ok(status.into_http()),
            };
            let response = Grpc::new(MetricsOtlpCodec {
                gate: Arc::clone(&gate),
            })
            .max_decoding_message_size(maximum_message_size)
            .unary(
                MetricsExportUnary {
                    gate,
                    auth: Some(auth),
                },
                request,
            )
            .await;
            Ok(response)
        })
    }
}

/// Unary metrics handler preserving authentication and partial-success behavior.
struct MetricsExportUnary {
    /// Gate selected during server boot.
    gate: Arc<Bifrost>,
    /// Call-scoped authentication consumed exactly once before routing.
    auth: Option<bifrost_oracle::gate::AuthContext>,
}

impl UnaryService<DecodedOtlp<ExportMetricsServiceRequest>> for MetricsExportUnary {
    type Response = ExportMetricsServiceResponse;
    type Future =
        Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send + 'static>>;

    /// Consumes call-scoped authentication and transfers the typed request to Scribe.
    fn call(&mut self, request: Request<DecodedOtlp<ExportMetricsServiceRequest>>) -> Self::Future {
        let gate = Arc::clone(&self.gate);
        let auth = self.auth.take();
        Box::pin(async move {
            let auth = auth.ok_or_else(|| Status::internal("OTLP authentication was consumed"))?;
            let outcome = gate
                .gate()
                .ingest_decoded_resource_metrics(&auth, request.into_inner())
                .await
                .map_err(ingest_status)?;
            Ok(Response::new(ExportMetricsServiceResponse {
                partial_success: outcome.partial_success(),
            }))
        })
    }
}

/// Metrics codec coupling the bounded request decoder to the standard response encoder.
struct MetricsOtlpCodec {
    /// Gate used to acquire the Scribe transport-decode child.
    gate: Arc<Bifrost>,
}

impl Codec for MetricsOtlpCodec {
    type Encode = ExportMetricsServiceResponse;
    type Decode = DecodedOtlp<ExportMetricsServiceRequest>;
    type Encoder = OtlpResponseEncoder<ExportMetricsServiceResponse>;
    type Decoder = MetricsRequestDecoder;

    /// Creates the standard bounded response encoder.
    fn encoder(&mut self) -> Self::Encoder {
        OtlpResponseEncoder::default()
    }

    /// Creates a metrics decoder from the shared boot-time limits owner.
    fn decoder(&mut self) -> Self::Decoder {
        MetricsRequestDecoder {
            gate: Arc::clone(&self.gate),
        }
    }
}

/// Metrics protobuf decoder that preflights before acquiring typed capacity.
struct MetricsRequestDecoder {
    /// Gate used solely for limits and transport-decode ownership.
    gate: Arc<Bifrost>,
}

impl Decoder for MetricsRequestDecoder {
    type Item = DecodedOtlp<ExportMetricsServiceRequest>;
    type Error = Status;

    /// Constructs one fixed-capacity typed metrics request from a contiguous frame.
    ///
    /// # Errors
    ///
    /// Returns invalid argument for fragmented, malformed, or over-limit frames,
    /// or the Scribe ownership refusal mapped through Gate when the decode child
    /// cannot be reserved.
    fn decode(&mut self, source: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        let wire_bytes = source.remaining();
        let bytes = source.chunk();
        if bytes.len() != wire_bytes {
            return Err(Status::invalid_argument(
                "OTLP unary frame is not contiguous",
            ));
        }
        record_codec_activity("preflight");
        let plan = preflight_metrics_protobuf(
            bytes,
            OtlpSignal::Metrics.budget(self.gate.gate().otlp_wire_limits()),
        )
        .map_err(decode_refusal)
        .map_err(ingest_status)?;
        record_codec_activity("reserve");
        let owner = self
            .gate
            .gate()
            .reserve_otlp_decode(plan.reservation_bytes())
            .map_err(ingest_status)?;
        record_codec_activity("decode");
        let request = decode_metrics_protobuf(bytes, plan)
            .map_err(decode_refusal)
            .map_err(ingest_status)?;
        source.advance(plan.wire_bytes);
        Ok(Some(DecodedOtlp::new(request, plan.wire_bytes, owner)))
    }
}

/// Server-owned logs service that installs bounded decoding before Prost allocation.
#[derive(Clone)]
pub(super) struct LogsOtlpGrpcService {
    /// Gate retains authentication and routing authority after adapter decode.
    gate: Arc<Bifrost>,
    /// Per-call authentication, including the OTLP API-key entrance.
    authentication: OtlpGrpcAuthentication,
    /// Boot-frozen decode allowance owned only by Scribe OTLP services.
    decoding_limit: ScribeOtlpDecodingLimit,
}

impl LogsOtlpGrpcService {
    /// Couples the logs adapter to the process Gate selected during boot.
    pub(super) fn new(state: &AppState) -> Self {
        let gate = Arc::clone(&state.bifrost);
        let decoding_limit = ScribeOtlpDecodingLimit::from_gate(&gate);
        Self {
            gate,
            authentication: OtlpGrpcAuthentication {
                state: state.clone(),
            },
            decoding_limit,
        }
    }
}

impl NamedService for LogsOtlpGrpcService {
    const NAME: &'static str = LOGS_SERVICE_NAME;
}

impl<B> Service<HttpRequest<B>> for LogsOtlpGrpcService
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = HttpResponse<TonicBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// Reports immediate readiness because the retained Gate owns all state.
    ///
    /// # Errors
    ///
    /// This method is infallible because [`Self::Error`] is [`Infallible`].
    fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    /// Routes only the canonical logs export path through the bounded codec.
    fn call(&mut self, request: HttpRequest<B>) -> Self::Future {
        if request.uri().path() != LOGS_EXPORT_PATH {
            return Box::pin(async move {
                Ok(Status::unimplemented("unknown OTLP logs RPC").into_http())
            });
        }
        let gate = Arc::clone(&self.gate);
        let maximum_message_size = self.decoding_limit.for_service(ScribeOtlpService::Logs);
        let authentication = self.authentication.clone();
        timed("bifrost.otlp.logs", async move {
            let metadata = MetadataMap::from_headers(request.headers().clone());
            let auth = match authentication.authenticate(&metadata).await {
                Ok(auth) => auth,
                Err(status) => return Ok(status.into_http()),
            };
            let response = Grpc::new(LogsOtlpCodec {
                gate: Arc::clone(&gate),
            })
            .max_decoding_message_size(maximum_message_size)
            .unary(
                LogsExportUnary {
                    gate,
                    auth: Some(auth),
                },
                request,
            )
            .await;
            Ok(response)
        })
    }
}

/// Unary logs handler preserving authentication and partial-success behavior.
struct LogsExportUnary {
    /// Gate selected during server boot.
    gate: Arc<Bifrost>,
    /// Call-scoped authentication consumed exactly once before routing.
    auth: Option<bifrost_oracle::gate::AuthContext>,
}

impl UnaryService<OtlpWire<LogPoolCounts>> for LogsExportUnary {
    type Response = ExportLogsServiceResponse;
    type Future =
        Pin<Box<dyn Future<Output = Result<Response<Self::Response>, Status>> + Send + 'static>>;

    /// Consumes call-scoped authentication, decodes and routes the export,
    /// and returns partial success.
    ///
    /// The export is decoded while its wire is held and the wire is released
    /// before Scribe adopts the decode owner.
    fn call(&mut self, request: Request<OtlpWire<LogPoolCounts>>) -> Self::Future {
        let gate = Arc::clone(&self.gate);
        let auth = self.auth.take();
        Box::pin(async move {
            let auth = auth.ok_or_else(|| Status::internal("OTLP authentication was consumed"))?;
            let OtlpWire {
                bytes,
                counts,
                owner,
            } = request.into_inner();
            let wire_bytes = bytes.len();
            let prepared = {
                record_codec_activity("decode");
                let decoded = timed_decode("bifrost.otlp.logs.decode", || {
                    decode_logs(&bytes, counts)
                        .map_err(decode_refusal)
                        .map_err(ingest_status)
                })?;
                prepare_decoded_logs(&decoded, gate.gate(), &auth)
                    .await
                    .map_err(ingest_status)?
            };
            drop(bytes);
            let outcome = gate
                .gate()
                .dispatch_prepared(&auth, prepared, wire_bytes, owner)
                .await
                .map_err(ingest_status)?;
            Ok(Response::new(ExportLogsServiceResponse {
                partial_success: outcome.partial_success(),
            }))
        })
    }
}

/// Logs codec coupling the bounded request decoder to the standard response encoder.
struct LogsOtlpCodec {
    /// Gate used to acquire the Scribe transport-decode child.
    gate: Arc<Bifrost>,
}

impl Codec for LogsOtlpCodec {
    type Encode = ExportLogsServiceResponse;
    type Decode = OtlpWire<LogPoolCounts>;
    type Encoder = OtlpResponseEncoder<ExportLogsServiceResponse>;
    type Decoder = LogsRequestDecoder;

    /// Creates the standard bounded response encoder.
    fn encoder(&mut self) -> Self::Encoder {
        OtlpResponseEncoder::default()
    }

    /// Creates a logs decoder from the shared boot-time limits owner.
    fn decoder(&mut self) -> Self::Decoder {
        LogsRequestDecoder {
            gate: Arc::clone(&self.gate),
        }
    }
}

/// Logs protobuf decoder that preflights before acquiring typed capacity.
struct LogsRequestDecoder {
    /// Gate used solely for limits and transport-decode ownership.
    gate: Arc<Bifrost>,
}

impl Decoder for LogsRequestDecoder {
    type Item = OtlpWire<LogPoolCounts>;
    type Error = Status;

    /// Preflights a complete tonic message, reserves, then hands its wire to
    /// the handler for decode.
    ///
    /// # Errors
    ///
    /// Returns invalid argument for fragmented, malformed, or over-limit frames,
    /// or the Scribe ownership refusal mapped through Gate when the decode child
    /// cannot be reserved.
    fn decode(&mut self, source: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Status> {
        let wire_bytes = source.remaining();
        let bytes = source.chunk();
        if bytes.len() != wire_bytes {
            return Err(Status::invalid_argument(
                "OTLP unary frame is not contiguous",
            ));
        }
        record_codec_activity("preflight");
        let (plan, counts) = preflight_logs_protobuf(
            bytes,
            OtlpSignal::Logs.budget(self.gate.gate().otlp_wire_limits()),
        )
        .map_err(decode_refusal)
        .map_err(ingest_status)?;
        record_codec_activity("reserve");
        let owner = self
            .gate
            .gate()
            .reserve_otlp_decode(plan.reservation_bytes())
            .map_err(ingest_status)?;
        Ok(Some(OtlpWire {
            bytes: source.copy_to_bytes(plan.wire_bytes),
            counts,
            owner,
        }))
    }
}

#[cfg(all(test, feature = "bench"))]
mod tests {
    //! Proof of the OTLP export boundary's benchmark histogram observations.

    use super::*;
    use wyrd_benchmark as timing;

    /// An export's observation runs from the service call until its
    /// response is built, so a 30 ms acknowledgement is inside it; an error
    /// `grpc-status` is `failed`, and a missing or zero status `success`.
    ///
    /// # Panics
    /// Panics when an outcome, count, or elapsed bound is wrong.
    #[tokio::test]
    async fn histograms_cover_service_call_through_acknowledgement() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let export = |status: Option<&'static str>| async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let mut response = HttpResponse::new(TonicBody::empty());
            if let Some(status) = status {
                response.headers_mut().insert(
                    "grpc-status",
                    status.parse().expect("a static header value"),
                );
            }
            Ok(response)
        };
        for status in [None, Some("0"), Some("14")] {
            let _ = timed("bifrost.otlp.traces", export(status)).await;
        }
        let interval = timing::snapshot().since(&before).expect("one process");
        let series = |outcome: &str| {
            interval
                .series
                .iter()
                .find(|series| {
                    series.boundary == "bifrost.otlp.traces" && series.outcome == outcome
                })
                .unwrap_or_else(|| panic!("no {outcome} series: {:?}", interval.series))
        };
        assert_eq!((series("success").count, series("failed").count), (2, 1));
        let lowest = series("success")
            .elapsed
            .quantile(0.0)
            .expect("observations")
            .lowest;
        assert!(
            lowest >= 29_000_000,
            "through the acknowledgement: {lowest} ns"
        );
    }

    /// A decode is one `success` observation of its own boundary; a refused
    /// decode is returned unchanged and records nothing.
    ///
    /// # Panics
    /// Panics when the decoded value, error, or observation count is wrong.
    #[test]
    fn decode_timing_records_only_successful_decodes() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let boundary = "bifrost.otlp.traces.decode";
        assert_eq!(timed_decode(boundary, || Ok(7)).expect("decoded"), 7);
        let refused = timed_decode::<()>(boundary, || Err(Status::invalid_argument("malformed")))
            .expect_err("refused");
        assert_eq!(refused.code(), wyrd_tonic::tonic::Code::InvalidArgument);
        let interval = timing::snapshot().since(&before).expect("one process");
        let observed: Vec<_> = interval
            .series
            .iter()
            .filter(|series| series.boundary == boundary)
            .map(|series| (series.outcome.as_str(), series.count))
            .collect();
        assert_eq!(observed, [("success", 1)]);
    }
}
