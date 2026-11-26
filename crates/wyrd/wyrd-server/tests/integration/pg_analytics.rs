//! Saved analytics through the authenticated HTTP surface.
//!
//! Drives `/v1/analytics/*` against the in-process server and the
//! repository-managed Postgres: queries, charts and dashboards saved as
//! immutable pinned revisions, optimistic concurrency, explicit sharing that
//! never publishes a private dependency, archive and maintainer recovery, and
//! execution as the viewer with per-panel outcomes.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer, WyrdTestServerBuilder};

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
        "/v1/analytics/assets",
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
    let (_, listed) = send(&server, &alice, Method::GET, "/v1/analytics/assets", None).await;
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
        &format!("/v1/analytics/assets/{q}"),
        Some(update(1)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["revision"], 2);
    let (status, stale) = send(
        &server,
        &alice,
        Method::PUT,
        &format!("/v1/analytics/assets/{q}"),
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
        &format!("/v1/analytics/assets/{q}/revisions/1"),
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
        &format!("/v1/analytics/assets/{q}/revisions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(revisions["revisions"].as_array().map(Vec::len), Some(2));
    let (_, reopened) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/v1/analytics/assets/{c}"),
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
        &format!("/v1/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(board["definition"]["spec"]["panels"][1]["layout"]["y"], 4);
    let (_, references) = send(
        &replica,
        &alice,
        Method::GET,
        &format!("/v1/analytics/assets/{q}/references"),
        None,
    )
    .await;
    assert_eq!(references["references"][0]["pinned"]["revision"], 1);
    assert_eq!(references["hidden"], 0);

    let (status, listed) = send(
        &server,
        &alice,
        Method::GET,
        "/v1/analytics/assets?kind=query",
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
        &format!("/v1/analytics/assets/{c}/copy"),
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
        &format!("/v1/analytics/assets/{d}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let grant = |include: bool| json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": include});
    let access = format!("/v1/analytics/assets/{d}/access");
    let (status, refused) = send(&server, &alice, Method::POST, &access, Some(grant(false))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY");
    assert_eq!(refused["details"]["dependencies"], json!([c]));
    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/v1/analytics/assets/{d}"),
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
        &format!("/v1/analytics/assets/{d}"),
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
        &format!("/v1/analytics/assets/{d}"),
        Some(json!({"base_revision": 1, "title": "mine", "definition": dashboard(&[(&c, 1)])})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(edit["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    let (status, run) = send(
        &server,
        &bob_jwt,
        Method::POST,
        &format!("/v1/analytics/dashboards/{d}/execute"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["panels"][0]["outcome"]["state"], "populated", "{run}");

    let (status, eve_read) = send(
        &server,
        &eve,
        Method::GET,
        &format!("/v1/analytics/assets/{d}"),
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
        &format!("/v1/analytics/assets/{d}"),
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
        &format!("/v1/analytics/assets/{c2}"),
        Some(json!({"base_revision": 1, "title": "c2", "definition": chart(json!({"saved": {"id": q2, "revision": 1}}), "n")})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    for asset in [&q2, &c2] {
        let (status, body) = send(
            &server,
            &alice,
            Method::POST,
            &format!("/v1/analytics/assets/{asset}/access"),
            Some(grant(false)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let d2 = created(&server, &alice, "d2", dashboard(&[(&c2, 1), (&c2, 2)])).await;
    let access = format!("/v1/analytics/assets/{d2}/access");
    let (status, refused) = send(&server, &alice, Method::POST, &access, Some(grant(false))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["details"]["dependencies"], json!([q1]));
    let (status, shared) = send(&server, &alice, Method::POST, &access, Some(grant(true))).await;
    assert_eq!(status, StatusCode::OK, "{shared}");
    let (status, _) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/v1/analytics/assets/{q1}"),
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
        &format!("/v1/analytics/assets/{q}/archive"),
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
        "/v1/analytics/execute",
        Some(json!({"target": {"asset": {"id": c, "revision": 1}}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["outcome"]["state"], "populated", "{run}");

    let (status, shared) = send(
        &server,
        &alice,
        Method::POST,
        &format!("/v1/analytics/assets/{c}/access"),
        Some(json!({"subject": {"principal": {"id": bob, "kind": "user"}}, "level": "read", "include_dependencies": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{shared}");

    let (status, revoked) = send(
        &server,
        &admin,
        Method::POST,
        &format!("/v1/principals/{alice_id}/revoke"),
        Some(json!({"principal_kind": "user", "reason": "left the team"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    let (status, kept) = send(
        &server,
        &bob_jwt,
        Method::POST,
        "/v1/analytics/execute",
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
        &format!("/v1/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{orphan}");
    assert_eq!(orphan["summary"]["maintainer"], alice_id.to_string());
    let (status, unpublished) = send(
        &server,
        &dave,
        Method::GET,
        &format!("/v1/analytics/assets/{c}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unpublished}");

    let (status, recovered) = send(
        &server,
        &carol_jwt,
        Method::PUT,
        &format!("/v1/analytics/assets/{c}/maintainer"),
        Some(json!({"maintainer": carol})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{recovered}");
    assert_eq!(recovered["maintainer"], carol.to_string());
    let (status, denied) = send(
        &server,
        &carol_jwt,
        Method::POST,
        "/v1/analytics/execute",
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
        &format!("/v1/analytics/assets/{c}"),
        Some(json!({"base_revision": 1, "title": "renamed", "definition": chart(json!({"saved": {"id": q, "revision": 1}}), "n")})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (_, unchanged) = send(
        &server,
        &bob_jwt,
        Method::GET,
        &format!("/v1/analytics/assets/{c}"),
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
        &format!("/v1/analytics/assets/{c}/archive"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let put = |base: u64, definition: Value| {
        Some(json!({"base_revision": base, "title": "d", "definition": definition}))
    };
    let path = format!("/v1/analytics/assets/{d}");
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

    let execute = format!("/v1/analytics/dashboards/{d}/execute");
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
        &format!("/v1/analytics/assets/{drifted}"),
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
        &format!("/v1/analytics/assets/{d}"),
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
        "/v1/analytics/dashboards/execute",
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
    let (_, listed) = send(&server, &alice, Method::GET, "/v1/analytics/assets", None).await;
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
        "/v1/analytics/dashboards/execute",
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
        "/v1/analytics/assets",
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
        "/v1/analytics/assets",
        Some(family(SPANS)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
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
    let statements = StatementCapture::installed(&["analytics.asset.query"]);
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
        &format!("/v1/analytics/assets/{q}"),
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
                &format!("/v1/analytics/assets/{id}/query"),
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
    let foreign = created(&server, &carol, "foreign", query(foreign_sql)).await;
    let (status, own_tenant) = open(carol.clone(), foreign.clone()).await;
    assert_eq!(status, StatusCode::OK, "{own_tenant}");
    for (jwt, id) in [(alice.clone(), foreign.clone()), (carol, pinned.clone())] {
        let (status, refused) = open(jwt, id.clone()).await;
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
        &format!("/v1/analytics/assets/{pinned}/access"),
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
        &format!("/v1/analytics/assets/{q}/access"),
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
        &format!("/v1/analytics/assets/{q}/access/{binding}"),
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
