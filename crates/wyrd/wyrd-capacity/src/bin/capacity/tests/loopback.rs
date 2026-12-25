//! Client transports over a scripted loopback HTTP server.

/// A transport over a local server answering every request `{}`.
///
/// # Panics
/// Panics under the conditions [`serving`] does.
pub(super) async fn answered() -> wyrd_client::transport::HttpTransport {
    serving(|_| true).await
}

/// A transport over a local server answering a request `{}` when
/// `answers` accepts its request line, and a non-retryable 400 problem
/// otherwise. The bearer names its tenant, so the client sends no
/// discovery request of its own.
///
/// # Panics
/// Panics when the local listener cannot bind or report its address, or
/// the client authentication or transport does not build.
pub(super) async fn serving(answers: fn(&str) -> bool) -> wyrd_client::transport::HttpTransport {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = vec![0_u8; 8192];
            let read = socket.read(&mut request).await.unwrap_or(0);
            let line = String::from_utf8_lossy(&request[..read]);
            let response: &[u8] = if answers(line.lines().next().unwrap_or_default()) {
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
            } else {
                b"HTTP/1.1 400 Bad Request\r\ncontent-type: application/problem+json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
            };
            let _ = socket.write_all(response).await;
        }
    });
    let config = wyrd_client::config::ClientConfig {
        tenant: Some("bench".to_owned()),
        ..wyrd_client::config::ClientConfig::default()
    };
    let auth = wyrd_client::auth::AuthMiddleware::new(
        &config,
        wyrd_client::transport::credential::ResolvedCredential::BearerToken(
            "token".to_owned().into(),
        ),
    )
    .expect("auth");
    wyrd_client::transport::HttpTransport::new(
        &wyrd_client::transport::config::HttpConfig {
            base_url: format!("http://{address}"),
            ..wyrd_client::transport::config::HttpConfig::default()
        },
        auth,
    )
    .expect("transport")
}
