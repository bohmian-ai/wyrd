//! Principal discovery and scoped access administration through the
//! authenticated HTTP surface.
//!
//! Drives `GET /v1/principals`, `GET /v1/principals/{id}/access`, and
//! `POST /v1/access/bindings` / `DELETE /v1/access/bindings/{id}` against the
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
        &format!("/v1/principals/{principal}/access"),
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
        "/v1/access/bindings",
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
        "/v1/access/bindings",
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
        "/v1/access/bindings/{}",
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
            "/v1/access/bindings",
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
            "/v1/access/bindings/{}",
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
            "/v1/access/bindings",
            Some(binding(target, "service", "editor")),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));
        let (status, body) = call(
            &server,
            jwt,
            Method::DELETE,
            &format!("/v1/access/bindings/{workload}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    let (status, body) = call(&server, &editor_jwt, Method::GET, "/v1/principals").await;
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
            "/v1/principals",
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
        "/v1/principals?name=prov-escalation",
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
        "/v1/principals",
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
        "/v1/principals",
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
        &format!("/v1/cards/by-uid/Service/{deleted}"),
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
            "/v1/access/bindings",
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
            "/v1/principals",
            Some(json!({ "name": name, "assignments": [{ "role": "viewer", "scope": scope }] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}: {problem}");
        let (_, page) = call(
            &server,
            &admin_jwt,
            Method::GET,
            &format!("/v1/principals?name={name}"),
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
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/access/bindings",
            Some(grant(scope)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{case}: {body}");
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
        let uri = format!("/v1/principals/{id}/access");
        let (status, body) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_AUTH_404_PRINCIPAL_NOT_FOUND"));
        let (status, body) = send(
            &server,
            &admin_jwt,
            Method::POST,
            "/v1/access/bindings",
            Some(binding(id, "service", "viewer")),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}: {body}");
        assert_eq!(body["code"], json!("WYRD_AUTH_404_PRINCIPAL_NOT_FOUND"));
    }

    let (status, page) = call(&server, &admin_jwt, Method::GET, "/v1/principals?limit=200").await;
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
        "/v1/principals/not-a-uuid/access",
        "/v1/principals?limit=0",
        "/v1/principals?limit=201",
        "/v1/principals?kind=tenant_admin",
        "/v1/principals?colour=blue",
    ] {
        let (status, body) = call(&server, &admin_jwt, Method::GET, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"), "{uri}");
    }
    let (status, body) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/access/bindings",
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
        "/v1/principals?email=pr-person@test.wyrd",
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
        "/v1/principals?name=pr-second",
    )
    .await;
    assert_eq!(
        by_name["principals"][0]["principal_id"],
        json!(second.to_string())
    );
    assert_eq!(by_name["principals"][0]["kind"], json!("service"));

    let mut seen = Vec::new();
    let mut uri = "/v1/principals?kind=service&limit=1".to_owned();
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
            Some(next) => uri = format!("/v1/principals?kind=service&limit=1&after={next}"),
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
        "/v1/access/roles/rd_reader",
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
        "/v1/principals/users",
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
        "/v1/access/bindings",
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
        "/v1/principals?email=rd-named@test.wyrd",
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
        "/v1/principals?name=rd-local",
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
        "/v1/principals?name=rd-service",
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
    let mut uri = "/v1/principals?role=rd_reader&limit=1".to_owned();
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
            Some(next) => uri = format!("/v1/principals?role=rd_reader&limit=1&after={next}"),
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
        "/v1/principals?role=rd_reader&kind=service",
    )
    .await;
    assert_eq!(page["counts"], json!({ "active": 1, "suspended": 0 }));
    let (status, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/principals?role=rd-none",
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
    let (status, roles) = call(&server, &admin_jwt, Method::GET, "/v1/access/roles").await;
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
        "/v1/access/roles/rd_reader",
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
            &format!("/v1/access/roles/{role}"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{role}: {refused}");
        assert_eq!(refused["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }
    let (_, roles) = call(&server, &admin_jwt, Method::GET, "/v1/access/roles").await;
    assert_eq!(
        listed(&roles, "viewer")["description"],
        json!("Read Cards, executions, artifacts and tables"),
        "a built-in description is unchanged"
    );
    assert_eq!(listed(&roles, "rd_reader")["description"], Value::Null);

    // 4. Another tenant contributes no rows, names or counts.
    let (_, everyone) = call(&server, &admin_jwt, Method::GET, "/v1/principals?limit=200").await;
    let text = everyone.to_string();
    assert!(!text.contains(&stranger.to_string()) && !text.contains("Stranger Name"));
    let viewers = listed(&roles, "viewer")["member_count"]
        .as_u64()
        .expect("count");
    let (_, page) = call(
        &server,
        &admin_jwt,
        Method::GET,
        "/v1/principals?role=viewer",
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
    let (status, refused) = call(&server, &viewer_jwt, Method::GET, "/v1/principals").await;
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

/// Register a Prompt, then an Agent `name` at 1.0.0 referencing it, as
/// `jwt` and return the Agent's UID.
///
/// # Panics
/// Panics when the registration is refused or returns no UID.
pub(crate) async fn register_agent(server: &WyrdTestServer, jwt: &str, name: &str) -> CardUid {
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

/// Register `submissions` in one request as `jwt` and return each outcome's
/// UID in submission order.
///
/// # Panics
/// Panics when the registration is refused or an outcome carries no UID.
async fn register(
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
                .uri("/v1/cards")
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

/// Every assignable principal id the tenant lists.
///
/// # Panics
/// Panics when the listing fails.
async fn listed_ids(server: &WyrdTestServer, jwt: &str) -> Vec<String> {
    let (status, page) = call(server, jwt, Method::GET, "/v1/principals?limit=200").await;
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
        "/v1/principals",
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
        "/v1/principals?name=sa-automation",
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
        "/v1/principals",
        Some(create("sa-runtime-denied", Some(family.clone()))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], json!("WYRD_PERMISSION_403_DENIED_RBAC"));

    let (status, created) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/principals",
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
        "/v1/principals",
        Some(create("checkout-runtime-2", Some(family.clone()))),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(
        problem["code"],
        json!("WYRD_AUTH_409_WORKLOAD_BINDING_CONFLICT")
    );
    let restriction_uri = |id: &str| format!("/v1/principals/{id}/workload-restriction");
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
        &format!("/v1/principals/{runtime}/credentials"),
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
        "/v1/principals",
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
                    .uri("/v1/cards")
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

    let (status, rootless) = call(&server, &admin_jwt, Method::GET, "/v1/principals").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "rootless Card operations still work: {rootless}"
    );
    let selected = |root: &CardUid| {
        Request::builder()
            .method(Method::GET)
            .uri("/v1/principals")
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
        "/v1/principals",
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
        &format!("/v1/principals/{runtime}/workload-restriction"),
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
        "/v1/principals?name=so-agent-runtime",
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
        "/v1/principals?name=so-checkout-runtime",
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
        call(&replica, &target_jwt, Method::GET, "/v1/access/bindings")
            .await
            .0
    };
    assert_eq!(administers().await, StatusCode::FORBIDDEN);

    let (status, granted) = send(
        &server,
        &admin_jwt,
        Method::POST,
        "/v1/access/bindings",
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
        "/v1/access/bindings/{}",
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
/// by id with only an id and a label, resolves already-referenced ids beyond
/// the first page in one batch, and never names a deleted, tenant
/// administrator, or foreign principal.
///
/// # Panics
/// Panics when the server fails to start, a fixture fails, or a page differs.
#[tokio::test(flavor = "current_thread")]
async fn principal_choices_page_and_resolve_referenced_ids() {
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
    let mut uri = "/v1/principals/choices?limit=200".to_owned();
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
            assert_eq!(fields, ["label", "principal_id"], "{choice}");
            listed.push(choice["principal_id"].as_str().expect("id").to_owned());
        }
        match page["next"].as_str() {
            Some(next) => uri = format!("/v1/principals/choices?limit=200&after={next}"),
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
    let uri = format!("/v1/principals/choices?ids={beyond},{deleted},{foreign}");
    let (status, page) = call(&server, &admin_jwt, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page,
        json!({"choices": [{"principal_id": beyond, "label": "pc-service-204"}], "next": null})
    );

    let too_many = vec![Uuid::nil().to_string(); 201].join(",");
    for uri in [
        "/v1/principals/choices?limit=0".to_owned(),
        "/v1/principals/choices?limit=201".to_owned(),
        "/v1/principals/choices?ids=not-a-uuid".to_owned(),
        format!("/v1/principals/choices?ids={too_many}"),
    ] {
        let (status, body) = call(&server, &admin_jwt, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], json!("WYRD_SPEC_400_VALIDATION"), "{uri}");
    }
    let (_, viewer_jwt) = user(&server, "pc-viewer", &["viewer"]).await;
    let (status, _) = call(&server, &viewer_jwt, Method::GET, "/v1/principals/choices").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
