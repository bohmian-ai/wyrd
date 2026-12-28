//! gRPC scaffold re-exports plus the application-level ingest mount.
//!
//! Boot wiring imports via `wyrd_server::grpc::*`. Most symbols here are a
//! `pub use` that forwards to the owning `wyrd_tonic` crate. The one body this
//! module owns is [`build_app_grpc`]: the single code path that mounts the
//! Gate-served ingest service, shared by `main.rs` and the `wyrd-testing`
//! harness. The ingest service itself is `bifrost_oracle::gate::Gate`; this
//! module binds the socket and wraps the ingest services in transport
//! admission, nothing more. The public query service keeps tonic's default
//! decoded-message ceiling and is not charged against ingest admission.
pub use wyrd_tonic::error;
pub use wyrd_tonic::health::WyrdHealthSentinel;
pub use wyrd_tonic::server::*;

pub mod capture_peer;
mod forge_peer;
mod otlp;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub use otlp::{OtlpCodecActivity, reset_otlp_codec_activity, snapshot_otlp_codec_activity};
pub(crate) mod query;
mod scribe_tail;

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bifrost_oracle::gate::IngestError;
use bifrost_oracle::gate::auth::{ResolvedCaller, extract_bearer};
use futures_util::StreamExt;
use http_body_util::{BodyExt, BodyStream, StreamBody};
use tower::Service;
use tracing::Instrument as _;
use wyrd_auth_verify::VerifiedToken;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::CardUid;
use wyrd_tonic::error::wyrd_error_to_status;
use wyrd_tonic::tonic::Status;
use wyrd_tonic::tonic::body::Body;
use wyrd_tonic::tonic::codegen::http::{HeaderValue, Request, Response};
use wyrd_tonic::tonic::metadata::MetadataMap;
use wyrd_tonic::tonic::server::NamedService;
use wyrd_tonic::tonic::service::Routes;
use wyrd_tonic::tonic::transport::server::Router as TonicRouter;
use wyrd_tonic::tonic::transport::server::{TcpConnectInfo, TlsConnectInfo};
use wyrd_tonic::tonic_health::pb::health_server::{Health, HealthServer};

use crate::AppState;
use wyrd_server_auth::token::{
    WYRD_ACCESS_TOKEN_HEADER, WYRD_WORKLOAD_UID_HEADER, verify_access_token,
};

/// Encoded bytes occupied by the gRPC compression flag and big-endian length.
const GRPC_FRAME_HEADER_BYTES: usize = 5;

/// The head of a gRPC request body, read far enough to bound its first message.
///
/// A gRPC length-prefixed message is five header bytes followed by the declared
/// payload, but HTTP/2 frames do not align to that boundary: a header can be
/// split across two DATA frames, and several messages can be coalesced into
/// one. This owner reads only as far as the first complete header, retains
/// every byte it consumed, and replays all of them ahead of the untouched
/// remainder — so the bound applies to the first message alone while later
/// coalesced messages reach the codec intact.
struct GrpcFirstFrame {
    /// Frames already taken from the body, replayed to the inner service in order.
    buffered: Vec<http_body::Frame<wyrd_tonic::tonic::codegen::Bytes>>,
    /// Header bytes observed so far.
    header: [u8; GRPC_FRAME_HEADER_BYTES],
    /// How many of `header` are filled.
    filled: usize,
}

/// Why a request body's first frame cannot be admitted.
///
/// Distinguished from a transport error because the body is well formed at the
/// HTTP layer and malformed at the gRPC layer; the caller answers with a
/// status rather than dropping the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstFrameError {
    /// The compression flag is neither 0 nor 1.
    MalformedFlag,
}

impl GrpcFirstFrame {
    /// Creates an empty reader.
    const fn new() -> Self {
        Self {
            buffered: Vec::new(),
            header: [0; GRPC_FRAME_HEADER_BYTES],
            filled: 0,
        }
    }

    /// Reads `body` until the first message header is complete or it ends.
    ///
    /// Stops at the header, never at the payload: a large first message is
    /// bounded by its declared length, not by buffering it.
    ///
    /// # Errors
    ///
    /// Returns the body's own transport error unchanged. A malformed
    /// compression flag is reported through [`Self::declared`] instead, so the
    /// consumed bytes are still available to the caller for a clean refusal.
    async fn read(body: &mut Body) -> Result<Self, Status> {
        let mut reader = Self::new();
        while reader.filled < GRPC_FRAME_HEADER_BYTES {
            let Some(frame) = body.frame().await.transpose()? else {
                break;
            };
            if let Some(data) = frame.data_ref() {
                let wanted = GRPC_FRAME_HEADER_BYTES - reader.filled;
                let taken = wanted.min(data.len());
                reader.header[reader.filled..reader.filled + taken].copy_from_slice(&data[..taken]);
                reader.filled += taken;
            }
            reader.buffered.push(frame);
        }
        Ok(reader)
    }

    /// Returns the first message's declared payload size, when it is knowable.
    ///
    /// `None` means the body ended before a complete header, which is a legal
    /// empty body. A compressed frame declares its encoded length, which is
    /// exactly the transport bytes this edge retains; decompression is bounded
    /// separately by tonic's decode limit.
    ///
    /// # Errors
    ///
    /// Returns [`FirstFrameError::MalformedFlag`] when the compression flag is
    /// neither 0 nor 1, which no conforming gRPC client emits.
    fn declared(&self) -> Result<Option<usize>, FirstFrameError> {
        if self.filled < GRPC_FRAME_HEADER_BYTES {
            return Ok(None);
        }
        match self.header[0] {
            0 | 1 => {}
            _ => return Err(FirstFrameError::MalformedFlag),
        }
        let length: [u8; 4] = self.header[1..GRPC_FRAME_HEADER_BYTES]
            .try_into()
            .unwrap_or([0; 4]);
        Ok(usize::try_from(u32::from_be_bytes(length)).ok())
    }

    /// Rebuilds one body from the consumed frames followed by the remainder.
    fn replay(self, rest: Body) -> Body {
        let buffered = futures_util::stream::iter(self.buffered.into_iter().map(Ok));
        Body::new(StreamBody::new(buffered.chain(BodyStream::new(rest))))
    }
}

/// Which trust plane a transport-admission wrapper serves.
///
/// The two planes share one byte-weighted owner but not one boundary: only the
/// private plane sits behind peer workload authentication, so only its first
/// body poll is evidence that authentication already ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportPlane {
    /// The public client-facing listener.
    Public,
    /// The private mutually authenticated Bifrost peer listener.
    Peer,
}

impl TransportPlane {
    /// Reports whether this plane admits the connection that carried `request`.
    ///
    /// The public plane has no transport identity to check. The peer listener's
    /// handshake has already verified the client leaf's chain to the dedicated
    /// cluster CA, its validity, and its usage; this narrows that leaf to the
    /// fixed [`wyrd_server_foundation::PEER_SERVER_NAME`] identity, so another leaf the
    /// same CA issued never reaches a body. A request with no recorded peer
    /// certificate is refused, keeping the check fail-closed.
    fn admits<B>(self, request: &Request<B>) -> bool {
        if self == Self::Public {
            return true;
        }
        request
            .extensions()
            .get::<TlsConnectInfo<TcpConnectInfo>>()
            .and_then(TlsConnectInfo::peer_certs)
            .is_some_and(|chain| {
                chain.first().is_some_and(|leaf| {
                    wyrd_tls::certificate_has_dns_name(
                        leaf,
                        wyrd_server_foundation::PEER_SERVER_NAME,
                    )
                })
            })
    }

    /// Records one private-plane body poll for multi-process probes.
    ///
    /// The counter exists only in test-support builds; a production binary
    /// keeps this a no-op so the private path pays nothing for the evidence.
    fn record_body_poll(self) {
        #[cfg(any(test, feature = "test-support"))]
        if self == Self::Peer {
            PEER_BODY_POLLS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Request bodies the private peer plane has polled since process start.
#[cfg(any(test, feature = "test-support"))]
static PEER_BODY_POLLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Reads how many request bodies this process's peer plane has polled.
///
/// The private plane authenticates before it touches a body, so a refused peer
/// request must leave this unchanged while an admitted one advances it. A
/// multi-process journey reads it to prove that ordering from outside the
/// process rather than by inspecting the layer stack.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn peer_body_polls() -> u64 {
    PEER_BODY_POLLS.load(std::sync::atomic::Ordering::Acquire)
}

/// Service wrapper that acquires encoded gRPC body capacity before decoding.
#[derive(Clone)]
struct GrpcTransportAdmissionService<S> {
    /// Generated tonic service invoked only after transport admission.
    inner: S,
    /// Process-wide byte-weighted body owner shared with HTTP.
    admission: bifrost_oracle::limits::BifrostTransportAdmission,
    /// Trust plane this wrapper serves.
    plane: TransportPlane,
}

impl<S> GrpcTransportAdmissionService<S> {
    /// Wraps one public-plane service with the process transport owner.
    fn new(inner: S, admission: bifrost_oracle::limits::BifrostTransportAdmission) -> Self {
        Self {
            inner,
            admission,
            plane: TransportPlane::Public,
        }
    }

    /// Wraps one private peer-plane service with the process transport owner.
    fn new_peer(inner: S, admission: bifrost_oracle::limits::BifrostTransportAdmission) -> Self {
        Self {
            inner,
            admission,
            plane: TransportPlane::Peer,
        }
    }
}

impl<S> NamedService for GrpcTransportAdmissionService<S>
where
    S: NamedService,
{
    const NAME: &'static str = S::NAME;
}

impl<S> Service<Request<Body>> for GrpcTransportAdmissionService<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        let admission = self.admission.clone();
        let plane = self.plane;
        let mut inner = self.inner.clone();
        if !plane.admits(&request) {
            return Box::pin(async {
                Ok(
                    Status::unauthenticated("peer certificate identity is not admitted")
                        .into_http(),
                )
            });
        }
        Box::pin(async move {
            let (parts, mut body) = request.into_parts();
            plane.record_body_poll();
            let head = match GrpcFirstFrame::read(&mut body).await {
                Ok(head) => head,
                Err(error) => return Ok(error.into_http()),
            };
            let declared = match head.declared() {
                Ok(declared) => declared,
                // Refused with the consumed bytes still in hand and never
                // forwarded, so a malformed frame reaches no codec.
                Err(FirstFrameError::MalformedFlag) => {
                    return Ok(
                        Status::invalid_argument("gRPC message framing is malformed").into_http(),
                    );
                }
            };
            // A message above the one wire ceiling is the caller's payload,
            // not occupied capacity: refuse it with the typed ingest 413
            // before tonic decodes a byte of it.
            if let Some(bytes) = declared
                && bytes > admission.message_limit_bytes()
            {
                return Ok(IngestError::PayloadTooLarge {
                    bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
                    limit: u64::try_from(admission.message_limit_bytes()).unwrap_or(u64::MAX),
                }
                .into_status()
                .into_http());
            }
            let Ok(_lease) = admission.try_acquire(declared.unwrap_or(0)) else {
                return Ok(
                    Status::resource_exhausted("gRPC encoded-body capacity is occupied")
                        .into_http(),
                );
            };
            inner
                .call(Request::from_parts(parts, head.replay(body)))
                .await
        })
    }
}

/// Verify `metadata`'s Bifrost-audience bearer, resolve its caller's current
/// authority, and narrow it to the request's selected workload `root`.
///
/// Native and OTLP gRPC ingest both authorize through here, and from here
/// through the same
/// [`authorize`](wyrd_server_auth::token::VerifiedBearer::authorize)
/// and
/// [`select_root`](wyrd_server_auth::AuthenticatedPrincipal::select_root)
/// every HTTP bearer ingress uses: signature checks stay store-free, current
/// grants come from the process authority cache, a bearer already signing
/// `root` is returned without a store read, and a rootless bearer is narrowed
/// under its signed Card access. A caller its workspace's closed subscription
/// no longer admits is refused here, reads included, from the policy cache.
///
/// # Errors
/// Returns the canonical status of a missing or invalid bearer, of
/// unavailable authority or an inactive account, of a mismatched,
/// unknown, foreign, or otherwise unusable root, and of a closed subscription.
async fn authorize_bearer(
    state: &AppState,
    metadata: &MetadataMap,
    root: Option<&CardUid>,
) -> Result<VerifiedToken, Status> {
    let status = |error| wyrd_error_to_status(error, None);
    let token = extract_bearer(metadata).map_err(Status::from)?;
    let verified = verify_access_token(
        state.auth.token_verifier.as_deref(),
        token,
        wyrd_auth_verify::TokenAudience::Bifrost,
    )
    .map_err(status)?
    .authorize(&state.auth.authority, state.postgres.wyrd())
    .await
    .map_err(status)?
    .select_root(&state.auth.authority, state.postgres.wyrd(), root)
    .await
    .map_err(status)?
    .into_verified();
    state
        .tenant_policies
        .admit_caller(
            state.postgres.operator_pool().as_ref(),
            &verified.principal,
            wyrd_server_auth::tenant_policy::ReviewAccess::None,
        )
        .await
        .map_err(status)?;
    Ok(verified)
}

/// Refuse a native request whose explicitly selected tenant route key is not
/// `verified`'s own, before Gate accepts any of its data.
///
/// The gRPC counterpart of the HTTP tenant route check: the client sends the
/// key it selected beside an issued token on
/// [`TENANT_ROUTE_HEADER`](wyrd_spec::auth::TENANT_ROUTE_HEADER), and the
/// key selects nothing; it is only compared with the verified tenant's route
/// key from the authority cache, so a warm request reads nothing and a cold
/// one reads the directory once, shared. A request that selected no key is
/// admitted as its token's tenant without resolving any route.
///
/// # Errors
/// Returns the `NOT_FOUND` status the HTTP check answers for a repeated,
/// unreadable or mismatched key, and the status of a failed directory read,
/// so the request fails closed.
async fn require_selected_route(
    state: &AppState,
    headers: &wyrd_tonic::tonic::codegen::http::HeaderMap,
    verified: &VerifiedToken,
) -> Result<(), Status> {
    let mut selected = headers.get_all(wyrd_spec::auth::TENANT_ROUTE_HEADER).iter();
    let Some(first) = selected.next() else {
        return Ok(());
    };
    let mismatch = || {
        wyrd_error_to_status(
            WyrdError::NotFound {
                message: "Wyrd route not found".to_owned(),
                details: serde_json::json!({ "reason": "tenant_mismatch" }),
            },
            None,
        )
    };
    let key = first.to_str().map_err(|_| mismatch())?;
    if selected.next().is_some() {
        return Err(mismatch());
    }
    state
        .auth
        .authority
        .require_route(
            state.postgres.wyrd(),
            verified.principal.tenant_id,
            Some(key),
        )
        .await
        .map_err(|error| wyrd_error_to_status(error, None))
}

/// Native ingest's server-owned authorization and workload-root selection,
/// run before Gate.
///
/// Tokens carry no grants and Gate verifies bearers without a store, so
/// every bearer request is verified, given its caller's current authority,
/// and narrowed to any `x-wyrd-workload-uid` root here through
/// [`authorize_bearer`]; Gate admits the result as a [`ResolvedCaller`] under
/// its own readiness, frame, and permission rules. A tenant route key the
/// client explicitly selected must be the bearer's own
/// ([`require_selected_route`]). Admission runs in the
/// `grpc.native.admission` span, so its statements are attributed to it. A
/// refused bearer or selection never reaches Gate. A request with no bearer or a malformed selector reaches
/// Gate unchanged and is refused there.
#[derive(Clone)]
struct NativeRootSelection<S> {
    /// The Gate's generated ingest service.
    inner: S,
    /// Server state holding the token verifier and the tenant store.
    state: AppState,
}

impl<S> NamedService for NativeRootSelection<S>
where
    S: NamedService,
{
    const NAME: &'static str = S::NAME;
}

impl<S> Service<Request<Body>> for NativeRootSelection<S>
where
    S: Service<Request<Body>, Response = Response<Body>, Error = Infallible>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, mut request: Request<Body>) -> Self::Future {
        let state = self.state.clone();
        let mut inner = self.inner.clone();
        Box::pin(async move {
            let headers = request.headers();
            let selector = wyrd_spec::auth::workload_uid_selector(
                headers
                    .get_all(WYRD_WORKLOAD_UID_HEADER)
                    .iter()
                    .map(HeaderValue::as_bytes),
            );
            if headers.contains_key(WYRD_ACCESS_TOKEN_HEADER)
                && let Ok(root) = selector
            {
                let metadata = MetadataMap::from_headers(headers.clone());
                let admitted = async {
                    let verified = authorize_bearer(&state, &metadata, root.as_ref()).await?;
                    require_selected_route(&state, headers, &verified).await?;
                    Ok::<_, Status>(verified)
                }
                .instrument(tracing::info_span!("grpc.native.admission"))
                .await;
                match admitted {
                    Ok(verified) => {
                        request.extensions_mut().insert(ResolvedCaller(verified));
                    }
                    Err(status) => return Ok(status.into_http()),
                }
            }
            inner.call(request).await
        })
    }
}

/// Build the **public** application gRPC router.
///
/// The public listener carries client-facing traffic only: health, optional
/// reflection, Scribe ingest, OTLP, and the Vala/Bifrost query services. Every
/// private peer service lives on the separate peer router built by
/// [`build_peer_grpc`], so a peer RPC is unreachable on this listener even with
/// a valid client token. It is exactly [`grpc_server`] carrying
/// [`build_app_grpc_routes`].
///
/// # Errors
/// Returns [`GrpcError::MissingTokenVerifier`] when no token verifier is
/// configured, or a router-assembly error from [`grpc_server`] or
/// [`build_app_grpc_routes`].
pub fn build_app_grpc<H>(
    state: &AppState,
    health_service: HealthServer<H>,
    cfg: GrpcRouterConfig,
) -> Result<TonicRouter, GrpcError>
where
    H: Health,
{
    let routes = build_app_grpc_routes(state, health_service, cfg.reflection_enabled)?;
    Ok(grpc_server(cfg)?.add_routes(routes))
}

/// The public application gRPC services as unbound routes.
///
/// A plaintext listener serves them through [`build_app_grpc`]'s tonic
/// server; the native TLS listener dispatches each HTTP/2 gRPC request to
/// them beside the HTTP router, so both serve one set of services.
///
/// A role-absent topology returns the health-only routes and does not mount
/// Scribe ingest, OTLP, or query services. Fallible: ingest is never mounted
/// unauthenticated, so a `None` `AppState.token_verifier` is a hard
/// [`GrpcError::MissingTokenVerifier`].
///
/// # Errors
/// Returns [`GrpcError::MissingTokenVerifier`] when no token verifier is
/// configured, or [`GrpcError::Reflection`] when reflection cannot be built.
pub fn build_app_grpc_routes<H>(
    state: &AppState,
    health_service: HealthServer<H>,
    reflection_enabled: bool,
) -> Result<Routes, GrpcError>
where
    H: Health,
{
    if state.auth.token_verifier.is_none() {
        return Err(GrpcError::MissingTokenVerifier);
    }
    let routes = grpc_routes(health_service, NoopInterceptor, reflection_enabled)?;
    if !state.bifrost.serves_api() {
        return Ok(routes);
    }
    let traces = otlp::TraceOtlpGrpcService::new(state);
    let metrics = otlp::MetricsOtlpGrpcService::new(state);
    let logs = otlp::LogsOtlpGrpcService::new(state);
    let bifrost_query = query::BifrostQueryGrpc::new(state.clone());
    let transport = state.bifrost.transport_admission();
    Ok(routes
        .add_service(GrpcTransportAdmissionService::new(
            NativeRootSelection {
                inner: state.bifrost.gate().clone().into_server(),
                state: state.clone(),
            },
            transport.clone(),
        ))
        .add_service(GrpcTransportAdmissionService::new(
            traces,
            transport.clone(),
        ))
        .add_service(GrpcTransportAdmissionService::new(
            metrics,
            transport.clone(),
        ))
        .add_service(GrpcTransportAdmissionService::new(logs, transport))
        .add_service(bifrost_query.into_server()))
}

/// Build the **private** Bifrost peer router served on the mutually
/// authenticated peer listener.
///
/// This router mounts exactly the closed set of private services this target's
/// selected roles own: the Oracle peer service, the Scribe tail service, the
/// upstream DataFusion worker adapter, the Forge leader peer service, and the
/// Oracle lifecycle service. It
/// deliberately mounts neither health nor reflection — a private listener
/// advertises nothing to an unauthenticated caller.
///
/// Transport admission is the dedicated cluster CA: a connection without a
/// leaf that CA issued for the fixed peer identity never reaches a handler.
/// That admits a trusted cluster process, not a tenant, so every mounted
/// service checks its typed context against its own trusted state before any
/// plan decode or storage IO.
///
/// The Forge maintenance target mounts the Forge leader peer route, so workers
/// and notifiers on other pods reach whichever maintenance pod holds the
/// leader term. Returns `Ok(None)` when this target selects no private service.
///
/// # Errors
/// Returns [`GrpcError::Transport`] when tonic rejects the peer TLS material.
pub fn build_peer_grpc(
    state: &AppState,
    tls: wyrd_tonic::server::MutualTlsServerConfig,
) -> Result<Option<TonicRouter>, GrpcError> {
    if state.bifrost_ingest().is_none()
        && state.bifrost_query().is_none()
        && state.forge_handle().is_none()
    {
        return Ok(None);
    }
    let transport = state.bifrost.transport_admission();
    // `OraclePeerService` is the one adapter every peer-bearing target mounts:
    // a Scribe answers fragment operations on it and an Oracle answers query
    // control, so it anchors the router and later services extend it. The
    // protobuf service is never forked by role; an operation whose local
    // capability is absent fails closed instead.
    let router = wyrd_tonic::server::mutual_tls_server(tls)?.add_service(
        GrpcTransportAdmissionService::new_peer(
            wyrd_server_bifrost::oracle::OraclePeerGrpc::new(
                Arc::clone(&state.bifrost),
                state.shutdown_token.clone(),
            )
            .into_server(),
            transport.clone(),
        ),
    );
    let router = match state.bifrost_ingest() {
        Some(scribe) => router
            .add_service(GrpcTransportAdmissionService::new_peer(
                scribe_tail::ScribeTailGrpc::new(scribe.tail_admission()).into_server(),
                transport.clone(),
            ))
            .add_service(GrpcTransportAdmissionService::new_peer(
                // A peer outbox frame is bounded by the same configured
                // request ceiling as public ingest, not tonic's default.
                capture_peer::ScribeCapturePeerGrpc::new(
                    Arc::clone(scribe.scribe()) as _,
                    Some(bifrost_oracle::gate::attribution::CardRegistry::new(
                        state.postgres.wyrd().clone(),
                    )),
                )
                .into_server()
                .max_decoding_message_size(transport.message_limit_bytes()),
                transport.clone(),
            )),
        None => router,
    };
    let router = match state
        .bifrost_query()
        .and_then(|query| query.engine().analytical_worker())
    {
        Some(ingress) => {
            // Resolved per authorized message rather than mounted once: each
            // graph owns its own upstream worker so that upstream's task cache,
            // and the exchange connections its cached plans hold, die with the
            // graph instead of outliving it on a process-wide worker.
            let workers = bifrost_oracle::oracle::analytical_transport::GraphWorkerServices::new(
                Arc::clone(&ingress),
                bifrost_oracle::oracle::analytical_transport::UpstreamWorker::into_worker_server,
            );
            router.add_service(GrpcTransportAdmissionService::new_peer(
                bifrost_oracle::oracle::analytical_transport::AnalyticalStageAuthLayer::new(
                    ingress,
                )
                .layer_service(workers),
                transport.clone(),
            ))
        }
        None => router,
    };
    let router = match state.forge_handle() {
        Some(forge) => router.add_service(GrpcTransportAdmissionService::new_peer(
            forge_peer::ForgeLeaderPeerGrpc::new(Arc::clone(forge)).into_server(),
            transport.clone(),
        )),
        None => router,
    };
    let router = match state.bifrost_query() {
        Some(query) => router.add_service(GrpcTransportAdmissionService::new_peer(
            wyrd_server_bifrost::oracle::OracleLifecycleGrpc::new(Arc::clone(query)).into_server(),
            transport,
        )),
        None => router,
    };
    Ok(Some(router))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use http_body_util::{BodyExt, Full, StreamBody};
    use tower::ServiceExt;
    use wyrd_tonic::tonic::codegen::Bytes;

    use bifrost_oracle::limits::{BIFROST_INGEST_REQUEST_LIMIT_BYTES, BifrostTransportAdmission};

    /// Minimal tonic-shaped service recording admission state before body decode.
    #[derive(Clone)]
    struct AdmissionProbe {
        /// Whether the generated-service boundary was invoked.
        invoked: Arc<AtomicBool>,
        /// Live transport bytes observed at the boundary.
        observed_bytes: Arc<AtomicUsize>,
        /// Shared transport owner inspected at invocation.
        admission: BifrostTransportAdmission,
    }

    impl NamedService for AdmissionProbe {
        const NAME: &'static str = "wyrd.test.AdmissionProbe";
    }

    impl Service<Request<Body>> for AdmissionProbe {
        type Response = Response<Body>;
        type Error = Infallible;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        /// The probe is always ready because it performs no I/O.
        fn poll_ready(&mut self, _context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        /// Records that frame admission preceded the generated-service boundary.
        fn call(&mut self, _request: Request<Body>) -> Self::Future {
            self.invoked.store(true, Ordering::Release);
            self.observed_bytes
                .store(self.admission.used_bytes(), Ordering::Release);
            std::future::ready(Ok(Response::new(Body::empty())))
        }
    }

    /// Builds one encoded gRPC envelope declaring `message_bytes`.
    ///
    /// # Panics
    ///
    /// Panics when a test requests a length outside the gRPC `u32` envelope.
    fn framed_body(message_bytes: usize) -> Body {
        let length =
            u32::try_from(message_bytes).expect("test frame length fits the gRPC u32 envelope");
        let mut header = vec![0_u8];
        header.extend_from_slice(&length.to_be_bytes());
        Body::new(Full::new(Bytes::from(header)))
    }

    /// Builds one body delivering `chunks` as separate DATA frames.
    ///
    /// HTTP/2 frame boundaries are the whole point of these cases: a gRPC
    /// header can arrive split across two frames, and several messages can
    /// arrive coalesced into one.
    fn chunked_body(chunks: Vec<Vec<u8>>) -> Body {
        let frames = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<_, Infallible>(http_body::Frame::data(Bytes::from(chunk)))),
        );
        Body::new(StreamBody::new(frames))
    }

    /// Builds the five header bytes declaring an uncompressed `payload` length.
    ///
    /// # Panics
    ///
    /// Panics when a test requests a length outside the gRPC `u32` envelope.
    fn header_for(payload: usize) -> Vec<u8> {
        let length = u32::try_from(payload).expect("test frame length fits the gRPC u32 envelope");
        let mut header = vec![0_u8];
        header.extend_from_slice(&length.to_be_bytes());
        header
    }

    /// Drains a body into the bytes an inner service would have received.
    ///
    /// # Panics
    ///
    /// Panics when the body yields a transport error, which no test body does.
    async fn drain(mut body: Body) -> Vec<u8> {
        let mut collected = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.expect("test body never errors");
            if let Some(data) = frame.data_ref() {
                collected.extend_from_slice(data);
            }
        }
        collected
    }

    /// A header split across DATA frames is still read, and every byte replays.
    ///
    /// # Panics
    ///
    /// Panics when the split header is not reassembled or a byte is lost.
    #[tokio::test]
    async fn a_split_first_header_is_reassembled_and_fully_replayed() {
        let mut header = header_for(9);
        let tail = header.split_off(2);
        let mut body = chunked_body(vec![header.clone(), tail.clone(), vec![7_u8; 9]]);

        let head = GrpcFirstFrame::read(&mut body)
            .await
            .expect("test body never errors");

        assert_eq!(head.declared(), Ok(Some(9)));
        let mut expected = header;
        expected.extend_from_slice(&tail);
        expected.extend_from_slice(&[7_u8; 9]);
        assert_eq!(drain(head.replay(body)).await, expected);
    }

    /// A first payload split across frames is bounded once and replayed whole.
    ///
    /// # Panics
    ///
    /// Panics when the declared bound or the replayed bytes differ.
    #[tokio::test]
    async fn a_split_first_payload_is_bounded_once_and_replayed_whole() {
        let mut first = header_for(6);
        first.extend_from_slice(&[1_u8, 2, 3]);
        let mut body = chunked_body(vec![first.clone(), vec![4_u8, 5, 6]]);

        let head = GrpcFirstFrame::read(&mut body)
            .await
            .expect("test body never errors");

        assert_eq!(head.declared(), Ok(Some(6)));
        let mut expected = first;
        expected.extend_from_slice(&[4_u8, 5, 6]);
        assert_eq!(drain(head.replay(body)).await, expected);
    }

    /// Messages coalesced behind the first one are bounded by the first alone.
    ///
    /// This is the defect the bound previously had: the following messages must
    /// reach the codec untouched rather than being counted or dropped.
    ///
    /// # Panics
    ///
    /// Panics when the bound counts a later message or a byte is lost.
    #[tokio::test]
    async fn coalesced_later_messages_are_neither_counted_nor_lost() {
        let mut coalesced = header_for(4);
        coalesced.extend_from_slice(&[1_u8, 2, 3, 4]);
        coalesced.extend_from_slice(&header_for(3));
        coalesced.extend_from_slice(&[5_u8, 6, 7]);
        let mut body = chunked_body(vec![coalesced.clone()]);

        let head = GrpcFirstFrame::read(&mut body)
            .await
            .expect("test body never errors");

        assert_eq!(head.declared(), Ok(Some(4)));
        assert_eq!(drain(head.replay(body)).await, coalesced);
    }

    /// A malformed compression flag is refused before any byte is forwarded.
    ///
    /// # Panics
    ///
    /// Panics when the flag is accepted or the inner service is invoked.
    #[tokio::test]
    async fn a_malformed_compression_flag_never_reaches_the_codec() {
        let admission = BifrostTransportAdmission::for_tests();
        let invoked = Arc::new(AtomicBool::new(false));
        let probe = AdmissionProbe {
            invoked: Arc::clone(&invoked),
            observed_bytes: Arc::new(AtomicUsize::new(0)),
            admission: admission.clone(),
        };
        let mut malformed = vec![9_u8];
        malformed.extend_from_slice(&4_u32.to_be_bytes());
        let service = GrpcTransportAdmissionService::new(probe, admission.clone());

        let response = service
            .oneshot(Request::new(chunked_body(vec![malformed])))
            .await
            .expect("infallible refusal response");

        assert_eq!(
            response
                .headers()
                .get("grpc-status")
                .and_then(|value| value.to_str().ok()),
            Some("3")
        );
        assert!(!invoked.load(Ordering::Acquire));
        assert_eq!(admission.used_bytes(), 0);
    }

    /// A compressed first frame is bounded by its encoded length.
    ///
    /// Transport charges the encoded bytes it retains; decompression is bounded
    /// separately by tonic's decode limit and the decoder's own charge.
    ///
    /// # Panics
    ///
    /// Panics when a compressed frame is not bounded by its encoded length.
    #[tokio::test]
    async fn a_compressed_first_frame_is_bounded_by_its_encoded_length() {
        let mut compressed = vec![1_u8];
        compressed.extend_from_slice(&4_u32.to_be_bytes());
        let mut body = chunked_body(vec![compressed]);

        let head = GrpcFirstFrame::read(&mut body)
            .await
            .expect("test body never errors");

        assert_eq!(head.declared(), Ok(Some(4)));
    }

    /// An empty body has no header to read and is admitted as unknown.
    ///
    /// # Panics
    ///
    /// Panics when an empty body is treated as a declared length.
    #[tokio::test]
    async fn an_empty_body_declares_nothing() {
        let mut body = Body::empty();

        let head = GrpcFirstFrame::read(&mut body)
            .await
            .expect("test body never errors");

        assert_eq!(head.declared(), Ok(None));
    }

    /// Actual gRPC frame length admits the exact cap and refuses one byte over
    /// with the typed payload-too-large refusal.
    ///
    /// # Panics
    ///
    /// Panics when the in-memory service unexpectedly errors or assertions fail.
    #[tokio::test]
    async fn bifrost_transport_admission_precedes_tonic_decode_at_frame_boundary() {
        let admission = BifrostTransportAdmission::for_tests();
        let invoked = Arc::new(AtomicBool::new(false));
        let observed_bytes = Arc::new(AtomicUsize::new(0));
        let probe = AdmissionProbe {
            invoked: Arc::clone(&invoked),
            observed_bytes: Arc::clone(&observed_bytes),
            admission: admission.clone(),
        };
        let service = GrpcTransportAdmissionService::new(probe.clone(), admission.clone());
        let request = Request::new(framed_body(BIFROST_INGEST_REQUEST_LIMIT_BYTES));
        service
            .oneshot(request)
            .await
            .expect("infallible exact-boundary request");
        assert!(invoked.load(Ordering::Acquire));
        assert_eq!(
            observed_bytes.load(Ordering::Acquire),
            BIFROST_INGEST_REQUEST_LIMIT_BYTES
        );
        assert_eq!(admission.used_bytes(), 0);

        invoked.store(false, Ordering::Release);
        let service = GrpcTransportAdmissionService::new(probe, admission.clone());
        let request = Request::new(framed_body(BIFROST_INGEST_REQUEST_LIMIT_BYTES + 1));
        let response = service
            .oneshot(request)
            .await
            .expect("infallible refusal response");
        assert_eq!(
            response
                .headers()
                .get("grpc-status")
                .and_then(|value| value.to_str().ok()),
            Some("8")
        );
        let refusal = Status::from_header_map(response.headers()).expect("a gRPC refusal status");
        assert_eq!(
            wyrd_tonic::tonic_types::StatusExt::get_error_details(&refusal)
                .error_info()
                .map(|info| info.reason.as_str()),
            Some("WYRD_VALA_413_PAYLOAD_TOO_LARGE"),
            "an over-ceiling message is the typed payload refusal"
        );
        assert!(!invoked.load(Ordering::Acquire));
        assert_eq!(admission.used_bytes(), 0);
    }
}
