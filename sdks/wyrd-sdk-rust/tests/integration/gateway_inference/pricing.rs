//! An administrator prices Gateway calls without writing prices: the server
//! refreshes the genai-prices catalog in the background, values new calls at
//! the revision in force, keeps enforcement on the revision a monetary policy
//! pinned, lets tenant prices override the catalog, and refuses budgeted work
//! it cannot price. Each step reads back through `Gateway::status` and the
//! `bifrost.gateway.calls` rows the calls recorded.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::json;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_ai::Gateway;
use wyrd_ai::bifrost::BifrostOptions;
use wyrd_ai::gateway_admin::{
    AccountingPeriod, BudgetExhaustionAction, CurrencyCode, Decimal, DeploymentAccess,
    GatewayBudget, GatewayCatalogState, GatewayGovernancePolicy, GatewayModelPricing,
    GatewayOperation, GatewayPolicySubject, GatewayPolicyTarget, GatewayPriceRate,
    GatewayPriceSource, GatewayStatusView, ModelId, ModelRef, ProviderAdapter, ProviderAuth,
    ProviderCredentialName, ProviderDeployment, ProviderDeploymentName, UnknownCostPolicy,
};
use wyrd_testing::server::WyrdTestServer;

use super::Inference;

/// A genai-prices document pricing OpenAI `gpt-4o` per million input and
/// output tokens.
pub(super) fn catalog(input_mtok: u32, output_mtok: u32) -> String {
    json!([{"id": "openai", "name": "OpenAI", "api_pattern": "x", "models": [
        {"id": "gpt-4o", "match": {"equals": "gpt-4o"},
         "prices": {"input_mtok": input_mtok, "output_mtok": output_mtok}}
    ]}])
    .to_string()
}

/// Serve only `document` from `catalog` from now on.
pub(super) async fn serve(catalog: &MockServer, document: &str) {
    catalog.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(document.to_owned()))
        .mount(catalog)
        .await;
}

/// One recorded call's analytics and enforcement valuations.
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct Priced {
    /// Terminal outcome.
    outcome: String,
    /// Whether Gateway policy refused the call before dispatch.
    refused: bool,
    /// Stable refusal or failure code.
    error_code: Option<String>,
    /// Analytics cost, or null when unpriced.
    cost: Option<String>,
    /// Analytics pricing versions, comma-joined.
    versions: String,
    /// Enforcement cost, present only when it differs from analytics.
    budget_cost: Option<String>,
    /// Enforcement pricing versions, comma-joined.
    budget_versions: String,
}

/// A Gateway in front of the `hi` upstream whose catalog comes from a local
/// genai-prices mock.
struct Pricing {
    /// The Gateway and upstream.
    inference: Inference,
    /// The catalog mock.
    catalog: MockServer,
}

impl Pricing {
    /// Serve `document`, start the Gateway refreshing from it, and serve
    /// `gpt-4o` and `unlisted-model` on the `openai` deployment, so status
    /// lists the price in force for each.
    async fn start(document: &str) -> Self {
        let catalog = MockServer::start().await;
        serve(&catalog, document).await;
        let inference = Inference::start_with(
            WyrdTestServer::builder().with_gateway_price_catalog_for_test(
                format!("{}/prices.json", catalog.uri())
                    .parse()
                    .expect("catalog URL parses"),
            ),
        )
        .await;
        Gateway::connect_with(&inference.deployment.admin())
            .await
            .expect("handle connects")
            .put_deployment(&ProviderDeployment {
                name: ProviderDeploymentName::new("openai").expect("deployment name"),
                adapter: ProviderAdapter::OpenAi,
                auth: ProviderAuth::Bearer {
                    credential: ProviderCredentialName::new("openai-key").expect("credential"),
                },
                models: Some(
                    ["gpt-4o", "unlisted-model"]
                        .map(|model| ModelId::new(model).expect("model id"))
                        .to_vec(),
                ),
                capabilities: Some(BTreeSet::from([GatewayOperation::ChatCompletions])),
                access: DeploymentAccess::Open,
            })
            .await
            .expect("the deployment names the models it serves");
        Self { inference, catalog }
    }

    /// The administrator's Gateway handle.
    async fn gateway(&self) -> Gateway {
        Gateway::connect_with(&self.inference.deployment.admin())
            .await
            .expect("handle connects")
    }

    /// The analytics revision once a validated catalog other than `previous`
    /// is in force.
    async fn revision_after(&self, previous: Option<&str>) -> String {
        self.status_until(|status| {
            status.catalog.revision.is_some() && status.catalog.revision.as_deref() != previous
        })
        .await
        .catalog
        .revision
        .expect("a revision is in force")
    }

    /// Status once `accept` holds, polling the one-second refresh.
    ///
    /// # Panics
    /// Panics when `accept` does not hold within 15 seconds.
    async fn status_until(&self, accept: impl Fn(&GatewayStatusView) -> bool) -> GatewayStatusView {
        let gateway = self.gateway().await;
        for _ in 0..150 {
            let status = gateway.status().await.expect("status reads");
            if accept(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the Gateway status never reached the expected state");
    }

    /// Replace governance with `policy` and return the stored policy.
    async fn govern(&self, policy: &GatewayGovernancePolicy) -> GatewayGovernancePolicy {
        let gateway = self.gateway().await;
        gateway
            .put_governance_policy(policy)
            .await
            .expect("governance puts");
        gateway.governance_policy().await.expect("governance reads")
    }

    /// Ask `model` of the `openai` deployment `hi` as the administrator.
    async fn ask(&self, model: &str) -> u16 {
        let body = json!({
            "model": format!("openai/{model}"),
            "max_completion_tokens": 16,
            "messages": [{ "role": "user", "content": "hi" }],
        });
        self.inference
            .post(
                &self.inference.deployment.admin(),
                "/v1/chat/completions",
                &body,
                &[],
            )
            .await
            .0
    }

    /// Every recorded call's valuations in start order.
    async fn calls(&self) -> Vec<Priced> {
        self.inference
            .deployment
            .server()
            .flush_bifrost()
            .await
            .expect("rows publish");
        wyrd_ai::Bifrost::connect_with(
            &self.inference.deployment.admin(),
            BifrostOptions::default(),
        )
        .await
        .expect("Bifrost connects")
        .sql_as(
            "SELECT outcome, refused, error_code, cost, \
                 array_to_string(pricing_versions, ',') AS versions, budget_cost, \
                 array_to_string(budget_pricing_versions, ',') AS budget_versions \
                 FROM bifrost.gateway.calls ORDER BY started_at",
            &[],
        )
        .await
        .expect("calls read back")
    }
}

/// A monthly tenant budget of one US dollar, with `pricing`.
fn budgeted(pricing: Vec<GatewayModelPricing>) -> GatewayGovernancePolicy {
    GatewayGovernancePolicy {
        limits: Vec::new(),
        budgets: vec![GatewayBudget {
            subject: GatewayPolicySubject::Tenant,
            target: GatewayPolicyTarget::All,
            period: AccountingPeriod::CalendarMonthUtc,
            amount: Decimal::new("1").expect("decimal"),
            currency: CurrencyCode::new("USD").expect("currency"),
            on_exhaustion: BudgetExhaustionAction::Reject,
        }],
        pricing,
        unknown_cost: UnknownCostPolicy::AllowUnpriced,
        catalog_revision: None,
    }
}

/// A valuation row.
fn priced(cost: &str, versions: &str, budget: Option<(&str, &str)>) -> Priced {
    Priced {
        outcome: "succeeded".to_owned(),
        refused: false,
        error_code: None,
        cost: Some(cost.to_owned()),
        versions: versions.to_owned(),
        budget_cost: budget.map(|(cost, _)| cost.to_owned()),
        budget_versions: budget.map_or_else(String::new, |(_, versions)| versions.to_owned()),
    }
}

/// A refreshed catalog prices later calls for analytics while budgets keep
/// the revision their policy pinned until the policy is replaced; a failed
/// refresh keeps the last-good revision with its age and reason; a tenant
/// price overrides the catalog.
///
/// # Panics
/// Panics when a status or recorded valuation differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn catalog_refresh_moves_analytics_and_budgets_stay_pinned() {
    let first = catalog(5, 15);
    let pricing = Pricing::start(&first).await;
    let gpt = ModelRef::from_projection("openai/gpt-4o").expect("model");
    let first_rev = pricing.revision_after(None).await;

    let stored = pricing.govern(&budgeted(Vec::new())).await;
    assert_eq!(stored.catalog_revision.as_deref(), Some(first_rev.as_str()));
    assert_eq!(pricing.ask("gpt-4o").await, 200);

    let second = catalog(10, 30);
    serve(&pricing.catalog, &second).await;
    let second_rev = pricing.revision_after(Some(&first_rev)).await;
    let status = pricing
        .gateway()
        .await
        .status()
        .await
        .expect("status reads");
    assert_eq!(status.catalog.state, GatewayCatalogState::Current);
    assert_eq!(
        status.enforcement_catalog_revision.as_deref(),
        Some(first_rev.as_str())
    );
    let price = status
        .prices
        .iter()
        .find(|price| price.model == gpt)
        .expect("gpt-4o has a price view");
    let (analytics, enforcement) = (
        price.analytics.as_ref().expect("analytics priced"),
        price.enforcement.as_ref().expect("enforcement priced"),
    );
    assert_eq!(analytics.version, format!("catalog:{second_rev}"));
    assert_eq!(enforcement.version, format!("catalog:{first_rev}"));
    assert_eq!(pricing.ask("gpt-4o").await, 200);

    let stored = pricing.govern(&budgeted(Vec::new())).await;
    assert_eq!(
        stored.catalog_revision.as_deref(),
        Some(second_rev.as_str())
    );
    assert_eq!(pricing.ask("gpt-4o").await, 200);

    pricing.catalog.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&pricing.catalog)
        .await;
    let status = pricing
        .status_until(|status| status.catalog.last_error.as_deref() == Some("status"))
        .await;
    assert_eq!(
        status.catalog.revision.as_deref(),
        Some(second_rev.as_str())
    );
    assert!(status.catalog.fetched_at.is_some() && status.catalog.last_attempt_at.is_some());
    assert_eq!(pricing.ask("gpt-4o").await, 200);

    let tenant = GatewayModelPricing {
        model: gpt.clone(),
        version: "tenant-v1".to_owned(),
        currency: CurrencyCode::new("USD").expect("currency"),
        effective_at: "2026-01-01T00:00:00Z".parse().expect("timestamp"),
        active: true,
        rates: vec![
            GatewayPriceRate {
                dimension: "input_tokens".to_owned(),
                unit: "tokens".to_owned(),
                price: Decimal::new("0.001").expect("decimal"),
                min_input_tokens: None,
            },
            GatewayPriceRate {
                dimension: "output_tokens".to_owned(),
                unit: "tokens".to_owned(),
                price: Decimal::new("0.002").expect("decimal"),
                min_input_tokens: None,
            },
        ],
    };
    pricing.govern(&budgeted(vec![tenant])).await;
    let status = pricing
        .gateway()
        .await
        .status()
        .await
        .expect("status reads");
    let price = status
        .prices
        .iter()
        .find(|price| price.model == gpt)
        .expect("price view");
    assert_eq!(
        price.analytics.as_ref().map(|price| price.source),
        Some(GatewayPriceSource::Tenant)
    );
    assert_eq!(pricing.ask("gpt-4o").await, 200);

    let (first_v, second_v) = (
        format!("catalog:{first_rev}"),
        format!("catalog:{second_rev}"),
    );
    assert_eq!(
        pricing.calls().await,
        [
            priced("0.000115", &first_v, None),
            priced("0.00023", &second_v, Some(("0.000115", &first_v))),
            priced("0.00023", &second_v, None),
            priced("0.00023", &second_v, None),
            priced("0.019", "tenant-v1", None),
        ],
        "11 input and 4 output tokens at each revision in force"
    );
}

/// A model no price covers is admitted visibly unpriced without a budget and
/// refused before dispatch once a budget covers it.
///
/// # Panics
/// Panics when an admission or recorded valuation differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn unpriced_routes_are_refused_only_under_a_budget() {
    let pricing = Pricing::start(&catalog(5, 15)).await;
    pricing.revision_after(None).await;

    assert_eq!(pricing.ask("unlisted-model").await, 200);
    pricing.govern(&budgeted(Vec::new())).await;
    assert_eq!(pricing.ask("unlisted-model").await, 422);
    let upstream_calls = pricing
        .inference
        .upstream
        .received_requests()
        .await
        .expect("request recording is on")
        .len();
    assert_eq!(
        upstream_calls, 1,
        "the refused call never reached the upstream"
    );

    let calls = pricing.calls().await;
    assert_eq!(
        calls,
        [
            Priced {
                outcome: "succeeded".to_owned(),
                refused: false,
                error_code: None,
                cost: None,
                versions: String::new(),
                budget_cost: None,
                budget_versions: String::new(),
            },
            Priced {
                outcome: "failed".to_owned(),
                refused: true,
                error_code: Some("WYRD_GATEWAY_422_COST_UNBOUNDED".to_owned()),
                cost: None,
                versions: String::new(),
                budget_cost: None,
                budget_versions: String::new(),
            },
        ]
    );
}
