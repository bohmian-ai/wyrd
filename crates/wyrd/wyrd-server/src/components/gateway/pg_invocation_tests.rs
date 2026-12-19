//! Postgres-backed proofs for governed gateway invocation, cross-replica
//! admission, and ledger settlement.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::Permissions;
use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::FmtSpan;
use uuid::Uuid;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_gateway::{
    AttemptRecord, AttemptResult, AttemptUsage, CallExecution, CallPlan, CredentialResolver,
    DeploymentHealth, ExecutionTiming, FailureClass, GatewayCost, GatewayEngine, IngressDialect,
    MediaAnswer, ProviderAttempt, ProviderDispatch, ProviderSecret, ResponseBody, ResponseCapture,
};
use wyrd_runtime::{
    Action, Permission, PermissionSet, Principal, PrincipalId, PrincipalKind, Resource,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::auth::GatewayAccess;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    FALLBACK_HEADER, GatewayCallId, GatewayCallOutcome, GatewayCaptureMode,
    GatewayCapturePolicyWrite, GatewayFallbackOverride, GatewayLimit, GatewayLimitSubject,
    GatewayOperation, GatewayPayloadField, GatewayPolicyTarget, GatewayPriceVersionWrite,
    GatewayUsageAmount, ModelRef, ProviderDeployment,
};
use wyrd_spec::ids::{ProviderCredentialName, ProviderDeploymentName};
use wyrd_spec::request_id::RequestId;
use wyrd_sql::queries::gateway::{claim_gateway_batch, record_gateway_batch};
use wyrd_sql::row_types::gateway::GatewayBatchRow;
use wyrd_storage::{LocalSigner, StorageHandle};

use super::capture::object_path;
use super::capture::recording::RecordingScribe;
use super::ledger::{Accounted, GatewayLedger, LedgerCall};
use super::pg_administration_tests::{admin, audit_decisions, test_state};
use super::routes::JsonBody;
use super::telemetry::IngressClock;
use super::{GatewayAdministration, GatewayCallRequest, GatewayCallResponse, GatewayInvocation};
use crate::components::auth::Caller;
use crate::http::error::WyrdErrorResponse;
use crate::http::middleware::body_limit::BodyCustody;
use crate::state::AppState;
use crate::test_support::seeded_kms;

/// One scripted provider attempt.
enum Step {
    /// Returns the result immediately.
    Return(AttemptResult),
    /// Signals `entered`, waits for `release`, then returns the result.
    Park(AttemptResult),
    /// Never returns, so only the caller deadline ends the attempt.
    Hang,
}

/// Scripted provider dispatch recording every attempted deployment.
#[derive(Default)]
struct Scripted {
    /// Remaining steps; an exhausted script hangs.
    script: Mutex<VecDeque<Step>>,
    /// Deployment names in dispatch order.
    seen: Mutex<Vec<String>>,
    /// Caller deadlines of the dispatched attempts, in dispatch order.
    deadlines: Mutex<Vec<tokio::time::Instant>>,
    /// Notified when a parked attempt starts.
    entered: Notify,
    /// Releases a parked attempt.
    release: Notify,
}

impl Scripted {
    /// Builds an empty shared script.
    fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Appends one step.
    fn push(&self, step: Step) {
        self.script.lock().expect("script").push_back(step);
    }

    /// Deployments dispatched so far.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("seen").clone()
    }
}

#[async_trait]
impl ProviderDispatch for Scripted {
    /// Records the deployment and deadline and plays the next step.
    ///
    /// # Panics
    /// Panics when the seen, deadlines, or script lock is poisoned by a
    /// panicking holder.
    async fn dispatch(&self, attempt: ProviderAttempt<'_>) -> AttemptResult {
        self.seen
            .lock()
            .expect("seen")
            .push(attempt.deployment.name.as_str().to_owned());
        self.deadlines
            .lock()
            .expect("deadlines")
            .push(attempt.deadline);
        let step = self.script.lock().expect("script").pop_front();
        match step {
            Some(Step::Return(result)) => result,
            Some(Step::Park(result)) => {
                self.entered.notify_one();
                self.release.notified().await;
                result
            }
            Some(Step::Hang) | None => std::future::pending().await,
        }
    }
}

/// Dispatch holding every attempt until a permit is released, reporting each
/// entry so a test can tell dispatched calls from rejected ones.
struct Held {
    /// Receives one message per dispatched attempt.
    entered: mpsc::UnboundedSender<()>,
    /// One permit completes one held attempt.
    release: Semaphore,
}

#[async_trait]
impl ProviderDispatch for Held {
    /// Reports entry, waits for a permit, then completes with known usage.
    async fn dispatch(&self, _attempt: ProviderAttempt<'_>) -> AttemptResult {
        self.entered.send(()).expect("test observes dispatch");
        self.release.acquire().await.expect("release open").forget();
        completed(100, 50)
    }
}

/// Dispatch recording the CPU lane context each attempt runs in, then
/// waiting until released, as an attempt waits on its provider.
#[derive(Default)]
struct LaneProbe {
    /// The lane context of each dispatched attempt, in dispatch order.
    contexts: Mutex<Vec<Option<wyrd_runtime::resources::WorkContext>>>,
    /// Notified when an attempt starts.
    entered: Notify,
    /// Releases a waiting attempt.
    release: Notify,
}

#[async_trait]
impl ProviderDispatch for LaneProbe {
    /// Records the attempt's lane context, waits for release, then completes.
    ///
    /// # Panics
    /// Panics when the contexts lock is poisoned by a panicking holder.
    async fn dispatch(&self, _attempt: ProviderAttempt<'_>) -> AttemptResult {
        self.contexts
            .lock()
            .expect("contexts")
            .push(wyrd_runtime::resources::WorkContext::current());
        self.entered.notify_one();
        self.release.notified().await;
        completed(10, 5)
    }
}

/// Starts `state`'s gateway background work and its tenant policy listener,
/// as a booted server does, and waits until its gateway snapshot listener is
/// live, so administrative writes warm the replica's caches and calls are
/// admitted from them. The policy listener holds no clone of `state`, so
/// tests may still take its owners back.
async fn serving(state: AppState) -> AppState {
    let (_, worker) = state
        .gateway
        .refresh_worker(state.postgres.wyrd(), state.shutdown_token.clone());
    tokio::spawn(worker);
    tokio::spawn(
        state
            .tenant_policies
            .follow_for_test(&state, state.shutdown_token.clone()),
    );
    state.gateway.snapshots().listening().await;
    state
}

/// Builds one serving replica over `fixture` whose engine uses `dispatch`.
async fn replica(fixture: &PgFixture, dispatch: Arc<dyn ProviderDispatch>) -> AppState {
    serving(test_state(fixture).await.with_owners_for_test(|owners| {
        owners.gateway = crate::components::gateway::Gateway::new(
            crate::config::GatewayConfig {
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                ..crate::config::GatewayConfig::default()
            },
            GatewayEngine::new(
                CredentialResolver::default(),
                DeploymentHealth::default(),
                dispatch,
            ),
            None,
        );
    }))
    .await
}

/// Deterministic principal id `n`.
fn principal(n: u128) -> PrincipalId {
    PrincipalId::new(Uuid::from_u128(n))
}

/// Builds caller `n` in `tenant` holding exactly `permissions`.
fn invoker(
    tenant: DataTenantId,
    n: u128,
    permissions: impl IntoIterator<Item = Permission>,
) -> Caller {
    Caller {
        data_tenant_id: tenant,
        principal: Principal::new(
            principal(n),
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter(permissions),
        ),
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        executed_by: None,
    }
}

/// Parses a model projection.
fn model(value: &str) -> ModelRef {
    ModelRef::from_projection(value).expect("model")
}

/// Invoke permission for every model of every open deployment.
fn open_access() -> Permission {
    Permission::gateway_invoke_any()
}

/// Invoke permission for exactly `value`.
fn model_access(value: &str) -> Permission {
    let model = model(value);
    Permission::gateway_invoke(GatewayAccess::Model {
        deployment: model.deployment,
        model: model.model,
    })
}

/// One token usage amount.
fn amount(dimension: &str, quantity: u64) -> GatewayUsageAmount {
    GatewayUsageAmount {
        dimension: dimension.to_owned(),
        unit: "tokens".to_owned(),
        quantity: Decimal::new(&quantity.to_string()).expect("quantity"),
    }
}

/// Known provider-native and normalized usage.
fn usage(input: u64, output: u64) -> AttemptUsage {
    AttemptUsage {
        provider_usage_json: Some(format!(
            r#"{{"completion_tokens":{output},"prompt_tokens":{input}}}"#
        )),
        normalized: Some(vec![
            amount("input_tokens", input),
            amount("output_tokens", output),
        ]),
    }
}

/// Completed attempt with known usage.
fn completed(input: u64, output: u64) -> AttemptResult {
    AttemptResult::Completed {
        body: ResponseBody::Json(
            serde_json::value::to_raw_value(&json!({"id": "chatcmpl-test"}))
                .expect("json")
                .into(),
        ),
        usage: usage(input, output),
        capture: None,
    }
}

/// Retryable upstream failure with known billed usage.
fn failed(input: u64, output: u64) -> AttemptResult {
    AttemptResult::Failed {
        class: FailureClass::Upstream,
        usage: usage(input, output),
    }
}

/// Chat request for `requested` bounded by `(input, output)` tokens.
fn request(requested: &str, bound: Option<(u64, u64)>, timeout: Duration) -> GatewayCallRequest {
    GatewayCallRequest {
        operation: GatewayOperation::ChatCompletions,
        ingress: IngressDialect::OpenAi,
        model: model(requested),
        fallback: None,
        body: json!({"model": requested, "messages": []}).into(),
        media: None,
        batch: None,
        deployment: None,
        stream: false,
        usage_bound: bound.map(|(input, output)| {
            vec![
                amount("input_tokens", input),
                amount("output_tokens", output),
            ]
        }),
        timeout,
        subject: None,
        prompt_provider: None,
    }
}

/// Configures open deployments `dep-a` and `dep-b`, a global fallback to
/// `dep-b/b`, pricing of 2 and 8 per million input and output tokens for
/// `dep-a/a` and `dep-b/b`, and the given limits, budgets, and unknown-cost
/// policy.
///
/// # Panics
/// Panics when a fixture document does not decode or a store write fails.
async fn configure(
    state: &AppState,
    tenant: DataTenantId,
    limits: Value,
    budgets: Value,
    unknown_cost: &str,
) {
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(state);
    for name in ["dep-a", "dep-b"] {
        let deployment: ProviderDeployment = serde_json::from_value(json!({
            "name": name,
            "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
            "auth": "none",
            "capabilities": ["chat_completions"],
        }))
        .expect("deployment decodes");
        gateway
            .put_deployment(
                &admin,
                &ProviderDeploymentName::new(name).expect("name"),
                deployment,
            )
            .await
            .expect("deployment stores");
    }
    gateway
        .put_fallback(
            &admin,
            serde_json::from_value(
                json!({"rules": [{"scope": "global", "candidates": [model("dep-b/b")]}]}),
            )
            .expect("fallback decodes"),
        )
        .await
        .expect("fallback stores");
    let pricing = |served: &str, version: &str| {
        json!({
            "model": model(served), "version": version, "currency": "USD",
            "effective_at": "2020-01-01T00:00:00Z", "active": true,
            "rates": [
                {"dimension": "input_tokens", "unit": "1m_tokens", "price": "2"},
                {"dimension": "output_tokens", "unit": "1m_tokens", "price": "8"},
            ],
        })
    };
    gateway
        .put_governance(
            &admin,
            serde_json::from_value(json!({
                "limits": limits,
                "budgets": budgets,
                "pricing": [pricing("dep-a/a", "a-v1"), pricing("dep-b/b", "b-v1")],
                "unknown_cost": unknown_cost,
            }))
            .expect("governance decodes"),
        )
        .await
        .expect("governance stores");
}

/// Daily tenant budget of `amount` USD over every call, refusing once exhausted.
fn daily_budget(amount: &str) -> Value {
    json!([{"subject": "tenant", "target": "all", "period": "calendar_day_utc", "amount": amount,
        "currency": "USD", "on_exhaustion": "reject"}])
}

/// Decodes a handler response body as JSON.
async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    serde_json::from_slice(&bytes).expect("json body")
}

/// Every server's committed spend of `tenant`'s one-day budget periods,
/// summed: reserved cost of unsettled calls plus actual cost of settled ones.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn day_spend(fixture: &PgFixture, tenant: DataTenantId) -> GatewayCost {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let spend: String = sqlx::query_scalar(
        "SELECT COALESCE(SUM(spend), 0)::text FROM wyrd.gateway_usage_spend \
         WHERE period_end - period_start = interval '1 day'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("spend reads");
    conn.commit().await.expect("spend read commits");
    GatewayCost::parse(&spend).expect("spend decodes")
}

/// Stores another server's committed tenant spend of `[start, end)`, as a
/// server that stopped with that spend would have left it.
///
/// # Panics
/// Panics when the tenant connection, write, or commit fails.
async fn seed_spend(
    fixture: &PgFixture,
    tenant: DataTenantId,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
    spend: &str,
) {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query(
        "INSERT INTO wyrd.gateway_usage_spend \
         (data_tenant_id, subject, target, period_start, period_end, server_id, spend) \
         VALUES (wyrd.current_tenant(), '\"tenant\"', '\"all\"', $1, $2, $3, $4::numeric)",
    )
    .bind(start)
    .bind(end)
    .bind(Uuid::now_v7())
    .bind(spend)
    .execute(&mut **conn.transaction())
    .await
    .expect("spend seeds");
    conn.commit().await.expect("spend seed commits");
}

/// Stores the `Metadata` capture policy, so every later call's usage, cost,
/// and pricing reach the Scribe its state records into.
///
/// # Panics
/// Panics when the policy cannot be stored.
async fn capture_metadata(state: &AppState, tenant: DataTenantId) {
    GatewayAdministration::new(state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            },
        )
        .await
        .expect("metadata policy stores");
}

/// The captured `bifrost.gateway.calls` row of `call_id` as a JSON object of
/// its scalar columns, null columns absent; the row is where a call's
/// usage, cost, and pricing are recorded.
///
/// # Panics
/// Panics when `scribe` acknowledged no row for the call.
fn captured(scribe: &RecordingScribe, call_id: GatewayCallId) -> Value {
    let id = call_id.as_uuid().to_string();
    scribe
        .calls()
        .into_iter()
        .find(|row| row.get("call_id").and_then(Value::as_str) == Some(id.as_str()))
        .map_or_else(|| panic!("no captured row for call {id}"), Value::Object)
}

/// The cost a captured call `row` records.
///
/// # Panics
/// Panics when the row records no cost or a malformed one.
fn row_cost(row: &Value) -> Decimal {
    let cost = match &row["cost"] {
        Value::String(cost) => cost.clone(),
        Value::Number(cost) => cost.to_string(),
        other => panic!("the row records no cost: {other} in {row}"),
    };
    Decimal::new(&cost).expect("captured cost is a decimal")
}

/// Attempt that fails before reaching the provider, so nothing is billed.
fn failed_before_dispatch() -> AttemptResult {
    AttemptResult::Failed {
        class: FailureClass::BeforeDispatch,
        usage: AttemptUsage::default(),
    }
}

/// Loads `tenants`' snapshots, usage and resource budgets into a replica
/// started after their configuration, as its background reload and first
/// admitted call would.
async fn warm(state: &AppState, tenants: impl IntoIterator<Item = DataTenantId>) {
    let operator = state
        .postgres
        .operator_pool()
        .expect("the fixture has an operator pool");
    for tenant in tenants {
        GatewayAdministration::new(state).warm(tenant).await;
        state.tenant_policies.warm_for_test(&operator, tenant).await;
    }
}

/// The snapshot `state` serves `tenant`.
///
/// # Panics
///
/// Panics when `state` serves no snapshot for `tenant`.
fn served(state: &AppState, tenant: DataTenantId) -> Arc<wyrd_gateway::GatewayTenantSnapshot> {
    state
        .gateway
        .snapshots()
        .cached(tenant)
        .expect("tenant snapshot served")
}

/// Waits until `state`'s background reload serves a snapshot for `tenant`
/// satisfying `ready`, as after a change another writer notified.
///
/// # Panics
///
/// Panics when no matching snapshot installs within ten seconds.
async fn reloaded(
    state: &AppState,
    tenant: DataTenantId,
    ready: impl Fn(&Arc<wyrd_gateway::GatewayTenantSnapshot>) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while state
            .gateway
            .snapshots()
            .cached(tenant)
            .is_none_or(|snapshot| !ready(&snapshot))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the change reloads the served snapshot");
}

/// Persists every tenant's quota usage `state` holds and refreshes its
/// shared view, as its background work does each second.
async fn persist(state: &AppState) {
    state.gateway.usage().flush(state.postgres.wyrd()).await;
}

/// Synchronizes `state`'s quota usage for `tenant` now, failing the test
/// when storage refuses.
async fn sync(state: &AppState, tenant: DataTenantId) {
    state
        .gateway
        .usage()
        .sync(state.postgres.wyrd(), tenant)
        .await
        .expect("usage synchronizes");
}

/// Sums tokens every server persisted across every limit window of `tenant`.
async fn window_tokens(fixture: &PgFixture, tenant: DataTenantId) -> i64 {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let tokens: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(tokens), 0)::bigint FROM wyrd.gateway_usage_windows",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("window tokens read");
    conn.commit().await.expect("window read commits");
    tokens
}

/// Asserts a decimal equals `expected` numerically.
fn assert_cost(actual: &Decimal, expected: &str) {
    assert_eq!(
        GatewayCost::from_decimal(actual),
        GatewayCost::parse(expected).expect("expected cost"),
        "{} != {expected}",
        actual.as_str()
    );
}

/// Dispatch recording the resolved provider key of every attempt, so a test
/// can tell which tenant's secret reached upstream and prove that a refused
/// call dispatched nothing at all.
#[derive(Default)]
struct RecordingKeys {
    /// Exposed provider key of each dispatched attempt, in order.
    seen: Mutex<Vec<String>>,
}

impl RecordingKeys {
    /// Builds an empty shared recorder.
    fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Keys dispatched so far.
    ///
    /// # Panics
    ///
    /// Panics when a previous dispatch poisoned the lock.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("seen").clone()
    }
}

#[async_trait]
impl ProviderDispatch for RecordingKeys {
    /// Records the attempt's resolved key and completes with known usage.
    ///
    /// # Panics
    ///
    /// Panics when a previous dispatch poisoned the lock.
    async fn dispatch(&self, attempt: ProviderAttempt<'_>) -> AttemptResult {
        self.seen.lock().expect("seen").push(
            attempt
                .credential
                .map(ProviderSecret::expose)
                .unwrap_or_default()
                .to_owned(),
        );
        completed(10, 5)
    }
}

/// Builds one replica whose administration and snapshot loads share the
/// deployment `[kms]` facade `kms`, the shape a restarted or additional
/// process has when it boots with the same `[kms]` configuration.
///
/// # Panics
///
/// Panics when the replica's application state cannot be built on `fixture`.
async fn managed_replica(
    fixture: &PgFixture,
    kms: Option<Arc<wyrd_kms::WyrdKms>>,
    dispatch: Arc<dyn ProviderDispatch>,
) -> AppState {
    let state = test_state(fixture).await;
    let state = state.with_owners_for_test(|owners| owners.auth.kms = kms.clone());
    serving(state.with_owners_for_test(|owners| {
        owners.gateway = crate::components::gateway::Gateway::new(
            crate::config::GatewayConfig {
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                ..crate::config::GatewayConfig::default()
            },
            GatewayEngine::new(
                CredentialResolver::default(),
                DeploymentHealth::default(),
                dispatch,
            ),
            kms,
        );
    }))
    .await
}

/// Reads `tenant`'s stored `managed` envelope through that tenant's own
/// row-level-secured connection.
///
/// # Panics
///
/// Panics when the tenant connection, the row query, or its commit fails.
async fn managed_envelope(fixture: &PgFixture, tenant: DataTenantId) -> Vec<u8> {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let sealed = sqlx::query_scalar::<_, Vec<u8>>(
        "SELECT secret_ciphertext FROM wyrd.gateway_provider_credentials WHERE name = 'managed'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("managed envelope");
    conn.commit().await.expect("read commits");
    sealed
}

/// Overwrites `tenant`'s stored `managed` envelope with `sealed` through that
/// tenant's own connection, as a database-level copy attack would.
///
/// # Panics
///
/// Panics when the tenant connection, the update, or its commit fails, or
/// when no `managed` row exists.
async fn replace_managed_envelope(fixture: &PgFixture, tenant: DataTenantId, sealed: &[u8]) {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let updated = sqlx::query(
        "UPDATE wyrd.gateway_provider_credentials SET secret_ciphertext = $1 \
         WHERE name = 'managed'",
    )
    .bind(sealed)
    .execute(&mut **conn.transaction())
    .await
    .expect("envelope replaced");
    assert_eq!(updated.rows_affected(), 1, "the managed row exists");
    conn.commit().await.expect("replace commits");
}

/// Submits `secret` as `tenant`'s managed credential and points the only
/// deployment of `dep-a/a` at it with bearer authentication.
///
/// # Panics
///
/// Panics when a fixture identifier is invalid, when a fixture body does not
/// decode, or when the credential, deployment, or governance write fails.
async fn configure_managed(state: &AppState, tenant: DataTenantId, secret: &str) {
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(state);
    gateway
        .put_credential(
            &admin,
            &ProviderCredentialName::new("managed").expect("credential name"),
            serde_json::from_value(json!({
                "name": "managed",
                "provider": "acme",
                "source": {"managed_secret": {"secret": secret}},
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("managed submission stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("dep-a").expect("deployment name"),
            serde_json::from_value(json!({
                "name": "dep-a",
                "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
                "auth": {"bearer": {"credential": "managed"}},
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    gateway
        .put_governance(
            &admin,
            serde_json::from_value(json!({
                "limits": [], "budgets": [], "pricing": [],
                "unknown_cost": "allow_unpriced",
            }))
            .expect("governance decodes"),
        )
        .await
        .expect("governance stores");
}

/// Invokes `dep-a/a` in `tenant` as a narrowly scoped caller.
///
/// # Errors
/// Forwards every [`GatewayInvocation::invoke`] failure unchanged — the
/// permission denial, the redacted credential-unavailable class, and each
/// dispatch error — so a caller can assert on the exact refusal.
async fn invoke_managed(
    state: &AppState,
    tenant: DataTenantId,
) -> Result<GatewayCallResponse, WyrdError> {
    GatewayInvocation::new(state)
        .invoke(
            &invoker(tenant, 7, [model_access("dep-a/a")]),
            request("dep-a/a", None, Duration::from_secs(10)),
        )
        .await
}

/// Asserts that invoking `dep-a/a` in `tenant` on `state` is refused with the
/// stable, redacted upstream-unavailable error.
///
/// # Panics
///
/// Panics when the call succeeds or fails with any other error.
async fn assert_refused(state: &AppState, tenant: DataTenantId, reason: &str) {
    let refused = invoke_managed(state, tenant)
        .await
        .expect_err("key authority is unusable");
    assert!(
        matches!(refused, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{reason}: {refused:?}"
    );
}

/// Managed credentials are sealed through the deployment `[kms]` and stay
/// tenant-bound: two tenants send their own key upstream, a restarted replica
/// with the same key keeps resolving, a routine maintenance pass moves every
/// envelope onto a rotated active key, and an envelope copied into another
/// tenant's row, a keyless deployment, a key retired before rewrap, or a
/// revoked credential all fail with the stable 503-class error before any
/// dispatch.
///
/// # Panics
///
/// Panics when a tenant's own key does not reach dispatch, when the rewrap
/// leaves an envelope on the old key, when a refusal dispatches, or when a
/// refusal is not the redacted upstream-unavailable error.
#[tokio::test]
async fn gateway_managed_credentials_resolve_per_tenant_across_restart_and_rotation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let first = fixture.data_tenant_id();
    let second = fixture
        .seed_additional_tenant("gateway-managed-second")
        .await
        .expect("second tenant");
    let tenants = [first, second];
    let dispatch = RecordingKeys::shared();

    let state = managed_replica(&fixture, Some(seeded_kms(1, &[])), dispatch.clone()).await;
    configure_managed(&state, first, "sk-first-tenant").await;
    configure_managed(&state, second, "sk-second-tenant").await;
    for tenant in tenants {
        invoke_managed(&state, tenant).await.expect("invoke");
    }
    assert_eq!(
        dispatch.seen(),
        vec!["sk-first-tenant".to_owned(), "sk-second-tenant".to_owned()],
        "each tenant's own key, and only it, reaches dispatch"
    );

    // A restarted replica booting with the same `[kms]` key resolves
    // committed values.
    let restarted = managed_replica(&fixture, Some(seeded_kms(1, &[])), dispatch.clone()).await;
    warm(&restarted, [first, second]).await;
    invoke_managed(&restarted, first).await.expect("restart");
    assert_eq!(dispatch.seen().len(), 3);

    // Rotation follows the deployment procedure: the new active key with the
    // old one retained still resolves, while a replica holding only the new
    // key refuses until a routine maintenance pass has rewrapped every
    // envelope.
    let rotation = seeded_kms(2, &[1]);
    let rotated = managed_replica(&fixture, Some(Arc::clone(&rotation)), dispatch.clone()).await;
    warm(&rotated, [first, second]).await;
    invoke_managed(&rotated, first).await.expect("retained key");
    let retired = managed_replica(&fixture, Some(seeded_kms(2, &[])), dispatch.clone()).await;
    warm(&retired, [first, second]).await;
    assert_refused(&retired, first, "the old key was retired before rewrap").await;
    assert_eq!(dispatch.seen().len(), 4, "the refusal did not dispatch");

    let committed = managed_envelope(&fixture, first).await;
    let report = crate::components::platform::stored_secrets::StoredSecretMaintenance::new(
        fixture.operator_pool().clone(),
        Some(Arc::clone(&rotation)),
    )
    .run(
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Routine,
        None,
        Duration::from_secs(30),
    )
    .await
    .expect("routine pass");
    assert_eq!((report.changed, report.remaining), (2, 0), "{report:?}");
    assert_ne!(
        managed_envelope(&fixture, first).await,
        committed,
        "the rewrap rewrapped the stored envelope"
    );
    // A replica booting with only the new key after the rewrap opens every
    // envelope. It is a fresh process, as in the rollout.
    let rewrapped = managed_replica(&fixture, Some(seeded_kms(2, &[])), dispatch.clone()).await;
    warm(&rewrapped, [first, second]).await;
    for tenant in tenants {
        invoke_managed(&rewrapped, tenant)
            .await
            .expect("a rewrapped envelope opens under the new key alone");
    }
    assert_eq!(
        dispatch.seen()[3..],
        ["sk-first-tenant", "sk-first-tenant", "sk-second-tenant"]
    );

    // Every tenant shares the deployment `[kms]`, yet an envelope copied into
    // another tenant's row never opens there, and a keyless deployment opens
    // nothing.
    let dispatched = dispatch.seen().len();
    let foreign = managed_envelope(&fixture, second).await;
    let snapshot = served(&rewrapped, first);
    replace_managed_envelope(&fixture, first, &foreign).await;
    reloaded(&rewrapped, first, |current| {
        !Arc::ptr_eq(current, &snapshot)
    })
    .await;
    assert_refused(&rewrapped, first, "another tenant's envelope opened").await;
    let unconfigured = managed_replica(&fixture, None, dispatch.clone()).await;
    warm(&unconfigured, [first, second]).await;
    assert_refused(
        &unconfigured,
        second,
        "a keyless deployment opened a secret",
    )
    .await;
    assert_eq!(
        dispatch.seen().len(),
        dispatched,
        "no refusal reached the provider"
    );
    invoke_managed(&rewrapped, second)
        .await
        .expect("the copied-from tenant still resolves its own key");

    // Revocation is equally terminal for a managed credential once another
    // replica's background reload replaces the snapshot it serves.
    let served = served(&rewrapped, second);
    GatewayAdministration::new(&state)
        .revoke_credential(
            &admin(second),
            &ProviderCredentialName::new("managed").expect("credential name"),
        )
        .await
        .expect("revoke");
    reloaded(&rewrapped, second, |current| !Arc::ptr_eq(current, &served)).await;
    assert_refused(&rewrapped, second, "a revoked credential resolved").await;
    assert_eq!(
        dispatch.seen().len(),
        dispatched + 1,
        "no refusal reached the provider"
    );
    drain_gateway(&state).await;
    drain_gateway(&restarted).await;
    drain_gateway(&rotated).await;
    drain_gateway(&retired).await;
    drain_gateway(&rewrapped).await;
    drain_gateway(&unconfigured).await;
}

/// Runs one `mode` maintenance pass on `state`, as its platform route does,
/// and asserts that `state` serves `tenant`'s moved credential when the pass
/// returns and calls it without opening the secret again.
///
/// # Panics
///
/// Panics when the pass does not move exactly the one credential, returns
/// before `state` reloads `tenant`, or a later call unwraps the secret.
async fn assert_pass_serves(
    state: &AppState,
    tenant: DataTenantId,
    mode: wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode,
    transit: &wyrd_testing::kms::TransitFixture,
) {
    let before = served(state, tenant);
    let report = crate::components::platform::stored_secrets::StoredSecretMaintenance::new(
        state.postgres.operator_pool().expect("operator pool"),
        state.auth.kms.clone(),
    )
    .run_serving(state, mode, None)
    .await
    .expect("pass runs");
    assert_eq!((report.changed, report.remaining), (1, 0), "{report:?}");
    assert!(
        !Arc::ptr_eq(&served(state, tenant), &before),
        "the {mode:?} pass returned before its own server served the moved envelope"
    );
    let unwraps = transit.requests("decrypt").await;
    invoke_managed(state, tenant).await.expect("invoke");
    assert_eq!(
        transit.requests("decrypt").await,
        unwraps,
        "a call reuses the prepared secret"
    );
}

/// The server that runs an explicit maintenance pass serves what it
/// committed: once a routine pass, and later a recovery pass into a fresh
/// key, returns, that replica's Gateway already serves a snapshot loaded from
/// the moved envelope, with no restart, renewal, or wait on its background
/// reload (held back here by a slow key service), and the next call sends the
/// unchanged secret without opening it again.
///
/// # Panics
///
/// Panics when a pass returns before its own replica reloads, a call after it
/// unwraps the secret or sends another, or a pass moves the wrong count.
#[tokio::test]
async fn a_maintenance_pass_refreshes_the_gateway_that_ran_it() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let transit =
        wyrd_testing::kms::TransitFixture::start_delayed(Duration::from_millis(300)).await;
    let kms = |active: &str, retained: &[&str]| {
        Arc::new(wyrd_kms::WyrdKms::new(&transit.config(active, retained), false).expect("facade"))
    };
    let dispatch = RecordingKeys::shared();
    let writer = managed_replica(&fixture, Some(kms("k1", &[])), dispatch.clone()).await;
    configure_managed(&writer, tenant, "sk-maintained").await;

    let rotating = managed_replica(&fixture, Some(kms("k2", &["k1"])), dispatch.clone()).await;
    warm(&rotating, [tenant]).await;
    assert_pass_serves(
        &rotating,
        tenant,
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Routine,
        &transit,
    )
    .await;

    let recovering = managed_replica(&fixture, Some(kms("k3", &["k2"])), dispatch.clone()).await;
    warm(&recovering, [tenant]).await;
    assert_pass_serves(
        &recovering,
        tenant,
        wyrd_spec::security::stored_secret::StoredSecretMaintenanceMode::Recovery,
        &transit,
    )
    .await;

    assert_eq!(dispatch.seen(), ["sk-maintained", "sk-maintained"]);
    drain_gateway(&writer).await;
    drain_gateway(&rotating).await;
    drain_gateway(&recovering).await;
}

/// Public handler and internal seam share one pipeline: the requested model
/// is authorized and audited before dispatch, an unauthorized fallback is
/// skipped and audited, fallback preserves requested and resolved identity,
/// and billed failed and successful attempts are priced on the captured row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_invocation_authorizes_each_model_and_accounts_attempts() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let scribe = Arc::new(RecordingScribe::default());
    let state = scribe.record(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    capture_metadata(&state, tenant).await;
    let invocation = GatewayInvocation::new(&state);
    let decision = |outcome: &str| ("gateway.invoke".to_owned(), outcome.to_owned());
    // Setup's policy write is another request on another outbox lane, so only
    // invoke decisions, each drained before the next request, have an order.
    let invokes = || {
        audit_decisions(&scribe, tenant)
            .into_iter()
            .filter(|(operation, _)| operation == "gateway.invoke")
            .collect::<Vec<_>>()
    };

    let refused = super::routes::chat_completions(
        State(state.clone()),
        Ok(invoker(tenant, 1, [])),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(
            json!({"model": "dep-a/a", "max_tokens": 10, "messages": []}),
        )),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(refused).await["error"]["type"],
        "permission_error",
        "public refusals use the OpenAI error envelope"
    );
    assert!(dispatch.seen().is_empty(), "a denial never dispatches");
    drain_gateway(&state).await;
    assert_eq!(invokes(), [decision("denied")]);

    dispatch.push(Step::Return(failed(1000, 0)));
    let narrow = invoker(tenant, 1, [model_access("dep-a/a")]);
    let error = invocation
        .invoke(&narrow, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect_err("the only authorized candidate fails");
    assert!(
        matches!(error, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{error:?}"
    );
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "unauthorized dep-b/b is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        invokes(),
        [decision("denied"), decision("allowed"), decision("denied")]
    );

    dispatch.push(Step::Return(failed(1000, 0)));
    dispatch.push(Step::Return(completed(100, 50)));
    let broad = invoker(tenant, 1, [open_access()]);
    // A fresh replica attempts dep-a again before falling back.
    let fresh = scribe.record(replica(&fixture, dispatch.clone()).await);
    warm(&fresh, [tenant]).await;
    let response = GatewayInvocation::new(&fresh)
        .invoke(
            &broad,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
        )
        .await
        .expect("fallback completes");
    assert_eq!(
        (response.requested, response.resolved),
        (model("dep-a/a"), model("dep-b/b"))
    );
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a", "dep-b"]);
    drain_gateway(&fresh).await;
    let row = captured(&scribe, response.call_id);
    assert_eq!(
        (&row["outcome"], &row["attempt_count"]),
        (&json!("succeeded"), &json!(2)),
        "{row}"
    );
    assert_cost(&row_cost(&row), "0.0026");
    assert_eq!(
        row["pricing_versions"],
        json!(["a-v1", "b-v1"]),
        "both billed attempts are priced: {row}"
    );

    dispatch.push(Step::Return(completed(10, 5)));
    let public = super::routes::chat_completions(
        State(state.clone()),
        Ok(broad),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(
            json!({"model": "dep-a/a", "max_tokens": 10, "messages": []}),
        )),
    )
    .await;
    assert_eq!(public.status(), StatusCode::OK);
    assert_eq!(body_json(public).await, json!({"id": "chatcmpl-test"}));
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        4,
        "internal and public calls, and the authenticated refusal, share one accounting"
    );
}

/// A price change appends a version that values only calls admitted after
/// it: a call admitted before, and still in flight when the change commits,
/// keeps its original price version and cost.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn a_price_change_values_only_calls_admitted_after_it() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let scribe = Arc::new(RecordingScribe::default());
    let state = scribe.record(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    capture_metadata(&state, tenant).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let invocation = GatewayInvocation::new(&state);
    let write: GatewayPriceVersionWrite = serde_json::from_value(json!({
        "model": model("dep-a/a"), "currency": "USD",
        "effective_at": Utc::now() - TimeDelta::seconds(1),
        "rates": [
            {"dimension": "input_tokens", "unit": "1m_tokens", "price": "4"},
            {"dimension": "output_tokens", "unit": "1m_tokens", "price": "16"},
        ],
    }))
    .expect("price decodes");

    dispatch.push(Step::Park(completed(100, 50)));
    let early = invocation.invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)));
    let change = async {
        dispatch.entered.notified().await;
        let entry = GatewayAdministration::new(&state)
            .add_price(&admin(tenant), write)
            .await
            .expect("price adds");
        warm(&state, [tenant]).await;
        dispatch.push(Step::Return(completed(100, 50)));
        let late = invocation
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)))
            .await
            .expect("later call completes");
        dispatch.release.notify_one();
        (entry, late)
    };
    let (early, (entry, late)) = tokio::join!(early, change);
    let early = early.expect("earlier call completes");
    drain_gateway(&state).await;

    let before = captured(&scribe, early.call_id);
    assert_eq!(before["pricing_versions"], json!(["a-v1"]), "{before}");
    assert_cost(&row_cost(&before), "0.0006");
    let after = captured(&scribe, late.call_id);
    assert_eq!(after["pricing_versions"], json!([entry.version]), "{after}");
    assert_cost(&row_cost(&after), "0.0012");
}

/// A tenant ingress budget, with `on_exhaustion`, of 10 bytes, exhausted by
/// 10 published measured bytes.
async fn exhaust_ingress(fixture: &PgFixture, state: &AppState, on_exhaustion: &str) {
    let rules = json!({ "bifrost_ingress": {
        "period": "calendar_day_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
    } });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            fixture.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}

/// An exhausted tenant ingress `reject` budget refuses a new standalone call
/// with the typed budget refusal before any candidate, fallback included,
/// dispatches, while a call admitted earlier completes and settles and a
/// nested call of already admitted verification work still runs; an
/// exhausted `allow_and_report` budget admits a new call.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn exhausted_resource_budget_refuses_new_calls_before_dispatch() {
    use wyrd_runtime::resources::Workload;

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    dispatch.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), call());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered.notified().await;
    exhaust_ingress(&fixture, &state, "reject").await;

    dispatch.push(Step::Return(failed(1, 1)));
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a new call is refused");
    let WyrdError::ResourceBudgetExceeded { details, .. } = &refused else {
        panic!("a budget refusal, got {refused:?}");
    };
    assert_eq!(details["violations"][0]["resource"], "bifrost_ingress");
    assert_eq!(dispatch.seen(), ["dep-a"], "no candidate dispatched");

    dispatch.release.notify_one();
    parked
        .await
        .expect("parked task joins")
        .expect("the admitted call completes");
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .nested(Workload::Verification)
        .invoke(&caller, call())
        .await
        .expect("dep-a's failure falls back to dep-b");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-a", "dep-b"],
        "admitted verification work still calls, fallback included"
    );
    drain_gateway(&state).await;

    exhaust_ingress(&fixture, &state, "allow_and_report").await;
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("a tracking budget admits");
    drain_gateway(&state).await;
}

/// Under the `Payload` capture policy a new call's record is Bifrost ingress
/// and its captured object a standalone object, so exhausted `reject` budgets
/// on both refuse it at admission naming both violations, before any
/// provider sees it; a call admitted before exhaustion still completes and
/// records both its call row and its captured object's inventory row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_budgets_refuse_new_capturing_calls_and_keep_admitted_captures() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let (state, scribe) = RecordingScribe::attach(state);
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    dispatch.push(Step::Park(media_completed(PAYLOAD_OBJECT_BYTES)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), call());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered.notified().await;
    let rules = json!({
        "bifrost_ingress": {"period": "calendar_day_utc", "bytes": 10, "on_exhaustion": "reject"},
        "object_storage": {"bytes": 10, "on_exhaustion": "reject"},
    });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            tenant,
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;

    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a new capturing call is refused");
    let WyrdError::ResourceBudgetExceeded { details, .. } = &refused else {
        panic!("a budget refusal, got {refused:?}");
    };
    let resources: Vec<_> = details["violations"]
        .as_array()
        .expect("violations")
        .iter()
        .map(|violation| violation["resource"].clone())
        .collect();
    assert_eq!(
        resources,
        [json!("bifrost_ingress"), json!("object_storage")]
    );
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "the refused call dispatched nothing"
    );

    dispatch.release.notify_one();
    let admitted = parked
        .await
        .expect("parked task joins")
        .expect("the admitted call completes");
    drain_gateway(&state).await;
    captured(&scribe, admitted.call_id);
    let inventory = scribe
        .received()
        .iter()
        .filter(|frame| frame.table == crate::scribe_outbox::ScribeTable::Objects.fqn())
        .count();
    assert_eq!(
        inventory, 1,
        "the admitted call's captured object is inventoried"
    );
}

/// Two replicas share limits and budgets once their usage synchronizes: a
/// parked call's concurrency and reservation on one replica, persisted in the
/// background, refuse admission on the other before any dispatch, settlement
/// releases the unused reservation, and an unbounded call is rejected where a
/// budget applies.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_admission_shares_limits_and_budgets_once_synchronized() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, second) = (Scripted::shared(), Scripted::shared());
    let a = replica(&fixture, first.clone()).await;
    let b = replica(&fixture, second.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Principal {
            principal_id: principal(1),
        },
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes");
    configure(
        &a,
        tenant,
        json!([limit]),
        daily_budget("0.02"),
        "allow_unpriced",
    )
    .await;
    let held = invoker(tenant, 1, [open_access()]);
    let other = invoker(tenant, 2, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    first.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (a, held, request) = (a.clone(), held.clone(), bounded());
        async move { GatewayInvocation::new(&a).invoke(&held, request).await }
    });
    first.entered.notified().await;
    sync(&a, tenant).await;
    GatewayAdministration::new(&b).warm(tenant).await;

    let on_b = GatewayInvocation::new(&b);
    match on_b.invoke(&held, bounded()).await {
        Err(WyrdError::GatewayLimitExceeded { details, .. }) => {
            let retry = details["retry_after_seconds"]
                .as_i64()
                .expect("retry after");
            assert!((1..=60).contains(&retry), "{details}");
        }
        other => panic!("expected the lease on replica A to refuse replica B: {other:?}"),
    }
    let over = on_b
        .invoke(&other, bounded())
        .await
        .expect_err("reservation spans replicas");
    assert!(
        matches!(over, WyrdError::GatewayBudgetExceeded { .. }),
        "{over:?}"
    );
    let unbounded = on_b
        .invoke(&other, request("dep-a/a", None, Duration::from_secs(30)))
        .await
        .expect_err("a budget requires a cost bound");
    assert!(
        matches!(unbounded, WyrdError::GatewayCostUnbounded { .. }),
        "{unbounded:?}"
    );
    assert!(
        second.seen().is_empty(),
        "refused admissions never dispatch"
    );

    first.release.notify_one();
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&a).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0006").expect("cost"),
        "settlement replaces the hold with the actual cost"
    );

    second.push(Step::Return(completed(100, 50)));
    second.push(Step::Return(completed(100, 50)));
    sync(&b, tenant).await;
    on_b.invoke(&other, bounded())
        .await
        .expect("settlement frees the budget");
    drain_gateway(&b).await;
    on_b.invoke(&held, bounded())
        .await
        .expect("accounting releases the lease");
    assert_eq!(second.seen(), ["dep-a", "dep-a"]);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
}

/// Admission never assumes an unloaded tenant is unlimited and never
/// refuses it for being unloaded: a replica started after configuration
/// reads the tenant's snapshot and usage through on its first call and
/// admits it without a retry; a restarted replica sees a running call's
/// committed concurrency; and a policy change another replica writes
/// applies once its notification reloads the snapshot.
///
/// # Panics
///
/// Panics when the fixture or a call fails, a cold call is refused or
/// dispatches more than once, or a limit applies differently.
#[tokio::test]
async fn usage_cache_bounds_staleness_restarts_and_policy_changes() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, cold_dispatch) = (Scripted::shared(), Scripted::shared());
    let a = replica(&fixture, first.clone()).await;
    let concurrency = |calls: u64| {
        json!([serde_json::to_value(GatewayLimit {
            subject: GatewayLimitSubject::Tenant,
            target: GatewayPolicyTarget::All,
            requests_per_minute: None,
            tokens_per_minute: None,
            concurrent_calls: NonZeroU64::new(calls),
        })
        .expect("limit encodes")])
    };
    configure(&a, tenant, concurrency(1), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));

    let cold = replica(&fixture, cold_dispatch.clone()).await;
    cold_dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&cold)
        .invoke(&caller, call())
        .await
        .expect("an unloaded tenant's first call reads through and is admitted");
    assert_eq!(
        cold_dispatch.seen(),
        ["dep-a"],
        "only the admitted call dispatched"
    );
    drain_gateway(&cold).await;

    first.push(Step::Park(completed(10, 5)));
    let parked = tokio::spawn({
        let (a, caller, request) = (a.clone(), caller.clone(), call());
        async move { GatewayInvocation::new(&a).invoke(&caller, request).await }
    });
    first.entered.notified().await;
    sync(&a, tenant).await;
    let dispatch = Scripted::shared();
    let restarted = replica(&fixture, dispatch.clone()).await;
    warm(&restarted, [tenant]).await;
    let over = GatewayInvocation::new(&restarted)
        .invoke(&caller, call())
        .await
        .expect_err("the running call holds the limit");
    assert!(
        matches!(over, WyrdError::GatewayLimitExceeded { .. }),
        "{over:?}"
    );

    configure(&a, tenant, concurrency(2), json!([]), "allow_unpriced").await;
    reloaded(&restarted, tenant, |snapshot| {
        snapshot.governance.limits.len() == 1
            && snapshot.governance.limits[0].concurrent_calls == NonZeroU64::new(2)
    })
    .await;
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&restarted)
        .invoke(&caller, call())
        .await
        .expect("the raised limit admits beside the running call");

    first.release.notify_one();
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&a).await;
    drain_gateway(&restarted).await;
}

/// A warm tenant whose covering limit cannot be checked because its shared
/// usage cannot be read is refused with the retryable 503 before dispatch,
/// and the refusal is still recorded as one refused metadata row with the
/// stable code and no attempts under the metadata policy, which captures no
/// payload; once storage recovers the next call reads through and runs.
///
/// The unreadable usage is a replica whose snapshot was reloaded directly,
/// without the usage synchronization `warm` also runs, while the shared
/// window table is renamed away.
///
/// # Panics
/// Panics when the fixture or a call fails, the refused call dispatches, or
/// the refusal is not recorded exactly once.
#[tokio::test]
async fn warm_unhealthy_policy_refusal_is_recorded() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let limit = json!([serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes")]);
    let setup = replica(&fixture, Scripted::shared()).await;
    configure(&setup, tenant, limit, json!([]), "allow_unpriced").await;
    capture_metadata(&setup, tenant).await;
    drain_gateway(&setup).await;

    let (dispatch, scribe) = (Scripted::shared(), Arc::new(RecordingScribe::default()));
    let state = scribe.record(replica(&fixture, dispatch.clone()).await);
    let snapshots = state.gateway.snapshots();
    while !snapshots
        .reload(state.postgres.wyrd(), state.gateway.config(), tenant)
        .await
        .expect("snapshot loads")
    {}
    assert!(snapshots.cached(tenant).is_some(), "the snapshot is warm");
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));
    let superuser = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let superuser = superuser.clone();
        async move {
            sqlx::query(sql)
                .execute(&superuser)
                .await
                .expect("usage window table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_usage_windows RENAME TO gateway_usage_windows_hidden").await;
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("unreadable usage refuses the covered call");
    assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
    assert!(
        dispatch.seen().is_empty(),
        "a refused call never dispatches"
    );

    rename("ALTER TABLE wyrd.gateway_usage_windows_hidden RENAME TO gateway_usage_windows").await;
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("recovered storage admits the next call");
    assert_eq!(
        dispatch.seen(),
        ["dep-a"],
        "only the admitted call dispatched"
    );
    drain_gateway(&state).await;

    let rows = scribe.calls();
    let first = rows.first().cloned().map(Value::Object).expect("a row");
    assert_eq!(first["refused"], json!(true), "{first}");
    assert_eq!(first["outcome"], json!("failed"), "{first}");
    assert_eq!(
        first["error_code"],
        json!("WYRD_SERVER_503_SERVICE_UNAVAILABLE"),
        "{first}"
    );
    assert_eq!(first["attempt_count"], json!(0), "{first}");
    assert!(
        first["payload_object_refs"].is_null() || first["payload_object_refs"] == json!([]),
        "a refusal carries no payload: {first}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row["refused"] == json!(false))
            .count(),
        1,
        "the recovered call is recorded as executed: {rows:?}"
    );
}

/// A snapshot reload that fails on storage stops serving the stale policy
/// with the retryable 503 before any dispatch, and background retry installs
/// the committed configuration once storage recovers, with no further edit.
///
/// The failure is the pricing table disappearing from the snapshot query
/// while another server's change notification arrives; renaming it back
/// sends no notification.
///
/// # Panics
/// Panics when the fixture or a call fails, the stale policy keeps serving,
/// a refused call dispatches, or the snapshot does not recover.
#[tokio::test]
async fn snapshot_reload_recovers_from_a_transient_load_failure() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", None, Duration::from_secs(30));
    let snapshots = state.gateway.snapshots();
    assert!(
        snapshots.cached(tenant).is_some(),
        "configured tenant serves"
    );

    let admin = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query(sql)
                .execute(&admin)
                .await
                .expect("pricing table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_model_pricing RENAME TO gateway_model_pricing_hidden").await;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(super::snapshots::SNAPSHOT_CHANNEL)
        .bind(tenant.as_uuid().to_string())
        .execute(&admin)
        .await
        .expect("change notifies");
    tokio::time::timeout(Duration::from_secs(10), async {
        while snapshots.cached(tenant).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a failed reload stops serving the stale snapshot");
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect_err("a tenant without a usable snapshot is refused");
    assert_eq!(refused.code(), "WYRD_SERVER_503_SERVICE_UNAVAILABLE");
    assert!(
        dispatch.seen().is_empty(),
        "a refused call never dispatches"
    );

    rename("ALTER TABLE wyrd.gateway_model_pricing_hidden RENAME TO gateway_model_pricing").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while snapshots.cached(tenant).is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("background retry reloads once storage recovers");
    dispatch.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("the recovered snapshot admits");
    assert_eq!(dispatch.seen(), ["dep-a"]);
    drain_gateway(&state).await;
}

/// Shutdown drain retries usage a failed write left unpersisted: a write
/// that fails while storage recovers before the deadline commits each
/// server's usage once and reports a clean drain, and one that keeps
/// failing returns at its deadline reporting an incomplete drain.
///
/// Each replica's background work stops first, as in server shutdown, so
/// only drain writes. Storage fails by the usage window table disappearing.
///
/// # Panics
/// Panics when the fixture or a call fails, drain misreports, overruns its
/// deadline, or a server's usage is persisted other than once.
#[tokio::test]
async fn gateway_drain_retries_usage_writes_until_commit_or_deadline() {
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    let failures = || {
        traces
            .text()
            .matches("gateway usage synchronization failed")
            .count()
    };
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let limits = json!([serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: NonZeroU64::new(100),
        tokens_per_minute: None,
        concurrent_calls: None,
    })
    .expect("limit encodes")]);
    let (recovering, lost) = (Scripted::shared(), Scripted::shared());
    let recovering_state = replica(&fixture, recovering.clone()).await;
    let lost_state = replica(&fixture, lost.clone()).await;
    configure(
        &recovering_state,
        tenant,
        limits,
        json!([]),
        "allow_unpriced",
    )
    .await;
    warm(&lost_state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    for (state, dispatch) in [(&recovering_state, &recovering), (&lost_state, &lost)] {
        dispatch.push(Step::Return(completed(10, 5)));
        GatewayInvocation::new(state)
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)))
            .await
            .expect("the call is admitted");
        state.shutdown_token.cancel();
    }

    let admin = fixture.superuser_pool().expect("superuser pool");
    let rename = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query(sql)
                .execute(&admin)
                .await
                .expect("usage window table renames");
        }
    };
    rename("ALTER TABLE wyrd.gateway_usage_windows RENAME TO gateway_usage_windows_hidden").await;

    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_millis(500);
    assert!(
        !lost_state
            .gateway
            .drain(lost_state.postgres.wyrd(), deadline)
            .await,
        "usage still unpersisted at the deadline is an incomplete drain"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "drain returns at its deadline"
    );

    let before = failures();
    let restore = async {
        while failures() == before {
            tokio::task::yield_now().await;
        }
        rename("ALTER TABLE wyrd.gateway_usage_windows_hidden RENAME TO gateway_usage_windows")
            .await;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (drained, ()) = tokio::join!(
        recovering_state
            .gateway
            .drain(recovering_state.postgres.wyrd(), deadline),
        restore,
    );
    assert!(drained, "a write that recovers before the deadline drains");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let requests: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(requests), 0)::bigint FROM wyrd.gateway_usage_windows",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("window requests read");
    conn.commit().await.expect("window read commits");
    assert_eq!(
        requests, 1,
        "the recovered server's call is persisted once and the lost one never"
    );
}

/// Another server's committed spend keeps counting after that server
/// stops, and a deadline-exceeded call captures unknown usage and cost and
/// keeps its full reserved cost.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_ledger_settles_unknown_cost_at_reservation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), daily_budget("0.01"), "reject").await;
    capture_metadata(&state, tenant).await;
    let day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc();
    seed_spend(&fixture, tenant, day, day + TimeDelta::days(1), "0.005").await;

    dispatch.push(Step::Hang);
    let error = GatewayInvocation::new(&state)
        .invoke(
            &invoker(tenant, 1, [open_access()]),
            request("dep-a/a", Some((100, 100)), Duration::from_millis(300)),
        )
        .await
        .expect_err("the attempt outlives the deadline");
    let WyrdError::GatewayDeadlineExceeded { details, .. } = &error else {
        panic!("expected deadline exceeded: {error:?}");
    };
    let call_id: GatewayCallId =
        serde_json::from_value(details["call_id"].clone()).expect("call id detail");

    drain_gateway(&state).await;
    let row = captured(&scribe, call_id);
    assert_eq!(row["outcome"], "timed_out", "{row}");
    assert!(
        row.get("usage").is_none() && row.get("cost").is_none(),
        "{row}"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.007").expect("cost"),
        "the stopped server's spend plus the full 0.002 hold"
    );
}

/// A reservation covers every billable `(candidate, deployment)` attempt, a
/// longer period's spend sharing the day's start never counts against the
/// day budget, and a call that bills nothing releases its whole reservation.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_budget_reservations_cover_attempts_in_exact_periods() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), daily_budget("0.03"), "reject").await;
    let day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc();
    seed_spend(&fixture, tenant, day, day + TimeDelta::days(31), "0.025").await;
    warm(&state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(1000, 500)));
    GatewayInvocation::new(&state)
        .invoke(&caller, bounded())
        .await
        .expect("the day budget ignores the longer period's spend");
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.012").expect("cost"),
        "both billable attempts are charged"
    );

    // A fresh replica attempts both deployments.
    let fresh = replica(&fixture, dispatch.clone()).await;
    warm(&fresh, [tenant]).await;
    dispatch.push(Step::Return(failed_before_dispatch()));
    dispatch.push(Step::Return(failed_before_dispatch()));
    let error = GatewayInvocation::new(&fresh)
        .invoke(&caller, bounded())
        .await
        .expect_err("no attempt reaches a provider");
    assert!(
        matches!(error, WyrdError::GatewayUpstreamUnavailable { .. }),
        "{error:?}"
    );
    drain_gateway(&fresh).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.012").expect("cost"),
        "an unbilled call releases its whole reservation"
    );
    drain_gateway(&state).await;
}

/// Each `(subject, target)` budget's committed spend of today's day
/// periods, summed over servers, as `(subject, target, spend)` JSON text
/// triples sorted bytewise.
///
/// # Panics
/// Panics when the tenant connection, read, or commit fails.
async fn day_spend_by_budget(
    fixture: &PgFixture,
    tenant: DataTenantId,
) -> Vec<(String, String, String)> {
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let mut rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT subject::text, target::text, SUM(spend)::text FROM wyrd.gateway_usage_spend \
         WHERE period_end - period_start = interval '1 day' GROUP BY subject, target",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("spend reads");
    conn.commit().await.expect("spend read commits");
    rows.sort();
    rows
}

/// Budgets with Tenant, Principal, and Role subjects over All, Deployment,
/// and Model targets each charge the actual provider attempts their target
/// covers, through in-memory reservation and settlement with no SQL on the
/// warm path:
///
/// 1. a billed failure on the requested deployment and its fallback's
///    completion charge the deployment and model budgets one attempt each,
///    and the tenant-wide budget their sum once;
/// 2. a report-only budget past its amount admits, while an exhausted
///    rejecting deployment budget removes only the candidate it covers, so
///    the call falls back before dispatch and the rejecting budget is not
///    charged;
/// 3. an unbounded call drops the candidate a rejecting budget covers, is
///    admitted where only report-only budgets apply, and its known actual
///    cost is still charged.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn gateway_budgets_charge_actual_attempts_by_target_and_action() {
    let capture = wyrd_testing::StatementCapture::installed(&["gateway_cache"]);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let caller_id = principal(1);
    configure(
        &state,
        tenant,
        json!([]),
        json!([
            {"subject": "tenant", "target": "all", "period": "calendar_day_utc",
             "amount": "0.001", "currency": "USD"},
            {"subject": {"principal": {"principal_id": caller_id}},
             "target": {"deployment": {"deployment": "dep-a"}},
             "period": "calendar_day_utc", "amount": "0.008", "currency": "USD",
             "on_exhaustion": "reject"},
            {"subject": {"role": {"role_name": "ops"}},
             "target": {"model": {"model": model("dep-b/b")}},
             "period": "calendar_day_utc", "amount": "1", "currency": "USD",
             "on_exhaustion": "allow_and_report"},
        ]),
        "allow_unpriced",
    )
    .await;
    warm(&state, [tenant]).await;
    let mut caller = invoker(tenant, 1, [open_access()]);
    caller
        .principal
        .roles
        .push(wyrd_runtime::RoleRef::new("ops").expect("role name"));
    let invocation = GatewayInvocation::new(&state);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));
    let expect = |all: &str, deployment: &str, model: &str| {
        let caller_id = caller_id.as_uuid();
        let mut rows = vec![
            (
                "\"tenant\"".to_owned(),
                "\"all\"".to_owned(),
                all.to_owned(),
            ),
            (
                format!("{{\"principal\": {{\"principal_id\": \"{caller_id}\"}}}}"),
                "{\"deployment\": {\"deployment\": \"dep-a\"}}".to_owned(),
                deployment.to_owned(),
            ),
            (
                "{\"role\": {\"role_name\": \"ops\"}}".to_owned(),
                "{\"model\": {\"model\": {\"model\": \"b\", \"deployment\": \"dep-b\"}}}"
                    .to_owned(),
                model.to_owned(),
            ),
        ];
        rows.sort();
        rows
    };
    let span = || tracing::info_span!("gateway_cache_budgets");

    // Each bounded attempt costs 1000 * 2 / 1M + 500 * 8 / 1M = 0.006.
    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(1000, 500)));
    capture.take();
    invocation
        .invoke(&caller, bounded())
        .instrument(span())
        .await
        .expect("a report-only budget past its amount admits");
    assert_eq!(capture.take(), Vec::new(), "warm budgets issue no SQL");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-b"]);
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.012", "0.006", "0.006"),
        "each attempt charges the budgets its actual deployment and model match"
    );

    // dep-a's budget holds 0.006 of 0.008: another 0.006 cannot fit.
    dispatch.push(Step::Return(completed(100, 50)));
    capture.take();
    invocation
        .invoke(&caller, bounded())
        .instrument(span())
        .await
        .expect("the uncovered fallback is admitted");
    assert_eq!(capture.take(), Vec::new(), "warm budgets issue no SQL");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-b", "dep-b"],
        "the exhausted rejecting budget's candidate is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.0126", "0.006", "0.0066"),
        "the fallback's 0.0006 is charged where its target matches"
    );

    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("report-only budgets admit an unbounded call");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-b", "dep-b", "dep-b"],
        "a rejecting budget's unbounded candidate is never dispatched"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend_by_budget(&fixture, tenant).await,
        expect("0.0132", "0.006", "0.0072"),
        "a known actual cost is charged though it was unbounded at admission"
    );
}

/// Every Tenant, Principal, and Role subject budget over All, Deployment,
/// and Model targets charges exactly the attempts its target covers: a billed
/// failure on `dep-a/a` (0.006) and its `dep-b/b` fallback's completion
/// (0.0006) charge each All budget their sum, each `dep-a` Deployment budget
/// the first attempt, and each `dep-b/b` Model budget the second, while
/// budgets of another principal or role are not charged.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn gateway_budgets_charge_every_subject_and_target_combination() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let caller_id = principal(1);
    let subjects = [
        json!("tenant"),
        json!({"principal": {"principal_id": caller_id}}),
        json!({"role": {"role_name": "ops"}}),
    ];
    let targets = [
        (json!("all"), "0.0066"),
        (json!({"deployment": {"deployment": "dep-a"}}), "0.006"),
        (json!({"model": {"model": model("dep-b/b")}}), "0.0006"),
    ];
    let budget = |subject: &Value, target: &Value| {
        json!({"subject": subject, "target": target, "period": "calendar_day_utc",
            "amount": "1", "currency": "USD"})
    };
    let mut budgets: Vec<Value> = subjects
        .iter()
        .flat_map(|subject| targets.iter().map(|(target, _)| budget(subject, target)))
        .collect();
    budgets.push(budget(
        &json!({"principal": {"principal_id": principal(2)}}),
        &json!("all"),
    ));
    budgets.push(budget(
        &json!({"role": {"role_name": "other"}}),
        &json!("all"),
    ));
    configure(&state, tenant, json!([]), json!(budgets), "allow_unpriced").await;
    warm(&state, [tenant]).await;
    let mut caller = invoker(tenant, 1, [open_access()]);
    caller
        .principal
        .roles
        .push(wyrd_runtime::RoleRef::new("ops").expect("role name"));

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
        )
        .await
        .expect("the fallback answers");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-b"]);
    drain_gateway(&state).await;

    let mut expected: Vec<(Value, Value, GatewayCost)> = subjects
        .iter()
        .flat_map(|subject| {
            targets.iter().map(|(target, spend)| {
                (
                    subject.clone(),
                    target.clone(),
                    GatewayCost::parse(spend).expect("cost"),
                )
            })
        })
        .collect();
    let mut charged: Vec<(Value, Value, GatewayCost)> = day_spend_by_budget(&fixture, tenant)
        .await
        .into_iter()
        .map(|(subject, target, spend)| {
            (
                serde_json::from_str(&subject).expect("subject json"),
                serde_json::from_str(&target).expect("target json"),
                GatewayCost::parse(&spend).expect("spend decodes"),
            )
        })
        .collect();
    let order = |row: &(Value, Value, GatewayCost)| (row.0.to_string(), row.1.to_string());
    expected.sort_by_key(order);
    charged.sort_by_key(order);
    assert_eq!(
        charged, expected,
        "each applicable budget charges exactly the attempts its target covers"
    );
}

/// A report-only budget is charged only the known cost of the attempts its
/// target covers, so an unpriced attempt's cost stays unknown rather than
/// being spent as zero or as the bound of a candidate that never ran, and the
/// separately configured `reject` unknown-cost policy still refuses an
/// unpriced candidate where only report-only budgets apply.
///
/// # Panics
/// Panics when the Postgres fixture, a call, or an assertion fails.
#[tokio::test]
async fn report_only_budgets_leave_unpriced_cost_unknown() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    let report_only = json!([{"subject": "tenant", "target": "all",
        "period": "calendar_day_utc", "amount": "1", "currency": "USD"}]);
    configure(
        &state,
        tenant,
        json!([]),
        report_only.clone(),
        "allow_unpriced",
    )
    .await;
    capture_metadata(&state, tenant).await;
    warm(&state, [tenant]).await;
    let caller = invoker(tenant, 1, [open_access()]);
    // `dep-a/u` has no price; its `dep-b/b` fallback bounds at 0.006.
    let unpriced = || request("dep-a/u", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Return(completed(1000, 500)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("a report-only budget admits an unpriced call");
    assert_eq!(dispatch.seen(), ["dep-a"]);
    drain_gateway(&state).await;
    let row = scribe
        .calls()
        .last()
        .cloned()
        .expect("the call is recorded");
    assert_eq!(row["outcome"], "succeeded", "{row:?}");
    assert!(row.get("cost").is_none(), "its cost stays unknown: {row:?}");
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::zero(),
        "neither zero nor the fallback's bound is spent as its cost"
    );

    dispatch.push(Step::Return(failed(1000, 500)));
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("the priced fallback answers");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a", "dep-b"]);
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0006").expect("cost"),
        "only the priced fallback's known cost is spent"
    );

    configure(&state, tenant, json!([]), report_only, "reject").await;
    dispatch.push(Step::Return(completed(100, 50)));
    GatewayInvocation::new(&state)
        .invoke(&caller, unpriced())
        .await
        .expect("the priced fallback answers");
    assert_eq!(
        dispatch.seen(),
        ["dep-a", "dep-a", "dep-b", "dep-b"],
        "the unknown-cost policy drops the unpriced candidate before dispatch"
    );
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0012").expect("cost")
    );
}

/// A token limit holds the call's bounded token exposure at admission so a
/// concurrent call cannot oversubscribe it, rejects unbounded exposure, and
/// settles actual tokens into the admission window even after that minute.
/// Settlement prunes only windows older than the previous minute, so the
/// late call is admitted one minute back.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test]
async fn gateway_token_limits_hold_exposure_in_the_admission_window() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(3200),
        concurrent_calls: None,
    })
    .expect("limit encodes");
    configure(&state, tenant, json!([limit]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    // 1500 bounded tokens per attempt over two deployments hold 3000.
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    dispatch.push(Step::Park(completed(100, 50)));
    let parked = tokio::spawn({
        let (state, caller, request) = (state.clone(), caller.clone(), bounded());
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered.notified().await;
    sync(&state, tenant).await;
    assert_eq!(window_tokens(&fixture, tenant).await, 3000);
    let invocation = GatewayInvocation::new(&state);
    let held = invocation
        .invoke(&caller, bounded())
        .await
        .expect_err("the hold refuses a second exposure");
    assert!(
        matches!(held, WyrdError::GatewayLimitExceeded { .. }),
        "{held:?}"
    );
    let unbounded = invocation
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(30)))
        .await
        .expect_err("unbounded exposure cannot pass a token limit");
    assert!(
        matches!(unbounded, WyrdError::GatewayCostUnbounded { .. }),
        "{unbounded:?}"
    );
    dispatch.release.notify_one();
    parked
        .await
        .expect("parked task joins")
        .expect("parked call completes");
    drain_gateway(&state).await;
    assert_eq!(window_tokens(&fixture, tenant).await, 150);
    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&caller, bounded())
        .await
        .expect("settlement frees the unused hold");
    drain_gateway(&state).await;

    // Settle a call admitted a minute ago: its hold and actual tokens stay in
    // its own window, never the accounting minute.
    let snapshot = GatewayAdministration::new(&state)
        .snapshot(tenant)
        .await
        .expect("snapshot");
    let admitted_at = Utc::now() - TimeDelta::minutes(1);
    let usage_bound = [amount("input_tokens", 1000), amount("output_tokens", 500)];
    let call = LedgerCall {
        call_id: GatewayCallId::new_v7(),
        tenant,
        principal: &caller.principal,
        attribution: caller.attribution(),
        snapshot: &snapshot,
        catalog: None,
        usage_bound: Some(&usage_bound),
        pricing_context: wyrd_gateway::PricingContext::default(),
        admitted_at,
    };
    let mut plan = CallPlan::new(
        &snapshot,
        call.call_id,
        GatewayOperation::ChatCompletions,
        model("dep-a/a"),
        None,
    );
    let ledger = GatewayLedger::new(state.gateway.usage());
    let mut admission = ledger
        .admit(&call, &mut plan)
        .expect("past admission")
        .expect("the view is current");
    let execution = CallExecution {
        outcome: GatewayCallOutcome::Succeeded,
        response: None,
        resolved: Some(model("dep-a/a")),
        attempts: vec![AttemptRecord {
            ordinal: NonZeroU32::MIN,
            deployment: ProviderDeploymentName::new("dep-a").expect("name"),
            model: model("dep-a/a"),
            provider: "openai",
            outcome: GatewayCallOutcome::Succeeded,
            failure: None,
            billable: true,
            usage: usage(40, 2),
            started_at: Utc::now(),
            terminal_at: Utc::now(),
        }],
        refusal: None,
        capture: None,
        attempt_span: tracing::Span::none(),
        timing: ExecutionTiming::default(),
        credential_pending: false,
    };
    let mut accounted =
        Accounted::new(&call, &admission, &execution).expect("late accounting prices");
    GatewayLedger::settle(&mut admission, &mut accounted);
    sync(&state, tenant).await;
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let admitted_window: i64 = sqlx::query_scalar(
        "SELECT tokens FROM wyrd.gateway_usage_windows WHERE window_start = date_trunc('minute', $1::timestamptz)",
    )
    .bind(admitted_at)
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("admission window read");
    conn.commit().await.expect("window read commits");
    assert_eq!(admitted_window, 42);
    assert_eq!(window_tokens(&fixture, tenant).await, 150 + 150 + 42);
    drain_gateway(&state).await;
}

/// Model-targeted token limits settle only the attempts their target covers:
/// a requested-model failure followed by a fallback charges each window its
/// own attempt's tokens, a covered attempt with unknown usage keeps that
/// window's hold, and an unrelated unknown attempt leaves another window's
/// settlement exact.
///
/// # Panics
///
/// Panics when the Postgres fixture, tenant setup, or ledger reads fail, or
/// when a call outcome or window settlement differs from its covered attempts.
#[tokio::test]
async fn gateway_targeted_token_limits_settle_covered_attempts_only() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let state = replica(&fixture, Scripted::shared()).await;
    let target = |served: &str| GatewayPolicyTarget::Model {
        model: model(served),
    };
    let limit = |served: &str| GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: target(served),
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(100_000),
        concurrent_calls: None,
    };
    configure(
        &state,
        tenant,
        serde_json::to_value([limit("dep-a/a"), limit("dep-b/b")]).expect("limits encode"),
        json!([]),
        "allow_unpriced",
    )
    .await;
    let caller = invoker(tenant, 1, [open_access()]);
    let snapshot = GatewayAdministration::new(&state)
        .snapshot(tenant)
        .await
        .expect("snapshot");
    let admitted_at = Utc::now();
    let usage_bound = [amount("input_tokens", 1000), amount("output_tokens", 500)];
    let attempt = |ordinal: u32, served: &str, usage: AttemptUsage| AttemptRecord {
        ordinal: NonZeroU32::new(ordinal).expect("ordinal"),
        deployment: ProviderDeploymentName::new(if served == "dep-a/a" {
            "dep-a"
        } else {
            "dep-b"
        })
        .expect("name"),
        model: model(served),
        provider: "openai",
        outcome: GatewayCallOutcome::Succeeded,
        failure: None,
        billable: true,
        usage,
        started_at: admitted_at,
        terminal_at: admitted_at,
    };
    let window = |served: &str| {
        let key = serde_json::to_value((GatewayLimitSubject::Tenant, target(served)))
            .expect("key encodes")
            .to_string();
        let fixture = &fixture;
        async move {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            let tokens: i64 = sqlx::query_scalar(
                "SELECT tokens FROM wyrd.gateway_usage_windows WHERE limit_key = $1",
            )
            .bind(key)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("window read");
            conn.commit().await.expect("window read commits");
            tokens
        }
    };
    let fallbacks = [
        vec![
            attempt(1, "dep-a/a", usage(100, 0)),
            attempt(2, "dep-b/b", usage(40, 2)),
        ],
        vec![
            attempt(1, "dep-a/a", AttemptUsage::default()),
            attempt(2, "dep-b/b", usage(40, 2)),
        ],
    ];
    // Each call holds 1500 bounded tokens in each model's window.
    let expected = [(100, 42), (100 + 1500, 42 + 42)];
    for (attempts, expected) in fallbacks.into_iter().zip(expected) {
        let call = LedgerCall {
            call_id: GatewayCallId::new_v7(),
            tenant,
            principal: &caller.principal,
            attribution: caller.attribution(),
            snapshot: &snapshot,
            catalog: None,
            usage_bound: Some(&usage_bound),
            pricing_context: wyrd_gateway::PricingContext::default(),
            admitted_at,
        };
        let mut plan = CallPlan::new(
            &snapshot,
            call.call_id,
            GatewayOperation::ChatCompletions,
            model("dep-a/a"),
            None,
        );
        let ledger = GatewayLedger::new(state.gateway.usage());
        let mut admission = ledger
            .admit(&call, &mut plan)
            .expect("admission")
            .expect("the view is current");
        let mut accounted = Accounted::new(
            &call,
            &admission,
            &CallExecution {
                outcome: GatewayCallOutcome::Succeeded,
                response: None,
                resolved: Some(model("dep-b/b")),
                attempts,
                refusal: None,
                capture: None,
                attempt_span: tracing::Span::none(),
                timing: ExecutionTiming::default(),
                credential_pending: false,
            },
        )
        .expect("accounting prices");
        GatewayLedger::settle(&mut admission, &mut accounted);
        sync(&state, tenant).await;
        assert_eq!((window("dep-a/a").await, window("dep-b/b").await), expected);
    }
    drain_gateway(&state).await;
}

/// Races [`RACE_CALLS`] bounded, priced calls on one serving replica under
/// `limits` and `budgets` while background usage persistence cannot write,
/// returning how many dispatched and every rejection once every admitted
/// call has answered.
///
/// A superuser `SHARE` lock on the usage tables and the accounting ledger
/// blocks every write the replica's background synchronization makes, and is
/// held until each call has been admitted or refused and every admitted call
/// has answered its caller, so no admission, dispatch, or buffered answer can
/// have waited for Postgres.
///
/// # Panics
///
/// Panics when the Postgres fixture, tenant setup, or ledger lock fails, or
/// when a racing task panics or an admitted call fails.
async fn race_admissions(limits: Value, budgets: Value) -> (usize, Vec<WyrdError>) {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (entered, mut dispatched) = mpsc::unbounded_channel();
    let held = Arc::new(Held {
        entered,
        release: Semaphore::new(0),
    });
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, limits, budgets, "allow_unpriced").await;

    let superuser = fixture.superuser_pool().expect("superuser pool");
    let mut barrier = superuser.begin().await.expect("barrier begins");
    sqlx::query(
        "LOCK TABLE wyrd.gateway_usage_spend, wyrd.gateway_usage_windows, \
         wyrd.gateway_usage_concurrency IN SHARE MODE",
    )
    .execute(&mut *barrier)
    .await
    .expect("usage writes held");
    let mut calls = JoinSet::new();
    for n in 0..RACE_CALLS {
        let state = state.clone();
        let caller = invoker(tenant, n as u128, [open_access()]);
        calls.spawn(async move {
            GatewayInvocation::new(&state)
                .invoke(
                    &caller,
                    request("dep-a/a", Some((1000, 500)), Duration::from_secs(30)),
                )
                .await
        });
    }

    let (mut admitted, mut rejected) = (0, Vec::new());
    while admitted + rejected.len() < RACE_CALLS {
        tokio::select! {
            Some(()) = dispatched.recv() => admitted += 1,
            Some(joined) = calls.join_next() => match joined.expect("call task joins") {
                Err(error) => rejected.push(error),
                Ok(response) => panic!("an unreleased call cannot finish: {:?}", response.status),
            },
        }
    }
    held.release.add_permits(RACE_CALLS);
    while let Some(joined) = calls.join_next().await {
        let response = joined
            .expect("call task joins")
            .expect("admitted call answers while usage writes are held");
        assert_eq!(response.status, 200);
    }
    barrier.commit().await.expect("barrier releases");
    drain_gateway(&state).await;
    (admitted, rejected)
}

/// Calls raced by [`race_admissions`].
const RACE_CALLS: usize = 6;

/// With warm governance state and background Postgres writes held, one
/// server's simultaneous admissions dispatch exactly a tenant concurrency
/// limit's capacity, and exactly a daily budget's capacity, answering every
/// admitted call and rejecting the rest before dispatch with the stable limit
/// or budget error, because local admissions charge memory atomically.
///
/// # Panics
///
/// Panics when the admitted count differs from capacity, an admitted call
/// waits for the held writes, or a rejection is not the stable error.
#[tokio::test]
async fn warm_governance_uses_local_reservations_without_database_waits() {
    const CAPACITY: usize = 2;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: None,
        concurrent_calls: NonZeroU64::new(CAPACITY as u64),
    })
    .expect("limit encodes");
    let (admitted, rejected) = race_admissions(json!([limit]), daily_budget("100")).await;
    assert_eq!(admitted, CAPACITY, "{rejected:?}");
    assert_eq!(rejected.len(), RACE_CALLS - CAPACITY);
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, WyrdError::GatewayLimitExceeded { .. })),
        "{rejected:?}"
    );

    // Each call reserves 0.012 over its two attempts; 0.024 covers two.
    let (admitted, rejected) = race_admissions(json!([]), daily_budget("0.024")).await;
    assert_eq!(admitted, CAPACITY, "{rejected:?}");
    assert_eq!(rejected.len(), RACE_CALLS - CAPACITY);
    assert!(
        rejected
            .iter()
            .all(|error| matches!(error, WyrdError::GatewayBudgetExceeded { .. })),
        "{rejected:?}"
    );
}

/// A tenant onboards a DeepSeek-like `OpenAI`-compatible provider through
/// administration alone: an ordinary unpriced call reaches the local provider
/// authenticated only by the provider credential and is accounted, a provider
/// refusal keeps its status and body, native answer bytes and streamed events
/// reach the caller unchanged with the stream accounted once it ends, an
/// unrepresentable request or an undeclared operation fails before dispatch,
/// and dropping a public stream after one frame aborts the upstream connection
/// while the call and attempt are still accounted with unknown usage.
///
/// # Panics
///
/// Panics when the Postgres fixture, administration, or provider fixtures fail,
/// or when a call, stream, refusal, rejection, or accounting assertion differs.
#[tokio::test]
async fn gateway_onboards_compatible_provider_at_runtime() {
    // Every JSON family refuses a missing or mistyped required member with
    // the stable error envelope before dispatch.
    type Handler = fn(
        State<AppState>,
        Result<Caller, WyrdErrorResponse>,
        Result<JsonBody, WyrdErrorResponse>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = axum::response::Response> + Send>,
    >;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    let answer = "{ \"id\" : \"ds-1\", \"object\": \"chat.completion\", \"choices\": [],\n \"usage\": {\"prompt_tokens\": 4, \"completion_tokens\": 2, \"total_tokens\": 6} }";
    let events = "data: {\"id\":\"ds-2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"id\":\"ds-2\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(events, "text/event-stream"))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"user": "limited"})))
        .respond_with(
            ResponseTemplate::new(429)
                .set_body_json(json!({"error": {"message": "slow down", "type": "rate_limit"}})),
        )
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-deepseek"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer, "application/json"))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let state = test_state(&fixture).await.with_owners_for_test(|owners| {
        owners.settings.limits.audio_upload_bytes = 3 * 1024 * 1024;
        owners.gateway = crate::components::gateway::Gateway::new(
            crate::config::GatewayConfig {
                endpoints: wyrd_gateway::BuiltinEndpoints::default(),
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                credential_bindings: std::collections::BTreeMap::from([(
                    wyrd_spec::ids::CredentialBindingName::new("deepseek-file").expect("binding"),
                    crate::config::GatewayCredentialBinding {
                        secret: wyrd_spec::security::SecretRef::File {
                            path: secret.path().display().to_string(),
                        },
                        assignment: wyrd_gateway::CredentialAssignment {
                            host: Some("127.0.0.1".to_owned()),
                            ..super::pg_administration_tests::assigned(tenant, "deepseek")
                        },
                    },
                )]),
                secret_backends: std::collections::BTreeMap::new(),
            },
            GatewayEngine::new(
                CredentialResolver::default(),
                DeploymentHealth::default(),
                Arc::new(
                    wyrd_gateway::HttpProviderDispatch::new(
                        skald_providers::EndpointPolicy::new(false),
                        wyrd_gateway::BuiltinEndpoints::default(),
                    )
                    .expect("gateway dispatch builds"),
                ),
            ),
            None,
        );
    });
    let (state, scribe) = RecordingScribe::attach(state);
    let state = serving(state).await;
    capture_metadata(&state, tenant).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("deepseek-key").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-key", "provider": "deepseek",
                "source": {"environment": {"binding": "deepseek-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "models": ["deepseek-chat"],
                "capabilities": ["chat_completions", "responses", "embeddings", "images", "audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let caller = invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let chat = |extra: Value| {
        let mut body = json!({"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]});
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        body
    };
    let call = |operation, body: Value| GatewayCallRequest {
        operation,
        ingress: IngressDialect::OpenAi,
        model: model("deepseek/deepseek-chat"),
        fallback: None,
        body: body.into(),
        media: None,
        batch: None,
        deployment: None,
        stream: false,
        usage_bound: None,
        timeout: Duration::from_secs(10),
        subject: None,
        prompt_provider: None,
    };

    let response = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            call(GatewayOperation::ChatCompletions, chat(json!({}))),
        )
        .await
        .expect("unpriced compatible call completes");
    assert_eq!(response.status, 200);
    assert!(
        matches!(&response.body, ResponseBody::Json(raw) if raw.get() == answer),
        "native answer bytes are preserved: {:?}",
        response.body
    );
    let received = upstream.received_requests().await.expect("recording");
    assert_eq!(received.len(), 1);
    let sent: Value = serde_json::from_slice(&received[0].body).expect("json");
    assert_eq!(
        sent,
        json!({"model": "deepseek-chat", "messages": [{"role": "user", "content": "hi"}]})
    );
    assert!(
        received[0]
            .headers
            .keys()
            .all(|name| !name.as_str().starts_with("wyrd-")),
        "only provider authentication reaches the provider"
    );
    drain_gateway(&state).await;
    let row = captured(&scribe, response.call_id);
    assert!(
        row["outcome"] == "succeeded" && row["usage"].is_array(),
        "{row}"
    );

    let streaming = super::routes::chat_completions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(chat(json!({"stream": true})))),
    )
    .await;
    assert_eq!(streaming.status(), StatusCode::OK);
    assert_eq!(
        streaming.headers()["content-type"],
        "text/event-stream",
        "streamed answers are server-sent events"
    );
    let relayed = axum::body::to_bytes(streaming.into_body(), usize::MAX)
        .await
        .expect("stream reads");
    assert_eq!(relayed, events.as_bytes());

    let response = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            GatewayCallRequest {
                stream: true,
                ..call(
                    GatewayOperation::ChatCompletions,
                    chat(json!({"stream": true})),
                )
            },
        )
        .await
        .expect("streamed call opens");
    let ResponseBody::Events(mut stream) = response.body else {
        panic!("event stream expected: {:?}", response.body);
    };
    while stream.recv().await.is_some() {}
    // Dropping the stream hands it off, as the response body does in
    // production; the streamed call is then accounted and captured after the
    // relay reports usage, on tracked gateway work.
    drop(stream);
    drain_gateway(&state).await;
    let row = captured(&scribe, response.call_id);
    assert_eq!(row["outcome"], "succeeded", "{row}");
    assert_eq!(
        row["usage"],
        json!([amount("input_tokens", 4), amount("output_tokens", 1)]),
        "{row}"
    );

    // Responses and embeddings share the public handler: native answers return
    // unchanged and a streamed Responses call is a terminated event stream.
    let responses_events = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(responses_events, "text/event-stream"),
        )
        .mount(&upstream)
        .await;
    let embedded = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]},{"object":"embedding","index":1,"embedding":[0.25]}],"model":"deepseek-chat","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(body_partial_json(
            json!({"input": ["b", "a"], "dimensions": 1}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(embedded, "application/json"))
        .mount(&upstream)
        .await;
    let streamed_responses = super::routes::responses(
        State(state.clone()),
        Ok(caller.clone()), None,
        HeaderMap::new(),
        Ok(JsonBody::from(json!({"model": "deepseek/deepseek-chat", "input": "hi", "max_output_tokens": 8, "stream": true}))),
    )
    .await;
    assert_eq!(streamed_responses.status(), StatusCode::OK);
    let relayed = axum::body::to_bytes(streamed_responses.into_body(), usize::MAX)
        .await
        .expect("responses stream reads");
    assert_eq!(relayed, responses_events.as_bytes());
    let embeddings = super::routes::embeddings(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        Ok(JsonBody::from(
            json!({"model": "deepseek/deepseek-chat", "input": ["b", "a"], "dimensions": 1}),
        )),
    )
    .await;
    assert_eq!(embeddings.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(embeddings.into_body(), usize::MAX)
            .await
            .expect("embeddings read"),
        embedded.as_bytes(),
        "ordered embeddings return unchanged"
    );
    let dispatched = upstream.received_requests().await.expect("recording").len();
    let zero = super::routes::embeddings(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        Ok(JsonBody::from(
            json!({"model": "deepseek/deepseek-chat", "input": "a", "dimensions": 0}),
        )),
    )
    .await;
    assert_eq!(zero.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(zero).await["error"]["param"], "dimensions");
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "invalid embeddings never dispatch"
    );

    // Responses decodes its shared contract: the text shorthand and the item
    // array both reach the provider exactly as sent, with unmodeled extensions.
    let items = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]);
    for input in [json!("hi"), items] {
        let sent = json!({"model": "deepseek/deepseek-chat", "input": input, "truncation": "auto", "metadata": {"k": "v"}, "stream": true});
        let answered = super::routes::responses(
            State(state.clone()),
            Ok(caller.clone()),
            None,
            HeaderMap::new(),
            Ok(JsonBody::from(sent.clone())),
        )
        .await;
        assert_eq!(answered.status(), StatusCode::OK, "{input}");
        axum::body::to_bytes(answered.into_body(), usize::MAX)
            .await
            .expect("responses stream reads");
        let requests = upstream.received_requests().await.expect("recording");
        let received: Value =
            serde_json::from_slice(&requests.last().expect("dispatched").body).expect("json");
        let mut expected = sent;
        expected["model"] = json!("deepseek-chat");
        assert_eq!(received, expected, "the Responses body round-trips");
    }

    let model_name = "deepseek/deepseek-chat";
    let cases: [(Handler, Value, &str); 8] = [
        (
            |s, c, r| {
                Box::pin(super::routes::chat_completions(
                    s,
                    c,
                    None,
                    HeaderMap::new(),
                    r,
                ))
            },
            json!({"model": model_name}),
            "messages",
        ),
        (
            |s, c, r| {
                Box::pin(super::routes::chat_completions(
                    s,
                    c,
                    None,
                    HeaderMap::new(),
                    r,
                ))
            },
            json!({"model": 7, "messages": []}),
            "body",
        ),
        (
            |s, c, r| Box::pin(super::routes::responses(s, c, None, HeaderMap::new(), r)),
            json!({"model": model_name}),
            "input",
        ),
        (
            |s, c, r| Box::pin(super::routes::responses(s, c, None, HeaderMap::new(), r)),
            json!({"model": model_name, "input": 7}),
            "body",
        ),
        (
            |s, c, r| Box::pin(super::routes::embeddings(s, c, None, r)),
            json!({"model": model_name}),
            "input",
        ),
        (
            |s, c, r| Box::pin(super::routes::image_generations(s, c, None, r)),
            json!({"model": model_name}),
            "prompt",
        ),
        (
            |s, c, r| Box::pin(super::routes::audio_speech(s, c, None, r)),
            json!({"model": model_name, "input": "hi"}),
            "voice",
        ),
        (
            |s, c, r| Box::pin(super::routes::create_batch(s, c, HeaderMap::new(), r)),
            json!({"endpoint": "/v1/chat/completions", "completion_window": "24h"}),
            "input_file_id",
        ),
    ];
    let dispatched = upstream.received_requests().await.expect("recording").len();
    for (handler, body, param) in cases {
        let refused = handler(
            State(state.clone()),
            Ok(caller.clone()),
            Ok(JsonBody::from(body.clone())),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{body}");
        let envelope = body_json(refused).await;
        assert_eq!(envelope["error"]["param"], param, "{body}: {envelope}");
        assert_eq!(
            envelope["error"]["type"], "invalid_request_error",
            "{envelope}"
        );
    }
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "invalid bodies never dispatch"
    );

    // The model list shows exactly the listed models the caller may invoke;
    // a caller without invoke permission for them sees none.
    let listed =
        body_json(super::routes::models(State(state.clone()), Ok(caller.clone())).await).await;
    assert_eq!(
        listed,
        json!({"object": "list", "data": [{"id": "deepseek/deepseek-chat", "object": "model", "created": 0, "owned_by": "deepseek"}]})
    );
    let outsider = invoker(tenant, 8, [model_access("dep-a/a")]);
    assert_eq!(
        body_json(super::routes::models(State(state.clone()), Ok(outsider)).await).await,
        json!({"object": "list", "data": []})
    );

    // Images and Audio: JSON answers return unchanged, binary and text answers
    // keep their content type, forms reach the provider with their files, and
    // a form missing its required file never dispatches.
    let image = r#"{"created":1,"data":[{"b64_json":"aGk="}],"usage":{"input_tokens":3,"output_tokens":7,"total_tokens":10}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(body_partial_json(json!({"model": "deepseek-chat"})))
        .respond_with(ResponseTemplate::new(200).set_body_raw(image, "application/json"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![255_u8, 0, 1], "audio/mpeg"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("hello", "text/plain"))
        .mount(&upstream)
        .await;
    let generated = super::routes::image_generations(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        Ok(JsonBody::from(
            json!({"model": "deepseek/deepseek-chat", "prompt": "a cat"}),
        )),
    )
    .await;
    assert_eq!(generated.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(generated.into_body(), usize::MAX)
            .await
            .expect("image reads"),
        image.as_bytes()
    );
    let spoken = super::routes::audio_speech(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        Ok(JsonBody::from(
            json!({"model": "deepseek/deepseek-chat", "input": "hi", "voice": "alloy"}),
        )),
    )
    .await;
    assert_eq!(spoken.status(), StatusCode::OK);
    assert_eq!(spoken.headers()["content-type"], "audio/mpeg");
    assert_eq!(
        axum::body::to_bytes(spoken.into_body(), usize::MAX)
            .await
            .expect("audio reads")
            .as_ref(),
        [255_u8, 0, 1]
    );
    let form = |file: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let mut body = b"--wyrd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ndeepseek/deepseek-chat\r\n".to_vec();
        body.extend_from_slice(format!("--wyrd\r\nContent-Disposition: form-data; name=\"{file}\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n").as_bytes());
        body.extend_from_slice(&[0, 159, 146, 150]);
        body.extend_from_slice(b"\r\n--wyrd--\r\n");
        (headers, axum::body::Bytes::from(body))
    };
    let (headers, body) = form("file");
    let transcribed = super::routes::audio_transcriptions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        headers,
        Body::from(body),
    )
    .await;
    assert_eq!(transcribed.status(), StatusCode::OK);
    assert_eq!(transcribed.headers()["content-type"], "text/plain");
    let requests = upstream.received_requests().await.expect("recording");
    let sent = &requests.last().expect("transcription dispatched").body;
    assert!(
        sent.windows(4).any(|window| window == [0, 159, 146, 150])
            && String::from_utf8_lossy(sent).contains("name=\"model\"\r\n\r\ndeepseek-chat\r\n"),
        "the form reaches the provider with its file and native model"
    );

    // Audio uploads stream past the general body limit under their own bound:
    // a 2 MiB file arrives in chunks and reaches the provider byte for byte,
    // while an upload over the Audio bound or a body that breaks mid-upload
    // is refused before any provider request.
    let big_form = |size: usize| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let file: Vec<u8> = (0..size)
            .map(|i| u8::try_from(i % 251).expect("below 251"))
            .collect();
        let mut body = b"--wyrd\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ndeepseek/deepseek-chat\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.wav\"\r\nContent-Type: audio/wav\r\n\r\n".to_vec();
        body.extend_from_slice(&file);
        body.extend_from_slice(b"\r\n--wyrd--\r\n");
        let chunks: Vec<Result<axum::body::Bytes, std::io::Error>> = body
            .chunks(64 * 1024)
            .map(|chunk| Ok(axum::body::Bytes::copy_from_slice(chunk)))
            .collect();
        (headers, file, chunks)
    };
    let (headers, file, chunks) = big_form(2 * 1024 * 1024);
    assert!(
        file.len() > state.settings.limits.body_bytes,
        "the upload exceeds the general limit"
    );
    let streamed = super::routes::audio_transcriptions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        headers,
        Body::from_stream(futures_util::stream::iter(chunks)),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::OK);
    let requests = upstream.received_requests().await.expect("recording");
    let sent = &requests
        .last()
        .expect("streamed transcription dispatched")
        .body;
    let header_end = sent
        .windows(18)
        .position(|window| window == b"filename=\"big.wav\"")
        .and_then(|at| {
            sent[at..]
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|end| at + end + 4)
        })
        .expect("file part header");
    let received = sent
        .get(header_end..header_end + file.len())
        .expect("whole file");
    assert_eq!(received.len(), file.len());
    assert_eq!(
        Sha256::digest(received),
        Sha256::digest(&file),
        "the file arrives intact"
    );
    let dispatched = requests.len();
    let (headers, _, chunks) = big_form(4 * 1024 * 1024);
    let oversized = super::routes::audio_transcriptions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        headers,
        Body::from_stream(futures_util::stream::iter(chunks)),
    )
    .await;
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let (headers, _, mut chunks) = big_form(1024 * 1024);
    chunks.truncate(4);
    chunks.push(Err(std::io::Error::other("caller went away")));
    let broken = super::routes::audio_translations(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        headers,
        Body::from_stream(futures_util::stream::iter(chunks)),
    )
    .await;
    assert_eq!(broken.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "oversized and broken Audio uploads never dispatch"
    );
    let (headers, body) = form("mask");
    let missing = super::routes::image_edits(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        headers,
        Ok(body),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(missing).await["error"]["param"], "image");
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "an edit without an image never dispatches"
    );

    let limited = super::routes::chat_completions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(chat(json!({"user": "limited"})))),
    )
    .await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_json(limited).await,
        json!({"error": {"message": "slow down", "type": "rate_limit"}})
    );

    let dispatched = upstream.received_requests().await.expect("recording").len();
    let unrepresentable = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            call(
                GatewayOperation::ChatCompletions,
                chat(json!({"stream": true})),
            ),
        )
        .await
        .expect_err("a body stream member must match the call");
    assert!(
        matches!(&unrepresentable, WyrdError::GatewayInvalidRequest { details, .. } if details["field"] == "stream"),
        "{unrepresentable:?}"
    );
    let undeclared = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            call(
                GatewayOperation::Batches,
                json!({"model": "deepseek/deepseek-chat", "input_file_id": "f"}),
            ),
        )
        .await
        .expect_err("batches are not declared");
    assert!(
        matches!(undeclared, WyrdError::GatewayModelUnavailable { .. }),
        "{undeclared:?}"
    );
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "rejections never dispatch"
    );

    // A provider that sends one frame and then holds the stream open: dropping
    // the public body aborts its connection, and the call is still accounted
    // with unknown usage because no terminal usage arrived.
    let frame =
        "data: {\"id\":\"ds-3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"h\"}}]}\n\n";
    let held = |name: &'static str| {
        let gateway = &gateway;
        let admin = &admin;
        async move {
            let (port, upstream, _) = held_upstream(frame).await;
            gateway
                .put_deployment(
                    admin,
                    &ProviderDeploymentName::new(name).expect("name"),
                    serde_json::from_value(json!({
                        "name": name,
                        "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                        "auth": {"bearer": {"credential": "deepseek-key"}},
                        "capabilities": ["chat_completions"],
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
            (name, upstream)
        }
    };
    let open = |name: &str| {
        super::routes::chat_completions(
            State(state.clone()),
            Ok(invoker(tenant, 7, [open_access()])),
            None,
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "model": format!("{name}/{name}"),
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
            }))),
        )
    };
    let (_, hanging) = held("deepseek-hang").await;
    let dropped = open("deepseek-hang").await;
    assert_eq!(dropped.status(), StatusCode::OK);
    let mut body = dropped.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut body)
        .await
        .expect("one frame")
        .expect("frame reads");
    assert_eq!(first, frame.as_bytes());
    drop(body);
    assert!(
        hanging.await.expect("upstream task"),
        "dropping the public body closes the upstream connection"
    );
    // Accounting and capture run after the relay ends, on the gateway task
    // tracker that shutdown drain waits for: once it drains, the row is present.
    drain_gateway(&state).await;
    let rows = scribe.calls();
    let row = rows
        .iter()
        .cloned()
        .map(Value::Object)
        .find(|row| row["requested_model"]["deployment"] == "deepseek-hang")
        .unwrap_or_else(|| {
            panic!("drained accounting captured the dropped stream's call: {rows:?}")
        });
    assert_eq!(row["attempt_count"], 1, "{row}");
    assert!(
        row.get("usage").is_none(),
        "a dropped stream's usage is unknown: {row}"
    );

    // Drain: an open public stream ends with the terminal error frame and
    // `[DONE]` and closes its upstream, and new calls are refused before any
    // dispatch.
    let (_, draining) = held("deepseek-drain").await;
    let open_stream = open("deepseek-drain").await;
    assert_eq!(open_stream.status(), StatusCode::OK);
    let mut body = open_stream.into_body().into_data_stream();
    let first = futures_util::StreamExt::next(&mut body)
        .await
        .expect("one frame")
        .expect("frame reads");
    assert_eq!(first, frame.as_bytes());
    state.shutdown_token.cancel();
    let mut rest = Vec::new();
    while let Some(chunk) = futures_util::StreamExt::next(&mut body).await {
        rest.extend_from_slice(&chunk.expect("terminated stream reads cleanly"));
    }
    let rest = String::from_utf8(rest).expect("utf-8");
    assert!(
        rest.contains("WYRD_SERVER_503_SERVICE_UNAVAILABLE") && rest.ends_with("data: [DONE]\n\n"),
        "{rest}"
    );
    assert!(
        draining.await.expect("upstream task"),
        "drain closes the upstream connection"
    );
    let dispatched = upstream.received_requests().await.expect("recording").len();
    let refused = open("deepseek-chat").await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body_json(refused).await["error"]["code"] == "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
        "a draining server admits no call"
    );
    assert_eq!(
        upstream.received_requests().await.expect("recording").len(),
        dispatched,
        "drain dispatches nothing new"
    );
    drain_gateway(&state).await;
}

/// Serves one streaming chat answer that sends `frame` and then holds the
/// connection open; the task reports whether the gateway closed it, and the
/// returned [`Notify`] fires once the whole request was received.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, read, or write.
async fn held_upstream(frame: &'static str) -> (u16, JoinHandle<bool>, Arc<Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let received = Arc::new(Notify::new());
    let entered = Arc::clone(&received);
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let (mut request, mut buffer) = (Vec::new(), [0_u8; 4096]);
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{frame}\r\n",
            frame.len()
        );
        entered.notify_one();
        socket.write_all(head.as_bytes()).await.expect("write");
        matches!(socket.read(&mut buffer).await, Ok(0) | Err(_))
    });
    (port, upstream, received)
}

/// Builds a replica over `fixture` whose engine dispatches over HTTP and whose
/// `deepseek-file` credential binding reads `secret` for `tenant`.
///
/// # Panics
///
/// Panics when the fixed binding name is invalid or the HTTP gateway dispatch
/// cannot be built.
async fn http_replica(fixture: &PgFixture, tenant: DataTenantId, secret: &Path) -> AppState {
    let state = test_state(fixture).await.with_owners_for_test(|owners| {
        owners.gateway = crate::components::gateway::Gateway::new(
            crate::config::GatewayConfig {
                endpoints: wyrd_gateway::BuiltinEndpoints::default(),
                price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                credential_bindings: std::collections::BTreeMap::from([(
                    wyrd_spec::ids::CredentialBindingName::new("deepseek-file").expect("binding"),
                    crate::config::GatewayCredentialBinding {
                        secret: wyrd_spec::security::SecretRef::File {
                            path: secret.display().to_string(),
                        },
                        assignment: wyrd_gateway::CredentialAssignment {
                            host: Some("127.0.0.1".to_owned()),
                            ..super::pg_administration_tests::assigned(tenant, "deepseek")
                        },
                    },
                )]),
                secret_backends: std::collections::BTreeMap::new(),
            },
            GatewayEngine::new(
                CredentialResolver::default(),
                DeploymentHealth::default(),
                Arc::new(
                    wyrd_gateway::HttpProviderDispatch::new(
                        skald_providers::EndpointPolicy::new(false),
                        wyrd_gateway::BuiltinEndpoints::default(),
                    )
                    .expect("gateway dispatch builds"),
                ),
            ),
            None,
        );
    });
    serving(state).await
}

/// Proves the Batches lifecycle across two replicas and tenants: an upload
/// reaches the provider with native models and pins its deployment; a
/// creation replayed while pending conflicts, and replayed once created on
/// another replica returns the same batch without a second provider batch; a
/// provider refusal releases its claim; reads, lists, cancellation, output
/// content, and file deletion use Wyrd ids; and another tenant sees nothing.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a lifecycle, replay, isolation, or provider-request assertion
/// differs.
#[tokio::test]
async fn gateway_batches_converge_replays_on_one_upstream_batch() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status, "endpoint": "/v1/chat/completions",
               "input_file_id": "file-up-1", "output_file_id": "out-up-1", "error_file_id": null})
    };
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"completion_window": "bad"})))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error": {"message": "bad window", "type": "invalid_request_error"}}),
        ))
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"input_file_id": "file-up-1"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(provider_batch("validating"))
                .set_delay(Duration::from_secs(2)),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches/b-up-1/cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("cancelling")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/out-up-1/content"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"custom_id\":\"a\"}\n", "application/octet-stream"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/files/file-up-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "deleted": true})),
        )
        .mount(&upstream)
        .await;

    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let a = http_replica(&fixture, tenant, secret.path()).await;
    let b = http_replica(&fixture, tenant, secret.path()).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&a);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("deepseek-key").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-key", "provider": "deepseek",
                "source": {"environment": {"binding": "deepseek-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "capabilities": ["batches"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let caller = invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let received = |route: &'static str, verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| request.url.path() == route && request.method.as_str() == verb)
                .count()
        }
    };

    // Upload: the batch JSONL reaches the provider with native models.
    let line = |id: &str, model: &str| {
        json!({"custom_id": id, "method": "POST", "url": "/v1/chat/completions",
               "body": {"model": model, "messages": [{"role": "user", "content": "hi"}]}})
        .to_string()
    };
    let form = |jsonl: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let body = format!(
            "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{jsonl}\r\n--wyrd--\r\n"
        );
        (headers, axum::body::Bytes::from(body))
    };
    let mixed = format!(
        "{}\n{}",
        line("a", "deepseek/deepseek-chat"),
        line("b", "deepseek/other")
    );
    let (headers, body) = form(&mixed);
    let rejected =
        super::routes::upload_file(State(a.clone()), Ok(caller.clone()), headers, Ok(body)).await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        body_json(rejected).await["error"]["param"],
        "file[1].body.model"
    );
    assert_eq!(
        received("/v1/files", "POST").await,
        0,
        "invalid input never uploads"
    );
    let jsonl = format!(
        "{}\n{}",
        line("a", "deepseek/deepseek-chat"),
        line("b", "deepseek/deepseek-chat")
    );
    let (headers, body) = form(&jsonl);
    let uploaded =
        super::routes::upload_file(State(a.clone()), Ok(caller.clone()), headers, Ok(body)).await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file = body_json(uploaded).await;
    let file_id = file["id"].as_str().expect("file id").to_owned();
    assert!(
        file_id.starts_with("file-") && file_id != "file-up-1",
        "{file}"
    );
    assert_eq!(file["bytes"], jsonl.len());
    let sent = upstream
        .received_requests()
        .await
        .expect("recording")
        .into_iter()
        .find(|request| request.url.path() == "/v1/files")
        .expect("upload dispatched");
    let sent = String::from_utf8_lossy(&sent.body);
    assert!(
        sent.contains("\"model\":\"deepseek-chat\"") && !sent.contains("deepseek/deepseek-chat"),
        "lines reach the provider with native models: {sent}"
    );

    // A refused creation releases its claim.
    let create = |state: &AppState, window: &str| {
        super::routes::create_batch(
            State(state.clone()),
            Ok(caller.clone()),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id,
                "endpoint": "/v1/chat/completions",
                "completion_window": window,
            }))),
        )
    };
    let refused = create(&a, "bad").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let rows: Vec<Option<String>> =
            sqlx::query_scalar("SELECT upstream_batch_id FROM wyrd.gateway_batches")
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("batches read");
        conn.commit().await.expect("read commits");
        rows
    };
    assert!(
        pending().await.is_empty(),
        "a provider refusal releases its claim"
    );

    // Replica A's creation is pending: B's identical replay conflicts without
    // dispatch; once created, B's replay returns the same batch.
    let first = tokio::spawn(create(&a, "24h"));
    tokio::time::timeout(Duration::from_secs(10), async {
        while pending().await != [None] {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the creation claims its fence");
    let conflict = create(&b, "24h").await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(conflict).await["error"]["code"],
        "WYRD_GATEWAY_409_RESOURCE_CONFLICT"
    );
    let created = first.await.expect("creation task");
    assert_eq!(created.status(), StatusCode::OK);
    let created = body_json(created).await;
    let batch_id = created["id"].as_str().expect("batch id").to_owned();
    assert!(batch_id.starts_with("batch_"), "{created}");
    assert_eq!(created["input_file_id"], file_id.as_str());
    assert_eq!(created["status"], "validating");
    let replayed = create(&b, "24h").await;
    assert_eq!(replayed.status(), StatusCode::OK);
    let replayed = body_json(replayed).await;
    assert_eq!(replayed["id"], batch_id.as_str());
    assert_eq!(
        replayed["status"], "completed",
        "a replay returns the refreshed batch"
    );
    assert_eq!(
        received("/v1/batches", "POST").await,
        2,
        "one refused and one created provider batch; the replays created none"
    );

    // Reads, list, output content, and cancellation use Wyrd ids.
    let read = super::routes::get_batch(
        State(b.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let read = body_json(read).await;
    let output = format!("file-{}-output", batch_id.trim_start_matches("batch_"));
    assert_eq!(read["output_file_id"], output.as_str());
    assert_eq!(read["error_file_id"], Value::Null);
    let listed = super::routes::list_batches(
        State(a.clone()),
        Ok(caller.clone()),
        Ok(axum::extract::Query(
            wyrd_spec::gateway::openai::GatewayBatchListQuery {
                after: None,
                limit: None,
            },
        )),
    )
    .await;
    let listed = body_json(listed).await;
    assert_eq!(listed["data"].as_array().map(Vec::len), Some(1), "{listed}");
    assert_eq!(listed["data"][0]["id"], batch_id.as_str());
    assert_eq!(listed["has_more"], false);
    let content = super::routes::file_content(
        State(a.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        axum::extract::Path(output),
    )
    .await;
    assert_eq!(content.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(content.into_body(), usize::MAX)
            .await
            .expect("content reads"),
        "{\"custom_id\":\"a\"}\n".as_bytes()
    );
    let cancelled = super::routes::cancel_batch(
        State(a.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(body_json(cancelled).await["status"], "cancelling");

    // Another tenant sees neither the batch nor the file.
    let other = fixture
        .seed_additional_tenant("gateway-batches-other")
        .await
        .expect("tenant b");
    let outsider = invoker(
        other,
        9,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let hidden = super::routes::get_batch(
        State(a.clone()),
        Ok(outsider.clone()),
        HeaderMap::new(),
        axum::extract::Path(batch_id.clone()),
    )
    .await;
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    let hidden_file = super::routes::get_file(
        State(a.clone()),
        Ok(outsider.clone()),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(hidden_file.status(), StatusCode::NOT_FOUND);
    let empty = super::routes::list_batches(
        State(a.clone()),
        Ok(outsider),
        Ok(axum::extract::Query(
            wyrd_spec::gateway::openai::GatewayBatchListQuery {
                after: None,
                limit: None,
            },
        )),
    )
    .await;
    assert_eq!(body_json(empty).await["data"], json!([]));

    // Deleting the input file keeps its batch.
    let metadata = super::routes::get_file(
        State(b.clone()),
        Ok(caller.clone()),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(body_json(metadata).await["filename"], "in.jsonl");
    let deleted = super::routes::delete_file(
        State(b.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(
        body_json(deleted).await,
        json!({"id": file_id, "object": "file", "deleted": true})
    );
    let gone = super::routes::get_file(
        State(a.clone()),
        Ok(caller.clone()),
        axum::extract::Path(file_id.clone()),
    )
    .await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    let kept = super::routes::get_batch(
        State(a.clone()),
        Ok(caller),
        HeaderMap::new(),
        axum::extract::Path(batch_id),
    )
    .await;
    assert_eq!(kept.status(), StatusCode::OK);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
}

/// Stores the `deepseek` deployment serving `deepseek/deepseek-chat`
/// Batches from `base_url` through `replica`, and returns a caller that may
/// invoke every `deepseek` model.
///
/// # Panics
///
/// Panics when the credential or deployment cannot be stored.
async fn batch_deployment(replica: &AppState, tenant: DataTenantId, base_url: &str) -> Caller {
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(replica);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("deepseek-key").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek-key", "provider": "deepseek",
                "source": {"environment": {"binding": "deepseek-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": base_url}},
                "auth": {"bearer": {"credential": "deepseek-key"}},
                "capabilities": ["batches"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    )
}

/// An exhausted tenant ingress `reject` budget refuses new provider batch
/// work, a file upload or a batch creation, with the typed budget refusal
/// before any provider request, while retrieving, cancelling and reading or
/// deleting the files of a batch created earlier still reach the provider;
/// an exhausted `allow_and_report` budget admits a new upload.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a status, refusal, or provider-request assertion differs.
#[tokio::test]
async fn exhausted_resource_budget_refuses_new_batch_work_and_keeps_accepted_batches() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status, "endpoint": "/v1/chat/completions",
               "input_file_id": "file-up-1", "output_file_id": "out-up-1", "error_file_id": null})
    };
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("validating")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches/b-up-1/cancel"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("cancelling")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/out-up-1/content"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"custom_id\":\"a\"}\n", "application/octet-stream"),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/files/file-up-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "deleted": true})),
        )
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let state = http_replica(&fixture, tenant, secret.path()).await;
    let caller = batch_deployment(&state, tenant, &format!("{}/v1", upstream.uri())).await;
    let upload = || {
        let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
            "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
        );
        let form = format!(
            "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
        );
        super::routes::upload_file(
            State(state.clone()),
            Ok(caller.clone()),
            headers,
            Ok(axum::body::Bytes::from(form)),
        )
    };
    let create = |file_id: &str, n: &str| {
        super::routes::create_batch(
            State(state.clone()),
            Ok(caller.clone()),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let received = |route: &'static str, verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| request.url.path() == route && request.method.as_str() == verb)
                .count()
        }
    };
    let assert_refused = |response: Response| async move {
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "WYRD_USAGE_429_BUDGET_EXCEEDED"
        );
    };

    let uploaded = upload().await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let created = create(&file_id, "accepted").await;
    assert_eq!(created.status(), StatusCode::OK);
    let batch_id = body_json(created).await["id"]
        .as_str()
        .expect("batch id")
        .to_owned();

    exhaust_ingress(&fixture, &state, "reject").await;
    assert_refused(upload().await).await;
    assert_refused(create(&file_id, "new").await).await;
    assert_eq!(received("/v1/files", "POST").await, 1, "no new upload");
    assert_eq!(received("/v1/batches", "POST").await, 1, "no new batch");

    let batch = |id: String| axum::extract::Path(id);
    let read = super::routes::get_batch(
        State(state.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        batch(batch_id.clone()),
    )
    .await;
    assert_eq!(body_json(read).await["status"], "completed");
    let output = format!("file-{}-output", batch_id.trim_start_matches("batch_"));
    let content = super::routes::file_content(
        State(state.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        batch(output),
    )
    .await;
    assert_eq!(content.status(), StatusCode::OK);
    let cancelled = super::routes::cancel_batch(
        State(state.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        batch(batch_id),
    )
    .await;
    assert_eq!(body_json(cancelled).await["status"], "cancelling");
    let deleted = super::routes::delete_file(
        State(state.clone()),
        Ok(caller.clone()),
        HeaderMap::new(),
        batch(file_id),
    )
    .await;
    assert_eq!(body_json(deleted).await["deleted"], true);
    assert_eq!(received("/v1/batches/b-up-1", "GET").await, 1);
    assert_eq!(received("/v1/batches/b-up-1/cancel", "POST").await, 1);
    assert_eq!(received("/v1/files/out-up-1/content", "GET").await, 1);
    assert_eq!(received("/v1/files/file-up-1", "DELETE").await, 1);

    exhaust_ingress(&fixture, &state, "allow_and_report").await;
    assert_eq!(upload().await.status(), StatusCode::OK, "tracking admits");
    drain_gateway(&state).await;
}

/// Batch creations release their replay claim exactly when no provider can
/// have created the batch: a drain refusal on one replica and an unusable
/// credential both leave nothing pending, so the identical creation succeeds
/// with one provider batch, while a provider `5xx` keeps the claim and the
/// identical replay conflicts.
///
/// # Panics
///
/// Panics when the fixture, provider mock, or configuration cannot be set up,
/// or when a status, claim, or provider-request assertion differs.
#[tokio::test]
async fn gateway_batch_creations_release_claims_only_without_dispatch() {
    let _telemetry = wyrd_telemetry::init(wyrd_telemetry::TelemetryConfig {
        filter: "info,wyrd_server::components::gateway=debug".to_owned(),
        ..Default::default()
    })
    .expect("gateway test tracing installs");
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .and(body_partial_json(json!({"metadata": {"n": "5xx"}})))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(json!({"error": {"message": "overloaded", "type": "server_error"}})),
        )
        .with_priority(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "b-up-1", "object": "batch", "status": "validating",
            "endpoint": "/v1/chat/completions", "input_file_id": "file-up-1",
        })))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let scribe = Arc::new(RecordingScribe::default());
    let a = scribe.record(http_replica(&fixture, tenant, secret.path()).await);
    let b = scribe.record(http_replica(&fixture, tenant, secret.path()).await);
    let c = scribe.record(http_replica(&fixture, tenant, secret.path()).await);
    let d = scribe.record(http_replica(&fixture, tenant, secret.path()).await);
    let caller = batch_deployment(&b, tenant, &format!("{}/v1", upstream.uri())).await;
    let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
        "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let form = format!(
        "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
    );
    let uploaded = super::routes::upload_file(
        State(b.clone()),
        Ok(caller.clone()),
        headers,
        Ok(axum::body::Bytes::from(form)),
    )
    .await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let create = |state: &AppState, n: &str| {
        super::routes::create_batch(
            State(state.clone()),
            Ok(caller.clone()),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.gateway_batches WHERE upstream_batch_id IS NULL",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("claims read");
        conn.commit().await.expect("read commits");
        count
    };
    let created = || async {
        upstream
            .received_requests()
            .await
            .expect("recording")
            .into_iter()
            .filter(|request| request.url.path() == "/v1/batches")
            .count()
    };

    // A draining replica refuses before dispatch; the replay on B creates once.
    a.shutdown_token.cancel();
    let drained = create(&a, "drain").await;
    assert_eq!(drained.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pending().await, 0, "a drain refusal releases its claim");
    assert_eq!(create(&b, "drain").await.status(), StatusCode::OK);
    assert_eq!(created().await, 1);

    // A credential readable by others is refused before dispatch and cools B's deployment;
    // once restored, the identical creation on C creates once.
    std::fs::set_permissions(secret.path(), Permissions::from_mode(0o644))
        .expect("secret becomes readable by others");
    let unusable = create(&b, "credential").await;
    assert!(unusable.status().is_server_error(), "{}", unusable.status());
    assert_eq!(
        pending().await,
        0,
        "a credential failure releases its claim"
    );
    assert_eq!(created().await, 1, "no provider request was sent");
    std::fs::set_permissions(secret.path(), Permissions::from_mode(0o600))
        .expect("secret becomes owner-only");
    let restored = create(&c, "credential").await;
    let status = restored.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(restored).await);
    assert_eq!(created().await, 2);

    // A provider 5xx may have created the batch: the claim stays and the
    // identical replay conflicts without another provider request.
    let overloaded = create(&c, "5xx").await;
    assert_eq!(overloaded.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(pending().await, 1, "a provider 5xx keeps its claim");
    assert_eq!(create(&c, "5xx").await.status(), StatusCode::CONFLICT);
    assert_eq!(created().await, 3);

    // A denied creation is refused by its one audited decision before any
    // claim exists.
    drain_gateway(&a).await;
    drain_gateway(&b).await;
    drain_gateway(&c).await;
    let decisions = audit_decisions(&scribe, tenant).len();
    let denied = super::routes::create_batch(
        State(c.clone()),
        Ok(invoker(tenant, 9, [])),
        HeaderMap::new(),
        Ok(JsonBody::from(json!({
            "input_file_id": file_id, "endpoint": "/v1/chat/completions",
            "completion_window": "24h", "metadata": {"n": "denied"},
        }))),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(pending().await, 1, "a denial claims nothing");
    drain_gateway(&c).await;
    assert_eq!(audit_decisions(&scribe, tenant).len(), decisions + 1);

    // A caller that leaves while its claim is held on the batch table on
    // healthy replica D, before dispatch, has its claim committed and then
    // released by tracked server work without a provider request; the
    // identical replay then creates once.
    let mut lock = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    sqlx::query("LOCK TABLE wyrd.gateway_batches IN EXCLUSIVE MODE")
        .execute(&mut **lock.transaction())
        .await
        .expect("batch table locks");
    let abandoned = tokio::spawn(create(&d, "abandoned"));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_locks WHERE NOT granted \
                 AND relation = 'wyrd.gateway_batches'::regclass",
            )
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("locks read");
            conn.commit().await.expect("read commits");
            if waiting > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the creation waits on its claim");
    abandoned.abort();
    assert!(abandoned.await.is_err_and(|error| error.is_cancelled()));
    lock.commit().await.expect("batch table releases");
    drain_gateway(&d).await;
    assert_eq!(pending().await, 1, "the abandoned claim is released");
    assert_eq!(
        created().await,
        3,
        "the abandoned creation never dispatched"
    );
    let replayed = create(&d, "abandoned").await;
    let status = replayed.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(replayed).await);
    assert_eq!(created().await, 4);
    drain_gateway(&a).await;
    drain_gateway(&b).await;
    drain_gateway(&c).await;
    drain_gateway(&d).await;
}

/// Batch dispatch is authorized against the snapshot that routes it, not the
/// one `create` authorized before claiming: while a database barrier holds an
/// `all` caller's creation after its first decision, the deployment turns
/// `granted`; the released creation is then denied and audited before any
/// provider request and leaves no pending claim, and the identical replay of
/// an already created batch is denied before its provider refresh. A caller
/// whose grant names the deployment still creates through the same race.
///
/// # Panics
///
/// Panics when the fixture, provider mock, barrier, or configuration cannot
/// be set up, or when a status, claim, audit, or provider-request assertion
/// differs.
#[tokio::test]
async fn gateway_batch_dispatch_reauthorizes_against_its_routing_snapshot() {
    let _telemetry = wyrd_telemetry::init(wyrd_telemetry::TelemetryConfig {
        filter: "info,wyrd_server::components::gateway=debug".to_owned(),
        ..Default::default()
    })
    .expect("gateway test tracing installs");
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "file-up-1", "object": "file", "purpose": "batch"})),
        )
        .mount(&upstream)
        .await;
    let provider_batch = |status: &str| {
        json!({"id": "b-up-1", "object": "batch", "status": status,
               "endpoint": "/v1/chat/completions", "input_file_id": "file-up-1"})
    };
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("validating")))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/batches/b-up-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(provider_batch("completed")))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), "sk-deepseek\n").expect("secret writes");
    let scribe = Arc::new(RecordingScribe::default());
    let state = scribe.record(http_replica(&fixture, tenant, secret.path()).await);
    let base_url = format!("{}/v1", upstream.uri());
    let scoped = batch_deployment(&state, tenant, &base_url).await;
    let open = invoker(tenant, 8, [open_access()]);
    let admin = admin(tenant);
    // Replaces the `deepseek` deployment with the given `access`.
    let deploy = |access: &'static str| {
        let (state, admin, base_url) = (&state, &admin, &base_url);
        async move {
            GatewayAdministration::new(state)
                .put_deployment(
                    admin,
                    &ProviderDeploymentName::new("deepseek").expect("name"),
                    serde_json::from_value(json!({
                        "name": "deepseek",
                        "adapter": {"openai_compatible": {"base_url": base_url}},
                        "auth": {"bearer": {"credential": "deepseek-key"}},
                        "capabilities": ["batches"],
                        "access": access,
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
        }
    };
    let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions",
        "body": {"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}]}});
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("multipart/form-data; boundary=wyrd"),
    );
    let form = format!(
        "--wyrd\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--wyrd\r\nContent-Disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\nContent-Type: application/jsonl\r\n\r\n{line}\r\n--wyrd--\r\n"
    );
    let uploaded = super::routes::upload_file(
        State(state.clone()),
        Ok(scoped.clone()),
        headers,
        Ok(axum::body::Bytes::from(form)),
    )
    .await;
    assert_eq!(uploaded.status(), StatusCode::OK);
    let file_id = body_json(uploaded).await["id"]
        .as_str()
        .expect("file id")
        .to_owned();
    let create = |caller: &Caller, n: &str| {
        super::routes::create_batch(
            State(state.clone()),
            Ok(caller.clone()),
            HeaderMap::new(),
            Ok(JsonBody::from(json!({
                "input_file_id": file_id, "endpoint": "/v1/chat/completions",
                "completion_window": "24h", "metadata": {"n": n},
            }))),
        )
    };
    let pending = || async {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.gateway_batches WHERE upstream_batch_id IS NULL",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("claims read");
        conn.commit().await.expect("read commits");
        count
    };
    let received = |verb: &'static str| {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .expect("recording")
                .into_iter()
                .filter(|request| {
                    request.url.path().starts_with("/v1/batches") && request.method.as_str() == verb
                })
                .count()
        }
    };
    // Holds `caller`'s creation `n` on the batch table after its first
    // decision, turns the deployment `granted`, then releases it.
    let race = |caller: &Caller, n: &'static str| {
        let (fixture, deploy) = (&fixture, &deploy);
        let creation = Box::pin(create(caller, n));
        async move {
            let mut barrier = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            sqlx::query("LOCK TABLE wyrd.gateway_batches IN EXCLUSIVE MODE")
                .execute(&mut **barrier.transaction())
                .await
                .expect("barrier locks");
            let creation = tokio::spawn(creation);
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
                    let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_locks WHERE NOT granted \
                         AND relation = 'wyrd.gateway_batches'::regclass",
                    )
                    .fetch_one(&mut **conn.transaction())
                    .await
                    .expect("locks read");
                    conn.commit().await.expect("read commits");
                    if waiting > 0 {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the authorized creation waits on its claim");
            deploy("granted").await;
            barrier.commit().await.expect("barrier releases");
            let answer = creation.await.expect("creation task");
            deploy("open").await;
            answer
        }
    };

    // An `all` caller creates while the deployment is open.
    let created = create(&open, "replay").await;
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(received("POST").await, 1);

    // A fresh creation authorized against the open snapshot is denied and
    // audited against the granted one before dispatch; its claim is released.
    drain_gateway(&state).await;
    let decisions = audit_decisions(&scribe, tenant).len();
    let denied = race(&open, "fresh").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(pending().await, 0, "the undispatched claim is released");
    assert_eq!(received("POST").await, 1, "no provider batch was created");
    drain_gateway(&state).await;
    let invocations = audit_decisions(&scribe, tenant)[decisions..]
        .iter()
        .filter(|(operation, _)| operation == "gateway.invoke")
        .map(|(_, outcome)| outcome.clone())
        .collect::<Vec<_>>();
    assert_eq!(invocations, ["allowed", "denied"]);

    // The completed replay is denied before its provider refresh.
    let replayed = race(&open, "replay").await;
    assert_eq!(replayed.status(), StatusCode::FORBIDDEN);
    assert_eq!(received("GET").await, 0, "no provider refresh was sent");

    // A deployment-scoped grant survives the same race.
    let allowed = race(&scoped, "scoped").await;
    let status = allowed.status();
    assert_eq!(status, StatusCode::OK, "{}", body_json(allowed).await);
    assert_eq!(received("POST").await, 2);
    assert_eq!(pending().await, 0);
    drain_gateway(&state).await;
}

/// Wait for capture decisions while allowing the Scribe consumer to remain blocked.
///
/// # Panics
/// Panics if the gateway does not settle its own work within ten seconds.
async fn settle_gateway_tasks(state: &AppState) {
    state.gateway.tasks().close();
    tokio::time::timeout(Duration::from_secs(10), state.gateway.tasks().wait())
        .await
        .expect("gateway tasks drain");
    state.gateway.tasks().reopen();
}

/// Waits for every spawned gateway task — accounting and post-answer
/// capture — then reopens the tracker, persists the replica's quota usage,
/// and settles the audit and Scribe outboxes.
///
/// Invocation audit and capture are non-blocking, so a decision row or a
/// captured frame exists only once its outbox has written it.
///
/// # Panics
///
/// Panics when the tracked work does not settle within ten seconds.
async fn drain_gateway(state: &AppState) {
    settle_gateway_tasks(state).await;
    persist(state).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    assert_eq!(
        state.bifrost.scribe_outbox().settle(deadline).await,
        0,
        "audit settles"
    );
    assert_eq!(
        state.bifrost.scribe_outbox().settle(deadline).await,
        0,
        "capture settles"
    );
}

/// Proves capture follows the admitted policy without changing the call:
/// `Disabled` still records its metadata row and attempt span, `Metadata`
/// writes one row plus one span per attempt, the row naming the admitting
/// request, and a pod reaching no Scribe drops capture while the call still
/// answers.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_capture_records_metadata_under_every_policy_and_never_affects_the_call() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    let (disabled, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    warm(&disabled, [tenant]).await;
    dispatch.push(Step::Return(completed(100, 50)));
    let response = GatewayInvocation::new(&disabled)
        .invoke(&caller, call())
        .await
        .expect("disabled call completes");
    drain_gateway(&disabled).await;
    assert_eq!(
        scribe.rows(),
        2,
        "a disabled call records its metadata row and attempt span"
    );
    let row = self::captured(&scribe, response.call_id);
    assert!(
        row["usage"].is_array(),
        "the disabled row carries accounting"
    );

    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            },
        )
        .await
        .expect("metadata policy stores");

    let (captured, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    warm(&captured, [tenant]).await;
    dispatch.push(Step::Return(failed(1000, 0)));
    dispatch.push(Step::Return(completed(100, 50)));
    let response = GatewayInvocation::new(&captured)
        .invoke(&caller, call())
        .await
        .expect("captured call completes");
    drain_gateway(&captured).await;
    let received = scribe.received();
    assert_eq!(
        scribe.rows(),
        3,
        "one call row and two attempt spans deliver"
    );
    let mut tables = received
        .iter()
        .map(|frame| frame.table.as_str())
        .collect::<Vec<_>>();
    tables.sort_unstable();
    assert_eq!(
        tables,
        ["bifrost.gateway.calls", "bifrost.traces.spans"],
        "one call frame and one span frame deliver"
    );
    assert!(received.iter().all(|frame| frame.tenant == tenant));
    let row = self::captured(&scribe, response.call_id);
    assert_eq!(
        row["request_id"],
        caller.request_id.as_str(),
        "the row names the admitting request"
    );
    assert!(
        row["usage"].is_array(),
        "the captured row carries the call's accounting"
    );

    let unavailable = replica(&fixture, dispatch.clone()).await;
    warm(&unavailable, [tenant]).await;
    dispatch.push(Step::Return(completed(100, 50)));
    let answered = GatewayInvocation::new(&unavailable)
        .invoke(&caller, call())
        .await
        .expect("a pod reaching no Scribe never fails the call");
    assert_eq!(answered.status, 200);
    drain_gateway(&unavailable).await;
}

/// Saturated capture cannot refuse a provider call or lose its budget charge.
/// Bound and metadata-only calls still complete. A later payload is captured
/// once capacity returns.
///
/// A 100 input and 50 output token answer costs USD 0.0006 at the seeded rates.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_capture_pressure_preserves_dispatch_and_spend() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    configure(
        &state,
        tenant,
        json!([]),
        daily_budget("1"),
        "allow_unpriced",
    )
    .await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let reservable = crate::scribe_outbox::SCRIBE_CAPACITY * wyrd_runtime::outbox::RESERVED_SHARE.0
        / wyrd_runtime::outbox::RESERVED_SHARE.1;
    let held = state
        .bifrost
        .scribe_outbox()
        .reserve(reservable)
        .expect("every reservable slot is held");

    dispatch.push(Step::Return(completed(100, 50)));
    let answer = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(2)),
        )
        .await
        .expect("capture pressure cannot refuse a provider call");
    assert_eq!(answer.status, 200);
    assert_eq!(dispatch.seen(), ["dep-a"]);
    drain_gateway(&state).await;
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0.0006").expect("cost")
    );

    // A bound call never waits for a capture slot: it is dispatched while
    // every slot is held and answers before its bound.
    dispatch.push(Step::Return(completed(100, 50)));
    let started = tokio::time::Instant::now();
    let bound = GatewayInvocation::new(&state)
        .bounded(started + Duration::from_secs(5))
        .run(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
            &CancellationToken::new(),
        )
        .await
        .expect("a bound call is dispatched without a capture slot");
    assert_eq!(bound.status, 200);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a bound call waited {:?} for capture capacity",
        started.elapsed()
    );
    assert_eq!(
        dispatch.seen().len(),
        2,
        "the bound call reached its provider"
    );

    drop(held);
    dispatch.push(Step::Return(completed(100, 50)));
    let answered = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_secs(10)),
        )
        .await
        .expect("a call after capacity returns is admitted");
    assert_eq!(answered.status, 200);
    drain_gateway(&state).await;
    captured(&scribe, answered.call_id);

    capture_metadata(&state, tenant).await;
    let held = state
        .bifrost
        .scribe_outbox()
        .reserve(reservable)
        .expect("every reservable slot is held again");
    dispatch.push(Step::Return(completed(100, 50)));
    let started = tokio::time::Instant::now();
    let metadata = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", Some((1000, 500)), Duration::from_millis(200)),
        )
        .await
        .expect("a metadata-only call reserves no capture slot");
    assert_eq!(metadata.status, 200);
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "a metadata-only call waited {:?} for capture capacity",
        started.elapsed()
    );
    drain_gateway(&state).await;
    drop(held);
    captured(&scribe, metadata.call_id);
}

/// Ordinary staging loss affects only recording health, never admission or settlement.
///
/// # Panics
/// Panics if the writer never stalls, a dropped call is recorded, or accounting changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn console_ordinary_capture_saturation() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(
        &state,
        tenant,
        json!([]),
        daily_budget("0.02"),
        "allow_unpriced",
    )
    .await;
    capture_metadata(&state, tenant).await;
    drain_gateway(&state).await;
    let hold = Arc::new(crate::scribe_outbox::EncodingHold::default());
    let scribe = Arc::new(RecordingScribe::default());
    let mut owners = state.into_owners_for_test();
    Arc::get_mut(&mut owners.bifrost)
        .expect("unshared shell")
        .replace_scribe_outbox_for_test(hold.stalled_outbox(scribe.clone()));
    let state = AppState::from_owners_for_test(owners);
    let caller = invoker(tenant, 1, [open_access()]);
    let gateway = GatewayInvocation::new(&state);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(2));
    let other = DataTenantId::new_v7();
    let recorder = state.gateway.recorder();
    let unaffected = recorder.health(other);
    let mut calls = 0;
    while state.bifrost.scribe_outbox().pending() < 8 && calls < 8 {
        dispatch.push(Step::Return(completed(100, 50)));
        gateway
            .invoke(&caller, bounded())
            .await
            .expect("fill staging");
        settle_gateway_tasks(&state).await;
        calls += 1;
    }
    let started = tokio::time::timeout(Duration::from_secs(5), async {
        while hold.started() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    if started.is_err() {
        hold.release();
        panic!("no encoding entered the blocked writer");
    }
    let before = recorder.health(tenant);
    let pending = state.bifrost.scribe_outbox().pending();
    dispatch.push(Step::Return(completed(100, 50)));
    let answer = gateway.invoke(&caller, bounded()).await;
    settle_gateway_tasks(&state).await;
    let dispatched = recorder.health(tenant);
    let over = gateway
        .invoke(
            &caller,
            request("dep-a/a", Some((10000, 5000)), Duration::from_secs(2)),
        )
        .await;
    settle_gateway_tasks(&state).await;
    let started = hold.started();
    hold.release();
    let answer = answer.expect("pressure cannot refuse dispatch");
    assert_eq!(answer.status, 200);
    assert!(
        started > 0 && pending == 8,
        "started {started}, pending {pending}"
    );
    assert!(matches!(over, Err(WyrdError::GatewayBudgetExceeded { .. })));
    assert_eq!(dispatch.seen().len(), calls + 1);
    drain_gateway(&state).await;
    let after = recorder.health(tenant);
    assert_eq!(
        dispatched.dropped,
        before.dropped + 1,
        "one lost successful call"
    );
    assert_eq!(after.dropped, dispatched.dropped + 1, "one lost refusal");
    assert_eq!(after.staged, before.staged);
    assert_eq!(after.last_drop_reason.as_deref(), Some("shed"));
    assert_eq!(recorder.health(other), unaffected);
    assert!(
        scribe
            .calls()
            .iter()
            .all(|row| row["call_id"] != answer.call_id.as_uuid().to_string())
    );
    let cost = format!("0.{:04}", 6 * (calls + 1));
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse(&cost).expect("cost")
    );
    dispatch.push(Step::Return(completed(100, 50)));
    let resumed = gateway.invoke(&caller, bounded()).await.expect("recovered");
    drain_gateway(&state).await;
    captured(&scribe, resumed.call_id);
}

/// Proves a call's Run and Card UID attribution is authorized before
/// dispatch and recorded on its captured row.
///
/// A caller bound to no Card attributes a registered Agent by UID: the call
/// row's `card_uid` is that UID, its `run_id` is the Run, and Scribe receives
/// the frame scoped to exactly that Card. An unregistered UID from an unbound
/// caller, and a registered UID outside a Card-bound Agent's signed scope,
/// are both refused with `WYRD_VALA_403_BIFROST_CARD_SCOPE`; neither refusal
/// dispatches or captures.
///
/// # Panics
///
/// Panics when the fixture, an answer, a refusal code, the dispatch count, or
/// a captured correlation value differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_correlation_is_authorized_before_dispatch_and_captured() {
    use arrow::array::AsArray as _;
    use wyrd_spec::auth::CardAccess;
    use wyrd_spec::ids::CardUid;
    use wyrd_spec::reference::CardRef;
    use wyrd_spec::vala::ids::RunId;

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Metadata,
                payload_fields: BTreeSet::new(),
            },
        )
        .await
        .expect("metadata policy stores");
    let agent: CardRef = "Agent/support-agent@1.0.0".parse().expect("agent ref");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    wyrd_dev_fixtures::cards::seed_backing_card(&mut conn, &agent, Uuid::now_v7()).await;
    let uid = wyrd_sql::queries::cards::get_card_by_ref(
        &mut conn,
        agent.kind.clone(),
        &agent.name,
        &agent.version,
    )
    .await
    .expect("agent registered")
    .card_uid;
    conn.commit().await.expect("seed commits");
    let run = RunId::new();
    let call = |card_uid: &CardUid| GatewayCallRequest {
        subject: Some(super::GatewayCallAttribution::Requested(
            super::GatewayCallContext {
                run_id: Some(run.clone()),
                subject_card_uid: Some(card_uid.clone()),
                ..super::GatewayCallContext::default()
            },
        )),
        ..request("dep-a/a", Some((1000, 500)), Duration::from_secs(10))
    };
    let invocation = GatewayInvocation::new(&state);
    let unbound = invoker(tenant, 1, [open_access()]);

    dispatch.push(Step::Return(completed(100, 50)));
    invocation
        .invoke(&unbound, call(&uid))
        .await
        .expect("an attributed call completes");
    drain_gateway(&state).await;
    let received = scribe.received();
    let calls = received
        .iter()
        .find(|frame| frame.table == "bifrost.gateway.calls")
        .expect("the call row delivers");
    assert_eq!(
        calls.card_scope,
        std::slice::from_ref(&uid),
        "Scribe stamps subject_card_uid from exactly the attributed Agent"
    );
    let row =
        arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(calls.ipc.clone()), None)
            .expect("the call stream opens")
            .next()
            .expect("one batch")
            .expect("the batch decodes");
    let text = |name: &str| {
        row.column_by_name(name)
            .expect(name)
            .as_string::<i32>()
            .value(0)
            .to_owned()
    };
    assert_eq!(text("subject_card_uid"), uid.as_str());
    assert_eq!(text("run_id"), run.as_str());

    let ghost = CardUid::new(Uuid::now_v7().to_string()).expect("a UUID is a Card UID");
    let scoped = Caller {
        principal: Principal::new(
            principal(2),
            PrincipalKind::Service,
            tenant,
            PermissionSet::from_iter([open_access()]),
        )
        .with_card_access(
            CardAccess::Scoped {
                cards: vec![ghost.clone()],
            },
            Some(ghost.clone()),
        ),
        ..invoker(tenant, 2, [])
    };
    for (caller, card_uid) in [(&unbound, &ghost), (&scoped, &uid)] {
        let refused = invocation
            .invoke(caller, call(card_uid))
            .await
            .expect_err("an unauthorized attribution is refused");
        assert_eq!(refused.code(), "WYRD_VALA_403_BIFROST_CARD_SCOPE");
    }
    drain_gateway(&state).await;
    assert_eq!(
        dispatch.seen().len(),
        1,
        "no refused attribution dispatched"
    );
    assert_eq!(
        scribe.calls().len(),
        3,
        "each refused attribution is recorded beside the dispatched call"
    );
    let refused = scribe
        .calls()
        .into_iter()
        .filter(|row| row["refused"] == json!(true))
        .collect::<Vec<_>>();
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(
        refused.iter().all(
            |row| row["error_code"] == json!("WYRD_VALA_403_BIFROST_CARD_SCOPE")
                && row["attempt_count"] == json!(0)
        ),
        "a refusal records its code and no attempt: {refused:?}"
    );
}

/// Builds a gateway replica whose Bifrost catalog is bound to `fixture`'s own
/// Postgres.
///
/// The shared unit-test catalog lives over its own embedded fixture, so this
/// fixture's tenant does not exist there and cannot register a table. Capture
/// retrieval authorization resolves the tenant's registered `bifrost.gateway.calls`,
/// so it needs a catalog that shares the tenant registry the rest of the state
/// uses.
async fn replica_with_fixture_catalog(
    fixture: &PgFixture,
    dispatch: Arc<dyn ProviderDispatch>,
) -> AppState {
    let postgres = Arc::new(crate::postgres::ServerPostgres::from_parts(
        fixture.wyrd_postgres().clone(),
        fixture.vala_postgres().clone(),
    ));
    let root = tempfile::tempdir()
        .expect("gateway storage tempdir")
        .keep()
        .join("gateway-storage");
    std::fs::create_dir_all(&root).expect("storage root creates");
    let storage = Arc::new(StorageHandle::new(
        LocalSigner::new(root).expect("local signer creates"),
    ));
    let bifrost_storage = Arc::new(
        vala_bifrost_redux::storage::BifrostStorage::new(
            storage.backend_config(),
            vala_bifrost_redux::storage::BifrostStoragePolicy::resolve(
                vala_bifrost_redux::storage::BifrostStorageConfig::default(),
                u64::from(u32::MAX),
                false,
            )
            .expect("the default storage policy is valid"),
        )
        .expect("the local Bifrost store builds"),
    );
    let catalog = Arc::new(
        vala_bifrost_redux::catalog::BifrostCatalog::new(
            secrecy::ExposeSecret::expose_secret(fixture.catalog_dsn()),
            bifrost_storage,
            fixture.vala_postgres().clone(),
        )
        .await
        .expect("the catalog builds against the fixture"),
    );
    let state = crate::test_support::test_app_state(postgres, storage, catalog)
        .with_owners_for_test(|owners| {
            owners.gateway = crate::components::gateway::Gateway::new(
                crate::config::GatewayConfig {
                    price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                    ..crate::config::GatewayConfig::default()
                },
                GatewayEngine::new(
                    CredentialResolver::default(),
                    DeploymentHealth::default(),
                    dispatch,
                ),
                None,
            );
        });
    serving(state).await
}

/// Exact bytes of the captured binary answer; the marker makes their absence
/// from Bifrost meaningful.
const PAYLOAD_OBJECT_BYTES: &[u8] = b"\x89PNG\r\n\x1a\ncaptured-object-bytes";

/// A completed attempt answering with `bytes` as binary media, carrying the
/// adapter's credential-free media capture of the same bytes.
fn media_completed(bytes: &[u8]) -> AttemptResult {
    let answer = MediaAnswer {
        content_type: "image/png".to_owned(),
        bytes: bytes.to_vec().into(),
    };
    AttemptResult::Completed {
        capture: Some(ResponseCapture::Media(answer.clone())),
        body: ResponseBody::Media(answer),
        usage: usage(100, 50),
    }
}

/// Proves the captured payload object's whole lifecycle under Revision 14:
/// a selected binary answer is persisted and resolvable byte-identically,
/// repeated identical content converges on one object, retrieval requires both
/// grants and audits every verdict, an absent, lifecycle-expired, or foreign
/// object returns one stable not-found outcome while its Bifrost reference
/// remains, replaced bytes and catalog or storage outages return the stable
/// unavailable error without a locator, deleting the object refunds none of
/// the calls' provider spend, and a storage failure drops the capture
/// without touching the call.
///
/// # Panics
///
/// Panics when a call fails, bytes differ, a retrieval verdict or status
/// differs, a locator is exposed, or a dropped capture publishes a row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_payload_objects_are_authorized_convergent_and_stable_when_expired() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    // A report-only budget keeps the tenant's provider spend without
    // requiring a cost bound.
    let budget = json!([{"subject": "tenant", "target": "all", "period": "calendar_day_utc",
        "amount": "100", "currency": "USD", "on_exhaustion": "allow_and_report"}]);
    configure(&state, tenant, json!([]), budget, "allow_unpriced").await;
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let (state, scribe) = RecordingScribe::attach(state);
    let invocation = GatewayInvocation::new(&state);
    for _ in 0..2 {
        dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
        invocation
            .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
            .await
            .expect("the captured call completes");
    }
    drain_gateway(&state).await;
    let spent = day_spend(&fixture, tenant).await;
    assert_eq!(
        spent,
        GatewayCost::parse("0.0012").expect("cost"),
        "both priced calls are spent"
    );

    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(PAYLOAD_OBJECT_BYTES))
    );
    let published = scribe.published();
    assert!(
        published.contains(&digest),
        "the row carries the typed reference: {published}"
    );
    assert!(
        !published.contains("captured-object-bytes"),
        "no captured bytes reach Bifrost: {published}"
    );
    // The inventory row below records the object's path for the platform;
    // every other row, the call record included, carries no locator.
    let records: String = scribe
        .received()
        .iter()
        .filter(|frame| frame.table != crate::scribe_outbox::ScribeTable::Objects.fqn())
        .map(|frame| String::from_utf8_lossy(&frame.ipc).into_owned())
        .collect();
    assert!(
        !records.contains("payload-objects") && !records.contains(&tenant.to_string()),
        "no storage path or backend locator reaches a record: {records}"
    );

    let path = object_path(tenant, &digest).expect("the digest derives a key");
    // The inventory records physical writes, not calls: a call that finds the
    // identical bytes already stored writes nothing and adds no fact, while
    // two calls that both find the object absent both write it. Whatever the
    // interleaving, every fact is a completed write of the one object, at one
    // backend and path and its exact length, by one of the calls.
    let mut intakes = Vec::new();
    for frame in scribe
        .received()
        .iter()
        .filter(|frame| frame.table == crate::scribe_outbox::ScribeTable::Objects.fqn())
    {
        assert_eq!(
            frame.tenant, tenant,
            "the inventory row is the tenant's own"
        );
        for batch in
            arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(frame.ipc.clone()), None)
                .expect("the inventory stream opens")
        {
            use arrow::array::{Array as _, AsArray as _};
            let batch = batch.expect("the inventory batch decodes");
            let text = |name: &str, row: usize| {
                let column = batch
                    .column_by_name(name)
                    .expect("column")
                    .as_string::<i32>();
                column.is_valid(row).then(|| column.value(row).to_owned())
            };
            let sizes = batch
                .column_by_name("size_bytes")
                .expect("size column")
                .as_primitive::<arrow::datatypes::Int64Type>();
            for row in 0..batch.num_rows() {
                intakes.push((
                    text("origin", row),
                    (text("backend", row), text("storage_path", row)),
                    text("state", row),
                    sizes.value(row),
                    text(vala_bifrost_redux::tables::storage::INTAKE_ID, row),
                ));
            }
        }
    }
    assert!(
        !intakes.is_empty(),
        "the stored object is a completed inventory fact: {intakes:?}"
    );
    let locations: BTreeSet<_> = intakes.iter().map(|intake| intake.1.clone()).collect();
    assert_eq!(
        locations.len(),
        1,
        "every fact names the one physical object: {intakes:?}"
    );
    for (origin, (_, stored), state, size, identity) in &intakes {
        assert_eq!(origin.as_deref(), Some("gateway_capture"));
        assert_eq!(stored.as_deref(), Some(path.full.as_str()));
        assert_eq!(state.as_deref(), Some("completed"));
        assert_eq!(
            *size,
            i64::try_from(PAYLOAD_OBJECT_BYTES.len()).expect("fits")
        );
        assert!(
            identity.as_deref().is_some_and(|id| id.ends_with(&digest)),
            "a fact's intake is the call that wrote the digest: {identity:?}"
        );
    }
    let parent = path.full.rsplit_once('/').expect("the key has a parent").0;
    let prefix = wyrd_storage::tenant_path::validate(parent, tenant).expect("the prefix validates");
    assert_eq!(
        state
            .storage
            .list_objects(&prefix)
            .await
            .expect("objects list")
            .len(),
        1,
        "two calls carrying identical bytes converge on one stored object"
    );

    let table = TableRef::new(BifrostNamespace::Gateway, "calls");
    let catalog = state.bifrost.catalog().expect("catalog");
    // The recording Scribe stands in for the pod's own, so nothing registered
    // the capture destination; register it here so the retrieval path resolves
    // the same table a real tenant has.
    catalog
        .ensure_builtin(
            tenant,
            vala_bifrost_redux::tables::builtin_table("gateway", "calls").expect("built-in table"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("the calls table registers");
    let table_uid = catalog
        .table_uid(&table, tenant)
        .await
        .expect("a lookup resolves the registered table without provisioning");
    let scoped = Permission {
        resource: Resource::BifrostQuery,
        action: Action::Read,
        scope: table.permission_scope(&table_uid),
    };
    let fetch = |caller: Caller, digest: String| {
        let state = state.clone();
        async move {
            super::routes::gateway_payload_object(
                State(state),
                caller,
                axum::extract::Path((serde::de::IgnoredAny, digest)),
            )
            .await
        }
    };
    let status = |result: Result<axum::response::Response, WyrdErrorResponse>| {
        result.expect_err("refused").into_response().status()
    };
    let unavailable = |result: Result<axum::response::Response, WyrdErrorResponse>| async move {
        let response = result.expect_err("refused").into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("problem reads");
        let body = String::from_utf8_lossy(&body).into_owned();
        assert!(
            !body.contains("payload-objects") && !body.contains(&tenant.to_string()),
            "no storage locator is exposed: {body}"
        );
    };
    let reader = invoker(
        tenant,
        2,
        [Permission::gateway_payload_read(), scoped.clone()],
    );
    let response = fetch(reader.clone(), digest.clone())
        .await
        .expect("an authorized reader retrieves the object");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body reads");
    assert_eq!(
        bytes.as_ref(),
        PAYLOAD_OBJECT_BYTES,
        "retrieval is byte-identical"
    );

    state
        .storage
        .put_object(
            &path,
            b"replaced-object-bytes".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the stored bytes are replaced under the digest key");
    unavailable(fetch(reader.clone(), digest.clone()).await).await;
    state
        .storage
        .put_object(
            &path,
            PAYLOAD_OBJECT_BYTES.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the original bytes are restored");
    let foreign_bytes = b"another-tenant-object-bytes";
    let foreign_digest = format!("sha256:{}", hex::encode(Sha256::digest(foreign_bytes)));
    state
        .storage
        .put_object(
            &object_path(
                fixture
                    .seed_additional_tenant("payload-foreign")
                    .await
                    .expect("another tenant seeds"),
                &foreign_digest,
            )
            .expect("the digest derives a key"),
            foreign_bytes.to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("another tenant's object is stored");
    assert_eq!(
        status(fetch(reader.clone(), foreign_digest).await),
        StatusCode::NOT_FOUND,
        "another tenant's object is concealed as absent"
    );

    assert_eq!(
        status(
            fetch(
                invoker(tenant, 3, [Permission::gateway_payload_read()]),
                digest.clone()
            )
            .await
        ),
        StatusCode::FORBIDDEN,
        "table-scoped query access is required as well"
    );
    assert_eq!(
        status(fetch(invoker(tenant, 4, [scoped.clone()]), digest.clone()).await),
        StatusCode::FORBIDDEN,
        "tenant-wide payload read is required as well"
    );
    assert_eq!(
        status(fetch(reader.clone(), format!("sha256:{}", "b".repeat(64))).await),
        StatusCode::NOT_FOUND,
        "an object that was never captured is simply absent"
    );

    state
        .storage
        .delete_object(&path)
        .await
        .expect("the bucket lifecycle expires the object");
    assert_eq!(
        status(fetch(reader.clone(), digest.clone()).await),
        StatusCode::NOT_FOUND,
        "an expired object returns the same stable not-found outcome"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        spent,
        "deleting the captured object refunds no provider spend"
    );
    assert!(
        published.contains(&digest),
        "the Bifrost reference outlives the object it names"
    );
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let unreadable = root.join(&path.full);
    std::os::unix::fs::symlink(&unreadable, &unreadable)
        .expect("a self-referencing link makes the object unreadable");
    unavailable(fetch(reader.clone(), digest.clone()).await).await;
    std::fs::remove_file(&unreadable).expect("the unreadable link is removed");
    let owner = fixture.superuser_pool().expect("superuser pool");
    sqlx::query("ALTER TABLE vala.bifrost_tables RENAME TO bifrost_tables_offline")
        .execute(&owner)
        .await
        .expect("the catalog table goes offline");
    // A node that already resolved the table keeps serving it from its
    // registration cache, so the outage is observed by a replica that has not.
    let cold = replica_with_fixture_catalog(&fixture, dispatch.clone()).await;
    unavailable(
        super::routes::gateway_payload_object(
            State(cold),
            reader.clone(),
            axum::extract::Path((serde::de::IgnoredAny, digest.clone())),
        )
        .await,
    )
    .await;
    sqlx::query("ALTER TABLE vala.bifrost_tables_offline RENAME TO bifrost_tables")
        .execute(&owner)
        .await
        .expect("the catalog table is restored");

    drain_gateway(&state).await;
    let decisions = audit_decisions(&scribe, tenant);
    let retrievals = decisions
        .iter()
        .filter(|(operation, _)| operation == "gateway.payload_object.get")
        .collect::<Vec<_>>();
    assert!(
        retrievals
            .iter()
            .any(|(_, outcome)| outcome.eq_ignore_ascii_case("allowed")),
        "every allowed retrieval is audited: {decisions:?}"
    );
    assert!(
        retrievals
            .iter()
            .any(|(_, outcome)| outcome.eq_ignore_ascii_case("denied")),
        "every denied retrieval is audited: {decisions:?}"
    );

    let failing = replica(&fixture, dispatch.clone()).await;
    warm(&failing, [tenant]).await;
    failing
        .storage
        .put_object(
            &prefix,
            b"not a directory".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("the blocker writes where the object directory must go");
    let (failing, unpublished) = RecordingScribe::attach(failing);
    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let unaffected = GatewayInvocation::new(&failing)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("unavailable storage never fails the call");
    drain_gateway(&failing).await;
    assert!(
        matches!(&unaffected.body, ResponseBody::Media(answer) if answer.bytes == PAYLOAD_OBJECT_BYTES),
        "the caller's answer is unchanged"
    );
    assert_eq!(
        unpublished.calls().len(),
        1,
        "unavailable payload storage still stages the call's metadata"
    );
    assert!(
        !unpublished.published().contains("sha256:"),
        "the metadata row references no unstored object"
    );
}

/// Proves selected generated speech reaches the governed object store: the
/// caller receives the relayed bytes unchanged, the published row carries one
/// typed reference, the object is byte-identical and retrievable through both
/// grants, and speech whose response is unselected keeps no object.
///
/// # Panics
///
/// Panics when a fixture fails, a call fails, bytes differ, the reference or
/// object is missing, or unselected speech is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_selected_speech_persists_one_retrievable_object() {
    const SPOKEN: &[u8] = b"ID3\x04spoken-speech-bytes";
    const UNSELECTED: &[u8] = b"ID3\x04unselected-speech-bytes";
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    for (voice, bytes) in [("alloy", SPOKEN), ("echo", UNSELECTED)] {
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .and(body_partial_json(json!({"voice": voice})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes.to_vec(), "audio/mpeg"))
            .mount(&upstream)
            .await;
    }
    let (state, scribe) = RecordingScribe::attach(
        replica_with_fixture_catalog(
            &fixture,
            Arc::new(
                wyrd_gateway::HttpProviderDispatch::new(
                    skald_providers::EndpointPolicy::new(false),
                    wyrd_gateway::BuiltinEndpoints::default(),
                )
                .expect("gateway dispatch builds"),
            ),
        )
        .await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("speech").expect("name"),
            serde_json::from_value(json!({
                "name": "speech",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": "none",
                "capabilities": ["audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let capture = |fields: BTreeSet<GatewayPayloadField>| {
        let gateway = &gateway;
        let admin = &admin;
        async move {
            gateway
                .put_capture(
                    admin,
                    GatewayCapturePolicyWrite {
                        mode: GatewayCaptureMode::Payload,
                        payload_fields: fields,
                    },
                )
                .await
                .expect("payload policy stores");
        }
    };
    let speak = |voice: &'static str| {
        let state = state.clone();
        async move {
            let response = super::routes::audio_speech(
                State(state),
                Ok(invoker(tenant, 1, [open_access()])),
                None,
                Ok(JsonBody::from(
                    json!({"model": "speech/speech", "input": "hi", "voice": voice}),
                )),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("audio reads")
        }
    };

    capture(BTreeSet::from([GatewayPayloadField::Request])).await;
    assert_eq!(speak("echo").await.as_ref(), UNSELECTED);
    capture(BTreeSet::from([GatewayPayloadField::Response])).await;
    assert_eq!(
        speak("alloy").await.as_ref(),
        SPOKEN,
        "caller bytes are unchanged"
    );
    drain_gateway(&state).await;

    let digest_of = |bytes: &[u8]| format!("sha256:{}", hex::encode(Sha256::digest(bytes)));
    let digest = digest_of(SPOKEN);
    let published = scribe.published();
    assert!(published.contains(&digest), "{published}");
    assert!(!published.contains("spoken-speech-bytes"), "{published}");
    let unselected = object_path(tenant, &digest_of(UNSELECTED)).expect("key derives");
    assert!(
        matches!(
            state.storage.get_object(&unselected).await,
            Err(wyrd_storage::StorageError::ObjectNotFound { .. })
        ),
        "unselected speech keeps no object"
    );

    let table = TableRef::new(BifrostNamespace::Gateway, "calls");
    let catalog = state.bifrost.catalog().expect("catalog");
    catalog
        .ensure_builtin(
            tenant,
            vala_bifrost_redux::tables::builtin_table("gateway", "calls").expect("built-in table"),
            wyrd_spec::auth::Attribution::unresolved(),
        )
        .await
        .expect("the calls table registers");
    let table_uid = catalog
        .table_uid(&table, tenant)
        .await
        .expect("the registered table resolves");
    let reader = invoker(
        tenant,
        2,
        [
            Permission::gateway_payload_read(),
            Permission {
                resource: Resource::BifrostQuery,
                action: Action::Read,
                scope: table.permission_scope(&table_uid),
            },
        ],
    );
    let response = super::routes::gateway_payload_object(
        State(state.clone()),
        reader,
        axum::extract::Path((serde::de::IgnoredAny, digest)),
    )
    .await
    .expect("an authorized reader retrieves the speech object");
    assert_eq!(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads")
            .as_ref(),
        SPOKEN,
        "the stored speech is byte-identical"
    );
}

/// Proves captured generated speech keeps its memory charge from the relay's
/// clean end until the capture settles: while its object read is parked the
/// bytes stay counted against gateway work; a failed payload store drops the
/// payload, stages the metadata row, and returns the charge, and an unparked
/// capture stages its row with
/// the outbox taking the charge over, so process memory returns to its
/// starting use once delivered, never charged twice or left behind.
///
/// # Panics
///
/// Panics when a fixture fails, a call fails, the captured bytes go uncounted
/// while storage holds them, a row's staging differs, or any charge outlives
/// the drained capture.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn captured_speech_stays_charged_until_its_capture_settles() {
    use wyrd_runtime::resources::Workload;
    let spoken = vec![7_u8; 64 * 1024];
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(spoken.clone(), "audio/mpeg"))
        .mount(&upstream)
        .await;
    let (state, scribe) = RecordingScribe::attach(
        replica_with_fixture_catalog(
            &fixture,
            Arc::new(
                wyrd_gateway::HttpProviderDispatch::new(
                    skald_providers::EndpointPolicy::new(false),
                    wyrd_gateway::BuiltinEndpoints::default(),
                )
                .expect("gateway dispatch builds"),
            ),
        )
        .await,
    );
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("speech").expect("name"),
            serde_json::from_value(json!({
                "name": "speech",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": "none",
                "capabilities": ["audio"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&spoken)));
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let fifo = root.join(
        &object_path(tenant, &digest)
            .expect("the digest derives a key")
            .full,
    );
    std::fs::create_dir_all(fifo.parent().expect("the key has a parent")).expect("parent creates");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "the parked object path is a FIFO");
    let workloads = state.resources.workloads().clone();
    let memory = state.resources.memory().clone();
    let speak = || {
        let state = state.clone();
        let spoken = spoken.clone();
        async move {
            let response = super::routes::audio_speech(
                State(state),
                Ok(invoker(tenant, 1, [open_access()])),
                None,
                Ok(JsonBody::from(
                    json!({"model": "speech/speech", "input": "hi", "voice": "alloy"}),
                )),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            let delivered = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("audio reads");
            assert_eq!(
                delivered.as_ref(),
                spoken.as_slice(),
                "caller bytes are unchanged"
            );
        }
    };
    drain_gateway(&state).await;
    let idle = memory.used();

    speak().await;
    // The capture's object read blocks opening the FIFO until a writer opens
    // it, so the capture cannot settle and its charge must still be held.
    assert!(
        workloads.workload_bytes(Workload::Gateway) >= spoken.len() as u64,
        "captured speech stays charged while storage holds it"
    );
    // Opening the write end returns once the read has opened the FIFO; the
    // read then finds no stored bytes and the capture fails its storage.
    let path = fifo.clone();
    tokio::task::spawn_blocking(move || {
        drop(
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .expect("the FIFO opens"),
        );
    })
    .await
    .expect("the writer opens");
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        1,
        "a failed payload store still stages the call's metadata"
    );
    assert!(
        !scribe.published().contains(&digest),
        "the metadata row references no unstored object"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        memory.used(),
        idle,
        "the dropped capture returns its charge"
    );

    std::fs::remove_file(&fifo).expect("the parked path is removed");
    speak().await;
    drain_gateway(&state).await;
    assert!(
        scribe.published().contains(&digest),
        "the stored capture stages its row"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        memory.used(),
        idle,
        "the delivered row's charge, taken over once, returns"
    );
}

/// Proves post-response capture work is bounded by the admitted call's
/// absolute deadline. With the captured object's storage read parked on a
/// FIFO, the call still answers, its payload is dropped once as
/// unavailable when the deadline passes, only the metadata row is staged,
/// and the capture task ends so tracked gateway work drains while the dependency is still
/// parked.
///
/// # Panics
///
/// Panics when a call fails, a parked capture outlives the call's deadline,
/// or a row is delivered.
#[tokio::test]
async fn gateway_capture_work_ends_at_the_call_deadline() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) =
        RecordingScribe::attach(replica_with_fixture_catalog(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let deadline = Duration::from_millis(500);
    let dropped = "wyrd_gateway_capture_total{outcome=unavailable}";

    // Object get: the selected answer's object path is a FIFO no writer opens.
    GatewayAdministration::new(&state)
        .put_capture(
            &admin(tenant),
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(PAYLOAD_OBJECT_BYTES))
    );
    let wyrd_storage::settings::BackendConfig::Local { root } = state.storage.backend_config()
    else {
        panic!("the test replica stores locally");
    };
    let fifo = root.join(
        &object_path(tenant, &digest)
            .expect("the digest derives a key")
            .full,
    );
    std::fs::create_dir_all(fifo.parent().expect("the key has a parent")).expect("parent creates");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo runs");
    assert!(made.success(), "the parked object path is a FIFO");
    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let answered = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, deadline))
        .await
        .expect("a parked object read never fails the call");
    assert!(
        matches!(&answered.body, ResponseBody::Media(answer) if answer.bytes == PAYLOAD_OBJECT_BYTES),
        "the caller's answer is unchanged"
    );
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        1,
        "the call's metadata row is still staged"
    );
    assert!(
        !scribe.published().contains(&digest),
        "the metadata row references no unstored object"
    );
    assert!(
        recorder.series.lock().expect("series").contains(dropped),
        "the expired payload is dropped as unavailable"
    );
    // Release the blocking reader still parked on the FIFO.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("the FIFO opens"),
    );
}

/// Proves capture follows the policy admitted with each call: disabling
/// capture while a `Metadata` call is in flight records that call under the
/// `Metadata` version, and only calls admitted afterwards record the
/// `Disabled` version, each still as a metadata row.
///
/// # Panics
/// Panics when the Postgres fixture, a seed or call, or an assertion fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_capture_policy_change_affects_only_later_admissions() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let gateway = GatewayAdministration::new(&state);
    let write = |mode| GatewayCapturePolicyWrite {
        mode,
        payload_fields: BTreeSet::new(),
    };
    gateway
        .put_capture(&admin(tenant), write(GatewayCaptureMode::Metadata))
        .await
        .expect("metadata policy stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let call = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(10));

    dispatch.push(Step::Park(completed(100, 50)));
    let in_flight = tokio::spawn({
        let state = state.clone();
        let caller = caller.clone();
        let request = call();
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, request)
                .await
        }
    });
    dispatch.entered.notified().await;
    gateway
        .put_capture(&admin(tenant), write(GatewayCaptureMode::Disabled))
        .await
        .expect("disabled policy stores");
    dispatch.release.notify_one();
    let first = in_flight
        .await
        .expect("call task joins")
        .expect("the call admitted under Metadata completes");

    dispatch.push(Step::Return(completed(100, 50)));
    let second = GatewayInvocation::new(&state)
        .invoke(&caller, call())
        .await
        .expect("the call admitted under Disabled completes");
    drain_gateway(&state).await;
    assert_eq!(
        scribe.rows(),
        4,
        "both admissions deliver their call row and attempt span"
    );
    let version = |call_id| self::captured(&scribe, call_id)["capture_policy_version"].clone();
    let (metadata, disabled) = (version(first.call_id), version(second.call_id));
    assert_ne!(
        metadata, disabled,
        "each row records the policy admitted with its call"
    );
    assert!(
        metadata.as_u64().expect("a version") < disabled.as_u64().expect("a version"),
        "the in-flight call keeps the earlier Metadata version"
    );
}

/// Recorder keeping every registered metric series and each gauge's value.
#[derive(Default)]
struct SeriesRecorder {
    /// Every registered series rendered as `name{label=value,...}`.
    series: Mutex<BTreeSet<String>>,
    /// Gauge values by rendered series.
    gauges: Mutex<HashMap<String, Arc<metrics::atomics::AtomicU64>>>,
}

impl SeriesRecorder {
    /// Records `key` and returns its rendered series.
    fn register(&self, key: &metrics::Key) -> String {
        let mut labels = key
            .labels()
            .map(|label| format!("{}={}", label.key(), label.value()))
            .collect::<Vec<_>>();
        labels.sort();
        let rendered = format!("{}{{{}}}", key.name(), labels.join(","));
        self.series.lock().expect("series").insert(rendered.clone());
        rendered
    }

    /// Current value of the gauge `series`, or zero when never registered.
    fn gauge(&self, series: &str) -> f64 {
        self.gauges
            .lock()
            .expect("gauges")
            .get(series)
            .map_or(0.0, |value| {
                f64::from_bits(value.load(std::sync::atomic::Ordering::Relaxed))
            })
    }
}

impl metrics::Recorder for SeriesRecorder {
    /// Ignores descriptions.
    fn describe_counter(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores descriptions.
    fn describe_gauge(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Ignores descriptions.
    fn describe_histogram(
        &self,
        _: metrics::KeyName,
        _: Option<metrics::Unit>,
        _: metrics::SharedString,
    ) {
    }
    /// Records the series of a counter.
    fn register_counter(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Counter {
        self.register(key);
        metrics::Counter::noop()
    }
    /// Records the series of a gauge and tracks its value.
    fn register_gauge(&self, key: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
        let series = self.register(key);
        metrics::Gauge::from_arc(Arc::clone(
            self.gauges
                .lock()
                .expect("gauges")
                .entry(series)
                .or_default(),
        ))
    }
    /// Records the series of a histogram.
    fn register_histogram(
        &self,
        key: &metrics::Key,
        _: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        self.register(key);
        metrics::Histogram::noop()
    }
}

/// Shared buffer receiving formatted trace output.
#[derive(Clone, Default)]
struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl TraceBuffer {
    /// Everything written so far.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("trace buffer")).into_owned()
    }
}

impl std::io::Write for TraceBuffer {
    /// Appends formatted trace output.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("trace buffer")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    /// Nothing is buffered outside the shared vector.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TraceBuffer {
    type Writer = Self;

    /// Hands out a handle to the shared buffer.
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Integrated security and observability proof over a real provider adapter
/// and credential: the provider credential never appears in a response,
/// error, log, trace, metric, audit record, ledger entry, published Bifrost
/// batch, or public configuration response, even when the provider echoes
/// it in a refusal or under innocuous nested keys of a successful buffered or
/// streamed answer, whose caller bytes stay unchanged while selected capture
/// keeps the scrubbed content. An image encoding it as base64 in a value or
/// member name keeps its caller bytes but publishes no row or object, and a
/// non-JSON refusal holding it as plain base64 or a base64 `data:` URL relays
/// only its status and persists neither. Disabled capture keeps the operational traces
/// and still records metadata;
/// metrics use only closed labels and the active-calls gauge returns to zero;
/// one call's ingress, authorization, routing, admission, execution, attempt,
/// translation, accounting, and capture spans share its `gateway.call` span.
/// A stream settles to its terminal result: a completed stream succeeds, a
/// truncated one fails after output, in the ledger, metrics, and the closed
/// `outcome`, `failure_class`, and `error.code` fields of its call and attempt
/// spans. A dropped stream's cancellation is proven against a held upstream by
/// `adapter::tests::dropping_a_stream_aborts_the_upstream_request`, since a
/// finite mock body can end before the drop is observed.
///
/// # Panics
///
/// Panics when a fixture fails or a leak, label, gauge, correlation, capture,
/// or terminal-result assertion differs.
#[tokio::test]
async fn gateway_observations_are_bounded_correlated_and_secret_free() {
    use std::fmt::Write as _;
    const CANARY: &str = "sk-gateway-canary-5e1d";
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::CLOSE)
            .finish(),
    );

    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"user": "echo"})))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": {
            "message": format!("Incorrect API key provided: {CANARY}"),
            "type": "invalid_request_error",
        }})))
        .with_priority(1)
        .mount(&upstream)
        .await;
    let echoing = |user: &str, template: ResponseTemplate| {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({"user": user})))
            .respond_with(template)
            .with_priority(1)
    };
    echoing(
        "nested",
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "nested-marker", "object": "chat.completion", "choices": [],
            "system_fingerprint": {"note": format!("echo {CANARY}")},
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        })),
    )
    .mount(&upstream)
    .await;
    let stream_frame = format!(
        "data: {{\"id\":\"stream-marker\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{CANARY}\"}}}}]}}\n\n"
    );
    echoing(
        "streamed",
        ResponseTemplate::new(200).set_body_raw(
            format!("{stream_frame}data: [DONE]\n\n"),
            "text/event-stream",
        ),
    )
    .mount(&upstream)
    .await;
    echoing(
        "truncated",
        ResponseTemplate::new(200).set_body_raw(stream_frame.clone(), "text/event-stream"),
    )
    .mount(&upstream)
    .await;
    let encoded = base64::engine::general_purpose::STANDARD.encode(CANARY);
    for (user, body) in [
        ("plain-refusal", encoded.clone()),
        ("url-refusal", format!("data:text/plain;base64,{encoded}")),
    ] {
        echoing(
            user,
            ResponseTemplate::new(401).set_body_raw(body, "text/plain"),
        )
        .mount(&upstream)
        .await;
    }
    let encoded_image = json!({"created": 1, "data": [{
        "b64_json": base64::engine::general_purpose::STANDARD.encode(format!("PNG{CANARY}PNG")),
        "revised_prompt": "encoded-marker",
    }]})
    .to_string();
    let keyed_image =
        json!({"created": 1, "data": [{encoded.as_str(): "keyed-marker"}]}).to_string();
    for (prompt, answer) in [("a cat", &encoded_image), ("a key", &keyed_image)] {
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(body_partial_json(json!({"prompt": prompt})))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(answer.clone(), "application/json"),
            )
            .mount(&upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", format!("Bearer {CANARY}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "ds-1", "object": "chat.completion", "choices": [],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        })))
        .mount(&upstream)
        .await;
    let secret = tempfile::NamedTempFile::new().expect("secret file");
    std::fs::write(secret.path(), format!("{CANARY}\n")).expect("secret writes");
    let (state, scribe) =
        RecordingScribe::attach(test_state(&fixture).await.with_owners_for_test(|owners| {
            owners.gateway = crate::components::gateway::Gateway::new(
                crate::config::GatewayConfig {
                    endpoints: wyrd_gateway::BuiltinEndpoints::default(),
                    price_catalog: crate::config::GatewayPriceCatalogConfig::offline_for_test(),
                    credential_bindings: std::collections::BTreeMap::from([(
                        wyrd_spec::ids::CredentialBindingName::new("canary-file").expect("binding"),
                        crate::config::GatewayCredentialBinding {
                            secret: wyrd_spec::security::SecretRef::File {
                                path: secret.path().display().to_string(),
                            },
                            assignment: wyrd_gateway::CredentialAssignment {
                                host: Some("127.0.0.1".to_owned()),
                                ..super::pg_administration_tests::assigned(tenant, "deepseek")
                            },
                        },
                    )]),
                    secret_backends: std::collections::BTreeMap::new(),
                },
                GatewayEngine::new(
                    CredentialResolver::default(),
                    DeploymentHealth::default(),
                    Arc::new(
                        wyrd_gateway::HttpProviderDispatch::new(
                            skald_providers::EndpointPolicy::new(false),
                            wyrd_gateway::BuiltinEndpoints::default(),
                        )
                        .expect("gateway dispatch builds"),
                    ),
                ),
                None,
            );
        }));
    let state = serving(state).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_credential(
            &admin,
            &wyrd_spec::ids::ProviderCredentialName::new("canary-key").expect("name"),
            serde_json::from_value(json!({
                "name": "canary-key", "provider": "deepseek",
                "source": {"environment": {"binding": "canary-file"}}
            }))
            .expect("credential decodes"),
        )
        .await
        .expect("credential stores");
    gateway
        .put_deployment(
            &admin,
            &ProviderDeploymentName::new("deepseek").expect("name"),
            serde_json::from_value(json!({
                "name": "deepseek",
                "adapter": {"openai_compatible": {"base_url": format!("{}/v1", upstream.uri())}},
                "auth": {"bearer": {"credential": "canary-key"}},
                "capabilities": ["chat_completions", "images"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let caller = invoker(
        tenant,
        7,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("deepseek").expect("name"),
        })],
    );
    let call = |user: &str| GatewayCallRequest {
        operation: GatewayOperation::ChatCompletions,
        ingress: IngressDialect::OpenAi,
        model: model("deepseek/deepseek-chat"),
        fallback: None,
        body: json!({
            "model": "deepseek/deepseek-chat",
            "user": user,
            "messages": [{"role": "user", "content": "hi"}],
        })
        .into(),
        media: None,
        batch: None,
        deployment: None,
        stream: false,
        usage_bound: None,
        timeout: Duration::from_secs(10),
        subject: None,
        prompt_provider: None,
    };
    let invocation = GatewayInvocation::new(&state);

    let disabled = invocation
        .invoke(&caller, call("disabled"))
        .await
        .expect("disabled call completes");
    drain_gateway(&state).await;
    let disabled_traces = traces.text();
    for span in ["gateway.call", "gateway.attempt", "gateway.account"] {
        assert!(
            disabled_traces.contains(span),
            "Disabled capture keeps the {span} span: {disabled_traces}"
        );
    }
    assert!(
        disabled_traces.contains("gateway.capture"),
        "Disabled capture still records the call's metadata"
    );

    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([
                    GatewayPayloadField::Request,
                    GatewayPayloadField::Response,
                ]),
            },
        )
        .await
        .expect("payload policy stores");
    let answered = invocation
        .invoke(&caller, call("answered"))
        .await
        .expect("captured call completes");
    let echoed = invocation
        .invoke(&caller, call("echo"))
        .await
        .expect("a provider refusal is relayed");
    assert_eq!(echoed.status, 401);
    let nested = invocation
        .invoke(&caller, call("nested"))
        .await
        .expect("a nested echo answers");
    assert!(
        matches!(&nested.body, ResponseBody::Json(raw) if raw.get().contains(CANARY)),
        "the caller's successful answer is unchanged: {:?}",
        nested.body
    );
    let stream = |user: &str| {
        let mut request = call(user);
        request.stream = true;
        let mut body = std::mem::take(&mut request.body).into_tree();
        body["stream"] = json!(true);
        request.body = body.into();
        request
    };
    let mut streams = Vec::new();
    for user in ["streamed", "truncated"] {
        let response = invocation
            .invoke(&caller, stream(user))
            .await
            .expect("the stream opens");
        let ResponseBody::Events(mut events) = response.body else {
            panic!("event stream expected: {:?}", response.body);
        };
        while events.recv().await.is_some() {}
        drop(events);
        streams.push(response.call_id);
    }
    for (prompt, answer) in [("a cat", &encoded_image), ("a key", &keyed_image)] {
        let image = invocation
            .invoke(
                &caller,
                GatewayCallRequest {
                    operation: GatewayOperation::Images,
                    body: json!({"model": "deepseek/deepseek-chat", "prompt": prompt}).into(),
                    media: Some(wyrd_gateway::MediaRequest {
                        route: wyrd_gateway::OpenAiMediaRoute::ImageGenerations,
                        files: Vec::new(),
                    }),
                    ..call("image")
                },
            )
            .await
            .expect("an image encoding the credential answers");
        assert!(
            matches!(&image.body, ResponseBody::Json(raw) if raw.get() == answer.as_str()),
            "the caller's {prompt} image answer is unchanged: {:?}",
            image.body
        );
    }
    let mut encoded_refusals = String::new();
    for user in ["plain-refusal", "url-refusal"] {
        let refusal = invocation
            .invoke(&caller, call(user))
            .await
            .expect("a non-JSON refusal is relayed");
        assert_eq!(refusal.status, 401);
        let _ = write!(encoded_refusals, "{:?}", refusal.body);
    }
    assert!(
        encoded_refusals.contains("HTTP 401") && !encoded_refusals.contains(&encoded),
        "a non-JSON refusal encoding the credential relays only its status: {encoded_refusals}"
    );
    let refused = invocation
        .invoke(&invoker(tenant, 8, []), call("denied"))
        .await
        .expect_err("an unauthorized caller is refused");
    drain_gateway(&state).await;

    let published = scribe.published();
    for marker in [
        "Incorrect API key provided",
        "nested-marker",
        "stream-marker",
    ] {
        assert!(
            published.contains(marker),
            "the scrubbed {marker} content was published, so absence below is meaningful"
        );
    }
    let encoded_digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(format!("PNG{CANARY}PNG")))
    );
    let refusal_digest = format!("sha256:{}", hex::encode(Sha256::digest(CANARY)));
    assert!(
        !published.contains("encoded-marker")
            && !published.contains("keyed-marker")
            && !published.contains(&encoded)
            && !published.contains(&encoded_digest)
            && !published.contains(&refusal_digest),
        "an answer encoding the credential publishes no row or reference: {published}"
    );
    for digest in [&encoded_digest, &refusal_digest] {
        assert!(
            matches!(
                state
                    .storage
                    .get_object(&object_path(tenant, digest).expect("key derives"))
                    .await,
                Err(wyrd_storage::StorageError::ObjectNotFound { .. })
            ),
            "an answer encoding the credential stores no object {digest}"
        );
    }
    let audit: Vec<String> = scribe
        .audit_decisions()
        .iter()
        .filter(|decision| decision.tenant == tenant)
        .map(|decision| format!("{decision:?}"))
        .collect();
    assert!(!audit.is_empty(), "authorization decisions were audited");
    let configuration = serde_json::to_string(&(
        gateway.credentials(&admin).await.expect("credentials read"),
        gateway.deployments(&admin).await.expect("deployments read"),
        gateway.capture(&admin).await.expect("capture policy reads"),
    ))
    .expect("configuration serializes");
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let logs = traces.text();
    for (surface, text) in [
        (
            "responses other than the echoing answers",
            format!("{:?}{:?}{:?}", disabled.body, answered.body, echoed.body),
        ),
        ("errors", format!("{refused:?}{refused}")),
        ("logs and traces", logs.clone()),
        ("metrics", series.clone()),
        ("audit", audit.join("\n")),
        ("bifrost", published),
        ("configuration", configuration),
    ] {
        assert!(
            !text.contains(CANARY),
            "{surface} leak the credential: {text}"
        );
    }

    let allowed = [
        "class",
        "code",
        "currency",
        "direction",
        "operation",
        "outcome",
        "phase",
        "point",
        "result",
        "stream",
    ];
    let tenant_text = tenant.to_string();
    let call_text = answered.call_id.as_uuid().to_string();
    for line in series
        .lines()
        .filter(|line| line.starts_with("wyrd_gateway_"))
    {
        let labels = line
            .split_once('{')
            .map_or("", |(_, rest)| rest.trim_end_matches('}'));
        for label in labels.split(',').filter(|label| !label.is_empty()) {
            let (key, value) = label.split_once('=').expect("label pair");
            assert!(allowed.contains(&key), "unbounded label {key} in {line}");
            assert!(
                !value.contains(&tenant_text)
                    && !value.contains(&call_text)
                    && !value.contains("deepseek"),
                "tenant, call, or model value in {line}"
            );
        }
    }
    for name in [
        "wyrd_gateway_requests_total",
        "wyrd_gateway_attempts_total",
        "wyrd_gateway_time_to_first_byte_seconds",
        "wyrd_gateway_queue_delay_seconds",
        "wyrd_gateway_refusals_total",
        "wyrd_gateway_routing_total",
        "wyrd_gateway_tokens_total",
        "wyrd_gateway_capture_total",
    ] {
        assert!(series.contains(name), "{name} is recorded: {series}");
    }
    assert_eq!(recorder.gauge("wyrd_gateway_active_calls{}"), 0.0);

    let correlated = logs
        .lines()
        .filter(|line| line.contains(&format!("call_id={call_text}")))
        .collect::<Vec<_>>()
        .join("\n");
    for span in [
        "gateway.authorize",
        "gateway.route",
        "gateway.admit",
        "gateway.execute",
        "gateway.attempt",
        "gateway.translate",
        "gateway.account",
        "gateway.capture",
    ] {
        assert!(
            correlated.contains(span),
            "{span} is linked under the answered call's gateway.call span: {correlated}"
        );
    }

    // Close lines of `name` spans whose line contains `scope`.
    let closes = |scope: &str, name: &str| {
        logs.lines()
            .filter(|line| line.contains(scope) && line.contains(": close"))
            .filter(|line| {
                // The closing span is the last `name{fields}` group of the path.
                line.split_once("}: ")
                    .and_then(|(path, _)| path.rsplit("}:").next()?.split_once('{'))
                    .is_some_and(|(span, _)| span.rsplit([':', ' ']).next() == Some(name))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let expected = [
        (answered.call_id, GatewayCallOutcome::Succeeded, None, None),
        (
            echoed.call_id,
            GatewayCallOutcome::Failed,
            Some("rejected"),
            Some("WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"),
        ),
        (streams[0], GatewayCallOutcome::Succeeded, None, None),
        (
            streams[1],
            GatewayCallOutcome::Failed,
            Some("after_output"),
            Some("WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"),
        ),
    ];
    for (call_id, outcome, class, code) in expected {
        let name = wyrd_gateway::outcome_name(outcome);
        let field = |key: &str, value: &str| format!("{key}={value:?}");
        let scope = format!("call_id={}", call_id.as_uuid());
        let attempt = closes(&scope, "gateway.attempt");
        let call = closes(&scope, "gateway.call");
        assert_eq!((attempt.len(), call.len()), (1, 1), "{logs}");
        assert!(attempt[0].contains(&field("outcome", name)), "{attempt:?}");
        assert_eq!(
            class.map(|class| attempt[0].contains(&field("failure_class", class))),
            class.map(|_| true),
            "{attempt:?}"
        );
        assert!(call[0].contains(&field("outcome", name)), "{call:?}");
        assert!(
            call[0].contains(&format!("request_id={}", caller.request_id)),
            "the call span carries the admitting request: {call:?}"
        );
        assert!(
            code.map_or(!call[0].contains("error.code"), |code| call[0]
                .contains(&field("error.code", code))),
            "{call:?}"
        );
        let row = captured(&scribe, call_id);
        assert_eq!(row["outcome"], json!(outcome), "{row}");
        assert!(
            series.contains(&format!(
                "wyrd_gateway_requests_total{{operation=chat_completions,outcome={name}}}"
            )),
            "{series}"
        );
    }
    let refused_call = closes("error.code=", "gateway.call")
        .iter()
        .any(|line| line.contains("outcome=\"failed\""));
    assert!(
        refused_call,
        "a refusal before execution records its failed outcome and code: {logs}"
    );
}

/// Batch listing reads one bounded, grant-pruned page: batches of the
/// `granted` deployment `dep-b` lie before and between the batches of `dep-a`,
/// which no snapshot entry restricts, yet each page returns the right visible
/// batches, a usable `last_id`, and `has_more` after exactly one audited
/// decision per distinct listed model, never one for an unreachable model.
/// An exact model grant and an `all` grant see only `dep-a`; `all` beside a
/// `dep-b/b` grant and a `dep-b` deployment grant reach `dep-b` too; another
/// tenant's batch is never listed.
///
/// # Panics
///
/// Panics when a fixture fails, a page lists the wrong batches or `has_more`,
/// or the audited decision count differs.
#[tokio::test]
async fn gateway_batch_listing_is_one_bounded_pruned_read() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, Scripted::shared()).await);
    GatewayAdministration::new(&state)
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("dep-b").expect("name"),
            serde_json::from_value(json!({
                "name": "dep-b",
                "adapter": {"openai_compatible": {"base_url": "https://acme.example/v1"}},
                "auth": "none",
                "capabilities": ["batches"],
                "access": "granted",
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let other = fixture
        .seed_additional_tenant("gateway-batch-list-other")
        .await
        .expect("other tenant");
    // Another tenant's newest `dep-a/a` batch 500.
    let mut conn = fixture.tenant_conn_for(other).await.expect("tenant conn");
    let foreign = GatewayBatchRow {
        batch_id: Uuid::from_u128(500),
        file_id: Uuid::from_u128(500),
        model: "dep-a/a".to_owned(),
        deployment: "dep".to_owned(),
        upstream_batch_id: None,
        batch: None,
    };
    assert!(
        claim_gateway_batch(&mut conn, &foreign, "500")
            .await
            .expect("claim")
    );
    assert!(
        record_gateway_batch(
            &mut conn,
            foreign.batch_id,
            "up-500",
            &json!({"id": "up-500", "object": "batch", "status": "completed"}),
        )
        .await
        .expect("record")
    );
    conn.commit().await.expect("foreign batch commits");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    // Granted batches 401..=403 precede, and 101..=220 lie between, the
    // unrestricted batches 300, 250 and 50.
    let visible = [300_u128, 250, 50];
    for (id, served) in (101..=220)
        .chain(401..=403)
        .map(|id| (id, "dep-b/b"))
        .chain(visible.map(|id| (id, "dep-a/a")))
    {
        let row = GatewayBatchRow {
            batch_id: Uuid::from_u128(id),
            file_id: Uuid::from_u128(id),
            model: served.to_owned(),
            deployment: "dep".to_owned(),
            upstream_batch_id: None,
            batch: None,
        };
        assert!(
            claim_gateway_batch(&mut conn, &row, &id.to_string())
                .await
                .expect("claim")
        );
        assert!(
            record_gateway_batch(
                &mut conn,
                row.batch_id,
                &format!("up-{id}"),
                &json!({"id": format!("up-{id}"), "object": "batch", "status": "completed"}),
            )
            .await
            .expect("record")
        );
    }
    conn.commit().await.expect("batches commit");
    let list = |caller: Caller, after: Option<String>, limit: u32| {
        let state = state.clone();
        async move {
            let listed = super::routes::list_batches(
                State(state),
                Ok(caller),
                Ok(axum::extract::Query(
                    wyrd_spec::gateway::openai::GatewayBatchListQuery {
                        after,
                        limit: Some(limit),
                    },
                )),
            )
            .await;
            assert_eq!(listed.status(), StatusCode::OK);
            body_json(listed).await
        }
    };
    let ids = |listed: &Value| {
        listed["data"]
            .as_array()
            .expect("data")
            .iter()
            .map(|batch| batch["id"].as_str().expect("id").to_owned())
            .collect::<Vec<_>>()
    };
    let public = |id: u128| format!("batch_{}", Uuid::from_u128(id).simple());
    let decisions = || async {
        // The invoke decision is staged on the gateway tracker, so it is
        // readable once that tracker drains.
        drain_gateway(&state).await;
        audit_decisions(&scribe, tenant).len()
    };

    let before = decisions().await;
    // An exact grant and an `all` grant page through `dep-a` alone.
    for (n, grant) in [(1, model_access("dep-a/a")), (2, open_access())] {
        let caller = invoker(tenant, n, [grant]);
        let first = list(caller.clone(), None, 2).await;
        assert_eq!(ids(&first), [public(300), public(250)], "{first}");
        assert_eq!(first["last_id"], public(250).as_str());
        assert_eq!(first["has_more"], true);
        let second = list(caller, first["last_id"].as_str().map(str::to_owned), 2).await;
        assert_eq!(ids(&second), [public(50)], "{second}");
        assert_eq!(second["has_more"], false);
    }
    assert_eq!(
        decisions().await,
        before + 4,
        "one decision for dep-a/a per page"
    );

    // `all` beside an exact `dep-b/b` grant reaches the granted batches too.
    let mixed = invoker(tenant, 3, [open_access(), model_access("dep-b/b")]);
    let page = list(mixed, None, 5).await;
    let expected = [403, 402, 401, 300, 250].map(public);
    assert_eq!(ids(&page), expected, "{page}");
    assert_eq!(page["has_more"], true);
    assert_eq!(
        decisions().await,
        before + 6,
        "one decision per listed model"
    );

    // A `dep-b` deployment grant reaches only `dep-b`.
    let scoped = invoker(
        tenant,
        4,
        [Permission::gateway_invoke(GatewayAccess::Deployment {
            deployment: ProviderDeploymentName::new("dep-b").expect("name"),
        })],
    );
    let page = list(scoped, None, 3).await;
    assert_eq!(ids(&page), [403, 402, 401].map(public), "{page}");
    assert_eq!(page["has_more"], true);

    // Another tenant's newer batch never appears.
    let page = list(invoker(tenant, 5, [open_access()]), None, 100).await;
    assert_eq!(ids(&page), visible.map(public), "{page}");
    assert_eq!(page["has_more"], false);
    assert_eq!(decisions().await, before + 8);
    drain_gateway(&state).await;
}

/// Every terminal call and attempt closes with classifiable span evidence:
/// refusals before execution (authorization, validation, routing, and drain)
/// close their `gateway.call` span with `failed` or, for drain,
/// `cancelled` plus the stable code; buffered and opened-stream calls that
/// time out or are cancelled in flight close both the call and the attempt
/// with that outcome and the stable code. A native stream whose provider
/// holds the connection open after `[DONE]` settles promptly as a success,
/// delivers no later byte, and records a matching captured row, request metric,
/// selected capture, and call and attempt spans.
///
/// # Panics
///
/// Panics when a fixture fails, a call returns the wrong result, or a close
/// line, captured row, metric, or capture differs from the terminal result.
#[tokio::test]
async fn gateway_terminal_spans_classify_every_call_and_attempt() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(FmtSpan::CLOSE)
            .finish(),
    );
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch: Arc<dyn ProviderDispatch> = Arc::new(
        wyrd_gateway::HttpProviderDispatch::new(
            skald_providers::EndpointPolicy::new(false),
            wyrd_gateway::BuiltinEndpoints::default(),
        )
        .expect("gateway dispatch builds"),
    );
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, Arc::clone(&dispatch)).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    gateway
        .put_capture(
            &admin,
            GatewayCapturePolicyWrite {
                mode: GatewayCaptureMode::Payload,
                payload_fields: BTreeSet::from([GatewayPayloadField::Response]),
            },
        )
        .await
        .expect("payload policy stores");
    // Deploys `<name>/<name>` against a provider that sends `frame` and holds.
    let held = |name: &'static str, frame: &'static str| {
        let gateway = &gateway;
        let admin = &admin;
        async move {
            let (port, upstream, received) = held_upstream(frame).await;
            gateway
                .put_deployment(
                    admin,
                    &ProviderDeploymentName::new(name).expect("name"),
                    serde_json::from_value(json!({
                        "name": name,
                        "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                        "auth": "none",
                        "capabilities": ["chat_completions"],
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
            (upstream, received)
        }
    };
    let call = |name: &str, stream: bool| {
        let mut request = request(&format!("{name}/{name}"), None, Duration::from_secs(2));
        request.stream = stream;
        let mut body = std::mem::take(&mut request.body).into_tree();
        body["stream"] = json!(stream);
        request.body = body.into();
        request
    };
    let caller = |n: u128| invoker(tenant, n, [open_access()]);
    let invocation = GatewayInvocation::new(&state);
    let deadline = wyrd_gateway::outcome_error_code(GatewayCallOutcome::TimedOut);
    let unavailable = wyrd_gateway::outcome_error_code(GatewayCallOutcome::Cancelled);
    // (caller, call outcome, call code, attempt outcome when one ran)
    let mut expected = Vec::new();

    let (upstream, _) = held(
        "held-done",
        "data: {\"id\":\"held-marker\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\ndata: {\"id\":\"late-marker\"}\n\n",
    )
    .await;
    let done = caller(1);
    let response = invocation
        .invoke(&done, call("held-done", true))
        .await
        .expect("the held stream opens");
    let done_call = response.call_id;
    let ResponseBody::Events(mut events) = response.body else {
        panic!("event stream expected: {:?}", response.body);
    };
    let mut delivered = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(frame) = events.recv().await {
            delivered.extend_from_slice(&frame.expect("the stream terminates cleanly"));
        }
    })
    .await
    .expect("the stream settles at its terminator, before its deadline");
    let delivered = String::from_utf8(delivered).expect("utf-8");
    assert!(
        delivered.ends_with("data: [DONE]\n\n") && !delivered.contains("late-marker"),
        "{delivered}"
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((done, GatewayCallOutcome::Succeeded, None, Some(None)));

    let (upstream, _) = held("held-buffered-timeout", "data: {}\n\n").await;
    let timed_out = caller(2);
    let error = invocation
        .invoke(&timed_out, call("held-buffered-timeout", false))
        .await
        .expect_err("a held buffered call times out");
    assert!(
        matches!(error, WyrdError::GatewayDeadlineExceeded { .. }),
        "{error:?}"
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((
        timed_out,
        GatewayCallOutcome::TimedOut,
        deadline,
        Some(deadline),
    ));

    let (upstream, received) = held("held-buffered-cancel", "data: {}\n\n").await;
    let cancelled = caller(3);
    let token = CancellationToken::new();
    let cancelling = {
        let token = token.clone();
        tokio::spawn(async move {
            received.notified().await;
            token.cancel();
        })
    };
    let failure = invocation
        .run(&cancelled, call("held-buffered-cancel", false), &token)
        .await
        .expect_err("a cancelled buffered call fails");
    cancelling.await.expect("cancellation task");
    assert!(
        matches!(failure.error, WyrdError::ServiceUnavailable { .. }),
        "{:?}",
        failure.error
    );
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    expected.push((
        cancelled,
        GatewayCallOutcome::Cancelled,
        unavailable,
        Some(unavailable),
    ));

    for (n, name, outcome, code) in [
        (
            4,
            "held-stream-timeout",
            GatewayCallOutcome::TimedOut,
            deadline,
        ),
        (
            5,
            "held-stream-cancel",
            GatewayCallOutcome::Cancelled,
            unavailable,
        ),
    ] {
        let (upstream, _) = held(name, "data: {\"choices\":[]}\n\n").await;
        let stream_caller = caller(n);
        let token = CancellationToken::new();
        let response = invocation
            .run(&stream_caller, call(name, true), &token)
            .await
            .expect("the held stream opens");
        let ResponseBody::Events(mut events) = response.body else {
            panic!("event stream expected: {:?}", response.body);
        };
        events.recv().await.expect("first frame").expect("frame");
        if outcome == GatewayCallOutcome::Cancelled {
            token.cancel();
        }
        while events.recv().await.is_some() {}
        assert!(upstream.await.expect("upstream task"), "upstream closed");
        expected.push((stream_caller, outcome, code, Some(code)));
    }

    let unauthorized = invoker(tenant, 6, []);
    let error = invocation
        .invoke(
            &unauthorized,
            request("dep-a/a", None, Duration::from_secs(2)),
        )
        .await
        .expect_err("an unauthorized call is refused");
    expected.push((
        unauthorized,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));
    let invalid = caller(7);
    let error = invocation
        .invoke(&invalid, request("dep-a/a", None, Duration::MAX))
        .await
        .expect_err("an out-of-range timeout is refused");
    assert!(
        matches!(error, WyrdError::GatewayInvalidRequest { .. }),
        "{error:?}"
    );
    expected.push((
        invalid,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));
    let unroutable = caller(8);
    let mut pinned = request("dep-a/a", None, Duration::from_secs(2));
    pinned.deployment = Some(ProviderDeploymentName::new("missing").expect("name"));
    let error = invocation
        .invoke(&unroutable, pinned)
        .await
        .expect_err("a pin no deployment matches is refused");
    assert!(
        matches!(error, WyrdError::GatewayModelUnavailable { .. }),
        "{error:?}"
    );
    expected.push((
        unroutable,
        GatewayCallOutcome::Failed,
        Some(error.code()),
        None,
    ));

    drain_gateway(&state).await;
    let drained = caller(10);
    state.shutdown_token.cancel();
    let error = invocation
        .invoke(&drained, request("dep-a/a", None, Duration::from_secs(2)))
        .await
        .expect_err("a draining server refuses");
    expected.push((
        drained,
        GatewayCallOutcome::Cancelled,
        Some(error.code()),
        None,
    ));

    let logs = traces.text();
    let closes = |scope: &str, name: &str| {
        logs.lines()
            .filter(|line| line.contains(scope) && line.contains(": close"))
            .filter(|line| {
                line.split_once("}: ")
                    .and_then(|(path, _)| path.rsplit("}:").next()?.split_once('{'))
                    .is_some_and(|(span, _)| span.rsplit([':', ' ']).next() == Some(name))
            })
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let field = |key: &str, value: &str| format!("{key}={value:?}");
    for (caller, outcome, code, attempt) in expected {
        let scope = format!("request_id={}", caller.request_id);
        let name = wyrd_gateway::outcome_name(outcome);
        let calls = closes(&scope, "gateway.call");
        assert_eq!(calls.len(), 1, "{scope}: {logs}");
        assert!(calls[0].contains(&field("outcome", name)), "{calls:?}");
        assert_eq!(
            calls[0].contains("error.code="),
            code.is_some(),
            "{calls:?}"
        );
        if let Some(code) = code {
            assert!(calls[0].contains(&field("error.code", code)), "{calls:?}");
        }
        let attempts = closes(&scope, "gateway.attempt");
        match attempt {
            None => assert!(attempts.is_empty(), "{attempts:?}"),
            Some(attempt_code) => {
                assert_eq!(attempts.len(), 1, "{scope}: {logs}");
                assert!(
                    attempts[0].contains(&field("outcome", name)),
                    "{attempts:?}"
                );
                assert_eq!(
                    attempt_code.map(|code| attempts[0].contains(&field("error.code", code))),
                    attempt_code.map(|_| true),
                    "{attempts:?}"
                );
            }
        }
    }

    let row = captured(&scribe, done_call);
    assert_eq!(row["outcome"], "succeeded", "{row}");
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        series
            .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=succeeded}"),
        "{series}"
    );
    let published = scribe.published();
    assert!(
        published.contains("held-marker") && !published.contains("late-marker"),
        "the capture holds exactly the delivered events"
    );
    drain_gateway(&state).await;
}

/// Background usage persistence combines servers' contributions and never
/// counts a charge twice: a buffered call answers, and its request metric and
/// published Metadata call row say `succeeded`, while persistence of its
/// settlement is refused; the refused batch keeps its charges and the next
/// synchronization commits its spend total once; a replayed (uncertain)
/// write of the same absolute rows and totals adds nothing; two
/// servers' window tokens accumulate rather than overwrite; and a call ended
/// by its deadline frees its local concurrency for the next call.
///
/// Persistence is refused by a `NOT VALID` check constraint on the fixture's
/// own database refusing any spend.
///
/// # Panics
///
/// Panics when a fixture or the fault fails, an answered call fails, or a
/// metric series, published row, log line, persisted window, or spend
/// total differs from those outcomes.
#[tokio::test]
async fn background_usage_reconciles_retries_and_remote_updates() {
    let recorder = SeriesRecorder::default();
    let _metrics = metrics::set_default_local_recorder(&recorder);
    let traces = TraceBuffer::default();
    let _traces = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(traces.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (first, second) = (Scripted::shared(), Scripted::shared());
    let (a, scribe) = RecordingScribe::attach(replica(&fixture, first.clone()).await);
    let b = replica(&fixture, second.clone()).await;
    let limit = serde_json::to_value(GatewayLimit {
        subject: GatewayLimitSubject::Tenant,
        target: GatewayPolicyTarget::All,
        requests_per_minute: None,
        tokens_per_minute: NonZeroU64::new(1_000_000),
        concurrent_calls: NonZeroU64::new(1),
    })
    .expect("limit encodes");
    configure(&a, tenant, json!([limit]), daily_budget("1"), "reject").await;
    capture_metadata(&a, tenant).await;
    GatewayAdministration::new(&b).warm(tenant).await;
    let caller = invoker(tenant, 1, [open_access()]);
    let bounded = || request("dep-a/a", Some((1000, 500)), Duration::from_secs(30));

    let superuser = fixture.superuser_pool().expect("superuser pool");
    sqlx::query(
        "ALTER TABLE wyrd.gateway_usage_spend ADD CONSTRAINT settlement_fault \
         CHECK (spend = 0) NOT VALID",
    )
    .execute(&superuser)
    .await
    .expect("settlement fault installs");
    first.push(Step::Return(completed(10, 5)));
    let response = GatewayInvocation::new(&a)
        .invoke(&caller, bounded())
        .await
        .expect("refused persistence never fails the answered call");
    assert_eq!(response.status, 200);
    drain_gateway(&a).await;
    assert!(
        traces
            .text()
            .contains("gateway usage synchronization failed"),
        "the refused persistence is logged"
    );
    let series = recorder
        .series
        .lock()
        .expect("series")
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        series
            .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=succeeded}")
            && !series
                .contains("wyrd_gateway_requests_total{operation=chat_completions,outcome=failed}"),
        "{series}"
    );
    let row = captured(&scribe, response.call_id);
    assert!(
        row["outcome"] == "succeeded" && row["usage"].is_array(),
        "{row}"
    );
    assert_eq!(
        day_spend(&fixture, tenant).await,
        GatewayCost::parse("0").expect("cost"),
        "nothing settled is persisted while refused"
    );

    sqlx::query("ALTER TABLE wyrd.gateway_usage_spend DROP CONSTRAINT settlement_fault")
        .execute(&superuser)
        .await
        .expect("settlement fault removes");
    persist(&a).await;
    persist(&a).await;
    let settled = GatewayCost::parse("0.00006").expect("cost");
    assert_eq!(day_spend(&fixture, tenant).await, settled, "committed once");
    assert_eq!(window_tokens(&fixture, tenant).await, 15);

    // An uncertain commit is retried with the same absolute rows and totals.
    {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let rows: Vec<(Uuid, chrono::DateTime<Utc>, i64, i64)> = sqlx::query_as(
            "SELECT server_id, window_start, requests, tokens FROM wyrd.gateway_usage_windows",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("windows read");
        let (server_id, window_start, requests, tokens) = rows[0];
        let key = serde_json::to_value((GatewayLimitSubject::Tenant, GatewayPolicyTarget::All))
            .expect("key encodes")
            .to_string();
        let spend: Vec<wyrd_sql::queries::gateway_admission::GatewayBudgetSpend> = sqlx::query_as(
            "SELECT subject, target, period_start, period_end, spend::text AS spend \
                 FROM wyrd.gateway_usage_spend",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("spend reads");
        wyrd_sql::queries::gateway_admission::sync_gateway_usage(
            &mut conn,
            &wyrd_sql::queries::gateway_admission::GatewayUsageWrite {
                server_id,
                windows: &[wyrd_sql::queries::gateway_admission::GatewayUsageWindow {
                    limit_key: key,
                    window_start,
                    requests,
                    tokens,
                }],
                window_floor: window_start,
                concurrency: &[],
                concurrency_lease_seconds: 30.0,
                spend: &spend,
                publish: true,
            },
        )
        .await
        .expect("replay writes");
        conn.commit().await.expect("replay commits");
    }
    assert_eq!(
        day_spend(&fixture, tenant).await,
        settled,
        "a replay adds no spend"
    );
    assert_eq!(
        window_tokens(&fixture, tenant).await,
        15,
        "a replay adds nothing"
    );

    second.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&b)
        .invoke(&caller, bounded())
        .await
        .expect("the other server admits");
    drain_gateway(&b).await;
    assert_eq!(
        window_tokens(&fixture, tenant).await,
        30,
        "servers' contributions accumulate"
    );

    first.push(Step::Hang);
    let error = GatewayInvocation::new(&a)
        .invoke(
            &caller,
            request("dep-a/a", Some((10, 10)), Duration::from_millis(300)),
        )
        .await
        .expect_err("the attempt outlives the deadline");
    assert!(
        matches!(error, WyrdError::GatewayDeadlineExceeded { .. }),
        "{error:?}"
    );
    drain_gateway(&a).await;
    first.push(Step::Return(completed(10, 5)));
    GatewayInvocation::new(&a)
        .invoke(&caller, bounded())
        .await
        .expect("an ended call frees its concurrency");
    drain_gateway(&a).await;
}

/// One public inference ingress that reads the `wyrd-gateway-fallback`
/// header, with the built-in deployments that serve it.
#[derive(Debug, Clone, Copy)]
enum FallbackIngress {
    /// `POST /v1/chat/completions` served by `openai`.
    ChatCompletions,
    /// `POST /v1/responses` served by `openai`.
    Responses,
    /// `POST /v1/messages` served by `anthropic`.
    AnthropicMessages,
    /// `POST /v1beta/models/{deployment}/{model}:generateContent` served by `gemini`.
    GeminiGenerateContent,
}

impl FallbackIngress {
    /// Every ingress the header applies to.
    const ALL: [Self; 4] = [
        Self::ChatCompletions,
        Self::Responses,
        Self::AnthropicMessages,
        Self::GeminiGenerateContent,
    ];

    /// Model name of this ingress's deployment `suffix`; `a` always fails
    /// upstream and `b` always answers.
    fn model(self, suffix: &str) -> String {
        let family = match self {
            Self::ChatCompletions | Self::Responses => "gpt",
            Self::AnthropicMessages => "claude",
            Self::GeminiGenerateContent => "gemini",
        };
        format!("{family}-{suffix}")
    }

    /// Address of deployment `suffix`, which serves the model of its own name.
    ///
    /// # Panics
    /// Panics when the fixed names stop forming a valid address.
    fn model_ref(self, suffix: &str) -> ModelRef {
        model(&self.address(suffix))
    }

    /// `<deployment>/<model>` address of deployment `suffix`.
    fn address(self, suffix: &str) -> String {
        let name = self.model(suffix);
        format!("{name}/{name}")
    }

    /// Calls this ingress's handler for model `a` with `headers`.
    ///
    /// # Panics
    /// Panics when this ingress address names no deployment.
    async fn call(
        self,
        state: &AppState,
        caller: Result<Caller, WyrdErrorResponse>,
        headers: HeaderMap,
    ) -> Response {
        let state = State(state.clone());
        let requested = self.address("a");
        let messages = json!([{"role": "user", "content": "hi"}]);
        match self {
            Self::ChatCompletions => {
                let body = json!({"model": requested, "messages": messages});
                super::routes::chat_completions(
                    state,
                    caller,
                    None,
                    headers,
                    Ok(JsonBody::from(body)),
                )
                .await
            }
            Self::Responses => {
                let body = json!({"model": requested, "input": "hi"});
                super::routes::responses(state, caller, None, headers, Ok(JsonBody::from(body)))
                    .await
            }
            Self::AnthropicMessages => {
                let body = json!({"model": requested, "max_tokens": 8, "messages": messages});
                super::ingress::anthropic_messages(
                    state,
                    caller,
                    None,
                    headers,
                    Ok(JsonBody::from(body)),
                )
                .await
            }
            Self::GeminiGenerateContent => {
                let body = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
                super::ingress::gemini_generate_content(
                    state,
                    caller,
                    None,
                    axum::extract::Path(
                        requested
                            .split_once('/')
                            .map(|(deployment, model)| {
                                (deployment.to_owned(), format!("{model}:generateContent"))
                            })
                            .expect("a gateway address names its deployment"),
                    ),
                    axum::extract::RawQuery(None),
                    headers,
                    Ok(JsonBody::from(body)),
                )
                .await
            }
        }
    }

    /// Stable Wyrd code of this ingress's error envelope `body`.
    fn code(self, body: &Value) -> Value {
        match self {
            Self::ChatCompletions | Self::Responses | Self::AnthropicMessages => {
                body["error"]["code"].clone()
            }
            Self::GeminiGenerateContent => body["error"]["details"][0]["reason"].clone(),
        }
    }
}

/// Mounts the upstream answers of every [`FallbackIngress`]: each `a` model
/// refuses retryably with `503` and each `b` model answers.
async fn mount_fallback_upstream(upstream: &MockServer) {
    let chat = json!({"id": "c-1", "object": "chat.completion", "choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
    let response = json!({"id": "r-1", "object": "response", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}});
    let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-b", "content": [], "stop_reason": "end_turn", "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 1}});
    let generated = json!({"candidates": [], "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2}});
    let refused = ResponseTemplate::new(503)
        .set_body_json(json!({"error": {"message": "overloaded", "type": "server_error"}}));
    for (route, answer) in [
        ("/v1/chat/completions", chat),
        ("/v1/responses", response),
        ("/v1/messages", message),
    ] {
        let family = if route == "/v1/messages" {
            "claude"
        } else {
            "gpt"
        };
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_partial_json(json!({"model": format!("{family}-a")})))
            .respond_with(refused.clone())
            .mount(upstream)
            .await;
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_partial_json(json!({"model": format!("{family}-b")})))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-a:generateContent"))
        .respond_with(refused)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1beta/models/gemini-b:generateContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(generated))
        .mount(upstream)
        .await;
}

/// Encodes `candidates` as a `wyrd-gateway-fallback` header map.
///
/// # Panics
/// Panics when the override cannot be serialized or its unpadded base64url
/// encoding is not a valid header value; both hold for every model reference.
fn fallback_headers(candidates: &[ModelRef]) -> HeaderMap {
    let fallback = GatewayFallbackOverride {
        candidates: candidates.to_vec(),
    };
    let value = fallback.to_header_value().expect("override encodes");
    let mut headers = HeaderMap::new();
    headers.insert(
        FALLBACK_HEADER,
        value.parse().expect("base64url is a header value"),
    );
    headers
}

/// Proves every public inference ingress consumes `wyrd-gateway-fallback`.
///
/// Without the header a failing model gets only tenant policy, which has no
/// fallback, so nothing reaches model `b`. With an override naming `b` the
/// call completes on `b`, and no provider ever sees the header. A malformed,
/// empty, repeated, oversized, empty-list, or self-referential value is
/// refused with `WYRD_GATEWAY_400_INVALID_REQUEST` naming `fallback` and
/// dispatches nothing, and authentication is reported before the header.
///
/// # Panics
/// Panics when the fixture, administration, a status, an envelope, or an
/// upstream expectation fails.
#[tokio::test]
async fn public_ingress_fallback_override() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let upstream = MockServer::start().await;
    mount_fallback_upstream(&upstream).await;
    let root = url::Url::parse(&upstream.uri()).expect("mock url");
    let mut openai = root.clone();
    openai.set_path("/v1");
    let dispatch = wyrd_gateway::HttpProviderDispatch::new(
        skald_providers::EndpointPolicy::new(false),
        wyrd_gateway::BuiltinEndpoints {
            openai: Some(openai),
            anthropic: Some(root.clone()),
            gemini: Some(root.clone()),
            vertex: Some(root.clone()),
            jev: Some(root),
        },
    )
    .expect("gateway dispatch builds");
    let state = managed_replica(&fixture, Some(seeded_kms(1, &[])), Arc::new(dispatch)).await;
    let admin = admin(tenant);
    let gateway = GatewayAdministration::new(&state);
    for (provider, auth, capabilities, served) in [
        (
            "openai",
            json!({"bearer": {"credential": "openai-key"}}),
            json!(["chat_completions", "responses"]),
            "gpt",
        ),
        (
            "anthropic",
            json!({"api_key_header": {"header": "x-api-key", "credential": "anthropic-key"}}),
            json!(["chat_completions"]),
            "claude",
        ),
        (
            "gemini",
            json!({"api_key_header": {"header": "x-goog-api-key", "credential": "gemini-key"}}),
            json!(["chat_completions"]),
            "gemini",
        ),
    ] {
        let credential = format!("{provider}-key");
        gateway
            .put_credential(
                &admin,
                &ProviderCredentialName::new(&credential).expect("credential name"),
                serde_json::from_value(json!({
                    "name": credential,
                    "provider": provider,
                    "source": {"managed_secret": {"secret": "sk-upstream"}},
                }))
                .expect("credential decodes"),
            )
            .await
            .expect("credential stores");
        for suffix in ["a", "b"] {
            let name = format!("{served}-{suffix}");
            gateway
                .put_deployment(
                    &admin,
                    &ProviderDeploymentName::new(&name).expect("name"),
                    serde_json::from_value(json!({
                        "name": name,
                        "adapter": provider,
                        "auth": auth,
                        "capabilities": capabilities,
                    }))
                    .expect("deployment decodes"),
                )
                .await
                .expect("deployment stores");
        }
    }
    gateway
        .put_governance(
            &admin,
            serde_json::from_value(json!({
                "limits": [], "budgets": [], "pricing": [], "unknown_cost": "allow_unpriced",
            }))
            .expect("governance decodes"),
        )
        .await
        .expect("governance stores");
    let caller = invoker(tenant, 11, [open_access()]);
    let reached = |requests: &[Request], name: &str| {
        requests.iter().any(|request| {
            request.url.path().contains(name)
                || serde_json::from_slice::<Value>(&request.body)
                    .is_ok_and(|body| body["model"] == name)
        })
    };

    for ingress in FallbackIngress::ALL {
        let b = ingress.model("b");
        let earlier = upstream.received_requests().await.expect("recording").len();
        let unmodified = ingress
            .call(&state, Ok(caller.clone()), HeaderMap::new())
            .await;
        assert_ne!(unmodified.status(), StatusCode::OK, "{ingress:?}");
        let requests = upstream.received_requests().await.expect("recording");
        assert!(
            !reached(&requests[earlier..], &b),
            "{ingress:?}: without the header only tenant policy applies"
        );

        let overridden = ingress
            .call(
                &state,
                Ok(caller.clone()),
                fallback_headers(&[ingress.model_ref("b")]),
            )
            .await;
        let status = overridden.status();
        assert_eq!(
            status,
            StatusCode::OK,
            "{ingress:?} {}",
            body_json(overridden).await
        );
        let requests = upstream.received_requests().await.expect("recording");
        assert!(
            reached(&requests[earlier..], &b),
            "{ingress:?}: the override reaches b"
        );

        let encode = |document: Value| URL_SAFE_NO_PAD.encode(document.to_string());
        let requested = json!({"deployment": ingress.model("a"), "model": ingress.model("a")});
        let refused = [
            ("malformed", vec!["%%%".to_owned()]),
            ("empty value", vec![String::new()]),
            ("repeated", {
                let value = fallback_headers(&[ingress.model_ref("b")])[FALLBACK_HEADER]
                    .to_str()
                    .expect("ascii")
                    .to_owned();
                vec![value.clone(), value]
            }),
            ("oversized", vec!["A".repeat(8 * 1024 + 1)]),
            ("empty list", vec![encode(json!({"candidates": []}))]),
            (
                "self-referential",
                vec![encode(json!({"candidates": [requested]}))],
            ),
        ];
        for (case, values) in refused {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(FALLBACK_HEADER, value.parse().expect("header value"));
            }
            let dispatched = upstream.received_requests().await.expect("recording").len();
            let answer = ingress.call(&state, Ok(caller.clone()), headers).await;
            assert_eq!(
                answer.status(),
                StatusCode::BAD_REQUEST,
                "{ingress:?} {case}"
            );
            let body = body_json(answer).await;
            assert_eq!(
                ingress.code(&body),
                "WYRD_GATEWAY_400_INVALID_REQUEST",
                "{ingress:?} {case}: {body}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("fallback")),
                "{ingress:?} {case}: {body}"
            );
            if matches!(
                ingress,
                FallbackIngress::ChatCompletions | FallbackIngress::Responses
            ) {
                assert_eq!(body["error"]["param"], "fallback", "{ingress:?} {case}");
            }
            assert_eq!(
                upstream.received_requests().await.expect("recording").len(),
                dispatched,
                "{ingress:?} {case}: a refused header dispatches nothing"
            );
        }

        let unauthenticated = ingress
            .call(
                &state,
                Err(WyrdErrorResponse::from(WyrdError::Unauthenticated {
                    message: "missing token".to_owned(),
                    details: json!({}),
                })),
                fallback_headers(&[]),
            )
            .await;
        assert_eq!(
            unauthenticated.status(),
            StatusCode::UNAUTHORIZED,
            "{ingress:?}: authentication precedes the header"
        );
    }

    let requests = upstream.received_requests().await.expect("recording");
    assert!(
        requests
            .iter()
            .all(|request| !request.headers.contains_key(FALLBACK_HEADER)),
        "the header never reaches a provider"
    );
    drain_gateway(&state).await;
}

/// An Agent call through the in-process caller starts only on a deployment
/// whose adapter its Prompt provider is compatible with: an OpenAI Prompt is
/// refused on the Anthropic deployment before dispatch, yet the same Agent
/// call on an OpenAI-compatible deployment still falls back to that
/// Anthropic deployment by tenant policy, and a direct client's OpenAI call
/// to it keeps protocol translation.
///
/// # Panics
/// Panics when a setup step fails, the refusal differs, or a call is
/// dispatched to an unexpected deployment.
#[tokio::test]
async fn gateway_agent_calls_start_only_on_a_compatible_adapter() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let gateway = GatewayAdministration::new(&state);
    let claude: ProviderDeployment = serde_json::from_value(json!({
        "name": "claude", "adapter": "anthropic", "auth": "none",
        "capabilities": ["chat_completions"],
    }))
    .expect("deployment decodes");
    gateway
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("claude").expect("name"),
            claude,
        )
        .await
        .expect("deployment stores");
    gateway
        .put_fallback(
            &admin(tenant),
            serde_json::from_value(
                json!({"rules": [{"scope": "global", "candidates": [model("claude/m")]}]}),
            )
            .expect("fallback decodes"),
        )
        .await
        .expect("fallback stores");
    let caller = invoker(tenant, 1, [open_access()]);
    let agent = super::ServerWyrdGatewayCaller::new(state.clone(), caller.clone());
    let native = skald_spec::ProviderRequest::OpenAiChatCompletion(
        serde_json::from_value(json!({"model": "m", "max_tokens": 4,
                "messages": [{"role": "user", "content": "hi"}]}))
        .expect("chat request"),
    );
    let chat = |requested: &str| skald_agent::WyrdGatewayCall {
        request: &native,
        model: model(requested),
        provider: skald_spec::ProviderName::OpenAi,
        timeout: Duration::from_secs(10),
    };
    // Dispatch answers in the caller's dialect, as a translating adapter does.
    let answer = || AttemptResult::Completed {
        body: ResponseBody::Json(
            serde_json::value::to_raw_value(&json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}}]
            }))
            .expect("json")
            .into(),
        ),
        usage: usage(1, 1),
        capture: None,
    };

    let refused =
        skald_agent::WyrdGatewayCaller::call(&agent, chat("claude/m"), &CancellationToken::new())
            .await
            .expect_err("an OpenAI Prompt cannot start on an Anthropic deployment");
    match refused {
        skald_providers::ProviderError::RemoteProblem(problem) => {
            assert_eq!(problem.code, "WYRD_GATEWAY_400_INVALID_REQUEST");
        }
        other => panic!("unexpected refusal: {other:?}"),
    }
    assert!(dispatch.seen().is_empty(), "the refusal precedes dispatch");

    dispatch.push(Step::Return(failed(1, 0)));
    dispatch.push(Step::Return(answer()));
    skald_agent::WyrdGatewayCaller::call(&agent, chat("dep-a/a"), &CancellationToken::new())
        .await
        .expect("a compatible start falls back across adapters");
    assert_eq!(dispatch.seen(), ["dep-a", "claude"]);

    dispatch.push(Step::Return(answer()));
    GatewayInvocation::new(&state)
        .invoke(
            &caller,
            GatewayCallRequest {
                body: json!({"model": "claude/m", "max_tokens": 4,
                    "messages": [{"role": "user", "content": "hi"}]})
                .into(),
                ..request("claude/m", None, Duration::from_secs(10))
            },
        )
        .await
        .expect("a direct client call keeps protocol translation");
    assert_eq!(dispatch.seen(), ["dep-a", "claude", "claude"]);
}

/// The chat call to `dep-a/a` sending `request` within `timeout`.
fn chat(
    request: &skald_spec::ProviderRequest,
    timeout: Duration,
) -> skald_agent::WyrdGatewayCall<'_> {
    skald_agent::WyrdGatewayCall {
        request,
        model: model("dep-a/a"),
        provider: skald_spec::ProviderName::OpenAi,
        timeout,
    }
}

/// A lane-bound Agent call spends one budget across its lane wait and its
/// gateway call. With the lane's only permit held, a short call times out
/// within its budget and nothing is dispatched. A call admitted after
/// waiting out half its budget reaches the provider with only the remainder
/// as its deadline, so a provider that never answers ends the call by the
/// original deadline rather than a full budget after admission. A cancelled
/// wait ends at once. A call admitted after a lane wait reaches the provider
/// with the deadline fixed before its lane wait. A bound that passes once
/// preparation and a capture slot are in hand refuses the
/// call before its ledger write, uncaptured, with its completed invoke
/// decisions still audited. No expiry
/// or cancellation keeps a permit, the gateway captures each expired call as
/// timed out, and the next call is answered.
///
/// # Panics
/// Panics when a setup step fails, a wait outlives its budget, a call is
/// dispatched while the lane is held or past its deadline, a dispatched
/// deadline is not the one fixed before the lane wait, a passed bound is
/// admitted, a permit is kept, an expired call is not captured, or a
/// cancelled call is not accounted as cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lane_wait_spends_the_agent_call_budget() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let (state, scribe) = RecordingScribe::attach(replica(&fixture, dispatch.clone()).await);
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    capture_metadata(&state, tenant).await;
    let permits = Arc::new(Semaphore::new(1));
    let agent =
        super::ServerWyrdGatewayCaller::new(state.clone(), invoker(tenant, 1, [open_access()]))
            .admitted("queued", Arc::clone(&permits));
    let native = Arc::new(skald_spec::ProviderRequest::OpenAiChatCompletion(
        serde_json::from_value(json!({"model": "a", "max_tokens": 4,
                "messages": [{"role": "user", "content": "hi"}]}))
        .expect("chat request"),
    ));
    let call = |timeout: Duration| {
        let (agent, native) = (agent.clone(), Arc::clone(&native));
        async move {
            skald_agent::WyrdGatewayCaller::call(
                &agent,
                chat(&native, timeout),
                &CancellationToken::new(),
            )
            .await
        }
    };

    let held = Arc::clone(&permits)
        .try_acquire_owned()
        .expect("the lane's only permit");
    let waited = tokio::time::Instant::now();
    let expired = tokio::time::timeout(Duration::from_secs(10), call(Duration::from_millis(300)))
        .await
        .expect("the lane wait ends")
        .expect_err("a call whose lane stays held times out");
    let waited = waited.elapsed();
    assert!(
        (Duration::from_millis(300)..Duration::from_secs(1)).contains(&waited),
        "the lane wait ends at the call's own budget, after {waited:?}"
    );
    assert!(
        matches!(expired, skald_providers::ProviderError::Timeout { .. }),
        "{expired:?}"
    );
    assert!(dispatch.seen().is_empty(), "nothing is dispatched");
    assert_eq!(permits.available_permits(), 0, "the wait took no permit");

    // The lane is still held, so the call waits; its cancelled token ends the
    // wait well inside its long budget.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let waited = tokio::time::Instant::now();
    let abandoned = skald_agent::WyrdGatewayCaller::call(
        &agent,
        chat(&native, Duration::from_secs(30)),
        &cancelled,
    )
    .await
    .expect_err("a cancelled lane wait ends the call");
    assert!(
        matches!(abandoned, skald_providers::ProviderError::Timeout { .. })
            && waited.elapsed() < Duration::from_secs(5),
        "{abandoned:?} after {:?}",
        waited.elapsed()
    );
    assert!(
        dispatch.seen().is_empty(),
        "a cancelled wait dispatches nothing"
    );
    assert_eq!(
        permits.available_permits(),
        0,
        "the cancelled wait took no permit"
    );

    // The lane opens halfway through the budget and the provider never
    // answers, so the call ends at the deadline fixed before its lane wait.
    let budget = Duration::from_secs(2);
    dispatch.push(Step::Hang);
    let started = tokio::time::Instant::now();
    let waiting = tokio::spawn(call(budget));
    // Elapsed time is the measured quantity: the call spends half its budget
    // waiting for the lane before it is dispatched.
    tokio::time::sleep(budget / 2).await;
    drop(held);
    let expired = waiting
        .await
        .expect("the call joins")
        .expect_err("a provider that never answers times out");
    let ended = started.elapsed();
    match expired {
        skald_providers::ProviderError::RemoteProblem(problem) => {
            assert_eq!(problem.code, "WYRD_GATEWAY_504_DEADLINE_EXCEEDED");
        }
        other => panic!("unexpected expiry: {other:?}"),
    }
    let deadlines = dispatch.deadlines.lock().expect("deadlines").clone();
    assert_eq!(dispatch.seen(), ["dep-a"]);
    assert!(
        (started + budget..=started + budget + budget / 8).contains(&deadlines[0]),
        "the provider's deadline is the one fixed before the lane wait, not the \
         remainder after admission"
    );
    assert!(
        ended < budget + budget / 4,
        "the call ended after {ended:?}"
    );
    assert_eq!(permits.available_permits(), 1, "the expiry kept no permit");
    drain_gateway(&state).await;
    let outcomes: Vec<Value> = scribe
        .calls()
        .into_iter()
        .map(|row| row["outcome"].clone())
        .collect();
    assert_eq!(
        outcomes,
        ["timed_out"],
        "GatewayInvocation accounts the expired call"
    );

    dispatch.push(Step::Return(AttemptResult::Completed {
        body: ResponseBody::Json(
            serde_json::value::to_raw_value(&json!({
                "id": "chatcmpl-test", "object": "chat.completion", "created": 0, "model": "a",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}}]
            }))
            .expect("json")
            .into(),
        ),
        usage: usage(1, 1),
        capture: None,
    }));
    call(Duration::from_secs(10))
        .await
        .expect("the next call is admitted and answered");
    assert_eq!(dispatch.seen(), ["dep-a", "dep-a"]);
    assert_eq!(permits.available_permits(), 1);
    drain_gateway(&state).await;

    // With the replica's snapshot and policy caches warm, preparation and an
    // open capture slot complete without waiting, so a bound that has already
    // passed reaches the check before the ledger write: the call is refused
    // there, never admitted, executed, or captured. The lane's nested calls
    // never read resource policies, so the policy cache is warmed here.
    warm(&state, [tenant]).await;
    let captured = scribe.calls().len();
    let decisions = audit_decisions(&scribe, tenant).len();
    let failure = GatewayInvocation::new(&state)
        .bounded(tokio::time::Instant::now())
        .run(
            &invoker(tenant, 1, [open_access()]),
            request("dep-a/a", None, Duration::from_secs(10)),
            &CancellationToken::new(),
        )
        .await
        .expect_err("a call whose bound passed refuses");
    assert!(
        matches!(failure.error, WyrdError::GatewayDeadlineExceeded { .. })
            && !failure.settled
            && !failure.dispatched,
        "the passed bound refuses before admission: {:?}",
        failure.error
    );
    drain_gateway(&state).await;
    assert_eq!(
        scribe.calls().len(),
        captured + 1,
        "a call refused before the ledger is recorded once, as a refusal"
    );
    assert_eq!(
        scribe.calls().last().map(|row| row["refused"].clone()),
        Some(json!(true))
    );
    assert_eq!(dispatch.seen().len(), 2, "nor dispatched");
    assert_eq!(
        audit_decisions(&scribe, tenant)[decisions..],
        [
            ("gateway.invoke".to_owned(), "allowed".to_owned()),
            ("gateway.invoke".to_owned(), "allowed".to_owned()),
        ],
        "its completed requested and fallback invoke decisions stay audited"
    );

    // A lane-bound call its caller cancels mid-attempt is accounted as
    // cancelled, not as the timeout its bound would have produced.
    dispatch.push(Step::Park(completed(1, 1)));
    let token = CancellationToken::new();
    let cancelling = {
        let (agent, native, token) = (agent.clone(), Arc::clone(&native), token.clone());
        tokio::spawn(async move {
            skald_agent::WyrdGatewayCaller::call(
                &agent,
                chat(&native, Duration::from_secs(30)),
                &token,
            )
            .await
        })
    };
    dispatch.entered.notified().await;
    token.cancel();
    cancelling
        .await
        .expect("the call joins")
        .expect_err("a cancelled call fails");
    dispatch.release.notify_one();
    assert_eq!(
        permits.available_permits(),
        1,
        "the cancelled call kept no permit"
    );
    drain_gateway(&state).await;
    let outcomes: Vec<Value> = scribe
        .calls()
        .into_iter()
        .map(|row| row["outcome"].clone())
        .collect();
    assert_eq!(
        outcomes.last(),
        Some(&json!("cancelled")),
        "caller cancellation stays distinct from expiry: {outcomes:?}"
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| *outcome == "timed_out")
            .count(),
        1,
        "the expired call stays timed out: {outcomes:?}"
    );
}

/// Critical process pressure pauses a standalone gateway call before any
/// quota or capture reservation: it waits as gateway work of its tenant, is
/// refused at its own deadline without dispatching, and runs once pressure
/// recovers.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the paused call
/// dispatches or is not refused as expired, or the call does not run after
/// recovery.
#[tokio::test]
async fn critical_pressure_pauses_gateway_calls_until_recovery() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(
        workloads.sample(0).state,
        wyrd_runtime::resources::PressureState::Critical
    );

    let refused = GatewayInvocation::new(&state)
        .invoke(
            &caller,
            request("dep-a/a", None, Duration::from_millis(300)),
        )
        .await
        .expect_err("a call cannot start under critical pressure");
    assert!(
        matches!(refused, WyrdError::GatewayDeadlineExceeded { .. }),
        "{refused:?}"
    );
    assert!(
        dispatch.seen().is_empty(),
        "the paused call never dispatched"
    );

    overcommitted.set(0);
    workloads.sample(0);
    workloads.sample(0);
    dispatch.push(Step::Return(completed(1, 1)));
    GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the call runs once pressure recovers");
    assert_eq!(dispatch.seen(), ["dep-a"]);
}

/// A buffered answer's allocation, spare capacity included, counts against
/// the workload that made the call while it is held, and returns when it
/// drops: a standalone call's as gateway work, a nested Agent call's as the
/// initiating verification work, never both. A relayed answer's bytes stay
/// counted once while the HTTP consumer holds any clone or slice of them,
/// after the body itself is gone.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, a call fails, or the
/// answer's bytes are uncounted, counted against the wrong workload, counted
/// twice, released before the last delivered reference drops, or kept after
/// it does.
#[tokio::test]
async fn buffered_answers_count_against_the_calling_workload() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let bytes = |response: &super::GatewayCallResponse| match &response.body {
        ResponseBody::Json(answer) => answer.capacity() as u64,
        other => panic!("expected a buffered JSON answer: {other:?}"),
    };

    dispatch.push(Step::Return(completed(1, 1)));
    let standalone = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the standalone call completes");
    assert!(bytes(&standalone) > 0);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        bytes(&standalone)
    );
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);
    drop(standalone);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);

    dispatch.push(Step::Return(completed(1, 1)));
    let nested = GatewayInvocation::new(&state)
        .nested(Workload::Verification)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the nested call completes");
    assert_eq!(
        workloads.workload_bytes(Workload::Verification),
        bytes(&nested)
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    drop(nested);
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);

    dispatch.push(Step::Return(completed(1, 1)));
    let relayed = super::routes::chat_completions(
        State(state.clone()),
        Ok(caller.clone()),
        None,
        HeaderMap::new(),
        Ok(JsonBody::from(json!({"model": "dep-a/a", "messages": []}))),
    )
    .await;
    assert_eq!(relayed.status(), StatusCode::OK);
    let charged = workloads.workload_bytes(Workload::Gateway);
    assert!(
        charged > 0,
        "a relayed answer stays charged until its HTTP body is sent"
    );
    let delivered = axum::body::to_bytes(relayed.into_body(), usize::MAX)
        .await
        .expect("the JSON answer reads");
    serde_json::from_slice::<Value>(&delivered).expect("the delivered answer is JSON");
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        charged,
        "delivered bytes stay charged once after their body drops"
    );
    let slice = delivered.slice(1..);
    drop(delivered);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), charged);
    drop(slice);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);

    dispatch.push(Step::Return(media_completed(PAYLOAD_OBJECT_BYTES)));
    let media = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("the media call completes");
    let sent = PAYLOAD_OBJECT_BYTES.len() as u64;
    assert_eq!(workloads.workload_bytes(Workload::Gateway), sent);
    let relayed = super::routes::relay(media.status, media.body, media.custody);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        sent,
        "a relayed media answer stays charged until its HTTP body is sent"
    );
    let delivered = axum::body::to_bytes(relayed.into_body(), usize::MAX)
        .await
        .expect("the media answer reads");
    assert_eq!(delivered.as_ref(), PAYLOAD_OBJECT_BYTES);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        sent,
        "delivered media stays charged once after its body drops"
    );
    let clone = delivered.clone();
    let slice = delivered.slice(..1);
    drop(delivered);
    drop(clone);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), sent);
    drop(slice);
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
}

/// A buffered answer process memory cannot hold is refused once it is read:
/// the call fails with the capacity error, the answer is discarded uncharged,
/// and the next answer that fits is charged as usual.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the refused call succeeds
/// or fails otherwise, its answer stays charged, or a later call that fits
/// is refused.
#[tokio::test]
async fn buffered_answer_memory_cannot_hold_is_refused_and_discarded() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch = Scripted::shared();
    let state = replica(&fixture, dispatch.clone())
        .await
        .with_owners_for_test(|owners| {
            owners.resources = wyrd_runtime::resources::ProcessResources::new(
                std::num::NonZeroUsize::MIN,
                1 << 20,
                1 << 20,
            );
        });
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let memory = state.resources.memory().clone();

    let full = memory.charge_infallible(1 << 20);
    dispatch.push(Step::Return(completed(1, 1)));
    let refused = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await;
    assert!(
        matches!(refused, Err(WyrdError::ServiceUnavailable { .. })),
        "an answer memory cannot hold is refused with the capacity error: {refused:?}"
    );
    assert_eq!(
        memory.used(),
        full.bytes(),
        "the refused answer holds no charge"
    );
    drop(full);

    dispatch.push(Step::Return(completed(1, 1)));
    let answered = GatewayInvocation::new(&state)
        .invoke(&caller, request("dep-a/a", None, Duration::from_secs(10)))
        .await
        .expect("an answer that fits is kept");
    assert!(memory.used() > 0, "the kept answer is charged");
    drop(answered);
    assert_eq!(memory.used(), 0);
}

/// A call's request body counts against its own workload while the call
/// runs: a nested Agent call's serialized body as verification work, and a
/// standalone call's HTTP body through the charge its ingress clock carries
/// from the body limit, counted once, as gateway work. Both return once the call settles.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, a call fails, or a body
/// is uncounted, double counted, counted against the wrong workload, or kept
/// after the call.
#[tokio::test]
async fn call_bodies_count_against_the_calling_workload_while_the_call_runs() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (entered, mut dispatched) = mpsc::unbounded_channel();
    let held = Arc::new(Held {
        entered,
        release: Semaphore::new(0),
    });
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let serialized = || {
        let mut call = request("dep-a/a", None, Duration::from_secs(10));
        call.body =
            wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
                .expect("the body serializes");
        call
    };

    let nested = serialized();
    let body = nested
        .body
        .text()
        .expect("a serialized body keeps its text")
        .len() as u64;
    let running = tokio::spawn({
        let (state, caller) = (state.clone(), caller.clone());
        async move {
            GatewayInvocation::new(&state)
                .nested(Workload::Verification)
                .invoke(&caller, nested)
                .await
                .map(drop)
        }
    });
    dispatched.recv().await.expect("the nested call dispatches");
    assert_eq!(
        workloads.workload_bytes(Workload::Verification),
        body,
        "the nested call's body is verification work"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    held.release.add_permits(1);
    running
        .await
        .expect("joins")
        .expect("the nested call completes");
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);

    let custody = BodyCustody::new(state.resources.memory().charge_infallible(4096));
    let clock = IngressClock::authenticated(
        None,
        std::time::Instant::now(),
        Some(custody.clone()),
        tokio::time::Instant::now() + Duration::from_secs(30),
    );
    let running = tokio::spawn({
        let (state, caller) = (state.clone(), caller.clone());
        async move {
            GatewayInvocation::new(&state)
                .parsed(Some(clock), GatewayOperation::ChatCompletions)
                .invoke(&caller, serialized())
                .await
                .map(drop)
        }
    });
    dispatched
        .recv()
        .await
        .expect("the standalone call dispatches");
    assert!(
        custody.take().is_none(),
        "the call took the HTTP body's charge"
    );
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        4096,
        "the HTTP body's charge is the call's, counted once"
    );
    held.release.add_permits(1);
    running
        .await
        .expect("joins")
        .expect("the standalone call completes");
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    assert_eq!(
        state.resources.memory().used(),
        0,
        "no body bytes outlive the call"
    );
}

/// Sustained critical pressure cancels a running standalone call it selects:
/// the call
/// holding its request body is the largest gateway operation, its
/// cancellation ends the provider attempt, the caller sees the call refused
/// as unavailable, and every byte it held returns.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, pressure does not cancel
/// the running call, the call completes, or its bytes outlive it.
#[tokio::test]
async fn critical_pressure_cancels_a_running_gateway_call() {
    use wyrd_runtime::resources::{PressureState, Workload};
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (entered, mut dispatched) = mpsc::unbounded_channel();
    let held = Arc::new(Held {
        entered,
        release: Semaphore::new(0),
    });
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let mut call = request("dep-a/a", None, Duration::from_secs(30));
    call.body = wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
        .expect("the body serializes");
    let running = tokio::spawn({
        let state = state.clone();
        async move {
            GatewayInvocation::new(&state)
                .invoke(&caller, call)
                .await
                .map(drop)
        }
    });
    dispatched.recv().await.expect("the call dispatches");
    assert!(workloads.workload_bytes(Workload::Gateway) > 0);

    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    // The first critical sample reclaims; the next cancels one victim.
    workloads.sample(0);
    let refused = running
        .await
        .expect("joins")
        .expect_err("pressure cancels the running call");
    assert!(
        matches!(refused, WyrdError::ServiceUnavailable { .. }),
        "{refused:?}"
    );
    assert_eq!(workloads.workload_bytes(Workload::Gateway), 0);
    overcommitted.set(0);
}

/// A model call made inside a verification execution joins the execution's
/// operation: the bytes it holds count as the execution's, and sustained
/// critical pressure cancels the execution as a whole, which ends the call,
/// rather than selecting the call on its own.
///
/// # Panics
/// Panics when the Postgres fixture or setup fails, the call's bytes count
/// as another operation's, pressure selects the call alone, or the call
/// outlives its execution's cancellation.
#[tokio::test]
async fn critical_pressure_cancels_the_execution_a_model_call_belongs_to() {
    use vala_verify::blocks::EngineError;
    use wyrd_runtime::resources::{PressureState, Workload};
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let (entered, mut dispatched) = mpsc::unbounded_channel();
    let held = Arc::new(Held {
        entered,
        release: Semaphore::new(0),
    });
    let state = replica(&fixture, held.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let caller = invoker(tenant, 1, [open_access()]);
    let workloads = state.resources.workloads().clone();
    let mut call = request("dep-a/a", None, Duration::from_secs(30));
    call.body = wyrd_gateway::RequestJson::serialize(&json!({"model": "dep-a/a", "messages": []}))
        .expect("the body serializes");
    let execution = tokio::spawn({
        let state = state.clone();
        async move {
            // The call runs as one block of the execution, as an Agent's does.
            let call = Box::pin(async {
                crate::verification::hosted::blocks::cancellable(Box::pin(async {
                    GatewayInvocation::new(&state)
                        .nested(Workload::Verification)
                        .invoke(&caller, call)
                        .await
                        .map(drop)
                        .map_err(|error| vala_verify::blocks::BlockError::Retryable {
                            reason: error.to_string(),
                        })
                }))
                .await
                .map_err(|error| EngineError::Busy(error.to_string()))
            });
            crate::verification::hosted::blocks::as_one_operation(&state, tenant, None, call).await
        }
    });
    dispatched.recv().await.expect("the call dispatches");
    assert!(workloads.workload_bytes(Workload::Verification) > 0);
    assert_eq!(
        workloads.workload_bytes(Workload::Gateway),
        0,
        "the call's bytes are the execution's, not gateway traffic"
    );

    let overcommitted = workloads.observe_commitment();
    overcommitted.set(u64::MAX);
    assert_eq!(workloads.sample(0).state, PressureState::Critical);
    // The first critical sample reclaims; the next cancels one victim.
    workloads.sample(0);
    let refused = execution
        .await
        .expect("joins")
        .expect_err("pressure cancels the execution");
    assert!(
        matches!(&refused, EngineError::Busy(reason) if reason.contains("cancelled the execution")),
        "the execution, not the call alone, was the victim: {refused:?}"
    );
    assert_eq!(workloads.workload_bytes(Workload::Verification), 0);
    overcommitted.set(0);
}

/// A call's provider attempt is CPU work on the shared lanes: while other
/// work holds every lane the attempt queues and does not run, once a lane
/// frees it runs as the calling tenant's gateway work, and while it waits on
/// its provider it holds no lane.
///
/// # Panics
/// Panics when the attempt runs or never queues while every lane is held,
/// runs under another identity, holds a lane across its provider wait, or
/// the call does not complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_attempts_run_on_shared_cpu_lanes_and_wait_off_them() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let probe = Arc::new(LaneProbe::default());
    let state = replica(&fixture, probe.clone()).await;
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    warm(&state, [tenant]).await;
    let workloads = state.resources.workloads().clone();
    let bifrost = workloads.begin(Workload::Bifrost, None, None);
    let mut held = Vec::new();
    while workloads.lanes().free() > 0 {
        held.push(workloads.lanes().acquire(bifrost.context()).await);
    }
    let lanes = held.len();
    let waiting = workloads.lanes().waiting();

    let call = tokio::spawn({
        let state = state.clone();
        async move {
            GatewayInvocation::new(&state)
                .invoke(
                    &invoker(tenant, 1, [open_access()]),
                    request("dep-a/a", None, Duration::from_secs(30)),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().waiting() <= waiting {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call's CPU work queues for a held lane");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        probe.contexts.lock().expect("contexts").is_empty(),
        "no attempt runs while every lane is held"
    );

    held.clear();
    tokio::time::timeout(Duration::from_secs(10), probe.entered.notified())
        .await
        .expect("the attempt runs once a lane frees");
    let context = probe.contexts.lock().expect("contexts")[0].expect("the attempt runs on a lane");
    assert_eq!(
        (context.workload, context.tenant),
        (Workload::Gateway, Some(tenant)),
        "the attempt runs as the calling tenant's gateway work"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().free() < lanes {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a provider wait holds no lane");

    probe.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call settles")
        .expect("the call task")
        .expect("the call completes");
}

/// Serves one streaming chat answer whose headers go out at once and whose
/// `frames` follow, then end, only once the first returned [`Notify`]
/// fires; the second fires once they were written.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, read, or write.
async fn paced_upstream(frames: &'static str) -> (u16, Arc<Notify>, Arc<Notify>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (send, written) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (paced, wrote) = (Arc::clone(&send), Arc::clone(&written));
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let (mut request, mut buffer) = (Vec::new(), [0_u8; 4096]);
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
            .await
            .expect("write head");
        paced.notified().await;
        let body = format!("{:x}\r\n{frames}\r\n0\r\n\r\n", frames.len());
        socket
            .write_all(body.as_bytes())
            .await
            .expect("write frames");
        wrote.notify_one();
        let _ = socket.read(&mut buffer).await;
    });
    (port, send, written)
}

/// A relayed stream's frames are CPU work on the shared lanes: the relay
/// runs on its own task, yet while other work holds every lane the frames
/// the upstream sent wait for one, queued as the call's work, and are not
/// delivered; once a lane frees the stream is delivered through its
/// terminator.
///
/// # Panics
/// Panics when the stream does not open, a frame is relayed or never queues
/// while every lane is held, or the stream does not end after release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relayed_stream_frames_wait_for_a_shared_cpu_lane() {
    use wyrd_runtime::resources::Workload;
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let dispatch: Arc<dyn ProviderDispatch> = Arc::new(
        wyrd_gateway::HttpProviderDispatch::new(
            skald_providers::EndpointPolicy::new(false),
            wyrd_gateway::BuiltinEndpoints::default(),
        )
        .expect("gateway dispatch builds"),
    );
    let state = replica(&fixture, dispatch).await;
    let lanes = state.resources.workloads().lanes().free();
    configure(&state, tenant, json!([]), json!([]), "allow_unpriced").await;
    let (port, send, written) =
        paced_upstream("data: {\"id\":\"paced-marker\",\"choices\":[]}\n\ndata: [DONE]\n\n").await;
    GatewayAdministration::new(&state)
        .put_deployment(
            &admin(tenant),
            &ProviderDeploymentName::new("paced").expect("name"),
            serde_json::from_value(json!({
                "name": "paced",
                "adapter": {"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}},
                "auth": "none",
                "capabilities": ["chat_completions"],
            }))
            .expect("deployment decodes"),
        )
        .await
        .expect("deployment stores");
    let mut request = request("paced/paced", None, Duration::from_secs(30));
    request.stream = true;
    let mut body = std::mem::take(&mut request.body).into_tree();
    body["stream"] = json!(true);
    request.body = body.into();
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        GatewayInvocation::new(&state).invoke(&invoker(tenant, 1, [open_access()]), request),
    )
    .await
    .expect("the stream opens on its headers")
    .expect("the stream opens");
    let ResponseBody::Events(mut events) = response.body else {
        panic!("event stream expected: {:?}", response.body);
    };

    let workloads = state.resources.workloads().clone();
    let bifrost = workloads.begin(Workload::Bifrost, None, None);
    let mut held = Vec::new();
    for _ in 0..lanes {
        held.push(workloads.lanes().acquire(bifrost.context()).await);
    }
    send.notify_one();
    tokio::time::timeout(Duration::from_secs(10), written.notified())
        .await
        .expect("the upstream sends its frames");
    tokio::time::timeout(Duration::from_secs(10), async {
        while workloads.lanes().waiting() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call's work queues for a held lane");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), events.recv())
            .await
            .is_err(),
        "no frame is relayed while every lane is held"
    );

    held.clear();
    let mut delivered = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = events.recv().await {
            delivered.extend_from_slice(&frame.expect("the stream terminates cleanly"));
        }
    })
    .await
    .expect("the stream ends once a lane frees");
    let delivered = String::from_utf8(delivered).expect("utf-8");
    assert!(
        delivered.contains("paced-marker") && delivered.ends_with("data: [DONE]\n\n"),
        "{delivered}"
    );
}
