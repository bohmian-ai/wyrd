//! Saved analytics through the authenticated HTTP surface.
//!
//! Drives `/v1/tenants/{tenantKey}/analytics/*` against the in-process server and the
//! repository-managed Postgres: queries, charts and dashboards saved as
//! immutable pinned revisions, optimistic concurrency, explicit sharing that
//! never publishes a private dependency, archive and maintainer recovery, and
//! execution as the viewer with per-panel outcomes.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;
use wyrd_spec::ids::CardUid;
use wyrd_spec::verification::VerificationVerdict::{self, Failed, Passed};
use wyrd_testing::verification::{PublishedLifecycle, VerificationFixture};
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer, WyrdTestServerBuilder};

/// The analytics handler spans whose statements the counting tests keep;
/// authentication middleware and background work run outside them. One list
/// for the whole binary, because the first installation wins.
const HANDLERS: &[&str] = &[
    "list_assets",
    "update_asset",
    "copy_asset",
    "archive_asset",
    "list_revisions",
    "list_references",
    "list_access",
    "grant_access",
    "revoke_access",
    "execute_dashboard",
    "analytics.asset.query",
    "get_home",
];

/// The SQL text of the statements one captured request executed inside an
/// analytics handler.
struct StatementLog(Vec<String>);

impl StatementLog {
    /// Install the shared capture; call before [`start`] so the server's own
    /// subscriber setup finds one already installed.
    ///
    /// # Panics
    /// Panics when another global subscriber is already installed.
    fn install() -> &'static StatementCapture {
        StatementCapture::installed(HANDLERS)
    }

    /// Run `work` and return its output with the handler statements it
    /// executed.
    ///
    /// # Panics
    /// Panics when the capture lock is poisoned.
    async fn capture<T>(work: impl Future<Output = T>) -> (T, Self) {
        let capture = Self::install();
        capture.take();
        let output = work.await;
        let statements = capture.take().into_iter().map(|(_, sql)| sql).collect();
        (output, Self(statements))
    }

    /// Counts the statements containing `text`.
    fn count(&self, text: &str) -> usize {
        self.0.iter().filter(|sql| sql.contains(text)).count()
    }

    /// Counts the statements other than the closing `COMMIT`.
    fn reads(&self) -> usize {
        self.0.iter().filter(|sql| sql.as_str() != "COMMIT").count()
    }
}

/// Send one request as `jwt`, with `body` as JSON when given, and split the
/// answer into status and JSON body.
///
/// # Panics
/// Panics when the request cannot be built, the route fails to respond, or
/// a non-empty body is not JSON; an empty body is `null`.
async fn send(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    send_in(
        server,
        server.pg_fixture().tenant_slug(),
        jwt,
        method,
        uri,
        body,
    )
    .await
}

/// Exercise the resource inside the selected workspace, including foreign fixtures.
///
/// # Panics
/// Panics on an invalid request or unreadable response.
async fn send_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(format!("/v1/tenants/{tenant}{uri}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 22)
        .await
        .expect("response body reads");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("response body is JSON")
    };
    (status, body)
}

/// Bootstrap a user holding `roles` and return its id and access token.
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

/// One aggregate read of the traces table returning columns `t` and `n`.
const SPANS: &str =
    "SELECT max(wyrd_ingested_at) AS t, CAST($1 AS BIGINT) AS n FROM bifrost.traces.spans";

/// Start the server with its traces table provisioned.
///
/// # Panics
/// Panics when the server or table cannot be provisioned.
async fn start() -> WyrdTestServer {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    server
}

/// A query definition binding one integer variable `$1`.
fn query(sql: &str) -> Value {
    json!({
        "kind": "query",
        "spec": {
            "sql": sql,
            "parameters": [{"binding": "variable", "name": "n", "value_type": "integer", "default": 7}]
        }
    })
}

/// A timeseries chart over `query` drawing column `y`.
fn chart(query: Value, y: &str) -> Value {
    json!({
        "kind": "chart",
        "spec": {"visualization": {"type": "timeseries", "x": "t", "y": [y]}, "unit": "requests", "query": query}
    })
}

/// A dashboard placing each saved chart revision as one panel.
fn dashboard(charts: &[(&str, u64)]) -> Value {
    let panels: Vec<Value> = charts
        .iter()
        .enumerate()
        .map(|(index, (id, revision))| {
            json!({
                "id": format!("p{index}"),
                "layout": {"x": 0, "y": index * 4, "w": 6, "h": 4},
                "chart": {"saved": {"id": id, "revision": revision}}
            })
        })
        .collect();
    json!({"kind": "dashboard", "spec": {"default_range": {"last": "6h"}, "panels": panels}})
}

/// Create one asset as `jwt` and return the response.
///
/// # Panics
/// Panics when the route cannot be reached.
async fn create(
    server: &WyrdTestServer,
    jwt: &str,
    title: &str,
    definition: Value,
) -> (StatusCode, Value) {
    send(
        server,
        jwt,
        Method::POST,
        "/analytics/assets",
        Some(json!({"title": title, "definition": definition})),
    )
    .await
}

/// Create one asset that must be accepted and return its id.
///
/// # Panics
/// Panics when the server refuses it.
async fn created(server: &WyrdTestServer, jwt: &str, title: &str, definition: Value) -> String {
    let (status, body) = create(server, jwt, title, definition).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["summary"]["id"].as_str().expect("id").to_owned()
}

/// A saved query, a chart pinning its exact revision, and a dashboard
/// pinning that chart persist as immutable revisions, reopen through another
/// replica, and keep their pins when the query moves on. Two editors saving
/// from one base produce one new revision and one conflict naming the current
/// revision. Structural validation refuses a mismatched placeholder and a
/// malformed default range without
/// running anything.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn saved_assets_persist_as_pinned_immutable_revisions() {
    let server = start().await;
    let (_, alice) = user(&server, "an-alice", &["editor"]).await;

    let (status, invalid) = create(&server, &alice, "broken", query("SELECT $2 AS n")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid["code"], "WYRD_ANALYTICS_400_INVALID_DEFINITION");
    assert_eq!(invalid["details"]["field"], "parameters");
    let mut range = dashboard(&[]);
    range["spec"]["default_range"] = json!({"last": "1é"});
    let (status, invalid) = create(&server, &alice, "range", range).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    assert_eq!(invalid["code"], "WYRD_ANALYTICS_400_INVALID_DEFINITION");
    let (_, listed) = send(&server, &alice, Method::GET, "/analytics/assets", None).await;
    assert_eq!(
        listed["assets"],
        json!([]),
        "a refused definition stores nothing"
    );

    let q = created(&server, &alice, "requests", query(SPANS)).await;
    let c = created(
        &server,
        &alice,
        "requests chart",
        chart(json!({"saved": {"id": q, "revision": 1}}), "n"),
    )
    .await;
    let d = created(&server, &alice, "overview", dashboard(&[(&c, 1), (&c, 1)])).await;

    let update = |base: u64| json!({"base_revision": base, "title": "requests v2", "definition": query(&format!("{SPANS} + 1"))});
    let (status, saved) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/analytics/assets/{q}"),
        Some(update(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 2);
    let (status, stale) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/analytics/assets/{q}"),
        Some(update(1)),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(stale["code"], "WYRD_ANALYTICS_409_REVISION_CONFLICT");
    assert_eq!(stale["details"]["current_revision"], 2);

    let replica = server
        .start_replica(WyrdTestServerBuilder::default())
        .await
        .expect("replica starts");
    let (status, first) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{q}/revisions/1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["title"], "requests");
    assert_eq!(first["summary"]["revision"], 2);
    let (status, revisions) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{q}/revisions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revisions["revisions"].as_array().map(Vec::len), Some(2));
    let (_, reopened) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(
        reopened["definition"]["spec"]["query"]["saved"]["revision"],
        1
    );
    let (_, board) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(board["definition"]["spec"]["panels"][1]["layout"]["y"], 4);
    let (_, references) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{q}/references"),
        None,
    )
    .await;
    assert_eq!(references["references"][0]["pinned"]["revision"], 1);
    assert_eq!(references["hidden"], 0);

    let (status, listed) = send(
        &server,
        &alice,
        Method::GET,
        "/analytics/assets?kind=query",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["assets"].as_array().map(Vec::len), Some(1));
    assert!(
        !listed.to_string().contains("rows"),
        "a definition never stores results"
    );

    let (status, copy) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{c}/copy"),
        Some(json!({"title": "mine"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{copy}");
    assert_eq!(copy["summary"]["provenance"]["copy"]["id"], c.as_str());
    assert_ne!(copy["summary"]["id"], c.as_str());
}

/// Sharing a dashboard whose charts are private refuses and names them;
/// granting with dependencies shares them explicitly. The recipient can read
/// but not edit, runs it with their own data authority, and loses it when the
/// grant is revoked. A user with neither definition nor data authority sees
/// nothing and cannot enumerate it.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn sharing_never_publishes_a_private_dependency() {
    let server = start().await;
    let (_, alice) = user(&server, "sh-alice", &["editor"]).await;
    let (bob, bob_jwt) = user(&server, "sh-bob", &["viewer"]).await;
    let (_, eve) = user(&server, "sh-eve", &["approver"]).await;
    let c = created(
        &server,
        &alice,
        "c",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let d = created(&server, &alice, "d", dashboard(&[(&c, 1)])).await;

    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let grant = |include: bool| json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": include});
    let access = format!("/analytics/assets/{d}/access");
    let (status, refused) = send(&server, &alice, Method::POST, &access, Some(grant(false))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY");
    assert_eq!(refused["details"]["dependencies"], json!([c]));
    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a refused grant publishes nothing"
    );

    let (status, shared) = send(&server, &alice, Method::POST, &access, Some(grant(true))).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    let (status, read) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        read["summary"]["access"],
        json!({"read": true, "edit": false, "manage": false})
    );
    let (status, edit) = send(
        &server,
        &bob_jwt,
        Method::PUT,
        &format!("/analytics/assets/{d}"),
        Some(json!({"base_revision": 1, "title": "mine", "definition": dashboard(&[(&c, 1)])})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(edit["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    let (status, run) = send(
        &server,
        &bob_jwt,
        Method::POST,
        &format!("/analytics/dashboards/{d}/execute"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["panels"][0]["outcome"]["state"], "populated", "{run}");

    let (status, eve_read) = send(
        &server,
        &eve,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(eve_read["code"], "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");

    let binding = shared["grants"][0]["binding_id"]
        .as_str()
        .expect("binding")
        .to_owned();
    let (status, _) = send(
        &server,
        &alice,
        Method::DELETE,
        &format!("{access}/{binding}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "revocation applies immediately"
    );

    // Sharing follows exact pins: a dashboard placing two revisions of one
    // chart reaches both revisions' saved queries, so the recipient's access
    // to the chart's current query does not hide the older one.
    let q1 = created(&server, &alice, "q1", query(SPANS)).await;
    let q2 = created(&server, &alice, "q2", query(SPANS)).await;
    let c2 = created(
        &server,
        &alice,
        "c2",
        chart(json!({"saved": {"id": q1, "revision": 1}}), "n"),
    )
    .await;
    let (status, moved) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/analytics/assets/{c2}"),
        Some(json!({"base_revision": 1, "title": "c2", "definition": chart(json!({"saved": {"id": q2, "revision": 1}}), "n")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    for asset in [&q2, &c2] {
        let (status, body) = send(
            &server,
            &alice,
            Method::POST,
            &format!("/analytics/assets/{asset}/access"),
            Some(grant(false)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let d2 = created(&server, &alice, "d2", dashboard(&[(&c2, 1), (&c2, 2)])).await;
    let access = format!("/analytics/assets/{d2}/access");
    let (status, refused) = send(&server, &alice, Method::POST, &access, Some(grant(false))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["details"]["dependencies"], json!([q1]));
    let (status, shared) = send(&server, &alice, Method::POST, &access, Some(grant(true))).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{q1}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the older pin's query is shared");
}

/// Archiving a query blocks new placements while existing pins keep
/// resolving. Deactivating the creator deletes nothing and publishes
/// nothing: a teammate's grant keeps working, the maintainer is unchanged,
/// and an unshared viewer still cannot see it. A tenant asset manager recovers maintenance without gaining
/// any data authority: they cannot create or run analytics.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn archive_blocks_new_placements_and_recovery_grants_no_data() {
    let server = start().await;
    let (alice_id, alice) = user(&server, "ar-alice", &["editor"]).await;
    let (bob, bob_jwt) = user(&server, "ar-bob", &["viewer"]).await;
    let (_, dave) = user(&server, "ar-dave", &["viewer"]).await;
    let (_, admin) = user(&server, "ar-admin", &["admin"]).await;
    let (carol, carol_jwt) = user(&server, "ar-carol", &["analytics_manager"]).await;
    let q = created(&server, &alice, "q", query(SPANS)).await;
    let c = created(
        &server,
        &alice,
        "c",
        chart(json!({"saved": {"id": q, "revision": 1}}), "n"),
    )
    .await;

    let (status, archived) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{q}/archive"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(archived["archived_at"].is_string());
    let (status, placed) = create(
        &server,
        &alice,
        "late",
        chart(json!({"saved": {"id": q, "revision": 1}}), "n"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(placed["code"], "WYRD_ANALYTICS_409_ASSET_ARCHIVED");
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/execute",
        Some(json!({"target": {"asset": {"id": c, "revision": 1}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["outcome"]["state"], "populated", "{run}");

    let (status, shared) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{c}/access"),
        Some(json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shared}");

    let (status, revoked) = send(
        &server,
        &admin,
        Method::POST,
        &format!("/principals/{alice_id}/revoke"),
        Some(json!({"principal_kind": "user", "reason": "left the team"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let (status, kept) = send(
        &server,
        &bob_jwt,
        Method::POST,
        "/analytics/execute",
        Some(json!({"target": {"asset": {"id": c, "revision": 1}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(
        kept["outcome"]["state"], "populated",
        "a deactivated creator's shared chart keeps its archived pin: {kept}"
    );
    let (status, orphan) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{orphan}");
    assert_eq!(orphan["summary"]["maintainer"], alice_id.to_string());
    let (status, unpublished) = send(
        &server,
        &dave,
        Method::GET,
        &format!("/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unpublished}");

    let (status, recovered) = send(
        &server,
        &carol_jwt,
        Method::PUT,
        &format!("/analytics/assets/{c}/maintainer"),
        Some(json!({"maintainer": carol})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert_eq!(recovered["maintainer"], carol.to_string());
    let (status, denied) = send(
        &server,
        &carol_jwt,
        Method::POST,
        "/analytics/execute",
        Some(json!({"target": {"asset": {"id": c, "revision": 1}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{denied}");
    assert_eq!(denied["outcome"]["state"], "denied", "{denied}");
    let (status, _) = create(&server, &carol_jwt, "nope", query(SPANS)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Maintaining is not saving: an update needs the same data authority as
    // a create, and a refused update leaves the revision unchanged.
    let (status, refused) = send(
        &server,
        &carol_jwt,
        Method::PUT,
        &format!("/analytics/assets/{c}"),
        Some(json!({"base_revision": 1, "title": "renamed", "definition": chart(json!({"saved": {"id": q, "revision": 1}}), "n")})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (_, unchanged) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(unchanged["summary"]["revision"], 1, "{unchanged}");
}

/// An update may keep every archived placement its base revision already
/// holds, rearranged, but may not add another placement of an archived
/// revision.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn an_update_keeps_archived_placements_but_adds_none() {
    let server = start().await;
    let (_, alice) = user(&server, "ap-alice", &["editor"]).await;
    let c = created(
        &server,
        &alice,
        "c",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let d = created(&server, &alice, "d", dashboard(&[(&c, 1)])).await;
    let (status, _) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{c}/archive"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let put = |base: u64, definition: Value| {
        Some(json!({"base_revision": base, "title": "d", "definition": definition}))
    };
    let path = format!("/analytics/assets/{d}");
    let mut moved = dashboard(&[(&c, 1)]);
    moved["spec"]["panels"][0]["layout"] = json!({"x": 6, "y": 0, "w": 6, "h": 4});
    let (status, kept) = send(&server, &alice, Method::PUT, &path, put(1, moved)).await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["summary"]["revision"], 2);
    let (status, added) = send(
        &server,
        &alice,
        Method::PUT,
        &path,
        put(2, dashboard(&[(&c, 1), (&c, 1)])),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{added}");
    assert_eq!(added["code"], "WYRD_ANALYTICS_409_ASSET_ARCHIVED");
    let (_, stored) = send(&server, &alice, Method::GET, &path, None).await;
    assert_eq!(stored["summary"]["revision"], 2);
    assert_eq!(
        stored["definition"]["spec"]["panels"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
}

/// A dashboard runs each visible panel as the viewer: identical reads share
/// one execution, a panel whose result lost its chart column reports schema
/// drift without changing the stored definition, and a failing panel does
/// not affect the others. Selections bind as typed values and never change
/// the shared definition; an undeclared variable is refused.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn dashboard_panels_run_independently_as_the_viewer() {
    let server = start().await;
    let (_, alice) = user(&server, "ex-alice", &["editor"]).await;
    let good = created(
        &server,
        &alice,
        "good",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let drifted = created(
        &server,
        &alice,
        "drift",
        chart(json!({"inline": query(SPANS)["spec"]}), "p95"),
    )
    .await;
    let failing = created(
        &server,
        &alice,
        "fail",
        chart(
            json!({"inline": query("SELECT n FROM no_such_table WHERE n = $1")["spec"]}),
            "n",
        ),
    )
    .await;
    let mut board = dashboard(&[
        (&good, 1),
        (&good, 1),
        (&drifted, 1),
        (&failing, 1),
        (&good, 1),
    ]);
    board["spec"]["variables"] = json!([{"name": "n", "value_type": "integer", "default": 3}]);
    let d = created(&server, &alice, "board", board).await;

    let execute = format!("/analytics/dashboards/{d}/execute");
    let tenant = server.data_tenant_id();
    let loads = || server.retained_audit_operation_count(tenant, "analytics.dashboard.execute");
    let loads_before = loads().await.expect("loads count");
    let reads_before = server
        .bifrost_read_decision_count()
        .await
        .expect("reads count");
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        &execute,
        Some(json!({"selections": {"range": {"last": "1h"}, "variables": {"n": 42}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["bucket"], "1 minute");
    let states: Vec<&str> = run["panels"]
        .as_array()
        .expect("panels")
        .iter()
        .map(|panel| panel["outcome"]["state"].as_str().expect("state"))
        .collect();
    assert_eq!(
        states,
        [
            "populated",
            "populated",
            "schema_mismatch",
            "failed",
            "populated"
        ]
    );
    let reads = server
        .bifrost_read_decision_count()
        .await
        .expect("reads count")
        - reads_before;
    // Four panels share one exact read and run it once; the fifth fails at
    // planning, before any table read is decided.
    assert_eq!(reads, 1, "identical panel reads run once");
    // The dashboard and each distinct pinned chart are authorized once:
    // `good` is placed three times and resolves once.
    assert_eq!(
        loads().await.expect("loads count") - loads_before,
        4,
        "one decision per exact pin"
    );
    assert_eq!(run["panels"][0]["executed"]["params"], json!([42]));
    assert_eq!(
        run["panels"][0]["outcome"]["result"]["rows"][0][1], 42,
        "{run}"
    );
    assert_eq!(run["panels"][0]["outcome"], run["panels"][4]["outcome"]);

    let (_, stored) = send(
        &server,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{drifted}"),
        None,
    )
    .await;
    assert_eq!(
        stored["definition"]["spec"]["visualization"]["y"],
        json!(["p95"])
    );
    let (_, board) = send(
        &server,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(board["summary"]["revision"], 1, "selections never save");

    let (status, partial) = send(
        &server,
        &alice,
        Method::POST,
        &execute,
        Some(json!({"panels": ["p1"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(partial["panels"].as_array().map(Vec::len), Some(1));
    assert_eq!(partial["panels"][0]["executed"]["params"], json!([3]));
    let (status, refused) = send(
        &server,
        &alice,
        Method::POST,
        &execute,
        Some(json!({"selections": {"variables": {"m": 1}}})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

/// An unsaved dashboard definition runs in one request with the same
/// per-panel outcomes and read merging as a saved one, and names no asset.
/// A Service-family asset over a population-scoped table saves; the
/// population check plans without running and blocks only an unrestrictable
/// scan, which no admitted source produces.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn unsaved_definitions_run_in_one_request() {
    let server = start().await;
    let (_, alice) = user(&server, "ud-alice", &["editor"]).await;
    let inline = |id: &str, y: &str| {
        json!({
            "id": id,
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "chart": {"inline": chart(json!({"inline": query(SPANS)["spec"]}), y)["spec"]}
        })
    };
    let reads_before = server
        .bifrost_read_decision_count()
        .await
        .expect("reads count");
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(json!({
            "definition": {"default_range": {"last": "6h"}, "panels": [inline("a", "n"), inline("b", "n"), inline("c", "p95")]},
            "selections": {"range": {"last": "1h"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert!(run.get("dashboard").is_none(), "{run}");
    let states: Vec<&str> = run["panels"]
        .as_array()
        .expect("panels")
        .iter()
        .map(|panel| panel["outcome"]["state"].as_str().expect("state"))
        .collect();
    assert_eq!(states, ["populated", "populated", "schema_mismatch"]);
    let reads = server
        .bifrost_read_decision_count()
        .await
        .expect("reads count")
        - reads_before;
    assert_eq!(reads, 1, "identical panel reads run once");
    let (_, listed) = send(&server, &alice, Method::GET, "/analytics/assets", None).await;
    assert_eq!(listed["assets"], json!([]), "nothing is stored");

    // Column types and stat cardinality conform like the browser's chart
    // shaping: an integer x is not a time axis, and a stat over two rows is
    // not one number.
    let two_rows = format!("{SPANS} UNION ALL {SPANS}");
    let shaped = |id: &str, visualization: Value, sql: &str| {
        json!({
            "id": id,
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "chart": {"inline": {"visualization": visualization, "unit": "requests", "query": {"inline": query(sql)["spec"]}}}
        })
    };
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(
            json!({"definition": {"default_range": {"last": "6h"}, "panels": [
                shaped("int-x", json!({"type": "timeseries", "x": "n", "y": ["n"]}), SPANS),
                shaped("one", json!({"type": "stat", "y": "n"}), SPANS),
                shaped("many", json!({"type": "stat", "y": "n"}), &two_rows),
            ]}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(
        run["panels"][0]["outcome"]["state"], "schema_mismatch",
        "{run}"
    );
    assert_eq!(
        run["panels"][0]["outcome"]["problems"],
        json!(["x column \"n\" is Int64"])
    );
    assert_eq!(run["panels"][1]["outcome"]["state"], "populated", "{run}");
    assert_eq!(
        run["panels"][2]["outcome"]["problems"],
        json!(["a stat reads one row; the result has 2"]),
        "{run}"
    );

    let family = |sql: &str| {
        json!({
            "title": "family",
            "definition": query(sql),
            "association": {"service_family": {"name": "checkout"}}
        })
    };
    // Only `bifrost.*` tables are admitted and each carries the population
    // columns, so no admitted source reaches the population refusal; a table
    // function is refused at admission and saves structurally.
    let (status, structural) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(family(
            "SELECT value AS t, CAST($1 AS BIGINT) AS n FROM generate_series(1, 3)",
        )),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{structural}");
    let (status, accepted) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(family(SPANS)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
}

/// Save `count` charts, each pinning its own saved query, and return the
/// chart ids.
///
/// # Panics
/// Panics when the server refuses one.
async fn pinned_charts(server: &WyrdTestServer, jwt: &str, count: usize) -> Vec<String> {
    let mut charts = Vec::new();
    for index in 0..count {
        let saved = created(server, jwt, &format!("q{index}"), query(SPANS)).await;
        charts.push(
            created(
                server,
                jwt,
                &format!("c{index}"),
                chart(json!({"saved": {"id": saved, "revision": 1}}), "n"),
            )
            .await,
        );
    }
    charts
}

/// Opening, saving, copying and archiving a dashboard read its pins in a
/// constant number of statements: one with 1 chart and one with 24
/// distinct charts each pinning a distinct saved query issue the same
/// analytics statements, and 24 placements of one chart add none. The 24
/// panels' identical reads still run once, and an empty dashboard reads only
/// itself.
///
/// # Panics
/// Panics when a route answers unexpectedly or a count differs.
#[tokio::test(flavor = "current_thread")]
async fn dashboard_pins_cost_constant_statements_whatever_the_panel_count() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "pc-alice", &["editor"]).await;
    let charts = pinned_charts(&server, &alice, 24).await;
    let pins = |count: usize| -> Vec<(&str, u64)> {
        charts
            .iter()
            .take(count)
            .map(|id| (id.as_str(), 1))
            .collect()
    };
    let one = created(&server, &alice, "one", dashboard(&pins(1))).await;
    let many = created(&server, &alice, "many", dashboard(&pins(24))).await;
    let same = created(
        &server,
        &alice,
        "same",
        dashboard(&[(charts[0].as_str(), 1); 24]),
    )
    .await;

    let mut costs = Vec::new();
    for (id, panels) in [
        (&one, pins(1)),
        (&many, pins(24)),
        (&same, vec![(charts[0].as_str(), 1); 24]),
    ] {
        let reads_before = server.bifrost_read_decision_count().await.expect("reads");
        let ((status, run), executed) = StatementLog::capture(send(
            &server,
            &alice,
            Method::POST,
            &format!("/analytics/dashboards/{id}/execute"),
            Some(json!({})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        assert_eq!(
            run["asset"]["summary"]["id"],
            json!(id),
            "the execution carries its definition"
        );
        assert!(
            run["panels"]
                .as_array()
                .expect("panels")
                .iter()
                .all(|panel| panel["outcome"]["state"] == "populated"),
            "{run}"
        );
        let reads = server.bifrost_read_decision_count().await.expect("reads") - reads_before;
        assert_eq!(reads, 1, "identical panel reads run once");
        let ((status, saved), save) = StatementLog::capture(send(
            &server,
            &alice,
            Method::PUT,
            &format!("/analytics/assets/{id}"),
            Some(json!({"base_revision": 1, "title": "moved", "definition": dashboard(&panels)})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["summary"]["revision"], 2);
        assert_eq!(
            saved["definition"]["spec"]["panels"],
            dashboard(&panels)["spec"]["panels"],
            "the save answers the saved definition"
        );
        let ((status, copied), copy) = StatementLog::capture(send(
            &server,
            &alice,
            Method::POST,
            &format!("/analytics/assets/{id}/copy"),
            Some(json!({"title": "copy"})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{copied}");
        let ((status, archived), archive) = StatementLog::capture(send(
            &server,
            &alice,
            Method::POST,
            &format!("/analytics/assets/{id}/archive"),
            None,
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{archived}");
        assert!(archived["archived_at"].is_string(), "{archived}");
        costs.push([
            executed.count("analytics_"),
            save.count("analytics_"),
            copy.count("analytics_"),
            archive.count("analytics_"),
        ]);
        let references = "INSERT INTO wyrd.analytics_asset_references";
        assert_eq!(
            [save.count(references), copy.count(references)],
            [1, 1],
            "one reference write"
        );
    }
    // Execute: the dashboard, its chart pins, their query pins. Save: the
    // base, the pins, the revision write. Copy: the source, the pins, the
    // asset write. Archive: the asset, the archive write.
    assert_eq!(costs, [[3, 3, 3, 2], [3, 3, 3, 2], [3, 3, 3, 2]]);

    let empty = created(&server, &alice, "empty", dashboard(&[])).await;
    let ((status, run), executed) = StatementLog::capture(send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/dashboards/{empty}/execute"),
        Some(json!({})),
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["asset"]["summary"]["id"], json!(empty));
    assert_eq!(
        executed.count("analytics_"),
        1,
        "an empty dashboard reads only itself"
    );
}

/// A list page holds the readable assets in saved order however many newer
/// assets the caller cannot read, even past the 2,000 a candidate window
/// once stopped at, in one listing statement, and a cursor walks the rest.
///
/// # Panics
/// Panics when a route answers unexpectedly or a page differs.
#[tokio::test(flavor = "current_thread")]
async fn a_list_page_reaches_readable_assets_past_unreadable_ones() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "lp-alice", &["editor"]).await;
    let (bob, bob_jwt) = user(&server, "lp-bob", &["viewer"]).await;
    let shared = created(&server, &alice, "shared", query(SPANS)).await;
    for index in 0..2001 {
        created(&server, &alice, &format!("private {index}"), query(SPANS)).await;
    }
    let (status, granted) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{shared}/access"),
        Some(json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{granted}");

    let ((status, page), listed) = StatementLog::capture(send(
        &server,
        &bob_jwt,
        Method::GET,
        "/analytics/assets",
        None,
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["assets"].as_array().map(Vec::len), Some(1), "{page}");
    assert_eq!(page["assets"][0]["id"], json!(shared));
    assert!(page.get("next_cursor").is_none(), "{page}");
    assert_eq!(listed.count("analytics_"), 1, "one listing statement");

    let (_, first) = send(&server, &alice, Method::GET, "/analytics/assets", None).await;
    assert_eq!(first["assets"].as_array().map(Vec::len), Some(100));
    assert_eq!(
        first["assets"][0]["title"], "private 2000",
        "most recently saved first"
    );
    let mut titles: Vec<String> = Vec::new();
    let mut page = first;
    loop {
        titles.extend(
            page["assets"]
                .as_array()
                .expect("assets")
                .iter()
                .map(|asset| asset["title"].as_str().expect("title").to_owned()),
        );
        let Some(cursor) = page["next_cursor"].as_str() else {
            break;
        };
        let (status, next) = send(
            &server,
            &alice,
            Method::GET,
            &format!("/analytics/assets?after={cursor}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        page = next;
    }
    assert_eq!(titles.len(), 2002, "every page holds 100 until the last");
    assert_eq!(titles.last().map(String::as_str), Some("shared"));
    let (status, refused) = send(
        &server,
        &alice,
        Method::GET,
        "/analytics/assets?after=nope",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

/// The access list is one joined grant read whether it names one Service
/// account or 105, in pages of at most 100 grants that a cursor walks to
/// every grant exactly once; a grant or revoke answers the updated first
/// page. A dependency grant held past the first page is still recognized,
/// so sharing a chart neither duplicates nor demands it, while a recipient
/// lacking it is refused with exactly that dependency.
///
/// # Panics
/// Panics when a route answers unexpectedly, a count differs, or a page
/// omits or repeats a grant.
#[tokio::test(flavor = "current_thread")]
async fn the_access_list_costs_the_same_however_many_accounts_it_names() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "al-alice", &["editor"]).await;
    let asset = created(&server, &alice, "shared", query(SPANS)).await;
    let access = format!("/analytics/assets/{asset}/access");
    let grant = |id: &str| json!({"subject": {"principal": {"id": id, "kind": "service"}}, "level": "read"});
    let mut accounts = Vec::new();
    let mut costs = Vec::new();
    for index in 0..106 {
        let Bootstrap::Machine { id, .. } = server
            .bootstrap_service(&format!("al-svc-{index}"), &["viewer"])
            .await
            .expect("service account bootstraps")
        else {
            panic!("a service bootstrap returned a user");
        };
        accounts.push(id.to_string());
        if index == 105 {
            break;
        }
        let (status, granted) = send(
            &server,
            &alice,
            Method::POST,
            &access,
            Some(grant(&accounts[index])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{granted}");
        assert_eq!(
            granted["grants"].as_array().map(Vec::len),
            Some((index + 1).min(100)),
            "the grant answers the first page"
        );
        assert_eq!(
            granted["next_cursor"].is_string(),
            index >= 100,
            "{granted}"
        );
        if index == 0 || index == 104 {
            let ((status, list), read) =
                StatementLog::capture(send(&server, &alice, Method::GET, &access, None)).await;
            assert_eq!(status, StatusCode::OK, "{list}");
            assert_eq!(list, granted);
            costs.push([
                read.count(""),
                read.count("analytics_"),
                read.count("scope_key = $1"),
            ]);
        }
    }
    // One grant page joins every account's kind: 105 accounts cost every
    // statement one does, with no account read per grant.
    assert_eq!(costs[0], costs[1], "the account count adds no statement");
    assert_eq!(
        costs[0][1..],
        [1, 1],
        "one asset read and one joined grant read"
    );
    let subjects = |page: &Value| {
        page["grants"]
            .as_array()
            .expect("grants")
            .iter()
            .map(|grant| {
                grant["subject"]["principal"]["id"]
                    .as_str()
                    .expect("id")
                    .to_owned()
            })
            .collect::<Vec<_>>()
    };
    let (_, first) = send(&server, &alice, Method::GET, &access, None).await;
    let cursor = first["next_cursor"].as_str().expect("a second page");
    let (status, second) = send(
        &server,
        &alice,
        Method::GET,
        &format!("{access}?after={cursor}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second.get("next_cursor"), None, "{second}");
    let walked = [subjects(&first), subjects(&second)].concat();
    assert_eq!((subjects(&first).len(), walked.len()), (100, 105));
    assert_eq!(walked, accounts[..105], "every grant once, in grant order");
    let (status, refused) = send(
        &server,
        &alice,
        Method::GET,
        &format!("{access}?after=nope"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    // The last account's grant on `shared` is on the second page.
    let pinned = created(
        &server,
        &alice,
        "pinned",
        chart(json!({"saved": {"id": asset, "revision": 1}}), "n"),
    )
    .await;
    let chart_access = format!("/analytics/assets/{pinned}/access");
    let ((status, shared), shared_cost) = StatementLog::capture(send(
        &server,
        &alice,
        Method::POST,
        &chart_access,
        Some(grant(&accounts[104])),
    ))
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the held dependency is recognized: {shared}"
    );
    assert_eq!(subjects(&shared), [accounts[104].clone()]);
    assert_eq!(shared_cost.count("INSERT INTO wyrd.auth_role_bindings"), 1);
    let (_, second) = send(
        &server,
        &alice,
        Method::GET,
        &format!("{access}?after={cursor}"),
        None,
    )
    .await;
    assert_eq!(subjects(&second).len(), 5, "no duplicate dependency grant");
    let (status, refused) = send(
        &server,
        &alice,
        Method::POST,
        &chart_access,
        Some(grant(&accounts[105])),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(
        refused["details"]["dependencies"],
        json!([asset]),
        "{refused}"
    );

    let root = shared["grants"][0]["binding_id"].as_str().expect("binding");
    let (status, revoked) = send(
        &server,
        &alice,
        Method::DELETE,
        &format!("{chart_access}/{root}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(revoked["grants"], json!([]), "the revoke answers the list");
    let binding = first["grants"][0]["binding_id"].as_str().expect("binding");
    let ((status, revoked), revoke) = StatementLog::capture(send(
        &server,
        &alice,
        Method::DELETE,
        &format!("{access}/{binding}"),
        None,
    ))
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert_eq!(
        (
            revoked["grants"].as_array().map(Vec::len),
            revoked["next_cursor"].is_string()
        ),
        (Some(100), true),
        "the revoke answers the first page of the 104 left"
    );
    assert_eq!(
        revoke.count("scope_key = $1"),
        1,
        "one joined grant read after the delete"
    );
}

/// Save one asset as `jwt`, associated with Service family `family` when
/// given, and return its id.
///
/// # Panics
/// Panics when the server refuses it.
async fn saved(
    server: &WyrdTestServer,
    jwt: &str,
    title: &str,
    definition: Value,
    family: Option<&str>,
) -> String {
    let mut body = json!({"title": title, "definition": definition});
    if let Some(name) = family {
        body["association"] = json!({"service_family": {"name": name}});
    }
    let (status, body) = send(server, jwt, Method::POST, "/analytics/assets", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["summary"]["id"].as_str().expect("id").to_owned()
}

/// Grant `user` read on asset `id` as `jwt`.
///
/// # Panics
/// Panics when the grant is refused.
async fn share(server: &WyrdTestServer, jwt: &str, id: &str, user: impl std::fmt::Display) {
    let (status, body) = send(
        server,
        jwt,
        Method::POST,
        &format!("/analytics/assets/{id}/access"),
        Some(json!({"subject": {"principal": {"id": user.to_string(), "kind": "user"}}, "level": "read"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Every page of `uri` as `jwt`, following `next_cursor`.
///
/// # Panics
/// Panics when a page is refused.
async fn pages(server: &WyrdTestServer, jwt: &str, uri: &str) -> Vec<Value> {
    let mut pages = Vec::new();
    let mut next = uri.to_owned();
    loop {
        let (status, page) = send(server, jwt, Method::GET, &next, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let cursor = page["next_cursor"].as_str().map(str::to_owned);
        pages.push(page);
        let Some(cursor) = cursor else {
            return pages;
        };
        next = format!("{uri}?after={cursor}");
    }
}

/// `(referencing id, pinned revision)` of every reference on `pages`.
fn entries(pages: &[Value]) -> Vec<(String, u64)> {
    pages
        .iter()
        .flat_map(|page| page["references"].as_array().expect("references"))
        .map(|entry| {
            (
                entry["from"]["id"].as_str().expect("id").to_owned(),
                entry["pinned"]["revision"].as_u64().expect("revision"),
            )
        })
        .collect()
}

/// Revisions and references page through the existing collections. A
/// target's 52 revisions read newest first in pages of 50 and 2. Its
/// references are read by referencing asset id and pinned revision with each
/// viewer's exact visibility applied before the limit, so a family reader
/// gets a full page past 60 unreadable referrers, while an exact-version
/// grant reads no family asset without a viewed version. One current
/// referrer pinning two
/// target revisions is two entries, an archived referrer stays, a referrer
/// whose current revision dropped the pin is gone, and the hidden count is
/// the same on every page and counts entries, not assets. A personal key's
/// ceiling withholds asset grants. Each page costs the same statements at
/// one and 50 rows; a cursor continues only its own collection and asset,
/// grants nothing, and an unreadable or foreign target reads as absent.
///
/// # Panics
/// Panics when a route answers unexpectedly, a page differs, or a count
/// differs.
#[tokio::test(flavor = "current_thread")]
async fn revision_and_reference_pages_hold_exactly_what_the_viewer_reads() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "rp-alice", &["editor"]).await;
    let checkout_version = wyrd_spec::ids::CardUid::from_uuid(Uuid::now_v7()).expect("uid");
    let checkout = |scope| {
        wyrd_runtime::PermissionScope::Card(match scope {
            Some(uid) => wyrd_runtime::CardPermissionScope::version(
                wyrd_spec::envelope::CardKind::Service,
                wyrd_spec::ids::CardName::new("checkout").expect("name"),
                uid,
            ),
            None => wyrd_runtime::CardPermissionScope::family(
                wyrd_spec::envelope::CardKind::Service,
                wyrd_spec::ids::CardName::new("checkout").expect("name"),
            ),
        })
    };
    server
        .seed_role(
            "references_family_reader",
            &[
                wyrd_runtime::Permission::card_read().at(checkout(None)),
                wyrd_runtime::Permission::bifrost_query_read(),
            ],
        )
        .await
        .expect("role seeds");
    server
        .seed_role(
            "references_version_reader",
            &[wyrd_runtime::Permission::card_read().at(checkout(Some(checkout_version)))],
        )
        .await
        .expect("role seeds");
    let (carol, carol_jwt) = user(&server, "rp-carol", &["references_family_reader"]).await;
    let (_, dave) = user(&server, "rp-dave", &["references_version_reader"]).await;
    let (erin, erin_key) = server
        .bootstrap_user_key("rp-erin", &["viewer"], &["cards:read"])
        .await
        .expect("erin's key");
    let erin_jwt = server
        .exchange_api_key(&erin_key)
        .await
        .expect("key exchanges");

    let q = saved(&server, &alice, "requests", query(SPANS), Some("checkout")).await;
    let pin = |revision: u64| chart(json!({"saved": {"id": q, "revision": revision}}), "n");
    let target = saved(&server, &alice, "target", pin(1), Some("checkout")).await;
    for base in 1..52_u64 {
        let (status, body) = send(
            &server,
            &alice,
            Method::PUT,
            &format!("/analytics/assets/{target}"),
            Some(json!({"base_revision": base, "title": format!("target {}", base + 1), "definition": pin(1)})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let one = |revision: u64| dashboard(&[(&target, revision)]);
    let mut private = Vec::new();
    for index in 0..60 {
        private.push(saved(&server, &alice, &format!("private {index}"), one(1), None).await);
    }
    let mut family = Vec::new();
    for index in 0..30 {
        family.push(
            saved(
                &server,
                &alice,
                &format!("family {index}"),
                one(1),
                Some("checkout"),
            )
            .await,
        );
    }
    let mut granted = Vec::new();
    for index in 0..20 {
        let id = saved(&server, &alice, &format!("granted {index}"), one(1), None).await;
        share(&server, &alice, &id, carol).await;
        share(&server, &alice, &id, erin).await;
        granted.push(id);
    }
    let both = saved(
        &server,
        &alice,
        "both",
        dashboard(&[(&target, 1), (&target, 2)]),
        None,
    )
    .await;
    share(&server, &alice, &both, carol).await;
    let archived = saved(&server, &alice, "archived", one(2), None).await;
    share(&server, &alice, &archived, carol).await;
    let (status, body) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{archived}/archive"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let dropped = saved(&server, &alice, "dropped", one(1), None).await;
    let (status, body) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/analytics/assets/{dropped}"),
        Some(json!({"base_revision": 1, "title": "dropped", "definition": dashboard(&[])})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mine = saved(&server, &carol_jwt, "carol's", one(1), None).await;

    // Revisions: newest first, 50 then 2, summaries only.
    let revisions = format!("/analytics/assets/{target}/revisions");
    let walked = pages(&server, &alice, &revisions).await;
    let numbers: Vec<u64> = walked
        .iter()
        .flat_map(|page| page["revisions"].as_array().expect("revisions"))
        .map(|revision| revision["revision"].as_u64().expect("revision"))
        .collect();
    assert_eq!(walked.len(), 2);
    assert_eq!(numbers, (1..=52).rev().collect::<Vec<_>>());
    assert_eq!(walked[0]["revisions"].as_array().map(Vec::len), Some(50));
    assert_eq!(
        walked[0]["revisions"][0].as_object().map(|fields| fields
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(
        )),
        Some(
            ["created_at", "created_by", "revision", "title"]
                .map(String::from)
                .into()
        ),
        "summaries carry no definition"
    );

    // References: each viewer's exact visibility, by id then revision.
    let references = format!("/analytics/assets/{target}/references");
    let expect = |ids: &[&Vec<String>], extra: &[(&String, u64)]| {
        let mut all: Vec<(String, u64)> = ids
            .iter()
            .flat_map(|ids| ids.iter().map(|id| (id.clone(), 1)))
            .chain(
                extra
                    .iter()
                    .map(|(id, revision)| ((*id).clone(), *revision)),
            )
            .collect();
        all.sort();
        all
    };
    let carol_pages = pages(&server, &carol_jwt, &references).await;
    assert_eq!(carol_pages.len(), 2);
    assert_eq!(
        carol_pages[0]["references"].as_array().map(Vec::len),
        Some(50),
        "a full page past every unreadable referrer"
    );
    assert_eq!(
        entries(&carol_pages),
        expect(
            &[&family, &granted],
            &[(&both, 1), (&both, 2), (&archived, 2), (&mine, 1)]
        )
    );
    for page in &carol_pages {
        assert_eq!(
            page["hidden"], 60,
            "every page counts all 60 hidden entries"
        );
    }
    assert_eq!(carol_pages[0]["references"][0]["kind"], "dashboard");
    assert_eq!(carol_pages[0]["references"][0]["from"]["revision"], 1);

    let erin_pages = pages(&server, &erin_jwt, &references).await;
    assert_eq!(erin_pages.len(), 1);
    assert_eq!(entries(&erin_pages), expect(&[&family], &[]));
    assert_eq!(
        erin_pages[0]["hidden"], 84,
        "the key's ceiling withholds every asset grant; two pins of one referrer count twice"
    );

    let alice_pages = pages(&server, &alice, &references).await;
    assert_eq!(
        alice_pages
            .iter()
            .map(|page| page["references"].as_array().map(Vec::len))
            .collect::<Vec<_>>(),
        [Some(50), Some(50), Some(13)]
    );
    assert_eq!(
        entries(&alice_pages),
        expect(
            &[&private, &family, &granted],
            &[(&both, 1), (&both, 2), (&archived, 2)]
        )
    );
    assert_eq!(alice_pages[2]["hidden"], 1, "carol's dashboard");
    assert!(!entries(&alice_pages).iter().any(|(id, _)| *id == dropped));

    // Fixed statements at 1 and 50 rows: the target read, the page, and
    // for references the hidden count.
    let cost = |jwt: String, uri: String| {
        let server = &server;
        async move {
            let ((status, page), log) =
                StatementLog::capture(send(server, &jwt, Method::GET, &uri, None)).await;
            assert_eq!(status, StatusCode::OK, "{page}");
            (log.count(""), log.count("analytics_"))
        }
    };
    let single_revision = cost(alice.clone(), format!("/analytics/assets/{q}/revisions")).await;
    let full_revisions = cost(alice.clone(), revisions.clone()).await;
    assert_eq!(single_revision, full_revisions);
    assert_eq!(full_revisions.1, 2, "the target read and one revision page");
    let single_reference = cost(alice.clone(), format!("/analytics/assets/{q}/references")).await;
    let full_references = cost(carol_jwt.clone(), references.clone()).await;
    assert_eq!(single_reference, full_references);
    assert_eq!(
        full_references.1, 3,
        "the target read, one page and the hidden count"
    );

    // A cursor continues only its own collection and asset, and grants
    // nothing; an unreadable, absent or foreign target reads as absent.
    let cursor = carol_pages[0]["next_cursor"].as_str().expect("cursor");
    let revision_cursor = walked[0]["next_cursor"].as_str().expect("cursor");
    for uri in [
        format!("{revisions}?after={cursor}"),
        format!("{references}?after={revision_cursor}"),
        format!("/analytics/assets/{q}/references?after={cursor}"),
        format!("{references}?after=nope"),
        format!("{references}?limit=5"),
    ] {
        let (status, refused) = send(&server, &carol_jwt, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {refused}");
        assert_eq!(refused["code"], "WYRD_SPEC_400_VALIDATION", "{uri}");
    }
    let (_, frank) = user(&server, "rp-frank", &["auditor"]).await;
    let elsewhere = server
        .seed_tenant("rp-elsewhere")
        .await
        .expect("tenant seeds");
    let Bootstrap::User { jwt: stranger, .. } = server
        .bootstrap_user_in_tenant(elsewhere, "rp-stranger", &["admin"])
        .await
        .expect("stranger bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let absent = Uuid::now_v7();
    for (jwt, uri) in [
        (&dave, references.clone()),
        (&dave, revisions.clone()),
        (&frank, format!("{references}?after={cursor}")),
        (&frank, format!("{revisions}?after={revision_cursor}")),
        (&stranger, references.clone()),
        (&stranger, revisions.clone()),
        (&alice, format!("/analytics/assets/{absent}/references")),
        (&alice, format!("/analytics/assets/{absent}/revisions")),
    ] {
        let tenant = if jwt == &stranger {
            "rp-elsewhere"
        } else {
            server.pg_fixture().tenant_slug()
        };
        let (status, refused) = send_in(&server, tenant, jwt, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {refused}");
        assert_eq!(
            refused["code"], "WYRD_ANALYTICS_404_ASSET_NOT_FOUND",
            "{uri}"
        );
        assert!(refused.get("references").is_none() && refused.get("hidden").is_none());
    }
}

/// A Service chart saved with `place_on_family_dashboard` lands on its
/// family's dashboard in the same request: the first creates
/// `<family> charts`, the next is placed below it on that dashboard.
///
/// # Panics
/// Panics when a route answers unexpectedly.
#[tokio::test(flavor = "current_thread")]
async fn a_family_chart_is_placed_on_its_family_dashboard_in_one_request() {
    let server = start().await;
    let (_, alice) = user(&server, "fp-alice", &["editor"]).await;
    let place = |title: &str| {
        json!({
            "title": title,
            "definition": chart(json!({"inline": query(SPANS)["spec"]}), "n"),
            "association": {"service_family": {"name": "checkout"}},
            "place_on_family_dashboard": true
        })
    };
    for (title, panels) in [("first", 1), ("second", 2)] {
        let (status, saved) = send(
            &server,
            &alice,
            Method::POST,
            "/analytics/assets",
            Some(place(title)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        let (_, listed) = send(
            &server,
            &alice,
            Method::GET,
            "/analytics/assets?kind=dashboard&service_family=checkout",
            None,
        )
        .await;
        let boards = listed["assets"].as_array().expect("assets");
        assert_eq!(boards.len(), 1, "{listed}");
        assert_eq!(boards[0]["title"], "checkout charts");
        let (_, board) = send(
            &server,
            &alice,
            Method::GET,
            &format!(
                "/analytics/assets/{}",
                boards[0]["id"].as_str().expect("id")
            ),
            None,
        )
        .await;
        let placed = board["definition"]["spec"]["panels"]
            .as_array()
            .expect("panels");
        assert_eq!(placed.len(), panels, "{board}");
        assert_eq!(
            placed[panels - 1]["chart"]["saved"]["id"],
            saved["summary"]["id"]
        );
    }
    let (status, refused) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(json!({"title": "q", "definition": query(SPANS), "place_on_family_dashboard": true})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
}

/// Declare Service `checkout` 1.0.0 as `jwt` and return its UID.
///
/// # Panics
/// Panics when the declaration is refused.
async fn declare_checkout(server: &WyrdTestServer, jwt: &str) -> Value {
    declare_service(server, jwt, "checkout", "1.0.0").await
}

/// Declare Service `name` at `version` as `jwt` and return its UID.
///
/// # Panics
/// Panics when the declaration is refused.
async fn declare_service(server: &WyrdTestServer, jwt: &str, name: &str, version: &str) -> Value {
    declare_charts(server, jwt, (name, version), &json!([])).await
}

/// Declare Service `name` at `version` with its own `charts` as `jwt` and
/// return its UID.
///
/// # Panics
/// Panics when the declaration is refused.
async fn declare_charts(
    server: &WyrdTestServer,
    jwt: &str,
    (name, version): (&str, &str),
    charts: &Value,
) -> Value {
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/{}/cards",
            server.pg_fixture().tenant_slug()
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .header("Idempotency-Key", format!("{name}-{version}"))
        .body(Body::from(
            json!({"submissions": [{
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": {"name": name, "version": version},
                "spec": {"service_type": "agent", "charts": charts},
                "artifacts": []
            }]})
            .to_string(),
        ))
        .expect("declaration builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("declaration responds");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.expect("body"))
            .expect("declaration JSON");
    body["outcomes"][0]["card_ref"]["uid"].clone()
}

/// The Service Charts execution of the `checkout` family: 4 built-in and 21
/// declared charts over two definitions, as the Card page chunks them, with
/// the family dashboard. Built-in 0 reads [`SPANS`]; every other chart reads
/// its own.
fn service_charts() -> Value {
    let panel = |id: String, sql: &str| {
        json!({
            "id": id,
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "chart": {"inline": chart(json!({"inline": query(sql)["spec"]}), "n")["spec"]}
        })
    };
    let panels: Vec<Value> = (0..4)
        .map(|index| (format!("builtin-{index}"), index))
        .chain((0..21).map(|index| (format!("declared-{index}"), 4 + index)))
        .map(|(id, index)| match index {
            0 => panel(id, SPANS),
            _ => panel(id, &format!("{SPANS} WHERE '{index}' <> ''")),
        })
        .collect();
    json!({
        "definition": {"default_range": {"last": "6h"}, "panels": panels[..24]},
        "batches": [{"default_range": {"last": "6h"}, "panels": panels[24..]}],
        "selections": {"range": {"last": "1h"}, "service": "checkout"},
        "family": true
    })
}

/// Save a `checkout` family chart reading [`SPANS`], placed on the family
/// dashboard.
///
/// # Panics
/// Panics when the save is refused.
async fn place_family_chart(server: &WyrdTestServer, jwt: &str, title: &str) {
    let (status, saved) = send(
        server,
        jwt,
        Method::POST,
        "/analytics/assets",
        Some(json!({
            "title": title,
            "definition": chart(json!({"inline": query(SPANS)["spec"]}), "n"),
            "association": {"service_family": {"name": "checkout"}},
            "place_on_family_dashboard": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
}

/// A Service's 4 built-in and 21 declared charts, spanning two definitions,
/// and its family dashboard run in one request whose family population reads
/// no Card, and whose dashboard and pins cost a constant number of statements
/// however many family charts there are; family charts repeating a built-in
/// read share its single Bifrost read.
///
/// # Panics
/// Panics when a route answers unexpectedly or a count differs.
#[tokio::test(flavor = "current_thread")]
async fn service_charts_and_their_family_dashboard_run_in_one_request() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "sc-alice", &["editor"]).await;
    declare_checkout(&server, &alice).await;
    let body = service_charts();

    let mut costs = Vec::new();
    for (title, placed) in [("first", 1), ("second", 2), ("third", 3)] {
        place_family_chart(&server, &alice, title).await;
        let reads_before = server.bifrost_read_decision_count().await.expect("reads");
        let ((status, run), executed) = StatementLog::capture(send(
            &server,
            &alice,
            Method::POST,
            "/analytics/dashboards/execute",
            Some(body.clone()),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        let ran = run["panels"].as_array().expect("panels");
        assert_eq!(ran.len(), 25, "{run}");
        assert!(
            ran.iter()
                .all(|panel| panel["outcome"]["state"] == "populated"),
            "{run}"
        );
        assert_eq!(run["family"]["asset"]["title"], "checkout charts", "{run}");
        assert_eq!(
            run["family"]["panels"].as_array().map(Vec::len),
            Some(placed),
            "{run}"
        );
        let reads = server.bifrost_read_decision_count().await.expect("reads") - reads_before;
        assert_eq!(reads, 25, "the family charts repeat built-in 0's read");
        costs.push([
            executed.count("FROM wyrd.cards"),
            executed.count("analytics_"),
        ]);
    }
    // No Card; the family dashboard and its chart pins once each.
    assert_eq!(costs, [[0, 2], [0, 2], [0, 2]]);
}

/// Run the Service preset of the version `uid` over the last hour.
///
/// # Panics
/// Panics when the route cannot be reached.
async fn run_service(server: &WyrdTestServer, jwt: &str, uid: &Value) -> (StatusCode, Value) {
    send(
        server,
        jwt,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(json!({
            "preset": {"service": {"service_uid": uid}},
            "selections": {"range": {"last": "1h"}}
        })),
    )
    .await
}

/// The Service preset runs the charts of the exact version it names, in
/// declared order and over the whole family's rows, beside the family's
/// charts: four starters until the family saves a layout, and nothing once it
/// saved an empty one. A failed declared chart keeps its siblings, repeated
/// declared reads run once, and the Service is read once however many charts
/// it declares. An exact-version reader is refused, never given the starters.
///
/// # Panics
/// Panics when seeding or a route fails, or a panel, value or count differs.
#[tokio::test(flavor = "multi_thread")]
async fn the_service_preset_runs_one_version_beside_its_family_or_starters() {
    StatementLog::install();
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let (_, alice) = user(&server, "sp-alice", &["admin"]).await;
    write_service_spans(&server, &alice, ("checkout", "2.0.0"), &[2, 5]).await;
    write_service_spans(&server, &alice, ("search", "1.0.0"), &[2]).await;
    let stat = |name: &str, sql: &str| {
        json!({
            "name": name,
            "title": name,
            "chart": {"visualization": {"type": "stat", "y": "n"}, "query": {"inline": {"sql": sql, "parameters": []}}}
        })
    };
    let count = "SELECT count(*) AS n FROM bifrost.traces.spans";
    let small = declare_charts(
        &server,
        &alice,
        ("checkout", "1.0.0"),
        &json!([
            stat("zeta", count),
            stat("broken", "SELECT missing AS n FROM bifrost.traces.spans"),
            stat("alpha", count),
        ]),
    )
    .await;
    let many: Vec<Value> = (0..25)
        .map(|index| {
            stat(
                &format!("chart-{index}"),
                &format!("{count} WHERE '{index}' <> ''"),
            )
        })
        .collect();
    let large = declare_charts(&server, &alice, ("checkout", "3.0.0"), &json!(many)).await;

    let ids = |execution: &Value| -> Vec<String> {
        execution["panels"]
            .as_array()
            .expect("panels")
            .iter()
            .map(|panel| panel["id"].as_str().expect("panel id").to_owned())
            .collect()
    };
    let mut costs = Vec::new();
    // Four starters and each version's distinct declared reads; the broken
    // chart is refused while planning.
    for (uid, declared, reads) in [(&small, 3, 1 + 4), (&large, 25, 25 + 4)] {
        let before = server.bifrost_read_decision_count().await.expect("reads");
        let ((status, run), executed) =
            StatementLog::capture(run_service(&server, &alice, uid)).await;
        assert_eq!(status, StatusCode::OK, "{run}");
        assert_eq!(ids(&run).len(), declared, "{run}");
        assert!(run["family"]["asset"].is_null(), "{run}");
        assert_eq!(
            ids(&run["family"]),
            ["operations", "errors", "duration", "verification"]
        );
        let ran = server.bifrost_read_decision_count().await.expect("reads") - before;
        assert_eq!(ran, reads, "{run}");
        costs.push([
            executed.count("FROM wyrd.cards"),
            executed.count("analytics_"),
        ]);
    }
    assert_eq!(costs, [[1, 1], [1, 1]], "one Card and one layout lookup");

    let (_, run) = run_service(&server, &alice, &small).await;
    assert_eq!(ids(&run), ["zeta", "broken", "alpha"], "declared order");
    let first = |at: usize| run["panels"][at]["outcome"]["result"]["rows"][0][0].clone();
    assert_eq!(
        [first(0), first(2)],
        [json!(2), json!(2)],
        "both checkout spans of version 2.0.0 and no search span: {run}"
    );
    assert_eq!(run["panels"][1]["outcome"]["state"], "failed", "{run}");
    let starter = |at: usize, column: usize| {
        run["family"]["panels"][at]["outcome"]["result"]["rows"][0][column]
            .as_f64()
            .unwrap_or_else(|| panic!("no value in {run}"))
    };
    let bucket = run["family"]["bucket"].as_str().expect("bucket");
    assert_eq!(bucket, "1 minute", "the rate below divides by it");
    assert!((starter(0, 1) - 2.0 / 60.0).abs() < 1e-9, "{run}");
    assert!(starter(1, 1).abs() < 1e-9, "no ERROR span: {run}");
    assert!((starter(2, 1) - 1.0).abs() < 1e-9, "p50 in ms: {run}");

    let (status, saved) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(json!({
            "title": "checkout charts",
            "definition": empty_dashboard(),
            "association": {"service_family": {"name": "checkout"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (_, run) = run_service(&server, &alice, &small).await;
    assert_eq!(
        run["family"]["asset"]["summary"]["id"],
        saved["summary"]["id"]
    );
    assert_eq!(
        run["family"]["panels"],
        json!([]),
        "saved empty stays empty"
    );

    let reference: wyrd_spec::reference::CardRef = serde_json::from_value(
        json!({"kind": "Service", "name": "checkout", "version": "1.0.0", "uid": small}),
    )
    .expect("reference");
    let uid = wyrd_spec::ids::CardUid::new(small.as_str().expect("uid")).expect("uid");
    server
        .seed_role(
            "checkout_v1_charts",
            &[
                wyrd_spec::auth::Permission {
                    resource: wyrd_spec::auth::Resource::Cards,
                    action: wyrd_spec::auth::Action::Read,
                    scope: wyrd_spec::auth::PermissionScope::Card(
                        wyrd_spec::auth::CardPermissionScope::exact(&reference, uid),
                    ),
                },
                wyrd_spec::auth::Permission::bifrost_query_read(),
            ],
        )
        .await
        .expect("role seeds");
    let (_, reader) = user(&server, "sp-reader", &["checkout_v1_charts"]).await;
    let (status, refused) = run_service(&server, &reader, &small).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_REGISTRY_404_CARD_NOT_FOUND")
        ),
        "{refused}"
    );
}

/// The dashboard's range reaches a saved chart only through the query's
/// declared range bindings: one span inside the last 15 minutes and one three
/// days old sit in different hourly partitions. A plain scan and a CTE that
/// bind the range on the span time column count only the recent span over 15
/// minutes, in one statement, and open one file fewer than the 4-day run,
/// which counts both. A chart that binds no range is not narrowed by the
/// executor: both runs count both spans and open the same files.
///
/// # Panics
/// Panics when seeding, a route or telemetry fails, or a count differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_dashboard_range_reaches_a_chart_only_through_its_range_bindings() {
    use wyrd_testing::bifrost::canonical_signals::trace_spans;
    use wyrd_testing::bifrost::shared_process_telemetry_for_test;

    let (_telemetry_guard, telemetry) = shared_process_telemetry_for_test().expect("telemetry");
    // The writer ingests over gRPC, so this server binds real sockets.
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let (_, alice) = user(&server, "rp-alice", &["editor"]).await;
    let writer_principal = server
        .bootstrap_service("rp-writer", &["admin"])
        .await
        .expect("writer bootstraps");
    let writer = wyrd_testing::bifrost::BifrostWriter::connect(
        wyrd_client::config::ClientConfig {
            grpc: wyrd_client::transport::GrpcConfig {
                endpoint: server.grpc_url().expect("gRPC URL"),
                connect_retries: 0,
                ..wyrd_client::transport::GrpcConfig::default()
            },
            http: wyrd_client::transport::HttpConfig {
                base_url: server.base_url().expect("HTTP URL").to_owned(),
                ..wyrd_client::transport::HttpConfig::default()
            },
            credential: writer_principal.api_key().cloned(),
            ..wyrd_client::config::ClientConfig::default()
        },
        writer_principal
            .card_ref()
            .expect("machine principal")
            .clone(),
    )
    .await
    .expect("writer connects");
    let described =
        wyrd_client::bifrost::TableConfig::describe_with(writer.client(), "bifrost.traces.spans")
            .await
            .expect("spans describe");
    let now = chrono::Utc::now().timestamp_nanos_opt().expect("nanos");
    let minute = 60_000_000_000_i64;
    writer
        .write_batch(
            "bifrost.traces.spans",
            &trace_spans(
                described.user_schema(),
                &[7; 16],
                &[
                    (1, "recent", now - 5 * minute),
                    (2, "old", now - 3 * 24 * 60 * minute),
                ],
            ),
        )
        .await
        .expect("spans write");
    server.flush_bifrost().await.expect("flush");

    let scanned =
        |delta: &wyrd_testing::bifrost::telemetry::BifrostTelemetryDelta, family: &str| -> f64 {
            delta
                .metrics
                .iter()
                .filter(|sample| sample.family == family)
                .map(|sample| sample.value)
                .sum()
        };
    // Each shape, its bindings, the counts its 15-minute and 4-day runs see,
    // and how many fewer files the 15-minute run opens.
    let from = "FROM bifrost.traces.spans";
    let bounds =
        "start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz";
    let bound = json!([{"binding": "range_start"}, {"binding": "range_end"}]);
    for (sql, parameters, counts, pruned) in [
        (
            format!("SELECT count(*) AS n {from} WHERE {bounds}"),
            bound.clone(),
            (1, 2),
            1.0,
        ),
        (
            format!("WITH s AS (SELECT name {from} WHERE {bounds}) SELECT count(*) AS n FROM s"),
            bound.clone(),
            (1, 2),
            1.0,
        ),
        (
            format!("SELECT count(*) AS n {from}"),
            json!([]),
            (2, 2),
            0.0,
        ),
    ] {
        let saved = created(
            &server,
            &alice,
            "spans query",
            json!({"kind": "query", "spec": {"sql": sql, "parameters": parameters}}),
        )
        .await;
        let counted = created(
            &server,
            &alice,
            "span count",
            json!({"kind": "chart", "spec": {"visualization": {"type": "stat", "y": "n"}, "query": {"saved": {"id": saved, "revision": 1}}}}),
        )
        .await;
        let board = created(
            &server,
            &alice,
            "spans",
            dashboard(&[(counted.as_str(), 1)]),
        )
        .await;
        let mut runs = Vec::new();
        for last in ["15m", "4d"] {
            let window = telemetry.checkpoint().expect("checkpoint");
            let reads_before = server.bifrost_read_decision_count().await.expect("reads");
            let (status, run) = send(
                &server,
                &alice,
                Method::POST,
                &format!("/analytics/dashboards/{board}/execute"),
                Some(json!({"selections": {"range": {"last": last}}})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{sql}: {run}");
            assert_eq!(
                run["panels"][0]["outcome"]["state"], "populated",
                "{sql}: {run}"
            );
            let reads = server.bifrost_read_decision_count().await.expect("reads") - reads_before;
            assert_eq!(reads, 1, "{sql}: one statement per run");
            let delta = telemetry.delta_since(&window).expect("delta");
            runs.push((
                run["panels"][0]["outcome"]["result"]["rows"][0][0].clone(),
                scanned(&delta, "oracle_query_files_scanned_total"),
            ));
        }
        let [(recent, recent_files), (all, all_files)] = runs.as_slice() else {
            panic!("two runs");
        };
        assert_eq!(
            (recent, all),
            (&json!(counts.0), &json!(counts.1)),
            "{sql}: {runs:?}"
        );
        // Files are counted once per plan, so one fewer means the bound scan
        // never opened the old partition's file, and none fewer means the
        // executor added no range of its own.
        assert_eq!(all_files - recent_files, pruned, "{sql}: {runs:?}");
    }
}

/// A Service-associated dashboard whose inline panels repeat one query plans
/// that query once when saved: three identical panels and one other cost two
/// population plans.
///
/// # Panics
/// Panics when the save is refused or the plan count differs.
#[tokio::test(flavor = "current_thread")]
async fn an_associated_save_plans_each_distinct_query_once() {
    let server = start().await;
    let (_, alice) = user(&server, "ap-alice", &["editor"]).await;
    let panel = |id: &str, sql: &str| {
        json!({
            "id": id,
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "chart": {"inline": chart(json!({"inline": query(sql)["spec"]}), "n")["spec"]}
        })
    };
    let other = format!("{SPANS} WHERE TRUE");
    let reads_before = server.bifrost_read_decision_count().await.expect("reads");
    let (status, saved) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(json!({
            "title": "checkout board",
            "definition": {"kind": "dashboard", "spec": {"default_range": {"last": "6h"}, "panels": [
                panel("a", SPANS), panel("b", SPANS), panel("c", SPANS), panel("d", &other)
            ]}},
            "association": {"service_family": {"name": "checkout"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let plans = server.bifrost_read_decision_count().await.expect("reads") - reads_before;
    assert_eq!(plans, 2, "each distinct query plans once");
}

/// Sharing a dashboard with its dependencies costs the same statements for
/// 1 chart as for 24 charts each pinning its own saved query: each pin layer
/// is read in one statement and its existing grants in one more, and every
/// grant is written in one statement. The recipient then reads all of them.
///
/// # Panics
/// Panics when a route answers unexpectedly or a count differs.
#[tokio::test(flavor = "current_thread")]
async fn sharing_dependencies_costs_the_same_however_many_there_are() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "sd-alice", &["editor"]).await;
    let mut costs = Vec::new();
    for (index, count) in [1, 24].into_iter().enumerate() {
        let (bob, bob_jwt) = user(&server, &format!("sd-bob-{index}"), &["viewer"]).await;
        let charts = pinned_charts(&server, &alice, count).await;
        let pins: Vec<(&str, u64)> = charts.iter().map(|id| (id.as_str(), 1)).collect();
        let board = created(&server, &alice, "board", dashboard(&pins)).await;
        let ((status, granted), grant) = StatementLog::capture(send(
            &server,
            &alice,
            Method::POST,
            &format!("/analytics/assets/{board}/access"),
            Some(json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": true})),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{granted}");
        costs.push([
            grant.count(""),
            grant.count("INSERT INTO wyrd.auth_role_bindings"),
        ]);
        let (_, readable) = send(&server, &bob_jwt, Method::GET, "/analytics/assets", None).await;
        assert_eq!(
            readable["assets"].as_array().map(Vec::len),
            Some(1 + 2 * count),
            "{readable}"
        );
    }
    assert_eq!(costs[0], costs[1], "24 dependencies cost what one does");
    assert_eq!(costs[0][1], 1, "one grant write");
}

/// Reopening a query or chart returns the asset with the query it runs in
/// one request: a query's own definition, an inline chart's query, and a
/// pinned chart's exact old query revision after the query moved on. A
/// reader who may read the chart but no longer the query it pins, an
/// unknown or unreadable asset, another tenant's asset, and a dashboard are
/// refused. Resolving a pinned chart is one analytics statement.
///
/// # Panics
/// Panics when a route answers unexpectedly or the pinned reopen runs other
/// than one analytics statement.
#[tokio::test(flavor = "current_thread")]
async fn reopening_resolves_the_query_an_asset_runs_in_one_read() {
    let statements = StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "rq-alice", &["editor"]).await;
    let (bob, bob_jwt) = user(&server, "rq-bob", &["viewer"]).await;
    let q = created(&server, &alice, "q", query(SPANS)).await;
    let pinned = created(
        &server,
        &alice,
        "pinned",
        chart(json!({"saved": {"id": q, "revision": 1}}), "n"),
    )
    .await;
    let inline = created(
        &server,
        &alice,
        "inline",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let d = created(&server, &alice, "d", dashboard(&[(&pinned, 1)])).await;
    let (status, moved) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/analytics/assets/{q}"),
        Some(json!({"base_revision": 1, "title": "q2", "definition": query(&format!("{SPANS} + 1"))})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    let open = |jwt: String, id: String| {
        let server = &server;
        async move {
            send(
                server,
                &jwt,
                Method::GET,
                &format!("/analytics/assets/{id}/query"),
                None,
            )
            .await
        }
    };

    let (status, own) = open(alice.clone(), q.clone()).await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["asset"]["revision"], 2);
    assert_eq!(own["query"]["sql"], format!("{SPANS} + 1"));
    let (status, carried) = open(alice.clone(), inline.clone()).await;
    assert_eq!(status, StatusCode::OK, "{carried}");
    assert_eq!(carried["query"]["sql"], SPANS);
    statements.take();
    let (status, resolved) = open(alice.clone(), pinned.clone()).await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    // Authentication, the tenant binding and COMMIT are not analytics reads.
    let reads = statements.take_touching(&["wyrd.analytics_asset"]);
    assert_eq!(
        reads.len(),
        1,
        "the chart and its pinned query revision are one read: {reads:?}"
    );
    assert!(reads[0].1.trim_start().starts_with("SELECT"), "{reads:?}");
    assert_eq!(resolved["asset"]["summary"]["id"], pinned);
    assert_eq!(resolved["asset"]["definition"]["kind"], "chart");
    assert_eq!(
        resolved["query"]["sql"], SPANS,
        "the chart runs the exact revision it pins"
    );
    assert_eq!(resolved["query"]["parameters"][0]["name"], "n");

    let (status, dash) = open(alice.clone(), d.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{dash}");
    assert_eq!(dash["code"], "WYRD_ANALYTICS_400_INVALID_DEFINITION");
    let (status, unknown) = open(alice.clone(), Uuid::now_v7().to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown}");
    assert_eq!(unknown["code"], "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");
    let (status, _) = open(bob_jwt.clone(), pinned.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unreadable chart");

    // Another tenant's asset id is not found here, and nothing of it leaks.
    let other = server.seed_tenant("rq-other").await.expect("second tenant");
    let carol = match server
        .bootstrap_user_in_tenant(other, "rq-carol", &["editor"])
        .await
        .expect("second-tenant user")
    {
        Bootstrap::User { jwt, .. } => jwt,
        Bootstrap::Machine { .. } => panic!("user bootstrap returned a machine principal"),
    };
    let foreign_sql = "SELECT CAST($1 AS BIGINT) AS foreign_n";
    let (status, asset) = send_in(
        &server,
        "rq-other",
        &carol,
        Method::POST,
        "/analytics/assets",
        Some(json!({"title":"foreign","definition":query(foreign_sql)})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{asset}");
    let foreign = asset["summary"]["id"].as_str().expect("foreign asset id");
    let (status, own_tenant) = send_in(
        &server,
        "rq-other",
        &carol,
        Method::GET,
        &format!("/analytics/assets/{foreign}/query"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{own_tenant}");
    for (tenant, jwt, id) in [
        (server.pg_fixture().tenant_slug(), &alice, foreign),
        ("rq-other", &carol, pinned.as_str()),
    ] {
        let (status, refused) = send_in(
            &server,
            tenant,
            jwt,
            Method::GET,
            &format!("/analytics/assets/{id}/query"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
        assert_eq!(refused["code"], "WYRD_ANALYTICS_404_ASSET_NOT_FOUND");
        // The refusal names only the id asked for: no revision, title or SQL.
        assert_eq!(refused["details"], json!({ "id": id }), "{refused}");
        let text = refused.to_string();
        assert!(
            refused.get("asset").is_none()
                && refused.get("query").is_none()
                && !text.contains(foreign_sql)
                && !text.contains(SPANS),
            "a cross-tenant refusal leaks nothing of the asset: {refused}"
        );
    }

    let grant = json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": true});
    let (status, shared) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{pinned}/access"),
        Some(grant),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    let (status, read) = open(bob_jwt.clone(), pinned.clone()).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["query"]["sql"], SPANS);

    let (status, grants) = send(
        &server,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{q}/access"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{grants}");
    let binding = grants["grants"]
        .as_array()
        .expect("grants")
        .iter()
        .find(|each| each["subject"]["principal"]["id"] == json!(bob))
        .and_then(|each| each["binding_id"].as_str())
        .expect("bob's grant on the query")
        .to_owned();
    let (status, _) = send(
        &server,
        &alice,
        Method::DELETE,
        &format!("/analytics/assets/{q}/access/{binding}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, refused) = open(bob_jwt, pinned).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the pinned query is authorized on its own: {refused}"
    );
    assert_eq!(refused["details"]["id"], q, "{refused}");
}

/// An empty dashboard titled `title` with the given default range.
fn empty_dashboard() -> Value {
    json!({"kind": "dashboard", "spec": {"default_range": {"last": "6h"}, "panels": []}})
}

/// Each user's Home points at one ordinary dashboard of their own tenant:
/// reading it never writes, a saved empty layout stays empty, selecting is
/// idempotent and per principal, another user's private or another tenant's
/// dashboard, a chart and a Service family dashboard are refused, an
/// archived selection still reads but cannot be selected again, a selection
/// whose grant was revoked is refused rather than replaced by defaults, and
/// reset clears only the pointer. The read costs the selection lookup alone
/// with nothing selected, and the asset loader's one read beside it.
///
/// # Panics
/// Panics when a route answers unexpectedly or a count differs.
#[tokio::test(flavor = "current_thread")]
async fn home_points_each_user_at_an_ordinary_dashboard_of_their_own() {
    StatementLog::install();
    let server = start().await;
    let (_, alice) = user(&server, "home-alice", &["editor"]).await;
    let (bob_id, bob) = user(&server, "home-bob", &["editor"]).await;
    let elsewhere = server.seed_tenant("home-elsewhere").await.expect("tenant");
    let carol = match server
        .bootstrap_user_in_tenant(elsewhere, "home-carol", &["editor"])
        .await
        .expect("carol bootstraps")
    {
        Bootstrap::User { jwt, .. } => jwt,
        Bootstrap::Machine { .. } => panic!("user bootstrap returned a machine principal"),
    };
    let workspace = |jwt: &str| {
        if jwt == carol {
            "home-elsewhere"
        } else {
            server.pg_fixture().tenant_slug()
        }
    };
    let home = |jwt: &str| {
        let jwt = jwt.to_owned();
        let server = &server;
        let tenant = workspace(&jwt);
        async move { send_in(server, tenant, &jwt, Method::GET, "/analytics/home", None).await }
    };
    let select = |jwt: &str, id: &str| {
        let (jwt, id) = (jwt.to_owned(), id.to_owned());
        let server = &server;
        let tenant = workspace(&jwt);
        async move {
            send_in(
                server,
                tenant,
                &jwt,
                Method::PUT,
                "/analytics/home",
                Some(json!({"dashboard_id": id})),
            )
            .await
        }
    };

    let ((status, empty), read) = StatementLog::capture(home(&alice)).await;
    assert_eq!(
        (status, &empty),
        (StatusCode::OK, &json!({"dashboard": null}))
    );
    assert_eq!(read.reads(), 1, "one selection lookup: {:?}", read.0);

    let layout = created(&server, &alice, "my home", empty_dashboard()).await;
    for _ in 0..2 {
        let (status, body) = select(&alice, &layout).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    let ((status, selected), read) = StatementLog::capture(home(&alice)).await;
    assert_eq!(status, StatusCode::OK, "{selected}");
    assert_eq!(selected["dashboard"]["summary"]["id"], json!(layout));
    assert_eq!(
        selected["dashboard"]["definition"]["spec"]["panels"],
        json!([])
    );
    assert_eq!(
        (read.count("analytics_home_selections"), read.reads()),
        (1, 2),
        "the selection and the asset loader: {:?}",
        read.0
    );
    let (_, again) = home(&alice).await;
    assert_eq!(
        again["dashboard"]["revision"],
        json!(1),
        "reading wrote nothing"
    );
    assert_eq!(
        home(&bob).await.1,
        json!({"dashboard": null}),
        "per principal"
    );

    let chart_id = created(
        &server,
        &alice,
        "a chart",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let (status, family) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(json!({
            "title": "checkout board",
            "definition": empty_dashboard(),
            "association": {"service_family": {"name": "checkout"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{family}");
    let family = family["summary"]["id"].as_str().expect("id").to_owned();
    for (jwt, id, refused, code) in [
        (
            &bob,
            &layout,
            StatusCode::NOT_FOUND,
            "WYRD_ANALYTICS_404_ASSET_NOT_FOUND",
        ),
        (
            &carol,
            &layout,
            StatusCode::NOT_FOUND,
            "WYRD_ANALYTICS_404_ASSET_NOT_FOUND",
        ),
        (
            &alice,
            &chart_id,
            StatusCode::BAD_REQUEST,
            "WYRD_ANALYTICS_400_INVALID_DEFINITION",
        ),
        (
            &alice,
            &family,
            StatusCode::BAD_REQUEST,
            "WYRD_SPEC_400_VALIDATION",
        ),
    ] {
        let (status, body) = select(jwt, id).await;
        assert_eq!(
            (status, body["code"].as_str()),
            (refused, Some(code)),
            "{body}"
        );
    }
    assert_eq!(
        home(&carol).await.1,
        json!({"dashboard": null}),
        "per tenant"
    );

    // A grant lets bob select alice's dashboard; revoking it makes his Home
    // an explicit refusal, never the defaults, until he resets it.
    let shared = created(&server, &alice, "shared home", empty_dashboard()).await;
    let (status, granted) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{shared}/access"),
        Some(json!({"subject": {"principal": {"id": bob_id, "kind": "user"}}, "level": "read"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert_eq!(select(&bob, &shared).await.0, StatusCode::NO_CONTENT);
    let binding = granted["grants"][0]["binding_id"]
        .as_str()
        .expect("binding");
    let (status, revoked) = send(
        &server,
        &alice,
        Method::DELETE,
        &format!("/analytics/assets/{shared}/access/{binding}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let (status, denied) = home(&bob).await;
    assert_eq!(
        (status, denied["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_ANALYTICS_404_ASSET_NOT_FOUND")
        ),
        "{denied}"
    );
    for _ in 0..2 {
        let (status, body) = send(&server, &bob, Method::DELETE, "/analytics/home", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    }
    assert_eq!(home(&bob).await.1, json!({"dashboard": null}));
    let (status, kept) = send(
        &server,
        &alice,
        Method::GET,
        &format!("/analytics/assets/{shared}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reset deletes no dashboard: {kept}");

    // An archived selection keeps reading; it cannot be newly selected.
    let (status, archived) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/analytics/assets/{layout}/archive"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{archived}");
    let (status, still) = home(&alice).await;
    assert_eq!(status, StatusCode::OK, "{still}");
    assert!(
        still["dashboard"]["summary"]["archived_at"].is_string(),
        "{still}"
    );
    let (status, body) = select(&alice, &layout).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("WYRD_ANALYTICS_409_ASSET_ARCHIVED")
        ),
        "{body}"
    );
}

/// Declare Service `name` at `version` and write one span of each `kinds`
/// one minute ago as its runtime account, which ingest records under that
/// Service name and version, returning the version's UID.
///
/// # Panics
/// Panics when the declaration, the writer or the write or flush fails.
async fn write_service_spans(
    server: &WyrdTestServer,
    jwt: &str,
    (name, version): (&str, &str),
    kinds: &[i32],
) -> Value {
    use wyrd_testing::bifrost::canonical_signals::{Cell, Row, batch};

    let uid = declare_service(server, jwt, name, version).await;
    let card_ref: wyrd_spec::reference::CardRef = serde_json::from_value(
        json!({"kind": "Service", "name": name, "version": version, "uid": uid.clone()}),
    )
    .expect("reference");
    let principal = server
        .credential_registered_service(&card_ref, &["admin"])
        .await
        .expect("writer credential");
    let writer = wyrd_testing::bifrost::BifrostWriter::connect(
        wyrd_client::config::ClientConfig {
            grpc: wyrd_client::transport::GrpcConfig {
                endpoint: server.grpc_url().expect("gRPC URL"),
                connect_retries: 0,
                ..wyrd_client::transport::GrpcConfig::default()
            },
            http: wyrd_client::transport::HttpConfig {
                base_url: server.base_url().expect("HTTP URL").to_owned(),
                ..wyrd_client::transport::HttpConfig::default()
            },
            credential: principal.api_key().cloned(),
            ..wyrd_client::config::ClientConfig::default()
        },
        card_ref,
    )
    .await
    .expect("writer connects");
    let described =
        wyrd_client::bifrost::TableConfig::describe_with(writer.client(), "bifrost.traces.spans")
            .await
            .expect("spans describe");
    let start = chrono::Utc::now().timestamp_nanos_opt().expect("nanos") - 60_000_000_000;
    let rows: Vec<Row> = kinds
        .iter()
        .zip(1_u64..)
        .map(|(&kind, id)| {
            Row::from([
                ("trace_id", Cell::Bytes(vec![9; 16])),
                ("span_id", Cell::Bytes(id.to_be_bytes().to_vec())),
                ("name", Cell::Text("op".to_owned())),
                ("kind", Cell::Int32(kind)),
                ("start_time_unix_nano", Cell::Int64(start)),
                ("end_time_unix_nano", Cell::Int64(start + 1_000_000)),
                ("duration_nano", Cell::Int64(1_000_000)),
            ])
        })
        .collect();
    writer
        .write_batch(
            "bifrost.traces.spans",
            &batch(described.user_schema(), &rows),
        )
        .await
        .expect("spans write");
    server.flush_bifrost().await.expect("flush");
    uid
}

/// Family mode aggregates one recorded Service name across versions in
/// every scan, whatever the SQL says: an unfiltered count sees both
/// `checkout` versions and no `search` span, SQL naming `search` sees
/// nothing, Open in Query's single execution reports the same family
/// population, and the family dashboard's saved empty layout stays empty.
/// A family run needs a Service name and Card read on the whole family:
/// an exact-version reader gains no family data.
///
/// # Panics
/// Panics when seeding or a route fails, or a count differs.
#[tokio::test(flavor = "multi_thread")]
async fn family_mode_aggregates_one_service_name_across_versions() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let (_, alice) = user(&server, "fm-alice", &["editor"]).await;
    let uid = write_service_spans(&server, &alice, ("checkout", "1.0.0"), &[2]).await;
    write_service_spans(&server, &alice, ("checkout", "2.0.0"), &[2, 1]).await;
    write_service_spans(&server, &alice, ("search", "1.0.0"), &[2]).await;
    let count = "SELECT count(*) AS n FROM bifrost.traces.spans";
    let panel = |id: &str, sql: &str| {
        json!({
            "id": id,
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "chart": {"inline": {"visualization": {"type": "stat", "y": "n"}, "query": {"inline": {"sql": sql, "parameters": []}}}}
        })
    };
    let family_run = |selections: Value| {
        json!({
            "definition": {"default_range": {"last": "1h"}, "panels": [
                panel("all", count),
                panel("other", &format!("{count} WHERE service_name = 'search'")),
            ]},
            "selections": selections,
            "family": true
        })
    };
    let selected = json!({"range": {"last": "1h"}, "service": "checkout"});
    let (status, everything) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/execute",
        Some(json!({
            "target": {"definition": {"kind": "query", "spec": {"sql": "SELECT service_name, service_version, count(*) AS n FROM bifrost.traces.spans GROUP BY 1, 2 ORDER BY 1, 2", "parameters": []}}},
            "selections": {"range": {"last": "1h"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{everything}");
    assert_eq!(
        everything["outcome"]["result"]["rows"],
        json!([
            ["checkout", "1.0.0", 1],
            ["checkout", "2.0.0", 2],
            ["search", "1.0.0", 1]
        ]),
        "{everything}"
    );
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(family_run(selected.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let counted: Vec<&Value> = run["panels"]
        .as_array()
        .expect("panels")
        .iter()
        .map(|panel| &panel["outcome"]["result"]["rows"][0][0])
        .collect();
    assert_eq!(counted, [&json!(3), &json!(0)], "{run}");
    assert_eq!(
        run["panels"][0]["executed"]["population"],
        json!({"mode": "family", "service_name": "checkout"})
    );
    assert!(run["family"].is_null(), "no family dashboard yet: {run}");

    let (status, opened) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/execute",
        Some(json!({
            "target": {"definition": {"kind": "query", "spec": {"sql": count, "parameters": []}}},
            "selections": selected,
            "family": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{opened}");
    assert_eq!(
        opened["outcome"]["result"]["rows"][0][0],
        json!(3),
        "{opened}"
    );
    assert_eq!(opened["executed"]["population"]["mode"], "family");

    let (status, saved) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/assets",
        Some(json!({
            "title": "checkout charts",
            "definition": empty_dashboard(),
            "association": {"service_family": {"name": "checkout"}}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(family_run(selected.clone())),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(
        run["family"]["asset"]["summary"]["id"],
        saved["summary"]["id"]
    );
    assert_eq!(
        run["family"]["panels"],
        json!([]),
        "saved empty stays empty"
    );

    let (status, unnamed) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(family_run(json!({"range": {"last": "1h"}}))),
    )
    .await;
    assert_eq!(
        (status, unnamed["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("WYRD_SPEC_400_VALIDATION")),
        "{unnamed}"
    );
    let (status, both) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(family_run(json!({
            "range": {"last": "1h"},
            "service": "checkout",
            "scope": {"service_uid": uid}
        }))),
    )
    .await;
    assert_eq!(
        (
            status,
            both["code"].as_str(),
            both["details"]["field"].as_str()
        ),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_SPEC_400_VALIDATION"),
            Some("family")
        ),
        "family and an exact scope together are refused: {both}"
    );

    let reference: wyrd_spec::reference::CardRef = serde_json::from_value(
        json!({"kind": "Service", "name": "checkout", "version": "1.0.0", "uid": uid}),
    )
    .expect("reference");
    let uid = wyrd_spec::ids::CardUid::new(uid.as_str().expect("uid")).expect("uid");
    server
        .seed_role(
            "checkout_v1_reader",
            &[wyrd_spec::auth::Permission {
                resource: wyrd_spec::auth::Resource::Cards,
                action: wyrd_spec::auth::Action::Read,
                scope: wyrd_spec::auth::PermissionScope::Card(
                    wyrd_spec::auth::CardPermissionScope::exact(&reference, uid),
                ),
            }],
        )
        .await
        .expect("role seeds");
    server
        .seed_role(
            "span_reader",
            &[wyrd_spec::auth::Permission::bifrost_query_read()],
        )
        .await
        .expect("role seeds");
    let (_, reader) = user(&server, "fm-reader", &["checkout_v1_reader", "span_reader"]).await;
    let (status, refused) = send(
        &server,
        &reader,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(family_run(selected)),
    )
    .await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_REGISTRY_404_CARD_NOT_FOUND")
        ),
        "an exact-version reader gains no family read: {refused}"
    );
}

/// A family Query run that its caller abandons stops on the server, and one
/// nobody abandons ends by its deadline: the self cross join of a family's
/// six spans fourteen times never finishes, so the running list proves both.
///
/// # Panics
/// Panics when seeding or a route fails, the abandoned run stays listed, or
/// the unattended run outlives its deadline.
#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_or_overdue_family_run_stops_on_the_server() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let (_, alice) = user(&server, "fc-alice", &["admin"]).await;
    write_service_spans(&server, &alice, ("checkout", "1.0.0"), &[2, 5, 1]).await;
    write_service_spans(&server, &alice, ("checkout", "2.0.0"), &[2, 5, 1]).await;
    let joined = (0..14)
        .map(|at| format!("bifrost.traces.spans s{at}"))
        .collect::<Vec<_>>()
        .join(", ");
    let run = json!({
        "target": {"definition": {"kind": "query", "spec": {"sql": format!("SELECT count(*) AS n FROM {joined}"), "parameters": []}}},
        "selections": {"range": {"last": "1h"}, "service": "checkout"},
        "family": true
    });
    let running = || async {
        let (status, listed) = send(&server, &alice, Method::GET, "/query/running", None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        listed["queries"].as_array().expect("queries").len()
    };

    // Abandoned: the request future is dropped a second into the join, so
    // the run is computing rather than waiting on admission or a scan.
    let abandoned = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/execute",
        Some(run.clone()),
    );
    tokio::select! {
        _ = abandoned => panic!("the cross join answered"),
        () = async {
            while running().await == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        } => {}
    }
    let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while running().await > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(stopped.is_ok(), "the abandoned family run is still running");

    // Overdue: the run ends by its 30 s deadlines, never later. The edge's
    // request timeout and the read deadline are both 30 s; whichever ends
    // it, no result arrives.
    let answered = tokio::time::timeout(
        std::time::Duration::from_secs(40),
        send(
            &server,
            &alice,
            Method::POST,
            "/analytics/execute",
            Some(run),
        ),
    )
    .await;
    let (status, body) = answered.expect("the family run outlived its deadline");
    assert!(
        status == StatusCode::GATEWAY_TIMEOUT || body["outcome"]["state"] == "failed",
        "{status} {body}"
    );
    assert_eq!(running().await, 0, "the overdue run is still running");
}

/// Run the built-in Home starters over `range`.
///
/// # Panics
/// Panics when the route refuses them.
async fn run_starters(server: &WyrdTestServer, jwt: &str, range: &Value) -> Value {
    let (status, run) = send(
        server,
        jwt,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(json!({"preset": "home_starters", "selections": {"range": range}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    run
}

/// Home counts an execution when it completed, once, by the result its
/// lineage selected. One accepted three hours ago that completed inside the
/// last hour counts, although its input lies outside the range. A queued one
/// judged twice inside the range counts only as the verdict its checkpoint
/// selected. One completed before the range, and a queued result no
/// checkpoint selected, never count.
///
/// # Panics
/// Panics when seeding or the route fails, or a count differs.
#[tokio::test(flavor = "multi_thread")]
async fn home_outcomes_count_each_execution_by_its_winning_result() {
    use std::sync::{Arc, Mutex};

    use wyrd_server_outbox::Checkpoint;
    use wyrd_server_outbox::scribe_outbox::ScribeWrite;
    use wyrd_server_verification::inputs::{GroupSelector, SelectionRange};
    use wyrd_server_verification::results::{InputRecord, ResultPayloadBuilder, ResultRun};
    use wyrd_server_verification::state::revision_batch;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::ids::{ExecutionId, VerificationResultId};
    use wyrd_spec::verification::execution::ExecutedOutcome;

    let server = start().await;
    let (_, alice) = user(&server, "ho-alice", &["admin"]).await;
    let fixture = wyrd_testing::verification::VerificationFixture::provision(
        server.state(),
        server.data_tenant_id(),
    )
    .await
    .expect("fixture provisions");
    let (card, _) = fixture.service("home-outcomes").await.expect("service");
    let verifier = fixture
        .drift_verifier("home-outcomes")
        .await
        .expect("verifier");

    let builder = |execution_id: ExecutionId, at: DateTime<Utc>| {
        ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                verifier_version: "1.0.0",
                card_uid: &card,
                subject: None,
                owner_card_uid: None,
                group_id: None,
                deployment_environment: None,
                binding_id: None,
                trigger: None,
                window: None,
            },
            &verifier,
            at,
            at,
        )
    };
    let stage = |write: ScribeWrite| {
        assert!(
            server
                .state()
                .bifrost
                .scribe_outbox()
                .stage(server.data_tenant_id(), write),
            "the outbox accepts the row"
        );
    };
    let accept = |execution_id, at, record: InputRecord<'_>| {
        stage(ScribeWrite::ExecutionInputs {
            row: builder(execution_id, at)
                .inputs(record)
                .expect("input row builds"),
            attribution: Attribution::unresolved(),
            queued: None,
        });
    };
    let judge = |execution_id, at, verdict: VerificationVerdict| {
        let result_id = VerificationResultId::new_v7();
        stage(ScribeWrite::Result {
            payload: builder(execution_id, at)
                .build_as(
                    result_id,
                    &ExecutedOutcome {
                        verdict,
                        requirements: Vec::new(),
                        steps: Vec::new(),
                        evidence: BTreeMap::new(),
                    },
                )
                .expect("result payload builds"),
            attribution: Attribution::unresolved(),
            acked: Mutex::new(None),
        });
        result_id
    };

    let now = Utc::now();
    let ago = |minutes: i64| now - Duration::minutes(minutes);
    let direct = BTreeMap::new();
    let queued = GroupSelector {
        range: SelectionRange {
            start: ago(60),
            end: ago(30),
        },
        slots: BTreeMap::new(),
    };

    // Accepted before the range and completed inside it.
    let carried = ExecutionId::new_v7();
    accept(carried, ago(180), InputRecord::Direct(&direct));
    judge(carried, ago(40), Failed);
    // Judged twice inside the range; the checkpoint selected the later one.
    let retried = ExecutionId::new_v7();
    accept(retried, ago(30), InputRecord::Group(&queued));
    judge(retried, ago(20), Failed);
    let winner = judge(retried, ago(10), Passed);
    let selected = builder(retried, ago(10))
        .checkpoint(1, true, &json!({"terminal": {"result_id": winner}}))
        .expect("checkpoint row builds");
    stage(ScribeWrite::ExecutionState {
        batch: revision_batch(retried, 1),
        checkpoint: Arc::new(Checkpoint::from_prepared(retried, selected.row)),
        attribution: Attribution::unresolved(),
        acked: Mutex::new(None),
    });
    // Completed before the range.
    let earlier = ExecutionId::new_v7();
    accept(earlier, ago(180), InputRecord::Direct(&direct));
    judge(earlier, ago(120), Passed);
    // Judged inside the range, but never selected.
    let unselected = ExecutionId::new_v7();
    accept(unselected, ago(30), InputRecord::Group(&queued));
    judge(unselected, ago(15), Passed);
    server.flush_bifrost().await.expect("flush");

    let run = run_starters(&server, &alice, &json!({"from": ago(60), "to": now})).await;
    let panels = run["panels"].as_array().expect("panels");
    assert_eq!(
        panels
            .iter()
            .map(|panel| panel["id"].as_str().expect("panel id"))
            .collect::<Vec<_>>(),
        ["operations", "outcomes"]
    );
    let outcomes = &panels[1]["outcome"];
    assert_eq!(outcomes["state"], "populated", "{run}");
    let counted: Vec<(&Value, &Value)> = outcomes["result"]["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| (&row[1], &row[2]))
        .collect();
    assert_eq!(
        counted,
        [(&json!("failed"), &json!(1)), (&json!("passed"), &json!(1))],
        "one carried failure, then one winning pass: {outcomes}"
    );
}

/// An isolated Home: a store that selects progress and publishes lifecycles,
/// and the Cards whose executions a test publishes.
struct PublishedHome {
    /// The server, whose database selects progress.
    server: WyrdTestServer,
    /// A caller who may read everything.
    admin: String,
    /// The tenant's seeded state.
    fixture: VerificationFixture,
    /// The Service verified.
    card: CardUid,
    /// The Verifier judging it.
    verifier: CardUid,
    /// The start of the UTC day two days ago, so whatever a test places around
    /// it has already happened.
    midnight: DateTime<Utc>,
}

impl PublishedHome {
    /// Start an empty one.
    ///
    /// # Panics
    /// Panics when the server, a table or a fixture is not provisioned.
    async fn start() -> Self {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_selected_progress_for_test()
                .start_bound(),
        )
        .await
        .expect("bound test server starts");
        assert!(server.state().postgres.wyrd().selects_progress());
        for (namespace, table) in [
            ("traces", "spans"),
            ("verification", "execution_history"),
            ("verification", "executions"),
        ] {
            server
                .ensure_builtin_table_for_test(server.data_tenant_id(), namespace, table)
                .await
                .expect("the table exists");
        }
        let (_, admin) = user(&server, "ph-admin", &["admin"]).await;
        let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("fixture provisions");
        let (card, _) = fixture.service("published-home").await.expect("service");
        let verifier = fixture
            .drift_verifier("published-home")
            .await
            .expect("verifier");
        let today = Utc::now().date_naive().and_time(chrono::NaiveTime::MIN);
        Self {
            server,
            admin,
            fixture,
            card,
            verifier,
            midnight: today.and_utc() - Duration::days(2),
        }
    }

    /// One execution admitted and ended so many minutes after midnight, judged
    /// `verdict`.
    fn execution(
        &self,
        (admitted, ended): (i64, i64),
        verdict: VerificationVerdict,
    ) -> PublishedLifecycle<'_> {
        let at = |minutes| self.midnight + Duration::minutes(minutes);
        PublishedLifecycle::new(
            &self.fixture,
            (&self.card, &self.verifier),
            None,
            at(admitted),
            Some((at(ended), verdict, 1.0)),
        )
    }

    /// Home's outcome counts over the day after midnight, by verdict, summed
    /// over its buckets.
    ///
    /// # Panics
    /// Panics when the run is refused or the panel fails.
    async fn outcomes(&self) -> BTreeMap<String, i64> {
        let day = json!({"from": self.midnight, "to": self.midnight + Duration::days(1)});
        let run = run_starters(&self.server, &self.admin, &day).await;
        let panel = &run["panels"][1];
        assert_eq!(panel["id"], "outcomes", "{run}");
        assert_eq!(panel["outcome"]["state"], "populated", "{run}");
        let mut counts = BTreeMap::new();
        for row in panel["outcome"]["result"]["rows"].as_array().expect("rows") {
            let verdict = row[1].as_str().expect("a verdict").to_owned();
            *counts.entry(verdict).or_default() += row[2].as_i64().expect("a count");
        }
        counts
    }
}

/// Over published lifecycles Home counts an execution on the day it finished,
/// once. One admitted before midnight that finished after it counts, however
/// late its versions arrive; one admitted on the day that finished the next
/// does not, nor does one cancelled on it, which was never judged. A repeated
/// ending, and an earlier version arriving after it, count nothing more.
///
/// # Panics
/// Panics when a count differs after either delivery.
#[tokio::test(flavor = "multi_thread")]
async fn home_counts_a_published_execution_on_the_day_it_finished() {
    let home = PublishedHome::start().await;
    let crossed_in = home.execution((-5, 5), Failed);
    let within = home.execution((60, 61), Passed);
    let crossed_out = home.execution((24 * 60 - 5, 24 * 60 + 5), Passed);
    let before = home.execution((-60, -50), Passed);
    let cancelled = PublishedLifecycle::new(
        &home.fixture,
        (&home.card, &home.verifier),
        None,
        home.midnight + Duration::hours(2),
        None,
    );
    let all = [&crossed_out, &within, &before, &crossed_in];
    for execution in all.into_iter().chain([&cancelled]) {
        execution.store_history().await;
    }

    // The one admitted before the day is still running when the others end.
    for execution in &all[..3] {
        execution.publish(PublishedLifecycle::ENDED);
    }
    crossed_in.publish(PublishedLifecycle::RUNNING);
    cancelled.publish(PublishedLifecycle::ENDED);
    home.server.flush_bifrost().await.expect("flush");
    let passed = ("passed".to_owned(), 1);
    assert_eq!(home.outcomes().await, BTreeMap::from([passed.clone()]));

    for _ in 0..2 {
        for execution in all {
            execution.publish(PublishedLifecycle::ENDED);
            execution.publish(PublishedLifecycle::RUNNING);
        }
        home.server.flush_bifrost().await.expect("flush");
        assert_eq!(
            home.outcomes().await,
            BTreeMap::from([("failed".to_owned(), 1), passed.clone()]),
        );
    }
    home.server.shutdown().await.expect("the server stops");
}

/// Each of Home's two starters is one Bifrost statement over published
/// lifecycles, and neither reads PostgreSQL, at one execution and at fifty. A
/// page of saved assets, which PostgreSQL holds, shows that the capture sees
/// such a read.
///
/// # Panics
/// Panics when a count or a cost differs.
#[tokio::test(flavor = "multi_thread")]
async fn home_costs_the_same_at_one_published_execution_and_at_fifty() {
    let capture = StatementLog::install();
    let home = PublishedHome::start().await;
    let assets = send(
        &home.server,
        &home.admin,
        Method::GET,
        "/analytics/assets",
        None,
    );
    let ((status, assets), control) = StatementLog::capture(assets).await;
    assert_eq!(status, StatusCode::OK, "{assets}");
    assert!(control.reads() > 0, "the capture sees a read");

    let mut stored = 0;
    for size in [1, 50] {
        for minute in stored..size {
            let execution = home.execution((minute - 5, minute + 5), Passed);
            execution.store_history().await;
            execution.publish(PublishedLifecycle::ENDED);
        }
        stored = size;
        home.server.flush_bifrost().await.expect("flush");
        // A publication is announced after its flush returns and drops the
        // cut, so the first reads after one may look it up.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let _ = capture.take_submissions();
            let (counts, log) = StatementLog::capture(home.outcomes()).await;
            assert_eq!(counts, BTreeMap::from([("passed".to_owned(), size)]));
            assert_eq!(capture.take_submissions(), 2, "one for each starter");
            if log.0.is_empty() {
                break;
            }
            let late = tokio::time::Instant::now() >= deadline;
            assert!(!late, "at {size} Home still reads: {:?}", log.0);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    home.server.shutdown().await.expect("the server stops");
}

/// A preset runs alone: with a further definition, a Service family, an exact
/// scope or its own definition it is refused, naming the field at fault, and
/// so is a request naming neither. None of them reads anything.
///
/// # Panics
/// Panics when a combination is accepted, misnamed or read.
#[tokio::test(flavor = "current_thread")]
async fn a_preset_refuses_every_other_selection_of_what_runs() {
    let server = start().await;
    let (_, alice) = user(&server, "pr-alice", &["editor"]).await;
    let board = empty_dashboard()["spec"].clone();
    let reads_before = server.bifrost_read_decision_count().await.expect("reads");
    for (body, field) in [
        (
            json!({"preset": "home_starters", "batches": [board]}),
            "batches",
        ),
        (
            json!({"preset": "home_starters", "family": true, "selections": {"service": "checkout"}}),
            "family",
        ),
        (
            json!({"preset": "home_starters", "selections": {"scope": {"service_uid": Uuid::now_v7()}}}),
            "selections.scope",
        ),
        (
            json!({"preset": "home_starters", "definition": board}),
            "preset",
        ),
        (
            json!({"preset": {"service": {"service_uid": Uuid::now_v7()}}, "family": true}),
            "family",
        ),
        (
            json!({"preset": {"service": {"service_uid": Uuid::now_v7()}}, "selections": {"service": "checkout"}}),
            "selections.service",
        ),
        (json!({}), "definition"),
    ] {
        let (status, refused) = send(
            &server,
            &alice,
            Method::POST,
            "/analytics/dashboards/execute",
            Some(body.clone()),
        )
        .await;
        assert_eq!(
            (
                status,
                refused["code"].as_str(),
                refused["details"]["field"].as_str()
            ),
            (
                StatusCode::BAD_REQUEST,
                Some("WYRD_SPEC_400_VALIDATION"),
                Some(field)
            ),
            "{body}: {refused}"
        );
    }
    assert_eq!(
        server.bifrost_read_decision_count().await.expect("reads"),
        reads_before,
        "a refused execution reads nothing"
    );
}

/// A saved chart that does not exist, or has no such revision, fails only the
/// panels pinning it: the panels around them still draw their data.
///
/// # Panics
/// Panics when a missing pin spreads, or is not reported as missing.
#[tokio::test(flavor = "current_thread")]
async fn a_missing_chart_pin_fails_only_its_own_panel() {
    let server = start().await;
    let (_, alice) = user(&server, "mp-alice", &["editor"]).await;
    let good = created(
        &server,
        &alice,
        "good",
        chart(json!({"inline": query(SPANS)["spec"]}), "n"),
    )
    .await;
    let missing = Uuid::now_v7().to_string();
    let board = dashboard(&[(&good, 1), (&missing, 1), (&good, 99), (&good, 1)]);
    let (status, run) = send(
        &server,
        &alice,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(json!({"definition": board["spec"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let outcomes: Vec<(&Value, &Value)> = run["panels"]
        .as_array()
        .expect("panels")
        .iter()
        .map(|panel| {
            (
                &panel["outcome"]["state"],
                &panel["outcome"]["problem"]["code"],
            )
        })
        .collect();
    let drawn = (&json!("populated"), &Value::Null);
    let absent = (
        &json!("denied"),
        &json!("WYRD_ANALYTICS_404_ASSET_NOT_FOUND"),
    );
    assert_eq!(outcomes, [drawn, absent, absent, drawn], "{run}");
    for index in [0, 3] {
        assert_eq!(
            run["panels"][index]["outcome"]["result"]["rows"][0][1], 7,
            "{run}"
        );
    }
}

/// Home Services keeps its ranking when only the trend read fails: the same
/// Services and buckets return with the trend's own problem. When the ranking
/// itself fails there is nothing to keep, and the request fails.
///
/// The stream fault hits whichever query opens next, so a passive capture
/// marks the ranking read, and the fault is armed once that read claims it.
///
/// # Panics
/// Panics when a failed trend loses the ranking or goes unreported.
#[tokio::test(flavor = "multi_thread")]
async fn home_services_keep_their_ranking_when_only_trends_fail() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let (_, alice) = user(&server, "hs-alice", &["editor"]).await;
    write_service_spans(&server, &alice, ("checkout", "1.0.0"), &[2, 2, 5]).await;
    let now = chrono::Utc::now();
    let ranked = || {
        send(
            &server,
            &alice,
            Method::POST,
            "/analytics/home/services",
            Some(json!({"from": now - chrono::Duration::minutes(10), "to": now})),
        )
    };

    let (status, healthy) = ranked().await;
    assert_eq!(status, StatusCode::OK, "{healthy}");
    assert_eq!(healthy["services"][0]["service_name"], "checkout");
    assert_eq!(healthy["services"][0]["operations"], 3);
    assert!(healthy["trends_problem"].is_null(), "{healthy}");
    let counts = healthy["trends"][0]["counts"].as_array().expect("counts");
    assert_eq!(counts.iter().filter_map(Value::as_u64).sum::<u64>(), 3);
    assert_eq!(
        Some(counts.len()),
        healthy["bucket_starts"].as_array().map(Vec::len)
    );

    let ranking = server.capture_next_query_resource_probe();
    let fail_the_trend = async {
        // The controller holds the other reference until a read claims it.
        while std::sync::Arc::strong_count(&ranking) > 1 {
            tokio::task::yield_now().await;
        }
        server.fail_next_query_after_schema();
    };
    let ((status, partial), ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(ranked(), fail_the_trend)
    })
    .await
    .expect("the ranking read starts");
    assert_eq!(status, StatusCode::OK, "{partial}");
    assert_eq!(partial["services"], healthy["services"], "{partial}");
    assert_eq!(partial["bucket_starts"], healthy["bucket_starts"]);
    assert_eq!(partial["trends"], json!([]), "{partial}");
    assert_eq!(
        partial["trends_problem"]["code"], "WYRD_VALA_502_QUERY_STREAM_INCOMPLETE",
        "{partial}"
    );

    server.fail_next_query_after_schema();
    let (status, failed) = ranked().await;
    assert_eq!(
        (status, failed["code"].as_str()),
        (
            StatusCode::BAD_GATEWAY,
            Some("WYRD_VALA_502_QUERY_STREAM_INCOMPLETE")
        ),
        "{failed}"
    );
}
