//! Operator connection management through the authenticated HTTP surface.
//!
//! Drives `/v1/tenants/{tenantKey}/operator-connections` against the in-process server and the
//! repository-managed Postgres: create for every provider, redacted list and
//! read, PATCH preserve/replace semantics, disable and re-enable, conflicts,
//! `connections:read` versus `connections:write` separation with audited
//! decisions, tenant isolation, malformed typed IDs, and a missing or
//! unreachable `[kms]` refusing only credential writes. Row inspection proves
//! only the common envelope reaches Postgres.
//!
//! The same server manages the notification destinations that send through
//! those connections and tests them against a local mock provider, whose
//! received requests show what a test sent and that a refusal sent nothing.

use std::collections::BTreeMap;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_kms::{KmsBackendKind, KmsConfig, WyrdKms};
use wyrd_server_verification::operators::ProviderEndpoints;
use wyrd_spec::auth::PermissionScope;
use wyrd_spec::ids::DataTenantId;
use wyrd_testing::kms::TransitFixture;
use wyrd_testing::logs::LogCapture;
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// Plaintext secrets the journey sends; none may appear in a response or row.
const SECRETS: [&str; 4] = [
    "xoxb-slack-secret-token",
    "pd-integration-secret-key",
    "http-header-secret-value",
    "rotated-slack-secret-token",
];

/// Send `method uri` with an optional JSON body as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn call(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    decoded(response).await
}

/// Split a response into its status and JSON body, null when it has none,
/// asserting no plaintext secret appears in it.
///
/// # Panics
/// Panics when the body cannot be read, is not JSON, or contains a secret.
async fn decoded(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    let text = String::from_utf8_lossy(&bytes);
    for secret in SECRETS {
        assert!(!text.contains(secret), "response leaked a secret: {text}");
    }
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body is JSON")
    };
    (status, body)
}

/// Bootstrap a user holding `roles` and return its principal ID and token.
///
/// # Panics
/// Panics when bootstrapping fails or returns a machine principal.
async fn user(server: &WyrdTestServer, name: &str, roles: &[&str]) -> (Uuid, String) {
    match server
        .bootstrap_user(name, roles)
        .await
        .expect("user bootstraps")
    {
        Bootstrap::User { id, jwt } => (id.as_uuid(), jwt),
        Bootstrap::Machine { .. } => panic!("user bootstrap returned a machine principal"),
    }
}

/// Create a custom tenant role named `name` holding exactly `permissions`.
///
/// # Panics
/// Panics when the role cannot be inserted.
async fn custom_role(server: &WyrdTestServer, name: &str, permissions: Value) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions) \
         VALUES ($1, wyrd.current_tenant(), $2, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(permissions)
    .execute(&mut **conn.transaction())
    .await
    .expect("role inserts");
    conn.commit().await.expect("role commits");
}

/// Read one connection's config text, stored envelope, and secret version.
///
/// # Panics
/// Panics when the row cannot be read.
async fn stored_row(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    connection_id: &str,
) -> (String, Vec<u8>, i32) {
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let row = sqlx::query_as(
        "SELECT config::text, secret_ciphertext, secret_version \
           FROM wyrd.operator_connections WHERE connection_id = $1::uuid",
    )
    .bind(connection_id)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("row reads");
    conn.commit().await.expect("read commits");
    row
}

/// `principal`'s retained decisions for `operation` as (permission,
/// outcome), sorted by outcome, once every decision staged so far is retained.
///
/// # Panics
/// Panics when audit retention does not settle or the audit rows cannot be read.
async fn decisions(
    server: &WyrdTestServer,
    principal: Uuid,
    operation: &str,
) -> Vec<(String, String)> {
    server
        .await_audit_retained()
        .await
        .expect("audit retention settles");
    let mut rows: Vec<(String, String)> = server
        .retained_audit_records(
            server.data_tenant_id(),
            "permission, outcome",
            &format!("operation = '{operation}' AND sub_principal_id = '{principal}'"),
        )
        .await
        .expect("audit rows read")
        .into_iter()
        .map(|row| {
            (
                row[0].clone().unwrap_or_default(),
                row[1].clone().unwrap_or_default(),
            )
        })
        .collect();
    rows.sort_by(|left, right| left.1.cmp(&right.1));
    rows
}

/// The three create bodies.
fn creates() -> [Value; 3] {
    [
        json!({ "provider": "slack", "name": "ops-slack", "workspace_id": "T0001",
                "bot_token": SECRETS[0] }),
        json!({ "provider": "pager_duty", "name": "ops-pagerduty",
                "integration_key": SECRETS[1] }),
        json!({ "provider": "http", "name": "ops-hooks", "origin": "https://Hooks.Example.com:443",
                "auth": { "scheme": "header", "name": "X-Api-Key", "value": SECRETS[2] } }),
    ]
}

/// A secret rotation whose remote encryption is still in flight when the
/// connection is disabled loses to the disable: the rotation returns the
/// connection conflict, and the row keeps the disable's status, envelope, and
/// secret version, with no second seal for the row the disable left.
///
/// # Panics
/// Panics when either response, the stored row, or the read view differs.
#[tokio::test]
async fn rotation_racing_a_disable_conflicts_and_keeps_the_disable() {
    let transit = TransitFixture::start_delayed(std::time::Duration::from_millis(500)).await;
    let server = WyrdTestServer::builder()
        .with_kms_for_test(transit.config("ops", &[]))
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (_, jwt) = user(&server, "oc-race-admin", &["admin"]).await;
    let (status, view) = call(
        &server,
        &jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/operator-connections",
        Some(&creates()[0]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let id = view["connection_id"].as_str().expect("id").to_owned();
    let uri = format!("/v1/tenants/test-tenant-1/operator-connections/{id}");
    let (_, before, before_version) = stored_row(&server, tenant, &id).await;

    let rotate = json!({ "provider": "slack", "bot_token": SECRETS[3] });
    let rotation = call(&server, &jwt, Method::PATCH, &uri, Some(&rotate));
    let disable = async {
        while transit.requests("encrypt").await < 2 {
            tokio::task::yield_now().await;
        }
        call(&server, &jwt, Method::DELETE, &uri, None).await
    };
    let ((rotated, problem), (disabled, disabled_view)) = tokio::join!(rotation, disable);

    assert_eq!(
        (disabled, disabled_view["status"].as_str()),
        (StatusCode::OK, Some("disabled"))
    );
    assert_eq!(
        (rotated, problem["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("WYRD_OPERATOR_409_CONNECTION_CONFLICT")
        ),
        "the rotation lost to the disable"
    );
    assert_eq!(
        transit.requests("encrypt").await,
        2,
        "the losing rotation is not sealed again"
    );
    let (_, after, after_version) = stored_row(&server, tenant, &id).await;
    assert_eq!(
        (after, after_version),
        (before, before_version),
        "the disable left the stored secret unchanged"
    );
    let (_, read) = call(&server, &jwt, Method::GET, &uri, None).await;
    assert_eq!(read["status"], "disabled", "the disable is kept");
}

/// Encryption renewal never undoes or bypasses the connection's authority: a
/// renewal racing a disable conflicts and the disable's row is kept, renewing
/// a disabled connection leaves it disabled, a reader is refused and audited,
/// another tenant sees not-found, and a key outage leaves the row unchanged.
/// A replacement secret still lands when the stored envelope cannot open.
///
/// # Panics
/// Panics when any response, decision, or stored row differs.
#[tokio::test]
async fn renewal_keeps_revocation_and_refuses_without_authority() {
    let transit = TransitFixture::start_delayed(std::time::Duration::from_millis(300)).await;
    let server = WyrdTestServer::builder()
        .with_kms_for_test(transit.config("ops", &[]))
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (_, jwt) = user(&server, "oc-renew-admin", &["admin"]).await;
    let (status, view) = call(
        &server,
        &jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/operator-connections",
        Some(&creates()[0]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let id = view["connection_id"].as_str().expect("id").to_owned();
    let uri = format!("/v1/tenants/test-tenant-1/operator-connections/{id}");
    let renew = format!("{uri}/renew-encryption");

    let renewal = call(&server, &jwt, Method::POST, &renew, None);
    let disable = async {
        while transit.requests("encrypt").await < 2 {
            tokio::task::yield_now().await;
        }
        call(&server, &jwt, Method::DELETE, &uri, None).await
    };
    let ((renewed, problem), (disabled, _)) = tokio::join!(renewal, disable);
    assert_eq!(disabled, StatusCode::OK);
    assert_eq!(
        (renewed, problem["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("WYRD_OPERATOR_409_CONNECTION_CONFLICT")
        ),
        "the renewal lost to the disable"
    );
    let (_, disabled_envelope, version) = stored_row(&server, tenant, &id).await;

    let (status, view) = call(&server, &jwt, Method::POST, &renew, None).await;
    assert_eq!(
        (status, view["status"].as_str()),
        (StatusCode::OK, Some("disabled")),
        "renewal does not re-enable: {view}"
    );
    let (_, renewed_envelope, renewed_version) = stored_row(&server, tenant, &id).await;
    assert_ne!(
        renewed_envelope, disabled_envelope,
        "the envelope is resealed"
    );
    assert_eq!(renewed_version, version, "the secret version is unchanged");

    custom_role(
        &server,
        "connections_reader",
        json!([{ "resource": "connections", "action": "read" }]),
    )
    .await;
    let (reader_id, reader) = user(&server, "oc-renew-reader", &["connections_reader"]).await;
    let (status, problem) = call(&server, &reader, Method::POST, &renew, None).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("WYRD_PERMISSION_403_DENIED_RBAC")
        )
    );
    assert_eq!(
        decisions(&server, reader_id, "operator_connection.renew_encryption").await,
        vec![("connections:write".to_owned(), "denied".to_owned())]
    );
    let other = server
        .seed_tenant("oc-renew-other")
        .await
        .expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "oc-renew-foreign", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign = server
        .exchange_api_key(foreign.api_key().expect("api key"))
        .await
        .expect("api key exchanges");
    let elsewhere = renew.replacen("/test-tenant-1/", "/oc-renew-other/", 1);
    let (status, problem) = call(&server, &foreign, Method::POST, &elsewhere, None).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_OPERATOR_404_CONNECTION_NOT_FOUND")
        )
    );

    transit.set_available(false);
    let (status, problem) = call(&server, &jwt, Method::POST, &renew, None).await;
    transit.set_available(true);
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("WYRD_OPERATOR_503_KEY_UNAVAILABLE")
        )
    );
    let (_, after_outage, _) = stored_row(&server, tenant, &id).await;
    assert_eq!(
        after_outage, renewed_envelope,
        "a failed renewal writes nothing"
    );

    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.operator_connections SET secret_ciphertext = '\\x00'::bytea \
         WHERE connection_id = $1::uuid",
    )
    .bind(&id)
    .execute(&mut **conn.transaction())
    .await
    .expect("envelope corrupts");
    conn.commit().await.expect("corruption commits");
    let (status, _) = call(&server, &jwt, Method::POST, &renew, None).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "an envelope that cannot open cannot be renewed"
    );
    let replace = json!({ "provider": "slack", "bot_token": SECRETS[3] });
    let (status, view) = call(&server, &jwt, Method::PATCH, &uri, Some(&replace)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "replacement never opens the old value: {view}"
    );
    let (_, replaced, replaced_version) = stored_row(&server, tenant, &id).await;
    assert!(
        replaced.starts_with(b"WKMS"),
        "a complete envelope is stored"
    );
    assert_eq!(
        replaced_version,
        version + 1,
        "replacement is the next secret version"
    );
}

/// A tenant administrator creates, lists, reads, updates, rotates, disables,
/// and re-enables connections of every provider; only redacted metadata is
/// returned, only ciphertext is stored, no route or query reveals a stored
/// secret, and no plaintext secret reaches a log line.
///
/// # Panics
/// Panics when any status, shape, redaction, storage, or log expectation
/// fails.
#[tokio::test(flavor = "current_thread")]
async fn admin_manages_redacted_encrypted_connections() {
    let logs = LogCapture::install();
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (admin, jwt) = user(&server, "oc-admin", &["admin"]).await;
    let kms = WyrdKms::new(server.kms_config_for_test(), false).expect("the server's [kms] builds");

    let mut ids = Vec::new();
    for body in creates() {
        let (status, view) = call(
            &server,
            &jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/operator-connections",
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        assert_eq!(view["status"], "active");
        let id = view["connection_id"].as_str().expect("id").to_owned();
        assert_eq!(Uuid::parse_str(&id).expect("uuid").get_version_num(), 7);
        let (config, ciphertext, secret_version) = stored_row(&server, tenant, &id).await;
        for secret in SECRETS {
            assert!(!config.contains(secret));
            assert!(!String::from_utf8_lossy(&ciphertext).contains(secret));
        }
        assert!(
            kms.is_current(&ciphertext)
                .expect("a common [kms] envelope"),
            "sealed through the deployment [kms] under its active key"
        );
        assert_eq!(secret_version, 1);
        ids.push(id);
    }
    let (_, http) = call(
        &server,
        &jwt,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/operator-connections/{}", ids[2]),
        None,
    )
    .await;
    assert_eq!(http["origin"], "https://hooks.example.com");
    assert_eq!(
        http["auth"],
        json!({ "scheme": "header", "name": "X-Api-Key" })
    );
    assert_eq!(
        decisions(&server, admin, "operator_connection.create")
            .await
            .len(),
        3
    );

    let (status, problem) = call(
        &server,
        &jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/operator-connections",
        Some(&creates()[0]),
    )
    .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("WYRD_OPERATOR_409_CONNECTION_CONFLICT")
        )
    );

    let (status, listed) = call(
        &server,
        &jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/operator-connections",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["connections"].as_array().expect("array").len(), 3);
    assert_eq!(
        listed["next"],
        Value::Null,
        "no limit lists every connection"
    );
    let (status, first) = call(
        &server,
        &jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/operator-connections?limit=2",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let next = first["next"].as_str().expect("a second page exists");
    let (status, rest) = call(
        &server,
        &jwt,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/operator-connections?limit=2&after={next}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rest["next"], Value::Null);
    let paged: Vec<&Value> = first["connections"]
        .as_array()
        .expect("first page")
        .iter()
        .chain(rest["connections"].as_array().expect("last page"))
        .collect();
    let every: Vec<&Value> = listed["connections"]
        .as_array()
        .expect("array")
        .iter()
        .collect();
    assert_eq!(paged, every, "pages continue in the complete list's order");
    for refused in ["limit=0", "limit=201", "after=not-an-id"] {
        let (status, problem) = call(
            &server,
            &jwt,
            Method::GET,
            &format!("/v1/tenants/test-tenant-1/operator-connections?{refused}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION", "{refused}");
    }

    let slack = format!("/v1/tenants/test-tenant-1/operator-connections/{}", ids[0]);
    let before = stored_row(&server, tenant, &ids[0]).await;
    let (status, view) = call(
        &server,
        &jwt,
        Method::PATCH,
        &slack,
        Some(&json!({ "provider": "slack", "workspace_id": "T0002" })),
    )
    .await;
    assert_eq!(
        (status, view["workspace_id"].as_str()),
        (StatusCode::OK, Some("T0002"))
    );
    let metadata_only = stored_row(&server, tenant, &ids[0]).await;
    assert_eq!(
        (&metadata_only.1, metadata_only.2),
        (&before.1, 1),
        "omitted secret is preserved"
    );

    let (status, view) = call(
        &server,
        &jwt,
        Method::PATCH,
        &slack,
        Some(&json!({ "provider": "slack", "bot_token": SECRETS[3] })),
    )
    .await;
    assert_eq!(
        (status, view["connection_id"].as_str()),
        (StatusCode::OK, Some(ids[0].as_str()))
    );
    let rotated = stored_row(&server, tenant, &ids[0]).await;
    assert_ne!(
        rotated.1, before.1,
        "supplied secret replaces the ciphertext"
    );
    assert_eq!(
        rotated.2, 2,
        "rotation bumps the secret version on the same identity"
    );

    let (status, problem) = call(
        &server,
        &jwt,
        Method::PATCH,
        &slack,
        Some(&json!({ "provider": "pager_duty", "integration_key": "x" })),
    )
    .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_OPERATOR_400_INVALID_CONNECTION")
        )
    );
    let (status, problem) = call(
        &server,
        &jwt,
        Method::PATCH,
        &slack,
        Some(&json!({ "provider": "slack", "name": "renamed", "bot_token": 123_456 })),
    )
    .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_OPERATOR_400_INVALID_CONNECTION")
        )
    );
    assert!(
        !problem.to_string().contains("123456"),
        "a rejected value is not echoed"
    );

    let (status, view) = call(&server, &jwt, Method::DELETE, &slack, None).await;
    assert_eq!(
        (status, view["status"].as_str()),
        (StatusCode::OK, Some("disabled"))
    );
    let (_, view) = call(&server, &jwt, Method::GET, &slack, None).await;
    assert_eq!(view["status"], "disabled", "DELETE keeps the row");
    let (status, view) = call(
        &server,
        &jwt,
        Method::PATCH,
        &slack,
        Some(&json!({ "provider": "slack", "status": "active" })),
    )
    .await;
    assert_eq!(
        (status, view["status"].as_str()),
        (StatusCode::OK, Some("active"))
    );

    let (status, view) = call(
        &server,
        &jwt,
        Method::GET,
        &format!("{slack}?include_secret=true&reveal=true"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        view.get("bot_token").is_none(),
        "a reveal query still returns the redacted view: {view}"
    );
    for suffix in ["secret", "reveal", "credentials"] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("{slack}/{suffix}"))
            .body(Body::empty())
            .expect("request builds");
        let response = server
            .oneshot_authenticated(&jwt, request)
            .await
            .expect("request responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("response body reads");
        assert!(
            matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
            ),
            "no secret read route exists: {suffix} -> {status}"
        );
        let text = String::from_utf8_lossy(&bytes);
        for secret in SECRETS {
            assert!(!text.contains(secret), "{suffix} leaked a secret");
        }
    }

    let (status, problem) = call(
        &server,
        &jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/operator-connections/not-a-uuid",
        None,
    )
    .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("WYRD_SPEC_400_VALIDATION"))
    );
    let (status, problem) = call(
        &server,
        &jwt,
        Method::GET,
        &format!(
            "/v1/tenants/test-tenant-1/operator-connections/{}",
            Uuid::now_v7()
        ),
        None,
    )
    .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_OPERATOR_404_CONNECTION_NOT_FOUND")
        )
    );

    let logged = logs.text();
    assert!(
        logged.contains("operator-connections"),
        "the capture observed the connection requests"
    );
    for secret in SECRETS {
        assert!(!logged.contains(secret), "a plaintext secret was logged");
    }
}

/// `connections:read` reads but cannot write, a role without either is denied
/// both, every decision is audited, and another tenant's administrator sees
/// none of the connections.
///
/// # Panics
/// Panics when a permission, audit, or isolation expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn read_write_separation_and_tenant_isolation() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin) = user(&server, "oc-iso-admin", &["admin"]).await;
    let (_, created) = call(
        &server,
        &admin,
        Method::POST,
        "/v1/tenants/test-tenant-1/operator-connections",
        Some(&creates()[1]),
    )
    .await;
    let path = format!(
        "/v1/tenants/test-tenant-1/operator-connections/{}",
        created["connection_id"].as_str().expect("id")
    );

    custom_role(
        &server,
        "connections_reader",
        json!([{ "resource": "connections", "action": "read" }]),
    )
    .await;
    let (reader_id, reader) = user(&server, "oc-reader", &["connections_reader"]).await;
    assert_eq!(
        call(&server, &reader, Method::GET, &path, None).await.0,
        StatusCode::OK
    );
    let (status, problem) = call(&server, &reader, Method::DELETE, &path, None).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("WYRD_PERMISSION_403_DENIED_RBAC")
        )
    );
    assert_eq!(
        decisions(&server, reader_id, "operator_connection.disable").await,
        vec![("connections:write".to_owned(), "denied".to_owned())]
    );
    assert_eq!(
        decisions(&server, reader_id, "operator_connection.read").await,
        vec![("connections:read".to_owned(), "allowed".to_owned())]
    );

    custom_role(
        &server,
        "cards_reader",
        json!([{ "resource": "cards", "action": "read" }]),
    )
    .await;
    let (_, outsider) = user(&server, "oc-outsider", &["cards_reader"]).await;
    assert_eq!(
        call(
            &server,
            &outsider,
            Method::GET,
            "/v1/tenants/test-tenant-1/operator-connections",
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &server,
            &outsider,
            Method::POST,
            "/v1/tenants/test-tenant-1/operator-connections",
            Some(&creates()[0])
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    let other = server.seed_tenant("oc-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "oc-other-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign = server
        .exchange_api_key(foreign.api_key().expect("api key"))
        .await
        .expect("api key exchanges");
    let (status, listed) = call(
        &server,
        &foreign,
        Method::GET,
        "/v1/tenants/oc-other/operator-connections",
        None,
    )
    .await;
    assert_eq!(
        (status, &listed["connections"]),
        (StatusCode::OK, &json!([]))
    );
    let elsewhere = path.replacen("/test-tenant-1/", "/oc-other/", 1);
    for method in [Method::GET, Method::DELETE] {
        let (status, problem) = call(&server, &foreign, method, &elsewhere, None).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (
                StatusCode::NOT_FOUND,
                Some("WYRD_OPERATOR_404_CONNECTION_NOT_FOUND")
            )
        );
    }
    let (status, _) = call(
        &server,
        &foreign,
        Method::POST,
        "/v1/tenants/oc-other/operator-connections",
        Some(&creates()[1]),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "names are unique per tenant only"
    );
}

/// Without `[kms]`, or with a wrapping backend that cannot be reached,
/// credential writes refuse with the stable retryable key error and a
/// constant detail that names no backend location, while reads keep working.
///
/// # Panics
/// Panics when a refusal or the unaffected read differs.
#[tokio::test(flavor = "current_thread")]
async fn missing_key_refuses_only_credential_writes() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("port reserves");
    let unreachable = format!("http://{}", closed.local_addr().expect("addr"));
    drop(closed);
    let cases = [
        ("no [kms]", KmsConfig::default()),
        (
            "unreachable backend",
            KmsConfig {
                backend: Some(KmsBackendKind::VaultTransit),
                active_key: Some("wyrd-operators".to_owned()),
                endpoint: Some(unreachable.clone()),
                vault_token: Some(secrecy::SecretString::from("boot-vault-token")),
                ..KmsConfig::default()
            },
        ),
    ];
    for (case, kms) in cases {
        let server = WyrdTestServer::builder()
            .with_kms_for_test(kms)
            .start_in_process()
            .await
            .expect("test server starts");
        let (_, jwt) = user(&server, "oc-nokey", &["admin"]).await;
        let (status, problem) = call(
            &server,
            &jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/operator-connections",
            Some(&creates()[0]),
        )
        .await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some("WYRD_OPERATOR_503_KEY_UNAVAILABLE")
            ),
            "{case}: {problem}"
        );
        for selector in [unreachable.as_str(), "wyrd-operators", "boot-vault-token"] {
            assert!(
                !problem.to_string().contains(selector),
                "{case} leaked {selector}: {problem}"
            );
        }
        assert_eq!(
            problem["detail"].as_str(),
            Some(
                "stored-secret encryption could not seal or open the Operator credential; \
                 retry once [kms] is restored"
            ),
            "{case}"
        );
        assert_eq!(
            call(
                &server,
                &jwt,
                Method::GET,
                "/v1/tenants/test-tenant-1/operator-connections",
                None
            )
            .await
            .0,
            StatusCode::OK,
            "{case}"
        );
    }
}

/// Declare the Agent `name` whose one binding sends `reaction` on failure, as
/// `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn declare_reaction(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
    reaction: Value,
) -> (StatusCode, Value) {
    let body = json!({ "submissions": [
        { "apiVersion": "wyrd/v1", "kind": "Verifier",
          "metadata": { "name": "oc-check", "version": "1.0.0" },
          "spec": { "inputs": { "answer": { "type": "json" } }, "requirements": [{
              "id": "answered", "statement": "There is an answer.",
              "check": { "kind": "assert", "path": "inputs.answer", "operator": "is_not_null" } }] },
          "artifacts": [] },
        { "apiVersion": "wyrd/v1", "kind": "Agent",
          "metadata": { "name": name, "version": "1.0.0" },
          "spec": {
              "prompt": { "provider": "openai", "model": "gpt-4o",
                          "messages": [{ "role": "user", "content": "hello" }] },
              "execution_route": { "kind": "native" },
              "verified_by": [{
                  "verifier": { "sibling": { "kind": "Verifier", "name": "oc-check", "version": "1.0.0" } },
                  "on_failure": [reaction] }] },
          "artifacts": [] },
    ] });
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/cards")
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", format!("oc-register-{name}"))
        .body(Body::from(body.to_string()))
        .expect("registration request builds");
    decoded(
        server
            .oneshot_authenticated(jwt, request)
            .await
            .expect("registration responds"),
    )
    .await
}

/// A binding reacts only through an active connection or destination: an
/// HTTP reaction needs a connection whose origin and auth scheme match, a
/// destination reaction needs an active destination, and each mismatch is
/// refused with its stable code.
///
/// # Panics
/// Panics when an accepted declaration is refused or a mismatch is accepted.
#[tokio::test(flavor = "current_thread")]
async fn registration_binds_exact_connection_authority() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, jwt) = user(&server, "oc-registrar", &["admin"]).await;
    let connections = create_connections(&server, &jwt).await;
    server
        .seed_destination(
            "ops-alerts",
            &json!({ "kind": "slack", "connection": "ops-slack",
                     "channel_id": "C0123456789", "text": "verification failed" }),
        )
        .await
        .expect("destination stores");
    let http = |url: &str, auth: Value| json!({ "kind": "http", "method": "post", "url": url, "auth": auth });
    let header_scheme =
        json!({ "scheme": "header", "name": "x-api-key", "connection": "ops-hooks" });
    let matching = http(
        "https://hooks.example.com/v1/{{subject_uid}}",
        header_scheme.clone(),
    );
    let alerts = |name: &str| json!({ "kind": "destination", "destination": name });
    for (name, reaction) in [
        ("oc-destination", alerts("ops-alerts")),
        ("oc-http", matching.clone()),
    ] {
        let (status, body) = declare_reaction(&server, &jwt, name, reaction).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
    let unavailable = "WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE";
    for (name, reaction, code) in [
        (
            "oc-missing",
            alerts("no-such-destination"),
            "WYRD_SPEC_400_DESTINATION_UNAVAILABLE",
        ),
        (
            "oc-wrong-origin",
            http("https://hooks.example.com:8443/v1", header_scheme),
            unavailable,
        ),
        (
            "oc-wrong-scheme",
            http(
                "https://hooks.example.com/v1",
                json!({ "scheme": "bearer", "connection": "ops-hooks" }),
            ),
            unavailable,
        ),
    ] {
        let (status, problem) = declare_reaction(&server, &jwt, name, reaction).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some(code)),
            "{name}: {problem}"
        );
    }
    let (status, _) = call(
        &server,
        &jwt,
        Method::DELETE,
        &format!(
            "/v1/tenants/test-tenant-1/operator-connections/{}",
            connections["http"]
        ),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, problem) = declare_reaction(&server, &jwt, "oc-disabled", matching).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some(unavailable)),
        "{problem}"
    );
}

/// Create every [`creates`] connection as `jwt`; returns their IDs by
/// provider.
///
/// # Panics
/// Panics when a create is refused.
async fn create_connections(server: &WyrdTestServer, jwt: &str) -> BTreeMap<String, String> {
    let mut ids = BTreeMap::new();
    for body in creates() {
        let (status, view) = call(
            server,
            jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/operator-connections",
            Some(&body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        let text = |field: &str| view[field].as_str().expect("text field").to_owned();
        ids.insert(text("provider"), text("connection_id"));
    }
    ids
}

/// A connection grant reaches only the connection it names: its holder reads
/// and disables that one and cannot list or touch another.
///
/// # Panics
/// Panics when a scoped grant reaches another connection, or a covered
/// operation is refused.
#[tokio::test(flavor = "current_thread")]
async fn connection_grants_reach_one_connection() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin) = user(&server, "oc-admin", &["admin"]).await;
    let connections = create_connections(&server, &admin).await;
    let http = connections["http"].as_str();
    let slack = connections["slack"].as_str();
    custom_role(
        &server,
        "connection_reader",
        json!([{ "resource": "connections", "action": "read" }]),
    )
    .await;
    custom_role(
        &server,
        "connection_keeper",
        json!([{ "resource": "connections", "action": "write" }]),
    )
    .await;
    let scope = PermissionScope::Connection(http.parse().expect("connection id"));
    let keeper = server
        .bootstrap_user("oc-scoped", &[])
        .await
        .expect("user bootstraps");
    for role in ["connection_reader", "connection_keeper"] {
        server
            .grant_role_at(&keeper, role, &scope)
            .await
            .expect("scoped role grants");
    }
    let Bootstrap::User { jwt: scoped, .. } = keeper else {
        panic!("user bootstrap returned a non-user principal");
    };
    let at = |id: &str| format!("/v1/tenants/test-tenant-1/operator-connections/{id}");
    let list = "/v1/tenants/test-tenant-1/operator-connections".to_owned();
    for (method, path, expected) in [
        (Method::GET, at(http), StatusCode::OK),
        (Method::GET, at(slack), StatusCode::FORBIDDEN),
        (Method::GET, list, StatusCode::FORBIDDEN),
        (Method::DELETE, at(slack), StatusCode::FORBIDDEN),
        (Method::DELETE, at(http), StatusCode::OK),
    ] {
        let (status, body) = call(&server, &scoped, method.clone(), &path, None).await;
        assert_eq!(status, expected, "{method} {path}: {body}");
    }
}

/// Destination collection of the fixture workspace.
const DESTINATIONS: &str = "/v1/tenants/test-tenant-1/destinations";
/// Notification test route of the fixture workspace.
const TESTS: &str = "/v1/tenants/test-tenant-1/destination-tests";
/// Refusal code of a caller without a required grant.
const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";

/// A Slack target sending to `channel_id` through `connection`.
fn slack_channel(connection: &str, channel_id: &str) -> Value {
    json!({ "kind": "slack", "connection": connection, "channel_id": channel_id,
            "text": "verification {{verdict}}" })
}

/// A PagerDuty target sending to `route` through the fixture connection.
fn pager_channel(route: &str) -> Value {
    json!({ "kind": "pager_duty", "connection": "ops-pagerduty", "route": route,
            "severity": "critical", "summary": "verification failed" })
}

/// A test-server workspace with every connection and mock providers.
struct Notifications {
    /// The in-process server.
    server: WyrdTestServer,
    /// Administrator token.
    admin: String,
    /// Connection IDs by provider.
    connections: BTreeMap<String, String>,
    /// Slack at `/slack` and PagerDuty at `/pagerduty`.
    provider: MockServer,
}

impl Notifications {
    /// Boot the server against a mock provider and create the connections.
    ///
    /// Slack confirms every channel except `C-REFUSED`, which it does not
    /// know, `C-BROKEN`, which answers 500, and `C-SLOW`, which answers after
    /// the test has given up.
    ///
    /// # Panics
    /// Panics when startup or a connection create fails.
    async fn start() -> Self {
        let provider = MockServer::start().await;
        let refused = json!({ "ok": false, "error": "channel_not_found" });
        let posted = json!({ "ok": true });
        for (channel, reply) in [
            (
                "C-REFUSED",
                ResponseTemplate::new(200).set_body_json(refused),
            ),
            ("C-BROKEN", ResponseTemplate::new(500)),
            (
                "C-SLOW",
                ResponseTemplate::new(200)
                    .set_body_json(&posted)
                    .set_delay(std::time::Duration::from_secs(30)),
            ),
        ] {
            Mock::given(path("/slack"))
                .and(body_partial_json(json!({ "channel": channel })))
                .respond_with(reply)
                .with_priority(1)
                .mount(&provider)
                .await;
        }
        Mock::given(path("/slack"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&posted))
            .mount(&provider)
            .await;
        Mock::given(path("/pagerduty"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
            .mount(&provider)
            .await;
        let at = |route: &str| {
            format!("{}{route}", provider.uri())
                .parse()
                .expect("provider URL")
        };
        let server = WyrdTestServer::builder()
            .with_provider_endpoints_for_test(ProviderEndpoints {
                slack: at("/slack"),
                pager_duty: at("/pagerduty"),
            })
            .start_in_process()
            .await
            .expect("test server starts");
        let (_, admin) = user(&server, "nd-admin", &["admin"]).await;
        let connections = create_connections(&server, &admin).await;
        for (role, resource, action) in [
            ("destination_reader", "destinations", "read"),
            ("destination_writer", "destinations", "write"),
            ("destination_tester", "destinations", "invoke"),
            ("connection_user", "connections", "use"),
        ] {
            custom_role(
                &server,
                role,
                json!([{ "resource": resource, "action": action }]),
            )
            .await;
        }
        Self {
            server,
            admin,
            connections,
            provider,
        }
    }

    /// Bootstrap a user holding each role at its scope and return its token.
    ///
    /// # Panics
    /// Panics when bootstrapping or a grant fails.
    async fn holder(&self, name: &str, grants: &[(&str, PermissionScope)]) -> String {
        let principal = self
            .server
            .bootstrap_user(name, &[])
            .await
            .expect("user bootstraps");
        for (role, scope) in grants {
            self.server
                .grant_role_at(&principal, role, scope)
                .await
                .expect("scoped role grants");
        }
        let Bootstrap::User { jwt, .. } = principal else {
            panic!("user bootstrap returned a non-user principal");
        };
        jwt
    }

    /// The scope of the `provider` connection alone.
    ///
    /// # Panics
    /// Panics when the fixture has no such connection.
    fn connection(&self, provider: &str) -> PermissionScope {
        PermissionScope::Connection(self.connections[provider].parse().expect("connection id"))
    }

    /// Create destination `name` as the administrator and return its view.
    ///
    /// # Panics
    /// Panics when the create is refused.
    async fn destination(&self, name: &str, channel: Value) -> Value {
        let body = json!({ "name": name, "channel": channel });
        let (status, view) = self
            .send(&self.admin, Method::POST, DESTINATIONS, &body)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        view
    }

    /// Send `body` to `uri` as `jwt`.
    async fn send(
        &self,
        jwt: &str,
        method: Method,
        uri: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        call(&self.server, jwt, method, uri, Some(body)).await
    }

    /// Require `body` sent to `uri` as `jwt` to be refused with `code`.
    ///
    /// # Panics
    /// Panics when the response differs.
    async fn refused(
        &self,
        jwt: &str,
        (method, uri, body): (Method, &str, &Value),
        (status, code): (StatusCode, &str),
        case: &str,
    ) {
        let (answered, problem) = self.send(jwt, method, uri, body).await;
        assert_eq!(
            (answered, problem["code"].as_str()),
            (status, Some(code)),
            "{case}: {problem}"
        );
    }

    /// Bodies the provider received, oldest first.
    ///
    /// # Panics
    /// Panics when the provider records nothing or a body is not JSON.
    async fn received(&self) -> Vec<Value> {
        self.provider
            .received_requests()
            .await
            .expect("requests recorded")
            .iter()
            .map(|request| serde_json::from_slice(&request.body).expect("JSON body"))
            .collect()
    }

    /// Retained test rows as (destination, draft, routing, outcome, reason),
    /// in the order the tests were made.
    ///
    /// # Panics
    /// Panics when recording does not settle or the rows cannot be read.
    async fn records(&self) -> Vec<Vec<Option<String>>> {
        self.server
            .settle_bifrost_outbox()
            .await
            .expect("records settle");
        self.server
            .retained_system_records(
                self.server.data_tenant_id(),
                "SELECT destination_id, CAST(draft AS VARCHAR), routing, outcome, reason \
                 FROM bifrost.system.destination_tests ORDER BY tested_at"
                    .to_owned(),
            )
            .await
            .expect("test records read")
    }
}

/// The path of the destination `view` describes.
///
/// # Panics
/// Panics when `view` has no ID.
fn item(view: &Value) -> String {
    format!(
        "{DESTINATIONS}/{}",
        view["destination_id"].as_str().expect("destination id")
    )
}

/// Destinations are created, paged, read, edited, disabled, and removed under
/// their own grants: selecting a connection also needs use of that connection,
/// a scoped grant reaches one destination, another workspace sees and reaches
/// nothing, and a referenced destination cannot be removed even when disabled.
///
/// # Panics
/// Panics when any status, code, readback, or audited decision differs.
#[tokio::test(flavor = "current_thread")]
async fn destinations_are_managed_with_separate_connection_authority() {
    let fixture = Notifications::start().await;
    let admin = fixture.admin.as_str();
    let alerts = fixture
        .destination("ops-alerts", slack_channel("ops-slack", "C-ALERTS"))
        .await;
    let pages = fixture
        .destination("ops-pages", pager_channel("model-alerts"))
        .await;
    assert_eq!(
        (&alerts["channel"], &alerts["status"], &alerts["revision"]),
        (
            &slack_channel("ops-slack", "C-ALERTS"),
            &json!("active"),
            &json!(1)
        )
    );

    let (status, first) = call(
        &fixture.server,
        admin,
        Method::GET,
        &format!("{DESTINATIONS}?limit=1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        first,
        json!({ "destinations": [alerts], "next": "ops-alerts" })
    );
    let (_, last) = call(
        &fixture.server,
        admin,
        Method::GET,
        &format!("{DESTINATIONS}?limit=1&after=ops-alerts"),
        None,
    )
    .await;
    assert_eq!(last, json!({ "destinations": [pages], "next": null }));

    // Creating needs the workspace write and use of the selected connection.
    let slack_only = [
        ("destination_writer", PermissionScope::All),
        ("connection_user", fixture.connection("slack")),
    ];
    let author = fixture.holder("nd-author", &slack_only).await;
    let (writer_id, writer) = user(&fixture.server, "nd-writer", &["destination_writer"]).await;
    let create = |name: &str, channel: Value| json!({ "name": name, "channel": channel });
    let slack = create("team-slack", slack_channel("ops-slack", "C-TEAM"));
    let forbidden = (StatusCode::FORBIDDEN, DENIED);
    fixture
        .refused(
            &writer,
            (Method::POST, DESTINATIONS, &slack),
            forbidden,
            "write without use",
        )
        .await;
    assert_eq!(
        decisions(&fixture.server, writer_id, "destination.create").await,
        [
            ("destinations:write", "allowed"),
            ("connections:use", "denied")
        ]
        .map(|(permission, outcome)| (permission.to_owned(), outcome.to_owned()))
    );
    fixture
        .refused(
            &author,
            (
                Method::POST,
                DESTINATIONS,
                &create("team-pages", pager_channel("team")),
            ),
            forbidden,
            "use of another connection",
        )
        .await;
    let (status, team) = fixture
        .send(&author, Method::POST, DESTINATIONS, &slack)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{team}");
    let unavailable = (
        StatusCode::BAD_REQUEST,
        "WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE",
    );
    let conflict = (StatusCode::CONFLICT, "WYRD_DESTINATION_409_CONFLICT");
    for (case, body, expected) in [
        ("a taken name", slack.clone(), conflict),
        (
            "a connection of another provider",
            create("wrong-kind", slack_channel("ops-pagerduty", "C1")),
            unavailable,
        ),
        (
            "a blank channel",
            create("blank", slack_channel("ops-slack", " ")),
            (StatusCode::BAD_REQUEST, "WYRD_SPEC_400_INVALID_OPERATOR"),
        ),
    ] {
        fixture
            .refused(admin, (Method::POST, DESTINATIONS, &body), expected, case)
            .await;
    }

    // Editing the target keeps the connection's authority separate too.
    let team_path = item(&team);
    let moved = json!({ "revision": 1, "channel": slack_channel("ops-slack", "C-MOVED") });
    let (status, edited) = fixture
        .send(&writer, Method::PATCH, &team_path, &moved)
        .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(
        (&edited["channel"], &edited["revision"]),
        (&moved["channel"], &json!(2))
    );
    fixture
        .refused(
            admin,
            (Method::PATCH, &team_path, &moved),
            conflict,
            "a stale revision",
        )
        .await;
    fixture
        .refused(
            &author,
            (
                Method::PATCH,
                &team_path,
                &json!({ "revision": 2, "channel": pager_channel("team") }),
            ),
            forbidden,
            "an edit selecting another connection",
        )
        .await;

    // A destination grant reaches only the destination it names.
    let scope = PermissionScope::Destination(
        team["destination_id"]
            .as_str()
            .expect("id")
            .parse()
            .expect("destination id"),
    );
    let reader = fixture
        .holder("nd-reader", &[("destination_reader", scope)])
        .await;
    for (path, expected) in [
        (team_path.as_str(), StatusCode::OK),
        (&item(&alerts), StatusCode::FORBIDDEN),
        (DESTINATIONS, StatusCode::FORBIDDEN),
    ] {
        let (status, body) = call(&fixture.server, &reader, Method::GET, path, None).await;
        assert_eq!(status, expected, "{path}: {body}");
    }

    // Another workspace reaches neither the destination nor the connection.
    let other = fixture
        .server
        .seed_tenant("nd-other")
        .await
        .expect("tenant seeds");
    let foreign = fixture
        .server
        .bootstrap_service_in_tenant(other, "nd-foreign", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign = fixture
        .server
        .exchange_api_key(foreign.api_key().expect("api key"))
        .await
        .expect("api key exchanges");
    let elsewhere = |path: &str| path.replacen("/test-tenant-1/", "/nd-other/", 1);
    let missing = (StatusCode::NOT_FOUND, "WYRD_DESTINATION_404_NOT_FOUND");
    let disable = json!({ "revision": 2, "status": "disabled" });
    let saved = json!({ "target": "saved", "destination_id": team["destination_id"] });
    for (method, path, body, expected) in [
        (Method::GET, elsewhere(&team_path), &Value::Null, missing),
        (Method::PATCH, elsewhere(&team_path), &disable, missing),
        (Method::DELETE, elsewhere(&team_path), &Value::Null, missing),
        (Method::POST, elsewhere(TESTS), &saved, missing),
        (Method::POST, elsewhere(DESTINATIONS), &slack, unavailable),
    ] {
        fixture
            .refused(
                &foreign,
                (method.clone(), &path, body),
                expected,
                &format!("foreign {method} {path}"),
            )
            .await;
    }

    // A referenced destination can be disabled but not removed.
    let reaction = json!({ "kind": "destination", "destination": "ops-alerts" });
    let (status, body) = declare_reaction(&fixture.server, admin, "nd-agent", reaction).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alerts_path = item(&alerts);
    let in_use = (StatusCode::CONFLICT, "WYRD_DESTINATION_409_IN_USE");
    let remove = (Method::DELETE, alerts_path.as_str(), &Value::Null);
    fixture
        .refused(admin, remove.clone(), in_use, "referenced")
        .await;
    let disable = json!({ "revision": 1, "status": "disabled" });
    let (status, disabled) = fixture
        .send(admin, Method::PATCH, &alerts_path, &disable)
        .await;
    assert_eq!(
        (status, &disabled["status"], &disabled["channel"]),
        (StatusCode::OK, &json!("disabled"), &alerts["channel"])
    );
    fixture
        .refused(admin, remove, in_use, "referenced and disabled")
        .await;
    let (status, body) = call(&fixture.server, admin, Method::DELETE, &team_path, None).await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
    fixture
        .refused(
            admin,
            (Method::GET, &team_path, &Value::Null),
            missing,
            "removed",
        )
        .await;
    assert_eq!(fixture.received().await, Vec::<Value>::new());
}

/// The saved target is tested with invoke on it alone; a draft, even of that
/// same destination, needs workspace write, workspace invoke, and use of its
/// connection. Without any one of them, or with one limited to the saved
/// destination or another connection, nothing is sent. A test changes no
/// configuration and starts no verification, and each send is one record.
///
/// # Panics
/// Panics when a grant set sends or refuses wrongly, the provider receives
/// another target, or stored state changes.
#[tokio::test(flavor = "current_thread")]
async fn saved_and_draft_tests_need_exactly_their_grants() {
    let fixture = Notifications::start().await;
    let stored = fixture
        .destination("ops-alerts", slack_channel("ops-slack", "C-SAVED"))
        .await;
    let id = stored["destination_id"].as_str().expect("destination id");
    let this = PermissionScope::Destination(id.parse().expect("destination id"));
    let saved = json!({ "target": "saved", "destination_id": id, "revision": 1 });
    let edited = json!({ "target": "draft", "destination_id": id,
                         "channel": slack_channel("ops-slack", "C-EDITED") });
    let new = json!({ "target": "draft", "channel": slack_channel("ops-slack", "C-NEW") });
    let tester = |scope: &PermissionScope| ("destination_tester", scope.clone());
    let writer = |scope: &PermissionScope| ("destination_writer", scope.clone());
    let user_of = |provider: &str| ("connection_user", fixture.connection(provider));
    let all = PermissionScope::All;

    let forbidden = (StatusCode::FORBIDDEN, DENIED);
    let invoker = fixture.holder("nd-invoker", &[tester(&this)]).await;
    let author = fixture
        .holder(
            "nd-drafter",
            &[writer(&all), tester(&all), user_of("slack")],
        )
        .await;
    let without_invoke = fixture
        .holder("nd-no-invoke", &[writer(&all), user_of("slack")])
        .await;
    fixture
        .refused(
            &without_invoke,
            (Method::POST, TESTS, &saved),
            forbidden,
            "saved without invoke",
        )
        .await;
    for (name, grants) in [
        ("nd-lacks-write", vec![tester(&all), user_of("slack")]),
        ("nd-lacks-invoke", vec![writer(&all), user_of("slack")]),
        ("nd-lacks-use", vec![writer(&all), tester(&all)]),
        (
            "nd-one-write",
            vec![writer(&this), tester(&all), user_of("slack")],
        ),
        (
            "nd-one-invoke",
            vec![writer(&all), tester(&this), user_of("slack")],
        ),
        (
            "nd-other-use",
            vec![writer(&all), tester(&all), user_of("pager_duty")],
        ),
    ] {
        let jwt = fixture.holder(name, &grants).await;
        for draft in [&edited, &new] {
            fixture
                .refused(&jwt, (Method::POST, TESTS, draft), forbidden, name)
                .await;
        }
    }
    assert_eq!(
        fixture.received().await,
        Vec::<Value>::new(),
        "a refused test reaches no provider"
    );

    for (jwt, body, channel) in [
        (&invoker, &saved, "C-SAVED"),
        (&author, &edited, "C-EDITED"),
        (&author, &new, "C-NEW"),
    ] {
        let (status, result) = fixture.send(jwt, Method::POST, TESTS, body).await;
        assert_eq!(
            (status, &result["outcome"], &result["provider"]),
            (StatusCode::OK, &json!("accepted"), &json!("slack")),
            "{channel}: {result}"
        );
    }
    let sent = fixture.received().await;
    let channels: Vec<_> = sent.iter().map(|body| &body["channel"]).collect();
    assert_eq!(channels, ["C-SAVED", "C-EDITED", "C-NEW"]);
    for body in &sent {
        let text = body["text"].as_str().expect("message text");
        assert!(text.starts_with("[Wyrd test] "), "{text}");
        assert!(!text.contains("verdict"), "the saved template is not sent");
    }

    let row = |destination: Option<&str>, draft: &str, routing: &str| {
        vec![
            destination.map(str::to_owned),
            Some(draft.to_owned()),
            Some(routing.to_owned()),
            Some("accepted".to_owned()),
            None,
        ]
    };
    assert_eq!(
        fixture.records().await,
        [
            row(Some(id), "false", "C-SAVED"),
            row(Some(id), "true", "C-EDITED"),
            row(None, "true", "C-NEW"),
        ]
    );
    let (_, listed) = call(
        &fixture.server,
        &fixture.admin,
        Method::GET,
        DESTINATIONS,
        None,
    )
    .await;
    assert_eq!(listed, json!({ "destinations": [stored], "next": null }));
    let mut conn = fixture
        .server
        .tenant_conn_for(fixture.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let started: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM wyrd.verification_bindings) \
              + (SELECT count(*) FROM wyrd.verification_queue) \
              + (SELECT count(*) FROM wyrd.operator_dispatches)",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("verification rows count");
    assert_eq!(started, 0, "a test binds, executes, and dispatches nothing");
}

/// A test whose confirmed target changed, is disabled, or cannot be resolved
/// sends nothing, and a workspace past its rate is told when to retry without
/// another provider call.
///
/// # Panics
/// Panics when a refusal differs or the provider hears of a refused test.
#[tokio::test(flavor = "current_thread")]
async fn refused_targets_and_rate_excess_reach_no_provider() {
    let fixture = Notifications::start().await;
    let admin = fixture.admin.as_str();
    let stored = fixture
        .destination("ops-alerts", slack_channel("ops-slack", "C-SAVED"))
        .await;
    let id = &stored["destination_id"];
    let saved =
        |revision: i64| json!({ "target": "saved", "destination_id": id, "revision": revision });
    let draft = |channel: Value| json!({ "target": "draft", "channel": channel });
    let unavailable = "WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE";
    let bad = StatusCode::BAD_REQUEST;

    let edit = json!({ "revision": 1, "channel": slack_channel("ops-slack", "C-MOVED") });
    let (status, _) = fixture
        .send(admin, Method::PATCH, &item(&stored), &edit)
        .await;
    assert_eq!(status, StatusCode::OK);
    fixture
        .refused(
            admin,
            (Method::POST, TESTS, &saved(1)),
            (StatusCode::CONFLICT, "WYRD_DESTINATION_409_CONFLICT"),
            "changed since confirmed",
        )
        .await;
    let disable = json!({ "revision": 2, "status": "disabled" });
    let (status, _) = fixture
        .send(admin, Method::PATCH, &item(&stored), &disable)
        .await;
    assert_eq!(status, StatusCode::OK);
    let pager = format!(
        "/v1/tenants/test-tenant-1/operator-connections/{}",
        fixture.connections["pager_duty"]
    );
    let (status, _) = call(&fixture.server, admin, Method::DELETE, &pager, None).await;
    assert_eq!(status, StatusCode::OK);
    let disabled = "WYRD_SPEC_400_DESTINATION_UNAVAILABLE";
    let edited = json!({ "target": "draft", "destination_id": id,
                         "channel": slack_channel("ops-slack", "C-EDITED") });
    for (case, body, expected) in [
        ("disabled destination", saved(3), (bad, disabled)),
        ("edit of a disabled destination", edited, (bad, disabled)),
        (
            "disabled connection",
            draft(pager_channel("model-alerts")),
            (bad, unavailable),
        ),
        (
            "connection of another provider",
            draft(slack_channel("ops-pagerduty", "C1")),
            (bad, unavailable),
        ),
        (
            "missing connection",
            draft(slack_channel("no-such-connection", "C1")),
            (bad, unavailable),
        ),
    ] {
        fixture
            .refused(admin, (Method::POST, TESTS, &body), expected, case)
            .await;
    }
    assert_eq!(fixture.received().await, Vec::<Value>::new());

    let sendable = draft(slack_channel("ops-slack", "C-NEW"));
    let mut sent = 0;
    let limited = loop {
        let request = Request::builder()
            .method(Method::POST)
            .uri(TESTS)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(sendable.to_string()))
            .expect("request builds");
        let response = fixture
            .server
            .oneshot_authenticated(admin, request)
            .await
            .expect("request responds");
        if response.status() != StatusCode::OK {
            break response;
        }
        sent += 1;
        assert!(sent <= 10, "the workspace's rate never refused");
    };
    let retry_after: u64 = limited.headers()[header::RETRY_AFTER]
        .to_str()
        .expect("header is text")
        .parse()
        .expect("seconds");
    assert!((1..=60).contains(&retry_after), "{retry_after}");
    let (status, problem) = decoded(limited).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::TOO_MANY_REQUESTS,
            Some("WYRD_DESTINATION_429_TEST_ATTEMPTS")
        )
    );
    assert!(sent > 0, "a workspace inside its rate sends");
    assert_eq!(fixture.received().await.len(), sent);
}

/// The result says only what the provider answered: PagerDuty accepting the
/// marked event, Slack refusing the channel, a provider error, and a send
/// that got no answer, which stays unknown and is not sent again.
///
/// # Panics
/// Panics when an outcome, a sent request, or a record differs.
#[tokio::test(flavor = "current_thread")]
async fn test_results_report_only_what_the_provider_answered() {
    let fixture = Notifications::start().await;
    let test = async |channel: Value| {
        let body = json!({ "target": "draft", "channel": channel });
        let (status, result) = fixture
            .send(&fixture.admin, Method::POST, TESTS, &body)
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result
    };

    let paged = test(pager_channel("model-alerts")).await;
    assert_eq!(
        (&paged["outcome"], &paged["reason"]),
        (&json!("accepted"), &Value::Null)
    );
    let events = fixture.received().await;
    let [event] = events.as_slice() else {
        panic!("one test sends one event: {events:?}");
    };
    assert_eq!(
        (&event["routing_key"], &event["event_action"]),
        (&json!(SECRETS[1]), &json!("trigger"))
    );
    assert_eq!(
        event["dedup_key"], paged["test_id"],
        "each test is its own alert"
    );
    assert_eq!(
        (
            &event["payload"]["severity"],
            &event["payload"]["custom_details"]
        ),
        (
            &json!("critical"),
            &json!({ "wyrd_route": "model-alerts", "wyrd_test": true })
        )
    );
    let summary = event["payload"]["summary"].as_str().expect("summary");
    assert!(summary.starts_with("[Wyrd test] "), "{summary}");

    let mut expected = vec![("accepted", None)];
    for (channel, outcome, reason) in [
        ("C-REFUSED", "failed", "provider_rejected"),
        ("C-BROKEN", "failed", "provider_transient"),
        ("C-SLOW", "unknown", "attempt_timed_out"),
    ] {
        let result = test(slack_channel("ops-slack", channel)).await;
        assert_eq!(
            (&result["outcome"], &result["reason"]),
            (&json!(outcome), &json!(reason)),
            "{channel}"
        );
        expected.push((outcome, Some(reason)));
    }
    let requests = fixture
        .provider
        .received_requests()
        .await
        .expect("requests recorded");
    assert_eq!(requests.len(), 4, "every test is sent exactly once");
    assert_eq!(
        requests[1].headers[header::AUTHORIZATION.as_str()],
        format!("Bearer {}", SECRETS[0])
    );
    let recorded: Vec<_> = fixture
        .records()
        .await
        .into_iter()
        .map(|row| (row[3].clone().unwrap_or_default(), row[4].clone()))
        .collect();
    let expected: Vec<_> = expected
        .into_iter()
        .map(|(outcome, reason)| (outcome.to_owned(), reason.map(str::to_owned)))
        .collect();
    assert_eq!(recorded, expected);
    assert_eq!(
        fixture.received().await.len(),
        4,
        "an unknown test is not sent again"
    );
}

/// Reading destinations over HTTP costs the same at one and fifty of them.
///
/// The directory and one destination each add a single destination statement to
/// what authenticating the same bearer costs, submit nothing to Bifrost, and
/// return exactly the created destinations in name order. A caller without
/// `destinations:read` is refused before any destination is read.
///
/// # Panics
/// Panics when a probe misses its control request, or any status, row, order,
/// or count differs.
#[tokio::test]
async fn destination_reads_cost_the_same_at_one_and_fifty() {
    use tracing::Instrument as _;

    let capture = wyrd_testing::StatementCapture::installed(&["destination.request"]);
    let fixture = Notifications::start().await;
    let denied = fixture
        .holder("nd-unread", &[("destination_tester", PermissionScope::All)])
        .await;
    let measure = async |jwt: &str, uri: &str| {
        capture.take();
        let _ = capture.take_submissions();
        let answer = call(&fixture.server, jwt, Method::GET, uri, None)
            .instrument(tracing::info_span!("destination.request"))
            .await;
        let statements: Vec<String> = capture.take().into_iter().map(|(_, sql)| sql).collect();
        (answer, statements, capture.take_submissions())
    };

    // The submission probe registers a query known to reach Bifrost.
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/tenants/test-tenant-1/query")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.executions" })
                .to_string(),
        ))
        .expect("request builds");
    let response = fixture
        .server
        .oneshot_authenticated(&fixture.admin, request)
        .instrument(tracing::info_span!("destination.request"))
        .await
        .expect("query responds");
    assert_eq!(response.status(), StatusCode::OK);
    to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("query drains");
    assert_eq!(capture.take_submissions(), 1);

    let mut created: Vec<Value> = Vec::new();
    for count in [1, 50] {
        for index in created.len()..count {
            let channel = slack_channel("ops-slack", &format!("C-{index:02}"));
            created.push(
                fixture
                    .destination(&format!("alerts-{index:02}"), channel)
                    .await,
            );
        }
        let last = created.last().expect("a destination").clone();
        for (uri, expected) in [
            (
                format!("{DESTINATIONS}?limit=50"),
                json!({ "destinations": created, "next": null }),
            ),
            (item(&last), last),
        ] {
            // The path is refused after authentication and before any read, so
            // this is what authenticating costs, once its caches are warm.
            let malformed = format!("{DESTINATIONS}/not-a-uuid");
            measure(&fixture.admin, &malformed).await;
            let ((status, _), authentication, _) = measure(&fixture.admin, &malformed).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);

            let ((status, body), statements, submitted) = measure(&fixture.admin, &uri).await;
            assert_eq!((status, &body), (StatusCode::OK, &expected), "{uri}");
            assert_eq!(submitted, 0, "{uri}");
            assert_eq!(
                statements[..authentication.len()],
                authentication,
                "{uri} authenticates as the refused path does"
            );
            let [read, commit] = &statements[authentication.len()..] else {
                panic!("{count} rows, {uri}: {statements:#?}");
            };
            assert!(read.contains("FROM wyrd.destinations"), "{uri}: {read}");
            assert_eq!(commit.trim_end_matches(';'), "COMMIT", "{uri}");

            let ((status, problem), statements, submitted) = measure(&denied, &uri).await;
            assert_eq!(
                (status, problem["code"].as_str()),
                (StatusCode::FORBIDDEN, Some(DENIED)),
                "{uri}"
            );
            assert!(
                !statements.iter().any(|sql| sql.contains("destinations")),
                "{uri}: {statements:#?}"
            );
            assert_eq!(submitted, 0, "{uri}");
        }
    }
}
