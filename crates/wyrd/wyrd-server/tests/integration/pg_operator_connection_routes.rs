//! Operator connection management through the authenticated HTTP surface.
//!
//! Drives `/v1/tenants/{tenantKey}/operator-connections` against the in-process server and the
//! repository-managed Postgres: create for every provider, redacted list and
//! read, PATCH preserve/replace semantics, disable and re-enable, conflicts,
//! `operators:read` versus `operators:write` separation with audited
//! decisions, tenant isolation, malformed typed IDs, and a missing or
//! unreachable `[kms]` refusing only credential writes. Row inspection proves
//! only the common envelope reaches Postgres.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_kms::{KmsBackendKind, KmsConfig, WyrdKms};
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

/// Split a response into its status and JSON body, asserting no plaintext
/// secret appears in it.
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
    (
        status,
        serde_json::from_slice(&bytes).expect("response body is JSON"),
    )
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
        "operators_reader",
        json!([{ "resource": "operators", "action": "read" }]),
    )
    .await;
    let (reader_id, reader) = user(&server, "oc-renew-reader", &["operators_reader"]).await;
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
        vec![("operators:write".to_owned(), "denied".to_owned())]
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

/// `operators:read` reads but cannot write, a role without either is denied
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
        "operators_reader",
        json!([{ "resource": "operators", "action": "read" }]),
    )
    .await;
    let (reader_id, reader) = user(&server, "oc-reader", &["operators_reader"]).await;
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
        vec![("operators:write".to_owned(), "denied".to_owned())]
    );
    assert_eq!(
        decisions(&server, reader_id, "operator_connection.read").await,
        vec![("operators:read".to_owned(), "allowed".to_owned())]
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

/// Register one Operator Card named `name` with `spec` as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn register_operator(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
    spec: Value,
) -> (StatusCode, Value) {
    let body = json!({ "submissions": [{
        "apiVersion": "wyrd/v1", "kind": "Operator",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": spec, "artifacts": []
    }] });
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

/// Registration binds an Operator to an active connection of its provider
/// whose HTTP origin and auth scheme match, and refuses a missing name, a
/// mismatched origin or scheme, and a disabled connection with one code.
///
/// # Panics
/// Panics when an accepted registration is refused or a mismatch is accepted.
#[tokio::test(flavor = "current_thread")]
async fn registration_binds_exact_connection_authority() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, jwt) = user(&server, "oc-registrar", &["admin"]).await;
    let mut slack_id = String::new();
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
        if view["provider"] == "slack" {
            slack_id = view["connection_id"].as_str().expect("id").to_owned();
        }
    }
    let slack = |connection: &str| {
        json!({ "kind": "notify", "channel": { "kind": "slack", "connection": connection,
                "channel_id": "C0123456789", "text": "verification failed" } })
    };
    let http = |url: &str, auth: Value| json!({ "kind": "http", "method": "post", "url": url, "auth": auth });
    let header_scheme =
        json!({ "scheme": "header", "name": "x-api-key", "connection": "ops-hooks" });
    let accepted = [
        ("oc-slack", slack("ops-slack")),
        (
            "oc-pager",
            json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                    "connection": "ops-pagerduty", "route": "retention",
                    "severity": "warning", "summary": "verification failed" } }),
        ),
        (
            "oc-http",
            http(
                "https://hooks.example.com/v1/{{subject_uid}}",
                header_scheme.clone(),
            ),
        ),
    ];
    for (name, spec) in accepted {
        let (status, body) = register_operator(&server, &jwt, name, spec).await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
    }
    let refused = [
        ("oc-missing", slack("no-such-connection")),
        ("oc-wrong-provider", slack("ops-pagerduty")),
        (
            "oc-wrong-origin",
            http("https://hooks.example.com:8443/v1", header_scheme),
        ),
        (
            "oc-wrong-scheme",
            http(
                "https://hooks.example.com/v1",
                json!({ "scheme": "bearer", "connection": "ops-hooks" }),
            ),
        ),
    ];
    for (name, spec) in refused {
        let (status, problem) = register_operator(&server, &jwt, name, spec).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (
                StatusCode::BAD_REQUEST,
                Some("WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE")
            ),
            "{name}: {problem}"
        );
    }
    let (status, _) = call(
        &server,
        &jwt,
        Method::DELETE,
        &format!("/v1/tenants/test-tenant-1/operator-connections/{slack_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, problem) =
        register_operator(&server, &jwt, "oc-disabled", slack("ops-slack")).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_SPEC_400_OPERATOR_CONNECTION_UNAVAILABLE")
        ),
        "{problem}"
    );
}
