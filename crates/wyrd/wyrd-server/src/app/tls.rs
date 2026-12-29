//! Native TLS: one public HTTPS listener serving HTTP and native gRPC.
//!
//! With `WYRD_SERVER_TLS_DIR` set, the HTTP bind is the only public
//! listener. Each connection negotiates `h2` or `http/1.1` through ALPN, and
//! each request is dispatched on its own: an HTTP/2 request with a gRPC
//! content type reaches the public tonic routes, every other request the
//! HTTP router. Both stacks keep their own admission, authentication and
//! limits, so a request behaves exactly as it does on the plaintext
//! listeners. Certificates load once at startup; renewal replaces
//! `tls.crt` and `tls.key` and restarts the process.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, Response, Uri, Version, header};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;
use tracing::Instrument as _;
use wyrd_telemetry::TenantSpanSink;
use wyrd_tonic::server::{
    CONNECTION_WINDOW_BYTES, MAX_FRAME_BYTES, STREAM_WINDOW_BYTES, request_span,
};
use wyrd_tonic::tonic::Status;
use wyrd_tonic::tonic::service::Routes;
use wyrd_tonic::tonic::transport::server::TcpConnectInfo;

/// Longest a client may take to complete its TLS handshake.
///
/// Handshakes run on their own connection tasks, so a slow client delays only
/// itself; this bound releases the socket of one that never finishes.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// ALPN protocols the public listener offers, in preference order.
const ALPN_PROTOCOLS: [&[u8]; 2] = [b"h2", b"http/1.1"];

/// Read the public listener's identity from `dir` and build its TLS policy.
///
/// Loads the PEM certificate chain `tls.crt` and private key `tls.key`
/// together, so a chain whose leaf does not match the key is refused at
/// startup rather than at the first handshake. No client certificate is
/// requested: the Bifrost peer bundle in `WYRD_PEER_TLS_DIR` stays a separate
/// listener's identity.
///
/// # Errors
/// Returns a message naming the file when either cannot be read, holds no
/// PEM certificate or key, or the pair is not a usable matching identity, and
/// when no process crypto provider is installed.
pub fn load_public_tls(dir: &Path) -> Result<Arc<rustls::ServerConfig>, String> {
    let read = |name: &str| {
        let path = dir.join(name);
        std::fs::read(&path)
            .map_err(|error| format!("failed to read public TLS {}: {error}", path.display()))
    };
    let chain = CertificateDer::pem_slice_iter(&read("tls.crt")?)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("public TLS tls.crt is not a PEM certificate chain: {error}"))?;
    if chain.is_empty() {
        return Err("public TLS tls.crt holds no certificate".to_owned());
    }
    let key = PrivateKeyDer::from_pem_slice(&zeroize::Zeroizing::new(read("tls.key")?))
        .map_err(|error| format!("public TLS tls.key is not a PEM private key: {error}"))?;
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .ok_or_else(|| "no TLS crypto provider is installed".to_owned())?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key))
        .map_err(|error| {
            format!("public TLS tls.crt and tls.key are not one usable identity: {error}")
        })?;
    config.alpn_protocols = ALPN_PROTOCOLS.iter().map(|alpn| alpn.to_vec()).collect();
    Ok(Arc::new(config))
}

/// Reports whether `request` is native gRPC: HTTP/2 carrying
/// `application/grpc` or one of its `application/grpc+<codec>` subtypes.
fn is_grpc<B>(request: &Request<B>) -> bool {
    request.version() == Version::HTTP_2
        && request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("application/grpc"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['+', ';']))
}

/// The deadline a gRPC client declared in its `grpc-timeout` header.
///
/// The value is at most eight ASCII digits and one unit: `H`, `M`, `S`, `m`,
/// `u` or `n`. A missing or malformed header declares no deadline, as tonic's
/// own listener treats it.
fn grpc_timeout(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("grpc-timeout")?.to_str().ok()?;
    let (amount, unit) = value.split_at_checked(value.len().checked_sub(1)?)?;
    if amount.is_empty() || amount.len() > 8 {
        return None;
    }
    let amount: u64 = amount.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(amount * 3600),
        "M" => Duration::from_secs(amount * 60),
        "S" => Duration::from_secs(amount),
        "m" => Duration::from_millis(amount),
        "u" => Duration::from_micros(amount),
        "n" => Duration::from_nanos(amount),
        _ => return None,
    })
}

/// Synchronous per-request decision executed on the native TLS listener
/// before Wyrd splits HTTP and gRPC.
///
/// Returning [`ControlFlow::Break`] completes the request without entering
/// Wyrd's HTTP router or gRPC routes. Returning [`ControlFlow::Continue`]
/// delegates the unchanged request and socket context to Wyrd.
pub type PublicDispatch = fn(&Method, &Uri, &HeaderMap) -> ControlFlow<Response<Body>>;

/// Span name emitted around [`PublicDispatch`] in test and `test-support`
/// builds so in-process `StatementCapture` checks can observe the interval from
/// dispatch to response or delegation without attributing delegated app work.
#[cfg(any(test, feature = "test-support"))]
pub const PUBLIC_DISPATCH_SPAN: &str = "wyrd.public_dispatch";

/// The services one native TLS listener dispatches between.
#[derive(Clone)]
pub struct PublicServices {
    /// Every ordinary HTTP request's owner.
    pub http: Router,
    /// The public gRPC routes, or `None` when this mode serves no gRPC.
    pub grpc: Option<Routes>,
    /// The serving server's tenant span sink, bound to each gRPC request
    /// span as tonic's own listener does.
    pub tenant_spans: Option<Arc<dyn TenantSpanSink>>,
}

impl PublicServices {
    /// Answer one request from `remote` accepted on `local`.
    ///
    /// The HTTP router sees the peer as [`ConnectInfo`] and the gRPC routes
    /// as [`TcpConnectInfo`], the extensions their plaintext listeners set.
    /// A gRPC call that has not produced its response by the deadline its
    /// `grpc-timeout` header declares is dropped and answered
    /// `DEADLINE_EXCEEDED`. Dropping the returned future, as hyper does when
    /// the client goes away, cancels the handler and drops its response
    /// stream.
    async fn call(
        self,
        mut request: Request<Incoming>,
        local: SocketAddr,
        remote: SocketAddr,
    ) -> Result<Response<Body>, Infallible> {
        let Some(grpc) = self.grpc.filter(|_| is_grpc(&request)) else {
            request.extensions_mut().insert(ConnectInfo(remote));
            return self.http.oneshot(request).await;
        };
        request.extensions_mut().insert(TcpConnectInfo {
            local_addr: Some(local),
            remote_addr: Some(remote),
        });
        let (parts, body) = request.into_parts();
        let head = Request::from_parts(parts, ());
        let span = request_span(&head, self.tenant_spans.as_ref());
        let (parts, ()) = head.into_parts();
        let deadline = grpc_timeout(&parts.headers);
        let response = grpc
            .oneshot(Request::from_parts(parts, body))
            .instrument(span);
        let response = match deadline {
            None => response.await?,
            Some(deadline) => match tokio::time::timeout(deadline, response).await {
                Ok(response) => response?,
                Err(_) => {
                    return Ok(Status::deadline_exceeded("grpc-timeout expired").into_http());
                }
            },
        };
        Ok(response.map(Body::new))
    }
}

/// Serve `services` over TLS on `listener` until `shutdown` is cancelled.
///
/// Every accepted connection disables Nagle, completes its handshake on its
/// own task within [`HANDSHAKE_TIMEOUT`], and is served as HTTP/1.1 or
/// HTTP/2 with the public gRPC listener's flow-control windows. Cancellation
/// closes the socket at once, finishes in-flight requests on open
/// connections, and returns once every connection has ended. The returned
/// future owns every connection task: dropping it, as the supervisor does
/// when the drain deadline expires, aborts the connections still open.
///
/// # Errors
/// Returns the listener's IO error when its local address cannot be read.
pub async fn serve_tls(
    services: PublicServices,
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    serve_tls_with_dispatch(services, None, listener, tls, shutdown).await
}

/// Serve `services` over TLS on `listener` with an optional synchronous
/// [`PublicDispatch`] hook evaluated before HTTP and gRPC dispatch.
///
/// When `dispatch` is `Some`, each request borrows only its method, URI, and
/// headers before either returning a complete response or delegating the
/// original request and socket context to [`PublicServices::call`].
///
/// # Errors
/// Returns the listener's IO error when its local address cannot be read.
pub(crate) async fn serve_tls_with_dispatch(
    services: PublicServices,
    dispatch: Option<PublicDispatch>,
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let local = listener.local_addr()?;
    let acceptor = TlsAcceptor::from(tls);
    let mut builder = Builder::new(TokioExecutor::new());
    builder.http1().timer(TokioTimer::new());
    builder
        .http2()
        .timer(TokioTimer::new())
        .initial_connection_window_size(CONNECTION_WINDOW_BYTES)
        .initial_stream_window_size(STREAM_WINDOW_BYTES)
        .max_frame_size(MAX_FRAME_BYTES);
    let builder = Arc::new(builder);
    let mut connections = JoinSet::new();
    loop {
        let (stream, remote) = tokio::select! {
            () = shutdown.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(error) => {
                    accept_failed(&error).await;
                    continue;
                }
            },
        };
        if let Err(error) = stream.set_nodelay(true) {
            tracing::warn!(%error, "could not disable Nagle on an accepted connection");
        }
        let acceptor = acceptor.clone();
        let builder = Arc::clone(&builder);
        let services = services.clone();
        let shutdown = shutdown.clone();
        connections.spawn(async move {
            let handshake = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream));
            let tls = tokio::select! {
                () = shutdown.cancelled() => return,
                handshake = handshake => match handshake {
                    Ok(Ok(tls)) => tls,
                    Ok(Err(error)) => {
                        tracing::debug!(%error, %remote, "TLS handshake refused");
                        return;
                    }
                    Err(_) => {
                        tracing::debug!(%remote, "TLS handshake timed out");
                        return;
                    }
                },
            };
            let service = hyper::service::service_fn(move |request: Request<Incoming>| {
                let services = services.clone();
                async move {
                    if let Some(decide) = dispatch {
                        let outcome = {
                            #[cfg(any(test, feature = "test-support"))]
                            let _span = tracing::info_span!(PUBLIC_DISPATCH_SPAN).entered();
                            decide(request.method(), request.uri(), request.headers())
                        };
                        if let ControlFlow::Break(response) = outcome {
                            return Ok(response);
                        }
                    }
                    services.call(request, local, remote).await
                }
            });
            let connection = builder.serve_connection_with_upgrades(TokioIo::new(tls), service);
            tokio::pin!(connection);
            let served = tokio::select! {
                served = connection.as_mut() => served,
                () = shutdown.cancelled() => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(error) = served {
                tracing::debug!(%error, %remote, "TLS connection ended with an error");
            }
        });
    }
    drop(listener);
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// Recover from one failed accept, as `axum::serve` does.
///
/// A connection the peer abandoned before it was accepted is skipped at once;
/// any other failure, such as file-descriptor exhaustion, is logged and
/// retried after a second so the loop does not spin.
async fn accept_failed(error: &std::io::Error) {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(%error, "native TLS listener failed to accept a connection");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::time::Duration;

    use axum::Router;
    use axum::http::{HeaderMap, Request, Version};
    use axum::routing::{get, post};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;
    use wyrd_tonic::tonic::service::Routes;

    use super::{
        PUBLIC_DISPATCH_SPAN, PublicDispatch, PublicServices, grpc_timeout, is_grpc,
        load_public_tls, serve_tls, serve_tls_with_dispatch,
    };

    /// A native TLS listener on loopback serving `services` (with an optional
    /// [`PublicDispatch`] hook) from a fresh self-signed `localhost` identity.
    ///
    /// Returns the serving future, its shutdown token, a client that trusts
    /// only that identity, and the listener's base URL.
    ///
    /// # Panics
    /// Panics when the identity, listener or client cannot be built.
    async fn tls_listener_with_dispatch(
        services: PublicServices,
        dispatch: Option<PublicDispatch>,
    ) -> (
        impl Future<Output = std::io::Result<()>>,
        CancellationToken,
        reqwest::Client,
        String,
    ) {
        wyrd_tls::install_crypto_provider().expect("crypto provider installs");
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("identity generates");
        let dir = tempfile::tempdir().expect("scratch dir");
        std::fs::write(dir.path().join("tls.crt"), identity.cert.pem()).expect("tls.crt");
        std::fs::write(
            dir.path().join("tls.key"),
            identity.signing_key.serialize_pem(),
        )
        .expect("tls.key");
        let tls = load_public_tls(dir.path()).expect("identity loads");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let client = reqwest::Client::builder()
            .tls_certs_only([
                reqwest::Certificate::from_pem(identity.cert.pem().as_bytes()).expect("trust root"),
            ])
            .resolve("localhost", addr)
            .build()
            .expect("client");
        let shutdown = CancellationToken::new();
        let serve_shutdown = shutdown.clone();
        let serve = async move {
            match dispatch {
                Some(dispatch) => {
                    serve_tls_with_dispatch(services, Some(dispatch), listener, tls, serve_shutdown)
                        .await
                }
                None => serve_tls(services, listener, tls, serve_shutdown).await,
            }
        };
        (
            serve,
            shutdown,
            client,
            format!("https://localhost:{}", addr.port()),
        )
    }

    /// A native TLS listener on loopback serving `services` with default dispatch.
    ///
    /// # Panics
    /// Panics when the identity, listener, or client cannot be built.
    async fn tls_listener(
        services: PublicServices,
    ) -> (
        impl Future<Output = std::io::Result<()>>,
        CancellationToken,
        reqwest::Client,
        String,
    ) {
        tls_listener_with_dispatch(services, None).await
    }

    /// A route whose handler cancels `entered` once running, then never
    /// answers; `released` is cancelled when its work is dropped.
    fn stalled(entered: &CancellationToken, released: &CancellationToken) -> Router {
        let (entered, released) = (entered.clone(), released.clone());
        let handler = move || {
            let guard = released.clone().drop_guard();
            entered.cancel();
            async move {
                let _guard = guard;
                std::future::pending::<()>().await;
            }
        };
        Router::new()
            .route("/stall", get(handler.clone()))
            .route("/test.Stall/Call", post(handler))
    }

    /// `grpc-timeout` reads as tonic reads it; anything else declares no
    /// deadline.
    ///
    /// # Panics
    /// Panics when a header value is read differently.
    #[test]
    fn grpc_timeout_reads_the_declared_deadline() {
        let read = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("grpc-timeout", value.parse().expect("header value"));
            grpc_timeout(&headers)
        };
        assert_eq!(read("2H"), Some(Duration::from_secs(7200)));
        assert_eq!(read("3M"), Some(Duration::from_secs(180)));
        assert_eq!(read("99999999S"), Some(Duration::from_secs(99_999_999)));
        assert_eq!(read("250m"), Some(Duration::from_millis(250)));
        assert_eq!(read("7u"), Some(Duration::from_micros(7)));
        assert_eq!(read("9n"), Some(Duration::from_nanos(9)));
        for malformed in ["", "m", "100", "100x", "-1S", "123456789S"] {
            assert_eq!(read(malformed), None, "{malformed:?}");
        }
        assert_eq!(grpc_timeout(&HeaderMap::new()), None);
    }

    /// A gRPC call stalled past its `grpc-timeout` over native TLS is
    /// answered `DEADLINE_EXCEEDED` and its handler work is dropped.
    ///
    /// # Panics
    /// Panics when the call outlives its deadline or keeps its handler.
    #[tokio::test]
    async fn grpc_deadline_ends_a_stalled_call() {
        let (entered, released) = (CancellationToken::new(), CancellationToken::new());
        let (serve, shutdown, client, base) = tls_listener(PublicServices {
            http: Router::new(),
            grpc: Some(Routes::from(stalled(&entered, &released))),
            tenant_spans: None,
        })
        .await;
        let serving = tokio::spawn(serve);
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            client
                .post(format!("{base}/test.Stall/Call"))
                .header("content-type", "application/grpc")
                .header("te", "trailers")
                .header("grpc-timeout", "200m")
                .body(vec![0_u8; 5])
                .send(),
        )
        .await
        .expect("the stalled call outlived its deadline")
        .expect("the call is answered");
        assert_eq!(response.version(), reqwest::Version::HTTP_2);
        assert_eq!(
            response
                .headers()
                .get("grpc-status")
                .map(axum::http::HeaderValue::as_bytes),
            Some(b"4".as_slice()),
            "the call ends DEADLINE_EXCEEDED"
        );
        assert!(entered.is_cancelled(), "the handler ran");
        tokio::time::timeout(Duration::from_secs(5), released.cancelled())
            .await
            .expect("the expired call's handler work is dropped");
        shutdown.cancel();
        serving.await.expect("listener task").expect("listener");
    }

    /// Dropping the listener when the drain deadline expires aborts a
    /// connection whose request never finishes.
    ///
    /// # Panics
    /// Panics when the drain ends early or the stalled request survives it.
    #[tokio::test]
    async fn drain_deadline_aborts_stalled_connections() {
        let (entered, released) = (CancellationToken::new(), CancellationToken::new());
        let (serve, shutdown, client, base) = tls_listener(PublicServices {
            http: stalled(&entered, &released),
            grpc: None,
            tenant_spans: None,
        })
        .await;
        let mut serve = Box::pin(serve);
        let request = tokio::spawn(async move { client.get(format!("{base}/stall")).send().await });
        tokio::select! {
            served = &mut serve => panic!("the listener ended early: {served:?}"),
            () = entered.cancelled() => {}
        }
        shutdown.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut serve)
                .await
                .is_err(),
            "the drain finished while a request was still open"
        );
        drop(serve);
        tokio::time::timeout(Duration::from_secs(5), released.cancelled())
            .await
            .expect("the stalled connection outlived its listener");
        let closed = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .expect("the client saw its connection close")
            .expect("request task");
        assert!(closed.is_err(), "the stalled request was answered");
    }

    /// Only HTTP/2 with a gRPC content type reaches the gRPC routes.
    ///
    /// # Panics
    /// Panics when a request is classified differently.
    #[test]
    fn only_http2_grpc_content_types_reach_grpc() {
        let request = |version, content_type: Option<&str>| {
            let mut builder = Request::builder().version(version);
            if let Some(content_type) = content_type {
                builder = builder.header("content-type", content_type);
            }
            builder.body(()).expect("request builds")
        };
        for grpc in [
            "application/grpc",
            "application/grpc+proto",
            "application/grpc;charset=utf-8",
        ] {
            assert!(is_grpc(&request(Version::HTTP_2, Some(grpc))), "{grpc}");
            assert!(!is_grpc(&request(Version::HTTP_11, Some(grpc))), "{grpc}");
        }
        for other in [
            None,
            Some("application/json"),
            Some("application/grpc-web"),
            Some("application/grpcx"),
        ] {
            assert!(!is_grpc(&request(Version::HTTP_2, other)), "{other:?}");
        }
    }

    /// A `ControlFlow::Break` response from [`PublicDispatch`] completes the
    /// request before entering either the HTTP router or the gRPC routes,
    /// including for HTTP/2 `application/grpc` requests.
    ///
    /// # Panics
    /// Panics when either backend stack is entered or the response mismatches.
    #[tokio::test]
    async fn public_dispatch_break_bypasses_http_and_grpc_stacks() {
        use std::ops::ControlFlow;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::body::Body;
        use axum::http::{Response, StatusCode};

        let http_hits = Arc::new(AtomicUsize::new(0));
        let grpc_hits = Arc::new(AtomicUsize::new(0));
        let http_router = {
            let hits = Arc::clone(&http_hits);
            Router::new().fallback(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            })
        };
        let grpc_router = {
            let hits = Arc::clone(&grpc_hits);
            Router::new().fallback(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            })
        };

        let dispatch: PublicDispatch = |method, uri, _headers| {
            if uri.path().starts_with("/intercept") {
                let response = Response::builder()
                    .status(StatusCode::IM_A_TEAPOT)
                    .header("x-intercepted-method", method.as_str())
                    .body(Body::from("handled-early"))
                    .expect("response builds");
                return ControlFlow::Break(response);
            }
            ControlFlow::Continue(())
        };

        let (serve, shutdown, client, base) = tls_listener_with_dispatch(
            PublicServices {
                http: http_router,
                grpc: Some(Routes::from(grpc_router)),
                tenant_spans: None,
            },
            Some(dispatch),
        )
        .await;
        let serving = tokio::spawn(serve);

        // Intercepted HTTP request never enters HTTP or gRPC.
        let http_resp = client
            .get(format!("{base}/intercept/page"))
            .send()
            .await
            .expect("HTTP request completes");
        assert_eq!(http_resp.status(), StatusCode::IM_A_TEAPOT);
        assert_eq!(
            http_resp
                .headers()
                .get("x-intercepted-method")
                .map(axum::http::HeaderValue::as_bytes),
            Some(b"GET".as_slice())
        );
        assert_eq!(http_resp.text().await.expect("body"), "handled-early");

        // Intercepted HTTP/2 gRPC request never enters gRPC or HTTP.
        let grpc_resp = client
            .post(format!("{base}/intercept.Service/Call"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(vec![0_u8; 5])
            .send()
            .await
            .expect("gRPC request completes");
        assert_eq!(grpc_resp.version(), reqwest::Version::HTTP_2);
        assert_eq!(grpc_resp.status(), StatusCode::IM_A_TEAPOT);
        assert_eq!(grpc_resp.text().await.expect("body"), "handled-early");

        assert_eq!(http_hits.load(Ordering::Relaxed), 0);
        assert_eq!(grpc_hits.load(Ordering::Relaxed), 0);

        shutdown.cancel();
        serving.await.expect("listener task").expect("listener");
    }

    /// `ControlFlow::Continue(())` delegates unchanged to HTTP and gRPC,
    /// preserving request body, exact non-reversed socket context
    /// (`ConnectInfo` / `TcpConnectInfo`), status code, and incremental
    /// streaming without full-response buffering.
    ///
    /// # Panics
    /// Panics when body, socket context, status, or incremental streaming degrades.
    #[tokio::test]
    async fn public_dispatch_continue_preserves_body_socket_context_status_and_streams() {
        use std::net::SocketAddr;
        use std::ops::ControlFlow;
        use std::sync::{Arc, Mutex};

        use axum::body::Body;
        use axum::extract::{ConnectInfo, Extension};
        use axum::http::{Response, StatusCode};
        use bytes::Bytes;
        use tokio::net::TcpStream;
        use tokio::sync::Notify;
        use wyrd_tonic::tonic::transport::server::TcpConnectInfo;

        let release_second_chunk = Arc::new(Notify::new());
        let stream_gate = Arc::clone(&release_second_chunk);

        let http_router = Router::new()
            .route(
                "/echo",
                post(
                    |ConnectInfo(peer): ConnectInfo<SocketAddr>, body: Bytes| async move {
                        Response::builder()
                            .status(StatusCode::CREATED)
                            .header("x-peer-addr", peer.to_string())
                            .body(Body::from(body))
                            .expect("echo response")
                    },
                ),
            )
            .route(
                "/stream",
                get(move || {
                    let gate = Arc::clone(&stream_gate);
                    async move {
                        let body = Body::from_stream(futures_util::stream::unfold(
                            (0_u8, gate),
                            |(step, gate)| async move {
                                match step {
                                    0 => Some((
                                        Ok::<_, std::io::Error>(Bytes::from_static(b"chunk-1:")),
                                        (1, gate),
                                    )),
                                    1 => {
                                        gate.notified().await;
                                        Some((
                                            Ok::<_, std::io::Error>(Bytes::from_static(b"chunk-2")),
                                            (2, gate),
                                        ))
                                    }
                                    _ => None,
                                }
                            },
                        ));
                        Response::builder()
                            .status(StatusCode::ACCEPTED)
                            .body(body)
                            .expect("stream response")
                    }
                }),
            );

        let grpc_router = Router::new().route(
            "/test.Echo/Call",
            post(
                |Extension(info): Extension<TcpConnectInfo>, body: Bytes| async move {
                    let local = info
                        .local_addr
                        .map_or_else(|| "missing".to_owned(), |addr| addr.to_string());
                    let remote = info
                        .remote_addr
                        .map_or_else(|| "missing".to_owned(), |addr| addr.to_string());
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/grpc")
                        .header("grpc-status", "0")
                        .header("x-local-addr", local)
                        .header("x-remote-addr", remote)
                        .body(Body::from(body))
                        .expect("grpc echo response")
                },
            ),
        );

        let dispatch: PublicDispatch = |_, _, _| ControlFlow::Continue(());

        wyrd_tls::install_crypto_provider().expect("crypto provider installs");
        let identity = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("identity generates");
        let dir = tempfile::tempdir().expect("scratch dir");
        std::fs::write(dir.path().join("tls.crt"), identity.cert.pem()).expect("tls.crt");
        std::fs::write(
            dir.path().join("tls.key"),
            identity.signing_key.serialize_pem(),
        )
        .expect("tls.key");
        let tls = load_public_tls(dir.path()).expect("identity loads");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let server_addr = listener.local_addr().expect("local addr");

        // Transparent TCP relay records the exact (peer, local) socket pair
        // accepted by the TLS listener for every connection.
        let relay = TcpListener::bind("127.0.0.1:0").await.expect("relay bind");
        let relay_addr = relay.local_addr().expect("relay addr");
        let last_endpoints: Arc<Mutex<Option<(SocketAddr, SocketAddr)>>> =
            Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&last_endpoints);
        let relay_shutdown = CancellationToken::new();
        let relay_cancel = relay_shutdown.clone();
        let relay_task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = relay_cancel.cancelled() => break,
                    res = relay.accept() => res,
                };
                let Ok((mut inbound, _)) = accepted else {
                    break;
                };
                let Ok(mut upstream) = TcpStream::connect(server_addr).await else {
                    break;
                };
                let peer = upstream.local_addr().expect("upstream local addr");
                let local = upstream.peer_addr().expect("upstream peer addr");
                *recorded.lock().expect("endpoint lock") = Some((peer, local));
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut upstream).await;
                });
            }
        });

        let client = reqwest::Client::builder()
            .tls_certs_only([
                reqwest::Certificate::from_pem(identity.cert.pem().as_bytes()).expect("trust root"),
            ])
            .pool_max_idle_per_host(0)
            .resolve("localhost", relay_addr)
            .build()
            .expect("client");
        let base = format!("https://localhost:{}", relay_addr.port());

        let shutdown = CancellationToken::new();
        let serving = tokio::spawn(serve_tls_with_dispatch(
            PublicServices {
                http: http_router,
                grpc: Some(Routes::from(grpc_router)),
                tenant_spans: None,
            },
            Some(dispatch),
            listener,
            tls,
            shutdown.clone(),
        ));

        // HTTP POST body, status, and exact ConnectInfo peer address preserved.
        let echo = client
            .post(format!("{base}/echo"))
            .body("payload-bytes-123")
            .send()
            .await
            .expect("echo request");
        let (expected_peer, expected_local) = last_endpoints
            .lock()
            .expect("endpoint lock")
            .expect("relay recorded HTTP socket pair");
        assert_ne!(expected_peer, expected_local);
        assert_eq!(expected_local, server_addr);
        assert_eq!(echo.status(), StatusCode::CREATED);
        assert_eq!(
            echo.headers()
                .get("x-peer-addr")
                .and_then(|v| v.to_str().ok()),
            Some(expected_peer.to_string().as_str())
        );
        assert_eq!(echo.text().await.expect("echo body"), "payload-bytes-123");

        // HTTP streamed response delivers chunk 1 before chunk 2 is unlocked,
        // proving incremental streaming rather than full-response buffering.
        let mut streamed = client
            .get(format!("{base}/stream"))
            .send()
            .await
            .expect("stream request");
        assert_eq!(streamed.status(), StatusCode::ACCEPTED);
        let first = tokio::time::timeout(Duration::from_secs(5), streamed.chunk())
            .await
            .expect("chunk 1 must arrive without waiting for chunk 2")
            .expect("chunk 1 read")
            .expect("chunk 1 bytes");
        assert_eq!(first, Bytes::from_static(b"chunk-1:"));
        release_second_chunk.notify_one();
        let mut rest = Vec::new();
        while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), streamed.chunk())
            .await
            .expect("remaining chunks arrive once unlocked")
            .expect("remaining chunk read")
        {
            rest.extend_from_slice(&chunk);
        }
        assert_eq!(rest, b"chunk-2");

        // Native gRPC over HTTP/2 preserves exact non-reversed TcpConnectInfo
        // local and remote endpoints and request body.
        let grpc_payload = vec![0_u8, 0, 0, 0, 3, b'a', b'b', b'c'];
        let grpc = client
            .post(format!("{base}/test.Echo/Call"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(grpc_payload.clone())
            .send()
            .await
            .expect("grpc request");
        let (grpc_peer, grpc_local) = last_endpoints
            .lock()
            .expect("endpoint lock")
            .expect("relay recorded gRPC socket pair");
        assert_ne!(grpc_peer, grpc_local);
        assert_eq!(grpc_local, server_addr);
        assert_eq!(grpc.version(), reqwest::Version::HTTP_2);
        assert_eq!(
            grpc.headers()
                .get("x-local-addr")
                .and_then(|v| v.to_str().ok()),
            Some(grpc_local.to_string().as_str())
        );
        assert_eq!(
            grpc.headers()
                .get("x-remote-addr")
                .and_then(|v| v.to_str().ok()),
            Some(grpc_peer.to_string().as_str())
        );
        assert_eq!(grpc.bytes().await.expect("grpc body"), grpc_payload);

        relay_shutdown.cancel();
        let _ = relay_task.await;
        shutdown.cancel();
        serving.await.expect("listener task").expect("listener");
    }

    /// `PUBLIC_DISPATCH_SPAN` wraps [`PublicDispatch`] from entry to response
    /// or delegation and ends strictly before delegated app work executes,
    /// allowing `StatementCapture` to observe dispatch-phase work without
    /// attributing app-handler work.
    ///
    /// # Panics
    /// Panics when dispatch-phase events are missed or app-handler events leak
    /// into `PUBLIC_DISPATCH_SPAN`.
    #[tokio::test]
    async fn public_dispatch_span_scopes_only_dispatch_before_app_work() {
        use std::ops::ControlFlow;

        use axum::body::Body;
        use axum::http::{Response, StatusCode};
        use wyrd_dev_fixtures::statements::StatementCapture;

        let capture = StatementCapture::installed(&[PUBLIC_DISPATCH_SPAN]);

        let http_router = Router::new().route(
            "/app",
            get(|| async {
                tracing::event!(
                    target: "sqlx::query",
                    tracing::Level::INFO,
                    summary = "SELECT 'app_handler_work'",
                    db.statement = "SELECT 'app_handler_work'"
                );
                StatusCode::OK
            }),
        );

        let dispatch: PublicDispatch = |_method, uri, _headers| {
            if uri.path() == "/early-probe" {
                tracing::event!(
                    target: "sqlx::query",
                    tracing::Level::INFO,
                    summary = "SELECT 'dispatch_break_work'",
                    db.statement = "SELECT 'dispatch_break_work'"
                );
                return ControlFlow::Break(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from("early"))
                        .expect("response"),
                );
            }
            ControlFlow::Continue(())
        };

        let (serve, shutdown, client, base) = tls_listener_with_dispatch(
            PublicServices {
                http: http_router,
                grpc: None,
                tenant_spans: None,
            },
            Some(dispatch),
        )
        .await;
        let serving = tokio::spawn(serve);

        // 1. Work inside `Break` dispatch is observed under PUBLIC_DISPATCH_SPAN.
        capture.take();
        let early = client
            .get(format!("{base}/early-probe"))
            .send()
            .await
            .expect("early request");
        assert_eq!(early.status(), StatusCode::OK);
        let early_sql = capture.take();
        assert_eq!(early_sql.len(), 1, "dispatch-phase work must be captured");
        assert_eq!(early_sql[0].0, PUBLIC_DISPATCH_SPAN);
        assert!(early_sql[0].1.contains("dispatch_break_work"));

        // 2. Work inside delegated app handler runs AFTER PUBLIC_DISPATCH_SPAN ends.
        let app = client
            .get(format!("{base}/app"))
            .send()
            .await
            .expect("app request");
        assert_eq!(app.status(), StatusCode::OK);
        let app_sql = capture.take();
        assert!(
            app_sql.is_empty(),
            "delegated app work must not be attributed to PUBLIC_DISPATCH_SPAN: {app_sql:?}"
        );

        shutdown.cancel();
        serving.await.expect("listener task").expect("listener");
    }
}
