//! Failover, limit, and cancellation journeys against a real bound server.
//!
//! These cover the call lifecycle a successful journey never reaches: a
//! deployment that refuses retryably hands the call to its sibling, an
//! administered limit refuses the next call before any dispatch, and a caller
//! that goes away mid-call still leaves settled accounting behind. The
//! gateway's latency telemetry is proven over the same lifecycle: what the
//! server spent, what it waited on its provider, and the overhead between.
//!
//! A draining server's `503` refusal is not observable through the
//! public surface — the listener is shut down gracefully, so the connection is
//! simply refused. That refusal, and the terminal error frame an open stream
//! receives on drain, are proven in-process by
//! `wyrd_server::components::gateway::pg_invocation_tests::gateway_onboards_compatible_provider_at_runtime`,
//! which drives the same handlers over real HTTP dispatch.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures_util::StreamExt as _;
use secrecy::SecretString;
use serde_json::{Value, json};
use vala_bifrost_redux::catalog::{TableRef, TenantTableBinding};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PLATFORM_AUDIT_PRINCIPAL;
use wyrd_testing::Bootstrap;
use wyrd_testing::bifrost::shared_process_telemetry_for_test;
use wyrd_testing::gateway_capture::{GatewayCapture, PacedUpstream, Pacing};
use wyrd_testing::kms::TransitFixture;
use wyrd_testing::release_server::{Histogram, Metrics};

use crate::harness::{
    INVOKER_ROLE, Journey, PROVIDER_KEY, api_key, openai_code, refusal, tokens,
    within_one_limit_window,
};

/// Address the failover call requests; its fallback is `acme-second/m`.
const PROJECTION: &str = "acme-first/m";

/// How long the timed upstream holds every answer, so provider wait is
/// distinguishable from the gateway's own work.
const UPSTREAM_DELAY: Duration = Duration::from_millis(50);

/// Request-path phases every governed call of the timing journey records.
const CALL_PHASES: [&str; 10] = [
    "authenticate",
    "parse",
    "snapshot",
    "authorize",
    "route",
    "admit",
    "credential",
    "translate",
    "account",
    "capture",
];

/// One Chat Completions request body addressing `model`.
fn chat(model: &str) -> Value {
    json!({
        "model": model,
        "max_completion_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

/// Stores one `openai_compatible` deployment named `name` serving any model,
/// whose routes live under `prefix` of the journey's mock upstream.
///
/// The adapter needs no upstream credential, so the deployment authenticates
/// with `none` and the mock records exactly what the gateway sent.
async fn deploy_compatible(journey: &Journey, name: &str, prefix: &str) {
    journey
        .put(
            &format!("provider-deployments/{name}"),
            json!({
                "name": name,
                "adapter": {"openai_compatible": {
                    "base_url": format!("{}{prefix}/v1", journey.upstream.uri()),
                }},
                "auth": "none",
                "capabilities": ["chat_completions"],
            }),
        )
        .await;
}

/// Proves deployment failover and an administered rate limit through the
/// public server.
///
/// The requested deployment falls back to a sibling; the first provider exchange of the
/// call refuses with a retryable `503`, so the call completes on the sibling
/// deployment and the caller never sees the refusal. Both attempts are
/// captured on the call row, and because the refused attempt reached its
/// provider with no reported usage the call total stays unknown rather than
/// understating what the refused exchange may have consumed. A tenant limit of one request per
/// minute then refuses the next call with the stable limit code and dispatches
/// nothing.
///
/// # Panics
/// Panics when a status, body, captured row, or dispatch-count expectation
/// fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_retryable_refusal_fails_over_and_a_limit_refuses_before_dispatch() {
    let journey = Journey::start().await;
    journey.capture_metadata().await;
    // Exactly one provider exchange refuses retryably: the requested
    // deployment's, since it is always attempted first.
    Mock::given(method("POST"))
        .and(path("/first/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(503).set_body_json(
                json!({"error": {"message": "upstream busy", "type": "server_error"}}),
            ),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&journey.upstream)
        .await;
    for prefix in ["/first", "/second"] {
        Mock::given(method("POST"))
            .and(path(format!("{prefix}/v1/chat/completions")))
            .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
            .with_priority(2)
            .mount(&journey.upstream)
            .await;
    }
    deploy_compatible(&journey, "acme-first", "/first").await;
    deploy_compatible(&journey, "acme-second", "/second").await;
    journey
        .put(
            "fallback-policy",
            json!({"rules": [{"scope": {"model": {"model": {"deployment": "acme-first", "model": "m"}}},
                              "candidates": [{"deployment": "acme-second", "model": "m"}]}]}),
        )
        .await;
    // Administered before any call, so the limit counts this journey's own
    // calls: the failover call is the tenant's one admitted request.
    journey
        .put(
            "governance-policy",
            json!({
                "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": 1,
                            "tokens_per_minute": null, "concurrent_calls": null}],
                "budgets": [],
                "pricing": [],
                "unknown_cost": "allow_unpriced",
            }),
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];

    // Both calls must share one fixed per-minute window; the capture check
    // between them takes a few seconds.
    within_one_limit_window(Duration::from_secs(30)).await;
    let answered = journey
        .post("/v1/chat/completions", &bearer, &chat(PROJECTION))
        .await;
    assert_eq!(
        answered.status().as_u16(),
        200,
        "a retryable refusal never reaches the caller"
    );
    assert_eq!(
        answered.json::<Value>().await.expect("answer json"),
        GatewayCapture::completion(),
        "the sibling deployment's answer is the caller's"
    );
    assert_eq!(
        journey.upstream_calls().await.len(),
        2,
        "the refused attempt and the completing one both dispatched"
    );
    assert_eq!(
        journey.settled_calls(1).await,
        vec![(2, Value::Null)],
        "the call is captured once with both attempts; a dispatched attempt \
         whose usage the provider never reported leaves the call total \
         unknown rather than understated"
    );

    let dispatched = journey.upstream_calls().await.len();
    refusal(
        journey
            .post("/v1/chat/completions", &bearer, &chat(PROJECTION))
            .await,
        429,
        "WYRD_GATEWAY_429_LIMIT_EXCEEDED",
        openai_code,
    )
    .await;
    assert_eq!(
        journey.upstream_calls().await.len(),
        dispatched,
        "a limited call reaches no provider"
    );
}

/// Proves Gateway budgets charge and refuse per target through the public
/// server, with a real provider exchange, fallback, and settlement.
///
/// A rejecting budget on the requested deployment cannot cover the call's
/// bounded cost, so admission removes that candidate and the call is
/// answered by its fallback deployment; only the fallback's provider is
/// called. Report-only budgets far past their amounts still admit. Status
/// then reports each budget with its own target: the fallback's actual cost
/// on the tenant-wide and fallback-model budgets, nothing on the rejecting
/// deployment budget, and a refusal code only for the budget that rejects.
/// Once a rejecting tenant-wide budget is exhausted, the next call is
/// refused with the stable budget code before any provider is called.
///
/// # Panics
/// Panics when a status, body, quota, refusal code, or dispatch-count
/// expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_budgets_fall_back_and_report_per_target() {
    let journey = Journey::start().await;
    for prefix in ["/first", "/second"] {
        Mock::given(method("POST"))
            .and(path(format!("{prefix}/v1/chat/completions")))
            .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
            .mount(&journey.upstream)
            .await;
    }
    deploy_compatible(&journey, "acme-first", "/first").await;
    deploy_compatible(&journey, "acme-second", "/second").await;
    journey
        .put(
            "fallback-policy",
            json!({"rules": [{"scope": {"model": {"model": {"deployment": "acme-first", "model": "m"}}},
                              "candidates": [{"deployment": "acme-second", "model": "m"}]}]}),
        )
        .await;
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
    let pricing = json!([price("acme-first"), price("acme-second")]);
    let budgets = json!([
        {"subject": "tenant", "target": "all", "period": "calendar_day_utc",
         "amount": "0.000001", "currency": "USD"},
        {"subject": "tenant", "target": {"deployment": {"deployment": "acme-first"}},
         "period": "calendar_day_utc", "amount": "0.000001", "currency": "USD",
         "on_exhaustion": "reject"},
        {"subject": "tenant",
         "target": {"model": {"model": {"deployment": "acme-second", "model": "m"}}},
         "period": "calendar_day_utc", "amount": "100", "currency": "USD"},
    ]);
    journey
        .put(
            "governance-policy",
            json!({"limits": [], "budgets": budgets, "pricing": pricing,
                   "unknown_cost": "allow_unpriced"}),
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];

    let answered = journey
        .post("/v1/chat/completions", &bearer, &chat(PROJECTION))
        .await;
    assert_eq!(answered.status().as_u16(), 200);
    let sent: Vec<String> = journey
        .upstream_calls()
        .await
        .iter()
        .map(|call| call.url.path().to_owned())
        .collect();
    assert_eq!(
        sent,
        ["/second/v1/chat/completions"],
        "the exhausted rejecting budget's deployment is never called"
    );

    // The fallback's 11 input and 4 output tokens at 1000 per million.
    let status: Value = journey
        .http
        .get(format!(
            "{}/v1/tenants/test-tenant-1/admin/gateway/status",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .send()
        .await
        .expect("status request sends")
        .json()
        .await
        .expect("status json");
    let quota = |target: Value| {
        status["quotas"]
            .as_array()
            .expect("quotas")
            .iter()
            .find(|quota| quota["scope"]["budget"]["target"] == target)
            .cloned()
            .unwrap_or_else(|| panic!("no budget quota for {target}: {status}"))
    };
    let all = quota(json!("all"));
    let first = quota(json!({"deployment": {"deployment": "acme-first"}}));
    let second = quota(json!({"model": {"model": {"deployment": "acme-second", "model": "m"}}}));
    let consumed = |quota: &Value| quota["consumed"].as_str().map(str::parse::<f64>);
    assert_eq!(consumed(&all), Some(Ok(0.015)), "{all}");
    assert_eq!(consumed(&second), Some(Ok(0.015)), "{second}");
    assert_eq!(consumed(&first), Some(Ok(0.0)), "{first}");
    assert_eq!(
        all["refusal_code"],
        Value::Null,
        "a report-only budget never refuses"
    );
    assert_eq!(second["refusal_code"], Value::Null);
    assert_eq!(first["refusal_code"], "WYRD_GATEWAY_429_BUDGET_EXCEEDED");

    journey
        .put(
            "governance-policy",
            json!({
                "limits": [],
                "budgets": [{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
                             "amount": "0.000001", "currency": "USD", "on_exhaustion": "reject"}],
                "pricing": pricing,
                "unknown_cost": "allow_unpriced",
            }),
        )
        .await;
    refusal(
        journey
            .post("/v1/chat/completions", &bearer, &chat(PROJECTION))
            .await,
        429,
        "WYRD_GATEWAY_429_BUDGET_EXCEEDED",
        openai_code,
    )
    .await;
    assert_eq!(
        journey.upstream_calls().await.len(),
        1,
        "a refused call reaches no provider"
    );
}

/// Proves governed calls answer from the server's in-memory governance while
/// their usage persists in the background, and that a restarted server
/// enforces the committed usage.
///
/// Every quota usage table is held against writes while a call limited to
/// two requests per minute answers; once released, background work persists
/// the request. The second call answers and the third is refused with the
/// stable limit code before dispatch. A restarted, cold server reads the
/// committed usage through on its first call and refuses it with the limit
/// before dispatch.
///
/// # Panics
/// Panics when a status, refusal code, persisted count, or dispatch count
/// expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cached_governance_answers_before_background_accounting() {
    let journey = Journey::start().await;
    Mock::given(method("POST"))
        .and(path("/first/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-first", "/first").await;
    journey
        .put(
            "governance-policy",
            json!({
                "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": 2,
                            "tokens_per_minute": null, "concurrent_calls": null}],
                "budgets": [],
                "pricing": [],
                "unknown_cost": "allow_unpriced",
            }),
        )
        .await;
    let tenant = journey.server.data_tenant_id();
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let call = || chat("acme-first/m");
    within_one_limit_window(Duration::from_secs(30)).await;

    let mut held = journey
        .server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant conn");
    sqlx::query(
        "LOCK TABLE wyrd.gateway_usage_spend, wyrd.gateway_usage_windows, \
         wyrd.gateway_usage_concurrency IN SHARE MODE",
    )
    .execute(&mut **held.transaction())
    .await
    .expect("usage tables lock");
    let answered = journey.post("/v1/chat/completions", &bearer, &call()).await;
    assert_eq!(
        answered.status().as_u16(),
        200,
        "the call answers while its usage cannot persist"
    );
    held.commit().await.expect("usage tables release");
    tokio::time::timeout(Duration::from_secs(10), async {
        while persisted_requests(&journey, tenant).await != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("background work persists the request");

    let answered = journey.post("/v1/chat/completions", &bearer, &call()).await;
    assert_eq!(answered.status().as_u16(), 200);
    refusal(
        journey.post("/v1/chat/completions", &bearer, &call()).await,
        429,
        "WYRD_GATEWAY_429_LIMIT_EXCEEDED",
        openai_code,
    )
    .await;
    assert_eq!(journey.upstream_calls().await.len(), 2);

    let journey = journey.restart().await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    refusal(
        journey
            .post_once("/v1/chat/completions", &bearer, &call())
            .await,
        429,
        "WYRD_GATEWAY_429_LIMIT_EXCEEDED",
        openai_code,
    )
    .await;
    assert_eq!(
        journey.upstream_calls().await.len(),
        2,
        "no refused call reaches the provider"
    );
}

/// Key a tenant administrator rotates the managed credential to while a cold
/// configuration load is held.
const ROTATED_KEY: &str = "sk-rotated-upstream";

/// Proves a cold server serves a tenant whose managed secret opens through a
/// slow remote key service, sharing one preparation across concurrent calls,
/// and that a credential rotation committed while a cold configuration load
/// is held reaches the requests waiting on that load.
///
/// The tenant's budget pins a catalog revision older than the one in force,
/// so a cold load reads the pinned revision after reading the configuration.
/// After a restart over a Transit endpoint that answers each request late,
/// four concurrent first calls on the managed credential all answer `200`
/// with the submitted key, and the restarted process asks Transit to open the
/// envelope once. After another restart, four more first calls start while
/// the catalog table is locked; once their load waits on the pinned read,
/// the administrator rotates the credential, and the lock is released only
/// after the server has received the rotation's notification. Each of those
/// original requests still answers `200`, and the provider receives only the
/// rotated key from them.
///
/// # Panics
/// Panics when a call is refused, Transit opens the envelope other than
/// once, the upstream receives another key, or a race step is not observed
/// within ten seconds.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_remote_preparation() {
    let transit = TransitFixture::start_delayed(Duration::from_millis(300)).await;
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri())
        .parse()
        .expect("catalog URL parses");
    let journey = Journey::start_priced(Some(transit.config("gateway", &[])), Some(source)).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
        .mount(&journey.upstream)
        .await;
    journey
        .deploy("openai", "authorization", &["chat_completions"])
        .await;
    let pinned = revision_after(&journey, None).await;
    journey
        .put(
            "governance-policy",
            json!({
                "limits": [],
                "budgets": [{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
                             "amount": "100", "currency": "USD"}],
                "pricing": [],
                "unknown_cost": "allow_unpriced",
            }),
        )
        .await;
    serve_prices(&prices, 10).await;
    revision_after(&journey, Some(&pinned)).await;

    let journey = journey.restart().await;
    let opened = transit.requests("decrypt").await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let body = chat("openai/gpt-4o");
    let calls = (0..4).map(|_| journey.post_once("/v1/chat/completions", &bearer, &body));
    for answer in futures_util::future::join_all(calls).await {
        assert_eq!(answer.status().as_u16(), 200, "a cold call is served");
    }
    assert_eq!(
        transit.requests("decrypt").await - opened,
        1,
        "concurrent cold calls share one preparation"
    );
    assert_eq!(
        upstream_keys(&journey).await,
        vec![format!("Bearer {PROVIDER_KEY}"); 4]
    );

    let journey = journey.restart().await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let operator = journey.server.operator_pool();
    let mut lock = operator
        .pool()
        .begin()
        .await
        .expect("lock transaction begins");
    sqlx::query("LOCK TABLE platform.gateway_price_catalogs IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .expect("catalog table locks");
    let calls = (0..4).map(|_| journey.post_once("/v1/chat/completions", &bearer, &body));
    // The administrator's write answers once its own post-commit reload,
    // which also reads the pinned revision, completes, so the lock is
    // released on the rotation's delivered notification, not its answer.
    let rotate = async {
        catalog_read_blocked(&journey).await;
        let invalidations = journey.invalidations();
        let rotation = journey.put(
            "provider-credentials/openai-key",
            json!({
                "name": "openai-key",
                "provider": "openai",
                "source": {"managed_secret": {"secret": ROTATED_KEY}},
            }),
        );
        let release = async {
            within_ten_seconds("the rotation's notification arrives", || {
                journey.invalidations() > invalidations
            })
            .await;
            lock.rollback().await.expect("catalog table unlocks");
        };
        tokio::join!(rotation, release);
    };
    let (answers, ()) = tokio::join!(futures_util::future::join_all(calls), rotate);
    for answer in answers {
        assert_eq!(answer.status().as_u16(), 200, "the held request is served");
    }
    assert_eq!(
        upstream_keys(&journey).await[4..],
        vec![format!("Bearer {ROTATED_KEY}"); 4],
        "the held requests dispatch only the rotated key"
    );
}

/// Serves only a price catalog valuing `gpt-4o` input at `input_mtok` from
/// `prices`, so each value is a distinct revision.
async fn serve_prices(prices: &MockServer, input_mtok: u32) {
    let document = json!([{"id": "openai", "name": "OpenAI", "api_pattern": "x", "models": [
        {"id": "gpt-4o", "match": {"equals": "gpt-4o"},
         "prices": {"input_mtok": input_mtok, "output_mtok": 15}}
    ]}]);
    prices.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(document.to_string()))
        .mount(prices)
        .await;
}

/// The catalog revision in force on `journey`'s server once it differs from
/// `previous`.
///
/// # Panics
/// Panics when the status cannot be read or no other revision is in force
/// within ten seconds.
async fn revision_after(journey: &Journey, previous: Option<&str>) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let status: Value = journey
            .http
            .get(format!(
                "{}/v1/tenants/test-tenant-1/admin/gateway/status",
                journey.base
            ))
            .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
            .send()
            .await
            .expect("status request sends")
            .json()
            .await
            .expect("status json");
        if let Some(revision) = status["catalog"]["revision"].as_str()
            && Some(revision) != previous
        {
            return revision.to_owned();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no newer catalog revision came into force"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until a read of a pinned catalog revision waits on a lock.
///
/// # Panics
/// Panics when the activity read fails or no such read waits within ten
/// seconds.
async fn catalog_read_blocked(journey: &Journey) {
    let operator = journey.server.operator_pool();
    within_ten_seconds_async("the cold load never read the pinned revision", || async {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
              WHERE wait_event_type = 'Lock'
                AND query LIKE '%FROM platform.gateway_price_catalogs%WHERE revision%'",
        )
        .fetch_one(operator.pool())
        .await
        .expect("activity reads");
        waiting > 0
    })
    .await;
}

/// Polls `observed` until it holds.
///
/// # Panics
/// Panics with `what` when it does not hold within ten seconds.
async fn within_ten_seconds(what: &str, observed: impl Fn() -> bool) {
    within_ten_seconds_async(what, || std::future::ready(observed())).await;
}

/// Polls the observation `observed` resolves to until it holds.
///
/// # Panics
/// Panics with `what` when it does not hold within ten seconds.
async fn within_ten_seconds_async<F: Future<Output = bool>>(what: &str, observed: impl Fn() -> F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !observed().await {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The `authorization` header of every call the upstream received, in order.
async fn upstream_keys(journey: &Journey) -> Vec<String> {
    journey
        .upstream_calls()
        .await
        .iter()
        .map(|call| {
            call.headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// Requests every server has persisted against `tenant`'s limit windows.
///
/// # Panics
/// Panics when the read fails.
async fn persisted_requests(journey: &Journey, tenant: DataTenantId) -> i64 {
    let mut conn = journey
        .server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant conn");
    let requests: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(requests), 0)::int8 FROM wyrd.gateway_usage_windows",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("windows read");
    conn.commit().await.expect("read commits");
    requests
}

/// Proves that a caller who goes away mid-call leaves settled accounting.
///
/// The provider holds the exchange open; once the upstream has recorded the
/// dispatch the caller's request is dropped, which cancels the call. The
/// gateway still settles it on its tracked task, so the tenant's captured
/// row carries the call with no usage rather than losing it, and the server
/// keeps serving.
///
/// # Panics
/// Panics when the dispatch is not recorded within the bound, or a captured
/// row or status expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_cancelled_call_is_still_settled_and_the_server_keeps_serving() {
    let journey = Journey::start().await;
    journey.capture_metadata().await;
    Mock::given(method("POST"))
        .and(path("/held/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(GatewayCapture::completion())
                .set_delay(Duration::from_mins(1)),
        )
        .mount(&journey.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/prompt/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(GatewayCapture::completion()))
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-held", "/held").await;
    deploy_compatible(&journey, "acme-prompt", "/prompt").await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];

    let (http, base, token) = (
        journey.http.clone(),
        journey.base.clone(),
        journey.caller.clone(),
    );
    let abandoned = tokio::spawn(async move {
        http.post(format!("{base}/v1/chat/completions"))
            .bearer_auth(token)
            .json(&json!({
                "model": "acme-held/held",
                "max_completion_tokens": 16,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .send()
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while journey.upstream_calls().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the held call dispatched");
    abandoned.abort();

    // The gateway settles a cancelled call on the task tracker, so its
    // capture is staged once the tracker drains.
    assert_eq!(
        journey.settled_usage(1).await,
        vec![Value::Null],
        "the cancelled call is accounted with no usage"
    );

    // The server still serves the next caller.
    let answered = journey
        .post("/v1/chat/completions", &bearer, &chat("acme-prompt/m"))
        .await;
    assert_eq!(
        answered.status().as_u16(),
        200,
        "a cancelled call never wedges the server"
    );
    assert_eq!(
        answered.json::<Value>().await.expect("answer json"),
        GatewayCapture::completion()
    );
}

/// Proves the gateway's latency telemetry over one buffered and one streamed
/// call through the public server.
///
/// The upstream holds each answer for [`UPSTREAM_DELAY`]. The buffered call
/// exposes one `answer` point whose provider wait covers the delay and whose
/// overhead is exactly its server duration less that wait. The stream
/// exposes an `answer` point at its head, waiting only until the provider's
/// headers, and a later `end` point at its final frame, waiting until the
/// provider's last byte. Every request-path phase is recorded from the
/// request's arrival, the relay phase for the stream, and each family renders
/// the fine sub-millisecond buckets.
///
/// # Panics
/// Panics when a call fails or a metric expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_capacity_metrics_cover_buffered_and_streamed_calls() {
    let journey = Journey::start().await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    GatewayCapture::chat_events("chatcmpl-1", 2),
                    "text/event-stream",
                )
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(1)
        .mount(&journey.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(GatewayCapture::completion())
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(2)
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-first", "/timed").await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let (_, telemetry) = shared_process_telemetry_for_test().expect("process telemetry");
    let before = Metrics::parse(&telemetry.render());

    let buffered = journey
        .post("/v1/chat/completions", &bearer, &chat("acme-first/m"))
        .await;
    assert_eq!(buffered.status().as_u16(), 200);
    buffered.json::<Value>().await.expect("buffered answer");
    let mut streamed = chat("acme-first/m");
    streamed["stream"] = json!(true);
    let streamed = journey
        .post("/v1/chat/completions", &bearer, &streamed)
        .await;
    assert_eq!(streamed.status().as_u16(), 200);
    assert!(
        streamed
            .text()
            .await
            .expect("complete stream")
            .ends_with("data: [DONE]\n\n")
    );
    journey.drain_calls().await;
    let after = Metrics::parse(&telemetry.render());
    let delta = |family: &str, labels: &[&str]| {
        Histogram::read(&before, family, labels).since(&Histogram::read(&after, family, labels))
    };
    let point = |stream: &'static str, point: &'static str| {
        let labels = [
            "operation=\"chat_completions\"",
            stream,
            point,
            "outcome=\"succeeded\"",
        ];
        (
            delta("wyrd_gateway_duration_seconds", &labels),
            delta("wyrd_gateway_overhead_seconds", &labels),
        )
    };
    let upstream = |stream: &str, point: &str| {
        delta(
            "wyrd_gateway_upstream_seconds",
            &["operation=\"chat_completions\"", stream, point],
        )
    };
    let delay = UPSTREAM_DELAY.as_secs_f64();

    let (duration, overhead) = point("stream=\"false\"", "point=\"answer\"");
    let waited = upstream("stream=\"false\"", "point=\"end\"");
    assert_eq!(
        (duration.count, overhead.count, waited.count),
        (1.0, 1.0, 1.0)
    );
    assert!(waited.sum >= delay, "the provider wait covers the delay");
    assert!(
        duration.sum >= waited.sum,
        "server duration covers the wait"
    );
    assert!(
        (overhead.sum - (duration.sum - waited.sum)).abs() < 1e-9,
        "overhead is server duration less provider wait"
    );

    let (head, head_overhead) = point("stream=\"true\"", "point=\"answer\"");
    let (end, end_overhead) = point("stream=\"true\"", "point=\"end\"");
    let headers = upstream("stream=\"true\"", "point=\"headers\"");
    let last_byte = upstream("stream=\"true\"", "point=\"end\"");
    assert_eq!(
        (
            head.count,
            head_overhead.count,
            end.count,
            end_overhead.count
        ),
        (1.0, 1.0, 1.0, 1.0),
        "a stream records its head and its final frame"
    );
    assert!(
        headers.sum >= delay,
        "the head waits on the provider's headers"
    );
    assert!(
        last_byte.sum >= headers.sum,
        "the end waits until the last byte"
    );
    assert!(end.sum >= head.sum, "the final frame follows the head");

    for phase in CALL_PHASES {
        let recorded = delta(
            "wyrd_gateway_phase_duration_seconds",
            &[
                "operation=\"chat_completions\"",
                &format!("phase=\"{phase}\""),
            ],
        );
        assert_eq!(recorded.count, 2.0, "both calls record the {phase} phase");
    }
    let relay = delta(
        "wyrd_gateway_phase_duration_seconds",
        &["operation=\"chat_completions\"", "phase=\"relay\""],
    );
    assert_eq!(relay.count, 1.0, "the stream records its relay phase");
    for family in [
        "wyrd_gateway_duration_seconds",
        "wyrd_gateway_overhead_seconds",
        "wyrd_gateway_upstream_seconds",
        "wyrd_gateway_phase_duration_seconds",
        "wyrd_gateway_request_duration_seconds",
        "wyrd_gateway_attempt_duration_seconds",
        "wyrd_gateway_time_to_first_byte_seconds",
        "wyrd_gateway_queue_delay_seconds",
    ] {
        assert!(
            after
                .buckets(family, &["operation=\"chat_completions\""])
                .iter()
                .any(|(bound, _)| (*bound - 0.0005).abs() < f64::EPSILON),
            "{family} renders the fine buckets"
        );
    }
}

/// Delta of `family` restricted to `labels` from `before` to `after`.
fn delta(before: &Metrics, after: &Metrics, family: &str, labels: &[&str]) -> f64 {
    after.sum(family, labels) - before.sum(family, labels)
}

/// Waits out the call tracker and then the Scribe outbox, the post-response
/// work a capture rides on, and scrapes the process telemetry.
///
/// # Panics
/// Panics when the tracker or outbox does not settle.
async fn drained(journey: &Journey) -> Metrics {
    journey.drain_calls().await;
    journey
        .server
        .await_audit_retained()
        .await
        .expect("the Scribe outbox settles");
    let (_, telemetry) = shared_process_telemetry_for_test().expect("process telemetry");
    Metrics::parse(&telemetry.render())
}

/// Proves the capture accounting the capacity benchmark reads settles only
/// after each call's post-response work.
///
/// A warmup call is settled and scraped first, so its capture never leaks
/// into the measured interval. A delayed buffered call and a stream are then
/// answered; once the call tracker and the Scribe outbox drain, exactly their
/// two captures are staged, none is lost, nothing is pending, and the tenant
/// reads all three rows. Loss behind an HTTP 200 is judged by the benchmark's
/// verdict unit cases: server-internal Scribe writes bypass the fingerprint
/// fence, so no existing seam forces a terminal capture refusal end to end.
///
/// # Panics
/// Panics when a call, metric, or capture-row expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn capacity_capture_accounting_waits_for_post_response_work() {
    let journey = Journey::start().await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    GatewayCapture::chat_events("chatcmpl-1", 2),
                    "text/event-stream",
                )
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(1)
        .mount(&journey.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(GatewayCapture::completion())
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(2)
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-first", "/timed").await;
    journey
        .put(
            "capture-policy",
            json!({"mode": "metadata", "payload_fields": []}),
        )
        .await;
    let inspector = api_key(&journey.server, "capacity_inspector", &["admin"]).await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let staged = ["outcome=\"staged\""];
    let scribe = ["outbox=\"scribe\""];

    let warmup = journey
        .post("/v1/chat/completions", &bearer, &chat("acme-first/m"))
        .await;
    assert_eq!(warmup.status().as_u16(), 200);
    warmup.json::<Value>().await.expect("warmup answer");
    let baseline = drained(&journey).await;

    let buffered = journey
        .post("/v1/chat/completions", &bearer, &chat("acme-first/m"))
        .await;
    assert_eq!(buffered.status().as_u16(), 200);
    buffered.json::<Value>().await.expect("buffered answer");
    let mut streamed = chat("acme-first/m");
    streamed["stream"] = json!(true);
    let streamed = journey
        .post("/v1/chat/completions", &bearer, &streamed)
        .await;
    assert_eq!(streamed.status().as_u16(), 200);
    assert!(
        streamed
            .text()
            .await
            .expect("complete stream")
            .ends_with("data: [DONE]\n\n")
    );
    let measured = drained(&journey).await;
    assert_eq!(
        delta(&baseline, &measured, "wyrd_gateway_capture_total", &staged),
        2.0,
        "the measured interval stages its own two captures, not the warmup's"
    );
    assert_eq!(
        delta(&baseline, &measured, "outbox_events_lost_total", &[]),
        0.0,
        "nothing is lost"
    );
    assert_eq!(
        measured.sum("outbox_pending", &scribe),
        0.0,
        "the drain leaves nothing pending"
    );
    assert_eq!(
        journey.captured_calls(&inspector, 3).await.len(),
        3,
        "the tenant reads every captured call"
    );
}

/// Proves a benchmark-mode server answers, captures, and accounts through
/// the benchmark recorder alone.
///
/// The process selects the benchmark backend through the server's own
/// startup selection before the server registers any metric, so no
/// Prometheus recorder can install beside it. A labelled buffered call and
/// stream are answered in full; once the call tracker and the Scribe outbox
/// drain, one snapshot interval holds each handoff timing in its case and
/// phase with a valid population, exactly their two staged captures, the
/// Scribe outbox writes that carried them, both calls' accounting phase,
/// no loss, nothing pending, and nothing dropped; no production handoff
/// histogram repeats a timed duration; and the tenant reads both captured
/// calls.
///
/// # Panics
/// Panics when a call, snapshot, count, or capture-row expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn benchmark_mode_keeps_capture_and_snapshot_counts_without_prometheus() {
    let backend = wyrd_server::app::metrics::MetricsBackend::install(true)
        .expect("the benchmark backend installs first");
    assert!(backend.prometheus().is_none());
    assert!(
        wyrd_server::app::metrics::install_recorder().is_err(),
        "no Prometheus recorder installs beside the benchmark recorder"
    );
    let journey = Journey::start().await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(
                    GatewayCapture::chat_events("chatcmpl-1", 2),
                    "text/event-stream",
                )
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(1)
        .mount(&journey.upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/timed/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(GatewayCapture::completion())
                .set_delay(UPSTREAM_DELAY),
        )
        .with_priority(2)
        .mount(&journey.upstream)
        .await;
    deploy_compatible(&journey, "acme-first", "/timed").await;
    journey
        .put(
            "capture-policy",
            json!({"mode": "metadata", "payload_fields": []}),
        )
        .await;
    let inspector = api_key(&journey.server, "capacity_inspector", &["admin"]).await;
    let labelled = |case: &str| {
        vec![
            ("authorization", format!("Bearer {}", journey.caller)),
            (wyrd_benchmark::CASE_HEADER, case.to_owned()),
            (wyrd_benchmark::PHASE_HEADER, "steady".to_owned()),
        ]
    };
    let before = wyrd_benchmark::snapshot();

    let buffered = journey
        .post(
            "/v1/chat/completions",
            &labelled("buffered-1kib-capture-metadata"),
            &chat("acme-first/m"),
        )
        .await;
    assert_eq!(buffered.status().as_u16(), 200);
    buffered.json::<Value>().await.expect("buffered answer");
    let mut streamed = chat("acme-first/m");
    streamed["stream"] = json!(true);
    let streamed = journey
        .post(
            "/v1/chat/completions",
            &labelled("streamed-1kib-capture-metadata"),
            &streamed,
        )
        .await;
    assert_eq!(streamed.status().as_u16(), 200);
    assert!(
        streamed
            .text()
            .await
            .expect("complete stream")
            .ends_with("data: [DONE]\n\n")
    );
    journey.drain_calls().await;
    journey
        .server
        .await_audit_retained()
        .await
        .expect("the Scribe outbox settles");

    let after = wyrd_benchmark::snapshot();
    let (first, last) = (
        Metrics::of_snapshot(&before).expect("a complete opening snapshot"),
        Metrics::of_snapshot(&after).expect("a complete drained snapshot"),
    );
    let interval = after.since(&before).expect("one process");
    let population = wyrd_testing::capacity::Population::from_interval(interval.clone());
    assert!(population.invalid.is_empty(), "{:?}", population.invalid);
    assert_eq!(interval.dropped, 0, "the server's series fit their bounds");
    for (boundary, case) in [
        ("gateway.buffered", "buffered-1kib-capture-metadata"),
        ("gateway.stream.head", "streamed-1kib-capture-metadata"),
        ("gateway.stream.end", "streamed-1kib-capture-metadata"),
    ] {
        let recorded: u64 = population
            .only(case, "steady")
            .series
            .iter()
            .filter(|series| series.boundary == boundary && series.outcome == "succeeded")
            .map(|series| series.count)
            .sum();
        assert_eq!(recorded, 1, "{boundary} of {case}");
    }
    let scribe = ["outbox=\"scribe\""];
    assert_eq!(
        delta(
            &first,
            &last,
            "wyrd_gateway_capture_total",
            &["outcome=\"staged\""]
        ),
        2.0,
        "both calls stage their capture"
    );
    assert!(
        delta(&first, &last, "outbox_write_seconds_count", &scribe) > 0.0,
        "the Scribe outbox writer ran"
    );
    assert_eq!(
        delta(
            &first,
            &last,
            "wyrd_gateway_phase_duration_seconds_count",
            &["phase=\"account\""]
        ),
        2.0,
        "both calls are accounted"
    );
    assert_eq!(
        delta(&first, &last, "outbox_events_lost_total", &[]),
        0.0,
        "nothing is lost"
    );
    assert_eq!(
        last.sum("outbox_pending", &scribe),
        0.0,
        "the drain leaves nothing pending"
    );
    assert!(
        interval
            .histogram("wyrd_gateway_duration_seconds", &[])
            .is_err(),
        "a timed handoff is not counted again"
    );
    assert_eq!(
        journey.captured_calls(&inspector, 2).await.len(),
        2,
        "the tenant reads every captured call"
    );
}

/// Stream events [`gateway_capacity_paces_streams_isolates_tenants_and_recovers`]'s
/// paced upstream writes, one per write.
const PACED_CHUNKS: usize = 4;

/// The paced upstream's answer shape: short, but long enough that each
/// stream event is a separate, measurable write.
const PACED: Pacing = Pacing {
    buffered_delay: Duration::from_millis(50),
    buffered_bytes: 64,
    stream_delay: Duration::from_millis(100),
    chunks: PACED_CHUNKS,
    chunk_interval: Duration::from_millis(30),
};

/// Stores `admin`'s tenant deployment `name`, serving any model from
/// `base_url`, authenticated with `none`.
async fn deploy_at(journey: &Journey, admin: &str, name: &str, base_url: &str) {
    journey
        .put_as(
            admin,
            &format!("provider-deployments/{name}"),
            json!({
                "name": name,
                "adapter": {"openai_compatible": {"base_url": base_url}},
                "auth": "none",
                "capabilities": ["chat_completions"],
            }),
        )
        .await;
}

/// Calls each per-client key of
/// [`gateway_capacity_paces_streams_isolates_tenants_and_recovers`] makes in
/// its concurrent two-tenant phase.
const CALLS_PER_CLIENT: usize = 3;

/// One tenant's view of the concurrent phase: the client that reads its
/// rows, and the verified principal each answered call's request ran under.
struct TenantCalls {
    /// Owning tenant.
    tenant: DataTenantId,
    /// Administrator key whose real client reads the tenant's captures.
    inspector: SecretString,
    /// Principal of every answered concurrent call, by its `wyrd-request-id`.
    callers: BTreeMap<String, String>,
}

/// Bootstraps `count` caller services named `{prefix}-{index}` in `tenant`
/// holding `roles`, and exchanges each one's own API key for a token.
///
/// # Panics
/// Panics when bootstrap or exchange fails.
async fn per_client_tokens(
    journey: &Journey,
    tenant: DataTenantId,
    prefix: &str,
    roles: &[&str],
    count: usize,
) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    for index in 0..count {
        let caller = journey
            .server
            .bootstrap_service_in_tenant(tenant, &format!("{prefix}_{index}"), roles)
            .await
            .expect("caller bootstraps");
        let token = journey
            .server
            .exchange_api_key(caller.api_key().expect("a service has a key"))
            .await
            .expect("caller key exchanges");
        tokens.push((caller.id().to_string(), token));
    }
    tokens
}

/// Sends [`CALLS_PER_CLIENT`] buffered calls as each `(principal, token)`
/// client, all concurrently, and returns the principal of each answered
/// call by the `wyrd-request-id` the server stamped on it.
///
/// # Panics
/// Panics when a call is not answered or carries no request ID.
async fn concurrent_calls(
    journey: &Journey,
    clients: &[(String, String)],
    label: &str,
) -> BTreeMap<String, String> {
    let calls = clients
        .iter()
        .enumerate()
        .flat_map(|(client, (id, token))| {
            (0..CALLS_PER_CLIENT).map(move |call| async move {
                let response = journey
                    .post(
                        "/v1/chat/completions",
                        &[("authorization", format!("Bearer {token}"))],
                        &marked("acme-first/m", &format!("{label}-{client}-{call}"), false),
                    )
                    .await;
                assert_eq!(response.status().as_u16(), 200, "concurrent call answers");
                let request = response.headers()["wyrd-request-id"]
                    .to_str()
                    .expect("request ID is text")
                    .to_owned();
                response.json::<Value>().await.expect("concurrent answer");
                (request, id.clone())
            })
        });
    futures_util::future::join_all(calls)
        .await
        .into_iter()
        .collect()
}

/// Asserts `own`'s real client reads exactly its `retained` call rows,
/// answered and refused, with each concurrent call under the subject and
/// actor of the key that made it and never the no-caller marker, and waits
/// for one attempt span per answered row (a refusal never dispatches, so it
/// has no span), each concurrent call's span under the same pair, while
/// none of `other`'s call or trace identities appear. Returns `own`'s call
/// IDs.
///
/// # Panics
/// Panics when a row is missing, duplicated, misattributed, or foreign.
async fn assert_tenant_calls(
    journey: &Journey,
    own: &TenantCalls,
    other: &TenantCalls,
    retained: usize,
) -> BTreeSet<String> {
    let marker = PLATFORM_AUDIT_PRINCIPAL.to_string();
    let rows = journey
        .captured_json(
            &own.inspector,
            "SELECT call_id, request_id, sub_principal_id, act_principal_id, refused \
             FROM bifrost.gateway.calls",
            retained,
        )
        .await;
    assert_eq!(
        rows.len(),
        retained,
        "no omitted or duplicate captured call"
    );
    let mut calls = BTreeMap::new();
    for row in &rows {
        let (sub, act) = (
            row["sub_principal_id"].as_str(),
            row["act_principal_id"].as_str(),
        );
        assert!(
            sub == act && sub.is_some() && sub != Some(marker.as_str()),
            "{row}"
        );
        let request = row["request_id"].as_str().expect("request ID");
        assert!(!other.callers.contains_key(request), "foreign call {row}");
        if let Some(caller) = own.callers.get(request) {
            assert_eq!(
                sub,
                Some(caller.as_str()),
                "the row names its calling key: {row}"
            );
            let call = row["call_id"].as_str().expect("call ID").replace('-', "");
            assert!(calls.insert(call, caller.clone()).is_none(), "{row}");
        }
    }
    assert_eq!(
        calls.len(),
        own.callers.len(),
        "every concurrent call is captured once"
    );

    let answered = rows
        .iter()
        .filter(|row| row["refused"] == json!(false))
        .count();
    let spans = journey
        .captured_json(
            &own.inspector,
            "SELECT trace_id, sub_principal_id, act_principal_id FROM bifrost.traces.spans",
            answered,
        )
        .await;
    let mut traced = BTreeSet::new();
    for span in &spans {
        let trace = span["trace_id"].as_str().expect("trace ID").to_owned();
        if let Some(caller) = calls.get(&trace) {
            assert_eq!(span["sub_principal_id"], json!(caller), "{span}");
            assert_eq!(span["act_principal_id"], json!(caller), "{span}");
            traced.insert(trace);
        }
    }
    assert_eq!(
        traced.len(),
        calls.len(),
        "every concurrent call has its span"
    );
    calls.into_keys().collect()
}

/// The live data file paths of `tenant`'s physical `bifrost.gateway.calls`
/// table, relative to the warehouse, with that table's location and
/// canonical object prefix.
///
/// # Panics
/// Panics when the binding resolves to nothing or the table, its manifest
/// list, or a manifest cannot be read.
async fn calls_data_files(
    journey: &Journey,
    tenant: DataTenantId,
) -> (String, String, Vec<String>) {
    let binding =
        TenantTableBinding::resolve((tenant, TableRef::new(BifrostNamespace::Gateway, "calls")))
            .expect("the calls table binds");
    let catalog = journey.server.bifrost_catalog().iceberg_catalog();
    let table = catalog
        .load_table(&binding.table_ident())
        .await
        .expect("the tenant's calls table loads");
    let location = table.metadata().location().to_owned();
    let mut paths = Vec::new();
    if let Some(snapshot) = table.metadata().current_snapshot() {
        let manifests = table
            .manifest_list_reader(snapshot)
            .load()
            .await
            .expect("manifest list");
        for manifest in manifests.entries() {
            let manifest = manifest
                .load_manifest(table.file_io())
                .await
                .expect("manifest");
            paths.extend(
                manifest
                    .entries()
                    .iter()
                    .filter(|entry| entry.is_alive())
                    .map(|entry| entry.data_file().file_path().to_owned()),
            );
        }
    }
    (location, binding.object_prefix, paths)
}

/// One Chat Completions request for `model` whose first message is the
/// paced upstream's call `marker`.
fn marked(model: &str, marker: &str, stream: bool) -> Value {
    let mut body = chat(model);
    body["messages"][0]["content"] = json!(marker);
    if stream {
        body["stream"] = json!(true);
    }
    body
}

/// Proves the capacity workload's real-server path: paced streams, tenant
/// capture isolation, and configured admission refusals that recover.
///
/// A paced upstream delays a stream's headers and writes each event
/// separately. The caller sees headers no earlier than the delay, reassembles
/// every event across however many transport reads carried them, and
/// receives the provider's stream unchanged, while the upstream's recorded
/// sends are at least the chunk interval apart. A second tenant limited to one
/// concurrent call holds one slow call, so every concurrent extra call is
/// refused with the configured limit code before dispatch; once it answers,
/// lower-rate calls succeed. With the limit lifted, two caller keys in each
/// tenant then call concurrently. After drain and flush, each tenant's real
/// client reads exactly its own answered calls, no refused call, and every
/// concurrent call once with its own key's subject and actor and its attempt
/// span under the same pair; neither tenant's call or trace identities reach
/// the other, and each tenant's rows live only in its own physical table.
///
/// # Panics
/// Panics when a status, timing, stream, refusal, or capture expectation
/// fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_capacity_paces_streams_isolates_tenants_and_recovers() {
    let journey = Journey::start().await;
    let paced = PacedUpstream::start(PACED, 32)
        .await
        .expect("paced upstream binds");
    Mock::given(method("POST"))
        .and(path("/held/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(GatewayCapture::completion())
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&journey.upstream)
        .await;
    let paced_url = format!("{}/paced/v1", paced.uri());
    let metadata = json!({"mode": "metadata", "payload_fields": []});
    deploy_at(&journey, &journey.admin, "acme-first", &paced_url).await;
    journey.put("capture-policy", metadata.clone()).await;
    let inspector = api_key(&journey.server, "capacity_inspector", &["admin"]).await;

    let other = journey
        .server
        .seed_tenant("gateway-capacity-other")
        .await
        .expect("second tenant seeds");
    let Bootstrap::Machine {
        api_key: other_key, ..
    } = journey
        .server
        .bootstrap_service_in_tenant(other, "capacity_other", &["admin"])
        .await
        .expect("second-tenant service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    let other_admin = journey
        .server
        .exchange_api_key(&other_key)
        .await
        .expect("second-tenant key exchanges");
    deploy_at(&journey, &other_admin, "acme-first", &paced_url).await;
    deploy_at(
        &journey,
        &other_admin,
        "acme-held",
        &format!("{}/held/v1", journey.upstream.uri()),
    )
    .await;
    journey
        .put_as(&other_admin, "capture-policy", metadata)
        .await;
    journey
        .put_as(
            &other_admin,
            "governance-policy",
            json!({
                "limits": [{"subject": "tenant", "target": "all", "requests_per_minute": null,
                            "tokens_per_minute": null, "concurrent_calls": 1}],
                "budgets": [],
                "pricing": [],
                "unknown_cost": "allow_unpriced",
            }),
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let other_bearer = vec![("authorization", format!("Bearer {other_admin}"))];

    let sent = std::time::Instant::now();
    let stream = journey
        .post(
            "/v1/chat/completions",
            &bearer,
            &marked("acme-first/m", "paced-stream", true),
        )
        .await;
    assert_eq!(stream.status().as_u16(), 200);
    assert!(
        sent.elapsed() >= PACED.stream_delay,
        "the stream's headers wait on the provider's delayed headers"
    );
    let mut body = stream.bytes_stream();
    let (mut text, mut events, mut reads) = (String::new(), 0, 0);
    while let Some(read) = body.next().await {
        reads += 1;
        text.push_str(std::str::from_utf8(&read.expect("stream read")).expect("utf-8 stream"));
        while let Some(end) = text[events..].find("\n\n").map(|at| events + at + 2) {
            assert!(text[events..end].starts_with("data: "), "{text}");
            events = end;
        }
    }
    assert_eq!(
        text,
        GatewayCapture::chat_events("paced-stream", PACED_CHUNKS),
        "the paced stream relays unchanged"
    );
    assert!(
        reads > 1,
        "separately written events reach the caller apart"
    );
    let sends = paced.take("paced-stream");
    assert_eq!(sends.len(), PACED_CHUNKS, "one recorded send per event");
    assert!(
        sends
            .windows(2)
            .all(|pair| pair[1] - pair[0] >= PACED.chunk_interval),
        "the upstream paces its writes"
    );
    let buffered = journey
        .post(
            "/v1/chat/completions",
            &bearer,
            &marked("acme-first/m", "paced-buffered", false),
        )
        .await;
    assert_eq!(buffered.status().as_u16(), 200);
    buffered.json::<Value>().await.expect("buffered answer");

    let (http, base, token) = (
        journey.http.clone(),
        journey.base.clone(),
        other_admin.clone(),
    );
    let held = tokio::spawn(async move {
        http.post(format!("{base}/v1/chat/completions"))
            .bearer_auth(token)
            .json(&chat("acme-held/m"))
            .send()
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while journey.upstream_calls().await.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the held call dispatched");
    let bodies: Vec<Value> = (0..3)
        .map(|index| marked("acme-first/m", &format!("over-{index}"), false))
        .collect();
    let over = futures_util::future::join_all(
        bodies
            .iter()
            .map(|body| journey.post("/v1/chat/completions", &other_bearer, body)),
    )
    .await;
    for refused in over {
        refusal(refused, 429, "WYRD_GATEWAY_429_LIMIT_EXCEEDED", openai_code).await;
    }
    let held = held
        .await
        .expect("held call joins")
        .expect("held call answers");
    assert_eq!(held.status().as_u16(), 200, "the admitted call completes");
    for index in 0..2 {
        let recovered = journey
            .post(
                "/v1/chat/completions",
                &other_bearer,
                &marked("acme-first/m", &format!("recovered-{index}"), false),
            )
            .await;
        assert_eq!(
            recovered.status().as_u16(),
            200,
            "lower-rate calls succeed once the limit frees"
        );
        recovered.json::<Value>().await.expect("recovered answer");
    }

    journey
        .put_as(
            &other_admin,
            "governance-policy",
            json!({"limits": [], "budgets": [], "pricing": [], "unknown_cost": "allow_unpriced"}),
        )
        .await;
    let first_tenant = journey.server.data_tenant_id();
    let first_clients =
        per_client_tokens(&journey, first_tenant, "capacity_first", &[INVOKER_ROLE], 2).await;
    let other_clients = per_client_tokens(&journey, other, "capacity_other", &["admin"], 2).await;
    let (first_callers, other_callers) = tokio::join!(
        concurrent_calls(&journey, &first_clients, "first"),
        concurrent_calls(&journey, &other_clients, "other"),
    );
    let concurrent = 2 * CALLS_PER_CLIENT;
    assert_eq!(
        (first_callers.len(), other_callers.len()),
        (concurrent, concurrent)
    );
    let first = TenantCalls {
        tenant: first_tenant,
        inspector,
        callers: first_callers,
    };
    let second = TenantCalls {
        tenant: other,
        inspector: other_key,
        callers: other_callers,
    };

    journey.drain_calls().await;
    assert_eq!(
        journey
            .captured_calls(&first.inspector, 2 + concurrent)
            .await
            .len(),
        2 + concurrent,
        "the first tenant reads only its own calls"
    );
    assert_eq!(
        journey
            .captured_json(
                &second.inspector,
                "SELECT call_id FROM bifrost.gateway.calls WHERE NOT refused",
                3 + concurrent,
            )
            .await
            .len(),
        3 + concurrent,
        "the second tenant reads its answered calls"
    );
    let limited = json!({"error_code": "WYRD_GATEWAY_429_LIMIT_EXCEEDED", "attempt_count": 0});
    assert_eq!(
        journey.refused_calls(&second.inspector, 3).await,
        [limited.clone(), limited.clone(), limited],
        "each limit refusal is recorded as a refused call that never dispatched"
    );
    let first_ids = assert_tenant_calls(&journey, &first, &second, 2 + concurrent).await;
    let other_ids = assert_tenant_calls(&journey, &second, &first, 6 + concurrent).await;
    assert!(
        first_ids.is_disjoint(&other_ids),
        "call and trace identities are disjoint"
    );

    let (first_location, first_prefix, first_files) =
        calls_data_files(&journey, first.tenant).await;
    let (other_location, other_prefix, other_files) =
        calls_data_files(&journey, second.tenant).await;
    assert_ne!(
        first_prefix, other_prefix,
        "each tenant binds its own prefix"
    );
    assert_ne!(
        first_location, other_location,
        "each tenant has its own table"
    );
    for (tenant, location, prefix, files, foreign) in [
        (
            first.tenant,
            &first_location,
            &first_prefix,
            &first_files,
            &other_prefix,
        ),
        (
            second.tenant,
            &other_location,
            &other_prefix,
            &other_files,
            &first_prefix,
        ),
    ] {
        assert!(
            location.ends_with(prefix.as_str()) && prefix.contains(&tenant.to_string()),
            "{location} is {tenant}'s own prefix {prefix}"
        );
        assert!(
            !files.is_empty(),
            "the tenant's rows are published in {location}"
        );
        for file in files {
            assert!(
                file.starts_with(prefix.as_str()) && !file.starts_with(foreign.as_str()),
                "{file} lives only under {prefix}"
            );
        }
    }
}

/// The judge Verifier of the Verification benchmark's model steps: one Agent
/// check over slot `answer`, routed through deployment `bench-judge` for one
/// iteration, answering a plain cited Verdict.
const JUDGE: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: bench-judge\n  version: 1.0.0\nspec:\n  inputs:\n    answer: {type: json}\n  requirements:\n    - id: judged\n      statement: The answer is acceptable.\n      check:\n        kind: agent\n        inputs: {answer: inputs.answer}\n        agent:\n          execution_route: {kind: wyrd_gateway, deployment: bench-judge}\n          run_config: {max_iterations: 1}\n          prompt:\n            provider: openai\n            model: gpt-4o\n            messages:\n              - {role: user, content: \"Judge {{answer}}\"}\n            response_format: verdict\n";

/// The Model the judge verifies.
const JUDGED_MODEL: &str = "apiVersion: wyrd/v1\nkind: Model\nmetadata:\n  name: bench-model\n  version: 1.0.0\nspec:\n  interface:\n    kind: Custom\n    meta:\n      framework_version: 0.1.0\n      loader_module: fixture\n      loader_class: TinyModel\n      extra: {}\n  task_type: Other\n  signature:\n    inputs:\n      - name: f0\n        dtype: float64\n    outputs:\n      - name: score\n        dtype: float64\n  card_refs: []\n";

/// The Service binding the judge to the Model.
const JUDGED_SERVICE: &str = "apiVersion: wyrd/v1\nkind: Service\nmetadata:\n  name: bench-service-0\n  version: 1.0.0\nspec:\n  components:\n    - alias: model\n      ref: ./model.yaml\n      verified_by:\n        - verifier: ./judge.yaml\n";

/// A public client of `journey`'s server presenting `credential`.
///
/// # Panics
/// Panics when the client configuration is refused.
fn sdk(journey: &Journey, credential: &SecretString) -> wyrd_client::WyrdClient {
    wyrd_client::WyrdClient::with_config(wyrd_client::config::ClientConfig {
        grpc: wyrd_client::transport::GrpcConfig {
            endpoint: journey.server.grpc_url().expect("gRPC url"),
            connect_retries: 0,
            ..wyrd_client::transport::GrpcConfig::default()
        },
        http: wyrd_client::transport::HttpConfig {
            base_url: journey.base.clone(),
            ..wyrd_client::transport::HttpConfig::default()
        },
        credential: Some(credential.clone()),
        ..wyrd_client::config::ClientConfig::default()
    })
    .expect("the client builds")
}

/// Proves the Verification benchmark's model path end to end: real SDK →
/// Verify → Agent check → Gateway → local provider.
///
/// A benchmark-mode server, one deployment pointing at the instant local
/// provider, and the benchmark's judge graph declared, pulled, and loaded
/// under the Service family's own runtime key. Each labelled `verify` passes
/// with a citation of slot `answer` and an Agent provenance on the declared
/// route; the provider answers exactly once per verification; one snapshot
/// interval holds every driver, server, and provider observation in the
/// model case with a valid population, and the Gateway phases of both
/// calls, which have no request arrival to time; each captured call settles the
/// provider's fixed usage; and nothing is lost or left pending. A runtime key
/// of another Service family cannot act as this Service root and is refused
/// before any model call.
///
/// # Panics
/// Panics when a verdict, count, observation, usage, or refusal expectation
/// fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn model_verification_benchmark_records_the_complete_local_path() {
    use wyrd_client::cards::{BundleMode, CardGraphPuller, CardSelector, Cards};
    use wyrd_client::state::WyrdState;
    use wyrd_client::transport::trace::with_benchmark_labels;
    use wyrd_spec::auth::{
        CreateServicePrincipalRequest, WorkloadFamily, WorkloadKind, WorkloadRestriction,
    };
    use wyrd_spec::verification::VerificationVerdict;
    use wyrd_spec::verification::execution::CallProvenance;

    const CASE: &str = "direct-verify-model";
    wyrd_server::app::metrics::MetricsBackend::install(true)
        .expect("the benchmark backend installs first");
    let journey = Journey::start().await;
    let instant = Pacing {
        buffered_delay: Duration::ZERO,
        buffered_bytes: 0,
        stream_delay: Duration::ZERO,
        chunks: 0,
        chunk_interval: Duration::ZERO,
    };
    let provider =
        PacedUpstream::answering(instant, 8, &GatewayCapture::verdict_completion("answer"))
            .await
            .expect("the local provider binds");
    deploy_at(
        &journey,
        &journey.admin,
        "bench-judge",
        &format!("{}/v1", provider.uri()),
    )
    .await;
    journey.capture_metadata().await;

    let directory = tempfile::tempdir().expect("graph directory");
    for (name, body) in [
        ("judge.yaml", JUDGE),
        ("model.yaml", JUDGED_MODEL),
        ("service.yaml", JUDGED_SERVICE),
    ] {
        std::fs::write(directory.path().join(name), body).expect("card file");
    }
    let admin = sdk(
        &journey,
        &api_key(&journey.server, "judge_admin", &["admin"]).await,
    );
    let cards = Cards::connect_with(&admin).await.expect("cards connect");
    let service = Box::pin(cards.declare_from_path(&directory.path().join("service.yaml")))
        .await
        .expect("the judge graph declares");
    let principals = wyrd_client::Principals::connect_with(&admin)
        .await
        .expect("principals connect");
    let runtime = |family: &wyrd_spec::ids::CardName| CreateServicePrincipalRequest {
        name: format!("{family}-runtime"),
        assignments: vec![wyrd_spec::auth::ScopedRoleAssignment::tenant("workload")],
        description: None,
        workload_restriction: Some(WorkloadRestriction::Family(WorkloadFamily {
            kind: WorkloadKind::Service,
            name: family.clone(),
        })),
    };
    let owner = principals
        .create_service_principal(&runtime(&service.root.name))
        .await
        .expect("the Service runtime account is created");
    let stranger = principals
        .create_service_principal(&runtime(&"another-service".parse().expect("a Card name")))
        .await
        .expect("another family's account is created");
    let bundle = directory.path().join("bundle");
    Box::pin(CardGraphPuller::new(cards.registry_context()).pull(
        &CardSelector::exact(service.root.clone()),
        &bundle,
        BundleMode::Complete,
    ))
    .await
    .expect("the bundle pulls");
    let key = |issued: &wyrd_spec::auth::CreateServicePrincipalResponse| {
        SecretString::from(issued.credential.expose().to_owned())
    };
    let state = WyrdState::from_path_with(&bundle, sdk(&journey, &key(&owner)))
        .expect("the application loads its bundle");

    let before = wyrd_benchmark::snapshot();
    let mut judgments = Vec::new();
    for sequence in 0..2 {
        let run = state.run_for_card("model").expect("a Run for the model");
        let judged = with_benchmark_labels(
            CASE,
            "steady",
            run.observe()
                .verify("bench-judge", json!({ "sequence": sequence })),
        )
        .await
        .expect("the judge answers");
        assert_eq!(judged.outcome.verdict, VerificationVerdict::Passed);
        let [requirement] = judged.outcome.requirements.as_slice() else {
            panic!("one requirement: {:?}", judged.outcome.requirements);
        };
        assert_eq!(
            requirement
                .citations
                .iter()
                .map(|citation| citation.slot.as_str())
                .collect::<Vec<_>>(),
            ["answer"]
        );
        judgments.push(judged.execution_id);
    }
    assert_eq!(provider.held(), 2, "one provider answer per verification");

    let refused = WyrdState::from_path_with(&bundle, sdk(&journey, &key(&stranger)))
        .expect("the bundle loads under any key")
        .run_for_card("model")
        .expect("a Run for the model")
        .observe()
        .verify("bench-judge", json!({ "sequence": 2 }))
        .await
        .expect_err("another family's key is refused");
    assert_eq!(
        refused.code(),
        "WYRD_AUTH_401_WORKLOAD_UID_REFUSED",
        "{refused:?}"
    );
    assert_eq!(provider.held(), 2, "a refusal reaches no model");

    let usage = journey.settled_usage(2).await;
    assert_eq!(usage, [tokens(11, 4), tokens(11, 4)], "fixed usage settles");
    journey
        .server
        .await_audit_retained()
        .await
        .expect("the Scribe outbox settles");
    let after = wyrd_benchmark::snapshot();
    let interval = after.since(&before).expect("one process");
    assert_eq!(interval.dropped, 0, "every series fits its bound");
    let population = wyrd_testing::capacity::Population::from_interval(interval);
    assert!(population.invalid.is_empty(), "{:?}", population.invalid);
    let cohort = population.only(CASE, "steady");
    for (boundary, outcome) in [
        ("client.verify", wyrd_benchmark::SUCCESS),
        ("client.http", wyrd_benchmark::SUCCESS),
        ("verification.direct", "completed"),
        ("fixture.upstream", wyrd_benchmark::SUCCESS),
    ] {
        let recorded: u64 = cohort
            .series
            .iter()
            .filter(|series| series.boundary == boundary && series.outcome == outcome)
            .map(|series| series.count)
            .sum();
        assert_eq!(recorded, 2, "{boundary} in the model case");
    }
    let (first, last) = (
        Metrics::of_snapshot(&before).expect("a complete opening snapshot"),
        Metrics::of_snapshot(&after).expect("a complete drained snapshot"),
    );
    assert_eq!(
        delta(
            &first,
            &last,
            "wyrd_gateway_phase_duration_seconds_count",
            &["phase=\"account\""]
        ),
        2.0,
        "the Gateway governs each model call, which records phases only"
    );
    assert_eq!(delta(&first, &last, "outbox_events_lost_total", &[]), 0.0);
    assert_eq!(last.sum("outbox_pending", &["outbox=\"scribe\""]), 0.0);

    // What each judgment ran is an explicit read, outside the measured interval.
    for execution in judgments {
        let details = wyrd_client::verify::Execution::connect_with(execution, &admin)
            .await
            .expect("the execution handle connects")
            .details()
            .await
            .expect("the retained execution has details");
        let [requirement] = details.outcome.requirements.as_slice() else {
            panic!("one requirement: {:?}", details.outcome.requirements);
        };
        assert!(
            matches!(
                &requirement.provenance,
                Some(CallProvenance::Agent { route, .. })
                    if *route == wyrd_spec::ExecutionRoute::WyrdGateway {
                        deployment: "bench-judge".parse().expect("deployment name"),
                    }
            ),
            "{:?}",
            requirement.provenance
        );
    }
}
