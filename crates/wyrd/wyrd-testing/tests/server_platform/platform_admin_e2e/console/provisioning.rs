//! Workspace reservation and platform administrator journeys: an operator
//! signed in to the console invites a workspace's first administrator and
//! registers other administrators, against a real server and repository
//! Postgres.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;

use super::super::tenant_policy::{blocked_on, locked};
use super::super::{
    begin_google, enable_google, fail_writes_to, finish_google_session, identity_token_reply,
    initialize_platform_root, mail_to, mailpit, mount_platform_provider, platform_key_set,
    platform_session, social_call, social_request, stop_failing_writes,
};
use super::{
    BrowserReply, OPERATOR_PASSWORD, browser, console_server, register_password_operator,
    signed_in, stale_proof,
};

/// The password every invited first administrator chooses.
const OWNER_PASSWORD: &str = "violet otter 42 lamp";

/// Reserve workspace `slug` for `email` from the console session `cookie`.
async fn reserve(srv: &WyrdTestServer, cookie: &str, slug: &str, email: &str) -> BrowserReply {
    browser(
        srv,
        Method::POST,
        "/platform/tenants/reservations",
        &[cookie],
        true,
        Some(&json!({ "slug": slug, "display_name": slug, "owner_email": email })),
    )
    .await
}

/// Reserve workspace `slug`, returning its tenant id and enrollment code.
///
/// # Panics
/// Panics when the reservation is refused.
async fn reserved(srv: &WyrdTestServer, cookie: &str, slug: &str) -> (String, String) {
    let reply = reserve(srv, cookie, slug, "owner@example.test").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let id = reply.body["id"].as_str().expect("tenant id").to_owned();
    (id, code_of(&reply.body))
}

/// The one-time code in the enrollment link of `reserved`.
///
/// # Panics
/// Panics when the reply carries no enrollment link.
fn code_of(reserved: &Value) -> String {
    reserved["invitation_link"]
        .as_str()
        .and_then(|link| link.split_once("/signup#invitation="))
        .map(|(_, code)| code.to_owned())
        .expect("the link carries its code in the fragment")
}

/// Call the pending invitation of tenant `id` from the console session.
async fn owner_invitation(
    srv: &WyrdTestServer,
    cookie: &str,
    method: Method,
    id: &str,
    body: Option<&Value>,
) -> BrowserReply {
    let uri = format!("/platform/tenants/{id}/owner-invitation");
    browser(srv, method, &uri, &[cookie], true, body).await
}

/// Enroll as `username` in `slug` with invitation `code`.
async fn enroll(srv: &WyrdTestServer, slug: &str, code: &str, username: &str) -> BrowserReply {
    browser(
        srv,
        Method::POST,
        "/auth/browser/password/signup",
        &[],
        true,
        Some(&json!({
            "tenant": slug,
            "invitation_code": code,
            "username": username,
            "password": OWNER_PASSWORD,
        })),
    )
    .await
}

/// The one directory row whose key or name contains `slug`.
///
/// # Panics
/// Panics when the filtered page does not hold exactly that row.
async fn directory_row(srv: &WyrdTestServer, cookie: &str, slug: &str) -> Value {
    let page = browser(
        srv,
        Method::GET,
        &format!("/platform/tenants?limit=50&q={slug}"),
        &[cookie],
        false,
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let rows = page.body["tenants"].as_array().expect("tenants");
    assert_eq!(rows.len(), 1, "one workspace is named {slug}: {rows:?}");
    rows[0].clone()
}

/// How many Users, service accounts with an administrator kind and API keys
/// tenant `id` holds.
///
/// # Panics
/// Panics when the counts cannot be read.
async fn tenant_identities(srv: &WyrdTestServer, id: &str) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM wyrd.auth_users WHERE data_tenant_id = $1::uuid),
                (SELECT count(*) FROM wyrd.auth_service_accounts
                  WHERE data_tenant_id = $1::uuid AND principal_kind = 'tenant_admin'),
                (SELECT count(*) FROM wyrd.auth_api_keys WHERE data_tenant_id = $1::uuid)",
    )
    .bind(id)
    .fetch_one(srv.operator_pool().pool())
    .await
    .expect("identities read")
}

/// An operator reserves a workspace and its invited administrator activates
/// it, once:
///   1. reserving needs fresh proof and usable input, and answers with a
///      link, never a credential; the operator joins nothing;
///   2. the directory row carries the pending invitation, and the reserved
///      workspace admits no sign-in, suspension or second creation, by
///      console or API;
///   3. an expired link enrolls no one, and a replacement for another person
///      voids the earlier link;
///   4. enrolling creates the workspace's only User, as its administrator,
///      with no service account or key, and activates it;
///   5. the spent link, a replacement and a revocation are all refused
///      afterwards;
///   6. suspending the workspace ends the administrator's session and
///      restoring it lets them back in; the system workspace is marked
///      protected and cannot be suspended.
///
/// # Panics
/// Panics when any step admits, discloses or records differently.
#[tokio::test(flavor = "multi_thread")]
async fn an_invited_first_administrator_activates_a_reserved_workspace() {
    let (srv, _root, api) = console_server().await;
    register_password_operator(&srv, &api, "ops").await;
    let ops = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;

    // 1. Fresh proof, usable input and no credential in the answer.
    let stale = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    stale_proof(&srv, &stale).await;
    let refused = reserve(&srv, &stale, "northwind", "ana@example.test").await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.body["code"], "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED");
    let refused = reserve(&srv, &ops, "northwind", "not an address").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    let made = reserve(&srv, &ops, "northwind", "ana@example.test").await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.body);
    assert_eq!(made.body["invitation"]["delivery"], "not_emailed");
    let text = made.body.to_string();
    assert!(
        !text.contains("wyrd_sk_") && !text.contains("wyrd_global_"),
        "a reservation discloses no credential: {text}"
    );
    let id = made.body["id"].as_str().expect("id").to_owned();
    let first = code_of(&made.body);
    assert_eq!(tenant_identities(&srv, &id).await, (0, 0, 0));

    // 2. The workspace waits, visible and closed.
    let row = directory_row(&srv, &ops, "northwind").await;
    assert_eq!(row["status"], "provisioning");
    assert_eq!(row["owner_invitation"]["recipient"], "ana@example.test");
    assert!(
        !row.to_string().contains(&first),
        "the directory never repeats the link"
    );
    let again = reserve(&srv, &ops, "northwind", "eve@example.test").await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/tenants",
            Some(&api),
            Some(json!({ "slug": "northwind", "display_name": "Taken" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let suspend = |status: &str| json!({ "status": status });
    let uri = format!("/platform/tenants/{id}/status");
    let refused = browser(
        &srv,
        Method::PUT,
        &uri,
        &[&ops],
        true,
        Some(&suspend("suspended")),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);
    let sign_in = |username: &str| json!({ "tenant": "northwind", "username": username, "password": OWNER_PASSWORD });
    let refused = browser(
        &srv,
        Method::POST,
        "/auth/browser/password/login",
        &[],
        true,
        Some(&sign_in("ana")),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    // 3. Expiry and replacement.
    sqlx::query(
        "UPDATE wyrd.auth_user_invitations
            SET created_at = created_at - interval '25 hours',
                expires_at = expires_at - interval '25 hours'
          WHERE data_tenant_id = $1::uuid",
    )
    .bind(&id)
    .execute(srv.operator_pool().pool())
    .await
    .expect("invitation ages");
    let expired = enroll(&srv, "northwind", &first, "ana").await;
    assert_eq!(expired.status, StatusCode::UNAUTHORIZED, "{}", expired.body);
    assert_eq!(tenant_identities(&srv, &id).await.0, 0);
    let replaced = owner_invitation(
        &srv,
        &ops,
        Method::POST,
        &id,
        Some(&json!({ "owner_email": "bo@example.test" })),
    )
    .await;
    assert_eq!(replaced.status, StatusCode::OK, "{}", replaced.body);
    assert_eq!(replaced.body["invitation"]["recipient"], "bo@example.test");
    let second = code_of(&replaced.body);
    let superseded = enroll(&srv, "northwind", &first, "ana").await;
    assert_eq!(superseded.status, StatusCode::UNAUTHORIZED);

    // 4. Enrollment activates.
    let joined = enroll(&srv, "northwind", &second, "bob").await;
    assert!(joined.status.is_success(), "{}", joined.body);
    let session = joined
        .cookie("wyrd_session_northwind")
        .expect("a workspace session is set");
    assert_eq!(tenant_identities(&srv, &id).await, (1, 0, 0));
    let row = directory_row(&srv, &ops, "northwind").await;
    assert_eq!(row["status"], "active");
    assert_eq!(row.get("owner_invitation"), None);
    let users = "/v1/tenants/northwind/principals?limit=20";
    let listed = browser(&srv, Method::GET, users, &[&session], false, None).await;
    assert_eq!(
        listed.status,
        StatusCode::OK,
        "the first administrator administers access: {}",
        listed.body
    );
    let operator = browser(&srv, Method::GET, users, &[&ops], false, None).await;
    assert_eq!(operator.status, StatusCode::UNAUTHORIZED);

    // 5. Once.
    let replayed = enroll(&srv, "northwind", &second, "mallory").await;
    assert_eq!(replayed.status, StatusCode::UNAUTHORIZED);
    for (method, body) in [(Method::POST, Some(json!({}))), (Method::DELETE, None)] {
        let late = owner_invitation(&srv, &ops, method, &id, body.as_ref()).await;
        assert_eq!(late.status, StatusCode::CONFLICT, "{}", late.body);
    }

    // 6. Suspension and protection.
    for (state, expected) in [
        ("suspended", StatusCode::UNAUTHORIZED),
        ("active", StatusCode::OK),
    ] {
        let set = browser(
            &srv,
            Method::PUT,
            &uri,
            &[&ops],
            true,
            Some(&suspend(state)),
        )
        .await;
        assert_eq!(set.status, StatusCode::OK, "{}", set.body);
        let entry = browser(
            &srv,
            Method::POST,
            "/auth/browser/password/login",
            &[],
            true,
            Some(&sign_in("bob")),
        )
        .await;
        assert_eq!(entry.status, expected, "{state}: {}", entry.body);
    }
    let system = wyrd_spec::DataTenantId::SYSTEM_OWNER;
    let (_, row) = social_call(
        &srv,
        social_request(
            Method::GET,
            &format!("/platform/tenants/{system}"),
            Some(&api),
            None,
        ),
    )
    .await;
    assert_eq!(row["protected"], true, "{row}");
    let refused = browser(
        &srv,
        Method::PUT,
        &format!("/platform/tenants/{system}/status"),
        &[&ops],
        true,
        Some(&suspend("suspended")),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
}

/// Racing and withdrawn reservations settle on one outcome:
///   1. of two operators reserving one key at once, one succeeds and one
///      workspace exists;
///   2. of two people enrolling with one link at once, one becomes the
///      workspace's only User;
///   3. an acceptance racing a revocation leaves either an active workspace
///      with its administrator or a failed one with no User;
///   4. revoking releases the key: its link enrolls no one, the same tenant
///      is reserved again, and only the new link works;
///   5. a link stops working while the operator who issued it is suspended;
///   6. an interrupted headless creation keeps its key, so its administrator
///      never shares a workspace with an invited one.
///
/// # Panics
/// Panics when a race has two winners or a withdrawn link enrolls someone.
#[tokio::test(flavor = "multi_thread")]
async fn racing_reservations_and_acceptances_have_one_winner() {
    let (srv, _root, api) = console_server().await;
    let issuer = register_password_operator(&srv, &api, "ops").await;
    register_password_operator(&srv, &api, "second").await;
    let ops = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let other = signed_in(&srv, "second", OPERATOR_PASSWORD).await;

    // 1. One reservation per key.
    let (left, right) = tokio::join!(
        reserve(&srv, &ops, "contested", "a@example.test"),
        reserve(&srv, &other, "contested", "b@example.test"),
    );
    let mut statuses = [left.status, right.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    let won = if left.status == StatusCode::CREATED {
        left.body
    } else {
        right.body
    };
    let id = won["id"].as_str().expect("id").to_owned();
    assert_eq!(
        directory_row(&srv, &ops, "contested").await["id"],
        won["id"]
    );

    // 2. One acceptance per link.
    let code = code_of(&won);
    let (left, right) = tokio::join!(
        enroll(&srv, "contested", &code, "ana"),
        enroll(&srv, "contested", &code, "bob"),
    );
    assert_eq!(
        usize::from(left.status.is_success()) + usize::from(right.status.is_success()),
        1,
        "{} / {}",
        left.body,
        right.body
    );
    assert_eq!(tenant_identities(&srv, &id).await.0, 1);

    // 3. Acceptance against revocation.
    for round in 0..4 {
        let slug = format!("crossed-{round}");
        let (id, code) = reserved(&srv, &ops, &slug).await;
        let (joined, revoked) = tokio::join!(
            enroll(&srv, &slug, &code, "ana"),
            owner_invitation(&srv, &ops, Method::DELETE, &id, None),
        );
        let row = directory_row(&srv, &ops, &slug).await;
        let users = tenant_identities(&srv, &id).await.0;
        if joined.status.is_success() {
            assert_eq!(revoked.status, StatusCode::CONFLICT, "{}", revoked.body);
            assert_eq!((row["status"].as_str(), users), (Some("active"), 1));
        } else {
            assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{}", revoked.body);
            assert_eq!((row["status"].as_str(), users), (Some("failed"), 0));
        }
    }

    // 4. Revocation releases the key under the same tenant.
    let (id, code) = reserved(&srv, &ops, "released").await;
    let revoked = owner_invitation(&srv, &ops, Method::DELETE, &id, None).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{}", revoked.body);
    let refused = enroll(&srv, "released", &code, "ana").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let gone = owner_invitation(&srv, &ops, Method::POST, &id, Some(&json!({}))).await;
    assert_eq!(gone.status, StatusCode::CONFLICT);
    let (renewed, fresh) = reserved(&srv, &ops, "released").await;
    assert_eq!(renewed, id, "the reservation keeps its tenant");
    let refused = enroll(&srv, "released", &code, "ana").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    // 5. The issuer's authority is current at acceptance.
    let set_issuer = |status: &str| {
        social_request(
            Method::PUT,
            &format!("/platform/admins/{issuer}/status"),
            Some(&api),
            Some(json!({ "status": status })),
        )
    };
    let (status, body) = social_call(&srv, set_issuer("suspended")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let refused = enroll(&srv, "released", &fresh, "ana").await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(tenant_identities(&srv, &id).await.0, 0);
    let (status, body) = social_call(&srv, set_issuer("active")).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let joined = enroll(&srv, "released", &fresh, "ana").await;
    assert!(joined.status.is_success(), "{}", joined.body);

    // 6. An interrupted headless creation is not taken over.
    let interrupted = super::create_workspace(&srv, &api, "interrupted").await;
    sqlx::query(
        "UPDATE platform.tenants
            SET status = 'failed', provisioning_failed_reason = 'stopped'
          WHERE data_tenant_id = $1::uuid",
    )
    .bind(&interrupted)
    .execute(srv.operator_pool().pool())
    .await
    .expect("the creation reads as interrupted");
    let refused = reserve(&srv, &other, "interrupted", "ana@example.test").await;
    assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/tenants",
            Some(&api),
            Some(json!({ "slug": "interrupted", "display_name": "Resumed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "headless creation resumes: {body}");
}

/// How an attempt at a workspace key creates it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Creation {
    /// The console reserves it for an invited first administrator.
    Reserved,
    /// The API creates it with an administrator credential.
    Headless,
}

impl Creation {
    /// Attempt to create workspace `slug` this way.
    async fn attempt(
        self,
        srv: &WyrdTestServer,
        cookie: &str,
        api: &str,
        slug: &str,
    ) -> (StatusCode, Value) {
        match self {
            Self::Reserved => {
                let reply = reserve(srv, cookie, slug, "owner@example.test").await;
                (reply.status, reply.body)
            }
            Self::Headless => {
                let body = json!({ "slug": slug, "display_name": slug });
                let uri = "/platform/tenants";
                social_call(
                    srv,
                    social_request(Method::POST, uri, Some(api), Some(body)),
                )
                .await
            }
        }
    }
}

/// Wait until the creation claim of `slug` satisfies `predicate`.
///
/// # Panics
/// Panics when it does not within 30 seconds.
async fn claimed(srv: &WyrdTestServer, slug: &str, predicate: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let sql = format!("SELECT count(*) FROM platform.tenants WHERE slug = $1 AND {predicate}");
    loop {
        let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(slug)
            .fetch_one(srv.operator_pool().pool())
            .await
            .expect("claim reads");
        if found == 1 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{slug} never had {predicate}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// An attempt that stalls while initializing a workspace, is presumed
/// interrupted and has its key claimed by another attempt changes nothing when
/// it resumes, whichever way either creates the workspace:
///   1. a stalled reservation never reserves over the reservation that took
///      its key, whose link then activates the workspace;
///   2. a stalled reservation never reserves over the headless creation that
///      took its key, which activates with only its own credential;
///   3. a reservation never takes over a stalled headless creation, whose
///      administrator exists already; the stalled creation does not activate
///      the workspace it lost, and creating it headlessly again does.
///
/// # Panics
/// Panics when a superseded attempt succeeds, or changes what its successor
/// established.
#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_creation_attempt_changes_nothing_when_it_resumes() {
    let (srv, _root, api) = console_server().await;
    register_password_operator(&srv, &api, "ops").await;
    let ops = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let superuser = srv.pg_fixture().superuser_pool().expect("superuser pool");

    for (n, first, second) in [
        (1, Creation::Reserved, Creation::Reserved),
        (2, Creation::Reserved, Creation::Headless),
        (3, Creation::Headless, Creation::Reserved),
    ] {
        let slug = format!("resumed-{n}");
        // Both attempts reach the built-in table catalog, which initialization
        // writes after its tenant transaction, and wait there together.
        let catalog = locked(
            &superuser,
            DataTenantId::SYSTEM_OWNER,
            "vala.bifrost_tables",
        )
        .await;
        let (superseded, (successor, ())) =
            tokio::join!(first.attempt(&srv, &ops, &api, &slug), async {
                blocked_on(&superuser, "%vala.bifrost_tables%").await;
                let aged = sqlx::query(
                    "UPDATE platform.tenants SET updated_at = now() - interval '16 minutes'
                  WHERE slug = $1 AND status = 'provisioning'",
                )
                .bind(&slug)
                .execute(&superuser)
                .await
                .expect("the claim ages");
                assert_eq!(aged.rows_affected(), 1, "the first attempt is mid-creation");
                tokio::join!(second.attempt(&srv, &ops, &api, &slug), async {
                    claimed(&srv, &slug, "updated_at > now() - interval '15 minutes'").await;
                    catalog.commit().await.expect("the catalog is released");
                })
            });

        let (status, body) = superseded;
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "{first:?} superseded by {second:?}: {body}"
        );
        let row = directory_row(&srv, &ops, &slug).await;
        let id = row["id"].as_str().expect("tenant id").to_owned();
        let (status, body) = successor;
        match (first, second) {
            (_, Creation::Headless) => {
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(row["status"], "active");
                assert_eq!(row["owner_invitation"], Value::Null, "{row}");
                assert_eq!(tenant_identities(&srv, &id).await, (0, 1, 1));
            }
            (Creation::Reserved, Creation::Reserved) => {
                assert_eq!(status, StatusCode::CREATED, "{body}");
                assert_eq!(row["status"], "provisioning");
                assert_eq!(tenant_identities(&srv, &id).await, (0, 0, 0));
                let joined = enroll(&srv, &slug, &code_of(&body), "ana").await;
                assert!(joined.status.is_success(), "{}", joined.body);
                assert_eq!(directory_row(&srv, &ops, &slug).await["status"], "active");
            }
            (Creation::Headless, Creation::Reserved) => {
                assert_eq!(status, StatusCode::CONFLICT, "{body}");
                assert_eq!(row["status"], "failed", "neither attempt activated it");
                assert_eq!(row["owner_invitation"], Value::Null, "{row}");
                let (status, body) = Creation::Headless.attempt(&srv, &ops, &api, &slug).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let (users, admins, _) = tenant_identities(&srv, &id).await;
                assert_eq!((users, admins), (0, 1), "one administrator");
            }
        }
    }
}

/// A first administrator's link reaches them by relay or by hand, and they
/// may enroll with a shared provider:
///   1. with a relay, the link is emailed to the named address and the
///      outcome recorded in the directory;
///   2. with the relay down the reservation stands, its outcome is `failed`
///      and the returned link still works; resending after recovery emails the
///      replacement;
///   3. a Google identity enrolls through a reserved workspace's link and
///      activates it, while an ordinary Google sign-in there is refused.
///
/// # Panics
/// Panics when a message, outcome or enrollment differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_first_administrators_link_is_mailed_or_handed_over() {
    let google = wiremock::MockServer::start().await;
    let (host, port, mail) = mailpit();
    let srv = WyrdTestServer::builder()
        .with_public_url_for_test(super::super::SOCIAL_ORIGIN)
        .with_trusted_ingress_for_test(&[super::INGRESS], super::CLIENT_HEADER)
        .with_social_endpoints_for_test(wyrd_server::config::SocialConfig {
            google_issuer: Some(google.uri()),
            ..Default::default()
        })
        .start_in_process()
        .await
        .expect("server starts");
    let root = initialize_platform_root(&srv)
        .await
        .expect("deployment initializes");
    let api = platform_session(&srv, secrecy::ExposeSecret::expose_secret(&root)).await;
    register_password_operator(&srv, &api, "ops").await;
    let ops = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let relay = async |host: &str, port: u16| {
        let set = browser(
            &srv,
            Method::PUT,
            "/platform/mail",
            &[&ops],
            true,
            Some(&json!({
                "host": host, "port": port, "tls": "none", "username": "relay-user",
                "password": "relay-password-plaintext", "sender": "invites@wyrd.test",
            })),
        )
        .await;
        assert_eq!(set.status, StatusCode::OK, "{}", set.body);
    };

    // 1. Mailed.
    let run = uuid::Uuid::now_v7().simple().to_string();
    let ana = format!("ana-{run}@example.test");
    relay(&host, port).await;
    let mailed = reserve(&srv, &ops, "mailed", &ana).await;
    assert_eq!(mailed.status, StatusCode::CREATED, "{}", mailed.body);
    assert_eq!(mailed.body["invitation"]["delivery"], "accepted");
    let row = directory_row(&srv, &ops, "mailed").await;
    assert_eq!(row["owner_invitation"]["delivery"], "accepted");
    let messages = mail_to(&mail, &ana).await;
    assert_eq!(messages.len(), 1);
    let link = mailed.body["invitation_link"].as_str().expect("link");
    assert!(messages[0].3.contains(link), "{}", messages[0].3);

    // 2. Refused by the relay, handed over, then resent.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("port reserves");
    let closed_port = closed.local_addr().expect("addr").port();
    drop(closed);
    relay("127.0.0.1", closed_port).await;
    let bo = format!("bo-{run}@example.test");
    let failed = reserve(&srv, &ops, "handed", &bo).await;
    assert_eq!(failed.status, StatusCode::CREATED, "{}", failed.body);
    assert_eq!(failed.body["invitation"]["delivery"], "failed");
    let row = directory_row(&srv, &ops, "handed").await;
    assert_eq!(row["owner_invitation"]["delivery"], "failed");
    let joined = enroll(&srv, "handed", &code_of(&failed.body), "bob").await;
    assert!(joined.status.is_success(), "{}", joined.body);
    relay(&host, port).await;
    let id = mailed.body["id"].as_str().expect("id");
    let resent = owner_invitation(&srv, &ops, Method::POST, id, Some(&json!({}))).await;
    assert_eq!(resent.status, StatusCode::OK, "{}", resent.body);
    let messages = mail_to(&mail, &ana).await;
    assert_eq!(messages.len(), 2);
    let link = resent.body["invitation_link"].as_str().expect("link");
    assert!(messages.iter().any(|message| message.3.contains(link)));

    // 3. Google.
    mount_platform_provider(
        &google,
        platform_key_set("google-key"),
        wiremock::ResponseTemplate::new(500),
    )
    .await;
    enable_google(&srv, &api, &google).await;
    let refused = browser(
        &srv,
        Method::POST,
        "/auth/browser/login",
        &[],
        true,
        Some(&json!({ "tenant": "mailed", "provider": "google" })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    let begun = begin_google(
        &srv,
        json!({ "tenant": "mailed", "provider": "google",
                "invitation_code": code_of(&resent.body) }),
    )
    .await;
    mount_platform_provider(
        &google,
        platform_key_set("google-key"),
        identity_token_reply(
            &google.uri(),
            &begun.query["nonce"],
            "wyrd-google",
            "google-key",
            "google-owner",
            "ana@gmail.com",
        ),
    )
    .await;
    let (status, location, cookie) =
        finish_google_session(&srv, &begun, &google.uri(), "mailed").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/t/mailed"));
    assert!(cookie.is_some(), "a workspace session is set");
    assert_eq!(
        directory_row(&srv, &ops, "mailed").await["status"],
        "active"
    );
    assert_eq!(tenant_identities(&srv, id).await, (1, 0, 0));
}

/// A console operator registers a password administrator in one step or not at
/// all, and holds none of the deployment's emergency powers:
///   1. registration needs fresh proof, and a refused password or a failure
///      writing the grant leaves no identity and the name free;
///   2. one request then creates an administrator who signs in at once, and
///      the directory finds them by name with their method;
///   3. even with fresh proof the console cannot create a workspace
///      headlessly, recover a tenant administrator, maintain stored secrets,
///      renew connection encryption or issue a platform credential;
///   4. a human administrator holding a credential, and a grant stored before
///      those powers were withdrawn, is refused recovery and issuance too;
///   5. the deployment root keeps every one of them headless.
///
/// # Panics
/// Panics when a partial administrator remains or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
async fn administrators_register_atomically_and_never_gain_emergency_powers() {
    let (srv, _root, api) = console_server().await;
    let principal = register_password_operator(&srv, &api, "ops").await;
    let ops = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    let register = async |cookie: &str, password: &str| {
        browser(
            &srv,
            Method::POST,
            "/platform/admins",
            &[cookie],
            true,
            Some(&json!({ "name": "nora", "password": password })),
        )
        .await
    };
    let named_nora = async || -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM platform.principals WHERE name = 'nora'")
            .fetch_one(srv.operator_pool().pool())
            .await
            .expect("principals read")
    };

    // 1. All or nothing.
    let stale = signed_in(&srv, "ops", OPERATOR_PASSWORD).await;
    stale_proof(&srv, &stale).await;
    let refused = register(&stale, OPERATOR_PASSWORD).await;
    assert_eq!(refused.body["code"], "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED");
    let refused = register(&ops, "too short").await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    let superuser = srv
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    fail_writes_to(&superuser, "grant", "platform.principal_grants", "INSERT").await;
    let failed = register(&ops, OPERATOR_PASSWORD).await;
    assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(named_nora().await, 0, "a failed grant leaves no identity");
    stop_failing_writes(&superuser, "grant", "platform.principal_grants").await;

    // 2. One request.
    let made = register(&ops, OPERATOR_PASSWORD).await;
    assert_eq!(made.status, StatusCode::OK, "{}", made.body);
    let nora = signed_in(&srv, "nora", OPERATOR_PASSWORD).await;
    let found = browser(
        &srv,
        Method::GET,
        "/platform/admins?limit=50&q=NOR&status=active",
        &[&nora],
        false,
        None,
    )
    .await;
    assert_eq!(found.status, StatusCode::OK, "{}", found.body);
    let rows = found.body["principals"].as_array().expect("principals");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["has_password"], true);

    // 3. Headless powers stay out of the browser.
    let tenant = super::create_workspace(&srv, &api, "guarded").await;
    let recovery = json!({ "tenant_id": tenant });
    let maintenance = json!({ "mode": "routine", "limit": 1 });
    let issue = format!("/platform/admins/{principal}/credentials");
    let emergency = [
        (
            "/platform/tenants",
            json!({ "slug": "by-browser", "display_name": "No" }),
        ),
        ("/platform/tenants/admin/credentials", recovery.clone()),
        ("/platform/stored-secrets/maintenance", maintenance),
        ("/platform/oidc/connection/renew-encryption", Value::Null),
        (issue.as_str(), json!({})),
    ];
    for (uri, body) in &emergency {
        let refused = browser(&srv, Method::POST, uri, &[&ops], true, Some(body)).await;
        assert_eq!(
            refused.status,
            StatusCode::FORBIDDEN,
            "{uri}: {}",
            refused.body
        );
        assert_eq!(
            refused.body["code"], "WYRD_PERMISSION_403_DENIED_RBAC",
            "{uri}"
        );
    }

    // 4. A stored grant from before the withdrawal confers neither power.
    sqlx::query(
        r#"UPDATE platform.principal_grants
              SET permissions = permissions
                  || '[{"resource": "tenants", "action": "recover", "scope": "all"},
                       {"resource": "platform_credentials", "action": "write", "scope": "all"}]'
            WHERE principal_id = $1::uuid"#,
    )
    .bind(&principal)
    .execute(srv.operator_pool().pool())
    .await
    .expect("earlier grant restored");
    let (status, issued) = social_call(
        &srv,
        social_request(Method::POST, &issue, Some(&api), Some(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the root issues: {issued}");
    let human = platform_session(&srv, issued["credential"].as_str().expect("credential")).await;
    for (uri, body) in [
        ("/platform/tenants/admin/credentials", recovery.clone()),
        (issue.as_str(), json!({})),
    ] {
        let (status, body) = social_call(
            &srv,
            social_request(Method::POST, uri, Some(&human), Some(body)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {body}");
    }

    // 5. The root recovers headless.
    let (status, body) = social_call(
        &srv,
        social_request(
            Method::POST,
            "/platform/tenants/admin/credentials",
            Some(&api),
            Some(recovery),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
