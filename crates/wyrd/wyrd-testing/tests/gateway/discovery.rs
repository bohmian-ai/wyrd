//! What one capability-discovery page costs a bound server, from
//! authentication through its answer.

use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::auth::{GatewayAccess, PermissionScope};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::advance_authorization_revision;
use wyrd_testing::StatementCapture;
use wyrd_testing::billing::BillingSimulator;
use wyrd_testing::kms::TransitFixture;

use crate::harness::Journey;
use crate::resilience::{revision_after, serve_prices};

/// Spans whose statements a discovery budget counts: every HTTP request,
/// authentication included, and the background reload of a changed tenant.
const COUNTED: &[&str] = &["request", "gateway_snapshot_reload"];

/// One captured statement: the span it ran in and its text.
type Statement = (String, String);

/// How many of `ran` read `table` inside `span`.
fn reads(ran: &[Statement], span: &str, table: &str) -> usize {
    ran.iter()
        .filter(|(inside, sql)| inside == span && sql.contains(table))
        .count()
}

/// The statements of `ran` that are not transaction control.
fn queries(ran: &[Statement]) -> Vec<&Statement> {
    ran.iter()
        .filter(|(_, sql)| !["BEGIN", "COMMIT", "ROLLBACK"].contains(&sql.trim()))
        .collect()
}

/// Forgets everything counted so far, so the next [`spent`] covers only what
/// runs after this.
fn forget(capture: &StatementCapture) {
    let _ = (capture.take(), capture.take_submissions());
}

/// The statements run since the last count, none of which may be a Bifrost
/// query.
///
/// # Panics
/// Panics when a request or a background reload queried Bifrost.
fn spent(capture: &StatementCapture) -> Vec<Statement> {
    assert_eq!(capture.take_submissions(), 0, "discovery queried Bifrost");
    capture.take()
}

/// Shows that [`spent`] would see a Bifrost query: one HTTP read that makes
/// one is counted by the same capture.
///
/// # Panics
/// Panics when the read is refused or goes uncounted.
async fn assert_bifrost_is_counted(journey: &Journey, capture: &StatementCapture) {
    forget(capture);
    let now = chrono::Utc::now();
    let answer = journey
        .http
        .post(format!(
            "{}/v1/tenants/test-tenant-1/observe/attributes",
            journey.base
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .json(&json!({"signal": "logs", "from": now - chrono::TimeDelta::minutes(1), "to": now}))
        .send()
        .await
        .expect("Bifrost read sends");
    let status = answer.status();
    let body = answer.text().await.expect("Bifrost read answers");
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(capture.take_submissions() > 0, "a Bifrost read is counted");
}

/// Reads one page of up to `limit` models as the journey's granted caller.
///
/// # Panics
/// Panics when the request fails or is refused.
async fn page(journey: &Journey, limit: usize) -> Value {
    let answer = journey
        .http
        .get(format!("{}/v1/gateway/capabilities", journey.base))
        .query(&[("limit", limit)])
        .header("x-wyrd-access-token", format!("Bearer {}", journey.caller))
        .send()
        .await
        .expect("page request sends");
    let status = answer.status();
    let body: Value = answer.json().await.expect("page is JSON");
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Lists `models` models served by the journey's upstream on a deployment the caller is granted and as many on
/// one it is not.
///
/// # Panics
/// Panics when a deployment is refused.
async fn deploy(journey: &Journey, models: usize) {
    let names: Vec<String> = (0..models).map(|n| format!("model-{n:02}")).collect();
    for name in ["denied", "openai"] {
        let document = json!({
            "name": name, "auth": "none", "models": names,
            "adapter": {"openai_compatible": {"base_url": format!("{}/v1", journey.upstream.uri())}},
        });
        journey
            .put(&format!("provider-deployments/{name}"), document)
            .await;
    }
}

/// Pages cost the same on a deployment that sells no plans.
///
/// # Panics
/// Panics when a page exceeds its budget; see [`read_budget`].
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn capability_pages_read_memory_from_authentication_to_answer() {
    read_budget(None).await;
}

/// On a deployment that sells plans, admitting the workspace's subscription
/// adds one shared cold read and nothing to a warm page.
///
/// # Panics
/// Panics when a page exceeds its budget; see [`read_budget`].
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn capability_pages_admit_subscriptions_from_memory() {
    let billing = BillingSimulator::start().expect("billing authority starts");
    read_budget(Some(billing)).await;
}

/// A warm page reads memory only, authentication and subscription admission
/// included, whether it judges two models or a hundred. A changed inventory
/// reaches the next pages through the background reload, which no page waits
/// on. Eight pages a restarted server answers at once share one authority
/// read, one snapshot read and, when the deployment sells `billing`'s plans,
/// one policy read. No page reaches a supplier or queries Bifrost.
///
/// # Panics
/// Panics when a page fails, omits a model, repeats a read, reaches a supplier
/// or queries Bifrost.
async fn read_budget(billing: Option<BillingSimulator>) {
    let capture = StatementCapture::installed(COUNTED);
    let policy_reads = usize::from(billing.is_some());
    let mut journey = match billing {
        Some(billing) => Journey::start_selling(billing).await,
        None => Journey::start().await,
    };
    let mut cold_statements = Vec::new();
    for models in [1, 50] {
        // A policy is kept only while its listener hears every change.
        let policies = &journey.server.state().tenant_policies;
        policies.listening_for_test().await;
        let heard = journey.invalidations();
        deploy(&journey, models).await;
        journey.settled(heard + 2).await;
        page(&journey, 100).await;
        assert!(
            !capture.take().is_empty(),
            "the capture sees whole requests"
        );
        forget(capture);
        let warm = page(&journey, 100).await;
        assert_eq!(warm["items"].as_array().map(Vec::len), Some(models));
        assert_eq!(spent(capture), Vec::new(), "warm: {models}");

        journey = journey.restart().await;
        let policies = &journey.server.state().tenant_policies;
        policies.listening_for_test().await;
        policies.forget_for_test();
        forget(capture);
        let cold = futures_util::future::join_all((0..8).map(|_| page(&journey, 100))).await;
        assert!(cold.iter().all(|answer| *answer == warm));
        let mut ran = spent(capture);
        assert_eq!(reads(&ran, "request", "auth_authorization_rev"), 1);
        assert_eq!(reads(&ran, "request", "gateway_provider_deployments"), 1);
        assert_eq!(reads(&ran, "request", "tenant_policies"), policy_reads);
        let all = queries(&ran);
        assert_eq!(all.len(), 2 + policy_reads, "no other query: {all:#?}");
        assert!(
            ran.len() <= 3 * (2 + policy_reads),
            "each opens and ends once: {ran:#?}"
        );
        ran.sort();
        cold_statements.push(ran);
    }
    assert_eq!(cold_statements[0], cold_statements[1], "at either size");
    let supplied = journey.upstream.received_requests().await;
    assert_eq!(supplied.map(|requests| requests.len()), Some(0));
    assert_bifrost_is_counted(&journey, capture).await;
}

/// A transaction of the journey's tenant outside the server.
///
/// # Panics
/// Panics when no connection opens.
async fn connection(journey: &Journey) -> TenantConn<'_> {
    let tenant = journey.server.data_tenant_id();
    let opened = journey.server.tenant_conn_for(tenant).await;
    opened.expect("tenant connection")
}

/// Lists a second model on the granted deployment in `conn`'s transaction and
/// commits it, so the server learns of it only from the notification the
/// table's trigger sends.
///
/// # Panics
/// Panics when the change does not commit.
async fn relist(mut conn: TenantConn<'_>) {
    let changed = sqlx::query(
        "UPDATE wyrd.gateway_provider_deployments
            SET deployment = jsonb_set(deployment, '{models}', $1) WHERE name = 'openai'",
    )
    .bind(json!(["model-00", "model-01"]))
    .execute(&mut **conn.transaction())
    .await
    .expect("deployment changes");
    assert_eq!(changed.rows_affected(), 1);
    conn.commit().await.expect("change commits");
}

/// Eight callers each reading pages until one lists `models`, which the
/// change racing them brings; every page before it lists `before`.
///
/// # Panics
/// Panics when a page lists any other number or the change never arrives.
async fn race(journey: &Journey, before: usize, models: usize) {
    let callers = (0..8).map(|_| async {
        loop {
            let listed = page(journey, 100).await["items"].as_array().map(Vec::len);
            if listed == Some(models) {
                break;
            }
            assert_eq!(listed, Some(before), "a page mixes two inventories");
        }
    });
    let raced = futures_util::future::join_all(callers);
    tokio::time::timeout(Duration::from_secs(20), raced)
        .await
        .expect("the change reaches every caller");
}

/// Eight callers racing a live invalidation, heard through the server's own
/// listeners, share one load of each resource it makes missing.
///
/// A changed inventory keeps serving until its one background reload
/// installs, so no page reads SQL. A changed authorization stops serving at
/// once, so the callers share its one read.
///
/// # Panics
/// Panics when a page is stale after its change, or a load repeats.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn callers_racing_an_invalidation_share_one_load() {
    let capture = StatementCapture::installed(COUNTED);
    let journey = Journey::start().await;
    let heard = journey.invalidations();
    deploy(&journey, 1).await;
    journey.settled(heard + 2).await;
    page(&journey, 100).await;
    forget(capture);

    let heard = journey.invalidations();
    let conn = connection(&journey).await;
    tokio::join!(race(&journey, 1, 2), relist(conn));
    journey.settled(heard + 1).await;
    let ran = spent(capture);
    let deployments = "gateway_provider_deployments";
    assert_eq!(reads(&ran, "gateway_snapshot_reload", deployments), 1);
    assert_eq!(queries(&ran).len(), 1, "the reload alone reads: {ran:#?}");

    let revoke = async {
        let mut conn = connection(&journey).await;
        let granted = PermissionScope::Gateway(GatewayAccess::Deployment {
            deployment: "openai".parse().expect("deployment name"),
        });
        let revoked = sqlx::query("DELETE FROM wyrd.auth_role_bindings WHERE scope = $1")
            .bind(json!(granted))
            .execute(&mut **conn.transaction())
            .await
            .expect("binding deletes");
        assert_eq!(revoked.rows_affected(), 1);
        advance_authorization_revision(&mut conn)
            .await
            .expect("revision advances");
        conn.commit().await.expect("revocation commits");
    };
    tokio::join!(race(&journey, 2, 0), revoke);
    let ran = spent(capture);
    assert_eq!(reads(&ran, "request", "auth_authorization_rev"), 1);
    assert_eq!(queries(&ran).len(), 1, "eight callers share it: {ran:#?}");
}

/// A change that commits while eight cold callers wait on the one load they
/// share costs at most that load and its successor. The background reload the
/// change owes joins the successor or repeats it once, and every caller is
/// answered from the changed inventory.
///
/// # Panics
/// Panics when no caller waits on the held load, a page is stale, or a load
/// repeats.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_cold_load_overtaken_by_a_change_is_repeated_once() {
    let capture = StatementCapture::installed(COUNTED);
    let journey = Journey::start().await;
    deploy(&journey, 1).await;
    let journey = journey.restart().await;
    journey.server.state().gateway.snapshots().listening().await;
    let heard = journey.invalidations();
    forget(capture);

    let mut holder = connection(&journey).await;
    sqlx::query("LOCK TABLE wyrd.gateway_provider_deployments IN ACCESS EXCLUSIVE MODE")
        .execute(&mut **holder.transaction())
        .await
        .expect("the load is held");
    let change = async {
        let held = async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                        AND relation = 'wyrd.gateway_provider_deployments'::regclass)",
                )
                .fetch_one(&mut **holder.transaction())
                .await
                .expect("locks read");
                if waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), held)
            .await
            .expect("a caller waits on the load");
        relist(holder).await;
    };
    let callers = futures_util::future::join_all((0..8).map(|_| page(&journey, 100)));
    let (pages, ()) = tokio::join!(callers, change);
    journey.settled(heard + 1).await;
    for answer in pages {
        assert_eq!(answer["items"].as_array().map(Vec::len), Some(2));
    }
    let ran = spent(capture);
    let deployments = "gateway_provider_deployments";
    let shared = reads(&ran, "request", deployments);
    let reloaded = reads(&ran, "gateway_snapshot_reload", deployments);
    assert!((1..=2).contains(&shared) && reloaded <= 1, "{ran:#?}");
    assert_eq!(reads(&ran, "request", "auth_authorization_rev"), 1);
    assert_eq!(queries(&ran).len(), shared + reloaded + 1, "{ran:#?}");
}

/// Discovery opens no provider key, although it shares its snapshot with the
/// calls that do: eight cold pages over a granted and a denied deployment,
/// each holding a managed credential, ask the key service for neither, and
/// the first call prepares each key once.
///
/// # Panics
/// Panics when a page decrypts, the call fails, or a key is opened twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn cold_discovery_opens_no_managed_secret() {
    let transit = TransitFixture::start().await;
    let journey = Journey::start_on(Some(transit.config("gateway", &[]))).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "c", "object": "chat.completion", "created": 1, "model": "model-00",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })))
        .mount(&journey.upstream)
        .await;
    for name in ["denied", "openai"] {
        let credential = format!("{name}-managed-key");
        let secret = json!({"name": credential, "provider": "openai",
            "source": {"managed_secret": {"secret": "sk-managed"}}});
        let deployment = json!({"name": name, "adapter": "openai", "models": ["model-00"],
            "auth": {"bearer": {"credential": credential}}});
        journey
            .put(&format!("provider-credentials/{credential}"), secret)
            .await;
        journey
            .put(&format!("provider-deployments/{name}"), deployment)
            .await;
    }

    let journey = journey.restart().await;
    journey.server.state().gateway.snapshots().listening().await;
    let opened = async || {
        [
            transit.decrypts_naming("denied-managed-key").await,
            transit.decrypts_naming("openai-managed-key").await,
        ]
    };
    let before = opened().await;
    assert!(before.iter().all(|count| *count > 0), "setup prepared both");
    let pages = futures_util::future::join_all((0..8).map(|_| page(&journey, 100))).await;
    for answer in pages {
        assert_eq!(answer["items"][0]["address"], "openai/model-00");
        assert_eq!(answer["items"].as_array().map(Vec::len), Some(1));
    }
    journey.settled(journey.invalidations()).await;
    assert_eq!(opened().await, before, "discovery opened a provider key");

    let answer = journey
        .post(
            "/v1/chat/completions",
            &[("authorization", format!("Bearer {}", journey.caller))],
            &json!({"model": "openai/model-00",
                "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(answer.status(), StatusCode::OK);
    journey.settled(journey.invalidations()).await;
    let prepared = opened().await;
    assert_eq!(prepared, before.map(|count| count + 1), "each opens once");
}

/// A model's price is told by what is known of it: a public catalog price as
/// a dated estimate with every component, the workspace's own price of the
/// same supplier model only as existing, and any other model as unknown.
///
/// # Panics
/// Panics when a rate differs or the workspace's terms are disclosed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn rates_disclose_dated_estimates_and_withhold_workspace_terms() {
    let prices = MockServer::start().await;
    serve_prices(&prices, 5).await;
    let source = format!("{}/prices.json", prices.uri());
    let journey = Journey::start_priced(None, Some(source.parse().expect("catalog URL"))).await;
    let heard = journey.invalidations();
    let secret = json!({"name": "openai-key", "provider": "openai",
        "source": {"managed_secret": {"secret": "sk-managed"}}});
    journey.put("provider-credentials/openai-key", secret).await;
    for (name, models) in [
        ("acme-first", json!(["gpt-4o"])),
        ("openai", json!(["gpt-4o", "gpt-unlisted"])),
    ] {
        let deployment = json!({"name": name, "adapter": "openai", "models": models,
            "auth": {"bearer": {"credential": "openai-key"}}});
        journey
            .put(&format!("provider-deployments/{name}"), deployment)
            .await;
    }
    let negotiated = json!({
        "model": {"deployment": "acme-first", "model": "gpt-4o"}, "version": "negotiated-v1",
        "currency": "EUR", "effective_at": "2020-01-01T00:00:00Z", "active": true,
        "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "1.25"}],
    });
    let governance = json!({"limits": [], "budgets": [], "unknown_cost": "allow_unpriced",
        "pricing": [negotiated]});
    journey.put("governance-policy", governance).await;
    journey.settled(heard + 4).await;
    let revision = revision_after(&journey, None).await;
    let catalog = journey.server.state().gateway.catalogs().active();
    let fetched_at = catalog.expect("a catalog is active").fetched_at();

    let page = page(&journey, 100).await;
    let rates: Vec<(&str, &Value)> = page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| (item["address"].as_str().expect("address"), &item["rates"]))
        .collect();
    let estimate = json!({
        "basis": "reference_estimate", "revision": format!("catalog:{revision}"),
        "as_of": fetched_at, "currency": "USD",
        "components": [
            {"dimension": "input_tokens", "unit": "1m_tokens", "price": "5"},
            {"dimension": "output_tokens", "unit": "1m_tokens", "price": "15"},
        ],
    });
    assert_eq!(
        rates,
        [
            ("acme-first/gpt-4o", &json!({"basis": "workspace_private"})),
            ("openai/gpt-4o", &estimate),
            ("openai/gpt-unlisted", &json!({"basis": "unknown"})),
        ]
    );
}
