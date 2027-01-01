//! Built-in provider identities another server stored for a tenant.
//!
//! One value a server cannot decode or load takes its whole tenant down, so a
//! row it did not write, even one whose key it cannot open, must leave the rest
//! of the tenant working.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use crate::harness::{Journey, PROVIDER_KEY, chat};

/// Each adapter with a `builtin:` identity and the exact model it serves, in
/// the order listings give them.
const ADAPTERS: [(&str, &str); 4] = [
    ("deepseek", "deepseek-flash"),
    ("grok", "grok-4.7"),
    ("meta", "muse-spark-1.3"),
    ("mistral", "mistral-large-4-0"),
];

/// Sends one administration request as the tenant's administrator, returning
/// its status and text.
///
/// Nothing is retried. Dropping it after the request was sent leaves a write's
/// outcome unknown.
///
/// # Panics
/// Panics when the request cannot be sent or read.
pub(crate) async fn administer(
    journey: &Journey,
    method: Method,
    route: &str,
    body: Option<&Value>,
) -> (StatusCode, String) {
    let tenant = "test-tenant-1";
    let url = format!("{}/v1/tenants/{tenant}/admin/gateway/{route}", journey.base);
    let mut request = journey
        .http
        .request(method, url)
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin));
    if let Some(body) = body {
        request = request.json(body);
    }
    let answer = request.send().await.expect("admin request sends");
    let status = answer.status();
    (status, answer.text().await.expect("admin answer reads"))
}

/// Reads one administration resource, requiring that it discloses no key.
///
/// # Panics
/// Panics when the read is refused or discloses a provider key.
pub(crate) async fn read(journey: &Journey, route: &str) -> Value {
    let (status, text) = administer(journey, Method::GET, route, None).await;
    assert_eq!(status, StatusCode::OK, "{route}: {text}");
    assert!(!text.contains("sk-"), "{route} is redacted: {text}");
    serde_json::from_str(&text).expect("administration JSON")
}

/// Every stored credential and deployment, as administrators read them.
///
/// # Panics
/// Panics when a list is refused.
pub(crate) async fn stored(journey: &Journey) -> [Value; 2] {
    [
        read(journey, "provider-credentials").await,
        read(journey, "provider-deployments").await,
    ]
}

/// What callers holding `bearer` are offered at `route`.
///
/// # Panics
/// Panics when the request fails or is refused.
async fn offered(journey: &Journey, route: &str, header: &str, bearer: &str) -> Value {
    let answer = journey
        .http
        .get(format!("{}{route}", journey.base))
        .header(header, format!("Bearer {bearer}"))
        .send()
        .await
        .expect("listing sends");
    assert_eq!(answer.status(), StatusCode::OK, "{route}");
    answer.json().await.expect("listing is JSON")
}

/// Both listings as the holder of `bearer` is offered them: the native model
/// list and capability discovery with its prices and payers.
///
/// # Panics
/// Panics when a listing is refused.
pub(crate) async fn listings(journey: &Journey, bearer: &str) -> [Value; 2] {
    [
        offered(journey, "/v1/models", "authorization", bearer).await,
        offered(
            journey,
            "/v1/gateway/capabilities",
            "x-wyrd-access-token",
            bearer,
        )
        .await,
    ]
}

/// Calls `model` as `bearer` and returns the answer's status.
pub(crate) async fn call(journey: &Journey, bearer: &str, model: &str) -> StatusCode {
    let headers = [("authorization", format!("Bearer {bearer}"))];
    journey
        .post("/v1/chat/completions", &headers, &chat(model))
        .await
        .status()
}

/// Stores a credential and a deployment of every [adapter](ADAPTERS) in one
/// transaction, as another server does, so this one learns of them only from the
/// notification the tables' triggers send.
///
/// The envelope is the `openai-key` credential's, sealed for another identity,
/// so it never opens: loading must not depend on it.
///
/// Dropped before the commit it stores nothing. Repeating it fails on the
/// names already stored.
///
/// # Panics
/// Panics when the rows do not commit.
async fn store_identities(journey: &Journey) {
    let tenant = journey.server.data_tenant_id();
    let mut conn = journey
        .server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection");
    for (adapter, model) in ADAPTERS {
        let (key, identity) = (format!("{adapter}-key"), format!("builtin:{adapter}"));
        let document = json!({"name": format!("new-{adapter}"), "adapter": adapter,
            "auth": {"bearer": {"credential": key}}, "models": [model], "access": "open"});
        sqlx::query(
            "INSERT INTO wyrd.gateway_provider_credentials
                (data_tenant_id, name, provider, source, secret_ciphertext, state)
             SELECT data_tenant_id, $1, $2, source, secret_ciphertext, state
               FROM wyrd.gateway_provider_credentials WHERE name = 'openai-key'",
        )
        .bind(&key)
        .bind(&identity)
        .execute(&mut **conn.transaction())
        .await
        .expect("credential stores");
        sqlx::query(
            "INSERT INTO wyrd.gateway_provider_deployments
                (data_tenant_id, name, credential_name, credential_provider, deployment)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(tenant.as_uuid())
        .bind(format!("new-{adapter}"))
        .bind(&key)
        .bind(&identity)
        .bind(document)
        .execute(&mut **conn.transaction())
        .await
        .expect("deployment stores");
    }
    conn.commit().await.expect("rows commit");
}

/// Configures a priced `openai` model and the tenant's own provider named
/// `provider` serving `model`, both served by the journey's upstream.
///
/// Each document is its own request, so dropping this midway keeps those
/// already written; repeating it writes the same configuration.
///
/// # Panics
/// Panics when a write is refused.
pub(crate) async fn configure(journey: &Journey, provider: &str, model: &str) {
    let own_secret = format!("sk-own-{provider}");
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&journey.upstream)
        .await;
    for (name, provider, secret) in [
        ("openai-key", "openai", PROVIDER_KEY),
        ("own-key", provider, &own_secret),
    ] {
        let credential = json!({"name": name, "provider": provider,
            "source": {"managed_secret": {"secret": secret}}});
        journey
            .put(&format!("provider-credentials/{name}"), credential)
            .await;
    }
    let own = json!({"openai_compatible": {"base_url": format!("{}/v1", journey.upstream.uri())}});
    for (name, adapter, key, model) in [
        ("openai", json!("openai"), "openai-key", "gpt-4o"),
        ("acme-first", own, "own-key", model),
    ] {
        let deployment = json!({"name": name, "adapter": adapter, "models": [model],
            "auth": {"bearer": {"credential": key}}});
        journey
            .put(&format!("provider-deployments/{name}"), deployment)
            .await;
    }
    let price = json!({
        "model": {"deployment": "openai", "model": "gpt-4o"}, "version": "negotiated-v1",
        "currency": "USD", "effective_at": "2020-01-01T00:00:00Z", "active": true,
        "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "1.25"}],
    });
    let governance = json!({"limits": [], "budgets": [], "unknown_cost": "allow_unpriced",
        "pricing": [price]});
    journey.put("governance-policy", governance).await;
}

/// The addresses of the models the stored rows serve.
fn added() -> Vec<String> {
    let address = |(adapter, model)| format!("new-{adapter}/{model}");
    ADAPTERS.into_iter().map(address).collect()
}

/// Requires the tenant to work as before the rows arrived: the same offers and
/// prices beside the `stored` models, its two models answered with their own
/// keys, and no stored model called, because its key cannot be opened.
///
/// # Panics
/// Panics when an offer changes, an existing call fails, a stored model is not
/// offered, or a call to one succeeds or reaches the supplier.
async fn assert_unaffected(journey: &Journey, before: &[Value; 2], stored: &[String]) {
    let offers = listings(journey, &journey.admin).await;
    for ((listing, earlier), (field, name)) in offers
        .iter()
        .zip(before)
        .zip([("data", "id"), ("items", "address")])
    {
        let entries = listing[field].as_array().expect("entries").clone();
        let (new, kept): (Vec<Value>, Vec<Value>) = entries.into_iter().partition(|entry| {
            entry[name]
                .as_str()
                .is_some_and(|id| id.starts_with("new-"))
        });
        assert_eq!(json!(kept), earlier[field], "offers are unchanged");
        let mut new: Vec<&str> = new
            .iter()
            .filter_map(|entry| entry[name].as_str())
            .collect();
        new.sort_unstable();
        assert_eq!(new, stored, "{field}");
    }
    let earlier = journey.upstream_calls().await.len();
    for model in ["openai/gpt-4o", "acme-first/deepseek-flash"] {
        let status = call(journey, &journey.caller, model).await;
        assert_eq!(status, StatusCode::OK, "{model}");
    }
    for address in added() {
        let refused = call(journey, &journey.admin, &address).await;
        assert!(!refused.is_success(), "{address}: {refused}");
    }
    let calls = journey.upstream_calls().await;
    let bearers: Vec<&str> = calls[earlier..]
        .iter()
        .map(|call| call.headers["authorization"].to_str().expect("text"))
        .collect();
    assert_eq!(
        bearers,
        [&format!("Bearer {PROVIDER_KEY}"), "Bearer sk-own-deepseek"]
    );
}

/// Requires administrators to read back every stored row redacted, in the lists
/// and one by one, and the pricing view to keep the tenant's price.
///
/// # Panics
/// Panics when a row is missing, changed or disclosed, or the price differs.
async fn assert_read_back(journey: &Journey) {
    for (adapter, model) in ADAPTERS {
        let credential = read(journey, &format!("provider-credentials/{adapter}-key")).await;
        assert_eq!(credential["provider"], format!("builtin:{adapter}"));
        assert_eq!(credential["source"], "managed_secret");
        let deployment = read(journey, &format!("provider-deployments/new-{adapter}")).await;
        assert_eq!(deployment["adapter"], adapter);
        assert_eq!(deployment["models"], json!([model]));
    }
    let [credentials, deployments] = stored(journey).await;
    assert_eq!(
        credentials.as_array().map(Vec::len),
        Some(2 + ADAPTERS.len())
    );
    assert_eq!(
        deployments.as_array().map(Vec::len),
        Some(2 + ADAPTERS.len())
    );
    let view = read(journey, "views/deployments").await;
    assert_eq!(
        view["deployments"].as_array().map(Vec::len),
        Some(2 + ADAPTERS.len())
    );
    let pricing = read(journey, "views/pricing").await;
    for model in pricing["models"].as_array().expect("models") {
        let price = &model["analytics"]["rates"][0]["price"];
        let priced = model["model"]["deployment"] == "openai";
        let expected = if priced { json!("1.25") } else { Value::Null };
        assert_eq!(price, &expected, "{model}");
    }
}

/// Requires a `builtin:` identity and an adapter Wyrd never defined to be
/// refused before anything is stored.
///
/// # Panics
/// Panics when either is accepted.
async fn assert_unknown_refused(journey: &Journey) {
    let before = stored(journey).await;
    let secret = json!({"managed_secret": {"secret": "sk-submitted"}});
    let key = json!({"name": "submitted-key", "provider": "builtin:unknown", "source": secret});
    let target = json!({"name": "submitted", "adapter": "unknown",
        "auth": {"bearer": {"credential": "openai-key"}}});
    for (route, body) in [
        ("provider-credentials/submitted-key", key),
        ("provider-deployments/submitted", target),
    ] {
        let (status, text) = administer(journey, Method::PUT, route, Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {text}");
        assert!(!text.contains("sk-submitted"), "{route}: {text}");
    }
    assert_eq!(stored(journey).await, before);
}

/// Rows of every built-in with a `builtin:` identity arrive from another server
/// while a tenant is served. It keeps its models, prices and keys, through that
/// invalidation and a restart's cold load; administrators read the rows redacted
/// and may delete them, and an identity Wyrd never defined is not stored.
///
/// # Panics
/// Panics when the tenant stops working, a stored model is missing or called, or
/// an unknown identity is written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn identities_another_server_stored_load_beside_a_working_tenant() {
    let journey = Journey::start().await;
    configure(&journey, "deepseek", "deepseek-flash").await;
    // Its five writes, so that none is later mistaken for the new rows.
    journey.settled(5).await;
    let before = listings(&journey, &journey.admin).await;
    assert_eq!(before[1]["items"].as_array().map(Vec::len), Some(2));

    let heard = journey.invalidations();
    store_identities(&journey).await;
    journey.settled(heard + 1).await;
    assert_read_back(&journey).await;
    assert_unaffected(&journey, &before, &added()).await;

    let journey = journey.restart().await;
    assert_unaffected(&journey, &before, &added()).await;
    assert_unknown_refused(&journey).await;

    for (adapter, _) in ADAPTERS {
        for route in [
            format!("provider-deployments/new-{adapter}"),
            format!("provider-credentials/{adapter}-key"),
        ] {
            let heard = journey.invalidations();
            let (status, text) = administer(&journey, Method::DELETE, &route, None).await;
            assert!(status.is_success(), "{route}: {text}");
            journey.settled(heard + 1).await;
        }
    }
    let [credentials, deployments] = stored(&journey).await;
    assert_eq!(credentials.as_array().map(Vec::len), Some(2));
    assert_eq!(deployments.as_array().map(Vec::len), Some(2));
    assert_unaffected(&journey, &before, &[]).await;
}
