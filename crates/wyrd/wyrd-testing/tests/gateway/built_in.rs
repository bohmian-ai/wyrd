//! Built-in `DeepSeek` and Grok served from a tenant's own key.
//!
//! Each journey runs one beside a custom provider the tenant already gave the
//! same name, whose key, address and prices must never mix with it. The mock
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

/// One built-in provider, as a journey sets it up and calls it.
#[derive(Clone, Copy)]
struct BuiltIn {
    /// Its adapter, also the name of its deployment and of the custom provider
    /// beside it.
    name: &'static str,
    /// The priced model both providers serve.
    model: &'static str,
    /// Every gateway route it serves, with the supplier path each must reach.
    routes: &'static [(&'static str, &'static str)],
    /// Whether a Responses call must decline storage to be sent.
    declines_storage: bool,
}

const DEEPSEEK: BuiltIn = BuiltIn {
    name: "deepseek",
    model: "deepseek-flash",
    routes: &[
        ("/v1/chat/completions", "/chat/completions"),
        ("/v1/responses", "/responses"),
    ],
    declines_storage: false,
};

const GROK: BuiltIn = BuiltIn {
    name: "grok",
    model: "grok-4.7",
    routes: &[("/v1/responses", "/v1/responses")],
    declines_storage: true,
};

impl BuiltIn {
    /// Address of the model the built-in deployment serves.
    fn address(self) -> String {
        format!("{}/{}", self.name, self.model)
    }

    /// Address of a model the built-in deployment serves that no catalog prices.
    fn unpriced(self) -> String {
        format!("{0}/{0}-unlisted", self.name)
    }

    /// Address of the custom provider's model of the same name.
    fn own(self) -> String {
        format!("acme-first/{}", self.model)
    }

    /// Name of the built-in credential.
    fn key_name(self) -> String {
        format!("{}-key", self.name)
    }

    /// The credential document submitting `secret` for the built-in provider.
    fn key(self, secret: &str) -> Value {
        json!({"name": self.key_name(), "provider": format!("builtin:{}", self.name),
            "source": {"managed_secret": {"secret": secret}}})
    }

    /// The built-in deployment, as an administrator writes it.
    fn deployment(self) -> Value {
        json!({"name": self.name, "adapter": self.name,
            "auth": {"bearer": {"credential": self.key_name()}},
            "models": [self.model, format!("{}-unlisted", self.name)]})
    }

    /// Calls `model` on `route` as `bearer` and returns the answer.
    ///
    /// # Panics
    /// Panics when the call cannot be sent.
    async fn ask(
        self,
        journey: &Journey,
        bearer: &str,
        route: &str,
        model: &str,
    ) -> reqwest::Response {
        let mut body = match route {
            "/v1/responses" => json!({"model": model, "input": "hi", "max_output_tokens": 16}),
            _ => chat(model),
        };
        if self.declines_storage {
            body["store"] = json!(false);
        }
        let headers = [("authorization", format!("Bearer {bearer}"))];
        journey.post(route, &headers, &body).await
    }

    /// Calls the built-in model on its first route as `bearer` and returns the
    /// answer's status.
    ///
    /// # Panics
    /// Panics when the call cannot be sent.
    async fn call(self, journey: &Journey, bearer: &str) -> StatusCode {
        let (route, _) = self.routes[0];
        let answer = self.ask(journey, bearer, route, &self.address()).await;
        answer.status()
    }

    /// Calls `route` for `model` as the administrator.
    ///
    /// # Panics
    /// Panics when the call cannot be sent or is refused.
    async fn answered(self, journey: &Journey, route: &str, model: &str) {
        let answer = self.ask(journey, &journey.admin, route, model).await;
        assert_eq!(answer.status(), StatusCode::OK, "{route}");
    }
}

/// Stores the built-in credential holding `secret` with its deployment, in one
/// request, and waits until the server serves it.
///
/// # Panics
/// Panics when the write is refused, echoes the key, or never takes effect.
async fn bind(built_in: BuiltIn, journey: &Journey, secret: &str) {
    let heard = journey.invalidations();
    let body = json!({"credentials": [built_in.key(secret)],
        "deployments": [built_in.deployment()]});
    let (status, text) =
        administer(journey, Method::POST, "provider-deployments", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains("sk-"), "the answer is redacted: {text}");
    journey.settled(heard + 1).await;
}

/// Answers every supplier route with 1000 input tokens, 400 of them cached,
/// and 100 output tokens, 60 of them reasoning, each as the supplier words it.
///
/// # Panics
/// Panics when a mock cannot be mounted.
async fn answer(built_in: BuiltIn, journey: &Journey) {
    let chat = json!({
        "id": "c", "object": "chat.completion", "created": 1, "model": built_in.model,
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok", "reasoning_content": "think"}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100,
            "prompt_cache_hit_tokens": 400, "prompt_cache_miss_tokens": 600,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 60}},
    });
    let responses = json!({
        "id": "r", "object": "response", "created_at": 1, "model": built_in.model,
        "status": "completed", "output": [],
        "usage": {"input_tokens": 1000, "output_tokens": 100, "total_tokens": 1100,
            "input_tokens_details": {"cached_tokens": 400},
            "output_tokens_details": {"reasoning_tokens": 60}},
    });
    for (route, supplier) in built_in.routes {
        let body = if *route == "/v1/responses" {
            &responses
        } else {
            &chat
        };
        Mock::given(method("POST"))
            .and(path(*supplier))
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
async fn assert_apart(built_in: BuiltIn, journey: &Journey, secret: &str) {
    let earlier = journey.upstream_calls().await.len();
    let status = built_in.call(journey, &journey.admin).await;
    assert_eq!(status, StatusCode::OK, "the built-in model");
    let status = call(journey, &journey.admin, &built_in.own()).await;
    assert_eq!(status, StatusCode::OK, "the custom model");
    let (_, supplier) = built_in.routes[0];
    let expected = [
        (supplier, secret.to_owned()),
        ("/v1/chat/completions", format!("sk-own-{}", built_in.name)),
    ]
    .map(|(route, key)| (route.to_owned(), format!("Bearer {key}")));
    assert_eq!(received(journey, earlier).await, expected);
}

/// The entries of `listing` a tenant had before the built-in deployment.
///
/// # Panics
/// Panics when `listing` holds no list at `field`.
fn earlier_offers(built_in: BuiltIn, listing: &Value, field: &str, name: &str) -> Vec<Value> {
    let entries = listing[field].as_array().expect("entries").iter();
    let added = format!("{}/", built_in.name);
    let own = entries.filter(|entry| {
        let address = entry[name].as_str().expect("address");
        !address.starts_with(&added)
    });
    own.cloned().collect()
}

/// Negotiates a price for the custom model and budgets its deployment, on top
/// of what [`configure`] stored, then publishes a newer catalog, so the revision
/// the budget pinned is no longer the one in force. Returns the pinned revision.
///
/// # Panics
/// Panics when the policy is refused or a catalog revision never takes effect.
async fn agree_own_terms(built_in: BuiltIn, journey: &Journey, prices: &MockServer) -> String {
    let pinned = revision_after(journey, None).await;
    let rate = |dimension: &str| json!({"dimension": dimension, "unit": "1m_tokens", "price": "2"});
    let mut policy = read(journey, "governance-policy").await;
    policy["pricing"]
        .as_array_mut()
        .expect("prices")
        .push(json!({
            "model": {"deployment": "acme-first", "model": built_in.model},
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
async fn own_terms(built_in: BuiltIn, journey: &Journey) -> [Value; 3] {
    let own = built_in.own();
    let granted = call(journey, &journey.caller, &own).await;
    assert_eq!(granted, StatusCode::OK, "the caller's grant still holds");
    let [_, offered] = listings(journey, &journey.caller).await;
    let offers = offered["items"].as_array().expect("items");
    let offer = offers.iter().find(|item| item["address"] == own);
    [
        offer.expect("the caller is offered the model").clone(),
        priced(built_in, journey, "acme-first").await,
        read(journey, "governance-policy").await,
    ]
}

/// Requires every document that would lend one of the two identities to the
/// other, send the key another way or to another address, or invent an
/// identity, to be refused and store nothing.
///
/// # Panics
/// Panics when a write is accepted, echoes a key, or changes the tenant.
async fn assert_crossings_refused(built_in: BuiltIn, journey: &Journey) {
    let before = stored(journey).await;
    let base = format!("{}/v1", journey.upstream.uri());
    let (name, key) = (built_in.name, built_in.key_name());
    let bearer = |key: &str| json!({"bearer": {"credential": key}});
    let header = json!({"api_key_header": {"header": "x-api-key", "credential": key}});
    let own = json!({"openai_compatible": {"base_url": base}});
    let moved = json!({name: {"base_url": base}});
    for (label, adapter, auth) in [
        ("custom key on the built-in", json!(name), bearer("own-key")),
        ("built-in key on the custom", own, bearer(&key)),
        (
            "built-in key on another built-in",
            json!("openai"),
            bearer(&key),
        ),
        ("key in a header", json!(name), header),
        ("no key", json!(name), json!("none")),
        ("another address", moved, bearer(&key)),
    ] {
        let body = json!({"name": "crossed", "adapter": adapter, "auth": auth,
            "models": [built_in.model]});
        let route = "provider-deployments/crossed";
        let (status, text) = administer(journey, Method::PUT, route, Some(&body)).await;
        assert!(status.is_client_error(), "{label}: {status} {text}");
    }
    for provider in [
        format!("builtin:{name}2"),
        "builtin:".to_owned(),
        format!("acme:{name}"),
        format!("{name}:"),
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
async fn assert_second_tenant_apart(built_in: BuiltIn, journey: &Journey) {
    let other = journey
        .server
        .seed_tenant(&format!("{}-other", built_in.name))
        .await;
    let other = other.expect("second tenant seeds");
    let Bootstrap::Machine { api_key, .. } = journey
        .server
        .bootstrap_service_in_tenant(other, "built_in_other", &["admin"])
        .await
        .expect("second-tenant service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    let admin = exchange(&journey.server, &api_key).await;
    let route = format!("provider-deployments/{}", built_in.name);
    let earlier = journey.upstream_calls().await.len();
    assert_eq!(built_in.call(journey, &admin).await, StatusCode::NOT_FOUND);
    let borrowed = journey
        .try_put_as(&admin, &route, built_in.deployment())
        .await;
    assert!(borrowed.status().is_client_error(), "{}", borrowed.status());
    assert_eq!(built_in.call(journey, &admin).await, StatusCode::NOT_FOUND);
    assert_eq!(received(journey, earlier).await, []);

    let own = built_in.key("sk-built-in-other");
    journey
        .put_as(
            &admin,
            &format!("provider-credentials/{}", built_in.key_name()),
            own,
        )
        .await;
    journey.put_as(&admin, &route, built_in.deployment()).await;
    assert_eq!(built_in.call(journey, &admin).await, StatusCode::OK);
    let expected = (built_in.routes[0].1, "Bearer sk-built-in-other");
    assert_eq!(
        received(journey, earlier).await,
        [(expected.0.to_owned(), expected.1.to_owned())]
    );
}

/// A tenant binds the built-in beside its own provider of the same name. What
/// it offered, priced and granted stays as it was, each model keeps its own
/// key and address through a restart, a rotation sends only the new key, a
/// revocation stops the built-in alone, and no other tenant reaches any of it.
///
/// # Panics
/// Panics when an identity crosses over, an earlier offer changes, a replaced
/// or revoked key is sent, or a second tenant reaches the first's.
async fn stay_apart(built_in: BuiltIn) {
    let credential = format!("provider-credentials/{}", built_in.key_name());
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    configure(&journey, built_in.name, built_in.model).await;
    answer(built_in, &journey).await;
    let pinned = agree_own_terms(built_in, &journey, &prices).await;
    journey.settled(6).await;
    let before = listings(&journey, &journey.admin).await;
    let terms = own_terms(built_in, &journey).await;
    assert_eq!(terms[0]["payer"], "workspace");
    assert_eq!(input_rates(&terms[1]), ["2", "2"]);
    assert_eq!(terms[2]["catalog_revision"], pinned);
    let grants = built_in.call(&journey, &journey.caller).await;
    let sent = journey.upstream_calls().await.len();

    bind(built_in, &journey, "sk-built-in-first").await;
    let after = listings(&journey, &journey.admin).await;
    for (index, (field, name)) in [("data", "id"), ("items", "address")]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            earlier_offers(built_in, &after[index], field, name),
            earlier_offers(built_in, &before[index], field, name),
            "earlier offers are unchanged"
        );
    }
    let offered = after[1]["items"].as_array().expect("items");
    let address = built_in.address();
    let added = offered.iter().find(|item| item["address"] == address);
    assert_eq!(
        added.expect("the model is discovered")["payer"],
        "workspace"
    );
    assert!(grants.is_client_error());
    let ungranted = built_in.call(&journey, &journey.caller).await;
    assert!(ungranted.is_client_error(), "binding grants nobody");
    assert_eq!(received(&journey, sent).await, []);
    assert_eq!(
        own_terms(built_in, &journey).await,
        terms,
        "binding changed them"
    );

    assert_apart(built_in, &journey, "sk-built-in-first").await;
    journey.drain_calls().await;
    let status = read(&journey, "status").await;
    // Three calls to the custom model at 2 + 2 per million; the built-in
    // model's call draws on no budget.
    let spent = status["quotas"][0]["consumed"].as_str().map(str::parse);
    assert_eq!(spent, Some(Ok(0.000_012_f64)), "{status}");
    assert_crossings_refused(built_in, &journey).await;
    let journey = journey.restart().await;
    assert_eq!(
        own_terms(built_in, &journey).await,
        terms,
        "a reload changed them"
    );
    assert_apart(built_in, &journey, "sk-built-in-first").await;

    let heard = journey.invalidations();
    let rotated = built_in.key("sk-built-in-second");
    journey.put(&credential, rotated).await;
    journey.settled(heard + 1).await;
    assert_apart(built_in, &journey, "sk-built-in-second").await;
    assert_second_tenant_apart(built_in, &journey).await;

    let heard = journey.invalidations();
    let route = format!("{credential}/revoke");
    let (status, text) = administer(&journey, Method::POST, &route, None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    journey.settled(heard + 1).await;
    let earlier = journey.upstream_calls().await.len();
    let revoked = built_in.call(&journey, &journey.admin).await;
    assert!(!revoked.is_success(), "{revoked}");
    assert_eq!(received(&journey, earlier).await, [], "nothing is sent");
    assert_eq!(
        call(&journey, &journey.admin, &built_in.own()).await,
        StatusCode::OK
    );
}

/// [`stay_apart`] for `DeepSeek`.
///
/// # Panics
/// As [`stay_apart`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn built_in_and_custom_deepseek_stay_apart() {
    Box::pin(stay_apart(DEEPSEEK)).await;
}

/// [`stay_apart`] for Grok.
///
/// # Panics
/// As [`stay_apart`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn built_in_and_custom_grok_stay_apart() {
    Box::pin(stay_apart(GROK)).await;
}

/// The pricing view's entry for the model on `deployment`.
///
/// # Panics
/// Panics when the pricing view cannot be read or omits the model.
async fn priced(built_in: BuiltIn, journey: &Journey, deployment: &str) -> Value {
    let view = read(journey, "views/pricing").await;
    let models = view["models"].as_array().expect("models");
    let served = json!({"deployment": deployment, "model": built_in.model});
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
async fn input_prices(built_in: BuiltIn, journey: &Journey) -> [Value; 2] {
    input_rates(&priced(built_in, journey, built_in.name).await)
}

/// The governance document valuing nothing itself, with a report-only budget
/// and `unknown` for calls of unknown cost.
pub(crate) fn governed(unknown: &str) -> Value {
    json!({"limits": [], "pricing": [], "unknown_cost": unknown,
        "budgets": [{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
            "amount": "100", "currency": "USD"}]})
}

/// Every route costs the same for the same usage, cached input at its own rate
/// and reasoning inside the output. A refreshed catalog reprices later calls
/// while the budget keeps the revision it pinned, the tenant's own price wins
/// over both, and a model nobody prices is answered at unknown cost until the
/// tenant refuses that.
///
/// # Panics
/// Panics when a recorded cost, the budget's spend or a price in force
/// differs, or a refused call reaches the supplier.
async fn costed_once(built_in: BuiltIn) {
    let (model, unpriced) = (built_in.address(), built_in.unpriced());
    // A provider serving one route answers every call on it.
    let (first, _) = built_in.routes[0];
    let (last, _) = built_in.routes[built_in.routes.len() - 1];
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    let pinned = revision_after(&journey, None).await;
    answer(built_in, &journey).await;
    bind(built_in, &journey, "sk-built-in-first").await;
    journey.capture_metadata().await;
    journey
        .put("governance-policy", governed("allow_unpriced"))
        .await;

    built_in.answered(&journey, first, &model).await;
    built_in.answered(&journey, last, &model).await;
    assert_eq!(input_prices(built_in, &journey).await, ["5", "5"]);
    serve_prices(&prices, 10).await;
    revision_after(&journey, Some(&pinned)).await;
    assert_eq!(input_prices(built_in, &journey).await, ["10", "5"]);
    built_in.answered(&journey, first, &model).await;
    built_in.answered(&journey, first, &unpriced).await;
    journey.drain_calls().await;
    let status = read(&journey, "status").await;
    // Three calls at the pinned 600 x 5 + 400 x 1 + 100 x 15 per million.
    let spent = status["quotas"][0]["consumed"].as_str().map(str::parse);
    assert_eq!(spent, Some(Ok(0.0147_f64)), "{status}");

    let price =
        |dimension: &str| json!({"dimension": dimension, "unit": "1m_tokens", "price": "2"});
    let negotiated = json!({"model": {"deployment": built_in.name, "model": built_in.model},
        "currency": "USD", "effective_at": "2020-01-01T00:00:00Z",
        "rates": [price("input_tokens"), price("output_tokens")]});
    let (stored, text) =
        administer(&journey, Method::POST, "model-prices", Some(&negotiated)).await;
    assert!(stored.is_success(), "{text}");
    assert_eq!(input_prices(built_in, &journey).await, ["2", "2"]);
    built_in.answered(&journey, last, &model).await;

    journey
        .put("governance-policy", {
            let mut policy = read(&journey, "governance-policy").await;
            policy["unknown_cost"] = json!("reject");
            policy
        })
        .await;
    let dispatched = journey.upstream_calls().await.len();
    let refused = built_in
        .ask(&journey, &journey.admin, first, &unpriced)
        .await;
    refusal(refused, 422, "WYRD_GATEWAY_422_COST_UNBOUNDED", openai_code).await;
    assert_eq!(received(&journey, dispatched).await, [], "nothing is sent");
    built_in.answered(&journey, first, &model).await;

    let inspector = api_key(&journey.server, "built-in-inspector", &["admin"]).await;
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

/// [`costed_once`] for `DeepSeek`.
///
/// # Panics
/// As [`costed_once`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn deepseek_usage_is_costed_once_from_the_price_in_force() {
    Box::pin(costed_once(DEEPSEEK)).await;
}

/// [`costed_once`] for Grok, whose model another supplier sells at another price.
///
/// # Panics
/// As [`costed_once`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn grok_usage_is_costed_once_from_the_price_in_force() {
    Box::pin(costed_once(GROK)).await;
}

/// A tenant on a plan without any Wyrd credit calls every route with its own
/// key, and is charged nothing by Wyrd.
///
/// # Panics
/// Panics when a call fails or the workspace is charged or invoiced.
async fn never_debited(built_in: BuiltIn) {
    let billing = BillingSimulator::start().expect("billing authority starts");
    let journey = Journey::start_selling(billing.clone()).await;
    answer(built_in, &journey).await;
    bind(built_in, &journey, "sk-built-in-first").await;
    for (route, _) in built_in.routes {
        built_in
            .answered(&journey, route, &built_in.address())
            .await;
    }
    journey.drain_calls().await;
    assert_eq!(received(&journey, 0).await.len(), built_in.routes.len());
    assert_eq!(billing.charges(), []);
    assert_eq!(billing.documents(), [], "nothing is invoiced");
}

/// [`never_debited`] for `DeepSeek`.
///
/// # Panics
/// As [`never_debited`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn deepseek_on_a_tenants_own_key_is_never_debited() {
    Box::pin(never_debited(DEEPSEEK)).await;
}

/// [`never_debited`] for Grok.
///
/// # Panics
/// As [`never_debited`] does.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn grok_on_a_tenants_own_key_is_never_debited() {
    Box::pin(never_debited(GROK)).await;
}
