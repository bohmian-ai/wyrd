//! Public card-declaration journey through the authenticated HTTP surface.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::AsArray as _;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use base64::Engine;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::storage::ObjectsTable;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::time::sleep;
use tracing::Instrument as _;
use uuid::Uuid;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::bifrost::BifrostOptions;
use wyrd_client::cards::{CardSelector, Cards, ListCardsRequest};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::{GrpcConfig, HttpConfig};
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_client::{Bifrost, WyrdClient};
use wyrd_loader::{build_declaration_input, load};
use wyrd_server_registry::storage::inventory::ObjectInventory;
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_spec::auth::{Sha256Hex, TokenAudience};
use wyrd_spec::envelope::{CardKind, Spec};
use wyrd_spec::ids::{CardName, CardUid, DataTenantId};
use wyrd_spec::reference::{CardRef, InlineableRef};
use wyrd_spec::registry::{CardLifecycleStatus, CardListOrder, DeclarationOutcomeKind};
use wyrd_spec::storage::{ObjectDetail, ObjectState, UploadId};
use wyrd_sql::queries::cards::{get_card_by_uid, lock_version_line};
use wyrd_sql::queries::verification::{InactivityTimeout, binding_activity};
use wyrd_sql::queries::verifier_executions::{
    ScheduleOutcome, ScheduleSkip, VerifierExecutionQueue,
};
use wyrd_storage::settings::{BackendConfig, StorageSettings};
use wyrd_storage::tenant_path;
use wyrd_testing::github::GithubAppMock;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

/// An assertion Verifier spec over one `json` slot.
///
/// It has no `samples` slot, so a schedule cannot activate it, and no
/// drift check, so a bound reaction cannot template `drift.*` fields.
fn assertion_verifier_spec() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
        }]
    })
}

/// A Custom Drift Verifier spec over the `latency_ms` metric samples.
///
/// It needs no fitted baseline, and its one `samples` slot lets a schedule
/// Trigger activate it.
fn latency_drift_spec() -> Value {
    json!({
        "inputs": { "samples": { "type": "samples", "features": ["latency_ms"] } },
        "requirements": [{
            "id": "drift",
            "statement": "The window does not drift.",
            "check": {
                "kind": "drift", "on": "inputs.samples", "method": "Custom",
                "signal": { "kind": "Metric", "name": "latency_ms" },
                "condition": { "kind": "Statistical" },
                "profile": { "kind": "Custom", "metric_name": "latency_ms",
                             "baseline_value": 100.0, "alert_threshold": 10.0 }
            }
        }]
    })
}

/// Seed a dependency row directly so the journey can exercise non-Active states.
///
/// # Panics
/// Panics when the fixture superuser pool cannot open or the dependency row
/// fails to insert.
async fn seed_dependency(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    name: &str,
    status: &str,
) -> CardUid {
    seed_card(
        server,
        tenant,
        "Prompt",
        name,
        json!({ "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] }),
        status,
    )
    .await
}

/// Seed one already-declared Card of any kind for a reference to resolve to.
///
/// Declaration reads a referenced binding target's effective spec out of the
/// registry, so the server-only refusals need real rows rather than siblings in
/// the same request.
///
/// # Panics
/// Panics when the generated UID is invalid, the fixture superuser pool
/// cannot open, or the Card row fails to insert.
async fn seed_card(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    kind: &str,
    name: &str,
    spec: Value,
    status: &str,
) -> CardUid {
    let uid = CardUid::from_uuid(Uuid::now_v7()).expect("test dependency UID is valid");
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let spec_hash = blake3::hash(name.as_bytes()).to_hex().to_string();
    sqlx::query(
        "INSERT INTO wyrd.cards \
            (card_uid, data_tenant_id, kind, name, version, spec, spec_hash, status, sub_principal_id, act_principal_id) \
         VALUES ($1, $2, $3, $4, '1.0.0', $5, $6, $7, '00000000-0000-7000-8000-000000000000', '00000000-0000-7000-8000-000000000000')",
    )
    .bind(uid.as_uuid())
    .bind(tenant.as_uuid())
    .bind(kind)
    .bind(name)
    .bind(spec)
    .bind(spec_hash)
    .bind(status)
    .execute(&pool)
    .await
    .expect("dependency row inserts");
    uid
}

/// Assemble the production HTTP client used by the native registry saga.
fn registry_client(base_url: &str, jwt: &str) -> WyrdClient {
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

/// Decode an HTTP response body as JSON.
async fn response_json(response: axum::http::Response<Body>) -> Value {
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    serde_json::from_slice(&bytes).expect("response body is JSON")
}

/// Read the durable reconciliation status for one Card.
async fn reconciliation_state(server: &WyrdTestServer, card_uid: &CardUid) -> (String, i32) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let state = sqlx::query_as::<_, (String, i32)>(
        "SELECT reconcile_status, reconcile_attempts FROM wyrd.cards WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("reconciliation state reads");
    conn.commit().await.expect("reconciliation read commits");
    state
}

/// Wait for one worker attempt to finish with the expected durable status.
async fn wait_for_reconciliation_state(
    server: &WyrdTestServer,
    card_uid: &CardUid,
    expected_attempts: i32,
    expected_status: &str,
) {
    for _ in 0..100 {
        let (status, attempts) = reconciliation_state(server, card_uid).await;
        if status == expected_status && attempts == expected_attempts {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let (status, attempts) = reconciliation_state(server, card_uid).await;
    panic!(
        "reconciliation did not reach status={expected_status:?}, attempts={expected_attempts}; \
         got status={status:?}, attempts={attempts}"
    );
}

/// Assert a freshly declared heavy Card is not yet due for reconciliation:
/// its first deadline sits past the client's ten-minute presigned upload
/// window, so the reconciler cannot race the client's own completion.
///
/// # Panics
/// Panics when the Card cannot be read or is already due before the window
/// closes.
async fn assert_awaits_client_upload(server: &WyrdTestServer, card_uid: &CardUid) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let (attempts, deferred): (i32, bool) = sqlx::query_as(
        "SELECT reconcile_attempts, \
                reconcile_next_attempt_at > statement_timestamp() + interval '9 minutes' \
           FROM wyrd.cards WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("card reconciliation deadline reads");
    conn.commit().await.expect("deadline read commits");
    assert_eq!(
        attempts, 0,
        "reconciler claimed a Card awaiting its client upload"
    );
    assert!(
        deferred,
        "heavy Card was due before its upload window closed"
    );
}

/// Make a pending reconciliation claim immediately eligible for the next pass.
async fn make_reconciliation_due(server: &WyrdTestServer, card_uid: &CardUid) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.cards SET reconcile_next_attempt_at = now() - interval '1 second' \
         WHERE card_uid = $1 AND reconcile_status = 'pending'",
    )
    .bind(card_uid.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("reconciliation becomes due");
    conn.commit().await.expect("reconciliation update commits");
}

/// Build an authenticated declaration request from a JSON payload and key.
fn request_with_body(idempotency_key: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", idempotency_key)
        .body(Body::from(body.to_string()))
        .expect("registration request builds")
}

/// Build the fixed request used to prove exact idempotent replay.
///
/// # Panics
/// Panics when the static request does not build.
fn declaration_request() -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", "route-journey-001")
        .body(Body::from(
            json!({
                "submissions": [{
                    "apiVersion": "wyrd/v1",
                    "kind": "Prompt",
                    "metadata": {
                        "name": "route-journey",
                        "version": "1.0.0"
                    },
                    "spec": {
                        "provider": "openai",
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "hello"}]
                    },
                    "artifacts": []
                }]
            })
            .to_string(),
        ))
        .expect("registration request builds")
}

/// Build a metadata-only Prompt declaration request.
///
/// # Panics
/// Panics when the request does not build.
fn prompt_declaration_request(name: &str, idempotency_key: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", idempotency_key)
        .body(Body::from(
            json!({
                "submissions": [{
                    "apiVersion": "wyrd/v1",
                    "kind": "Prompt",
                    "metadata": {
                        "name": name,
                        "version": "1.0.0"
                    },
                    "spec": {
                        "provider": "openai",
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": "hello"}]
                    },
                    "artifacts": []
                }]
            })
            .to_string(),
        ))
        .expect("prompt registration request builds")
}

/// Build an Agent declaration request referencing an existing Prompt.
///
/// # Panics
/// Panics when the request does not build.
fn agent_declaration_request(name: &str, child_name: &str, idempotency_key: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", idempotency_key)
        .body(Body::from(
            json!({
                "submissions": [{
                    "apiVersion": "wyrd/v1",
                    "kind": "Agent",
                    "metadata": {
                        "name": name,
                        "version": "1.0.0"
                    },
                    "spec": {
                        "prompt": {
                            "kind": "Prompt",
                            "name": child_name,
                            "version": "1.0.0"
                        }, "execution_route": {"kind": "native"}
                    },
                    "artifacts": []
                }]
            })
            .to_string(),
        ))
        .expect("agent registration request builds")
}

/// Build a leaf-to-root Prompt, Agent, and Service composite request.
fn three_card_composite_request(idempotency_key: &str) -> Request<Body> {
    request_with_body(
        idempotency_key,
        json!({ "submissions": [
            {
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": { "name": "composite-service", "version": "1.0.0" },
                "spec": { "components": [{
                    "alias": "agent",
                    "ref": { "sibling": { "kind": "Agent", "name": "composite-agent", "version": "1.0.0" } }
                }] },
                "artifacts": []
            },
            {
                "apiVersion": "wyrd/v1", "kind": "Agent",
                "metadata": { "name": "composite-agent", "version": "1.0.0" },
                "spec": { "prompt": {
                    "sibling": { "kind": "Prompt", "name": "composite-prompt", "version": "1.0.0" }
                }, "execution_route": {"kind": "native"} },
                "artifacts": []
            },
            {
                "apiVersion": "wyrd/v1", "kind": "Prompt",
                "metadata": { "name": "composite-prompt", "version": "1.0.0" },
                "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                "artifacts": []
            }
        ] }),
    )
}

/// Build the same three-card graph in a different authored wire order.
fn permuted_three_card_composite_request(idempotency_key: &str) -> Request<Body> {
    request_with_body(
        idempotency_key,
        json!({ "submissions": [
            {
                "apiVersion": "wyrd/v1", "kind": "Prompt",
                "metadata": { "name": "composite-prompt", "version": "1.0.0" },
                "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                "artifacts": []
            },
            {
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": { "name": "composite-service", "version": "1.0.0" },
                "spec": { "components": [{
                    "alias": "agent",
                    "ref": { "sibling": { "kind": "Agent", "name": "composite-agent", "version": "1.0.0" } }
                }] },
                "artifacts": []
            },
            {
                "apiVersion": "wyrd/v1", "kind": "Agent",
                "metadata": { "name": "composite-agent", "version": "1.0.0" },
                "spec": { "prompt": {
                    "sibling": { "kind": "Prompt", "name": "composite-prompt", "version": "1.0.0" }
                }, "execution_route": {"kind": "native"} },
                "artifacts": []
            }
        ] }),
    )
}

/// Build one artifact-bearing card declaration request.
fn heavy_declaration_request(idempotency_key: &str) -> Request<Body> {
    request_with_body(
        idempotency_key,
        json!({ "submissions": [{
            "apiVersion": "wyrd/v1", "kind": "Prompt",
            "metadata": { "name": "heavy-prompt", "version": "1.0.0" },
            "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
            "artifacts": [{
                "relative_path": "prompt.txt",
                "sha256": "ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs=",
                "size_bytes": 1,
                "content_type": "text/plain"
            }]
        }] }),
    )
}

#[tokio::test(flavor = "current_thread")]
/// The native registry saga returns only a final Active receipt.
///
/// A Prompt with one artifact declares through `Cards` over a bearer JWT
/// against local storage; connecting performs no exchange or dial. The
/// declared Card then reads back through `get`, `list`, `resolve_latest`,
/// and `load`, and Postgres holds it Active with a verified artifact
/// manifest.
///
/// # Panics
/// Panics when a workspace, Card file, loader, declaration input, server,
/// bootstrap, handle, declaration, read, load, tenant connection, SQL query,
/// or commit fails; when bootstrap returns a non-user principal; or when an
/// assertion fails: the receipt is not one Active declared outcome with a
/// blob URI and matching root UID, a read names another Card, the loaded
/// artifact bytes differ, or the stored Card is not Active with a blob URI
/// and verified manifest.
async fn client_declaration_saga_returns_active_receipt() {
    let temp = tempfile::tempdir().expect("loader workspace creates");
    let prompt_path = temp.path().join("client-prompt.yaml");
    let artifact = b"native registry artifact";
    std::fs::write(temp.path().join("prompt.txt"), artifact).expect("artifact writes");
    let digest = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(artifact));
    std::fs::write(
        &prompt_path,
        format!(
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: client-prompt\n  version: 1.0.0\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\nartifacts:\n  - relative_path: prompt.txt\n    sha256: {digest}\n    size_bytes: {}\n    content_type: text/plain\n",
            artifact.len()
        ),
    )
    .expect("prompt card writes");
    let input = build_declaration_input(load(&prompt_path).expect("loader tree builds"))
        .expect("registration input builds");

    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-native-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let cards = Cards::connect_with(&registry_client(
        server.base_url().expect("bound server has a base URL"),
        &jwt,
    ))
    .await
    .expect("handle connects");

    let receipt = cards
        .declare(&input)
        .await
        .expect("native registration saga succeeds");
    assert_eq!(receipt.outcomes.len(), 1);
    assert_eq!(receipt.outcomes[0].status, CardLifecycleStatus::Active);
    assert_eq!(
        receipt.outcomes[0].outcome,
        DeclarationOutcomeKind::Declared
    );
    assert!(receipt.outcomes[0].card_blob_uri.is_some());
    assert_eq!(receipt.root.uid, receipt.outcomes[0].card_ref.uid);

    let card_uid = receipt.outcomes[0]
        .card_ref
        .uid
        .clone()
        .expect("artifact receipt contains a Card UID");
    let selected = cards
        .get(CardSelector::uid(CardKind::Prompt, card_uid.clone()))
        .await
        .expect("public Cards get reads the registered card");
    assert_eq!(selected.metadata.uid, Some(card_uid.clone()));

    let listed = cards
        .list(ListCardsRequest {
            kind: Some(CardKind::Prompt),
            name: Some(CardName::new("client-prompt").expect("test name is valid")),
            version_range: None,
            status: Some(CardLifecycleStatus::Active),
            filter: None,
            include_prerelease: false,
            limit: None,
            cursor: None,
            order: None,
        })
        .await
        .expect("public Cards list reads the registered card");
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].card_uid, card_uid);

    let latest = cards
        .resolve_latest(
            CardKind::Prompt,
            CardName::new("client-prompt").expect("test name is valid"),
        )
        .await
        .expect("public Cards latest resolves the registered card");
    assert_eq!(latest.uid, Some(card_uid.clone()));

    let load_destination = tempfile::tempdir().expect("artifact destination creates");
    cards
        .download_artifacts_to(&card_uid, load_destination.path())
        .await
        .expect("Cards downloads the declared artifact");
    assert_eq!(
        tokio::fs::read(load_destination.path().join("prompt.txt"))
            .await
            .expect("loaded artifact reads"),
        artifact
    );

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let stored = get_card_by_uid(&mut conn, &card_uid)
        .await
        .expect("artifact card loads");
    assert_eq!(stored.status, wyrd_sql::CardStatus::Active);
    assert!(stored.card_blob_uri.is_some());
    let manifest_status: String = sqlx::query_scalar(
        "SELECT upload_status FROM wyrd.card_artifact_manifest WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("artifact manifest loads");
    assert_eq!(manifest_status, "verified");
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

/// A Card family's versions list highest SemVer precedence first through
/// the public client and HTTP query: multi-digit numbers and numeric
/// prerelease identifiers in precedence order, pages continuing from their
/// cursor, a registration cursor refused, and version order without a
/// family name refused.
///
/// # Panics
/// Panics when the server cannot start, seeding fails or a listing answers
/// otherwise.
#[tokio::test(flavor = "current_thread")]
async fn family_versions_list_by_semver_precedence_through_the_public_client() {
    let server = WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-version-reader", &["editor"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    for version in [
        "1.0.0",
        "1.10.0",
        "1.2.0",
        "1.10.0-rc.1",
        "1.10.0-rc.10",
        "1.10.0-rc.2",
    ] {
        sqlx::query(
            "INSERT INTO wyrd.cards \
                (card_uid, data_tenant_id, kind, name, version, spec, spec_hash, status, \
                 sub_principal_id, act_principal_id) \
             VALUES ($1, $2, 'Prompt', 'versions', $3, '{}', 'h', 'active', $1, $1)",
        )
        .bind(Uuid::now_v7())
        .bind(server.data_tenant_id().as_uuid())
        .bind(version)
        .execute(&pool)
        .await
        .expect("version row inserts");
    }
    let cards = Cards::connect_with(&registry_client(
        server.base_url().expect("bound server has a base URL"),
        &jwt,
    ))
    .await
    .expect("handle connects");
    let listed = |name: Option<&str>, order, cursor| ListCardsRequest {
        kind: Some(CardKind::Prompt),
        name: name.map(|name| CardName::new(name).expect("test name is valid")),
        version_range: None,
        status: None,
        filter: None,
        include_prerelease: true,
        limit: Some(4),
        cursor,
        order,
    };
    let versions = |response: &wyrd_spec::registry::ListCardsResponse| -> Vec<String> {
        response
            .items
            .iter()
            .map(|item| item.version.to_string())
            .collect()
    };

    let descending = Some(CardListOrder::VersionDesc);
    let first = cards
        .list(listed(Some("versions"), descending, None))
        .await
        .expect("the first version page lists");
    assert_eq!(
        versions(&first),
        ["1.10.0", "1.10.0-rc.10", "1.10.0-rc.2", "1.10.0-rc.1"]
    );
    let second = cards
        .list(listed(Some("versions"), descending, first.next_cursor))
        .await
        .expect("the next version page lists");
    assert_eq!(versions(&second), ["1.2.0", "1.0.0"]);
    assert_eq!(second.next_cursor, None);

    let registration = cards
        .list(listed(Some("versions"), None, None))
        .await
        .expect("the registration page lists");
    assert_eq!(
        versions(&registration),
        ["1.0.0", "1.10.0", "1.2.0", "1.10.0-rc.1"]
    );
    let refused = cards
        .list(listed(
            Some("versions"),
            descending,
            registration.next_cursor,
        ))
        .await
        .expect_err("a registration cursor cannot continue version order");
    assert_eq!(refused.code(), "WYRD_REGISTRY_400_INVALID_CARD_SPEC");
    let refused = cards
        .list(listed(None, descending, None))
        .await
        .expect_err("version order lists one named family");
    assert_eq!(refused.code(), "WYRD_SPEC_400_VALIDATION");

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// Declaring the same request twice returns the stored response without duplicate writes.
async fn declaration_replays_through_public_authenticated_route() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { id, jwt } = server
        .bootstrap_user("registry-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let first = server
        .oneshot_authenticated(&jwt, declaration_request())
        .await
        .expect("first registration responds");
    assert_eq!(first.status(), StatusCode::CREATED);
    let first_body = response_json(first).await;
    assert_eq!(first_body["outcomes"][0]["outcome"], "declared");

    let replay = server
        .oneshot_authenticated(&jwt, declaration_request())
        .await
        .expect("replay responds");
    assert_eq!(replay.status(), StatusCode::CREATED);
    let replay_body = response_json(replay).await;
    assert_eq!(replay_body["outcomes"][0]["outcome"], "idempotent_noop");
    assert_eq!(
        replay_body["outcomes"][0]["card_ref"]["uid"],
        first_body["outcomes"][0]["card_ref"]["uid"]
    );
    server
        .await_retained_audit_count(
            server.data_tenant_id(),
            &format!(
                "operation = 'card.declaration.create' AND sub_principal_id = '{}'",
                id.as_uuid()
            ),
            2,
        )
        .await
        .expect("each received registration request audits its own card:write decision");

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// Declaration resolves an external child reference and persists its UID.
async fn declaration_resolves_child_card_refs_before_persisting() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-child-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let child = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("resolved-prompt", "child-resolution-001"),
        )
        .await
        .expect("child registration responds");
    assert_eq!(child.status(), StatusCode::CREATED);
    let child_body = response_json(child).await;

    let parent = server
        .oneshot_authenticated(
            &jwt,
            agent_declaration_request("resolved-agent", "resolved-prompt", "child-resolution-002"),
        )
        .await
        .expect("parent registration responds");
    let parent_status = parent.status();
    let parent_body = response_json(parent).await;
    assert_eq!(parent_status, StatusCode::CREATED, "{parent_body}");
    let parent_uid = serde_json::from_value(parent_body["outcomes"][0]["card_ref"]["uid"].clone())
        .expect("parent response contains a card uid");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let stored = get_card_by_uid(&mut conn, &parent_uid)
        .await
        .expect("persisted parent card loads");
    let Spec::Agent(agent) = stored.spec else {
        panic!("persisted card is not an Agent");
    };
    let InlineableRef::Ref(child_ref) = agent.prompt else {
        panic!("persisted agent prompt is not a card reference");
    };
    assert_eq!(child_ref.name.as_str(), "resolved-prompt");
    assert_eq!(
        child_ref.uid.as_ref().map(ToString::to_string),
        child_body["outcomes"][0]["card_ref"]["uid"]
            .as_str()
            .map(ToOwned::to_owned),
    );
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// The offline loader hands its wire projection to the composite declaration route.
///
/// # Panics
/// Panics when the loader workspace, test server, a request, or an assertion fails.
async fn declaration_accepts_loader_projection_and_persists_sibling_binding() {
    let temp = tempfile::tempdir().expect("loader workspace creates");
    let prompt_path = temp.path().join("prompt.yaml");
    let agent_path = temp.path().join("agent.yaml");
    std::fs::write(
        &prompt_path,
        "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: loader-prompt\n  version: 1.0.0\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\n",
    )
    .expect("prompt card writes");
    std::fs::write(
        &agent_path,
        "apiVersion: wyrd/v1\nkind: Agent\nmetadata:\n  name: loader-agent\n  version: 1.0.0\nspec:\n  prompt: prompt.yaml\n  execution_route:\n    kind: native\n",
    )
    .expect("agent card writes");

    let input = build_declaration_input(load(&agent_path).expect("loader tree builds"))
        .expect("registration input builds");
    let request = request_with_body(
        "loader-handoff-001",
        serde_json::to_value(input.to_declare_card_request()).expect("request serializes"),
    );

    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("loader-registry-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(&jwt, request)
        .await
        .expect("loader registration responds");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    let agent_uid: CardUid = serde_json::from_value(
        body["outcomes"]
            .as_array()
            .expect("outcomes are an array")
            .iter()
            .find(|outcome| outcome["card_ref"]["name"] == "loader-agent")
            .expect("agent outcome exists")["card_ref"]["uid"]
            .clone(),
    )
    .expect("agent outcome contains a UID");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let stored = get_card_by_uid(&mut conn, &agent_uid)
        .await
        .expect("persisted loader agent loads");
    let Spec::Agent(agent) = stored.spec else {
        panic!("persisted card is not an Agent");
    };
    let InlineableRef::Ref(prompt_ref) = agent.prompt else {
        panic!("the server must bind the loader sibling before persistence");
    };
    assert_eq!(prompt_ref.name.as_str(), "loader-prompt");
    assert!(prompt_ref.uid.is_some());
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

/// Reusing an idempotency key for different content returns the stable conflict.
#[tokio::test(flavor = "current_thread")]
async fn declaration_rejects_idempotency_key_reuse_for_different_content() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-conflict-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let first = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("conflict-first", "conflict-key-001"),
        )
        .await
        .expect("first registration responds");
    assert_eq!(first.status(), StatusCode::CREATED);
    let conflict = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("conflict-second", "conflict-key-001"),
        )
        .await
        .expect("conflicting registration responds");
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        response_json(conflict).await["code"],
        "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Resolve failures return 422 before any declaration operation is reserved.
#[tokio::test(flavor = "current_thread")]
async fn unresolved_dependency_leaves_no_declaration_operation() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-unresolved-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(
            &jwt,
            agent_declaration_request("missing-agent", "missing-prompt", "missing-ref-001"),
        )
        .await
        .expect("unresolved registration responds");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await["code"],
        "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY"
    );
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let operation_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_declaration_operations WHERE idempotency_key = $1",
    )
    .bind("missing-ref-001")
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("operation count reads");
    assert_eq!(operation_count, 0);
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

/// Reject non-Active and cross-tenant targets before any declaration write.
#[tokio::test(flavor = "current_thread")]
async fn non_active_and_cross_tenant_dependencies_leave_no_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-dependency-state-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    for status in ["pending", "failed", "deleted"] {
        let child_name = format!("blocked-{status}");
        seed_dependency(&server, server.data_tenant_id(), &child_name, status).await;
        let operation_key = format!("blocked-{status}-operation");
        let response = server
            .oneshot_authenticated(
                &jwt,
                agent_declaration_request("blocked-parent", &child_name, &operation_key),
            )
            .await
            .expect("blocked registration responds");
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            response_json(response).await["code"],
            "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY"
        );
        assert_no_declaration_writes(&server, &operation_key, "blocked-parent").await;
    }

    let other_tenant = DataTenantId::new_v7();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(
        "INSERT INTO platform.tenants \
            (data_tenant_id, slug, display_name, status) VALUES ($1, $2, $3, 'active')",
    )
    .bind(other_tenant.as_uuid())
    .bind(format!("cross-{}", other_tenant.as_uuid()))
    .bind("Cross-tenant fixture")
    .execute(&pool)
    .await
    .expect("cross-tenant fixture inserts");
    let child_name = "cross-tenant-prompt";
    seed_dependency(&server, other_tenant, child_name, "active").await;
    let operation_key = "cross-tenant-operation";
    let response = server
        .oneshot_authenticated(
            &jwt,
            agent_declaration_request("cross-tenant-parent", child_name, operation_key),
        )
        .await
        .expect("cross-tenant registration responds");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await["code"],
        "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY"
    );
    assert_no_declaration_writes(&server, operation_key, "cross-tenant-parent").await;

    server.shutdown().await.expect("test server shuts down");
}

/// Build an Agent submission whose `verified_by` binds already-declared peers.
///
/// `runs_on` is the binding's activation; `None` authors an
/// explicit-only binding with no `runs_on`.
fn bound_agent_request(
    name: &str,
    prompt_name: &str,
    verifier_name: &str,
    runs_on: Option<Value>,
    on_failure: Value,
    idempotency_key: &str,
) -> Request<Body> {
    let mut binding = json!({
        "verifier": {
            "kind": "Verifier", "name": verifier_name,
            "version": "1.0.0"
        },
        "on_failure": on_failure,
    });
    if let Some(runs_on) = runs_on {
        binding["runs_on"] = runs_on;
    }
    request_with_body(
        idempotency_key,
        json!({ "submissions": [{
            "apiVersion": "wyrd/v1",
            "kind": "Agent",
            "metadata": { "name": name, "version": "1.0.0" },
            "spec": {
                "prompt": {
                    "kind": "Prompt", "name": prompt_name,
                    "version": "1.0.0"
                }, "execution_route": {"kind": "native"},
                "verified_by": [binding],
            },
            "artifacts": []
        }] }),
    )
}

/// Reject every binding refusal at the authenticated route before any write.
///
/// A `drift.*` template field on an assertion Verifier binding's inline or
/// destination reaction is refused with the offending binding field path, and
/// a schedule cannot activate that samples-free Verifier.
///
/// Four branches are only reachable with a real registry behind them: the
/// destination's template comes from the workspace store, the Verifier from a
/// previously declared Card, the cross-tenant case depends on RLS, and the under-privileged case
/// depends on the route's own scope check. The fifth, a binding nested under
/// an inline Agent, is decidable from the request alone, but it is proved here
/// so the seam from HTTP decoding through shared spec validation, stable error
/// mapping, and the no-write transaction boundary cannot regress silently.
///
/// # Panics
/// Panics when the test server fails to start or shut down, when either
/// bootstrap returns a non-user principal, when any fixture row fails to
/// insert, when the route fails to respond, or when any refusal does not
/// produce its exact status, stable error code, and absence of durable
/// registration state, or when the activation-mismatch remediation directs the
/// caller to binding `inputs` instead of a recorded-samples Verifier.
#[tokio::test(flavor = "current_thread")]
async fn referenced_binding_refusals_leave_no_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-binding-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let Bootstrap::User {
        jwt: denied_jwt, ..
    } = server
        .bootstrap_user("registry-binding-denied", &[])
        .await
        .expect("denied user bootstraps")
    else {
        panic!("denied bootstrap returned a non-user principal");
    };

    let tenant = server.data_tenant_id();
    seed_dependency(&server, tenant, "binding-prompt", "active").await;
    seed_card(
        &server,
        tenant,
        "Verifier",
        "binding-assertion-verifier",
        assertion_verifier_spec(),
        "active",
    )
    .await;
    seed_alerts(&server, "Drifted: {{drift.total_features}}").await;
    let kind_refusals = [
        (
            "destination",
            json!([{ "kind": "destination", "destination": "ops-alerts" }]),
            "spec.verified_by[0].on_failure[0].text",
        ),
        (
            "message",
            json!([{ "kind": "destination", "destination": "ops-alerts",
                     "message": "{{drift.drifted_features}}" }]),
            "spec.verified_by[0].on_failure[0].message",
        ),
        (
            "http",
            json!([{ "kind": "http", "method": "post",
                     "url": "https://hooks.example.com/{{drift.drifted_features}}" }]),
            "spec.verified_by[0].on_failure[0].url",
        ),
    ];
    for (shape, on_failure, field) in kind_refusals {
        let agent = format!("binding-kind-{shape}-agent");
        let operation = format!("binding-kind-{shape}-operation");
        let refused = server
            .oneshot_authenticated(
                &jwt,
                bound_agent_request(
                    &agent,
                    "binding-prompt",
                    "binding-assertion-verifier",
                    None,
                    on_failure,
                    &operation,
                ),
            )
            .await
            .expect("kind-mismatch registration responds");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{shape}");
        let problem = response_json(refused).await;
        assert_eq!(problem["code"], "WYRD_SPEC_400_INVALID_OPERATOR", "{shape}");
        assert_eq!(problem["details"]["field"], field, "{shape}: {problem}");
        assert!(
            problem["details"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("drift.")),
            "{shape}: {problem}"
        );
        assert_no_declaration_writes(&server, &operation, &agent).await;
    }

    let mismatch = server
        .oneshot_authenticated(
            &jwt,
            bound_agent_request(
                "binding-mismatch-agent",
                "binding-prompt",
                "binding-assertion-verifier",
                Some(json!({ "kind": "schedule", "cron": "0 * * * *" })),
                json!([]),
                "binding-mismatch-operation",
            ),
        )
        .await
        .expect("activation-mismatch registration responds");
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    let problem = response_json(mismatch).await;
    assert_eq!(problem["code"], "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH");
    let remediation = problem["remediation"].as_str().unwrap_or_default();
    assert!(
        remediation.contains("samples") && !remediation.contains("binding inputs"),
        "remediation must point at samples Verifiers, never binding inputs: {problem}"
    );
    assert_no_declaration_writes(
        &server,
        "binding-mismatch-operation",
        "binding-mismatch-agent",
    )
    .await;

    let other_tenant = DataTenantId::new_v7();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(
        "INSERT INTO platform.tenants \
            (data_tenant_id, slug, display_name, status) VALUES ($1, $2, $3, 'active')",
    )
    .bind(other_tenant.as_uuid())
    .bind(format!("binding-{}", other_tenant.as_uuid()))
    .bind("Cross-tenant binding fixture")
    .execute(&pool)
    .await
    .expect("cross-tenant fixture inserts");
    seed_card(
        &server,
        other_tenant,
        "Verifier",
        "binding-foreign-verifier",
        assertion_verifier_spec(),
        "active",
    )
    .await;

    let cross_tenant = server
        .oneshot_authenticated(
            &jwt,
            bound_agent_request(
                "binding-cross-tenant-agent",
                "binding-prompt",
                "binding-foreign-verifier",
                None,
                json!([]),
                "binding-cross-tenant-operation",
            ),
        )
        .await
        .expect("cross-tenant binding registration responds");
    assert_eq!(cross_tenant.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(cross_tenant).await["code"],
        "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY"
    );
    assert_no_declaration_writes(
        &server,
        "binding-cross-tenant-operation",
        "binding-cross-tenant-agent",
    )
    .await;

    let denied = server
        .oneshot_authenticated(
            &denied_jwt,
            bound_agent_request(
                "binding-denied-agent",
                "binding-prompt",
                "binding-assertion-verifier",
                None,
                json!([]),
                "binding-denied-operation",
            ),
        )
        .await
        .expect("under-privileged binding registration responds");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response_json(denied).await["code"],
        "WYRD_PERMISSION_403_DENIED_RBAC"
    );
    assert_no_declaration_writes(&server, "binding-denied-operation", "binding-denied-agent").await;

    let nested = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "binding-nested-operation",
                json!({ "submissions": [{
                    "apiVersion": "wyrd/v1",
                    "kind": "Verifier",
                    "metadata": {
                        "name": "binding-nested-judge",
                        "version": "1.0.0"
                    },
                    "spec": {
                        "requirements": [{
                            "id": "helpful",
                            "statement": "The answer is helpful.",
                            "check": {
                                "kind": "agent",
                                "agent": {
                                    "prompt": {
                                        "kind": "Prompt", "name": "binding-prompt",
                                        "version": "1.0.0"
                                    }, "execution_route": {"kind": "native"},
                                    "verified_by": [{
                                        "verifier": {
                                            "kind": "Verifier",
                                            "name": "binding-assertion-verifier",
                                            "version": "1.0.0"
                                        },
                                    }],
                                },
                            },
                        }],
                    },
                    "artifacts": []
                }] }),
            ),
        )
        .await
        .expect("nested inline-Agent binding registration responds");
    assert_eq!(nested.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(nested).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "binding-nested-operation", "binding-nested-judge").await;

    server.shutdown().await.expect("test server shuts down");
}

/// One submission body; `version: None` leaves the version to the server.
fn submission_body(kind: &str, name: &str, version: Option<&str>, spec: Value) -> Value {
    let mut metadata = json!({ "name": name });
    if let Some(version) = version {
        metadata["version"] = json!(version);
    }
    json!({ "apiVersion": "wyrd/v1", "kind": kind, "metadata": metadata, "spec": spec, "artifacts": [] })
}

/// A versionless sibling reference to the submission `kind`/`name`.
fn omitted_sibling(kind: &str, name: &str) -> Value {
    json!({ "sibling": { "kind": kind, "name": name } })
}

/// An Agent spec over the seeded `binding-prompt`.
fn seeded_agent_spec(verified_by: Value) -> Value {
    json!({
        "prompt": { "kind": "Prompt", "name": "binding-prompt", "version": "1.0.0" },
        "execution_route": { "kind": "native" },
        "verified_by": verified_by,
    })
}

/// Post `submissions` to the declaration route under idempotency `key` as
/// `jwt` and return the status and JSON body, so a journey can assert a
/// refusal's code as readily as a receipt.
///
/// # Panics
///
/// Panics when the server does not respond or the body is not JSON.
async fn declare_json(
    server: &WyrdTestServer,
    jwt: &str,
    key: &str,
    submissions: Value,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(
            jwt,
            request_with_body(key, json!({ "submissions": submissions })),
        )
        .await
        .expect("declaration responds");
    let status = response.status();
    (status, response_json(response).await)
}

/// Versionless declaration targets select, validate, and bind by the exact
/// Cards they resolve to, and refuse every invalid graph before any write.
///
/// An explicit `@0.0.0` sibling never names an omitted submission. Binding
/// uniqueness and grouped-source ambiguity hold for the targets an omitted
/// and an explicit sibling spelling both match, and for the exact Card an
/// omitted submission deduplicates to beside an external reference.
/// Bindings and baselines are validated against versionless submitted
/// bodies. Distinct selected versions still declare, and a same-key replay
/// returns the identical exact references.
///
/// # Panics
/// Panics when the server or bootstrap fails, a route call fails, or any
/// status, stable code, persisted reference, replay, or no-write assertion
/// does not hold.
#[tokio::test(flavor = "current_thread")]
async fn versionless_targets_bind_exactly_or_refuse_before_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("versionless-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    seed_dependency(&server, server.data_tenant_id(), "binding-prompt", "active").await;
    let prompt = json!({ "provider": "openai", "model": "gpt-4o",
                         "messages": [{ "role": "user", "content": "hello" }] });

    // An explicit `@0.0.0` sibling names no submission, even beside an
    // omitted submission of the same kind and name.
    let (status, problem) = declare_json(
        &server,
        &jwt,
        "versionless-unmatched",
        json!([
            submission_body("Agent", "unmatched-agent", Some("1.0.0"), json!({
                "prompt": { "sibling": { "kind": "Prompt", "name": "unmatched-prompt", "version": "0.0.0" } },
                "execution_route": { "kind": "native" },
            })),
            submission_body("Prompt", "unmatched-prompt", None, prompt.clone()),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(
        problem["code"], "WYRD_REGISTRY_422_UNRESOLVED_DEPENDENCY",
        "{problem}"
    );
    assert_no_declaration_writes(&server, "versionless-unmatched", "unmatched-agent").await;
    assert_no_declaration_writes(&server, "versionless-unmatched", "unmatched-prompt").await;

    // An omitted and an explicit sibling naming one submitted Verifier are
    // one binding target.
    let (status, problem) = declare_json(
        &server,
        &jwt,
        "versionless-mixed",
        json!([
            submission_body(
                "Agent",
                "mixed-agent",
                Some("1.0.0"),
                seeded_agent_spec(json!([
                    { "verifier": omitted_sibling("Verifier", "mixed-verifier") },
                    { "verifier": { "sibling": { "kind": "Verifier", "name": "mixed-verifier", "version": "1.0.0" } } },
                ]))
            ),
            submission_body(
                "Verifier",
                "mixed-verifier",
                Some("1.0.0"),
                assertion_verifier_spec()
            ),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(
        problem["code"], "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING",
        "{problem}"
    );
    assert_no_declaration_writes(&server, "versionless-mixed", "mixed-agent").await;
    assert_no_declaration_writes(&server, "versionless-mixed", "mixed-verifier").await;

    // An omitted Verifier that deduplicates to the exact Card an external
    // reference names is a duplicate binding.
    let (status, body) = declare_json(
        &server,
        &jwt,
        "versionless-dedup-seed",
        json!([submission_body(
            "Verifier",
            "dedup-verifier",
            Some("1.0.0"),
            assertion_verifier_spec()
        )]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let dedup_bindings = json!([
        { "verifier": { "kind": "Verifier", "name": "dedup-verifier", "version": "1.0.0" } },
        { "verifier": omitted_sibling("Verifier", "dedup-verifier") },
    ]);
    let (status, problem) = declare_json(
        &server,
        &jwt,
        "versionless-dedup",
        json!([
            submission_body(
                "Agent",
                "dedup-agent",
                Some("1.0.0"),
                seeded_agent_spec(dedup_bindings.clone())
            ),
            submission_body(
                "Verifier",
                "dedup-verifier",
                None,
                assertion_verifier_spec()
            ),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(
        problem["code"], "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING",
        "{problem}"
    );
    assert_no_declaration_writes(&server, "versionless-dedup", "dedup-agent").await;

    // Changed omitted content selects a distinct version, which declares,
    // and a same-key replay returns the identical exact references.
    let mut changed = assertion_verifier_spec();
    changed["requirements"][0]["statement"] = json!("The answer is still one.");
    let distinct = json!([
        submission_body(
            "Agent",
            "dedup-agent",
            Some("1.0.0"),
            seeded_agent_spec(dedup_bindings)
        ),
        submission_body("Verifier", "dedup-verifier", None, changed),
    ]);
    let (status, declared) =
        declare_json(&server, &jwt, "versionless-distinct", distinct.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{declared}");
    let selected = outcomes_named(&declared, "Verifier", "dedup-verifier");
    assert_eq!(selected.len(), 1, "{declared}");
    assert_ne!(selected[0]["card_ref"]["version"], "1.0.0", "{declared}");
    assert!(selected[0]["card_ref"]["uid"].is_string(), "{declared}");
    let (status, replayed) = declare_json(&server, &jwt, "versionless-distinct", distinct).await;
    assert_eq!(status, StatusCode::CREATED, "{replayed}");
    let card_refs = |body: &Value| {
        let mut refs = vec![body["root"].clone()];
        refs.extend(
            body["outcomes"]
                .as_array()
                .expect("outcomes are an array")
                .iter()
                .map(|outcome| outcome["card_ref"].clone()),
        );
        refs
    };
    assert_eq!(card_refs(&replayed), card_refs(&declared));

    // Bindings and baselines are checked against versionless submitted
    // bodies: a schedule cannot activate an assertion Verifier, and
    // a baseline must declare every monitored feature.
    let (status, problem) = declare_json(
        &server,
        &jwt,
        "versionless-activation",
        json!([
            submission_body(
                "Agent",
                "activation-agent",
                Some("1.0.0"),
                seeded_agent_spec(json!([{
                    "verifier": omitted_sibling("Verifier", "activation-verifier"),
                    "runs_on": { "kind": "schedule", "cron": "0 * * * *" },
                }]))
            ),
            submission_body(
                "Verifier",
                "activation-verifier",
                None,
                assertion_verifier_spec()
            ),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(
        problem["code"], "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH",
        "{problem}"
    );
    assert_no_declaration_writes(&server, "versionless-activation", "activation-agent").await;
    assert_no_declaration_writes(&server, "versionless-activation", "activation-verifier").await;

    let (status, problem) = declare_json(
        &server,
        &jwt,
        "versionless-baseline",
        json!([
            submission_body(
                "Verifier",
                "baseline-verifier",
                None,
                json!({
                    "inputs": { "samples": { "type": "samples", "features": ["score"] } },
                    "requirements": [{
                        "id": "drift",
                        "statement": "The window does not drift.",
                        "check": {
                            "kind": "drift", "on": "inputs.samples", "method": "Psi",
                            "signal": { "kind": "Distribution",
                                        "baseline_ref": omitted_sibling("Data", "baseline-data"),
                                        "features": ["score"] },
                            "condition": { "kind": "Statistical" },
                            "profile": { "kind": "Psi",
                                         "binning_strategy": { "kind": "EqualWidth", "n_bins": 10 },
                                         "threshold": { "kind": "Fixed", "value": 0.25 } }
                        }
                    }]
                })
            ),
            submission_body(
                "Data",
                "baseline-data",
                None,
                json!({
                    "interface": { "kind": "Parquet", "meta": { "compression": "Snappy" } },
                    "schema": { "columns": [{ "name": "latency", "dtype": "float64" }] },
                    "stats": { "row_count": 1, "col_count": 1, "byte_count": 1,
                               "sha256": "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906" },
                })
            ),
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_DRIFT_400_VALIDATION", "{problem}");
    assert_no_declaration_writes(&server, "versionless-baseline", "baseline-verifier").await;
    assert_no_declaration_writes(&server, "versionless-baseline", "baseline-data").await;

    server.shutdown().await.expect("test server shuts down");
}

/// A group source is ambiguous once an omitted Agent component deduplicates
/// to the exact Agent another alias references externally, and distinct once
/// changed content selects another version.
///
/// Preflight sees an external and a versionless sibling subject as different
/// Cards; binding projection sees both bound to one Agent UID and refuses the
/// Service before the declaration commits.
///
/// # Panics
/// Panics when the server or bootstrap fails, a route call fails, or any
/// status, stable code, or no-write assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn deduplicated_component_subject_makes_group_source_ambiguous() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("group-source-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    seed_dependency(&server, server.data_tenant_id(), "binding-prompt", "active").await;
    let turn = json!({
        "inputs": { "turn": { "type": "json" } },
        "requirements": [{ "id": "answered", "statement": "The turn has an answer.",
                           "check": { "kind": "assert", "path": "inputs.turn.answer",
                                      "operator": "not_equals", "expected": "" } }]
    });
    let conversation = json!({
        "inputs": { "turns": "verifiers.group-turn.inputs.turn",
                    "answered": "verifiers.group-turn.requirements.answered.outcome" },
        "requirements": [{ "id": "every-turn", "statement": "Every turn was answered.",
                           "check": { "kind": "assert", "each": "inputs.answered[*]",
                                      "operator": "equals", "expected": "passed" } }]
    });
    let seeds = [
        submission_body(
            "Agent",
            "group-agent",
            Some("1.0.0"),
            seeded_agent_spec(json!([])),
        ),
        submission_body("Verifier", "group-turn", Some("1.0.0"), turn),
        submission_body(
            "Verifier",
            "group-conversation",
            Some("1.0.0"),
            conversation,
        ),
    ];
    for (index, seed) in seeds.into_iter().enumerate() {
        let key = format!("group-source-seed-{index}");
        let (status, body) = declare_json(&server, &jwt, &key, json!([seed])).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let service = |authored_agent: Value, key: &str| {
        let turn =
            json!({ "verifier": { "kind": "Verifier", "name": "group-turn", "version": "1.0.0" } });
        let service = submission_body(
            "Service",
            "group-service",
            None,
            json!({
                "service_type": "agent",
                "components": [
                    {
                        "alias": "external",
                        "ref": { "kind": "Agent", "name": "group-agent", "version": "1.0.0" },
                        "verified_by": [turn.clone(), {
                            "verifier": { "kind": "Verifier", "name": "group-conversation", "version": "1.0.0" },
                            "runs_on": { "kind": "group_end", "after": "3s" },
                        }],
                    },
                    {
                        "alias": "authored",
                        "ref": omitted_sibling("Agent", "group-agent"),
                        "verified_by": [turn],
                    },
                ],
            }),
        );
        (
            key.to_owned(),
            json!([
                service,
                submission_body("Agent", "group-agent", None, authored_agent)
            ]),
        )
    };

    let (key, submissions) = service(seeded_agent_spec(json!([])), "group-source-ambiguous");
    let (status, problem) = declare_json(&server, &jwt, &key, submissions).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{problem}");
    assert_eq!(problem["details"]["rule"], "source", "{problem}");
    assert_no_declaration_writes(&server, &key, "group-service").await;

    let mut changed = seeded_agent_spec(json!([]));
    changed["run_config"] = json!({ "max_iterations": 2 });
    let (key, submissions) = service(changed, "group-source-distinct");
    let (status, declared) = declare_json(&server, &jwt, &key, submissions).await;
    assert_eq!(status, StatusCode::CREATED, "{declared}");
    assert_eq!(
        outcomes_named(&declared, "Service", "group-service").len(),
        1,
        "{declared}"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Build a one-Agent declaration whose `verified_by` list is posted verbatim.
///
/// The Agent's prompt is the seeded `vc-prompt`. Taking the raw list lets a
/// test send wrong-kind or duplicated references that a local loader would
/// refuse before they could reach the server.
fn agent_with_bindings(name: &str, verified_by: Value, idempotency_key: &str) -> Request<Body> {
    request_with_body(
        idempotency_key,
        json!({ "submissions": [{
            "apiVersion": "wyrd/v1",
            "kind": "Agent",
            "metadata": { "name": name, "version": "1.0.0" },
            "spec": {
                "prompt": {
                    "kind": "Prompt", "name": "vc-prompt",
                    "version": "1.0.0"
                }, "execution_route": {"kind": "native"},
                "verified_by": verified_by,
            },
            "artifacts": []
        }] }),
    )
}

/// Build a one-Card declaration for a standalone Card of `kind`.
fn standalone_card_request(kind: &str, name: &str, spec: Value, key: &str) -> Request<Body> {
    request_with_body(
        key,
        json!({ "submissions": [{
            "apiVersion": "wyrd/v1",
            "kind": kind,
            "metadata": { "name": name, "version": "1.0.0" },
            "spec": spec,
            "artifacts": []
        }] }),
    )
}

/// Registration derives `queue_only` from a scheduled-window check, the
/// Agents a Verifier calls, its pull-request extraction, and an approval
/// step, and ignores the value an author sends.
///
/// A drift requirement judging a scheduled window, a step calling an inline
/// Agent declaring `publish`, a registered Agent declaring it, a
/// pull-request `extract`, or an `approval` step makes its Verifier
/// queue-only even when the author
/// sent `false`; an assert-only Verifier sent with
/// `true` and a media `extract` alone are stored as not queue-only, and
/// their stored specs omit the field.
///
/// # Panics
/// Panics when the server fails to start, a declaration is refused, or a
/// stored spec carries another `queue_only`.
#[tokio::test(flavor = "current_thread")]
async fn registration_derives_queue_only_from_each_queued_only_form() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("queue-only-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    seed_dependency(&server, server.data_tenant_id(), "qo-prompt", "active").await;
    let agent = |tools: Value| {
        json!({
            "prompt": { "kind": "Prompt", "name": "qo-prompt", "version": "1.0.0" },
            "execution_route": { "kind": "native" },
            "tool_names": tools,
        })
    };
    let calling = |called: Value, sent: bool| {
        json!({
            "steps": [{ "id": "draft", "action": { "kind": "agent", "agent": called } }],
            "requirements": [{ "id": "drafted", "statement": "The draft ran.",
                               "check": { "kind": "assert", "path": "steps.draft.status",
                                          "operator": "is_not_null" } }],
            "queue_only": sent,
        })
    };
    let (status, body) = declare_json(
        &server,
        &jwt,
        "qo-publisher",
        json!([submission_body(
            "Agent",
            "qo-publisher",
            Some("1.0.0"),
            agent(json!(["publish"])),
        )]),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the publishing Agent registers: {body}"
    );
    let mut ordinary = assertion_verifier_spec();
    ordinary["queue_only"] = json!(true);
    let extracting = |action: Value, inputs: Value| {
        json!({
            "inputs": inputs,
            "steps": [{ "id": "extract", "action": action }],
            "requirements": [{ "id": "extracted", "statement": "The extraction ran.",
                               "check": { "kind": "assert", "path": "steps.extract.status",
                                          "operator": "is_not_null" } }],
        })
    };
    for (name, action) in [
        (
            "qo-both-sources",
            json!({ "kind": "extract", "extractor": "pull_request", "from": "inputs.report" }),
        ),
        ("qo-no-source", json!({ "kind": "extract" })),
    ] {
        let (status, problem) = declare_json(
            &server,
            &jwt,
            name,
            json!([submission_body(
                "Verifier",
                name,
                Some("1.0.0"),
                extracting(
                    action,
                    json!({ "report": { "type": "media", "formats": ["text"] } })
                ),
            )]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {problem}");
        assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{problem}");
        assert_eq!(problem["details"]["rule"], "extract_source", "{problem}");
        assert_no_declaration_writes(&server, name, name).await;
    }
    let mut disclaimed = extracting(
        json!({ "kind": "extract", "extractor": "pull_request" }),
        json!({}),
    );
    disclaimed["queue_only"] = json!(false);
    let window = json!({
        "inputs": { "samples": { "type": "samples", "features": ["score"] } },
        "requirements": [{
            "id": "drift",
            "statement": "The window does not drift.",
            "check": {
                "kind": "drift", "on": "inputs.samples", "method": "Psi",
                "signal": { "kind": "Distribution",
                            "baseline_ref": { "kind": "Data", "name": "qo-baseline", "version": "1.0.0" },
                            "features": ["score"] },
                "condition": { "kind": "Statistical" },
                "profile": { "kind": "Psi",
                             "binning_strategy": { "kind": "EqualWidth", "n_bins": 10 },
                             "threshold": { "kind": "Fixed", "value": 0.25 } }
            }
        }],
        "queue_only": false,
    });
    let baseline = json!({
        "interface": { "kind": "Parquet", "meta": { "compression": "Snappy" } },
        "schema": { "columns": [{ "name": "score", "dtype": "float64" }] },
        "stats": { "row_count": 1, "col_count": 1, "byte_count": 1,
                   "sha256": "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906" },
    });
    let (status, body) = declare_json(
        &server,
        &jwt,
        "qo-baseline",
        json!([submission_body(
            "Data",
            "qo-baseline",
            Some("1.0.0"),
            baseline
        )]),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the baseline registers: {body}"
    );
    let cases = [
        (
            "qo-window",
            vec![submission_body(
                "Verifier",
                "qo-window",
                Some("1.0.0"),
                window,
            )],
            true,
        ),
        (
            "qo-inline",
            vec![submission_body(
                "Verifier",
                "qo-inline",
                Some("1.0.0"),
                calling(agent(json!(["fs.write", "publish"])), false),
            )],
            true,
        ),
        (
            "qo-registered",
            vec![submission_body(
                "Verifier",
                "qo-registered",
                Some("1.0.0"),
                calling(
                    json!({ "kind": "Agent", "name": "qo-publisher", "version": "1.0.0" }),
                    false,
                ),
            )],
            true,
        ),
        (
            "qo-files",
            vec![submission_body(
                "Verifier",
                "qo-files",
                Some("1.0.0"),
                calling(agent(json!(["fs.write", "fs.read"])), true),
            )],
            false,
        ),
        (
            "qo-ordinary",
            vec![submission_body(
                "Verifier",
                "qo-ordinary",
                Some("1.0.0"),
                ordinary,
            )],
            false,
        ),
        (
            "qo-pull-request",
            vec![submission_body(
                "Verifier",
                "qo-pull-request",
                Some("1.0.0"),
                extracting(
                    json!({ "kind": "extract", "extractor": "pull_request" }),
                    json!({}),
                ),
            )],
            true,
        ),
        (
            "qo-pull-request-disclaimed",
            vec![submission_body(
                "Verifier",
                "qo-pull-request-disclaimed",
                Some("1.0.0"),
                disclaimed,
            )],
            true,
        ),
        (
            "qo-approval",
            vec![submission_body(
                "Verifier",
                "qo-approval",
                Some("1.0.0"),
                json!({
                    "steps": [{ "id": "gate", "action": { "kind": "approval", "message": "Approve." } }],
                    "requirements": [{ "id": "approved", "statement": "A person approved.",
                                       "check": { "kind": "assert", "path": "steps.gate.output.status",
                                                  "operator": "equals", "expected": "approved" } }],
                    "queue_only": false,
                }),
            )],
            true,
        ),
        (
            "qo-media",
            vec![submission_body(
                "Verifier",
                "qo-media",
                Some("1.0.0"),
                extracting(
                    json!({ "kind": "extract", "from": "inputs.report" }),
                    json!({ "report": { "type": "media", "formats": ["text"] } }),
                ),
            )],
            false,
        ),
    ];
    for (name, submissions, expected) in cases {
        let (status, body) = declare_json(&server, &jwt, name, json!(submissions)).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        let outcome = body["outcomes"]
            .as_array()
            .and_then(|outcomes| {
                outcomes
                    .iter()
                    .find(|outcome| outcome["card_ref"]["name"] == name)
            })
            .unwrap_or_else(|| panic!("{name}: no outcome in {body}"));
        let uid: CardUid = serde_json::from_value(outcome["card_ref"]["uid"].clone())
            .expect("the outcome carries a uid");
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let stored = get_card_by_uid(&mut conn, &uid)
            .await
            .expect("the Verifier loads");
        let Spec::Verifier(verifier) = stored.spec else {
            panic!("{name}: the stored Card is not a Verifier");
        };
        assert_eq!(verifier.queue_only, expected, "{name}");
        if !expected {
            assert!(
                serde_json::to_value(&verifier).expect("the spec serializes")["queue_only"]
                    .is_null(),
                "{name}: a Verifier that may run directly stores no flag"
            );
        }
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Registration derives `queue_only` from a deferred input, and direct
/// verification refuses such a Verifier before any step.
///
/// A `json` or `media` slot declaring `deferred: true` makes its Verifier
/// queue-only even when the author sent `false`; `deferred: false` or an
/// omitted flag does not, nor does an author's own `queue_only: true`, and
/// its stored spec omits both fields. A direct verify of the deferred
/// Verifier answers `WYRD_VERIFICATION_422_INPUT_UNSUPPORTED` because it is
/// queue-only, while the ordinary one with the same inputs still judges
/// directly.
///
/// # Panics
/// Panics when the server fails to start, a declaration is refused, a stored
/// spec carries another `queue_only`, or a direct verify answers otherwise.
#[tokio::test(flavor = "current_thread")]
async fn registration_derives_queue_only_from_deferred_inputs() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("deferred-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let subject = seed_dependency(
        &server,
        server.data_tenant_id(),
        "deferred-subject",
        "active",
    )
    .await;
    let verifier = |slot: Value, claimed: bool| {
        json!({
            "inputs": { "answer": slot },
            "requirements": [{
                "id": "answer-is-one",
                "statement": "The answer is one.",
                "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
            }],
            "queue_only": claimed,
        })
    };
    let cases = [
        (
            "deferred-json",
            json!({ "type": "json", "deferred": true }),
            false,
            true,
        ),
        (
            "deferred-media",
            json!({ "type": "media", "formats": ["json"], "deferred": true }),
            false,
            true,
        ),
        (
            "deferred-false",
            json!({ "type": "json", "deferred": false }),
            false,
            false,
        ),
        ("deferred-omitted", json!({ "type": "json" }), false, false),
        ("claimed-queue-only", json!({ "type": "json" }), true, false),
    ];
    let mut registered = Vec::new();
    for (name, slot, claimed, expected) in cases {
        let (status, body) = declare_json(
            &server,
            &jwt,
            name,
            json!([submission_body(
                "Verifier",
                name,
                Some("1.0.0"),
                verifier(slot, claimed)
            )]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        let uid: CardUid = serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
            .unwrap_or_else(|error| panic!("{name}: no registered uid ({error}) in {body}"));
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let Spec::Verifier(stored) = get_card_by_uid(&mut conn, &uid)
            .await
            .expect("the Verifier loads")
            .spec
        else {
            panic!("{name}: the stored Card is not a Verifier");
        };
        assert_eq!(stored.queue_only, expected, "{name}");
        if !expected {
            let stored = serde_json::to_value(&stored).expect("the spec serializes");
            assert!(stored["queue_only"].is_null(), "{name}: {stored}");
            assert!(
                stored["inputs"]["answer"]["deferred"].is_null(),
                "{name}: {stored}"
            );
        }
        registered.push((name, uid, expected));
    }

    for (name, uid, queue_only) in registered {
        let request = json!({
            "verifier_card_uid": uid,
            "card_uid": subject,
            "inputs": { "answer": { "kind": "json", "value": 1 } },
        });
        let response = server
            .oneshot_authenticated(
                &jwt,
                axum::http::Request::builder()
                    .method(Method::POST)
                    .uri("/v1/tenants/test-tenant-1/verification/execute")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request.to_string()))
                    .expect("request builds"),
            )
            .await
            .expect("direct verify responds");
        let status = response.status();
        let body = response_json(response).await;
        if queue_only {
            assert_eq!(
                (status, body["code"].as_str()),
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Some("WYRD_VERIFICATION_422_INPUT_UNSUPPORTED")
                ),
                "{name}: {body}"
            );
            assert!(
                body["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("runs only as queued work")),
                "{name}: refused as queue-only, not for its value: {body}"
            );
            assert!(body.get("outcome").is_none(), "{name}: no step ran: {body}");
        } else {
            assert_eq!(status, StatusCode::OK, "{name}: {body}");
            assert_eq!(body["outcome"]["verdict"], "passed", "{name}: {body}");
        }
    }
    server.shutdown().await.expect("test server shuts down");
}

/// The authenticated declaration route enforces the shared Verifier contract.
///
/// Through the public HTTP route, with a real declared Verifier behind every
/// binding, this proves: a slot-level `required`, true or false, is refused;
/// a `verifier` of another Card kind is refused with its stable kind error;
/// an activation or reaction that references a Card, and an inline
/// notification channel, are refused as an invalid spec; a repeated Verifier
/// or reaction in one binding is refused as a duplicate; and a reaction
/// carrying literal credential
/// material (an `Authorization` header, an unknown token field, or an
/// environment-variable template) is refused. Every refusal leaves no
/// operation, Card, relationship, principal, or binding behind.
///
/// # Panics
/// Panics when the server fails to start or stop, the bootstrap returns a
/// non-user principal, a fixture write or route call fails, or any status,
/// stable error code, or no-write assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn verifier_contract_refusals_leave_no_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("verifier-contract-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let tenant = server.data_tenant_id();
    seed_dependency(&server, tenant, "vc-prompt", "active").await;
    let card_ref =
        |kind: &str, name: &str| json!({ "kind": kind, "name": name, "version": "1.0.0" });
    let register = |kind: &'static str, name: &'static str, spec: Value| {
        let server = &server;
        let jwt = jwt.as_str();
        async move {
            let response = server
                .oneshot_authenticated(
                    jwt,
                    standalone_card_request(kind, name, spec, &format!("{name}-operation")),
                )
                .await
                .expect("standalone registration responds");
            let status = response.status();
            let body = response_json(response).await;
            assert_eq!(status, StatusCode::CREATED, "{kind} {name}: {body}");
        }
    };
    register("Verifier", "vc-drift-verifier", latency_drift_spec()).await;
    let refuse = |label: &str, request: Request<Body>, status: StatusCode, code: &str| {
        let server = &server;
        let jwt = jwt.as_str();
        let label = label.to_owned();
        let code = code.to_owned();
        async move {
            let response = server
                .oneshot_authenticated(jwt, request)
                .await
                .expect("refused registration responds");
            let actual = response.status();
            let problem = response_json(response).await;
            assert_eq!(actual, status, "{label}: {problem}");
            assert_eq!(problem["code"], code.as_str(), "{label}: {problem}");
        }
    };

    for (slot, name) in [
        (
            json!({ "type": "json", "required": false }),
            "vc-optional-json",
        ),
        (
            json!({ "type": "trace", "required": true }),
            "vc-required-trace",
        ),
    ] {
        let operation = format!("{name}-operation");
        let response = server
            .oneshot_authenticated(
                &jwt,
                standalone_card_request(
                    "Verifier",
                    name,
                    json!({ "inputs": { "evidence": slot } }),
                    &operation,
                ),
            )
            .await
            .expect("refused registration responds");
        let status = response.status();
        let problem = response_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {problem}");
        assert_eq!(
            problem["code"], "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
            "{name}: {problem}"
        );
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("inputs.evidence: unknown field `required`")),
            "{name}: {problem}"
        );
        assert_no_declaration_writes(&server, &operation, name).await;
    }

    let binding = |verifier: Value, runs_on: Value, on_failure: Value| json!({ "verifier": verifier, "runs_on": runs_on, "on_failure": on_failure });
    let drift = card_ref("Verifier", "vc-drift-verifier");
    let trigger = json!({ "kind": "schedule", "cron": "0 * * * *" });
    let hook = json!({ "kind": "http", "method": "post", "url": "https://hooks.example.test/a" });
    let invalid_spec = "WYRD_REGISTRY_400_INVALID_CARD_SPEC";
    let cases = [
        (
            "verifier-wrong-kind",
            json!([binding(
                card_ref("Prompt", "vc-prompt"),
                trigger.clone(),
                json!([])
            )]),
            "WYRD_SPEC_400_INVALID_VERIFIER_REF_KIND",
        ),
        (
            "referenced-trigger",
            json!([binding(
                drift.clone(),
                card_ref("Trigger", "nightly"),
                json!([])
            )]),
            invalid_spec,
        ),
        (
            "referenced-operator",
            json!([binding(
                drift.clone(),
                trigger.clone(),
                json!([card_ref("Operator", "pager")])
            )]),
            invalid_spec,
        ),
        (
            "inline-notify",
            json!([binding(
                drift.clone(),
                trigger.clone(),
                json!([{ "kind": "notify", "channel": {
                    "kind": "slack", "connection": "ops-slack", "channel_id": "C1", "text": "failed"
                } }])
            )]),
            invalid_spec,
        ),
        (
            "duplicate-binding",
            json!([
                binding(drift.clone(), trigger.clone(), json!([])),
                binding(
                    drift.clone(),
                    json!({ "kind": "schedule", "cron": "0 3 * * *" }),
                    json!([])
                ),
            ]),
            "WYRD_SPEC_400_DUPLICATE_VERIFICATION_BINDING",
        ),
        (
            "duplicate-reaction",
            json!([binding(
                drift.clone(),
                trigger.clone(),
                json!([hook.clone(), hook])
            )]),
            "WYRD_SPEC_400_DUPLICATE_BINDING_OPERATOR",
        ),
        (
            "secret-authorization-header",
            json!([binding(
                drift.clone(),
                trigger.clone(),
                json!([{ "kind": "http", "method": "post",
                         "url": "https://hooks.example.test/a",
                         "headers": { "Authorization": "Bearer sk-live-0123456789abcdef" } }])
            )]),
            "WYRD_SPEC_400_INVALID_OPERATOR",
        ),
        (
            "secret-env-template",
            json!([binding(
                drift.clone(),
                trigger.clone(),
                json!([{ "kind": "destination", "destination": "ops-alerts",
                         "message": "{{env.SLACK_BOT_TOKEN}}" }])
            )]),
            "WYRD_SPEC_400_INVALID_OPERATOR",
        ),
    ];
    for (label, verified_by, code) in cases {
        let name = format!("vc-{label}-agent");
        let operation = format!("vc-case-{label}-operation");
        refuse(
            label,
            agent_with_bindings(&name, verified_by, &operation),
            StatusCode::BAD_REQUEST,
            code,
        )
        .await;
        assert_no_declaration_writes(&server, &operation, &name).await;
    }

    server.shutdown().await.expect("test server shuts down");
}

/// Confirm a rejected dependency did not append any durable declaration state.
///
/// Counts the declaration operation under `operation_key` and, for Cards
/// named `name`, the Card rows, their relationships, Card-bound principals of
/// the same name, and verification bindings they own.
///
/// # Panics
/// Panics when a count cannot be read or any count is non-zero.
/// Assert a removed `space` selector is refused as the stable validation problem.
///
/// `location` is the request part the typed extractor refused, `query` or
/// `body`; the problem must name it and the rejected `space` field.
///
/// # Panics
/// Panics when the response is not a 400 `application/problem+json`
/// `WYRD_SPEC_400_VALIDATION` problem naming the location and `space`.
async fn assert_space_refusal(response: Response<Body>, location: &str) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let problem = response_json(response).await;
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{problem}");
    assert_eq!(problem["details"]["location"], location, "{problem}");
    assert!(
        problem["details"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("unknown field `space`")),
        "{problem}"
    );
}

async fn assert_no_declaration_writes(server: &WyrdTestServer, operation_key: &str, name: &str) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let operation_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_declaration_operations WHERE idempotency_key = $1",
    )
    .bind(operation_key)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("operation count reads");
    let card_count: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.cards WHERE name = $1")
        .bind(name)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("card count reads");
    let relationship_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_relationships WHERE card_uid IN \
         (SELECT card_uid FROM wyrd.cards WHERE name = $1)",
    )
    .bind(name)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("relationship count reads");
    let principal_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wyrd.auth_service_accounts WHERE name = $1")
            .bind(name)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("principal count reads");
    let binding_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.verification_bindings WHERE owner_card_uid IN \
         (SELECT card_uid FROM wyrd.cards WHERE name = $1)",
    )
    .bind(name)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("binding count reads");
    assert_eq!(operation_count, 0);
    assert_eq!(card_count, 0);
    assert_eq!(relationship_count, 0);
    assert_eq!(principal_count, 0);
    assert_eq!(binding_count, 0);
    conn.commit().await.expect("assertion transaction commits");
}

/// Reject an artifact-bearing submission when another card shares the request.
///
/// # Panics
/// Panics when the test server or bootstrap fails, bootstrap returns a non-user principal, or an assertion fails.
#[tokio::test(flavor = "current_thread")]
async fn composite_with_manifest_rejects_before_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-heavy-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let response = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "heavy-composite-001",
                json!({ "submissions": [
                    {
                        "apiVersion": "wyrd/v1", "kind": "Prompt",
                        "metadata": { "name": "heavy", "version": "1.0.0" },
                        "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                        "artifacts": [{ "relative_path": "prompt.txt", "sha256": "YQ==", "size_bytes": 1 }]
                    },
                    {
                        "apiVersion": "wyrd/v1", "kind": "Prompt",
                        "metadata": { "name": "light", "version": "1.0.0" },
                        "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                        "artifacts": []
                    }
                ] }),
            ),
        )
        .await
        .expect("heavy composite responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["code"],
        "WYRD_REGISTRY_400_HEAVY_ARTIFACT_NOT_SOLE_SUBMISSION"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Refuse a manifest that repeats an artifact path or nests one under
/// another, so a request sent past the loader cannot publish a file `a`
/// beside `a/b`.
///
/// # Panics
/// Panics when the test server or bootstrap fails, bootstrap returns a non-user principal, or an assertion fails.
#[tokio::test(flavor = "current_thread")]
async fn conflicting_artifact_paths_are_refused() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-path-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    for (key, paths) in [
        ("artifact-paths-repeat", ["prompt.txt", "prompt.txt"]),
        ("artifact-paths-nested", ["weights", "weights/a.bin"]),
    ] {
        let artifacts: Vec<_> = paths
            .iter()
            .map(|path| json!({ "relative_path": path, "sha256": "YQ==", "size_bytes": 1 }))
            .collect();
        let response = server
            .oneshot_authenticated(
                &jwt,
                request_with_body(
                    key,
                    json!({ "submissions": [{
                        "apiVersion": "wyrd/v1", "kind": "Prompt",
                        "metadata": { "name": key, "version": "1.0.0" },
                        "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                        "artifacts": artifacts
                    }] }),
                ),
            )
            .await
            .expect("conflicting manifest responds");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{key}");
        assert_eq!(
            response_json(response).await["code"],
            "WYRD_REGISTRY_400_INVALID_ARTIFACT_PATH",
            "{key}"
        );
    }

    server.shutdown().await.expect("test server shuts down");
}

/// Concurrent identical registrations persist one operation and one card.
#[tokio::test(flavor = "current_thread")]
async fn concurrent_same_key_resolves_to_one_declaration() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-concurrent-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let first = server.oneshot_authenticated(
        &jwt,
        prompt_declaration_request("concurrent-prompt", "concurrent-key-001"),
    );
    let second = server.oneshot_authenticated(
        &jwt,
        prompt_declaration_request("concurrent-prompt", "concurrent-key-001"),
    );
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.expect("first response").status(), StatusCode::CREATED);
    assert_eq!(
        second.expect("second response").status(),
        StatusCode::CREATED
    );

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let operation_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_declaration_operations WHERE idempotency_key = $1",
    )
    .bind("concurrent-key-001")
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("operation count reads");
    let card_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.cards WHERE kind = 'Prompt' AND name = 'concurrent-prompt'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("card count reads");
    assert_eq!(operation_count, 1);
    assert_eq!(card_count, 1);
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

/// Persist a composite in leaf-first order and return the graph-selected root.
#[tokio::test(flavor = "current_thread")]
async fn composite_declaration_returns_leaf_first_outcomes_and_root() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { id, jwt } = server
        .bootstrap_user("registry-composite-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(&jwt, three_card_composite_request("composite-key-001"))
        .await
        .expect("composite registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let names = body["outcomes"]
        .as_array()
        .expect("outcomes are an array")
        .iter()
        .map(|outcome| outcome["card_ref"]["name"].as_str().expect("name is text"))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec!["composite-prompt", "composite-agent", "composite-service"]
    );
    assert_eq!(body["root"]["name"], "composite-service");
    assert_eq!(body["outcomes"][0]["status"], "active");
    assert_eq!(body["outcomes"][1]["status"], "active");
    assert_eq!(body["outcomes"][2]["status"], "active");
    let service_uid: CardUid =
        serde_json::from_value(body["outcomes"][2]["card_ref"]["uid"].clone())
            .expect("service outcome contains a UID");
    let agent_uid: CardUid = serde_json::from_value(body["outcomes"][1]["card_ref"]["uid"].clone())
        .expect("agent outcome contains a UID");
    let prompt_uid: CardUid =
        serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
            .expect("prompt outcome contains a UID");
    server
        .await_retained_audit_count(
            server.data_tenant_id(),
            &format!(
                "operation = 'card.declaration.create' AND sub_principal_id = '{}'",
                id.as_uuid()
            ),
            1,
        )
        .await
        .expect("one received request evaluates card:write once and audits it once");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let relationships: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT card_uid, target_name, target_uid FROM wyrd.card_relationships \
         WHERE card_uid IN ($1, $2) ORDER BY target_name",
    )
    .bind(agent_uid.as_uuid())
    .bind(service_uid.as_uuid())
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("relationship rows read");
    assert_eq!(relationships.len(), 2);
    assert_eq!(
        relationships,
        vec![
            (
                service_uid.as_uuid(),
                "composite-agent".to_owned(),
                agent_uid.as_uuid()
            ),
            (
                agent_uid.as_uuid(),
                "composite-prompt".to_owned(),
                prompt_uid.as_uuid()
            ),
        ]
    );
    conn.commit().await.expect("assertion transaction commits");

    server.shutdown().await.expect("test server shuts down");
}

/// Initialize a sole heavy card after commit and advance its manifest row.
#[tokio::test(flavor = "current_thread")]
async fn heavy_declaration_initializes_upload_after_commit() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-heavy-only-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(&jwt, heavy_declaration_request("heavy-only-001"))
        .await
        .expect("heavy registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["outcomes"][0]["status"], "pending");
    assert_eq!(
        body["upload_plans"][0]["entries"][0]["relative_path"],
        "prompt.txt"
    );
    let card_uid: wyrd_spec::ids::CardUid =
        serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
            .expect("response contains card UID");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let manifest: (String, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT upload_status, upload_id FROM wyrd.card_artifact_manifest \
         WHERE card_uid = $1 AND relative_path = 'prompt.txt'",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("manifest row reads");
    assert_eq!(manifest.0, "pending");
    assert!(manifest.1.is_some());
    conn.commit().await.expect("assertion transaction commits");

    let complete_request = || {
        Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/v1/tenants/test-tenant-1/cards/{card_uid}/complete"
            ))
            .header("Idempotency-Key", "heavy-only-001")
            .body(Body::empty())
            .expect("card completion request builds")
    };
    let missing = server
        .oneshot_authenticated(&jwt, complete_request())
        .await
        .expect("missing-object completion responds");
    let missing_body = response_json(missing).await;
    assert_eq!(missing_body["code"], "WYRD_STORAGE_404_OBJECT_NOT_FOUND");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let pending_after_missing: (String, Option<String>) =
        sqlx::query_as("SELECT status, card_blob_uri FROM wyrd.cards WHERE card_uid = $1")
            .bind(card_uid.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("card state reads after missing object");
    assert_eq!(pending_after_missing.0, "pending");
    assert!(pending_after_missing.1.is_none());
    conn.commit().await.expect("assertion transaction commits");

    let upload_url = body["upload_plans"][0]["entries"][0]["plan"]["data"]["put_url"]
        .as_str()
        .expect("local upload plan contains a URL");
    assert!(upload_url.starts_with("/v1/tenants/test-tenant-1/cards/upload/local/"));
    let upload_path = upload_url.to_owned();
    let upload = Request::builder()
        .method(Method::PUT)
        .uri(upload_path.clone())
        .body(Body::from("a"))
        .expect("local upload request builds");
    let upload_response = server
        .oneshot_authenticated(&jwt, upload)
        .await
        .expect("local upload responds");
    assert_eq!(upload_response.status(), StatusCode::OK);

    std::fs::write(
        storage_root
            .path()
            .join(server.data_tenant_id().to_string())
            .join("cards")
            .join(card_uid.to_string())
            .join("prompt.txt"),
        b"ab",
    )
    .expect("stored object is changed for size-mismatch coverage");

    let mismatch = server
        .oneshot_authenticated(&jwt, complete_request())
        .await
        .expect("size-mismatch completion responds");
    let mismatch_body = response_json(mismatch).await;
    assert_eq!(
        mismatch_body["code"],
        "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED"
    );

    let upload = Request::builder()
        .method(Method::PUT)
        .uri(upload_path)
        .body(Body::from("a"))
        .expect("corrected local upload request builds");
    let upload_response = server
        .oneshot_authenticated(&jwt, upload)
        .await
        .expect("corrected local upload responds");
    assert_eq!(upload_response.status(), StatusCode::OK);

    let complete_response = server
        .oneshot_authenticated(&jwt, complete_request())
        .await
        .expect("card completion responds");
    assert_eq!(complete_response.status(), StatusCode::OK);
    let complete_body = response_json(complete_response).await;
    assert_eq!(complete_body["outcomes"][0]["status"], "active");
    assert_eq!(complete_body["outcomes"][0]["outcome"], "declared");

    let replay = server
        .oneshot_authenticated(&jwt, complete_request())
        .await
        .expect("completion replay responds");
    let replay_body = response_json(replay).await;
    assert_eq!(replay_body["outcomes"][0]["status"], "active");
    assert_eq!(replay_body["outcomes"][0]["outcome"], "idempotent_noop");

    server.shutdown().await.expect("test server shuts down");
}

/// A replayed declaration re-mints the plan of a Pending Card's incomplete
/// upload under the same upload, which then completes the Card.
///
/// This is how a client recovers a Card whose declaration failed after its
/// commit, during upload initialization or inline completion.
///
/// # Panics
/// Panics when the server cannot start, a declaration or its replay is not
/// created, the replay returns no plan or a different upload, or the upload
/// does not activate the Card.
#[tokio::test(flavor = "current_thread")]
async fn declaration_replay_remints_incomplete_upload_plan() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-upload-replay", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let (status, declared) = send_json(
        &server,
        &jwt,
        heavy_declaration_request("upload-replay-001"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{declared}");
    let (status, replayed) = send_json(
        &server,
        &jwt,
        heavy_declaration_request("upload-replay-001"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{replayed}");
    assert_eq!(replayed["outcomes"][0]["status"], "pending");
    let entry = &replayed["upload_plans"][0]["entries"][0];
    assert_eq!(entry["relative_path"], "prompt.txt");
    assert_eq!(
        entry["upload_id"], declared["upload_plans"][0]["entries"][0]["upload_id"],
        "a replay re-mints the plan of the same upload"
    );

    let put = Request::builder()
        .method(Method::PUT)
        .uri(
            entry["plan"]["data"]["put_url"]
                .as_str()
                .expect("local plan names its URL"),
        )
        .body(Body::from("a"))
        .expect("upload request builds");
    let (status, body) = send_json(&server, &jwt, put).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let card_uid: CardUid =
        serde_json::from_value(replayed["outcomes"][0]["card_ref"]["uid"].clone())
            .expect("response contains card UID");
    let complete = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/test-tenant-1/cards/{card_uid}/complete"
        ))
        .header("Idempotency-Key", "upload-replay-001")
        .body(Body::empty())
        .expect("card completion request builds");
    let (status, body) = send_json(&server, &jwt, complete).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["outcomes"][0]["status"], "active");

    server.shutdown().await.expect("test server shuts down");
}

/// The production reconciler retries a missing artifact and activates the Card
/// after the object becomes available; the client's upload completion,
/// arriving after that activation already completed the upload, still
/// succeeds. Both completions record the upload's intake under the
/// declaring user who started it, so they are the same row: the inventory
/// keeps exactly one, attributed to that user and not to the reconciler.
///
/// # Panics
/// Panics when registration, the object write, reconciliation, the late
/// completion or the inventory read fails, or the inventory holds another
/// row or attribution.
#[tokio::test(flavor = "current_thread")]
async fn card_reconciler_recovers_after_storage_retry() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { id: writer, jwt } = server
        .bootstrap_user("registry-reconciler-recovery", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(&jwt, heavy_declaration_request("reconcile-recovery-001"))
        .await
        .expect("heavy registration responds");
    let body = response_json(response).await;
    let card_uid: CardUid = serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
        .expect("response contains card UID");
    let upload_url = body["upload_plans"][0]["entries"][0]["plan"]["data"]["put_url"]
        .as_str()
        .expect("local upload plan contains a URL");
    let upload_id = body["upload_plans"][0]["entries"][0]["upload_id"]
        .as_str()
        .expect("upload entry names its upload")
        .to_owned();

    assert_awaits_client_upload(&server, &card_uid).await;
    make_reconciliation_due(&server, &card_uid).await;
    wait_for_reconciliation_state(&server, &card_uid, 1, "pending").await;

    assert!(upload_url.starts_with("/v1/tenants/test-tenant-1/cards/upload/local/"));
    let upload_path = upload_url.to_owned();
    let upload = Request::builder()
        .method(Method::PUT)
        .uri(upload_path)
        .body(Body::from("a"))
        .expect("local upload request builds");
    assert_eq!(
        server
            .oneshot_authenticated(&jwt, upload)
            .await
            .expect("local upload responds")
            .status(),
        StatusCode::OK
    );
    make_reconciliation_due(&server, &card_uid).await;

    for _ in 0..100 {
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let state: (String, String, i32) = sqlx::query_as(
            "SELECT status, reconcile_status, reconcile_attempts \
               FROM wyrd.cards WHERE card_uid = $1",
        )
        .bind(card_uid.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("card state reads");
        conn.commit().await.expect("card state read commits");
        if state == ("active".to_owned(), "idle".to_owned(), 0) {
            let complete = Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/upload/{upload_id}/complete"
                ))
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"protocol": "single_put", "data": {}}).to_string(),
                ))
                .expect("upload completion request builds");
            let response = server
                .oneshot_authenticated(&jwt, complete)
                .await
                .expect("late upload completion responds");
            let status = response.status();
            let body = response_json(response).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            server
                .flush_bifrost()
                .await
                .expect("inventory rows publish");
            let rows = server
                .retained_records(
                    server.data_tenant_id(),
                    format!(
                        "SELECT CAST(sub_principal_id AS VARCHAR), CAST(act_principal_id AS VARCHAR) \
                         FROM bifrost.storage.objects WHERE intake_id = '{upload_id}'"
                    ),
                )
                .await
                .expect("the inventory reads");
            let writer = Some(writer.to_string());
            assert_eq!(
                rows,
                vec![vec![writer.clone(), writer]],
                "one intake row, the declarer's"
            );
            server.shutdown().await.expect("test server shuts down");
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("reconciler did not recover the Card after the object upload");
}

/// The production reconciler dead-letters exactly the third failed attempt and
/// records it as reconciliation lineage in the same durable state transition.
///
/// # Panics
/// Panics when the server cannot start, declaration or reconciliation reads
/// fail, or the dead-letter state, error metadata, or attempt count differ.
#[tokio::test(flavor = "current_thread")]
async fn card_reconciler_dead_letters_after_three_failures() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-reconciler-dead-letter", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(&jwt, heavy_declaration_request("reconcile-dead-letter-001"))
        .await
        .expect("heavy registration responds");
    let body = response_json(response).await;
    let card_uid: CardUid = serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
        .expect("response contains card UID");

    make_reconciliation_due(&server, &card_uid).await;
    wait_for_reconciliation_state(&server, &card_uid, 1, "pending").await;
    make_reconciliation_due(&server, &card_uid).await;
    wait_for_reconciliation_state(&server, &card_uid, 2, "pending").await;
    make_reconciliation_due(&server, &card_uid).await;
    wait_for_reconciliation_state(&server, &card_uid, 3, "dead_lettered").await;

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let metadata: (String, String, Option<String>, Option<String>, i32) = sqlx::query_as(
        "SELECT reconcile_status, reconcile_kind, reconcile_last_error_code, \
                reconcile_last_error_message, reconcile_attempts \
           FROM wyrd.cards WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("dead-letter metadata reads");
    assert_eq!(metadata.0, "dead_lettered");
    assert_eq!(metadata.1, "declaration");
    assert!(
        metadata.2.is_some(),
        "dead letter stores the stable error code"
    );
    assert!(
        metadata.3.is_some(),
        "dead letter stores the inspectable error message"
    );
    assert_eq!(
        metadata.4, 3,
        "dead letter records its attempt count as reconciliation lineage"
    );
    conn.commit().await.expect("dead-letter read commits");

    sleep(Duration::from_millis(1_200)).await;
    let (status, attempts) = reconciliation_state(&server, &card_uid).await;
    assert_eq!(status, "dead_lettered");
    assert_eq!(attempts, 3, "dead-lettered Card receives no fourth attempt");
    server.shutdown().await.expect("test server shuts down");
}

/// A delete that finds no Card still records its one received verdict.
///
/// The not-found transaction commits nothing, yet the authorization verdict
/// is retained exactly once.
///
/// # Panics
/// Panics when the server cannot start, the delete is not a 404, or the
/// retained verdict rows are not exactly one `allowed`.
#[tokio::test(flavor = "current_thread")]
async fn delete_by_ref_not_found_records_one_decision() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-delete-missing", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("writer bootstrap returned a non-user principal");
    };

    let request = Request::builder()
        .method(Method::DELETE)
        .uri("/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=never-registered&version=1.0.0")
        .body(Body::empty())
        .expect("delete request builds");
    let response = server
        .oneshot_authenticated(&jwt, request)
        .await
        .expect("delete responds");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    server
        .await_audit_retained()
        .await
        .expect("audit is retained");
    let decisions: Vec<String> = server
        .retained_audit_records(
            server.data_tenant_id(),
            "outcome",
            "operation = 'card.declaration.delete' AND resource LIKE '%never-registered%'",
        )
        .await
        .expect("delete decisions read")
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert_eq!(decisions, vec!["allowed".to_owned()]);
    server.shutdown().await.expect("test server shuts down");
}

/// Backend cleanup failure leaves a committed tombstone and retryable blob state.
#[tokio::test(flavor = "current_thread")]
async fn delete_storage_failure_preserves_cleanup_state() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-delete-storage-failure", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("writer bootstrap returned a non-user principal");
    };
    let card_uid = seed_dependency(
        &server,
        server.data_tenant_id(),
        "delete-storage-failure",
        "active",
    )
    .await;
    let moved_storage_root = storage_root.path().with_extension("moved");
    std::fs::rename(storage_root.path(), &moved_storage_root)
        .expect("storage root moves out of the configured path");
    std::fs::write(storage_root.path(), b"not a directory")
        .expect("broken storage root is created");

    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!(
            "/v1/tenants/test-tenant-1/cards/by-uid/Prompt/{card_uid}"
        ))
        .body(Body::empty())
        .expect("delete request builds");
    let response = server
        .oneshot_authenticated(&jwt, request)
        .await
        .expect("delete responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(
        status,
        StatusCode::from_u16(507).expect("507 is a valid status")
    );
    assert_eq!(body["code"], "WYRD_REGISTRY_507_ARTIFACT_VERIFY_FAILED");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let card_status: String =
        sqlx::query_scalar("SELECT status FROM wyrd.cards WHERE card_uid = $1")
            .bind(card_uid.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("card state reads");
    assert_eq!(card_status, "deleted");
    conn.commit().await.expect("assertion transaction commits");
    // Shut down first: a live server's background storage work can recreate
    // the root between removing the broken file and restoring the directory.
    server.shutdown().await.expect("test server shuts down");
    std::fs::remove_file(storage_root.path()).expect("broken storage root removes");
    std::fs::rename(&moved_storage_root, storage_root.path()).expect("storage root restores");
}

/// A blob storage failure refuses declaration, leaves the Card Pending with its
/// blob reconciliation scheduled, and the idempotent retry completes it.
///
/// # Panics
/// Panics when the server cannot start, the declaration succeeds while storage
/// is broken, the Card is not left `pending` with no blob URI, a recorded
/// failure time, and a pending `blob` reconciliation, or the retry after
/// storage recovers does not activate it.
#[tokio::test(flavor = "current_thread")]
async fn blob_storage_failure_leaves_card_pending_for_reconcile() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let moved_storage_root = storage_root.path().with_extension("moved");
    std::fs::rename(storage_root.path(), &moved_storage_root)
        .expect("storage root moves out of the configured path");
    std::fs::write(storage_root.path(), b"not a directory")
        .expect("broken storage root is created");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-blob-storage-failure", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let response = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("blob-storage-failure", "blob-storage-failure-001"),
        )
        .await
        .expect("registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_ne!(status, StatusCode::CREATED);
    assert!(body["code"].as_str().is_some());

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens after storage failure");
    let failure_state: (
        String,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT status, card_blob_uri, blob_failed_at, reconcile_kind, reconcile_status \
             FROM wyrd.cards WHERE name = 'blob-storage-failure'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("pending card state reads");
    assert_eq!(failure_state.0, "pending");
    assert!(failure_state.1.is_none());
    assert!(failure_state.2.is_some());
    assert_eq!(failure_state.3, "blob");
    assert_eq!(failure_state.4, "pending");
    conn.commit().await.expect("assertion transaction commits");

    std::fs::remove_file(storage_root.path()).expect("broken storage root removes");
    std::fs::rename(&moved_storage_root, storage_root.path()).expect("storage root restores");
    let response = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("blob-storage-failure", "blob-storage-failure-001"),
        )
        .await
        .expect("retried registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["outcomes"][0]["status"], "active", "{body}");
    assert!(body["outcomes"][0]["card_blob_uri"].as_str().is_some());

    server.shutdown().await.expect("test server shuts down");
}

/// Reject a cyclic sibling graph before reserving an idempotency operation.
#[tokio::test(flavor = "current_thread")]
async fn dependency_cycle_rejects_before_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-cycle-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let response = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "cycle-001",
                json!({ "submissions": [
                    {
                        "apiVersion": "wyrd/v1", "kind": "Service",
                        "metadata": { "name": "cycle-a", "version": "1.0.0" },
                        "spec": { "components": [{ "alias": "b", "ref": { "sibling": {
                            "kind": "Service", "name": "cycle-b", "version": "1.0.0"
                        }}}] }, "artifacts": []
                    },
                    {
                        "apiVersion": "wyrd/v1", "kind": "Service",
                        "metadata": { "name": "cycle-b", "version": "1.0.0" },
                        "spec": { "components": [{ "alias": "a", "ref": { "sibling": {
                            "kind": "Service", "name": "cycle-a", "version": "1.0.0"
                        }}}] }, "artifacts": []
                    }
                ] }),
            ),
        )
        .await
        .expect("cyclic registration responds");
    let cycle_status = response.status();
    let cycle_body = response_json(response).await;
    assert_eq!(cycle_status, StatusCode::BAD_REQUEST, "{cycle_body}");
    assert_eq!(cycle_body["code"], "WYRD_REGISTRY_400_DEPENDENCY_CYCLE");

    server.shutdown().await.expect("test server shuts down");
}

/// Reject malformed Service peer composition through the raw authenticated HTTP route.
#[tokio::test(flavor = "current_thread")]
async fn service_peer_composition_rejects_before_registry_resolution() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-composition-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let invalid_component = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "invalid-component-001",
                json!({ "submissions": [{
                    "apiVersion": "wyrd/v1",
                    "kind": "Service",
                    "metadata": {
                        "name": "component-service",
                        "version": "1.0.0"
                    },
                    "spec": { "components": [{
                        "alias": "quality",
                        "ref": {
                            "kind": "Verifier",
                            "name": "quality",
                            "version": "1.0.0"
                        }
                    }] },
                    "artifacts": []
                }] }),
            ),
        )
        .await
        .expect("invalid component registration responds");
    assert_eq!(invalid_component.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(invalid_component).await["code"],
        "WYRD_SPEC_400_INVALID_SERVICE_COMPONENT_KIND"
    );

    let orphan_peer = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "orphan-peer-001",
                json!({ "submissions": [
                    {
                        "apiVersion": "wyrd/v1",
                        "kind": "Service",
                        "metadata": {
                            "name": "orphan-service",
                            "version": "1.0.0"
                        },
                        "spec": {},
                        "artifacts": []
                    },
                    {
                        "apiVersion": "wyrd/v1",
                        "kind": "Verifier",
                        "metadata": {
                            "name": "orphan-quality",
                            "version": "1.0.0"
                        },
                        "spec": assertion_verifier_spec(),
                        "artifacts": []
                    }
                ] }),
            ),
        )
        .await
        .expect("orphan peer registration responds");
    assert_eq!(orphan_peer.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(orphan_peer).await["code"],
        "WYRD_SPEC_400_UNBOUND_VERIFIER_PEER"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Canonical hashing replays an identical graph authored in another wire order.
#[tokio::test(flavor = "current_thread")]
async fn wire_order_permutation_replays_identical_graph() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-order-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let first = server
        .oneshot_authenticated(&jwt, three_card_composite_request("wire-order-001"))
        .await
        .expect("first registration responds");
    let first_status = first.status();
    let first_body = response_json(first).await;
    assert_eq!(first_status, StatusCode::CREATED, "{first_body}");
    let replay = server
        .oneshot_authenticated(
            &jwt,
            permuted_three_card_composite_request("wire-order-001"),
        )
        .await
        .expect("permuted registration responds");
    let replay_status = replay.status();
    let replay_body = response_json(replay).await;
    assert_eq!(replay_status, StatusCode::CREATED, "{replay_body}");
    assert_eq!(replay_body["root"], first_body["root"]);
    assert_eq!(replay_body["outcomes"].as_array().map(Vec::len), Some(3));
    assert!(
        replay_body["outcomes"]
            .as_array()
            .expect("outcomes are an array")
            .iter()
            .all(|outcome| outcome["outcome"] == "idempotent_noop")
    );

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// Public Card reads preserve graph relationships, pagination, tenant isolation, and tombstones.
async fn card_reads_list_latest_and_delete_are_tenant_safe() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("registry-reads-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("writer bootstrap returned a non-user principal");
    };
    let Bootstrap::User {
        jwt: denied_jwt, ..
    } = server
        .bootstrap_user("registry-reads-denied", &[])
        .await
        .expect("denied user bootstraps")
    else {
        panic!("denied bootstrap returned a non-user principal");
    };

    let registered = server
        .oneshot_authenticated(&jwt, three_card_composite_request("reads-001"))
        .await
        .expect("composite registration responds");
    let registered_status = registered.status();
    let registered_body = response_json(registered).await;
    assert_eq!(registered_status, StatusCode::CREATED, "{registered_body}");
    let outcomes = registered_body["outcomes"]
        .as_array()
        .expect("registration outcomes are an array");
    let service = outcomes
        .iter()
        .find(|outcome| outcome["card_ref"]["kind"] == "Service")
        .expect("service outcome exists");
    let prompt = outcomes
        .iter()
        .find(|outcome| outcome["card_ref"]["kind"] == "Prompt")
        .expect("prompt outcome exists");
    let prompt_name = prompt["card_ref"]["name"]
        .as_str()
        .expect("prompt name exists");
    let service_uid = service["card_ref"]["uid"]
        .as_str()
        .expect("service UID exists")
        .to_owned();

    let by_uid = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/by-uid/Service/{service_uid}"
                ))
                .body(Body::empty())
                .expect("UID read request builds"),
        )
        .await
        .expect("UID read responds");
    assert_eq!(by_uid.status(), StatusCode::OK);
    let service_body = response_json(by_uid).await;
    assert_eq!(service_body["card"]["status"]["phase"], "active");
    assert!(
        !service_body["card"]["relationships"]["outbound"]
            .as_array()
            .expect("outbound relationships are an array")
            .is_empty()
    );

    let by_ref = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name={prompt_name}&version=1.0.0"
                ))
                .body(Body::empty())
                .expect("ref read request builds"),
        )
        .await
        .expect("ref read responds");
    assert_eq!(by_ref.status(), StatusCode::OK);
    let prompt_body = response_json(by_ref).await;
    assert_eq!(prompt_body["card"]["metadata"]["name"], "composite-prompt");
    // The Prompt's read names what it references; the Cards using it are
    // `cards.related`, never part of the read.
    assert_eq!(prompt_body["card"]["relationships"], json!({}));

    let latest = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/tenants/test-tenant-1/cards/Prompt/composite-prompt/latest")
                .body(Body::empty())
                .expect("latest read request builds"),
        )
        .await
        .expect("latest read responds");
    assert_eq!(latest.status(), StatusCode::OK);
    assert_eq!(
        response_json(latest).await["card"]["metadata"]["version"],
        "1.0.0"
    );

    let versions = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/tenants/test-tenant-1/cards/Prompt/composite-prompt/versions")
                .body(Body::empty())
                .expect("versions request builds"),
        )
        .await
        .expect("versions responds");
    assert_eq!(versions.status(), StatusCode::OK);
    assert_eq!(
        response_json(versions).await["versions"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let first_page = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri("/v1/tenants/test-tenant-1/cards?limit=2")
                .body(Body::empty())
                .expect("list request builds"),
        )
        .await
        .expect("list responds");
    let first_page_status = first_page.status();
    let first_page_body = response_json(first_page).await;
    assert_eq!(first_page_status, StatusCode::OK, "{first_page_body}");
    assert_eq!(first_page_body["items"].as_array().map(Vec::len), Some(2));
    let cursor = first_page_body["next_cursor"]
        .as_str()
        .expect("list returns a cursor");
    let second_page = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards?limit=2&cursor={cursor}"
                ))
                .body(Body::empty())
                .expect("cursor list request builds"),
        )
        .await
        .expect("cursor list responds");
    assert_eq!(second_page.status(), StatusCode::OK);
    assert_eq!(
        response_json(second_page).await["items"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let denied = server
        .oneshot_authenticated(
            &denied_jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/by-uid/Service/{service_uid}"
                ))
                .body(Body::empty())
                .expect("denied read request builds"),
        )
        .await
        .expect("denied read responds");
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let deleted = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::DELETE)
                .uri("/v1/tenants/test-tenant-1/cards/by-ref?kind=Service&name=composite-service&version=1.0.0")
                .body(Body::empty())
                .expect("delete request builds"),
        )
        .await
        .expect("delete responds");
    let deleted_status = deleted.status();
    let deleted_body = response_json(deleted).await;
    assert_eq!(deleted_status, StatusCode::OK, "{deleted_body}");
    assert_eq!(deleted_body["deleted"], true);

    let deleted_read = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/by-uid/Service/{service_uid}"
                ))
                .body(Body::empty())
                .expect("deleted read request builds"),
        )
        .await
        .expect("deleted read responds");
    assert_eq!(deleted_read.status(), StatusCode::NOT_FOUND);

    server.shutdown().await.expect("test server shuts down");
}

/// Seed the active dependencies every bound-Service declaration names.
///
/// Inserts the `vb-prompt` Prompt and the `vb-drift` Custom Drift Verifier.
///
/// # Panics
/// Panics when a fixture row cannot be inserted.
async fn seed_binding_dependencies(server: &WyrdTestServer) {
    let tenant = server.data_tenant_id();
    seed_dependency(server, tenant, "vb-prompt", "active").await;
    seed_card(
        server,
        tenant,
        "Verifier",
        "vb-drift",
        latency_drift_spec(),
        "active",
    )
    .await;
}

/// Create the connection `body` describes through the public route as the
/// administrator `jwt`; returns its identity.
///
/// # Panics
/// Panics when the create is refused or answers no identity.
async fn connect(
    server: &WyrdTestServer,
    jwt: &str,
    body: &Value,
) -> wyrd_spec::ids::OperatorConnectionId {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/operator-connections")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("connection request builds"),
        )
        .await
        .expect("connection create responds");
    let status = response.status();
    let view = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    serde_json::from_value(view["connection_id"].clone()).expect("the view names its identity")
}

/// Create the `ops-slack` connection through the public route and store the
/// `ops-alerts` destination that posts `text` through it.
///
/// # Panics
/// Panics when an administrator, the connection, or the destination cannot be
/// created.
async fn seed_alerts(server: &WyrdTestServer, text: &str) -> wyrd_spec::ids::DestinationId {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("alerts-admin", &["admin"])
        .await
        .expect("administrator bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    connect(
        server,
        &jwt,
        &json!({ "provider": "slack", "name": "ops-slack", "workspace_id": "T0001",
                 "bot_token": "xoxb-registry-tests" }),
    )
    .await;
    server
        .seed_destination(
            "ops-alerts",
            &json!({ "kind": "slack", "connection": "ops-slack", "channel_id": "C0001",
                     "text": text }),
        )
        .await
        .expect("destination stores")
}

/// The daily schedule bound Services declare.
fn daily_schedule() -> Value {
    json!({ "kind": "schedule", "cron": "0 2 * * *" })
}

/// Build a Service-root declaration whose Service and component both own a binding.
///
/// The Service-level binding runs the drift Verifier on `runs_on` and sends
/// one inline HTTP request on failure; the `assistant` component binding runs
/// the same Verifier on its own daily schedule. `second_alias` adds a
/// second component occurrence under that alias so the alias-uniqueness
/// refusal can reuse the builder.
fn bound_service_request(
    service_name: &str,
    runs_on: Value,
    second_alias: Option<&str>,
    idempotency_key: &str,
) -> Request<Body> {
    request_with_body(
        idempotency_key,
        bound_service_body(service_name, runs_on, second_alias),
    )
}

/// The JSON declaration body [`bound_service_request`] posts.
///
/// Returned separately so a test can rewrite one binding, such as its
/// `on_failure` list, before posting it with [`request_with_body`].
fn bound_service_body(service_name: &str, runs_on: Value, second_alias: Option<&str>) -> Value {
    let agent_ref = json!({ "sibling": {
        "kind": "Agent", "name": "vb-agent", "version": "1.0.0"
    } });
    let mut components = vec![json!({
        "alias": "assistant",
        "ref": agent_ref,
        "verified_by": [{
            "verifier": {
                "kind": "Verifier", "name": "vb-drift", "version": "1.0.0"
            },
            "runs_on": { "kind": "schedule", "cron": "0 3 * * *" }
        }]
    })];
    if let Some(alias) = second_alias {
        components.push(json!({ "alias": alias, "ref": agent_ref }));
    }
    json!({ "submissions": [
            {
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": { "name": service_name, "version": "1.0.0" },
                "spec": {
                    "components": components,
                    "verified_by": [{
                        "verifier": {
                            "kind": "Verifier", "name": "vb-drift",
                            "version": "1.0.0"
                        },
                        "runs_on": runs_on,
                        "on_failure": [{
                            "kind": "http", "method": "post",
                            "url": "https://hooks.example.test/verification-failed"
                        }]
                    }]
                },
                "artifacts": []
            },
            {
                "apiVersion": "wyrd/v1", "kind": "Agent",
                "metadata": { "name": "vb-agent", "version": "1.0.0" },
                "spec": { "prompt": {
                    "kind": "Prompt", "name": "vb-prompt", "version": "1.0.0"
                }, "execution_route": {"kind": "native"} },
                "artifacts": []
            }
        ] })
}

/// Read one Card by UID through the public route as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn read_card(server: &WyrdTestServer, jwt: &str, kind: &str, uid: &str) -> Response<Body> {
    server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/cards/by-uid/{kind}/{uid}"
                ))
                .body(Body::empty())
                .expect("UID read request builds"),
        )
        .await
        .expect("UID read responds")
}

/// One projected binding's owner activity, subject occurrence key, and
/// schedule cursor.
type BindingActivityRow = (Option<DateTime<Utc>>, String, Option<DateTime<Utc>>);

/// Read every binding of `owner` with its family account's activity at that
/// exact root, ordered by subject occurrence key in byte order, so the
/// owner's own `$owner` binding precedes every component alias.
///
/// # Panics
/// Panics when the tenant connection or the read fails.
async fn owner_activity(server: &WyrdTestServer, owner: Uuid) -> Vec<BindingActivityRow> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let rows = sqlx::query_as(
        "SELECT a.last_authenticated_at, b.subject_occurrence_key, b.next_run_at \
           FROM wyrd.verification_bindings b \
           JOIN wyrd.cards c ON c.card_uid = b.owner_card_uid \
           LEFT JOIN wyrd.auth_service_accounts p \
             ON p.restriction_kind = c.kind AND p.restriction_name = c.name \
            AND p.status <> 'deleted' \
           LEFT JOIN wyrd.workload_activity a \
             ON a.workload_card_uid = b.owner_card_uid AND a.principal_id = p.id \
          WHERE b.owner_card_uid = $1 \
          ORDER BY b.subject_occurrence_key COLLATE \"C\"",
    )
    .bind(owner)
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("activity reads");
    conn.commit().await.expect("assertion transaction commits");
    rows
}

/// Served binding IDs are stable, authorized, tenant-isolated, and activate
/// only through the owner's real API-key exchange.
///
/// Declares a Service owning a scheduled Service-level binding with an HTTP
/// reaction, plus a component binding on its own schedule; checks the
/// activation and reaction are frozen by their canonical digests; then reads `status.verification.binding_ids`
/// through the public route, re-applies the identical graph, and checks the
/// under-privileged and cross-tenant reads. Before any exchange it proves
/// declaration wrote no `wyrd.verifier_executions` row for the owner.
/// Finally it exchanges an API key for the Service family's runtime account,
/// selecting the Service as root, through `/auth/token` and proves that
/// exchange stamped the owner's activity
/// and armed both schedule cursors, the component's inherited from its owner. An unarmable schedule and a repeated component alias are refused
/// before any write.
///
/// # Panics
/// Panics when the server fails to start or stop, a bootstrap or fixture
/// write fails, a route fails to respond, or any status, error code, binding
/// identity, execution-absence, or activity assertion does not hold.
#[tokio::test(flavor = "current_thread")]
async fn owner_status_serves_stable_binding_ids_and_exchange_activates() {
    let server = wyrd_testing::WyrdTestServerBuilder::default()
        .start_bound()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("binding-status-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let Bootstrap::User {
        jwt: denied_jwt, ..
    } = server
        .bootstrap_user("binding-status-denied", &[])
        .await
        .expect("denied user bootstraps")
    else {
        panic!("denied bootstrap returned a non-user principal");
    };
    let tenant = server.data_tenant_id();
    seed_binding_dependencies(&server).await;
    let schedule = daily_schedule();

    let bad_cron = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request(
                "vb-bad-cron",
                json!({ "kind": "schedule", "cron": "not a cron" }),
                None,
                "vb-bad-cron-operation",
            ),
        )
        .await
        .expect("bad-cron registration responds");
    assert_eq!(bad_cron.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(bad_cron).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "vb-bad-cron-operation", "vb-bad-cron").await;

    let never = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request(
                "vb-never-cron",
                json!({ "kind": "schedule", "cron": "0 0 30 2 *" }),
                None,
                "vb-never-cron-operation",
            ),
        )
        .await
        .expect("never-firing registration responds");
    assert_eq!(never.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(never).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "vb-never-cron-operation", "vb-never-cron").await;

    let reserved = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request(
                "vb-reserved-alias",
                schedule.clone(),
                Some(wyrd_spec::card::verifier::OWNER_OCCURRENCE_KEY),
                "vb-reserved-alias-operation",
            ),
        )
        .await
        .expect("reserved-alias registration responds");
    assert_eq!(reserved.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(reserved).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "vb-reserved-alias-operation", "vb-reserved-alias").await;

    let duplicate = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request(
                "vb-dup-alias",
                schedule.clone(),
                Some("assistant"),
                "vb-dup-alias-operation",
            ),
        )
        .await
        .expect("duplicate-alias registration responds");
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(duplicate).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "vb-dup-alias-operation", "vb-dup-alias").await;

    let registered = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request("vb-service", schedule.clone(), None, "vb-first-operation"),
        )
        .await
        .expect("bound registration responds");
    let registered_status = registered.status();
    let registered_body = response_json(registered).await;
    assert_eq!(registered_status, StatusCode::CREATED, "{registered_body}");
    let outcome_uid = |kind: &str| {
        registered_body["outcomes"]
            .as_array()
            .expect("registration outcomes are an array")
            .iter()
            .find(|outcome| outcome["card_ref"]["kind"] == kind)
            .and_then(|outcome| outcome["card_ref"]["uid"].as_str())
            .expect("outcome UID exists")
            .to_owned()
    };
    let service_uid = outcome_uid("Service");
    let agent_uid = outcome_uid("Agent");

    let service = response_json(read_card(&server, &jwt, "Service", &service_uid).await).await;
    let binding_ids = service["card"]["status"]["verification"]["binding_ids"].clone();
    let ids = binding_ids
        .as_array()
        .expect("Service status lists binding IDs");
    assert_eq!(ids.len(), 2, "Service-level and component bindings");
    for id in ids {
        let id = Uuid::parse_str(id.as_str().expect("binding ID is a string"))
            .expect("binding ID is a UUID");
        assert_eq!(id.get_version_num(), 7);
    }
    assert!(
        service["card"]["spec"]["verified_by"][0]
            .get("binding_id")
            .is_none(),
        "authored spec is not rewritten"
    );
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let (activation, reactions): (String, Value) = sqlx::query_as(
        "SELECT trigger_digest, operators FROM wyrd.verification_bindings \
          WHERE owner_card_uid = $1 AND subject_occurrence_key = '$owner'",
    )
    .bind(Uuid::parse_str(&service_uid).expect("service UID parses"))
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("frozen targets read");
    conn.commit().await.expect("assertion transaction commits");
    let digest = |body: &Value| {
        wyrd_spec::envelope::SpecHash::of(body)
            .expect("authored body hashes")
            .to_string()
    };
    assert_eq!(activation, digest(&schedule));
    assert_eq!(
        reactions,
        json!([{ "digest": digest(&json!({
            "kind": "http", "method": "post",
            "url": "https://hooks.example.test/verification-failed"
        })) }]),
        "a reaction is frozen as its canonical digest"
    );
    let agent = response_json(read_card(&server, &jwt, "Agent", &agent_uid).await).await;
    assert!(
        agent["card"]["status"].get("verification").is_none(),
        "a subject that owns no binding serves no verification status"
    );

    let reapplied = server
        .oneshot_authenticated(
            &jwt,
            bound_service_request("vb-service", schedule.clone(), None, "vb-reapply-operation"),
        )
        .await
        .expect("re-applied registration responds");
    assert!(reapplied.status().is_success());
    let service = response_json(read_card(&server, &jwt, "Service", &service_uid).await).await;
    assert_eq!(
        service["card"]["status"]["verification"]["binding_ids"], binding_ids,
        "re-apply preserves binding identity"
    );

    let denied = read_card(&server, &denied_jwt, "Service", &service_uid).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let other_tenant = server
        .seed_tenant("binding-status-other")
        .await
        .expect("second tenant seeds");
    let Bootstrap::Machine {
        api_key: other_key, ..
    } = server
        .bootstrap_service_in_tenant(other_tenant, "binding-status-foreign", &["editor"])
        .await
        .expect("foreign reader bootstraps")
    else {
        panic!("service bootstrap returned a non-machine principal");
    };
    let other_jwt = server
        .exchange_api_key(&other_key)
        .await
        .expect("foreign key exchanges");
    let foreign = read_card(&server, &other_jwt, "Service", &service_uid).await;
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);

    let service_ref: wyrd_spec::reference::CardRef = serde_json::from_value(json!({
        "kind": "Service", "name": "vb-service", "version": "1.0.0"
    }))
    .expect("service ref decodes");
    let Bootstrap::Machine { api_key, .. } = server
        .credential_registered_service(&service_ref, &[])
        .await
        .expect("registered Service is credentialed")
    else {
        panic!("credentialed Service returned a non-machine principal");
    };
    let service_uid = Uuid::parse_str(&service_uid).expect("service UID parses");
    assert!(
        owner_activity(&server, service_uid)
            .await
            .iter()
            .all(|(seen, _, cursor)| seen.is_none() && cursor.is_none()),
        "registration alone never activates the owner"
    );
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let registered_executions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.verifier_executions \
          WHERE owner_card_uid = $1 OR card_uid = $1",
    )
    .bind(service_uid)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("verifier execution count reads");
    conn.commit().await.expect("assertion transaction commits");
    assert_eq!(
        registered_executions, 0,
        "registration alone never enqueues an execution"
    );

    machine_auth(&server, &api_key, service_uid)
        .bearer()
        .await
        .expect("owner API key exchanges");
    let rows = owner_activity(&server, service_uid).await;
    assert_eq!(rows.len(), 2);
    let seen = rows[0].0.expect("API-key exchange records owner activity");
    assert_eq!(rows[0].1, wyrd_spec::card::verifier::OWNER_OCCURRENCE_KEY);
    assert_eq!(rows[1].1, "assistant");
    for (_, occurrence, cursor) in &rows {
        assert!(
            cursor.expect("first exchange arms the schedule") > seen,
            "{occurrence}: the armed cursor is the next future boundary"
        );
    }

    server.shutdown().await.expect("test server shuts down");
}

/// List `principal`'s retained registration audit rows as (permission,
/// outcome), sorted.
///
/// # Panics
/// Panics when the Scribe outbox does not settle or the retained read fails.
async fn declaration_audits(server: &WyrdTestServer, principal: Uuid) -> Vec<(String, String)> {
    server
        .await_audit_retained()
        .await
        .expect("audit is retained");
    let mut rows: Vec<(String, String)> = server
        .retained_audit_records(
            server.data_tenant_id(),
            "permission, outcome",
            &format!("operation = 'card.declaration.create' AND sub_principal_id = '{principal}'"),
        )
        .await
        .expect("audit rows read")
        .into_iter()
        .map(|record| {
            let mut fields = record.into_iter().map(Option::unwrap_or_default);
            (
                fields.next().unwrap_or_default(),
                fields.next().unwrap_or_default(),
            )
        })
        .collect();
    rows.sort();
    rows
}

/// A declaration with reactions also needs `destinations:invoke`, audited
/// once.
///
/// A caller holding only `cards:write` declares a bound Service without
/// reactions with one allowed `cards:write` row, but an HTTP or destination
/// reaction is refused with the stable 403, writes no Card, principal,
/// binding, or operation, and audits the allowed `cards:write` and the denied
/// `destinations:invoke`. A caller also granted the one named destination
/// commits a declaration naming it with exactly one allowed row per
/// permission, and is still refused an HTTP reaction.
///
/// # Panics
/// Panics when the server fails to start or stop, a fixture write fails, a
/// route fails to respond, or any status, write, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn reactions_require_destinations_invoke() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    seed_binding_dependencies(&server).await;
    let alerts = seed_alerts(&server, "failed").await;
    let card_write = wyrd_runtime::Permission::card_write();
    let alerts_invoke =
        wyrd_runtime::Permission::destination(alerts, wyrd_spec::auth::Action::Invoke);
    server
        .seed_role("vb_cards_only", std::slice::from_ref(&card_write))
        .await
        .expect("cards-only role seeds");
    server
        .seed_role("vb_cards_and_alerts", &[card_write, alerts_invoke])
        .await
        .expect("cards-and-alerts role seeds");
    let Bootstrap::User {
        jwt: cards_only,
        id: cards_only_id,
        ..
    } = server
        .bootstrap_user("vb-cards-only-user", &["vb_cards_only"])
        .await
        .expect("cards-only user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let Bootstrap::User {
        jwt: both,
        id: both_id,
        ..
    } = server
        .bootstrap_user("vb-both-user", &["vb_cards_and_alerts"])
        .await
        .expect("cards-and-alerts user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let with_on_failure = |name: &str, on_failure: Value| reacting_body(name, &on_failure);
    let allowed = |permission: &str| (permission.to_owned(), "allowed".to_owned());
    let denied = |permission: &str| (permission.to_owned(), "denied".to_owned());

    let free = server
        .oneshot_authenticated(
            &cards_only,
            request_with_body("vb-free-operation", with_on_failure("vb-free", json!([]))),
        )
        .await
        .expect("reaction-free registration responds");
    let free_status = free.status();
    assert_eq!(
        free_status,
        StatusCode::CREATED,
        "{}",
        response_json(free).await
    );
    assert_eq!(
        declaration_audits(&server, cards_only_id.as_uuid()).await,
        vec![allowed("cards:write")],
        "reaction-free registration spends only cards:write"
    );

    let refused = [
        (
            "vb-http",
            json!([{
                "kind": "http", "method": "post",
                "url": "https://hooks.example.test/verification-failed"
            }]),
        ),
        (
            "vb-destination",
            json!([{ "kind": "destination", "destination": "ops-alerts" }]),
        ),
    ];
    for (name, on_failure) in refused {
        let operation = format!("{name}-operation");
        let response = server
            .oneshot_authenticated(
                &cards_only,
                request_with_body(&operation, with_on_failure(name, on_failure)),
            )
            .await
            .expect("reacting registration responds");
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
        assert_eq!(
            response_json(response).await["code"],
            "WYRD_PERMISSION_403_DENIED_RBAC"
        );
        assert_no_declaration_writes(&server, &operation, name).await;
    }
    assert_eq!(
        declaration_audits(&server, cards_only_id.as_uuid()).await,
        vec![
            allowed("cards:write"),
            allowed("cards:write"),
            allowed("cards:write"),
            denied("destinations:invoke"),
            denied("destinations:invoke"),
        ],
        "each refusal records the evaluated cards:write and the destinations:invoke denial"
    );

    let accepted = server
        .oneshot_authenticated(
            &both,
            request_with_body(
                "vb-both-operation",
                with_on_failure(
                    "vb-both",
                    json!([{ "kind": "destination", "destination": "ops-alerts" }]),
                ),
            ),
        )
        .await
        .expect("authorized reacting registration responds");
    let accepted_status = accepted.status();
    assert_eq!(
        accepted_status,
        StatusCode::CREATED,
        "{}",
        response_json(accepted).await
    );
    assert_eq!(
        declaration_audits(&server, both_id.as_uuid()).await,
        vec![allowed("cards:write"), allowed("destinations:invoke")],
        "one allowed row per evaluated permission commits with the registration"
    );
    let http = server
        .oneshot_authenticated(
            &both,
            request_with_body(
                "vb-both-http-operation",
                with_on_failure(
                    "vb-both-http",
                    json!([{ "kind": "http", "method": "post", "url": "https://hooks.example.test/a" }]),
                ),
            ),
        )
        .await
        .expect("HTTP reaction registration responds");
    assert_eq!(
        http.status(),
        StatusCode::FORBIDDEN,
        "one destination's grant does not reach an arbitrary HTTP target"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Set the `on_failure` list of the bound Service `name`'s own binding, whose
/// component binding stays as [`bound_service_body`] builds it.
fn reacting_body(name: &str, on_failure: &Value) -> Value {
    let mut body = bound_service_body(name, daily_schedule(), None);
    body["submissions"][0]["spec"]["verified_by"][0]["on_failure"] = on_failure.clone();
    body
}

/// A destination cannot be removed while any accepted binding names it,
/// whether a schedule activates that binding or only a caller does, and the
/// manual binding stays out of scheduling. Two bindings sharing one reaction
/// hold it once; a destination no Card names is removable.
///
/// # Panics
/// Panics when the declaration is refused, a referenced destination is
/// removed, the unreferenced one is held, or the manual binding is projected.
#[tokio::test(flavor = "current_thread")]
async fn every_accepted_binding_holds_its_destination() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    seed_binding_dependencies(&server).await;
    seed_card(
        &server,
        server.data_tenant_id(),
        "Verifier",
        "vb-manual",
        latency_drift_spec(),
        "active",
    )
    .await;
    seed_alerts(&server, "failed").await;
    for name in ["scheduled", "manual", "component", "unused"] {
        server
            .seed_destination(
                name,
                &json!({ "kind": "slack", "connection": "ops-slack", "channel_id": "C0002",
                         "text": "failed" }),
            )
            .await
            .expect("destination stores");
    }
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("vb-holder", &["editor"])
        .await
        .expect("editor bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let to = |name: &str| json!({ "kind": "destination", "destination": name });
    let manual = |reactions: Value| {
        json!({ "verifier": { "kind": "Verifier", "name": "vb-manual", "version": "1.0.0" },
                "on_failure": reactions })
    };
    let mut body = reacting_body("vb-held", &json!([to("scheduled"), to("ops-alerts")]));
    let spec = &mut body["submissions"][0]["spec"];
    spec["verified_by"]
        .as_array_mut()
        .expect("bindings are a list")
        .push(manual(json!([to("manual"), to("ops-alerts")])));
    spec["components"][0]["verified_by"]
        .as_array_mut()
        .expect("component bindings are a list")
        .push(manual(json!([to("component")])));
    let (status, receipt) = declare_json(
        &server,
        &jwt,
        "vb-held-operation",
        body["submissions"].clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{receipt}");

    let owner = outcomes_named(&receipt, "Service", "vb-held")[0]["card_ref"]["uid"]
        .as_str()
        .expect("the receipt names the Service UID")
        .to_owned();
    let scheduled: Vec<String> = scheduled_bindings(&server, &owner)
        .await
        .into_iter()
        .map(|(_, verifier, _)| verifier)
        .collect();
    assert_eq!(
        scheduled,
        ["vb-drift", "vb-drift"],
        "only the activated bindings are projected"
    );
    for (name, held) in [
        ("scheduled", true),
        ("manual", true),
        ("component", true),
        ("ops-alerts", true),
        ("unused", false),
    ] {
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let removed = sqlx::query("DELETE FROM wyrd.destinations WHERE name = $1")
            .bind(name)
            .execute(&mut **conn.transaction())
            .await;
        if held {
            let refused = removed.expect_err(name);
            assert!(
                refused
                    .as_database_error()
                    .is_some_and(sqlx::error::DatabaseError::is_foreign_key_violation),
                "{name}: {refused}"
            );
        } else {
            assert_eq!(removed.expect("the removal runs").rows_affected(), 1);
        }
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Declaring 50 reactions costs exactly the statements declaring one does.
///
/// A caller granted each destination singly costs one destination read and
/// one connection read to authorize and validate, one of each to fence, and
/// one write of every reference. A caller granted each HTTP connection singly
/// and naming a different one in every request costs the same two connection
/// reads, and reads and references no destination.
///
/// # Panics
/// Panics when the server or a seed fails, a declaration is refused, or
/// either statement count differs.
#[tokio::test(flavor = "current_thread")]
async fn reactions_cost_the_same_however_many_are_declared() {
    let capture = StatementCapture::installed(&["reactions.request"]);
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    seed_binding_dependencies(&server).await;
    let mut grants = vec![wyrd_runtime::Permission::card_write()];
    grants.push(wyrd_runtime::Permission::destination(
        seed_alerts(&server, "failed").await,
        wyrd_spec::auth::Action::Invoke,
    ));
    let mut names = vec!["ops-alerts".to_owned()];
    for n in 1..50 {
        let name = format!("alerts-{n}");
        let stored = server
            .seed_destination(
                &name,
                &json!({ "kind": "slack", "connection": "ops-slack", "channel_id": "C0002",
                         "text": "failed" }),
            )
            .await
            .expect("destination stores");
        grants.push(wyrd_runtime::Permission::destination(
            stored,
            wyrd_spec::auth::Action::Invoke,
        ));
        names.push(name);
    }
    server
        .seed_role("vb_each_alert", &grants)
        .await
        .expect("role seeds");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("vb-budget", &["vb_each_alert"])
        .await
        .expect("caller bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let alerts: Vec<Value> = names
        .iter()
        .map(|name| json!({ "kind": "destination", "destination": name }))
        .collect();
    assert_eq!(
        reaction_costs(&server, &capture, &jwt, "vb-alerts", &alerts).await,
        (2, 2, 1)
    );

    let Bootstrap::User { jwt: admin, .. } = server
        .bootstrap_user("hooks-admin", &["admin"])
        .await
        .expect("administrator bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let mut grants = vec![
        wyrd_runtime::Permission::card_write(),
        wyrd_runtime::Permission::destinations_invoke(),
    ];
    let mut hooks = Vec::new();
    for n in 0..50 {
        let name = format!("hooks-{n}");
        let origin = format!("https://hooks-{n}.example.test");
        let connection = connect(
            &server,
            &admin,
            &json!({ "provider": "http", "name": name, "origin": origin,
                     "auth": { "scheme": "header", "name": "X-Api-Key", "value": "hook-key" } }),
        )
        .await;
        grants.push(wyrd_runtime::Permission::connection(
            connection,
            wyrd_spec::auth::Action::Use,
        ));
        hooks.push(json!({
            "kind": "http", "method": "post", "url": format!("{origin}/failed"),
            "auth": { "scheme": "header", "name": "x-api-key", "connection": name }
        }));
    }
    server
        .seed_role("vb_each_hook", &grants)
        .await
        .expect("role seeds");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("vb-hook-budget", &["vb_each_hook"])
        .await
        .expect("caller bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    assert_eq!(
        reaction_costs(&server, &capture, &jwt, "vb-hooks", &hooks).await,
        (0, 2, 0)
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Declare the first and then all of `reactions` as `jwt`, on Services named
/// after `prefix`, and prove both cost the same statements; returns how many
/// read destinations, read connections, and write destination references.
///
/// # Panics
/// Panics when a declaration is refused or the two costs differ.
async fn reaction_costs(
    server: &WyrdTestServer,
    capture: &StatementCapture,
    jwt: &str,
    prefix: &str,
    reactions: &[Value],
) -> (usize, usize, usize) {
    let mut costs = Vec::new();
    // Authentication reads are cached after the first request.
    for (label, count) in [("warm", 1), ("one", 1), ("all", reactions.len())] {
        let name = format!("{prefix}-{label}");
        let request = request_with_body(
            &format!("{name}-operation"),
            reacting_body(&name, &json!(reactions[..count])),
        );
        capture.take();
        let response = server
            .oneshot_authenticated(jwt, request)
            .instrument(tracing::info_span!("reactions.request"))
            .await
            .expect("declaration responds");
        let statements = capture.take();
        let status = response.status();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            response_json(response).await
        );
        let naming = |table: &str| {
            statements
                .iter()
                .filter(|(_, sql)| sql.contains(table))
                .count()
        };
        costs.push((
            statements.len(),
            naming("FROM wyrd.destinations"),
            naming("FROM wyrd.operator_connections"),
            naming("wyrd.card_destination_references"),
        ));
    }
    assert_eq!(costs[1], costs[2], "the cost does not grow with reactions");
    (costs[2].1, costs[2].2, costs[2].3)
}

/// A declaration persists only the objects it was authorized for: while its
/// write waits on the Verifier it binds, the destination it names is replaced
/// under the same name, disabled, or loses its connection, and the write is
/// refused with nothing stored. An edit that keeps the destination leaves the
/// declaration accepted.
///
/// # Panics
/// Panics when the server or a seed fails, the write never waits, or a
/// declaration answers anything but its expected status, code and writes.
#[tokio::test]
async fn a_reaction_object_changed_while_declaring_is_refused() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    seed_binding_dependencies(&server).await;
    seed_alerts(&server, "failed").await;
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("vb-racer", &["editor"])
        .await
        .expect("editor bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    for (name, change, undo, code) in [
        (
            "vb-edited",
            "UPDATE wyrd.destinations SET revision = revision + 1",
            "SELECT 1",
            None,
        ),
        (
            "vb-disabled",
            "UPDATE wyrd.destinations SET status = 'disabled'",
            "UPDATE wyrd.destinations SET status = 'active'",
            Some("WYRD_SPEC_400_DESTINATION_UNAVAILABLE"),
        ),
        (
            "vb-disconnected",
            "UPDATE wyrd.operator_connections SET status = 'disabled'",
            "UPDATE wyrd.operator_connections SET status = 'active'",
            Some("WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE"),
        ),
        (
            "vb-replaced",
            "DELETE FROM wyrd.destinations WHERE name = 'second-alerts'",
            "SELECT 1",
            Some("WYRD_SPEC_400_DESTINATION_UNAVAILABLE"),
        ),
    ] {
        let destination = if name == "vb-replaced" {
            server
                .seed_destination(
                    "second-alerts",
                    &json!({ "kind": "slack", "connection": "ops-slack",
                             "channel_id": "C0002", "text": "failed" }),
                )
                .await
                .expect("destination stores");
            "second-alerts"
        } else {
            "ops-alerts"
        };
        let mut gate = superuser.begin().await.expect("gate opens");
        sqlx::query("SELECT 1 FROM wyrd.cards WHERE name = 'vb-drift' FOR UPDATE")
            .execute(&mut *gate)
            .await
            .expect("the Verifier locks");
        let on_failure = json!([{ "kind": "destination", "destination": destination }]);
        let ((status, body), ()) = tokio::join!(
            async {
                let submissions = reacting_body(name, &on_failure)["submissions"].clone();
                declare_json(&server, &jwt, name, submissions).await
            },
            async {
                wait_for_lock_waits(&superuser, 1).await;
                sqlx::query(change)
                    .execute(&superuser)
                    .await
                    .expect("the object changes");
                if name == "vb-replaced" {
                    server
                        .seed_destination(
                            destination,
                            &json!({ "kind": "slack", "connection": "ops-slack",
                                     "channel_id": "C0666", "text": "failed" }),
                        )
                        .await
                        .expect("another destination takes the name");
                }
                gate.commit().await.expect("gate releases");
            },
        );
        match code {
            None => assert_eq!(status, StatusCode::CREATED, "{name}: {body}"),
            Some(code) => {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
                assert_eq!(body["code"], code, "{name}: {body}");
                assert_no_declaration_writes(&server, name, name).await;
            }
        }
        sqlx::query(undo)
            .execute(&superuser)
            .await
            .expect("the object is restored");
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Declare the bound `vb-live` Service at `version` and return its Service UID.
///
/// # Panics
/// Panics when the declaration route fails to respond, refuses the graph, or
/// returns no Service outcome UID.
async fn register_live(server: &WyrdTestServer, jwt: &str, version: &str) -> Uuid {
    let mut body = bound_service_body("vb-live", daily_schedule(), None);
    body["submissions"][0]["metadata"]["version"] = json!(version);
    let response = server
        .oneshot_authenticated(
            jwt,
            request_with_body(&format!("vb-live-{version}-operation"), body),
        )
        .await
        .expect("live registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let uid = body["outcomes"]
        .as_array()
        .expect("registration outcomes are an array")
        .iter()
        .find(|outcome| outcome["card_ref"]["kind"] == "Service")
        .and_then(|outcome| outcome["card_ref"]["uid"].as_str())
        .expect("Service outcome UID exists");
    Uuid::parse_str(uid).expect("Service UID parses")
}

/// The `vb-live` Service reference at `version`.
///
/// # Panics
/// Panics when the reference does not decode.
fn live_ref(version: &str) -> CardRef {
    serde_json::from_value(json!({
        "kind": "Service", "name": "vb-live", "version": version
    }))
    .expect("live ref decodes")
}

/// Read the recorded workload activity whose account or root is `value`.
///
/// Returns each row's account id and last qualifying exchange, so a caller
/// can read one account's activity or every account active at one root;
/// principal ids and Card UIDs never collide.
///
/// # Panics
/// Panics when the tenant connection or the read fails.
async fn principal_activity(server: &WyrdTestServer, value: Uuid) -> Vec<(Uuid, DateTime<Utc>)> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let rows = sqlx::query_as(
        "SELECT principal_id, last_authenticated_at FROM wyrd.workload_activity \
          WHERE principal_id = $1 OR workload_card_uid = $1",
    )
    .bind(value)
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("workload activity reads");
    conn.commit().await.expect("assertion transaction commits");
    rows
}

/// The family runtime account of the exact root `owner` and its last
/// qualifying exchange at that root.
///
/// # Panics
/// Panics when the tenant connection or the read fails, or the root's family
/// has no live account.
async fn owner_principal(server: &WyrdTestServer, owner: Uuid) -> (Uuid, Option<DateTime<Utc>>) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let row = sqlx::query_as(
        "SELECT p.id, a.last_authenticated_at \
           FROM wyrd.cards c \
           JOIN wyrd.auth_service_accounts p \
             ON p.restriction_kind = c.kind AND p.restriction_name = c.name \
            AND p.status <> 'deleted' \
           LEFT JOIN wyrd.workload_activity a \
             ON a.workload_card_uid = c.card_uid AND a.principal_id = p.id \
          WHERE c.card_uid = $1",
    )
    .bind(owner)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("one family account owns the root");
    conn.commit().await.expect("assertion transaction commits");
    row
}

/// The schedule cursor of `owner`'s Service-level binding.
///
/// # Panics
/// Panics when the owner has no Service-level binding.
async fn schedule_cursor(server: &WyrdTestServer, owner: Uuid) -> Option<DateTime<Utc>> {
    owner_activity(server, owner)
        .await
        .into_iter()
        .find(|(_, occurrence, _)| occurrence == wyrd_spec::card::verifier::OWNER_OCCURRENCE_KEY)
        .expect("owner has a Service-level binding")
        .2
}

/// Move `principal`'s recorded activity at `root` past the default
/// inactivity window, so the gate lapses on the database's own clock, and
/// return the stamp it now carries.
///
/// # Panics
/// Panics when the tenant connection or the update fails.
async fn lapse_activity(server: &WyrdTestServer, root: Uuid, principal: Uuid) -> DateTime<Utc> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let lapsed = sqlx::query_scalar(
        "UPDATE wyrd.workload_activity \
            SET last_authenticated_at = statement_timestamp() - INTERVAL '25 hours' \
          WHERE workload_card_uid = $1 AND principal_id = $2 RETURNING last_authenticated_at",
    )
    .bind(root)
    .bind(principal)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("activity ages");
    conn.commit().await.expect("assertion transaction commits");
    lapsed
}

/// Evaluate every binding admission gate of `owner` on the database clock.
///
/// # Panics
/// Panics when the tenant connection, the binding list, or an activity read
/// fails, or a listed binding has no activity row.
async fn owner_gates(server: &WyrdTestServer, owner: Uuid) -> Vec<bool> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT binding_id FROM wyrd.verification_bindings WHERE owner_card_uid = $1",
    )
    .bind(owner)
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("owner bindings list");
    let mut gates = Vec::with_capacity(ids.len());
    for id in ids {
        let id = wyrd_spec::ids::BindingId::new(id).expect("stored binding ID is UUIDv7");
        let activity = binding_activity(&mut conn, id, InactivityTimeout::default())
            .await
            .expect("binding activity reads")
            .expect("listed binding has activity");
        gates.push(activity.active);
    }
    conn.commit().await.expect("assertion transaction commits");
    gates
}

/// Build a real client over the bound server that authenticates with `key`
/// and selects the exact workload root `root`.
///
/// # Panics
/// Panics when the server is not bound, `root` is not a Card UID, or the
/// client auth cannot build.
fn machine_auth(server: &WyrdTestServer, key: &SecretString, root: Uuid) -> Arc<AuthMiddleware> {
    let config = ClientConfig {
        http: HttpConfig {
            base_url: server
                .base_url()
                .expect("bound server has a URL")
                .to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    AuthMiddleware::new(
        &config,
        ResolvedCredential::ApiKey(SecretString::clone(key)),
    )
    .expect("client auth builds")
    .for_workload(CardUid::from_uuid(root).expect("root is a Card UID"))
}

/// Runtime activity follows only qualifying exchanges at the exact owner root.
///
/// Declares two A/B versions of one bound Service, whose family has one
/// runtime account, and drives a real client through `/auth/token` selecting
/// each version as root. The first API-key exchange activates only the exact
/// version, arms its schedule cursor, and — through the component binding —
/// activates every binding of that Service. A cached-token request, an idle
/// client whose token went stale, a Card-free automation principal's
/// exchange, and a delegation exchange in which the owner acts for a user
/// write no activity. A second replica sharing the principal and a
/// request-driven stale-token re-exchange renew the one shared timestamp
/// without moving the armed cursor. The other version stays independently
/// gated until its own exchange. Idle expiry after the default window closes
/// the gate; reauthentication reopens it, and the occurrences missed during
/// the lapse are skipped without backfill so the schedule resumes at the next
/// future boundary. Card deletion closes only that version's gate, and
/// suspending the family account closes the rest.
///
/// # Panics
/// Panics when the server fails to start or stop, a fixture or route call
/// fails, or any activity, cursor, or gate expectation does not hold.
#[tokio::test(flavor = "current_thread")]
async fn runtime_activity_follows_only_qualifying_exchanges() {
    // 33s access tokens go stale (within the client's 30s skew) after ~3s.
    let server = wyrd_testing::WyrdTestServerBuilder::default()
        .with_access_ttl(chrono::Duration::seconds(33))
        .start_bound()
        .await
        .expect("test server starts");
    seed_binding_dependencies(&server).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("vb-live-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let a_owner = register_live(&server, &jwt, "1.0.0").await;
    let b_owner = register_live(&server, &jwt, "2.0.0").await;
    let credential = |version: &'static str| {
        let server = &server;
        async move {
            let Bootstrap::Machine { id, api_key, .. } = server
                .credential_registered_service(&live_ref(version), &["editor"])
                .await
                .expect("registered Service is credentialed")
            else {
                panic!("credentialed Service returned a non-machine principal");
            };
            (id, api_key)
        }
    };
    let (replica_one_id, replica_one) = credential("1.0.0").await;
    let (replica_two_id, replica_two) = credential("1.0.0").await;
    let (b_id, b_key) = credential("2.0.0").await;
    let (a_principal, seen) = owner_principal(&server, a_owner).await;
    assert_eq!(seen, None, "registration and credentialing never activate");
    for id in [replica_one_id, replica_two_id, b_id] {
        assert_eq!(
            id.as_uuid(),
            a_principal,
            "every release and replica shares the family's one runtime account"
        );
    }

    let client = machine_auth(&server, &replica_one, a_owner);
    let token = client.bearer().await.expect("first exchange succeeds");
    let (_, first) = owner_principal(&server, a_owner).await;
    let first = first.expect("the exact owner's first exchange records activity");
    let cursor = schedule_cursor(&server, a_owner)
        .await
        .expect("the first exchange arms the schedule");
    assert!(cursor > first, "the cursor is the next future boundary");
    assert!(
        owner_activity(&server, a_owner)
            .await
            .iter()
            .all(|(stamp, _, _)| *stamp == Some(first)),
        "component bindings inherit the Service activity"
    );
    assert_eq!(owner_principal(&server, b_owner).await.1, None);
    assert!(owner_gates(&server, b_owner).await.iter().all(|g| !g));

    let cached = client.bearer().await.expect("cached token returns");
    assert_eq!(cached.expose(), token.expose(), "a fresh token is reused");
    let read = read_card(&server, token.expose(), "Service", &a_owner.to_string()).await;
    assert_eq!(read.status(), StatusCode::OK);
    let automation = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/principals")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "name": "vb-automation", "assignments": [{ "role": "editor", "scope": "all" }] }).to_string(),
                ))
                .expect("automation request builds"),
        )
        .await
        .expect("automation creation responds");
    assert_eq!(automation.status(), StatusCode::OK);
    let automation = response_json(automation).await;
    let automation_id = Uuid::parse_str(
        automation["principal_id"]
            .as_str()
            .expect("automation principal id"),
    )
    .expect("automation principal id parses");
    server
        .exchange_api_key(&SecretString::from(
            automation["credential"]
                .as_str()
                .expect("automation credential")
                .to_owned(),
        ))
        .await
        .expect("Card-free automation exchanges");
    assert_eq!(
        principal_activity(&server, automation_id).await,
        Vec::new(),
        "a rootless automation exchange records no activity"
    );
    server
        .delegate(&jwt, token.expose(), TokenAudience::Wyrd)
        .await
        .expect("delegation exchanges");
    assert_eq!(
        owner_principal(&server, a_owner).await.1,
        Some(first),
        "delegation never renews owner activity"
    );
    assert_eq!(
        owner_principal(&server, b_owner).await.1,
        None,
        "cached requests never activate an owner"
    );

    let replica = machine_auth(&server, &replica_two, a_owner);
    replica.bearer().await.expect("replica exchange succeeds");
    assert_eq!(
        principal_activity(&server, a_owner).await.len(),
        1,
        "replicas share the one account's activity at the exact root"
    );
    let (principal, renewed) = owner_principal(&server, a_owner).await;
    assert_eq!(principal, a_principal);
    let renewed = renewed.expect("replica exchange renews activity");
    assert!(renewed >= first);
    assert_eq!(schedule_cursor(&server, a_owner).await, Some(cursor));

    sleep(Duration::from_secs(4)).await;
    assert_eq!(
        owner_principal(&server, a_owner).await.1,
        Some(renewed),
        "an idle client does not re-exchange on staleness alone"
    );
    let refreshed = client.bearer().await.expect("stale token re-exchanges");
    assert_ne!(
        refreshed.expose(),
        token.expose(),
        "a stale token is replaced"
    );
    let restamped = owner_principal(&server, a_owner)
        .await
        .1
        .expect("re-exchange keeps activity");
    assert!(
        restamped > renewed,
        "request-driven re-exchange renews activity"
    );
    assert_eq!(
        schedule_cursor(&server, a_owner).await,
        Some(cursor),
        "renewal never moves an armed cursor"
    );

    machine_auth(&server, &b_key, b_owner)
        .bearer()
        .await
        .expect("the other version exchanges");
    let b_seen = owner_principal(&server, b_owner)
        .await
        .1
        .expect("the other version activates on its own exchange");
    assert_eq!(owner_principal(&server, a_owner).await.1, Some(restamped));
    assert!(b_seen >= restamped);

    assert!(owner_gates(&server, a_owner).await.iter().all(|g| *g));
    assert!(owner_gates(&server, b_owner).await.iter().all(|g| *g));
    let lapsed = lapse_activity(&server, a_owner, a_principal).await;
    assert!(
        owner_gates(&server, a_owner).await.iter().all(|g| !g),
        "the default inactivity window closes the gate"
    );
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.verification_bindings \
            SET next_run_at = statement_timestamp() - INTERVAL '3 days' \
          WHERE owner_card_uid = $1",
    )
    .bind(a_owner)
    .execute(&mut **conn.transaction())
    .await
    .expect("cursor ages through the lapse");
    conn.commit().await.expect("cursor commits");
    machine_auth(&server, &replica_one, a_owner)
        .bearer()
        .await
        .expect("reauthentication after the lapse exchanges");
    let reactivated = owner_principal(&server, a_owner)
        .await
        .1
        .expect("reauthentication records activity");
    assert!(reactivated > lapsed);
    assert!(owner_gates(&server, a_owner).await.iter().all(|g| *g));
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let queue = VerifierExecutionQueue::default();
    let state = server.state();
    let authority =
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox()));
    let mut outcomes = Vec::new();
    while let Some(due) = queue
        .claim_due(&mut conn, &[])
        .await
        .expect("scheduler claims")
    {
        let accepted = match due.owner() {
            Some((owner, root)) => authority
                .resolve(&mut conn, owner, root)
                .await
                .expect("owner authority resolves")
                .ok(),
            None => None,
        };
        let tick = queue
            .schedule_due(&mut conn, due, accepted)
            .await
            .expect("scheduler ticks")
            .outcome;
        outcomes.push(tick.outcome);
    }
    let (executions, cursor_ahead): (i64, f64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM wyrd.verifier_executions WHERE owner_card_uid = $1), \
                (SELECT EXTRACT(EPOCH FROM next_run_at - statement_timestamp())::float8 \
                   FROM wyrd.verification_bindings \
                  WHERE owner_card_uid = $1 AND subject_occurrence_key = '$owner')",
    )
    .bind(a_owner)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("schedule state reads");
    conn.commit().await.expect("scheduler commits");
    assert_eq!(
        outcomes,
        vec![ScheduleOutcome::Skipped(ScheduleSkip::Missed); 2],
        "both bindings' lapsed occurrences are skipped, not backfilled"
    );
    assert_eq!(
        executions, 0,
        "no execution is enqueued for a missed occurrence"
    );
    assert!(
        cursor_ahead > 0.0 && cursor_ahead <= 86_400.0,
        "the schedule resumes at the next future daily boundary: {cursor_ahead}s"
    );

    let delete = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::DELETE)
                .uri("/v1/tenants/test-tenant-1/cards/by-ref?kind=Service&name=vb-live&version=2.0.0")
                .body(Body::empty())
                .expect("delete request builds"),
        )
        .await
        .expect("delete responds");
    assert!(delete.status().is_success(), "{}", delete.status());
    assert!(
        owner_gates(&server, b_owner).await.iter().all(|g| !g),
        "deleting the owner Card closes the gate"
    );
    assert!(
        owner_gates(&server, a_owner).await.iter().all(|g| *g),
        "deleting one release leaves the other release's gate open"
    );

    let revoke = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/principals/{a_principal}/revoke"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "principal_kind": "service", "reason": "suspend owner" }).to_string(),
                ))
                .expect("revoke request builds"),
        )
        .await
        .expect("revoke responds");
    assert!(revoke.status().is_success(), "{}", revoke.status());
    assert!(
        owner_gates(&server, a_owner).await.iter().all(|g| !g),
        "suspension closes the gate on the next read"
    );
    assert!(server.exchange_api_key(&replica_one).await.is_err());
    assert_eq!(owner_principal(&server, a_owner).await.1, Some(reactivated));

    server.shutdown().await.expect("test server shuts down");
}

/// A Service registration carrying `tables`, with each table schema given.
fn service_with_tables(name: &str, tables: Value, key: &str) -> Request<Body> {
    standalone_card_request("Service", name, json!({ "tables": tables }), key)
}

/// The four-field `tickets` JSON Schema a support Service declares.
fn tickets_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "ticket_id": { "type": "string" },
            "question": { "type": "string" },
            "answer": { "type": "string" },
            "refund": { "type": "boolean" }
        },
        "required": ["ticket_id", "question", "answer", "refund"]
    })
}

/// A Service's declared tables are ensured before it becomes active, and an
/// incompatible or unsupported declaration refuses the declaration first.
///
/// Declaring `ticket-desk` creates `bifrost.datasets.tickets` with exactly its
/// four declared fields; a second Service declaring the same table with the
/// same schema declares against it. A Service declaring `tickets` with a
/// different field is refused with `WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH`
/// and a free-form object schema with `WYRD_VALA_400_SCHEMA_PARSE`; neither
/// leaves any Card, operation, principal, or binding behind, and the stored
/// table keeps its original fields.
///
/// # Panics
/// Panics when the server fails to start or stop, a route call fails, or any
/// status, stable error code, stored field list, or no-write assertion does
/// not hold.
#[tokio::test(flavor = "current_thread")]
async fn service_declared_tables_are_ensured_before_activation() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("table-author", &["editor"])
        .await
        .expect("author bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let tickets = json!([{ "name": "tickets", "schema": tickets_schema() }]);
    let describe = || {
        Request::builder()
            .method(Method::GET)
            .uri("/v1/tenants/test-tenant-1/bifrost/tables/bifrost.datasets/tickets")
            .body(Body::empty())
            .expect("describe request builds")
    };

    for (name, key) in [
        ("ticket-desk", "tables-desk"),
        ("ticket-twin", "tables-twin"),
    ] {
        let registered = server
            .oneshot_authenticated(&jwt, service_with_tables(name, tickets.clone(), key))
            .await
            .expect("registration responds");
        assert_eq!(registered.status(), StatusCode::CREATED, "{name} registers");
    }
    let described = server
        .oneshot_authenticated(&jwt, describe())
        .await
        .expect("describe responds");
    assert_eq!(described.status(), StatusCode::OK);
    let fields: Vec<String> = response_json(described).await["user_fields"]
        .as_array()
        .expect("user fields are a list")
        .iter()
        .map(|field| field["name"].as_str().expect("field has a name").to_owned())
        .collect();
    assert_eq!(fields, ["ticket_id", "question", "answer", "refund"]);

    let mut conflicting = tickets_schema();
    conflicting["properties"]["priority"] = json!({ "type": "integer" });
    let refusals = [
        (
            "ticket-clash",
            json!([{ "name": "tickets", "schema": conflicting }]),
            StatusCode::CONFLICT,
            "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
        ),
        (
            "ticket-freeform",
            json!([{ "name": "freeform", "schema": { "type": "object" } }]),
            StatusCode::BAD_REQUEST,
            "WYRD_VALA_400_SCHEMA_PARSE",
        ),
    ];
    for (name, tables, status, code) in refusals {
        let refused = server
            .oneshot_authenticated(&jwt, service_with_tables(name, tables, name))
            .await
            .expect("refused registration responds");
        assert_eq!(refused.status(), status, "{name}");
        assert_eq!(response_json(refused).await["code"], code, "{name}");
        assert_no_declaration_writes(&server, name, name).await;
    }
    let unchanged = server
        .oneshot_authenticated(&jwt, describe())
        .await
        .expect("describe responds");
    assert_eq!(
        response_json(unchanged).await["user_fields"]
            .as_array()
            .expect("user fields are a list")
            .len(),
        4,
        "the conflicting declaration never altered the stored table"
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Build an auto-versioned Agent declaration whose Prompt is authored inline.
///
/// # Panics
/// Panics through [`native_prompt`] when the declarative Prompt fixture does
/// not compile, or through [`request_with_body`] when the HTTP request cannot
/// be built.
fn inline_agent_request(name: &str, message: &str, idempotency_key: &str) -> Request<Body> {
    request_with_body(
        idempotency_key,
        json!({
            "submissions": [{
                "apiVersion": "wyrd/v1",
                "kind": "Agent",
                "metadata": { "name": name },
                "spec": {
                    "prompt": portable_prompt(message),
                    "execution_route": { "kind": "native" }
                },
                "artifacts": []
            }]
        }),
    )
}

/// The one-message portable Prompt body an Agent's inline `prompt` slot or a
/// Prompt Card's `spec` carries, as validated by `PromptSpec`.
///
/// # Panics
/// Panics when the fixed `openai`/`gpt-4o` portable fixture no longer
/// deserializes as a `PromptSpec`, or its Prompt does not serialize back to
/// JSON.
fn portable_prompt(message: &str) -> Value {
    let spec: wyrd_spec::card::prompt::PromptSpec = serde_json::from_value(json!({
        "provider": "openai",
        "model": "gpt-4o",
        "messages": [{ "role": "user", "content": message }]
    }))
    .expect("portable prompt validates");
    serde_json::to_value(spec.prompt).expect("native prompt serializes")
}

/// Declare one inline Agent and return its response body after asserting success.
///
/// # Panics
/// Panics when the in-process server does not answer, the response body is not
/// JSON, the status is not `201 Created`, or building the request panics.
async fn register_inline_agent(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
    message: &str,
    idempotency_key: &str,
) -> Value {
    let response = server
        .oneshot_authenticated(jwt, inline_agent_request(name, message, idempotency_key))
        .await
        .expect("inline agent registration responds");
    let status = response.status();
    let body = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// Return the response outcome declared for one Card kind.
///
/// # Panics
/// Panics when the body carries no `outcomes` array or no outcome of `kind`.
fn outcome_for<'a>(body: &'a Value, kind: &str) -> &'a Value {
    body["outcomes"]
        .as_array()
        .expect("outcomes are an array")
        .iter()
        .find(|outcome| outcome["card_ref"]["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} outcome in {body}"))
}

/// Read the exact Prompt reference a persisted Agent version pins.
///
/// # Panics
/// Panics when the outcome has no deserializable `card_ref.uid`, the tenant
/// connection or read transaction fails, no live Card has that UID, the stored
/// Card is not an Agent, or its Prompt is still inline instead of a reference.
async fn persisted_agent_prompt(server: &WyrdTestServer, agent: &Value) -> CardRef {
    let uid: CardUid = serde_json::from_value(agent["card_ref"]["uid"].clone())
        .expect("agent outcome carries a uid");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let stored = get_card_by_uid(&mut conn, &uid)
        .await
        .expect("persisted agent loads");
    conn.commit().await.expect("assertion transaction commits");
    let Spec::Agent(spec) = stored.spec else {
        panic!("persisted card is not an Agent");
    };
    let InlineableRef::Ref(prompt) = spec.prompt else {
        panic!("persisted agent prompt is not a card reference");
    };
    prompt
}

#[tokio::test(flavor = "current_thread")]
/// An inline Agent Prompt declares as its own `<agent>-prompt` Card on its
/// own version line, and the Agent pins that exact UID-bearing reference.
///
/// # Panics
/// Panics when the server cannot start or shut down, the editor or viewer cannot
/// bootstrap, a tenant query fails, or any outcome, stored pin, edge count,
/// replay, version change, derived-name refusal, or authorization refusal
/// differs from the declared-Prompt contract.
async fn inline_agent_prompt_materializes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("inline-prompt-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let first = register_inline_agent(&server, &jwt, "inline-agent", "hello", "inline-001").await;
    assert_eq!(first["outcomes"].as_array().map(Vec::len), Some(2));
    assert_eq!(first["root"]["kind"], "Agent");
    let prompt = outcome_for(&first, "Prompt");
    let agent = outcome_for(&first, "Agent");
    assert_eq!(prompt["card_ref"]["name"], "inline-agent-prompt");
    assert_eq!(prompt["outcome"], "declared");
    assert_eq!(prompt["status"], "active");
    let pinned = persisted_agent_prompt(&server, agent).await;
    assert_eq!(
        serde_json::to_value(&pinned).expect("ref serializes"),
        prompt["card_ref"]
    );
    let prompt_uid: CardUid =
        serde_json::from_value(prompt["card_ref"]["uid"].clone()).expect("prompt uid");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let edges: i64 =
        sqlx::query_scalar("SELECT count(*) FROM wyrd.card_relationships WHERE target_uid = $1")
            .bind(prompt_uid.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("relationship count reads");
    conn.commit().await.expect("assertion transaction commits");
    assert_eq!(edges, 1, "the Agent persists one edge to its Prompt");

    let replay = register_inline_agent(&server, &jwt, "inline-agent", "hello", "inline-002").await;
    assert_eq!(outcome_for(&replay, "Prompt")["outcome"], "deduplicated");
    assert_eq!(
        outcome_for(&replay, "Prompt")["card_ref"],
        prompt["card_ref"]
    );
    assert_eq!(outcome_for(&replay, "Agent")["card_ref"], agent["card_ref"]);

    let changed =
        register_inline_agent(&server, &jwt, "inline-agent", "goodbye", "inline-003").await;
    let changed_prompt = outcome_for(&changed, "Prompt");
    assert_eq!(changed_prompt["outcome"], "declared");
    assert_eq!(changed_prompt["card_ref"]["name"], "inline-agent-prompt");
    assert_ne!(
        changed_prompt["card_ref"]["version"],
        prompt["card_ref"]["version"]
    );
    assert_ne!(
        outcome_for(&changed, "Agent")["card_ref"],
        agent["card_ref"]
    );
    assert_eq!(
        persisted_agent_prompt(&server, agent).await,
        pinned,
        "the old Agent version keeps its original Prompt"
    );

    let other = register_inline_agent(&server, &jwt, "other-agent", "hello", "inline-004").await;
    let other_prompt = outcome_for(&other, "Prompt");
    assert_eq!(other_prompt["card_ref"]["name"], "other-agent-prompt");
    assert_ne!(other_prompt["card_ref"]["uid"], prompt["card_ref"]["uid"]);

    let long_name = "a".repeat(60);
    let response = server
        .oneshot_authenticated(
            &jwt,
            inline_agent_request(&long_name, "hello", "inline-005"),
        )
        .await
        .expect("invalid derived name responds");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["code"],
        "WYRD_REGISTRY_400_INVALID_CARD_SPEC"
    );
    assert_no_declaration_writes(&server, "inline-005", &long_name).await;

    let Bootstrap::User { jwt: viewer, .. } = server
        .bootstrap_user("inline-prompt-viewer", &["viewer"])
        .await
        .expect("viewer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let response = server
        .oneshot_authenticated(
            &viewer,
            inline_agent_request("denied-agent", "hello", "inline-006"),
        )
        .await
        .expect("denied registration responds");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_no_declaration_writes(&server, "inline-006", "denied-agent").await;
    assert_no_declaration_writes(&server, "inline-006", "denied-agent-prompt").await;

    server.shutdown().await.expect("test server shuts down");
}

/// Build one exact-pinned Agent submission whose Prompt is authored inline.
///
/// `tool_names` lets a caller change a non-Prompt Agent field under the same pin.
///
/// # Panics
/// Panics through [`native_prompt`] when the inline Prompt fixture does not compile.
fn pinned_inline_agent(name: &str, version: &str, message: &str, tool_names: &[&str]) -> Value {
    json!({
        "apiVersion": "wyrd/v1",
        "kind": "Agent",
        "metadata": { "name": name, "version": version },
        "spec": {
            "prompt": portable_prompt(message),
            "execution_route": { "kind": "native" },
            "tool_names": tool_names
        },
        "artifacts": []
    })
}

/// Build a pinned Service submission whose components reference exact siblings
/// given as `(alias, kind, name, version)`.
fn sibling_service(name: &str, components: &[(&str, &str, &str, &str)]) -> Value {
    let components: Vec<Value> = components
        .iter()
        .map(|(alias, kind, card, version)| {
            json!({ "alias": alias, "ref": { "sibling": {
                "kind": kind, "name": card, "version": version
            } } })
        })
        .collect();
    json!({
        "apiVersion": "wyrd/v1",
        "kind": "Service",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": { "components": components },
        "artifacts": []
    })
}

/// Submit one declaration request and return its status and response body.
///
/// # Panics
/// Panics when the in-process server does not answer the request or the
/// response body is not JSON.
async fn submit(
    server: &WyrdTestServer,
    jwt: &str,
    idempotency_key: &str,
    submissions: Vec<Value>,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(
            jwt,
            request_with_body(idempotency_key, json!({ "submissions": submissions })),
        )
        .await
        .expect("registration responds");
    let status = response.status();
    (status, response_json(response).await)
}

/// Return every response outcome declared for one Card kind and name.
///
/// # Panics
/// Panics when the response body carries no `outcomes` array.
fn outcomes_named<'a>(body: &'a Value, kind: &str, name: &str) -> Vec<&'a Value> {
    body["outcomes"]
        .as_array()
        .expect("outcomes are an array")
        .iter()
        .filter(|outcome| {
            outcome["card_ref"]["kind"] == kind && outcome["card_ref"]["name"] == name
        })
        .collect()
}

/// Count the declaration operations stored for one idempotency key and the
/// live Card rows stored under one name.
///
/// # Panics
/// Panics when the tenant connection or either count query fails.
async fn operation_and_card_counts(
    server: &WyrdTestServer,
    idempotency_key: &str,
    name: &str,
) -> (i64, i64) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let operations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_declaration_operations WHERE idempotency_key = $1",
    )
    .bind(idempotency_key)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("operation count reads");
    let cards: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.cards WHERE name = $1 AND status != 'deleted'",
    )
    .bind(name)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("card count reads");
    conn.commit().await.expect("assertion transaction commits");
    (operations, cards)
}

#[tokio::test(flavor = "current_thread")]
/// Reapplying an unchanged exact Agent pin after its generated Prompt line
/// advanced keeps the Prompt that Agent already pins, while a changed Prompt
/// or Agent field under that pin still conflicts without writes.
///
/// # Panics
/// Panics when the server cannot start, a writer cannot bootstrap, or any
/// declaration outcome, stored pin, edge, or conflict differs from the above.
async fn inline_agent_prompt_reapply_preserves_pin() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("inline-pin-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let a = || pinned_inline_agent("pin-agent", "1.0.0", "a", &[]);
    let (status, first) = submit(&server, &jwt, "inline-pin-001", vec![a()]).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = submit(
        &server,
        &jwt,
        "inline-pin-002",
        vec![pinned_inline_agent("pin-agent", "2.0.0", "b", &[])],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_ne!(
        outcome_for(&second, "Prompt")["card_ref"]["version"],
        outcome_for(&first, "Prompt")["card_ref"]["version"],
        "the second Agent advanced the generated Prompt line"
    );

    let (status, reapplied) = submit(
        &server,
        &jwt,
        "inline-pin-003",
        vec![
            sibling_service("pin-service", &[("desk", "Agent", "pin-agent", "1.0.0")]),
            a(),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{reapplied}");
    let agent = outcome_for(&reapplied, "Agent");
    assert_eq!(agent["card_ref"], outcome_for(&first, "Agent")["card_ref"]);
    assert_eq!(agent["outcome"], "idempotent_noop");
    assert_eq!(
        outcome_for(&reapplied, "Prompt")["card_ref"],
        outcome_for(&first, "Prompt")["card_ref"]
    );
    assert_eq!(
        operation_and_card_counts(&server, "inline-pin-003", "pin-agent-prompt").await,
        (1, 2),
        "no third Prompt version"
    );
    let service_uid: CardUid =
        serde_json::from_value(outcome_for(&reapplied, "Service")["card_ref"]["uid"].clone())
            .expect("service uid");
    let agent_uid: CardUid =
        serde_json::from_value(agent["card_ref"]["uid"].clone()).expect("agent uid");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let edges: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.card_relationships WHERE card_uid = $1 AND target_uid = $2",
    )
    .bind(service_uid.as_uuid())
    .bind(agent_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("relationship count reads");
    conn.commit().await.expect("assertion transaction commits");
    assert_eq!(edges, 1, "the Service binds the reapplied exact Agent");

    for (key, changed) in [
        (
            "inline-pin-004",
            pinned_inline_agent("pin-agent", "1.0.0", "changed", &[]),
        ),
        (
            "inline-pin-005",
            pinned_inline_agent("pin-agent", "1.0.0", "a", &["extra"]),
        ),
    ] {
        let (status, body) = submit(&server, &jwt, key, vec![changed]).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "WYRD_REGISTRY_409_SPEC_DRIFT", "{body}");
        assert_eq!(
            operation_and_card_counts(&server, key, "pin-agent-prompt").await,
            (0, 2),
            "{key} leaves no partial writes"
        );
    }

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// Repeated Prompt selection on one line inside a single composite accounts
/// for the selections this declaration already made: identical bodies reuse
/// one Prompt, different bodies get successive versions, and an authored
/// exact pin that conflicts with stored content still refuses atomically.
///
/// # Panics
/// Panics when the server cannot start, a writer cannot bootstrap, or any
/// declaration outcome, stored pin, row count, or conflict differs from the above.
async fn inline_agent_prompt_reuses_transaction_selection() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("inline-selection-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let (status, twins) = submit(
        &server,
        &jwt,
        "select-001",
        vec![
            sibling_service(
                "twin-service",
                &[
                    ("one", "Agent", "twin-agent", "1.0.0"),
                    ("two", "Agent", "twin-agent", "2.0.0"),
                ],
            ),
            pinned_inline_agent("twin-agent", "1.0.0", "same", &[]),
            pinned_inline_agent("twin-agent", "2.0.0", "same", &[]),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{twins}");
    let prompts = outcomes_named(&twins, "Prompt", "twin-agent-prompt");
    assert_eq!(prompts.len(), 1, "{twins}");
    assert_eq!(prompts[0]["status"], "active");
    for agent in outcomes_named(&twins, "Agent", "twin-agent") {
        assert_eq!(
            serde_json::to_value(persisted_agent_prompt(&server, agent).await)
                .expect("ref serializes"),
            prompts[0]["card_ref"]
        );
    }
    assert_eq!(
        operation_and_card_counts(&server, "select-001", "twin-agent-prompt").await,
        (1, 1)
    );

    let (status, authored) = submit(
        &server,
        &jwt,
        "select-002",
        vec![
            sibling_service(
                "authored-service",
                &[
                    ("prompt", "Prompt", "authored-agent-prompt", "0.1.0"),
                    ("agent", "Agent", "authored-agent", "1.0.0"),
                ],
            ),
            json!({
                "apiVersion": "wyrd/v1",
                "kind": "Prompt",
                "metadata": { "name": "authored-agent-prompt", "version": "0.1.0" },
                "spec": portable_prompt("same"),
                "artifacts": []
            }),
            pinned_inline_agent("authored-agent", "1.0.0", "same", &[]),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{authored}");
    let prompts = outcomes_named(&authored, "Prompt", "authored-agent-prompt");
    assert_eq!(prompts.len(), 1, "{authored}");
    assert_eq!(
        serde_json::to_value(
            persisted_agent_prompt(&server, outcome_for(&authored, "Agent")).await
        )
        .expect("ref serializes"),
        prompts[0]["card_ref"]
    );

    let (status, split) = submit(
        &server,
        &jwt,
        "select-003",
        vec![
            sibling_service(
                "split-service",
                &[
                    ("one", "Agent", "split-agent", "1.0.0"),
                    ("two", "Agent", "split-agent", "2.0.0"),
                ],
            ),
            pinned_inline_agent("split-agent", "1.0.0", "one", &[]),
            pinned_inline_agent("split-agent", "2.0.0", "two", &[]),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{split}");
    let mut versions: Vec<&Value> = outcomes_named(&split, "Prompt", "split-agent-prompt")
        .iter()
        .map(|outcome| &outcome["card_ref"]["version"])
        .collect();
    versions.sort_by_key(ToString::to_string);
    assert_eq!(versions, [&json!("0.1.0"), &json!("0.1.1")], "{split}");

    let (status, clash) = submit(
        &server,
        &jwt,
        "select-004",
        vec![
            sibling_service(
                "clash-service",
                &[
                    ("prompt", "Prompt", "twin-agent-prompt", "0.1.0"),
                    ("agent", "Agent", "clash-agent", "1.0.0"),
                ],
            ),
            json!({
                "apiVersion": "wyrd/v1",
                "kind": "Prompt",
                "metadata": { "name": "twin-agent-prompt", "version": "0.1.0" },
                "spec": portable_prompt("other"),
                "artifacts": []
            }),
            pinned_inline_agent("clash-agent", "1.0.0", "other", &[]),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{clash}");
    assert_eq!(clash["code"], "WYRD_REGISTRY_409_SPEC_DRIFT", "{clash}");
    assert_eq!(
        operation_and_card_counts(&server, "select-004", "clash-agent").await,
        (0, 0)
    );
    assert_eq!(
        operation_and_card_counts(&server, "select-004", "twin-agent-prompt").await,
        (0, 1)
    );

    server.shutdown().await.expect("test server shuts down");
}

/// Invalid authored Prompt declarations are refused by public declaration
/// before anything is persisted.
///
/// Each case is submitted as a standalone Prompt Card and as an inline Agent
/// Prompt through the authenticated route. The shared Prompt compiler refuses
/// it (a standalone refusal names the offending field), so the server stores
/// no operation, Card,
/// relationship, principal, or binding. Refusal happens during decoding and
/// never reaches storage or a provider. Cases cover a templated model,
/// invalid output schemas in the portable and native forms (including
/// malformed nested keywords that fail meta-validation), a media binding
/// declared as two kinds, and invalid literal media sources.
///
/// # Panics
/// Panics when the server cannot start or shut down, the writer cannot
/// bootstrap, a route call or count fails, a case is accepted, or its refusal
/// does not name the offending field.
#[tokio::test(flavor = "current_thread")]
async fn invalid_prompt_authoring_is_refused_before_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("prompt-authoring-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let portable = |extra: Value| {
        let mut prompt = json!({"provider": "openai", "model": "gpt-4o",
                                "messages": [{"role": "user", "content": "hello {{name}}"}]});
        if let (Some(prompt), Value::Object(extra)) = (prompt.as_object_mut(), extra) {
            prompt.extend(extra);
        }
        prompt
    };
    let media =
        |blocks: Value| portable(json!({"messages": [{"role": "user", "content": blocks}]}));
    let cases = [
        (
            "templated-model",
            portable(json!({"model": "{{target}}"})),
            "model",
        ),
        (
            "schema-type",
            portable(
                json!({"response_format": {"type": "object", "properties": {"a": {"type": "text"}}}}),
            ),
            "response_format.properties.a.type",
        ),
        (
            "schema-required",
            portable(json!({"response_format": {"type": "object", "required": "a"}})),
            "response_format.required",
        ),
        (
            "native-schema",
            json!({"provider": "openai", "model": "gpt-4o", "format": "chat_completion",
                   "body": {"messages": [{"role": "user", "content": "hi"}],
                            "response_format": {"type": "json_schema", "json_schema": {"name": "a", "schema": {"type": "object", "properties": []}}}}}),
            "body.response_format.json_schema.schema.properties",
        ),
        (
            "schema-minimum",
            portable(
                json!({"response_format": {"type": "object", "properties": {"n": {"type": "number", "minimum": "wrong"}}}}),
            ),
            "response_format.properties.n.minimum",
        ),
        (
            "native-schema-defs",
            json!({"provider": "anthropic", "model": "claude", "format": "messages",
                   "body": {"max_tokens": 8, "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                            "output_config": {"format": {"type": "json_schema", "schema": {"type": "object", "$defs": {"item": {"minLength": -1}}}}}}}),
            "body.output_config.format.schema.$defs.item.minLength",
        ),
        (
            "media-kind-conflict",
            media(json!([{"type": "image", "source": "${media:x}"},
                         {"type": "document", "source": "${media:x}"}])),
            "messages.content.source",
        ),
        (
            "media-base64",
            media(
                json!([{"type": "image", "source": {"type": "base64", "mime_type": "image/png", "data": "%%%"}}]),
            ),
            "not valid base64",
        ),
        (
            "media-mime",
            media(
                json!([{"type": "image", "source": {"type": "base64", "mime_type": "application/pdf", "data": "JVBERi0="}}]),
            ),
            "does not match kind",
        ),
    ];
    for (label, prompt, field) in cases {
        let prompt_name = format!("pa-{label}-prompt");
        let agent_name = format!("pa-{label}-agent");
        // The inline slot decodes through the untagged `InlineableRef`, whose
        // refusal keeps the stable code but not the inner field path.
        let submissions = [
            (
                standalone_card_request("Prompt", &prompt_name, prompt.clone(), &prompt_name),
                prompt_name.as_str(),
                field,
            ),
            (
                standalone_card_request(
                    "Agent",
                    &agent_name,
                    json!({"prompt": prompt, "execution_route": {"kind": "native"}}),
                    &agent_name,
                ),
                agent_name.as_str(),
                "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
            ),
        ];
        for (request, name, needle) in submissions {
            let response = server
                .oneshot_authenticated(&jwt, request)
                .await
                .expect("refused registration responds");
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("response body reads");
            let text = String::from_utf8_lossy(&bytes);
            assert!(status.is_client_error(), "{name}: {status} {text}");
            assert!(text.contains(needle), "{name}: {text}");
            assert_no_declaration_writes(&server, name, name).await;
        }
    }

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// The HTTP contract names a Card by kind, name, and version alone.
///
/// A declared Prompt's receipt and stored metadata carry no space, the flat
/// `by-ref` and `latest` reads find it, the removed space route segment is not
/// served, and a submission naming `metadata.space` is refused before
/// persisting.
///
/// # Panics
/// Panics when the server, bootstrap, or a request fails, or a response
/// carries a space, serves the removed route, or accepts a spaced submission.
async fn flat_card_http_contract() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("flat-http-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let get = |uri: &str| {
        Request::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Body::empty())
            .expect("read request builds")
    };
    let delete = |uri: &str| {
        Request::builder()
            .method(Method::DELETE)
            .uri(uri)
            .body(Body::empty())
            .expect("delete request builds")
    };

    let declared = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("flat-http", "flat-http-001"),
        )
        .await
        .expect("declaration responds");
    assert_eq!(declared.status(), StatusCode::CREATED);
    let receipt = response_json(declared).await;
    let card_ref = &receipt["outcomes"][0]["card_ref"];
    assert_eq!(card_ref["kind"], "Prompt");
    assert_eq!(card_ref["name"], "flat-http");
    assert!(card_ref.get("space").is_none(), "{receipt}");

    let by_ref = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=flat-http&version=1.0.0"),
        )
        .await
        .expect("by-ref responds");
    assert_eq!(by_ref.status(), StatusCode::OK);
    let card = response_json(by_ref).await["card"].clone();
    assert_eq!(card["metadata"]["uid"], card_ref["uid"]);
    assert!(card["metadata"].get("space").is_none(), "{card}");

    let latest = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards/Prompt/flat-http/latest"),
        )
        .await
        .expect("latest responds");
    assert_eq!(latest.status(), StatusCode::OK);
    assert_eq!(
        response_json(latest).await["card"]["metadata"]["uid"],
        card_ref["uid"]
    );

    let removed_route = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards/Prompt/default/flat-http/latest"),
        )
        .await
        .expect("removed route responds");
    assert_eq!(removed_route.status(), StatusCode::NOT_FOUND);

    let spaced = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "flat-http-spaced",
                json!({
                    "submissions": [{
                        "apiVersion": "wyrd/v1",
                        "kind": "Prompt",
                        "metadata": {"name": "flat-spaced", "space": "default", "version": "1.0.0"},
                        "spec": {
                            "provider": "openai",
                            "model": "gpt-4o",
                            "messages": [{"role": "user", "content": "hello"}]
                        },
                        "artifacts": []
                    }]
                }),
            ),
        )
        .await
        .expect("spaced declaration responds");
    assert_space_refusal(spaced, "body").await;
    assert_no_declaration_writes(&server, "flat-http-spaced", "flat-spaced").await;

    let nested = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "flat-http-nested",
                json!({
                    "submissions": [{
                        "apiVersion": "wyrd/v1",
                        "kind": "Agent",
                        "metadata": {"name": "flat-nested", "version": "1.0.0"},
                        "spec": {
                            "prompt": {
                                "kind": "Prompt",
                                "name": "flat-http",
                                "space": "default",
                                "version": "1.0.0"
                            },
                            "execution_route": {"kind": "native"}
                        },
                        "artifacts": []
                    }]
                }),
            ),
        )
        .await
        .expect("nested spaced declaration responds");
    assert_eq!(nested.status(), StatusCode::BAD_REQUEST);
    let problem = response_json(nested).await;
    assert_eq!(
        problem["code"], "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
        "{problem}"
    );
    assert!(problem.to_string().contains("space"), "{problem}");
    assert_no_declaration_writes(&server, "flat-http-nested", "flat-nested").await;

    let listed = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards?kind=Prompt&space=default"),
        )
        .await
        .expect("spaced list responds");
    assert_space_refusal(listed, "query").await;
    let versions = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards/Prompt/flat-http/versions?space=default"),
        )
        .await
        .expect("spaced versions read responds");
    assert_space_refusal(versions, "query").await;

    let uid = card_ref["uid"].clone();
    for space in ["default", "nowhere"] {
        let selector = format!(
            "/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=flat-http&version=1.0.0&space={space}"
        );
        let read = server
            .oneshot_authenticated(&jwt, get(&selector))
            .await
            .expect("spaced by-ref read responds");
        assert_space_refusal(read, "query").await;
        let deleted = server
            .oneshot_authenticated(&jwt, delete(&selector))
            .await
            .expect("spaced by-ref delete responds");
        assert_space_refusal(deleted, "query").await;
        let kept = server
            .oneshot_authenticated(
                &jwt,
                get("/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=flat-http&version=1.0.0"),
            )
            .await
            .expect("flat read after refused delete responds");
        assert_eq!(kept.status(), StatusCode::OK);
        let card = response_json(kept).await["card"].clone();
        assert_eq!(card["metadata"]["uid"], uid);
        assert_eq!(card["status"]["phase"], "active", "{card}");
    }

    let unparsable = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/cards")
                .header(header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", "flat-http-syntax")
                .body(Body::from("{\"submissions\": ["))
                .expect("syntax request builds"),
        )
        .await
        .expect("syntax refusal responds");
    assert_eq!(unparsable.status(), StatusCode::BAD_REQUEST);
    let untyped = server
        .oneshot_authenticated(
            &jwt,
            Request::builder()
                .method(Method::POST)
                .uri("/v1/tenants/test-tenant-1/cards")
                .header("Idempotency-Key", "flat-http-untyped")
                .body(Body::from("{}"))
                .expect("content-type request builds"),
        )
        .await
        .expect("content-type refusal responds");
    assert_eq!(untyped.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let removed = server
        .oneshot_authenticated(
            &jwt,
            delete(
                "/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=flat-http&version=1.0.0",
            ),
        )
        .await
        .expect("flat delete responds");
    assert_eq!(removed.status(), StatusCode::OK);
    let gone = server
        .oneshot_authenticated(
            &jwt,
            get("/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=flat-http&version=1.0.0"),
        )
        .await
        .expect("read after delete responds");
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);

    server.shutdown().await.expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// A Card read costs the same statements however many Cards reference it.
///
/// A Prompt referenced by one declared Agent is read by reference and by
/// UID; 1000 more referencing Agents are then seeded and the reads repeat.
/// Each route, warm and at each size, captures exactly its pinned budget of
/// statements and Card data SELECTs, so a lost capture or one extra read
/// fails. Both reads issue the identical statements, none of them a read of
/// the Cards referencing the Prompt, and return the identical Card with its
/// outbound relationships only.
///
/// # Panics
/// Panics when the server, bootstrap, declaration, seeding, or a read fails,
/// a route misses its statement budget, or the statements or Card differ
/// between 1 and 1001 referencing Agents.
async fn card_read_statements_do_not_grow_with_referencing_cards() {
    // A warm read captures seven statements: the four Card data SELECTs (the
    // row, its bindings, its drift baseline and its Repository status) and
    // the SYSTEM principal its file inventory is read as, each group ending
    // in its transaction's COMMIT; the capture records no BEGIN. The files
    // themselves come from Bifrost, whose warm query issues no statement.
    const BY_REF_BUDGET: (usize, usize) = (7, 5);
    const BY_UID_BUDGET: (usize, usize) = (7, 5);
    let capture = StatementCapture::installed(&["get_card_by_ref_http", "get_card_http"]);
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("fan-in-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let declared = server
        .oneshot_authenticated(
            &jwt,
            prompt_declaration_request("fan-in-prompt", "fan-in-prompt"),
        )
        .await
        .expect("prompt declaration responds");
    assert_eq!(declared.status(), StatusCode::CREATED);
    let prompt_uid = response_json(declared).await["outcomes"][0]["card_ref"]["uid"]
        .as_str()
        .expect("prompt uid")
        .parse::<Uuid>()
        .expect("prompt uid parses");
    let agent = server
        .oneshot_authenticated(
            &jwt,
            request_with_body(
                "fan-in-agent",
                json!({
                    "submissions": [{
                        "apiVersion": "wyrd/v1",
                        "kind": "Agent",
                        "metadata": {"name": "fan-in-agent", "version": "1.0.0"},
                        "spec": {
                            "prompt": {"kind": "Prompt", "name": "fan-in-prompt", "version": "1.0.0"},
                            "execution_route": {"kind": "native"}
                        },
                        "artifacts": []
                    }]
                }),
            ),
        )
        .await
        .expect("agent declaration responds");
    assert_eq!(agent.status(), StatusCode::CREATED);
    let uris = [
        "/v1/tenants/test-tenant-1/cards/by-ref?kind=Prompt&name=fan-in-prompt&version=1.0.0"
            .to_owned(),
        format!("/v1/tenants/test-tenant-1/cards/by-uid/Prompt/{prompt_uid}"),
    ];
    // Each route's captured statements, kept apart: every statement in its
    // handler span, then the Card data SELECTs among them, which exclude the
    // transaction and tenant-binding overhead every tenant connection adds.
    let read = || async {
        capture.take();
        let mut cards = Vec::new();
        let mut statements = Vec::new();
        for uri in &uris {
            let request = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("read request builds");
            let response = server
                .oneshot_authenticated(&jwt, request)
                .await
                .expect("read responds");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            cards.push(response_json(response).await["card"].clone());
            statements.push(
                capture
                    .take()
                    .into_iter()
                    .map(|(_, sql)| sql)
                    .collect::<Vec<String>>(),
            );
        }
        (cards, statements)
    };
    let budget = |statements: &[String]| {
        let reads = statements
            .iter()
            .filter(|sql| {
                let sql = sql.trim_start().to_ascii_uppercase();
                (sql.starts_with("SELECT") || sql.starts_with("WITH")) && sql.contains("WYRD.")
            })
            .count();
        (statements.len(), reads)
    };
    // Oracle serves a table's cut from memory only once its listener connects
    // after boot, so warm until no read issues a catalog statement.
    server
        .flush_bifrost()
        .await
        .expect("the declared files' inventory rows publish");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let (one_cards, one_statements) = loop {
        let (cards, statements) = read().await;
        if !statements
            .iter()
            .flatten()
            .any(|sql| sql.contains("oracle_read_table_cut"))
        {
            break (cards, statements);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Card read never reached a warm cut: {statements:#?}"
        );
        sleep(Duration::from_millis(100)).await;
    };

    let agents: Vec<Uuid> = (0..1000).map(|_| Uuid::now_v7()).collect();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let mut seed = pool.begin().await.expect("seed transaction");
    sqlx::query(
        "INSERT INTO wyrd.cards \
            (card_uid, data_tenant_id, kind, name, version, spec, spec_hash, status, sub_principal_id, act_principal_id) \
         SELECT uid, $2, 'Agent', 'fan-in-agent-' || ordinal, '1.0.0', '{}'::jsonb, 'h', 'active', uid, uid \
         FROM UNNEST($1::uuid[]) WITH ORDINALITY AS seeded(uid, ordinal)",
    )
    .bind(&agents)
    .bind(server.data_tenant_id().as_uuid())
    .execute(&mut *seed)
    .await
    .expect("referencing Agents seed");
    sqlx::query(
        "INSERT INTO wyrd.card_relationships \
            (card_uid, data_tenant_id, target_kind, target_name, target_version, target_uid, \
             source_kind, source_name, source_version) \
         SELECT card_uid, $2, 'Prompt', 'fan-in-prompt', '1.0.0', $3, kind, name, version \
         FROM wyrd.cards WHERE card_uid = ANY($1::uuid[])",
    )
    .bind(&agents)
    .bind(server.data_tenant_id().as_uuid())
    .bind(prompt_uid)
    .execute(&mut *seed)
    .await
    .expect("referencing edges seed");
    seed.commit().await.expect("seed commits");
    let (many_cards, many_statements) = read().await;

    // (captured statements, Card data SELECTs) per route, at 1 and at 1001
    // referencing Agents.
    for (route, expected) in [("by-ref", BY_REF_BUDGET), ("by-UID", BY_UID_BUDGET)] {
        let index = usize::from(route == "by-UID");
        for statements in [&one_statements[index], &many_statements[index]] {
            assert_eq!(budget(statements), expected, "{route}: {statements:#?}");
        }
    }
    assert_eq!(one_statements, many_statements);
    assert!(
        !one_statements
            .iter()
            .flatten()
            .any(|sql| sql.contains("card_relationships") && sql.contains("target_uid =")),
        "{one_statements:#?}"
    );
    assert_eq!(one_cards, many_cards);
    for card in &many_cards {
        assert_eq!(card["metadata"]["uid"], json!(prompt_uid.to_string()));
        let relationships = card["relationships"].as_object().expect("relationships");
        assert!(!relationships.contains_key("inbound"), "{card}");
        assert!(!relationships.contains_key("inbound_refs"), "{card}");
    }

    server.shutdown().await.expect("test server shuts down");
}

/// A declared single-artifact Prompt on a bound server over local storage.
struct ArtifactPrompt {
    /// The bound server the Prompt was declared on.
    server: WyrdTestServer,
    /// The local storage root holding its stored objects.
    storage_root: tempfile::TempDir,
    /// The writer's access token.
    jwt: String,
    /// The writer's Card handle.
    cards: Cards,
    /// The declared Prompt's UID.
    card_uid: CardUid,
    /// The bytes of its one `prompt.txt` artifact.
    artifact: &'static [u8],
}

/// Declare the `name` Prompt with one `prompt.txt` artifact through `Cards`.
///
/// # Panics
/// Panics when the workspace, loader, server, bootstrap, handle, or
/// declaration fails, or the receipt is not one Active outcome with a UID.
async fn declare_artifact_prompt(name: &str) -> ArtifactPrompt {
    let workspace = tempfile::tempdir().expect("loader workspace creates");
    let artifact: &'static [u8] = b"inventory artifact";
    std::fs::write(workspace.path().join("prompt.txt"), artifact).expect("artifact writes");
    let digest = base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(artifact));
    let card_path = workspace.path().join("prompt.yaml");
    std::fs::write(
        &card_path,
        format!(
            "apiVersion: wyrd/v1\nkind: Prompt\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec:\n  provider: openai\n  model: gpt-4o\n  messages:\n    - role: user\n      content: hello\nartifacts:\n  - relative_path: prompt.txt\n    sha256: {digest}\n    size_bytes: {}\n    content_type: text/plain\n",
            artifact.len()
        ),
    )
    .expect("prompt card writes");
    let input = build_declaration_input(load(&card_path).expect("loader tree builds"))
        .expect("registration input builds");
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(&format!("{name}-writer"), &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let cards = Cards::connect_with(&registry_client(
        server.base_url().expect("bound server has a base URL"),
        &jwt,
    ))
    .await
    .expect("handle connects");
    let receipt = cards.declare(&input).await.expect("declaration succeeds");
    assert_eq!(receipt.outcomes.len(), 1);
    assert_eq!(receipt.outcomes[0].status, CardLifecycleStatus::Active);
    let card_uid = receipt.outcomes[0]
        .card_ref
        .uid
        .clone()
        .expect("receipt names the Card UID");
    ArtifactPrompt {
        server,
        storage_root,
        jwt,
        cards,
        card_uid,
        artifact,
    }
}

/// Read the completed upload's id and storage path for `card_uid`.
///
/// # Panics
/// Panics when the tenant connection, query, or commit fails.
async fn completed_upload(server: &WyrdTestServer, card_uid: &CardUid) -> (Uuid, String) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let row: (Uuid, String) = sqlx::query_as(
        "SELECT id, storage_path FROM wyrd.storage_multipart_uploads \
         WHERE card_uid = $1 AND status = 'completed'",
    )
    .bind(card_uid.as_str())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("completed upload reads");
    conn.commit().await.expect("assertion transaction commits");
    row
}

/// Send one authenticated request and return its status and JSON body.
///
/// # Panics
/// Panics when the request does not respond or its body is not JSON.
pub(crate) async fn send_json(
    server: &WyrdTestServer,
    jwt: &str,
    request: Request<Body>,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    let status = response.status();
    (status, response_json(response).await)
}

/// Build a single-PUT completion request for `upload_id`.
///
/// # Panics
/// Panics when the request does not build.
fn complete_request(upload_id: Uuid) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/test-tenant-1/cards/upload/{}/complete",
            UploadId::from_uuid(upload_id)
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", "inventory-replay-complete")
        .body(Body::from(
            json!({ "protocol": "single_put", "data": {} }).to_string(),
        ))
        .expect("completion request builds")
}

/// Build the artifact-listing request for `card_uid`.
///
/// # Panics
/// Panics when the request does not build.
fn list_artifacts_request(card_uid: &CardUid) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(format!(
            "/v1/tenants/test-tenant-1/cards/{card_uid}/artifacts"
        ))
        .body(Body::empty())
        .expect("list request builds")
}

/// Build the download-init request for `card_uid`'s `prompt.txt`.
///
/// # Panics
/// Panics when the request does not build.
fn download_init_request(card_uid: &CardUid) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards/download/init")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "card_uid": card_uid, "relative_path": "prompt.txt" }).to_string(),
        ))
        .expect("download request builds")
}

#[tokio::test(flavor = "current_thread")]
/// A fresh installation serves Card files and envelopes from one inventory.
///
/// The Postgres artifact metadata table is absent. Declaration returns only
/// after its completion was acknowledged, so the inventory already holds the
/// file and the envelope, apart, with the recorded location, digest, and
/// size; listing, hydration, and download serve the same object.
///
/// # Panics
/// Panics when setup, a read, or the inventory lookup fails, or when the
/// SQL table exists, the inventory disagrees with the declared file, or the
/// downloaded bytes differ.
async fn completed_objects_use_one_inventory() {
    let prompt = declare_artifact_prompt("inventory-round-trip").await;
    let server = &prompt.server;
    let digest =
        base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(prompt.artifact));
    let size = i64::try_from(prompt.artifact.len()).expect("artifact size fits");

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let removed: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('wyrd.storage_artifact_metadata')::text")
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("catalog reads");
    assert_eq!(removed, None);
    conn.commit().await.expect("assertion transaction commits");

    let objects = ObjectInventory::new(server.state().registry())
        .card_objects(server.data_tenant_id(), &prompt.card_uid)
        .await
        .expect("inventory reads");
    assert!(!objects.deleted);
    let file = &objects.files["prompt.txt"];
    assert_eq!(
        (file.sha256.as_str(), file.size_bytes),
        (digest.as_str(), size)
    );
    let (_, storage_path) = completed_upload(server, &prompt.card_uid).await;
    assert!(prompt.storage_root.path().join(&storage_path).exists());
    let (envelope_path, envelope_size) = objects.envelope.expect("envelope is recorded");
    let envelope = std::fs::read(prompt.storage_root.path().join(&envelope_path))
        .expect("envelope bytes read");
    assert_eq!(
        envelope_size,
        i64::try_from(envelope.len()).expect("size fits")
    );

    let listed = prompt
        .cards
        .list_artifacts(CardSelector::uid(CardKind::Prompt, prompt.card_uid.clone()))
        .await
        .expect("artifacts list");
    assert_eq!(listed.artifacts, vec![file.clone()]);
    let hydrated = prompt
        .cards
        .get(CardSelector::uid(CardKind::Prompt, prompt.card_uid.clone()))
        .await
        .expect("Card hydrates");
    assert_eq!(hydrated.metadata.uid, Some(prompt.card_uid.clone()));
    let destination = tempfile::tempdir().expect("download destination creates");
    prompt
        .cards
        .download_artifacts_to(&prompt.card_uid, destination.path())
        .await
        .expect("artifact downloads");
    assert_eq!(
        std::fs::read(destination.path().join("prompt.txt")).expect("download reads"),
        prompt.artifact
    );

    prompt
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// Records the pod's published usage, then returns the tenant's usage report
/// over the last day, read over HTTP as `jwt` once no published summary
/// awaits recording.
///
/// # Panics
/// Panics when a flush, the read, or its body fails, or summaries still
/// await recording after the bound.
async fn recorded_usage(server: &WyrdTestServer, jwt: &str) -> Value {
    let now = Utc::now();
    let uri = format!(
        "/v1/tenants/test-tenant-1/usage?from={}&to={}&granularity=hour",
        (now - chrono::TimeDelta::days(1)).format("%Y-%m-%dT%H:%M:%SZ"),
        (now + chrono::TimeDelta::hours(1)).format("%Y-%m-%dT%H:%M:%SZ"),
    );
    for _ in 0..40 {
        server
            .project_usage()
            .await
            .expect("usage records and reconciles");
        let request = Request::builder()
            .method(Method::GET)
            .uri(&uri)
            .body(Body::empty())
            .expect("usage request builds");
        let (status, body) = send_json(server, jwt, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if body["freshness"]["pending_summaries"] == 0 {
            return body;
        }
        sleep(Duration::from_millis(250)).await;
    }
    panic!("published usage summaries were never recorded");
}

/// `tenant`'s standalone stored bytes now, summed over every non-Bifrost
/// origin; Bifrost files are excluded because background publication keeps
/// adding them.
///
/// # Panics
/// Panics when the inventory cannot be read.
pub(crate) async fn standalone_now(inventory: &ObjectInventory<'_>, tenant: DataTenantId) -> u64 {
    inventory
        .stored_bytes(tenant, Utc::now())
        .await
        .expect("stored bytes read")
        .into_iter()
        .filter(|(origin, _)| !origin.is_bifrost())
        .map(|(_, bytes)| bytes)
        .sum()
}

/// The durable completion instant of upload `upload_id`, which every replay
/// of its completion fact carries as `recorded_at`.
///
/// # Panics
/// Panics when the tenant connection, query, or commit fails, or the upload
/// is not completed.
async fn upload_completed_at(server: &WyrdTestServer, upload_id: Uuid) -> DateTime<Utc> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let completed_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT completed_at FROM wyrd.storage_multipart_uploads WHERE id = $1")
            .bind(upload_id)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("upload row reads");
    conn.commit().await.expect("assertion transaction commits");
    completed_at.expect("the upload is completed")
}

#[tokio::test(flavor = "current_thread")]
/// Each physical object is stored once by its latest recorded state, and
/// standalone object content never becomes Bifrost ingress.
///
/// Declaration records the Card file twice, at transfer completion and at
/// the reconstructed completion that activates the Card, and re-completing
/// the upload still leaves one listed file; the file and its envelope are
/// stored once each. A standalone File upload adds exactly its bytes to
/// current standalone storage and nothing to accepted ingress, which has no
/// object-content category; this artifact-only tenant accepts no typed ingress
/// at all, only managed bookkeeping, while physical storage holds its content.
/// An object bound to no Card counts once whatever
/// its replays until a deletion names its path. The aggregates' selected
/// plans each read the inventory through one scan. An object completed 120
/// days ago, published in its own old day partition, still counts in current
/// standalone storage, which is the same whichever month the Usage report
/// selects. Deleting the Card removes its bytes through existing cleanup; a
/// later completion is refused because the object is gone, and a replay of
/// the earlier completion that lands after the deletion keeps its recorded
/// instant, revives nothing, and leaves the Card's storage freed.
///
/// # Panics
/// Panics when setup, a replay, an upload, the delete, or an inventory read
/// fails, or when a replay duplicates an object, the File's bytes reach
/// ingress, the old object is missing, or bytes survive deletion.
async fn deleted_objects_survive_completion_replay() {
    let prompt = declare_artifact_prompt("inventory-replay").await;
    let server = &prompt.server;
    let tenant = server.data_tenant_id();
    let (upload_id, storage_path) = completed_upload(server, &prompt.card_uid).await;
    let (status, body) = send_json(server, &prompt.jwt, complete_request(upload_id)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let completed_at = upload_completed_at(server, upload_id).await;
    server
        .flush_bifrost()
        .await
        .expect("inventory rows publish");
    let facts = server
        .retained_records(
            tenant,
            format!(
                "SELECT CAST(count(*) AS VARCHAR), \
                 CAST(sum(CASE WHEN CAST(recorded_at AS BIGINT) = {} THEN 1 ELSE 0 END) AS VARCHAR) \
                 FROM bifrost.storage.objects WHERE intake_id = '{}'",
                completed_at.timestamp_micros(),
                UploadId::from_uuid(upload_id),
            ),
        )
        .await
        .expect("the inventory reads");
    let [row] = facts.as_slice() else {
        panic!("one count row: {facts:?}");
    };
    let count = |at: usize| -> u64 {
        row[at]
            .as_deref()
            .and_then(|value| value.parse().ok())
            .expect("a count")
    };
    assert!(
        count(0) >= 1 && count(1) == count(0),
        "a re-completion records no fact with a new instant: {facts:?}"
    );
    let listed = prompt
        .cards
        .list_artifacts(CardSelector::uid(CardKind::Prompt, prompt.card_uid.clone()))
        .await
        .expect("artifacts list after replay");
    assert_eq!(listed.artifacts.len(), 1);
    let inventory = ObjectInventory::new(server.state().registry());
    let (_, envelope_size) = inventory
        .card_objects(tenant, &prompt.card_uid)
        .await
        .expect("inventory reads")
        .envelope
        .expect("envelope is recorded");
    let card_bytes = u64::try_from(envelope_size).expect("size fits")
        + u64::try_from(prompt.artifact.len()).expect("size fits");
    assert_eq!(
        standalone_now(&inventory, tenant).await,
        card_bytes,
        "the thrice-recorded file and its envelope are each stored once"
    );

    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("usage-reader", &["admin"])
        .await
        .expect("reader bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let file = vec![7_u8; 256 * 1024];
    wyrd_testing::server_journeys::upload_file(server, &jwt, &file).await;
    let usage = recorded_usage(server, &jwt).await;
    let file_bytes = u64::try_from(file.len()).expect("size fits");
    assert_eq!(
        usage["storage"]["standalone_bytes"].as_u64(),
        Some(card_bytes + file_bytes),
        "the File is current standalone storage at its length: {usage}"
    );
    assert!(
        usage["total_bytes"].as_u64().expect("total bytes") < file_bytes,
        "the File's bytes are not accepted ingress: {usage}"
    );
    assert!(
        usage["totals"]
            .as_array()
            .expect("totals list")
            .iter()
            .all(|total| total["source"] != "object_content"),
        "no ingress category counts object content: {usage}"
    );
    assert!(
        usage["totals"]
            .as_array()
            .expect("totals list")
            .iter()
            .filter(|total| total["source"] != "other_managed")
            .all(|total| total["bytes"] == 0 && total["rows"] == 0),
        "an artifact-only tenant accepts no typed ingress; only its managed \
         bookkeeping counts: {usage}"
    );
    assert!(
        usage["storage"]["stored_bytes"].as_u64() >= Some(card_bytes + file_bytes),
        "physical storage holds the standalone content and Bifrost's own files: {usage}"
    );

    let file_path = || {
        tenant_path::evidence(
            tenant,
            &Sha256Hex::new(&"ab".repeat(32)).expect("a canonical digest"),
            &UploadId::from_uuid(Uuid::now_v7()),
        )
    };
    let unowned = file_path();
    {
        let full = prompt.storage_root.path().join(unowned.full.as_str());
        std::fs::create_dir_all(full.parent().expect("parent dir")).expect("creates parent dir");
        std::fs::write(&full, vec![b'u'; 11]).expect("writes unowned standalone object");
    }
    for _ in 0..2 {
        server
            .record_object_for_test(
                &unowned,
                ObjectState::Completed,
                11,
                ObjectDetail {
                    intake_id: Some("unowned-intake".to_owned()),
                    recorded_at: Some(completed_at),
                    ..ObjectDetail::default()
                },
            )
            .await
            .expect("an unowned object records twice");
    }
    let before_old = card_bytes + file_bytes + 11;
    assert_eq!(
        standalone_now(&inventory, tenant).await,
        before_old,
        "an object bound to no Card counts once, whatever its replays"
    );
    let plans = inventory
        .explain_storage(
            tenant,
            completed_at - chrono::TimeDelta::days(30),
            Utc::now(),
        )
        .await
        .expect("the aggregates explain");
    for plans in plans {
        let plan = |kind: &str| {
            plans
                .iter()
                .flat_map(|batch| {
                    let column = |name: &str| {
                        batch
                            .column_by_name(name)
                            .and_then(|column| column.as_string_opt::<i32>())
                            .expect("an EXPLAIN text column")
                            .clone()
                    };
                    let (kinds, texts) = (column("plan_type"), column("plan"));
                    (0..batch.num_rows())
                        .filter(|&row| kinds.value(row) == kind)
                        .map(|row| texts.value(row).to_owned())
                        .collect::<Vec<_>>()
                })
                .collect::<String>()
        };
        let (logical, physical) = (plan("logical_plan"), plan("physical_plan"));
        assert_eq!(
            logical
                .matches("TableScan: bifrost.storage.objects")
                .count(),
            1,
            "an aggregate reads the inventory once: {logical}"
        );
        assert_eq!(
            (
                physical.matches("UnionExec").count(),
                physical.matches("LiveScribeExec: storage.objects").count(),
                physical.matches("DataSourceExec").count(),
            ),
            (1, 1, 1),
            "the one scan is the provider's published files plus its live rows: {physical}"
        );
    }
    let old = Utc::now() - chrono::TimeDelta::days(120);
    let old_path = file_path();
    {
        let full = prompt.storage_root.path().join(old_path.full.as_str());
        std::fs::create_dir_all(full.parent().expect("parent dir")).expect("creates parent dir");
        std::fs::write(&full, vec![b'o'; 29]).expect("writes old standalone object");
    }
    server
        .record_object_for_test(
            &old_path,
            ObjectState::Completed,
            29,
            ObjectDetail {
                intake_id: Some("archived-intake".to_owned()),
                recorded_at: Some(old),
                ..ObjectDetail::default()
            },
        )
        .await
        .expect("an old completion records");
    server
        .project_usage()
        .await
        .expect("inventory rows publish and storage reconciles");
    let old_day = old
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc();
    let old_partition_rows: u64 = server
        .published_hot_files_for_test(
            tenant,
            BifrostNamespace::Storage.as_str(),
            ObjectsTable::NAME,
        )
        .await
        .expect("published inventory files are inspectable")
        .iter()
        .filter(|file| file.promotion_record.partition.time.start_utc() == old_day)
        .map(|file| file.row_count)
        .sum();
    assert_eq!(
        old_partition_rows, 1,
        "the old completion is published in its own day's partition, months back"
    );
    assert_eq!(
        standalone_now(&inventory, tenant).await,
        before_old + 29,
        "an object completed months ago is still stored now"
    );
    let mut reported = Vec::new();
    for (from, to) in [
        (
            old - chrono::TimeDelta::days(15),
            old + chrono::TimeDelta::days(15),
        ),
        (
            Utc::now() - chrono::TimeDelta::days(15),
            Utc::now() + chrono::TimeDelta::hours(1),
        ),
    ] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!(
                "/v1/tenants/test-tenant-1/usage?from={}&to={}&granularity=day",
                from.format("%Y-%m-%dT%H:%M:%SZ"),
                to.format("%Y-%m-%dT%H:%M:%SZ"),
            ))
            .body(Body::empty())
            .expect("usage request builds");
        let (status, body) = send_json(server, &jwt, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        reported.push(body["storage"]["standalone_bytes"].as_u64());
    }
    assert_eq!(
        reported,
        [Some(before_old + 29); 2],
        "current storage holds the old object whichever month is selected"
    );
    server
        .record_object_for_test(&unowned, ObjectState::Deleted, 0, ObjectDetail::default())
        .await
        .expect("the path deletion records");
    assert_eq!(
        standalone_now(&inventory, tenant).await,
        before_old + 29 - 11,
        "a deletion naming one path removes only that path"
    );

    let viewer = user_jwt(server, "inventory-replay-viewer", &["viewer"]).await;
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!(
            "/v1/tenants/test-tenant-1/cards/by-uid/Prompt/{}",
            prompt.card_uid
        ))
        .body(Body::empty())
        .expect("delete request builds");
    let (status, body) = send_json(server, &viewer, request).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        card_status(server, &prompt.card_uid).await,
        "active",
        "a refused deletion leaves the Card registered"
    );
    assert!(
        prompt.storage_root.path().join(&storage_path).exists(),
        "a refused deletion leaves the Card's file"
    );
    prompt
        .cards
        .delete(CardSelector::uid(CardKind::Prompt, prompt.card_uid.clone()))
        .await
        .expect("Card deletes");
    assert_eq!(card_status(server, &prompt.card_uid).await, "deleted");
    assert_eq!(
        reconciliation_state(server, &prompt.card_uid).await,
        ("idle".to_owned(), 0),
        "the Card's cleanup finished with its deletion"
    );
    assert!(!prompt.storage_root.path().join(&storage_path).exists());
    let (status, body) = send_json(server, &prompt.jwt, complete_request(upload_id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "WYRD_STORAGE_404_OBJECT_NOT_FOUND");
    let stale = tenant_path::validate(&storage_path, tenant).expect("the Card file path validates");
    server
        .record_object_for_test(
            &stale,
            ObjectState::Completed,
            u64::try_from(prompt.artifact.len()).expect("artifact size fits"),
            ObjectDetail {
                upload_id: Some(UploadId::from_uuid(upload_id).to_string()),
                sha256: Some(
                    base64::engine::general_purpose::STANDARD
                        .encode(sha2::Sha256::digest(prompt.artifact)),
                ),
                content_type: Some("text/plain".to_owned()),
                recorded_at: Some(completed_at),
                ..ObjectDetail::default()
            },
        )
        .await
        .expect("a completion acknowledged after deletion still records");
    let objects = inventory
        .card_objects(tenant, &prompt.card_uid)
        .await
        .expect("inventory reads");
    assert!(objects.deleted);
    assert!(objects.files.is_empty());
    assert_eq!(objects.envelope, None);
    assert_eq!(
        standalone_now(&inventory, tenant).await,
        before_old + 29 - 11 - card_bytes,
        "a deleted Card's objects are no longer stored, even after a late completion"
    );

    prompt
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// The registry status of `card_uid`, tombstones included.
///
/// # Panics
/// Panics when the tenant connection, query, or commit fails.
async fn card_status(server: &WyrdTestServer, card_uid: &CardUid) -> String {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let status: String = sqlx::query_scalar("SELECT status FROM wyrd.cards WHERE card_uid = $1")
        .bind(card_uid.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("card state reads");
    conn.commit().await.expect("assertion transaction commits");
    status
}

/// DELETE standalone File `upload_id` as `jwt`, returning the status and
/// the problem body, `Null` for an empty success.
///
/// # Panics
/// Panics when the request does not respond or a non-empty body is not JSON.
pub(crate) async fn delete_standalone_file(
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
        serde_json::from_slice(&bytes).expect("problem body is JSON")
    };
    (status, body)
}

/// Sign in a user of the server's tenant holding `roles`.
///
/// # Panics
/// Panics when the bootstrap fails or returns a non-user principal.
pub(crate) async fn user_jwt(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(name, roles)
        .await
        .expect("user bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    jwt
}

/// Whether the tenant still holds the upload row of `upload_id`.
///
/// # Panics
/// Panics when the tenant connection, query, or commit fails.
async fn upload_row_exists(server: &WyrdTestServer, upload_id: &str) -> bool {
    let id = upload_id
        .parse::<UploadId>()
        .and_then(|id| id.as_uuid())
        .expect("an upload id");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM wyrd.storage_multipart_uploads WHERE id = $1)",
    )
    .bind(id)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("upload row reads");
    conn.commit().await.expect("assertion transaction commits");
    exists
}

/// Waits until the inventory no longer serves `bytes` as a File, which
/// follows the confirmed deletion's fact becoming visible.
///
/// # Panics
/// Panics when an inventory read fails or the File is still served.
pub(crate) async fn wait_file_unserved(server: &WyrdTestServer, bytes: &[u8]) {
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

#[tokio::test(flavor = "current_thread")]
/// Only a grant naming `storage:delete` deletes a standalone File, and only
/// the caller's own completed File bound to no Card.
///
/// A built-in admin holding only the wildcard and a `verifier:run` holder
/// are refused and the File survives. An admin also granted
/// `storage:delete` is refused a Card's file (409) and another tenant's File
/// (404), both left intact, then deletes the File: its bytes, upload row and
/// inventory entry are gone and a repeat answers 404. A deletion whose
/// object was already removed by an earlier attempt finishes on retry.
///
/// # Panics
/// Panics when setup or a request fails, or when a refused deletion changes
/// anything or an accepted one leaves the File behind.
async fn explicit_storage_delete_removes_only_standalone_files() {
    let prompt = declare_artifact_prompt("file-delete").await;
    let server = &prompt.server;
    let root = prompt.storage_root.path();
    let document: &[u8] = b"{\"answer\": 1}";
    let stored = wyrd_testing::server_journeys::upload_file(server, &prompt.jwt, document).await;
    let upload_id = stored
        .rsplit('/')
        .next()
        .expect("the path ends in its upload")
        .to_owned();
    assert!(root.join(&stored).exists());

    server
        .seed_role(
            "file_runner",
            &[wyrd_runtime::Permission::verifier_run_any()],
        )
        .await
        .expect("runner role seeds");
    server
        .seed_role(
            "file_deleter",
            &[wyrd_runtime::Permission::storage_delete()],
        )
        .await
        .expect("deleter role seeds");
    let runner = user_jwt(server, "file-runner", &["file_runner"]).await;
    let wildcard = user_jwt(server, "file-wildcard", &["admin"]).await;
    let deleter = user_jwt(server, "file-deleter", &["admin", "file_deleter"]).await;
    for jwt in [&runner, &wildcard] {
        let (status, body) = delete_standalone_file(server, jwt, &upload_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    }
    assert!(
        root.join(&stored).exists(),
        "a refused deletion leaves the File"
    );

    let (card_upload, card_path) = completed_upload(server, &prompt.card_uid).await;
    let (status, body) = delete_standalone_file(
        server,
        &deleter,
        &UploadId::from_uuid(card_upload).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "WYRD_STORAGE_409_UPLOAD_CARD_OWNED");
    assert!(
        root.join(&card_path).exists(),
        "a Card file is deleted with its Card"
    );

    let other = server
        .seed_tenant("file-delete-other")
        .await
        .expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "file-delete-foreign", &["editor"])
        .await
        .expect("foreign editor bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign editor has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let foreign_stored = wyrd_testing::server_journeys::upload_file_in(
        server,
        "file-delete-other",
        &foreign_jwt,
        document,
    )
    .await;
    let foreign_upload = foreign_stored.rsplit('/').next().expect("an upload id");
    let (status, body) = delete_standalone_file(server, &deleter, foreign_upload).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], "WYRD_STORAGE_404_UPLOAD_NOT_FOUND");
    assert!(
        root.join(&foreign_stored).exists(),
        "another tenant's File survives"
    );

    let (status, body) = delete_standalone_file(server, &deleter, &upload_id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!root.join(&stored).exists(), "the File's bytes are deleted");
    assert!(!upload_row_exists(server, &upload_id).await);
    wait_file_unserved(server, document).await;
    let (status, body) = delete_standalone_file(server, &deleter, &upload_id).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let retried: &[u8] = b"{\"answer\": 2}";
    let stored = wyrd_testing::server_journeys::upload_file(server, &prompt.jwt, retried).await;
    let upload_id = stored.rsplit('/').next().expect("an upload id").to_owned();
    server
        .state()
        .storage
        .delete_object(
            &tenant_path::validate_evidence(&stored, server.data_tenant_id())
                .expect("the File path validates"),
        )
        .await
        .expect("an earlier attempt deletes the object");
    assert!(upload_row_exists(server, &upload_id).await);
    let (status, body) = delete_standalone_file(server, &deleter, &upload_id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!upload_row_exists(server, &upload_id).await);
    wait_file_unserved(server, retried).await;

    prompt
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// Plans `bytes` as a new File as `jwt` until its admission is `admitted`,
/// returning the last answer; a refusal must be the capacity budget's.
///
/// # Panics
/// Panics when a plan answers anything else, or admission never changes.
pub(crate) async fn plan_until(
    server: &WyrdTestServer,
    jwt: &str,
    bytes: &[u8],
    admitted: bool,
) -> Value {
    for _ in 0..120 {
        let (status, body) = wyrd_testing::server_journeys::plan_file(server, jwt, bytes).await;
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

#[tokio::test(flavor = "current_thread")]
/// A capacity rejection the background refresh measured from the object
/// inventory clears only after an explicit deletion is visible and measured.
///
/// The tenant stores a Card file, its envelope and a File; a `reject`
/// object-storage budget at exactly those bytes refuses a new File once the
/// running refresh measures them, and nothing expires the Card or the File
/// while the tenant is over capacity. Deleting the File through its owning
/// operation frees its bytes, and the next measurement admits new Files.
///
/// # Panics
/// Panics when setup or a request fails, when the refusal does not name the
/// measured bytes, when a stored object disappears without its deletion, or
/// when admission does not recover after it.
async fn measured_capacity_refusal_clears_after_explicit_deletion() {
    let prompt = declare_artifact_prompt("capacity-recovery").await;
    let server = &prompt.server;
    let tenant = server.data_tenant_id();
    let root = prompt.storage_root.path();
    let file = vec![3_u8; 4096];
    let stored = wyrd_testing::server_journeys::upload_file(server, &prompt.jwt, &file).await;
    let upload_id = stored.rsplit('/').next().expect("an upload id").to_owned();
    let (_, card_path) = completed_upload(server, &prompt.card_uid).await;
    server
        .flush_bifrost()
        .await
        .expect("inventory rows publish");
    let used = standalone_now(&ObjectInventory::new(server.state().registry()), tenant).await;

    server
        .seed_role(
            "capacity_deleter",
            &[wyrd_runtime::Permission::storage_delete()],
        )
        .await
        .expect("deleter role seeds");
    let admin = user_jwt(server, "capacity-admin", &["admin", "capacity_deleter"]).await;
    let request = Request::builder()
        .method(Method::GET)
        .uri("/v1/tenants/test-tenant-1/tenant/policy")
        .body(Body::empty())
        .expect("policy request builds");
    let (status, policy) = send_json(server, &admin, request).await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    let request = Request::builder()
        .method(Method::PUT)
        .uri("/v1/tenants/test-tenant-1/tenant/policy/resources")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "expected_revision": policy["revision"],
                "resources": { "object_storage": { "bytes": used, "on_exhaustion": "reject" } },
            })
            .to_string(),
        ))
        .expect("policy write builds");
    let (status, body) = send_json(server, &admin, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    {
        let now = chrono::Utc::now();
        let hour =
            chrono::DurationRound::duration_trunc(now, chrono::TimeDelta::hours(1)).unwrap_or(now);
        wyrd_server_registry::storage::reconciler::StorageReconciler::new(
            server.state().registry().clone(),
            server.operator_pool(),
        )
        .reconcile_tenant(tenant, hour, now)
        .await
        .expect("storage reconciler refreshes summary before admission check");
    }

    let refused = plan_until(server, &prompt.jwt, b"next File", false).await;
    assert_eq!(
        refused["code"], "WYRD_USAGE_429_BUDGET_EXCEEDED",
        "{refused}"
    );
    let violation = &refused["details"]["violations"][0];
    assert_eq!(
        (
            violation["resource"].as_str(),
            violation["used_bytes"].as_u64(),
            violation["limit_bytes"].as_u64()
        ),
        (Some("object_storage"), Some(used), Some(used)),
        "the refusal names the measured inventory bytes: {refused}"
    );
    assert!(
        root.join(&stored).exists() && root.join(&card_path).exists(),
        "nothing expires the tenant's File or Card file over capacity"
    );

    let (status, body) = delete_standalone_file(server, &admin, &upload_id).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(!root.join(&stored).exists());
    wait_file_unserved(server, &file).await;
    {
        let now = chrono::Utc::now();
        let hour =
            chrono::DurationRound::duration_trunc(now, chrono::TimeDelta::hours(1)).unwrap_or(now);
        wyrd_server_registry::storage::reconciler::StorageReconciler::new(
            server.state().registry().clone(),
            server.operator_pool(),
        )
        .reconcile_tenant(tenant, hour, now)
        .await
        .expect("storage reconciler refreshes summary after deletion");
    }
    plan_until(server, &prompt.jwt, b"next File", true).await;
    assert!(
        root.join(&card_path).exists(),
        "the Card file outlives the recovery"
    );

    prompt
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

#[tokio::test(flavor = "current_thread")]
/// Card file reads come from the object inventory alone, whose reads stay
/// Card-scoped and never widened.
///
/// With the next query armed to fail, listing the Card's files fails with
/// the inventory read's error; unarmed, listing, downloading, and reading the
/// Card succeed. A deletion recorded only in the inventory, with the Card's
/// PostgreSQL manifest unchanged, removes every file from listing and
/// download; another tenant's inventory holds nothing of this Card; and a
/// public append is refused. A read whose authority lacks the objects table is
/// refused by Oracle and leaves exactly one denied decision.
///
/// # Panics
/// Panics when setup or a request fails, when the armed failure misses the
/// Card listing, when an ungranted read answers or its denial is not recorded
/// once, when a manifest file survives an inventory deletion, or
/// another tenant sees files.
async fn card_reads_use_the_inventory_and_its_reads_are_scoped() {
    let prompt = declare_artifact_prompt("inventory-scoped").await;
    let server = &prompt.server;

    server.fail_next_query_after_schema();
    let (status, body) = send_json(
        server,
        &prompt.jwt,
        list_artifacts_request(&prompt.card_uid),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert!(
        body.to_string()
            .contains("WYRD_VALA_502_QUERY_STREAM_INCOMPLETE"),
        "{body}"
    );
    let (status, body) = send_json(
        server,
        &prompt.jwt,
        list_artifacts_request(&prompt.card_uid),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["artifacts"][0]["relative_path"], "prompt.txt",
        "{body}"
    );
    let (status, body) =
        send_json(server, &prompt.jwt, download_init_request(&prompt.card_uid)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response = read_card(server, &prompt.jwt, "Prompt", prompt.card_uid.as_str()).await;
    assert_eq!(response.status(), StatusCode::OK);

    let (_, storage_path) = completed_upload(server, &prompt.card_uid).await;
    let validated = wyrd_storage::tenant_path::validate(&storage_path, server.data_tenant_id())
        .expect("completed upload path is valid");
    server
        .state()
        .storage
        .delete_object(&validated)
        .await
        .expect("the deletion records");
    server
        .settle_bifrost_outbox()
        .await
        .expect("the staged deletion becomes queryable");
    let (status, body) = send_json(
        server,
        &prompt.jwt,
        list_artifacts_request(&prompt.card_uid),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["artifacts"], serde_json::json!([]), "{body}");
    let (status, body) =
        send_json(server, &prompt.jwt, download_init_request(&prompt.card_uid)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // The inventory read holds no authority of its own: Oracle refuses one
    // whose grants miss the objects table, and the refusal is the reader's
    // error and one denied decision.
    let tenant = server.data_tenant_id();
    let objects = TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME);
    let runs = TableRef::new(BifrostNamespace::Experiments, "runs");
    let (ungranted, authority) = server
        .system_read_authority_for_test(tenant, &[runs])
        .await
        .expect("an authority without the objects table resolves");
    let refused = ObjectInventory::new(server.state().registry())
        .reading_with(authority)
        .card_objects(tenant, &prompt.card_uid)
        .await
        .expect_err("an ungranted inventory read is refused");
    assert_eq!(refused.code(), "WYRD_VALA_403_QUERY_FORBIDDEN", "{refused}");
    assert_eq!(
        server
            .retained_decisions_by(tenant, ungranted)
            .await
            .expect("decisions read"),
        [["vala.query.sync", "bifrost_query:read", "denied"].map(|text| Some(text.to_owned()))]
    );
    let (_, authority) = server
        .system_read_authority_for_test(tenant, &[objects])
        .await
        .expect("the inventory authority resolves");
    let granted = ObjectInventory::new(server.state().registry())
        .reading_with(authority)
        .card_objects(tenant, &prompt.card_uid)
        .await
        .expect("a granted inventory read answers");
    assert!(granted.deleted, "the recorded deletion reads");

    let foreign = server
        .seed_tenant("inventory-foreign")
        .await
        .expect("foreign tenant seeds");
    let objects = ObjectInventory::new(server.state().registry())
        .card_objects(foreign, &prompt.card_uid)
        .await
        .expect("foreign inventory reads");
    assert!(objects.files.is_empty());

    let config = ClientConfig {
        http: HttpConfig {
            base_url: server
                .base_url()
                .expect("bound server has a base URL")
                .to_owned(),
            ..HttpConfig::default()
        },
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("bound server serves gRPC"),
            ..GrpcConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(prompt.jwt.clone())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    let bifrost = Bifrost::connect_with(
        &WyrdClient::from_parts(auth, transport, config.grpc),
        BifrostOptions::default(),
    )
    .await
    .expect("Bifrost connects");
    let batch = arrow::record_batch::RecordBatch::try_from_iter([(
        "storage_path",
        Arc::new(arrow::array::StringArray::from(vec!["forged"])) as arrow::array::ArrayRef,
    )])
    .expect("forged batch builds");
    let refused = bifrost
        .write_batch("bifrost.storage.objects", &batch)
        .await
        .expect_err("no public principal appends to the inventory");
    assert_eq!(
        wyrd_spec::error::WyrdError::from(&refused).code(),
        "WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE",
        "{refused}"
    );

    prompt
        .server
        .shutdown()
        .await
        .expect("test server shuts down");
}

/// Read `card_uid`'s lifecycle status, reconciliation kind, and
/// reconciliation status.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn cleanup_state(server: &WyrdTestServer, card_uid: &CardUid) -> (String, String, String) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let state = sqlx::query_as(
        "SELECT status, reconcile_kind, reconcile_status FROM wyrd.cards WHERE card_uid = $1",
    )
    .bind(card_uid.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("cleanup state reads");
    conn.commit().await.expect("cleanup read commits");
    state
}

/// Poll `card_uid` until `done` accepts its cleanup state, returning it.
///
/// # Panics
/// Panics when the state is not reached within ten seconds.
async fn wait_for_cleanup_state(
    server: &WyrdTestServer,
    card_uid: &CardUid,
    done: impl Fn(&(String, String, String)) -> bool,
) -> (String, String, String) {
    for _ in 0..100 {
        let state = cleanup_state(server, card_uid).await;
        if done(&state) {
            return state;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "cleanup did not reach the expected state; got {:?}",
        cleanup_state(server, card_uid).await
    );
}

#[tokio::test(flavor = "current_thread")]
/// Failed-declaration cleanup records its deletion before it finishes.
///
/// A pending two-file Card completes `a.txt` while `b.txt`'s upload
/// expires. The reconciler's first cleanup removes `a.txt`'s bytes and
/// fails the Card while the inventory refuses writes, so neither that
/// attempt nor the claimed cleanup retry acknowledges the deletion and the
/// Card stays Failed with cleanup pending; once writes are admitted again a
/// claimed retry records the deletion and only then clears, and a replayed
/// `a.txt` completion cannot restore the file.
///
/// # Panics
/// Panics when setup, a request, a lifecycle read, or an inventory call
/// fails, or when cleanup finishes before recording the deletion, the bytes
/// survive, or the replayed completion revives the file.
async fn compensation_records_inventory_deletion() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let server = WyrdTestServer::builder()
        .with_storage_settings(StorageSettings {
            backend: BackendConfig::Local {
                root: storage_root.path().to_path_buf(),
            },
            require_encryption: false,
            presign_ttl: Duration::from_mins(10),
            part_size_bytes: 16 * 1024 * 1024,
            multipart_threshold_bytes: 100 * 1024 * 1024,
        })
        .with_limits_for_test(wyrd_server_foundation::LimitsConfig {
            timeout: Duration::from_secs(4),
            ..wyrd_server_foundation::LimitsConfig::default()
        })
        .start_bound()
        .await
        .expect("bound test server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("compensation-writer", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let artifact = |path: &str, bytes: &[u8]| {
        json!({
            "relative_path": path,
            "sha256": base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(bytes)),
            "size_bytes": bytes.len(),
            "content_type": "text/plain"
        })
    };
    let (status, body) = send_json(
        &server,
        &jwt,
        request_with_body(
            "compensation-cleanup",
            json!({ "submissions": [{
                "apiVersion": "wyrd/v1", "kind": "Prompt",
                "metadata": { "name": "compensation-cleanup", "version": "1.0.0" },
                "spec": { "provider": "openai", "model": "gpt-4o", "messages": [{"role": "user", "content": "hello"}] },
                "artifacts": [artifact("a.txt", b"a"), artifact("b.txt", b"b")]
            }] }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let card_uid: CardUid = serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone())
        .expect("response contains card UID");
    let entries = body["upload_plans"][0]["entries"]
        .as_array()
        .expect("upload plan lists entries");
    let entry = |path: &str| {
        entries
            .iter()
            .find(|entry| entry["relative_path"] == path)
            .expect("upload plan names the file")
    };
    let upload_a: Uuid = entry("a.txt")["upload_id"]
        .as_str()
        .and_then(|id| id.parse::<UploadId>().ok())
        .and_then(|id| id.as_uuid().ok())
        .expect("a.txt names its upload");
    let upload_b: Uuid = entry("b.txt")["upload_id"]
        .as_str()
        .and_then(|id| id.parse::<UploadId>().ok())
        .and_then(|id| id.as_uuid().ok())
        .expect("b.txt names its upload");
    let put = Request::builder()
        .method(Method::PUT)
        .uri(
            entry("a.txt")["plan"]["data"]["put_url"]
                .as_str()
                .expect("local plan names its URL"),
        )
        .body(Body::from("a"))
        .expect("upload request builds");
    let (status, body) = send_json(&server, &jwt, put).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send_json(&server, &jwt, complete_request(upload_a)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, path_a) = completed_upload(&server, &card_uid).await;
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.storage_multipart_uploads \
         SET expires_at = statement_timestamp() - interval '1 second' WHERE id = $1",
    )
    .bind(upload_b)
    .execute(&mut **conn.transaction())
    .await
    .expect("b.txt upload expires");
    conn.commit().await.expect("expiry commits");
    assert!(storage_root.path().join(&path_a).exists());

    server
        .trip_bifrost_wal_disk_full_for_test()
        .expect("the WAL breaker is reachable");
    make_reconciliation_due(&server, &card_uid).await;
    let refused = wait_for_cleanup_state(&server, &card_uid, |state| state.0 == "failed").await;
    assert_eq!(refused.1, "cleanup");
    assert_ne!(
        refused.2, "idle",
        "cleanup finished before its deletion was recorded"
    );
    assert!(!storage_root.path().join(&path_a).exists());
    wait_for_reconciliation_state(&server, &card_uid, 1, "pending").await;
    assert_eq!(
        cleanup_state(&server, &card_uid).await,
        (
            "failed".to_owned(),
            "cleanup".to_owned(),
            "pending".to_owned()
        ),
        "a refused claimed retry keeps the Card Failed with cleanup pending"
    );

    server
        .clear_bifrost_wal_disk_full_injection_for_test()
        .expect("the WAL breaker is reachable");
    server.flush_bifrost().await.expect("staged rows publish");
    let mut finished = cleanup_state(&server, &card_uid).await;
    for _ in 0..100 {
        if finished.2 != "pending" && finished.2 != "leased" {
            break;
        }
        make_reconciliation_due(&server, &card_uid).await;
        sleep(Duration::from_millis(100)).await;
        finished = cleanup_state(&server, &card_uid).await;
    }
    assert_eq!(finished.0, "failed");
    assert_eq!(finished.2, "idle");

    let stale = tenant_path::validate(&path_a, server.data_tenant_id())
        .expect("the Card file path validates");
    server
        .record_object_for_test(
            &stale,
            ObjectState::Completed,
            1,
            ObjectDetail {
                upload_id: Some(UploadId::from_uuid(upload_a).to_string()),
                sha256: Some(
                    base64::engine::general_purpose::STANDARD.encode(sha2::Sha256::digest(b"a")),
                ),
                content_type: Some("text/plain".to_owned()),
                ..ObjectDetail::default()
            },
        )
        .await
        .expect("a replayed completion records");
    let objects = ObjectInventory::new(server.state().registry())
        .card_objects(server.data_tenant_id(), &card_uid)
        .await
        .expect("inventory reads");
    assert!(objects.deleted);
    assert!(objects.files.is_empty());

    server.shutdown().await.expect("test server shuts down");
}

/// Storage settings for a bound server writing Card blobs under `root`.
fn local_storage(root: &std::path::Path) -> StorageSettings {
    StorageSettings {
        backend: BackendConfig::Local {
            root: root.to_path_buf(),
        },
        require_encryption: false,
        presign_ttl: Duration::from_mins(10),
        part_size_bytes: 16 * 1024 * 1024,
        multipart_threshold_bytes: 100 * 1024 * 1024,
    }
}

/// Associate the server's tenant with installation `101` on the mock's host,
/// with repositories `4242` (`acme/policy`), `4343` and `4444` selected.
///
/// # Panics
/// Panics when the slot cannot be written.
async fn connect_policy_repository(server: &WyrdTestServer, mock: &GithubAppMock) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "INSERT INTO wyrd.github_installations
             (data_tenant_id, connection_id, revision, host, installation_id, repositories,
              connected_at)
         VALUES ($1, $2, 1, $3, 101,
                 '[{\"repository_id\":\"4242\",\"full_name\":\"acme/policy\"},
                   {\"repository_id\":\"4343\",\"full_name\":\"acme/other\"},
                   {\"repository_id\":\"4444\",\"full_name\":\"acme/third\"}]'::jsonb,
                 statement_timestamp())",
    )
    .bind(server.data_tenant_id().as_uuid())
    .bind(Uuid::now_v7())
    .bind(mock.host())
    .execute(&mut **conn.transaction())
    .await
    .expect("slot associates");
    conn.commit().await.expect("slot commits");
}

/// Write `files` into `dir` and return the loader's declaration body for the
/// Card at `dir/entry`.
///
/// # Panics
/// Panics when a file cannot be written or the tree does not load.
fn loaded_body(dir: &std::path::Path, files: &[(&str, &str)], entry: &str) -> Value {
    for (name, contents) in files {
        std::fs::write(dir.join(name), contents).expect("card file writes");
    }
    let input = build_declaration_input(load(&dir.join(entry)).expect("loader tree builds"))
        .expect("declaration input builds");
    serde_json::to_value(input.to_declare_card_request()).expect("request serializes")
}

/// Declare `body` under `key` and return the answered status and body.
///
/// # Panics
/// Panics when the route does not respond.
async fn declare_body(
    server: &WyrdTestServer,
    jwt: &str,
    key: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(jwt, request_with_body(key, body.clone()))
        .await
        .expect("declaration responds");
    let status = response.status();
    (status, response_json(response).await)
}

/// Run one tenant read in its own transaction.
///
/// # Panics
/// Panics when the query fails.
async fn tenant_row<T>(server: &WyrdTestServer, sql: &'static str, bind: &str) -> T
where
    T: for<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> + Send + Unpin,
{
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let row = sqlx::query_as::<_, T>(sql)
        .bind(bind)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("tenant row reads");
    conn.commit().await.expect("tenant read commits");
    row
}

/// The selected version of Repository family `name`, if any.
///
/// # Panics
/// Panics when the read fails.
async fn selected_version(server: &WyrdTestServer, name: &str) -> Option<String> {
    let (version,): (Option<String>,) = tenant_row(
        server,
        "SELECT max(version) FILTER (WHERE selected_at IS NOT NULL) FROM wyrd.cards \
          WHERE kind = 'Repository' AND name = $1",
        name,
    )
    .await;
    version
}

/// A Card's UID and lifecycle status as read by name.
#[derive(sqlx::FromRow)]
struct CardStateRow {
    /// The Card's UID.
    card_uid: Uuid,
    /// The Card's lifecycle status.
    status: String,
}

/// The UID and lifecycle status of the only Card named `name`.
///
/// # Panics
/// Panics when no single Card has that name or its UID is invalid.
async fn card_state(server: &WyrdTestServer, name: &str) -> (CardUid, String) {
    let CardStateRow { card_uid, status } = tenant_row(
        server,
        "SELECT card_uid, status FROM wyrd.cards WHERE name = $1",
        name,
    )
    .await;
    (
        CardUid::from_uuid(card_uid).expect("stored UID is valid"),
        status,
    )
}

/// The UID and lifecycle status of `policy` version `version`.
///
/// # Panics
/// Panics when that version is absent or its UID is invalid.
async fn policy_state(server: &WyrdTestServer, version: &str) -> (CardUid, String) {
    let CardStateRow { card_uid, status } = tenant_row(
        server,
        "SELECT card_uid, status FROM wyrd.cards \
          WHERE kind = 'Repository' AND name = 'policy' AND version = $1",
        version,
    )
    .await;
    (
        CardUid::from_uuid(card_uid).expect("stored UID is valid"),
        status,
    )
}

/// Push a pending reconciliation of `card_uid` an hour out, so only the test
/// decides when the background reconciler next tries it.
///
/// # Panics
/// Panics when the update fails.
async fn hold_reconciliation(server: &WyrdTestServer, card_uid: &CardUid) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.cards SET reconcile_next_attempt_at = now() + interval '1 hour' \
         WHERE card_uid = $1 AND reconcile_status = 'pending'",
    )
    .bind(card_uid.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("reconciliation holds");
    conn.commit().await.expect("hold commits");
}

/// Wait until the Card named `name` reaches lifecycle `status`.
///
/// # Panics
/// Panics when it does not within ten seconds.
async fn wait_for_card_status(server: &WyrdTestServer, name: &str, status: &str) {
    for _ in 0..100 {
        if card_state(server, name).await.1 == status {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "{name} did not become {status}; it is {}",
        card_state(server, name).await.1
    );
}

/// The old `policy` version: a Repository for `4242` with no Verifiers.
const POLICY_V1: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 1.0.0\nspec:\n  repository_id: \"4242\"\n  verified_by: []\n";
/// The new `policy` version, binding the local `a-review` and `z-review`.
const POLICY_V2: &str = "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: 2.0.0\nspec:\n  repository_id: \"4242\"\n  verified_by:\n    - verifier: ./a-review.yaml\n      runs_on: {kind: pull_request}\n    - verifier: ./z-review.yaml\n      runs_on: {kind: pull_request}\n";

/// An exact metadata-only Verifier named `name`.
fn review_verifier(name: &str) -> String {
    format!(
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: {name}\n  version: 1.0.0\nspec:\n  description: The answer is approve.\n  inputs:\n    answer: {{type: json}}\n  requirements:\n    - id: approves\n      statement: The answer is approve\n      check: {{kind: assert, path: inputs.answer, operator: equals, expected: approve}}\n"
    )
}

/// A declaration reusing a Pending exact Verifier left by an earlier failed
/// attempt selects only once that Verifier is Active, and the background
/// reconciler makes that selection without a new declaration, in the same
/// transaction as the activation.
///
/// Attempt A registers `z-review` while storage is broken, leaving it
/// Pending. B reuses it beside a fresh `a-review` under a new `policy`
/// version while only `z-review`'s blob path is blocked. Reconciliation then
/// activates B's own Cards and a same-key replay revisits them, and the old
/// version stays selected throughout. Once `z-review` can be written, an
/// injected failure of its selection rolls back its activation too; without
/// it the reconciler activates `z-review` and selects B, and B's replay
/// answers success.
///
/// # Panics
/// Panics when the old version is replaced before `z-review` is Active, a
/// failed selection leaves `z-review` Active, or B is not selected by the
/// reconciler.
#[tokio::test(flavor = "current_thread")]
async fn reused_pending_member_gates_selection_until_reconciled() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    let server = WyrdTestServer::builder()
        .with_storage_settings(local_storage(storage_root.path()))
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound test server starts");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("repository-reused-member", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let checkout = tempfile::tempdir().expect("checkout creates");
    let (z_review, a_review) = (review_verifier("z-review"), review_verifier("a-review"));

    let old = loaded_body(checkout.path(), &[("v1.yaml", POLICY_V1)], "v1.yaml");
    let (status, body) = declare_body(&server, &jwt, "reused-member-old", &old).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("1.0.0")
    );

    let moved_storage_root = storage_root.path().with_extension("moved");
    std::fs::rename(storage_root.path(), &moved_storage_root).expect("storage root moves");
    std::fs::write(storage_root.path(), b"not a directory").expect("broken storage root writes");
    let attempt_a = loaded_body(
        checkout.path(),
        &[("z-review.yaml", &z_review)],
        "z-review.yaml",
    );
    let (status, body) = declare_body(&server, &jwt, "reused-member-a", &attempt_a).await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    let (z_uid, z_status) = card_state(&server, "z-review").await;
    assert_eq!(
        z_status, "pending",
        "A registered z-review before its blob failed"
    );
    hold_reconciliation(&server, &z_uid).await;
    std::fs::remove_file(storage_root.path()).expect("broken storage root removes");
    std::fs::rename(&moved_storage_root, storage_root.path()).expect("storage root restores");
    let z_blocker = storage_root
        .path()
        .join(server.data_tenant_id().to_string())
        .join("cards")
        .join(z_uid.to_string());
    std::fs::create_dir_all(z_blocker.parent().expect("cards directory")).expect("cards dir");
    std::fs::write(&z_blocker, b"blocks only z-review").expect("z-review blob path blocks");

    let attempt_b = loaded_body(
        checkout.path(),
        &[("a-review.yaml", &a_review), ("v2.yaml", POLICY_V2)],
        "v2.yaml",
    );
    let (status, body) = declare_body(&server, &jwt, "reused-member-b", &attempt_b).await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    hold_reconciliation(&server, &z_uid).await;
    let (root_uid, _) = policy_state(&server, "2.0.0").await;
    let (a_uid, _) = card_state(&server, "a-review").await;
    make_reconciliation_due(&server, &a_uid).await;
    make_reconciliation_due(&server, &root_uid).await;
    wait_for_card_status(&server, "a-review", "active").await;
    for _ in 0..100 {
        if policy_state(&server, "2.0.0").await.1 == "active" {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let root_status = policy_state(&server, "2.0.0").await.1;
    assert_eq!(root_status, "active", "B's own root recovers");
    assert_eq!(card_state(&server, "z-review").await.1, "pending");
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("1.0.0"),
        "B's recovered Cards cannot select while reused z-review is Pending"
    );

    let (status, body) = declare_body(&server, &jwt, "reused-member-b", &attempt_b).await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    hold_reconciliation(&server, &z_uid).await;
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("1.0.0"),
        "B's replay cannot select while reused z-review is Pending"
    );

    std::fs::remove_file(&z_blocker).expect("z-review blob path unblocks");
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    sqlx::query(
        "CREATE FUNCTION wyrd.refuse_selection() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'selection refused by test'; END $$",
    )
    .execute(&superuser)
    .await
    .expect("refusal function creates");
    sqlx::query(
        "CREATE TRIGGER refuse_selection BEFORE UPDATE OF selection \
           ON wyrd.card_declaration_operations FOR EACH ROW \
           WHEN (NEW.selection = 'selected') EXECUTE FUNCTION wyrd.refuse_selection()",
    )
    .execute(&superuser)
    .await
    .expect("refusal trigger creates");
    let (_, attempts_before) = reconciliation_state(&server, &z_uid).await;
    make_reconciliation_due(&server, &z_uid).await;
    wait_for_reconciliation_state(&server, &z_uid, attempts_before + 1, "pending").await;
    assert_eq!(
        card_state(&server, "z-review").await.1,
        "pending",
        "a failed selection rolls back the activation that made it"
    );
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("1.0.0")
    );

    sqlx::query("DROP TRIGGER refuse_selection ON wyrd.card_declaration_operations")
        .execute(&superuser)
        .await
        .expect("refusal trigger drops");
    sqlx::query("DROP FUNCTION wyrd.refuse_selection()")
        .execute(&superuser)
        .await
        .expect("refusal function drops");
    make_reconciliation_due(&server, &z_uid).await;
    wait_for_card_status(&server, "z-review", "active").await;
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("2.0.0"),
        "the reconciler selects B once its last member is Active"
    );

    let (status, body) = declare_body(&server, &jwt, "reused-member-b", &attempt_b).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    server.shutdown().await.expect("test server shuts down");
}

/// A rollback to an existing Active version selects in the declaration's own
/// write commit, so no later step of the request is needed for it.
///
/// While the rollback is declared, a selection may be recorded only in the
/// transaction that created its operation; one decided after that commit is
/// refused.
///
/// # Panics
/// Panics when the rollback is refused or the old version is not selected.
#[tokio::test(flavor = "current_thread")]
async fn rollback_selects_in_its_own_write_commit() {
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    let server = WyrdTestServer::builder()
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound test server starts");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("repository-rollback-commit", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let checkout = tempfile::tempdir().expect("checkout creates");
    let old = loaded_body(checkout.path(), &[("v1.yaml", POLICY_V1)], "v1.yaml");
    let new = loaded_body(
        checkout.path(),
        &[
            ("a-review.yaml", &review_verifier("a-review")),
            ("z-review.yaml", &review_verifier("z-review")),
            ("v2.yaml", POLICY_V2),
        ],
        "v2.yaml",
    );
    for (key, body) in [("rollback-old", &old), ("rollback-new", &new)] {
        let (status, answer) = declare_body(&server, &jwt, key, body).await;
        assert_eq!(status, StatusCode::CREATED, "{answer}");
    }
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("2.0.0")
    );

    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    for statement in [
        "CREATE FUNCTION wyrd.refuse_late_selection() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'selection decided after its write'; END $$",
        "CREATE TRIGGER refuse_late_selection BEFORE UPDATE OF selection \
           ON wyrd.card_declaration_operations FOR EACH ROW \
         WHEN (NEW.selection = 'selected' AND OLD.created_at <> now()) \
         EXECUTE FUNCTION wyrd.refuse_late_selection()",
    ] {
        sqlx::query(statement)
            .execute(&superuser)
            .await
            .expect("refusal installs");
    }
    let (status, answer) = declare_body(&server, &jwt, "rollback-again", &old).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("1.0.0"),
        "the rollback selected in its write commit"
    );
    for statement in [
        "DROP TRIGGER refuse_late_selection ON wyrd.card_declaration_operations",
        "DROP FUNCTION wyrd.refuse_late_selection()",
    ] {
        sqlx::query(statement)
            .execute(&superuser)
            .await
            .expect("refusal drops");
    }
    server.shutdown().await.expect("test server shuts down");
}

/// A Repository submission `name@version` for `repository_id` with no
/// Verifiers.
fn repository_body(name: &str, version: &str, repository_id: &str) -> Value {
    json!({
        "submissions": [{
            "apiVersion": "wyrd/v1",
            "kind": "Repository",
            "metadata": { "name": name, "version": version },
            "spec": { "provider": "github", "repository_id": repository_id, "verified_by": [] },
            "artifacts": []
        }]
    })
}

/// The number of Repository versions named `name`.
///
/// # Panics
/// Panics when the read fails.
async fn repository_versions(server: &WyrdTestServer, name: &str) -> i64 {
    let (versions,): (i64,) = tenant_row(
        server,
        "SELECT count(*) FROM wyrd.cards WHERE kind = 'Repository' AND name = $1",
        name,
    )
    .await;
    versions
}

/// Two concurrent first declarations admit exactly one Repository identity
/// mapping: of one repository id under two names, or of two repository ids
/// under one name, one answers the identity conflict and writes nothing. The
/// same id and name keep versioning, and a released connection admits no
/// Repository.
///
/// # Panics
/// Panics when both declarations, or neither, are admitted, or a refusal
/// has another code.
#[tokio::test(flavor = "current_thread")]
async fn concurrent_first_declarations_admit_one_repository_identity() {
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    let server = WyrdTestServer::builder()
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound test server starts");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("repository-identity-race", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };

    let races = [
        (("left", "4242"), ("right", "4242")),
        (("shared", "4343"), ("shared", "4444")),
    ];
    let mut winners = Vec::new();
    for (index, ((first_name, first_id), (second_name, second_id))) in races.into_iter().enumerate()
    {
        let first = repository_body(first_name, "1.0.0", first_id);
        let second = repository_body(second_name, "1.1.0", second_id);
        let (first_key, second_key) = (format!("race-{index}-a"), format!("race-{index}-b"));
        let ((first_status, first_body), (second_status, second_body)) = tokio::join!(
            declare_body(&server, &jwt, &first_key, &first),
            declare_body(&server, &jwt, &second_key, &second),
        );
        let (winner, loser) = match (first_status, second_status) {
            (StatusCode::CREATED, StatusCode::CREATED) => {
                panic!("both identities were admitted: {first_body} {second_body}")
            }
            (StatusCode::CREATED, _) => (first_name, second_body),
            (_, StatusCode::CREATED) => (second_name, first_body),
            _ => panic!("neither identity was admitted: {first_body} {second_body}"),
        };
        assert_eq!(
            loser["code"], "WYRD_REGISTRY_409_REPOSITORY_IDENTITY_CONFLICT",
            "{loser}"
        );
        winners.push(winner);
    }
    let loser = if winners[0] == "left" {
        "right"
    } else {
        "left"
    };
    assert_eq!(
        repository_versions(&server, loser).await,
        0,
        "the loser wrote nothing"
    );
    assert_eq!(repository_versions(&server, winners[0]).await, 1);
    assert_eq!(repository_versions(&server, "shared").await, 1);

    let (status, body) = declare_body(
        &server,
        &jwt,
        "identity-versions",
        &repository_body(winners[0], "2.0.0", "4242"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the same id and name version: {body}"
    );

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.github_installations
            SET host = NULL, installation_id = NULL, connected_at = NULL,
                repositories = '[]'::jsonb",
    )
    .execute(&mut **conn.transaction())
    .await
    .expect("slot releases");
    conn.commit().await.expect("release commits");
    let (status, body) = declare_body(
        &server,
        &jwt,
        "identity-released",
        &repository_body(winners[0], "3.0.0", "4242"),
    )
    .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["code"], "WYRD_GITHUB_404_NOT_CONNECTED", "{body}");
    server.shutdown().await.expect("test server shuts down");
}

/// A declaration overtaken while its Cards recover records a selection
/// conflict in the activation that completes it: the activation still
/// commits, the newer selection stays, and the declaration's replay answers
/// the conflict.
///
/// # Panics
/// Panics when the activation is undone, the newer selection is replaced,
/// or the replay answers otherwise.
#[tokio::test(flavor = "current_thread")]
async fn overtaken_declaration_records_its_conflict_on_activation() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    let server = WyrdTestServer::builder()
        .with_storage_settings(local_storage(storage_root.path()))
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound test server starts");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("repository-overtaken", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let checkout = tempfile::tempdir().expect("checkout creates");
    let old = loaded_body(checkout.path(), &[("v1.yaml", POLICY_V1)], "v1.yaml");
    let (status, body) = declare_body(&server, &jwt, "overtaken-old", &old).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let moved_storage_root = storage_root.path().with_extension("moved");
    std::fs::rename(storage_root.path(), &moved_storage_root).expect("storage root moves");
    std::fs::write(storage_root.path(), b"not a directory").expect("broken storage root writes");
    let recovering = loaded_body(
        checkout.path(),
        &[
            ("a-review.yaml", &review_verifier("a-review")),
            ("z-review.yaml", &review_verifier("z-review")),
            ("v2.yaml", POLICY_V2),
        ],
        "v2.yaml",
    );
    let (status, body) = declare_body(&server, &jwt, "overtaken-b", &recovering).await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    let members = [
        card_state(&server, "a-review").await.0,
        card_state(&server, "z-review").await.0,
        policy_state(&server, "2.0.0").await.0,
    ];
    for member in &members {
        hold_reconciliation(&server, member).await;
    }
    std::fs::remove_file(storage_root.path()).expect("broken storage root removes");
    std::fs::rename(&moved_storage_root, storage_root.path()).expect("storage root restores");

    let newer = loaded_body(
        checkout.path(),
        &[("v3.yaml", &POLICY_V1.replace("1.0.0", "3.0.0"))],
        "v3.yaml",
    );
    let (status, body) = declare_body(&server, &jwt, "overtaken-newer", &newer).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("3.0.0")
    );

    for member in &members {
        make_reconciliation_due(&server, member).await;
    }
    wait_for_card_status(&server, "a-review", "active").await;
    wait_for_card_status(&server, "z-review", "active").await;
    for _ in 0..100 {
        if policy_state(&server, "2.0.0").await.1 == "active" {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        policy_state(&server, "2.0.0").await.1,
        "active",
        "the activation commits"
    );
    assert_eq!(
        selected_version(&server, "policy").await.as_deref(),
        Some("3.0.0"),
        "the newer selection stays"
    );
    let (status, body) = declare_body(&server, &jwt, "overtaken-b", &recovering).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["code"],
        "WYRD_REGISTRY_409_REPOSITORY_SELECTION_CONFLICT"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// The lock waits in the test database, oldest backend first: the
/// `wait_event` of every other backend blocked on a heavyweight lock.
///
/// # Panics
/// Panics when the read fails.
async fn lock_waits(superuser: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT wait_event FROM pg_stat_activity \
          WHERE datname = current_database() AND wait_event_type = 'Lock' \
            AND pid <> pg_backend_pid() \
          ORDER BY backend_start",
    )
    .fetch_all(superuser)
    .await
    .expect("lock waits read")
}

/// The number of backends blocked on a lock while holding a Card version
/// line, such as a Repository family line.
///
/// # Panics
/// Panics when the read fails.
async fn line_holders_waiting(superuser: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
          WHERE l.locktype = 'advisory' AND l.granted \
            AND a.datname = current_database() AND a.wait_event_type = 'Lock' \
            AND a.pid <> pg_backend_pid()",
    )
    .fetch_one(superuser)
    .await
    .expect("line holders read")
}

/// Wait until `count` backends are blocked on locks and return their waits.
///
/// # Panics
/// Panics when they are not within ten seconds.
async fn wait_for_lock_waits(superuser: &sqlx::PgPool, count: usize) -> Vec<String> {
    for _ in 0..200 {
        let waits = lock_waits(superuser).await;
        if waits.len() >= count {
            return waits;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{count} lock waits never formed: {:?}",
        lock_waits(superuser).await
    );
}

/// An exact retry of a Pending Repository root and that root's activation
/// both finish, whichever reaches the root first.
///
/// Attempt A leaves `policy` Pending after its blob fails. A fresh key B
/// then retries the identical exact version while A's same-key replay
/// activates it, under a test lock that parks the first of them:
///
/// - writer first: B holds the root and waits on the family line, so
///   the activation waits on B's hold rather than taking the line first;
/// - activation first: A's activation holds the root and waits on its
///   declaration, so B waits on the root without holding the family line.
///
/// Both answer success, the root is Active and selected, and B reuses it.
///
/// # Panics
/// Panics when either request fails, the root is not Active and selected,
/// B writes another version, a backend waits on a lock while holding the
/// family line, or a writer-first activation waits on the family line.
#[tokio::test(flavor = "current_thread")]
async fn exact_pending_root_retry_and_activation_finish_in_either_order() {
    let storage_root = tempfile::tempdir().expect("storage root creates");
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    let server = WyrdTestServer::builder()
        .with_storage_settings(local_storage(storage_root.path()))
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound test server starts");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("repository-exact-root", &["editor"])
        .await
        .expect("writer bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let checkout = tempfile::tempdir().expect("checkout creates");
    let old = loaded_body(checkout.path(), &[("v1.yaml", POLICY_V1)], "v1.yaml");
    let (status, body) = declare_body(&server, &jwt, "exact-root-old", &old).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    for (version, writer_first) in [("2.0.0", true), ("3.0.0", false)] {
        let file = format!("v{version}.yaml");
        let exact = loaded_body(
            checkout.path(),
            &[(&file, &POLICY_V1.replace("1.0.0", version))],
            &file,
        );
        let (key_a, key_b) = (
            format!("exact-root-{version}-a"),
            format!("exact-root-{version}-b"),
        );
        let moved_storage_root = storage_root.path().with_extension("moved");
        std::fs::rename(storage_root.path(), &moved_storage_root).expect("storage root moves");
        std::fs::write(storage_root.path(), b"not a directory")
            .expect("broken storage root writes");
        let (status, body) = declare_body(&server, &jwt, &key_a, &exact).await;
        assert_ne!(status, StatusCode::CREATED, "{body}");
        let (root_uid, root_status) = policy_state(&server, version).await;
        assert_eq!(
            root_status, "pending",
            "A registered its root before the blob failed"
        );
        hold_reconciliation(&server, &root_uid).await;
        std::fs::remove_file(storage_root.path()).expect("broken storage root removes");
        std::fs::rename(&moved_storage_root, storage_root.path()).expect("storage root restores");
        let versions = repository_versions(&server, "policy").await;

        let mut gate = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        if writer_first {
            let family = CardName::new("policy").expect("family name is valid");
            lock_version_line(&mut gate, CardKind::Repository, &family)
                .await
                .expect("family line locks");
        } else {
            sqlx::query(
                "SELECT 1 FROM wyrd.card_declaration_operations \
                  WHERE idempotency_key = $1 FOR UPDATE",
            )
            .bind(&key_a)
            .execute(&mut **gate.transaction())
            .await
            .expect("A's declaration locks");
        }
        let retry = declare_body(&server, &jwt, &key_b, &exact);
        let activation = declare_body(&server, &jwt, &key_a, &exact);
        let (first, second) = if writer_first {
            (retry, activation)
        } else {
            (activation, retry)
        };
        let ((first_status, first_body), (second_status, second_body), (waits, holders)) = tokio::join!(
            first,
            async {
                wait_for_lock_waits(&superuser, 1).await;
                second.await
            },
            async {
                let waits = wait_for_lock_waits(&superuser, 2).await;
                let holders = line_holders_waiting(&superuser).await;
                gate.commit().await.expect("gate releases");
                (waits, holders)
            },
        );
        assert_eq!(
            holders, 0,
            "{version}: nothing waits on a lock while holding the family line"
        );
        let family_waits = waits.iter().filter(|wait| *wait == "advisory").count();
        if writer_first {
            assert_eq!(
                family_waits, 1,
                "only B waits on the family line; the activation waits on B's hold: {waits:?}"
            );
        } else {
            assert_eq!(
                family_waits, 0,
                "B waits on the root, not the family: {waits:?}"
            );
        }
        assert_eq!(first_status, StatusCode::CREATED, "{version}: {first_body}");
        assert_eq!(
            second_status,
            StatusCode::CREATED,
            "{version}: {second_body}"
        );
        let retried = if writer_first {
            &first_body
        } else {
            &second_body
        };
        assert_eq!(
            retried["root"]["uid"],
            root_uid.to_string(),
            "B reuses A's root"
        );
        assert_eq!(repository_versions(&server, "policy").await, versions);
        assert_eq!(policy_state(&server, version).await.1, "active");
        assert_eq!(
            selected_version(&server, "policy").await.as_deref(),
            Some(version)
        );
    }
    server.shutdown().await.expect("test server shuts down");
}

/// One scheduled binding as its owner version projected it: its ID, Verifier
/// name, and activation digest.
type ScheduledBinding = (Uuid, String, String);

/// The scheduled bindings of `owner`, by Verifier name.
///
/// # Panics
/// Panics when the read fails.
async fn scheduled_bindings(server: &WyrdTestServer, owner: &str) -> Vec<ScheduledBinding> {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let rows = sqlx::query_as(
        "SELECT b.binding_id, v.name, b.trigger_digest \
           FROM wyrd.verification_bindings b \
           JOIN wyrd.cards v ON v.card_uid = b.verifier_card_uid \
          WHERE b.owner_card_uid = $1 AND b.activation = 'schedule' ORDER BY v.name",
    )
    .bind(Uuid::parse_str(owner).expect("owner UID parses"))
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("bindings read");
    conn.commit().await.expect("read commits");
    rows
}

/// Two inline schedules on one Agent each keep their own cadence and zone,
/// served by binding ID. Changing one in a new version gives that binding a
/// new activation digest, leaves its sibling's digest alone, and leaves the
/// prior version's bindings exactly as they were. A Verifier bound without
/// `runs_on` projects nothing to run. A schedule that cannot fire or names no
/// zone, and a pull-request activation on an Agent, write nothing.
///
/// # Panics
/// Panics when a declaration or read fails, a binding serves another
/// cadence, a digest moves with the wrong binding or version, an omitted
/// activation projects a binding, or an invalid declaration persists.
#[tokio::test]
async fn console_schedule_belongs_to_binding() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("schedule-writer", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user")
    };
    seed_dependency(&server, server.data_tenant_id(), "binding-prompt", "active").await;
    let declare = async |version: &str, daily: Value| {
        let bindings = json!([
            { "verifier": { "sibling": { "kind": "Verifier", "name": "hourly-drift", "version": "1.0.0" } },
              "runs_on": { "kind": "schedule", "cron": "0 * * * *" } },
            { "verifier": { "sibling": { "kind": "Verifier", "name": "daily-drift", "version": "1.0.0" } },
              "runs_on": daily },
            { "verifier": { "sibling": { "kind": "Verifier", "name": "manual-drift", "version": "1.0.0" } } },
        ]);
        let mut verifiers = vec![];
        for name in ["hourly-drift", "daily-drift", "manual-drift"] {
            verifiers.push(submission_body(
                "Verifier",
                name,
                Some("1.0.0"),
                latency_drift_spec(),
            ));
        }
        verifiers.push(submission_body(
            "Agent",
            "scheduled-agent",
            Some(version),
            seeded_agent_spec(bindings),
        ));
        declare_json(
            &server,
            &jwt,
            &format!("schedule-{version}"),
            json!(verifiers),
        )
        .await
    };
    let agent_uid = |receipt: &Value| {
        outcomes_named(receipt, "Agent", "scheduled-agent")[0]["card_ref"]["uid"]
            .as_str()
            .expect("the receipt names the Agent UID")
            .to_owned()
    };
    let schedules = async |bindings: &[ScheduledBinding]| {
        let mut served = Vec::new();
        for (binding, ..) in bindings {
            let response = server
                .oneshot_authenticated(
                    &jwt,
                    Request::builder()
                        .uri(format!(
                            "/v1/tenants/test-tenant-1/verification/bindings/{binding}"
                        ))
                        .body(Body::empty())
                        .expect("binding request builds"),
                )
                .await
                .expect("binding read responds");
            assert_eq!(response.status(), StatusCode::OK);
            served.push(response_json(response).await["schedule"].clone());
        }
        served
    };
    let new_york = json!({ "kind": "schedule", "cron": "15 3 * * *", "tz": "America/New_York" });
    let (status, receipt) = declare("1.0.0", new_york).await;
    assert_eq!(status, StatusCode::CREATED, "{receipt}");
    let first_uid = agent_uid(&receipt);
    let first = scheduled_bindings(&server, &first_uid).await;
    let first_schedules = [
        json!({ "cron": "15 3 * * *", "tz": "America/New_York" }),
        json!({ "cron": "0 * * * *", "tz": "UTC" }),
    ];
    assert_eq!(schedules(&first).await, first_schedules);
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let projected: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_bindings")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("bindings count");
    assert_eq!(projected, 2, "the Verifier with no activation stays manual");
    drop(conn);

    let berlin = json!({ "kind": "schedule", "cron": "15 3 * * *", "tz": "Europe/Berlin" });
    let (status, receipt) = declare("2.0.0", berlin).await;
    assert!(status.is_success(), "{receipt}");
    let second = scheduled_bindings(&server, &agent_uid(&receipt)).await;
    assert_eq!(
        schedules(&second).await,
        [
            json!({ "cron": "15 3 * * *", "tz": "Europe/Berlin" }),
            first_schedules[1].clone()
        ]
    );
    let [(first_daily, _, first_digest), (_, _, first_hourly)] = first.as_slice() else {
        panic!("two bindings: {first:?}");
    };
    let [(second_daily, _, second_digest), (_, _, second_hourly)] = second.as_slice() else {
        panic!("two bindings: {second:?}");
    };
    assert_ne!(first_daily, second_daily, "each version owns its bindings");
    assert_ne!(first_digest, second_digest, "the edited schedule changed");
    assert_eq!(first_hourly, second_hourly, "its sibling did not");
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let mut stored = Vec::new();
    for uid in [&first_uid, &agent_uid(&receipt)] {
        let uid = CardUid::new(uid.as_str()).expect("Agent UID parses");
        stored.push(
            get_card_by_uid(&mut conn, &uid)
                .await
                .expect("Agent version reads"),
        );
    }
    drop(conn);
    let [first_agent, second_agent] = stored.as_mut_slice() else {
        panic!("two Agent versions");
    };
    assert_ne!(
        first_agent.spec_hash, second_agent.spec_hash,
        "an activation is part of its owner's digest"
    );
    let Spec::Agent(agent) = &mut first_agent.spec else {
        panic!("the owner is an Agent");
    };
    agent.verified_by[1].runs_on = Some(
        serde_json::from_value(
            json!({ "kind": "schedule", "cron": "15 3 * * *", "tz": "Europe/Berlin" }),
        )
        .expect("activation parses"),
    );
    assert_eq!(
        first_agent
            .spec
            .canonical_hash()
            .expect("the edited spec hashes")
            .as_str(),
        second_agent.spec_hash,
        "the activation is all that changed the digest"
    );
    assert_eq!(
        scheduled_bindings(&server, &first_uid).await,
        first,
        "the prior version is untouched"
    );
    assert_eq!(schedules(&first).await, first_schedules);

    for (version, invalid, code) in [
        (
            "3.0.0",
            json!({ "kind": "schedule", "cron": "0 0 30 2 *" }),
            "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
        ),
        (
            "4.0.0",
            json!({ "kind": "schedule", "cron": "0 * * * *", "tz": "Mars/Olympus" }),
            "WYRD_REGISTRY_400_INVALID_CARD_SPEC",
        ),
        (
            "5.0.0",
            json!({ "kind": "pull_request" }),
            "WYRD_SPEC_400_TRIGGER_ACTIVATION_MISMATCH",
        ),
    ] {
        let (status, problem) = declare(version, invalid).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{version}: {problem}");
        assert_eq!(problem["code"], code, "{version}: {problem}");
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        let written: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM wyrd.cards WHERE version = $1) \
                  + (SELECT count(*) FROM wyrd.card_declaration_operations \
                      WHERE idempotency_key = 'schedule-' || $1)",
        )
        .bind(version)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("writes count");
        assert_eq!(written, 0, "{version} wrote nothing");
    }
    server.shutdown().await.expect("server shuts down");
}

/// The five retired kinds are unknown to declaration, listing, and lookup,
/// and a refused declaration writes nothing.
///
/// # Panics
/// Panics when a surface accepts a retired kind or a declaration persists.
#[tokio::test]
async fn console_retired_declarations() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("retired-writer", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("expected user")
    };
    for kind in ["Trigger", "Operator", "Audit", "Policy", "Source"] {
        let name = format!("retired-{}", kind.to_lowercase());
        let operation = format!("{name}-operation");
        let (status, problem) = declare_json(
            &server,
            &jwt,
            &operation,
            json!([submission_body(kind, &name, Some("1.0.0"), json!({}))]),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}: {problem}");
        assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{kind}");
        assert!(
            problem
                .to_string()
                .contains(&format!("unknown card kind: {kind}")),
            "{problem}"
        );
        assert_no_declaration_writes(&server, &operation, &name).await;
        for path in [
            format!("cards?kind={kind}"),
            format!("cards/by-uid/{kind}/{}", Uuid::now_v7()),
        ] {
            let response = server
                .oneshot_authenticated(
                    &jwt,
                    Request::builder()
                        .uri(format!("/v1/tenants/test-tenant-1/{path}"))
                        .body(Body::empty())
                        .expect("read request builds"),
                )
                .await
                .expect("read responds");
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        }
    }
    server.shutdown().await.expect("server shuts down");
}

/// A writer cannot persist the unregistrable `External` kind through declaration.
///
/// # Panics
/// Panics if the server accepts the kind or leaves partial state.
#[tokio::test]
async fn external_declaration_is_refused_without_writes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("external-writer", &["admin"])
        .await
        .expect("admin")
    else {
        panic!("user")
    };
    let (key, name) = ("external-declaration", "standalone-external");
    let (status, body) = declare_json(
        &server,
        &jwt,
        key,
        json!([submission_body("External", name, Some("1.0.0"), json!({}))]),
    )
    .await;
    assert!(status.is_client_error(), "{status} {body}");
    assert_no_declaration_writes(&server, key, name).await;
    server.shutdown().await.expect("server shuts down");
}

/// Publish and fetch one exact version of every supported Card kind.
///
/// # Panics
/// Panics if a valid declaration fails or its returned identity cannot be opened.
#[tokio::test]
async fn console_supported_declarations() {
    let mock = GithubAppMock::start().expect("GitHub mock");
    let server = WyrdTestServer::builder()
        .with_github_app_for_test(&mock)
        .start_bound()
        .await
        .expect("bound server");
    connect_policy_repository(&server, &mock).await;
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("inventory-writer", &["admin"])
        .await
        .expect("writer")
    else {
        panic!("human")
    };
    let cases = [
        (
            "Prompt",
            json!({"provider":"openai","model":"gpt-4o","messages":[{"role":"user","content":"hello"}]}),
        ),
        (
            "Agent",
            json!({"prompt":{"kind":"Prompt","name":"inventory-prompt","version":"1.0.0"},"execution_route":{"kind":"native"}}),
        ),
        ("Verifier", latency_drift_spec()),
        ("Service", json!({})),
        ("Experiment", json!({"description":"Inventory experiment"})),
        ("Artifact", json!({"artifact_kind":"document"})),
        (
            "Mcp",
            json!({"transport":"http","url":"https://example.com/mcp"}),
        ),
        (
            "Data",
            json!({
                "interface":{"kind":"Parquet","meta":{"compression":"Snappy"}},
                "schema":{"columns":[{"name":"latency","dtype":"float64"}]},
                "stats":{"row_count":1,"col_count":1,"byte_count":1,"sha256":"ab".repeat(32)}
            }),
        ),
        (
            "Model",
            json!({
                "interface":{"kind":"Custom","meta":{"framework_version":"0.1.0","loader_module":"fixture","loader_class":"TinyModel","extra":{}}},
                "task_type":"Other","card_refs":[],
                "signature":{"inputs":[{"name":"f0","dtype":"float64"}],"outputs":[{"name":"score","dtype":"float64"}]}
            }),
        ),
        (
            "Repository",
            repository_body("inventory-repository", "1.0.0", "4242")["submissions"][0]["spec"]
                .clone(),
        ),
    ];
    for (kind, spec) in cases {
        let name = format!("inventory-{}", kind.to_lowercase());
        let (status, receipt) = declare_json(
            &server,
            &jwt,
            &format!("publish-{name}"),
            json!([submission_body(kind, &name, Some("1.0.0"), spec)]),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{kind}: {receipt}");
        let reference = &outcome_for(&receipt, kind)["card_ref"];
        assert_eq!(reference["name"], name);
        assert_eq!(reference["version"], "1.0.0");
        let response =
            read_card(&server, &jwt, kind, reference["uid"].as_str().expect("uid")).await;
        assert_eq!(response.status(), StatusCode::OK, "{kind}");
        let body = response_json(response).await;
        let card = &body["card"];
        assert_eq!(card["kind"], kind);
        assert_eq!(card["metadata"]["uid"], reference["uid"]);
        assert_eq!(card["metadata"]["name"], name, "{card}");
        assert_eq!(card["metadata"]["version"], "1.0.0");
    }
    server.shutdown().await.expect("shutdown");
}
