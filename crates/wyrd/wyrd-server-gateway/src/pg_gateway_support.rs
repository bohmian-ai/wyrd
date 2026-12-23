//! Test-only Gateway fixture mechanics shared by the Postgres-backed gateway
//! cases here and in the crates that drive the gateway through their own
//! owners: scripted provider dispatches, a serving replica's background work,
//! callers, configuration, and settlement.
//!
//! The consuming test module owns its database fixture and state; nothing
//! here names one.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, mpsc};
use uuid::Uuid;
use wyrd_gateway::{
    AttemptResult, AttemptUsage, CredentialResolver, DeploymentHealth, FailureClass, GatewayEngine,
    IngressDialect, ProviderAttempt, ProviderDispatch, ProviderSecret, ResponseBody,
};
use wyrd_kms::WyrdKms;
use wyrd_runtime::{Permission, PermissionSet, Principal, PrincipalId, PrincipalKind};
use wyrd_server_auth::Caller;
use wyrd_server_outbox::recording::RecordingScribe;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::auth::GatewayAccess;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{
    GatewayCaptureMode, GatewayCapturePolicyWrite, GatewayOperation, GatewayUsageAmount, ModelRef,
    ProviderDeployment,
};
use wyrd_spec::ids::ProviderDeploymentName;
use wyrd_spec::request_id::RequestId;

use crate::config::{GatewayConfig, GatewayPriceCatalogConfig};
use crate::invocation::CallFailure;
use crate::owner::Gateway;
use crate::state::GatewayState;
use crate::{GatewayAdministration, GatewayCallRequest};

/// A Gateway owner over the default configuration and the offline price
/// catalog whose engine sends every attempt to `dispatch` and whose snapshot
/// loads open managed secrets through `kms`.
#[must_use]
pub fn gateway_over(
    dispatch: Arc<dyn ProviderDispatch>,
    kms: Option<Arc<WyrdKms>>,
) -> Arc<Gateway> {
    Arc::new(Gateway::new(
        GatewayConfig {
            price_catalog: GatewayPriceCatalogConfig::offline_for_test(),
            ..GatewayConfig::default()
        },
        GatewayEngine::new(
            CredentialResolver::default(),
            DeploymentHealth::default(),
            dispatch,
        ),
        kms,
    ))
}

/// Asserts that `failure` refused its call at a passed bound, before the
/// ledger admitted it or any provider was reached.
///
/// # Panics
/// Panics when the call failed otherwise, settled, or dispatched.
pub fn assert_refused_before_admission(failure: &CallFailure) {
    assert!(
        matches!(failure.error, WyrdError::GatewayDeadlineExceeded { .. })
            && !failure.settled
            && !failure.dispatched,
        "the passed bound refuses before admission: {:?}",
        failure.error
    );
}

/// One scripted provider attempt.
pub enum Step {
    /// Returns the result immediately.
    Return(AttemptResult),
    /// Signals `entered`, waits for `release`, then returns the result.
    Park(AttemptResult),
    /// Never returns, so only the caller deadline ends the attempt.
    Hang,
}

/// Scripted provider dispatch recording every attempted deployment.
#[derive(Default)]
pub struct Scripted {
    /// Remaining steps; an exhausted script hangs.
    script: Mutex<VecDeque<Step>>,
    /// Deployment names in dispatch order.
    seen: Mutex<Vec<String>>,
    /// Caller deadlines of the dispatched attempts, in dispatch order.
    deadlines: Mutex<Vec<tokio::time::Instant>>,
    /// Notified when a parked attempt starts.
    pub entered: Notify,
    /// Releases a parked attempt.
    pub release: Notify,
}

impl Scripted {
    /// Builds an empty shared script.
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Appends one step.
    ///
    /// # Panics
    /// Panics when a previous dispatch poisoned the lock.
    pub fn push(&self, step: Step) {
        self.script.lock().expect("script").push_back(step);
    }

    /// Deployments dispatched so far.
    ///
    /// # Panics
    /// Panics when a previous dispatch poisoned the lock.
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("seen").clone()
    }

    /// Caller deadlines of the dispatched attempts, in dispatch order.
    ///
    /// # Panics
    /// Panics when a previous dispatch poisoned the lock.
    pub fn deadlines(&self) -> Vec<tokio::time::Instant> {
        self.deadlines.lock().expect("deadlines").clone()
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
pub struct Held {
    /// Receives one message per dispatched attempt.
    pub entered: mpsc::UnboundedSender<()>,
    /// One permit completes one held attempt.
    pub release: Semaphore,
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

/// Dispatch recording the resolved provider key of every attempt, so a test
/// can tell which tenant's secret reached upstream and prove that a refused
/// call dispatched nothing at all.
#[derive(Default)]
pub struct RecordingKeys {
    /// Exposed provider key of each dispatched attempt, in order.
    seen: Mutex<Vec<String>>,
}

impl RecordingKeys {
    /// Builds an empty shared recorder.
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Keys dispatched so far.
    ///
    /// # Panics
    ///
    /// Panics when a previous dispatch poisoned the lock.
    pub fn seen(&self) -> Vec<String> {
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

/// Starts `state`'s gateway background work and its tenant policy listener,
/// as a booted server does, and waits until its gateway snapshot listener is
/// live, so administrative writes warm the replica's caches and calls are
/// admitted from them. The policy listener holds no clone of `state`, so
/// tests may still take its owners back.
pub async fn serving(state: GatewayState) -> GatewayState {
    let (_, worker) = state
        .gateway
        .refresh_worker(state.postgres.wyrd(), state.shutdown_token.clone());
    tokio::spawn(worker);
    tokio::spawn(
        state
            .tenant_policies
            .follow_for_test(&state.postgres, state.shutdown_token.clone()),
    );
    state.gateway.snapshots().listening().await;
    state
}

/// Deterministic principal id `n`.
pub(crate) fn principal(n: u128) -> PrincipalId {
    PrincipalId::new(Uuid::from_u128(n))
}

/// Builds caller `n` in `tenant` holding exactly `permissions`.
pub fn invoker(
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
///
/// # Panics
///
/// Panics when `value` is not a model projection.
pub fn model(value: &str) -> ModelRef {
    ModelRef::from_projection(value).expect("model")
}

/// Invoke permission for every model of every open deployment.
pub fn open_access() -> Permission {
    Permission::gateway_invoke_any()
}

/// Invoke permission for exactly `value`.
pub fn model_access(value: &str) -> Permission {
    let model = model(value);
    Permission::gateway_invoke(GatewayAccess::Model {
        deployment: model.deployment,
        model: model.model,
    })
}

/// One token usage amount.
pub(crate) fn amount(dimension: &str, quantity: u64) -> GatewayUsageAmount {
    GatewayUsageAmount {
        dimension: dimension.to_owned(),
        unit: "tokens".to_owned(),
        quantity: Decimal::new(&quantity.to_string()).expect("quantity"),
    }
}

/// Known provider-native and normalized usage.
pub fn usage(input: u64, output: u64) -> AttemptUsage {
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
///
/// # Panics
///
/// Panics when the fixed response body does not serialize.
pub fn completed(input: u64, output: u64) -> AttemptResult {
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
pub fn failed(input: u64, output: u64) -> AttemptResult {
    AttemptResult::Failed {
        class: FailureClass::Upstream,
        usage: usage(input, output),
    }
}

/// Chat request for `requested` bounded by `(input, output)` tokens.
pub fn request(
    requested: &str,
    bound: Option<(u64, u64)>,
    timeout: Duration,
) -> GatewayCallRequest {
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
pub async fn configure(
    state: &GatewayState,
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

/// Stores the `Metadata` capture policy, so every later call's usage, cost,
/// and pricing reach the Scribe its state records into.
///
/// # Panics
/// Panics when the policy cannot be stored.
pub async fn capture_metadata(state: &GatewayState, tenant: DataTenantId) {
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

/// Loads `tenants`' snapshots, usage and resource budgets into a replica
/// started after their configuration, as its background reload and first
/// admitted call would.
///
/// # Panics
///
/// Panics when the fixture has no operator pool.
pub async fn warm(state: &GatewayState, tenants: impl IntoIterator<Item = DataTenantId>) {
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
pub fn served(
    state: &GatewayState,
    tenant: DataTenantId,
) -> Arc<wyrd_gateway::GatewayTenantSnapshot> {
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
pub async fn reloaded(
    state: &GatewayState,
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
pub(crate) async fn persist(state: &GatewayState) {
    state.gateway.usage().flush(state.postgres.wyrd()).await;
}

/// Wait for capture decisions while allowing the Scribe consumer to remain blocked.
///
/// # Panics
/// Panics if the gateway does not settle its own work within ten seconds.
pub(crate) async fn settle_gateway_tasks(state: &GatewayState) {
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
pub async fn drain_gateway(state: &GatewayState) {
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

/// Builds a caller in `tenant` holding exactly `permissions`.
pub fn caller(tenant: DataTenantId, permissions: impl IntoIterator<Item = Permission>) -> Caller {
    Caller {
        data_tenant_id: tenant,
        principal: Principal::new(
            PrincipalId::new(Uuid::nil()),
            PrincipalKind::User,
            tenant,
            PermissionSet::from_iter(permissions),
        ),
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        executed_by: None,
    }
}

/// Builds a caller holding every gateway administration permission.
pub fn admin(tenant: DataTenantId) -> Caller {
    caller(
        tenant,
        [
            Permission::gateway_read(),
            Permission::gateway_write(),
            Permission::gateway_delete(),
        ],
    )
}

/// `(operation, outcome)` of every gateway decision `scribe` received for
/// `tenant`, in arrival order; settle the recorded state first.
pub fn audit_decisions(scribe: &RecordingScribe, tenant: DataTenantId) -> Vec<(String, String)> {
    scribe
        .audit_decisions()
        .into_iter()
        .filter(|decision| decision.tenant == tenant && decision.operation.starts_with("gateway."))
        .map(|decision| (decision.operation, decision.outcome))
        .collect()
}
