//! Principal discovery and scoped access administration through the
//! authenticated HTTP surface.
//!
//! Drives `GET /v1/tenants/{tenantKey}/principals`, `GET /v1/tenants/{tenantKey}/principals/{id}/access`, and
//! `POST /v1/tenants/{tenantKey}/access/bindings` / `DELETE /v1/tenants/{tenantKey}/access/bindings/{id}` against the
//! in-process server and the repository-managed Postgres: keyset discovery,
//! idempotent direct bindings, provider/direct coexistence across a login,
//! administration gates and their audited decisions, and the one
//! non-enumerating refusal for every principal that is not assignable here.
//! Stable Service accounts are created and restricted explicitly, and keep
//! their identity, Roles, and credentials across releases.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use secrecy::SecretString;
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::CardUid;
use wyrd_sql::queries::auth::{
    delete_service_account, insert_service_account, refresh_display_name, replace_idp_user_bindings,
};
use wyrd_testing::server_journeys::{register, register_agent};
use wyrd_testing::{Bootstrap, WyrdTestServer};

/// Send one bodyless request as `jwt` and split the answer into status and
/// JSON body.
///
/// # Panics
/// Panics when the request cannot be built, the route fails to respond, or
/// the body is not JSON.
async fn call(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
) -> (StatusCode, Value) {
    send(server, jwt, method, uri, None).await
}

/// Send one request as `jwt`, with `body` as JSON when given, and split the
/// answer into status and JSON body.
///
/// # Panics
/// Panics when the request cannot be built, the route fails to respond, or
/// the body is not JSON.
async fn send(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    let response = server
        .oneshot_authenticated(
            jwt,
            request
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .expect("request builds"),
        )
        .await
        .expect("request responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    (
        status,
        serde_json::from_slice(&bytes).expect("response body is JSON"),
    )
}

/// Bootstrap a user holding `roles` from its identity provider and return
/// its id and access token.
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

/// Bootstrap a Service principal holding `roles` and return its id and an
/// access token exchanged from its key.
///
/// # Panics
/// Panics when bootstrapping or the key exchange fails.
async fn service(server: &WyrdTestServer, name: &str, roles: &[&str]) -> (Uuid, String) {
    let machine = server
        .bootstrap_service(name, roles)
        .await
        .expect("service bootstraps");
    let jwt = server
        .exchange_api_key(machine.api_key().expect("machine has an API key"))
        .await
        .expect("API key exchanges");
    (machine.id().as_uuid(), jwt)
}

/// The `(role, source)` pairs of an access summary's grants, sorted.
fn assignments(body: &Value) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = body["grants"]
        .as_array()
        .expect("grants is an array")
        .iter()
        .map(|grant| {
            (
                grant["role"].as_str().expect("role").to_owned(),
                grant["source"]["kind"].as_str().expect("source").to_owned(),
            )
        })
        .collect();
    pairs.sort();
    pairs
}

/// Owned `(role, source)` pairs for comparison.
fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(role, source)| ((*role).to_owned(), (*source).to_owned()))
        .collect()
}

/// `principal`'s current access summary as `jwt` reads it.
///
/// # Panics
/// Panics when the route does not answer `200`.
async fn access(server: &WyrdTestServer, jwt: &str, principal: Uuid) -> Value {
    let (status, body) = call(
        server,
        jwt,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/principals/{principal}/access"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A binding request granting `role` tenant-wide to account `id` of `kind`.
fn binding(id: Uuid, kind: &str, role: &str) -> Value {
    json!({
        "subject": { "principal": { "id": id, "kind": kind } },
        "role": role,
        "scope": "all",
    })
}

/// `principal`'s retained `operation` decisions as (permission, outcome),
/// sorted by outcome, once every decision staged so far is retained.
///
/// # Panics
/// Panics when audit retention does not settle or the audit rows cannot be read.
async fn decisions(
    server: &WyrdTestServer,
    operation: &str,
    principal: Uuid,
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

/// A Service's direct binding is idempotent: granting it twice answers the
/// same binding, and the account's access lists it beside its existing
/// grant. Removing it leaves the existing grant; removing it again is refused
/// as unknown. Every check is audited under tenant administration.
///
/// # Panics
/// Panics when the server fails to start, a route answers unexpectedly, or
/// the audit expectations fail.
#[tokio::test(flavor = "current_thread")]
async fn direct_service_bindings_are_idempotent() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (admin, admin_jwt) = user(&server, "pr-admin", &["admin"]).await;
    let (target, _) = service(&server, "pr-target", &["workload"]).await;
    let request = binding(target, "service", "editor");

    let (status, first) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["role"], json!("editor"));
    assert_eq!(first["scope"], json!("all"));
    assert_eq!(first["source"], json!("direct"));
    assert_eq!(
        first["subject"],
        json!({ "principal": { "id": target, "kind": "service" } })
    );
    let (status, repeat) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(request),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    assert_eq!(repeat, first, "a repeated grant answers the same binding");
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[("editor", "direct"), ("workload", "direct")])
    );

    let removal = format!(
        "/v1/tenants/test-tenant-1/access/bindings/{}",
        first["id"].as_str().expect("binding id")
    );
    let (status, removed) = call(&server, &admin_jwt, Method::DELETE, &removal).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(removed, first);
    let (status, again) = call(&server, &admin_jwt, Method::DELETE, &removal).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{again}");
    assert_eq!(again["code"], json!("WYRD_SPEC_400_VALIDATION"));
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[("workload", "direct")])
    );

    let allowed = |count| vec![("wildcard:wildcard".to_owned(), "allowed".to_owned()); count];
    assert_eq!(
        decisions(&server, "auth.binding.create", admin).await,
        allowed(2)
    );
    assert_eq!(
        decisions(&server, "auth.binding.delete", admin).await,
        allowed(2)
    );
    assert_eq!(
        decisions(&server, "auth.principal.access.read", admin).await,
        vec![("service_accounts:write".to_owned(), "allowed".to_owned()); 2]
    );
}

/// A user's direct and provider bindings of one role coexist: login replaces
/// only the provider set, and removing the direct binding leaves the rest.
///
/// # Panics
/// Panics when the server fails to start, a route answers unexpectedly, or a
/// fixture write fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_user_bindings_survive_login_and_removal_is_direct_only() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "pr-admin", &["admin"]).await;
    let (target, _) = user(&server, "pr-person", &[]).await;
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    assert!(
        replace_idp_user_bindings(&mut conn, target, &["viewer"])
            .await
            .expect("login projects the provider set")
    );
    conn.commit().await.expect("login commits");

    let mut granted = Vec::new();
    for role in ["viewer", "editor"] {
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/access/bindings",
            Some(binding(target, "user", role)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        granted.push(body);
    }
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[
            ("editor", "direct"),
            ("viewer", "direct"),
            ("viewer", "provider")
        ])
    );

    // The identity provider now asserts no role: the next login replaces only
    // the provider set.
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    assert!(
        replace_idp_user_bindings(&mut conn, target, &[])
            .await
            .expect("login replaces the provider set")
    );
    conn.commit().await.expect("login commits");
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[("editor", "direct"), ("viewer", "direct")])
    );

    let (status, removed) = call(
        &server,
        &admin_jwt,
        Method::DELETE,
        &format!(
            "/v1/tenants/test-tenant-1/access/bindings/{}",
            granted[0]["id"].as_str().expect("binding id")
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[("editor", "direct")])
    );
}

/// Binding writes need tenant administration and access reads need principal
/// administration; every refusal is audited and writes nothing.
///
/// # Panics
/// Panics when the server fails to start, a caller is not refused, or the
/// audit expectations fail.
#[tokio::test(flavor = "current_thread")]
async fn binding_writes_require_tenant_administration() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "pr-admin", &["admin"]).await;
    let (target, _) = service(&server, "pr-target", &["workload"]).await;
    let (editor, editor_jwt) = user(&server, "pr-editor", &["editor"]).await;
    server
        .seed_role(
            "credential_admin",
            &["service_accounts:write"
                .parse::<wyrd_runtime::Permission>()
                .expect("permission parses")],
        )
        .await
        .expect("role seeds");
    let (credential_admin, credential_jwt) =
        user(&server, "pr-credentials", &["credential_admin"]).await;
    let workload = access(&server, &admin_jwt, target).await["grants"][0]["binding_id"]
        .as_str()
        .expect("binding id")
        .to_owned();

    for jwt in [&editor_jwt, &credential_jwt] {
        let (status, body) = send(
            &server,
            jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/access/bindings",
            Some(binding(target, "service", "editor")),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
        let (status, body) = call(
            &server,
            jwt,
            Method::DELETE,
            &format!("/v1/tenants/test-tenant-1/access/bindings/{workload}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = call(
        &server,
        &editor_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        assignments(&access(&server, &credential_jwt, target).await),
        pairs(&[("workload", "direct")]),
        "the refused writes changed nothing"
    );

    let denied = vec![("wildcard:wildcard".to_owned(), "denied".to_owned())];
    for principal in [editor, credential_admin] {
        assert_eq!(
            decisions(&server, "auth.binding.create", principal).await,
            denied
        );
        assert_eq!(
            decisions(&server, "auth.binding.delete", principal).await,
            denied
        );
    }
    assert_eq!(
        decisions(&server, "auth.principal.list", editor).await,
        vec![("service_accounts:write".to_owned(), "denied".to_owned())]
    );
}

/// A credential administrator creates a Service with no assignments, but
/// cannot provision one holding any role: the refusal is audited as binding
/// administration and commits no account, binding or key. A tenant
/// administrator provisions the same request.
///
/// # Panics
/// Panics when the server fails to start, a stronger Service is provisioned
/// by the lesser caller, or the refusal leaves anything behind.
#[tokio::test(flavor = "current_thread")]
async fn provisioning_a_services_roles_requires_tenant_administration() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "prov-admin", &["admin"]).await;
    server
        .seed_role(
            "prov_credential_admin",
            &["service_accounts:write"
                .parse::<wyrd_runtime::Permission>()
                .expect("permission parses")],
        )
        .await
        .expect("role seeds");
    let (lesser, lesser_jwt) = user(&server, "prov-credentials", &["prov_credential_admin"]).await;
    let request = |role: &str| json!({ "name": "prov-escalation", "assignments": [{ "role": role, "scope": "all" }] });

    for role in ["admin", "prov_credential_admin"] {
        let (status, problem) = send(
            &server,
            &lesser_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals",
            Some(request(role)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {problem}");
        assert_eq!(problem["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
        assert!(problem.get("credential").is_none(), "no key is issued");
    }
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=prov-escalation",
    )
    .await;
    assert_eq!(page["principals"], json!([]), "no account was created");
    assert_eq!(
        decisions(&server, "auth.binding.create", lesser).await,
        vec![
            ("wildcard:wildcard".to_owned(), "denied".to_owned()),
            ("wildcard:wildcard".to_owned(), "denied".to_owned()),
        ]
    );

    let (status, bare) = send(
        &server,
        &lesser_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(json!({ "name": "prov-bare" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bare}");
    let bare = bare["principal_id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("uuid");
    assert_eq!(
        assignments(&access(&server, &admin_jwt, bare).await),
        pairs(&[]),
        "the credential administrator's Service holds no role"
    );

    let (status, created) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(request("admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let created = created["principal_id"]
        .as_str()
        .expect("id")
        .parse()
        .expect("uuid");
    assert_eq!(
        assignments(&access(&server, &admin_jwt, created).await),
        pairs(&[("admin", "direct")]),
        "a tenant administrator provisions it"
    );
}

/// An exact Card grant must name a registered version of the family it
/// claims in this tenant: an unknown UID, another tenant's Card, and a UID
/// of another family are refused for a binding and for account creation,
/// writing nothing. An exact grant of a live or deleted version and a family
/// grant with no registered version yet are accepted.
///
/// # Panics
/// Panics when the server fails to start, an invalid target is bound or
/// creates an account, or a valid one is refused.
#[tokio::test(flavor = "current_thread")]
async fn exact_card_grants_must_name_a_registered_version_of_their_family() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "ex-admin", &["admin"]).await;
    let (target, _) = service(&server, "ex-target", &[]).await;
    let live = register_service(&server, &admin_jwt, "ex-checkout", "1.0.0").await;
    let deleted = register_service(&server, &admin_jwt, "ex-checkout", "2.0.0").await;
    let other_family = register_service(&server, &admin_jwt, "ex-ledger", "1.0.0").await;
    let (status, body) = call(
        &server,
        &admin_jwt,
        Method::DELETE,
        &format!("/v1/tenants/test-tenant-1/cards/by-uid/Service/{deleted}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let other = server.seed_tenant("ex-other").await.expect("tenant seeds");
    let foreign = CardUid::new(Uuid::now_v7().to_string()).expect("uid");
    server
        .seed_card_principal_in_tenant(
            other,
            &serde_json::from_value(json!({
                "kind": "Service", "name": "ex-checkout", "version": "1.0.0", "uid": foreign
            }))
            .expect("reference parses"),
            &[],
        )
        .await
        .expect("foreign Card seeds");

    let exact = |uid: &CardUid| json!({ "card": { "version": { "kind": "Service", "name": "ex-checkout", "uid": uid } } });
    let grant = |scope: Value| {
        json!({
            "subject": { "principal": { "id": target, "kind": "service" } },
            "role": "viewer",
            "scope": scope,
        })
    };
    let unknown = CardUid::new(Uuid::now_v7().to_string()).expect("uid");
    for (case, scope) in [
        ("unknown", exact(&unknown)),
        ("foreign", exact(&foreign)),
        ("other family", exact(&other_family)),
    ] {
        let (status, problem) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/access/bindings",
            Some(grant(scope.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {problem}");
        assert_eq!(problem["code"], json!("WYRD_SPEC_400_VALIDATION"), "{case}");

        let name = format!("ex-{}", case.replace(' ', "-"));
        let (status, problem) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals",
            Some(json!({ "name": name, "assignments": [{ "role": "viewer", "scope": scope }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {problem}");
        let (_, page) = call(
            &server,
            &admin_jwt,
            Method::GET,
            &format!("/v1/tenants/test-tenant-1/principals?name={name}"),
        )
        .await;
        assert_eq!(page["principals"], json!([]), "{case}: no account");
    }
    assert_eq!(
        assignments(&access(&server, &admin_jwt, target).await),
        pairs(&[]),
        "the refused bindings wrote nothing"
    );

    for (case, scope) in [
        ("live", exact(&live)),
        ("deleted", exact(&deleted)),
        (
            "future family",
            json!({ "card": { "family": { "kind": "Service", "name": "ex-unreleased" } } }),
        ),
    ] {
        let name = format!("provision-{}", case.replace(' ', "-"));
        let (status, created) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals",
            Some(json!({"name": name, "assignments":[{"role":"viewer","scope":scope}]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{case}");
        let id = created["principal_id"]
            .as_str()
            .expect("created principal")
            .parse()
            .expect("uuid");
        let effective = access(&server, &admin_jwt, id).await;
        assert_eq!(assignments(&effective), pairs(&[("viewer", "direct")]));
        assert_eq!(effective["grants"][0]["scope"], scope, "{case}");
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/access/bindings",
            Some(grant(scope)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
    }
}

/// Creating a Service account with one scoped role grants exactly the role's
/// operations that apply at that scope: a destination or connection scope
/// takes its own operation and leaves the other out. A role with nothing to
/// contribute, or a target that does not exist, is refused with no account and
/// no key. A family restriction alone grants nothing.
///
/// # Panics
/// Panics when the server fails to start, an account holds more or less than
/// its assignment contributes, or a refusal leaves an account or key behind.
#[tokio::test(flavor = "current_thread")]
async fn account_creation_grants_only_what_its_scope_takes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "cr-admin", &["admin"]).await;
    let (status, connection) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/operator-connections",
        Some(
            json!({ "provider": "slack", "name": "cr-slack", "workspace_id": "T0001",
                     "bot_token": "xoxb-account-creation" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let connection = connection["connection_id"].clone();
    let destination = server
        .seed_destination(
            "cr-alerts",
            &json!({ "kind": "slack", "connection": "cr-slack",
                     "channel_id": "C0123456789", "text": "verification failed" }),
        )
        .await
        .expect("destination stores");
    let (status, role) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        "/v1/tenants/test-tenant-1/access/roles/cr_notifier",
        Some(json!({ "operations": [
            { "resource": "destinations", "action": "invoke" },
            { "resource": "connections", "action": "use" },
        ] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{role}");
    let keys = async || {
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wyrd.auth_api_keys")
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("keys count")
    };

    let held = keys().await;
    let family = json!({ "card": { "family": { "kind": "Service", "name": "cr-checkout" } } });
    for (case, role, scope) in [
        ("notifier-card", "cr_notifier", family),
        (
            "admin-connection",
            "admin",
            json!({ "connection": connection }),
        ),
        (
            "no-destination",
            "cr_notifier",
            json!({ "destination": Uuid::now_v7() }),
        ),
        (
            "no-connection",
            "cr_notifier",
            json!({ "connection": Uuid::now_v7() }),
        ),
    ] {
        let (status, problem) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals",
            Some(json!({ "name": case, "assignments": [{ "role": role, "scope": scope }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {problem}");
        let (_, page) = call(
            &server,
            &admin_jwt,
            Method::GET,
            &format!("/v1/tenants/test-tenant-1/principals?name={case}"),
        )
        .await;
        assert_eq!(page["principals"], json!([]), "{case}: no account");
        assert_eq!(keys().await, held, "{case}: no key");
    }

    let restriction = json!({ "mode": "family", "kind": "Service", "name": "cr-checkout" });
    let destination = json!({ "destination": destination });
    let connection = json!({ "connection": connection });
    for (body, permissions) in [
        (
            json!({ "name": "cr-sender", "assignments": [{ "role": "cr_notifier", "scope": destination }] }),
            json!([{ "resource": "destinations", "action": "invoke", "scope": destination }]),
        ),
        (
            json!({ "name": "cr-attacher", "assignments": [{ "role": "cr_notifier", "scope": connection }] }),
            json!([{ "resource": "connections", "action": "use", "scope": connection }]),
        ),
        (
            json!({ "name": "cr-restricted", "workload_restriction": restriction }),
            json!([]),
        ),
    ] {
        let (status, created) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals",
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = created["principal_id"]
            .as_str()
            .expect("created principal")
            .parse()
            .expect("uuid");
        let effective = access(&server, &admin_jwt, id).await;
        assert_eq!(effective["permissions"], permissions, "{effective}");
    }
}

/// Unknown, deleted, foreign-tenant, and tenant-administrator principals all
/// answer with one non-enumerating not-found error; malformed ids, unknown
/// Roles, and out-of-range pages are validation errors.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, or a refusal
/// differs.
#[tokio::test(flavor = "current_thread")]
async fn unassignable_principals_are_not_enumerable() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (admin, admin_jwt) = user(&server, "pr-admin", &["admin"]).await;
    let (deleted, _) = service(&server, "pr-deleted", &[]).await;
    let tenant_admin = Uuid::now_v7();
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    assert!(
        delete_service_account(&mut conn, deleted)
            .await
            .expect("principal deletes")
    );
    insert_service_account(
        &mut conn,
        tenant_admin,
        "tenant_admin",
        None,
        "pr-tenant-admin",
        None,
        Attribution::direct(PrincipalId::new(admin)),
    )
    .await
    .expect("tenant administrator inserts");
    conn.commit().await.expect("fixture commits");
    let other = server.seed_tenant("pr-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "pr-foreign", &["workload"])
        .await
        .expect("foreign service bootstraps")
        .id()
        .as_uuid();

    for id in [Uuid::now_v7(), deleted, tenant_admin, foreign] {
        let uri = format!("/v1/tenants/test-tenant-1/principals/{id}/access");
        let (status, body) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_AUTH_404_PRINCIPAL_NOT_FOUND"));
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/access/bindings",
            Some(binding(id, "service", "viewer")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(body["code"], json!("WYRD_AUTH_404_PRINCIPAL_NOT_FOUND"));
    }

    let (status, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?limit=200",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let listed = page["principals"]
        .as_array()
        .expect("principals is an array")
        .iter()
        .map(|principal| principal["principal_id"].as_str().expect("id").to_owned())
        .collect::<Vec<_>>();
    for hidden in [deleted, tenant_admin, foreign] {
        assert!(!listed.contains(&hidden.to_string()), "{hidden} is listed");
    }

    for uri in [
        "/v1/tenants/test-tenant-1/principals/not-a-uuid/access",
        "/v1/tenants/test-tenant-1/principals?limit=0",
        "/v1/tenants/test-tenant-1/principals?limit=201",
        "/v1/tenants/test-tenant-1/principals?kind=tenant_admin",
        "/v1/tenants/test-tenant-1/principals?colour=blue",
    ] {
        let (status, body) = call(&server, &admin_jwt, Method::GET, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"), "{uri}");
    }
    let (status, body) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(binding(admin, "user", "no_such_role")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"));
}

/// Discovery filters by exact kind, email, and name and pages by id without
/// gaps or repeats.
///
/// # Panics
/// Panics when the server fails to start or a page differs.
#[tokio::test(flavor = "current_thread")]
async fn discovery_filters_and_pages_by_id() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (admin, admin_jwt) = user(&server, "pr-admin", &["admin"]).await;
    let (person, _) = user(&server, "pr-person", &[]).await;
    let (first, _) = service(&server, "pr-first", &[]).await;
    let (second, _) = service(&server, "pr-second", &[]).await;

    let (status, by_email) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?email=pr-person@test.wyrd",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_email}");
    assert_eq!(
        by_email,
        json!({
            "principals": [{
                "principal_id": person.to_string(),
                "kind": "user",
                "status": "active",
                "email": "pr-person@test.wyrd",
                "name": null,
                "display_name": null,
                "authentication": "sso",
                "roles": [],
                "workload_restriction": null,
            }],
            "next": null,
            "counts": { "active": 1, "suspended": 0 },
        })
    );
    let (_, by_name) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=pr-second",
    )
    .await;
    assert_eq!(
        by_name["principals"][0]["principal_id"],
        json!(second.to_string())
    );
    assert_eq!(by_name["principals"][0]["kind"], json!("service"));

    let mut seen = Vec::new();
    let mut uri = "/v1/tenants/test-tenant-1/principals?kind=service&limit=1".to_owned();
    loop {
        let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let principals = page["principals"]
            .as_array()
            .expect("principals is an array");
        assert!(principals.len() <= 1);
        seen.extend(
            principals
                .iter()
                .map(|principal| principal["principal_id"].as_str().expect("id").to_owned()),
        );
        match page["next"].as_str() {
            Some(next) => {
                uri = format!(
                    "/v1/tenants/test-tenant-1/principals?kind=service&limit=1&after={next}"
                );
            }
            None => break,
        }
    }
    let mut expected = vec![first.to_string(), second.to_string()];
    expected.sort();
    assert!(
        seen.windows(2).all(|pair| pair[0] < pair[1]),
        "pages are ordered by id without repeats: {seen:?}"
    );
    for id in &expected {
        assert!(seen.contains(id), "{id} is reached by paging");
    }
    assert!(!seen.contains(&admin.to_string()), "kind filters users out");
}

/// Give User `id` of `tenant` the provider display name `name`, as a
/// successful provider sign-in stores it.
///
/// # Panics
/// Panics when the write fails.
async fn sign_in_name(
    server: &WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    id: Uuid,
    name: &str,
) {
    let mut conn = server.tenant_conn_for(tenant).await.expect("tenant opens");
    refresh_display_name(&mut conn, id, Some(name))
        .await
        .expect("name stores");
    conn.commit().await.expect("name commits");
}

/// The directory projects people and Role holders the same way:
///   1. each item carries its display name, sign-in method and scoped Roles;
///      a Service carries no human sign-in method;
///   2. the `role` filter pages every holder at any scope, and the status
///      counts describe the whole filter set on every page, including zero
///      matches;
///   3. a Role lists its description and member count, which equals the
///      filter's total; a custom Role's description is set and cleared by
///      its PUT, an over-long one is refused, and a built-in's is read-only;
///   4. another tenant's holders, names and counts never appear;
///   5. a non-administrator's directory read is refused.
///
/// # Panics
/// Panics when the server fails to start or a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn directory_projects_names_methods_roles_and_counts() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    let (_, admin_jwt) = user(&server, "rd-admin", &["admin"]).await;
    let operations = json!([{ "resource": "cards", "action": "read" }]);
    let (status, role) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        "/v1/tenants/test-tenant-1/access/roles/rd_reader",
        Some(json!({ "operations": operations, "description": "  Reads payment Cards  " })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{role}");
    assert_eq!(role["description"], json!("Reads payment Cards"));
    assert_eq!(role["member_count"], json!(0));

    let (named, viewer_jwt) = user(&server, "rd-named", &["rd_reader"]).await;
    sign_in_name(&server, tenant, named, "Rhea Named").await;
    let (quiet, _) = user(&server, "rd-quiet", &["rd_reader"]).await;
    let mut conn = server.tenant_conn_for(tenant).await.expect("tenant opens");
    sqlx::query("UPDATE wyrd.auth_users SET status = 'suspended' WHERE id = $1")
        .bind(quiet)
        .execute(&mut **conn.transaction())
        .await
        .expect("User suspends");
    conn.commit().await.expect("suspension commits");
    let (status, created) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals/users",
        Some(json!({
            "username": "rd-local",
            "password": "Quiet harbor lantern for rd-local",
            "assignments": [{ "role": "viewer", "scope": "all" }],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (service_id, _) = service(&server, "rd-service", &[]).await;
    let payments = json!({ "card": { "family": { "kind": "Prompt", "name": "payments" } } });
    let (status, bound) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(json!({
            "subject": { "principal": { "id": service_id, "kind": "service" } },
            "role": "rd_reader",
            "scope": payments,
        })),
    )
    .await;
    assert!(status.is_success(), "{bound}");

    let other = server.seed_tenant("rd-other").await.expect("tenant seeds");
    let Bootstrap::User { id: stranger, .. } = server
        .bootstrap_user_in_tenant(other, "rd-stranger", &["viewer"])
        .await
        .expect("stranger bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    sign_in_name(&server, other, stranger.as_uuid(), "Stranger Name").await;

    // 1. Items carry display name, sign-in method and scoped Roles.
    let (status, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?email=rd-named@test.wyrd",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let item = &page["principals"][0];
    assert_eq!(item["display_name"], json!("Rhea Named"));
    assert_eq!(item["authentication"], json!("sso"));
    assert_eq!(
        item["roles"],
        json!([{ "role": "rd_reader", "scope": "all" }])
    );
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=rd-local",
    )
    .await;
    let item = &page["principals"][0];
    assert_eq!(
        (&item["authentication"], &item["display_name"]),
        (&json!("password"), &Value::Null)
    );
    assert_eq!(item["roles"], json!([{ "role": "viewer", "scope": "all" }]));
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=rd-service",
    )
    .await;
    let item = &page["principals"][0];
    assert_eq!(
        item["authentication"],
        Value::Null,
        "a Service has no human method"
    );
    assert_eq!(
        item["roles"],
        json!([{ "role": "rd_reader", "scope": payments }])
    );

    // 2. The role filter pages every holder; counts cover the filter set.
    let mut seen = Vec::new();
    let mut uri = "/v1/tenants/test-tenant-1/principals?role=rd_reader&limit=1".to_owned();
    loop {
        let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["counts"], json!({ "active": 2, "suspended": 1 }));
        seen.extend(
            page["principals"]
                .as_array()
                .expect("principals")
                .iter()
                .map(|item| item["principal_id"].as_str().expect("id").to_owned()),
        );
        match page["next"].as_str() {
            Some(next) => {
                uri = format!(
                    "/v1/tenants/test-tenant-1/principals?role=rd_reader&limit=1&after={next}"
                );
            }
            None => break,
        }
    }
    seen.sort();
    let mut expected = vec![named.to_string(), quiet.to_string(), service_id.to_string()];
    expected.sort();
    assert_eq!(seen, expected);
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?role=rd_reader&kind=service",
    )
    .await;
    assert_eq!(page["counts"], json!({ "active": 1, "suspended": 0 }));
    let (status, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?role=rd-none",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        (&page["principals"], &page["counts"]),
        (&json!([]), &json!({ "active": 0, "suspended": 0 }))
    );

    // 3. Role descriptions and member counts.
    let listed = |roles: &Value, name: &str| -> Value {
        roles["roles"]
            .as_array()
            .expect("roles")
            .iter()
            .find(|role| role["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} listed"))
    };
    let (status, roles) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/access/roles",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{roles}");
    let reader = listed(&roles, "rd_reader");
    assert_eq!(
        reader["member_count"],
        json!(3),
        "equals the filter's total"
    );
    assert_eq!(reader["description"], json!("Reads payment Cards"));
    let admin_role = listed(&roles, "admin");
    assert_eq!(
        admin_role["description"],
        json!("Everything, including people, sign-in and secrets")
    );
    assert_eq!(admin_role["builtin"], json!(true));
    let (_, cleared) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        "/v1/tenants/test-tenant-1/access/roles/rd_reader",
        Some(json!({ "operations": operations })),
    )
    .await;
    assert_eq!(
        cleared["description"],
        Value::Null,
        "an omitted description clears"
    );
    assert_eq!(cleared["member_count"], json!(3));
    for (role, body) in [
        (
            "rd_reader",
            json!({ "operations": operations, "description": "x".repeat(201) }),
        ),
        (
            "viewer",
            json!({ "operations": operations, "description": "Mine now" }),
        ),
    ] {
        let (status, refused) = send(
            &server,
            &admin_jwt,
            Method::PUT,
            &format!("/v1/tenants/test-tenant-1/access/roles/{role}"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{role}: {refused}");
        assert_eq!(refused["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }
    let (_, roles) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/access/roles",
    )
    .await;
    assert_eq!(
        listed(&roles, "viewer")["description"],
        json!("Read Cards, executions, artifacts and tables"),
        "a built-in description is unchanged"
    );
    assert_eq!(listed(&roles, "rd_reader")["description"], Value::Null);

    // 4. Another tenant contributes no rows, names or counts.
    let (_, everyone) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?limit=200",
    )
    .await;
    let text = everyone.to_string();
    assert!(!text.contains(&stranger.to_string()) && !text.contains("Stranger Name"));
    let viewers = listed(&roles, "viewer")["member_count"]
        .as_u64()
        .expect("count");
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?role=viewer",
    )
    .await;
    let counts = &page["counts"];
    assert_eq!(
        counts["active"].as_u64().expect("active")
            + counts["suspended"].as_u64().expect("suspended"),
        viewers,
        "the other tenant's viewer counts in neither"
    );

    // 5. A non-administrator cannot read the directory.
    let (status, refused) = call(
        &server,
        &viewer_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
}

/// Register an empty Service `name` at `version` as `jwt` and return its UID.
///
/// # Panics
/// Panics when the registration is refused or returns no UID.
async fn register_service(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
    version: &str,
) -> CardUid {
    register(
        server,
        jwt,
        &format!("register-{name}-{version}"),
        json!([{
            "apiVersion": "wyrd/v1", "kind": "Service",
            "metadata": { "name": name, "version": version },
            "spec": {},
            "artifacts": []
        }]),
    )
    .await
    .remove(0)
}

/// Every assignable principal id the tenant lists.
///
/// # Panics
/// Panics when the listing fails.
async fn listed_ids(server: &WyrdTestServer, jwt: &str) -> Vec<String> {
    let (status, page) = call(
        server,
        jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?limit=200",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page["principals"]
        .as_array()
        .expect("principals is an array")
        .iter()
        .map(|principal| principal["principal_id"].as_str().expect("id").to_owned())
        .collect()
}

/// Explicit stable Service accounts outlive releases.
///
/// Registering two releases of one Service creates no principal. A principal
/// administrator creates an unrestricted account; a family restriction needs
/// tenant administration, makes the account its family's unique runtime
/// account, and refuses a second claimant with a conflict on create and on
/// replacement. Replacing a restriction with its current value is
/// idempotent, and no replacement changes the account id, its Roles, or its
/// credentials: the one key selects either release, and still authenticates
/// rootless once the restriction is lifted. A User carries no restriction.
///
/// # Panics
/// Panics when the server fails to start, a route answers unexpectedly, or a
/// key stops exchanging.
#[tokio::test(flavor = "current_thread")]
async fn stable_account_restrictions_and_credentials() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (user_id, admin_jwt) = user(&server, "sa-admin", &["admin"]).await;
    server
        .seed_role(
            "sa_principal_admin",
            &["service_accounts:write"
                .parse::<wyrd_runtime::Permission>()
                .expect("permission parses")],
        )
        .await
        .expect("role seeds");
    let (_, principal_admin_jwt) =
        user(&server, "sa-principal-admin", &["sa_principal_admin"]).await;

    let before = listed_ids(&server, &admin_jwt).await;
    let v1 = register_service(&server, &admin_jwt, "sa-checkout", "1.0.0").await;
    let v2 = register_service(&server, &admin_jwt, "sa-checkout", "2.0.0").await;
    assert_eq!(
        listed_ids(&server, &admin_jwt).await,
        before,
        "registering releases creates no principal"
    );

    let family = json!({ "mode": "family", "kind": "Service", "name": "sa-checkout" });
    let create = |name: &str, restriction: Option<Value>| {
        let mut body = json!({
            "name": name,
            "assignments": [{ "role": "workload", "scope": "all" }],
        });
        if let Some(restriction) = restriction {
            body["workload_restriction"] = restriction;
        }
        body
    };

    let (status, unrestricted) = send(
        &server,
        &principal_admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(json!({ "name": "sa-automation" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{unrestricted}");
    let automation = unrestricted["principal_id"]
        .as_str()
        .expect("id")
        .to_owned();
    let (status, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=sa-automation",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["principals"][0]["workload_restriction"],
        json!({ "mode": "unrestricted" }),
        "an account is unrestricted by default"
    );

    let (status, problem) = send(
        &server,
        &principal_admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(create("sa-runtime-denied", Some(family.clone()))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));

    let (status, created) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(create("checkout-runtime", Some(family.clone()))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let runtime = created["principal_id"].as_str().expect("id").to_owned();
    let key = SecretString::from(
        created["credential"]
            .as_str()
            .expect("first credential is returned once")
            .to_owned(),
    );

    let (status, problem) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(create("checkout-runtime-2", Some(family.clone()))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(
        problem["code"],
        json!("WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT")
    );
    let restriction_uri =
        |id: &str| format!("/v1/tenants/test-tenant-1/principals/{id}/workload-restriction");
    let (status, problem) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        &restriction_uri(&automation),
        Some(family.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(
        problem["code"],
        json!("WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT")
    );

    let (status, problem) = send(
        &server,
        &principal_admin_jwt,
        Method::PUT,
        &restriction_uri(&runtime),
        Some(family.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    let (status, replayed) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        &restriction_uri(&runtime),
        Some(family.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["principal_id"], json!(runtime));
    assert_eq!(
        replayed["workload_restriction"], family,
        "replay is idempotent"
    );

    for root in [&v1, &v2] {
        server
            .exchange_api_key_for_workload(&key, root)
            .await
            .expect("rooted exchange succeeds");
    }
    let runtime_id: Uuid = runtime.parse().expect("runtime id");
    let roles = access(&server, &admin_jwt, runtime_id).await;
    assert_eq!(assignments(&roles), pairs(&[("workload", "direct")]));

    let (status, lifted) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        &restriction_uri(&runtime),
        Some(json!({ "mode": "unrestricted" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{lifted}");
    assert_eq!(
        lifted["principal_id"],
        json!(runtime),
        "the id never changes"
    );
    assert_eq!(
        lifted["workload_restriction"],
        json!({ "mode": "unrestricted" })
    );
    let roles_after = access(&server, &admin_jwt, runtime_id).await;
    assert_eq!(assignments(&roles_after), assignments(&roles));
    let (status, credentials) = call(
        &server,
        &admin_jwt,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/principals/{runtime}/credentials"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{credentials}");
    assert_eq!(
        credentials["credentials"].as_array().map(Vec::len),
        Some(1),
        "replacement neither issues nor retires credentials: {credentials}"
    );
    server
        .exchange_api_key(&key)
        .await
        .expect("the same key authenticates rootless once unrestricted");

    let (status, problem) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        &restriction_uri(&user_id.to_string()),
        Some(family),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], json!("WYRD_SPEC_400_VALIDATION"));
}

/// Workloads are Services only.
///
/// One family account selects both releases of its Service, but no other
/// Service, no Agent, and no unknown UID, each refused identically at the
/// token endpoint. A rootless bearer cannot select an Agent through the
/// request header, while its rootless and Service-rooted calls still work.
/// Neither account creation nor restriction replacement accepts an Agent
/// family, and the refusal changes nothing.
///
/// # Panics
/// Panics when the server fails to start or a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn workload_roots_and_families_are_services_only() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "so-admin", &["admin"]).await;
    let v1 = register_service(&server, &admin_jwt, "so-checkout", "1.0.0").await;
    let v2 = register_service(&server, &admin_jwt, "so-checkout", "2.0.0").await;
    let other = register_service(&server, &admin_jwt, "so-other", "1.0.0").await;
    let agent = register_agent(&server, &admin_jwt, "so-agent").await;
    let unknown = CardUid::new(Uuid::now_v7().to_string()).expect("v7 is a Card UID");

    let (status, created) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(json!({
            "name": "so-checkout-runtime",
            "assignments": [{ "role": "workload", "scope": "all" }],
            "workload_restriction": { "mode": "family", "kind": "Service", "name": "so-checkout" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let runtime = created["principal_id"].as_str().expect("id").to_owned();
    let key = SecretString::from(
        created["credential"]
            .as_str()
            .expect("first credential is returned once")
            .to_owned(),
    );
    for root in [&v1, &v2] {
        server
            .exchange_api_key_for_workload(&key, root)
            .await
            .expect("the family account selects either release");
    }
    // A token signed for one release cannot present the other as its root.
    let v1_token = server
        .exchange_api_key_for_workload(&key, &v1)
        .await
        .expect("the family account selects v1");
    for (presented, mismatch) in [(&v1, false), (&v2, true)] {
        let response = server
            .oneshot_authenticated(
                &v1_token,
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/tenants/test-tenant-1/cards")
                    .header("x-wyrd-workload-uid", presented.as_str())
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("request responds");
        if !mismatch {
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "the signed root is idempotent"
            );
            continue;
        }
        let problem: Value = serde_json::from_slice(
            &to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("body reads"),
        )
        .expect("body is JSON");
        assert_eq!(
            problem["details"]["reason"],
            json!("signed_workload_mismatch"),
            "{problem}"
        );
    }
    let mut refusals = Vec::new();
    for root in [&other, &agent, &unknown] {
        match server.exchange_api_key_for_workload(&key, root).await {
            Err(wyrd_testing::WyrdTestServerError::Http { status, code, .. }) => {
                refusals.push((status, code));
            }
            outcome => panic!("{root} must be refused, got {outcome:?}"),
        }
    }
    assert!(
        refusals
            .iter()
            .all(|refusal| refusal.1 == "WYRD_AUTH_401_WORKLOAD_UID_REFUSED"),
        "another Service, an Agent, and an unknown UID refuse identically: {refusals:?}"
    );
    assert!(refusals.windows(2).all(|pair| pair[0] == pair[1]));

    let (status, rootless) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "rootless Card operations still work: {rootless}"
    );
    let selected = |root: &CardUid| {
        Request::builder()
            .method(Method::GET)
            .uri("/v1/tenants/test-tenant-1/principals")
            .header("x-wyrd-workload-uid", root.as_str())
            .body(Body::empty())
            .expect("request builds")
    };
    let service_rooted = server
        .oneshot_authenticated(&admin_jwt, selected(&v1))
        .await
        .expect("request responds");
    assert_eq!(service_rooted.status(), StatusCode::OK);
    let agent_rooted = server
        .oneshot_authenticated(&admin_jwt, selected(&agent))
        .await
        .expect("request responds");
    assert_eq!(agent_rooted.status(), StatusCode::UNAUTHORIZED);
    let problem: Value = serde_json::from_slice(
        &to_bytes(agent_rooted.into_body(), 1 << 20)
            .await
            .expect("body reads"),
    )
    .expect("body is JSON");
    assert_eq!(problem["code"], json!("WYRD_AUTH_401_WORKLOAD_UID_REFUSED"));

    let agent_family = json!({ "mode": "family", "kind": "Agent", "name": "so-agent" });
    let (create_status, create_problem) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals",
        Some(json!({
            "name": "so-agent-runtime",
            "assignments": [{ "role": "workload", "scope": "all" }],
            "workload_restriction": agent_family
        })),
    )
    .await;
    let (replace_status, replace_problem) = send(
        &server,
        &admin_jwt,
        Method::PUT,
        &format!("/v1/tenants/test-tenant-1/principals/{runtime}/workload-restriction"),
        Some(agent_family),
    )
    .await;
    for (status, problem) in [
        (create_status, &create_problem),
        (replace_status, &replace_problem),
    ] {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
        assert_eq!(problem["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=so-agent-runtime",
    )
    .await;
    assert_eq!(
        page["principals"],
        json!([]),
        "no Agent account was created"
    );
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals?name=so-checkout-runtime",
    )
    .await;
    assert_eq!(
        page["principals"][0]["workload_restriction"],
        json!({ "mode": "family", "kind": "Service", "name": "so-checkout" }),
        "a refused replacement changes nothing"
    );
}

/// A grant committed through one replica reaches an existing bearer on
/// another replica over the shared database within the propagation bound,
/// and its removal does the same; once warm, the replica serves requests from
/// memory without compiling authority again.
///
/// # Panics
/// Panics when a replica fails to start, a change does not reach the other
/// replica within the bound, or a warm request recompiles authority.
#[tokio::test(flavor = "multi_thread")]
async fn access_changes_reach_another_replica_within_the_bound() {
    use wyrd_testing::principal::within_propagation;

    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let replica = server
        .start_replica(WyrdTestServer::builder())
        .await
        .expect("replica starts");
    let (_, admin_jwt) = user(&server, "replica-admin", &["admin"]).await;
    let (target, target_jwt) = service(&server, "replica-target", &["workload"]).await;
    let administers = || async {
        call(
            &replica,
            &target_jwt,
            Method::GET,
            "/v1/tenants/test-tenant-1/access/bindings",
        )
        .await
        .0
    };
    assert_eq!(administers().await, StatusCode::FORBIDDEN);

    let (status, granted) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(binding(target, "service", "admin")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert_eq!(
        within_propagation(&StatusCode::OK, administers).await,
        StatusCode::OK,
        "the other replica's existing bearer gains the grant"
    );

    let authority = &replica.state().auth.authority;
    let compiled = authority.compiles();
    for _ in 0..20 {
        assert_eq!(administers().await, StatusCode::OK);
    }
    assert_eq!(
        authority.compiles(),
        compiled,
        "warm requests resolve authority from memory"
    );

    let removal = format!(
        "/v1/tenants/test-tenant-1/access/bindings/{}",
        granted["id"].as_str().expect("binding id")
    );
    let (status, removed) = call(&server, &admin_jwt, Method::DELETE, &removal).await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert_eq!(
        within_propagation(&StatusCode::FORBIDDEN, administers).await,
        StatusCode::FORBIDDEN,
        "the other replica's existing bearer loses the grant"
    );
    replica.shutdown().await.expect("replica shuts down");
}

/// The choice list a subject picker reads pages every assignable principal
/// by id with only an id, a kind and a label, resolves already-referenced ids beyond
/// the first page in one batch, and never names a deleted, tenant
/// administrator, or foreign principal. A page of one, a page of 50 and a
/// batch of 200 ids each cost one account statement.
///
/// # Panics
/// Panics when the server fails to start, a fixture fails, a page differs,
/// or a read issues another statement.
#[tokio::test(flavor = "current_thread")]
async fn principal_choices_page_and_resolve_referenced_ids() {
    let capture = wyrd_testing::StatementCapture::installed(&["list_principal_choices_route"]);
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (admin, admin_jwt) = user(&server, "pc-admin", &["admin"]).await;
    let (deleted, _) = service(&server, "pc-deleted", &[]).await;
    let tenant_admin = Uuid::now_v7();
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    assert!(
        delete_service_account(&mut conn, deleted)
            .await
            .expect("principal deletes")
    );
    insert_service_account(
        &mut conn,
        tenant_admin,
        "tenant_admin",
        None,
        "pc-tenant-admin",
        None,
        Attribution::direct(PrincipalId::new(admin)),
    )
    .await
    .expect("tenant administrator inserts");
    let mut services = Vec::new();
    for index in 0..205 {
        let id = Uuid::now_v7();
        insert_service_account(
            &mut conn,
            id,
            "service",
            None,
            &format!("pc-service-{index:03}"),
            None,
            Attribution::direct(PrincipalId::new(admin)),
        )
        .await
        .expect("service inserts");
        services.push(id);
    }
    conn.commit().await.expect("fixture commits");
    let other = server.seed_tenant("pc-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "pc-foreign", &["workload"])
        .await
        .expect("foreign service bootstraps")
        .id()
        .as_uuid();

    let mut listed = Vec::new();
    let mut uri = "/v1/tenants/test-tenant-1/principals/choices?limit=200".to_owned();
    let mut pages = 0;
    loop {
        let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages += 1;
        for choice in page["choices"].as_array().expect("choices") {
            let mut fields: Vec<&str> = choice
                .as_object()
                .expect("choice object")
                .keys()
                .map(String::as_str)
                .collect();
            fields.sort_unstable();
            assert_eq!(fields, ["kind", "label", "principal_id"], "{choice}");
            let id = choice["principal_id"].as_str().expect("id");
            if id == admin.to_string() {
                assert_eq!(choice["kind"], "user", "{choice}");
            } else if services.iter().any(|service| id == service.to_string()) {
                assert_eq!(choice["kind"], "service", "{choice}");
            }
            listed.push(id.to_owned());
        }
        match page["next"].as_str() {
            Some(next) => {
                uri =
                    format!("/v1/tenants/test-tenant-1/principals/choices?limit=200&after={next}");
            }
            None => break,
        }
    }
    assert_eq!(pages, 2, "206 assignable principals span two pages");
    for shown in services.iter().chain([&admin]) {
        assert!(listed.contains(&shown.to_string()), "{shown} is missing");
    }
    for hidden in [deleted, tenant_admin, foreign] {
        assert!(!listed.contains(&hidden.to_string()), "{hidden} is listed");
    }

    let beyond = services.last().expect("a service");
    let uri =
        format!("/v1/tenants/test-tenant-1/principals/choices?ids={beyond},{deleted},{foreign}");
    let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page,
        json!({
            "choices": [{"principal_id": beyond, "kind": "service", "label": "pc-service-204"}],
            "next": null
        })
    );

    let batch = services
        .iter()
        .take(200)
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",");
    for (query, size) in [
        ("limit=1".to_owned(), 1),
        ("limit=50".to_owned(), 50),
        (format!("limit=200&ids={batch}"), 200),
    ] {
        let _ = capture.take();
        let uri = format!("/v1/tenants/test-tenant-1/principals/choices?{query}");
        let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["choices"].as_array().map(Vec::len), Some(size));
        let statements = capture.take_touching(&["wyrd.auth_"]);
        assert_eq!(statements.len(), 1, "{size}: {statements:?}");
    }

    let too_many = vec![Uuid::nil().to_string(); 201].join(",");
    for uri in [
        "/v1/tenants/test-tenant-1/principals/choices?limit=0".to_owned(),
        "/v1/tenants/test-tenant-1/principals/choices?limit=201".to_owned(),
        "/v1/tenants/test-tenant-1/principals/choices?ids=not-a-uuid".to_owned(),
        format!("/v1/tenants/test-tenant-1/principals/choices?ids={too_many}"),
    ] {
        let (status, body) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"), "{uri}");
    }
    let (_, viewer_jwt) = user(&server, "pc-viewer", &["viewer"]).await;
    let (status, _) = call(
        &server,
        &viewer_jwt,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/choices",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Read the authenticated vocabulary without changing the caller's effective grants,
/// proving with full-request `StatementCapture` (including authentication) at 1 and
/// 50 bindings ON THE MEASURED SUBJECT that both bearer and selected-cookie catalog
/// GETs issue 1 request, 0 product SQL statements beyond auth/route resolution, and
/// 0 Bifrost submissions, including on cold route resolution.
///
/// # Panics
/// Panics if the catalog is public, incomplete, duplicated, changes authority,
/// or performs product SQL or Bifrost submissions.
async fn permission_catalog() -> std::collections::BTreeSet<String> {
    use secrecy::ExposeSecret as _;
    use tracing::Instrument as _;

    let capture =
        wyrd_testing::StatementCapture::installed(&["catalog.request", "list_access_permissions"]);
    let origin = "http://localhost:8080";
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(origin)
        .start_in_process()
        .await
        .expect("server starts");
    let (_, admin_jwt) = user(&server, "catalog-seeder", &["admin"]).await;
    let tenant = server.pg_fixture().tenant_slug().to_owned();

    // Enroll the measured subject as a local password User so we measure both
    // bearer AND selected-cookie (`?tenant=<key>`) requests against the same subject.
    let password = "catalog budget password 2026";
    let (status, enrolled) = send(
        &server,
        &admin_jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/principals/users"),
        Some(json!({
            "username": "catalog-admin",
            "password": password,
            "assignments": [{ "role": "admin", "scope": "all" }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{enrolled}");
    let id = enrolled["principal_id"]
        .as_str()
        .expect("principal_id")
        .to_owned();
    let cookie = wyrd_testing::human_login::oneshot_password_cookie(
        &server,
        origin,
        &tenant,
        "catalog-admin",
        password,
    )
    .await
    .expect("catalog-admin login");
    let (subject_uuid, jwt) = (
        Uuid::parse_str(&id).expect("uuid"),
        server
            .state()
            .auth
            .tenant_issuer(server.state().bifrost.scribe_outbox())
            .expect("issuer")
            .issue(
                &mut server
                    .state()
                    .postgres
                    .wyrd()
                    .tenant_conn(server.data_tenant_id())
                    .await
                    .expect("tenant conn"),
                Uuid::parse_str(&id).expect("uuid"),
                wyrd_auth::issuance::TenantGrant::OidcLogin,
                "catalog-budget",
            )
            .await
            .expect("jwt issues")
            .access_token
            .expose_secret()
            .to_owned(),
    );

    let path = format!("/v1/tenants/{tenant}/principals/{id}/access");
    // Authentication-only control: path extraction rejects `not-a-uuid` before
    // `authorize(...)` runs, so it executes zero product or handler SQL.
    let miss = format!("/v1/tenants/{tenant}/principals/not-a-uuid/access");
    let mut created_bindings = 1usize; // catalog-admin's initial admin binding
    let mut last_body = Value::Null;
    for target_bindings in [1usize, 50usize] {
        while created_bindings < target_bindings {
            let role_name = format!("catalog_role_{created_bindings:02}");
            let (status, created_role) = send(
                &server,
                &admin_jwt,
                Method::PUT,
                &format!("/v1/tenants/{tenant}/access/roles/{role_name}"),
                Some(json!({ "operations": [{ "resource": "cards", "action": "read" }] })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{role_name}: {created_role}");
            let (status, bound) = send(
                &server,
                &admin_jwt,
                Method::POST,
                &format!("/v1/tenants/{tenant}/access/bindings"),
                Some(json!({
                    "subject": { "principal": { "id": subject_uuid, "kind": "user" } },
                    "role": role_name,
                    "scope": "all"
                })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{role_name}: {bound}");
            created_bindings += 1;
        }
        // Positive probe controls: confirm the selected `catalog.request` span
        // sees BOTH real PostgreSQL SQL work and a real Gate/Oracle submission
        // before draining and measuring the catalog GETs.
        capture.take();
        let _ = capture.take_submissions();
        let (probe_status, _) = call(&server, &jwt, Method::GET, &path)
            .instrument(tracing::info_span!("catalog.request"))
            .await;
        assert_eq!(probe_status, StatusCode::OK);
        let sql_probe = capture.take();
        assert!(
            !sql_probe.is_empty(),
            "positive SQL control at {target_bindings} bindings observed 0 SQL statements"
        );
        let _ = capture.take_submissions();
        let oracle_probe = server
            .oneshot_authenticated(
                &admin_jwt,
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/v1/tenants/{tenant}/query"))
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.executions" })
                            .to_string(),
                    ))
                    .expect("oracle probe request"),
            )
            .instrument(tracing::info_span!("catalog.request"))
            .await
            .expect("oracle probe responds");
        assert_eq!(oracle_probe.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(oracle_probe.into_body(), 1 << 20)
            .await
            .expect("oracle probe body");
        let oracle_subs = capture.take_submissions();
        assert_eq!(
            oracle_subs, 1,
            "positive Oracle control at {target_bindings} bindings must record 1 Gate submission"
        );
        let _ = capture.take();

        // Drain setup and the before-grants read before capturing the catalog GET.
        let (status, before) = call(&server, &jwt, Method::GET, &path).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            before["grants"].as_array().map(Vec::len),
            Some(target_bindings),
            "expected {target_bindings} bindings on measured subject: {before}"
        );
        // Warm auth-only control check once so both auth and route caches reflect steady state.
        let (miss_status, _) = call(&server, &jwt, Method::GET, &miss).await;
        assert_eq!(miss_status, StatusCode::BAD_REQUEST);
        capture.take();
        let _ = capture.take_submissions();

        // Unauthenticated request is refused.
        let response = server
            .oneshot(
                Request::builder()
                    .uri("/v1/access/permissions")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        capture.take();
        let _ = capture.take_submissions();

        // 1) Bearer auth-only control vs bearer catalog GET (exact statement sequence).
        let (miss_status, _) = call(&server, &jwt, Method::GET, &miss)
            .instrument(tracing::info_span!("catalog.request"))
            .await;
        assert_eq!(miss_status, StatusCode::BAD_REQUEST);
        let bearer_miss_stmts = capture.take();
        let bearer_miss_subs = capture.take_submissions();

        let catalog_response = server
            .oneshot(
                Request::builder()
                    .uri("/v1/access/permissions")
                    .header("x-wyrd-access-token", format!("Bearer {jwt}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .instrument(tracing::info_span!("catalog.request"))
            .await
            .expect("response");
        let status = catalog_response.status();
        let cache = catalog_response
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .cloned();
        let bytes = axum::body::to_bytes(catalog_response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        let body: Value = serde_json::from_slice(&bytes).expect("json body");
        let bearer_catalog_stmts = capture.take();
        let bearer_catalog_subs = capture.take_submissions();
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            cache.as_ref().map(axum::http::HeaderValue::as_bytes),
            Some(&b"no-store"[..])
        );
        let handler_sql: Vec<_> = bearer_catalog_stmts
            .iter()
            .filter(|(span, _)| span == "list_access_permissions")
            .collect();
        assert!(
            handler_sql.is_empty(),
            "bearer catalog handler at {target_bindings} bindings issued SQL: {handler_sql:?}"
        );
        assert_eq!(
            bearer_catalog_stmts, bearer_miss_stmts,
            "bearer catalog GET at {target_bindings} bindings diverged from auth-only baseline"
        );
        assert_eq!(
            bearer_catalog_subs, 0,
            "bearer catalog GET submitted Bifrost work"
        );
        assert_eq!(bearer_miss_subs, 0);

        // 2) Selected-cookie (`?tenant=<key>`) auth-only control vs catalog GET.
        let cookie_miss = server
            .oneshot(
                Request::builder()
                    .uri(&miss)
                    .header(axum::http::header::COOKIE, &cookie)
                    .body(Body::empty())
                    .expect("request"),
            )
            .instrument(tracing::info_span!("catalog.request"))
            .await
            .expect("response");
        let cookie_miss_status = cookie_miss.status();
        let cookie_miss_bytes = axum::body::to_bytes(cookie_miss.into_body(), 1 << 20)
            .await
            .expect("body reads");
        assert_eq!(
            cookie_miss_status,
            StatusCode::BAD_REQUEST,
            "cookie_miss cookie={cookie}: {}",
            String::from_utf8_lossy(&cookie_miss_bytes)
        );
        let cookie_miss_stmts = capture.take();
        let cookie_miss_subs = capture.take_submissions();

        let cookie_catalog = server
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/access/permissions?tenant={tenant}"))
                    .header(axum::http::header::COOKIE, &cookie)
                    .body(Body::empty())
                    .expect("request"),
            )
            .instrument(tracing::info_span!("catalog.request"))
            .await
            .expect("response");
        let cookie_status = cookie_catalog.status();
        let cookie_cache = cookie_catalog
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .cloned();
        let cookie_bytes = axum::body::to_bytes(cookie_catalog.into_body(), 1 << 20)
            .await
            .expect("body reads");
        let cookie_body: Value = serde_json::from_slice(&cookie_bytes).expect("json body");
        let cookie_catalog_stmts = capture.take();
        let cookie_catalog_subs = capture.take_submissions();
        assert_eq!(cookie_status, StatusCode::OK, "{cookie_body}");
        assert_eq!(
            cookie_cache.as_ref().map(axum::http::HeaderValue::as_bytes),
            Some(&b"no-store"[..])
        );
        let cookie_handler_sql: Vec<_> = cookie_catalog_stmts
            .iter()
            .filter(|(span, _)| span == "list_access_permissions")
            .collect();
        assert!(
            cookie_handler_sql.is_empty(),
            "cookie catalog handler at {target_bindings} bindings issued SQL: {cookie_handler_sql:?}"
        );
        assert_eq!(
            cookie_catalog_stmts, cookie_miss_stmts,
            "cookie catalog GET at {target_bindings} bindings diverged from auth-only baseline"
        );
        assert_eq!(
            cookie_catalog_subs, 0,
            "cookie catalog GET submitted Bifrost work"
        );
        assert_eq!(cookie_miss_subs, 0);

        let (status, after) = call(&server, &jwt, Method::GET, &path).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["grants"], after["grants"]);
        last_body = body;
    }

    // Cold route resolution: restart the server and hit `?tenant=<key>` as the
    // very first request on the fresh instance.
    let cold_server = server
        .restart_bound(WyrdTestServer::builder().with_public_url_for_test(origin))
        .await
        .expect("cold server restarts");
    let cold_cookie = wyrd_testing::human_login::oneshot_password_cookie(
        &cold_server,
        origin,
        &tenant,
        "catalog-admin",
        password,
    )
    .await
    .expect("cold catalog-admin login");
    capture.take();
    let _ = capture.take_submissions();
    let cold_catalog = cold_server
        .oneshot(
            Request::builder()
                .uri(format!("/v1/access/permissions?tenant={tenant}"))
                .header(axum::http::header::COOKIE, &cold_cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .instrument(tracing::info_span!("catalog.request"))
        .await
        .expect("response");
    assert_eq!(cold_catalog.status(), StatusCode::OK);
    let cold_stmts = capture.take();
    let cold_subs = capture.take_submissions();
    assert_eq!(cold_subs, 0, "cold catalog GET submitted Bifrost work");
    let cold_handler_sql: Vec<_> = cold_stmts
        .iter()
        .filter(|(span, _)| span == "list_access_permissions")
        .collect();
    // Cold route resolution performs at most the one `platform.tenants` lookup;
    // zero product SQL and zero Bifrost submissions ever run.
    assert!(
        cold_handler_sql.len() <= 1
            && cold_handler_sql
                .iter()
                .all(|(_, sql)| sql.contains("FROM platform.tenants")),
        "cold catalog handler issued unexpected SQL: {cold_handler_sql:?}"
    );
    let cold_product_sql: Vec<_> = cold_stmts
        .iter()
        .filter(|(_, sql)| {
            let lower = sql.to_ascii_lowercase();
            lower.contains("cards")
                || lower.contains("verification")
                || lower.contains("executions")
                || lower.contains("bifrost")
        })
        .collect();
    assert!(
        cold_product_sql.is_empty(),
        "cold catalog GET issued product SQL: {cold_product_sql:?}"
    );
    // Warm cookie catalog GET immediately after cold route resolution issues 0 handler SQL.
    capture.take();
    let _ = capture.take_submissions();
    let warm_catalog = cold_server
        .oneshot(
            Request::builder()
                .uri(format!("/v1/access/permissions?tenant={tenant}"))
                .header(axum::http::header::COOKIE, &cold_cookie)
                .body(Body::empty())
                .expect("request"),
        )
        .instrument(tracing::info_span!("catalog.request"))
        .await
        .expect("response");
    assert_eq!(warm_catalog.status(), StatusCode::OK);
    let warm_stmts = capture.take();
    assert_eq!(capture.take_submissions(), 0);
    let warm_handler_sql: Vec<_> = warm_stmts
        .iter()
        .filter(|(span, _)| span == "list_access_permissions")
        .collect();
    assert!(
        warm_handler_sql.is_empty(),
        "warm catalog handler issued SQL: {warm_handler_sql:?}"
    );
    let entries = last_body["permissions"]
        .as_array()
        .expect("catalog permissions array");
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries {
        let resource = entry["resource"].as_str().expect("operation resource");
        let action = entry["action"].as_str().expect("operation action");
        assert!(
            seen.insert(format!("{resource}:{action}")),
            "duplicate {entry}"
        );
        for field in ["label", "description"] {
            assert!(
                entry[field].as_str().is_some_and(|s| !s.trim().is_empty()),
                "{entry}"
            );
        }
        let fields = entry.as_object().expect("operation");
        assert!(
            fields.iter().any(|(key, value)| key.contains("scope")
                && value
                    .as_array()
                    .is_some_and(|names| !names.is_empty() && names.iter().all(Value::is_string))),
            "{entry}"
        );
        assert!(
            fields
                .iter()
                .any(|(key, value)| key.contains("custom") && value.is_boolean()),
            "{entry}"
        );
    }
    cold_server.shutdown().await.expect("server shuts down");
    seen
}

/// Every concrete built-in operation can be discovered separately.
///
/// # Panics
/// Panics if a named operation or one used by a built-in role is missing, or a
/// retired operation is offered.
#[tokio::test]
async fn console_permission_catalog() {
    let seen = Box::pin(permission_catalog()).await;
    for key in [
        "cards:read",
        "executions:read",
        "audit:read",
        "destinations:read",
        "destinations:write",
        "destinations:invoke",
        "connections:read",
        "connections:write",
        "connections:use",
    ] {
        assert!(seen.contains(key), "missing {key}");
    }
    assert!(
        !seen
            .iter()
            .any(|key| key.starts_with("operators:") || key.starts_with("triggers:")),
        "a retired operation is offered: {seen:?}"
    );
    for role in wyrd_runtime::builtin_roles::BUILTIN_ROLES {
        for op in role.operations {
            if op.resource == wyrd_spec::auth::Resource::Wildcard {
                continue;
            }
            let resource = op.resource.as_str().expect("single resource");
            let action = op.action.as_str().expect("single action");
            assert!(
                seen.contains(&format!("{resource}:{action}")),
                "{} needs {resource}:{action}",
                role.name
            );
        }
    }
}

/// Creating a role never replaces one another administrator is creating at the
/// same moment: the request waits for the competing write, answers `409`, and
/// the winner's operations stand. A plain `PUT` still replaces.
///
/// # Panics
/// Panics when the losing create changes the role, or either form answers
/// anything else.
#[tokio::test]
async fn competing_role_creation_keeps_the_first_bundle() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, admin_jwt) = user(&server, "race-admin", &["admin"]).await;
    let uri = "/v1/tenants/test-tenant-1/access/roles/race_reader";
    let put = async |condition: Option<&str>| {
        let mut request = Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(condition) = condition {
            request = request.header(header::IF_NONE_MATCH, condition);
        }
        let response = server
            .oneshot_authenticated(
                &admin_jwt,
                request
                    .body(Body::from(
                        json!({ "operations": [{ "resource": "audit", "action": "read" }] })
                            .to_string(),
                    ))
                    .expect("request builds"),
            )
            .await
            .expect("request responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("response body reads");
        let body: Value = serde_json::from_slice(&bytes).expect("response body is JSON");
        (status, body)
    };
    let stored = async || {
        let (status, page) = call(
            &server,
            &admin_jwt,
            Method::GET,
            "/v1/tenants/test-tenant-1/access/roles?name=race_reader",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["roles"][0]["operations"].clone()
    };

    // The competitor has written the role and not committed it yet.
    let first = json!([{ "resource": "cards", "action": "read" }]);
    let mut competitor = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    wyrd_sql::queries::auth::insert_role(
        &mut competitor,
        Uuid::now_v7(),
        &wyrd_runtime::RoleRef::new("race_reader").expect("role name"),
        &first,
        false,
    )
    .await
    .expect("competitor writes");
    let mut losing = Box::pin(put(Some("*")));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut losing)
            .await
            .is_err(),
        "the create waits for the competing write"
    );
    competitor.commit().await.expect("competitor commits");
    let (status, problem) = losing.await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_409_CONFLICT");
    assert_eq!(stored().await, first);

    let (status, problem) = put(Some("\"etag\"")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(stored().await, first);
    let (status, body) = put(None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored().await,
        json!([{ "resource": "audit", "action": "read" }])
    );
}

/// Card-only, execution-only, both, and neither grants stay strictly independent
/// across compiled bindings, direct HTTP reads, publication lists, downloads,
/// decoded Bifrost SQL identities and row counts, active revocation, and cold
/// server reload without widening on upgrade. `audit:read` is independent of
/// both: it alone opens neither, and only it reopens another caller's retained
/// query.
///
/// # Panics
/// Panics if `cards:read` reveals executions, `executions:read` reveals Card
/// definitions, either implies or follows from `audit:read`, revocation fails to
/// stop subsequent reads, or reload widens.
#[tokio::test(flavor = "multi_thread")]
async fn console_card_execution_split_and_revocation() {
    use secrecy::ExposeSecret as _;
    use wyrd_client::Bifrost;
    use wyrd_testing::verification::{Published, VerificationFixture};

    let origin = "http://localhost:8080";
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(origin)
        .start_bound()
        .await
        .expect("server starts");
    let base_url = server.base_url().expect("bound").to_owned();
    let (_, admin_jwt) = user(&server, "split-admin", &["admin"]).await;
    let tenant = server.pg_fixture().tenant_slug().to_owned();

    // Create custom roles for cards-only, executions-only, and an unrelated read.
    // Execution SQL takes the query grant beside `executions:read`.
    for (name, ops) in [
        (
            "split_cards_only",
            json!([{ "resource": "cards", "action": "read" }]),
        ),
        (
            "split_executions_only",
            json!([
                { "resource": "executions", "action": "read" },
                { "resource": "bifrost_query", "action": "read" },
            ]),
        ),
        (
            "split_unrelated",
            json!([{ "resource": "policy", "action": "read" }]),
        ),
        (
            "split_audit_only",
            json!([{ "resource": "audit", "action": "read" }]),
        ),
    ] {
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::PUT,
            &format!("/v1/tenants/{tenant}/access/roles/{name}"),
            Some(json!({ "operations": ops })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
    }

    // Local password users cover every combination and can re-authenticate
    // after a cold server restart.
    let pw = "split matrix password 2026";
    let enroll_split = async |name: &str, roles: &[&str]| {
        let assignments: Vec<_> = roles
            .iter()
            .map(|r| json!({ "role": r, "scope": "all" }))
            .collect();
        let (status, created) = send(
            &server,
            &admin_jwt,
            Method::POST,
            &format!("/v1/tenants/{tenant}/principals/users"),
            Some(json!({
                "username": name,
                "password": pw,
                "assignments": assignments,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {created}");
        let pid = Uuid::parse_str(created["principal_id"].as_str().expect("pid")).expect("uuid");
        let jwt = server
            .state()
            .auth
            .tenant_issuer(server.state().bifrost.scribe_outbox())
            .expect("issuer")
            .issue(
                &mut server
                    .state()
                    .postgres
                    .wyrd()
                    .tenant_conn(server.data_tenant_id())
                    .await
                    .expect("tenant conn"),
                pid,
                wyrd_auth::issuance::TenantGrant::OidcLogin,
                "split-matrix",
            )
            .await
            .expect("jwt")
            .access_token
            .expose_secret()
            .to_owned();
        (pid, jwt)
    };
    let (cards_id, cards_jwt) = enroll_split("split-cards", &["split_cards_only"]).await;
    let (exec_id, exec_jwt) = enroll_split("split-exec", &["split_executions_only"]).await;
    let (both_id, both_jwt) = enroll_split("split-both", &["split_cards_only"]).await;
    let (_none_id, none_jwt) = enroll_split("split-none", &["split_unrelated"]).await;
    let (audit_id, audit_jwt) = enroll_split("split-audit", &["split_audit_only"]).await;
    let (_, exec_audit_jwt) = enroll_split(
        "split-exec-audit",
        &["split_executions_only", "split_audit_only"],
    )
    .await;
    // Bind `split_executions_only` directly to `split-both` so we can revoke it cleanly.
    let (status, bound) = send(
        &server,
        &admin_jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/access/bindings"),
        Some(json!({
            "subject": { "principal": { "id": both_id, "kind": "user" } },
            "role": "split_executions_only",
            "scope": "all"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let both_exec_binding_id = bound["id"].as_str().expect("binding id").to_owned();

    // Compiled access summary agrees with each combination.
    for (pid, expect_cards, expect_execs, expect_audit) in [
        (cards_id, true, false, false),
        (exec_id, false, true, false),
        (both_id, true, true, false),
        (audit_id, false, false, true),
    ] {
        let (status, summary) = call(
            &server,
            &admin_jwt,
            Method::GET,
            &format!("/v1/tenants/{tenant}/principals/{pid}/access"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{summary}");
        let perms = summary["permissions"].as_array().expect("permissions");
        let has = |r: &str, a: &str| {
            perms
                .iter()
                .any(|p| p["resource"] == r && p["action"] == a && p["scope"] == "all")
        };
        assert_eq!(has("cards", "read"), expect_cards, "{summary}");
        assert_eq!(has("executions", "read"), expect_execs, "{summary}");
        assert_eq!(has("audit", "read"), expect_audit, "{summary}");
    }

    // Seed a real Service Card, a recorded verification execution, and a publication.
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("tenant provisions");
    let (subject, _) = fixture.service("split-svc").await.expect("service");
    let verifier = fixture.drift_verifier("split-ver").await.expect("verifier");
    fixture
        .submit(&verifier, &subject, std::collections::BTreeMap::new())
        .await
        .expect("execution admitted");
    let report_bytes = b"# Split Matrix Report\n".to_vec();
    let exec_id_str = fixture
        .publish(
            server.state(),
            &[("draft", "report", Published::File(report_bytes.clone()))],
        )
        .await
        .expect("execution publishes")
        .to_string();
    // The claim keeps the runtime from running it, so it only publishes it.
    let runtime =
        wyrd_server_verification::VerificationRuntime::builder(server.state().verification_state())
            .build()
            .expect("the runtime composes");
    let stop = tokio_util::sync::CancellationToken::new();
    let publishing = tokio::spawn(runtime.run(stop.clone()));
    let pool = server.pg_fixture().superuser_pool().expect("fixture pool");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while sqlx::query_scalar::<_, bool>(
        "SELECT publication_pending FROM wyrd.verification_queue WHERE execution_id = $1::uuid",
    )
    .bind(&exec_id_str)
    .fetch_one(&pool)
    .await
    .expect("the queue row reads")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the claimed execution is never published"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    stop.cancel();
    publishing.await.expect("the runtime stops");
    server.flush_bifrost().await.expect("bifrost flushes");

    // Helper: decode Arrow IPC stream from POST /v1/tenants/{tenant}/query.
    let query_arrow = async |srv: &WyrdTestServer, jwt: &str, sql: &str| {
        let response = srv
            .oneshot_authenticated(
                jwt,
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/v1/tenants/{tenant}/query"))
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "sql": sql }).to_string()))
                    .expect("query builds"),
            )
            .await
            .expect("query responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (status, bytes)
    };

    let pub_path =
        format!("/v1/tenants/{tenant}/verification/executions/{exec_id_str}/publications");
    let dl_path = format!("{pub_path}/draft/report/download?attempt=1");
    let exec_path = format!("/v1/tenants/{tenant}/verification/executions/{exec_id_str}");
    let sql_ids =
        "SELECT execution_id FROM bifrost.verification.execution_history WHERE kind = 'input'";
    let sql_count =
        "SELECT count(*) AS n FROM bifrost.verification.execution_history WHERE kind = 'input'";

    let mut issued_download_url: Option<String> = None;
    for (label, jwt, allow_cards, allow_execs) in [
        ("cards_only", cards_jwt.as_str(), true, false),
        ("exec_only", exec_jwt.as_str(), false, true),
        ("both", both_jwt.as_str(), true, true),
        ("neither", none_jwt.as_str(), false, false),
        ("audit_only", audit_jwt.as_str(), false, false),
    ] {
        // Direct HTTP Card inventory agrees with `cards:read`.
        let (status, body) = call(
            &server,
            jwt,
            Method::GET,
            &format!("/v1/tenants/{tenant}/cards/inventory"),
        )
        .await;
        assert_eq!(
            status,
            if allow_cards {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            },
            "{label} cards: {body}"
        );

        // Direct HTTP execution read agrees with `executions:read`.
        let (status, body) = call(&server, jwt, Method::GET, &exec_path).await;
        if allow_execs {
            assert_eq!(status, StatusCode::OK, "{label} exec: {body}");
            assert_eq!(body["execution_id"], json!(exec_id_str), "{label}: {body}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{label} exec: {body}");
            assert_eq!(body["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
        }

        // Publication list / links agree with `executions:read`.
        let (status, pubs) = call(&server, jwt, Method::GET, &pub_path).await;
        if allow_execs {
            assert_eq!(status, StatusCode::OK, "{label} pubs: {pubs}");
            let items = pubs["items"].as_array().expect("publication items");
            assert_eq!(items.len(), 1, "{label}: {pubs}");
            assert_eq!(items[0]["name"], json!("report"));
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{label} pubs: {pubs}");
        }

        // Publication download plan & bytes agree with `executions:read`.
        let (status, plan) = send(&server, jwt, Method::POST, &dl_path, None).await;
        if allow_execs {
            assert_eq!(status, StatusCode::OK, "{label} plan: {plan}");
            let url = plan["plan"]["get_url"].as_str().expect("get_url");
            issued_download_url.get_or_insert_with(|| url.to_owned());
            let content = server
                .oneshot_authenticated(
                    jwt,
                    Request::builder()
                        .method(Method::GET)
                        .uri(url)
                        .body(Body::empty())
                        .expect("content request"),
                )
                .await
                .expect("content responds");
            assert_eq!(content.status(), StatusCode::OK);
            let fetched = axum::body::to_bytes(content.into_body(), 1 << 20)
                .await
                .expect("content bytes");
            assert_eq!(fetched.as_ref(), report_bytes.as_slice());
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{label} plan: {plan}");
        }

        // Bifrost SQL identities and count decoded through the real SDK agree with `executions:read`.
        let bifrost = Bifrost::query_only(&wyrd_testing::server_journeys::client(&base_url, jwt));
        let ids_result = bifrost.sql_as::<Value>(sql_ids, &[]).await;
        let count_result = bifrost.sql_as::<Value>(sql_count, &[]).await;
        if allow_execs {
            let rows = ids_result.expect("allowed recorded inputs ids query");
            let ids: Vec<&str> = rows
                .iter()
                .map(|row| row["execution_id"].as_str().expect("execution_id"))
                .collect();
            assert_eq!(ids, vec![exec_id_str.as_str()], "{label} ids");
            let counted = count_result.expect("allowed recorded inputs count query");
            assert_eq!(counted.len(), 1, "{label} count rows: {counted:?}");
            assert_eq!(counted[0]["n"], json!(1), "{label} count: {counted:?}");
        } else {
            for err in [
                ids_result.expect_err("denied ids"),
                count_result.expect_err("denied count"),
            ] {
                let code = match err {
                    wyrd_client::bifrost::BifrostClientError::Transport(e) => e.code().to_owned(),
                    other => panic!("{label} unexpected error: {other}"),
                };
                assert_eq!(code, "WYRD_PERMISSION_403_DENIED_RBAC", "{label}");
            }
        }
    }

    // Reopening another caller's retained query needs `audit:read` beside the
    // query's own sources: neither permission stands in for the other.
    let bifrost =
        |jwt: &str| Bifrost::query_only(&wyrd_testing::server_journeys::client(&base_url, jwt));
    let request_id = bifrost(&both_jwt)
        .sql_profiled(sql_count, &[])
        .await
        .expect("profiled query runs")
        .terminal()
        .profile
        .as_deref()
        .expect("terminal carries its profile")
        .request_id
        .clone();
    let reopen = async |jwt: &str| {
        bifrost(jwt)
            .profile(&request_id)
            .await
            .map(|_| ())
            .map_err(|error| match error {
                wyrd_client::bifrost::BifrostClientError::Transport(error) => {
                    error.code().to_owned()
                }
                other => panic!("unexpected error: {other}"),
            })
    };
    // Recording is asynchronous, so the authorized reader waits for it.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match reopen(&exec_audit_jwt).await {
            Ok(()) => break,
            Err(code) => assert!(
                code == "WYRD_VALA_404_QUERY_PROFILE_NOT_FOUND"
                    && tokio::time::Instant::now() < deadline,
                "execution and audit reader: {code}"
            ),
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(
        reopen(&exec_jwt).await,
        Err("WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN".to_owned()),
        "executions:read is not audit:read"
    );
    for (label, jwt) in [("cards_only", &cards_jwt), ("audit_only", &audit_jwt)] {
        assert_eq!(
            reopen(jwt).await,
            Err("WYRD_PERMISSION_403_DENIED_RBAC".to_owned()),
            "{label}"
        );
    }

    let issued_download_url = issued_download_url.expect("authorized download URL captured");
    // Denied callers cannot redeem an already-issued download URL.
    for (label, jwt) in [
        ("cards_only", cards_jwt.as_str()),
        ("neither", none_jwt.as_str()),
    ] {
        let denied = server
            .oneshot_authenticated(
                jwt,
                Request::builder()
                    .method(Method::GET)
                    .uri(&issued_download_url)
                    .body(Body::empty())
                    .expect("redeem request"),
            )
            .await
            .expect("redeem responds");
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{label}");
        let body = axum::body::to_bytes(denied.into_body(), 1 << 20)
            .await
            .expect("denied body");
        assert!(
            !body
                .windows(report_bytes.len())
                .any(|w| w == report_bytes.as_slice())
        );
    }

    // Revoking `split_executions_only` from `split-both` immediately stops
    // execution reads, publications, downloads (including an already-issued
    // download URL), and Bifrost SQL while keeping `cards:read` alive.
    let (status, deleted) = call(
        &server,
        &admin_jwt,
        Method::DELETE,
        &format!("/v1/tenants/{tenant}/access/bindings/{both_exec_binding_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(
        call(
            &server,
            &both_jwt,
            Method::GET,
            &format!("/v1/tenants/{tenant}/cards/inventory")
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&server, &both_jwt, Method::GET, &exec_path).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&server, &both_jwt, Method::GET, &pub_path).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&server, &both_jwt, Method::POST, &dl_path, None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let revoked_redeem = server
        .oneshot_authenticated(
            &both_jwt,
            Request::builder()
                .method(Method::GET)
                .uri(&issued_download_url)
                .body(Body::empty())
                .expect("revoked redeem request"),
        )
        .await
        .expect("revoked redeem responds");
    assert_eq!(revoked_redeem.status(), StatusCode::FORBIDDEN);
    let revoked_body = axum::body::to_bytes(revoked_redeem.into_body(), 1 << 20)
        .await
        .expect("revoked body");
    assert!(
        !revoked_body
            .windows(report_bytes.len())
            .any(|w| w == report_bytes.as_slice())
    );
    assert_eq!(
        query_arrow(&server, &both_jwt, sql_count).await.0,
        StatusCode::FORBIDDEN
    );

    // Cold server reload over the same Postgres & Bifrost proves persisted
    // authority never widens on upgrade/restart.
    let reloaded = server
        .restart_bound(WyrdTestServer::builder().with_public_url_for_test(origin))
        .await
        .expect("server reloads cleanly");
    let login_cookie = async |username: &str| {
        wyrd_testing::human_login::oneshot_password_cookie(&reloaded, origin, &tenant, username, pw)
            .await
            .unwrap_or_else(|err| panic!("{username} login failed: {err}"))
    };
    let cookie_get = async |cookie: &str, uri: &str| {
        reloaded
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .header(axum::http::header::COOKIE, cookie)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("responds")
            .status()
    };
    let cards_cookie = login_cookie("split-cards").await;
    let exec_cookie = login_cookie("split-exec").await;
    let both_cookie = login_cookie("split-both").await;
    assert_eq!(
        cookie_get(
            &cards_cookie,
            &format!("/v1/tenants/{tenant}/cards/inventory")
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        cookie_get(&cards_cookie, &exec_path).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        cookie_get(
            &exec_cookie,
            &format!("/v1/tenants/{tenant}/cards/inventory")
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(cookie_get(&exec_cookie, &exec_path).await, StatusCode::OK);
    assert_eq!(
        cookie_get(
            &both_cookie,
            &format!("/v1/tenants/{tenant}/cards/inventory")
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        cookie_get(&both_cookie, &exec_path).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        cookie_get(&cards_cookie, &issued_download_url).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        cookie_get(&both_cookie, &issued_download_url).await,
        StatusCode::FORBIDDEN
    );
    reloaded
        .shutdown()
        .await
        .expect("reloaded server shuts down");
}

/// Custom roles accept only catalogued, custom-role-eligible operations and
/// reject wildcard, personal/platform-only, and unknown resource/action pairs.
///
/// # Panics
/// Panics if an uncatalogued or ineligible operation is accepted.
#[tokio::test]
async fn custom_role_rejects_uncatalogued_and_ineligible_operations() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("server starts");
    let (_, admin_jwt) = user(&server, "role-guard-admin", &["admin"]).await;
    let tenant = server.pg_fixture().tenant_slug();
    for (resource, action) in [
        ("*", "*"),
        ("personal_credentials", "write"),
        ("platform_telemetry", "read"),
        ("audit", "delete"),
        ("cards", "teleport"),
    ] {
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::PUT,
            &format!("/v1/tenants/{tenant}/access/roles/ineligible_role"),
            Some(json!({ "operations": [{ "resource": resource, "action": action }] })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{resource}:{action} must be refused: {body}"
        );
        assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }
    server.shutdown().await.expect("server shuts down");
}

/// The Gateway totals read, the one overview read that is a `POST`.
const GATEWAY_TOTALS: &str = "admin/gateway/usage/summary";

/// The month's accepted ingress and current storage.
const USAGE_SUMMARY: &str = "usage/summary";

/// Every read the workspace overview issues: its route, its PostgreSQL
/// statements, the tenant transactions they run in, and its Bifrost
/// statements.
///
/// Statements of one transaction run one after another on its connection, so
/// a read in one transaction is as many statements deep as it has statements.
/// The Usage summary issues its three together, before its aggregate.
const OVERVIEW_READS: [(&str, usize, usize, usize); 10] = [
    ("access/counts", 2, 1, 0),
    ("principals/users/invitations", 2, 1, 0),
    ("identity/oidc/connections", 1, 1, 0),
    ("identity/login-policy", 3, 1, 0),
    ("admin/gateway/views/deployments", 2, 1, 0),
    ("admin/gateway/views/controls", 3, 1, 0),
    ("bifrost/expiration", 1, 1, 0),
    ("integrations/github", 1, 1, 0),
    (GATEWAY_TOTALS, 0, 0, 1),
    (USAGE_SUMMARY, 3, 2, 1),
];

/// Read one overview route as `jwt`; `week` is the window of the Gateway
/// totals.
///
/// # Panics
/// Panics when the route refuses the caller or answers nothing.
async fn overview_read(server: &WyrdTestServer, jwt: &str, path: &str, week: &Value) -> Value {
    let uri = format!("http://localhost/v1/tenants/test-tenant-1/{path}");
    let (status, body) = if path == GATEWAY_TOTALS {
        send(server, jwt, Method::POST, &uri, Some(week.clone())).await
    } else {
        call(server, jwt, Method::GET, &uri).await
    };
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    assert!(
        body.as_object().is_some_and(|fields| !fields.is_empty()),
        "{path}: {body}"
    );
    body
}

/// Drain the captured product statements. Transaction control and the read
/// cut Oracle refreshes inside its own statement are not product reads.
fn overview_statements(capture: &wyrd_testing::StatementCapture) -> Vec<(String, String)> {
    let mut statements = capture.take();
    statements.retain(|(_, sql)| {
        let verb = sql
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        !matches!(
            verb.trim_end_matches(';'),
            "BEGIN" | "COMMIT" | "ROLLBACK" | "SET"
        ) && !sql.contains("vala.oracle_read_table_cut(")
    });
    statements
}

/// Record one priced, one unpriced and one refused Gateway call, two accepted
/// ingress sources and one standalone object, as the server's own recorders do.
///
/// # Panics
/// Panics when a fixture value is invalid or a record is not accepted.
async fn record_overview_traffic(server: &WyrdTestServer) {
    use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
    use wyrd_server_gateway::capture::call_capture_from_facts;
    use wyrd_server_gateway::capture::capture_fixtures::refused_facts;
    use wyrd_spec::accounting::Decimal;
    use wyrd_spec::gateway::{CurrencyCode, GatewayCallOutcome, ModelRef};
    use wyrd_spec::usage::UsageSource;

    let tenant = server.data_tenant_id();
    let outbox = &server.state().bifrost.scribe_outbox();
    for (refused, priced) in [(true, false), (false, false), (false, true)] {
        let model = ModelRef::from_projection("overview-00/m").expect("model address");
        let mut row = call_capture_from_facts(refused_facts(tenant, model, chrono::Utc::now()))
            .expect("the call row projects");
        let recorded = &mut row.payload;
        if !refused {
            (recorded.refused, recorded.outcome, recorded.error_code) =
                (false, GatewayCallOutcome::Succeeded, None);
            recorded.usage = serde_json::from_value(wyrd_testing::gateway_harness::tokens(11, 4))
                .expect("usage amounts");
        }
        if priced {
            recorded.cost = Some(Decimal::new("0.5").expect("cost"));
            recorded.currency = Some(CurrencyCode::new("USD").expect("currency"));
            recorded.pricing_versions = ["v1".to_owned()].into();
        }
        assert!(outbox.stage(tenant, row), "the outbox takes the call");
    }
    let entry = |source, bytes| UsageEntry {
        accepted_at_micros: chrono::Utc::now().timestamp_micros(),
        source,
        bytes,
        rows: 1,
        objects: 0,
    };
    wyrd_server_outbox::usage::ScribeUsageEmitter::new(std::sync::Arc::clone(outbox))
        .emit(
            tenant,
            Uuid::now_v7(),
            &UsageSummary {
                meter_version: wyrd_spec::usage::USAGE_METER_VERSION,
                entries: vec![
                    entry(UsageSource::Traces, 2),
                    entry(UsageSource::CustomData, 3),
                ],
            },
        )
        .await
        .expect("ingress is recorded");
    let path = wyrd_storage::tenant_path::evidence(
        tenant,
        &wyrd_spec::auth::Sha256Hex::new(&"ab".repeat(32)).expect("a canonical digest"),
        &wyrd_spec::storage::UploadId::from_uuid(Uuid::now_v7()),
    );
    let wyrd_storage::settings::BackendConfig::Local { root } =
        server.state().storage.backend_config()
    else {
        panic!("the test server stores objects locally");
    };
    // Storage is measured by listing it, so the object must exist.
    let stored = root.join(path.full.as_str());
    std::fs::create_dir_all(stored.parent().expect("a parent directory"))
        .expect("the directory exists");
    std::fs::write(&stored, [b'x'; 100]).expect("the object is stored");
    server
        .record_object_for_test(
            &path,
            wyrd_spec::storage::ObjectState::Completed,
            100,
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the object records");
}

/// The workspace overview is ten independent reads. Each keeps its own
/// statement count and depth at one and at fifty rows, the ten together cost
/// their sum, and the two analytical statements are in flight at one instant
/// while the eight metadata reads answer without them.
///
/// # Panics
/// Panics if a route refuses the administrator, reports other figures than
/// were recorded, issues another number of statements, or waits for a sibling.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_overview_owner_costs() {
    use chrono::{DurationRound as _, TimeDelta, Utc};
    use futures_util::future::join_all;
    use wyrd_testing::lock_waits::{
        READ_CUT, await_waiting_readers, forget_read_cuts, hold, lock_pool,
    };

    let capture = wyrd_testing::StatementCapture::installed(&[
        "read_access_counts",
        "list_user_invitations",
        "list_connections",
        "read_login_policy",
        "deployments_view",
        "controls_view",
        "bifrost.expiration.list",
        "get_connection",
        "usage_summary",
        "read_usage_summary",
    ]);
    let github = wyrd_testing::github::GithubAppMock::start().expect("GitHub starts");
    let server = WyrdTestServer::builder()
        .with_github_app_for_test(&github)
        .start_bound()
        .await
        .expect("server starts");
    let (_, jwt) = user(&server, "overview-admin", &["admin"]).await;
    let bucket = TimeDelta::hours(6);
    let to = Utc::now().duration_trunc(bucket).expect("a UTC bucket") + bucket;
    let week = json!({"section": "totals", "from": to - TimeDelta::days(7), "to": to});
    let mut names = Vec::new();
    let mut recipients = Vec::new();
    for count in [1, 50] {
        for i in names.len()..count {
            if i != 0 {
                user(&server, &format!("overview-member-{i}"), &["viewer"]).await;
            }
            let name = format!("overview-{i:02}");
            let (status, deployment) = send(&server,&jwt,Method::PUT,
                &format!("/v1/tenants/test-tenant-1/admin/gateway/provider-deployments/{name}"),
                Some(json!({"name": name,"adapter":"openai","auth":"none","capabilities":["chat_completions"]}))).await;
            assert_eq!(status, StatusCode::OK, "{deployment}");
            names.push(name);
            record_overview_traffic(&server).await;
        }
        server.project_usage().await.expect("usage is recorded");
        let next: Vec<_> = (recipients.len()..count)
            .map(|i| format!("person{i:02}@example.test"))
            .collect();
        for batch in next.chunks(10) {
            let (status, _) = send(
                &server,
                &jwt,
                Method::POST,
                "http://localhost/v1/tenants/test-tenant-1/principals/users/invitations",
                Some(json!({"recipients":batch,"assignments":[{"role":"viewer","scope":"all"}]})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        recipients.extend(next);
        // The first summary may also look up the usage table's definition,
        // which Oracle then keeps.
        capture.take();
        overview_read(&server, &jwt, USAGE_SUMMARY, &week).await;
        let first = overview_statements(capture);
        assert!(first.len() <= 4, "{first:#?}");
        for (path, statements, transactions, queries) in OVERVIEW_READS {
            let _ = (
                capture.take(),
                capture.take_tenant_bindings(),
                capture.take_submissions(),
            );
            let body = overview_read(&server, &jwt, path, &week).await;
            if path == "access/counts" {
                assert_eq!(body["people"]["active"], count, "{body}");
            }
            if path == "principals/users/invitations" {
                let mut returned: Vec<_> = body["invitations"]
                    .as_array()
                    .expect("pending invitations")
                    .iter()
                    .map(|invite| invite["recipient"].as_str().expect("recipient"))
                    .collect();
                returned.sort_unstable();
                assert_eq!(returned, recipients);
            }
            if path.starts_with("admin/gateway/views/") {
                let returned: Vec<_> = body["deployments"]
                    .as_array()
                    .expect("deployments")
                    .iter()
                    .map(|row| {
                        if path.ends_with("controls") {
                            &row["name"]
                        } else {
                            &row["deployment"]["name"]
                        }
                    })
                    .map(|name| name.as_str().expect("deployment name"))
                    .collect();
                assert_eq!(returned, names, "{path}");
            }
            if path == GATEWAY_TOTALS {
                assert_eq!(
                    body["counts"],
                    json!({"requests": 3 * count, "failed": 0, "refused": count, "unpriced": count}),
                );
                let cost: f64 = body["costs"][0]["amount"]
                    .as_str()
                    .and_then(|amount| amount.parse().ok())
                    .expect("a known cost");
                let calls = u32::try_from(count).expect("a small count");
                assert!((cost - f64::from(calls) / 2.0).abs() < 1e-9, "{body}");
            }
            if path == USAGE_SUMMARY {
                let bytes = |source: &str| {
                    body["totals"]
                        .as_array()
                        .expect("totals")
                        .iter()
                        .find(|total| total["source"] == source)
                        .map(|total| &total["bytes"])
                };
                assert_eq!(bytes("traces"), Some(&json!(2 * count)), "{body}");
                assert_eq!(bytes("custom_data"), Some(&json!(3 * count)), "{body}");
                assert_eq!(body["storage"]["standalone_bytes"], 100 * count, "{body}");
            }
            let issued = overview_statements(capture);
            assert_eq!(
                (
                    issued.len(),
                    capture.take_tenant_bindings(),
                    capture.take_submissions()
                ),
                (statements, transactions, queries),
                "{path}: {issued:#?}"
            );
        }

        let composed = OVERVIEW_READS.map(|(path, ..)| overview_read(&server, &jwt, path, &week));
        assert_eq!(join_all(composed).await.len(), 10);
        let issued = overview_statements(capture);
        assert_eq!(issued.len(), 15 + 3, "{issued:#?}");
        assert_eq!(capture.take_submissions(), 2);
    }

    let pool = lock_pool(&server).await;
    forget_read_cuts(&pool).await;
    let cuts = hold(&pool, &[READ_CUT]).await;
    let (metadata, analytical): (Vec<_>, Vec<_>) = OVERVIEW_READS
        .into_iter()
        .partition(|(.., queries)| *queries == 0);
    let reads = |paths: Vec<(&'static str, usize, usize, usize)>| {
        join_all(
            paths
                .into_iter()
                .map(|(path, ..)| overview_read(&server, &jwt, path, &week)),
        )
    };
    tokio::join!(reads(analytical), async {
        assert_eq!(reads(metadata).await.len(), 8);
        await_waiting_readers(&pool, &[READ_CUT], 2).await;
        assert_eq!(capture.take_submissions(), 2, "both are in flight");
        cuts.rollback().await.expect("the cuts unlock");
    });
    server.shutdown().await.expect("server shuts down");
}

/// The tenant route resolves one real subject and no legacy or foreign mount can return it.
///
/// # Panics
/// Panics if the directory does not select the authenticated tenant exclusively.
#[tokio::test]
async fn console_tenant_directory_cutover() {
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let slug = server.pg_fixture().tenant_slug();
    let (_, user_token) = user(&server, "directory-admin", &["admin"]).await;
    let (id, service_token) = service(&server, "directory-subject", &["admin"]).await;
    server
        .seed_tenant("foreign-directory")
        .await
        .expect("tenant");
    let (_, restricted) = service(&server, "directory-denied", &[]).await;
    let mut mismatches = Vec::new();
    let (status, denied) = call(
        &server,
        &restricted,
        Method::GET,
        &format!("/v1/tenants/{slug}/principals?name=directory-subject"),
    )
    .await;
    if status != StatusCode::FORBIDDEN || denied.to_string().contains(&id.to_string()) {
        mismatches.push(("restricted", "own", status));
    }
    for (audience, jwt) in [("human", user_token), ("service", service_token)] {
        for (mount, prefix) in [
            ("own", format!("/v1/tenants/{slug}")),
            ("other", "/v1/tenants/foreign-directory".to_owned()),
            ("legacy", "/v1".to_owned()),
        ] {
            let uri = format!("{prefix}/principals?name=directory-subject");
            let (status, page) = call(&server, &jwt, Method::GET, &uri).await;
            let expected = match mount {
                "own" => {
                    status == StatusCode::OK
                        && page["principals"].as_array().is_some_and(|rows| {
                            rows.len() == 1 && rows[0]["principal_id"] == id.to_string()
                        })
                }
                "legacy" => status == StatusCode::NOT_FOUND,
                _ => status.is_client_error() && !page.to_string().contains(&id.to_string()),
            };
            if !expected {
                mismatches.push((audience, mount, status));
            }
        }
    }
    let (_, admin) = user(&server, "cards-route", &["admin"]).await;
    for (actor, token, path, expected) in [
        (
            "owner",
            &admin,
            format!("/v1/tenants/{slug}/cards/inventory"),
            StatusCode::OK,
        ),
        (
            "denied",
            &restricted,
            format!("/v1/tenants/{slug}/cards/inventory"),
            StatusCode::FORBIDDEN,
        ),
        (
            "retired",
            &admin,
            "/v1/cards/inventory".to_owned(),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, body) = call(&server, token, Method::GET, &path).await;
        if status != expected || body["counts"].is_array() != (expected == StatusCode::OK) {
            mismatches.push((actor, "cards", status));
        }
    }
    let (status, body) = call(
        &server,
        &admin,
        Method::GET,
        "/v1/tenants/foreign-directory/cards/inventory",
    )
    .await;
    if !status.is_client_error() || body["counts"].is_array() {
        mismatches.push(("foreign", "cards", status));
    }
    assert!(mismatches.is_empty(), "{mismatches:?}");
    server.shutdown().await.expect("server shuts down");
}

/// Run the shared client's first two product reads against a real listener.
/// The caller supplies no route key or preconstructed request path.
///
/// # Panics
/// Panics if the authenticated inventory cannot be read or changes between calls.
async fn concurrent_inventories(origin: &str, credential: &str) {
    use wyrd_client::{WyrdClient, cards::Cards, config::ClientConfig, environment::Environment};
    let mut config = ClientConfig::from_environment(
        Environment::from([]),
        &wyrd_client::GlobalConfig::default(),
        Some(origin),
        None,
    );
    config.credential = Some(SecretString::from(credential.to_owned()));
    let client = WyrdClient::with_config(config).expect("client resolves the supplied credential");
    let read = async || {
        let cards = Cards::connect_with(&client).await.expect("authenticated");
        cards.inventory().await.expect("inventory")
    };
    let (first, second) = tokio::join!(read(), read());
    assert_eq!(first, second);
    assert_eq!(read().await, first, "warm inventory changed");
}

/// Observe real production requests at ingress without changing their URI or body.
pub(crate) struct TransportListener {
    /// Loopback public origin.
    pub(crate) origin: String,
    /// Request paths in arrival order, without credentials or query strings.
    pub(crate) paths: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// Completion of a discovery request, with no token or response body
    /// retained: its status, whether it carried the expected bearer, whether
    /// its body is exactly the expected route key, and whether it is
    /// `no-store`.
    responses: tokio::sync::mpsc::UnboundedReceiver<(StatusCode, bool, bool, bool)>,
    /// Release a discovery reply after checking for premature product requests.
    release: std::sync::Arc<tokio::sync::Notify>,
    /// Signal graceful shutdown.
    stop: tokio_util::sync::CancellationToken,
    /// The actual HTTP server task.
    serving: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TransportListener {
    /// Bind the application's complete router on a fresh origin.
    ///
    /// # Panics
    /// Panics when loopback is unavailable.
    pub(crate) async fn start(server: &WyrdTestServer) -> Self {
        Self::observe(server, None).await
    }

    /// Hold each real `/auth/tenant` response when a bearer and workspace are
    /// supplied, until its `release` is notified.
    ///
    /// # Panics
    /// Panics if the listener cannot bind.
    async fn observe(server: &WyrdTestServer, expected: Option<(&str, &str)>) -> Self {
        use axum::middleware::{Next, from_fn};
        use tokio::net::TcpListener;
        use tokio_util::sync::CancellationToken;
        use tracing::Instrument as _;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (completed, responses) = tokio::sync::mpsc::unbounded_channel();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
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
    pub(crate) async fn shutdown(self) {
        self.stop.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(10), self.serving)
            .await
            .expect("drain deadline")
            .expect("listener task")
            .expect("clean shutdown");
    }
}

/// Reopen a real CLI login with no explicit tenant and observe the first request.
///
/// # Panics
/// Panics if a fresh client rediscovers or misroutes the saved workspace.
pub(super) async fn assert_saved_workspace(
    server: &WyrdTestServer,
    grant: wyrd_spec::auth::TokenResponse,
) {
    use wyrd_client::{
        WyrdClient, cards::Cards, environment::Environment, saved_login::SavedLogin,
    };
    let mut listener = TransportListener::start(server).await;
    let home = wyrd_testing::human_login::private_config_home();
    let slug = server.pg_fixture().tenant_slug();
    let login = SavedLogin::from_token(
        listener.origin.clone(),
        wyrd_spec::ids::TenantSlug::new(slug).expect("tenant"),
        grant,
    )
    .expect("human login");
    wyrd_testing::human_login::saved_logins(home.path())
        .save(login)
        .expect("save login");
    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", listener.origin.as_str()),
        (
            "WYRD_CONFIG_HOME",
            home.path().to_str().expect("config path"),
        ),
    ]))
    .expect("reopen");
    Cards::connect_with(&client)
        .await
        .expect("saved client")
        .inventory()
        .await
        .expect("inventory");
    assert_eq!(
        listener.paths.try_recv().expect("first request"),
        format!("/v1/tenants/{slug}/cards/inventory")
    );
    assert!(listener.paths.try_recv().is_err());
    listener.shutdown().await;
}

/// A bare bearer resolves its own workspace once, even on simultaneous first use.
/// The mounted product handler must succeed for both human and Service credentials.
///
/// # Panics
/// Panics on a missing or duplicated discovery, wrong destination or extra work.
#[tokio::test]
async fn console_bearer_discovery() {
    use wyrd_testing::StatementCapture;

    let capture = StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let slug = server.pg_fixture().tenant_slug();
    let product = format!("/v1/tenants/{slug}/cards/inventory");
    let (_, human) = user(&server, "route-human", &["admin"]).await;
    let (_, machine) = service(&server, "route-machine", &["admin"]).await;
    let pool = server.pg_fixture().superuser_pool().expect("fixture pool");
    for size in [1, 50] {
        if size == 50 {
            let ids: Vec<_> = (0..49).map(|_| Uuid::now_v7()).collect();
            sqlx::query("INSERT INTO platform.tenants (data_tenant_id,slug,display_name,status)
                SELECT id, 'directory-' || id, 'Directory fixture', 'active' FROM unnest($1::uuid[]) AS id")
                .bind(&ids).execute(&pool).await.expect("populate directory");
        }
        for bearer in [&human, &machine] {
            let mut listener = TransportListener::observe(&server, Some((bearer, slug))).await;
            let auth = authentication_cost(&mut listener, bearer, capture).await;
            let origin = listener.origin.clone();
            let reads = concurrent_inventories(&origin, bearer);
            tokio::pin!(reads);
            tokio::select! {
                () = &mut reads => panic!("product completed before discovery"),
                reply = listener.responses.recv() => assert_eq!(reply, Some((StatusCode::OK,true,true,true))),
                () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("no identity response"),
            }
            let first = listener.paths.try_recv().expect("identity read");
            assert_eq!(first, "/auth/tenant");
            assert!(
                listener.paths.try_recv().is_err(),
                "duplicate lookup or early product"
            );
            let lookup = directory_statement(capture.take(), &auth)
                .expect("one directory lookup beyond authentication");
            listener.release.notify_one();
            reads.await;
            for _ in 0..3 {
                assert_eq!(listener.paths.try_recv().expect("product"), product);
            }
            assert!(
                listener.paths.try_recv().is_err(),
                "unexpected extra request"
            );
            assert_product_work(capture, &auth, 3);
            if size == 50 {
                assert_directory_plan(&server, &lookup).await;
            }
            listener.shutdown().await;
        }
    }
    server.shutdown().await.expect("server shuts down");
}

/// Warm authority first so a cold load cannot inflate the per-request allowance.
///
/// # Panics
/// Panics if the control misses the protected fallback or submits analytical work.
pub(crate) async fn authentication_cost(
    listener: &mut TransportListener,
    jwt: &str,
    capture: &wyrd_testing::StatementCapture,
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

/// Accept only the authentication prefix followed by one tenant directory read.
fn directory_statement(events: Vec<(String, String)>, auth: &[String]) -> Option<String> {
    let mut sql: Vec<_> = events.into_iter().map(|(_, sql)| sql).collect();
    let lookup = sql.pop()?;
    (sql == auth && lookup.contains("platform.tenants") && lookup.contains("data_tenant_id"))
        .then_some(lookup)
}

/// Compare concurrent reads with the authenticated miss, excluding inventory work.
fn product_work_matches(events: &[(String, String)], auth: &[String], count: usize) -> bool {
    let mut outside = Vec::new();
    let mut counts = 0;
    let mut recent = 0;
    for (scope, sql) in events {
        if sql.contains("platform.tenants") || sql.contains("resolve_tenant_by_slug") {
            return false;
        }
        if scope != "card_inventory_http" {
            outside.push(sql);
        } else if sql.contains("FROM wyrd.cards") {
            if sql.contains("GROUP BY kind") {
                counts += 1;
            } else if sql.contains("LIMIT") {
                recent += 1;
            } else {
                return false;
            }
        } else if !sql.starts_with("SELECT set_config('app.current_tenant'")
            && !matches!(sql.trim_end_matches(';'), "BEGIN" | "COMMIT")
        {
            return false;
        }
    }
    let mut expected = auth
        .iter()
        .cycle()
        .take(auth.len() * count)
        .collect::<Vec<_>>();
    expected.sort();
    outside.sort();
    counts == count && recent == count && outside == expected
}

/// Check warm requests for hidden directory work and unexpected Bifrost reads.
///
/// # Panics
/// Panics on extra work or missing inventory SQL.
fn assert_product_work(capture: &wyrd_testing::StatementCapture, auth: &[String], count: usize) {
    assert!(product_work_matches(&capture.take(), auth, count));
    assert_eq!(capture.take_submissions(), 0);
}

/// Exercise missing and unrelated extra statements against real SQLx events at both sizes.
///
/// # Panics
/// Panics when the observer misses or misclassifies an actual query.
#[tokio::test]
async fn console_directory_controls() {
    use tracing::Instrument as _;
    use wyrd_client::{WyrdClient, cards::Cards, environment::Environment};
    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let pool = server.pg_fixture().superuser_pool().expect("pool");
    let (_, jwt) = user(&server, "directory-control", &["admin"]).await;
    let mut listener = TransportListener::start(&server).await;
    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", listener.origin.as_str()),
        ("WYRD_ACCESS_TOKEN", &jwt),
    ]))
    .expect("client");
    let cards = Cards::connect_with(&client).await.expect("authenticated");
    cards.inventory().await.expect("warm the client route");
    capture.take();
    while listener.paths.try_recv().is_ok() {}
    for size in [1, 50] {
        for n in 1..size {
            server
                .seed_tenant(&format!("control-{n}"))
                .await
                .expect("workspace");
        }
        assert!(directory_statement(capture.take(), &[]).is_none());
        let span = tracing::info_span!("transport.lookup");
        let slug: String =
            sqlx::query_scalar("SELECT slug FROM platform.tenants WHERE data_tenant_id = $1")
                .bind(server.data_tenant_id().as_uuid())
                .fetch_one(&pool)
                .instrument(span.clone())
                .await
                .expect("lookup");
        assert_eq!(slug, server.pg_fixture().tenant_slug());
        let mut observed = capture.take();
        let lookup = directory_statement(observed.clone(), &[]).expect("one lookup");
        sqlx::query("SELECT current_database()")
            .execute(&pool)
            .instrument(span)
            .await
            .expect("extra work");
        observed.extend(capture.take());
        assert!(directory_statement(observed, &[]).is_none());

        let auth = authentication_cost(&mut listener, &jwt, capture).await;
        cards.inventory().await.expect("warm inventory");
        assert!(
            listener
                .paths
                .try_recv()
                .expect("inventory request")
                .ends_with("/cards/inventory")
        );
        assert!(listener.paths.try_recv().is_err(), "extra warm request");
        let mut events = capture.take();
        assert_eq!(capture.take_submissions(), 0);
        assert!(product_work_matches(&events, &auth, 1), "{events:?}");
        events.push(("transport.product".into(), lookup.clone()));
        assert!(!product_work_matches(&events, &auth, 1), "extra lookup");
        events.pop();
        events.retain(|(scope, _)| scope != "card_inventory_http");
        assert!(!product_work_matches(&events, &auth, 1), "missing handler");
        if size == 50 {
            assert_directory_plan(&server, &lookup).await;
        }
    }
    listener.shutdown().await;
    server.shutdown().await.expect("shutdown");
}

/// Explain the captured directory lookup with selective data in a rolled-back transaction.
///
/// # Panics
/// Panics on a scan, sort, or a plan unrelated to the authenticated tenant.
async fn assert_directory_plan(server: &WyrdTestServer, lookup: &str) {
    let pool = server.pg_fixture().superuser_pool().expect("fixture pool");
    let mut tx = pool.begin().await.expect("plan transaction");
    let ids: Vec<_> = (0..5000).map(|_| Uuid::now_v7()).collect();
    sqlx::query(
        "INSERT INTO platform.tenants (data_tenant_id,slug,display_name,status)
        SELECT id, 'plan-' || id, 'Plan fixture', 'active' FROM unnest($1::uuid[]) AS id",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await
    .expect("seed directory");
    sqlx::query("ANALYZE platform.tenants")
        .execute(&mut *tx)
        .await
        .expect("statistics");
    // The captured SQL is a server statement template. Its tenant remains a bound value.
    let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!("EXPLAIN {lookup}")))
        .bind(server.data_tenant_id().as_uuid())
        .fetch_all(&mut *tx)
        .await
        .expect("plan")
        .join("\n");
    tx.rollback().await.expect("drop plan fixture");
    assert!(
        plan.lines().any(|line| line.contains("Index Cond:")
            && line.contains("data_tenant_id")
            && line.contains(&server.data_tenant_id().as_uuid().to_string()))
            && !plan.contains("Seq Scan")
            && !plan.contains("Sort"),
        "{plan}"
    );
}

/// Observe a real query at dispatch even if its consumer never drains the body,
/// and hold a warm scoped query to zero PostgreSQL work.
///
/// On a bound server whose notification listeners are connected, the cold
/// query discovers the route, loads the caller's authority and reads the
/// table's catalog cut. Once a query of the same table is served from
/// memory, authentication is measured on its own through the authenticated
/// miss. The next query through the public listener, captured through its
/// terminal frame, repeats only that authentication cost, issues no
/// route-selection or catalog statement, and submits exactly once.
///
/// # Panics
/// Panics when the scoped observer misses a submission or double-counts it,
/// the cold query's catalog read is not observed, the caches do not warm
/// within the bound, or the measured query issues a statement.
#[tokio::test]
async fn console_transport_controls() {
    use wyrd_client::{Bifrost, WyrdClient, environment::Environment};
    use wyrd_spec::vala::api::BifrostQueryRequest;

    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_bound().await.expect("server");
    let mut listener = TransportListener::start(&server).await;
    let (_, jwt) = user(&server, "transport-control", &["admin"]).await;
    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", listener.origin.as_str()),
        ("WYRD_ACCESS_TOKEN", &jwt),
    ]))
    .expect("client");
    let reader = Bifrost::query_only(&client);
    let request = BifrostQueryRequest {
        sql: "SELECT COUNT(*) AS n FROM bifrost.verification.executions".to_owned(),
        params: Vec::new(),
        deadline_ms: Some(30000),
        profile: false,
        row_limit: None,
    };
    assert_eq!(capture.take_submissions(), 0);
    capture.take();
    // One query drained to its terminal frame, its row checked, returning the
    // statements it issued and its submissions.
    let query = async || {
        let mut stream = reader.query(&request).await.expect("control query");
        let rows = stream
            .next_batch()
            .await
            .expect("batch")
            .expect("control row");
        let column = rows
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("integer");
        assert_eq!(column.values().as_ref(), &[0]);
        assert!(stream.next_batch().await.expect("terminal").is_none());
        (capture.take(), capture.take_submissions())
    };
    let (cold, submitted) = query().await;
    assert_eq!(submitted, 1);
    assert!(
        cold.iter()
            .any(|(_, sql)| sql.contains("oracle_read_table_cut")),
        "the cold query's catalog read is observed: {cold:?}"
    );
    // The listeners connect after the server binds; until they do, Oracle
    // reads the cut each time. Warm until one query is served from memory.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let (statements, submitted) = query().await;
        assert_eq!(submitted, 1);
        if statements.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the caches never warmed: {statements:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Authentication is accounted for on its own: the authenticated miss
    // pays exactly what verifying this bearer costs, and the measured query
    // may repeat only that prefix before routing and Oracle work.
    while listener.paths.try_recv().is_ok() {}
    let authentication = authentication_cost(&mut listener, &jwt, capture).await;
    let (statements, submitted) = query().await;
    let statements: Vec<String> = statements.into_iter().map(|(_, sql)| sql).collect();
    let (authenticated, work) = statements.split_at(authentication.len().min(statements.len()));
    assert_eq!(
        authenticated,
        authentication.as_slice(),
        "the query authenticates as the authenticated miss does"
    );
    assert!(
        work.is_empty(),
        "a warm query adds no routing or catalog statement: {work:?}"
    );
    assert_eq!(submitted, 1, "the warm query submits exactly once");
    for _ in 0..2 {
        drop(reader.query(&request).await.expect("query before drop"));
    }
    assert_eq!(capture.take_submissions(), 2);
    assert_eq!(capture.take_submissions(), 0);
    listener.shutdown().await;
    server.shutdown().await.expect("server shuts down");
}

/// Cold authority waits on the tenant directory only for a caller that needs
/// the route.
///
/// On a fresh server a signed-in User's first gateway call, which names no
/// route, loads the tenant's authority and reads no directory row. A first
/// MCP Card listing, which mints no URL, also reads no directory row and
/// leaves the route unbound. Three simultaneous first scoped reads then bind
/// the route through one shared directory read, and a warm scoped read
/// repeats only the measured authentication cost and the inventory handler's
/// work, with no routing statement and no Bifrost submission.
///
/// # Panics
/// Panics when the gateway call or the MCP listing reads the directory or
/// binds the route, the first scoped reads issue other than one directory
/// read, or the warm read issues routing work.
#[tokio::test]
async fn console_cold_authority_routes_only_its_consumers() {
    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let tenant = server.data_tenant_id();
    let slug = server.pg_fixture().tenant_slug();
    let (_, jwt) = user(&server, "cold-route", &["admin"]).await;
    let authority = &server.state().auth.authority;
    assert!(authority.cached(tenant).is_none(), "authority starts cold");
    assert!(
        authority.bound_route(tenant).is_none(),
        "route starts unbound"
    );
    let mut listener = TransportListener::start(&server).await;
    let client = reqwest::Client::new();
    capture.take();

    let models = client
        .get(format!("{}/v1/models", listener.origin))
        .bearer_auth(&jwt)
        .send()
        .await
        .expect("gateway call");
    assert_eq!(models.status(), StatusCode::OK);
    let gateway = capture.take();
    assert!(
        gateway
            .iter()
            .any(|(_, sql)| sql.contains("auth_authorization_revisions")),
        "the cold gateway call loads authority: {gateway:?}"
    );
    assert!(
        !gateway
            .iter()
            .any(|(_, sql)| sql.contains("platform.tenants")),
        "the gateway call reads no directory row: {gateway:?}"
    );
    assert!(
        authority.bound_route(tenant).is_none(),
        "no route was bound"
    );

    let version = "2026-07-28";
    let listing = client
        .post(format!("{}/mcp", listener.origin))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", version)
        .header("mcp-method", "tools/call")
        .header("mcp-name", "cards.list")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "cards.list",
                "arguments": { "kind": "Verifier" },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": version,
                    "io.modelcontextprotocol/clientInfo": {"name": "cold-route", "version": "1"},
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            },
        }))
        .send()
        .await
        .expect("MCP listing");
    assert_eq!(listing.status(), StatusCode::OK);
    let text = listing.text().await.expect("MCP answer reads");
    let answer: Value = serde_json::from_str(
        text.lines()
            .find_map(|line| line.strip_prefix("data:"))
            .unwrap_or(&text)
            .trim(),
    )
    .expect("JSON-RPC answer");
    assert!(
        answer["error"].is_null() && answer["result"]["isError"] != true,
        "the MCP listing succeeds: {answer}"
    );
    let mcp = capture.take();
    assert!(
        !mcp.iter().any(|(_, sql)| sql.contains("platform.tenants")),
        "an MCP call that mints no URL reads no directory row: {mcp:?}"
    );
    assert!(
        authority.bound_route(tenant).is_none(),
        "the MCP listing bound no route"
    );

    let scoped = format!("{}/v1/tenants/{slug}/cards/inventory", listener.origin);
    let read = || async {
        let response = client
            .get(&scoped)
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .send()
            .await
            .expect("scoped read");
        assert_eq!(response.status(), StatusCode::OK);
    };
    tokio::join!(read(), read(), read());
    let first = capture.take();
    assert_eq!(
        first
            .iter()
            .filter(|(_, sql)| sql.contains("platform.tenants"))
            .count(),
        1,
        "simultaneous first scoped reads share one directory read: {first:?}"
    );
    assert_eq!(
        authority
            .bound_route(tenant)
            .as_ref()
            .map(wyrd_spec::ids::TenantSlug::as_str),
        Some(slug)
    );

    while listener.paths.try_recv().is_ok() {}
    let auth = authentication_cost(&mut listener, &jwt, capture).await;
    read().await;
    assert_product_work(capture, &auth, 1);
    listener.shutdown().await;
    server.shutdown().await.expect("server shuts down");
}

/// A refresh whose tenant route cannot be resolved rotates nothing.
///
/// A local User signs in through the CLI device login. A replica with a
/// cold authority then refreshes while the tenant directory read finds no
/// entry, which refuses the refresh after the rotation runs but before it
/// commits. Once the directory answers, the same refresh token rotates once
/// and names the tenant, and replaying it afterwards is refused.
///
/// # Panics
/// Panics when the refused refresh spends the token or the retry does not
/// rotate it.
#[tokio::test(flavor = "multi_thread")]
async fn console_refresh_resolves_its_route_before_rotating() {
    use wyrd_testing::human_login::{FIXTURE_TENANT_SLUG, HUMAN_PUBLIC_ORIGIN, HumanSso};

    let server = WyrdTestServer::builder()
        .with_public_url_for_test(HUMAN_PUBLIC_ORIGIN)
        .start_bound()
        .await
        .expect("server");
    let admin = server
        .bootstrap_service("refresh-admin", &["admin"])
        .await
        .expect("admin bootstraps");
    let admin = server
        .exchange_api_key(admin.api_key().expect("admin key"))
        .await
        .expect("admin key exchanges");
    let password = "refresh harbor lantern";
    let created = server
        .oneshot_authenticated(
            &admin,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/{FIXTURE_TENANT_SLUG}/principals/users"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&wyrd_spec::auth::CreateUserRequest {
                        username: "refresher".to_owned(),
                        password: wyrd_spec::auth::SecretBearer::new(password.to_owned()),
                        assignments: vec![wyrd_spec::auth::ScopedRoleAssignment::tenant("viewer")],
                    })
                    .expect("request serializes"),
                ))
                .expect("request builds"),
        )
        .await
        .expect("user creation answers");
    assert_eq!(created.status(), StatusCode::CREATED);
    let grant = HumanSso::new(server.base_url().expect("bound server has a URL"))
        .local_cli_login(FIXTURE_TENANT_SLUG, "refresher", password)
        .await;
    let original = grant
        .refresh_token
        .expect("a human login carries a refresh token");
    let replica = server
        .start_replica(WyrdTestServer::builder())
        .await
        .expect("replica starts");
    let refresh = |token: String| {
        let replica = &replica;
        async move {
            let response = replica
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/auth/token")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(format!(
                            "grant_type=refresh_token&client_id=wyrd-cli&refresh_token={token}"
                        )))
                        .expect("request builds"),
                )
                .await
                .expect("token endpoint answers");
            let status = response.status();
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body collects");
            (
                status,
                serde_json::from_slice::<Value>(&body).expect("JSON body"),
            )
        }
    };
    // The outage hides the tenant from the operator login's directory read
    // only. Credential admission runs as a definer function under the app
    // login, so the refresh is still admitted and fails at its route lookup.
    let outage = |statement: &'static str| {
        let server = &server;
        async move {
            sqlx::query(statement)
                .execute(
                    &server
                        .pg_fixture()
                        .superuser_pool()
                        .expect("superuser pool"),
                )
                .await
                .expect("directory outage changes");
        }
    };

    outage(
        "CREATE POLICY route_outage ON platform.tenants AS RESTRICTIVE \
         USING (session_user <> 'wyrd_platform')",
    )
    .await;
    let (status, refused) = refresh(original.expose().to_owned()).await;
    outage("DROP POLICY route_outage ON platform.tenants").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(
        refused["code"], "WYRD_PERMISSION_401_UNAUTHENTICATED",
        "the route lookup refuses, not the rotation: {refused}"
    );

    let (status, rotated) = refresh(original.expose().to_owned()).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["tenant"], FIXTURE_TENANT_SLUG);
    let successor = rotated["refresh_token"].as_str().expect("rotated token");
    assert_ne!(successor, original.expose(), "the retry rotates the token");

    let (status, replayed) = refresh(original.expose().to_owned()).await;
    assert_ne!(status, StatusCode::OK, "{replayed}");

    replica.shutdown().await.expect("replica shuts down");
    server.shutdown().await.expect("server shuts down");
}

/// An exchanged key supplies its own route without a separate identity read.
///
/// # Panics
/// Panics if the credential exchange and product calls are not the only requests.
#[tokio::test]
async fn console_machine_grant() {
    use secrecy::ExposeSecret as _;
    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let machine = server
        .bootstrap_service("transport-grant", &["admin"])
        .await
        .expect("machine");
    let mut listener = TransportListener::start(&server).await;
    let key = machine.api_key().expect("key").expose_secret();
    let response = reqwest::Client::new()
        .post(format!("{}/auth/token", listener.origin))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", key),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("key exchange");
    assert_eq!(response.status(), StatusCode::OK);
    let grant: wyrd_spec::auth::TokenResponse = response.json().await.expect("typed grant");
    assert!(grant.refresh_token.is_none());
    assert_eq!(
        serde_json::to_value(&grant).expect("wire grant")["tenant"],
        server.pg_fixture().tenant_slug()
    );
    assert_eq!(
        listener.paths.try_recv().expect("control grant"),
        "/auth/token"
    );
    let jwt = grant.access_token.expose();
    let auth = authentication_cost(&mut listener, jwt, capture).await;
    concurrent_inventories(
        &listener.origin,
        machine.api_key().expect("key").expose_secret(),
    )
    .await;
    let product = format!(
        "/v1/tenants/{}/cards/inventory",
        server.pg_fixture().tenant_slug()
    );
    assert_eq!(listener.paths.try_recv().expect("exchange"), "/auth/token");
    for _ in 0..3 {
        assert_eq!(listener.paths.try_recv().expect("product"), product);
    }
    assert!(listener.paths.try_recv().is_err(), "unnecessary discovery");
    assert_product_work(capture, &auth, 3);
    listener.shutdown().await;
    server.shutdown().await.expect("server shuts down");
}

/// A fresh client holding only a restricted Bifrost bearer discovers its
/// route once and stays within that bearer's authority.
///
/// Service B obtains a Bifrost-audience token acting for Service A, whose
/// only grant reads the `bifrost.traces` schema. A new client holding just
/// that bearer, with no tenant and no scoped URL, sends exactly one
/// authenticated `/auth/tenant` before its first query; the reply is exactly
/// the route key and `no-store`. The query answers the empty spans count,
/// a repeated query discovers nothing, and a Cards read with the same
/// bearer stays refused through the transport's one replay, with no exchange
/// or rediscovery.
///
/// # Panics
/// Panics on a missing, repeated or premature discovery, a reply that is not
/// exactly the private route key, a wrong query result, or an accepted
/// non-Bifrost read.
#[tokio::test]
async fn console_restricted_bifrost_bearer() {
    use wyrd_client::{Bifrost, WyrdClient, cards::Cards, config::ClientConfig};
    use wyrd_spec::vala::api::BifrostQueryRequest;

    let server = WyrdTestServer::start_bound().await.expect("server");
    let tenant = server.data_tenant_id();
    let slug = server.pg_fixture().tenant_slug();
    server
        .ensure_traces_spans_table_for_test(tenant)
        .await
        .expect("spans table");
    let traces_read = wyrd_runtime::Permission {
        resource: wyrd_runtime::Resource::BifrostQuery,
        action: wyrd_runtime::Action::Read,
        scope: wyrd_runtime::PermissionScope::Bifrost(
            wyrd_runtime::BifrostPermissionScope::Schema(wyrd_runtime::BifrostSchemaScope {
                catalog: "bifrost".to_owned(),
                schema: "traces".to_owned(),
            }),
        ),
    };
    server
        .seed_role("restricted_traces", std::slice::from_ref(&traces_read))
        .await
        .expect("role seeds");
    let a = server
        .bootstrap_service("restricted-a", &["restricted_traces"])
        .await
        .expect("A bootstraps");
    let b = server
        .bootstrap_service("restricted-b", &["restricted_traces"])
        .await
        .expect("B bootstraps");
    let a_token = server
        .exchange_api_key(a.api_key().expect("A key"))
        .await
        .expect("A exchanges");
    let actor = WyrdClient::with_config(ClientConfig {
        http: wyrd_client::transport::HttpConfig {
            base_url: server.base_url().expect("bound URL").to_owned(),
            ..wyrd_client::transport::HttpConfig::default()
        },
        credential: Some(b.api_key().expect("B key").clone()),
        ..ClientConfig::default()
    })
    .expect("B client")
    .for_workload(
        b.card_ref()
            .and_then(|card| card.uid.clone())
            .expect("B fixture root"),
    );
    let delegated = actor
        .on_behalf_of(
            SecretString::from(a_token),
            wyrd_spec::auth::TokenAudience::Bifrost,
        )
        .await
        .expect("B acts for A");
    let bearer = delegated.auth().bearer().await.expect("bearer");
    let bearer = bearer.expose().to_owned();

    let mut listener = TransportListener::observe(&server, Some((&bearer, slug))).await;
    let client = WyrdClient::with_config(ClientConfig {
        http: wyrd_client::transport::HttpConfig {
            base_url: listener.origin.clone(),
            ..wyrd_client::transport::HttpConfig::default()
        },
        credential: Some(SecretString::from(bearer.clone())),
        ..ClientConfig::default()
    })
    .expect("restricted client");
    let request = BifrostQueryRequest {
        sql: "SELECT COUNT(*) AS n FROM bifrost.traces.spans".to_owned(),
        params: Vec::new(),
        deadline_ms: Some(30000),
        profile: false,
        row_limit: None,
    };
    let count = async || {
        let mut stream = Bifrost::query_only(&client)
            .query(&request)
            .await
            .expect("the permitted query");
        let rows = stream
            .next_batch()
            .await
            .expect("batch")
            .expect("count row");
        let counted = rows
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("integer")
            .value(0);
        assert!(stream.next_batch().await.expect("terminal").is_none());
        counted
    };
    let first = count();
    tokio::pin!(first);
    tokio::select! {
        _ = &mut first => panic!("the query completed before discovery"),
        reply = listener.responses.recv() => {
            assert_eq!(reply, Some((StatusCode::OK, true, true, true)));
        }
        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("no discovery"),
    }
    assert_eq!(
        listener.paths.try_recv().expect("discovery"),
        "/auth/tenant"
    );
    assert!(
        listener.paths.try_recv().is_err(),
        "early or repeated request"
    );
    listener.release.notify_one();
    assert_eq!(first.await, 0, "the empty spans table counts zero");
    let query = format!("/v1/tenants/{slug}/query");
    assert_eq!(
        listener.paths.try_recv().expect("query"),
        query,
        "the query is scoped to the discovered route"
    );
    assert_eq!(count().await, 0);
    assert_eq!(
        listener.paths.try_recv().expect("repeated query"),
        query,
        "no further discovery"
    );

    let refused = Cards::connect_with(&client)
        .await
        .expect("cards handle")
        .inventory()
        .await
        .expect_err("a Bifrost bearer cannot read Cards");
    assert!(refused.code().starts_with("WYRD_AUTH_401"), "{refused:?}");
    // The transport's one replay after a refusal reuses the same bearer:
    // nothing is exchanged and the route is not rediscovered.
    for attempt in ["cards read", "cards replay"] {
        assert_eq!(
            listener.paths.try_recv().expect(attempt),
            format!("/v1/tenants/{slug}/cards/inventory")
        );
    }
    let extra = listener.paths.try_recv();
    assert!(extra.is_err(), "no exchange or rediscovery: {extra:?}");
    assert!(
        listener.responses.try_recv().is_err(),
        "one discovery reply"
    );
    listener.shutdown().await;
    server.shutdown().await.expect("server shuts down");
}

/// Failed discovery cannot send a product request or try an alternative tenant.
///
/// # Panics
/// Panics if the client tries a guessed path or a fallback after refusal.
#[tokio::test]
async fn console_rejects_undiscoverable_bearer() {
    use wyrd_client::{WyrdClient, cards::Cards, environment::Environment};
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let mut listener = TransportListener::observe(
        &server,
        Some(("not-an-issued-token", server.pg_fixture().tenant_slug())),
    )
    .await;
    listener.release.notify_one();
    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", listener.origin.as_str()),
        ("WYRD_ACCESS_TOKEN", "not-an-issued-token"),
    ]))
    .expect("client");
    if let Ok(cards) = Cards::connect_with(&client).await {
        assert!(cards.inventory().await.is_err());
    }
    assert_eq!(
        listener
            .responses
            .try_recv()
            .expect("authentication refusal"),
        (StatusCode::UNAUTHORIZED, true, false, true)
    );
    let first = listener
        .paths
        .try_recv()
        .expect("authenticated identity request");
    assert_eq!(first, "/auth/tenant");
    assert!(listener.paths.try_recv().is_err(), "fallback after denial");
    listener.shutdown().await;
    server.shutdown().await.expect("server shuts down");
}

/// A supplied route key is sufficient, and an incorrect key cannot select another workspace.
///
/// The first scoped read binds the route with one directory statement; a
/// repeated read adds none.
///
/// # Panics
/// Panics on extra discovery, a successful conflicting request or a misrouted read.
#[tokio::test]
async fn console_known_workspace() {
    use wyrd_client::{WyrdClient, cards::Cards, environment::Environment};
    let capture = wyrd_testing::StatementCapture::installed(&[
        "transport.lookup",
        "transport.product",
        "card_inventory_http",
    ]);
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let slug = server.pg_fixture().tenant_slug();
    let (_, jwt) = user(&server, "known", &["admin"]).await;
    let mut listener = TransportListener::start(&server).await;
    let auth = authentication_cost(&mut listener, &jwt, capture).await;
    let read = async |key: &str| {
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", listener.origin.as_str()),
            ("WYRD_ACCESS_TOKEN", jwt.as_str()),
            ("WYRD_TENANT", key),
        ]))?;
        Cards::connect_with(&client).await?.inventory().await
    };
    read(slug).await.expect("known route");
    assert_eq!(
        listener.paths.try_recv().expect("product"),
        format!("/v1/tenants/{slug}/cards/inventory")
    );
    assert!(listener.paths.try_recv().is_err());
    // The first scoped read binds the route with one directory statement;
    // every other statement is the authenticated product work.
    let mut first = capture.take();
    let binding = first
        .iter()
        .position(|(_, sql)| sql.contains("platform.tenants"))
        .expect("the first scoped read binds its route");
    first.remove(binding);
    assert!(product_work_matches(&first, &auth, 1), "{first:?}");
    assert_eq!(capture.take_submissions(), 0);
    read(slug).await.expect("warm known route");
    assert_eq!(
        listener.paths.try_recv().expect("warm product"),
        format!("/v1/tenants/{slug}/cards/inventory")
    );
    assert_product_work(capture, &auth, 1);
    server.seed_tenant("other-route").await.expect("other");
    assert!(read("other-route").await.is_err());
    if let Ok(path) = listener.paths.try_recv() {
        assert_eq!(path, "/v1/tenants/other-route/cards/inventory");
        assert!(
            listener.paths.try_recv().is_err(),
            "fallback after mismatch"
        );
    }
    listener.shutdown().await;
    server.shutdown().await.expect("shutdown");
}

/// Distinct principals on the same host cannot inherit each other's resolution.
/// The original credential on a second origin must resolve again.
///
/// # Panics
/// Panics if the new credential or origin reuses a stale route.
#[tokio::test]
async fn console_changed_workspace() {
    let server = WyrdTestServer::start_in_process().await.expect("server");
    let slug = server.pg_fixture().tenant_slug();
    let (_, first) = user(&server, "initial", &["admin"]).await;
    let other = format!("workspace-{}", Uuid::now_v7().simple());
    let id = server.seed_tenant(&other).await.expect("second tenant");
    let service = server
        .bootstrap_service_in_tenant(id, "replacement", &["admin"])
        .await
        .expect("service");
    let second = server
        .exchange_api_key(service.api_key().expect("key"))
        .await
        .expect("token");
    let mut one = TransportListener::start(&server).await;
    let mut two = TransportListener::start(&server).await;
    for (listener, token, workspace) in [(&mut one, &first, slug), (&mut two, &first, slug)] {
        concurrent_inventories(&listener.origin, token).await;
        let lookup = listener.paths.try_recv().expect("lookup at new origin");
        assert_eq!(lookup, "/auth/tenant");
        for _ in 0..3 {
            assert_eq!(
                listener.paths.try_recv().expect("first credential"),
                format!("/v1/tenants/{workspace}/cards/inventory")
            );
        }
        concurrent_inventories(&listener.origin, &second).await;
        assert_eq!(listener.paths.try_recv().expect("new credential"), lookup);
        for _ in 0..3 {
            assert_eq!(
                listener.paths.try_recv().expect("replacement"),
                format!("/v1/tenants/{other}/cards/inventory")
            );
        }
        assert!(listener.paths.try_recv().is_err());
    }
    one.shutdown().await;
    two.shutdown().await;
    server.shutdown().await.expect("shutdown");
}

/// Proves `AuthorityCache::verify_current` and `StreamAuthority::revalidate`
/// against real PostgreSQL reject superseded snapshots after revision
/// advancement, reload cleanly on unknown invalidation, and fail closed with
/// `AuthorizationUnavailable` without fabricating a newer confirmation instant
/// when PostgreSQL is unreachable.
///
/// # Panics
///
/// Panics if PostgreSQL supersession, reload, or outage fail-closed invariants
/// are violated.
#[tokio::test]
async fn authority_cache_pg_supersession_and_outage_fail_closed() {
    use wyrd_auth::authority::{AuthorityCache, StreamAuthority};

    let server = WyrdTestServer::start_in_process().await.expect("server");
    let tenant = server.data_tenant_id();
    let (_, admin_jwt) = user(&server, "pg-auth-admin", &["admin"]).await;
    let (user_id, _) = user(&server, "pg-auth-supersession", &["viewer"]).await;
    let principal_id = wyrd_spec::auth::PrincipalId::new(user_id);
    let pg = server.state().postgres.wyrd().clone();
    let cache = std::sync::Arc::new(AuthorityCache::default());

    let loaded = cache
        .acquire(&pg, tenant)
        .await
        .expect("initial authority loads from Postgres");
    let grants = loaded
        .account(principal_id)
        .expect("seeded viewer account is live")
        .grants
        .clone();
    let mut principal = wyrd_runtime::Principal::new(
        principal_id,
        wyrd_runtime::PrincipalKind::User,
        tenant,
        wyrd_runtime::permission::PermissionSet::default(),
    );
    principal.effective_permissions = wyrd_runtime::permission::EffectivePermissions::new(grants);

    let (admitted, _epoch, confirmed_at) = cache
        .verify_current(&pg, &principal, &[])
        .await
        .expect("initial verify_current succeeds");
    let rev_before = admitted.revision();

    // Unknown invalidation (malformed notify advances generation) reloads
    // cleanly from Postgres when the account is unchanged.
    cache.notify("unknown-invalidation");
    let (reloaded, _, _) = cache
        .verify_current(&pg, &principal, &[])
        .await
        .expect("unchanged account succeeds across unknown invalidation");
    assert_eq!(reloaded.revision(), rev_before);

    // Mutate the user's authority through the real access-binding route (which
    // commits the new role and bumps PostgreSQL's authority revision), notify
    // cache of the newer revision, and verify verify_current and
    // StreamAuthority::revalidate reject the superseded snapshot.
    let mut stream_auth = StreamAuthority::admit(
        std::sync::Arc::clone(&cache),
        pg.clone(),
        principal.clone(),
        Vec::new(),
    )
    .await
    .expect("stream authority admits");
    let (status, body) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        Some(binding(user_id, "user", "editor")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "binding mutation: {body}");
    cache.observe(tenant, rev_before + 1);

    let err = cache
        .verify_current(&pg, &principal, &[])
        .await
        .expect_err("superseded snapshot must not authorize modified user");
    assert_eq!(err.status(), 401);
    assert!(!stream_auth.revalidate_fast());
    let reval_err = stream_auth
        .revalidate()
        .await
        .expect_err("StreamAuthority::revalidate must reject modified user");
    assert_eq!(reval_err.status(), 401);

    // Outage fail-closed: an unreachable Postgres pool after invalidation fails
    // with 503 AuthorizationUnavailable and does not advance the cache entry's
    // stored confirmation timestamp.
    let before_outage_confirmed = cache.confirmed_at(tenant);
    assert!(
        before_outage_confirmed.is_some(),
        "tenant must have a recorded confirmation timestamp before outage"
    );
    let broken_pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(50))
        .connect_lazy("postgres://postgres:postgres@127.0.0.1:1/wyrd_unreachable")
        .expect("lazy unreachable pool");
    let broken_pg = wyrd_sql::WyrdPostgres::from_pools(broken_pool, None);
    cache.notify("outage-invalidation");
    let outage = cache
        .verify_current(&broken_pg, &principal, &[])
        .await
        .expect_err("unreachable Postgres must fail closed");
    assert_eq!(outage.status(), 503);
    assert_eq!(
        cache.confirmed_at(tenant),
        before_outage_confirmed,
        "failed refresh must not manufacture a newer confirmation timestamp"
    );
    assert!(confirmed_at.elapsed() < std::time::Duration::from_secs(30));

    server.shutdown().await.expect("shutdown");
}
