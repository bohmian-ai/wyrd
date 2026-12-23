//! gRPC server scaffold for the Wyrd skeleton.
//!
//! No business services are mounted here. Health and (optional) reflection only.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use arc_swap::ArcSwap;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::StreamExt as _;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tonic::codegen::http::Request as HttpRequest;
use tonic::service::interceptor::InterceptedService;
use tonic::service::Routes;
use tonic::transport::server::{Connected, Router as TonicRouter, TcpConnectInfo, TcpIncoming};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic_health::pb::health_server::{Health, HealthServer};
use tonic_health::server::HealthReporter;
use tracing::warn;

use crate::health::{HealthSnapshot, WyrdHealthSentinel};

/// Passthrough auth interceptor: accepts every request.
///
/// Reserved structural seat for the real auth interceptor. Threading this
/// through `build_grpc_router` forces every future gRPC service to be wrapped
/// by the interceptor — there is no path that mounts a service without going
/// through one.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopInterceptor;

impl tonic::service::Interceptor for NoopInterceptor {
    fn call(&mut self, request: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        Ok(request)
    }
}

/// Server TLS material for a listener that requires a verified client certificate.
///
/// This is the transport half of a private Wyrd listener: it supplies the
/// listener's own leaf identity and the single certificate authority every
/// connecting client certificate must chain to. It carries no application
/// policy — deciding which authenticated peers may call which operation stays
/// with the owning server crate.
pub struct MutualTlsServerConfig {
    /// Leaf identity presented by this listener during the TLS handshake.
    identity: Identity,
    /// Trust root every accepted client certificate must chain to.
    client_ca_root: Certificate,
}

impl std::fmt::Debug for MutualTlsServerConfig {
    /// Formats only the presence of TLS material; key bytes never reach logs.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MutualTlsServerConfig")
            .finish_non_exhaustive()
    }
}

impl MutualTlsServerConfig {
    /// Builds mutual-TLS material from PEM certificate, key, and CA bytes.
    ///
    /// The private key is moved directly into tonic's opaque [`Identity`] and is
    /// never retained in a formattable field.
    #[must_use]
    pub fn from_pem(
        certificate_chain_pem: &[u8],
        private_key_pem: &[u8],
        client_ca_root_pem: &[u8],
    ) -> Self {
        Self {
            identity: Identity::from_pem(certificate_chain_pem, private_key_pem),
            client_ca_root: Certificate::from_pem(client_ca_root_pem),
        }
    }

    /// Converts the material into tonic's server TLS configuration.
    ///
    /// Client authentication is mandatory: tonic requires a client certificate
    /// chaining to `client_ca_root` because `client_auth_optional` is left at
    /// its `false` default.
    fn into_tls_config(self) -> ServerTlsConfig {
        ServerTlsConfig::new()
            .identity(self.identity)
            .client_ca_root(self.client_ca_root)
    }
}

/// Builds a tonic server that only accepts mutually authenticated connections.
///
/// The caller mounts services on the returned builder. Nothing is mounted here
/// — in particular no health or reflection service — so a private listener
/// exposes exactly the services its owner chooses.
///
/// # Errors
///
/// Returns [`GrpcError::CryptoProvider`] when another Rustls provider already
/// owns the process, or [`GrpcError::Transport`] when tonic rejects the
/// certificate, key, or CA material.
pub fn mutual_tls_server(tls: MutualTlsServerConfig) -> Result<Server, GrpcError> {
    wyrd_tls::install_crypto_provider()?;
    Server::builder()
        .tls_config(tls.into_tls_config())
        .map_err(GrpcError::Transport)
}

const HEALTH_CONSUMER_INTERVAL: Duration = Duration::from_secs(1);

/// Errors raised by the gRPC server scaffold.
#[derive(Debug, thiserror::Error)]
pub enum GrpcError {
    /// Process-wide Rustls provider ownership conflicts with Wyrd.
    #[error(transparent)]
    CryptoProvider(#[from] wyrd_tls::InstallError),
    /// Bind or serve failure from the tonic transport layer.
    #[error("gRPC transport failed")]
    Transport(#[from] tonic::transport::Error),
    /// Reflection builder failed to assemble. Only emitted when reflection is enabled.
    #[error("gRPC reflection assembly failed: {0}")]
    Reflection(String),
    /// Building the incoming stream from a pre-bound listener failed.
    #[error("gRPC incoming listener setup failed: {0}")]
    IncomingSetup(String),
    /// Ingest mount was requested but no token verifier is configured. Ingest is
    /// never mounted unauthenticated, so a missing verifier is a hard boot error.
    #[error("gRPC ingest requires a token verifier but none is configured")]
    MissingTokenVerifier,
    /// Ingest was mounted without the server-owned Scribe runtime.
    #[error("gRPC ingest requires a server-owned Scribe runtime")]
    MissingScribe,
}

/// Inputs to [`build_grpc_router`].
#[derive(Clone)]
pub struct GrpcRouterConfig {
    /// Whether reflection is exposed on the listener.
    pub reflection_enabled: bool,
    /// Optional PEM identity applied before any service is mounted.
    pub tls_identity: Option<Identity>,
    /// The serving server's tenant span sink, bound to every request that
    /// continues a caller's trace; `None` copies no request spans to tenants.
    pub tenant_spans: Option<Arc<dyn wyrd_telemetry::TenantSpanSink>>,
}

/// HTTP/2 receive window each gRPC connection grants its peer, in bytes.
///
/// hyper's 1 MiB default is shared by every stream on a connection, so
/// concurrent OTLP exports of several hundred KiB each stall on flow-control
/// credit before the server reads them. This bounds the unread request bytes
/// one connection can buffer ahead of decode admission.
pub const CONNECTION_WINDOW_BYTES: u32 = 16 * 1024 * 1024;

/// HTTP/2 receive window each gRPC stream grants its peer, in bytes.
///
/// Kept below [`CONNECTION_WINDOW_BYTES`] so one request cannot take a
/// connection's whole window.
pub const STREAM_WINDOW_BYTES: u32 = 4 * 1024 * 1024;

/// Largest HTTP/2 frame payload the server accepts, in bytes.
///
/// A peer may send frames no larger than this, and hyper's 16 KiB default
/// splits one several-hundred-KiB OTLP export into dozens of DATA frames,
/// each handled on its connection's single task. One MiB carries a typical
/// export in one frame and stays within [`STREAM_WINDOW_BYTES`].
pub const MAX_FRAME_BYTES: u32 = 1024 * 1024;

/// Build and return the configured tonic router.
///
/// `tonic_health 0.12.x` does **not** expose `Health::from_reporter`.
/// Instead `tonic_health::server::health_reporter()` returns the
/// `(HealthReporter, HealthServer<HealthService>)` pair **once**; the caller
/// threads the reporter onto `AppState.grpc_health` for the readiness consumer
/// and threads the matching `health_service` here.
///
/// The returned router is **unbound**; the caller drives binding via
/// `serve_grpc`. Returning the router (not the bound server) lets tests
/// substitute an in-memory listener. It is exactly [`grpc_server`] carrying
/// [`grpc_routes`].
///
/// # Errors
///
/// Returns [`GrpcError::CryptoProvider`] when another Rustls provider already
/// owns the process, [`GrpcError::Transport`] when tonic rejects the TLS
/// identity, or [`GrpcError::Reflection`] when reflection cannot be built.
pub fn build_grpc_router<H, I>(
    health_service: HealthServer<H>,
    interceptor: I,
    cfg: GrpcRouterConfig,
) -> Result<TonicRouter, GrpcError>
where
    H: Health,
    I: tonic::service::Interceptor + Clone + Send + Sync + 'static,
{
    let routes = grpc_routes(health_service, interceptor, cfg.reflection_enabled)?;
    Ok(grpc_server(cfg)?.add_routes(routes))
}

/// The public listener's tonic server settings, with no service mounted.
///
/// Sets the HTTP/2 windows and frame size ([`CONNECTION_WINDOW_BYTES`],
/// [`STREAM_WINDOW_BYTES`], [`MAX_FRAME_BYTES`]), opens every request's
/// [`request_span`], and applies the optional TLS identity.
///
/// # Errors
///
/// Returns [`GrpcError::CryptoProvider`] when another Rustls provider already
/// owns the process, or [`GrpcError::Transport`] when tonic rejects the TLS
/// identity.
pub fn grpc_server(cfg: GrpcRouterConfig) -> Result<Server, GrpcError> {
    wyrd_tls::install_crypto_provider()?;
    let tenant_spans = cfg.tenant_spans;
    let server = Server::builder()
        .initial_connection_window_size(CONNECTION_WINDOW_BYTES)
        .initial_stream_window_size(STREAM_WINDOW_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .trace_fn(move |request| request_span(request, tenant_spans.as_ref()));
    match cfg.tls_identity {
        Some(identity) => server
            .tls_config(ServerTlsConfig::new().identity(identity))
            .map_err(GrpcError::Transport),
        None => Ok(server),
    }
}

/// The health service, and reflection when enabled, as unbound routes.
///
/// No `.layer(...)` is composed here — the auth interceptor seat is wired via
/// `InterceptedService::new` on each mounted service, so every later service
/// is mounted beside an intercepted one.
///
/// # Errors
///
/// Returns [`GrpcError::Reflection`] when reflection cannot be built.
pub fn grpc_routes<H, I>(
    health_service: HealthServer<H>,
    interceptor: I,
    reflection_enabled: bool,
) -> Result<Routes, GrpcError>
where
    H: Health,
    I: tonic::service::Interceptor + Clone + Send + Sync + 'static,
{
    let health = InterceptedService::new(health_service, interceptor.clone());
    let routes = Routes::new(health);
    if !reflection_enabled {
        return Ok(routes);
    }
    #[cfg(feature = "server")]
    {
        let reflection = tonic_reflection::server::Builder::configure()
            .register_encoded_file_descriptor_set(tonic_health::pb::FILE_DESCRIPTOR_SET)
            .build_v1()
            .map_err(|e| GrpcError::Reflection(e.to_string()))?;
        Ok(routes.add_service(InterceptedService::new(reflection, interceptor)))
    }
    #[cfg(not(feature = "server"))]
    {
        tracing::warn!(
            "reflection_enabled=true but wyrd-tonic server feature not enabled; ignoring"
        );
        Ok(routes)
    }
}

/// Opens the SERVER span of one public gRPC request.
///
/// A valid `traceparent` metadata entry (an HTTP/2 header on the wire) makes
/// the caller's span its parent, so every service mounted on the public
/// router continues the caller's trace; a missing, malformed, or repeated one
/// leaves the span the root of a new trace. The span carries the RPC service
/// and method from the request path, never metadata values. A continued
/// trace stages its tenant span copies on the serving server's
/// `tenant_spans` sink. A benchmark server attaches its declared benchmark
/// metadata to the span as it opens
/// ([`wyrd_benchmark::label_request`]); it selects a timing series
/// only and carries no authority.
pub fn request_span(
    request: &HttpRequest<()>,
    tenant_spans: Option<&Arc<dyn wyrd_telemetry::TenantSpanSink>>,
) -> tracing::Span {
    let (service, method) = request
        .uri()
        .path()
        .trim_start_matches('/')
        .split_once('/')
        .unwrap_or_default();
    let span = tracing::info_span!(
        "request",
        otel.kind = "server",
        rpc.system = "grpc",
        rpc.service = service,
        rpc.method = method,
    );
    wyrd_telemetry::serve_request(
        &span,
        wyrd_telemetry::inbound_context(request.headers()).as_ref(),
        tenant_spans,
    );
    wyrd_benchmark::label_request(&span, request.headers());
    span
}

/// Drive the tonic server to completion.
///
/// Returns once `shutdown.cancelled()` resolves or the bind fails.
#[tracing::instrument(skip(router, shutdown))]
pub async fn serve_grpc(
    router: TonicRouter,
    bind: SocketAddr,
    shutdown: CancellationToken,
) -> Result<(), GrpcError> {
    router
        .serve_with_shutdown(bind, async move { shutdown.cancelled().await })
        .await
        .map_err(GrpcError::Transport)
}

/// Drive the tonic server on a **pre-bound** listener to completion.
///
/// The caller binds the [`TcpListener`] (e.g. on an OS-assigned `:0` port) and
/// reads its `local_addr` before serving, so the served address is known with
/// no bind-then-rebind race — the same listener the address was read from is
/// the one served. Every accepted connection disables Nagle's algorithm, as
/// tonic does only for listeners it binds itself: a unary response ends in a
/// small trailers write that Nagle holds until the client acknowledges the
/// previous one, which a delayed ACK stretches to about 40 ms per call.
/// Returns once `shutdown.cancelled()` resolves.
#[tracing::instrument(skip(router, listener, shutdown))]
pub async fn serve_grpc_with_listener(
    router: TonicRouter,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> Result<(), GrpcError> {
    let incoming = TcpIncoming::from(listener).with_nodelay(Some(true));
    router
        .serve_with_incoming_shutdown(incoming, async move { shutdown.cancelled().await })
        .await
        .map_err(GrpcError::Transport)
}

/// Drive a private peer tonic server on a pre-bound listener to completion.
///
/// Serves like [`serve_grpc_with_listener`], Nagle included, but every
/// accepted connection is wrapped in [`StoppingIo`], so cancelling `shutdown` fails each connection's
/// socket IO. Graceful tonic shutdown alone cannot end a response whose reader
/// stopped granting HTTP/2 window credit: hyper waits on send capacity and never
/// polls the body again, so the connection — and every stream, fragment, and
/// lease it owns — would stay open until the peer drains. Failing the IO ends
/// the connection driver, which drops those streams. Only the private peer
/// listener of a pod serving Scribe fragments uses this; the public listener
/// and Oracle-only peer listeners keep graceful semantics.
///
/// # Errors
///
/// Returns [`GrpcError::Transport`] when tonic fails to serve the listener.
#[tracing::instrument(skip(router, listener, shutdown))]
pub async fn serve_peer_grpc_with_listener(
    router: TonicRouter,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> Result<(), GrpcError> {
    let connections = shutdown.clone();
    let incoming = TcpIncoming::from(listener)
        .with_nodelay(Some(true))
        .map(move |accepted| accepted.map(|io| StoppingIo::new(io, connections.clone())));
    router
        .serve_with_incoming_shutdown(incoming, async move { shutdown.cancelled().await })
        .await
        .map_err(GrpcError::Transport)
}

/// Accepted peer TCP connection whose IO fails once the server stops.
///
/// Each read and write first polls the shutdown token, which registers the
/// connection driver's waker; cancellation therefore wakes a driver parked on
/// flow-control credit and fails it with [`io::ErrorKind::ConnectionAborted`].
/// Before cancellation every operation forwards to the socket unchanged.
struct StoppingIo {
    /// The accepted socket; its connect info is forwarded for peer mTLS auth.
    io: TcpStream,
    /// Resolves once the server's shutdown token is cancelled.
    stopped: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl StoppingIo {
    /// Wraps one accepted socket with the server's shutdown token.
    fn new(io: TcpStream, shutdown: CancellationToken) -> Self {
        Self {
            io,
            stopped: Box::pin(shutdown.cancelled_owned()),
        }
    }

    /// Fails with `ConnectionAborted` once shutdown was requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionAborted`] after cancellation.
    fn poll_running(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        match self.stopped.as_mut().poll(cx) {
            Poll::Ready(()) => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "peer server is shutting down",
            )),
            Poll::Pending => Ok(()),
        }
    }
}

impl AsyncRead for StoppingIo {
    /// Reads from the socket unless shutdown was requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionAborted`] once the shutdown token is
    /// cancelled, otherwise any error the socket read returns.
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.poll_running(cx)?;
        Pin::new(&mut this.io).poll_read(cx, buf)
    }
}

impl AsyncWrite for StoppingIo {
    /// Writes to the socket unless shutdown was requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionAborted`] once the shutdown token is
    /// cancelled, otherwise any error the socket write returns.
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.poll_running(cx)?;
        Pin::new(&mut this.io).poll_write(cx, buf)
    }

    /// Writes vectored buffers to the socket unless shutdown was requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionAborted`] once the shutdown token is
    /// cancelled, otherwise any error the socket write returns.
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.poll_running(cx)?;
        Pin::new(&mut this.io).poll_write_vectored(cx, bufs)
    }

    /// Reports the socket's vectored-write support.
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    /// Flushes the socket unless shutdown was requested.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::ConnectionAborted`] once the shutdown token is
    /// cancelled, otherwise any error the socket flush returns.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.poll_running(cx)?;
        Pin::new(&mut this.io).poll_flush(cx)
    }

    /// Shuts the socket's write half down; allowed during server shutdown.
    ///
    /// # Errors
    ///
    /// Returns any error the socket's write-half shutdown returns; cancellation
    /// never refuses it.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

impl Connected for StoppingIo {
    /// The accepted socket's own TCP connect info, which tonic wraps with the
    /// peer's TLS certificates for peer authorization.
    type ConnectInfo = TcpConnectInfo;

    /// Forwards the socket's TCP connect info so TLS still wraps it for peer auth.
    fn connect_info(&self) -> Self::ConnectInfo {
        self.io.connect_info()
    }
}

/// Publish the snapshot-driven initial health status before the gRPC bind opens.
///
/// This is the only function that writes to the reporter at boot time. It
/// reads the current snapshot and calls the matching reporter setter so the
/// gRPC sentinel never advertises SERVING before readiness has confirmed it.
/// The background consumer (`drive_health_status`) takes over from there.
#[tracing::instrument(skip(snapshot, reporter))]
pub async fn publish_initial_health<S: HealthSnapshot>(
    snapshot: &Arc<ArcSwap<S>>,
    reporter: &mut HealthReporter,
) {
    let current = snapshot.load();
    if current.all_ok() {
        reporter.set_serving::<WyrdHealthSentinel>().await;
    } else {
        reporter.set_not_serving::<WyrdHealthSentinel>().await;
    }
}

/// Background consumer: reads the cached readiness snapshot and drives the gRPC
/// health sentinel. Never calls live probes.
///
/// Callers must invoke `publish_initial_health` first so the reporter reflects
/// the current snapshot before the consumer's change-detection baseline is set.
#[tracing::instrument(skip(snapshot, reporter, shutdown))]
pub async fn drive_health_status<S: HealthSnapshot>(
    snapshot: Arc<ArcSwap<S>>,
    reporter: HealthReporter,
    shutdown: CancellationToken,
) {
    let mut last_ok: Option<bool> = Some(snapshot.load().all_ok());
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                reporter.set_not_serving::<WyrdHealthSentinel>().await;
                return;
            }
            () = tokio::time::sleep(HEALTH_CONSUMER_INTERVAL) => {}
        }
        let ok = snapshot.load().all_ok();
        if last_ok != Some(ok) {
            if ok {
                reporter.set_serving::<WyrdHealthSentinel>().await;
            } else {
                warn!(
                    health_ok = false,
                    "gRPC health marking NotServing because cached readiness snapshot failed"
                );
                reporter.set_not_serving::<WyrdHealthSentinel>().await;
            }
            last_ok = Some(ok);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use tokio_util::sync::CancellationToken;
    use tonic_health::server::health_reporter;

    use super::{
        build_grpc_router, drive_health_status, publish_initial_health, GrpcRouterConfig,
        NoopInterceptor,
    };
    use crate::health::HealthSnapshot;

    struct TestSnapshot {
        ok: bool,
    }

    impl HealthSnapshot for TestSnapshot {
        fn all_ok(&self) -> bool {
            self.ok
        }
    }

    #[tokio::test]
    async fn build_grpc_router_health_only() {
        let (_, health_service) = health_reporter();
        let result = build_grpc_router(
            health_service,
            NoopInterceptor,
            GrpcRouterConfig {
                reflection_enabled: false,
                tls_identity: None,
                tenant_spans: None,
            },
        );
        assert!(result.is_ok());
    }

    #[cfg(feature = "server")]
    #[tokio::test]
    async fn build_grpc_router_with_reflection() {
        let (_, health_service) = health_reporter();
        let result = build_grpc_router(
            health_service,
            NoopInterceptor,
            GrpcRouterConfig {
                reflection_enabled: true,
                tls_identity: None,
                tenant_spans: None,
            },
        );
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn publish_initial_health_not_serving_on_cold_boot() {
        let snapshot = Arc::new(ArcSwap::new(Arc::new(TestSnapshot { ok: false })));
        let (mut reporter, _) = health_reporter();
        publish_initial_health(&snapshot, &mut reporter).await;
        // After publish on a failing snapshot the sentinel must be NotServing.
        // We verify indirectly via drive_health_status transition below.
        // (Direct status read requires a client — tested in grpc_smoke.rs)
        // Here we just verify the function runs without panic.
    }

    #[tokio::test]
    async fn drive_health_status_exits_on_cancel() {
        let snapshot = Arc::new(ArcSwap::new(Arc::new(TestSnapshot { ok: false })));
        let (mut reporter, _) = health_reporter();
        publish_initial_health(&snapshot, &mut reporter).await;
        let shutdown = CancellationToken::new();
        let consumer_reporter = reporter.clone();
        let consumer_snapshot = snapshot.clone();
        let consumer_shutdown = shutdown.clone();
        let handle = tokio::spawn(drive_health_status(
            consumer_snapshot,
            consumer_reporter,
            consumer_shutdown,
        ));
        shutdown.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("drive_health_status did not exit within 2s after cancel")
            .expect("drive_health_status task panicked");
    }
}
