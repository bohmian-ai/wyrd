//! Built-in provider identities a bound server reads but refuses to write.
//!
//! One value a server cannot decode takes its whole tenant down, so a server
//! must read these before any server may store them. Only a later release
//! writes them, which the journey stands in for by storing the rows itself.

use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use crate::harness::{Journey, PROVIDER_KEY, chat};

/// Each adapter with the exact model a later release serves on it.
const ADAPTERS: [(&str, &str); 2] = [("mistral", "mistral-large-4-0"), ("meta", "muse-spark-1.3")];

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

/// Stores a credential and a deployment of every new adapter in one
/// transaction, as a server that writes them does, so this one learns of them
/// only from the notification the tables' triggers send.
///
/// The envelope is the `openai-key` credential's, sealed for another
/// identity: loading must not depend on opening it.
///
/// Dropped before the commit it stores nothing. Repeating it fails on the
/// names already stored.
///
/// # Panics
/// Panics when the rows do not commit.
async fn store_new_identities(journey: &Journey) {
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

/// Requires the tenant to work exactly as before the new rows arrived: the
/// same offers and prices, its two models answered with their own keys, and
/// no new model offered, described or called.
///
/// # Panics
/// Panics when an offer changes, an existing call fails, or a new model is
/// offered or reaches the supplier.
async fn assert_unaffected(journey: &Journey, before: &[Value; 2]) {
    assert_eq!(
        &listings(journey, &journey.admin).await,
        before,
        "offers are unchanged"
    );
    let earlier = journey.upstream_calls().await.len();
    for model in ["openai/gpt-4o", "acme-first/deepseek-flash"] {
        let status = call(journey, &journey.caller, model).await;
        assert_eq!(status, StatusCode::OK, "{model}");
    }
    for (adapter, model) in ADAPTERS {
        let address = format!("new-{adapter}/{model}");
        let refused = call(journey, &journey.admin, &address).await;
        assert!(refused.is_client_error(), "{address}: {refused}");
        let exact = format!("/v1/gateway/capabilities?model={address}");
        let page = offered(journey, &exact, "x-wyrd-access-token", &journey.admin).await;
        assert_eq!(page["items"], json!([]), "{address} is not described");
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

/// Requires administrators to read back every new row redacted, in the lists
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
    assert_eq!(credentials.as_array().map(Vec::len), Some(4));
    assert_eq!(deployments.as_array().map(Vec::len), Some(4));
    let view = read(journey, "views/deployments").await;
    assert_eq!(view["deployments"].as_array().map(Vec::len), Some(4));
    let pricing = read(journey, "views/pricing").await;
    for model in pricing["models"].as_array().expect("models") {
        let price = &model["analytics"]["rates"][0]["price"];
        let priced = model["model"]["deployment"] == "openai";
        let expected = if priced { json!("1.25") } else { Value::Null };
        assert_eq!(price, &expected, "{model}");
    }
}

/// Requires every route that could store `adapter` to refuse it by name and
/// leave the tenant as it was.
///
/// # Panics
/// Panics when a write is accepted, refused for another reason, or partly
/// stored.
async fn assert_writes_refused(journey: &Journey, adapter: &str, model: &str) {
    let before = stored(journey).await;
    let secret = json!({"managed_secret": {"secret": "sk-submitted"}});
    let key = json!({"name": "submitted-key", "provider": format!("builtin:{adapter}"), "source": secret});
    let ordinary = json!({"name": "beside-key", "provider": "openai", "source": secret});
    // Every credential named exists, so only the adapter can be at fault.
    let target = json!({"name": "submitted", "adapter": adapter, "models": [model],
        "auth": {"bearer": {"credential": format!("{adapter}-key")}}});
    let beside = json!({"name": "beside", "adapter": "openai",
        "auth": {"bearer": {"credential": "beside-key"}}});
    let crossed = json!({"name": "crossed", "adapter": "openai",
        "auth": {"bearer": {"credential": "submitted-key"}}});
    let crossed_stored = json!({"name": "crossed", "adapter": "openai",
        "auth": {"bearer": {"credential": format!("{adapter}-key")}}});
    let own_crossed = json!({"name": "crossed",
        "adapter": {"openai_compatible": {"base_url": format!("{}/v1", journey.upstream.uri())}},
        "auth": {"bearer": {"credential": format!("{adapter}-key")}}});
    for (method, route, body, field) in [
        (
            Method::PUT,
            "provider-credentials/submitted-key",
            &key,
            "provider",
        ),
        (
            Method::PUT,
            "provider-deployments/submitted",
            &target,
            "adapter",
        ),
        (
            Method::PUT,
            "provider-deployments/crossed",
            &crossed_stored,
            "auth.credential",
        ),
        (
            Method::PUT,
            "provider-deployments/crossed",
            &own_crossed,
            "auth.credential",
        ),
        (
            Method::POST,
            "provider-deployments",
            &json!({"credentials": [ordinary], "deployments": [beside, target]}),
            "deployments[1].adapter",
        ),
        (
            Method::POST,
            "provider-deployments",
            &json!({"credentials": [ordinary, key], "deployments": [beside, crossed]}),
            "credentials[1].provider",
        ),
    ] {
        let (status, text) = administer(journey, method, route, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {text}");
        assert!(!text.contains("sk-submitted"), "{route}: {text}");
        let refusal: Value = serde_json::from_str(&text).expect("problem JSON");
        assert_eq!(refusal["code"], "WYRD_GATEWAY_400_INVALID_CONFIGURATION");
        assert_eq!(refusal["details"]["field"], field, "{route}: {text}");
    }
    assert_eq!(stored(journey).await, before, "{adapter} was partly stored");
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

/// Rows of every new adapter arrive while a tenant is served. It keeps its
/// models, prices and keys, through that invalidation and a restart's cold
/// load; administrators read the rows redacted and may delete them, and no
/// route stores another.
///
/// # Panics
/// Panics when the tenant stops working, a new model is offered or called, or
/// a new identity is written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn new_identities_load_beside_a_working_tenant_and_accept_no_write() {
    let journey = Journey::start().await;
    configure(&journey, "deepseek", "deepseek-flash").await;
    // Its five writes, so that none is later mistaken for the new rows.
    journey.settled(5).await;
    let before = listings(&journey, &journey.admin).await;
    assert_eq!(before[1]["items"].as_array().map(Vec::len), Some(2));

    let heard = journey.invalidations();
    store_new_identities(&journey).await;
    journey.settled(heard + 1).await;
    assert_read_back(&journey).await;
    assert_unaffected(&journey, &before).await;

    let journey = journey.restart().await;
    assert_unaffected(&journey, &before).await;
    for (adapter, model) in ADAPTERS {
        assert_writes_refused(&journey, adapter, model).await;
    }
    assert_unknown_refused(&journey).await;

    for (adapter, _) in ADAPTERS {
        for route in [
            format!("provider-deployments/new-{adapter}"),
            format!("provider-credentials/{adapter}-key"),
        ] {
            let (status, text) = administer(&journey, Method::DELETE, &route, None).await;
            assert!(status.is_success(), "{route}: {text}");
        }
    }
    let [credentials, deployments] = stored(&journey).await;
    assert_eq!(credentials.as_array().map(Vec::len), Some(2));
    assert_eq!(deployments.as_array().map(Vec::len), Some(2));
    assert_unaffected(&journey, &before).await;
}
