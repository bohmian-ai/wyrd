//! An administrator investigates Gateway calls with payload capture off and
//! reads the quota state enforcement holds: each call still records one
//! non-content `bifrost.gateway.calls` row, a call the request limit refuses
//! is recorded as an authenticated refusal, and `Gateway::status` reports the
//! limit, consumption, remaining allowance, reset, refusal code, freshness and
//! recording counts the answering server holds. When the server cannot stage a
//! call's row, the call still answers and status reports the loss to the
//! calling tenant alone. Calls are served from the server's process caches,
//! which read through on a cold miss and follow every committed change.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use wyrd_ai::auth::{Operation, Principals, PutRoleRequest};

use wiremock::MockServer;
use wyrd_ai::Gateway;
use wyrd_ai::bifrost::BifrostOptions;
use wyrd_ai::gateway_admin::{
    AccountingPeriod, BudgetExhaustionAction, CurrencyCode, GatewayBudget, GatewayModelPricing,
    GatewayPolicySubject, GatewayPriceRate, ModelRef,
};
use wyrd_ai::gateway_admin::{
    Decimal, GatewayCaptureMode, GatewayCapturePolicyWrite, GatewayGovernancePolicy, GatewayLimit,
    GatewayLimitSubject, GatewayPolicyTarget, GatewayQuotaMeasure, GatewayQuotaScope,
    UnknownCostPolicy,
};
use wyrd_testing::principal::within_propagation;
use wyrd_testing::server::WyrdTestServer;
use wyrd_testing::{Bootstrap, StatementCapture};

use super::{CallAttribution, Inference, declared, pricing, stable_account_with, uid};
use crate::support::Deployment;

/// One recorded call's non-content facts.
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct Recorded {
    /// Terminal outcome.
    outcome: String,
    /// Whether policy refused the call before dispatch.
    refused: bool,
    /// Stable refusal or failure code.
    error_code: Option<String>,
    /// Provider attempts made.
    attempt_count: i64,
    /// Structured attempt summaries.
    attempts: i64,
    /// Whether a request or response payload was captured.
    payload: bool,
    /// Usage amounts the provider reported.
    usage_amounts: Option<i64>,
}

/// With capture disabled, a served call and a call the request limit refuses
/// each record one metadata row, and status reports the request quota as
/// enforcement holds it, labelled approximate.
///
/// # Panics
/// Panics when a recorded fact or a status value differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn disabled_capture_records_metadata_and_status_reports_quota() {
    let inference = Inference::start().await;
    let gateway = Gateway::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    gateway
        .put_capture_policy(&GatewayCapturePolicyWrite {
            mode: GatewayCaptureMode::Disabled,
            payload_fields: BTreeSet::new(),
        })
        .await
        .expect("capture turns off");
    gateway
        .put_governance_policy(&GatewayGovernancePolicy {
            limits: vec![GatewayLimit {
                subject: GatewayLimitSubject::Tenant,
                target: GatewayPolicyTarget::All,
                requests_per_minute: Some(NonZeroU64::MIN),
                tokens_per_minute: None,
                concurrent_calls: None,
            }],
            budgets: Vec::new(),
            pricing: Vec::new(),
            unknown_cost: UnknownCostPolicy::AllowUnpriced,
            catalog_revision: None,
        })
        .await
        .expect("governance puts");

    let admin = inference.deployment.admin();
    assert_eq!(inference.ask_openai(&admin).await.0, 200);
    assert_eq!(inference.ask_openai(&admin).await.0, 429);

    let status = gateway.status().await.expect("status reads");
    let quota = status
        .quotas
        .iter()
        .find(|quota| quota.measure == GatewayQuotaMeasure::RequestsPerMinute)
        .expect("the request limit is reported");
    assert!(matches!(
        &quota.scope,
        GatewayQuotaScope::Limit {
            subject: GatewayLimitSubject::Tenant,
            target: GatewayPolicyTarget::All
        }
    ));
    assert_eq!(quota.limit, Decimal::new("1").expect("decimal"));
    assert_eq!(quota.consumed, Some(Decimal::new("1").expect("decimal")));
    assert_eq!(quota.remaining, Some(Decimal::new("0").expect("decimal")));
    assert_eq!(
        quota.refusal_code.as_deref(),
        Some("WYRD_GATEWAY_429_LIMIT_EXCEEDED")
    );
    assert!(quota.resets_at.is_some() && quota.approximate && quota.currency.is_none());
    assert!(
        status
            .deployments
            .iter()
            .all(|deployment| !deployment.cooling_down),
        "deployment cooldown is reported per deployment"
    );

    inference
        .deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let recorded: Vec<Recorded> = wyrd_ai::Bifrost::connect_with(&admin, BifrostOptions::default())
        .await
        .expect("Bifrost connects")
        .sql_as(
            "SELECT outcome, refused, error_code, attempt_count, \
                 CAST(array_length(attempts) AS BIGINT) AS attempts, \
                 request_payload IS NOT NULL OR response_payload IS NOT NULL AS payload, \
                 CAST(array_length(usage) AS BIGINT) AS usage_amounts \
                 FROM bifrost.gateway.calls ORDER BY started_at",
            &[],
        )
        .await
        .expect("calls read back");
    assert_eq!(
        recorded,
        [
            Recorded {
                outcome: "succeeded".to_owned(),
                refused: false,
                error_code: None,
                attempt_count: 1,
                attempts: 1,
                payload: false,
                usage_amounts: Some(2),
            },
            Recorded {
                outcome: "failed".to_owned(),
                refused: true,
                error_code: Some("WYRD_GATEWAY_429_LIMIT_EXCEEDED".to_owned()),
                attempt_count: 0,
                attempts: 0,
                payload: false,
                usage_amounts: None,
            },
        ]
    );
    let recording = gateway.status().await.expect("status reads").recording;
    assert_eq!((recording.staged, recording.dropped), (2, 0));
}

/// With capture disabled, a call made while the Scribe outbox has no room for
/// its row still answers at once, and status reports the shed row to the
/// calling tenant, with its reason and time, and to no other tenant.
///
/// The neighbor tenant is seeded first and the server then restarts with the
/// smallest outbox a server boots with, [`SHED_CAPACITY`], whose unreserved
/// share, the room rows such as call metadata and audit decisions may use, is
/// [`UNRESERVED`] writes. A barrier holds every audit write, whichever outbox
/// lane carries it, while the administrator reads status more times than the
/// share has room for, so the share stays full until the call has answered.
///
/// # Panics
/// Panics when the call does not answer, or the recorded loss differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn shed_call_row_answers_and_status_reports_the_loss_to_its_tenant() {
    let inference = Inference::start().await;
    let neighbor_key = inference
        .deployment
        .other_tenant_admin("recording-neighbor")
        .await;
    let inference = inference
        .restart_with(WyrdTestServer::builder().with_scribe_outbox_capacity_for_test(SHED_CAPACITY))
        .await;
    let admin = inference.deployment.admin();
    let gateway = Gateway::connect_with(&admin)
        .await
        .expect("handle connects");
    gateway
        .put_capture_policy(&GatewayCapturePolicyWrite {
            mode: GatewayCaptureMode::Disabled,
            payload_fields: BTreeSet::new(),
        })
        .await
        .expect("capture turns off");
    let neighbor = Gateway::connect_with(&inference.deployment.client(&neighbor_key))
        .await
        .expect("neighbor handle connects");
    let server = inference.deployment.server();
    server.flush_bifrost().await.expect("setup settles");
    let before = gateway.status().await.expect("status reads").recording;
    server.flush_bifrost().await.expect("before status settles");

    let barrier = server
        .stall_bifrost_writes_into("bifrost.system.audit_log")
        .expect("Scribe stalls");
    gateway.status().await.expect("status reads");
    barrier.wait_entered().await;
    for _ in 0..UNRESERVED {
        gateway.status().await.expect("status reads");
    }
    let (status, reply) = inference.ask_openai(&admin).await;
    assert_eq!(
        status, 200,
        "the call answers while its row cannot stage: {reply}"
    );
    let recording = gateway.status().await.expect("status reads").recording;
    assert_eq!(
        (recording.staged, recording.dropped),
        (before.staged, before.dropped + 1),
        "the shed row is counted lost, not staged"
    );
    assert_eq!(recording.last_drop_reason.as_deref(), Some("shed"));
    assert!(
        recording
            .last_dropped_at
            .is_some_and(|at| before.last_staged_at.is_none_or(|staged| at >= staged)),
        "{recording:?}"
    );
    let other = neighbor
        .status()
        .await
        .expect("neighbor status reads")
        .recording;
    assert_eq!(
        (other.dropped, other.last_dropped_at, other.last_drop_reason),
        (0, None, None),
        "another tenant's recording health is its own"
    );
    barrier.release();
    server.flush_bifrost().await.expect("held writes settle");
}

/// Scribe outbox capacity of the shed story: the smallest boot-valid capacity
/// whose reserved three-quarters share holds boot's object inventory.
const SHED_CAPACITY: usize = wyrd_testing::WyrdTestServerBuilder::MIN_SCRIBE_OUTBOX_CAPACITY;

/// Writes of [`SHED_CAPACITY`] left to unreserved rows: the quarter
/// reservations may not take.
const UNRESERVED: usize = SHED_CAPACITY - SHED_CAPACITY * 3 / 4;

/// Ask `openai/gpt-4o` `hi` on `deployment` with `bearer`, an access token
/// or a Wyrd API key presented as a stock OpenAI client presents its key,
/// once and without retry, and return the HTTP status.
///
/// # Panics
/// Panics when the Gateway does not answer.
async fn ask_at(deployment: &Deployment, bearer: &str) -> u16 {
    ask_with(deployment, bearer, &[]).await
}

/// [`ask_at`] with extra request `headers`.
///
/// # Panics
/// Panics when the Gateway does not answer.
async fn ask_with(deployment: &Deployment, bearer: &str, headers: &[(&str, &str)]) -> u16 {
    let mut request = reqwest::Client::new()
        .post(format!(
            "{}/v1/chat/completions",
            deployment
                .server()
                .base_url()
                .expect("bound server has a URL")
        ))
        .bearer_auth(bearer);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
        .json(&json!({
            "model": "openai/gpt-4o",
            "max_completion_tokens": 16,
            "messages": [{ "role": "user", "content": "hi" }],
        }))
        .send()
        .await
        .expect("the Gateway answers")
        .status()
        .as_u16()
}

/// The administrator's access token on `deployment`.
///
/// # Panics
/// Panics when no token mints.
async fn admin_token(deployment: &Deployment) -> String {
    deployment
        .admin()
        .access_token()
        .await
        .expect("access token mints")
        .expose()
        .to_owned()
}

/// Replace the tenant's governance with `policy`.
///
/// # Panics
/// Panics when the policy is refused.
async fn govern(deployment: &Deployment, policy: &GatewayGovernancePolicy) {
    Gateway::connect_with(&deployment.admin())
        .await
        .expect("handle connects")
        .put_governance_policy(policy)
        .await
        .expect("governance puts");
}

/// A tenant limit of `requests` per minute.
fn limited(requests: u64) -> GatewayGovernancePolicy {
    GatewayGovernancePolicy {
        limits: vec![GatewayLimit {
            subject: GatewayLimitSubject::Tenant,
            target: GatewayPolicyTarget::All,
            requests_per_minute: NonZeroU64::new(requests),
            tokens_per_minute: None,
            concurrent_calls: None,
        }],
        budgets: Vec::new(),
        pricing: Vec::new(),
        unknown_cost: UnknownCostPolicy::AllowUnpriced,
        catalog_revision: None,
    }
}

/// Wait for the next UTC minute when less than half of this one remains, so
/// a story's one-minute request window does not roll over midway.
async fn early_in_minute() {
    let second = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch")
        .as_secs()
        % 60;
    if second >= 30 {
        tokio::time::sleep(Duration::from_secs(60 - second)).await;
    }
}

/// Requests the server answering `gateway` counts in the tenant's current
/// request window.
///
/// # Panics
/// Panics when status fails or reports no request limit.
async fn requests_counted(gateway: &Gateway) -> Option<Decimal> {
    gateway
        .status()
        .await
        .expect("status reads")
        .quotas
        .into_iter()
        .find(|quota| quota.measure == GatewayQuotaMeasure::RequestsPerMinute)
        .expect("the request limit is reported")
        .consumed
}

/// A cold server reads committed usage through on its first quota-covered
/// calls: two simultaneous calls under a two-request limit both answer at
/// once, the third is refused before dispatch, and a restarted server
/// refuses its first call against the usage the previous process committed.
///
/// # Panics
/// Panics when an answer or the upstream call count differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_usage_read_through() {
    let inference = Inference::start().await;
    govern(&inference.deployment, &limited(2)).await;
    early_in_minute().await;
    let inference = inference.restart().await;
    let token = admin_token(&inference.deployment).await;

    let answered = tokio::join!(
        ask_at(&inference.deployment, &token),
        ask_at(&inference.deployment, &token)
    );
    assert_eq!(answered, (200, 200), "cold covered calls answer first time");
    assert_eq!(ask_at(&inference.deployment, &token).await, 429);

    let inference = inference.restart().await;
    let token = admin_token(&inference.deployment).await;
    assert_eq!(
        ask_at(&inference.deployment, &token).await,
        429,
        "the exhausted limit still denies a cold server"
    );
    let upstream = inference
        .upstream
        .received_requests()
        .await
        .expect("recorded");
    assert_eq!(upstream.len(), 2, "no refused call reaches the provider");
    inference.deployment.shutdown().await;
}

/// A tenant budget priced at 0.001 USD an input and 0.002 USD an output
/// token, so each `hi` call costs 0.019 USD.
fn budgeted() -> GatewayGovernancePolicy {
    let rate = |dimension: &str, price: &str| GatewayPriceRate {
        dimension: dimension.to_owned(),
        unit: "tokens".to_owned(),
        price: Decimal::new(price).expect("decimal"),
        min_input_tokens: None,
    };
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
        pricing: vec![GatewayModelPricing {
            model: ModelRef::from_projection("openai/gpt-4o").expect("model"),
            version: "tenant-v1".to_owned(),
            currency: CurrencyCode::new("USD").expect("currency"),
            effective_at: "2026-01-01T00:00:00Z".parse().expect("timestamp"),
            active: true,
            rates: vec![
                rate("input_tokens", "0.001"),
                rate("output_tokens", "0.002"),
            ],
        }],
        unknown_cost: UnknownCostPolicy::AllowUnpriced,
        catalog_revision: None,
    }
}

/// A recorded call's analytics cost.
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
struct Cost {
    /// Analytics cost, or null when unpriced.
    cost: Option<String>,
}

/// Spend a stopping server settled persists as its per-server total: after
/// a restart the next call's spend counts on top of it exactly once, and
/// each recorded call keeps its own cost.
///
/// # Panics
/// Panics when an answer, the reported spend, or a recorded cost differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_budget_drain() {
    let inference = Inference::start().await;
    govern(&inference.deployment, &budgeted()).await;
    assert_eq!(
        inference.ask_openai(&inference.deployment.admin()).await.0,
        200
    );

    let inference = inference.restart().await;
    let admin = inference.deployment.admin();
    assert_eq!(inference.ask_openai(&admin).await.0, 200);
    let spend = Gateway::connect_with(&admin)
        .await
        .expect("handle connects")
        .status()
        .await
        .expect("status reads")
        .quotas
        .into_iter()
        .find(|quota| quota.measure == GatewayQuotaMeasure::Spend)
        .expect("the budget is reported");
    assert_eq!(
        spend.consumed,
        Some(Decimal::new("0.038").expect("decimal"))
    );

    inference
        .deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let costs: Vec<Cost> = wyrd_ai::Bifrost::connect_with(&admin, BifrostOptions::default())
        .await
        .expect("Bifrost connects")
        .sql_as(
            "SELECT cost FROM bifrost.gateway.calls ORDER BY started_at",
            &[],
        )
        .await
        .expect("calls read back");
    let each = || Cost {
        cost: Some("0.019".to_owned()),
    };
    assert_eq!(costs, [each(), each()]);
    inference.deployment.shutdown().await;
}

/// An authorization change unrelated to the caller leaves it served at once
/// from current authority; removing the caller's own grant denies its next
/// calls once the change propagates.
///
/// # Panics
/// Panics when an answer or the refusal differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_current_authority() {
    let inference = Inference::start().await;
    let caller = inference.deployment.client(
        &inference
            .deployment
            .granted_key(
                "cache_invoker",
                &[json!({"resource": "gateway", "action": "invoke", "scope": "all"})],
            )
            .await,
    );
    assert_eq!(inference.ask_openai(&caller).await.0, 200);
    let principals = Principals::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    let role = |resource: &str, action: &str| PutRoleRequest {
        operations: vec![
            serde_json::from_value::<Operation>(json!({"resource": resource, "action": action}))
                .expect("operation parses"),
        ],
        description: None,
    };

    principals
        .put_role("cache_unrelated", &role("cards", "read"))
        .await
        .expect("an unrelated role stores");
    assert_eq!(
        inference.ask_openai(&caller).await.0,
        200,
        "an unrelated change never refuses the caller"
    );
    principals
        .put_role("cache_invoker", &role("gateway", "read"))
        .await
        .expect("the caller's role narrows");
    let expected = Some("WYRD_PERMISSION_403_DENIED_RBAC".to_owned());
    let refused = within_propagation(&expected, || async {
        let (_, reply) = inference.ask_openai(&caller).await;
        reply["error"]["code"].as_str().map(str::to_owned)
    })
    .await;
    assert_eq!(refused, expected);
    inference.deployment.shutdown().await;
}

/// A Service account run as its root attributes cold and warm calls to the
/// root's Agent alike, and refuses a Card outside the root's graph each time.
/// Once its key, root, authority, configuration, shared budget usage, Card
/// attribution and pinned price catalog are warm, a call presenting the key
/// itself to Gateway ingress under that root issues no SQL statement
/// anywhere in its request.
///
/// # Panics
/// Panics when an answer, refusal, retained attribution, or the warmed
/// request's statement count differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_root_and_attribution() {
    let capture = StatementCapture::installed(&["request"]);
    let catalog = MockServer::start().await;
    pricing::serve(&catalog, &pricing::catalog(5, 15)).await;
    let (inference, root, outside, id, key) = Box::pin(stable_account_with(
        WyrdTestServer::builder().with_gateway_price_catalog_for_test(
            format!("{}/prices.json", catalog.uri())
                .parse()
                .expect("catalog URL parses"),
        ),
    ))
    .await;
    let gateway = Gateway::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    let in_force = within_propagation(&true, || async {
        let status = gateway.status().await.expect("status reads");
        status.catalog.revision.is_some()
    })
    .await;
    assert!(in_force, "a catalog revision is in force");
    let stored = gateway
        .put_governance_policy(&budgeted())
        .await
        .expect("governance puts");
    assert!(stored.catalog_revision.is_some(), "the budget pins it");

    let caller = inference.deployment.rooted(&key, &root);
    let (agent, outside) = (uid(&declared(&inference.ask, "ask-agent")), uid(&outside));
    for _ in 0..2 {
        let (status, reply) = inference
            .ask_openai_with(&caller, &[("wyrd-card-uid", agent.as_str())])
            .await;
        assert_eq!(status, 200, "{reply}");
        let (_, refused) = inference
            .ask_openai_with(&caller, &[("wyrd-card-uid", outside.as_str())])
            .await;
        assert_eq!(refused["error"]["code"], "WYRD_VALA_403_BIFROST_CARD_SCOPE");
    }
    let root_uid = uid(&root);
    let ingress = [
        ("x-wyrd-workload-uid", root_uid.as_str()),
        ("wyrd-card-uid", agent.as_str()),
    ];
    assert_eq!(ask_with(&inference.deployment, &key, &ingress).await, 200);
    assert!(
        !capture.take().is_empty(),
        "the cold exchange's SQL is captured, so an empty capture is meaningful"
    );
    assert_eq!(ask_with(&inference.deployment, &key, &ingress).await, 200);
    assert_eq!(capture.take(), Vec::new(), "a warmed request issues no SQL");

    let call = |subject_card_uid: Option<&str>| CallAttribution {
        sub_principal_id: id.clone(),
        act_principal_id: id.clone(),
        run_id: None,
        subject_card_uid: subject_card_uid.map(str::to_owned),
    };
    let mut expected = vec![
        call(None),
        call(None),
        call(Some(&agent)),
        call(Some(&agent)),
        call(Some(&agent)),
        call(Some(&agent)),
    ];
    expected.sort();
    assert_eq!(inference.calls().await, expected);
    inference.deployment.shutdown().await;
}

/// The invoking Service principal `name` and its Wyrd API key.
///
/// # Panics
/// Panics when the principal cannot be seeded.
async fn invoker(deployment: &Deployment, name: &str) -> (String, String) {
    let grant = json!({"resource": "gateway", "action": "invoke", "scope": "all"});
    match deployment.granted(name, &[grant]).await {
        Bootstrap::Machine { id, api_key, .. } => (
            id.to_string(),
            secrecy::ExposeSecret::expose_secret(&api_key).to_owned(),
        ),
        Bootstrap::User { .. } => panic!("expected a machine principal"),
    }
}

/// Simultaneous calls presenting one Wyrd API key as a provider key all
/// answer, and each is recorded for that key's principal.
///
/// # Panics
/// Panics when an answer or retained attribution differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_key_ingress() {
    let inference = Inference::start().await;
    let (id, key) = invoker(&inference.deployment, "cache_key").await;
    let ask = || ask_at(&inference.deployment, &key);

    assert_eq!(
        tokio::join!(ask(), ask(), ask(), ask()),
        (200, 200, 200, 200)
    );
    let call = || CallAttribution {
        sub_principal_id: id.clone(),
        act_principal_id: id.clone(),
        run_id: None,
        subject_card_uid: None,
    };
    assert_eq!(inference.calls().await, [call(), call(), call(), call()]);
    inference.deployment.shutdown().await;
}

/// Revoking a Wyrd API key presented to Gateway ingress refuses its next
/// calls once the change propagates, well inside the window an exchanged
/// token would otherwise be reused.
///
/// # Panics
/// Panics when an answer differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_key_notifications() {
    let inference = Inference::start().await;
    let (id, key) = invoker(&inference.deployment, "cache_revoked").await;
    assert_eq!(ask_at(&inference.deployment, &key).await, 200);

    let principals = Principals::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    let id = id.parse().expect("principal id");
    let credentials = principals
        .list_credentials(&id)
        .await
        .expect("credentials list");
    for credential in credentials.credentials {
        principals
            .revoke_credential(&id, credential.id)
            .await
            .expect("the key revokes");
    }
    let refused = within_propagation(&401, || ask_at(&inference.deployment, &key)).await;
    assert_eq!(refused, 401, "the revoked key is refused");
    inference.deployment.shutdown().await;
}

/// Usage another replica commits reaches this replica's shared view: after
/// one call on each of two replicas under a two-request limit, the first
/// replica counts both and refuses its next call before dispatch.
///
/// # Panics
/// Panics when an answer, the counted usage, or the upstream call count
/// differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_shared_changes() {
    let inference = Inference::start().await;
    govern(&inference.deployment, &limited(2)).await;
    early_in_minute().await;
    let replica = inference
        .deployment
        .replica(Inference::routed(
            &inference.upstream,
            WyrdTestServer::builder(),
        ))
        .await;
    let (here, there) = (
        admin_token(&inference.deployment).await,
        admin_token(&replica).await,
    );

    assert_eq!(ask_at(&inference.deployment, &here).await, 200);
    assert_eq!(ask_at(&replica, &there).await, 200);
    let gateway = Gateway::connect_with(&inference.deployment.admin())
        .await
        .expect("handle connects");
    let two = Some(Decimal::new("2").expect("decimal"));
    let counted = within_propagation(&two, || requests_counted(&gateway)).await;
    assert_eq!(counted, two, "the other replica's request is counted");
    assert_eq!(ask_at(&inference.deployment, &here).await, 429);
    let upstream = inference
        .upstream
        .received_requests()
        .await
        .expect("recorded");
    assert_eq!(upstream.len(), 2);
    replica.shutdown().await;
    inference.deployment.shutdown().await;
}
