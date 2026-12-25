//! Shared fixtures and helpers used across multiple server journey test
//! binaries (`server_transport`, `server_platform`, `server_verification`,
//! `server_registry`).
//!
//! Keeping cross-binary test helpers here preserves a single canonical owner
//! without duplicating fixture setup across capability test targets.

pub mod github_pr;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::Utc;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::time::sleep;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_client::transport::http::HttpTransport;
use wyrd_runtime::permission::PermissionSet;
use wyrd_runtime::resources::ProcessResources;
use wyrd_runtime::{Permission, Principal, PrincipalKind};
use wyrd_server_auth::Caller;
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::workspace::Workspaces;
use wyrd_spec::auth::{PrincipalId, Sha256Hex};
use wyrd_spec::ids::{CardUid, DataTenantId};
use wyrd_spec::request_id::RequestId;

use crate::human_login::FIXTURE_TENANT_SLUG;
use crate::{Bootstrap, StatementCapture, WyrdTestServer, built_wyrd_server_bin};

/// The prewarmed `wyrd-server` worker binary built by the repository build
/// lane, launched once to completion before its path is first returned.
///
/// # Panics
/// Panics when `wyrd-server` is missing from the active profile directory or
/// fails to launch.
#[must_use]
pub fn worker() -> PathBuf {
    static WORKER: OnceLock<PathBuf> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let path = built_wyrd_server_bin();
            Command::new(&path)
                .arg("subprocess")
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("the worker binary launches");
            path
        })
        .clone()
}

/// Process resources of `memory` bytes on four CPUs with ample scratch,
/// sampled for pressure as the server samples them, with no parent allocator
/// reading.
///
/// # Panics
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn process(memory: u64) -> ProcessResources {
    let process = ProcessResources::new(
        NonZeroUsize::new(4).expect("4 is non-zero"),
        memory,
        16 << 30,
    );
    let workloads = process.workloads().clone();
    tokio::spawn(async move { workloads.sample_every(|| 0).await });
    process
}

/// Process resources with room for many concurrent operations.
///
/// # Panics
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn roomy() -> ProcessResources {
    process(16 << 30)
}

/// Workspaces under `limits` in the system temporary directory, charged to
/// [`roomy`] process resources.
///
/// # Panics
/// Panics when called outside a Tokio runtime.
#[must_use]
pub fn workspaces(limits: HostedLimits) -> Workspaces {
    Workspaces::new(limits, &roomy(), std::env::temp_dir())
}

/// A fresh user of `tenant` holding exactly `permissions`, whose work Wyrd
/// executes under the accepted authority with a SYSTEM executor.
#[must_use]
pub fn user(tenant: DataTenantId, permissions: impl IntoIterator<Item = Permission>) -> Caller {
    Caller {
        data_tenant_id: tenant,
        principal: Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter(permissions),
        ),
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        executed_by: Some(PrincipalId::new(uuid::Uuid::now_v7())),
    }
}

/// Build a [`WyrdClient`] pointed at `base_url` authenticated with `jwt`.
///
/// # Panics
/// Panics when the client cannot be assembled.
#[must_use]
pub fn client(base_url: &str, jwt: &str) -> WyrdClient {
    let config = ClientConfig {
        http: HttpConfig {
            base_url: base_url.to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(jwt.to_owned())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    WyrdClient::from_parts(auth, transport, config.grpc)
}

/// Send one authenticated JSON request to `server` and decode the JSON body.
///
/// # Panics
/// Panics when the request does not respond or its body is not JSON.
pub async fn send_json(
    server: &WyrdTestServer,
    jwt: &str,
    request: Request<Body>,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body is JSON")
    };
    (status, body)
}

/// Send one authenticated request with optional JSON body and decode its JSON
/// response.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub async fn send_uri(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let payload = if let Some(body) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(body.to_string())
    } else {
        Body::empty()
    };
    let request = builder.body(payload).expect("request builds");
    send_json(server, jwt, request).await
}

/// Plan `bytes` as one verification File as `jwt` of the fixture tenant.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub async fn plan_file(server: &WyrdTestServer, jwt: &str, bytes: &[u8]) -> (StatusCode, Value) {
    plan_file_in(server, FIXTURE_TENANT_SLUG, jwt, bytes).await
}

/// Plan `bytes` as one verification File as `jwt` under `tenant`'s mount.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub async fn plan_file_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let sha256 = Sha256Hex::digest(bytes).to_string();
    let plan = json!({ "files": [{ "sha256": sha256, "size_bytes": bytes.len() }] });
    send_uri(
        server,
        jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/verification/evidence"),
        Some(&plan),
    )
    .await
}

/// Upload `bytes` as one verification File through the shared lifecycle as
/// `jwt` of the fixture tenant: plan, local PUT, and completion. Returns the
/// completed object's recorded storage path.
///
/// # Panics
/// Panics when any step answers other than success.
pub async fn upload_file(server: &WyrdTestServer, jwt: &str, bytes: &[u8]) -> String {
    upload_file_in(server, FIXTURE_TENANT_SLUG, jwt, bytes).await
}

/// Upload `bytes` as [`upload_file`] does, as `jwt` under `tenant`'s mount.
///
/// # Panics
/// Panics when any step answers other than success.
pub async fn upload_file_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    bytes: &[u8],
) -> String {
    let (status, planned) = plan_file_in(server, tenant, jwt, bytes).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let uploads = planned["uploads"].as_array().expect("uploads is a list");
    assert_eq!(uploads.len(), 1, "{planned}");
    let upload_id = uploads[0]["upload_id"]
        .as_str()
        .expect("the upload has an id");

    let put_req = Request::builder()
        .method(Method::PUT)
        .uri(format!(
            "/v1/tenants/{tenant}/cards/upload/local/{upload_id}"
        ))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(bytes.to_vec()))
        .expect("request builds");
    let (status, stored) = send_json(server, jwt, put_req).await;
    assert_eq!(status, StatusCode::OK, "{stored}");

    let complete_body = json!({ "protocol": "single_put", "data": {} });
    let (status, completed) = send_uri(
        server,
        jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/cards/upload/{upload_id}/complete"),
        Some(&complete_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    completed["stored"]["storage_path"]
        .as_str()
        .expect("the completion reports its storage path")
        .to_owned()
}

/// Sum of standalone (non-Bifrost) object bytes currently recorded in
/// `inventory` for `tenant`.
///
/// # Panics
/// Panics when the inventory cannot be read.
pub async fn standalone_now(inventory: &ObjectInventory<'_>, tenant: DataTenantId) -> u64 {
    inventory
        .stored_bytes(tenant, Utc::now())
        .await
        .expect("stored bytes read")
        .into_iter()
        .filter(|(origin, _)| !origin.is_bifrost())
        .map(|(_, bytes)| bytes)
        .sum()
}

/// DELETE standalone File `upload_id` as `jwt`, returning the status and
/// problem body (`Null` on empty success).
///
/// # Panics
/// Panics when the request does not respond or a non-empty body is not JSON.
pub async fn delete_standalone_file(
    server: &WyrdTestServer,
    jwt: &str,
    upload_id: &str,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!(
            "/v1/tenants/test-tenant-1/storage/files/{upload_id}"
        ))
        .body(Body::empty())
        .expect("deletion request builds");
    send_json(server, jwt, request).await
}

/// Sign in a user of the server's tenant holding `roles`.
///
/// # Panics
/// Panics when the bootstrap fails or returns a non-user principal.
pub async fn user_jwt(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(name, roles)
        .await
        .expect("user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    jwt
}

/// Wait until `server`'s object inventory no longer serves `bytes` as a File.
///
/// # Panics
/// Panics when an inventory read fails or the File is still served.
pub async fn wait_file_unserved(server: &WyrdTestServer, bytes: &[u8]) {
    let inventory = ObjectInventory::new(server.state().registry());
    let size = u64::try_from(bytes.len()).expect("size fits");
    for _ in 0..40 {
        server
            .flush_bifrost()
            .await
            .expect("inventory rows publish");
        let served = inventory
            .file_object(server.data_tenant_id(), &Sha256Hex::digest(bytes), size)
            .await
            .expect("inventory reads");
        if served.is_none() {
            return;
        }
        sleep(Duration::from_millis(250)).await;
    }
    panic!("a deleted File is still served from the inventory");
}

/// Poll [`plan_file`] until admission matches `admitted` (`200 OK` vs
/// `429 Too Many Requests`).
///
/// # Panics
/// Panics when a plan answers with another status or admission never changes.
pub async fn plan_until(server: &WyrdTestServer, jwt: &str, bytes: &[u8], admitted: bool) -> Value {
    for _ in 0..120 {
        let (status, body) = plan_file(server, jwt, bytes).await;
        match status {
            StatusCode::OK if admitted => return body,
            StatusCode::TOO_MANY_REQUESTS if !admitted => return body,
            StatusCode::OK | StatusCode::TOO_MANY_REQUESTS => {}
            _ => panic!("a File plan answers {status}: {body}"),
        }
        sleep(Duration::from_millis(250)).await;
    }
    panic!("File admission never became {admitted}");
}

/// Register `submissions` in one request as `jwt` and return each outcome's
/// UID in submission order.
///
/// # Panics
/// Panics when the registration is refused or an outcome carries no UID.
pub async fn register(
    server: &WyrdTestServer,
    jwt: &str,
    idempotency_key: &str,
    submissions: Value,
) -> Vec<CardUid> {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", idempotency_key)
                .body(Body::from(
                    json!({ "submissions": submissions }).to_string(),
                ))
                .expect("request builds"),
        )
        .await
        .expect("registration responds");
    let status = response.status();
    let body: Value = serde_json::from_slice(
        &to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads"),
    )
    .expect("body is JSON");
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["outcomes"]
        .as_array()
        .expect("outcomes is an array")
        .iter()
        .map(|outcome| {
            serde_json::from_value(outcome["card_ref"]["uid"].clone())
                .expect("registration returns each UID")
        })
        .collect()
}

/// Register a Prompt and an Agent `name` at `1.0.0` referencing it as `jwt`,
/// returning the Agent's [`CardUid`].
///
/// # Panics
/// Panics when the registration is refused or returns no UID.
pub async fn register_agent(server: &WyrdTestServer, jwt: &str, name: &str) -> CardUid {
    let prompt = format!("{name}-prompt");
    register(
        server,
        jwt,
        &format!("register-{prompt}"),
        json!([{
            "apiVersion": "wyrd/v1", "kind": "Prompt",
            "metadata": { "name": prompt, "version": "1.0.0" },
            "spec": {
                "provider": "openai", "model": "gpt-test",
                "messages": [{ "role": "user", "content": "Answer." }]
            },
            "artifacts": []
        }]),
    )
    .await;
    register(
        server,
        jwt,
        &format!("register-{name}"),
        json!([{
            "apiVersion": "wyrd/v1", "kind": "Agent",
            "metadata": { "name": name, "version": "1.0.0" },
            "spec": {
                "prompt": { "kind": "Prompt", "name": prompt, "version": "1.0.0" },
                "execution_route": { "kind": "native" }
            },
            "artifacts": []
        }]),
    )
    .await
    .remove(0)
}

/// Real HTTP listener wrapping a [`WyrdTestServer`]'s complete router so tests
/// can observe request paths and hold `/auth/tenant` responses.
pub struct TransportListener {
    /// Bound `http://127.0.0.1:<port>` origin.
    pub origin: String,
    /// Request paths in arrival order, without credentials or query strings.
    pub paths: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// Completion of a held `/auth/tenant` discovery response:
    /// `(status, authenticated, workspace_matches, no_store)`.
    pub responses: tokio::sync::mpsc::UnboundedReceiver<(StatusCode, bool, bool, bool)>,
    /// Release a held `/auth/tenant` discovery reply.
    pub release: Arc<tokio::sync::Notify>,
    /// Signal graceful shutdown.
    stop: tokio_util::sync::CancellationToken,
    /// The actual HTTP server task.
    serving: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TransportListener {
    /// Bind the application's complete router on a fresh loopback origin.
    ///
    /// # Panics
    /// Panics when loopback is unavailable.
    pub async fn start(server: &WyrdTestServer) -> Self {
        Self::observe(server, None).await
    }

    /// Bind the router and hold each `/auth/tenant` response when `expected`
    /// (`(jwt, tenant_slug)`) is supplied, until [`Self::release`] is notified.
    ///
    /// # Panics
    /// Panics if the listener cannot bind.
    pub async fn observe(server: &WyrdTestServer, expected: Option<(&str, &str)>) -> Self {
        use axum::middleware::{Next, from_fn};
        use tokio::net::TcpListener;
        use tokio_util::sync::CancellationToken;
        use tracing::Instrument as _;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (completed, responses) = tokio::sync::mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let expected = expected.map(|(jwt, slug)| (format!("Bearer {jwt}"), slug.to_owned()));
        let router = wyrd_server::build_router(server.state().clone()).layer(from_fn(
            move |request: Request<Body>, next: Next| {
                let tx = tx.clone();
                let completed = completed.clone();
                let gate = gate.clone();
                let expected = expected.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    let span = if path == "/auth/token" {
                        tracing::info_span!("transport.grant")
                    } else if path.ends_with("/cards/inventory") {
                        tracing::info_span!("transport.product")
                    } else {
                        tracing::info_span!("transport.lookup")
                    };
                    let check = expected.filter(|_| path == "/auth/tenant");
                    let authenticated = check.as_ref().is_some_and(|(token, _)| {
                        request
                            .headers()
                            .get("x-wyrd-access-token")
                            .is_some_and(|v| v == token.as_str())
                    });
                    tx.send(path).expect("receiver is live");
                    let response = next.run(request).instrument(span).await;
                    let Some((_, slug)) = check else {
                        return response;
                    };
                    let (parts, body) = response.into_parts();
                    let bytes = to_bytes(body, 1 << 20)
                        .await
                        .expect("bounded identity response");
                    let workspace = serde_json::from_slice::<Value>(&bytes)
                        .is_ok_and(|v| v == json!({ "tenant": slug }));
                    let private = parts
                        .headers
                        .get(header::CACHE_CONTROL)
                        .is_some_and(|v| v == "no-store");
                    completed
                        .send((parts.status, authenticated, workspace, private))
                        .expect("observer");
                    gate.notified().await;
                    axum::response::Response::from_parts(parts, Body::from(bytes))
                }
            },
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let origin = format!("http://{}", listener.local_addr().expect("address"));
        let stop = CancellationToken::new();
        let serving = tokio::spawn(wyrd_server::serve(router.clone(), listener, stop.clone()));
        Self {
            origin,
            paths: rx,
            responses,
            release,
            stop,
            serving,
        }
    }

    /// Stop accepting connections and wait for actual HTTP shutdown.
    ///
    /// # Panics
    /// Panics on listener failure or a stuck drain.
    pub async fn shutdown(self) {
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.serving)
            .await
            .expect("drain deadline")
            .expect("listener task")
            .expect("clean shutdown");
    }
}

/// Measure warm authentication SQL statements on a miss against `listener`.
///
/// # Panics
/// Panics if the control misses the protected fallback or submits analytical
/// work.
pub async fn authentication_cost(
    listener: &mut TransportListener,
    jwt: &str,
    capture: &StatementCapture,
) -> Vec<String> {
    let client = reqwest::Client::new();
    let control = async || {
        let response = client
            .get(format!("{}/v1/transport-control", listener.origin))
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .send()
            .await
            .expect("control");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(capture.take_submissions(), 0);
        capture.take()
    };
    let cold = control().await;
    tracing::debug!(statements = cold.len(), "initial authentication control");
    let warm = control().await;
    for _ in 0..2 {
        assert_eq!(
            listener.paths.try_recv().expect("control"),
            "/v1/transport-control"
        );
    }
    warm.into_iter().map(|(_, sql)| sql).collect()
}
