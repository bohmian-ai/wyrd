//! Usage reads over controlled Gateway calls against a real bound server.
//!
//! The calls run through the public ingress, settle, and land in Bifrost
//! before the typed usage operations read them, so a wrong classification,
//! price, or grant shows up as a differing figure rather than a stub.

use arrow::array::AsArray as _;
use chrono::{DateTime, DurationRound as _, SecondsFormat, TimeDelta, Utc};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};
use wyrd_runtime::{BifrostPermissionScope, BifrostSchemaScope, Permission, PermissionScope};
use wyrd_server_gateway::GatewayAdministration;
use wyrd_server_gateway::capture::call_capture_from_facts;
use wyrd_server_gateway::capture::capture_fixtures::refused_facts;
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::{GatewayUsageSummaryRequest, ModelRef};
use wyrd_testing::StatementCapture;
use wyrd_testing::gateway_capture::GatewayCapture;
use wyrd_testing::server_journeys::user;

use crate::harness::{Journey, api_key, chat, deploy_compatible, exchange, openai_code, refusal};

/// One chat completion route of the mock upstream.
const COMPLETIONS: &str = "/v1/chat/completions";

/// `at` as the wire carries it.
fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Sends `body` to `route` of `tenant`'s Gateway administration as `token`.
///
/// # Panics
/// Panics when the request cannot be sent or its answer is not JSON.
async fn read(
    journey: &Journey,
    token: &str,
    tenant: &str,
    route: &str,
    body: &Value,
) -> (u16, Value) {
    let response = journey
        .http
        .post(format!(
            "{}/v1/tenants/{tenant}/admin/gateway/{route}",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .json(body)
        .send()
        .await
        .expect("usage request sends");
    let status = response.status().as_u16();
    (status, response.json().await.expect("usage json"))
}

/// The answer of a usage read the administrator's own workspace admits.
///
/// # Panics
/// Panics when the read is refused.
async fn answer(journey: &Journey, route: &str, body: Value) -> Value {
    let (status, answer) = read(journey, &journey.admin, "test-tenant-1", route, &body).await;
    assert_eq!(status, 200, "{route} {body}: {answer}");
    answer
}

/// Every usage section and the model page agree on one controlled set of
/// calls: two succeeded at the price in force when each ran, one failed, two
/// refused (an unknown model and an exhausted rejecting budget), one
/// succeeded without a price, and one succeeded by falling back after an
/// attempt of unknown cost.
///
/// The historical call keeps its original price after a later version takes
/// effect. The combined section equals the separate counts and costs from one
/// analytical statement and no configuration statement. Controls reports the
/// exhausted budget from the same calls, including the fallback attempt the
/// analytics total leaves unknown. A caller without `gateway:read`, one
/// without Bifrost access, and one whose access covers another schema are
/// refused, and another workspace's administrator reads none of these calls.
///
/// # Panics
/// Panics when a call, a figure, a statement count, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_usage_reports_controlled_calls() {
    let capture = StatementCapture::installed(&["usage_summary", "usage_models"]);
    let journey = Journey::start().await;
    for prefix in ["/second", "/held"] {
        Mock::given(method("POST"))
            .and(path(format!("{prefix}{COMPLETIONS}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
            .mount(&journey.upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path(format!("/first{COMPLETIONS}")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-first", "/first").await;
    deploy_compatible(&journey, "acme-second", "/second").await;
    deploy_compatible(&journey, "acme-held", "/held").await;
    let price = |deployment: &str| {
        json!({
            "model": {"deployment": deployment, "model": "m"}, "version": "v1",
            "currency": "USD", "effective_at": "2020-01-01T00:00:00Z", "active": true,
            "rates": [
                {"dimension": "input_tokens", "unit": "1m_tokens", "price": "1000"},
                {"dimension": "output_tokens", "unit": "1m_tokens", "price": "1000"},
            ],
        })
    };
    let budget = json!([{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
                         "amount": "0.05", "currency": "USD"}]);
    journey
        .put(
            "governance-policy",
            json!({"limits": [], "budgets": budget,
                   "pricing": [price("acme-first"), price("acme-second")],
                   "unknown_cost": "allow_unpriced"}),
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let call = async |model: &str| {
        journey
            .post(COMPLETIONS, &bearer, &chat(model))
            .await
            .status()
            .as_u16()
    };

    assert_eq!(call("acme-second/m").await, 200, "priced by v1");
    let raised = answer_post(
        &journey,
        "model-prices",
        json!({
            "model": {"deployment": "acme-second", "model": "m"},
            "currency": "USD", "effective_at": wire(Utc::now()),
            "rates": [
                {"dimension": "input_tokens", "unit": "1m_tokens", "price": "2000"},
                {"dimension": "output_tokens", "unit": "1m_tokens", "price": "2000"},
            ],
        }),
    )
    .await;
    assert_eq!(raised["active"], true, "{raised}");
    assert_eq!(call("acme-second/m").await, 200, "priced by the raise");
    assert_eq!(call("acme-held/m").await, 200, "answered without a price");
    assert!(call("acme-first/m").await >= 500, "no sibling to answer");
    assert_eq!(call("acme-prompt/m").await, 404, "an unknown deployment");
    journey
        .put(
            "fallback-policy",
            json!({"rules": [{"scope": {"model": {"model": {"deployment": "acme-first", "model": "m"}}},
                              "candidates": [{"deployment": "acme-second", "model": "m"}]}]}),
        )
        .await;
    assert_eq!(call("acme-first/m").await, 200, "the fallback answers");
    journey.drain_calls().await;
    let mut rejecting = budget.clone();
    rejecting[0]["on_exhaustion"] = json!("reject");
    let patched = journey
        .http
        .patch(format!(
            "{}/v1/tenants/test-tenant-1/admin/gateway/governance-policy",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .json(&json!({"budgets": rejecting}))
        .send()
        .await
        .expect("budget patch sends");
    assert_eq!(patched.status().as_u16(), 200);
    refusal(
        journey
            .post(COMPLETIONS, &bearer, &chat("acme-second/m"))
            .await,
        429,
        "WYRD_GATEWAY_429_BUDGET_EXCEEDED",
        openai_code,
    )
    .await;

    let inspector = api_key(&journey.server, "usage-inspector", &["admin"]).await;
    journey.drain_calls().await;
    journey
        .captured_json(&inspector, "SELECT call_id FROM bifrost.gateway.calls", 7)
        .await;

    let to = Utc::now()
        .duration_trunc(TimeDelta::hours(1))
        .expect("hour truncates")
        + TimeDelta::hours(1);
    let from = to - TimeDelta::hours(24);
    let section = |section: &str| json!({"from": wire(from), "to": wire(to), "section": section});
    let summary = async |name: &str| answer(&journey, "usage/summary", section(name)).await;

    let counts = json!({"requests": 7, "failed": 1, "refused": 2, "unpriced": 2});
    // 15 tokens at 1000 and then at 2000 per million; the fallback's total is
    // unknown because its refused first attempt may have been billed.
    let costs = json!([{"currency": "USD", "amount": "0.045"}]);
    assert_eq!(summary("counts").await["counts"], counts);
    assert_eq!(summary("costs").await["costs"], costs);
    capture.take();
    let _ = capture.take_submissions();
    let totals = summary("totals").await;
    assert_eq!(
        totals,
        json!({"section": "totals", "counts": counts, "costs": costs})
    );
    assert_eq!(
        (capture.take_submissions(), lookups(capture)),
        (1, Vec::new()),
        "one analytical statement and no configuration or principal lookup"
    );

    let outcomes = summary("outcomes").await;
    assert_eq!(outcomes["interval_ms"], 3_600_000);
    let buckets = outcomes["buckets"].as_array().expect("buckets");
    assert_eq!(buckets.len(), 24);
    assert_eq!(
        buckets[0]["bucket_start"].as_str().map(str::parse),
        Some(Ok(from))
    );
    let sum = |name: &str| -> u64 { buckets.iter().filter_map(|b| b[name].as_u64()).sum() };
    assert_eq!(
        (sum("succeeded"), sum("failed"), sum("refused")),
        (4, 1, 2),
        "a refusal is never a failure"
    );
    let latency = summary("latency").await;
    for (bucket, calls) in latency["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .zip(buckets)
    {
        let any = ["succeeded", "failed", "refused"]
            .iter()
            .any(|name| calls[*name] != 0);
        assert_eq!(bucket["p95_seconds"].is_f64(), any, "{bucket} {calls}");
        assert_eq!(bucket["p50_seconds"].is_f64(), any, "{bucket} {calls}");
    }

    let window = json!({"from": wire(from), "to": wire(to)});
    let page = answer(&journey, "usage/models", window.clone()).await;
    let row = |deployment: &str| {
        page["models"]
            .as_array()
            .expect("models")
            .iter()
            .find(|row| row["deployment"] == deployment)
            .cloned()
            .unwrap_or_else(|| panic!("{deployment}: {page}"))
    };
    let names: Vec<&str> = page["models"]
        .as_array()
        .expect("models")
        .iter()
        .filter_map(|row| row["deployment"].as_str())
        .collect();
    assert_eq!(
        names,
        ["acme-first", "acme-held", "acme-prompt", "acme-second"]
    );
    let second = row("acme-second");
    assert_eq!(
        second["counts"],
        json!({"requests": 3, "failed": 0, "refused": 1, "unpriced": 0})
    );
    assert_eq!(second["costs"], costs);
    assert_eq!(second["tokens"]["input_tokens"], "22");
    assert_eq!(second["tokens"]["output_tokens"], "8");
    assert_eq!(
        row("acme-held")["counts"]["unpriced"],
        1,
        "an unpriced success is counted, never valued"
    );
    assert_eq!(row("acme-held")["costs"], json!([]));
    assert_eq!(
        row("acme-first")["counts"],
        json!({"requests": 2, "failed": 1, "refused": 0, "unpriced": 1}),
        "a fallback answer belongs to the deployment requested"
    );
    assert_eq!(row("acme-prompt")["counts"]["refused"], 1);

    let mut selected = section("totals");
    selected["deployment"] = json!("acme-held");
    assert_eq!(
        answer(&journey, "usage/summary", selected).await,
        json!({"section": "totals",
               "counts": {"requests": 1, "failed": 0, "refused": 0, "unpriced": 1},
               "costs": []})
    );
    let month = wyrd_spec::accounting::AccountingPeriod::CalendarMonthUtc
        .bounds(from)
        .expect("month");
    let unpriced = answer(
        &journey,
        "usage/summary",
        json!({"from": wire(month.0), "to": wire(month.1), "section": "unpriced"}),
    )
    .await;
    let expected = if month.1 >= to { 2 } else { 0 };
    assert_eq!(
        unpriced,
        json!({"section": "unpriced", "calls": expected}),
        "the month holds every call unless it began today"
    );

    let controls: Value = journey
        .http
        .get(format!(
            "{}/v1/tenants/test-tenant-1/admin/gateway/views/controls",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .send()
        .await
        .expect("controls request sends")
        .json()
        .await
        .expect("controls json");
    let quota = &controls["quotas"][0];
    assert_eq!(
        quota["consumed"], "0.075",
        "the budget also charges the fallback attempt's known cost: {quota}"
    );
    assert_eq!(quota["remaining"], "0");
    assert_eq!(quota["refusal_code"], "WYRD_GATEWAY_429_BUDGET_EXCEEDED");

    for body in [
        json!({"from": wire(from), "to": wire(to + TimeDelta::hours(1)), "section": "counts"}),
        json!({"from": wire(from), "to": wire(to), "section": "unpriced"}),
        json!({"from": wire(from), "to": wire(to), "section": "everything"}),
    ] {
        let (status, refused) = read(
            &journey,
            &journey.admin,
            "test-tenant-1",
            "usage/summary",
            &body,
        )
        .await;
        assert_eq!(
            (status, &refused["code"]),
            (400, &json!("WYRD_GATEWAY_400_INVALID_CONFIGURATION")),
            "{body}"
        );
    }

    let ungranted = viewer(&journey, "gateway_only", &[]).await;
    let elsewhere = viewer(&journey, "gateway_and_logs", &[logs_read()]).await;
    let _ = capture.take_submissions();
    for (route, body) in [
        ("usage/summary", section("totals")),
        ("usage/models", window.clone()),
    ] {
        for token in [&journey.reader, &ungranted] {
            let (status, refused) = read(&journey, token, "test-tenant-1", route, &body).await;
            assert_eq!(
                (status, &refused["code"]),
                (403, &json!("WYRD_PERMISSION_403_DENIED_RBAC")),
                "{route} without gateway:read or any Bifrost access"
            );
        }
        assert_eq!(capture.take_submissions(), 0, "refused before any query");
        let (status, refused) = read(&journey, &elsewhere, "test-tenant-1", route, &body).await;
        assert_eq!(
            (status, &refused["code"]),
            (403, &json!("WYRD_VALA_403_QUERY_FORBIDDEN")),
            "{route} without the call table's grant"
        );
        let _ = capture.take_submissions();
    }
    foreign_workspace(&journey, &section("totals")).await;
    journey.server.shutdown().await.expect("server shuts down");
}

/// Another workspace's administrator reads none of this one's calls.
///
/// # Panics
/// Panics when the read is refused or counts a foreign call.
async fn foreign_workspace(journey: &Journey, body: &Value) {
    let server = &journey.server;
    let other = server.seed_tenant("usage-other").await.expect("tenant");
    let service = server
        .bootstrap_service_in_tenant(other, "other-admin", &["admin"])
        .await
        .expect("service bootstraps");
    let token = exchange(server, service.api_key().expect("service key")).await;
    let (status, answered) = read(journey, &token, "usage-other", "usage/summary", body).await;
    assert_eq!((status, &answered), (200, &nothing()));
}

/// The `PostgreSQL` statements a usage read issued for itself since the last
/// take.
///
/// Oracle rereads its own cut of the call table once after newly recorded
/// calls are published, inside the one analytical statement, so that
/// read-through is not a configuration or principal lookup.
fn lookups(capture: &StatementCapture) -> Vec<String> {
    capture
        .take()
        .into_iter()
        .map(|(_, sql)| sql)
        .filter(|sql| !sql.contains("vala.oracle_read_table_cut("))
        .collect()
}

/// The combined section of a workspace without a recorded call.
fn nothing() -> Value {
    json!({"section": "totals",
           "counts": {"requests": 0, "failed": 0, "refused": 0, "unpriced": 0},
           "costs": []})
}

/// Bifrost read access to the logs schema alone.
fn logs_read() -> Permission {
    Permission {
        scope: PermissionScope::Bifrost(BifrostPermissionScope::Schema(BifrostSchemaScope {
            catalog: "bifrost".to_owned(),
            schema: "logs".to_owned(),
        })),
        ..Permission::bifrost_query_read()
    }
}

/// An access token of a new service whose new role `role` holds
/// `gateway:read` and `grants`.
///
/// # Panics
/// Panics when the role or service cannot be created.
async fn viewer(journey: &Journey, role: &str, grants: &[Permission]) -> String {
    let mut permissions = vec![Permission::gateway_read()];
    permissions.extend_from_slice(grants);
    journey
        .server
        .seed_role(role, &permissions)
        .await
        .expect("viewer role seeds");
    exchange(
        &journey.server,
        &api_key(&journey.server, role, &[role]).await,
    )
    .await
}

/// Posts one administration document at `route` as the administrator.
///
/// # Panics
/// Panics when the request fails or is refused.
async fn answer_post(journey: &Journey, route: &str, body: Value) -> Value {
    let (status, answered) = read(journey, &journey.admin, "test-tenant-1", route, &body).await;
    assert!((200..300).contains(&status), "{route}: {status} {answered}");
    answered
}

/// Stages one refused call for each of `models` at `started_at` on the
/// server's own recording outbox.
///
/// # Panics
/// Panics when a model address or a row is invalid.
fn stage(journey: &Journey, tenant: DataTenantId, started_at: DateTime<Utc>, models: &[String]) {
    for model in models {
        let requested = ModelRef::from_projection(model).expect("model address");
        let row = call_capture_from_facts(refused_facts(tenant, requested, started_at))
            .expect("the call row projects");
        let outbox = journey.server.state().bifrost.scribe_outbox();
        assert!(outbox.stage(tenant, row), "the outbox takes the row");
    }
}

/// Waits until `expected` recorded calls are readable.
///
/// # Panics
/// Panics when they do not land.
async fn landed(journey: &Journey, inspector: &secrecy::SecretString, expected: usize) {
    journey
        .captured_json(
            inspector,
            "SELECT call_id FROM bifrost.gateway.calls",
            expected,
        )
        .await;
}

/// Before any call is recorded the administrator reads zero and a caller
/// without a grant on recorded calls is refused, never answered zero.
///
/// The model page costs one statement when empty and three otherwise, the
/// same for one model as for fifty, and pages 51 models in both directions
/// without repeating or losing one. A cursor from another window or
/// deployment is refused. A summary section costs one statement at either
/// size, and its scan opens only the hourly files its window covers.
///
/// # Panics
/// Panics when a page, a statement count, a cursor refusal, or an opened
/// file differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_usage_pages_models_within_its_budget() {
    let capture = StatementCapture::installed(&["usage_summary", "usage_models"]);
    let journey = Journey::start().await;
    let tenant = journey.server.data_tenant_id();
    let inspector = api_key(&journey.server, "usage-inspector", &["admin"]).await;
    let to = Utc::now()
        .duration_trunc(TimeDelta::hours(1))
        .expect("hour truncates");
    let from = to - TimeDelta::hours(24);
    let window = json!({"from": wire(from), "to": wire(to)});
    let mut totals = window.clone();
    totals["section"] = json!("totals");
    assert_eq!(
        answer(&journey, "usage/summary", totals.clone()).await,
        nothing()
    );
    let viewer = viewer(&journey, "gateway_and_logs", &[logs_read()]).await;
    let (status, refused) =
        read(&journey, &viewer, "test-tenant-1", "usage/summary", &totals).await;
    assert_eq!(status, 403, "a refusal is never zero calls: {refused}");

    let models: Vec<String> = (0..51).map(|index| format!("board/m{index:02}")).collect();
    let before = from - TimeDelta::hours(30);
    stage(&journey, tenant, before, &models[..1]);
    stage(&journey, tenant, from + TimeDelta::hours(3), &models[..1]);
    landed(&journey, &inspector, 2).await;

    let page = async |cursor: Option<&str>| {
        let mut body = window.clone();
        if let Some(cursor) = cursor {
            body["cursor"] = json!(cursor);
        }
        let _ = capture.take_submissions();
        capture.take();
        let answered = answer(&journey, "usage/models", body).await;
        assert_eq!(
            lookups(capture),
            Vec::<String>::new(),
            "no configuration statement"
        );
        let names: Vec<String> = answered["models"]
            .as_array()
            .expect("models")
            .iter()
            .map(|row| {
                format!(
                    "{}/{}",
                    row["deployment"].as_str().expect("deployment"),
                    row["model"].as_str().expect("model")
                )
            })
            .collect();
        (capture.take_submissions(), names, answered)
    };
    let (statements, names, _) = page(None).await;
    assert_eq!((statements, names), (3, models[..1].to_vec()));

    let mut empty = window.clone();
    empty["deployment"] = json!("absent");
    let _ = capture.take_submissions();
    let unmatched = answer(&journey, "usage/models", empty).await;
    assert_eq!(unmatched["models"], json!([]));
    assert_eq!(unmatched["next"], Value::Null);
    assert_eq!(capture.take_submissions(), 1, "an empty page enriches none");

    stage(&journey, tenant, from + TimeDelta::hours(9), &models[1..]);
    landed(&journey, &inspector, 52).await;
    let (statements, first, answered) = page(None).await;
    assert_eq!((statements, first), (3, models[..50].to_vec()));
    assert_eq!(answered["previous"], Value::Null);
    let next = answered["next"].as_str().expect("a following page");
    let (statements, second, answered) = page(Some(next)).await;
    assert_eq!((statements, second), (3, models[50..].to_vec()));
    assert_eq!(answered["next"], Value::Null, "the last page");
    let previous = answered["previous"].as_str().expect("a preceding page");
    let (statements, back, answered) = page(Some(previous)).await;
    assert_eq!((statements, back), (3, models[..50].to_vec()));
    assert_eq!(answered["previous"], Value::Null, "the first page again");
    assert_eq!(answered["next"].as_str(), Some(next));

    for (field, value) in [
        ("from", json!(wire(from - TimeDelta::days(6)))),
        ("deployment", json!("board")),
    ] {
        let mut body = window.clone();
        body[field] = value;
        body["cursor"] = json!(next);
        let (status, refused) = read(
            &journey,
            &journey.admin,
            "test-tenant-1",
            "usage/models",
            &body,
        )
        .await;
        assert_eq!(
            (status, &refused["details"]["field"]),
            (400, &json!("cursor"))
        );
    }

    let request: GatewayUsageSummaryRequest =
        serde_json::from_value(json!({"from": wire(from), "to": wire(to), "section": "counts"}))
            .expect("summary request");
    let _ = capture.take_submissions();
    let counts = answer(&journey, "usage/summary", json!(request)).await;
    assert_eq!(
        counts["counts"]["refused"], 51,
        "the earlier call is outside"
    );
    assert_eq!(capture.take_submissions(), 1);
    opened_files(&journey, tenant, &request).await;
    journey.server.shutdown().await.expect("server shuts down");
}

/// Asserts the counts section opens exactly the published hourly files of
/// its window, some but not all of the table's.
///
/// # Panics
/// Panics when the plan cannot be read or the scan opens another file.
async fn opened_files(
    journey: &Journey,
    tenant: DataTenantId,
    request: &GatewayUsageSummaryRequest,
) {
    let files = journey
        .server
        .published_hot_files_for_test(tenant, "bifrost.gateway", "calls")
        .await
        .expect("published call files are inspectable");
    let in_range = files
        .iter()
        .filter(|file| {
            (request.from..request.to).contains(&file.promotion_record.partition.time.start_utc())
        })
        .count();
    assert!(
        0 < in_range && in_range < files.len(),
        "{} files",
        files.len()
    );
    let caller = user(tenant, [Permission::bifrost_query_read()]);
    let plan = GatewayAdministration::new(journey.server.state().gateway_state())
        .explain_usage_counts(&caller, request)
        .await
        .expect("the counts section explains");
    let executed: String = plan
        .iter()
        .flat_map(|batch| {
            let text = |name: &str| {
                batch
                    .column_by_name(name)
                    .and_then(|column| column.as_string_opt::<i32>())
                    .expect("an EXPLAIN text column")
                    .clone()
            };
            let (kinds, plans) = (text("plan_type"), text("plan"));
            (0..batch.num_rows())
                .filter(|&row| kinds.value(row) == "Plan with Metrics")
                .map(|row| plans.value(row).to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    let opened: Option<usize> = executed
        .split("files_opened=")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|count| count.parse().ok());
    assert_eq!(opened, Some(in_range), "{executed}");
}
