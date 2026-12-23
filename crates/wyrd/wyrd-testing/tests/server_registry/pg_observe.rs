//! Observe, Trace detail, Home Services, Home Starters, and Short Links
//! journeys through the authenticated HTTP surface.

use std::collections::{BTreeMap, BTreeSet};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_spec::short_link::DEFAULT_SHORT_LINK_TTL_SECS;
use wyrd_sql::queries::short_links::reap_expired_short_links;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

/// Handler spans whose statements and Oracle submissions the tests measure.
const HANDLERS: &[&str] = &[
    "create_short_link",
    "get_short_link",
    "overview_section",
    "search_logs",
    "search_traces",
    "search_spans",
    "traces_summary",
    "facet_values",
    "attribute_keys",
    "metric_names",
    "metric_points",
    "metric_series",
];

/// Send one tenant-scoped HTTP JSON request to the in-process router.
///
/// # Panics
/// Panics when the router does not answer with JSON or an empty body.
async fn send(
    server: &WyrdTestServer,
    tenant_slug: &str,
    jwt: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let uri = format!("/v1/tenants/{tenant_slug}{path}");
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-wyrd-access-token", format!("Bearer {jwt}"));
    let body = match body {
        Some(v) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = server
        .oneshot(req.body(body).expect("valid request"))
        .await
        .expect("router answers");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "non-json response ({status}): {e}: {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, json)
}

/// Bearer of a new user holding `roles`.
///
/// # Panics
/// Panics when the user does not bootstrap.
async fn jwt_for(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(name, roles)
        .await
        .expect("bootstrap user")
    else {
        panic!("expected user bootstrap");
    };
    jwt
}

/// Short links enforce closed typed target contracts, pinned asset revision
/// reauthorization, default fixed expiry, 1-statement SQLx budgets, forced RLS
/// without duplicate tenant predicate, tenant-leading cleanup index plan,
/// immediate expiry before cleanup, and concurrent reaping. A malformed target,
/// or a saved asset linked as the wrong kind, is refused before anything is
/// stored.
///
/// # Panics
/// Panics if any contract, RLS, index plan, expiry, budget, reaper, or
/// authorization invariant breaks.
#[tokio::test(flavor = "multi_thread")]
async fn short_links_enforce_rls_expiry_reaper_and_reauthorization() {
    let capture = StatementCapture::installed(HANDLERS);
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant_slug = server.pg_fixture().tenant_slug().to_owned();
    let admin = jwt_for(&server, "sl-admin", &["admin"]).await;

    server
        .seed_role("cards_only_sl", &[Permission::card_read()])
        .await
        .expect("seed role");
    let cards_only = jwt_for(&server, "sl-cards-only", &["cards_only_sl"]).await;

    // Seed a second tenant to verify forced RLS & cross-tenant refusal.
    let other_slug = format!("sl-other-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let other_tenant = server
        .seed_tenant(&other_slug)
        .await
        .expect("second tenant seeds");
    let Bootstrap::User {
        jwt: other_admin, ..
    } = server
        .bootstrap_user_in_tenant(other_tenant, "sl-other-admin", &["admin"])
        .await
        .expect("other admin bootstraps")
    else {
        panic!("expected user bootstrap");
    };

    let secret_filter = "service_name = 'secret-billing-filter-sentinel'";

    // 1. A target that is malformed, ambiguous, or names an asset of another
    // kind is refused before anything is stored.
    server
        .ensure_traces_spans_table_for_test(server.data_tenant_id())
        .await
        .expect("traces table provisions");
    let mut assets = Vec::new();
    for (title, definition) in [
        (
            "linked query",
            json!({ "kind": "query", "spec": {
                "sql": "SELECT count(*) AS n FROM bifrost.traces.spans",
                "parameters": []
            } }),
        ),
        (
            "linked dashboard",
            json!({ "kind": "dashboard", "spec": {
                "default_range": { "last": "6h" },
                "panels": []
            } }),
        ),
    ] {
        let (status, asset) = send(
            &server,
            &tenant_slug,
            &admin,
            Method::POST,
            "/analytics/assets",
            Some(json!({ "title": title, "definition": definition })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{asset}");
        assets.push(asset["summary"]["id"].clone());
    }
    let (query_id, dashboard_id) = (&assets[0], &assets[1]);
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    let from = "2026-01-01T00:00:00Z";
    let to = "2026-01-02T00:00:00Z";
    capture.take();
    for bad_payload in [
        json!({ "target": { "route_kind": "observe", "secret_token": "leak" } }),
        json!({ "target": { "route_kind": "dashboard", "dashboard_id": Uuid::new_v4() } }),
        json!({ "target": { "route_kind": "trace", "trace_id": "not-32-hex" } }),
        // Neither a draft nor a saved query, then both at once.
        json!({ "target": { "route_kind": "query" } }),
        json!({ "target": { "route_kind": "query", "sql": "SELECT 1" } }),
        json!({ "target": { "route_kind": "query", "source": "draft", "sql": "SELECT 1", "asset_id": query_id, "revision": 1 } }),
        json!({ "target": { "route_kind": "query", "source": "saved", "sql": "SELECT 1", "asset_id": query_id, "revision": 1 } }),
        json!({ "target": { "route_kind": "query", "source": "draft", "sql": "  " } }),
        json!({ "target": { "route_kind": "query", "source": "draft", "sql": "SELECT 1", "range": { "from": from } } }),
        json!({ "target": { "route_kind": "query", "source": "draft", "sql": "SELECT 1", "range": { "to": to } } }),
        json!({ "target": { "route_kind": "query", "source": "draft", "sql": "SELECT 1", "range": { "from": to, "to": from } } }),
        json!({ "target": { "route_kind": "query", "source": "saved", "asset_id": query_id } }),
        json!({ "target": { "route_kind": "query", "source": "saved", "asset_id": query_id, "revision": 0 } }),
        json!({ "target": { "route_kind": "dashboard", "dashboard_id": dashboard_id, "revision": 0 } }),
        // A real asset the caller can read, linked as the other kind.
        json!({ "target": { "route_kind": "query", "source": "saved", "asset_id": dashboard_id, "revision": 1 } }),
        json!({ "target": { "route_kind": "dashboard", "dashboard_id": query_id, "revision": 1 } }),
        json!({ "target": { "route_kind": "home", "dashboard_id": query_id, "revision": 1 } }),
        json!({ "target": { "route_kind": "home", "revision": 2 } }),
        json!({ "target": { "route_kind": "home", "dashboard_id": Uuid::new_v4() } }),
        json!({ "target": { "route_kind": "execution", "execution_id": Uuid::new_v4(), "invocation": { "step_id": "s1", "attempt": 0 } } }),
        json!({ "target": { "route_kind": "execution", "execution_id": Uuid::new_v4(), "publication": { "producer": { "step_id": "s1", "attempt": 1 }, "name": "report", "path": "../escape" } } }),
    ] {
        let (st, body) = send(
            &server,
            &tenant_slug,
            &admin,
            Method::POST,
            "/short-links",
            Some(bad_payload),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected 400 for malformed short link: {body}"
        );
    }
    let refused = capture.take();
    assert!(
        refused
            .iter()
            .all(|(_, sql)| !sql.contains("INSERT INTO wyrd.short_links")),
        "a refused target inserts nothing: {refused:?}"
    );
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.short_links")
        .fetch_one(&superuser)
        .await
        .expect("count links");
    assert_eq!(stored, 0, "a refused target stores nothing");

    // The same assets under their own kinds, and a draft, link and resolve
    // unchanged, so the refusals above came from their shape alone.
    for target in [
        json!({ "route_kind": "query", "source": "draft", "sql": "SELECT 1", "range": { "from": from, "to": to } }),
        json!({ "route_kind": "query", "source": "saved", "asset_id": query_id, "revision": 1 }),
        json!({ "route_kind": "dashboard", "dashboard_id": dashboard_id, "revision": 1 }),
    ] {
        let (status, link) = send(
            &server,
            &tenant_slug,
            &admin,
            Method::POST,
            "/short-links",
            Some(json!({ "target": target })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{link}");
        let id = link["link_id"].as_str().expect("link_id");
        let (status, resolved) = send(
            &server,
            &tenant_slug,
            &admin,
            Method::GET,
            &format!("/short-links/{id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resolved}");
        assert_eq!(resolved["target"], target);
    }

    // 1b. Lossless execution short-link round-trip preserves exact Producer, publication coordinates, finding, and cursors.
    let exec_link_id_uuid = Uuid::new_v4();
    let exec_res_id_uuid = Uuid::new_v4();
    let exec_target = json!({
        "route_kind": "execution",
        "execution_id": exec_link_id_uuid,
        "result_id": exec_res_id_uuid,
        "tab": "publications",
        "requirement": "req_a",
        "invocation": { "step_id": "emit", "item_index": 0, "iteration_index": 1, "attempt": 2 },
        "publication": {
            "producer": { "step_id": "emit", "item_index": 0, "iteration_index": 1, "attempt": 2 },
            "name": "report",
            "path": "nested/summary.txt"
        },
        "finding": "f-001",
        "slot": "turns",
        "group_offset": 50,
        "inv_cursor": "inv-cur-2",
        "pub_cursor": "pub-cur-2",
        "feedback_cursor": "fb-cur-2"
    });
    let (st_exec_sl, created_exec_sl) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/short-links",
        Some(json!({ "target": exec_target })),
    )
    .await;
    assert_eq!(st_exec_sl, StatusCode::CREATED, "{created_exec_sl}");
    let exec_sl_id = created_exec_sl["link_id"].as_str().expect("exec link_id");
    let (st_exec_res, resolved_exec_sl) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::GET,
        &format!("/short-links/{exec_sl_id}"),
        None,
    )
    .await;
    assert_eq!(st_exec_res, StatusCode::OK, "{resolved_exec_sl}");
    assert_eq!(resolved_exec_sl["target"], exec_target);

    // 2. Unauthorized caller cannot create an Observe short link.
    let (denied_create, _) = send(
        &server,
        &tenant_slug,
        &cards_only,
        Method::POST,
        "/short-links",
        Some(json!({
            "target": {
                "route_kind": "observe",
                "where_sql": secret_filter
            }
        })),
    )
    .await;
    assert_eq!(denied_create, StatusCode::FORBIDDEN);

    // 3. Authorized caller creates a short link (201) in 1 SQLx INSERT and gets default 30d TTL!
    capture.take();
    let (created_status, created) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/short-links",
        Some(json!({
            "target": {
                "route_kind": "observe",
                "tab": "logs",
                "where_sql": secret_filter,
                "services": ["billing"],
                "gen_ai_models": ["gpt-4o"]
            }
        })),
    )
    .await;
    let create_stmts: Vec<_> = capture
        .take()
        .into_iter()
        .filter(|(_, sql)| sql.trim() != "COMMIT")
        .collect();
    assert_eq!(created_status, StatusCode::CREATED, "{created}");
    assert_eq!(
        create_stmts.len(),
        1,
        "short_link.create must execute exactly 1 SQLx statement, got {create_stmts:?}"
    );
    let link_id = created["link_id"].as_str().expect("link_id").to_owned();
    let created_at =
        DateTime::parse_from_rfc3339(created["created_at"].as_str().expect("created_at"))
            .expect("parse created_at");
    let expires_at =
        DateTime::parse_from_rfc3339(created["expires_at"].as_str().expect("expires_at"))
            .expect("parse expires_at");
    assert_eq!(
        (expires_at - created_at).num_seconds(),
        DEFAULT_SHORT_LINK_TTL_SECS,
        "default short link TTL must match 30 days"
    );

    // 3b. Configured TTL override on `AnalyticsState` is honored end-to-end!
    server.state().analytics().set_short_link_ttl_secs(120);
    let (cfg_status, cfg_created) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/short-links",
        Some(json!({
            "target": {
                "route_kind": "verify",
                "verdicts": ["failed"]
            }
        })),
    )
    .await;
    server
        .state()
        .analytics()
        .set_short_link_ttl_secs(DEFAULT_SHORT_LINK_TTL_SECS);
    assert_eq!(cfg_status, StatusCode::CREATED, "{cfg_created}");
    let cfg_created_at =
        DateTime::parse_from_rfc3339(cfg_created["created_at"].as_str().expect("cfg created_at"))
            .expect("parse cfg created_at");
    let cfg_expires_at =
        DateTime::parse_from_rfc3339(cfg_created["expires_at"].as_str().expect("cfg expires_at"))
            .expect("parse cfg expires_at");
    assert_eq!(
        (cfg_expires_at - cfg_created_at).num_seconds(),
        120,
        "configured WYRD_SHORT_LINK_TTL_SECONDS override must govern expires_at"
    );

    // 4. Authorized caller resolves in 1 SQLx SELECT and gets exact typed target.
    capture.take();
    let (ok_status, resolved) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::GET,
        &format!("/short-links/{link_id}"),
        None,
    )
    .await;
    let resolve_stmts: Vec<_> = capture
        .take()
        .into_iter()
        .filter(|(_, sql)| sql.trim() != "COMMIT")
        .collect();
    assert_eq!(ok_status, StatusCode::OK, "{resolved}");
    assert_eq!(
        resolve_stmts.len(),
        1,
        "short_link.resolve must execute exactly 1 SQLx statement, got {resolve_stmts:?}"
    );
    assert_eq!(resolved["route_kind"], json!("observe"));
    assert_eq!(resolved["target"]["where_sql"], json!(secret_filter));
    assert_eq!(resolved["target"]["services"], json!(["billing"]));
    assert_eq!(resolved["target"]["gen_ai_models"], json!(["gpt-4o"]));

    // 5. Denied same-tenant caller gets 403 and NEVER sees literal filter text.
    let (denied_status, denied_body) = send(
        &server,
        &tenant_slug,
        &cards_only,
        Method::GET,
        &format!("/short-links/{link_id}"),
        None,
    )
    .await;
    assert_eq!(denied_status, StatusCode::FORBIDDEN, "{denied_body}");
    assert!(
        !denied_body.to_string().contains(secret_filter),
        "denied response must not disclose literal filter text: {denied_body}"
    );

    // 6. Other-tenant caller gets 404 (forced RLS alone — no duplicate tenant predicate in SQL!)
    // and zero filter disclosure.
    let (cross_status, cross_body) = send(
        &server,
        &other_slug,
        &other_admin,
        Method::GET,
        &format!("/short-links/{link_id}"),
        None,
    )
    .await;
    assert_eq!(cross_status, StatusCode::NOT_FOUND, "{cross_body}");
    assert!(!cross_body.to_string().contains(secret_filter));

    // 7. Verify forced RLS, exact approved index inventory (ONLY pkey + tenant-leading expiry),
    // and EXPLAIN plans for lookup AND tenant-leading LATERAL cleanup.
    let (rls_enabled, rls_forced): (bool, bool) = sqlx::query_as(
        "SELECT relrowsecurity, relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'wyrd' AND c.relname = 'short_links'",
    )
    .fetch_one(&superuser)
    .await
    .expect("check rls");
    assert!(
        rls_enabled && rls_forced,
        "wyrd.short_links must have forced RLS"
    );

    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT indexname FROM pg_indexes WHERE schemaname = 'wyrd' AND tablename = 'short_links' ORDER BY indexname",
    )
    .fetch_all(&superuser)
    .await
    .expect("list indexes");
    assert_eq!(
        indexes,
        vec![
            "idx_short_links_tenant_expiry".to_owned(),
            "short_links_pkey".to_owned()
        ],
        "wyrd.short_links must carry ONLY PK and tenant-leading expiry index"
    );

    let tenant_id = server.data_tenant_id().as_uuid();
    for i in 0..300_i32 {
        sqlx::query(
            "INSERT INTO wyrd.short_links (data_tenant_id, link_id, route_kind, target_state, created_by_principal_id, expires_at) \
             VALUES ($1, $2, 'verify', '{\"route_kind\":\"verify\"}'::jsonb, $3, statement_timestamp() + interval '30 days')",
        )
        .bind(tenant_id)
        .bind(format!("seed_link_{i:04}"))
        .bind(Uuid::new_v4())
        .execute(&superuser)
        .await
        .expect("seed link");
    }
    sqlx::query("ANALYZE wyrd.short_links")
        .execute(&superuser)
        .await
        .expect("analyze short_links");

    // EXPLAIN the EXACT production tenant-bound (`TenantConn`) lookup SQL from
    // `wyrd-sql/src/queries/short_links.rs::resolve_short_link` (NO superuser,
    // NO duplicate `data_tenant_id = $1` clause — forced RLS drives PK lookup,
    // with zero Seq Scan and zero Sort!).
    let mut tenant_conn = server
        .state()
        .postgres
        .wyrd()
        .tenant_conn(server.data_tenant_id())
        .await
        .expect("tenant conn for EXPLAIN");
    let lookup_plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT \
            data_tenant_id, \
            link_id, \
            route_kind, \
            target_state, \
            created_by_principal_id, \
            created_at, \
            expires_at \
         FROM wyrd.short_links \
         WHERE link_id = $1 \
           AND expires_at > statement_timestamp()",
    )
    .bind(&link_id)
    .fetch_all(&mut **tenant_conn.transaction())
    .await
    .expect("explain tenant lookup");
    tenant_conn.commit().await.expect("commit explain lookup");
    let lookup_plan_text = lookup_plan.join("\n");
    assert!(
        lookup_plan_text.contains("Index Scan using short_links_pkey")
            && !lookup_plan_text.contains("Seq Scan")
            && !lookup_plan_text.contains("Sort"),
        "expected pure PK index scan (no Seq Scan / Sort) on exact production resolve_short_link SQL, got:\n{lookup_plan_text}"
    );

    // EXPLAIN the EXACT production operator CTE DELETE from
    // `wyrd-sql/src/queries/short_links.rs::reap_expired_short_links` using
    // `DEFAULT_CLEANUP_BATCH_SIZE` (500), wrapped in a rolled-back transaction.
    let operator_pool = server
        .state()
        .postgres
        .operator_pool()
        .expect("operator pool");
    let mut op_tx = operator_pool.pool().begin().await.expect("op tx");
    let reap_plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN WITH expired AS ( \
             SELECT s.data_tenant_id, s.link_id \
             FROM platform.tenants t \
             CROSS JOIN LATERAL ( \
                 SELECT sl.data_tenant_id, sl.link_id \
                 FROM wyrd.short_links sl \
                 WHERE sl.data_tenant_id = t.data_tenant_id \
                   AND sl.expires_at <= statement_timestamp() \
                 ORDER BY sl.expires_at \
                 LIMIT $1 \
                 FOR UPDATE SKIP LOCKED \
             ) s \
             LIMIT $1 \
         ) \
         DELETE FROM wyrd.short_links target \
         USING expired \
         WHERE target.data_tenant_id = expired.data_tenant_id \
           AND target.link_id = expired.link_id",
    )
    .bind(wyrd_server_analytics::short_links::DEFAULT_CLEANUP_BATCH_SIZE)
    .fetch_all(&mut *op_tx)
    .await
    .expect("explain operator CTE DELETE reap");
    op_tx.rollback().await.expect("rollback explain delete");
    let reap_plan_text = reap_plan.join("\n");
    assert!(
        reap_plan_text.contains("Index Scan using idx_short_links_tenant_expiry")
            && !reap_plan_text.contains("Seq Scan on short_links")
            && !reap_plan_text.contains("Sort"),
        "expected tenant-leading expiry index scan (no Seq Scan on short_links / no Sort) on exact production reap_expired_short_links CTE, got:\n{reap_plan_text}"
    );

    // 8. Expire `link_id` in PostgreSQL without running cleanup yet -> immediate 404.
    sqlx::query(
        "UPDATE wyrd.short_links \
         SET created_at = statement_timestamp() - interval '2 seconds', \
             expires_at = statement_timestamp() - interval '1 second' \
         WHERE data_tenant_id = $1 AND link_id = $2",
    )
    .bind(tenant_id)
    .bind(&link_id)
    .execute(&superuser)
    .await
    .expect("expire link");

    let (expired_status, expired_body) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::GET,
        &format!("/short-links/{link_id}"),
        None,
    )
    .await;
    assert_eq!(expired_status, StatusCode::NOT_FOUND, "{expired_body}");
    assert!(!expired_body.to_string().contains(secret_filter));

    // Concurrent cleanup reaps the expired row safely while preserving active rows.
    let operator = server
        .state()
        .postgres
        .operator_pool()
        .expect("operator pool");
    let (r1, r2) = tokio::join!(
        reap_expired_short_links(&operator, 50),
        reap_expired_short_links(&operator, 50),
    );
    let total_reaped = r1.expect("reap 1") + r2.expect("reap 2");
    assert_eq!(
        total_reaped, 1,
        "exactly the 1 expired short link is reaped"
    );
}

/// Observe Overview, Logs (dotted vs nested Variant attributes & 8 KiB
/// predicate bound), Traces/Spans (whole-trace ordering, 3-tuple tied span_id
/// paging across traces, GenAI model & HTTP method facets), Trace detail,
/// Metrics (21-group top-10 truncation, cumulative monotonic counter reset,
/// explicit-bound histogram quantile), Home Services, and the Home Starters
/// preset.
///
/// # Panics
/// Panics if any Observe, Trace, Metrics, Home Services, or preset invariant fails.
#[tokio::test(flavor = "multi_thread")]
async fn observe_and_home_services_honor_predicates_whole_trace_and_paging() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant_slug = server.pg_fixture().tenant_slug().to_owned();
    let admin = jwt_for(&server, "obs-admin", &["admin"]).await;
    let now = Utc::now();
    let now_ns = now.timestamp_nanos_opt().expect("now_ns");

    // Seed OTLP logs (one with dotted OTel key `http.method`, one nested `http.method` object).
    let logs_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/logs")
        .header("x-wyrd-access-token", format!("Bearer {admin}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "resourceLogs": [{
                    "resource": { "attributes": [
                        { "key": "service.name", "value": { "stringValue": "obs-alpha" } },
                        { "key": "deployment.environment", "value": { "stringValue": "prod" } }
                    ] },
                    "scopeLogs": [{
                        "scope": { "name": "obs" },
                        "logRecords": [
                            {
                                "timeUnixNano": (now_ns - 30_000_000_000_i64).to_string(),
                                "severityText": "ERROR",
                                "severityNumber": 17,
                                "body": { "stringValue": "dotted-key-log" },
                                "attributes": [
                                    { "key": "http.method", "value": { "stringValue": "POST" } }
                                ]
                            },
                            {
                                "timeUnixNano": (now_ns - 20_000_000_000_i64).to_string(),
                                "severityText": "INFO",
                                "severityNumber": 9,
                                "body": { "stringValue": "nested-key-log" },
                                "attributes": [
                                    {
                                        "key": "http",
                                        "value": {
                                            "kvlistValue": {
                                                "values": [
                                                    { "key": "method", "value": { "stringValue": "GET" } }
                                                ]
                                            }
                                        }
                                    }
                                ]
                            }
                        ]
                    }]
                }]
            })
            .to_string(),
        ))
        .expect("logs req");
    let logs_resp = server.oneshot(logs_req).await.expect("ingest logs");
    assert!(logs_resp.status().is_success());

    // Seed OTLP traces:
    // 1. Long trace with out-of-window root + short child inside window (with GenAI model & HTTP method attrs).
    // 2. Tied trace with 3 spans sharing startTimeUnixNano + identical spanId `00000000000000cc` in two traces!
    let long_trace = "11111111111111111111111111111111";
    let tied_trace = "22222222222222222222222222222222";
    let dup_trace = "33333333333333333333333333333333";
    let tied_start_ns = now_ns - 15_000_000_000_i64;
    let traces_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/traces")
        .header("x-wyrd-access-token", format!("Bearer {admin}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "resourceSpans": [{
                    "resource": { "attributes": [
                        { "key": "service.name", "value": { "stringValue": "obs-alpha" } },
                        { "key": "deployment.environment", "value": { "stringValue": "prod" } }
                    ] },
                    "scopeSpans": [{
                        "scope": { "name": "obs" },
                        "spans": [
                            {
                                "traceId": long_trace,
                                "spanId": "00000000000000a1",
                                "name": "out-of-window-root",
                                "kind": 2,
                                "startTimeUnixNano": (now_ns - 7_200_000_000_000_i64).to_string(),
                                "endTimeUnixNano": (now_ns - 10_000_000_000_i64).to_string(),
                                "status": { "code": 1 }
                            },
                            {
                                "traceId": long_trace,
                                "spanId": "00000000000000a2",
                                "parentSpanId": "00000000000000a1",
                                "name": "short-matching-child",
                                "kind": 3,
                                "startTimeUnixNano": (now_ns - 12_000_000_000_i64).to_string(),
                                "endTimeUnixNano": (now_ns - 11_900_000_000_i64).to_string(),
                                "status": { "code": 2 },
                                "attributes": [
                                    { "key": "gen_ai.request.model", "value": { "stringValue": "gpt-4o-mini" } },
                                    { "key": "http.request.method", "value": { "stringValue": "POST" } }
                                ]
                            },
                            {
                                "traceId": tied_trace,
                                "spanId": "00000000000000cc",
                                "name": "tied-shared-span-a",
                                "kind": 2,
                                "startTimeUnixNano": tied_start_ns.to_string(),
                                "endTimeUnixNano": (tied_start_ns + 500_000_000).to_string(),
                                "status": { "code": 1 }
                            },
                            {
                                "traceId": dup_trace,
                                "spanId": "00000000000000cc",
                                "name": "tied-shared-span-b",
                                "kind": 2,
                                "startTimeUnixNano": tied_start_ns.to_string(),
                                "endTimeUnixNano": (tied_start_ns + 500_000_000).to_string(),
                                "status": { "code": 1 }
                            },
                            {
                                "traceId": tied_trace,
                                "spanId": "00000000000000b2",
                                "parentSpanId": "00000000000000cc",
                                "name": "tied-child-1",
                                "kind": 3,
                                "startTimeUnixNano": tied_start_ns.to_string(),
                                "endTimeUnixNano": (tied_start_ns + 300_000_000).to_string(),
                                "status": { "code": 1 }
                            },
                            {
                                "traceId": tied_trace,
                                "spanId": "00000000000000b3",
                                "parentSpanId": "00000000000000cc",
                                "name": "tied-child-2",
                                "kind": 3,
                                "startTimeUnixNano": tied_start_ns.to_string(),
                                "endTimeUnixNano": (tied_start_ns + 200_000_000).to_string(),
                                "status": { "code": 1 }
                            }
                        ]
                    }]
                }]
            })
            .to_string(),
        ))
        .expect("traces req");
    let traces_resp = server.oneshot(traces_req).await.expect("ingest traces");
    assert!(traces_resp.status().is_success());

    // Seed OTLP metrics:
    // 1. `obs.latency` gauge with 21 distinct `region` groups (proves top-10 truncation!).
    // 2. `obs.requests` cumulative monotonic counter with reset [10 -> 25 -> 4 -> 14].
    // 3. `obs.hist` explicit-bound histogram for P95 quantile interpolation.
    let mut gauge_points = Vec::new();
    for g in 0..21_i32 {
        gauge_points.push(json!({
            "timeUnixNano": (now_ns - 15_000_000_000_i64).to_string(),
            "asDouble": f64::from(g + 1) * 10.0,
            "attributes": [{ "key": "region", "value": { "stringValue": format!("r{g:02}") } }]
        }));
    }
    let counter_points = [
        (now_ns - 240_000_000_000_i64, 10.0),
        (now_ns - 180_000_000_000_i64, 25.0),
        (now_ns - 120_000_000_000_i64, 4.0), // counter reset!
        (now_ns - 60_000_000_000_i64, 14.0),
    ]
    .into_iter()
    .map(|(ts, v)| {
        json!({
            "timeUnixNano": ts.to_string(),
            "asDouble": v
        })
    })
    .collect::<Vec<_>>();
    let metrics_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/metrics")
        .header("x-wyrd-access-token", format!("Bearer {admin}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "resourceMetrics": [{
                    "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": "obs-alpha" } }] },
                    "scopeMetrics": [{
                        "metrics": [
                            {
                                "name": "obs.latency",
                                "gauge": { "dataPoints": gauge_points }
                            },
                            {
                                "name": "obs.requests",
                                "sum": {
                                    "aggregationTemporality": 2,
                                    "isMonotonic": true,
                                    "dataPoints": counter_points
                                }
                            },
                            {
                                "name": "obs.hist",
                                "histogram": {
                                    "aggregationTemporality": 1,
                                    "dataPoints": [{
                                        "timeUnixNano": (now_ns - 30_000_000_000_i64).to_string(),
                                        "count": "10",
                                        "sum": 420.0,
                                        "bucketCounts": ["2", "6", "2", "0"],
                                        "explicitBounds": [10.0, 50.0, 100.0]
                                    }]
                                }
                            }
                        ]
                    }]
                }]
            })
            .to_string(),
        ))
        .expect("metrics req");
    let metrics_resp = server.oneshot(metrics_req).await.expect("ingest metrics");
    assert!(metrics_resp.status().is_success());

    server.flush_bifrost().await.expect("flush bifrost");

    let from = (now - Duration::minutes(10)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let to = (now + Duration::minutes(1)).to_rfc3339_opts(SecondsFormat::Secs, true);

    // 1. Logs: dotted OTel key vs nested JSON path remain distinct!
    let (st_dot, dot_logs) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/logs/search",
        Some(json!({
            "from": from,
            "to": to,
            "filters": { "where_sql": "attributes ->> 'http.method' = 'POST'" }
        })),
    )
    .await;
    assert_eq!(st_dot, StatusCode::OK, "{dot_logs}");
    assert_eq!(dot_logs["items"].as_array().expect("items").len(), 1);
    assert_eq!(dot_logs["items"][0]["body"], json!("dotted-key-log"));

    let (st_nest, nest_logs) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/logs/search",
        Some(json!({
            "from": from,
            "to": to,
            "filters": { "where_sql": "attributes -> 'http' ->> 'method' = 'GET'" }
        })),
    )
    .await;
    assert_eq!(st_nest, StatusCode::OK, "{nest_logs}");
    assert_eq!(nest_logs["items"].as_array().expect("items").len(), 1);

    // 2. Predicate 8,193-byte bound refusal (`WYRD_VALA_400_QUERY_INVALID_SQL`).
    let over_limit = format!("severity_text = '{}'", "a".repeat(8_180));
    let (st_over, over_err) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/logs/search",
        Some(json!({
            "from": from,
            "to": to,
            "filters": { "where_sql": over_limit }
        })),
    )
    .await;
    assert_eq!(st_over, StatusCode::BAD_REQUEST, "{over_err}");
    assert_eq!(over_err["code"], json!("WYRD_VALA_400_QUERY_INVALID_SQL"));

    // 3. Spans 3-tuple paging across IDENTICAL span_id in two traces with tied start_time!
    let mut visited_spans = Vec::new();
    let mut span_cursor: Option<String> = None;
    for _ in 0..10 {
        let mut req = json!({
            "from": from,
            "to": to,
            "sort": "start_time",
            "direction": "desc",
            "limit": 1
        });
        if let Some(c) = &span_cursor {
            req["cursor"] = json!(c);
        }
        let (st, page) = send(
            &server,
            &tenant_slug,
            &admin,
            Method::POST,
            "/observe/spans/search",
            Some(req),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{page}");
        for item in page["items"].as_array().expect("span items") {
            visited_spans.push((
                item["trace_id"].as_str().expect("tid").to_owned(),
                item["span_id"].as_str().expect("sid").to_owned(),
            ));
        }
        span_cursor = page["next_cursor"].as_str().map(ToOwned::to_owned);
        if span_cursor.is_none() {
            break;
        }
    }
    let unique_spans: BTreeSet<(String, String)> = visited_spans.iter().cloned().collect();
    assert_eq!(
        visited_spans.len(),
        unique_spans.len(),
        "no duplicate spans across 3-tuple pages"
    );
    assert!(
        unique_spans.contains(&(tied_trace.to_owned(), "00000000000000cc".to_owned()))
            && unique_spans.contains(&(dup_trace.to_owned(), "00000000000000cc".to_owned())),
        "3-tuple span paging must visit identical span_id in both traces: {unique_spans:?}"
    );

    // 3b. GenAI model and HTTP method filters match exact span/trace!
    let (st_gm, gm) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/spans/search",
        Some(json!({
            "from": from,
            "to": to,
            "filters": { "gen_ai_models": ["gpt-4o-mini"], "http_methods": ["POST"] }
        })),
    )
    .await;
    assert_eq!(st_gm, StatusCode::OK, "{gm}");
    assert_eq!(gm["items"].as_array().expect("gm items").len(), 1, "{gm}");
    assert_eq!(gm["items"][0]["span_id"], json!("00000000000000a2"));

    // 3c. Traces whole-trace duration ordering (out-of-window root orders first).
    let (st_tr, tr_res) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/traces/search",
        Some(json!({
            "from": from,
            "to": to,
            "sort": "duration",
            "direction": "desc"
        })),
    )
    .await;
    assert_eq!(st_tr, StatusCode::OK, "{tr_res}");
    assert_eq!(tr_res["items"][0]["trace_id"], json!(long_trace));

    // 4. Trace detail: keyset paging across tied `start_time_unix_nano` + exact span lookup.
    let (st_p1, p1) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        &format!("/observe/traces/{tied_trace}/spans"),
        Some(json!({ "limit": 2 })),
    )
    .await;
    assert_eq!(st_p1, StatusCode::OK, "{p1}");
    assert_eq!(p1["items"].as_array().expect("p1").len(), 2);
    let cur = p1["next_cursor"].as_str().expect("next_cursor");
    let (st_p2, p2) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        &format!("/observe/traces/{tied_trace}/spans"),
        Some(json!({ "limit": 2, "cursor": cur })),
    )
    .await;
    assert_eq!(st_p2, StatusCode::OK, "{p2}");
    assert_eq!(p2["items"].as_array().expect("p2").len(), 1);
    assert!(p2["next_cursor"].is_null());

    // 5. Metrics 21-group truncation to top 10, cumulative reset, & histogram P95!
    let (st_ms_trunc, ms_trunc) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/metrics/series",
        Some(json!({
            "from": from,
            "to": to,
            "metric_name": "obs.latency",
            "group_by": ["attributes.region"]
        })),
    )
    .await;
    assert_eq!(st_ms_trunc, StatusCode::OK, "{ms_trunc}");
    assert_eq!(
        ms_trunc["truncated"],
        json!(true),
        "21 groups must truncate: {ms_trunc}"
    );
    assert_eq!(
        ms_trunc["series"].as_array().expect("series").len(),
        10,
        "21 groups must truncate to top 10"
    );

    let (st_cnt, cnt) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/metrics/series",
        Some(json!({
            "from": from,
            "to": to,
            "metric_name": "obs.requests"
        })),
    )
    .await;
    assert_eq!(st_cnt, StatusCode::OK, "{cnt}");
    let cnt_vals: Vec<f64> = cnt["series"][0]["points"]
        .as_array()
        .expect("counter pts")
        .iter()
        .filter_map(|p| p["value"].as_f64())
        .collect();
    assert_eq!(
        cnt_vals,
        [15.0, 4.0, 10.0],
        "a baseline adds nothing and a restart adds its new count: {cnt}"
    );

    let oracle_before_hist = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle before grouped hist");
    let (st_hist, hist) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/observe/metrics/series",
        Some(json!({
            "from": from,
            "to": to,
            "metric_name": "obs.hist",
            "group_by": ["service_name"],
            "aggregation": "p95"
        })),
    )
    .await;
    assert_eq!(st_hist, StatusCode::OK, "{hist}");
    let oracle_after_hist = server
        .bifrost_read_decision_count()
        .await
        .expect("oracle after grouped hist");
    assert!(
        oracle_after_hist - oracle_before_hist <= 2,
        "grouped histogram metric_series must stay within <= 2 Bifrost reads, got {}",
        oracle_after_hist - oracle_before_hist
    );
    let hist_vals: Vec<f64> = hist["series"][0]["points"]
        .as_array()
        .expect("hist pts")
        .iter()
        .filter_map(|p| p["value"].as_f64())
        .collect();
    assert_eq!(
        hist_vals,
        [87.5],
        "the 9.5th of 10 observations is three quarters through (50, 100]"
    );

    // 6. Home Services & Home Starters preset.
    let (st_hs, hs) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/analytics/home/services",
        Some(json!({ "from": from, "to": to })),
    )
    .await;
    assert_eq!(st_hs, StatusCode::OK, "{hs}");
    assert_eq!(hs["services"][0]["service_name"], json!("obs-alpha"));
    assert!(!hs["trends"].as_array().expect("trends").is_empty());

    let (st_preset, preset) = send(
        &server,
        &tenant_slug,
        &admin,
        Method::POST,
        "/analytics/dashboards/execute",
        Some(json!({
            "preset": "home_starters",
            "selections": { "range": { "kind": "absolute", "from": from, "to": to } }
        })),
    )
    .await;
    assert_eq!(st_preset, StatusCode::OK, "{preset}");
    assert_eq!(preset["panels"].as_array().expect("panels").len(), 2);
}

/// One running server, its admin caller, and the instant its fixtures surround.
struct Observed {
    /// Server under test.
    server: WyrdTestServer,
    /// Tenant slug every route is addressed under.
    tenant: String,
    /// Bearer of an admin of that tenant.
    admin: String,
    /// Whole second five minutes before the server started.
    at: DateTime<Utc>,
}

impl Observed {
    /// Start a server whose admin is named `name`. A test that measures
    /// statements installs its capture first.
    ///
    /// # Panics
    /// Panics when the server or the admin does not start.
    async fn start(name: &str) -> Self {
        let server = WyrdTestServer::start_in_process()
            .await
            .expect("test server starts");
        let tenant = server.pg_fixture().tenant_slug().to_owned();
        let admin = jwt_for(&server, name, &["admin"]).await;
        let at = DateTime::from_timestamp((Utc::now() - Duration::minutes(5)).timestamp(), 0)
            .expect("whole second");
        Self {
            server,
            tenant,
            admin,
            at,
        }
    }

    /// Unix nanoseconds `offset_ms` milliseconds after [`Self::at`].
    ///
    /// # Panics
    /// Panics when the instant does not fit 64 bits.
    fn nanos(&self, offset_ms: i64) -> i64 {
        (self.at + Duration::milliseconds(offset_ms))
            .timestamp_nanos_opt()
            .expect("64-bit nanoseconds")
    }

    /// `body` over one minute before to three minutes after [`Self::at`],
    /// unless it names its own range.
    fn ranged(&self, mut body: Value) -> Value {
        for (bound, at) in [
            ("from", self.at - Duration::minutes(1)),
            ("to", self.at + Duration::minutes(3)),
        ] {
            if body[bound].is_null() {
                body[bound] = json!(at);
            }
        }
        body
    }

    /// Send `resources` through the public OTLP JSON route of `signal`.
    ///
    /// # Panics
    /// Panics when the route refuses them.
    async fn ingest(&self, signal: &str, resources: Vec<Value>) {
        let key = match signal {
            "logs" => "resourceLogs",
            "traces" => "resourceSpans",
            "metrics" => "resourceMetrics",
            other => panic!("unknown signal {other}"),
        };
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/{signal}"))
            .header("x-wyrd-access-token", format!("Bearer {}", self.admin))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ key: resources }).to_string()))
            .expect("OTLP request");
        let response = self.server.oneshot(request).await.expect("OTLP responds");
        let status = response.status();
        let body = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("OTLP body");
        assert!(
            status.is_success(),
            "{signal}: {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    /// Publish everything ingested so far.
    ///
    /// # Panics
    /// Panics when the flush fails.
    async fn flush(&self) {
        self.server.flush_bifrost().await.expect("flush bifrost");
    }

    /// Post `body` to `/observe/{path}` as the admin.
    ///
    /// # Panics
    /// Panics when the route does not respond with JSON.
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        send(
            &self.server,
            &self.tenant,
            &self.admin,
            Method::POST,
            &format!("/observe/{path}"),
            Some(body),
        )
        .await
    }

    /// Post `body` over the fixture range and return the accepted answer.
    ///
    /// # Panics
    /// Panics when the read is refused.
    async fn read(&self, path: &str, body: Value) -> Value {
        let (status, answer) = self.post(path, self.ranged(body)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    }

    /// [`Self::read`], with the Oracle submissions it cost.
    ///
    /// # Panics
    /// Panics when the read is refused.
    async fn measured(
        &self,
        capture: &StatementCapture,
        path: &str,
        body: Value,
    ) -> (Value, usize) {
        let _ = capture.take_submissions();
        let answer = self.read(path, body).await;
        (answer, capture.take_submissions())
    }

    /// Post `body` over the fixture range, require a validation refusal, and
    /// return the refused field with the Oracle submissions it cost.
    ///
    /// # Panics
    /// Panics when the read is accepted or refused for another reason.
    async fn refused(
        &self,
        capture: &StatementCapture,
        path: &str,
        body: Value,
    ) -> (String, usize) {
        let _ = capture.take_submissions();
        let (status, answer) = self.post(path, self.ranged(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
        assert_eq!(answer["code"], "WYRD_SPEC_400_VALIDATION", "{answer}");
        let field = answer["details"]["field"].as_str().unwrap_or_default();
        (field.to_owned(), capture.take_submissions())
    }
}

/// The OTLP resource of `service` in `environment`.
fn resource(service: &str, environment: &str) -> Value {
    json!({ "attributes": [text("service.name", service), text("deployment.environment", environment)] })
}

/// One OTLP string attribute.
fn text(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

/// `spans` recorded by `service` in `environment`.
fn spans_of(service: &str, environment: &str, spans: Vec<Value>) -> Value {
    json!({ "resource": resource(service, environment), "scopeSpans": [{ "spans": spans }] })
}

/// `records` logged by `service` in `environment`.
fn logs_of(service: &str, environment: &str, records: Vec<Value>) -> Value {
    json!({ "resource": resource(service, environment), "scopeLogs": [{ "logRecords": records }] })
}

/// `metrics` recorded by the `obs-metrics` Service.
fn metrics_of(metrics: Vec<Value>) -> Value {
    json!({ "resource": resource("obs-metrics", "prod"), "scopeMetrics": [{ "metrics": metrics }] })
}

/// One OTLP span from its trace, span and parent identities, its name and
/// kind, its start in nanoseconds with its duration in milliseconds, and its
/// status code.
fn span(
    (trace, id, parent): (&str, u64, Option<u64>),
    name: &str,
    kind: i32,
    (start, duration_ms): (i64, i64),
    status: i32,
) -> Value {
    let mut span = json!({
        "traceId": trace,
        "spanId": format!("{id:016x}"),
        "name": name,
        "kind": kind,
        "startTimeUnixNano": start.to_string(),
        "endTimeUnixNano": (start + duration_ms * 1_000_000).to_string(),
        "status": { "code": status }
    });
    if let Some(parent) = parent {
        span["parentSpanId"] = json!(format!("{parent:016x}"));
    }
    span
}

/// The array `value`, which must be one.
///
/// # Panics
/// Panics when it is not.
fn list(value: &Value) -> &[Value] {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected an array: {value}"))
}

/// The field names of the object `value`.
///
/// # Panics
/// Panics when it is not an object.
fn fields(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

/// The recorded values of `series`, in bucket order, empty buckets skipped.
///
/// # Panics
/// Panics when it holds no points.
fn plotted(series: &Value) -> Vec<f64> {
    list(&series["points"])
        .iter()
        .filter_map(|point| point["value"].as_f64())
        .collect()
}

/// Each Overview section answers alone, in one statement, over the Services
/// and environments its nested filters select. A hundred 250 ms requests, ten
/// of them failed, count 100, fail at ten percentage points, and take 250 ms;
/// five slow failing internal spans count as spans and failures but never as
/// requests, and another Service or environment never leaks in.
///
/// # Panics
/// Panics when a section omits, renames or miscounts a value.
#[tokio::test(flavor = "multi_thread")]
async fn overview_sections_report_exact_independent_measurements() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-overview").await;
    let start = observed.nanos(0);
    let trace = |index: u64| format!("{index:032x}");
    let mut checkout: Vec<Value> = (1..=100_u64)
        .map(|index| {
            let status = if index % 10 == 0 { 2 } else { 1 };
            span(
                (&trace(index), index, None),
                "GET /checkout",
                2,
                (start, 250),
                status,
            )
        })
        .collect();
    checkout.extend((1..=5_u64).map(|index| {
        span(
            (&trace(index), 1_000 + index, Some(index)),
            "slow internal step",
            1,
            (start, 2_000),
            2,
        )
    }));
    let decoy = |index: u64, status: i32| {
        span(
            (&trace(index), index, None),
            "GET /",
            2,
            (start, 9_000),
            status,
        )
    };
    observed
        .ingest(
            "traces",
            vec![
                spans_of("obs-checkout", "prod", checkout),
                spans_of("obs-checkout", "staging", vec![decoy(5_001, 2)]),
                spans_of("obs-cart", "prod", vec![decoy(5_002, 1)]),
            ],
        )
        .await;
    let log = |severity: &str, number: i32| {
        json!({
            "timeUnixNano": start.to_string(),
            "severityText": severity,
            "severityNumber": number,
            "body": { "stringValue": "event" }
        })
    };
    observed
        .ingest(
            "logs",
            vec![
                logs_of(
                    "obs-checkout",
                    "prod",
                    vec![
                        log("INFO", 9),
                        log("WARN", 13),
                        log("ERROR", 17),
                        log("FATAL", 21),
                    ],
                ),
                logs_of("obs-checkout", "staging", vec![log("ERROR", 17)]),
                logs_of("obs-cart", "prod", vec![log("ERROR", 17)]),
            ],
        )
        .await;
    observed.flush().await;

    let filters = json!({ "services": ["obs-checkout"], "environments": ["prod"] });
    let mut sections = BTreeMap::new();
    for section in [
        "requests",
        "error_rate",
        "latency",
        "trace_totals",
        "log_totals",
        "service_count",
        "services",
        "failures",
    ] {
        let (answer, submissions) = observed
            .measured(
                capture,
                "overview/section",
                json!({ "section": section, "filters": filters }),
            )
            .await;
        assert_eq!(answer["section"], section, "{answer}");
        assert_eq!(submissions, 1, "{section} costs one statement");
        sections.insert(section, answer);
    }

    // The four minutes hold 48 five-second buckets, and only the 13th has data.
    for (section, columns) in [
        ("requests", vec!["bucket_start", "count", "errors"]),
        (
            "error_rate",
            vec!["bucket_start", "count", "error_rate", "errors"],
        ),
        (
            "latency",
            vec!["bucket_start", "p50_ms", "p95_ms", "p99_ms"],
        ),
    ] {
        let answer = &sections[section];
        assert_eq!(answer["interval_ms"], 5_000, "{answer}");
        let buckets = list(&answer["buckets"]);
        assert_eq!(buckets.len(), 48, "{section} covers the whole range");
        for (index, bucket) in buckets.iter().enumerate() {
            if index == 12 {
                assert_eq!(
                    fields(bucket),
                    columns.iter().copied().collect::<BTreeSet<_>>(),
                    "{bucket}"
                );
                assert_eq!(
                    serde_json::from_value::<DateTime<Utc>>(bucket["bucket_start"].clone())
                        .expect("bucket start"),
                    observed.at
                );
            } else if section == "latency" {
                assert!(bucket["p95_ms"].is_null(), "{bucket}");
            } else {
                assert_eq!(
                    (&bucket["count"], &bucket["errors"]),
                    (&json!(0), &json!(0))
                );
                assert!(bucket["error_rate"].is_null(), "{bucket}");
            }
        }
    }
    let requests = &sections["requests"]["buckets"][12];
    assert_eq!(
        (&requests["count"], &requests["errors"]),
        (&json!(100), &json!(10))
    );
    let rate = &sections["error_rate"]["buckets"][12];
    assert_eq!((&rate["count"], &rate["errors"]), (&json!(100), &json!(10)));
    assert_eq!(rate["error_rate"], 10.0, "percentage points, not a ratio");
    let latency = &sections["latency"]["buckets"][12];
    for percentile in ["p50_ms", "p95_ms", "p99_ms"] {
        let measured = latency[percentile].as_f64().expect("percentile");
        assert!((measured - 250.0).abs() < 1.0, "{percentile}: {latency}");
    }

    assert_eq!(
        sections["trace_totals"],
        json!({ "section": "trace_totals", "traces": 100, "spans": 105, "errors": 15 })
    );
    assert_eq!(
        sections["log_totals"],
        json!({ "section": "log_totals", "logs": 4, "errors": 2 })
    );
    assert_eq!(
        sections["service_count"],
        json!({ "section": "service_count", "services": 1 })
    );
    let services = list(&sections["services"]["services"]);
    assert_eq!(services.len(), 1, "{services:?}");
    assert_eq!(services[0]["service_name"], "obs-checkout");
    assert_eq!(services[0]["operations"], 100);
    assert_eq!(services[0]["errors"], 10);
    assert_eq!(services[0]["error_percent"], 10.0);
    let p95 = services[0]["p95_ms"].as_f64().expect("service p95");
    assert!((p95 - 250.0).abs() < 1.0, "{services:?}");
    let failures = list(&sections["failures"]["failures"]);
    assert_eq!(failures.len(), 15, "{failures:?}");
    assert!(
        failures
            .iter()
            .all(|row| row["status_code"] == 2 && row["service_name"] == "obs-checkout"),
        "{failures:?}"
    );
    assert!(
        failures.iter().all(|row| row["duration_ms"] != 9_000.0),
        "the staging failure stays out: {failures:?}"
    );

    // Unfiltered, both Services and environments return, the failing one first.
    let everything = observed
        .read("overview/section", json!({ "section": "service_count" }))
        .await;
    assert_eq!(everything["services"], 2);
    let ranked = observed
        .read("overview/section", json!({ "section": "services" }))
        .await;
    assert_eq!(
        list(&ranked["services"])
            .iter()
            .map(|service| (
                service["service_name"].clone(),
                service["operations"].clone()
            ))
            .collect::<Vec<_>>(),
        [
            (json!("obs-checkout"), json!(101)),
            (json!("obs-cart"), json!(1))
        ]
    );
    let selectors = observed.read("overview/selectors", json!({})).await;
    assert_eq!(selectors["services"], json!(["obs-cart", "obs-checkout"]));
    assert_eq!(selectors["environments"], json!(["prod", "staging"]));
}

/// Logs sharing one timestamp page by their row identity: every row appears
/// once, in strictly descending identity, and each opens as exactly itself.
/// A row asked for at another time is not found, and a cursor continues only
/// the search that issued it.
///
/// # Panics
/// Panics when a row is lost, repeated, misordered or confused with another.
#[tokio::test(flavor = "multi_thread")]
async fn logs_page_and_open_by_exact_row_identity() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-logs").await;
    let records = (0..8_i64)
        .map(|index| {
            json!({
                "timeUnixNano": observed.nanos(if index == 7 { -1_000 } else { 0 }).to_string(),
                "severityText": "INFO",
                "severityNumber": 9,
                "body": { "stringValue": format!("event {index}") }
            })
        })
        .collect();
    observed
        .ingest("logs", vec![logs_of("obs-logs", "prod", records)])
        .await;
    observed.flush().await;

    let mut rows = Vec::new();
    let mut first_cursor = Value::Null;
    let mut cursor = Value::Null;
    loop {
        let mut body = json!({ "limit": 3 });
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        let page = observed.read("logs/search", body).await;
        rows.extend(list(&page["items"]).iter().cloned());
        cursor = page["next_cursor"].clone();
        if first_cursor.is_null() {
            first_cursor = cursor.clone();
        }
        if cursor.is_null() {
            break;
        }
        assert!(rows.len() < 8, "paging ends with the eighth row: {rows:?}");
    }
    assert_eq!(rows.len(), 8, "{rows:?}");
    let bodies: BTreeSet<&str> = rows.iter().filter_map(|row| row["body"].as_str()).collect();
    assert_eq!(bodies.len(), 8, "every row appears once: {rows:?}");
    assert_eq!(rows[7]["body"], "event 7", "the earlier row pages last");
    let identities: Vec<&str> = rows[..7]
        .iter()
        .map(|row| row["row_id"].as_str().expect("row identity"))
        .collect();
    assert!(
        identities.windows(2).all(|pair| pair[0] > pair[1]),
        "equal times order by row identity: {identities:?}"
    );

    for row in &rows[..2] {
        let (status, detail) = observed
            .post(
                "logs/detail",
                json!({ "row_id": row["row_id"], "timestamp": row["timestamp"] }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["row"]["row_id"], row["row_id"]);
        assert_eq!(detail["row"]["body"], row["body"]);
    }
    let (status, elsewhere) = observed
        .post(
            "logs/detail",
            json!({ "row_id": rows[0]["row_id"], "timestamp": rows[7]["timestamp"] }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{elsewhere}");

    let (_, submissions) = observed
        .refused(
            capture,
            "logs/search",
            json!({
                "limit": 3,
                "cursor": first_cursor,
                "filters": { "severities": ["ERROR"] }
            }),
        )
        .await;
    assert_eq!(submissions, 0, "a foreign cursor reads nothing");
}

/// A trace is found by any matching span and reported whole: the two-hour
/// trace whose matches each take 100 ms outranks traces matching for three
/// seconds, names its Services once each in order, and counts its own spans
/// apart from its matches. The summary counts all thirteen matches but each
/// trace's duration once, so eight matches in the long trace do not move the
/// median. Every page of the trace carries the bounds of all its spans.
///
/// # Panics
/// Panics when ordering, Services, counts, durations or bounds differ.
#[tokio::test(flavor = "multi_thread")]
async fn traces_report_whole_traces_around_their_matching_spans() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-traces").await;
    let long = "11111111111111111111111111111111";
    let short = [
        "21111111111111111111111111111111",
        "22222222222222222222222222222222",
        "23333333333333333333333333333333",
        "24444444444444444444444444444444",
        "25555555555555555555555555555555",
    ];
    let two_hours = 7_200_000_i64;
    let root = observed.nanos(-two_hours);
    let charge = |id: u64| {
        span(
            (long, id, Some(1)),
            "charge",
            1,
            (observed.nanos(0), 100),
            if id == 10 { 2 } else { 1 },
        )
    };
    observed
        .ingest(
            "traces",
            vec![
                spans_of(
                    "obs-web",
                    "prod",
                    std::iter::once(span(
                        (long, 1, None),
                        "nightly settlement",
                        2,
                        (root, two_hours + 10_000),
                        1,
                    ))
                    .chain(short.iter().map(|trace| {
                        span(
                            (trace, 1, None),
                            "charge",
                            2,
                            (observed.nanos(30_000), 3_000),
                            1,
                        )
                    }))
                    .collect(),
                ),
                spans_of("obs-worker", "prod", (10..14).map(charge).collect()),
                spans_of(
                    "obs-api",
                    "prod",
                    (14..18)
                        .map(charge)
                        .chain(std::iter::once(span(
                            (long, 18, Some(1)),
                            "audit",
                            1,
                            (observed.nanos(0), 50),
                            1,
                        )))
                        .collect(),
                ),
            ],
        )
        .await;
    observed.flush().await;

    let filters = json!({ "operations": ["charge"] });
    let (found, submissions) = observed
        .measured(
            capture,
            "traces/search",
            json!({ "sort": "duration", "direction": "desc", "filters": filters }),
        )
        .await;
    assert_eq!(submissions, 1, "a trace page costs one statement");
    let traces = list(&found["items"]);
    assert_eq!(
        traces
            .iter()
            .map(|trace| trace["trace_id"].as_str().expect("trace"))
            .collect::<Vec<_>>(),
        [long, short[4], short[3], short[2], short[1], short[0]],
        "whole duration ranks first, then the tied traces by identity"
    );
    let whole = &traces[0];
    assert_eq!(whole["duration_nano"], (two_hours + 10_000) * 1_000_000);
    assert_eq!(whole["start_time_unix_nano"], root.to_string());
    assert_eq!(whole["root_name"], "nightly settlement");
    assert_eq!(whole["root_service"], "obs-web");
    assert_eq!(whole["span_count"], 10);
    assert_eq!(whole["matching_span_count"], 8);
    assert_eq!(whole["error_count"], 1);
    assert_eq!(
        whole["services"],
        json!(["obs-api", "obs-web", "obs-worker"])
    );
    assert_eq!(traces[1]["services"], json!(["obs-web"]));

    let (summary, submissions) = observed
        .measured(capture, "traces/summary", json!({ "filters": filters }))
        .await;
    assert_eq!(submissions, 3, "a summary costs three statements");
    assert_eq!(summary["matching_spans"], 13);
    assert_eq!(summary["matching_traces"], 6);
    assert_eq!(summary["error_spans"], 1);
    let near = |value: &Value, expected: f64| {
        let value = value.as_f64().expect("a measured value");
        assert!((value - expected).abs() < 1.0, "{value} is not {expected}");
    };
    assert_eq!(summary["spans_per_minute"], 13.0 / 4.0);
    near(&summary["p50_ms"], 3_000.0);
    let buckets = list(&summary["buckets"]);
    let filled: Vec<&Value> = buckets
        .iter()
        .filter(|bucket| bucket["span_count"] != 0)
        .collect();
    let [first, second] = filled.as_slice() else {
        panic!("two buckets hold matches: {filled:?}");
    };
    assert_eq!(
        (&first["span_count"], &first["error_count"]),
        (&json!(8), &json!(1))
    );
    near(&first["p95_ms"], 7_210_000.0);
    assert_eq!(
        (&second["span_count"], &second["error_count"]),
        (&json!(5), &json!(0))
    );
    near(&second["p95_ms"], 3_000.0);

    let mut spans = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut body = json!({
            "limit": 4,
            "highlight_from": observed.at - Duration::minutes(1),
            "highlight_to": observed.at + Duration::minutes(3),
            "highlight_filters": filters
        });
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        let (status, page) = observed.post(&format!("traces/{long}/spans"), body).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["trace_start_time_unix_nano"], root.to_string());
        assert_eq!(
            page["trace_end_time_unix_nano"],
            observed.nanos(10_000).to_string(),
            "every page bounds the whole trace: {page}"
        );
        spans.extend(list(&page["items"]).iter().cloned());
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(spans.len() < 10, "paging ends with the tenth span");
    }
    assert_eq!(spans.len(), 10, "{spans:?}");
    assert_eq!(
        spans
            .iter()
            .filter_map(|span| span["span_id"].as_str())
            .collect::<BTreeSet<_>>()
            .len(),
        10,
        "every span appears once"
    );
    for span in &spans {
        assert_eq!(span["matched"], span["name"] == "charge", "{span}");
    }
}

/// A search opens only the storage its answer needs. Four files, each in its
/// own hour, hold one matching span, that trace's root five hours earlier,
/// and two unrelated traces. The span search opens the matching file alone.
/// The trace search also opens the root's file, outside its range, and still
/// neither unrelated one. A four-day search opens all four, so the counter
/// does see each of them.
///
/// Oracle reports how many distinct files a statement opened, not which, so
/// each count is paired with the rows only the expected files hold.
///
/// # Panics
/// Panics when a search opens another number of files or answers differently.
#[tokio::test(flavor = "multi_thread")]
async fn trace_searches_open_only_matching_and_context_files() {
    use wyrd_testing::bifrost::shared_process_telemetry_for_test;

    let (_telemetry_guard, telemetry) = shared_process_telemetry_for_test().expect("telemetry");
    let observed = Observed::start("obs-pruning").await;
    let hour = 3_600_000_i64;
    let wanted = "44444444444444444444444444444444";
    let root = observed.nanos(-5 * hour);
    for seeded in [
        span(
            (wanted, 2, Some(1)),
            "match",
            1,
            (observed.nanos(0), 100),
            1,
        ),
        span((wanted, 1, None), "context", 2, (root, 5 * hour + 1_000), 1),
        span(
            ("00000000000000000000000000000001", 3, None),
            "unrelated",
            2,
            (observed.nanos(-9 * hour), 100),
            1,
        ),
        span(
            ("ffffffffffffffffffffffffffffffff", 4, None),
            "unrelated",
            2,
            (observed.nanos(-72 * hour), 100),
            1,
        ),
    ] {
        observed
            .ingest(
                "traces",
                vec![spans_of("obs-pruning", "prod", vec![seeded])],
            )
            .await;
        observed.flush().await;
    }
    let published = observed
        .server
        .published_hot_files_for_test(observed.server.data_tenant_id(), "bifrost.traces", "spans")
        .await
        .expect("published files");
    assert_eq!(
        published.len(),
        4,
        "each span is its own file: {published:?}"
    );

    let four_days = json!({ "from": observed.at - Duration::days(4) });
    let mut opened = Vec::new();
    let mut answers = Vec::new();
    for (path, body) in [
        ("spans/search", json!({})),
        ("traces/search", json!({})),
        ("spans/search", four_days),
    ] {
        let window = telemetry.checkpoint().expect("checkpoint");
        answers.push(observed.read(path, body).await);
        let delta = telemetry.delta_since(&window).expect("delta");
        opened.push(
            delta
                .metrics
                .iter()
                .filter(|sample| sample.family == "oracle_query_files_scanned_total")
                .map(|sample| sample.value)
                .sum::<f64>(),
        );
    }
    let spans = list(&answers[0]["items"]);
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(spans[0]["name"], "match");
    let traces = list(&answers[1]["items"]);
    assert_eq!(traces.len(), 1, "{traces:?}");
    assert_eq!(traces[0]["trace_id"], wanted);
    assert_eq!(traces[0]["start_time_unix_nano"], root.to_string());
    assert_eq!(traces[0]["root_name"], "context");
    assert_eq!(traces[0]["span_count"], 2);
    assert_eq!(traces[0]["matching_span_count"], 1);
    assert_eq!(list(&answers[2]["items"]).len(), 4);
    assert_eq!(
        opened,
        [1.0, 2.0, 4.0],
        "matching only, matching with context, everything"
    );
}

/// A facet ignores its own structured selection but keeps every other filter
/// and the predicate, and continues by frequency then value until its last
/// value. A cursor continues only the facet that issued it. An unknown status
/// or kind is refused. None of those refusals reads anything.
///
/// # Panics
/// Panics when a page, a count or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
async fn facets_exclude_themselves_and_page_by_frequency() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-facets").await;
    let mut id = 0_u64;
    let mut spans = Vec::new();
    for (name, kind, count) in [
        ("a", 2, 4),
        ("b", 2, 3),
        ("c", 2, 3),
        ("d", 2, 2),
        ("e", 2, 1),
        ("z", 1, 9),
    ] {
        for index in 0..count {
            id += 1;
            spans.push(span(
                (&format!("{id:032x}"), id, None),
                name,
                kind,
                (observed.nanos(0), 10),
                if index == 0 { 2 } else { 1 },
            ));
        }
    }
    observed
        .ingest("traces", vec![spans_of("obs-facets", "prod", spans)])
        .await;
    observed.flush().await;

    let filters = json!({ "operations": ["b"], "where_sql": "kind = 2" });
    let (first, submissions) = observed
        .measured(
            capture,
            "values",
            json!({
                "signal": "spans",
                "fields": ["name", "status_code"],
                "limit": 2,
                "filters": filters
            }),
        )
        .await;
    assert_eq!(submissions, 2, "one statement per field");
    let [names, statuses] = list(&first["facets"]) else {
        panic!("two facets: {first}");
    };
    assert_eq!(names["field"], "name");
    assert_eq!(
        names["values"],
        json!([{ "value": "a", "count": 4 }, { "value": "b", "count": 3 }]),
        "the facet ignores its own selection and keeps the predicate"
    );
    assert_eq!(statuses["field"], "status_code");
    assert_eq!(
        statuses["values"],
        json!([{ "value": "1", "count": 2 }, { "value": "2", "count": 1 }]),
        "another facet keeps the operation selection"
    );
    assert!(statuses["next_cursor"].is_null(), "{statuses}");

    let page = |cursor: &Value| {
        json!({
            "signal": "spans",
            "fields": ["name"],
            "limit": 2,
            "filters": filters,
            "cursors": { "name": cursor }
        })
    };
    let cursor = names["next_cursor"].clone();
    let second = observed.read("values", page(&cursor)).await;
    assert_eq!(
        second["facets"][0]["values"],
        json!([{ "value": "c", "count": 3 }, { "value": "d", "count": 2 }]),
        "the tie with the last shown value is not lost"
    );
    let third = observed
        .read("values", page(&second["facets"][0]["next_cursor"]))
        .await;
    assert_eq!(
        third["facets"][0]["values"],
        json!([{ "value": "e", "count": 1 }])
    );
    assert!(third["facets"][0]["next_cursor"].is_null(), "{third}");

    let mut other_predicate = page(&cursor);
    other_predicate["filters"]["where_sql"] = json!("kind = 1");
    let mut other_limit = page(&cursor);
    other_limit["limit"] = json!(3);
    let mut unrequested = page(&cursor);
    unrequested["fields"] = json!(["status_code"]);
    for (reason, body) in [
        ("another predicate", other_predicate),
        ("another page size", other_limit),
        ("an unrequested field", unrequested),
        ("not a cursor", page(&json!("not-a-cursor"))),
    ] {
        let (_, submissions) = observed.refused(capture, "values", body).await;
        assert_eq!(submissions, 0, "{reason} is refused before any read");
    }
    for (field, value) in [("statuses", "BOGUS"), ("span_kinds", "9")] {
        for (path, mut body) in [
            ("values", json!({ "signal": "spans", "fields": ["name"] })),
            ("spans/search", json!({})),
        ] {
            body["filters"] = json!({ field: [value] });
            let (refused, submissions) = observed.refused(capture, path, body).await;
            assert_eq!(
                (refused.as_str(), submissions),
                (field, 0),
                "{path} refuses `{value}` before any read"
            );
        }
    }
}

/// Attribute discovery reads every row in the range: a key on one log with
/// 225 newer and 224 older ones is found, and a key recorded with three value
/// types reports all three.
///
/// # Panics
/// Panics when a key or a type is missed.
#[tokio::test(flavor = "multi_thread")]
async fn attribute_discovery_covers_the_whole_range_and_every_type() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-attributes").await;
    let records = (0..450_i64)
        .map(|index| {
            let mixed = match index % 3 {
                0 => json!({ "stringValue": "text" }),
                1 => json!({ "intValue": "7" }),
                _ => json!({ "boolValue": true }),
            };
            let mut attributes = vec![json!({ "key": "mixed", "value": mixed })];
            if index == 224 {
                attributes.push(text("zz.rare", "once"));
            }
            json!({
                "timeUnixNano": observed.nanos(index * 100).to_string(),
                "severityText": "INFO",
                "severityNumber": 9,
                "body": { "stringValue": "event" },
                "attributes": attributes
            })
        })
        .collect();
    observed
        .ingest("logs", vec![logs_of("obs-attributes", "prod", records)])
        .await;
    observed.flush().await;

    let (found, submissions) = observed
        .measured(capture, "attributes", json!({ "signal": "logs" }))
        .await;
    assert_eq!(submissions, 1, "discovery costs one statement");
    let types = |key: &str| {
        list(&found["keys"])
            .iter()
            .find(|entry| entry["column"] == "attributes" && entry["key"] == key)
            .unwrap_or_else(|| panic!("`{key}` is discovered: {found}"))["value_types"]
            .clone()
    };
    assert_eq!(types("mixed"), json!(["bool", "int", "string"]));
    assert_eq!(types("zz.rare"), json!(["string"]));

    let searched = observed
        .read("attributes", json!({ "signal": "logs", "search": "RARE" }))
        .await;
    assert_eq!(
        searched["keys"],
        json!([{ "key": "zz.rare", "column": "attributes", "value_types": ["string"] }])
    );
}

/// Two metrics sharing one name stay two metrics: names lists each with its
/// own points, and points or a plot by name alone are refused until one is
/// chosen. A point keeps its own row identity beside its series identity, and
/// neighbouring integers no double can tell apart come back exact.
///
/// # Panics
/// Panics when identities merge or a value loses precision.
#[tokio::test(flavor = "multi_thread")]
async fn metric_identities_and_integers_stay_exact() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-identities").await;
    let point = |offset_ms: i64, value: i64, shard: &str| {
        json!({
            "timeUnixNano": observed.nanos(offset_ms).to_string(),
            "asInt": value.to_string(),
            "attributes": [text("shard", shard)]
        })
    };
    observed
        .ingest(
            "metrics",
            vec![metrics_of(vec![
                json!({
                    "name": "obs.dual",
                    "unit": "ms",
                    "gauge": { "dataPoints": [point(0, 5, "a")] }
                }),
                json!({
                    "name": "obs.dual",
                    "unit": "1",
                    "sum": {
                        "aggregationTemporality": 2,
                        "isMonotonic": true,
                        "dataPoints": [point(0, 10, "a"), point(10_000, 14, "a")]
                    }
                }),
                json!({
                    "name": "obs.big",
                    "gauge": { "dataPoints": [
                        point(0, i64::MAX, "a"),
                        point(1_000, i64::MAX - 1, "a"),
                        point(0, i64::MAX, "b")
                    ] }
                }),
            ])],
        )
        .await;
    observed.flush().await;

    let (names, submissions) = observed
        .measured(capture, "metrics/names", json!({ "search": "DUAL" }))
        .await;
    assert_eq!(submissions, 1);
    let [sum, gauge] = list(&names["items"]) else {
        panic!("two identities: {names}");
    };
    for (entry, kind, unit, temporality, monotonic, points) in [
        (sum, "sum", "1", json!("cumulative"), json!(true), 2),
        (gauge, "gauge", "ms", Value::Null, Value::Null, 1),
    ] {
        assert_eq!(entry["metric_name"], "obs.dual");
        assert_eq!(entry["metric_type"], kind, "{names}");
        assert_eq!(entry["unit"], unit, "{names}");
        assert_eq!(entry["temporality"], temporality, "{names}");
        assert_eq!(entry["is_monotonic"], monotonic, "{names}");
        assert_eq!(entry["point_count"], points, "{names}");
    }

    for path in ["metrics/points", "metrics/series"] {
        let (field, _) = observed
            .refused(capture, path, json!({ "metric_name": "obs.dual" }))
            .await;
        assert_eq!(field, "identity", "{path} does not merge two metrics");
    }
    let identity = json!({
        "metric_name": "obs.dual",
        "metric_type": "sum",
        "unit": "1",
        "temporality": "cumulative",
        "is_monotonic": true
    });
    let chosen = observed
        .read(
            "metrics/points",
            json!({ "metric_name": "obs.dual", "identity": identity }),
        )
        .await;
    assert_eq!(
        list(&chosen["items"])
            .iter()
            .map(|item| &item["int_value"])
            .collect::<Vec<_>>(),
        [&json!("14"), &json!("10")],
        "only the chosen metric, latest first"
    );
    let plot = observed
        .read(
            "metrics/series",
            json!({ "metric_name": "obs.dual", "identity": identity, "aggregation": "sum" }),
        )
        .await;
    assert_eq!(plot["metric_type"], "sum");
    assert_eq!(plotted(&plot["series"][0]), [4.0]);

    let mut points = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut body = json!({ "metric_name": "obs.big", "limit": 1 });
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        let page = observed.read("metrics/points", body).await;
        points.extend(list(&page["items"]).iter().cloned());
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(points.len() < 3, "paging ends with the third point");
    }
    let [latest, tied, other] = points.as_slice() else {
        panic!("three points: {points:?}");
    };
    assert_eq!(latest["int_value"], (i64::MAX - 1).to_string());
    assert_eq!(tied["int_value"], i64::MAX.to_string());
    assert_eq!(other["int_value"], i64::MAX.to_string());
    let distinct = |field: &str| {
        points
            .iter()
            .map(|point| point[field].as_str().expect("identity"))
            .collect::<BTreeSet<_>>()
            .len()
    };
    assert_eq!(distinct("row_id"), 3, "each point is its own row");
    assert_eq!(distinct("series_id"), 2, "two shards are two series");
}

/// Plots keep what was recorded apart: group tuples whose labels read alike,
/// and an absent key beside the text `(none)`. A restarted counter adds what
/// it counted since, its first point adds nothing, and only a counter that
/// may fall reports a fall. More than twenty groups plot the ten most
/// populated, and an aggregate covers every point, however many.
///
/// # Panics
/// Panics when groups merge, a difference is wrong, or points are dropped.
#[tokio::test(flavor = "multi_thread")]
async fn metric_series_keep_groups_resets_and_every_point() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-series").await;
    let at = observed.nanos(0).to_string();
    let grouped = [
        (Some("a, b"), "c", 1.0),
        (Some("a"), "b, c", 2.0),
        (None, "z", 3.0),
        (Some("(none)"), "z", 4.0),
    ];
    let counter = |values: &[f64]| {
        values
            .iter()
            .zip(0_i64..)
            .map(|(value, step)| {
                json!({ "timeUnixNano": observed.nanos(step * 30_000).to_string(), "asDouble": value })
            })
            .collect::<Vec<_>>()
    };
    // Region `r20` records twice, so it is the most populated group.
    let regions = (0..21)
        .chain([20])
        .map(|region| {
            json!({
                "timeUnixNano": at,
                "asDouble": f64::from(region),
                "attributes": [text("region", &format!("r{region:02}"))]
            })
        })
        .collect::<Vec<_>>();
    observed
        .ingest(
            "metrics",
            vec![metrics_of(vec![
                json!({ "name": "obs.grouped", "gauge": { "dataPoints": grouped
                    .iter()
                    .map(|(k1, k2, value)| {
                        let attributes: Vec<Value> = k1
                            .iter()
                            .map(|k1| text("k1", k1))
                            .chain([text("k2", k2)])
                            .collect();
                        json!({ "timeUnixNano": at, "asDouble": value, "attributes": attributes })
                    })
                    .collect::<Vec<_>>() } }),
                json!({ "name": "obs.restarted", "sum": {
                    "aggregationTemporality": 2,
                    "isMonotonic": true,
                    "dataPoints": counter(&[10.0, 15.0, 3.0, 8.0])
                } }),
                json!({ "name": "obs.level", "sum": {
                    "aggregationTemporality": 2,
                    "isMonotonic": false,
                    "dataPoints": counter(&[10.0, 15.0, 3.0])
                } }),
                json!({ "name": "obs.regions", "gauge": { "dataPoints": regions } }),
            ])],
        )
        .await;
    for batch in 0..5 {
        let recorded_at = observed.nanos(batch).to_string();
        let points = vec![json!({ "timeUnixNano": recorded_at, "asInt": "1" }); 4_100];
        observed
            .ingest(
                "metrics",
                vec![metrics_of(vec![
                    json!({ "name": "obs.flood", "gauge": { "dataPoints": points } }),
                ])],
            )
            .await;
    }
    observed.flush().await;

    let keys = json!(["attributes.k1", "attributes.k2"]);
    let (tuples, submissions) = observed
        .measured(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.grouped", "group_by": keys }),
        )
        .await;
    assert_eq!(submissions, 2, "a grouped plot costs two statements");
    let series = list(&tuples["series"]);
    assert_eq!(series.len(), 4, "alike labels stay apart: {tuples}");
    for (k1, k2, value) in grouped {
        let expected = json!({ "attributes.k1": k1, "attributes.k2": k2 });
        let found = series
            .iter()
            .find(|series| series["group_values"] == expected)
            .unwrap_or_else(|| panic!("{expected} is plotted: {tuples}"));
        assert_eq!(plotted(found), [value], "{found}");
    }
    let (field, submissions) = observed
        .refused(
            capture,
            "metrics/series",
            json!({
                "metric_name": "obs.grouped",
                "group_by": ["attributes.k1", "attributes.k1"]
            }),
        )
        .await;
    assert_eq!((field.as_str(), submissions), ("group_by", 0));

    for (name, differences) in [
        ("obs.restarted", vec![5.0, 3.0, 5.0]),
        ("obs.level", vec![5.0, -12.0]),
    ] {
        let (plot, submissions) = observed
            .measured(
                capture,
                "metrics/series",
                json!({ "metric_name": name, "aggregation": "sum" }),
            )
            .await;
        assert_eq!(submissions, 1, "an ungrouped number costs one statement");
        assert_eq!(
            plotted(&plot["series"][0]),
            differences,
            "{name}: the first point is a baseline without a value"
        );
    }
    // Over ten hours all four points share one bucket.
    let total = observed
        .read(
            "metrics/series",
            json!({
                "from": observed.at - Duration::hours(10),
                "metric_name": "obs.restarted",
                "aggregation": "sum"
            }),
        )
        .await;
    assert_eq!(plotted(&total["series"][0]), [13.0], "{total}");

    let (overflow, submissions) = observed
        .measured(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.regions", "group_by": ["attributes.region"] }),
        )
        .await;
    assert_eq!(submissions, 2);
    assert_eq!(overflow["truncated"], true);
    assert_eq!(
        list(&overflow["series"])
            .iter()
            .map(|series| (
                series["group_values"]["attributes.region"].clone(),
                plotted(series)
            ))
            .collect::<Vec<_>>(),
        [20, 0, 1, 2, 3, 4, 5, 6, 7, 8]
            .map(|region| (json!(format!("r{region:02}")), vec![f64::from(region)])),
        "the most populated group, then ties by value"
    );

    let (flood, submissions) = observed
        .measured(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.flood", "aggregation": "sum" }),
        )
        .await;
    assert_eq!(submissions, 1);
    assert_eq!(
        plotted(&flood["series"][0]),
        [20_500.0],
        "no point is dropped"
    );
}

/// Histograms combine only over the same bounds: equally many but different
/// ones fail the whole plot instead of returning part of it. Their minimum
/// and maximum were never recorded, so both are refused, before any read when
/// the identity already says it is a histogram.
///
/// # Panics
/// Panics when a meaningless histogram value is returned.
#[tokio::test(flavor = "multi_thread")]
async fn histograms_refuse_incompatible_bounds_and_unrecorded_extremes() {
    let capture = StatementCapture::installed(HANDLERS);
    let observed = Observed::start("obs-histograms").await;
    let histogram = |name: &str, bounds: &[[f64; 2]]| {
        json!({
            "name": name,
            "histogram": {
                "aggregationTemporality": 1,
                "dataPoints": bounds
                    .iter()
                    .map(|bounds| json!({
                        "timeUnixNano": observed.nanos(0).to_string(),
                        "count": "4",
                        "sum": 40.0,
                        "bucketCounts": ["1", "2", "1"],
                        "explicitBounds": bounds
                    }))
                    .collect::<Vec<_>>()
            }
        })
    };
    observed
        .ingest(
            "metrics",
            vec![metrics_of(vec![
                histogram("obs.same", &[[10.0, 20.0], [10.0, 20.0]]),
                histogram("obs.skewed", &[[10.0, 20.0], [10.0, 30.0]]),
            ])],
        )
        .await;
    observed.flush().await;

    // Combined they hold 8 observations, 4 of them between 10 and 20, and the
    // median falls halfway through those.
    let (same, submissions) = observed
        .measured(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.same", "aggregation": "p50" }),
        )
        .await;
    assert_eq!(submissions, 2, "a histogram by name costs two statements");
    assert_eq!(same["effective_aggregation"], "p50");
    assert_eq!(plotted(&same["series"][0]), [15.0], "{same}");
    let executed_sql = same["executed_sql"]
        .as_str()
        .expect("histogram executed_sql");
    assert!(
        !executed_sql.contains("lag(") && !executed_sql.contains("OVER ("),
        "histogram execution must not run scalar window aggregation: {executed_sql}"
    );

    let (field, _) = observed
        .refused(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.skewed", "aggregation": "p50" }),
        )
        .await;
    assert_eq!(field, "metric_name", "different bounds do not combine");

    let identity = json!({
        "metric_name": "obs.same",
        "metric_type": "histogram",
        "temporality": "delta"
    });
    let (exact_same, exact_submissions) = observed
        .measured(
            capture,
            "metrics/series",
            json!({ "metric_name": "obs.same", "identity": identity, "aggregation": "p50" }),
        )
        .await;
    assert_eq!(
        exact_submissions, 1,
        "exact histogram identity costs one statement"
    );
    assert_eq!(plotted(&exact_same["series"][0]), [15.0], "{exact_same}");
    for aggregation in ["min", "max"] {
        let (field, submissions) = observed
            .refused(
                capture,
                "metrics/series",
                json!({
                    "metric_name": "obs.same",
                    "identity": identity,
                    "aggregation": aggregation
                }),
            )
            .await;
        assert_eq!((field.as_str(), submissions), ("aggregation", 0));
        let (field, _) = observed
            .refused(
                capture,
                "metrics/series",
                json!({ "metric_name": "obs.same", "aggregation": aggregation }),
            )
            .await;
        assert_eq!(field, "aggregation", "{aggregation} by name alone");
    }
}
