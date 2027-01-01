//! Built-in Mistral and Meta served side by side from a tenant's own keys.
//!
//! Both speak `OpenAI` Chat Completions at the same path, so the mock upstream
//! tells them, and the tenant's other providers, apart by bearer and model.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_runtime::Permission;
use wyrd_spec::auth::GatewayAccess;
use wyrd_testing::Bootstrap;
use wyrd_testing::billing::BillingSimulator;

use crate::built_in::governed;
use crate::harness::{Journey, PROVIDER_KEY, api_key, chat, exchange, openai_code, refusal};
use crate::identities::{administer, call, configure, listings, read, stored};
use crate::resilience::{revision_after, serve_prices};

/// A supplier these journeys bind: its name, which is also its adapter and
/// deployment, and the exact model it is qualified with.
type Supplier = (&'static str, &'static str);

/// Mistral with its qualified model.
const MISTRAL: Supplier = ("mistral", "mistral-large-4-0");

/// Meta with its qualified model.
const META: Supplier = ("meta", "muse-spark-1.3");

/// A Mistral identifier next to the priced one that no catalog entry names.
const UNPRICED: &str = "mistral-large-4-1";

/// The credential document submitting `secret` for the built-in `name`.
fn key(name: &str, secret: &str) -> Value {
    json!({"name": format!("{name}-key"), "provider": format!("builtin:{name}"),
        "source": {"managed_secret": {"secret": secret}}})
}

/// The deployment of `supplier` offering `models`, as an administrator writes
/// it.
fn deployment((name, _): Supplier, models: &[&str]) -> Value {
    json!({"name": name, "adapter": name, "models": models,
        "auth": {"bearer": {"credential": format!("{name}-key")}}})
}

/// The address callers name `supplier`'s model by.
fn address((name, model): Supplier) -> String {
    format!("{name}/{model}")
}

/// Stores `supplier`'s credential holding `secret` with its deployment offering
/// `models`, in one request, and waits until the server serves it.
///
/// # Panics
/// Panics when the write is refused, echoes the key, or never takes effect.
async fn bind(journey: &Journey, supplier: Supplier, models: &[&str], secret: &str) {
    let heard = journey.invalidations();
    let body = json!({"credentials": [key(supplier.0, secret)],
        "deployments": [deployment(supplier, models)]});
    let (status, text) =
        administer(journey, Method::POST, "provider-deployments", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains("sk-"), "the answer is redacted: {text}");
    journey.settled(heard + 1).await;
}

/// Replaces the stored key of `supplier` with `secret` and waits until the
/// running server has reloaded it.
///
/// # Panics
/// Panics when the write is refused or never takes effect.
async fn rotate(journey: &Journey, supplier: Supplier, secret: &str) {
    let heard = journey.invalidations();
    let route = format!("provider-credentials/{}-key", supplier.0);
    journey.put(&route, key(supplier.0, secret)).await;
    journey.settled(heard + 1).await;
}

/// Path, bearer and model of every supplier request after the first `earlier`.
///
/// # Panics
/// Panics when a request carries no readable bearer or JSON body.
async fn received(journey: &Journey, earlier: usize) -> Vec<[String; 3]> {
    journey.upstream_calls().await[earlier..]
        .iter()
        .map(|request| {
            let bearer = request.headers["authorization"].to_str().expect("text");
            let body: Value = request.body_json().expect("JSON body");
            let model = body["model"].as_str().expect("model").to_owned();
            [request.url.path().to_owned(), bearer.to_owned(), model]
        })
        .collect()
}

/// Calls each supplier and the tenant's `OpenAI` model once as the
/// administrator, requiring each of `served` to reach its supplier with its own
/// key and stripped model, and a supplier without a key to send nothing.
///
/// # Panics
/// Panics when a call answers otherwise or a key, path or model crosses over.
async fn assert_apart(journey: &Journey, served: [(Supplier, Option<&str>); 2]) {
    let earlier = journey.upstream_calls().await.len();
    let mut expected = Vec::new();
    for (supplier, secret) in served
        .into_iter()
        .chain([(("openai", "gpt-4o"), Some(PROVIDER_KEY))])
    {
        let status = call(journey, &journey.admin, &address(supplier)).await;
        assert_eq!(status.is_success(), secret.is_some(), "{supplier:?}");
        expected.extend(secret.map(|secret| {
            let bearer = format!("Bearer {secret}");
            [
                "/v1/chat/completions".to_owned(),
                bearer,
                supplier.1.to_owned(),
            ]
        }));
    }
    assert_eq!(received(journey, earlier).await, expected);
}

/// Calls `model` as the administrator.
///
/// # Panics
/// Panics when the call cannot be sent or is refused.
async fn answered(journey: &Journey, model: &str) {
    let status = call(journey, &journey.admin, model).await;
    assert_eq!(status, StatusCode::OK, "{model}");
}

/// The capability entries of `listing` that `deployment` does not own.
///
/// # Panics
/// Panics when `listing` is not a capability page.
fn others(listing: &Value, deployment: &str) -> Vec<Value> {
    let own = format!("{deployment}/");
    let items = listing["items"].as_array().expect("items").iter();
    items
        .filter(|item| !item["address"].as_str().expect("address").starts_with(&own))
        .cloned()
        .collect()
}

/// Requires every document that would lend one identity of the two suppliers,
/// or a tenant provider of the same name, to another, send a key another way or
/// to another address, to be refused and store nothing.
///
/// # Panics
/// Panics when a write is accepted, echoes a key, or changes the tenant.
async fn assert_crossings_refused(journey: &Journey) {
    for name in [MISTRAL.0, META.0] {
        let own = json!({"name": format!("own-{name}"), "provider": name,
            "source": {"managed_secret": {"secret": "sk-own"}}});
        journey
            .put(&format!("provider-credentials/own-{name}"), own)
            .await;
    }
    let before = stored(journey).await;
    let base = format!("{}/v1", journey.upstream.uri());
    let bearer = |key: &str| json!({"bearer": {"credential": key}});
    for (name, other) in [(MISTRAL.0, META.0), (META.0, MISTRAL.0)] {
        let key = format!("{name}-key");
        let header = json!({"api_key_header": {"header": "x-api-key", "credential": key}});
        let compatible = json!({"openai_compatible": {"base_url": base}});
        for (label, adapter, auth) in [
            ("custom key", json!(name), bearer(&format!("own-{name}"))),
            (
                "other supplier's key",
                json!(name),
                bearer(&format!("{other}-key")),
            ),
            ("key on a custom endpoint", compatible, bearer(&key)),
            ("key on another built-in", json!("openai"), bearer(&key)),
            ("key in a header", json!(name), header),
            ("no key", json!(name), json!("none")),
            (
                "another address",
                json!({name: {"base_url": base}}),
                bearer(&key),
            ),
        ] {
            let body = json!({"name": "crossed", "adapter": adapter, "auth": auth});
            let route = "provider-deployments/crossed";
            let (status, text) = administer(journey, Method::PUT, route, Some(&body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{name} {label}: {text}");
            assert!(!text.contains("sk-"), "{name} {label}: {text}");
        }
    }
    assert_eq!(stored(journey).await, before);
}

/// Requires a caller granted Meta alone to be offered and served only that, and
/// neither supplier to serve a model its deployment does not list.
///
/// # Panics
/// Panics when the caller sees or reaches Mistral, or an unlisted model is
/// served.
async fn assert_restricted(journey: &Journey) {
    let granted = GatewayAccess::Deployment {
        deployment: META.0.parse().expect("deployment name"),
    };
    let role = "meta_invoker";
    let seeded = journey
        .server
        .seed_role(role, &[Permission::gateway_invoke(granted)])
        .await;
    seeded.expect("role seeds");
    let caller = api_key(&journey.server, "meta_only", &[role]).await;
    let caller = exchange(&journey.server, &caller).await;
    let [models, offered] = listings(journey, &caller).await;
    let listed = models["data"].as_array().expect("models");
    assert_eq!(listed.len(), 1, "{models}");
    assert_eq!(listed[0]["id"], address(META));
    assert_eq!(offered["items"].as_array().map(Vec::len), Some(1));

    let earlier = journey.upstream_calls().await.len();
    assert!(
        call(journey, &caller, &address(MISTRAL))
            .await
            .is_client_error()
    );
    for (supplier, unlisted) in [(MISTRAL, META.1), (META, MISTRAL.1)] {
        let crossed = address((supplier.0, unlisted));
        let refused = call(journey, &journey.admin, &crossed).await;
        assert!(refused.is_client_error(), "{crossed}: {refused}");
    }
    assert_eq!(received(journey, earlier).await, [] as [[String; 3]; 0]);
    assert_eq!(call(journey, &caller, &address(META)).await, StatusCode::OK);
}

/// Requires a second tenant to reach neither supplier through the first's
/// credentials, by model or by credential name, and its own key to serve it
/// alone.
///
/// # Panics
/// Panics when the second tenant reaches the first's key or model, or cannot
/// use its own.
async fn assert_second_tenant_apart(journey: &Journey) {
    let other = journey.server.seed_tenant("chat-suppliers-other").await;
    let Bootstrap::Machine { api_key, .. } = journey
        .server
        .bootstrap_service_in_tenant(other.expect("tenant seeds"), "chat_other", &["admin"])
        .await
        .expect("second-tenant service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    let admin = exchange(&journey.server, &api_key).await;
    let earlier = journey.upstream_calls().await.len();
    for supplier in [MISTRAL, META] {
        let model = address(supplier);
        assert_eq!(call(journey, &admin, &model).await, StatusCode::NOT_FOUND);
        let route = format!("provider-deployments/{}", supplier.0);
        let borrowed = deployment(supplier, &[supplier.1]);
        let borrowed = journey.try_put_as(&admin, &route, borrowed).await;
        assert!(borrowed.status().is_client_error(), "{}", borrowed.status());
    }
    assert_eq!(received(journey, earlier).await, [] as [[String; 3]; 0]);

    journey
        .put_as(
            &admin,
            "provider-credentials/mistral-key",
            key(MISTRAL.0, "sk-mistral-other"),
        )
        .await;
    journey
        .put_as(
            &admin,
            "provider-deployments/mistral",
            deployment(MISTRAL, &[MISTRAL.1]),
        )
        .await;
    assert_eq!(
        call(journey, &admin, &address(MISTRAL)).await,
        StatusCode::OK
    );
    assert_eq!(
        received(journey, earlier).await,
        [["/v1/chat/completions", "Bearer sk-mistral-other", MISTRAL.1].map(str::to_owned)]
    );
}

/// A tenant binds Mistral, then Meta, beside its own providers. Each step
/// leaves every other offer as it was, and discovery, grants, model lists,
/// keys, a restart, and each supplier's own rotation and revocation never reach
/// the other, the tenant's `OpenAI` model or another tenant.
///
/// # Panics
/// Panics when an identity crosses over, another offer changes, or a replaced or
/// revoked key is sent.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn mistral_and_meta_stay_apart() {
    let journey = Journey::start().await;
    configure(&journey, "deepseek", "deepseek-flash").await;
    journey.settled(5).await;
    for (supplier, secret) in [(MISTRAL, "sk-mistral-first"), (META, "sk-meta-first")] {
        let [_, before] = listings(&journey, &journey.admin).await;
        bind(&journey, supplier, &[supplier.1], secret).await;
        let [_, after] = listings(&journey, &journey.admin).await;
        assert_eq!(
            others(&after, supplier.0),
            before["items"].as_array().expect("items")[..]
        );
        let items = after["items"].as_array().expect("items");
        let added = items
            .iter()
            .find(|item| item["address"] == address(supplier));
        let added = added.expect("the model is discovered");
        assert_eq!(added["payer"], "workspace");
        let operations = added["operations"].as_array().expect("operations");
        assert_eq!(operations.len(), 1, "{added}");
        assert_eq!(operations[0]["operation"], "chat_completions");
        let ungranted = call(&journey, &journey.caller, &address(supplier)).await;
        assert!(ungranted.is_client_error(), "binding grants nobody");
    }
    let first = [
        (MISTRAL, Some("sk-mistral-first")),
        (META, Some("sk-meta-first")),
    ];
    assert_apart(&journey, first).await;
    assert_crossings_refused(&journey).await;
    assert_restricted(&journey).await;
    let journey = journey.restart().await;
    assert_apart(&journey, first).await;

    let second = [
        (MISTRAL, Some("sk-mistral-second")),
        (META, Some("sk-meta-second")),
    ];
    rotate(&journey, MISTRAL, "sk-mistral-second").await;
    assert_apart(&journey, [second[0], first[1]]).await;
    rotate(&journey, META, "sk-meta-second").await;
    assert_apart(&journey, second).await;
    let journey = journey.restart().await;
    assert_apart(&journey, second).await;
    assert_second_tenant_apart(&journey).await;

    for (revoked, left) in [
        ("meta", [second[0], (META, None)]),
        ("mistral", [(MISTRAL, None), (META, None)]),
    ] {
        let heard = journey.invalidations();
        let route = format!("provider-credentials/{revoked}-key/revoke");
        let (status, text) = administer(&journey, Method::POST, &route, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        journey.settled(heard + 1).await;
        assert_apart(&journey, left).await;
    }
}

/// Answers Chat Completions with 1000 input tokens, 400 of them cached, and 100
/// output tokens, 60 of them reasoning.
///
/// # Panics
/// Panics when the mock cannot be mounted.
async fn answer(journey: &Journey) {
    let body = json!({
        "id": "c", "object": "chat.completion", "created": 1, "model": "m",
        "choices": [{"index": 0, "finish_reason": "stop",
            "message": {"role": "assistant", "content": "ok"}}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100,
            "prompt_tokens_details": {"cached_tokens": 400},
            "completion_tokens_details": {"reasoning_tokens": 60}},
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&journey.upstream)
        .await;
}

/// Records the tenant's own price of `dollars` per million input and output
/// tokens for `supplier`'s qualified model.
///
/// # Panics
/// Panics when the write is refused.
async fn negotiate(journey: &Journey, (deployment, model): Supplier, dollars: &str) {
    let rate =
        |dimension: &str| json!({"dimension": dimension, "unit": "1m_tokens", "price": dollars});
    let price = json!({"model": {"deployment": deployment, "model": model},
        "currency": "USD", "effective_at": "2020-01-01T00:00:00Z",
        "rates": [rate("input_tokens"), rate("output_tokens")]});
    let (status, text) = administer(journey, Method::POST, "model-prices", Some(&price)).await;
    assert!(status.is_success(), "{text}");
}

/// Each supplier's calls cost what its own catalog entry says, though Google
/// lists Meta's model at another price, and a Mistral identifier no entry names
/// has no cost. A price the tenant records for either model wins for that model
/// and leaves the other's as it was.
///
/// # Panics
/// Panics when a recorded cost differs or a refused call reaches a supplier.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn mistral_and_meta_calls_cost_their_own_price() {
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    revision_after(&journey, None).await;
    answer(&journey).await;
    bind(
        &journey,
        MISTRAL,
        &[MISTRAL.1, UNPRICED],
        "sk-mistral-first",
    )
    .await;
    bind(&journey, META, &[META.1], "sk-meta-first").await;
    journey.capture_metadata().await;
    journey
        .put("governance-policy", governed("allow_unpriced"))
        .await;

    let unpriced = address((MISTRAL.0, UNPRICED));
    for model in [&address(MISTRAL), &address(META), &unpriced] {
        answered(&journey, model).await;
    }

    for (supplier, dollars) in [(MISTRAL, "2"), (META, "3")] {
        negotiate(&journey, supplier, dollars).await;
        for model in [address(MISTRAL), address(META)] {
            answered(&journey, &model).await;
        }
    }

    let mut policy = read(&journey, "governance-policy").await;
    policy["unknown_cost"] = json!("reject");
    journey.put("governance-policy", policy).await;
    let dispatched = journey.upstream_calls().await.len();
    let bearer = [("authorization", format!("Bearer {}", journey.admin))];
    let refused = journey
        .post("/v1/chat/completions", &bearer, &chat(&unpriced))
        .await;
    refusal(refused, 422, "WYRD_GATEWAY_422_COST_UNBOUNDED", openai_code).await;
    assert_eq!(received(&journey, dispatched).await, [] as [[String; 3]; 0]);

    let inspector = api_key(&journey.server, "chat-inspector", &["admin"]).await;
    journey.drain_calls().await;
    let sql = "SELECT cost FROM bifrost.gateway.calls WHERE NOT refused ORDER BY started_at";
    let rows = journey.captured_json(&inspector, sql, 7).await;
    let costs: Vec<Option<f64>> = rows
        .iter()
        .map(|row| {
            let cost = row.get("cost").and_then(Value::as_str);
            cost.map(|cost| cost.parse().expect("a decimal cost"))
        })
        .collect();
    // 600 x 5 + 400 x 1 per million, and 100 output at 15 for Mistral and 25
    // for Meta; then 1100 at the negotiated 2 for Mistral, and next 3 for Meta.
    let expected = [
        Some(0.0049),
        Some(0.0059),
        None,
        Some(0.0022),
        Some(0.0059),
        Some(0.0022),
        Some(0.0033),
    ];
    assert_eq!(costs, expected, "{rows:?}");
}

/// A tenant on a plan without any Wyrd credit calls both suppliers with its own
/// keys, and is charged nothing by Wyrd.
///
/// # Panics
/// Panics when a call fails or the workspace is charged or invoiced.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn mistral_and_meta_on_a_tenants_own_keys_are_never_debited() {
    let billing = BillingSimulator::start().expect("billing authority starts");
    let journey = Journey::start_selling(billing.clone()).await;
    answer(&journey).await;
    for supplier in [MISTRAL, META] {
        bind(&journey, supplier, &[supplier.1], "sk-tenant-owned").await;
        answered(&journey, &address(supplier)).await;
    }
    journey.drain_calls().await;
    assert_eq!(received(&journey, 0).await.len(), 2);
    assert_eq!(billing.charges(), []);
    assert_eq!(billing.documents(), [], "nothing is invoiced");
}
