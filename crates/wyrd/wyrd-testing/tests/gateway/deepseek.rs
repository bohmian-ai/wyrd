//! Built-in `DeepSeek` served from a tenant's own key.
//!
//! Each journey runs it beside a custom provider the tenant already named
//! `deepseek`, whose key, address and prices must never mix with it. The mock
//! upstream receives both, told apart by path and bearer.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_testing::Bootstrap;
use wyrd_testing::billing::BillingSimulator;

use crate::harness::{Journey, api_key, chat, exchange, openai_code, refusal};
use crate::identities::{administer, call, configure, listings, read, stored};
use crate::resilience::{revision_after, serve_prices};

/// The model the built-in deployment serves.
const MODEL: &str = "deepseek/deepseek-flash";

/// A model the built-in deployment serves that no catalog prices.
const UNPRICED: &str = "deepseek/deepseek-unlisted";

/// The custom provider's model of the same name.
const OWN: &str = "acme-first/deepseek-flash";

/// Key of the custom provider, as [`configure`] stores it.
const OWN_KEY: &str = "sk-own-deepseek";

/// The credential document submitting `secret` for the built-in provider.
fn key(secret: &str) -> Value {
    json!({"name": "deepseek-key", "provider": "builtin:deepseek",
        "source": {"managed_secret": {"secret": secret}}})
}

/// The built-in deployment, as an administrator writes it.
fn deployment() -> Value {
    json!({"name": "deepseek", "adapter": "deepseek",
        "auth": {"bearer": {"credential": "deepseek-key"}},
        "models": ["deepseek-flash", "deepseek-unlisted"]})
}

/// Stores the built-in credential holding `secret` with its deployment, in one
/// request, and waits until the server serves it.
///
/// # Panics
/// Panics when the write is refused, echoes the key, or never takes effect.
async fn bind(journey: &Journey, secret: &str) {
    let heard = journey.invalidations();
    let body = json!({"credentials": [key(secret)], "deployments": [deployment()]});
    let (status, text) =
        administer(journey, Method::POST, "provider-deployments", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains("sk-"), "the answer is redacted: {text}");
    journey.settled(heard + 1).await;
}

/// Answers both `DeepSeek` routes with 1000 input tokens, 400 of them cached,
/// and 100 output tokens, 60 of them reasoning, each as the supplier words it.
///
/// # Panics
/// Panics when a mock cannot be mounted.
async fn answer(journey: &Journey) {
    let chat = json!({
        "id": "c", "object": "chat.completion", "created": 1, "model": "deepseek-flash",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok", "reasoning_content": "think"}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100,
            "prompt_cache_hit_tokens": 400, "prompt_cache_miss_tokens": 600,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 60}},
    });
    let responses = json!({
        "id": "r", "object": "response", "created_at": 1, "model": "deepseek-flash",
        "status": "completed", "output": [],
        "usage": {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100,
            "input_tokens_details": {"cached_tokens": 400},
            "output_tokens_details": {"reasoning_tokens": 60}},
    });
    for (route, body) in [("/chat/completions", chat), ("/responses", responses)] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&journey.upstream)
            .await;
    }
}

/// Path and bearer of every supplier request after the first `earlier`.
///
/// # Panics
/// Panics when a request carries no readable bearer.
async fn received(journey: &Journey, earlier: usize) -> Vec<(String, String)> {
    journey.upstream_calls().await[earlier..]
        .iter()
        .map(|request| {
            let bearer = request.headers["authorization"].to_str().expect("text");
            (request.url.path().to_owned(), bearer.to_owned())
        })
        .collect()
}

/// Calls the built-in and the custom model, requiring each to reach its own
/// address with its own key, the built-in one's being `secret`.
///
/// # Panics
/// Panics when a call fails or either key or address crosses over.
async fn assert_apart(journey: &Journey, secret: &str) {
    let earlier = journey.upstream_calls().await.len();
    for model in [MODEL, OWN] {
        let status = call(journey, &journey.admin, model).await;
        assert_eq!(status, StatusCode::OK, "{model}");
    }
    let expected = [
        ("/chat/completions", secret),
        ("/v1/chat/completions", OWN_KEY),
    ]
    .map(|(route, key)| (route.to_owned(), format!("Bearer {key}")));
    assert_eq!(received(journey, earlier).await, expected);
}

/// The entries of `listing` a tenant had before the built-in deployment.
///
/// # Panics
/// Panics when `listing` holds no list at `field`.
fn earlier_offers(listing: &Value, field: &str, name: &str) -> Vec<Value> {
    let entries = listing[field].as_array().expect("entries").iter();
    let own = entries.filter(|entry| {
        let address = entry[name].as_str().expect("address");
        !address.starts_with("deepseek/")
    });
    own.cloned().collect()
}

/// Negotiates a price for the custom model and budgets its deployment, on top
/// of what [`configure`] stored, then publishes a newer catalog, so the revision
/// the budget pinned is no longer the one in force. Returns the pinned revision.
///
/// # Panics
/// Panics when the policy is refused or a catalog revision never takes effect.
async fn agree_own_terms(journey: &Journey, prices: &MockServer) -> String {
    let pinned = revision_after(journey, None).await;
    let rate = |dimension: &str| json!({"dimension": dimension, "unit": "1m_tokens", "price": "2"});
    let mut policy = read(journey, "governance-policy").await;
    policy["pricing"]
        .as_array_mut()
        .expect("prices")
        .push(json!({
            "model": {"deployment": "acme-first", "model": "deepseek-flash"},
            "version": "negotiated-v1", "currency": "USD",
            "effective_at": "2020-01-01T00:00:00Z", "active": true,
            "rates": [rate("input_tokens"), rate("output_tokens")],
        }));
    policy["budgets"] = json!([{"subject": "tenant",
        "target": {"deployment": {"deployment": "acme-first"}},
        "period": "calendar_day_utc", "amount": "100", "currency": "USD"}]);
    journey.put("governance-policy", policy).await;
    serve_prices(prices, 10).await;
    revision_after(journey, Some(&pinned)).await;
    pinned
}

/// The terms the custom model is served on: what a caller holding only an
/// invoke grant is offered, payer included, the price in force, and the policy
/// holding its negotiated version, its budget and the catalog revision that
/// budget is pinned to. Reading them makes one call as that caller.
///
/// # Panics
/// Panics when the caller is refused the model or a read fails or omits it.
async fn own_terms(journey: &Journey) -> [Value; 3] {
    let granted = call(journey, &journey.caller, OWN).await;
    assert_eq!(granted, StatusCode::OK, "the caller's grant still holds");
    let [_, offered] = listings(journey, &journey.caller).await;
    let offers = offered["items"].as_array().expect("items");
    let offer = offers.iter().find(|item| item["address"] == OWN);
    [
        offer.expect("the caller is offered the model").clone(),
        priced(journey, "acme-first").await,
        read(journey, "governance-policy").await,
    ]
}

/// Requires every document that would lend one `deepseek` identity to the
/// other, send the key another way or to another address, or invent an
/// identity, to be refused and store nothing.
///
/// # Panics
/// Panics when a write is accepted, echoes a key, or changes the tenant.
async fn assert_crossings_refused(journey: &Journey) {
    let before = stored(journey).await;
    let base = format!("{}/v1", journey.upstream.uri());
    let bearer = |key: &str| json!({"bearer": {"credential": key}});
    let header =
        |name: &str| json!({"api_key_header": {"header": name, "credential": "deepseek-key"}});
    let own = json!({"openai_compatible": {"base_url": base}});
    let moved = json!({"deepseek": {"base_url": base}});
    for (label, adapter, auth) in [
        (
            "custom key on the built-in",
            json!("deepseek"),
            bearer("own-key"),
        ),
        ("built-in key on the custom", own, bearer("deepseek-key")),
        (
            "built-in key on another built-in",
            json!("openai"),
            bearer("deepseek-key"),
        ),
        ("key in a header", json!("deepseek"), header("x-api-key")),
        ("no key", json!("deepseek"), json!("none")),
        ("another address", moved, bearer("deepseek-key")),
    ] {
        let body = json!({"name": "crossed", "adapter": adapter, "auth": auth,
            "models": ["deepseek-flash"]});
        let route = "provider-deployments/crossed";
        let (status, text) = administer(journey, Method::PUT, route, Some(&body)).await;
        assert!(status.is_client_error(), "{label}: {status} {text}");
    }
    for provider in [
        "builtin:deepseek2",
        "builtin:",
        "acme:deepseek",
        "deepseek:",
    ] {
        let body = json!({"name": "crossed", "provider": provider,
            "source": {"managed_secret": {"secret": "sk-submitted"}}});
        let route = "provider-credentials/crossed";
        let (status, text) = administer(journey, Method::PUT, route, Some(&body)).await;
        assert!(status.is_client_error(), "{provider}: {status} {text}");
        assert!(!text.contains("sk-submitted"), "{provider}: {text}");
    }
    assert_eq!(stored(journey).await, before);
}

/// Requires a second tenant to see and reach nothing of the first's: not its
/// model, not its credential by name, and only its own key once it binds one.
///
/// # Panics
/// Panics when the second tenant reaches the first's key or model, or cannot
/// use its own.
async fn assert_second_tenant_apart(journey: &Journey) {
    let other = journey.server.seed_tenant("deepseek-other").await;
    let other = other.expect("second tenant seeds");
    let Bootstrap::Machine { api_key, .. } = journey
        .server
        .bootstrap_service_in_tenant(other, "deepseek_other", &["admin"])
        .await
        .expect("second-tenant service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    let admin = exchange(&journey.server, &api_key).await;
    let earlier = journey.upstream_calls().await.len();
    assert_eq!(call(journey, &admin, MODEL).await, StatusCode::NOT_FOUND);
    let borrowed = journey
        .try_put_as(&admin, "provider-deployments/deepseek", deployment())
        .await;
    assert!(borrowed.status().is_client_error(), "{}", borrowed.status());
    assert_eq!(call(journey, &admin, MODEL).await, StatusCode::NOT_FOUND);
    assert_eq!(received(journey, earlier).await, []);

    let own = key("sk-deepseek-other");
    journey
        .put_as(&admin, "provider-credentials/deepseek-key", own)
        .await;
    journey
        .put_as(&admin, "provider-deployments/deepseek", deployment())
        .await;
    assert_eq!(call(journey, &admin, MODEL).await, StatusCode::OK);
    let expected = ("/chat/completions", "Bearer sk-deepseek-other");
    assert_eq!(
        received(journey, earlier).await,
        [(expected.0.to_owned(), expected.1.to_owned())]
    );
}

/// A tenant binds the built-in beside its own provider named `deepseek`. What
/// it offered, priced and granted stays as it was, each model keeps its own
/// key and address through a restart, a rotation sends only the new key, a
/// revocation stops the built-in alone, and no other tenant reaches any of it.
///
/// # Panics
/// Panics when an identity crosses over, an earlier offer changes, a replaced
/// or revoked key is sent, or a second tenant reaches the first's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn built_in_and_custom_deepseek_stay_apart() {
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    configure(&journey).await;
    answer(&journey).await;
    let pinned = agree_own_terms(&journey, &prices).await;
    journey.settled(6).await;
    let before = listings(&journey, &journey.admin).await;
    let terms = own_terms(&journey).await;
    assert_eq!(terms[0]["payer"], "workspace");
    assert_eq!(input_rates(&terms[1]), ["2", "2"]);
    assert_eq!(terms[2]["catalog_revision"], pinned);
    let grants = call(&journey, &journey.caller, MODEL).await;
    let sent = journey.upstream_calls().await.len();

    bind(&journey, "sk-deepseek-first").await;
    let after = listings(&journey, &journey.admin).await;
    for (index, (field, name)) in [("data", "id"), ("items", "address")]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            earlier_offers(&after[index], field, name),
            earlier_offers(&before[index], field, name),
            "earlier offers are unchanged"
        );
    }
    let offered = after[1]["items"].as_array().expect("items");
    let flash = offered.iter().find(|item| item["address"] == MODEL);
    assert_eq!(
        flash.expect("the model is discovered")["payer"],
        "workspace"
    );
    assert!(grants.is_client_error());
    let ungranted = call(&journey, &journey.caller, MODEL).await;
    assert!(ungranted.is_client_error(), "binding grants nobody");
    assert_eq!(received(&journey, sent).await, []);
    assert_eq!(own_terms(&journey).await, terms, "binding changed them");

    assert_apart(&journey, "sk-deepseek-first").await;
    journey.drain_calls().await;
    let status = read(&journey, "status").await;
    // Three calls to the custom model at 2 + 2 per million; the built-in
    // model's call draws on no budget.
    let spent = status["quotas"][0]["consumed"].as_str().map(str::parse);
    assert_eq!(spent, Some(Ok(0.000_012_f64)), "{status}");
    assert_crossings_refused(&journey).await;
    let journey = journey.restart().await;
    assert_eq!(own_terms(&journey).await, terms, "a reload changed them");
    assert_apart(&journey, "sk-deepseek-first").await;

    let heard = journey.invalidations();
    let rotated = key("sk-deepseek-second");
    journey
        .put("provider-credentials/deepseek-key", rotated)
        .await;
    journey.settled(heard + 1).await;
    assert_apart(&journey, "sk-deepseek-second").await;
    assert_second_tenant_apart(&journey).await;

    let heard = journey.invalidations();
    let route = "provider-credentials/deepseek-key/revoke";
    let (status, text) = administer(&journey, Method::POST, route, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    journey.settled(heard + 1).await;
    let earlier = journey.upstream_calls().await.len();
    let revoked = call(&journey, &journey.admin, MODEL).await;
    assert!(!revoked.is_success(), "{revoked}");
    assert_eq!(received(&journey, earlier).await, [], "nothing is sent");
    assert_eq!(call(&journey, &journey.admin, OWN).await, StatusCode::OK);
}

/// Calls `route` for `model` as the administrator.
///
/// # Panics
/// Panics when the call cannot be sent or is refused.
pub(crate) async fn answered(journey: &Journey, route: &str, model: &str) {
    let bearer = [("authorization", format!("Bearer {}", journey.admin))];
    let body = match route {
        "/v1/responses" => json!({"model": model, "input": "hi", "max_output_tokens": 16}),
        _ => chat(model),
    };
    let answer = journey.post(route, &bearer, &body).await;
    assert_eq!(answer.status(), StatusCode::OK, "{route}");
}

/// The pricing view's entry for `deepseek-flash` on `deployment`.
///
/// # Panics
/// Panics when the pricing view cannot be read or omits the model.
async fn priced(journey: &Journey, deployment: &str) -> Value {
    let view = read(journey, "views/pricing").await;
    let models = view["models"].as_array().expect("models");
    let served = json!({"deployment": deployment, "model": "deepseek-flash"});
    let model = models.iter().find(|model| model["model"] == served);
    model.expect("the model is priced").clone()
}

/// The input prices of a pricing view `model` in force for analytics and for
/// enforcement.
///
/// # Panics
/// Panics when either has no input price.
fn input_rates(model: &Value) -> [Value; 2] {
    ["analytics", "enforcement"].map(|book| {
        let rates = model[book]["rates"].as_array().expect("rates");
        let input = rates
            .iter()
            .find(|rate| rate["dimension"] == "input_tokens");
        input.expect("input rate")["price"].clone()
    })
}

/// [`input_rates`] of the built-in model now.
///
/// # Panics
/// Panics when the model is not priced.
async fn input_prices(journey: &Journey) -> [Value; 2] {
    input_rates(&priced(journey, "deepseek").await)
}

/// The governance document valuing nothing itself, with a report-only budget
/// and `unknown` for calls of unknown cost.
pub(crate) fn governed(unknown: &str) -> Value {
    json!({"limits": [], "pricing": [], "unknown_cost": unknown,
        "budgets": [{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
            "amount": "100", "currency": "USD"}]})
}

/// Both routes cost the same for the same usage, cached input at its own rate
/// and reasoning inside the output. A refreshed catalog reprices later calls
/// while the budget keeps the revision it pinned, the tenant's own price wins
/// over both, and a model nobody prices is answered at unknown cost until the
/// tenant refuses that.
///
/// # Panics
/// Panics when a recorded cost, the budget's spend or a price in force
/// differs, or a refused call reaches the supplier.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn deepseek_usage_is_costed_once_from_the_price_in_force() {
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    let pinned = revision_after(&journey, None).await;
    answer(&journey).await;
    bind(&journey, "sk-deepseek-first").await;
    journey.capture_metadata().await;
    journey
        .put("governance-policy", governed("allow_unpriced"))
        .await;

    answered(&journey, "/v1/chat/completions", MODEL).await;
    answered(&journey, "/v1/responses", MODEL).await;
    assert_eq!(input_prices(&journey).await, ["5", "5"]);
    serve_prices(&prices, 10).await;
    revision_after(&journey, Some(&pinned)).await;
    assert_eq!(input_prices(&journey).await, ["10", "5"]);
    answered(&journey, "/v1/chat/completions", MODEL).await;
    answered(&journey, "/v1/chat/completions", UNPRICED).await;
    journey.drain_calls().await;
    let status = read(&journey, "status").await;
    // Three calls at the pinned 600 x 5 + 400 x 1 + 100 x 15 per million.
    let spent = status["quotas"][0]["consumed"].as_str().map(str::parse);
    assert_eq!(spent, Some(Ok(0.0147_f64)), "{status}");

    let price =
        |dimension: &str| json!({"dimension": dimension, "unit": "1m_tokens", "price": "2"});
    let negotiated = json!({"model": {"deployment": "deepseek", "model": "deepseek-flash"},
        "currency": "USD", "effective_at": "2020-01-01T00:00:00Z",
        "rates": [price("input_tokens"), price("output_tokens")]});
    let (stored, text) =
        administer(&journey, Method::POST, "model-prices", Some(&negotiated)).await;
    assert!(stored.is_success(), "{text}");
    assert_eq!(input_prices(&journey).await, ["2", "2"]);
    answered(&journey, "/v1/responses", MODEL).await;

    journey
        .put("governance-policy", {
            let mut policy = read(&journey, "governance-policy").await;
            policy["unknown_cost"] = json!("reject");
            policy
        })
        .await;
    let dispatched = journey.upstream_calls().await.len();
    let bearer = [("authorization", format!("Bearer {}", journey.admin))];
    let refused = journey
        .post("/v1/chat/completions", &bearer, &chat(UNPRICED))
        .await;
    refusal(refused, 422, "WYRD_GATEWAY_422_COST_UNBOUNDED", openai_code).await;
    assert_eq!(received(&journey, dispatched).await, [], "nothing is sent");
    answered(&journey, "/v1/chat/completions", MODEL).await;

    let inspector = api_key(&journey.server, "deepseek-inspector", &["admin"]).await;
    journey.drain_calls().await;
    let sql = "SELECT cost FROM bifrost.gateway.calls WHERE NOT refused ORDER BY started_at";
    let rows = journey.captured_json(&inspector, sql, 6).await;
    let costs: Vec<Option<f64>> = rows
        .iter()
        .map(|row| {
            let cost = row.get("cost").and_then(Value::as_str);
            cost.map(|cost| cost.parse().expect("a decimal cost"))
        })
        .collect();
    let expected = [0.0049, 0.0049, 0.0079].map(Some);
    assert_eq!(costs[..3], expected, "{rows:?}");
    assert_eq!(costs[3..], [None, Some(0.0022), Some(0.0022)], "{rows:?}");
}

/// A tenant on a plan without any Wyrd credit calls both routes with its own
/// key, and is charged nothing by Wyrd.
///
/// # Panics
/// Panics when a call fails or the workspace is charged or invoiced.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn deepseek_on_a_tenants_own_key_is_never_debited() {
    let billing = BillingSimulator::start().expect("billing authority starts");
    let journey = Journey::start_selling(billing.clone()).await;
    answer(&journey).await;
    bind(&journey, "sk-deepseek-first").await;
    answered(&journey, "/v1/chat/completions", MODEL).await;
    answered(&journey, "/v1/responses", MODEL).await;
    journey.drain_calls().await;
    assert_eq!(received(&journey, 0).await.len(), 2);
    assert_eq!(billing.charges(), []);
    assert_eq!(billing.documents(), [], "nothing is invoiced");
}
