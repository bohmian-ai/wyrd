//! Rust-owned opaque browser sessions through `/auth/browser`.
//!
//! Drives recovery, session resolution, and logout against the in-process
//! server and the repository-managed Postgres with real API keys: the stored
//! row holds only the cookie's digest and a Postgres-owned twelve-hour
//! absolute expiry; tampered, other-tenant, mislabeled, expired, revoked and
//! inactive-authority sessions all refuse; logout ends only its own session;
//! and a store outage is unavailable rather than any fallback.

use std::collections::BTreeSet;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use wyrd_testing::{Bootstrap, WyrdTestServer, WyrdTestServerBuilder};

/// The origin every browser request in this module arrives at.
const ORIGIN: &str = "http://wyrd.test";

/// One browser request: method, path, optional `Origin`, cookies and JSON
/// body.
struct BrowserRequest<'a> {
    /// HTTP method.
    method: Method,
    /// Request path and query.
    uri: &'a str,
    /// `Origin` header, when the browser sends one.
    origin: Option<&'a str>,
    /// `Cookie` header pairs.
    cookies: Vec<(String, String)>,
    /// JSON body, when there is one.
    body: Option<Value>,
}

/// A browser answer: status, headers and (possibly empty) JSON body.
struct BrowserResponse {
    /// Response status.
    status: StatusCode,
    /// Response headers.
    headers: HeaderMap,
    /// Parsed JSON body, `Null` when empty.
    body: Value,
}

impl BrowserResponse {
    /// The `Set-Cookie` header for cookie `name`, when one was sent.
    fn set_cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with(&format!("{name}=")))
            .map(str::to_owned)
    }

    /// The value cookie `name` was set to.
    ///
    /// # Panics
    /// Panics when the cookie was not set.
    fn cookie_value(&self, name: &str) -> String {
        let header = self.set_cookie(name).expect("cookie is set");
        header[name.len() + 1..]
            .split(';')
            .next()
            .expect("cookie has a value")
            .to_owned()
    }
}

/// Send one browser request to the in-process router.
///
/// # Panics
/// As [`send_with`].
async fn send(server: &WyrdTestServer, request: BrowserRequest<'_>) -> BrowserResponse {
    send_with(server, request, None).await
}

/// Send one browser request, with `bearer` as `X-Wyrd-Access-Token` when
/// given, to the in-process router.
///
/// A non-empty body that is not JSON is kept as a JSON string.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn send_with(
    server: &WyrdTestServer,
    request: BrowserRequest<'_>,
    bearer: Option<&str>,
) -> BrowserResponse {
    let mut builder = Request::builder()
        .method(request.method)
        .uri(request.uri)
        .header(header::HOST, "wyrd.test");
    if let Some(bearer) = bearer {
        builder = builder.header("x-wyrd-access-token", format!("Bearer {bearer}"));
    }
    if let Some(origin) = request.origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    if !request.cookies.is_empty() {
        let cookies = request
            .cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ");
        builder = builder.header(header::COOKIE, cookies);
    }
    let body = match request.body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = server
        .oneshot(builder.body(body).expect("request builds"))
        .await
        .expect("request responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    BrowserResponse {
        status,
        headers,
        body,
    }
}

/// Recover a session for `tenant` with `api_key` from `origin`.
async fn recover(
    server: &WyrdTestServer,
    tenant: &str,
    api_key: &str,
    origin: Option<&str>,
) -> BrowserResponse {
    send(
        server,
        BrowserRequest {
            method: Method::POST,
            uri: "/auth/browser/api-key",
            origin,
            cookies: Vec::new(),
            body: Some(json!({ "tenant": tenant, "api_key": api_key })),
        },
    )
    .await
}

/// Read `GET /auth/browser/session` (optionally filtered) with `cookies`.
async fn read(
    server: &WyrdTestServer,
    query: &str,
    cookies: Vec<(String, String)>,
) -> BrowserResponse {
    send(
        server,
        BrowserRequest {
            method: Method::GET,
            uri: &format!("/auth/browser/session{query}"),
            origin: None,
            cookies,
            body: None,
        },
    )
    .await
}

/// The session cookie name for a tenant route key.
fn cookie_name(tenant: &str) -> String {
    format!("wyrd_session_{tenant}")
}

/// Bootstrap an `admin` Service in `tenant` and return its id and API key.
///
/// # Panics
/// As [`service_with`].
async fn service(
    server: &WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    name: &str,
) -> (Uuid, SecretString) {
    service_with(server, tenant, name, &["admin"]).await
}

/// Bootstrap a Service holding `roles` in `tenant` and return its id and API
/// key.
///
/// # Panics
/// Panics when bootstrapping fails or returns a user.
async fn service_with(
    server: &WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    name: &str,
    roles: &[&str],
) -> (Uuid, SecretString) {
    match server
        .bootstrap_service_in_tenant(tenant, name, roles)
        .await
        .expect("service bootstraps")
    {
        Bootstrap::Machine { id, api_key, .. } => (id.as_uuid(), api_key),
        Bootstrap::User { .. } => panic!("service bootstrap returned a user"),
    }
}

/// Run one statement as the fixture superuser.
///
/// # Panics
/// Panics when the pool or the statement fails.
async fn superuser(server: &WyrdTestServer, sql: &'static str, bind: Uuid) {
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(sql)
        .bind(bind)
        .execute(&pool)
        .await
        .expect("superuser statement runs");
}

/// Password login creates an opaque, digest-only, absolutely expiring session with
/// exactly the user's tenant; every invalid authority refuses; logout is
/// immediate and session-specific and leaves other sessions usable; and a store
/// outage is unavailable.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn browser_session_authority_is_tenant_bound_and_revocable() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let beta_id = server.seed_tenant("beta").await.expect("tenant seeds");
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let secret = strong(1);
    let signed_up = enroll(&server, &admin, "viewer", "sessionuser", &secret).await;
    assert_eq!(signed_up.status, StatusCode::CREATED);
    let principal =
        Uuid::parse_str(signed_up.body["principal_id"].as_str().expect("principal")).expect("uuid");
    for origin in [None, Some("http://evil.test"), Some("null")] {
        let refused = send(
            &server,
            BrowserRequest {
                method: Method::POST,
                uri: "/auth/browser/password/login",
                origin,
                cookies: Vec::new(),
                body: Some(json!({"tenant":acme,"username":"sessionuser","password":secret})),
            },
        )
        .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.body["code"], "WYRD_AUTH_403_ORIGIN_REFUSED");
    }
    for tenant in ["beta", "nowhere"] {
        let refused = password(
            &server,
            "login",
            json!({"tenant":tenant,"username":"sessionuser","password":secret}),
        )
        .await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
        assert!(!refused.headers.contains_key(header::SET_COOKIE));
    }
    let created = login(&server, "sessionuser", &secret).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    assert_eq!(
        created
            .headers
            .get(header::CACHE_CONTROL)
            .map(axum::http::HeaderValue::as_bytes),
        Some(b"no-store".as_slice())
    );
    assert_eq!(created.body["tenant"], json!(acme));
    assert_eq!(created.body["principal_id"], json!(principal.to_string()));
    assert_eq!(created.body["credential"], json!("password"));
    assert!(!created.body.to_string().contains(&secret));
    let set = created.set_cookie(&cookie_name(&acme)).expect("cookie set");
    for attribute in [
        "Path=/",
        "Max-Age=43200",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
    ] {
        assert!(set.contains(attribute), "{set} lacks {attribute}");
    }
    assert!(!set.contains("Domain="), "{set} is host-only");
    let session = created.cookie_value(&cookie_name(&acme));
    assert!(!session.contains(&secret));
    let digest = Sha256::digest(session.as_bytes()).to_vec();
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let (hash, lifetime, api_key_id): (Vec<u8>, f64, Option<Uuid>) = sqlx::query_as(
        "SELECT session_hash, extract(epoch FROM expires_at - created_at)::float8, api_key_id \
           FROM wyrd.auth_browser_sessions WHERE principal_id = $1 AND session_hash = $2",
    )
    .bind(principal)
    .bind(&digest)
    .fetch_one(&pool)
    .await
    .expect("one stored session");
    assert_eq!(hash, digest, "only the cookie's digest is stored");
    assert!(
        (lifetime - 43_200.0).abs() < 1.0,
        "absolute 12h, got {lifetime}"
    );
    assert!(api_key_id.is_none(), "password session has no key");

    // The live session resolves, alone, filtered, and among dead cookies.
    let acme_cookie = |value: &str| vec![(cookie_name(&acme), value.to_owned())];
    let live = read(&server, "", acme_cookie(&session)).await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.body);
    assert_eq!(live.body["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        live.body["sessions"][0]["tenant_id"],
        created.body["tenant_id"]
    );
    assert_eq!(live.body["sessions"][0]["username"], json!("sessionuser"));
    let filtered = read(&server, &format!("?tenant={acme}"), acme_cookie(&session)).await;
    assert_eq!(filtered.status, StatusCode::OK);
    let other = read(&server, "?tenant=beta", acme_cookie(&session)).await;
    assert_eq!(
        other.status,
        StatusCode::UNAUTHORIZED,
        "no fallback to acme"
    );
    let mixed = read(
        &server,
        "",
        vec![
            (cookie_name(&acme), session.clone()),
            (cookie_name("beta"), "garbage".to_owned()),
        ],
    )
    .await;
    assert_eq!(mixed.status, StatusCode::OK);
    assert_eq!(mixed.body["sessions"].as_array().map(Vec::len), Some(1));
    let cleared = mixed
        .set_cookie(&cookie_name("beta"))
        .expect("dead cookie cleared");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert!(
        mixed.set_cookie(&cookie_name(&acme)).is_none(),
        "live cookie kept"
    );

    // Tampered, other-tenant and mislabeled values refuse and are cleared.
    let mut tampered = session.clone();
    let last = tampered.pop().expect("non-empty");
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let secret = session.split_once('.').expect("tenant prefix").1;
    for (label, value) in [
        (acme.as_str(), tampered),
        (acme.as_str(), format!("{beta_id}.{secret}")),
        ("beta", session.clone()),
    ] {
        let dead = read(&server, "", vec![(cookie_name(label), value)]).await;
        assert_eq!(dead.status, StatusCode::UNAUTHORIZED, "{}", dead.body);
        assert_eq!(dead.body["code"], json!("WYRD_AUTH_401_INVALID_TOKEN"));
        assert!(dead.set_cookie(&cookie_name(label)).is_some(), "cleared");
    }

    // Expiry is server-enforced from Postgres time.
    let expiring = login(&server, "sessionuser", &strong(1))
        .await
        .cookie_value(&cookie_name(&acme));
    sqlx::query(
        "UPDATE wyrd.auth_browser_sessions \
            SET created_at = created_at - interval '13 hours', \
                expires_at = expires_at - interval '13 hours' \
          WHERE session_hash = $1",
    )
    .bind(Sha256::digest(expiring.as_bytes()).to_vec())
    .execute(&pool)
    .await
    .expect("session ages");
    assert_eq!(
        read(&server, "", acme_cookie(&expiring)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // An inactive principal or tenant refuses while inactive.
    superuser(
        &server,
        "UPDATE wyrd.auth_users SET status = 'suspended' WHERE id = $1",
        principal,
    )
    .await;
    assert_eq!(
        read(&server, "", acme_cookie(&session)).await.status,
        StatusCode::UNAUTHORIZED
    );
    superuser(
        &server,
        "UPDATE wyrd.auth_users SET status = 'active' WHERE id = $1",
        principal,
    )
    .await;
    let beta_admin = admin_bearer(&server, beta_id).await;
    let beta_session = enroll_in(
        &server,
        &beta_admin,
        "beta",
        "viewer",
        "betauser",
        &strong(2),
    )
    .await;
    assert_eq!(
        beta_session.status,
        StatusCode::CREATED,
        "{}",
        beta_session.body
    );
    let beta_cookie = vec![(
        cookie_name("beta"),
        beta_session.cookie_value(&cookie_name("beta")),
    )];
    assert_eq!(
        read(&server, "", beta_cookie.clone()).await.status,
        StatusCode::OK
    );
    // Beta's value relabeled as Acme and logged out as Acme revokes neither
    // tenant's session; only the Acme label is cleared.
    let relabeled = send(
        &server,
        BrowserRequest {
            method: Method::POST,
            uri: "/auth/browser/logout",
            origin: Some(ORIGIN),
            cookies: acme_cookie(&beta_cookie[0].1),
            body: Some(json!({ "tenant": acme })),
        },
    )
    .await;
    assert_eq!(
        relabeled.status,
        StatusCode::NO_CONTENT,
        "{}",
        relabeled.body
    );
    assert!(
        relabeled
            .set_cookie(&cookie_name(&acme))
            .is_some_and(|cleared| cleared.contains("Max-Age=0"))
    );
    assert_eq!(
        read(&server, "", beta_cookie.clone()).await.status,
        StatusCode::OK,
        "the relabeled Beta session survives"
    );
    assert_eq!(
        read(&server, "", acme_cookie(&session)).await.status,
        StatusCode::OK,
        "Acme's own session survives"
    );
    let beta_control = vec![(
        cookie_name("beta"),
        password(
            &server,
            "login",
            json!({"tenant":"beta","username":"betauser","password":strong(2)}),
        )
        .await
        .cookie_value(&cookie_name("beta")),
    )];
    superuser(
        &server,
        "UPDATE platform.tenants SET status = 'suspended' WHERE data_tenant_id = $1",
        beta_id.as_uuid(),
    )
    .await;
    assert_eq!(
        read(&server, "", beta_cookie.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );
    // Logout while the tenant is suspended still revokes the selected
    // session, so it stays dead once the tenant resumes; the untouched
    // control session resumes with the tenant.
    let suspended_logout = send(
        &server,
        BrowserRequest {
            method: Method::POST,
            uri: "/auth/browser/logout",
            origin: Some(ORIGIN),
            cookies: beta_cookie.clone(),
            body: Some(json!({ "tenant": "beta" })),
        },
    )
    .await;
    assert_eq!(suspended_logout.status, StatusCode::NO_CONTENT);
    assert!(
        suspended_logout
            .set_cookie(&cookie_name("beta"))
            .is_some_and(|cleared| cleared.contains("Max-Age=0"))
    );
    superuser(
        &server,
        "UPDATE platform.tenants SET status = 'active' WHERE data_tenant_id = $1",
        beta_id.as_uuid(),
    )
    .await;
    assert_eq!(
        read(&server, "", beta_control).await.status,
        StatusCode::OK,
        "the control session resumes with its tenant"
    );
    assert_eq!(
        read(&server, "", beta_cookie).await.status,
        StatusCode::UNAUTHORIZED,
        "a session logged out while suspended stays revoked after resume"
    );

    // Logout ends only its own session, immediately.
    let second = login(&server, "sessionuser", &strong(1))
        .await
        .cookie_value(&cookie_name(&acme));
    let logout = |origin| BrowserRequest {
        method: Method::POST,
        uri: "/auth/browser/logout",
        origin,
        cookies: acme_cookie(&second),
        body: Some(json!({ "tenant": acme })),
    };
    let refused = send(&server, logout(Some("http://evil.test"))).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(
        read(&server, "", acme_cookie(&second)).await.status,
        StatusCode::OK,
        "a refused logout revokes nothing"
    );
    let ended = send(&server, logout(Some(ORIGIN))).await;
    assert_eq!(ended.status, StatusCode::NO_CONTENT);
    let cleared = ended
        .set_cookie(&cookie_name(&acme))
        .expect("cookie cleared");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert_eq!(
        read(&server, "", acme_cookie(&second)).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&server, logout(Some(ORIGIN))).await.status,
        StatusCode::NO_CONTENT,
        "logging out a revoked session again still clears"
    );
    assert_eq!(
        read(&server, "", acme_cookie(&session)).await.status,
        StatusCode::OK,
        "other sessions survive logout"
    );
    // A password revision ends sessions issued under the previous revision.
    superuser(
        &server,
        "UPDATE wyrd.auth_users SET password_revision = password_revision + 1 WHERE id = $1",
        principal,
    )
    .await;
    assert_eq!(
        read(&server, "", acme_cookie(&session)).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Signup and the three password logins belong to this principal.
    server
        .await_audit_retained()
        .await
        .expect("audit retention settles");
    let logins = server
        .retained_audit_records(
            server.data_tenant_id(),
            "outcome",
            &format!("operation = 'auth.login' AND sub_principal_id = '{principal}'"),
        )
        .await
        .expect("audit rows read");
    assert!(
        logins
            .iter()
            .all(|row| row[0].as_deref() == Some("allowed"))
            && logins.len() == 4,
        "{logins:?}"
    );

    // A store outage is unavailable before any cookie is judged dead.
    server.state().postgres.wyrd().app_pool().close().await;
    let outage = read(&server, "", acme_cookie(&session)).await;
    assert_eq!(
        outage.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        outage.body
    );
    assert_eq!(
        outage.body["code"],
        json!("WYRD_AUTH_503_VERIFY_UNAVAILABLE")
    );
    assert!(
        outage.set_cookie(&cookie_name(&acme)).is_none(),
        "nothing cleared"
    );
}

/// Call a tenant API route as a browser carrying `cookies`, from `origin`,
/// optionally with an explicit bearer.
async fn api(
    server: &WyrdTestServer,
    method: Method,
    uri: &str,
    origin: Option<&str>,
    cookies: Vec<(String, String)>,
    bearer: Option<&str>,
) -> BrowserResponse {
    send_with(
        server,
        BrowserRequest {
            method,
            uri,
            origin,
            cookies,
            body: None,
        },
        bearer,
    )
    .await
}

/// Stored expiry and creation time of a password session.
///
/// # Panics
/// Panics when the read fails.
async fn session_state(server: &WyrdTestServer, cookie: &str) -> (String, String) {
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query_as(
        "SELECT s.expires_at::text, s.created_at::text \
           FROM wyrd.auth_browser_sessions s \
          WHERE s.session_hash = $1",
    )
    .bind(Sha256::digest(cookie.as_bytes()).to_vec())
    .fetch_one(&pool)
    .await
    .expect("session reads")
}

/// A selected browser session reaches the same tenant API permission checks
/// and audit as a bearer; mutations need the exact origin; an explicit bearer
/// never falls back to a cookie; ambiguous, dead, wrong-tenant and
/// least-privilege sessions stay refused; reads neither slide nor write; and
/// MCP, OTLP and platform surfaces stay bearer-only.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn browser_session_requests_enforce_origin_and_bearer_precedence() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let beta_id = server.seed_tenant("beta").await.expect("tenant seeds");
    let bearer = admin_bearer(&server, server.data_tenant_id()).await;
    let beta = admin_bearer(&server, beta_id).await;
    let (target, _) = service_with(&server, server.data_tenant_id(), "bs-target", &[]).await;
    let owner = enroll(&server, &bearer, "admin", "browseradmin", &strong(1)).await;
    let admin = owner.body["principal_id"].as_str().expect("human admin");
    let viewer = enroll(&server, &bearer, "viewer", "browserreader", &strong(2)).await;
    let foreign = enroll_in(&server, &beta, "beta", "admin", "browserbeta", &strong(3)).await;
    let cookies = |slug: &str, response: &BrowserResponse| {
        vec![(cookie_name(slug), response.cookie_value(&cookie_name(slug)))]
    };
    let admin_cookie = cookies(&acme, &owner);
    let viewer_cookie = cookies(&acme, &viewer);
    let beta_cookie = cookies("beta", &foreign);
    let grant = json!({
        "subject": { "principal": { "id": target, "kind": "service" } },
        "role": "editor",
        "scope": "all",
    });
    let bind = |origin: Option<&'static str>| {
        let server = &server;
        let cookies = admin_cookie.clone();
        let grant = grant.clone();
        async move {
            send_with(
                server,
                BrowserRequest {
                    method: Method::POST,
                    uri: "/v1/tenants/test-tenant-1/access/bindings",
                    origin,
                    cookies,
                    body: Some(grant),
                },
                None,
            )
            .await
        }
    };

    // A read authenticates by the session and neither slides nor writes it.
    let before = session_state(&server, &admin_cookie[0].1).await;
    let listed = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        admin_cookie.clone(),
        None,
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(session_state(&server, &admin_cookie[0].1).await, before);

    // A mutation requires the exact origin.
    for origin in [None, Some("http://evil.test"), Some("null")] {
        let refused = bind(origin).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
        assert_eq!(refused.body["code"], json!("WYRD_AUTH_403_ORIGIN_REFUSED"));
    }
    let granted = bind(Some(ORIGIN)).await;
    assert_eq!(granted.status, StatusCode::OK, "{}", granted.body);
    assert_eq!(granted.body["role"], json!("editor"));

    // An explicit bearer always wins; a refused one never falls back.
    let bad_bearer = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        admin_cookie.clone(),
        Some("not-a-jwt"),
    )
    .await;
    assert_eq!(
        bad_bearer.status,
        StatusCode::BAD_REQUEST,
        "{}",
        bad_bearer.body
    );
    assert_eq!(
        bad_bearer.body["code"],
        json!("WYRD_AUTH_400_BAD_TOKEN_FORMAT")
    );

    // Unrelated workspace cookies are ignored; duplicate cookies for the
    // requested workspace are refused as ambiguous; a dead cookie is refused,
    // never anonymous.
    let both = [admin_cookie.clone(), beta_cookie.clone()].concat();
    let selected = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        both,
        None,
    )
    .await;
    assert_eq!(selected.status, StatusCode::OK, "{}", selected.body);
    let duplicate = [admin_cookie.clone(), admin_cookie.clone()].concat();
    let ambiguous = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        duplicate,
        None,
    )
    .await;
    assert_eq!(
        ambiguous.status,
        StatusCode::BAD_REQUEST,
        "{}",
        ambiguous.body
    );
    assert_eq!(
        ambiguous.body["details"]["reason"],
        json!("browser_session_ambiguous")
    );
    let dead = vec![(
        cookie_name(&acme),
        format!("{}.forged", server.data_tenant_id()),
    )];
    let refused = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        dead,
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    assert_eq!(refused.body["code"], json!("WYRD_AUTH_401_INVALID_TOKEN"));
    let none = api(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals",
        None,
        Vec::new(),
        None,
    )
    .await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);

    // An unrelated workspace cookie alone does not authenticate this workspace;
    // a mislabeled cookie whose verified session belongs to another workspace
    // is refused as mismatched.
    let foreign_only = api(
        &server,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/principals/{target}/access"),
        None,
        beta_cookie.clone(),
        None,
    )
    .await;
    assert_eq!(
        foreign_only.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        foreign_only.body
    );
    let mislabeled = api(
        &server,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/principals/{target}/access"),
        None,
        vec![(cookie_name(&acme), beta_cookie[0].1.clone())],
        None,
    )
    .await;
    assert_eq!(
        mislabeled.status,
        StatusCode::NOT_FOUND,
        "{}",
        mislabeled.body
    );
    let binding = format!(
        "/v1/tenants/test-tenant-1/access/bindings/{}",
        granted.body["id"].as_str().expect("a binding id")
    );
    let denied = api(
        &server,
        Method::DELETE,
        &binding,
        Some(ORIGIN),
        viewer_cookie,
        None,
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    assert_eq!(
        denied.body["code"],
        json!("WYRD_PERMISSION_403_DENIED_RBAC")
    );

    // Other protocol surfaces stay bearer-only.
    for (method, uri) in [
        (Method::POST, "/mcp"),
        (Method::POST, "/v1/traces"),
        (Method::GET, "/platform/oidc/connection"),
    ] {
        let refused = api(
            &server,
            method,
            uri,
            Some(ORIGIN),
            admin_cookie.clone(),
            None,
        )
        .await;
        assert_eq!(
            refused.status,
            StatusCode::UNAUTHORIZED,
            "{uri}: {}",
            refused.body
        );
    }

    // The cookie-authenticated grant is audited as the session's principal.
    server
        .await_audit_retained()
        .await
        .expect("audit retention settles");
    let decisions = server
        .retained_audit_records(
            server.data_tenant_id(),
            "outcome",
            &format!("operation = 'auth.binding.create' AND sub_principal_id = '{admin}'"),
        )
        .await
        .expect("audit rows read");
    assert_eq!(decisions, vec![vec![Some("allowed".to_owned())]]);
}

/// A password meeting the local policy, distinct per `n`.
fn strong(n: u32) -> String {
    format!("Quiet harbor lantern {n}")
}

/// Send `body` to `uri` as `method` with `bearer`, from this origin.
async fn as_bearer(
    server: &WyrdTestServer,
    method: Method,
    uri: &str,
    bearer: &str,
    body: Option<Value>,
) -> BrowserResponse {
    send_with(
        server,
        BrowserRequest {
            method,
            uri,
            origin: Some(ORIGIN),
            cookies: Vec::new(),
            body,
        },
        Some(bearer),
    )
    .await
}

/// Send `body` to `uri` as `method` with one tenant session `cookie`, from
/// this origin.
async fn as_browser(
    server: &WyrdTestServer,
    method: Method,
    uri: &str,
    tenant: &str,
    cookie: &str,
    body: Option<Value>,
) -> BrowserResponse {
    send(
        server,
        BrowserRequest {
            method,
            uri,
            origin: Some(ORIGIN),
            cookies: vec![(cookie_name(tenant), cookie.to_owned())],
            body,
        },
    )
    .await
}

/// POST an anonymous `/auth/browser/password/{operation}` request.
async fn password(server: &WyrdTestServer, operation: &str, body: Value) -> BrowserResponse {
    send(
        server,
        BrowserRequest {
            method: Method::POST,
            uri: &format!("/auth/browser/password/{operation}"),
            origin: Some(ORIGIN),
            cookies: Vec::new(),
            body: Some(body),
        },
    )
    .await
}

/// An administrator bearer for `tenant`.
///
/// # Panics
/// Panics when bootstrapping or the exchange fails.
async fn admin_bearer(server: &WyrdTestServer, tenant: wyrd_spec::DataTenantId) -> String {
    let (_, key) = service(server, tenant, &format!("admin-{}", Uuid::now_v7())).await;
    server
        .exchange_api_key(&key)
        .await
        .expect("admin exchanges")
}

/// Assert `response` carries a one-time secret no cache may keep.
///
/// # Panics
/// Panics when `Cache-Control: no-store` is absent.
fn assert_no_store(response: &BrowserResponse) {
    assert_eq!(
        response
            .headers
            .get(header::CACHE_CONTROL)
            .map(axum::http::HeaderValue::as_bytes),
        Some(&b"no-store"[..]),
        "a secret-bearing response must be no-store"
    );
}

/// Issue an invitation for the built-in `role` with `bearer` under
/// `tenant`'s mount; returns the response.
async fn invite(
    server: &WyrdTestServer,
    tenant: &str,
    bearer: &str,
    role: &str,
) -> BrowserResponse {
    as_bearer(
        server,
        Method::POST,
        &format!("/v1/tenants/{tenant}/principals/users/invitations"),
        bearer,
        Some(json!({ "recipients": ["invitee@example.test"], "assignments": [{ "role": role, "scope": "all" }] })),
    )
    .await
}

/// Enroll `username` with `secret` through a fresh `role` invitation in the
/// fixture tenant; returns the signup response.
///
/// # Panics
/// Panics when the invitation is refused.
async fn enroll(
    server: &WyrdTestServer,
    bearer: &str,
    role: &str,
    username: &str,
    secret: &str,
) -> BrowserResponse {
    enroll_in(
        server,
        bearer,
        server.pg_fixture().tenant_slug(),
        role,
        username,
        secret,
    )
    .await
}

/// Accept an invitation at its own tenant, including the second tenant in cookie tests.
///
/// # Panics
/// Panics when issuance fails.
async fn enroll_in(
    server: &WyrdTestServer,
    bearer: &str,
    tenant: &str,
    role: &str,
    username: &str,
    secret: &str,
) -> BrowserResponse {
    let issued = invite(server, tenant, bearer, role).await;
    assert_eq!(issued.status, StatusCode::CREATED, "{}", issued.body);
    password(
        server,
        "signup",
        json!({
            "tenant": tenant,
            "invitation_code": json!(link_code(&issued.body["invitations"][0])),
            "username": username,
            "password": secret,
        }),
    )
    .await
}

/// Sign `username` in with `secret` to the fixture tenant.
async fn login(server: &WyrdTestServer, username: &str, secret: &str) -> BrowserResponse {
    password(
        server,
        "login",
        json!({
            "tenant": server.pg_fixture().tenant_slug(),
            "username": username,
            "password": secret,
        }),
    )
    .await
}

/// Invitation signup creates a verifier-only local User with its Roles and a
/// password session; login, change and operator reset follow the password
/// revision, ending every local session at every replica and spending stale
/// codes.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn local_signup_login_and_password_lifecycle() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");

    // The invitation code is returned once, no-store, beside a fixed URL.
    let issued = invite(&server, &acme, &admin, "viewer").await;
    assert_eq!(issued.status, StatusCode::CREATED, "{}", issued.body);
    assert_eq!(
        issued
            .headers
            .get(header::CACHE_CONTROL)
            .map(axum::http::HeaderValue::as_bytes),
        Some(b"no-store".as_slice())
    );
    let code = link_code(&issued.body["invitations"][0]);
    assert_eq!(code.len(), 43);
    assert_eq!(
        issued.body["invitations"][0]["invitation_link"],
        json!(format!("{ORIGIN}/t/{acme}/signup#invitation={code}"))
    );
    let signup = |username: &str, secret: &str| json!({ "tenant": acme, "invitation_code": code, "username": username, "password": secret });

    // Policy refusals spend nothing.
    for (username, secret) in [
        ("x", strong(1)),
        ("ada", "short".to_owned()),
        ("ada", "password123456789".to_owned()),
        ("ada", format!("{}\u{7}", strong(1))),
    ] {
        let refused = password(&server, "signup", signup(username, &secret)).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
        assert_eq!(refused.body["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }

    // Signup enrolls and signs in; the username is canonical.
    let created = password(&server, "signup", signup("  Ada.Lovelace ", &strong(1))).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert_eq!(created.body["credential"], json!("password"));
    assert_eq!(created.body["principal_kind"], json!("user"));
    assert_eq!(created.body["username"], json!("ada.lovelace"));
    assert!(!created.body.to_string().contains(&strong(1)));
    let user = Uuid::parse_str(created.body["principal_id"].as_str().expect("id")).expect("uuid");
    let first = created.cookie_value(&cookie_name(&acme));
    let (username, verifier, revision): (String, String, i64) = sqlx::query_as(
        "SELECT username, password_hash, password_revision FROM wyrd.auth_users WHERE id = $1",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .expect("user stored");
    assert_eq!(username, "ada.lovelace");
    assert!(
        verifier.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
        "{verifier}"
    );
    assert!(!verifier.contains(&strong(1)));
    assert_eq!(revision, 0);
    let roles: Vec<(String,)> = sqlx::query_as(
        "SELECT r.name FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r ON r.id = b.role_id \
          WHERE b.user_id = $1",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .expect("roles read");
    assert_eq!(roles, vec![("viewer".to_owned(),)]);

    // The code is single-use.
    let reused = password(&server, "signup", signup("grace", &strong(2))).await;
    assert_eq!(reused.status, StatusCode::UNAUTHORIZED, "{}", reused.body);
    assert_eq!(
        reused.body["code"],
        json!("WYRD_AUTH_401_ONE_TIME_CODE_INVALID")
    );

    // The profile is the local account.
    let me = as_browser(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/me",
        &acme,
        &first,
        None,
    )
    .await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body["username"], json!("ada.lovelace"));
    assert_eq!(me.body["authentication"], json!("password"));
    let permissions = me.body["permissions"].as_array().expect("permissions");
    for held in [
        "cards:read",
        "personal_credentials:read",
        "personal_credentials:write",
    ] {
        assert!(
            permissions.contains(&json!(held)),
            "{held} missing: {permissions:?}"
        );
    }

    // Login: one refusal for every bad pair, then a fresh session.
    for (name, secret) in [("ada.lovelace", strong(9)), ("nobody", strong(1))] {
        let refused = login(&server, name, &secret).await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
        assert_eq!(
            refused.body["code"],
            json!("WYRD_AUTH_401_PASSWORD_INVALID")
        );
    }
    let second = login(&server, "ADA.LOVELACE", &strong(1)).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    let second = second.cookie_value(&cookie_name(&acme));
    assert_ne!(second, first);

    // A second replica over the same database serves the same sessions.
    let replica = server
        .start_replica(WyrdTestServerBuilder::default())
        .await
        .expect("replica starts");
    let live = read(&replica, "", vec![(cookie_name(&acme), second.clone())]).await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.body);
    let key = as_browser(
        &server,
        Method::POST,
        &format!("/v1/tenants/test-tenant-1/principals/{user}/credentials"),
        &acme,
        &second,
        Some(json!({ "name": "laptop", "permission_ceiling": ["cards:read"], "expires_in": 3600 })),
    )
    .await;
    assert_eq!(key.status, StatusCode::OK, "{}", key.body);
    let key = SecretString::from(key.body["credential"].as_str().expect("key").to_owned());

    // Change needs the current password and ends every local session.
    let change = |current: String, next: String| json!({ "tenant": acme, "current_password": current, "new_password": next });
    let wrong = as_browser(
        &server,
        Method::POST,
        "/auth/browser/password/change",
        &acme,
        &second,
        Some(change(strong(9), strong(3))),
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED, "{}", wrong.body);
    let changed = as_browser(
        &server,
        Method::POST,
        "/auth/browser/password/change",
        &acme,
        &second,
        Some(change(strong(1), strong(3))),
    )
    .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT, "{}", changed.body);
    assert!(
        changed
            .set_cookie(&cookie_name(&acme))
            .is_some_and(|cookie| cookie.contains("Max-Age=0"))
    );
    for at in [&server, &replica] {
        for dead in [&first, &second] {
            let read = read(at, "", vec![(cookie_name(&acme), dead.clone())]).await;
            assert_eq!(read.status, StatusCode::UNAUTHORIZED, "{}", read.body);
        }
    }
    assert_eq!(
        login(&replica, "ada.lovelace", &strong(1)).await.status,
        StatusCode::UNAUTHORIZED
    );
    let third = login(&replica, "ada.lovelace", &strong(3)).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.body);
    let third = third.cookie_value(&cookie_name(&acme));

    // A reset issued before a change is spent by it.
    let reset_uri = format!("/v1/tenants/test-tenant-1/principals/users/{user}/password-reset");
    let stale = as_bearer(&server, Method::POST, &reset_uri, &admin, None).await;
    assert_eq!(stale.status, StatusCode::CREATED, "{}", stale.body);
    assert_eq!(
        stale.body["reset_url"],
        json!(format!("{ORIGIN}/t/{acme}/reset"))
    );
    let changed = as_browser(
        &server,
        Method::POST,
        "/auth/browser/password/change",
        &acme,
        &third,
        Some(change(strong(3), strong(4))),
    )
    .await;
    assert_eq!(changed.status, StatusCode::NO_CONTENT, "{}", changed.body);
    let reset = |code: &Value, next: String| json!({ "tenant": acme, "reset_code": code, "new_password": next });
    let refused = password(
        &server,
        "reset",
        reset(&stale.body["reset_code"], strong(5)),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);

    // A current reset sets the password, signs nothing in and is single-use.
    let session = login(&server, "ada.lovelace", &strong(4)).await;
    let session = session.cookie_value(&cookie_name(&acme));
    let issued = as_bearer(&server, Method::POST, &reset_uri, &admin, None).await;
    let done = password(
        &server,
        "reset",
        reset(&issued.body["reset_code"], strong(6)),
    )
    .await;
    assert_eq!(done.status, StatusCode::NO_CONTENT, "{}", done.body);
    assert!(done.set_cookie(&cookie_name(&acme)).is_none());
    let again = password(
        &server,
        "reset",
        reset(&issued.body["reset_code"], strong(7)),
    )
    .await;
    assert_eq!(again.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        read(&replica, "", vec![(cookie_name(&acme), session)])
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        login(&replica, "ada.lovelace", &strong(6)).await.status,
        StatusCode::OK
    );
    replica
        .exchange_api_key(&key)
        .await
        .expect("the personal key survives change and reset");

    // A suspended User cannot sign in.
    superuser(
        &server,
        "UPDATE wyrd.auth_users SET status = 'suspended' WHERE id = $1",
        user,
    )
    .await;
    assert_eq!(
        login(&server, "ada.lovelace", &strong(6)).await.status,
        StatusCode::UNAUTHORIZED
    );
}

/// Malformed and schema-invalid bodies on every password route are the
/// canonical validation problem and never echo the submitted secret.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn password_routes_refuse_invalid_bodies() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let secret = "invalid-body-secret-0451";
    for operation in ["signup", "login", "change", "reset"] {
        let malformed = server
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/auth/browser/password/{operation}"))
                    .header(header::HOST, "wyrd.test")
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!("{{\"password\":\"{secret}\"")))
                    .expect("request builds"),
            )
            .await
            .expect("request responds");
        let status = malformed.status();
        let kind = malformed.headers().get(header::CONTENT_TYPE).cloned();
        let bytes = to_bytes(malformed.into_body(), 1 << 20)
            .await
            .expect("response body reads");
        let body: Value = serde_json::from_slice(&bytes).expect("problem is JSON");
        let invalid = password(&server, operation, json!({ "password": secret })).await;
        for (status, kind, body) in [
            (status, kind, body),
            (
                invalid.status,
                invalid.headers.get(header::CONTENT_TYPE).cloned(),
                invalid.body,
            ),
        ] {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{operation}: {body}");
            assert_eq!(body["code"], "WYRD_SPEC_400_VALIDATION", "{operation}");
            assert_eq!(
                kind.as_ref().map(axum::http::HeaderValue::as_bytes),
                Some(&b"application/problem+json"[..]),
                "{operation}"
            );
            assert!(!body.to_string().contains(secret), "{operation} echoes");
        }
    }
}

/// A scoped invitation enrolls a User holding exactly its recorded
/// assignments, and an invitation that is no longer valid enrolls no one.
///
/// An administrator invites with `viewer` at the payments Repository family;
/// signup creates the User with that one binding at that scope, never
/// tenant-wide. An assignment with no scope, an administrative role at a
/// Card scope, or an exact version the tenant never registered is refused at
/// issue. An invitation whose custom role was
/// deleted, or whose issuer no longer administers the tenant, is refused at
/// signup with the one-time-code refusal and creates no User.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn scoped_invitations_enroll_exactly_their_assignments() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let payments = json!({ "card": { "family": { "kind": "Repository", "name": "payments" } } });
    let issue = |bearer: String, assignments: Value| {
        let server = &server;
        async move {
            as_bearer(
                server,
                Method::POST,
                "/v1/tenants/test-tenant-1/principals/users/invitations",
                &bearer,
                Some(json!({ "recipients": ["invitee@example.test"], "assignments": assignments })),
            )
            .await
        }
    };
    let signup = |issued: BrowserResponse, username: &'static str| {
        let server = &server;
        async move {
            assert_eq!(issued.status, StatusCode::CREATED, "{}", issued.body);
            password(
                server,
                "signup",
                json!({
                    "tenant": server.pg_fixture().tenant_slug(),
                    "invitation_code": json!(link_code(&issued.body["invitations"][0])),
                    "username": username,
                    "password": strong(7),
                }),
            )
            .await
        }
    };
    let users_named = |name: &'static str| {
        let pool = pool.clone();
        async move {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM wyrd.auth_users WHERE username = $1")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .expect("count reads");
            count
        }
    };

    // Enrollment creates exactly the recorded assignment.
    let issued = issue(
        admin.clone(),
        json!([{ "role": "viewer", "scope": payments }]),
    )
    .await;
    let created = signup(issued, "scoped.viewer").await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let user = Uuid::parse_str(created.body["principal_id"].as_str().expect("id")).expect("uuid");
    let bindings: Vec<(String, Value)> = sqlx::query_as(
        "SELECT r.name, b.scope FROM wyrd.auth_role_bindings b \
           JOIN wyrd.auth_roles r ON r.id = b.role_id WHERE b.user_id = $1",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .expect("bindings read");
    assert_eq!(bindings, vec![("viewer".to_owned(), payments.clone())]);

    // A missing or inapplicable scope, or an exact version this tenant never
    // registered, is refused at issue.
    let unknown_version = json!({ "card": { "version": {
        "kind": "Repository", "name": "payments", "uid": Uuid::now_v7().to_string()
    } } });
    for assignments in [
        json!([{ "role": "viewer" }]),
        json!([{ "role": "admin", "scope": payments }]),
        json!([{ "role": "viewer", "scope": unknown_version }]),
    ] {
        let refused = issue(admin.clone(), assignments.clone()).await;
        assert_eq!(
            (refused.status, refused.body["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("WYRD_SPEC_400_VALIDATION")),
            "{assignments}: {}",
            refused.body
        );
    }

    // A role deleted after issue enrolls no one.
    let role = as_bearer(
        &server,
        Method::PUT,
        "/v1/tenants/test-tenant-1/access/roles/invited_reader",
        &admin,
        Some(json!({ "operations": [{ "resource": "cards", "action": "read" }] })),
    )
    .await;
    assert_eq!(role.status, StatusCode::OK, "{}", role.body);
    let custom = issue(
        admin.clone(),
        json!([{ "role": "invited_reader", "scope": payments }]),
    )
    .await;
    let deleted = as_bearer(
        &server,
        Method::DELETE,
        "/v1/tenants/test-tenant-1/access/roles/invited_reader",
        &admin,
        None,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.body);
    let refused = signup(custom, "stale.role").await;
    assert_eq!(
        refused.body["code"],
        json!("WYRD_AUTH_401_ONE_TIME_CODE_INVALID"),
        "{}",
        refused.body
    );
    assert_eq!(users_named("stale.role").await, 0);

    // An issuer that no longer administers the tenant enrolls no one.
    let (issuer, issuer_key) = service(&server, server.data_tenant_id(), "invite-issuer").await;
    let issuer_jwt = server
        .exchange_api_key(&issuer_key)
        .await
        .expect("issuer exchanges");
    let pending = issue(issuer_jwt, json!([{ "role": "viewer", "scope": "all" }])).await;
    let held = as_bearer(
        &server,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/access/bindings?principal_id={issuer}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(held.status, StatusCode::OK, "{}", held.body);
    for binding in held.body["bindings"].as_array().expect("bindings") {
        let id = binding["id"].as_str().expect("binding id");
        let removed = as_bearer(
            &server,
            Method::DELETE,
            &format!("/v1/tenants/test-tenant-1/access/bindings/{id}"),
            &admin,
            None,
        )
        .await;
        assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    }
    let refused = signup(pending, "stale.issuer").await;
    assert_eq!(
        refused.body["code"],
        json!("WYRD_AUTH_401_ONE_TIME_CODE_INVALID"),
        "{}",
        refused.body
    );
    assert_eq!(users_named("stale.issuer").await, 0);
}

/// Enrollment and sign-in are bound to one tenant and one live invitation,
/// concurrent use enrolls once with no partial User, administration is
/// required to invite, and password failures are counted per account until
/// the window refuses with its retry time.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn local_signup_is_tenant_bound_and_rate_limited() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let beta_id = server.seed_tenant("beta").await.expect("tenant seeds");
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let users_named = |name: &'static str| {
        let pool = pool.clone();
        async move {
            let (count,): (i64,) =
                sqlx::query_as("SELECT count(*) FROM wyrd.auth_users WHERE username = $1")
                    .bind(name)
                    .fetch_one(&pool)
                    .await
                    .expect("count reads");
            count
        }
    };

    // An invitation names its own tenant only.
    let issued = invite(&server, &acme, &admin, "viewer").await;
    let code = json!(link_code(&issued.body["invitations"][0]));
    let elsewhere = password(
        &server,
        "signup",
        json!({ "tenant": "beta", "invitation_code": code, "username": "mallory", "password": strong(1) }),
    )
    .await;
    assert_eq!(
        elsewhere.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        elsewhere.body
    );
    assert_eq!(users_named("mallory").await, 0, "no partial User");

    // Malformed, revoked and expired invitations refuse.
    let malformed = password(
        &server,
        "signup",
        json!({ "tenant": acme, "invitation_code": "short", "username": "mallory", "password": strong(1) }),
    )
    .await;
    assert_eq!(
        malformed.body["code"],
        json!("WYRD_AUTH_401_ONE_TIME_CODE_INVALID")
    );
    let revocable = invite(&server, &acme, &admin, "viewer").await;
    let revoke_uri = format!(
        "/v1/tenants/test-tenant-1/principals/users/invitations/{}",
        revocable.body["invitations"][0]["invitation"]["id"]
            .as_str()
            .expect("id")
    );
    assert_eq!(
        as_bearer(&server, Method::DELETE, &revoke_uri, &admin, None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    let expiring = invite(&server, &acme, &admin, "viewer").await;
    sqlx::query(
        "UPDATE wyrd.auth_user_invitations \
            SET created_at = created_at - interval '25 hours', \
                expires_at = expires_at - interval '25 hours' WHERE id = $1",
    )
    .bind(
        Uuid::parse_str(
            expiring.body["invitations"][0]["invitation"]["id"]
                .as_str()
                .expect("id"),
        )
        .expect("uuid"),
    )
    .execute(&pool)
    .await
    .expect("invitation ages");
    for dead in [&revocable, &expiring] {
        let refused = password(
            &server,
            "signup",
            json!({ "tenant": acme, "invitation_code": json!(link_code(&dead.body["invitations"][0])), "username": "mallory", "password": strong(1) }),
        )
        .await;
        assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
    }
    assert_eq!(users_named("mallory").await, 0);

    // Two concurrent enrollments with one code: exactly one User.
    let body = |name: &str| json!({ "tenant": acme, "invitation_code": code, "username": name, "password": strong(1) });
    let (left, right) = tokio::join!(
        password(&server, "signup", body("racer-a")),
        password(&server, "signup", body("racer-b")),
    );
    let statuses = [left.status, right.status];
    assert!(
        statuses.contains(&StatusCode::CREATED) && statuses.contains(&StatusCode::UNAUTHORIZED),
        "{statuses:?}"
    );
    assert_eq!(
        users_named("racer-a").await + users_named("racer-b").await,
        1
    );
    let winner = if left.status == StatusCode::CREATED {
        "racer-a"
    } else {
        "racer-b"
    };

    // A taken username refuses without consuming the invitation.
    let fresh = invite(&server, &acme, &admin, "viewer").await;
    let taken = password(
        &server,
        "signup",
        json!({ "tenant": acme, "invitation_code": json!(link_code(&fresh.body["invitations"][0])), "username": winner, "password": strong(2) }),
    )
    .await;
    assert_eq!(taken.status, StatusCode::BAD_REQUEST, "{}", taken.body);
    let reused = password(
        &server,
        "signup",
        json!({ "tenant": acme, "invitation_code": json!(link_code(&fresh.body["invitations"][0])), "username": "late", "password": strong(2) }),
    )
    .await;
    assert_eq!(reused.status, StatusCode::CREATED, "{}", reused.body);

    // Accounts are tenant-local; a viewer cannot invite.
    let other_tenant = password(
        &server,
        "login",
        json!({ "tenant": "beta", "username": winner, "password": strong(1) }),
    )
    .await;
    assert_eq!(other_tenant.status, StatusCode::UNAUTHORIZED);
    let viewer = reused.cookie_value(&cookie_name(&acme));
    let forbidden = as_browser(
        &server,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals/users/invitations",
        &acme,
        &viewer,
        Some(json!({ "recipients": ["invitee@example.test"], "assignments": [{ "role": "viewer", "scope": "all" }] })),
    )
    .await;
    assert_eq!(
        forbidden.status,
        StatusCode::FORBIDDEN,
        "{}",
        forbidden.body
    );
    let beta_admin = admin_bearer(&server, beta_id).await;
    let unknown_role = invite(&server, "beta", &beta_admin, "no-such-role").await;
    assert_eq!(
        unknown_role.status,
        StatusCode::BAD_REQUEST,
        "{}",
        unknown_role.body
    );

    // Oversized input refuses before derivation and is not counted.
    let oversized = login(&server, winner, &"x".repeat(2000)).await;
    assert_eq!(oversized.status, StatusCode::UNAUTHORIZED);

    // Ten failures per account, then the window refuses even the right
    // password, with its retry time.
    for _ in 0..10 {
        assert_eq!(
            login(&server, winner, &strong(9)).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    let limited = login(&server, winner, &strong(1)).await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.body
    );
    assert_eq!(
        limited.body["code"],
        json!("WYRD_AUTH_429_PASSWORD_ATTEMPTS")
    );
    let retry: u64 = limited
        .headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .expect("Retry-After seconds");
    assert!((1..=900).contains(&retry), "{retry}");
    assert_eq!(
        login(&server, "late", &strong(2)).await.status,
        StatusCode::OK,
        "another account is unaffected"
    );
}

/// A User key request is bounded by Wyrd's configured body limit alone: under
/// a 4 MiB limit, a valid request padded to 3 MiB with JSON whitespace is
/// issued, past Axum's 2 MiB extraction default.
///
/// # Panics
/// Panics when the server fails to start, the User cannot be enrolled, or the
/// request is not issued with a no-store response.
#[tokio::test(flavor = "current_thread")]
async fn a_user_key_request_within_the_configured_body_limit_is_issued() {
    let server = WyrdTestServerBuilder::default()
        .with_public_url_for_test(ORIGIN)
        .with_limits_for_test(wyrd_server_foundation::LimitsConfig {
            body_bytes: 4 * 1024 * 1024,
            audio_upload_bytes: 26_214_400,
            timeout: std::time::Duration::from_secs(30),
            concurrency: 1024,
        })
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let created = enroll(&server, &admin, "viewer", "padded", &strong(1)).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let user = created.body["principal_id"].as_str().expect("id");
    let mut body =
        json!({ "name": "padded", "permission_ceiling": ["cards:read"], "expires_in": 3600 })
            .to_string();
    body.insert_str(1, &" ".repeat(3 * 1024 * 1024));
    let response = server
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/v1/tenants/test-tenant-1/principals/{user}/credentials"
                ))
                .header(header::HOST, "wyrd.test")
                .header(header::ORIGIN, ORIGIN)
                .header(
                    header::COOKIE,
                    format!(
                        "{}={}",
                        cookie_name(&acme),
                        created.cookie_value(&cookie_name(&acme))
                    ),
                )
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("request responds");
    let status = response.status();
    let cache = response.headers().get(header::CACHE_CONTROL).cloned();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let issued: Value = serde_json::from_slice(&bytes).expect("JSON body");
    assert_eq!(
        cache.as_ref().map(axum::http::HeaderValue::as_bytes),
        Some(&b"no-store"[..])
    );
    assert!(issued["credential"].is_string(), "the key is returned once");
}

/// A User key has one User owner, a stored sorted ceiling and an expiry;
/// creating one for oneself needs a recent password session; its exchange
/// carries the User's current grants narrowed to the ceiling; own listing
/// pages with a bound cursor; and revocation and suspension end it.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn user_keys_preserve_owner_scope_and_credential_lifecycle() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let created = enroll(&server, &admin, "viewer", "keyholder", &strong(1)).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let user = created.body["principal_id"]
        .as_str()
        .expect("id")
        .to_owned();
    let cookie = created.cookie_value(&cookie_name(&acme));
    let keys = format!("/v1/tenants/test-tenant-1/principals/{user}/credentials");
    let key_body = |ceiling: Value| json!({ "name": " laptop ", "permission_ceiling": ceiling, "expires_in": 3600 });

    // A User target needs a valid body within both parties' authority.
    for (body, status) in [
        (None, StatusCode::BAD_REQUEST),
        (Some(key_body(json!([]))), StatusCode::BAD_REQUEST),
        (
            Some(key_body(json!(["cards:read", "cards:read"]))),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(key_body(json!(["service_accounts:write"]))),
            StatusCode::BAD_REQUEST,
        ),
        (
            Some(
                json!({ "name": "x", "permission_ceiling": ["cards:read"], "expires_in": 31_536_001 }),
            ),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let refused = as_browser(&server, Method::POST, &keys, &acme, &cookie, body).await;
        assert_eq!(refused.status, status, "{}", refused.body);
    }

    // A recent password session creates the key; the stored row is User-owned.
    let issued = as_browser(
        &server,
        Method::POST,
        &keys,
        &acme,
        &cookie,
        Some(key_body(json!(["personal_credentials:read", "cards:read"]))),
    )
    .await;
    assert_eq!(issued.status, StatusCode::OK, "{}", issued.body);
    assert_no_store(&issued);
    let key = SecretString::from(issued.body["credential"].as_str().expect("key").to_owned());
    let key_id = Uuid::parse_str(issued.body["id"].as_str().expect("id")).expect("uuid");
    let (owner, account, name, ceiling, expires): (
        Option<Uuid>,
        Option<Uuid>,
        String,
        Value,
        bool,
    ) = sqlx::query_as(
        "SELECT user_id, service_account_id, name, permission_ceiling, expires_at IS NOT NULL \
               FROM wyrd.auth_api_keys WHERE id = $1",
    )
    .bind(key_id)
    .fetch_one(&pool)
    .await
    .expect("key stored");
    assert_eq!(owner.map(|id| id.to_string()), Some(user.clone()));
    assert_eq!(account, None);
    assert_eq!(name, "laptop");
    assert_eq!(ceiling, json!(["cards:read", "personal_credentials:read"]));
    assert!(expires);

    // The key acts as the User, narrowed to its ceiling.
    let token = server
        .exchange_api_key(&key)
        .await
        .expect("user key exchanges");
    let me = as_bearer(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/me",
        &token,
        None,
    )
    .await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body["principal_id"], json!(user));
    assert_eq!(
        me.body["permissions"],
        json!(["cards:read", "personal_credentials:read"])
    );
    let unpaged = as_bearer(&server, Method::GET, &keys, &token, None).await;
    assert_eq!(unpaged.status, StatusCode::BAD_REQUEST, "{}", unpaged.body);
    let paged = as_bearer(
        &server,
        Method::GET,
        &format!("{keys}?limit=10"),
        &token,
        None,
    )
    .await;
    assert_eq!(paged.status, StatusCode::OK, "{}", paged.body);
    assert_eq!(paged.body["credentials"][0]["name"], json!("laptop"));
    let revoke_uri = format!("{keys}/{key_id}");
    assert_eq!(
        as_bearer(&server, Method::DELETE, &revoke_uri, &token, None)
            .await
            .status,
        StatusCode::FORBIDDEN,
        "the ceiling withholds personal_credentials:write"
    );

    // A later role never widens the key.
    let granted = as_bearer(
        &server,
        Method::POST,
        "/v1/tenants/test-tenant-1/access/bindings",
        &admin,
        Some(json!({
            "subject": { "principal": { "id": user, "kind": "user" } },
            "role": "editor",
            "scope": "all",
        })),
    )
    .await;
    assert_eq!(granted.status, StatusCode::OK, "{}", granted.body);
    let token = server.exchange_api_key(&key).await.expect("exchanges");
    let me = as_bearer(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/me",
        &token,
        None,
    )
    .await;
    assert_eq!(
        me.body["permissions"],
        json!(["cards:read", "personal_credentials:read"])
    );

    let recovered = recover(&server, &acme, key.expose_secret(), Some(ORIGIN)).await;
    let body = Some(key_body(json!(["cards:read"])));
    sqlx::query(
        "UPDATE wyrd.auth_browser_sessions SET created_at = created_at - interval '6 minutes', \
                expires_at = expires_at - interval '6 minutes' WHERE session_hash = $1",
    )
    .bind(Sha256::digest(cookie.as_bytes()).to_vec())
    .execute(&pool)
    .await
    .expect("session ages");
    let stale = as_browser(&server, Method::POST, &keys, &acme, &cookie, body.clone()).await;
    assert_eq!(stale.status, StatusCode::FORBIDDEN, "{}", stale.body);
    assert_eq!(
        stale.body["code"],
        json!("WYRD_AUTH_403_RECENT_LOGIN_REQUIRED")
    );

    // Pages are newest first and complete; a cursor is bound to its principal.
    let fresh = login(&server, "keyholder", &strong(1))
        .await
        .cookie_value(&cookie_name(&acme));
    for _ in 0..2 {
        let made = as_browser(&server, Method::POST, &keys, &acme, &fresh, body.clone()).await;
        assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    }
    let first = as_browser(
        &server,
        Method::GET,
        &format!("{keys}?limit=2"),
        &acme,
        &fresh,
        None,
    )
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["credentials"].as_array().map(Vec::len), Some(2));
    let cursor = first.body["next_cursor"].as_str().expect("more").to_owned();
    let rest = as_browser(
        &server,
        Method::GET,
        &format!("{keys}?limit=2&cursor={cursor}"),
        &acme,
        &fresh,
        None,
    )
    .await;
    assert_eq!(rest.body["credentials"].as_array().map(Vec::len), Some(1));
    assert_eq!(rest.body["credentials"][0]["id"], json!(key_id.to_string()));
    assert!(rest.body.get("next_cursor").is_none(), "{}", rest.body);
    let (service_id, _) = service(&server, server.data_tenant_id(), "cursor-target").await;
    let foreign = as_bearer(
        &server,
        Method::GET,
        &format!("/v1/tenants/test-tenant-1/principals/{service_id}/credentials?cursor={cursor}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(foreign.status, StatusCode::BAD_REQUEST, "{}", foreign.body);
    let overflow = as_browser(
        &server,
        Method::GET,
        &format!("{keys}?limit=101"),
        &acme,
        &fresh,
        None,
    )
    .await;
    assert_eq!(overflow.status, StatusCode::BAD_REQUEST);

    // More than a full page of keys created at one instant pages exactly once.
    let mut expected: BTreeSet<String> = server
        .seed_user_keys(
            wyrd_runtime::PrincipalId::new(Uuid::parse_str(&user).expect("uuid")),
            105,
        )
        .await
        .expect("keys seed")
        .iter()
        .map(Uuid::to_string)
        .collect();
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(cursor) => format!("{keys}?limit=100&cursor={cursor}"),
            None => format!("{keys}?limit=100"),
        };
        let page = as_browser(&server, Method::GET, &uri, &acme, &fresh, None).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let rows = page.body["credentials"].as_array().expect("credentials");
        assert!(rows.len() <= 100);
        seen.extend(
            rows.iter()
                .map(|row| row["id"].as_str().expect("id").to_owned()),
        );
        match page.body.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
    }
    let unique: BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(unique.len(), seen.len(), "a key was listed twice");
    expected.extend(
        first.body["credentials"]
            .as_array()
            .expect("credentials")
            .iter()
            .chain(rest.body["credentials"].as_array().expect("credentials"))
            .map(|row| row["id"].as_str().expect("id").to_owned()),
    );
    assert_eq!(unique, expected);

    // Administrators keep the complete listing and the account shapes.
    let complete = as_bearer(&server, Method::GET, &keys, &admin, None).await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.body);
    let listed: BTreeSet<String> = complete.body["credentials"]
        .as_array()
        .expect("credentials")
        .iter()
        .map(|row| row["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(listed, expected);
    let account_keys = format!("/v1/tenants/test-tenant-1/principals/{service_id}/credentials");
    let with_body = as_bearer(&server, Method::POST, &account_keys, &admin, body.clone()).await;
    assert_eq!(
        with_body.status,
        StatusCode::BAD_REQUEST,
        "{}",
        with_body.body
    );
    let plain = as_bearer(&server, Method::POST, &account_keys, &admin, None).await;
    assert_eq!(plain.status, StatusCode::OK, "{}", plain.body);
    assert_no_store(&plain);
    let listed = as_bearer(&server, Method::GET, &account_keys, &admin, None).await;
    assert!(
        listed.body["credentials"][0].get("name").is_none(),
        "{}",
        listed.body
    );
    let for_user = as_bearer(&server, Method::POST, &keys, &admin, body.clone()).await;
    assert_eq!(for_user.status, StatusCode::OK, "{}", for_user.body);
    assert_no_store(&for_user);
    let service_me = as_bearer(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/me",
        &admin,
        None,
    )
    .await;
    assert_eq!(service_me.status, StatusCode::FORBIDDEN);

    // Own revocation ends the key; another User's keys stay out of reach.
    let revoked = as_browser(&server, Method::DELETE, &revoke_uri, &acme, &fresh, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{}", revoked.body);
    assert!(server.exchange_api_key(&key).await.is_err());
    let other = enroll(&server, &admin, "viewer", "neighbor", &strong(2)).await;
    let other = other.cookie_value(&cookie_name(&acme));
    let probe = as_browser(
        &server,
        Method::GET,
        &format!("{keys}?limit=5"),
        &acme,
        &other,
        None,
    )
    .await;
    assert_eq!(probe.status, StatusCode::FORBIDDEN, "{}", probe.body);

    // Suspension ends every key of the User.
    let live = SecretString::from(
        for_user.body["credential"]
            .as_str()
            .expect("key")
            .to_owned(),
    );
    superuser(
        &server,
        "UPDATE wyrd.auth_users SET status = 'suspended' WHERE id = $1",
        Uuid::parse_str(&user).expect("uuid"),
    )
    .await;
    assert!(server.exchange_api_key(&live).await.is_err());

    // A suspended account still exists: an administrator reads its keys,
    // unchanged, and is refused a new one, for a User and a Service alike.
    let kept = as_bearer(&server, Method::GET, &keys, &admin, None).await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.body);
    let refused = as_bearer(&server, Method::POST, &keys, &admin, body).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    let before = as_bearer(&server, Method::GET, &account_keys, &admin, None).await;
    let suspended = as_bearer(
        &server,
        Method::POST,
        &format!("/v1/tenants/test-tenant-1/principals/{service_id}/revoke"),
        &admin,
        Some(json!({ "principal_kind": "service", "reason": "retired" })),
    )
    .await;
    assert!(suspended.status.is_success(), "{}", suspended.body);
    let service_key =
        SecretString::from(plain.body["credential"].as_str().expect("key").to_owned());
    assert!(server.exchange_api_key(&service_key).await.is_err());
    let after = as_bearer(&server, Method::GET, &account_keys, &admin, None).await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    assert_eq!(after.body["credentials"], before.body["credentials"]);
    let refused = as_bearer(&server, Method::POST, &account_keys, &admin, None).await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    assert_eq!(refused.body["code"], "WYRD_SPEC_409_CONFLICT");
    assert!(
        recovered.status.is_client_error() && !recovered.headers.contains_key(header::SET_COOKIE),
        "personal key issued browser access ({})",
        recovered.status
    );
}

/// The one-time code a returned invitation link carries in its fragment.
///
/// # Panics
/// Panics when `issued` holds no invitation link.
fn link_code(issued: &Value) -> String {
    let link = issued["invitation_link"].as_str().expect("invitation link");
    link.split_once("#invitation=")
        .map(|(_, code)| code.to_owned())
        .expect("the code rides in the link fragment")
}

/// Without SMTP, a tenant administrator pastes a team's addresses and gets one
/// copyable single-use link per person, marked as not emailed. Pending
/// invitations list their recipients without codes; resend replaces a link and
/// voids the old one; revoke voids one; storage keeps only code verifiers.
///
/// # Panics
/// Panics when the server fails to start or any expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn an_administrator_invites_a_team_by_copied_links() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let team: Vec<String> = (0..10).map(|n| format!("person{n}@example.test")).collect();
    let viewer = json!([{ "role": "viewer", "scope": "all" }]);

    let issued = as_bearer(
        &server,
        Method::POST,
        "/v1/tenants/test-tenant-1/principals/users/invitations",
        &admin,
        Some(json!({ "recipients": team, "assignments": viewer })),
    )
    .await;
    assert_eq!(issued.status, StatusCode::CREATED, "{}", issued.body);
    assert_no_store(&issued);
    let entries = issued.body["invitations"]
        .as_array()
        .expect("one entry per recipient");
    assert_eq!(entries.len(), 10);
    let mut codes = BTreeSet::new();
    for (entry, recipient) in entries.iter().zip(&team) {
        assert_eq!(entry["invitation"]["recipient"], json!(recipient));
        assert_eq!(entry["invitation"]["assignments"], viewer);
        assert_eq!(entry["invitation"]["delivery"], json!("not_emailed"));
        let link = entry["invitation_link"].as_str().expect("link");
        assert!(
            link.starts_with(&format!("{ORIGIN}/t/{acme}/signup#invitation=")),
            "{link}"
        );
        assert!(codes.insert(link_code(entry)));
    }

    // Pending invitations show whom and what, never a code.
    let listed = as_bearer(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/users/invitations",
        &admin,
        None,
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(
        listed.body["invitations"].as_array().expect("list").len(),
        10
    );
    assert_eq!(listed.body["invitations"][0]["recipient"], json!(team[0]));
    assert!(
        codes
            .iter()
            .all(|code| !listed.body.to_string().contains(code.as_str()))
    );
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT row_to_json(i)::text FROM wyrd.auth_user_invitations i")
            .fetch_all(&pool)
            .await
            .expect("invitations read");
    assert!(
        codes
            .iter()
            .all(|code| stored.iter().all(|row| !row.contains(code.as_str())))
    );

    // A copied link enrolls its holder once.
    let signup = |code: &str, username: &str| json!({ "tenant": acme, "invitation_code": code, "username": username, "password": strong(3) });
    let first = link_code(&entries[0]);
    let enrolled = password(&server, "signup", signup(&first, "person0")).await;
    assert_eq!(enrolled.status, StatusCode::CREATED, "{}", enrolled.body);
    let replayed = password(&server, "signup", signup(&first, "again")).await;
    assert_eq!(
        replayed.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        replayed.body
    );

    // Resend replaces the link; the old one no longer enrolls.
    let second = entries[1]["invitation"]["id"].as_str().expect("id");
    let resent = as_bearer(
        &server,
        Method::POST,
        &format!("/v1/tenants/test-tenant-1/principals/users/invitations/{second}/resend"),
        &admin,
        None,
    )
    .await;
    assert_eq!(resent.status, StatusCode::OK, "{}", resent.body);
    assert_no_store(&resent);
    assert_eq!(resent.body["invitation"]["recipient"], json!(team[1]));
    assert_eq!(resent.body["invitation"]["delivery"], json!("not_emailed"));
    let fresh = link_code(&resent.body);
    assert_ne!(fresh, link_code(&entries[1]));
    let stale = password(&server, "signup", signup(&link_code(&entries[1]), "stale")).await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED, "{}", stale.body);
    let renewed = password(&server, "signup", signup(&fresh, "person1")).await;
    assert_eq!(renewed.status, StatusCode::CREATED, "{}", renewed.body);

    // Revoke voids a link; consumed and revoked invitations leave the list.
    let third = entries[2]["invitation"]["id"].as_str().expect("id");
    let revoked = as_bearer(
        &server,
        Method::DELETE,
        &format!("/v1/tenants/test-tenant-1/principals/users/invitations/{third}"),
        &admin,
        None,
    )
    .await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    let voided = password(&server, "signup", signup(&link_code(&entries[2]), "voided")).await;
    assert_eq!(voided.status, StatusCode::UNAUTHORIZED, "{}", voided.body);
    let remaining = as_bearer(
        &server,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/users/invitations",
        &admin,
        None,
    )
    .await;
    assert_eq!(
        remaining.body["invitations"]
            .as_array()
            .expect("list")
            .len(),
        7
    );
    let gone = as_bearer(
        &server,
        Method::POST,
        &format!("/v1/tenants/test-tenant-1/principals/users/invitations/{third}/resend"),
        &admin,
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.body);

    // Recipient lists are validated as a whole before anything is issued.
    for recipients in [
        json!([]),
        json!(["not-an-address"]),
        json!(["same@example.test", "same@example.test"]),
    ] {
        let refused = as_bearer(
            &server,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals/users/invitations",
            &admin,
            Some(json!({ "recipients": recipients, "assignments": viewer })),
        )
        .await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{recipients}: {}",
            refused.body
        );
        assert_eq!(refused.body["code"], json!("WYRD_SPEC_400_VALIDATION"));
    }
    assert_eq!(
        as_bearer(
            &server,
            Method::GET,
            "/v1/tenants/test-tenant-1/principals/users/invitations",
            &admin,
            None
        )
        .await
        .body["invitations"]
            .as_array()
            .expect("list")
            .len(),
        7
    );
}

/// New passwords the policy must refuse, as `(case, raw input)`: one short
/// of fifteen normalized characters (raw and after NFC folds a combining
/// accent), one past 128, and raw input past 1024 bytes, which is refused
/// rather than truncated.
fn refused_passwords() -> Vec<(&'static str, String)> {
    vec![
        ("fourteen", "amber kestrel9".to_owned()),
        (
            "fourteen after NFC",
            "amber kestrel\u{0065}\u{0301}".to_owned(),
        ),
        ("129 characters", "\u{0436}".repeat(129)),
        ("over 1024 bytes", "\u{0436}".repeat(513)),
    ]
}

/// New passwords the policy must admit, as `(case, raw input)`: exactly
/// fifteen characters, and 128 non-ASCII characters.
fn admitted_passwords() -> Vec<(&'static str, String)> {
    vec![
        ("fifteen", "amber kestrel94".to_owned()),
        ("128 Unicode", "\u{0436}".repeat(127) + "\u{00e9}"),
    ]
}

/// Assert `response` refuses `secret` as invalid `field` without echoing it.
///
/// # Panics
/// Panics when the refusal differs or carries the secret.
fn assert_refused(response: &BrowserResponse, case: &str, field: &str, secret: &str) {
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{case}: {}",
        response.body
    );
    assert_eq!(
        response.body["code"],
        json!("WYRD_SPEC_400_VALIDATION"),
        "{case}"
    );
    assert_eq!(response.body["details"]["field"], json!(field), "{case}");
    assert!(
        !response.body.to_string().contains(secret),
        "{case}: the refusal echoes the password"
    );
}

/// Every existing local password path — direct creation, invited
/// enrollment, change and administrator reset — refuses fewer than fifteen
/// normalized characters, more than 128, and oversized input, and admits
/// fifteen characters and 128 Unicode characters, never echoing a password.
///
/// # Panics
/// Panics when the server fails to start or a path applies another policy.
#[tokio::test(flavor = "current_thread")]
async fn every_password_path_holds_the_fifteen_character_minimum() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let create = |username: &str, secret: &str| {
        json!({
            "username": username,
            "password": secret,
            "assignments": [{ "role": "viewer", "scope": "all" }],
        })
    };

    // Direct creation.
    for (case, secret) in refused_passwords() {
        let refused = as_bearer(
            &server,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals/users",
            &admin,
            Some(create("direct", &secret)),
        )
        .await;
        assert_refused(&refused, case, "password", &secret);
    }
    for (n, (case, secret)) in admitted_passwords().into_iter().enumerate() {
        let created = as_bearer(
            &server,
            Method::POST,
            "/v1/tenants/test-tenant-1/principals/users",
            &admin,
            Some(create(&format!("direct{n}"), &secret)),
        )
        .await;
        assert_eq!(
            created.status,
            StatusCode::CREATED,
            "{case}: {}",
            created.body
        );
        assert!(!created.body.to_string().contains(&secret), "{case}");
    }

    // Invited enrollment.
    for (case, secret) in refused_passwords() {
        let refused = enroll(&server, &admin, "viewer", "invited", &secret).await;
        assert_refused(&refused, case, "password", &secret);
    }
    for (n, (case, secret)) in admitted_passwords().into_iter().enumerate() {
        let created = enroll(&server, &admin, "viewer", &format!("invited{n}"), &secret).await;
        assert_eq!(
            created.status,
            StatusCode::CREATED,
            "{case}: {}",
            created.body
        );
        assert!(!created.body.to_string().contains(&secret), "{case}");
    }

    // Change, from a live password session.
    let enrolled = enroll(&server, &admin, "viewer", "changer", &strong(1)).await;
    assert_eq!(enrolled.status, StatusCode::CREATED, "{}", enrolled.body);
    let user = enrolled.body["principal_id"]
        .as_str()
        .expect("id")
        .to_owned();
    let mut current = strong(1);
    for (case, secret) in refused_passwords() {
        let session = login(&server, "changer", &current).await;
        let refused = as_browser(
            &server,
            Method::POST,
            "/auth/browser/password/change",
            &acme,
            &session.cookie_value(&cookie_name(&acme)),
            Some(json!({ "tenant": acme, "current_password": current, "new_password": secret })),
        )
        .await;
        assert_refused(&refused, case, "new_password", &secret);
    }
    for (case, secret) in admitted_passwords() {
        let session = login(&server, "changer", &current).await;
        let changed = as_browser(
            &server,
            Method::POST,
            "/auth/browser/password/change",
            &acme,
            &session.cookie_value(&cookie_name(&acme)),
            Some(json!({ "tenant": acme, "current_password": current, "new_password": secret })),
        )
        .await;
        assert_eq!(
            changed.status,
            StatusCode::NO_CONTENT,
            "{case}: {}",
            changed.body
        );
        current = secret;
    }

    // Administrator reset redemption.
    let reset_uri = format!("/v1/tenants/test-tenant-1/principals/users/{user}/password-reset");
    let issued = as_bearer(&server, Method::POST, &reset_uri, &admin, None).await;
    assert_eq!(issued.status, StatusCode::CREATED, "{}", issued.body);
    let reset = |secret: &str| json!({ "tenant": acme, "reset_code": issued.body["reset_code"], "new_password": secret });
    for (case, secret) in refused_passwords() {
        let refused = password(&server, "reset", reset(&secret)).await;
        assert_refused(&refused, case, "new_password", &secret);
    }
    for (case, secret) in admitted_passwords() {
        let issued = as_bearer(&server, Method::POST, &reset_uri, &admin, None).await;
        let done = password(
            &server,
            "reset",
            json!({ "tenant": acme, "reset_code": issued.body["reset_code"], "new_password": secret }),
        )
        .await;
        assert_eq!(done.status, StatusCode::NO_CONTENT, "{case}: {}", done.body);
        assert_eq!(
            login(&server, "changer", &secret).await.status,
            StatusCode::OK,
            "{case}: the reset password signs in"
        );
    }
}

/// A working machine credential authenticates a client but cannot establish browser authority.
///
/// # Panics
/// Panics when the credential is unusable or the removed recovery operation issues a session.
#[tokio::test]
async fn console_service_key_is_headless_only() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let (_, key) = service(&server, server.data_tenant_id(), "console-client").await;
    server
        .exchange_api_key(&key)
        .await
        .expect("headless exchange succeeds");
    let response = recover(
        &server,
        server.pg_fixture().tenant_slug(),
        key.expose_secret(),
        Some(ORIGIN),
    )
    .await;
    assert!(
        !response.headers.contains_key(header::SET_COOKIE),
        "machine key minted a browser cookie"
    );
    assert!(
        response.status.is_client_error(),
        "machine key accepted at browser entry"
    );
    server.shutdown().await.expect("server shuts down");
}

/// Two live workspace sessions coexist in one browser jar: unfiltered session
/// metadata enumerates both without merging, filtered reads select only the
/// requested workspace, duplicate cookies for the same workspace are refused
/// across session metadata, password change, email request, and the shared
/// permission catalog, and logout revokes only the selected workspace.
///
/// # Panics
/// Panics when cookie selection merges workspaces, fails to reject duplicates,
/// or leaks across tenants.
#[tokio::test(flavor = "current_thread")]
async fn browser_session_cookie_selection_on_shared_catalog_and_two_workspaces() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let acme = server.pg_fixture().tenant_slug().to_owned();
    let beta_id = server.seed_tenant("beta").await.expect("tenant seeds");
    let acme_admin = admin_bearer(&server, server.data_tenant_id()).await;
    let beta_admin = admin_bearer(&server, beta_id).await;
    let acme_enrolled = enroll(&server, &acme_admin, "viewer", "two-acme", &strong(1)).await;
    let beta_enrolled = enroll_in(
        &server,
        &beta_admin,
        "beta",
        "admin",
        "two-beta",
        &strong(2),
    )
    .await;
    let acme_cookie = (
        cookie_name(&acme),
        acme_enrolled.cookie_value(&cookie_name(&acme)),
    );
    let beta_cookie = (
        cookie_name("beta"),
        beta_enrolled.cookie_value(&cookie_name("beta")),
    );
    let both = vec![acme_cookie.clone(), beta_cookie.clone()];

    // Unfiltered session metadata returns both live sessions separately.
    let enumerated = read(&server, "", both.clone()).await;
    assert_eq!(enumerated.status, StatusCode::OK, "{}", enumerated.body);
    let list = enumerated.body["sessions"].as_array().expect("sessions");
    assert_eq!(list.len(), 2, "{}", enumerated.body);
    let tenants: BTreeSet<&str> = list.iter().filter_map(|s| s["tenant"].as_str()).collect();
    assert_eq!(tenants, BTreeSet::from([acme.as_str(), "beta"]));

    // Filtered session metadata returns only the selected workspace.
    let filtered = read(&server, &format!("?tenant={acme}"), both.clone()).await;
    assert_eq!(filtered.status, StatusCode::OK, "{}", filtered.body);
    assert_eq!(filtered.body["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(filtered.body["sessions"][0]["tenant"], json!(acme));

    // Shared permission catalog selects only `?tenant=<key>` and ignores the
    // unrelated workspace cookie.
    let catalog = api(
        &server,
        Method::GET,
        &format!("/v1/access/permissions?tenant={acme}"),
        None,
        both.clone(),
        None,
    )
    .await;
    assert_eq!(catalog.status, StatusCode::OK, "{}", catalog.body);
    assert_eq!(
        catalog
            .headers
            .get(header::CACHE_CONTROL)
            .map(axum::http::HeaderValue::as_bytes),
        Some(&b"no-store"[..])
    );
    let mislabeled = api(
        &server,
        Method::GET,
        &format!("/v1/access/permissions?tenant={acme}"),
        None,
        vec![(cookie_name(&acme), beta_cookie.1.clone())],
        None,
    )
    .await;
    assert_eq!(
        mislabeled.status,
        StatusCode::NOT_FOUND,
        "{}",
        mislabeled.body
    );

    // Cookie requests to the shared catalog without `?tenant=` are refused.
    let missing_tenant = api(
        &server,
        Method::GET,
        "/v1/access/permissions",
        None,
        both.clone(),
        None,
    )
    .await;
    assert_eq!(
        missing_tenant.status,
        StatusCode::BAD_REQUEST,
        "{}",
        missing_tenant.body
    );
    assert_eq!(
        missing_tenant.body["details"]["reason"],
        json!("tenant_required")
    );

    // Duplicate `?tenant=` parameters are refused on cookie requests.
    let dup_tenant = api(
        &server,
        Method::GET,
        &format!("/v1/access/permissions?tenant={acme}&tenant=beta"),
        None,
        both.clone(),
        None,
    )
    .await;
    assert_eq!(
        dup_tenant.status,
        StatusCode::BAD_REQUEST,
        "{}",
        dup_tenant.body
    );
    assert_eq!(
        dup_tenant.body["details"]["reason"],
        json!("tenant_ambiguous")
    );

    // Bearer requests derive tenant/principal strictly from the verified bearer
    // and ignore `?tenant=`, including precedence over valid cookies on refusal.
    let bearer_no_query = api(
        &server,
        Method::GET,
        "/v1/access/permissions",
        None,
        Vec::new(),
        Some(&acme_admin),
    )
    .await;
    assert_eq!(
        bearer_no_query.status,
        StatusCode::OK,
        "{}",
        bearer_no_query.body
    );
    let bearer_other_query = api(
        &server,
        Method::GET,
        "/v1/access/permissions?tenant=does-not-exist",
        None,
        both.clone(),
        Some(&acme_admin),
    )
    .await;
    assert_eq!(
        bearer_other_query.status,
        StatusCode::OK,
        "{}",
        bearer_other_query.body
    );
    for query in ["?tenant=a&tenant=b", "?tenant=INVALID%21"] {
        let bearer_ignored = api(
            &server,
            Method::GET,
            &format!("/v1/access/permissions{query}"),
            None,
            both.clone(),
            Some(&acme_admin),
        )
        .await;
        assert_eq!(
            bearer_ignored.status,
            StatusCode::OK,
            "{query}: {}",
            bearer_ignored.body
        );
    }
    let invalid_bearer = api(
        &server,
        Method::GET,
        &format!("/v1/access/permissions?tenant={acme}"),
        None,
        both.clone(),
        Some("not-a-valid-jwt"),
    )
    .await;
    assert_eq!(
        invalid_bearer.status,
        StatusCode::BAD_REQUEST,
        "{}",
        invalid_bearer.body
    );
    assert_eq!(
        invalid_bearer.body["code"],
        json!("WYRD_AUTH_400_BAD_TOKEN_FORMAT")
    );

    // Duplicate cookies for the requested workspace are refused everywhere.
    let dup = vec![acme_cookie.clone(), acme_cookie.clone()];
    for (method, uri, origin, body) in [
        (
            Method::GET,
            format!("/auth/browser/session?tenant={acme}"),
            None,
            None,
        ),
        (
            Method::GET,
            format!("/v1/access/permissions?tenant={acme}"),
            None,
            None,
        ),
        (
            Method::POST,
            "/auth/browser/password/change".to_owned(),
            Some(ORIGIN),
            Some(json!({
                "tenant": acme,
                "current_password": strong(1),
                "new_password": strong(3),
            })),
        ),
        (
            Method::POST,
            "/auth/browser/email/request".to_owned(),
            Some(ORIGIN),
            Some(json!({ "tenant": acme, "email": "ada@example.test" })),
        ),
        (
            Method::POST,
            "/auth/browser/logout".to_owned(),
            Some(ORIGIN),
            Some(json!({ "tenant": acme })),
        ),
    ] {
        let refused = send(
            &server,
            BrowserRequest {
                method,
                uri: &uri,
                origin,
                cookies: dup.clone(),
                body,
            },
        )
        .await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{uri}: {}",
            refused.body
        );
        assert_eq!(
            refused.body["details"]["reason"],
            json!("browser_session_ambiguous"),
            "{uri}"
        );
    }

    // Duplicate-cookie POST /auth/device is also refused before approval.
    let device_dup = server
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/device")
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(
                    header::COOKIE,
                    format!(
                        "{}={}; {}={}",
                        acme_cookie.0, acme_cookie.1, acme_cookie.0, acme_cookie.1
                    ),
                )
                .body(Body::from(format!(
                    "tenant={acme}&user_code=AAAA-BBBB&decision=approve"
                )))
                .expect("device form builds"),
        )
        .await
        .expect("device form responds");
    assert_eq!(device_dup.status(), StatusCode::BAD_REQUEST);
    let device_dup_bytes = to_bytes(device_dup.into_body(), 1 << 20)
        .await
        .expect("body reads");
    let device_dup_body: Value = serde_json::from_slice(&device_dup_bytes).expect("problem json");
    assert_eq!(
        device_dup_body["details"]["reason"],
        json!("browser_session_ambiguous")
    );

    // Refused duplicate-cookie logout revoked neither workspace session.
    let still_live = read(&server, &format!("?tenant={acme}"), vec![acme_cookie]).await;
    assert_eq!(still_live.status, StatusCode::OK, "{}", still_live.body);
    assert_eq!(
        still_live.body["sessions"].as_array().map(Vec::len),
        Some(1)
    );

    // Logging out of `acme` ends only `acme` and leaves `beta` live.
    let logout = send(
        &server,
        BrowserRequest {
            method: Method::POST,
            uri: "/auth/browser/logout",
            origin: Some(ORIGIN),
            cookies: both.clone(),
            body: Some(json!({ "tenant": acme })),
        },
    )
    .await;
    assert_eq!(logout.status, StatusCode::NO_CONTENT);
    let after = read(&server, "", both).await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    let remaining = after.body["sessions"].as_array().expect("sessions");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["tenant"], json!("beta"));

    server.shutdown().await.expect("server shuts down");
}

/// An already-persisted `ApiKey`-anchored browser session row is refused on
/// every browser session resolution path, while headless `/auth/token` exchange
/// for that API key continues to work.
///
/// # Panics
/// Panics if the legacy `ApiKey` browser session authorizes or headless token
/// exchange stops working.
#[tokio::test(flavor = "current_thread")]
async fn persisted_api_key_browser_session_is_rejected() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.pg_fixture().tenant_slug().to_owned();
    let (principal_id, key) = service(&server, server.data_tenant_id(), "legacy-browser-key").await;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let api_key_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM wyrd.auth_api_keys WHERE data_tenant_id = $1 AND principal_id = $2",
    )
    .bind(server.data_tenant_id().as_uuid())
    .bind(principal_id)
    .fetch_one(&pool)
    .await
    .expect("api key row exists");
    let raw_cookie = "legacy-persisted-api-key-session-cookie";
    let digest = Sha256::digest(raw_cookie.as_bytes()).to_vec();
    sqlx::query(
        "INSERT INTO wyrd.auth_browser_sessions \
            (session_hash, data_tenant_id, principal_id, api_key_id, expires_at) \
         VALUES ($1, $2, $3, $4, statement_timestamp() + interval '12 hours')",
    )
    .bind(&digest)
    .bind(server.data_tenant_id().as_uuid())
    .bind(principal_id)
    .bind(api_key_id)
    .execute(&pool)
    .await
    .expect("legacy session row inserted");

    let jar = vec![(cookie_name(&tenant), raw_cookie.to_owned())];
    let metadata = read(&server, &format!("?tenant={tenant}"), jar.clone()).await;
    assert_eq!(
        metadata.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        metadata.body
    );
    let catalog = api(
        &server,
        Method::GET,
        &format!("/v1/access/permissions?tenant={tenant}"),
        None,
        jar,
        None,
    )
    .await;
    assert_eq!(catalog.status, StatusCode::UNAUTHORIZED, "{}", catalog.body);

    // Headless exchange for the same key continues to work.
    server
        .exchange_api_key(&key)
        .await
        .expect("headless exchange succeeds");
    server.shutdown().await.expect("server shuts down");
}

/// When the browser-session store is unavailable, CLI device approval fails
/// with `503 WYRD_AUTH_503_VERIFY_UNAVAILABLE` rather than treating the caller
/// as signed out.
///
/// # Panics
/// Panics if the outage is swallowed or cleared as an unauthenticated session.
#[tokio::test(flavor = "current_thread")]
async fn cli_login_propagates_unavailable_browser_session_store() {
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.pg_fixture().tenant_slug().to_owned();
    let admin = admin_bearer(&server, server.data_tenant_id()).await;
    let enrolled = enroll(&server, &admin, "admin", "device-outage", &strong(1)).await;
    let cookie = [(
        cookie_name(&tenant),
        enrolled.cookie_value(&cookie_name(&tenant)),
    )];

    server.state().postgres.wyrd().app_pool().close().await;
    let outage = server
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/auth/device")
                .header(header::ORIGIN, ORIGIN)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("{}={}", cookie[0].0, cookie[0].1))
                .body(Body::from(format!(
                    "tenant={tenant}&user_code=AAAA-BBBB&decision=approve"
                )))
                .expect("device form builds"),
        )
        .await
        .expect("device form responds");
    let outage_status = outage.status();
    let outage_bytes = to_bytes(outage.into_body(), 1 << 20)
        .await
        .expect("body reads");
    let outage_body: Value = serde_json::from_slice(&outage_bytes).expect("problem json");
    assert_eq!(
        outage_status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{outage_body}"
    );
    assert_eq!(
        outage_body["code"],
        json!("WYRD_AUTH_503_VERIFY_UNAVAILABLE")
    );
}

/// Measure all five Account HTTP operations (`session`, `profile`, `credentials`
/// page 1 + cursor page 2, `methods`, `sessions`) with request-scoped
/// `StatementCapture` and Oracle submission probes at 1 and 55 credentials.
///
/// Proves positive SQL and Oracle probe controls fire, exact independently
/// seeded credential IDs and descending order across real pagination, zero
/// per-row SQL growth between 1 and 55 credentials, zero Bifrost/Oracle
/// submissions on every Account read, and an index-backed EXPLAIN plan without
/// sort or sequential scan on `wyrd.auth_api_keys`.
///
/// # Panics
/// Panics if probes fail to fire, credential order/pagination disagrees with
/// seeded rows, statement count grows with row count, any Bifrost submission
/// occurs, or the `auth_api_keys` page query lacks its index scan.
#[tokio::test]
async fn console_account_read_budget_and_zero_bifrost() {
    use tracing::Instrument as _;

    let capture = wyrd_testing::StatementCapture::installed(&[
        "account.request",
        "session",
        "methods",
        "current_user",
        "list_credentials",
    ]);
    let server = WyrdTestServer::builder()
        .with_public_url_for_test(ORIGIN)
        .start_in_process()
        .await
        .expect("server starts");
    let tenant = server.pg_fixture().tenant_slug().to_owned();
    let tenant_id = server.data_tenant_id();
    let admin = admin_bearer(&server, tenant_id).await;
    let password = strong(1);
    let enrolled = enroll(&server, &admin, "viewer", "acct-budget", &password).await;
    let principal_id = uuid::Uuid::parse_str(
        enrolled.body["principal_id"]
            .as_str()
            .expect("principal_id"),
    )
    .expect("principal uuid");
    let cookie = wyrd_testing::human_login::oneshot_password_cookie(
        &server,
        ORIGIN,
        &tenant,
        "acct-budget",
        &password,
    )
    .await
    .expect("password login cookie");

    let measure = async |uri: &str| {
        capture.take();
        let _ = capture.take_submissions();
        let _ = capture.take_tenant_bindings();
        let response = server
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .expect("request builds"),
            )
            .instrument(tracing::info_span!("account.request"))
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        let body: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|err| panic!("{uri} ({status}) non-json body: {err}"));
        let stmts = capture.take();
        let subs = capture.take_submissions();
        let bindings = capture.take_tenant_bindings();
        (status, body, stmts, subs, bindings)
    };

    // Positive probe controls: verify SQL, tenant-binding, and Oracle submission probes fire.
    let (probe_status, _, probe_sql, _, probe_bindings) =
        measure(&format!("/v1/tenants/{tenant}/principals/me")).await;
    assert_eq!(probe_status, StatusCode::OK);
    assert!(
        !probe_sql.is_empty(),
        "positive SQL probe must observe real Postgres work"
    );
    assert_eq!(
        probe_bindings, 2,
        "positive tenant-binding probe must observe both TenantConn bindings"
    );
    capture.take();
    let _ = capture.take_submissions();
    let _ = capture.take_tenant_bindings();
    let oracle_resp = server
        .oneshot_authenticated(
            &admin,
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v1/tenants/{tenant}/query"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "sql": "SELECT count(*) AS n FROM bifrost.verification.executions" })
                        .to_string(),
                ))
                .expect("oracle probe builds"),
        )
        .instrument(tracing::info_span!("account.request"))
        .await
        .expect("oracle probe responds");
    assert_eq!(oracle_resp.status(), StatusCode::OK);
    let _ = to_bytes(oracle_resp.into_body(), 1 << 20)
        .await
        .expect("oracle probe body");
    assert_eq!(
        capture.take_submissions(),
        1,
        "positive Oracle probe must observe 1 Gate submission"
    );
    capture.take();

    // Seed 1 credential first, measure all 5 Account operations, then seed 54
    // more (total 55) and confirm constant SQL counts + real cursor paging.
    let mut seed_conn = server
        .tenant_conn_for(tenant_id)
        .await
        .expect("tenant conn");
    let insert_key = async |conn: &mut wyrd_sql::TenantConn<'_>, ordinal: i64| -> uuid::Uuid {
        sqlx::query_scalar(
            r#"
            INSERT INTO wyrd.auth_api_keys (
                id, data_tenant_id, principal_id, user_id, prefix, key_hash,
                sub_principal_id, act_principal_id, name, permission_ceiling,
                created_at, expires_at
            )
            VALUES (
                gen_random_uuid(), $1, $2, $2,
                'wyrd_sk_acct_' || gen_random_uuid(), md5(gen_random_uuid()::text),
                $2, $2, $3, '["cards:read"]',
                statement_timestamp() - make_interval(secs => $4::double precision),
                statement_timestamp() + interval '30 days'
            )
            RETURNING id
            "#,
        )
        .bind(tenant_id.as_uuid())
        .bind(principal_id)
        .bind(format!("acct-key-{ordinal:02}"))
        .bind((100 - ordinal) as f64)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("insert key")
    };
    let mut expected_ids = vec![insert_key(&mut seed_conn, 1).await.to_string()];
    seed_conn.commit().await.expect("commit 1 key");

    // Warm session/authority caches once before capturing steady-state counts.
    for uri in [
        format!("/auth/browser/session?tenant={tenant}"),
        format!("/v1/tenants/{tenant}/principals/me"),
        format!("/v1/tenants/{tenant}/principals/{principal_id}/credentials?limit=50"),
        format!("/auth/browser/methods?tenant={tenant}"),
        "/auth/browser/session".to_owned(),
    ] {
        let (status, _, _, _, _) = measure(&uri).await;
        assert_eq!(status, StatusCode::OK, "warm {uri}");
    }

    // Classify every captured SQLx statement by its actual handler span and
    // whitespace-normalized SQL shape. Tenant bindings (`TenantConn::acquire`
    // via `begin_with("SELECT set_config(...); BEGIN")`) are measured
    // independently through `wyrd_sql::tenant_binding` (`take_tenant_bindings`),
    // keeping SQLx totals at their historical definition (9/9/10/8/9 and 10).
    // Any unexpected SQL, rollback, or separately emitted `BEGIN`/`set_config`
    // falls into `unclassified` and fails exact work-class equality.
    let classify_account_sql =
        |stmts: &[(String, String)]| -> std::collections::BTreeMap<&'static str, usize> {
            let mut buckets = std::collections::BTreeMap::new();
            for (span, stmt) in stmts {
                let normalized = stmt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_ascii_lowercase();
                let sql = normalized.trim_end_matches(';');
                let bucket = if sql == "commit" {
                    "tx_commit"
                } else if sql == "select platform.tenant_admits_credentials($1)" {
                    "tenant_admission"
                } else if sql.contains("from platform.tenants")
                    && sql.contains("where data_tenant_id = $1")
                {
                    "directory_lookup"
                } else if sql == "select platform.resolve_tenant_by_slug($1)" {
                    "slug_resolution"
                } else if sql.contains("from wyrd.auth_browser_sessions") {
                    "session_validation"
                } else if sql.contains("from wyrd.auth_authorization_revisions")
                    && sql.contains("from wyrd.auth_role_bindings")
                    && sql.contains("from wyrd.auth_group_memberships")
                    && sql.contains("from wyrd.auth_api_keys")
                {
                    "authorization_snapshot"
                } else if span == "list_credentials"
                    && sql.contains("from wyrd.auth_api_keys")
                    && sql.contains("($2::timestamptz is null or (created_at, id) < ($2, $3))")
                    && sql.contains("order by created_at desc, id desc")
                    && sql.contains("limit $4")
                {
                    "credential_page_read"
                } else if span == "list_credentials"
                    && sql.contains("from wyrd.auth_service_accounts")
                    && sql.contains("where data_tenant_id = $1 and id = $2")
                {
                    "credential_target_sa"
                } else if span == "list_credentials"
                    && sql.contains("from wyrd.auth_users")
                    && sql.contains("where data_tenant_id = wyrd.current_tenant() and id = $1")
                {
                    "credential_target_user"
                } else if span == "current_user"
                    && sql.contains("from wyrd.auth_users u")
                    && sql.contains("as identity_issuer")
                {
                    "profile_read"
                } else if span == "session"
                    && sql == "select username from wyrd.auth_users where id = $1"
                {
                    "session_username_read"
                } else if sql.contains("from wyrd.auth_users")
                    && sql.contains("where data_tenant_id = wyrd.current_tenant() and id = $1")
                {
                    "auth_principal_lookup"
                } else if span == "methods"
                    && sql.contains("from wyrd.auth_human_connections")
                    && sql.contains("where state = $1 and removed_at is null")
                {
                    "methods_oidc_connections"
                } else if span == "methods"
                    && sql == "select require_company_sso, revision from wyrd.auth_login_policies"
                {
                    "methods_login_policy"
                } else if span == "methods" && sql.contains("from platform.social_providers") {
                    "methods_social_providers"
                } else if span == "methods"
                    && sql.contains("from platform.login_settings")
                    && sql.contains("password_enabled")
                {
                    "methods_platform_settings"
                } else if span == "methods"
                    && sql.contains("from platform.login_settings")
                    && sql.contains("where smtp_host is not null")
                {
                    "methods_mail_settings"
                } else if sql.contains("from platform.login_settings")
                    && sql.contains("password_enabled")
                {
                    "auth_login_settings"
                } else {
                    "unclassified"
                };
                *buckets.entry(bucket).or_insert(0) += 1;
            }
            buckets
        };

    // Exact fixed SQL budgets per Account operation (SQLx total, exact
    // per-work-class counts with zero unclassified statements, plus exact
    // independent `TenantConn::acquire` binding count).
    let session_buckets = std::collections::BTreeMap::from([
        ("auth_login_settings", 1usize),
        ("auth_principal_lookup", 1usize),
        ("authorization_snapshot", 1usize),
        ("directory_lookup", 1usize),
        ("session_username_read", 1usize),
        ("session_validation", 1usize),
        ("tenant_admission", 1usize),
        ("tx_commit", 2usize),
    ]);
    let profile_buckets = std::collections::BTreeMap::from([
        ("auth_login_settings", 1usize),
        ("auth_principal_lookup", 1usize),
        ("authorization_snapshot", 1usize),
        ("directory_lookup", 1usize),
        ("profile_read", 1usize),
        ("session_validation", 1usize),
        ("tenant_admission", 1usize),
        ("tx_commit", 2usize),
    ]);
    let credentials_buckets = std::collections::BTreeMap::from([
        ("auth_login_settings", 1usize),
        ("auth_principal_lookup", 1usize),
        ("authorization_snapshot", 1usize),
        ("credential_page_read", 1usize),
        ("credential_target_sa", 1usize),
        ("credential_target_user", 1usize),
        ("session_validation", 1usize),
        ("tenant_admission", 1usize),
        ("tx_commit", 2usize),
    ]);
    let methods_buckets = std::collections::BTreeMap::from([
        ("methods_login_policy", 1usize),
        ("methods_mail_settings", 1usize),
        ("methods_oidc_connections", 1usize),
        ("methods_platform_settings", 1usize),
        ("methods_social_providers", 1usize),
        ("slug_resolution", 1usize),
        ("tx_commit", 2usize),
    ]);
    let pinned_budgets = [
        (
            format!("/auth/browser/session?tenant={tenant}"),
            9usize,
            2usize,
            session_buckets.clone(),
        ),
        (
            format!("/v1/tenants/{tenant}/principals/me"),
            9usize,
            2usize,
            profile_buckets,
        ),
        (
            format!("/v1/tenants/{tenant}/principals/{principal_id}/credentials?limit=50"),
            10usize,
            2usize,
            credentials_buckets.clone(),
        ),
        (
            format!("/auth/browser/methods?tenant={tenant}"),
            8usize,
            2usize,
            methods_buckets,
        ),
        (
            "/auth/browser/session".to_owned(),
            9usize,
            2usize,
            session_buckets,
        ),
    ];

    for (uri, expected_total, expected_bindings, expected_buckets) in &pinned_budgets {
        let (status, body, stmts, subs, bindings) = measure(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(subs, 0, "{uri} must issue zero Bifrost submissions");
        assert_eq!(
            bindings, *expected_bindings,
            "{uri} tenant binding count deviated from pinned budget"
        );
        let buckets = classify_account_sql(&stmts);
        assert_eq!(
            buckets.get("unclassified").copied().unwrap_or(0),
            0,
            "{uri} contained unclassified SQL statements: {stmts:?}"
        );
        assert_eq!(
            stmts.len(),
            *expected_total,
            "{uri} SQL total deviated from pinned budget: {buckets:?}"
        );
        assert_eq!(
            &buckets, expected_buckets,
            "{uri} SQL work classes deviated from pinned budget"
        );
        if uri.contains("/credentials?") {
            let ids: Vec<String> = body["credentials"]
                .as_array()
                .expect("credentials array")
                .iter()
                .map(|row| row["id"].as_str().expect("id").to_owned())
                .collect();
            assert_eq!(ids, expected_ids);
            assert!(body["next_cursor"].is_null());
        }
    }

    // Add 54 more keys (total 55) with strictly increasing created_at timestamps.
    let mut seed_conn = server
        .tenant_conn_for(tenant_id)
        .await
        .expect("tenant conn");
    for ordinal in 2..=55 {
        expected_ids.push(insert_key(&mut seed_conn, ordinal).await.to_string());
    }
    seed_conn.commit().await.expect("commit 55 keys");
    expected_ids.reverse(); // API returns newest-first (created_at DESC, id DESC)

    let mut page1_cursor = String::new();
    for (uri, expected_total, expected_bindings, expected_buckets) in &pinned_budgets {
        let (status, body, stmts, subs, bindings) = measure(uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(subs, 0, "{uri} at 55 must issue zero Bifrost submissions");
        assert_eq!(
            bindings, *expected_bindings,
            "{uri} tenant binding count at 55 deviated from pinned budget"
        );
        let buckets_55 = classify_account_sql(&stmts);
        assert_eq!(
            stmts.len(),
            *expected_total,
            "{uri} SQL total at 55 deviated from pinned budget: {buckets_55:?}"
        );
        assert_eq!(
            &buckets_55, expected_buckets,
            "{uri} SQL buckets at 55 deviated from pinned budget"
        );
        if uri.contains("/credentials?") {
            let ids: Vec<String> = body["credentials"]
                .as_array()
                .expect("credentials array")
                .iter()
                .map(|row| row["id"].as_str().expect("id").to_owned())
                .collect();
            assert_eq!(ids, expected_ids[..50]);
            page1_cursor = body["next_cursor"]
                .as_str()
                .expect("next_cursor past 50 keys")
                .to_owned();
        }
    }

    // Real page-2 cursor continuation must return the exact remaining 5 keys
    // with the same pinned SQL count, work classes, tenant bindings, and zero
    // Bifrost submissions.
    let page2_uri = format!(
        "/v1/tenants/{tenant}/principals/{principal_id}/credentials?limit=50&cursor={}",
        url::form_urlencoded::byte_serialize(page1_cursor.as_bytes()).collect::<String>()
    );
    let (status, page2, stmts_page2, subs_page2, bindings_page2) = measure(&page2_uri).await;
    assert_eq!(status, StatusCode::OK, "{page2}");
    assert_eq!(subs_page2, 0);
    assert_eq!(bindings_page2, 2usize);
    let buckets_page2 = classify_account_sql(&stmts_page2);
    assert_eq!(stmts_page2.len(), 10usize);
    assert_eq!(buckets_page2, credentials_buckets);
    let page2_ids: Vec<String> = page2["credentials"]
        .as_array()
        .expect("page2 credentials")
        .iter()
        .map(|row| row["id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(page2_ids, expected_ids[50..]);
    assert!(page2["next_cursor"].is_null());

    // EXPLAIN check under normal planner settings (never disabling seqscan):
    // seed 5,000 rows, ANALYZE, and run the exact cursor-paginated query from
    // `wyrd-sql/src/queries/auth/api_keys.rs::page_api_key_metadata`.
    let noise_enrolled = enroll(&server, &admin, "viewer", "acct-noise", &password).await;
    let noise_principal = uuid::Uuid::parse_str(
        noise_enrolled.body["principal_id"]
            .as_str()
            .expect("noise principal_id"),
    )
    .expect("noise principal uuid");
    let mut bulk_conn = server
        .tenant_conn_for(tenant_id)
        .await
        .expect("bulk seed conn");
    sqlx::query(
        r#"
        INSERT INTO wyrd.auth_api_keys (
            id, data_tenant_id, principal_id, user_id, prefix, key_hash,
            sub_principal_id, act_principal_id, name, permission_ceiling,
            created_at, expires_at
        )
        SELECT gen_random_uuid(), $1, $2, $2,
               'wyrd_sk_bulk_' || gen_random_uuid(), md5(gen_random_uuid()::text),
               $2, $2, 'bulk-' || n, '["cards:read"]',
               statement_timestamp() - make_interval(secs => n::double precision),
               statement_timestamp() + interval '30 days'
          FROM generate_series(1, 5000) AS n
        "#,
    )
    .bind(tenant_id.as_uuid())
    .bind(noise_principal)
    .execute(&mut **bulk_conn.transaction())
    .await
    .expect("bulk insert 5000 api keys");
    bulk_conn.commit().await.expect("bulk commit");

    // ANALYZE needs MAINTAIN privileges; run it on the fixture superuser pool,
    // then run the EXACT production SQL on `TenantConn` (restricted RLS role).
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture superuser pool");
    sqlx::query("ANALYZE wyrd.auth_api_keys")
        .execute(&superuser)
        .await
        .expect("analyze auth_api_keys");
    let mut explain_conn = server
        .tenant_conn_for(tenant_id)
        .await
        .expect("explain conn");
    // Run the EXACT production SQL from `wyrd-sql/src/queries/auth/api_keys.rs::page_api_key_metadata`
    // inside `TenantConn` (production RLS role + tenant context, no extra WHERE predicate,
    // normal planner settings with seqscan enabled).
    let (plan,): (Value,) = sqlx::query_as(
        "EXPLAIN (FORMAT JSON) \
         SELECT id, prefix, created_at, expires_at, revoked_at, last_used_at, name, permission_ceiling \
           FROM wyrd.auth_api_keys \
          WHERE principal_id = $1 \
            AND ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3)) \
          ORDER BY created_at DESC, id DESC \
          LIMIT $4",
    )
    .bind(principal_id)
    .bind(Option::<chrono::DateTime<chrono::Utc>>::None)
    .bind(Option::<uuid::Uuid>::None)
    .bind(51_i64)
    .fetch_one(&mut **explain_conn.transaction())
    .await
    .expect("EXPLAIN succeeds");
    let plan_text = plan.to_string();
    assert!(
        plan_text.contains("auth_api_keys_page") && plan_text.contains("Index Scan"),
        "expected auth_api_keys_page Index Scan: {plan_text}"
    );
    assert!(
        !plan_text.contains("Seq Scan"),
        "unexpected Seq Scan in auth_api_keys page plan: {plan_text}"
    );
    assert!(
        !plan_text.contains("\"Node Type\":\"Sort\""),
        "unexpected Sort node in auth_api_keys page plan: {plan_text}"
    );
    explain_conn.commit().await.expect("explain commit");

    server.shutdown().await.expect("server shuts down");
}

/// Preserves the displaced server-side assertions for Card file previews &
/// downloads (text preview, binary preview refusal, attachment `nosniff`,
/// foreign UID 404, wrong-workspace cookie refusal, ungranted 403), foreign vs
/// same-origin execution cancellation dispatch, and parameterized Bifrost
/// query success/refusal through the direct Rust server boundary.
///
/// # Panics
/// Panics if any card preview/download, execution cancel origin/dispatch, or
/// parameterized query authorization assertion fails.
#[tokio::test]
async fn displaced_console_server_transfers_preserve_reads_previews_and_refusals() {
    use secrecy::ExposeSecret;
    use wyrd_client::WyrdClient;
    use wyrd_client::cards::Cards;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::{GrpcConfig, HttpConfig};

    let capture = wyrd_testing::StatementCapture::installed(&["request"]);

    let http_port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("http port")
        .local_addr()
        .expect("http addr")
        .port();
    let grpc_port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("grpc port")
        .local_addr()
        .expect("grpc addr")
        .port();
    let public_origin = format!("http://127.0.0.1:{http_port}");
    let server = WyrdTestServerBuilder::default()
        .with_bind_addrs_for_test(
            std::net::SocketAddr::from(([127, 0, 0, 1], http_port)),
            std::net::SocketAddr::from(([127, 0, 0, 1], grpc_port)),
        )
        .with_public_url_for_test(&public_origin)
        .start_bound()
        .await
        .expect("server starts");
    let base_url = server.base_url().expect("base url").to_owned();
    let tenant_a_id = server.data_tenant_id();
    let tenant_a = server.pg_fixture().tenant_slug().to_owned();
    let tenant_b = "transfer-peer";
    let tenant_b_id = server.seed_tenant(tenant_b).await.expect("seed tenant B");

    let admin_a = server
        .bootstrap_service_in_tenant(tenant_a_id, "transfer-admin-a", &["admin"])
        .await
        .expect("admin A");
    let admin_a_key = admin_a.api_key().expect("key A").expose_secret().to_owned();
    let admin_b = server
        .bootstrap_service_in_tenant(tenant_b_id, "transfer-admin-b", &["admin"])
        .await
        .expect("admin B");
    let admin_b_key = admin_b.api_key().expect("key B").expose_secret().to_owned();
    let ungranted_a = server
        .bootstrap_service_in_tenant(tenant_a_id, "transfer-ungranted-a", &[])
        .await
        .expect("ungranted A");
    let ungranted_a_key = ungranted_a
        .api_key()
        .expect("ungranted key A")
        .expose_secret()
        .to_owned();

    // Seed a real Model Card with both a UTF-8 text file and a binary file via the public SDK.
    let client_a = WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("grpc url"),
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: base_url.clone(),
            ..HttpConfig::default()
        },
        credential: Some(secrecy::SecretString::from(admin_a_key.clone())),
        ..ClientConfig::default()
    })
    .expect("client A");
    let cards_a = Cards::connect_with(&client_a).await.expect("cards A");
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("notes.txt"), "hello-card-preview\n").expect("notes.txt");
    let binary_bytes: &[u8] = &[0x00, 0xFF, 0x7F, 0x10, 0x89, 0x50, 0x4E, 0x47];
    std::fs::write(tmp.path().join("weights.bin"), binary_bytes).expect("weights.bin");
    let card_yaml = tmp.path().join("transfer-model.yaml");
    std::fs::write(
        &card_yaml,
        "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: transfer-model\n  version: \"1.0.0\"\nspec:\n  interface:\n    kind: Custom\n    meta:\n      framework_version: 0.1.0\n      loader_module: transfer\n      loader_class: TransferModel\n      extra: {}\n  task_type: Other\n  signature:\n    inputs:\n      - name: question\n        dtype: utf8\n    outputs:\n      - name: answer\n        dtype: utf8\nartifacts:\n  - relative_path: notes.txt\n    content_type: text/plain\n  - relative_path: weights.bin\n    content_type: application/octet-stream\n",
    )
    .expect("card yaml");
    let receipt = cards_a
        .declare_from_path(&card_yaml)
        .await
        .expect("declare transfer-model");
    let model_uid = receipt.root.uid.expect("model uid").to_string();

    let http = reqwest::Client::new();
    let exchange = |key: String| {
        let http = http.clone();
        let base_url = base_url.clone();
        async move {
            let body: Value = http
                .post(format!("{base_url}/auth/token"))
                .form(&[
                    (
                        "grant_type",
                        "urn:ietf:params:oauth:grant-type:token-exchange",
                    ),
                    ("subject_token", key.as_str()),
                    ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
                ])
                .send()
                .await
                .expect("token exchange")
                .json()
                .await
                .expect("token json");
            body["access_token"]
                .as_str()
                .expect("access_token")
                .to_owned()
        }
    };
    let token_a = exchange(admin_a_key.clone()).await;
    let token_b = exchange(admin_b_key).await;
    let token_ungranted = exchange(ungranted_a_key).await;

    // Mint real authenticated human browser sessions in both tenants so
    // cross-workspace cookie refusal and Origin-enforced cancellation exercise
    // authentic browser session cookies rather than synthetic strings or bearer tokens.
    let human_pw = "transfer-human-passphrase-2026";
    let create_and_login_human =
        |tenant_slug: String, admin_token: String, username: String, role: String| {
            let http = http.clone();
            let base_url = base_url.clone();
            async move {
                let created = http
                    .post(format!(
                        "{base_url}/v1/tenants/{tenant_slug}/principals/users"
                    ))
                    .header("x-wyrd-access-token", format!("Bearer {admin_token}"))
                    .header("idempotency-key", uuid::Uuid::now_v7().to_string())
                    .json(&json!({
                        "username": username,
                        "password": human_pw,
                        "assignments": [{ "role": role, "scope": "all" }],
                    }))
                    .send()
                    .await
                    .expect("create human user");
                assert!(
                    created.status().is_success(),
                    "create human user in {tenant_slug} failed: {}",
                    created.status()
                );
                let login = wyrd_testing::human_login::post_password_login(
                    &http,
                    &base_url,
                    &base_url,
                    &tenant_slug,
                    &username,
                    human_pw,
                )
                .await
                .expect("human browser login");
                assert_eq!(login.status(), StatusCode::OK);
                wyrd_testing::human_login::tenant_session_cookie(login.headers(), &tenant_slug)
                    .expect("non-empty browser session cookie")
            }
        };
    let cookie_a = create_and_login_human(
        tenant_a.clone(),
        token_a.clone(),
        "transfer-admin-a".to_owned(),
        "admin".to_owned(),
    )
    .await;
    let cookie_b = create_and_login_human(
        tenant_b.to_owned(),
        token_b.clone(),
        "transfer-viewer-b".to_owned(),
        "viewer".to_owned(),
    )
    .await;
    // Positive validity control: prove tenant B's browser cookie is a live, accepted
    // credential in tenant B before using it for cross-workspace 401 refusal checks.
    let cookie_b_session = http
        .get(format!("{base_url}/auth/browser/session?tenant={tenant_b}"))
        .header("cookie", &cookie_b)
        .send()
        .await
        .expect("tenant B session validity probe");
    assert_eq!(
        cookie_b_session.status(),
        StatusCode::OK,
        "tenant B cookie must resolve as an active session in tenant B"
    );

    // 1. Card text preview deserializes cleanly with exact text and zero limitations;
    // binary text-preview returns 200 with null content and explicit non-empty limitations.
    let text_preview = http
        .post(format!("{base_url}/v1/tenants/{tenant_a}/cards/preview"))
        .header("x-wyrd-access-token", format!("Bearer {token_a}"))
        .json(&json!({
            "card_uid": model_uid,
            "relative_path": "notes.txt",
            "selection": { "text": {} },
        }))
        .send()
        .await
        .expect("text preview");
    assert_eq!(text_preview.status(), StatusCode::OK);
    let preview: wyrd_spec::registry::CardFilePreview =
        text_preview.json().await.expect("CardFilePreview json");
    assert!(
        preview.limitations.is_empty(),
        "UTF-8 text preview should have no limitations: {preview:?}"
    );
    match preview.content {
        Some(wyrd_spec::registry::OpenedContent::Text(opened)) => {
            let rendered = opened
                .units
                .iter()
                .map(|u| u.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(rendered.trim_end_matches('\n'), "hello-card-preview");
        }
        other => panic!("expected OpenedContent::Text, got {other:?}"),
    }

    let binary_preview = http
        .post(format!("{base_url}/v1/tenants/{tenant_a}/cards/preview"))
        .header("x-wyrd-access-token", format!("Bearer {token_a}"))
        .json(&json!({
            "card_uid": model_uid,
            "relative_path": "weights.bin",
            "selection": { "text": {} },
        }))
        .send()
        .await
        .expect("binary preview");
    assert_eq!(binary_preview.status(), StatusCode::OK);
    let bp: wyrd_spec::registry::CardFilePreview = binary_preview
        .json()
        .await
        .expect("binary CardFilePreview json");
    assert!(
        bp.content.is_none(),
        "binary text preview must return content: null: {bp:?}"
    );
    assert!(
        bp.limitations.iter().any(|l| !l.trim().is_empty()),
        "binary text preview must explain its limitation: {bp:?}"
    );

    // 2. Card attachment download returns exact bytes with nosniff and attachment disposition.
    let dl_init = http
        .post(format!(
            "{base_url}/v1/tenants/{tenant_a}/cards/download/init"
        ))
        .header("x-wyrd-access-token", format!("Bearer {token_a}"))
        .json(&json!({
            "card_uid": model_uid,
            "relative_path": "weights.bin",
        }))
        .send()
        .await
        .expect("download init");
    assert_eq!(dl_init.status(), StatusCode::OK);
    let dl_json: Value = dl_init.json().await.expect("dl json");
    let dl_url = dl_json["plan"]["get_url"]
        .as_str()
        .expect("dl plan.get_url");
    let full_dl = if dl_url.starts_with("http") {
        dl_url.to_owned()
    } else {
        format!("{base_url}{dl_url}")
    };
    let dl = http
        .get(&full_dl)
        .header("x-wyrd-access-token", format!("Bearer {token_a}"))
        .send()
        .await
        .expect("download bytes");
    assert_eq!(dl.status(), StatusCode::OK);
    assert_eq!(
        dl.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert!(
        dl.headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("attachment")),
        "expected attachment disposition: {:?}",
        dl.headers()
    );
    assert_eq!(dl.bytes().await.expect("dl bytes").as_ref(), binary_bytes);

    // 3. Preview AND attachment download both conceal foreign UID as 404, refuse ungranted
    // principal with 403 RBAC, and refuse a real other-workspace browser cookie with 401.
    for (label, endpoint, body) in [
        (
            "preview",
            "cards/preview",
            json!({
                "card_uid": model_uid,
                "relative_path": "notes.txt",
                "selection": { "text": {} },
            }),
        ),
        (
            "download/init",
            "cards/download/init",
            json!({
                "card_uid": model_uid,
                "relative_path": "weights.bin",
            }),
        ),
    ] {
        let foreign_uid = http
            .post(format!("{base_url}/v1/tenants/{tenant_b}/{endpoint}"))
            .header("x-wyrd-access-token", format!("Bearer {token_b}"))
            .json(&body)
            .send()
            .await
            .expect("foreign UID request");
        assert_eq!(
            foreign_uid.status(),
            StatusCode::NOT_FOUND,
            "foreign UID {label}"
        );

        let ungranted = http
            .post(format!("{base_url}/v1/tenants/{tenant_a}/{endpoint}"))
            .header("x-wyrd-access-token", format!("Bearer {token_ungranted}"))
            .json(&body)
            .send()
            .await
            .expect("ungranted request");
        assert_eq!(
            ungranted.status(),
            StatusCode::FORBIDDEN,
            "ungranted {label}"
        );
        let ungranted_body: Value = ungranted.json().await.expect("ungranted json");
        assert_eq!(
            ungranted_body["code"],
            json!("WYRD_PERMISSION_403_DENIED_RBAC"),
            "ungranted {label}: {ungranted_body}"
        );

        let wrong_ws = http
            .post(format!("{base_url}/v1/tenants/{tenant_a}/{endpoint}"))
            .header("origin", &base_url)
            .header("cookie", &cookie_b)
            .json(&body)
            .send()
            .await
            .expect("real wrong-workspace cookie request");
        assert_eq!(
            wrong_ws.status(),
            StatusCode::UNAUTHORIZED,
            "real wrong-workspace cookie {label}"
        );
    }

    // 4. Real queued execution cancel enforces Origin BEFORE session resolution
    // using the SAME real authenticated browser session cookie for both Origins:
    // foreign origin -> 403 WYRD_AUTH_403_ORIGIN_REFUSED (zero dispatch; stays `pending`),
    // same origin -> authorized once to durable `cancelled` state.
    let verifier_yaml = tmp.path().join("cancel-verifier.yaml");
    std::fs::write(
        &verifier_yaml,
        "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: transfer-cancel-verifier\n  version: \"1.0.0\"\nspec:\n  inputs:\n    answer:\n      type: json\n  requirements:\n    - id: eq-one\n      statement: Answer equals 1.\n      check:\n        kind: assert\n        path: inputs.answer\n        operator: equals\n        expected: 1\n",
    )
    .expect("verifier yaml");
    let verifier_receipt = cards_a
        .declare_from_path(&verifier_yaml)
        .await
        .expect("declare transfer-cancel-verifier");
    let verifier_uid = verifier_receipt.root.uid.expect("verifier uid");

    let enqueued = http
        .post(format!(
            "{base_url}/v1/tenants/{tenant_a}/verification/enqueue"
        ))
        .header("x-wyrd-access-token", format!("Bearer {token_a}"))
        .header("Idempotency-Key", uuid::Uuid::now_v7().to_string())
        .json(&json!({
            "verifier_card_uid": verifier_uid,
            "card_uid": model_uid,
            "inputs": { "answer": { "kind": "json", "value": 1 } },
        }))
        .send()
        .await
        .expect("enqueue execution");
    assert_eq!(enqueued.status(), StatusCode::ACCEPTED);
    let enqueued_body: Value = enqueued.json().await.expect("enqueue json");
    let exec_id = enqueued_body["execution_id"]
        .as_str()
        .expect("execution_id")
        .to_owned();

    let _ = capture.take();
    let foreign_cancel = http
        .post(format!(
            "{base_url}/v1/tenants/{tenant_a}/verification/executions/{exec_id}/cancel"
        ))
        .header("origin", "http://evil.test")
        .header("cookie", &cookie_a)
        .send()
        .await
        .expect("foreign cancel");
    let foreign_stmts = capture.take();
    assert_eq!(foreign_cancel.status(), StatusCode::FORBIDDEN);
    let foreign_cancel_body: Value = foreign_cancel.json().await.expect("foreign cancel json");
    assert_eq!(
        foreign_cancel_body["code"],
        json!("WYRD_AUTH_403_ORIGIN_REFUSED")
    );
    let foreign_session_resolutions = foreign_stmts
        .iter()
        .filter(|(_, sql)| sql.contains("auth_browser_sessions"))
        .count();
    let foreign_cancel_dispatches = foreign_stmts
        .iter()
        .filter(|(_, sql)| {
            sql.contains("UPDATE wyrd.verification_queue") && sql.contains("cancelled")
        })
        .count();
    assert_eq!(
        foreign_session_resolutions, 0,
        "foreign-origin cancel must not resolve browser session before Origin refusal: {foreign_stmts:?}"
    );
    assert_eq!(
        foreign_cancel_dispatches, 0,
        "foreign-origin cancel must not dispatch cancellation update: {foreign_stmts:?}"
    );
    let after_foreign: Value = http
        .get(format!(
            "{base_url}/v1/tenants/{tenant_a}/verification/executions/{exec_id}"
        ))
        .header("cookie", &cookie_a)
        .send()
        .await
        .expect("execution read after foreign cancel")
        .json()
        .await
        .expect("execution json");
    assert_eq!(
        after_foreign["status"],
        json!("pending"),
        "foreign-origin cancel must not dispatch: {after_foreign}"
    );

    let _ = capture.take();
    let same_origin_cancel = http
        .post(format!(
            "{base_url}/v1/tenants/{tenant_a}/verification/executions/{exec_id}/cancel"
        ))
        .header("origin", &base_url)
        .header("cookie", &cookie_a)
        .send()
        .await
        .expect("same-origin browser cookie cancel");
    let same_origin_stmts = capture.take();
    assert!(
        same_origin_cancel.status().is_success(),
        "same-origin browser cookie cancel failed: {}",
        same_origin_cancel.status()
    );
    let same_origin_session_resolutions = same_origin_stmts
        .iter()
        .filter(|(_, sql)| sql.contains("auth_browser_sessions"))
        .count();
    let same_origin_cancel_dispatches = same_origin_stmts
        .iter()
        .filter(|(_, sql)| {
            sql.contains("UPDATE wyrd.verification_queue") && sql.contains("cancelled")
        })
        .count();
    assert_eq!(
        same_origin_session_resolutions, 1,
        "same-origin cancel must resolve the browser session exactly once: {same_origin_stmts:?}"
    );
    assert_eq!(
        same_origin_cancel_dispatches, 1,
        "same-origin cancel must dispatch the cancellation update exactly once: {same_origin_stmts:?}"
    );
    let after_cancel: Value = http
        .get(format!(
            "{base_url}/v1/tenants/{tenant_a}/verification/executions/{exec_id}"
        ))
        .header("cookie", &cookie_a)
        .send()
        .await
        .expect("execution read after cancel")
        .json()
        .await
        .expect("execution json");
    assert_eq!(
        after_cancel["status"],
        json!("cancelled"),
        "same-origin browser cookie cancel must durably cancel execution: {after_cancel}"
    );

    // 5. Seeded Logs, Metrics, multi-span Traces (span membership), Gateway model
    // usage (51 models paged 50+1), seeded execution inputs, and parameterized Bifrost
    // query success vs cards-only RBAC refusal.
    for (namespace, table) in [
        ("traces", "spans"),
        ("logs", "records"),
        ("metrics", "points"),
    ] {
        server
            .ensure_builtin_table_for_test(tenant_a_id, namespace, table)
            .await
            .expect("signal table provisions");
    }
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().expect("now nanos");
    let logs_resp = http
        .post(format!("{base_url}/v1/logs"))
        .header("x-wyrd-api-key", &admin_a_key)
        .json(&json!({
            "resourceLogs": [{
                "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "transfer-svc" } }] },
                "scopeLogs": [{
                    "scope": { "name": "transfer" },
                    "logRecords": [
                        { "timeUnixNano": (now_ns - 60_000_000_000).to_string(), "severityText": "INFO", "body": { "stringValue": "transfer-info-01" } },
                        { "timeUnixNano": (now_ns - 30_000_000_000).to_string(), "severityText": "ERROR", "body": { "stringValue": "transfer-err-02" } }
                    ]
                }]
            }]
        }))
        .send()
        .await
        .expect("OTLP logs");
    assert!(
        logs_resp.status().is_success(),
        "logs: {}",
        logs_resp.status()
    );

    let metrics_resp = http
        .post(format!("{base_url}/v1/metrics"))
        .header("x-wyrd-api-key", &admin_a_key)
        .json(&json!({
            "resourceMetrics": [{
                "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "transfer-svc" } }] },
                "scopeMetrics": [{
                    "metrics": [{
                        "name": "transfer.latency",
                        "gauge": {
                            "dataPoints": [{
                                "timeUnixNano": (now_ns - 20_000_000_000).to_string(),
                                "asDouble": 42.5
                            }]
                        }
                    }]
                }]
            }]
        }))
        .send()
        .await
        .expect("OTLP metrics");
    assert!(
        metrics_resp.status().is_success(),
        "metrics: {}",
        metrics_resp.status()
    );

    let trace_id = "00112233445566778899aabbccddeeff";
    let traces_resp = http
        .post(format!("{base_url}/v1/traces"))
        .header("x-wyrd-api-key", &admin_a_key)
        .json(&json!({
            "resourceSpans": [{
                "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "transfer-svc" } }] },
                "scopeSpans": [{
                    "scope": { "name": "transfer" },
                    "spans": [
                        {
                            "traceId": trace_id,
                            "spanId": "0000000000000001",
                            "name": "root-op",
                            "kind": 2,
                            "startTimeUnixNano": (now_ns - 50_000_000_000).to_string(),
                            "endTimeUnixNano": (now_ns - 49_000_000_000).to_string(),
                            "status": { "code": 1 }
                        },
                        {
                            "traceId": trace_id,
                            "spanId": "0000000000000002",
                            "parentSpanId": "0000000000000001",
                            "name": "child-op",
                            "kind": 3,
                            "startTimeUnixNano": (now_ns - 49_800_000_000).to_string(),
                            "endTimeUnixNano": (now_ns - 49_200_000_000).to_string(),
                            "status": { "code": 2 }
                        }
                    ]
                }]
            }]
        }))
        .send()
        .await
        .expect("OTLP traces");
    assert!(
        traces_resp.status().is_success(),
        "traces: {}",
        traces_resp.status()
    );

    // Record 51 Gateway model calls so Gateway model usage proves 50+1 paging.
    for index in 0..51 {
        let resp = http
            .post(format!("{base_url}/v1/chat/completions"))
            .bearer_auth(&token_a)
            .json(&json!({
                "model": format!("board/m{index:02}"),
                "max_completion_tokens": 16,
                "messages": [{ "role": "user", "content": "hi" }],
            }))
            .send()
            .await
            .expect("gateway call");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // The runtime starts only here, so nothing ran the execution before it was
    // cancelled, and publishes it.
    let runtime =
        wyrd_server_verification::VerificationRuntime::builder(server.state().verification_state())
            .build()
            .expect("the runtime composes");
    let stop = tokio_util::sync::CancellationToken::new();
    let publishing = tokio::spawn(runtime.run(stop.clone()));
    server
        .await_executions_published()
        .await
        .expect("the cancelled execution is published");
    stop.cancel();
    publishing.await.expect("the runtime stops");
    server.flush_bifrost().await.expect("flush bifrost");

    let bifrost_a = wyrd_client::bifrost::Bifrost::query_only(&client_a);

    let log_rows: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT severity_text, body FROM bifrost.logs.records WHERE severity_text = $1 ORDER BY body",
            &[wyrd_spec::vala::api::QueryParam::String("ERROR".to_owned())],
        )
        .await
        .expect("parameterized logs query");
    assert_eq!(log_rows.len(), 1, "{log_rows:?}");
    assert_eq!(log_rows[0]["severity_text"], json!("ERROR"));

    let metric_rows: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT metric_name FROM bifrost.metrics.points WHERE metric_name = $1",
            &[wyrd_spec::vala::api::QueryParam::String(
                "transfer.latency".to_owned(),
            )],
        )
        .await
        .expect("parameterized metrics query");
    assert_eq!(metric_rows.len(), 1, "{metric_rows:?}");

    let span_rows: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT name FROM bifrost.traces.spans WHERE encode(trace_id, 'hex') = $1 ORDER BY name",
            &[wyrd_spec::vala::api::QueryParam::String(trace_id.to_owned())],
        )
        .await
        .expect("parameterized span membership query");
    let span_names: Vec<&str> = span_rows
        .iter()
        .map(|row| row["name"].as_str().expect("span name"))
        .collect();
    assert_eq!(span_names, vec!["child-op", "root-op"], "{span_rows:?}");

    let exec_rows: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT execution_id FROM bifrost.verification.executions WHERE execution_id = $1",
            &[wyrd_spec::vala::api::QueryParam::String(exec_id.clone())],
        )
        .await
        .expect("seeded execution query");
    assert_eq!(exec_rows.len(), 1, "{exec_rows:?}");

    let gw_page1: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT requested_model['model'] AS model, COUNT(*) AS calls \
               FROM bifrost.gateway.calls \
              GROUP BY 1 ORDER BY 1 ASC LIMIT 50",
            &[],
        )
        .await
        .expect("gateway model usage page 1");
    let gw_p1_models: Vec<&str> = gw_page1
        .iter()
        .map(|row| row["model"].as_str().expect("model"))
        .collect();
    assert_eq!(gw_p1_models.len(), 50);
    assert_eq!(gw_p1_models[0], "m00");
    assert_eq!(gw_p1_models[49], "m49");

    let gw_page2: Vec<Value> = bifrost_a
        .sql_as(
            "SELECT requested_model['model'] AS model, COUNT(*) AS calls \
               FROM bifrost.gateway.calls \
              WHERE requested_model['model'] > $1 \
              GROUP BY 1 ORDER BY 1 ASC LIMIT 50",
            &[wyrd_spec::vala::api::QueryParam::String("m49".to_owned())],
        )
        .await
        .expect("gateway model usage page 2");
    let gw_p2_models: Vec<&str> = gw_page2
        .iter()
        .map(|row| row["model"].as_str().expect("model"))
        .collect();
    assert_eq!(gw_p2_models, vec!["m50"]);

    // A cards-only principal is refused parameterized Bifrost queries with RBAC 403.
    server
        .seed_role(
            "transfer_cards_only",
            &[wyrd_runtime::Permission::card_read()],
        )
        .await
        .expect("seed cards-only role");
    let cards_only = server
        .bootstrap_service_in_tenant(tenant_a_id, "transfer-cards-only", &["transfer_cards_only"])
        .await
        .expect("cards-only service");
    let cards_only_client = WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("grpc url"),
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: base_url.clone(),
            ..HttpConfig::default()
        },
        credential: Some(cards_only.api_key().expect("cards-only key").clone()),
        ..ClientConfig::default()
    })
    .expect("cards-only client");
    let denied_err = wyrd_client::bifrost::Bifrost::query_only(&cards_only_client)
        .sql_as::<Value>(
            "SELECT severity_text FROM bifrost.logs.records WHERE severity_text = $1",
            &[wyrd_spec::vala::api::QueryParam::String("ERROR".to_owned())],
        )
        .await
        .expect_err("cards-only parameterized query must be refused");
    assert!(
        denied_err
            .to_string()
            .contains("WYRD_PERMISSION_403_DENIED_RBAC"),
        "expected WYRD_PERMISSION_403_DENIED_RBAC: {denied_err}"
    );

    server.shutdown().await.expect("server shuts down");
}
