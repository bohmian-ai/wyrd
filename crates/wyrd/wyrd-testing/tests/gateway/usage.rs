//! Usage reads over controlled Gateway calls against a real bound server.
//!
//! The calls run through the public ingress, settle, and land in Bifrost
//! before the typed usage operations read them, so a wrong classification,
//! price, or grant shows up as a differing figure rather than a stub.

use std::time::Duration;

use arrow::array::{AsArray as _, RecordBatch};
use bifrost_oracle::resources::OracleQueryPark;
use chrono::{DateTime, DurationRound as _, SecondsFormat, TimeDelta, Utc};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};
use wyrd_runtime::{BifrostPermissionScope, BifrostSchemaScope, Permission, PermissionScope};
use wyrd_server_gateway::GatewayAdministration;
use wyrd_server_gateway::capture::call_capture_from_facts;
use wyrd_server_gateway::capture::capture_fixtures::refused_facts;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::{AccountingPeriod, Decimal};
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_USAGE_MODEL_PAGE, GatewayCallOutcome, GatewayModelUsage,
    GatewayUsageModelsRequest, GatewayUsageSummaryRequest, ModelRef,
};
use wyrd_testing::StatementCapture;
use wyrd_testing::gateway_capture::GatewayCapture;
use wyrd_testing::server_journeys::user;

use crate::harness::{
    Journey, api_key, chat, deploy_compatible, exchange, openai_code, refusal, tokens,
};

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
    let month = AccountingPeriod::CalendarMonthUtc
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

    let controls = controls(&journey).await;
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

/// Stages one priced and one unpriced answered call for each of `models` at
/// `started_at` on the server's own recording outbox.
///
/// # Panics
/// Panics when a model address or a row is invalid.
fn stage(journey: &Journey, tenant: DataTenantId, started_at: DateTime<Utc>, models: &[String]) {
    for (model, priced) in models
        .iter()
        .flat_map(|model| [(model, true), (model, false)])
    {
        let requested = ModelRef::from_projection(model).expect("model address");
        let mut row = call_capture_from_facts(refused_facts(tenant, requested, started_at))
            .expect("the call row projects");
        // The one fixture dated in the past is a refusal; make it an answer.
        let call = &mut row.payload;
        (call.refused, call.outcome, call.error_code) =
            (false, GatewayCallOutcome::Succeeded, None);
        call.usage = serde_json::from_value(tokens(11, 4)).expect("usage amounts");
        if priced {
            call.cost = Some(Decimal::new("0.5").expect("cost"));
            call.currency = Some(CurrencyCode::new("USD").expect("currency"));
            call.pricing_versions = ["v1".to_owned()].into();
        }
        let outbox = journey.server.state().bifrost.scribe_outbox();
        assert!(outbox.stage(tenant, row), "the outbox takes the row");
    }
}

/// Asserts `section` reports one priced and one unpriced answered call for
/// each of `models` models in its window, or of `month` models in its month.
///
/// # Panics
/// Panics when a figure differs.
fn populated(section: &Value, models: u32, month: u32) {
    let counts = json!({"requests": 2 * models, "failed": 0, "refused": 0, "unpriced": models});
    let costs = || {
        let [cost] = section["costs"].as_array().expect("costs").as_slice() else {
            panic!("one currency: {section}");
        };
        let amount: f64 = cost["amount"]
            .as_str()
            .and_then(|amount| amount.parse().ok())
            .expect("amount");
        assert_eq!(cost["currency"], "USD");
        assert!((amount - f64::from(models) / 2.0).abs() < 1e-9, "{section}");
    };
    let buckets = || section["buckets"].as_array().expect("buckets").iter();
    match section["section"].as_str().expect("section") {
        "counts" => assert_eq!(section["counts"], counts),
        "costs" => costs(),
        "totals" => {
            assert_eq!(section["counts"], counts);
            costs();
        }
        "outcomes" => assert_eq!(
            buckets()
                .filter_map(|bucket| bucket["succeeded"].as_u64())
                .sum::<u64>(),
            u64::from(2 * models),
            "{section}"
        ),
        "latency" => assert!(
            buckets().any(|bucket| bucket["p50_seconds"].is_number()),
            "{section}"
        ),
        "unpriced" => assert_eq!(section["calls"], month),
        other => panic!("unexpected section {other}"),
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
/// deployment is refused. Every summary section costs one statement and
/// reports every call at either size. No usage read issues a configuration
/// statement, which the same capture does see from the controls view. Each
/// statement's scan opens only the hourly files its window covers, a
/// following page skips the file that holds only earlier models, a selected
/// deployment skips the file that holds only another one's calls, and a page
/// keeps no more than its groups.
///
/// # Panics
/// Panics when a page, a figure, a statement count, a cursor refusal, or an
/// opened file differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_usage_pages_models_within_its_budget() {
    let capture = StatementCapture::installed(&["usage_summary", "usage_models", "controls_view"]);
    let journey = Journey::start().await;
    let tenant = journey.server.data_tenant_id();
    let inspector = api_key(&journey.server, "usage-inspector", &["admin"]).await;
    // A day within one UTC month, so the month's section holds all its calls.
    let now = Utc::now()
        .duration_trunc(TimeDelta::hours(1))
        .expect("hour truncates");
    let day = TimeDelta::hours(24);
    let (this_month, _) = AccountingPeriod::CalendarMonthUtc
        .bounds(now)
        .expect("month");
    let to = if now - day < this_month {
        this_month
    } else {
        now
    };
    let from = to - day;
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
    landed(&journey, &inspector, 4).await;
    let month = AccountingPeriod::CalendarMonthUtc
        .bounds(from)
        .expect("month");
    let mut requests: Vec<GatewayUsageSummaryRequest> = [
        "counts", "costs", "totals", "outcomes", "latency", "unpriced",
    ]
    .into_iter()
    .map(|section| {
        let (from, to) = if section == "unpriced" {
            month
        } else {
            (from, to)
        };
        serde_json::from_value(json!({"from": wire(from), "to": wire(to), "section": section}))
            .expect("summary request")
    })
    .collect();
    // The call before the day may still be in its month.
    let earlier = u32::from(month.0 <= before);
    let sections = async |requests: &[GatewayUsageSummaryRequest], models: u32| {
        for request in requests {
            let _ = (capture.take_submissions(), capture.take());
            let answered = answer(&journey, "usage/summary", json!(request)).await;
            populated(&answered, models, models + earlier);
            assert_eq!(
                (capture.take_submissions(), lookups(capture)),
                (1, Vec::new()),
                "{:?}",
                request.section
            );
        }
    };
    sections(&requests, 1).await;
    let _ = capture.take();
    controls(&journey).await;
    assert!(
        !lookups(capture).is_empty(),
        "the capture sees a configuration read"
    );
    assert_eq!(capture.take_submissions(), 0, "the view reads no calls");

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
    landed(&journey, &inspector, 104).await;
    sections(&requests, 51).await;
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

    opened_files(&journey, tenant, &requests, &window, Some(next), 0).await;

    // An hour of the day that holds only another deployment's calls.
    let unrelated = ["other/m00".to_owned()];
    stage(&journey, tenant, from + TimeDelta::hours(15), &unrelated);
    landed(&journey, &inspector, 106).await;
    let board = ModelRef::from_projection(&models[0])
        .expect("model address")
        .deployment;
    let mut selected = window.clone();
    selected["deployment"] = json!(board);
    for request in &mut requests {
        request.deployment = Some(board.clone());
    }
    sections(&requests, 51).await;
    opened_files(&journey, tenant, &requests, &selected, None, 1).await;
    journey.server.shutdown().await.expect("server shuts down");
}

/// Asserts every usage statement opens exactly the published hourly files of
/// its window except the `unrelated` ones, which hold no call of the selected
/// deployment. The day's window covers some but not all published files. The
/// statements are each of `requests`, and the page, token and cost statements
/// of the first model page of `window` and of the one after `next`, if given.
///
/// # Panics
/// Panics when a plan cannot be read or a scan opens another file.
async fn opened_files(
    journey: &Journey,
    tenant: DataTenantId,
    requests: &[GatewayUsageSummaryRequest],
    window: &Value,
    next: Option<&str>,
    unrelated: usize,
) {
    let files = journey
        .server
        .published_hot_files_for_test(tenant, "bifrost.gateway", "calls")
        .await
        .expect("published call files are inspectable");
    let in_range = |from: DateTime<Utc>, to: DateTime<Utc>| {
        files
            .iter()
            .filter(|file| (from..to).contains(&file.promotion_record.partition.time.start_utc()))
            .count()
    };
    let caller = user(
        tenant,
        [Permission::bifrost_query_read(), Permission::gateway_read()],
    );
    let gateway = GatewayAdministration::new(journey.server.state().gateway_state());
    for request in requests {
        let plan = gateway
            .explain_usage_summary(&caller, request)
            .await
            .expect("the section explains");
        assert_eq!(
            files_opened(&executed(&plan)),
            in_range(request.from, request.to) - unrelated,
            "{:?}",
            request.section
        );
    }
    for cursor in std::iter::once(None).chain(next.map(Some)) {
        let mut body = window.clone();
        body["cursor"] = json!(cursor);
        let shown = answer(journey, "usage/models", body.clone()).await;
        let shown: Vec<GatewayModelUsage> =
            serde_json::from_value(shown["models"].clone()).expect("model rows");
        let request: GatewayUsageModelsRequest =
            serde_json::from_value(body).expect("models request");
        let covered = in_range(request.from, request.to);
        let expected = covered - unrelated;
        assert!(
            0 < expected && covered < files.len(),
            "{} files",
            files.len()
        );
        let plans = gateway
            .explain_usage_models(&caller, &request, &shown)
            .await
            .expect("the model page explains");
        // The earlier hour holds only the first model, so what follows the
        // first page never opens it.
        let opened = if request.cursor.is_some() {
            expected - 1
        } else {
            expected
        };
        for plan in &plans {
            assert_eq!(files_opened(&executed(plan)), opened);
        }
        let page = executed(&plans[0]);
        assert!(
            page.contains(&format!("TopK(fetch={})", GATEWAY_USAGE_MODEL_PAGE + 1)),
            "only one page of groups is kept: {page}"
        );
    }
}

/// The executed text of an analyzed `plan`.
///
/// # Panics
/// Panics when `plan` is not an EXPLAIN result.
fn executed(plan: &[RecordBatch]) -> String {
    plan.iter()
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
        .collect()
}

/// How many files the one scan of the `executed` plan opened.
///
/// # Panics
/// Panics when the plan holds another number of scans or reports no files.
fn files_opened(executed: &str) -> usize {
    let scans: Vec<&str> = executed.split("files_opened=").skip(1).collect();
    assert_eq!(scans.len(), 1, "one scan of the calls: {executed}");
    scans[0]
        .split(',')
        .next()
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("{executed}"))
}

/// The controls view as the administrator.
///
/// # Panics
/// Panics when the view is refused.
async fn controls(journey: &Journey) -> Value {
    let response = journey
        .http
        .get(format!(
            "{}/v1/tenants/test-tenant-1/admin/gateway/views/controls",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .send()
        .await
        .expect("controls request sends");
    assert_eq!(response.status().as_u16(), 200);
    response.json().await.expect("controls json")
}

/// The model page reads its page first and then both enrichments at once,
/// and a caller revoked while those run receives neither the page already
/// read nor any part of it, though a single failed enrichment would leave
/// the page usable.
///
/// The caller is revoked through the public route after the page statement
/// completed, while both enrichment statements hold their first rows.
///
/// # Panics
/// Panics when the statements overlap differently, the intact caller is
/// refused, or the revoked one receives any usage.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_usage_refuses_a_caller_revoked_mid_read() {
    /// Longest a statement takes to reach its park.
    const WAIT: Duration = Duration::from_secs(30);
    let journey = Journey::start().await;
    let server = &journey.server;
    let inspector = api_key(server, "usage-inspector", &["admin"]).await;
    let to = Utc::now()
        .duration_trunc(TimeDelta::hours(1))
        .expect("hour truncates");
    let from = to - TimeDelta::hours(24);
    let window = json!({"from": wire(from), "to": wire(to)});
    stage(
        &journey,
        server.data_tenant_id(),
        from + TimeDelta::hours(3),
        &["board/m00".to_owned()],
    );
    landed(&journey, &inspector, 2).await;
    server
        .seed_role(
            "usage_reader",
            &[Permission::gateway_read(), Permission::bifrost_query_read()],
        )
        .await
        .expect("role seeds");
    let service = server
        .bootstrap_service("usage-reader", &["usage_reader"])
        .await
        .expect("service bootstraps");
    let token = exchange(server, service.api_key().expect("service key")).await;

    for revoked in [false, true] {
        let [page, first, second] =
            std::array::from_fn(|_| server.park_next_query_after_rows().expect("park"));
        let entered = async |park: &OracleQueryPark| {
            tokio::time::timeout(WAIT, park.wait_entered())
                .await
                .expect("the statement reaches its rows");
        };
        let answered = tokio::join!(
            read(&journey, &token, "test-tenant-1", "usage/models", &window),
            async {
                entered(&page).await;
                assert!(
                    tokio::time::timeout(Duration::from_millis(500), first.wait_entered())
                        .await
                        .is_err(),
                    "no enrichment starts before the page is read"
                );
                page.resume();
                // Neither resumes until both hold rows, so they overlap.
                entered(&first).await;
                entered(&second).await;
                if revoked {
                    revoke(&journey, service.id().as_uuid()).await;
                }
                first.resume();
                second.resume();
            }
        )
        .0;
        let (status, body) = answered;
        if revoked {
            assert_eq!(
                (status, &body["code"]),
                (401, &json!("WYRD_PERMISSION_401_UNAUTHENTICATED")),
                "{body}"
            );
            assert!(!body.to_string().contains("m00"), "{body}");
        } else {
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["models"][0]["model"], "m00");
            assert_eq!(
                (&body["tokens_problem"], &body["costs_problem"]),
                (&Value::Null, &Value::Null)
            );
        }
    }
    journey.server.shutdown().await.expect("server shuts down");
}

/// Revokes the Service account `principal` through the public route.
///
/// # Panics
/// Panics when the administrator is refused.
async fn revoke(journey: &Journey, principal: uuid::Uuid) {
    let response = journey
        .http
        .post(format!(
            "{}/v1/tenants/test-tenant-1/principals/{principal}/revoke",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .json(&json!({"principal_kind": "service", "reason": "the reader retires"}))
        .send()
        .await
        .expect("revocation sends");
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.expect("revocation body")
    );
}
