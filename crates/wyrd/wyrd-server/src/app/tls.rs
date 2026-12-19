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
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, Response, Version, header};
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
            let service = hyper::service::service_fn(move |request| {
                services.clone().call(request, local, remote)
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

    use super::{PublicServices, grpc_timeout, is_grpc, load_public_tls, serve_tls};

    /// A native TLS listener on loopback serving `services` from a fresh
    /// self-signed `localhost` identity.
    ///
    /// Returns the serving future, its shutdown token, a client that trusts
    /// only that identity, and the listener's base URL.
    ///
    /// # Panics
    /// Panics when the identity, listener or client cannot be built.
    async fn tls_listener(
        services: PublicServices,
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
        let serve = serve_tls(services, listener, tls, shutdown.clone());
        (
            serve,
            shutdown,
            client,
            format!("https://localhost:{}", addr.port()),
        )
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
}
