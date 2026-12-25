//! Platform console journeys: a registered platform operator signs in to an
//! isolated platform browser session, against a real server and repository
//! Postgres.

use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use wyrd_testing::WyrdTestServer;

/// Workspace reservation and administrator registration journeys.
mod provisioning;

use super::{SOCIAL_HOST, initialize_platform_root, platform_session, social_call, social_request};

/// The trusted ingress every journey here sits behind.
const INGRESS: &str = "10.0.0.0/8";

/// The header that ingress names the visitor in.
const CLIENT_HEADER: &str = "CF-Connecting-IP";

/// The platform operator's password: fifteen characters, not blocklisted.
const OPERATOR_PASSWORD: &str = "quartz heron 15";

/// The route that begins and cancels a session's IdP re-authentication.
const REAUTH: &str = "/platform/browser/oidc/reauth";

/// The platform browser-session cookie's name.
const PLATFORM_COOKIE: &str = "wyrd_platform_session";

/// A browser response: status, every `Set-Cookie` header and the JSON body
/// (`Null` when there is none).
struct BrowserReply {
    /// The response status.
    status: StatusCode,
    /// Every `Set-Cookie` header, verbatim.
    set_cookies: Vec<String>,
    /// The decoded body.
    body: Value,
}

impl BrowserReply {
    /// The `name=value` pair of the `Set-Cookie` named `name`, when set.
    fn cookie(&self, name: &str) -> Option<String> {
        let prefix = format!("{name}=");
        self.set_cookies
            .iter()
            .find(|value| value.starts_with(&prefix))
            .and_then(|value| value.split(';').next())
            .map(str::to_owned)
    }
}

/// A browser request to `uri` through the ingress at [`SOCIAL_HOST`],
/// carrying `cookies`, this deployment's `Origin` when `same_origin`, and
/// `body` as JSON when given.
async fn browser(
    srv: &WyrdTestServer,
    method: Method,
    uri: &str,
    cookies: &[&str],
    same_origin: bool,
    body: Option<&Value>,
) -> BrowserReply {
    let peer: IpAddr = "10.7.0.1".parse().expect("peer address");
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, SOCIAL_HOST)
        .header(CLIENT_HEADER, "203.0.113.9")
        .extension(axum::extract::ConnectInfo(SocketAddr::new(peer, 40_000)));
    if same_origin {
        builder = builder.header(header::ORIGIN, format!("http://{SOCIAL_HOST}"));
    }
    if !cookies.is_empty() {
        builder = builder.header(header::COOKIE, cookies.join("; "));
    }
    let request = match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(body).expect("serializes"))),
        None => builder.body(Body::empty()),
    }
    .expect("request builds");
    let resp = srv.oneshot(request).await.expect("route responds");
    let status = resp.status();
    let set_cookies = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("read body");
    BrowserReply {
        status,
        set_cookies,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

/// A server behind [`INGRESS`], its root credential and that credential's
/// platform API session.
///
/// # Panics
/// Panics when the server or the root session cannot be set up.
async fn console_server() -> (WyrdTestServer, String, String) {
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::SOCIAL_ORIGIN)
        .with_trusted_ingress_for_test(&[INGRESS], CLIENT_HEADER)
        .start_in_process()
        .await
        .expect("server starts");
    let root = initialize_platform_root(&srv)
        .await
        .expect("deployment initializes");
    let root = secrecy::ExposeSecret::expose_secret(&root).to_owned();
    let session = platform_session(&srv, &root).await;
    (srv, root, session)
}

/// Sign `name` in to the platform console with `password`.
async fn password_login(srv: &WyrdTestServer, name: &str, password: &str) -> BrowserReply {
    browser(
        srv,
        Method::POST,
        "/platform/browser/password/login",
        &[],
        true,
        Some(&json!({ "username": name, "password": password })),
    )
    .await
}

/// A registered platform operator signs in with a platform-user password
/// and holds an isolated platform browser session:
///   1. there is no anonymous enrollment; an authorized operator registers a
///      platform `user` without an IdP, and its password follows the
///      15-character and blocklist policy;
///   2. a wrong password, an unknown name, the bootstrap key, or a missing
///      Origin creates no session;
///   3. the right password sets a regenerated opaque host-only Secure,
///      HttpOnly, SameSite=Lax cookie on `/platform`, and neither it nor the
///      session metadata carries an API token or the bootstrap key;
///   4. the cookie authorizes platform reads, and its mutations require
///      this deployment's Origin;
///   5. a tenant cookie cannot reach the platform, and a replayed platform
///      cookie reaches no tenant route nor tenant session enumeration;
///   6. logout ends only the selected session, and the API-token consumer
///      keeps working.
///
/// # Panics
/// Panics when any step signs in, authorizes or reveals differently.
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_operator_signs_in_with_a_platform_password() {
    let (srv, root, api) = console_server().await;

    // 1. Registration needs platform authority, and the password its policy.
    let (status, _) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/admins",
            None,
            Some(json!({ "name": "stranger" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no anonymous enrollment");
    let (status, registered) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/admins",
            Some(&api),
            Some(json!({ "name": "ops" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{registered}");
    let principal = registered["principal_id"].as_str().expect("principal id");
    for refused in ["fourteen chars", "!qazxsw2#edcvfr4"] {
        let (status, body) = social_call(
            &srv,
            social_request(
                Method::PUT,
                &format!("/platform/admins/{principal}/password"),
                Some(&api),
                Some(json!({ "password": refused })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::PUT,
            &format!("/platform/admins/{principal}/password"),
            Some(&api),
            Some(json!({ "password": OPERATOR_PASSWORD })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    // 2. Nothing but the right password, from this origin, signs in.
    for (name, password) in [
        ("ops", "quartz heron 16"),
        ("nobody", OPERATOR_PASSWORD),
        ("ops", root.as_str()),
    ] {
        let reply = password_login(&srv, name, password).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
        assert!(reply.cookie(PLATFORM_COOKIE).is_none());
    }
    let reply = browser(
        &srv,
        Method::POST,
        "/platform/browser/password/login",
        &[],
        false,
        Some(&json!({ "username": "ops", "password": OPERATOR_PASSWORD })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(reply.cookie(PLATFORM_COOKIE).is_none());

    // 3. The session cookie is opaque, regenerated and platform-scoped.
    let first = password_login(&srv, "ops", OPERATOR_PASSWORD).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let set = first
        .set_cookies
        .iter()
        .find(|value| value.starts_with(&format!("{PLATFORM_COOKIE}=")))
        .expect("a platform session cookie");
    for attribute in [
        "; Path=/platform;",
        "; HttpOnly",
        "; SameSite=Lax",
        "; Secure",
    ] {
        assert!(set.contains(attribute), "{attribute} is set: {set}");
    }
    assert!(!set.contains("Domain"), "the cookie is host-only: {set}");
    let cookie = first.cookie(PLATFORM_COOKIE).expect("cookie pair");
    let value = cookie.split_once('=').expect("pair").1;
    assert!(
        value.len() >= 32 && !value.contains('.'),
        "the cookie is an opaque secret, not a token"
    );
    let text = first.body.to_string();
    assert!(!text.contains(value) && !text.contains(&root) && !text.contains("token"));
    assert_eq!(first.body["name"], "ops");
    assert_eq!(first.body["method"], "password");
    let second = password_login(&srv, "ops", OPERATOR_PASSWORD).await;
    let other = second.cookie(PLATFORM_COOKIE).expect("a second session");
    assert_ne!(other, cookie, "every sign-in regenerates the session");
    let read = browser(
        &srv,
        Method::GET,
        "/platform/browser/session",
        &[&cookie],
        false,
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.body);
    assert_eq!(read.body["principal_id"], principal);
    assert!(!read.body.to_string().contains(value));

    // 4. The cookie reads the platform; its mutations need this origin.
    let tenants = browser(
        &srv,
        Method::GET,
        "/platform/tenants",
        &[&cookie],
        false,
        None,
    )
    .await;
    assert_eq!(tenants.status, StatusCode::OK, "{}", tenants.body);
    let create = json!({ "slug": "harbor", "display_name": "Harbor",
        "human_admin": { "username": "admin", "password": "amber kestrel lantern" } });
    let foreign = browser(
        &srv,
        Method::POST,
        "/platform/tenants",
        &[&cookie],
        false,
        Some(&create),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN, "{}", foreign.body);

    // That creation answers with a tenant credential, so even fresh proof from
    // this origin leaves it to the headless platform credential.
    let disclosed = browser(
        &srv,
        Method::POST,
        "/platform/tenants",
        &[&cookie],
        true,
        Some(&create),
    )
    .await;
    assert_eq!(
        disclosed.status,
        StatusCode::FORBIDDEN,
        "{}",
        disclosed.body
    );
    assert_eq!(disclosed.body["details"]["reason"], "headless_only");
    let (status, created) = social_call(
        &srv,
        social_request(Method::POST, "/platform/tenants", Some(&api), Some(create)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");

    // 5. Neither plane accepts the other's cookie.
    let tenant_login = browser(
        &srv,
        Method::POST,
        "/auth/browser/password/login",
        &[],
        true,
        Some(&json!({ "tenant": "harbor", "username": "admin",
            "password": "amber kestrel lantern" })),
    )
    .await;
    assert_eq!(tenant_login.status, StatusCode::OK, "{}", tenant_login.body);
    let tenant_cookie = tenant_login
        .cookie("wyrd_session_harbor")
        .expect("tenant session");
    for uri in ["/platform/tenants", "/platform/browser/session"] {
        let refused = browser(&srv, Method::GET, uri, &[&tenant_cookie], false, None).await;
        assert_eq!(
            refused.status,
            StatusCode::UNAUTHORIZED,
            "{uri}: {}",
            refused.body
        );
    }
    for uri in [
        "/v1/tenants/test-tenant-1/principals/me",
        "/auth/browser/session",
    ] {
        let refused = browser(&srv, Method::GET, uri, &[&cookie], false, None).await;
        assert_eq!(
            refused.status,
            StatusCode::UNAUTHORIZED,
            "{uri}: {}",
            refused.body
        );
    }
    let renamed = format!("wyrd_session_harbor={value}");
    let refused = browser(
        &srv,
        Method::GET,
        "/v1/tenants/test-tenant-1/principals/me",
        &[&renamed],
        false,
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);

    // 6. Logout ends only this session; API tokens are untouched.
    let out = browser(
        &srv,
        Method::POST,
        "/platform/browser/logout",
        &[&cookie],
        true,
        None,
    )
    .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT, "{}", out.body);
    let cleared = out
        .set_cookies
        .iter()
        .find(|value| value.starts_with(&format!("{PLATFORM_COOKIE}=;")))
        .expect("the cookie is cleared");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    let gone = browser(
        &srv,
        Method::GET,
        "/platform/browser/session",
        &[&cookie],
        false,
        None,
    )
    .await;
    assert_eq!(gone.status, StatusCode::UNAUTHORIZED);
    let kept = browser(
        &srv,
        Method::GET,
        "/platform/browser/session",
        &[&other],
        false,
        None,
    )
    .await;
    assert_eq!(kept.status, StatusCode::OK, "{}", kept.body);
    let (status, _) = social_call(
        &srv,
        social_request(Method::GET, "/platform/tenants", Some(&api), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the API-token consumer still works");
}

/// Register platform `user` `name` through the API-token channel and give
/// it [`OPERATOR_PASSWORD`]. Returns its principal id.
///
/// # Panics
/// Panics when registration or the password write is refused.
async fn register_password_operator(srv: &WyrdTestServer, api: &str, name: &str) -> String {
    let (status, registered) = social_call(
        srv,
        social_request(
            Method::POST,
            "/platform/admins",
            Some(api),
            Some(json!({ "name": name })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{registered}");
    let principal = registered["principal_id"]
        .as_str()
        .expect("principal id")
        .to_owned();
    set_operator_password(srv, api, &principal, OPERATOR_PASSWORD).await;
    principal
}

/// Set platform `user` `principal`'s password through the API-token channel.
///
/// # Panics
/// Panics when the write is refused.
async fn set_operator_password(srv: &WyrdTestServer, api: &str, principal: &str, password: &str) {
    let (status, body) = social_call(
        srv,
        social_request(
            Method::PUT,
            &format!("/platform/admins/{principal}/password"),
            Some(api),
            Some(json!({ "password": password })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// Sign `name` in with `password` and return the platform cookie pair.
///
/// # Panics
/// Panics when sign-in is refused or sets no cookie.
async fn signed_in(srv: &WyrdTestServer, name: &str, password: &str) -> String {
    let reply = password_login(srv, name, password).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.cookie(PLATFORM_COOKIE).expect("platform cookie")
}

/// The status of `GET /platform/browser/session` with `cookie` on `srv`.
async fn session_status(srv: &WyrdTestServer, cookie: &str) -> StatusCode {
    browser(
        srv,
        Method::GET,
        "/platform/browser/session",
        &[cookie],
        false,
        None,
    )
    .await
    .status
}

/// Move every timestamp of the session `cookie` names `elapsed` into the
/// past, as if that much time had passed since its last request.
///
/// # Panics
/// Panics when the update fails or matches no session.
async fn age_session(srv: &WyrdTestServer, cookie: &str, elapsed: &str) {
    let value = cookie.split_once('=').expect("cookie pair").1;
    let aged = sqlx::query(
        "UPDATE platform.browser_sessions
            SET created_at = created_at - $2::interval,
                last_active_at = last_active_at - $2::interval,
                fresh_at = fresh_at - $2::interval,
                idle_expires_at = idle_expires_at - $2::interval,
                expires_at = expires_at - $2::interval
          WHERE session_hash = sha256(convert_to($1, 'UTF8'))",
    )
    .bind(value)
    .bind(elapsed)
    .execute(srv.operator_pool().pool())
    .await
    .expect("session ages");
    assert_eq!(aged.rows_affected(), 1, "the cookie names one session");
}

/// Platform console sessions end everywhere under the same rules:
///   1. a session signed in on one replica serves the other, and ends on
///      both 15 minutes after its last request;
///   2. activity moves the idle deadline but never past the eight-hour
///      absolute one, after which the session ends;
///   3. logout on one replica ends the session on the other;
///   4. suspension ends the operator's sessions, and reactivation does not
///      revive them;
///   5. a password change ends sessions from the earlier password, and only
///      the new password signs in;
///   6. when the session store cannot be written, a platform cookie is
///      refused as unavailable, never accepted or read as signed out.
///
/// # Panics
/// Panics when any session outlives its rule or the store failure reads
/// differently.
#[tokio::test(flavor = "multi_thread")]
async fn platform_console_sessions_end_on_every_replica() {
    let (srv, _root, api) = console_server().await;
    let replica = srv
        .start_replica(
            WyrdTestServer::builder()
                .with_public_url_for_test(super::SOCIAL_ORIGIN)
                .with_trusted_ingress_for_test(&[INGRESS], CLIENT_HEADER),
        )
        .await
        .expect("replica starts");
    let principal = register_password_operator(&srv, &api, "ops").await;

    // 1. Idle expiry, observed on both replicas.
    let idle = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    assert_eq!(session_status(&replica, &idle).await, StatusCode::OK);
    age_session(&srv, &idle, "14 minutes").await;
    assert_eq!(
        session_status(&replica, &idle).await,
        StatusCode::OK,
        "activity within the window"
    );
    age_session(&srv, &idle, "16 minutes").await;
    assert_eq!(
        session_status(&replica, &idle).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(session_status(&srv, &idle).await, StatusCode::UNAUTHORIZED);

    // 2. Activity cannot extend the absolute deadline.
    let long = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    // Seven hours 59 minutes since sign-in, the last request just now.
    let value = long.split_once('=').expect("cookie pair").1;
    sqlx::query(
        "UPDATE platform.browser_sessions
            SET created_at = created_at - interval '7 hours 59 minutes',
                expires_at = expires_at - interval '7 hours 59 minutes',
                idle_expires_at = LEAST(idle_expires_at,
                                        expires_at - interval '7 hours 59 minutes')
          WHERE session_hash = sha256(convert_to($1, 'UTF8'))",
    )
    .bind(value)
    .execute(srv.operator_pool().pool())
    .await
    .expect("session ages");
    let view = browser(
        &replica,
        Method::GET,
        "/platform/browser/session",
        &[&long],
        false,
        None,
    )
    .await;
    assert_eq!(view.status, StatusCode::OK, "{}", view.body);
    assert_eq!(
        view.body["idle_expires_at"], view.body["expires_at"],
        "activity stops at the absolute deadline: {}",
        view.body
    );
    age_session(&srv, &long, "2 minutes").await;
    assert_eq!(
        session_status(&replica, &long).await,
        StatusCode::UNAUTHORIZED
    );

    // 3. Logout on one replica ends the session on the other.
    let left = signed_in(&replica, "ops", OPERATOR_PASSWORD).await;
    let reply = browser(
        &replica,
        Method::POST,
        "/platform/browser/logout",
        &[&left],
        true,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    assert_eq!(session_status(&srv, &left).await, StatusCode::UNAUTHORIZED);

    // 4. Suspension ends the session for good.
    let suspended = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    for status in ["suspended", "active"] {
        let (code, body) = social_call(
            &srv,
            social_request(
                Method::PUT,
                &format!("/platform/admins/{principal}/status"),
                Some(&api),
                Some(json!({ "status": status })),
            ),
        )
        .await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
        assert_eq!(
            session_status(&replica, &suspended).await,
            StatusCode::UNAUTHORIZED,
            "after {status}"
        );
    }

    // 5. A password change ends sessions from the earlier password.
    let before = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    set_operator_password(&srv, &api, &principal, "copper finch 2026").await;
    assert_eq!(
        session_status(&replica, &before).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        password_login(&replica, "ops", OPERATOR_PASSWORD)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let after = signed_in(&replica, "ops", "copper finch 2026").await;

    // 6. An unwritable store refuses rather than accepts or signs out.
    let pool = srv.operator_pool();
    super::fail_writes_to(
        pool.pool(),
        "console",
        "platform.browser_sessions",
        "UPDATE",
    )
    .await;
    assert_eq!(
        session_status(&replica, &after).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let reply = browser(
        &srv,
        Method::GET,
        "/platform/tenants",
        &[&after],
        false,
        None,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    super::stop_failing_writes(pool.pool(), "console", "platform.browser_sessions").await;
    assert_eq!(session_status(&replica, &after).await, StatusCode::OK);
}

/// The platform login-binding cookie's name.
const LOGIN_COOKIE: &str = "wyrd_platform_login";

/// A begun platform browser OIDC login: its binding cookie pair, its state,
/// the nonce the provider must echo and the authorization URL.
struct BegunOidc {
    /// The `wyrd_platform_login` cookie pair.
    binding: String,
    /// The opaque state the provider returns.
    state: String,
    /// The nonce the ID token must carry.
    nonce: String,
    /// The provider authorization URL.
    url: url::Url,
}

/// Begin a platform browser OIDC login from this deployment's origin.
///
/// # Panics
/// Panics when begin is refused or sets no binding cookie.
async fn begin_oidc(srv: &WyrdTestServer) -> BegunOidc {
    let reply = browser(
        srv,
        Method::POST,
        "/platform/browser/oidc/login",
        &[],
        true,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let set = reply
        .set_cookies
        .iter()
        .find(|value| value.starts_with(&format!("{LOGIN_COOKIE}=")))
        .expect("a login binding cookie");
    for attribute in [
        "; Path=/platform;",
        "; HttpOnly",
        "; SameSite=Lax",
        "; Secure",
    ] {
        assert!(set.contains(attribute), "{attribute} is set: {set}");
    }
    let url = url::Url::parse(
        reply.body["authorization_url"]
            .as_str()
            .expect("authorization url"),
    )
    .expect("authorization url parses");
    let query = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .expect("authorization parameter")
    };
    BegunOidc {
        binding: reply.cookie(LOGIN_COOKIE).expect("binding pair"),
        state: query("state"),
        nonce: query("nonce"),
        url: url.clone(),
    }
}

/// Present the provider's return for `state` to the platform browser
/// callback with `cookies`.
async fn oidc_callback(
    srv: &WyrdTestServer,
    cookies: &[&str],
    state: &str,
    issuer: &str,
) -> BrowserReply {
    browser(
        srv,
        Method::POST,
        "/platform/browser/oidc/callback",
        cookies,
        true,
        Some(&json!({ "code": "provider-code", "state": state, "iss": issuer })),
    )
    .await
}

/// Configure the platform OIDC connection to `issuer` as a public client.
///
/// # Panics
/// Panics when configuration is refused.
async fn configure_platform_oidc(srv: &WyrdTestServer, api: &str, issuer: &str) {
    let resp = srv
        .oneshot(super::platform_request(
            Method::PUT,
            "/platform/oidc/connection",
            api,
            Some(json!({
                "issuer_url": issuer,
                "client_id": super::PLATFORM_CLIENT,
                "client_auth": { "method": "public" },
            })),
        ))
        .await
        .expect("configure route responds");
    assert_eq!(resp.status(), StatusCode::OK, "connection configures");
}

/// A pre-registered platform operator signs in to the platform console
/// through the platform OIDC connection:
///   1. begin requires this deployment's Origin, binds the login to this
///      browser with a platform-scoped cookie, and returns to the fixed
///      console callback;
///   2. a return without that browser's binding creates no session;
///   3. an authenticated but unregistered subject creates no session;
///   4. the registered subject gets an opaque `oidc` session whose metadata
///      and cookies carry no provider token;
///   5. the same return cannot be replayed;
///   6. an API-token login's state cannot finish a browser login, nor the
///      reverse;
///   7. replacing the connection ends the sessions it created, and the
///      pinned subject signs in again.
///
/// # Panics
/// Panics when any step signs in, refuses or reveals differently.
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_operator_signs_in_to_the_console_through_platform_oidc() {
    let (srv, _root, api) = console_server().await;
    let provider = wiremock::MockServer::start().await;
    let issuer = provider.uri();
    let mount =
        |reply| super::mount_platform_provider(&provider, super::platform_key_set("mock-1"), reply);
    mount(wiremock::ResponseTemplate::new(500)).await;
    configure_platform_oidc(&srv, &api, &issuer).await;
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/admins",
            Some(&api),
            Some(json!({ "name": "ops-lead", "match_claim": "ops@example.com" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 1. Begin is same-origin, browser-bound and returns to the console.
    let reply = browser(
        &srv,
        Method::POST,
        "/platform/browser/oidc/login",
        &[],
        false,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    let begun = begin_oidc(&srv).await;
    let redirect = begun
        .url
        .query_pairs()
        .find(|(key, _)| key == "redirect_uri")
        .map(|(_, value)| value.into_owned());
    assert_eq!(
        redirect.as_deref(),
        Some("http://wyrd.test/platform/ui/callback")
    );

    // 2. Another browser's return, or one with no binding, is refused.
    mount(super::platform_token_reply(
        &issuer,
        &begun.nonce,
        super::PLATFORM_CLIENT,
        "mock-1",
    ))
    .await;
    let other = begin_oidc(&srv).await;
    for cookies in [vec![], vec![other.binding.as_str()]] {
        let reply = oidc_callback(&srv, &cookies, &begun.state, &issuer).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
        assert!(reply.cookie(PLATFORM_COOKIE).is_none());
    }

    // 3. An unregistered subject gets nothing.
    mount(super::identity_token_reply(
        &issuer,
        &other.nonce,
        super::PLATFORM_CLIENT,
        "mock-1",
        "provider-subject-9",
        "stranger@example.com",
    ))
    .await;
    let reply = oidc_callback(&srv, &[&other.binding], &other.state, &issuer).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert!(reply.cookie(PLATFORM_COOKIE).is_none());

    // 4. The registered subject signs in to an oidc session.
    mount(super::platform_token_reply(
        &issuer,
        &begun.nonce,
        super::PLATFORM_CLIENT,
        "mock-1",
    ))
    .await;
    let reply = oidc_callback(&srv, &[&begun.binding], &begun.state, &issuer).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["method"], "oidc");
    assert_eq!(reply.body["name"], "ops-lead");
    let revealed = format!("{} {:?}", reply.body, reply.set_cookies);
    assert!(
        !revealed.contains("provider-access") && !revealed.contains("eyJ"),
        "{revealed}"
    );
    let session = reply.cookie(PLATFORM_COOKIE).expect("platform cookie");
    let tenants = browser(
        &srv,
        Method::GET,
        "/platform/tenants",
        &[&session],
        false,
        None,
    )
    .await;
    assert_eq!(tenants.status, StatusCode::OK, "{}", tenants.body);

    // 5. The return is single-use.
    let replay = oidc_callback(&srv, &[&begun.binding], &begun.state, &issuer).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED, "{}", replay.body);

    // 6. API-token and browser logins cannot finish each other.
    let (token_state, token_nonce) = super::begin_platform_login(&srv).await;
    mount(super::platform_token_reply(
        &issuer,
        &token_nonce,
        super::PLATFORM_CLIENT,
        "mock-1",
    ))
    .await;
    let fresh = begin_oidc(&srv).await;
    let reply = oidc_callback(&srv, &[&fresh.binding], &token_state, &issuer).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    let (status, body) = super::platform_callback(&srv, &fresh.state, Some(&issuer)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // 7. Replacing the connection ends the sessions it created.
    configure_platform_oidc(&srv, &api, &issuer).await;
    assert_eq!(
        session_status(&srv, &session).await,
        StatusCode::UNAUTHORIZED
    );
    let again = begin_oidc(&srv).await;
    mount(super::platform_token_reply(
        &issuer,
        &again.nonce,
        super::PLATFORM_CLIENT,
        "mock-1",
    ))
    .await;
    let reply = oidc_callback(&srv, &[&again.binding], &again.state, &issuer).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

/// Remove the platform OIDC connection through the API-token channel.
///
/// # Panics
/// Panics when removal is refused.
async fn remove_platform_oidc(srv: &WyrdTestServer, api: &str) {
    let (status, body) = social_call(
        srv,
        social_request(Method::DELETE, "/platform/oidc/connection", Some(api), None),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

/// Removing the platform OIDC connection ends its browser authority for
/// good, however it is installed again:
///   1. after removal and a reinstall at the same issuer, the old OIDC
///      session stays refused, and a login or re-authentication begun before
///      removal cannot finish, though the provider answers it;
///   2. a password session and the API-token channel keep working, and a
///      fresh OIDC sign-in succeeds;
///   3. after removal and a reinstall at a different issuer, a session from
///      the earlier connection stays refused.
///
/// # Panics
/// Panics when an old session or login outlives removal, or a preserved way
/// in stops working.
#[tokio::test(flavor = "multi_thread")]
async fn removing_platform_oidc_ends_its_sessions_for_good() {
    let (srv, _root, api) = console_server().await;
    let provider = wiremock::MockServer::start().await;
    let issuer = provider.uri();
    let mount =
        |reply| super::mount_platform_provider(&provider, super::platform_key_set("mock-1"), reply);
    let token_for =
        |nonce: &str| super::platform_token_reply(&issuer, nonce, super::PLATFORM_CLIENT, "mock-1");
    mount(wiremock::ResponseTemplate::new(500)).await;
    configure_platform_oidc(&srv, &api, &issuer).await;
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/admins",
            Some(&api),
            Some(json!({ "name": "ops-lead", "match_claim": "ops@example.com" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    register_password_operator(&srv, &api, "keeper").await;
    let kept = signed_in(&srv, "keeper", OPERATOR_PASSWORD).await;

    let oidc_session = |begun: BegunOidc| {
        let (srv, issuer) = (&srv, &issuer);
        async move {
            let reply = oidc_callback(srv, &[&begun.binding], &begun.state, issuer).await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            reply.cookie(PLATFORM_COOKIE).expect("platform cookie")
        }
    };
    let begun = begin_oidc(&srv).await;
    mount(token_for(&begun.nonce)).await;
    let session = oidc_session(begun).await;
    let pending = begin_oidc(&srv).await;
    let reply = browser(
        &srv,
        Method::POST,
        "/platform/browser/oidc/reauth",
        &[&session],
        true,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let reauth_binding = reply.cookie(LOGIN_COOKIE).expect("reauth binding");
    let reauth_url = url::Url::parse(reply.body["authorization_url"].as_str().expect("url"))
        .expect("url parses");
    let reauth: std::collections::HashMap<String, String> =
        reauth_url.query_pairs().into_owned().collect();

    // 1. Same-issuer reinstall revives nothing begun before removal.
    remove_platform_oidc(&srv, &api).await;
    configure_platform_oidc(&srv, &api, &issuer).await;
    assert_eq!(
        session_status(&srv, &session).await,
        StatusCode::UNAUTHORIZED
    );
    mount(token_for(&pending.nonce)).await;
    let reply = oidc_callback(&srv, &[&pending.binding], &pending.state, &issuer).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert!(reply.cookie(PLATFORM_COOKIE).is_none());
    mount(token_for(&reauth["nonce"])).await;
    let reply = oidc_callback(
        &srv,
        &[&session, &reauth_binding],
        &reauth["state"],
        &issuer,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert_eq!(
        session_status(&srv, &session).await,
        StatusCode::UNAUTHORIZED
    );

    // 2. Password and API-token access survive; a fresh sign-in works.
    assert_eq!(session_status(&srv, &kept).await, StatusCode::OK);
    let (status, body) = social_call(
        &srv,
        social_request(Method::GET, "/platform/tenants", Some(&api), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let begun = begin_oidc(&srv).await;
    mount(token_for(&begun.nonce)).await;
    let fresh = oidc_session(begun).await;
    assert_eq!(session_status(&srv, &fresh).await, StatusCode::OK);

    // 3. A reinstall at another issuer does not revive it either.
    remove_platform_oidc(&srv, &api).await;
    let elsewhere = wiremock::MockServer::start().await;
    super::mount_platform_provider(
        &elsewhere,
        super::platform_key_set("mock-2"),
        wiremock::ResponseTemplate::new(500),
    )
    .await;
    configure_platform_oidc(&srv, &api, &elsewhere.uri()).await;
    assert_eq!(session_status(&srv, &fresh).await, StatusCode::UNAUTHORIZED);
    assert_eq!(session_status(&srv, &kept).await, StatusCode::OK);
}

/// A token endpoint that answers each code exchange only when the journey
/// releases it: every exchange is announced on `arrived`, then waits for the
/// next body sent on `release`.
struct HeldTokenEndpoint {
    /// The token endpoint URL to advertise.
    url: String,
    /// One message per code exchange the endpoint has received.
    arrived: tokio::sync::mpsc::UnboundedReceiver<()>,
    /// Each body sent here answers the next held exchange.
    release: tokio::sync::mpsc::UnboundedSender<Value>,
}

impl HeldTokenEndpoint {
    /// Serve a held token endpoint on a free local port.
    ///
    /// # Panics
    /// Panics when no local port can be bound.
    async fn start() -> Self {
        let (arrived_tx, arrived) = tokio::sync::mpsc::unbounded_channel();
        let (release, bodies) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(bodies));
        let app = axum::Router::new().route(
            "/token",
            axum::routing::post(move || {
                let (arrived_tx, bodies) = (arrived_tx.clone(), std::sync::Arc::clone(&bodies));
                async move {
                    arrived_tx.send(()).expect("the journey is listening");
                    let body = bodies
                        .lock()
                        .await
                        .recv()
                        .await
                        .expect("the journey releases it");
                    axum::Json(body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("token endpoint binds");
        let url = format!(
            "http://{}/token",
            listener.local_addr().expect("bound address")
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        Self {
            url,
            arrived,
            release,
        }
    }
}

/// A callback already exchanging its code when the platform OIDC
/// connection is removed and reinstalled cannot create a session:
///   1. the callback's code exchange reaches the provider and is held there;
///   2. the connection is removed and reinstalled at the same issuer;
///   3. once the provider returns a valid token for the original login, the
///      callback is refused, sets no platform cookie and leaves no live OIDC
///      session;
///   4. a fresh sign-in after the reinstall succeeds, and a password session
///      and the API-token channel keep working.
///
/// # Panics
/// Panics when the held callback signs in, or a preserved way in stops
/// working.
#[tokio::test(flavor = "multi_thread")]
async fn removing_platform_oidc_refuses_a_callback_already_exchanging_its_code() {
    let (srv, _root, api) = console_server().await;
    let provider = wiremock::MockServer::start().await;
    let issuer = provider.uri();
    let mut token = HeldTokenEndpoint::start().await;
    super::mount_platform_discovery(&provider, super::platform_key_set("mock-1"), &token.url).await;
    let token_for = |nonce: &str| {
        super::identity_token_body(
            &issuer,
            nonce,
            super::PLATFORM_CLIENT,
            "mock-1",
            "provider-subject-1",
            "ops@example.com",
            true,
        )
    };
    configure_platform_oidc(&srv, &api, &issuer).await;
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/admins",
            Some(&api),
            Some(json!({ "name": "ops-lead", "match_claim": "ops@example.com" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    register_password_operator(&srv, &api, "keeper").await;
    let kept = signed_in(&srv, "keeper", OPERATOR_PASSWORD).await;

    // 1–3. Removal and reinstall land while the provider holds the answer.
    let held = begin_oidc(&srv).await;
    let cookies = [held.binding.as_str()];
    let (reply, ()) = tokio::join!(oidc_callback(&srv, &cookies, &held.state, &issuer), async {
        token
            .arrived
            .recv()
            .await
            .expect("the code exchange arrives");
        remove_platform_oidc(&srv, &api).await;
        configure_platform_oidc(&srv, &api, &issuer).await;
        token
            .release
            .send(token_for(&held.nonce))
            .expect("endpoint waits");
    });
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert!(reply.cookie(PLATFORM_COOKIE).is_none());
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM platform.browser_sessions
          WHERE connection_revision IS NOT NULL AND revoked_at IS NULL",
    )
    .fetch_one(srv.operator_pool().pool())
    .await
    .expect("sessions count");
    assert_eq!(live, 0, "the held callback left no OIDC session");

    // 4. A fresh sign-in, the password session and the API token still work.
    let begun = begin_oidc(&srv).await;
    token
        .release
        .send(token_for(&begun.nonce))
        .expect("endpoint waits");
    let reply = oidc_callback(&srv, &[&begun.binding], &begun.state, &issuer).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let fresh = reply.cookie(PLATFORM_COOKIE).expect("platform cookie");
    assert_eq!(session_status(&srv, &fresh).await, StatusCode::OK);
    assert_eq!(session_status(&srv, &kept).await, StatusCode::OK);
    let (status, body) = social_call(
        &srv,
        social_request(Method::GET, "/platform/tenants", Some(&api), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Make the session `cookie` names hold no fresh proof, as if its last
/// sign-in or re-authentication were six minutes ago.
///
/// # Panics
/// Panics when the update fails or matches no session.
async fn stale_proof(srv: &WyrdTestServer, cookie: &str) {
    let value = cookie.split_once('=').expect("cookie pair").1;
    let staled = sqlx::query(
        "UPDATE platform.browser_sessions SET fresh_at = fresh_at - interval '6 minutes'
          WHERE session_hash = sha256(convert_to($1, 'UTF8'))",
    )
    .bind(value)
    .execute(srv.operator_pool().pool())
    .await
    .expect("proof stales");
    assert_eq!(staled.rows_affected(), 1, "the cookie names one session");
}

/// The destructive platform changes fresh proof guards: retiring workspace
/// `tenant`, changing a social provider, signup settings and SMTP.
fn destructive_changes(tenant: &str) -> Vec<(String, Value)> {
    vec![
        (
            format!("/platform/tenants/{tenant}/status"),
            json!({ "status": "suspended" }),
        ),
        (
            "/platform/social/providers/google".to_owned(),
            json!({ "client_id": "wyrd-google", "client_secret": "google-client-secret-value" }),
        ),
        (
            "/platform/login-settings".to_owned(),
            json!({ "password_enabled": true, "signup_enabled": false,
                "signup_workspace_cap": 4, "signup_challenge": null }),
        ),
        (
            "/platform/mail".to_owned(),
            json!({ "host": "relay.wyrd.test", "port": 2525, "tls": "none",
                "username": "relay-user", "password": "relay-password-plaintext",
                "sender": "invites@wyrd.test" }),
        ),
    ]
}

/// What the destructive changes would alter, read through the API token.
async fn platform_settings(srv: &WyrdTestServer, api: &str, tenant: &str) -> Vec<Value> {
    let mut read = Vec::new();
    for uri in [
        format!("/platform/tenants/{tenant}"),
        "/platform/social/providers".to_owned(),
        "/platform/login-settings".to_owned(),
        "/platform/mail".to_owned(),
    ] {
        let (status, body) =
            social_call(srv, social_request(Method::GET, &uri, Some(api), None)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        read.push(body);
    }
    read
}

/// Attempt every destructive change with `cookie` and return each status.
async fn attempt_destructive_changes(
    srv: &WyrdTestServer,
    cookie: &str,
    tenant: &str,
) -> Vec<StatusCode> {
    let mut statuses = Vec::new();
    for (uri, body) in destructive_changes(tenant) {
        statuses.push(
            browser(srv, Method::PUT, &uri, &[cookie], true, Some(&body))
                .await
                .status,
        );
    }
    statuses
}

/// Create workspace `slug` through the API token and return its id.
///
/// # Panics
/// Panics when provisioning is refused.
async fn create_workspace(srv: &WyrdTestServer, api: &str, slug: &str) -> String {
    let (status, created) = social_call(
        srv,
        social_request(
            Method::POST,
            "/platform/tenants",
            Some(api),
            Some(json!({ "slug": slug, "display_name": slug })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created["tenant"]["id"]
        .as_str()
        .expect("tenant id")
        .to_owned()
}

/// Destructive platform changes from the console need fresh proof from the
/// same operator, by password:
///   1. a session whose proof is older than five minutes changes nothing:
///      workspace retirement, providers, signup settings and SMTP all refuse;
///   2. another operator's password, the bootstrap key, or a tenant session
///      cannot supply the proof;
///   3. the operator's own password re-authenticates the session, and the
///      same changes then succeed;
///   4. the API-token channel stays available without browser proof.
///
/// # Panics
/// Panics when a change lands without fresh proof or fresh proof is refused.
#[tokio::test(flavor = "multi_thread")]
async fn destructive_console_changes_need_fresh_password_proof() {
    let (srv, root, api) = console_server().await;
    register_password_operator(&srv, &api, "ops").await;
    let other = register_password_operator(&srv, &api, "other").await;
    set_operator_password(&srv, &api, &other, "copper finch 2026").await;
    let tenant = create_workspace(&srv, &api, "retiring").await;
    let cookie = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let before = platform_settings(&srv, &api, &tenant).await;

    // 1. Stale proof changes nothing.
    stale_proof(&srv, &cookie).await;
    for status in attempt_destructive_changes(&srv, &cookie, &tenant).await {
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert_eq!(
        platform_settings(&srv, &api, &tenant).await,
        before,
        "no mutation"
    );

    // 2. Nobody else's proof re-authenticates this session.
    let reauth = |cookies: Vec<String>, password: String| {
        let srv = &srv;
        async move {
            let cookies: Vec<&str> = cookies.iter().map(String::as_str).collect();
            browser(
                srv,
                Method::POST,
                "/platform/browser/password/reauth",
                &cookies,
                true,
                Some(&json!({ "password": password })),
            )
            .await
        }
    };
    for password in ["copper finch 2026", root.as_str()] {
        let reply = reauth(vec![cookie.clone()], password.to_owned()).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    }
    let reply = reauth(Vec::new(), OPERATOR_PASSWORD.to_owned()).await;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "no session, no proof"
    );
    for status in attempt_destructive_changes(&srv, &cookie, &tenant).await {
        assert_eq!(status, StatusCode::FORBIDDEN, "still stale");
    }
    assert_eq!(
        platform_settings(&srv, &api, &tenant).await,
        before,
        "no mutation"
    );

    // 3. The operator's own password makes the proof fresh.
    let reply = reauth(vec![cookie.clone()], OPERATOR_PASSWORD.to_owned()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["recent"], true);
    assert!(
        reply.cookie(PLATFORM_COOKIE).is_none(),
        "the session is kept"
    );
    for status in attempt_destructive_changes(&srv, &cookie, &tenant).await {
        assert!(status.is_success(), "{status}");
    }
    assert_ne!(
        platform_settings(&srv, &api, &tenant).await,
        before,
        "the changes landed"
    );

    // 4. The API token needs no browser proof.
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::PUT,
            &format!("/platform/tenants/{tenant}/status"),
            Some(&api),
            Some(json!({ "status": "active" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// [`authenticated_body`] as a token-endpoint reply.
///
/// # Panics
/// As [`authenticated_body`].
fn authenticated_at(
    issuer: &str,
    nonce: &str,
    subject: &str,
    email: &str,
    auth_time: i64,
) -> wiremock::ResponseTemplate {
    wiremock::ResponseTemplate::new(200)
        .set_body_json(authenticated_body(issuer, nonce, subject, email, auth_time))
}

/// A token-endpoint body whose ID token, for `nonce`, asserts provider
/// `subject` with verified `email` and an authentication at `auth_time`.
///
/// # Panics
/// Panics when the test key does not load or the token does not sign.
fn authenticated_body(
    issuer: &str,
    nonce: &str,
    subject: &str,
    email: &str,
    auth_time: i64,
) -> Value {
    let now = chrono::Utc::now().timestamp();
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
    header.kid = Some("mock-1".to_owned());
    let key = jsonwebtoken::EncodingKey::from_ed_pem(super::PLATFORM_SIGNING_KEY.as_bytes())
        .expect("test key loads");
    let id_token = jsonwebtoken::encode(
        &header,
        &json!({
            "iss": issuer, "sub": subject, "aud": super::PLATFORM_CLIENT,
            "exp": now + 3600, "iat": now, "nonce": nonce,
            "email": email, "email_verified": true, "auth_time": auth_time,
        }),
        &key,
    )
    .expect("token signs");
    json!({ "access_token": "provider-access", "token_type": "Bearer", "id_token": id_token })
}

/// Begin re-authenticating the console session `cookie` through the platform
/// IdP, returning the binding cookie pair, state and nonce.
///
/// # Panics
/// Panics when begin is refused or does not force a new provider login.
async fn begin_reauth(srv: &WyrdTestServer, cookie: &str) -> (String, String, String) {
    let reply = browser(srv, Method::POST, REAUTH, &[cookie], true, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let url = url::Url::parse(reply.body["authorization_url"].as_str().expect("url"))
        .expect("url parses");
    let query: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    assert_eq!(query.get("prompt").map(String::as_str), Some("login"));
    assert_eq!(query.get("max_age").map(String::as_str), Some("0"));
    (
        reply.cookie(LOGIN_COOKIE).expect("binding"),
        query["state"].clone(),
        query["nonce"].clone(),
    )
}

/// Assert the session `cookie` names is live without recent proof, and that
/// the server refuses it a sensitive change for that reason.
///
/// # Panics
/// Panics when the proof reads as recent or the change is admitted.
async fn assert_unproven(srv: &WyrdTestServer, cookie: &str, why: &str) {
    let session = browser(
        srv,
        Method::GET,
        "/platform/browser/session",
        &[cookie],
        false,
        None,
    )
    .await;
    assert_eq!(session.status, StatusCode::OK, "{why}: {}", session.body);
    assert_eq!(session.body["recent"], false, "{why}: {}", session.body);
    let settings = json!({ "password_enabled": true, "signup_enabled": false,
        "signup_workspace_cap": 4, "signup_challenge": null });
    let reply = browser(
        srv,
        Method::PUT,
        "/platform/login-settings",
        &[cookie],
        true,
        Some(&settings),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{why}: {}", reply.body);
    assert_eq!(
        reply.body["code"], "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED",
        "{why}"
    );
}

/// A platform IdP holding every code exchange until the journey answers it,
/// one operator registered there as `ops-lead` who also has a password, and
/// that operator's live OIDC console session.
struct FederatedOperator {
    /// The provider's issuer, kept serving discovery.
    provider: wiremock::MockServer,
    /// The provider's token endpoint.
    token: HeldTokenEndpoint,
    /// The operator's OIDC session cookie pair.
    session: String,
}

impl FederatedOperator {
    /// Connect the provider to `srv`, register the operator and sign them in.
    ///
    /// # Panics
    /// Panics when any setup step is refused.
    async fn start(srv: &WyrdTestServer, api: &str) -> Self {
        let provider = wiremock::MockServer::start().await;
        let token = HeldTokenEndpoint::start().await;
        super::mount_platform_discovery(&provider, super::platform_key_set("mock-1"), &token.url)
            .await;
        configure_platform_oidc(srv, api, &provider.uri()).await;
        let (status, body) = social_call(
            srv,
            social_request(
                Method::POST,
                "/platform/admins",
                Some(api),
                Some(json!({ "name": "ops-lead", "match_claim": "ops@example.com" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let principal = body["principal_id"].as_str().expect("principal id");
        set_operator_password(srv, api, principal, OPERATOR_PASSWORD).await;
        let mut operator = Self {
            provider,
            token,
            session: String::new(),
        };
        let begun = begin_oidc(srv).await;
        operator.answer(&begun.nonce);
        let reply = operator
            .callback(srv, &[&begun.binding], &begun.state)
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        operator.arrived().await;
        operator.session = reply.cookie(PLATFORM_COOKIE).expect("platform cookie");
        operator
    }

    /// Answer the next code exchange as this operator, freshly authenticated.
    ///
    /// # Panics
    /// Panics when the token endpoint is gone.
    fn answer(&self, nonce: &str) {
        let now = chrono::Utc::now().timestamp();
        self.token
            .release
            .send(authenticated_body(
                &self.provider.uri(),
                nonce,
                "provider-subject-1",
                "ops@example.com",
                now,
            ))
            .expect("endpoint waits");
    }

    /// Wait until the provider has received the next code exchange.
    ///
    /// # Panics
    /// Panics when the token endpoint is gone.
    async fn arrived(&mut self) {
        self.token
            .arrived
            .recv()
            .await
            .expect("the exchange arrives");
    }

    /// The provider's return for `state`, presented with `cookies`.
    async fn callback(&self, srv: &WyrdTestServer, cookies: &[&str], state: &str) -> BrowserReply {
        oidc_callback(srv, cookies, state, &self.provider.uri()).await
    }
}

/// An operator with both ways to sign in confirms a session only through the
/// one that created it. A mismatched proof is refused, even when valid for the
/// same person, and leaves the session as unproven as it was:
///   1. a password does not refresh a session signed in through the IdP;
///   2. a password session cannot begin an IdP re-authentication, nor finish
///      one its operator's IdP session began;
///   3. each session's own method then refreshes it.
///
/// # Panics
/// Panics when a mismatched proof refreshes a session or a matching one does
/// not.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_is_confirmed_only_through_the_method_that_created_it() {
    let (srv, _root, api) = console_server().await;
    let operator = FederatedOperator::start(&srv, &api).await;
    let federated = operator.session.clone();
    let local = signed_in(&srv, "ops-lead", OPERATOR_PASSWORD).await;
    stale_proof(&srv, &federated).await;
    stale_proof(&srv, &local).await;
    let password = |cookie: String| {
        let srv = &srv;
        async move {
            let body = json!({ "password": OPERATOR_PASSWORD });
            let uri = "/platform/browser/password/reauth";
            browser(srv, Method::POST, uri, &[&cookie], true, Some(&body)).await
        }
    };

    // 1. The right password, for a session it did not create.
    let reply = password(federated.clone()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert_unproven(&srv, &federated, "a password on an IdP session").await;

    // 2. The right IdP identity, for a session it did not create.
    let reply = browser(&srv, Method::POST, REAUTH, &[&local], true, None).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert!(reply.cookie(LOGIN_COOKIE).is_none(), "nothing has begun");
    let (binding, state, nonce) = begin_reauth(&srv, &federated).await;
    operator.answer(&nonce);
    let reply = operator.callback(&srv, &[&local, &binding], &state).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert_unproven(&srv, &local, "an IdP return on a password session").await;
    assert_unproven(&srv, &federated, "a return its session did not present").await;

    // 3. Each session's own method.
    let reply = password(local.clone()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["recent"], true);
    assert_unproven(&srv, &federated, "the other session's proof").await;
}

/// A cancelled IdP re-authentication refreshes nothing, however its return is
/// timed:
///   1. cancelling needs this deployment's Origin and a live session, and
///      succeeds again when nothing is pending;
///   2. a return that arrives after the cancellation is refused;
///   3. a return whose code exchange the provider is still holding when the
///      cancellation lands is refused too;
///   4. the session itself stays signed in, another session's cancellation
///      does not touch it, and a later re-authentication refreshes it.
///
/// # Panics
/// Panics when a cancelled re-authentication refreshes proof, or a later one
/// does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_confirmation_never_refreshes_its_session() {
    let (srv, _root, api) = console_server().await;
    let mut operator = FederatedOperator::start(&srv, &api).await;
    let session = operator.session.clone();
    let local = signed_in(&srv, "ops-lead", OPERATOR_PASSWORD).await;
    stale_proof(&srv, &session).await;
    let cancel = |cookies: Vec<String>, same_origin: bool| {
        let srv = &srv;
        async move {
            let cookies: Vec<&str> = cookies.iter().map(String::as_str).collect();
            browser(srv, Method::DELETE, REAUTH, &cookies, same_origin, None)
                .await
                .status
        }
    };

    // 1. The cancellation is this browser's own.
    let (binding, state, _) = begin_reauth(&srv, &session).await;
    let mine = vec![session.clone()];
    assert_eq!(cancel(mine.clone(), false).await, StatusCode::FORBIDDEN);
    assert_eq!(cancel(Vec::new(), true).await, StatusCode::UNAUTHORIZED);
    assert_eq!(cancel(mine.clone(), true).await, StatusCode::NO_CONTENT);
    assert_eq!(cancel(mine.clone(), true).await, StatusCode::NO_CONTENT);

    // 2. The provider returns afterwards.
    let reply = operator.callback(&srv, &[&session, &binding], &state).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert_unproven(&srv, &session, "a return after cancelling").await;

    // 3. The provider is answering while the cancellation lands.
    let (binding, state, nonce) = begin_reauth(&srv, &session).await;
    let issuer = operator.provider.uri();
    let cookies = [session.as_str(), binding.as_str()];
    let (reply, ()) = tokio::join!(oidc_callback(&srv, &cookies, &state, &issuer), async {
        operator.arrived().await;
        assert_eq!(cancel(mine.clone(), true).await, StatusCode::NO_CONTENT);
        operator.answer(&nonce);
    });
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    assert_unproven(&srv, &session, "a return cancelled in flight").await;

    // 4. Only this session's cancellation counts, and only for what it had begun.
    let (binding, state, nonce) = begin_reauth(&srv, &session).await;
    assert_eq!(cancel(vec![local], true).await, StatusCode::NO_CONTENT);
    operator.answer(&nonce);
    let reply = operator.callback(&srv, &[&session, &binding], &state).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["recent"], true);
}

/// Destructive platform changes from the console accept forced-fresh proof
/// from the platform IdP, and only from the same operator:
///   1. re-authentication begins only from a live platform session and asks
///      the provider for a new login (`prompt=login`, `max_age=0`);
///   2. a return for another registered operator, or one whose
///      authentication is older than five minutes, refreshes nothing;
///   3. a fresh return for the same operator refreshes the session it
///      began from, without a new cookie, and the change then succeeds.
///
/// # Panics
/// Panics when proof is accepted from the wrong identity or time, or
/// refused from the right one.
#[tokio::test(flavor = "multi_thread")]
async fn destructive_console_changes_accept_forced_fresh_idp_proof() {
    let (srv, _root, api) = console_server().await;
    let provider = wiremock::MockServer::start().await;
    let issuer = provider.uri();
    let mount =
        |reply| super::mount_platform_provider(&provider, super::platform_key_set("mock-1"), reply);
    mount(wiremock::ResponseTemplate::new(500)).await;
    configure_platform_oidc(&srv, &api, &issuer).await;
    let now = chrono::Utc::now().timestamp();
    let mut sessions = Vec::new();
    for (name, subject, email) in [
        ("ops-lead", "provider-subject-1", "ops@example.com"),
        ("deputy", "provider-subject-2", "deputy@example.com"),
    ] {
        let (status, body) = social_call(
            &srv,
            social_request(
                Method::POST,
                "/platform/admins",
                Some(&api),
                Some(json!({ "name": name, "match_claim": email })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let begun = begin_oidc(&srv).await;
        mount(authenticated_at(&issuer, &begun.nonce, subject, email, now)).await;
        let reply = oidc_callback(&srv, &[&begun.binding], &begun.state, &issuer).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        sessions.push(reply.cookie(PLATFORM_COOKIE).expect("platform cookie"));
    }
    let ops = sessions[0].clone();
    let tenant = create_workspace(&srv, &api, "retiring").await;
    let retire = format!("/platform/tenants/{tenant}/status");
    let suspend = json!({ "status": "suspended" });
    stale_proof(&srv, &ops).await;
    let reply = browser(&srv, Method::PUT, &retire, &[&ops], true, Some(&suspend)).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);

    // 1. Re-authentication starts from a live session and forces a login.
    let reply = browser(
        &srv,
        Method::POST,
        "/platform/browser/oidc/reauth",
        &[],
        true,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);

    // 2. Another operator's, or an old, authentication refreshes nothing.
    for (subject, email, at) in [
        ("provider-subject-2", "deputy@example.com", now),
        ("provider-subject-1", "ops@example.com", now - 600),
    ] {
        let (binding, state, nonce) = begin_reauth(&srv, &ops).await;
        mount(authenticated_at(&issuer, &nonce, subject, email, at)).await;
        let reply = oidc_callback(&srv, &[&ops, &binding], &state, &issuer).await;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "{subject} at {at}: {}",
            reply.body
        );
        let reply = browser(&srv, Method::PUT, &retire, &[&ops], true, Some(&suspend)).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    }

    // 3. A fresh authentication by the same operator refreshes its session.
    let (binding, state, nonce) = begin_reauth(&srv, &ops).await;
    mount(authenticated_at(
        &issuer,
        &nonce,
        "provider-subject-1",
        "ops@example.com",
        chrono::Utc::now().timestamp(),
    ))
    .await;
    let reply = oidc_callback(&srv, &[&ops, &binding], &state, &issuer).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["recent"], true);
    assert_eq!(reply.body["name"], "ops-lead");
    assert!(
        reply.cookie(PLATFORM_COOKIE).is_none(),
        "the session is kept"
    );
    let reply = browser(&srv, Method::PUT, &retire, &[&ops], true, Some(&suspend)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

/// Background maintenance removes ended platform browser sessions in
/// bounded batches and keeps live ones:
///   1. revoked, idle-expired and absolute-expired sessions are deleted;
///   2. a live session survives and still signs the operator in.
///
/// # Panics
/// Panics when an ended session survives the purge or a live one does not.
#[tokio::test(flavor = "multi_thread")]
async fn maintenance_removes_ended_platform_sessions() {
    let (srv, _root, api) = console_server().await;
    register_password_operator(&srv, &api, "ops").await;
    let live = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let revoked = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let reply = browser(
        &srv,
        Method::POST,
        "/platform/browser/logout",
        &[&revoked],
        true,
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT, "{}", reply.body);
    let idle = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    age_session(&srv, &idle, "16 minutes").await;
    let expired = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    age_session(&srv, &expired, "9 hours").await;

    let sessions = srv
        .state()
        .auth
        .platform_login
        .as_ref()
        .expect("platform login is built")
        .sessions();
    let mut batches = Vec::new();
    loop {
        let removed = sessions
            .purge_ended_browser_sessions()
            .await
            .expect("purge runs");
        batches.push(removed);
        if removed == 0 {
            break;
        }
    }
    assert_eq!(batches, [3, 0], "every ended session goes, then nothing");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM platform.browser_sessions")
        .fetch_one(srv.operator_pool().pool())
        .await
        .expect("sessions count");
    assert_eq!(remaining, 1, "only the live session remains");
    assert_eq!(session_status(&srv, &live).await, StatusCode::OK);
}

/// The signed-out platform entry reads which sign-in methods it may offer:
///   1. `GET /platform/browser/methods` needs no session or Origin and
///      answers `{"password": true, "oidc": false}` while no platform OIDC
///      connection exists, exactly when OIDC begin answers `404`;
///   2. once a connection is configured it answers `"oidc": true` and
///      begin succeeds;
///   3. removing the connection withdraws it again.
///
/// # Panics
/// Panics when the read disagrees with what platform sign-in accepts.
#[tokio::test(flavor = "multi_thread")]
async fn the_platform_entry_reads_its_sign_in_methods() {
    let (srv, _root, api) = console_server().await;
    let methods = || async {
        let reply = browser(
            &srv,
            Method::GET,
            "/platform/browser/methods",
            &[],
            false,
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(reply.set_cookies.is_empty(), "the read sets no cookie");
        reply.body
    };

    // 1. No connection: password only, and OIDC begin is 404.
    assert_eq!(methods().await, json!({ "password": true, "oidc": false }));
    let begun = browser(
        &srv,
        Method::POST,
        "/platform/browser/oidc/login",
        &[],
        true,
        None,
    )
    .await;
    assert_eq!(begun.status, StatusCode::NOT_FOUND, "{}", begun.body);

    // 2. A configured connection is offered, and begin works.
    let provider = wiremock::MockServer::start().await;
    super::mount_platform_provider(
        &provider,
        super::platform_key_set("mock-1"),
        wiremock::ResponseTemplate::new(500),
    )
    .await;
    configure_platform_oidc(&srv, &api, &provider.uri()).await;
    assert_eq!(methods().await, json!({ "password": true, "oidc": true }));
    begin_oidc(&srv).await;

    // 3. Removing it withdraws the button again.
    let resp = srv
        .oneshot(super::platform_request(
            Method::DELETE,
            "/platform/oidc/connection",
            &api,
            None,
        ))
        .await
        .expect("delete responds");
    assert!(resp.status().is_success(), "{}", resp.status());
    assert_eq!(methods().await, json!({ "password": true, "oidc": false }));
}

/// A relay save without a password keeps the stored one, as the signup
/// challenge keeps its secret; removing the username removes it:
///   1. a relay with a username and password stores the sealed password;
///   2. a save that omits the password, with the same username, keeps
///      exactly the stored envelope;
///   3. a save that changes the username without a password is refused
///      and changes nothing, since the password belongs to its username;
///   4. without fresh proof, even a removal changes nothing;
///   5. after re-authentication a save without a username removes the
///      stored password.
///
/// # Panics
/// Panics when a save keeps, removes or refuses the password differently.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_save_without_a_password_keeps_the_stored_one() {
    let (srv, _root, api) = console_server().await;
    register_password_operator(&srv, &api, "ops").await;
    let cookie = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let save = |body: Value| {
        let srv = &srv;
        let cookie = cookie.clone();
        async move {
            browser(
                srv,
                Method::PUT,
                "/platform/mail",
                &[&cookie],
                true,
                Some(&body),
            )
            .await
        }
    };
    let sealed = || async {
        sqlx::query_scalar::<_, Option<Vec<u8>>>(
            "SELECT smtp_password_enc FROM platform.login_settings",
        )
        .fetch_one(srv.operator_pool().pool())
        .await
        .expect("relay reads")
    };

    // 1. The first save stores the password.
    let reply = save(
        json!({ "host": "relay.wyrd.test", "port": 2525, "tls": "none",
        "username": "relay-user", "password": "relay-password-plaintext",
        "sender": "invites@wyrd.test" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["relay"]["password_set"], true);
    let stored = sealed().await.expect("a sealed password");

    // 2. Omitting it keeps the same envelope.
    let reply = save(
        json!({ "host": "relay2.wyrd.test", "port": 587, "tls": "starttls",
        "username": "relay-user", "sender": "invites@wyrd.test" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["relay"]["password_set"], true, "{}", reply.body);
    assert_eq!(reply.body["relay"]["host"], "relay2.wyrd.test");
    assert_eq!(
        sealed().await.as_ref(),
        Some(&stored),
        "the password is kept"
    );

    // 3. A new username needs its own password.
    let reply = save(
        json!({ "host": "relay3.wyrd.test", "port": 587, "tls": "starttls",
        "username": "someone-else", "sender": "invites@wyrd.test" }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(
        reply.body["code"], "WYRD_SPEC_400_VALIDATION",
        "{}",
        reply.body
    );
    let (status, read) = social_call(
        &srv,
        social_request(Method::GET, "/platform/mail", Some(&api), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["relay"]["host"], "relay2.wyrd.test", "nothing changed");
    assert_eq!(read["relay"]["username"], "relay-user");
    assert_eq!(sealed().await.as_ref(), Some(&stored));

    // 4. Without fresh proof, removal changes nothing.
    let removal = json!({ "host": "relay2.wyrd.test", "port": 587, "tls": "starttls",
        "sender": "invites@wyrd.test" });
    stale_proof(&srv, &cookie).await;
    let reply = save(removal.clone()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert_eq!(sealed().await.as_ref(), Some(&stored));

    // 5. Re-authenticated, a save without a username removes it.
    let reauth = browser(
        &srv,
        Method::POST,
        "/platform/browser/password/reauth",
        &[&cookie],
        true,
        Some(&json!({ "password": OPERATOR_PASSWORD })),
    )
    .await;
    assert_eq!(reauth.status, StatusCode::OK, "{}", reauth.body);
    let reply = save(removal).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["relay"]["password_set"], false, "{}", reply.body);
    assert_eq!(reply.body["relay"]["username"], Value::Null);
    assert_eq!(sealed().await, None, "the password is removed");
}
