//! Operator delivery journeys through a real bound server, its verification
//! runtime, and local mock providers.
//!
//! A tenant administrator creates Slack, PagerDuty, and HTTP connections and
//! declares a Service whose scheduled binding reacts through notification
//! destinations and inline HTTP requests; a failed Drift verdict fans out one
//! dispatch per reaction, and the Operator worker delivers each to a
//! `wiremock` provider. Retry eligibility is PostgreSQL's,
//! so a test that needs a retry to come due moves the dispatch row itself.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, ResponseTemplate};
use wyrd_kms::{KmsConfig, WyrdKms};
use wyrd_runtime::builtin_roles::BUILTIN_ROLES;
use wyrd_runtime::permission::Permission;
use wyrd_server::state::AppState;
use wyrd_server_auth::operators::OperatorSecrets;
use wyrd_server_verification::engines::EngineOutcome;
use wyrd_server_verification::health::RuntimeCapability;
use wyrd_server_verification::operators::ProviderEndpoints;
use wyrd_server_verification::runner::EngineScript;
use wyrd_server_verification::{CapabilityCrash, RuntimeLimits, VerificationRuntime};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Action, PermissionScope, PrincipalId, Resource};
use wyrd_spec::card::operator::Reaction;
use wyrd_spec::envelope::SpecHash;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId};
use wyrd_spec::operator_connection::OperatorConnectionStatus;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::ExecutedOutcome;
use wyrd_sql::queries::auth::advance_authorization_revision;
use wyrd_sql::queries::cards::card_scopes;
use wyrd_sql::queries::destinations::{find_destinations, update_destination};
use wyrd_testing::kms::{TransitFixture, transit_config};
use wyrd_testing::logs::LogCapture;
use wyrd_testing::verification::{VerificationFixture, failing_script};
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

/// Upper bound on every wait for the runtime to make progress.
///
/// A due binding's occurrence is claimed only 30 seconds after its window
/// ends, so a scheduled-run wait must outlast that claim delay.
const WAIT: Duration = Duration::from_mins(1);
/// Slack bot token of the fixture connection.
const SLACK_TOKEN: &str = "xoxb-delivery-slack-token";
/// Slack bot token after rotation.
const ROTATED_TOKEN: &str = "xoxb-rotated-slack-token";
/// PagerDuty Global Integration key of the fixture connection.
const PAGER_KEY: &str = "pd-delivery-integration-key";
/// HTTP header credential of the fixture connection.
const HOOK_KEY: &str = "hook-delivery-header-key";
/// Destination directory of the fixture workspace.
const DESTINATIONS: &str = "/v1/tenants/test-tenant-1/destinations";

/// One dispatch's durable delivery state.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct DispatchRow {
    /// Digest of the authored reaction the dispatch delivers.
    operator_digest: String,
    /// Dispatch identity, also the PagerDuty dedup key and Idempotency-Key.
    dispatch_id: Uuid,
    /// Stored status.
    status: String,
    /// Attempts charged.
    attempts: i32,
    /// Stored error code of a retried or failed attempt.
    error_code: Option<String>,
    /// Seconds from the settling update to the next eligible attempt.
    delay: Option<f64>,
}

/// One authored reaction and the digest its dispatch carries.
struct Attached {
    /// The reaction as a binding declares it.
    reaction: Value,
    /// Its canonical digest.
    digest: String,
}

impl Attached {
    /// The authored `reaction` with its canonical digest.
    ///
    /// # Panics
    /// Panics when `reaction` is not a reaction.
    fn new(reaction: Value) -> Self {
        let typed: Reaction = serde_json::from_value(reaction.clone()).expect("reaction parses");
        let digest = SpecHash::of(&typed).expect("reaction hashes").to_string();
        Self { reaction, digest }
    }
}

/// A bound server, its seeded tenant, an administrator, and mock providers.
struct Delivery {
    /// The production bound server.
    server: WyrdTestServer,
    /// Seeded verification state of the fixture tenant.
    seed: VerificationFixture,
    /// Drift Verifier every binding runs.
    verifier: CardUid,
    /// Tenant administrator token.
    jwt: String,
    /// Superuser pool for dispatch inspection and deadline control.
    assertion: PgPool,
    /// Local Slack, PagerDuty, and HTTP provider.
    mock: MockServer,
    /// Start of the range every history read selects.
    since: DateTime<Utc>,
}

impl Delivery {
    /// Boot a bound server, seed a Verifier, create the three connections
    /// against the mock provider, and return the harness.
    ///
    /// # Panics
    /// Panics when startup, seeding, or a connection create fails.
    async fn start() -> Self {
        Self::start_on(None).await
    }

    /// [`Self::start`] on a server booted with `kms` as its `[kms]`, or the
    /// test server's generated file key when `None`.
    ///
    /// # Panics
    /// Panics when startup, seeding, or a connection create fails.
    async fn start_on(kms: Option<KmsConfig>) -> Self {
        let delivery = Self::boot_on(kms).await;
        delivery
            .connect(&[
                json!({ "provider": "slack", "name": "ops-slack", "workspace_id": "T0001",
                        "bot_token": SLACK_TOKEN }),
                json!({ "provider": "pager_duty", "name": "ops-pagerduty",
                        "integration_key": PAGER_KEY }),
                json!({ "provider": "http", "name": "ops-hooks", "origin": delivery.mock.uri(),
                        "auth": { "scheme": "header", "name": "X-Api-Key", "value": HOOK_KEY } }),
            ])
            .await;
        delivery
    }

    /// Boot a bound server, seed a Verifier and an administrator, and start
    /// the mock provider; creates no connection.
    ///
    /// # Panics
    /// Panics when startup or seeding fails.
    async fn boot() -> Self {
        Self::boot_on(None).await
    }

    /// [`Self::boot`] on a server booted with `kms` as its `[kms]`, or the
    /// test server's generated file key when `None`.
    ///
    /// # Panics
    /// Panics when startup or seeding fails.
    async fn boot_on(kms: Option<KmsConfig>) -> Self {
        let builder = WyrdTestServer::builder();
        let builder = match kms {
            Some(kms) => builder.with_kms_for_test(kms),
            None => builder,
        };
        let mock = MockServer::start().await;
        let server = builder
            .with_provider_endpoints_for_test(endpoints(&mock))
            .start_bound()
            .await
            .expect("bound server starts");
        let tenant = server.pg_fixture().data_tenant_id();
        let seed = VerificationFixture::provision(server.state(), tenant)
            .await
            .expect("tenant provisions");
        let verifier = seed
            .drift_verifier("drift")
            .await
            .expect("verifier registers");
        let jwt = match server
            .bootstrap_user("operator-admin", &["admin"])
            .await
            .expect("admin bootstraps")
        {
            Bootstrap::User { jwt, .. } => jwt,
            Bootstrap::Machine { .. } => panic!("admin bootstrap returned a machine"),
        };
        let assertion = server
            .pg_fixture()
            .superuser_pool()
            .expect("fixture exposes a superuser pool");
        Self {
            server,
            seed,
            verifier,
            jwt,
            assertion,
            mock,
            since: Utc::now() - TimeDelta::hours(1),
        }
    }

    /// Create every connection in `bodies` as the administrator.
    ///
    /// # Panics
    /// Panics when a create is refused.
    async fn connect(&self, bodies: &[Value]) {
        for body in bodies {
            let (status, view) = self
                .call(
                    Method::POST,
                    "/v1/tenants/test-tenant-1/operator-connections",
                    Some(body),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{view}");
        }
    }

    /// Send `method uri` with an optional JSON body as the administrator.
    ///
    /// # Panics
    /// Panics when the request fails or the response is not JSON.
    async fn call(&self, method: Method, uri: &str, body: Option<&Value>) -> (StatusCode, Value) {
        self.call_as(&self.jwt, method, uri, body).await
    }

    /// Send `method uri` with an optional JSON body as `jwt`.
    ///
    /// # Panics
    /// Panics when the request fails or the response is not JSON.
    async fn call_as(
        &self,
        jwt: &str,
        method: Method,
        uri: &str,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header("Idempotency-Key", Uuid::now_v7().to_string())
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .expect("request builds");
        let response = self
            .server
            .oneshot_authenticated(jwt, request)
            .await
            .expect("request responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (
            status,
            serde_json::from_slice(&bytes).expect("body is JSON"),
        )
    }

    /// The reaction sending `action`: an HTTP request inline, or a
    /// notification through a new destination called `name`.
    ///
    /// # Panics
    /// Panics when the destination cannot be stored or the action is
    /// malformed.
    async fn reaction(&self, name: &str, action: Value) -> Attached {
        if action["kind"] == "http" {
            return Attached::new(action);
        }
        self.seed
            .destination(name, &action["channel"])
            .await
            .expect("destination stores");
        Attached::new(json!({ "kind": "destination", "destination": name }))
    }

    /// Declare the Service `name` as the administrator with a daily binding
    /// of the Verifier that sends `reactions` on failure, activate its
    /// runtime account, and make the binding due; returns the Service.
    ///
    /// # Panics
    /// Panics when the declaration is refused or seeding fails.
    async fn fail_binding(&self, name: &str, reactions: &[&Attached]) -> CardUid {
        let on_failure: Vec<&Value> = reactions
            .iter()
            .map(|attached| &attached.reaction)
            .collect();
        let body = json!({ "submissions": [{
            "apiVersion": "wyrd/v1", "kind": "Service",
            "metadata": { "name": name, "version": "1.0.0" },
            "spec": { "verified_by": [{
                "verifier": { "kind": "Verifier", "name": "drift", "version": "1.0.0" },
                "runs_on": { "kind": "schedule", "cron": "0 2 * * *" },
                "on_failure": on_failure,
            }] },
            "artifacts": []
        }] });
        let (status, body) = self
            .call(Method::POST, "/v1/tenants/test-tenant-1/cards", Some(&body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{name}: {body}");
        let owner: CardUid =
            serde_json::from_value(body["outcomes"][0]["card_ref"]["uid"].clone()).expect("uid");
        let account = self
            .seed
            .runtime_account(name)
            .await
            .expect("runtime account seeds");
        self.seed
            .activate(account, &owner)
            .await
            .expect("owner activates");
        let binding: Uuid = sqlx::query_scalar(
            "SELECT binding_id FROM wyrd.verification_bindings WHERE owner_card_uid = $1",
        )
        .bind(owner.as_uuid())
        .fetch_one(&self.assertion)
        .await
        .expect("one binding projects");
        self.seed
            .make_binding_due(BindingId::new(binding).expect("binding id"))
            .await
            .expect("binding is due");
        owner
    }

    /// Poll until the scheduler created an execution not in `known` and
    /// return it.
    ///
    /// # Panics
    /// Panics when no new execution appears within [`WAIT`].
    async fn new_run(&self, known: &[ExecutionId]) -> ExecutionId {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let runs = self.seed.executions().await.expect("executions read");
            if let Some(run) = runs.into_iter().find(|run| !known.contains(run)) {
                return run;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no execution scheduled"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Seed a second tenant named `name` whose Drift Verifier binding is due
    /// and sends one unauthenticated HTTP request to the mock `/quick`.
    ///
    /// # Panics
    /// Panics when the tenant or its binding cannot be seeded.
    async fn quiet_tenant(&self, name: &str) -> QuietTenant {
        let tenant = DataTenantId::new_v7();
        self.server
            .pg_fixture()
            .seed_additional_tenant_with_uuid(tenant, name)
            .await
            .expect("second tenant seeds");
        self.server
            .ensure_builtin_tables_for_test(tenant)
            .await
            .expect("second tenant receives every built-in table");
        let seed = VerificationFixture::provision(self.server.state(), tenant)
            .await
            .expect("second tenant provisions");
        let verifier = seed.drift_verifier("drift").await.expect("verifier seeds");
        let owner = seed
            .reacting_service(
                "quiet",
                &verifier,
                &[json!({ "kind": "http", "method": "post",
                          "url": format!("{}/quick", self.mock.uri()) })],
            )
            .await
            .expect("owner seeds");
        QuietTenant {
            tenant,
            seed,
            verifier,
            owner,
        }
    }

    /// Runtime bounds fast enough for tests.
    fn limits() -> RuntimeLimits {
        RuntimeLimits {
            lease: Duration::from_mins(1),
            execution_timeout: Duration::from_secs(20),
            drain_grace: Duration::from_secs(10),
            poll_interval: Duration::from_millis(50),
            restart_backoff: Duration::from_millis(300),
            ..RuntimeLimits::default()
        }
    }

    /// Spawn a runtime over `state` delivering to the mock provider.
    ///
    /// # Panics
    /// Panics when the runtime cannot compose.
    fn spawn(
        &self,
        state: &AppState,
        limits: &RuntimeLimits,
        script: &EngineScript,
        crash: &CapabilityCrash,
    ) -> Running {
        self.spawn_to(state, limits, script, crash, None, endpoints(&self.mock))
    }

    /// Spawn a runtime over this server's state as a replica holding
    /// `secrets` would run it, delivering to the mock provider.
    ///
    /// # Panics
    /// Panics when the runtime cannot compose.
    fn spawn_replica(
        &self,
        secrets: OperatorSecrets,
        limits: &RuntimeLimits,
        script: &EngineScript,
        crash: &CapabilityCrash,
    ) -> Running {
        self.spawn_to(
            self.server.state(),
            limits,
            script,
            crash,
            Some(secrets),
            endpoints(&self.mock),
        )
    }

    /// Spawn a runtime over `state` delivering fixed providers to `endpoints`,
    /// with `secrets` standing in for the process's Operator secrets when
    /// given.
    ///
    /// # Panics
    /// Panics when the runtime cannot compose.
    fn spawn_to(
        &self,
        state: &AppState,
        limits: &RuntimeLimits,
        script: &EngineScript,
        crash: &CapabilityCrash,
        secrets: Option<OperatorSecrets>,
        endpoints: ProviderEndpoints,
    ) -> Running {
        let builder = VerificationRuntime::builder(state.verification_state())
            .limits(*limits)
            .engine_script(script.clone())
            .crash_switch(crash.clone())
            .provider_endpoints(endpoints);
        let builder = match secrets {
            Some(secrets) => builder.operator_secrets(secrets),
            None => builder,
        };
        let runtime = builder.build().expect("the runtime composes");
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Running { stop, task }
    }

    /// Every dispatch of the execution `run`, keyed by its reaction digest.
    ///
    /// # Panics
    /// Panics when the dispatch table cannot be read.
    async fn dispatches(&self, run: ExecutionId) -> BTreeMap<String, DispatchRow> {
        let rows: Vec<DispatchRow> = sqlx::query_as(
            "SELECT operator_digest, dispatch_id, status, attempts, \
                    last_error->>'code' AS error_code, \
                    EXTRACT(EPOCH FROM next_attempt_at - updated_at)::float8 AS delay \
               FROM wyrd.operator_dispatches WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .fetch_all(&self.assertion)
        .await
        .expect("dispatches read");
        rows.into_iter()
            .map(|row| (row.operator_digest.clone(), row))
            .collect()
    }

    /// Poll `run`'s dispatches until `done` holds for every one.
    ///
    /// # Panics
    /// Panics when `done` never holds within [`WAIT`].
    async fn wait_dispatches(
        &self,
        run: ExecutionId,
        count: usize,
        done: impl Fn(&DispatchRow) -> bool,
    ) -> BTreeMap<String, DispatchRow> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let rows = self.dispatches(run).await;
            if rows.len() == count && rows.values().all(&done) {
                return rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "dispatches never settled: {rows:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Bring every retrying dispatch of `run` due in the database.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn make_retries_due(&self, run: ExecutionId) {
        sqlx::query(
            "UPDATE wyrd.operator_dispatches SET next_attempt_at = statement_timestamp() \
              WHERE execution_id = $1 AND status = 'retrying'",
        )
        .bind(run.as_uuid())
        .execute(&self.assertion)
        .await
        .expect("retries come due");
    }

    /// What each dispatch of `run` froze of its destination, keyed by reaction
    /// digest: the effective channel, destination name and revision, and whose
    /// message it carries.
    ///
    /// # Panics
    /// Panics when the read fails or a dispatch froze no destination.
    async fn provenance(&self, run: ExecutionId) -> BTreeMap<String, (Value, String, i64, String)> {
        let rows: Vec<(String, Value, String, i64, String)> = sqlx::query_as(
            "SELECT operator_digest, channel, destination_name, destination_revision, \
                    message_source \
               FROM wyrd.operator_dispatches WHERE execution_id = $1",
        )
        .bind(run.as_uuid())
        .fetch_all(&self.assertion)
        .await
        .expect("dispatch provenance reads");
        rows.into_iter()
            .map(|(digest, channel, name, revision, source)| {
                (digest, (channel, name, revision, source))
            })
            .collect()
    }

    /// The stored destination called `name`, as the administrator reads it.
    ///
    /// # Panics
    /// Panics when the directory is refused or names no such destination.
    async fn stored(&self, name: &str) -> Value {
        let (status, list) = self.call(Method::GET, DESTINATIONS, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list["destinations"]
            .as_array()
            .expect("destination list")
            .iter()
            .find(|view| view["name"] == name)
            .unwrap_or_else(|| panic!("no destination {name}: {list}"))
            .clone()
    }

    /// Edit the destination `name` over HTTP with the fields of `change`, from
    /// the revision it is at.
    ///
    /// # Panics
    /// Panics when the edit is refused.
    async fn edit(&self, name: &str, mut change: Value) {
        let stored = self.stored(name).await;
        change["revision"] = stored["revision"].clone();
        let uri = format!(
            "{DESTINATIONS}/{}",
            stored["destination_id"].as_str().expect("destination id")
        );
        let (status, view) = self.call(Method::PATCH, &uri, Some(&change)).await;
        assert_eq!(status, StatusCode::OK, "{view}");
    }

    /// Read the retained history `route` as `jwt`, once every staged outcome is
    /// retained: `body` is posted with this test's lifetime as its range, and
    /// `None` is a plain read.
    ///
    /// # Panics
    /// Panics when recording does not settle or the request fails.
    async fn history(&self, jwt: &str, route: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.server
            .settle_bifrost_outbox()
            .await
            .expect("outcomes settle");
        let uri = format!("/v1/tenants/test-tenant-1/{route}");
        match body {
            None => self.call_as(jwt, Method::GET, &uri, None).await,
            Some(mut body) => {
                body["from"] = json!(self.since);
                body["to"] = json!(self.since + TimeDelta::hours(2));
                self.call_as(jwt, Method::POST, &uri, Some(&body)).await
            }
        }
    }

    /// The administrator's detail of one dispatch.
    ///
    /// # Panics
    /// Panics when the read is refused.
    async fn delivery(&self, dispatch: Uuid) -> Value {
        let (status, detail) = self
            .history(
                &self.jwt,
                &format!("destination-deliveries/{dispatch}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        detail
    }

    /// Every request the mock ever received, on any route, in arrival order:
    /// method, URL and body.
    ///
    /// # Panics
    /// Panics when request recording is disabled.
    async fn ledger(&self) -> Vec<(String, String, Vec<u8>)> {
        self.mock
            .received_requests()
            .await
            .expect("requests are recorded")
            .into_iter()
            .map(|request| {
                (
                    request.method.to_string(),
                    request.url.to_string(),
                    request.body,
                )
            })
            .collect()
    }

    /// Bodies of every request the mock received at `route`.
    ///
    /// # Panics
    /// Panics when request recording is disabled.
    async fn requests(&self, route: &str) -> Vec<MockRequest> {
        self.mock
            .received_requests()
            .await
            .expect("requests are recorded")
            .into_iter()
            .filter(|request| request.url.path() == route)
            .collect()
    }
}

/// The fixed providers' routes on `mock`.
///
/// # Panics
/// Panics when the mock has no URL.
fn endpoints(mock: &MockServer) -> ProviderEndpoints {
    let base = Url::parse(&mock.uri()).expect("mock URI");
    ProviderEndpoints {
        slack: base.join("/slack").expect("slack URL"),
        pager_duty: base.join("/pagerduty").expect("pagerduty URL"),
    }
}

/// The attempts of a delivery detail, newest first, as (attempt, outcome,
/// reason, whether a retry is scheduled).
///
/// # Panics
/// Panics when `detail` lists no attempts.
fn attempts(detail: &Value) -> Vec<(u64, &str, Option<&str>, bool)> {
    detail["attempts"]
        .as_array()
        .expect("attempts")
        .iter()
        .map(|row| {
            (
                row["attempt"].as_u64().expect("attempt"),
                row["outcome"].as_str().expect("outcome"),
                row["reason"].as_str(),
                row["next_attempt_at"].is_string(),
            )
        })
        .collect()
}

/// A second tenant seeded by [`Delivery::quiet_tenant`].
struct QuietTenant {
    /// The tenant's identity.
    tenant: DataTenantId,
    /// Seeded verification state of the tenant.
    seed: VerificationFixture,
    /// The tenant's Drift Verifier.
    verifier: CardUid,
    /// Owner Service of the tenant's due binding, also a direct-run subject.
    owner: CardUid,
}

/// A spawned runtime and the token that stops it.
struct Running {
    /// Cancels the runtime.
    stop: CancellationToken,
    /// The supervised runtime task.
    task: JoinHandle<()>,
}

impl Running {
    /// Cancel the runtime and wait for its drain.
    ///
    /// # Panics
    /// Panics when the runtime panics or does not drain within [`WAIT`].
    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the runtime drains")
            .expect("the runtime does not panic");
    }
}

/// A passed outcome with no requirements, which dispatches no Operator.
fn passed_outcome() -> ExecutedOutcome {
    ExecutedOutcome {
        verdict: VerificationVerdict::Passed,
        requirements: Vec::new(),
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    }
}

/// A Slack notification posting to `channel_id`.
fn slack(channel_id: &str) -> Value {
    json!({ "kind": "notify", "channel": { "kind": "slack", "connection": "ops-slack",
            "channel_id": channel_id, "text": "{{verifier_ref}} failed {{subject_ref}}" } })
}

/// An HTTP reaction posting to `route` on the mock origin.
fn hook(origin: &str, route: &str) -> Value {
    json!({ "kind": "http", "method": "post", "url": format!("{origin}{route}"),
            "auth": { "scheme": "header", "name": "x-api-key", "connection": "ops-hooks" },
            "body": { "verdict": "{{verdict}}", "execution": "{{execution_id}}" } })
}

/// Poll `ready` until it holds.
///
/// # Panics
/// Panics when `ready` never holds within [`WAIT`].
async fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !ready() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A failed verdict fans out one dispatch per Operator; each provider gets its
/// tenant credential and authored target, and every dispatch settles on its
/// own — delivered, terminal provider refusal, rate-limited retry honoring
/// `Retry-After`, or an origin-changing redirect refused — without touching
/// the completed Verifier run. No credential appears in any log line emitted
/// while the connections are created and every attempt settles.
///
/// # Panics
/// Panics when a dispatch settles differently, a provider request differs,
/// or a credential is logged.
#[tokio::test]
async fn failed_verdict_fans_out_to_every_provider_independently() {
    let logs = LogCapture::install();
    let delivery = Delivery::start().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .and(path("/slack"))
        .and(body_partial_json(json!({ "channel": "CGONE" })))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "ok": false, "error": "channel_not_found" })),
        )
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/pagerduty"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/hook/limited"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "90"))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/hook/moved"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("Location", "https://elsewhere.example.com/x"),
        )
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;

    let posted = delivery.reaction("posted", slack("C0123456789")).await;
    let gone = delivery.reaction("gone", slack("CGONE")).await;
    let paged = delivery
        .reaction(
            "paged",
            json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                    "connection": "ops-pagerduty", "route": "retention",
                    "severity": "warning", "summary": "{{verifier_ref}} failed" } }),
        )
        .await;
    let hooked = delivery
        .reaction("hooked", hook(&origin, "/hook/{{subject_uid}}"))
        .await;
    let limited = delivery
        .reaction("limited", hook(&origin, "/hook/limited"))
        .await;
    let moved = delivery
        .reaction("moved", hook(&origin, "/hook/moved"))
        .await;
    let owner = delivery
        .fail_binding(
            "owner",
            &[&posted, &gone, &paged, &hooked, &limited, &moved],
        )
        .await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 6, |row| {
            matches!(row.status.as_str(), "delivered" | "failed" | "retrying")
        })
        .await;
    running.stop().await;

    let settled = |uid: &Attached| {
        let row = &rows[&uid.digest];
        (row.status.as_str(), row.attempts, row.error_code.as_deref())
    };
    assert_eq!(settled(&posted), ("delivered", 1, None));
    assert_eq!(settled(&gone), ("failed", 1, Some("provider_rejected")));
    assert_eq!(settled(&paged), ("delivered", 1, None));
    assert_eq!(settled(&hooked), ("delivered", 1, None));
    assert_eq!(
        settled(&limited),
        ("retrying", 1, Some("provider_transient"))
    );
    assert_eq!(settled(&moved), ("failed", 1, Some("destination_rejected")));
    let wait = rows[&limited.digest].delay.expect("retry is scheduled");
    assert!(
        (89.0..=91.0).contains(&wait),
        "Retry-After 90s over the 30s backoff: {wait}"
    );

    let slack_posts = delivery.requests("/slack").await;
    assert_eq!(slack_posts.len(), 2);
    for post in &slack_posts {
        assert_eq!(
            post.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {SLACK_TOKEN}").as_str())
        );
    }
    let channels: Vec<Value> = slack_posts
        .iter()
        .map(|post| post.body_json::<Value>().expect("slack JSON")["channel"].clone())
        .collect();
    assert!(channels.contains(&json!("C0123456789")) && channels.contains(&json!("CGONE")));

    let pages = delivery.requests("/pagerduty").await;
    assert_eq!(pages.len(), 1);
    let page: Value = pages[0].body_json().expect("pagerduty JSON");
    assert_eq!(page["routing_key"], PAGER_KEY);
    assert_eq!(page["event_action"], "trigger");
    assert_eq!(
        page["dedup_key"],
        rows[&paged.digest].dispatch_id.to_string(),
        "an unauthored dedup key is the stable dispatch ID"
    );
    assert_eq!(page["payload"]["custom_details"]["wyrd_route"], "retention");
    assert_eq!(page["payload"]["severity"], "warning");

    let hooks = delivery
        .requests(&format!("/hook/{}", owner.as_uuid()))
        .await;
    assert_eq!(hooks.len(), 1, "the effective URL renders the subject UID");
    let hook_request = &hooks[0];
    assert_eq!(
        hook_request
            .headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok()),
        Some(HOOK_KEY)
    );
    assert_eq!(
        hook_request
            .headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok()),
        Some(rows[&hooked.digest].dispatch_id.to_string().as_str())
    );
    let hook_body: Value = hook_request.body_json().expect("hook JSON");
    assert_eq!(hook_body["verdict"], "failed");
    assert_eq!(hook_body["execution"], run.as_uuid().to_string());

    let settled_run = delivery.seed.execution(run).await.expect("execution reads");
    assert_eq!(settled_run.status, "completed");
    assert_eq!(
        delivery.seed.executions().await.expect("executions read"),
        vec![run]
    );

    let logged = logs.text();
    assert!(
        logged.contains("operator dispatch attempt settled"),
        "the capture observed the delivery worker"
    );
    for secret in [SLACK_TOKEN, PAGER_KEY, HOOK_KEY] {
        assert!(!logged.contains(secret), "a credential was logged");
    }
}

/// A transient failure retries after the 30-second backoff; the credential is
/// rotated in Postgres and a second replica, with a newer wrapping key active
/// and the old one retained, delivers the next attempt with the rotated token,
/// with no Card revision. Activating the newer key moves no stored credential:
/// the replica's runner leaves the envelope exactly as the rotation stored it.
/// The destination's channel and message are edited over HTTP between the
/// attempts: the retry still posts what its dispatch froze, and the next run's
/// dispatch posts the edit. The retained history tells the same story per
/// dispatch, and the reaction that succeeded is neither resent nor recorded
/// again.
///
/// # Panics
/// Panics when the retry schedule, rotation, or frozen kind counts differ
/// between attempts, the retry follows the edit or the next run does not, the
/// runner rewrites the stored credential, or the history disagrees with what
/// the providers received.
#[tokio::test]
async fn next_attempt_on_another_replica_uses_the_rotated_credential() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let posted = delivery
        .reaction(
            "posted",
            json!({ "kind": "notify", "channel": { "kind": "slack", "connection": "ops-slack",
                    "channel_id": "C0123456789",
                    "text": "{{drift.drifted_features}}/{{drift.total_features}} drifted" } }),
        )
        .await;
    Mock::given(method("POST"))
        .and(path("/sibling"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let sibling = delivery
        .reaction(
            "sibling",
            json!({"kind":"http","method":"post","url":format!("{}/sibling",delivery.mock.uri())}),
        )
        .await;
    delivery.fail_binding("owner", &[&posted, &sibling]).await;
    let first = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 2, |row| {
            matches!(row.status.as_str(), "retrying" | "delivered")
        })
        .await;
    first.stop().await;
    let success = &rows[&sibling.digest];
    assert_eq!(success.status, "delivered");
    let row = &rows[&posted.digest];
    assert_eq!(row.status, "retrying");
    assert_eq!(
        (row.attempts, row.error_code.as_deref()),
        (1, Some("provider_transient"))
    );
    let wait = row.delay.expect("retry is scheduled");
    assert!(
        (29.0..=31.0).contains(&wait),
        "first backoff is 30s: {wait}"
    );

    let (_, list) = delivery
        .call(
            Method::GET,
            "/v1/tenants/test-tenant-1/operator-connections",
            None,
        )
        .await;
    let slack_id = list["connections"]
        .as_array()
        .expect("connection list")
        .iter()
        .find(|view| view["provider"] == "slack")
        .and_then(|view| view["connection_id"].as_str())
        .expect("slack connection")
        .to_owned();
    let (status, view) = delivery
        .call(
            Method::PATCH,
            &format!("/v1/tenants/test-tenant-1/operator-connections/{slack_id}"),
            Some(&json!({ "provider": "slack", "bot_token": ROTATED_TOKEN })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let stored = || async {
        sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT secret_ciphertext FROM wyrd.operator_connections \
              WHERE connection_id = $1::uuid",
        )
        .bind(&slack_id)
        .fetch_one(&delivery.assertion)
        .await
        .expect("envelope reads")
    };
    let rotated = stored().await;
    delivery
        .edit(
            "posted",
            json!({ "channel": { "kind": "slack", "connection": "ops-slack",
                    "channel_id": "CEDITED", "text": "edited {{drift.drifted_features}}" } }),
        )
        .await;

    let replica = rotated_file_kms(&delivery.server);
    delivery.make_retries_due(run).await;
    let second = delivery.spawn_replica(
        OperatorSecrets::new(Some(Arc::clone(&replica))),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let rows = delivery
        .wait_dispatches(run, 2, |row| row.status == "delivered")
        .await;
    delivery.fail_binding("later", &[&posted]).await;
    let later = delivery.new_run(&[run]).await;
    let edited = delivery
        .wait_dispatches(later, 1, |row| row.status == "delivered")
        .await;
    second.stop().await;
    let envelope = stored().await;
    assert!(
        !replica.is_current(&envelope).expect("a common envelope"),
        "the runner moved the credential to the newly active key"
    );
    assert_eq!(
        envelope, rotated,
        "the runner left the stored credential unchanged"
    );
    assert_eq!(rows[&posted.digest].attempts, 2);
    assert_eq!(rows[&posted.digest].dispatch_id, row.dispatch_id);
    assert_eq!(rows[&sibling.digest].dispatch_id, success.dispatch_id);
    assert_eq!(rows[&sibling.digest].attempts, 1);
    assert_eq!(delivery.requests("/sibling").await.len(), 1);
    let posts = delivery.requests("/slack").await;
    let sent: Vec<Value> = posts
        .iter()
        .map(|post| post.body_json::<Value>().expect("slack body"))
        .collect();
    assert_eq!(
        sent,
        [
            json!({ "channel": "C0123456789", "text": "1/1 drifted" }),
            json!({ "channel": "C0123456789", "text": "1/1 drifted" }),
            json!({ "channel": "CEDITED", "text": "edited 1" }),
        ]
    );
    let tokens: Vec<String> = posts
        .iter()
        .filter_map(|post| {
            post.headers
                .get("authorization")?
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(
        tokens,
        vec![
            format!("Bearer {SLACK_TOKEN}"),
            format!("Bearer {ROTATED_TOKEN}"),
            format!("Bearer {ROTATED_TOKEN}"),
        ]
    );

    let retried = delivery.delivery(row.dispatch_id).await;
    assert_eq!(
        attempts(&retried),
        [
            (2, "delivered", None, false),
            (1, "retrying", Some("provider_transient"), true),
        ]
    );
    for attempt in retried["attempts"].as_array().expect("attempts") {
        assert_eq!(attempt["execution_id"], run.to_string());
        assert_eq!(attempt["target"]["revision"], 1);
        assert_eq!(attempt["target"]["channel"]["channel_id"], "C0123456789");
    }
    let siblings = retried["siblings"].as_array().expect("siblings");
    assert_eq!(siblings.len(), 1, "{retried}");
    assert_eq!(
        (
            &siblings[0]["dispatch_id"],
            &siblings[0]["attempt"],
            &siblings[0]["outcome"],
            &siblings[0]["target"],
        ),
        (
            &json!(success.dispatch_id),
            &json!(1),
            &json!("delivered"),
            &Value::Null
        ),
        "the HTTP request delivered once and names no destination"
    );
    let fresh = edited[&posted.digest].dispatch_id;
    let detail = delivery.delivery(fresh).await;
    assert_eq!(attempts(&detail), [(1, "delivered", None, false)]);
    assert_eq!(detail["attempts"][0]["target"]["revision"], 2);
    assert_eq!(
        detail["attempts"][0]["target"]["channel"]["channel_id"],
        "CEDITED"
    );
    assert_eq!(detail["siblings"], json!([]), "another run is no sibling");
}

/// An administrator disables a destination between attempts: its retry settles
/// `destination_unavailable` without contacting the provider again, while the
/// PagerDuty reaction of the same run stays eligible and retries under the
/// dedup key it was first sent with. The history retains both.
///
/// # Panics
/// Panics when the disabled destination's provider is contacted again, its
/// sibling is not retried under the same key, or either outcome is not
/// retained.
#[tokio::test]
async fn disabled_destination_stops_its_retry_and_spares_the_sibling() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/pagerduty"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/pagerduty"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
        .mount(&delivery.mock)
        .await;
    let posted = delivery.reaction("alerts", slack("C0123456789")).await;
    let paged = delivery
        .reaction(
            "pages",
            json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                    "connection": "ops-pagerduty", "route": "retention",
                    "severity": "warning", "summary": "{{verifier_ref}} failed" } }),
        )
        .await;
    delivery.fail_binding("owner", &[&posted, &paged]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    delivery
        .wait_dispatches(run, 2, |row| row.status == "retrying")
        .await;

    delivery
        .edit("alerts", json!({ "status": "disabled" }))
        .await;
    delivery.make_retries_due(run).await;
    let rows = delivery
        .wait_dispatches(run, 2, |row| {
            matches!(row.status.as_str(), "delivered" | "failed")
        })
        .await;
    running.stop().await;

    assert_eq!(delivery.requests("/slack").await.len(), 1);
    let keys: Vec<Value> = delivery
        .requests("/pagerduty")
        .await
        .iter()
        .map(|page| page.body_json::<Value>().expect("pagerduty JSON")["dedup_key"].clone())
        .collect();
    let page = rows[&paged.digest].dispatch_id;
    assert_eq!(keys, [json!(page), json!(page)]);

    let refused = delivery.delivery(rows[&posted.digest].dispatch_id).await;
    assert_eq!(
        attempts(&refused),
        [
            (2, "failed", Some("destination_unavailable"), false),
            (1, "retrying", Some("provider_transient"), true),
        ]
    );
    let accepted = delivery.delivery(page).await;
    assert_eq!(
        attempts(&accepted),
        [
            (2, "delivered", None, false),
            (1, "retrying", Some("provider_transient"), true),
        ]
    );
}

/// History reads cost one Bifrost statement each whether one or fifty
/// dispatches are retained, and show only what the caller may read.
///
/// The first run reacts through one refused Slack destination and one HTTP
/// request; the second through fifty destinations. The newest outcome of every
/// destination, a page, one dispatch, and the test sends each keep their
/// PostgreSQL statements and their single Bifrost submission at both sizes.
/// Paging returns every dispatch exactly once, newest first, and a cursor
/// continues only the selection it was issued for. A caller scoped to one
/// destination sees neither the other reactions of its execution nor the HTTP
/// request, one scoped to one Service sees only that Service's runs, one
/// holding only half of the authority is refused, and test sends stay out of
/// deliveries. No read carries what a provider answered.
///
/// # Panics
/// Panics when a cost grows, a page repeats or drops a dispatch, an
/// unauthorized row or a provider body is shown, or a refusal differs.
#[tokio::test]
async fn history_reads_cost_one_statement_and_show_only_readable_rows() {
    let capture = StatementCapture::installed(&[
        "latest_deliveries",
        "search_deliveries",
        "get_delivery",
        "search_destination_tests",
    ]);
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .and(body_partial_json(json!({ "channel": "CGONE" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({ "ok": false, "error": "channel_not_found", "detail": "provider-body-text" }),
        ))
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let settled = |row: &DispatchRow| matches!(row.status.as_str(), "delivered" | "failed");
    let admin = delivery.jwt.as_str();
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(2),
        &CapabilityCrash::default(),
    );
    let test_send = async |target: &Value| {
        let body = json!({ "target": "saved", "destination_id": target });
        let (status, result) = delivery
            .call(
                Method::POST,
                "/v1/tenants/test-tenant-1/destination-tests",
                Some(&body),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        result["test_id"].clone()
    };
    // Cost of the four reads: their PostgreSQL statements and Bifrost
    // submissions, once the process caches they authenticate through are warm.
    let measure = async |destinations: &[Value], dispatch: Uuid| {
        let mut costs = Vec::new();
        for (route, body) in [
            (
                "destination-deliveries/latest".to_owned(),
                Some(json!({ "destination_ids": destinations })),
            ),
            ("destination-deliveries/search".to_owned(), Some(json!({}))),
            (format!("destination-deliveries/{dispatch}"), None),
            ("destination-tests/search".to_owned(), Some(json!({}))),
        ] {
            delivery.history(admin, &route, body.clone()).await;
            capture.take();
            let _ = capture.take_submissions();
            let (status, answer) = delivery.history(admin, &route, body).await;
            assert_eq!(status, StatusCode::OK, "{route}: {answer}");
            assert!(
                !answer.to_string().contains("provider-body-text"),
                "{route} shows a provider body"
            );
            costs.push((capture.take(), capture.take_submissions(), answer));
        }
        costs
    };

    let gone = delivery.reaction("gone", slack("CGONE")).await;
    let hooked = delivery
        .reaction("hooked", hook(&delivery.mock.uri(), "/hook/first"))
        .await;
    let first_owner = delivery.fail_binding("first", &[&gone, &hooked]).await;
    let first = delivery.new_run(&[]).await;
    let one = delivery.wait_dispatches(first, 2, settled).await;
    let gone_id = delivery.stored("gone").await["destination_id"].clone();
    let refused = one[&gone.digest].dispatch_id;
    let mut tests = vec![test_send(&gone_id).await];
    let small = measure(std::slice::from_ref(&gone_id), refused).await;
    assert_eq!(small[0].2["deliveries"][0]["dispatch_id"], json!(refused));
    assert_eq!(small[0].2["deliveries"][0]["reason"], "provider_rejected");

    let mut many = Vec::new();
    for index in 0..50 {
        many.push(
            delivery
                .reaction(
                    &format!("alerts-{index:02}"),
                    slack(&format!("C{index:010}")),
                )
                .await,
        );
    }
    delivery
        .fail_binding("many", &many.iter().collect::<Vec<_>>())
        .await;
    let second = delivery.new_run(&[first]).await;
    let fifty = delivery.wait_dispatches(second, 50, settled).await;
    running.stop().await;
    let visible: Vec<Value> = {
        let (status, list) = delivery.call(Method::GET, DESTINATIONS, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list["destinations"]
            .as_array()
            .expect("destinations")
            .iter()
            .filter(|view| view["name"] != "gone")
            .map(|view| view["destination_id"].clone())
            .collect()
    };
    // One more test send than a page holds, past the limit of one window.
    for (index, target) in visible.iter().enumerate() {
        if index % 10 == 0 {
            delivery
                .server
                .state()
                .verification
                .test_sends()
                .end_windows();
        }
        tests.push(test_send(target).await);
    }
    let sibling = fifty[&many[0].digest].dispatch_id;
    let large = measure(&visible, sibling).await;
    for ((small, submitted, _), (large, resubmitted, _)) in small.iter().zip(&large) {
        assert_eq!((submitted, resubmitted), (&1, &1));
        assert_eq!(small, large, "PostgreSQL statements grew with the rows");
        // The whole warm cost: naming the System principal the read runs as. A
        // catalog statement would be a third.
        let [(_, lookup), (_, commit)] = small.as_slice() else {
            panic!("one lookup and its commit: {small:?}");
        };
        assert!(
            lookup.contains("FROM wyrd.auth_service_accounts"),
            "{lookup}"
        );
        assert_eq!(commit, "COMMIT");
    }
    let newest = |answer: &Value, list: &str| -> Vec<Uuid> {
        answer[list]
            .as_array()
            .expect("deliveries")
            .iter()
            .map(|row| serde_json::from_value(row["dispatch_id"].clone()).expect("dispatch id"))
            .collect()
    };
    let expected: BTreeSet<Uuid> = fifty.values().map(|row| row.dispatch_id).collect();
    let latest = newest(&large[0].2, "deliveries");
    assert_eq!(latest.len(), visible.len());
    assert_eq!(latest.into_iter().collect::<BTreeSet<_>>(), expected);
    assert_eq!(
        large[2].2["siblings"].as_array().map(Vec::len),
        Some(49),
        "the other reactions of the same run"
    );
    let sent = |page: &Value| -> Vec<Value> {
        page["items"]
            .as_array()
            .expect("tests")
            .iter()
            .map(|test| test["result"]["test_id"].clone())
            .collect()
    };
    let mut recorded = sent(&large[3].2);
    assert_eq!(recorded.len(), 50, "a full page of test sends");
    let (status, rest) = delivery
        .history(
            admin,
            "destination-tests/search",
            Some(json!({ "cursor": large[3].2["next_cursor"] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rest}");
    assert_eq!(rest["next_cursor"], Value::Null, "{rest}");
    recorded.extend(sent(&rest));
    tests.reverse();
    assert_eq!(recorded, tests, "every test send once, newest first");

    // Every dispatch once, newest first, tests excluded.
    let search = "destination-deliveries/search";
    let (mut paged, mut times, mut cursor) = (Vec::new(), Vec::new(), Value::Null);
    loop {
        let mut body = json!({ "limit": 20 });
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        let (status, page) = delivery.history(admin, search, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        paged.extend(newest(&page, "items"));
        for row in page["items"].as_array().expect("items") {
            let at: DateTime<Utc> =
                serde_json::from_value(row["occurred_at"].clone()).expect("time");
            times.push(at);
        }
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(paged.len() < 60, "paging does not end");
        let foreign = json!({ "limit": 20, "outcome": "failed", "cursor": cursor });
        let (status, problem) = delivery.history(admin, search, Some(foreign)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    }
    assert_eq!(paged.len(), 52);
    assert!(times.is_sorted_by(|newer, older| newer >= older));
    let all: BTreeSet<Uuid> = one
        .values()
        .chain(fifty.values())
        .map(|row| row.dispatch_id)
        .collect();
    assert_eq!(paged.into_iter().collect::<BTreeSet<_>>(), all);
    let (_, failed) = delivery
        .history(admin, search, Some(json!({ "outcome": "failed" })))
        .await;
    assert_eq!(newest(&failed, "items"), [refused]);

    // What each caller may read.
    for (role, permission) in [
        ("dh_destinations", Permission::destinations_read()),
        ("dh_executions", Permission::executions_read_any()),
    ] {
        delivery
            .server
            .seed_role(role, &[permission])
            .await
            .expect("role seeds");
    }
    let holder = async |name: &str, grants: &[(&str, PermissionScope)]| {
        let principal = delivery
            .server
            .bootstrap_user(name, &[])
            .await
            .expect("user bootstraps");
        for (role, scope) in grants {
            delivery
                .server
                .grant_role_at(&principal, role, scope)
                .await
                .expect("role grants");
        }
        match principal {
            Bootstrap::User { jwt, .. } => jwt,
            Bootstrap::Machine { .. } => panic!("user bootstrap returned a machine"),
        }
    };
    let gone_scope = PermissionScope::Destination(
        gone_id
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("destination id"),
    );
    let mut conn = delivery
        .server
        .tenant_conn_for(delivery.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let first_scope = card_scopes(&mut conn, std::slice::from_ref(&first_owner))
        .await
        .expect("Card scope reads")
        .remove(&first_owner)
        .map(PermissionScope::Card)
        .expect("the owner is registered");
    conn.commit().await.expect("read commits");

    for (name, role) in [
        ("only-destinations", "dh_destinations"),
        ("only-executions", "dh_executions"),
    ] {
        let jwt = holder(name, &[(role, PermissionScope::All)]).await;
        for (route, body) in [
            (
                "destination-deliveries/latest".to_owned(),
                Some(json!({ "destination_ids": [gone_id] })),
            ),
            (search.to_owned(), Some(json!({}))),
            (format!("destination-deliveries/{refused}"), None),
        ] {
            let (status, problem) = delivery.history(&jwt, &route, body).await;
            assert_eq!(
                (status, problem["code"].as_str()),
                (
                    StatusCode::FORBIDDEN,
                    Some("WYRD_PERMISSION_403_DENIED_RBAC")
                ),
                "{name} {route}: {problem}"
            );
        }
    }

    let one_destination = holder(
        "one-destination",
        &[
            ("dh_destinations", gone_scope),
            ("dh_executions", PermissionScope::All),
        ],
    )
    .await;
    let (_, page) = delivery
        .history(&one_destination, search, Some(json!({})))
        .await;
    assert_eq!(newest(&page, "items"), [refused]);
    let (status, detail) = delivery
        .history(
            &one_destination,
            &format!("destination-deliveries/{refused}"),
            None,
        )
        .await;
    assert_eq!(
        (status, &detail["siblings"]),
        (StatusCode::OK, &json!([])),
        "the HTTP request of the same run stays hidden"
    );
    let (_, latest) = delivery
        .history(
            &one_destination,
            "destination-deliveries/latest",
            Some(json!({ "destination_ids": [gone_id, visible[0]] })),
        )
        .await;
    assert_eq!(newest(&latest, "deliveries"), [refused]);
    let (_, sent) = delivery
        .history(
            &one_destination,
            "destination-tests/search",
            Some(json!({})),
        )
        .await;
    assert_eq!(sent["items"].as_array().map(Vec::len), Some(1), "{sent}");

    let one_service = holder(
        "one-service",
        &[
            ("dh_destinations", PermissionScope::All),
            ("dh_executions", first_scope),
        ],
    )
    .await;
    let (_, page) = delivery
        .history(&one_service, search, Some(json!({})))
        .await;
    assert_eq!(
        newest(&page, "items").into_iter().collect::<BTreeSet<_>>(),
        one.values().map(|row| row.dispatch_id).collect()
    );
    for (name, jwt) in [
        ("one-destination", &one_destination),
        ("one-service", &one_service),
    ] {
        let (status, problem) = delivery
            .history(jwt, &format!("destination-deliveries/{sibling}"), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {problem}");
    }
}

/// What uses a destination, over HTTP. Card versions declare it with and
/// without a message of their own. One reference and fifty-two cost the same
/// single reference statement, and paging returns each once, newest first. A
/// reader of one Card sees only that Card, either grant alone is refused, a
/// cursor continues only its own destination, and removal stays refused.
///
/// # Panics
/// Panics when the cost grows, a page repeats or drops a reference, an
/// unreadable Card is shown, or a refusal differs.
#[tokio::test]
async fn destination_references_page_only_readable_cards() {
    let capture = StatementCapture::installed(&["search_destination_references"]);
    let delivery = Delivery::start().await;
    for name in ["used", "unused"] {
        delivery.reaction(name, slack("C0123456789")).await;
    }
    let used = delivery.stored("used").await["destination_id"].clone();
    let unused = delivery.stored("unused").await["destination_id"].clone();
    // One Service for each index, every third with a message of its own.
    let declare = async |indexes: std::ops::Range<usize>| {
        for index in indexes {
            let mut reaction = json!({ "kind": "destination", "destination": "used" });
            if index % 3 == 1 {
                reaction["message"] = json!("Its own words.");
            }
            let body = json!({ "submissions": [{
                "apiVersion": "wyrd/v1", "kind": "Service",
                "metadata": { "name": format!("user-{index:02}"), "version": "1.0.0" },
                "spec": { "verified_by": [{
                    "verifier": { "kind": "Verifier", "name": "drift", "version": "1.0.0" },
                    "on_failure": [reaction],
                }] },
                "artifacts": []
            }] });
            let (status, answer) = delivery
                .call(Method::POST, "/v1/tenants/test-tenant-1/cards", Some(&body))
                .await;
            assert_eq!(status, StatusCode::CREATED, "{answer}");
        }
    };
    let search = async |jwt: &str, body: Value| {
        delivery
            .call_as(
                jwt,
                Method::POST,
                "/v1/tenants/test-tenant-1/destination-references/search",
                Some(&body),
            )
            .await
    };
    let admin = delivery.jwt.as_str();
    let measure = async || {
        search(admin, json!({ "destination_id": used })).await;
        capture.take();
        let (status, page) = search(admin, json!({ "destination_id": used })).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        (capture.take(), page)
    };
    let listed = |page: &Value| -> Vec<(String, bool)> {
        page["items"]
            .as_array()
            .expect("references")
            .iter()
            .map(|item| {
                (
                    item["card_ref"]["name"].as_str().expect("name").to_owned(),
                    item["message_source"] == "binding",
                )
            })
            .collect()
    };

    declare(0..1).await;
    let (small, page) = measure().await;
    assert_eq!(listed(&page), [("user-00".to_owned(), false)]);
    let first: CardUid =
        serde_json::from_value(page["items"][0]["card_ref"]["uid"].clone()).expect("uid");
    declare(1..52).await;
    let (large, page) = measure().await;
    let reads = |log: &[(String, String)]| {
        log.iter()
            .filter(|(_, sql)| sql.contains("card_destination_references"))
            .count()
    };
    assert_eq!((reads(&small), reads(&large)), (1, 1), "{large:?}");
    assert_eq!(small, large, "PostgreSQL statements grew with the rows");
    let mut all = listed(&page);
    assert_eq!(all.len(), 50);
    let cursor = page["next_cursor"].clone();
    let (_, rest) = search(
        admin,
        json!({ "destination_id": used, "cursor": cursor.clone() }),
    )
    .await;
    assert_eq!(rest["next_cursor"], Value::Null, "{rest}");
    all.extend(listed(&rest));
    assert_eq!(
        all.last(),
        Some(&("user-00".to_owned(), false)),
        "oldest last"
    );
    all.sort_unstable();
    let expected: Vec<(String, bool)> = (0..52)
        .map(|index| (format!("user-{index:02}"), index % 3 == 1))
        .collect();
    assert_eq!(all, expected);

    let (status, problem) = search(
        admin,
        json!({ "destination_id": unused.clone(), "cursor": cursor }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    let (status, none) = search(admin, json!({ "destination_id": unused })).await;
    assert_eq!((status, &none["items"]), (StatusCode::OK, &json!([])));
    let (status, problem) = delivery
        .call(
            Method::DELETE,
            &format!("{DESTINATIONS}/{}", used.as_str().expect("destination ID")),
            None,
        )
        .await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (StatusCode::CONFLICT, Some("WYRD_DESTINATION_409_IN_USE"))
    );

    let mut conn = delivery
        .server
        .tenant_conn_for(delivery.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let one_card = card_scopes(&mut conn, std::slice::from_ref(&first))
        .await
        .expect("Card scope reads")
        .remove(&first)
        .map(PermissionScope::Card)
        .expect("the Card is registered");
    conn.commit().await.expect("read commits");
    for (role, permission) in [
        ("dr_destinations", Permission::destinations_read()),
        ("dr_cards", Permission::card_read()),
    ] {
        delivery
            .server
            .seed_role(role, &[permission])
            .await
            .expect("role seeds");
    }
    let everywhere = PermissionScope::All;
    for (name, grants, expected) in [
        (
            "only-destinations",
            vec![("dr_destinations", &everywhere)],
            None,
        ),
        ("only-cards", vec![("dr_cards", &everywhere)], None),
        (
            "one-card",
            vec![("dr_destinations", &everywhere), ("dr_cards", &one_card)],
            Some(vec![("user-00".to_owned(), false)]),
        ),
    ] {
        let principal = delivery
            .server
            .bootstrap_user(name, &[])
            .await
            .expect("user bootstraps");
        for (role, scope) in grants {
            delivery
                .server
                .grant_role_at(&principal, role, scope)
                .await
                .expect("role grants");
        }
        let Bootstrap::User { jwt, .. } = principal else {
            panic!("user bootstrap returned a machine");
        };
        let (status, answer) = search(&jwt, json!({ "destination_id": used })).await;
        match expected {
            Some(expected) => assert_eq!((status, listed(&answer)), (StatusCode::OK, expected)),
            None => assert_eq!(
                (status, answer["code"].as_str()),
                (
                    StatusCode::FORBIDDEN,
                    Some("WYRD_PERMISSION_403_DENIED_RBAC")
                ),
                "{name}: {answer}"
            ),
        }
    }
}

/// Two rotations of one credential race through a slow key service: the
/// rotation that commits first wins, the other returns the connection
/// conflict without overwriting it, and the next delivery sends the winner's
/// token.
///
/// # Panics
/// Panics when both or neither rotation commits, the loser's response is not
/// the conflict, or the delivery sends another token.
#[tokio::test]
async fn racing_rotations_keep_the_first_commit_and_deliver_it() {
    let transit = TransitFixture::start_delayed(Duration::from_millis(500)).await;
    let delivery = Delivery::start_on(Some(transit.config("ops", &[]))).await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let posted = delivery.reaction("posted", slack("C0123456789")).await;
    let (_, list) = delivery
        .call(
            Method::GET,
            "/v1/tenants/test-tenant-1/operator-connections",
            None,
        )
        .await;
    let slack_id = list["connections"]
        .as_array()
        .expect("connection list")
        .iter()
        .find(|view| view["provider"] == "slack")
        .and_then(|view| view["connection_id"].as_str())
        .expect("slack connection")
        .to_owned();
    let uri = format!("/v1/tenants/test-tenant-1/operator-connections/{slack_id}");
    let sealed_before = transit.requests("encrypt").await;

    let first = json!({ "provider": "slack", "bot_token": ROTATED_TOKEN });
    let second = json!({ "provider": "slack", "bot_token": "xoxb-losing-slack-token" });
    let first_rotation = delivery.call(Method::PATCH, &uri, Some(&first));
    let second_rotation = async {
        while transit.requests("encrypt").await <= sealed_before {
            tokio::task::yield_now().await;
        }
        delivery.call(Method::PATCH, &uri, Some(&second)).await
    };
    let ((first_status, _), (second_status, problem)) =
        tokio::join!(first_rotation, second_rotation);
    assert_eq!(first_status, StatusCode::OK, "the first commit wins");
    assert_eq!(
        (second_status, problem["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("WYRD_OPERATOR_409_CONNECTION_CONFLICT")
        ),
        "the losing rotation conflicts"
    );

    delivery.fail_binding("owner", &[&posted]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    delivery
        .wait_dispatches(run, 1, |row| row.status == "delivered")
        .await;
    running.stop().await;
    let tokens: Vec<String> = delivery
        .requests("/slack")
        .await
        .iter()
        .filter_map(|post| {
            post.headers
                .get("authorization")?
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(tokens, vec![format!("Bearer {ROTATED_TOKEN}")]);
}

/// The backend-wrapped DEK and payload nonce of a stored envelope, split by
/// the documented common format.
///
/// # Panics
/// Panics when `envelope` is shorter than its own length fields.
fn wrapped_dek_and_nonce(envelope: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let ref_len = usize::from(u16::from_be_bytes([envelope[6], envelope[7]]));
    let at = 8 + ref_len;
    let wrapped_len = u32::from_be_bytes(envelope[at..at + 4].try_into().expect("length field"));
    let wrapped_end = at + 4 + usize::try_from(wrapped_len).expect("length fits");
    (
        envelope[at + 4..wrapped_end].to_vec(),
        envelope[wrapped_end..wrapped_end + 12].to_vec(),
    )
}

/// Renewing a connection's encryption reseals the same credential under a
/// fresh DEK and nonce on the same identity and secret version, and the next
/// delivery sends the unchanged token with no client or Card change.
///
/// # Panics
/// Panics when the renewal response, stored envelope, or delivered token
/// differs.
#[tokio::test]
async fn renewed_encryption_keeps_the_credential_and_delivers_it() {
    let transit = TransitFixture::start().await;
    let delivery = Delivery::start_on(Some(transit.config("ops", &[]))).await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let posted = delivery.reaction("posted", slack("C0123456789")).await;
    let (_, list) = delivery
        .call(
            Method::GET,
            "/v1/tenants/test-tenant-1/operator-connections",
            None,
        )
        .await;
    let before = list["connections"]
        .as_array()
        .expect("connection list")
        .iter()
        .find(|view| view["provider"] == "slack")
        .expect("slack connection")
        .clone();
    let slack_id = before["connection_id"].as_str().expect("id").to_owned();
    let stored = |id: String| {
        let pool = delivery.assertion.clone();
        async move {
            sqlx::query_as::<_, (Vec<u8>, i32)>(
                "SELECT secret_ciphertext, secret_version FROM wyrd.operator_connections \
                 WHERE connection_id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("row reads")
        }
    };
    let (old_envelope, old_version) = stored(slack_id.clone()).await;

    let (status, renewed) = delivery
        .call(
            Method::POST,
            &format!("/v1/tenants/test-tenant-1/operator-connections/{slack_id}/renew-encryption"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renewed}");
    assert_eq!(
        (
            &renewed["connection_id"],
            &renewed["status"],
            &renewed["name"]
        ),
        (&before["connection_id"], &before["status"], &before["name"]),
        "renewal keeps the connection identity and status"
    );
    assert!(
        !renewed.to_string().contains(SLACK_TOKEN),
        "the response is redacted"
    );
    let (new_envelope, new_version) = stored(slack_id.clone()).await;
    assert_eq!(new_version, old_version, "the secret version is unchanged");
    let (old_dek, old_nonce) = wrapped_dek_and_nonce(&old_envelope);
    let (new_dek, new_nonce) = wrapped_dek_and_nonce(&new_envelope);
    assert_ne!(new_dek, old_dek, "renewal wraps a fresh DEK");
    assert_ne!(new_nonce, old_nonce, "renewal encrypts under a fresh nonce");

    delivery.fail_binding("owner", &[&posted]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    delivery
        .wait_dispatches(run, 1, |row| row.status == "delivered")
        .await;
    running.stop().await;
    let tokens: Vec<String> = delivery
        .requests("/slack")
        .await
        .iter()
        .filter_map(|post| {
            post.headers
                .get("authorization")?
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(tokens, vec![format!("Bearer {SLACK_TOKEN}")]);
}

/// A slow endpoint times out each attempt, retries after 30 seconds and then
/// two minutes, and fails once the three-attempt budget is spent, without
/// rerunning the Verifier; a crashed worker restarts, shutdown releases an
/// in-flight attempt with its attempt refunded, and a restarted worker
/// delivers that released dispatch under the same dispatch identity and
/// Idempotency-Key.
///
/// # Panics
/// Panics when the timeout, schedule, exhaustion, restart, release, or
/// recovered delivery differs.
#[tokio::test]
async fn slow_endpoint_exhausts_the_budget_and_shutdown_releases() {
    let delivery = Delivery::start().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(5)))
        .mount(&delivery.mock)
        .await;
    let slow = delivery.reaction("slow", hook(&origin, "/hook/slow")).await;
    delivery.fail_binding("owner", &[&slow]).await;
    let limits = RuntimeLimits {
        operator_attempt_timeout: Duration::from_millis(500),
        ..Delivery::limits()
    };
    let crash = CapabilityCrash::default();
    let health = Arc::clone(&delivery.server.state().verification.health);
    let running = delivery.spawn(delivery.server.state(), &limits, &failing_script(1), &crash);
    wait_until("runtime health", || {
        health.is_composed() && !health.is_degraded()
    })
    .await;
    crash.crash_next(RuntimeCapability::OperatorWorker);
    wait_until("worker down", || {
        !health.is_up(RuntimeCapability::OperatorWorker)
    })
    .await;
    wait_until("worker restarted", || !health.is_degraded()).await;
    let run = delivery.new_run(&[]).await;

    let mut delays = Vec::new();
    for attempt in 1..=2 {
        let rows = delivery
            .wait_dispatches(run, 1, |row| {
                row.status == "retrying" && row.attempts == attempt
            })
            .await;
        let row = &rows[&slow.digest];
        assert_eq!(row.error_code.as_deref(), Some("attempt_timed_out"));
        delays.push(row.delay.expect("retry is scheduled").round());
        delivery.make_retries_due(run).await;
    }
    assert_eq!(delays, vec![30.0, 120.0]);
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "failed")
        .await;
    running.stop().await;
    assert_eq!(rows[&slow.digest].attempts, 3);
    assert_eq!(
        delivery.seed.executions().await.expect("executions read"),
        vec![run]
    );
    assert_eq!(
        delivery
            .seed
            .execution(run)
            .await
            .expect("execution reads")
            .status,
        "completed"
    );

    let parked = delivery
        .reaction("parked", hook(&origin, "/hook/parked"))
        .await;
    delivery.fail_binding("parker", &[&parked]).await;
    let draining = RuntimeLimits {
        operator_attempt_timeout: Duration::from_secs(20),
        drain_grace: Duration::from_millis(200),
        ..Delivery::limits()
    };
    let running = delivery.spawn(
        delivery.server.state(),
        &draining,
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let first = run;
    let run = delivery.new_run(&[first]).await;
    delivery
        .wait_dispatches(run, 1, |row| row.status == "running")
        .await;
    running.stop().await;
    let rows = delivery.dispatches(run).await;
    let row = &rows[&parked.digest];
    assert_eq!(
        (row.status.as_str(), row.attempts),
        ("pending", 0),
        "shutdown releases the in-flight attempt with its attempt refunded"
    );

    let parked_id = row.dispatch_id;
    let resumed = delivery.spawn(
        delivery.server.state(),
        &draining,
        &EngineScript::default(),
        &CapabilityCrash::default(),
    );
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "delivered")
        .await;
    resumed.stop().await;
    let row = &rows[&parked.digest];
    assert_eq!(
        (row.dispatch_id, row.attempts),
        (parked_id, 1),
        "the restarted worker delivers the released dispatch under its identity"
    );
    let parked_posts = delivery.requests("/hook/parked").await;
    assert!(!parked_posts.is_empty());
    for post in &parked_posts {
        assert_eq!(
            post.headers
                .get("idempotency-key")
                .and_then(|v| v.to_str().ok()),
            Some(parked_id.to_string().as_str()),
            "every attempt carries the same Idempotency-Key"
        );
    }
    assert_eq!(
        delivery.seed.executions().await.expect("executions read"),
        vec![first, run],
        "redelivery never reruns the Verifier"
    );
}

/// Delivery re-checks authority and decrypts per attempt: a connection
/// disabled after registration fails its dispatch closed without a provider
/// call, and an unreachable wrapping backend retries instead of failing.
///
/// # Panics
/// Panics when either dispatch settles differently or a provider is called.
#[tokio::test]
async fn revoked_connection_fails_closed_and_key_outage_retries() {
    let transit = TransitFixture::start().await;
    let delivery = Delivery::start_on(Some(transit_config(&transit.uri(), "ops", &[]))).await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let revoked = delivery.reaction("revoked", slack("C0123456789")).await;
    let hooked = delivery
        .reaction("hooked", hook(&origin, "/hook/outage"))
        .await;
    delivery.fail_binding("owner", &[&revoked, &hooked]).await;
    let (_, list) = delivery
        .call(
            Method::GET,
            "/v1/tenants/test-tenant-1/operator-connections",
            None,
        )
        .await;
    let slack_id = list["connections"]
        .as_array()
        .expect("connection list")
        .iter()
        .find(|view| view["provider"] == "slack")
        .and_then(|view| view["connection_id"].as_str())
        .expect("slack connection")
        .to_owned();
    let (status, view) = delivery
        .call(
            Method::DELETE,
            &format!("/v1/tenants/test-tenant-1/operator-connections/{slack_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");

    let outage = OperatorSecrets::new(Some(Arc::new(
        WyrdKms::new(&transit_config(&unreachable_endpoint(), "ops", &[]), false)
            .expect("transit facade builds"),
    )));
    let running = delivery.spawn_replica(
        outage,
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 2, |row| {
            row.status != "pending" && row.status != "running"
        })
        .await;
    running.stop().await;
    let settled = |uid: &Attached| {
        let row = &rows[&uid.digest];
        (row.status.as_str(), row.error_code.as_deref())
    };
    assert_eq!(
        settled(&revoked),
        ("failed", Some("connection_unavailable"))
    );
    assert_eq!(
        settled(&hooked),
        ("retrying", Some("credential_store_unavailable"))
    );
    assert!(
        delivery
            .mock
            .received_requests()
            .await
            .expect("recorded")
            .is_empty(),
        "no provider is called without an authorized, decrypted credential"
    );
}

/// Under the production Operator defaults a transient failure retries after
/// 30 seconds, a later retry is clipped to the dispatch's five-minute
/// deadline, and once PostgreSQL's clock passes that deadline the dispatch
/// fails `deadline_exceeded` without another provider call. The test moves
/// `created_at` back instead of waiting, because the deadline is measured
/// from it in the database. The history retains the failure no attempt made.
///
/// # Panics
/// Panics when the schedule, clipping, deadline failure, or history differs.
#[tokio::test]
async fn production_schedule_retries_within_the_delivery_deadline() {
    let delivery = Delivery::start().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&delivery.mock)
        .await;
    let flaky = delivery
        .reaction("flaky", hook(&origin, "/hook/flaky"))
        .await;
    delivery.fail_binding("owner", &[&flaky]).await;
    let limits = Delivery::limits();
    assert_eq!(
        (limits.operator_deadline, limits.operator_attempts),
        (Duration::from_mins(5), 3),
        "production Operator defaults"
    );
    let running = delivery.spawn(
        delivery.server.state(),
        &limits,
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let backdate = |seconds: i32| {
        let pool = delivery.assertion.clone();
        async move {
            sqlx::query(
                "UPDATE wyrd.operator_dispatches \
                    SET created_at = created_at - make_interval(secs => $2), \
                        next_attempt_at = statement_timestamp() \
                  WHERE execution_id = $1",
            )
            .bind(run.as_uuid())
            .bind(f64::from(seconds))
            .execute(&pool)
            .await
            .expect("dispatch backdates");
        }
    };

    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "retrying" && row.attempts == 1)
        .await;
    let row = &rows[&flaky.digest];
    assert_eq!(row.error_code.as_deref(), Some("provider_transient"));
    assert_eq!(row.delay.expect("retry is scheduled").round(), 30.0);

    backdate(290).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "retrying" && row.attempts == 2)
        .await;
    let clipped = rows[&flaky.digest].delay.expect("retry is scheduled");
    assert!(
        (5.0..=10.5).contains(&clipped),
        "the two-minute backoff is clipped to the deadline: {clipped}"
    );

    backdate(15).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "failed")
        .await;
    running.stop().await;
    let row = &rows[&flaky.digest];
    assert_eq!(
        (row.attempts, row.error_code.as_deref()),
        (2, Some("deadline_exceeded"))
    );
    assert_eq!(delivery.requests("/hook/flaky").await.len(), 2);
    let detail = delivery.delivery(row.dispatch_id).await;
    assert_eq!(
        attempts(&detail)[0],
        (2, "failed", Some("deadline_exceeded"), false)
    );
}

/// A pass that fails an exhausted dispatch and then rolls back records
/// nothing: the attempt still in flight settles the dispatch `delivered`, and
/// that is the only outcome its history retains.
///
/// The attempt's lease and deadline are moved into the past while the provider
/// holds its answer, so the worker's next pass exhausts the dispatch. A
/// deferred trigger refuses that pass at its commit and counts the refusals in
/// a sequence, which a rollback leaves advanced.
///
/// # Panics
/// Panics when no pass was rolled back before the provider answered, or when
/// the settled outcome or the retained history differs.
#[tokio::test]
async fn rolled_back_exhaustion_leaves_the_competing_settlement_as_history() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(5)))
        .mount(&delivery.mock)
        .await;
    sqlx::raw_sql(
        "CREATE SEQUENCE wyrd.refused_exhaustions; \
         CREATE FUNCTION wyrd.refuse_exhaustion() RETURNS trigger \
             LANGUAGE plpgsql SECURITY DEFINER AS $$ \
         BEGIN \
             PERFORM nextval('wyrd.refused_exhaustions'); \
             RAISE EXCEPTION 'the pass does not commit'; \
         END $$; \
         CREATE CONSTRAINT TRIGGER refuse_exhaustion \
             AFTER UPDATE ON wyrd.operator_dispatches \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW \
             WHEN (NEW.status = 'failed') EXECUTE FUNCTION wyrd.refuse_exhaustion()",
    )
    .execute(&delivery.assertion)
    .await
    .expect("the refusal installs");
    let held = delivery
        .reaction("held", hook(&delivery.mock.uri(), "/hook/held"))
        .await;
    delivery.fail_binding("owner", &[&held]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    delivery
        .wait_dispatches(run, 1, |row| row.status == "running")
        .await;
    sqlx::query(
        "UPDATE wyrd.operator_dispatches \
            SET created_at = created_at - INTERVAL '1 hour', \
                lease_expires_at = statement_timestamp() \
          WHERE execution_id = $1 AND status = 'running'",
    )
    .bind(run.as_uuid())
    .execute(&delivery.assertion)
    .await
    .expect("the lease and deadline pass");

    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status != "running")
        .await;
    running.stop().await;
    let row = &rows[&held.digest];
    assert_eq!((row.status.as_str(), row.attempts), ("delivered", 1));
    let (refused,): (bool,) = sqlx::query_as("SELECT is_called FROM wyrd.refused_exhaustions")
        .fetch_one(&delivery.assertion)
        .await
        .expect("refusals read");
    assert!(refused, "a pass exhausted the dispatch and rolled back");
    let detail = delivery.delivery(row.dispatch_id).await;
    assert_eq!(attempts(&detail), [(1, "delivered", None, false)]);
}

/// An attempt that times out after PagerDuty accepted it is ambiguous: the
/// retry resends the same `dedup_key`, so PagerDuty collapses the duplicate,
/// and the completed Verifier run and its result are untouched. No Alert row
/// or table exists anywhere in the database or the Bifrost catalog.
///
/// # Panics
/// Panics when the retry changes the dedup key, the run or result changes, or
/// an Alert table exists.
#[tokio::test]
async fn ambiguous_pagerduty_retry_reuses_the_dedup_key() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/pagerduty"))
        .respond_with(
            ResponseTemplate::new(202)
                .set_body_json(json!({ "status": "success" }))
                .set_delay(Duration::from_secs(2)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/pagerduty"))
        .respond_with(ResponseTemplate::new(202).set_body_json(json!({ "status": "success" })))
        .mount(&delivery.mock)
        .await;
    let paged = delivery
        .reaction(
            "paged",
            json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                    "connection": "ops-pagerduty", "route": "retention",
                    "severity": "warning", "summary": "{{verifier_ref}} failed" } }),
        )
        .await;
    delivery.fail_binding("owner", &[&paged]).await;
    let limits = RuntimeLimits {
        operator_attempt_timeout: Duration::from_millis(500),
        ..Delivery::limits()
    };
    let running = delivery.spawn(
        delivery.server.state(),
        &limits,
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "retrying")
        .await;
    assert_eq!(
        rows[&paged.digest].error_code.as_deref(),
        Some("attempt_timed_out")
    );
    let before = delivery.seed.execution(run).await.expect("execution reads");
    assert_eq!(before.status, "completed");
    delivery.make_retries_due(run).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| row.status == "delivered")
        .await;
    running.stop().await;
    let dispatch_id = rows[&paged.digest].dispatch_id.to_string();
    assert_eq!(rows[&paged.digest].attempts, 2);

    let keys: Vec<Value> = delivery
        .requests("/pagerduty")
        .await
        .iter()
        .map(|page| page.body_json::<Value>().expect("pagerduty JSON")["dedup_key"].clone())
        .collect();
    assert_eq!(
        keys,
        vec![json!(dispatch_id), json!(dispatch_id)],
        "both attempts carry the stable dispatch ID"
    );
    let after = delivery.seed.execution(run).await.expect("execution reads");
    assert_eq!(
        (after.status, after.result_id),
        (before.status, before.result_id),
        "delivery never changes the Verifier result"
    );
    assert_eq!(
        delivery.seed.executions().await.expect("executions read"),
        vec![run]
    );

    let alert_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.tables WHERE table_name ILIKE '%alert%'",
    )
    .fetch_one(&delivery.assertion)
    .await
    .expect("catalog reads");
    let alert_datasets: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM vala.bifrost_tables WHERE fqn ILIKE '%alert%'")
            .fetch_one(&delivery.assertion)
            .await
            .expect("bifrost catalog reads");
    assert_eq!(
        (alert_tables, alert_datasets),
        (0, 0),
        "no Alert table exists"
    );
}

/// A retry sends what its dispatch froze: after the provider fails, both
/// destinations are edited to another channel and message, and the second
/// attempts still post the original channel and rendered message under the
/// same dispatch IDs, with the stored destination identity, revision and
/// message source unchanged. A run that fails after the edit uses the new
/// target and revision. A binding's own message is recorded as the binding's
/// and outlives the edit of the destination's.
///
/// # Panics
/// Panics when a retry follows the edited destination, a dispatch is
/// replaced or its frozen provenance changes, or a later run keeps the old
/// target.
#[tokio::test]
async fn retry_delivers_the_frozen_destination_after_an_edit() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .with_priority(1)
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let channel = |id: &str, text: &str| {
        json!({ "kind": "slack", "connection": "ops-slack", "channel_id": id,
                "text": format!("{text} {{{{execution_id}}}}") })
    };
    let posted = delivery
        .reaction(
            "alerts",
            json!({ "kind": "notify", "channel": channel("CBEFORE", "before") }),
        )
        .await;
    delivery
        .reaction(
            "pages",
            json!({ "kind": "notify", "channel": channel("PBEFORE", "before") }),
        )
        .await;
    let overridden = Attached::new(json!({ "kind": "destination", "destination": "pages",
        "message": "bound {{execution_id}}" }));
    delivery
        .fail_binding("owner", &[&posted, &overridden])
        .await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(2),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let first = delivery
        .wait_dispatches(run, 2, |row| row.status == "retrying")
        .await;
    let frozen = delivery.provenance(run).await;
    let from = |id: &str, text: &str, name: &str, revision: i64, source: &str| {
        (
            channel(id, text),
            name.to_owned(),
            revision,
            source.to_owned(),
        )
    };
    assert_eq!(
        frozen,
        BTreeMap::from([
            (
                posted.digest.clone(),
                from("CBEFORE", "before", "alerts", 1, "destination")
            ),
            (
                overridden.digest.clone(),
                from("PBEFORE", "bound", "pages", 1, "binding")
            ),
        ])
    );

    let tenant = delivery.server.data_tenant_id();
    let mut conn = delivery
        .server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    for (name, id) in [("alerts", "CAFTER"), ("pages", "PAFTER")] {
        let stored = find_destinations(&mut conn, &[name])
            .await
            .expect("destination reads")
            .pop()
            .expect("destination exists");
        update_destination(
            &mut conn,
            &stored,
            &serde_json::from_value(channel(id, "after")).expect("channel parses"),
            OperatorConnectionStatus::Active,
            PrincipalId::new(Uuid::now_v7()),
        )
        .await
        .expect("destination updates")
        .expect("the observed revision is current");
    }
    conn.commit().await.expect("edit commits");

    delivery.make_retries_due(run).await;
    let retried = delivery
        .wait_dispatches(run, 2, |row| row.status == "delivered")
        .await;
    for reaction in [&posted, &overridden] {
        assert_eq!(
            (
                retried[&reaction.digest].dispatch_id,
                retried[&reaction.digest].attempts
            ),
            (first[&reaction.digest].dispatch_id, 2)
        );
    }
    assert_eq!(
        delivery.provenance(run).await,
        frozen,
        "neither the edit nor the retry rewrites what the dispatch froze"
    );
    delivery
        .fail_binding("later", &[&posted, &overridden])
        .await;
    let later = delivery.new_run(&[run]).await;
    delivery
        .wait_dispatches(later, 2, |row| row.status == "delivered")
        .await;
    assert_eq!(
        delivery.provenance(later).await,
        BTreeMap::from([
            (
                posted.digest.clone(),
                from("CAFTER", "after", "alerts", 2, "destination")
            ),
            (
                overridden.digest.clone(),
                from("PAFTER", "bound", "pages", 2, "binding")
            ),
        ])
    );
    running.stop().await;

    let mut posts: Vec<(String, String)> = delivery
        .requests("/slack")
        .await
        .iter()
        .map(|post| {
            let body = post.body_json::<Value>().expect("slack JSON");
            let text = |field: &str| body[field].as_str().expect("slack text").to_owned();
            (text("channel"), text("text"))
        })
        .collect();
    posts.sort();
    let post = |id: &str, text: String| (id.to_owned(), text);
    assert_eq!(
        posts,
        vec![
            post("CAFTER", format!("after {later}")),
            post("CBEFORE", format!("before {run}")),
            post("CBEFORE", format!("before {run}")),
            post("PAFTER", format!("bound {later}")),
            post("PBEFORE", format!("bound {run}")),
            post("PBEFORE", format!("bound {run}")),
        ]
    );
}

/// Authority is resolved again for every attempt: once the owner loses
/// `destinations:invoke` alone, keeping every other operation its Role
/// carried, both the notification and the HTTP request that were waiting to
/// retry fail `authority_refused`, and no provider request of any kind is
/// sent.
///
/// # Panics
/// Panics when a revoked owner's retry sends any provider request or settles
/// differently.
#[tokio::test]
async fn revoked_owner_stops_the_retry_before_the_provider() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&delivery.mock)
        .await;
    let origin = delivery.mock.uri();
    let posted = delivery.reaction("alerts", slack("C0123456789")).await;
    let hooked = delivery.reaction("hook", hook(&origin, "/hook/down")).await;
    delivery.fail_binding("owner", &[&posted, &hooked]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    delivery
        .wait_dispatches(run, 2, |row| row.status == "retrying")
        .await;

    let sent = delivery.ledger().await;
    assert_eq!(sent.len(), 2, "each provider was tried once: {sent:?}");
    let account = delivery
        .seed
        .runtime_account("owner")
        .await
        .expect("runtime account reads");
    let kept: Vec<_> = BUILTIN_ROLES
        .iter()
        .find(|role| role.name == "workload")
        .expect("the workload Role is built in")
        .operations
        .iter()
        .filter(|held| (&held.resource, &held.action) != (&Resource::Destinations, &Action::Invoke))
        .collect();
    delivery
        .server
        .seed_role("workload_silent", &kept)
        .await
        .expect("the narrowed Role seeds");
    let mut conn = delivery
        .server
        .tenant_conn_for(delivery.server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let narrowed = sqlx::query(
        "UPDATE wyrd.auth_role_bindings \
            SET role_id = (SELECT id FROM wyrd.auth_roles WHERE name = 'workload_silent') \
          WHERE service_account_id = $1",
    )
    .bind(account.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the invoke grant is revoked");
    assert_eq!(narrowed.rows_affected(), 1, "one Role carried it");
    advance_authorization_revision(&mut conn)
        .await
        .expect("the revocation is announced");
    conn.commit().await.expect("revocation commits");
    delivery.make_retries_due(run).await;
    let rows = delivery
        .wait_dispatches(run, 2, |row| row.status == "failed")
        .await;
    running.stop().await;

    for reaction in [&posted, &hooked] {
        assert_eq!(
            rows[&reaction.digest].error_code.as_deref(),
            Some("authority_refused")
        );
    }
    assert_eq!(
        delivery.ledger().await,
        sent,
        "the refused retry sends nothing anywhere"
    );
}

/// Connection authority is resolved per attempt inside the dispatch's tenant:
/// a reaction naming a connection that exists only in another tenant, and
/// one naming no connection at all, each fail `connection_unavailable` at
/// delivery time without a provider call.
///
/// # Panics
/// Panics when either dispatch settles differently or a provider is called.
#[tokio::test]
async fn foreign_or_missing_connection_fails_at_delivery() {
    let delivery = Delivery::boot().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let other = delivery
        .server
        .seed_tenant("operator-foreign")
        .await
        .expect("tenant seeds");
    let foreign_admin = delivery
        .server
        .bootstrap_service_in_tenant(other, "operator-foreign-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign_jwt = delivery
        .server
        .exchange_api_key(foreign_admin.api_key().expect("api key"))
        .await
        .expect("api key exchanges");
    let (status, view) = delivery
        .call_as(
            &foreign_jwt,
            Method::POST,
            "/v1/tenants/operator-foreign/operator-connections",
            Some(&json!({ "provider": "http", "name": "ops-elsewhere",
                          "origin": delivery.mock.uri(),
                          "auth": { "scheme": "bearer", "token": HOOK_KEY } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{view}");
    let hook_on = |connection: &str| {
        Attached::new(json!({ "kind": "http", "method": "post",
            "url": format!("{}/hook/{connection}", delivery.mock.uri()),
            "auth": { "scheme": "bearer", "connection": connection } }))
    };
    let (foreign, missing) = (hook_on("ops-elsewhere"), hook_on("ops-missing"));
    delivery
        .seed
        .reacting_service(
            "owner",
            &delivery.verifier,
            &[foreign.reaction.clone(), missing.reaction.clone()],
        )
        .await
        .expect("owner seeds");
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 2, |row| {
            row.status != "pending" && row.status != "running"
        })
        .await;
    running.stop().await;
    for uid in [&foreign, &missing] {
        let row = &rows[&uid.digest];
        assert_eq!(
            (row.status.as_str(), row.error_code.as_deref()),
            ("failed", Some("connection_unavailable")),
            "{row:?}"
        );
    }
    assert!(
        delivery
            .mock
            .received_requests()
            .await
            .expect("recorded")
            .is_empty(),
        "no provider is called without a connection in the dispatch's tenant"
    );
}

/// A stored envelope opens only for the connection and tenant it was sealed
/// for. With the same tenant's other connection's envelope, another tenant's
/// envelope for the same connection name, or an altered envelope in place,
/// each dispatch fails `credential_invalid` without a provider call, so no
/// copied secret reaches a provider, while the untouched connection beside
/// them still delivers with its own key.
///
/// # Panics
/// Panics when an envelope cannot be replaced, a dispatch settles otherwise,
/// or a provider receives anything but the intact connection's key.
#[tokio::test]
async fn copied_or_altered_envelopes_fail_closed_at_delivery() {
    let delivery = Delivery::boot().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let connection = |name: &str, key: &str| {
        json!({ "provider": "http", "name": name, "origin": origin,
                "auth": { "scheme": "header", "name": "X-Api-Key", "value": key } })
    };
    delivery
        .connect(&[
            connection("hooks-cross-tenant", "cross-tenant-key"),
            connection("hooks-cross-owner", "cross-owner-key"),
            connection("hooks-altered", "altered-key"),
            connection("hooks-intact", "intact-key"),
        ])
        .await;
    let other = delivery
        .server
        .seed_tenant("operator-copied")
        .await
        .expect("tenant seeds");
    let foreign_admin = delivery
        .server
        .bootstrap_service_in_tenant(other, "operator-copied-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign_jwt = delivery
        .server
        .exchange_api_key(foreign_admin.api_key().expect("api key"))
        .await
        .expect("api key exchanges");
    let (status, view) = delivery
        .call_as(
            &foreign_jwt,
            Method::POST,
            "/v1/tenants/operator-copied/operator-connections",
            Some(&connection("hooks-cross-tenant", "foreign-tenant-key")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{view}");

    let copy = |target: &str, source_tenant: DataTenantId, source: &str| {
        sqlx::query(
            "UPDATE wyrd.operator_connections SET secret_ciphertext = \
               (SELECT secret_ciphertext FROM wyrd.operator_connections \
                 WHERE data_tenant_id = $1 AND name = $2) \
             WHERE data_tenant_id = $3 AND name = $4",
        )
        .bind(source_tenant.as_uuid())
        .bind(source.to_owned())
        .bind(delivery.seed.tenant().as_uuid())
        .bind(target.to_owned())
        .execute(&delivery.assertion)
    };
    copy("hooks-cross-tenant", other, "hooks-cross-tenant")
        .await
        .expect("cross-tenant envelope copies");
    copy("hooks-cross-owner", delivery.seed.tenant(), "hooks-intact")
        .await
        .expect("cross-owner envelope copies");
    sqlx::query(
        "UPDATE wyrd.operator_connections \
            SET secret_ciphertext = overlay(secret_ciphertext PLACING \
                  decode(lpad(to_hex(get_byte(secret_ciphertext, length(secret_ciphertext) - 1) # 1), 2, '0'), 'hex') \
                  FROM length(secret_ciphertext)) \
          WHERE data_tenant_id = $1 AND name = 'hooks-altered'",
    )
    .bind(delivery.seed.tenant().as_uuid())
    .execute(&delivery.assertion)
    .await
    .expect("envelope alters in place");

    let hook_on = |connection: &str| {
        json!({ "kind": "http", "method": "post", "url": format!("{origin}/hook/{connection}"),
                "auth": { "scheme": "header", "name": "x-api-key", "connection": connection },
                "body": { "verdict": "{{verdict}}" } })
    };
    let mut operators = Vec::new();
    for name in [
        "hooks-cross-tenant",
        "hooks-cross-owner",
        "hooks-altered",
        "hooks-intact",
    ] {
        operators.push(delivery.reaction(name, hook_on(name)).await);
    }
    delivery
        .fail_binding("owner", &operators.iter().collect::<Vec<_>>())
        .await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 4, |row| {
            row.status != "pending" && row.status != "running"
        })
        .await;
    running.stop().await;
    let settled: Vec<(&str, Option<&str>)> = operators
        .iter()
        .map(|uid| {
            let row = &rows[&uid.digest];
            (row.status.as_str(), row.error_code.as_deref())
        })
        .collect();
    assert_eq!(
        settled,
        [
            ("failed", Some("credential_invalid")),
            ("failed", Some("credential_invalid")),
            ("failed", Some("credential_invalid")),
            ("delivered", None),
        ]
    );
    let keys: Vec<(String, String)> = delivery
        .mock
        .received_requests()
        .await
        .expect("recorded")
        .iter()
        .map(|request| {
            let key = request
                .headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            (request.url.path().to_owned(), key.to_owned())
        })
        .collect();
    assert_eq!(
        keys,
        [("/hook/hooks-intact".to_owned(), "intact-key".to_owned())],
        "only the intact connection reaches its provider, with its own key"
    );
}

/// A Slack template referencing `drift.*` fields renders the frozen counts of
/// the failed Drift run, agreeing with its server-written `summary`.
///
/// # Panics
/// Panics when the dispatch is not delivered or the posted text differs.
#[tokio::test]
async fn drift_counts_render_into_the_slack_message() {
    let delivery = Delivery::start().await;
    Mock::given(method("POST"))
        .and(path("/slack"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&delivery.mock)
        .await;
    let posted = delivery
        .reaction(
            "counted",
            json!({ "kind": "notify", "channel": { "kind": "slack", "connection": "ops-slack",
                    "channel_id": "C0123456789",
                    "text": "{{drift.drifted_features}}/{{drift.total_features}} drifted | {{summary}}" } }),
        )
        .await;
    delivery.fail_binding("owner", &[&posted]).await;
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| {
            row.status != "pending" && row.status != "running"
        })
        .await;
    running.stop().await;
    assert!(
        rows.values().all(|row| row.status == "delivered"),
        "{rows:?}"
    );
    let sent: Vec<Value> = delivery
        .requests("/slack")
        .await
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("slack body is JSON"))
        .collect();
    assert_eq!(
        sent,
        [json!({ "channel": "C0123456789",
                 "text": "1/1 drifted | Verdict failed: 1 of 1 requirements failed." })]
    );
}

/// Gated live release smoke: a failed verdict posts to a dedicated Slack test
/// channel through the production Operator runner and the public Slack
/// endpoint.
///
/// Reads `WYRD_LIVE_SLACK_BOT_TOKEN`, `WYRD_LIVE_SLACK_WORKSPACE_ID`, and
/// `WYRD_LIVE_SLACK_CHANNEL_ID`; never runs in a credential-free lane.
///
/// # Panics
/// Panics when a credential is unset or the dispatch is not delivered.
#[tokio::test]
#[ignore = "live release smoke: needs Slack test credentials"]
async fn live_smoke_delivers_to_slack() {
    live_smoke(
        json!({ "provider": "slack", "name": "ops-slack",
                "workspace_id": live_env("WYRD_LIVE_SLACK_WORKSPACE_ID"),
                "bot_token": live_env("WYRD_LIVE_SLACK_BOT_TOKEN") }),
        slack(&live_env("WYRD_LIVE_SLACK_CHANNEL_ID")),
    )
    .await;
}

/// Delivers one failed-verdict incident to a real PagerDuty Events API v2
/// integration through the production runner and default endpoint.
///
/// Reads `WYRD_LIVE_PAGERDUTY_KEY`; never runs in a credential-free lane.
///
/// # Panics
/// Panics when the credential is unset or the dispatch is not delivered.
#[tokio::test]
#[ignore = "live release smoke: needs PagerDuty test credentials"]
async fn live_smoke_delivers_to_pagerduty() {
    live_smoke(
        json!({ "provider": "pager_duty", "name": "ops-pagerduty",
                "integration_key": live_env("WYRD_LIVE_PAGERDUTY_KEY") }),
        json!({ "kind": "notify", "channel": { "kind": "pager_duty",
                "connection": "ops-pagerduty", "route": "wyrd-live-smoke",
                "severity": "info", "summary": "Wyrd live smoke {{execution_id}}" } }),
    )
    .await;
}

/// Reads one required live-smoke credential from the environment.
///
/// # Panics
/// Panics naming the variable when it is unset.
fn live_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is set"))
}

/// Registers `connection` and one Operator `spec` on a failing binding, runs
/// the production worker against the real provider endpoints, and waits for
/// the single dispatch to settle.
///
/// # Panics
/// Panics when the dispatch settles in any status other than `delivered`.
async fn live_smoke(connection: Value, spec: Value) {
    let delivery = Delivery::boot().await;
    delivery.connect(&[connection]).await;
    let operator = delivery.reaction("live", spec).await;
    delivery.fail_binding("owner", &[&operator]).await;
    let running = delivery.spawn_to(
        delivery.server.state(),
        &Delivery::limits(),
        &failing_script(1),
        &CapabilityCrash::default(),
        None,
        ProviderEndpoints::default(),
    );
    let run = delivery.new_run(&[]).await;
    let rows = delivery
        .wait_dispatches(run, 1, |row| {
            row.status != "pending" && row.status != "running"
        })
        .await;
    running.stop().await;
    for row in rows.values() {
        assert_eq!(row.status, "delivered", "{row:?}");
    }
}

/// One busy tenant is capped at four concurrent Operator deliveries while
/// another tenant's dispatch still delivers; every dispatch eventually
/// delivers and the process never exceeds its global ceiling.
///
/// # Panics
/// Panics when a ceiling is exceeded, the other tenant is starved, or a
/// dispatch does not deliver.
#[tokio::test]
async fn operator_permits_cap_each_tenant_without_starving_another() {
    let delivery = Delivery::boot().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(2)))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let mut busy = Vec::new();
    for index in 0..6 {
        busy.push(Attached::new(json!({ "kind": "http", "method": "post",
            "url": format!("{origin}/slow?index={index}") })));
    }
    delivery
        .fail_binding("busy", &busy.iter().collect::<Vec<_>>())
        .await;

    let quiet = delivery.quiet_tenant("operator-other").await;
    let other_tenant = quiet.tenant;

    let script = failing_script(2);
    let running = delivery.spawn(
        delivery.server.state(),
        &Delivery::limits(),
        &script,
        &CapabilityCrash::default(),
    );
    let tenant = delivery.seed.tenant();
    let count = |tenant: DataTenantId, status: &'static str| {
        let pool = delivery.assertion.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM wyrd.operator_dispatches \
                  WHERE data_tenant_id = $1 AND status = $2",
            )
            .bind(tenant.as_uuid())
            .bind(status)
            .fetch_one(&pool)
            .await
            .expect("dispatch counts read")
        }
    };
    let deadline = tokio::time::Instant::now() + WAIT;
    let (mut peak, mut other_delivered_while_busy) = (0, false);
    loop {
        let busy_running = count(tenant, "running").await;
        let all_running = busy_running + count(other_tenant, "running").await;
        assert!(
            busy_running <= 4,
            "the busy tenant exceeded its ceiling: {busy_running}"
        );
        assert!(
            all_running <= 16,
            "the process exceeded its ceiling: {all_running}"
        );
        peak = peak.max(busy_running);
        if count(other_tenant, "delivered").await == 1 && count(tenant, "delivered").await < 6 {
            other_delivered_while_busy = true;
        }
        if count(tenant, "delivered").await == 6 && count(other_tenant, "delivered").await == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "dispatches never delivered"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    running.stop().await;
    assert_eq!(peak, 4, "the busy tenant reached its ceiling");
    assert!(
        other_delivered_while_busy,
        "the other tenant delivered while the busy tenant was saturated"
    );
}

/// Running Verifier executions and running Operator dispatches of `tenant`.
///
/// # Panics
/// Panics when either table cannot be read.
async fn running(pool: &PgPool, tenant: DataTenantId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM wyrd.verifier_executions \
                  WHERE data_tenant_id = $1 AND status = 'running'), \
                (SELECT COUNT(*) FROM wyrd.operator_dispatches \
                  WHERE data_tenant_id = $1 AND status = 'running')",
    )
    .bind(tenant.as_uuid())
    .fetch_one(pool)
    .await
    .expect("running counts read")
}

/// Held Verifier runs exceed the former tenant ceiling while slow Operator
/// deliveries retain their separate limits and another tenant progresses.
/// All held work completes after release.
///
/// # Panics
/// Panics when an Operator ceiling is exceeded, Verifier runs are capped,
/// the quiet tenant is starved, or held work does not complete.
#[tokio::test]
async fn verifiers_progress_while_operator_deliveries_are_capped() {
    let delivery = Delivery::boot().await;
    let origin = delivery.mock.uri();
    Mock::given(method("POST"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(8)))
        .mount(&delivery.mock)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&delivery.mock)
        .await;
    let mut slow = Vec::new();
    for index in 0..6 {
        slow.push(Attached::new(json!({ "kind": "http", "method": "post",
            "url": format!("{origin}/slow?index={index}") })));
    }
    let busy_owner = delivery
        .fail_binding("busy", &slow.iter().collect::<Vec<_>>())
        .await;
    let quiet = delivery.quiet_tenant("pools-quiet").await;
    let busy = delivery.seed.tenant();
    let limits = RuntimeLimits {
        drain_grace: Duration::from_millis(200),
        ..Delivery::limits()
    };
    assert_eq!(
        (
            limits.operator_global_permits,
            limits.operator_tenant_permits
        ),
        (16, 4),
        "production permit defaults"
    );
    let script = failing_script(2);
    let runtime = delivery.spawn(
        delivery.server.state(),
        &limits,
        &script,
        &CapabilityCrash::default(),
    );
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let quiet_dispatches: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wyrd.operator_dispatches WHERE data_tenant_id = $1",
        )
        .bind(quiet.tenant.as_uuid())
        .fetch_one(&delivery.assertion)
        .await
        .expect("dispatches read");
        if running(&delivery.assertion, busy).await.1 == 4 && quiet_dispatches == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "binding runs never fanned out"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    script.hold();
    for _ in 0..8 {
        script.push(EngineOutcome::Completed(passed_outcome().into()));
    }
    let mut held = Vec::new();
    for _ in 0..6 {
        held.push((
            &delivery.seed,
            delivery
                .seed
                .submit(&delivery.verifier, &busy_owner, BTreeMap::new())
                .await
                .expect("busy run enqueues"),
        ));
    }
    for _ in 0..2 {
        held.push((
            &quiet.seed,
            quiet
                .seed
                .submit(&quiet.verifier, &quiet.owner, BTreeMap::new())
                .await
                .expect("quiet run enqueues"),
        ));
    }
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (busy_runs, busy_dispatches) = running(&delivery.assertion, busy).await;
        let (quiet_runs, quiet_dispatches) = running(&delivery.assertion, quiet.tenant).await;
        assert!(
            busy_dispatches <= 4,
            "the busy tenant exceeded its Operator ceiling: {busy_dispatches} dispatches"
        );
        assert!(
            busy_dispatches + quiet_dispatches <= 16,
            "the process-wide Operator ceiling was exceeded"
        );
        // The quiet delivery settles on its own task, so it is awaited in the
        // same poll that sees the busy tenant saturated: both holding at once
        // is the claim, and a starved quiet tenant reaches the deadline.
        let quiet_delivered: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM wyrd.operator_dispatches \
              WHERE data_tenant_id = $1 AND status = 'delivered'",
        )
        .bind(quiet.tenant.as_uuid())
        .fetch_one(&delivery.assertion)
        .await
        .expect("quiet dispatch reads");
        // A claimed run recovers its execution state before its engine
        // starts, so every run having started is polled, not assumed.
        let entered = script.entered();
        if (
            busy_runs,
            busy_dispatches,
            quiet_runs,
            quiet_delivered,
            entered,
        ) == (6, 4, 2, 1, 10)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pools never saturated with the quiet tenant delivered and every \
             Verifier run started: busy {busy_runs}/{busy_dispatches}, quiet \
             {quiet_runs}, delivered {quiet_delivered}, started {entered} of 10"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    script.release();
    for (seed, run) in held {
        let deadline = tokio::time::Instant::now() + WAIT;
        while seed.execution(run).await.expect("execution reads").status != "completed" {
            assert!(
                tokio::time::Instant::now() < deadline,
                "held run never completed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    runtime.stop().await;
}

/// Publish a new owner-only file key `next` beside `server`'s generated
/// `[kms]` key and return a facade rotated onto it with that key retained,
/// as a rolling replica configures it.
///
/// # Panics
/// Panics when the server used no generated key or the key cannot be written.
fn rotated_file_kms(server: &WyrdTestServer) -> Arc<WyrdKms> {
    use std::os::unix::fs::PermissionsExt as _;

    use base64::Engine as _;
    let dir = server.kms_dir_for_test().expect("generated key directory");
    let next = dir.join("next");
    if !next.exists() {
        std::fs::write(
            &next,
            base64::engine::general_purpose::STANDARD.encode([8_u8; 32]),
        )
        .expect("key next writes");
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    let mut config = server.kms_config_for_test().clone();
    config.retained_keys = vec![config.active_key.take().expect("active key")];
    config.active_key = Some("next".to_owned());
    Arc::new(WyrdKms::new(&config, false).expect("rotated file facade builds"))
}

/// A loopback URL nothing listens on.
///
/// # Panics
/// Panics when no loopback port can be reserved.
fn unreachable_endpoint() -> String {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("port reserves");
    let endpoint = format!("http://{}", closed.local_addr().expect("addr"));
    drop(closed);
    endpoint
}
