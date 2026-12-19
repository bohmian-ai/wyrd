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
use axum::http::{Request, Response, Version, header};
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::Instrument as _;
use wyrd_telemetry::TenantSpanSink;
use wyrd_tonic::server::{
    CONNECTION_WINDOW_BYTES, MAX_FRAME_BYTES, STREAM_WINDOW_BYTES, request_span,
};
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
    /// Dropping the returned future, as hyper does when the client goes
    /// away, cancels the handler and drops its response stream.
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
        let response = grpc
            .oneshot(Request::from_parts(parts, body))
            .instrument(span)
            .await?;
        Ok(response.map(Body::new))
    }
}

/// Serve `services` over TLS on `listener` until `shutdown` is cancelled.
///
/// Every accepted connection disables Nagle, completes its handshake on its
/// own task within [`HANDSHAKE_TIMEOUT`], and is served as HTTP/1.1 or
/// HTTP/2 with the public gRPC listener's flow-control windows. Cancellation
/// closes the socket at once, finishes in-flight requests on open
/// connections, and returns once every connection has ended; the caller's
/// drain deadline bounds that wait.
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
    let connections = TaskTracker::new();
    loop {
        let (stream, remote) = tokio::select! {
            () = shutdown.cancelled() => break,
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
    connections.close();
    connections.wait().await;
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
    use axum::http::{Request, Version};

    use super::is_grpc;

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
