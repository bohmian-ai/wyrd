//! Verification control-plane routes through the authenticated HTTP surface.
//!
//! Drives `GET /v1/tenants/{tenantKey}/verification/bindings/{id}`, `POST /v1/tenants/{tenantKey}/verification/enqueue`,
//! `GET /v1/tenants/{tenantKey}/verification/executions/{id}`, and `POST /v1/tenants/{tenantKey}/verification/execute`
//! against the in-process server and the repository-managed Postgres:
//! acknowledged enqueue under the caller's authority, Idempotency-Key replay
//! and conflict, every refusal before staging, the audited allow and deny
//! decisions, and tenant isolation. No runtime claims the queue, so every
//! accepted execution stays `pending`; direct executions judge inline and never
//! enqueue. Verification Files travel the shared `/v1/tenants/{tenantKey}/cards/upload/*`
//! lifecycle under their persisted File ownership and are reused only from a
//! completed File inventory record. It also proves the tenant's internal SYSTEM result writer is
//! unreachable through the public principal and credential routes, and that a
//! local publication download plan is redeemed under `verifier:read` alone.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, Response, StatusCode, header};
use serde_json::{Value, json};
use sha2::Digest as _;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_server_bifrost::config::ScribeRuntimeConfig;
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::drift::DriftEngine;
use wyrd_server_verification::scheduler::VerificationScheduler;
use wyrd_spec::auth::{
    Attribution, CardPermissionScope, PermissionScope, PrincipalId, Sha256Hex, TokenAudience,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{BindingId, CardName, CardUid, DataTenantId, ExecutionId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::storage::{ObjectDetail, ObjectState};
use wyrd_sql::queries::cards::card_scopes;
use wyrd_sql::queries::verifier_executions::{
    ScheduleOutcome, ScheduleTick, VerifierExecutionQueue,
};
use wyrd_storage::tenant_path;
use wyrd_testing::human_login::FIXTURE_TENANT_SLUG;
use wyrd_testing::verification::{Published, VerificationFixture};
use wyrd_testing::{Bootstrap, WyrdTestServer};

use wrong_target::{assert_wrong_target_http, assert_wrong_target_mcp, mcp_call, mcp_tool};

mod wrong_target;

/// How long an acknowledged submission may take to become readable.
const VISIBLE: Duration = Duration::from_secs(10);

/// An assertion Verifier spec whose one requirement holds when the inline
/// `answer` slot equals `1`.
fn answer_is_one() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
        }]
    })
}

/// A PSI Drift Verifier spec over the `score` samples, never ready until its
/// baseline is fitted.
fn psi_drift() -> Value {
    json!({
        "inputs": { "samples": { "type": "samples", "features": ["score"] } },
        "requirements": [{
            "id": "drift",
            "statement": "The window does not drift.",
            "check": {
                "kind": "drift", "on": "inputs.samples", "method": "Psi",
                "signal": { "kind": "Distribution",
                            "baseline_ref": { "kind": "Data", "name": "vr-psi-baseline", "version": "1.0.0" },
                            "features": ["score"] },
                "condition": { "kind": "Statistical" },
                "profile": { "kind": "Psi",
                             "binning_strategy": { "kind": "EqualWidth", "n_bins": 10 },
                             "threshold": { "kind": "Fixed", "value": 0.25 } }
            }
        }]
    })
}

/// The PSI Verifier's baseline Data Card, registered before it so its
/// `baseline_ref` resolves.
fn psi_baseline() -> Value {
    json!({
        "interface": { "kind": "Pandas",
                       "meta": { "framework_version": "2.2.2", "compression": "Snappy" } },
        "schema": { "columns": [{ "name": "score", "dtype": "float64" }] },
        "stats": { "byte_count": 1, "sha256": "0".repeat(64) }
    })
}

/// The tenant fixture: one Service, an assertion Verifier for direct and
/// queued executions, and a ready and an unready Drift binding.
struct Fixture {
    /// The tenant's verification fixture, which reads its queue.
    seed: VerificationFixture,
    /// The Service owning both bindings and the subject of every execution.
    service: CardUid,
    /// Assertion Verifier judging the `answer` slot.
    assertion: CardUid,
    /// Ready Custom Drift Verifier.
    drift: CardUid,
    /// Binding of the Custom Drift Verifier.
    ready_binding: BindingId,
    /// Binding of a PSI Verifier with no fitted baseline.
    unready_binding: BindingId,
}

impl Fixture {
    /// Seed the fixture Cards and bindings in the server's tenant.
    ///
    /// # Panics
    /// Panics when any fixture write fails.
    async fn seed(server: &WyrdTestServer) -> Self {
        let seed = server
            .verification_fixture()
            .await
            .expect("verification fixture provisions");
        let (service, _) = seed.service("vr-service").await.expect("Service registers");
        let assertion = seed
            .verifier("vr-assertion", &answer_is_one())
            .await
            .expect("assertion Verifier registers");
        let drift = seed
            .custom_drift_verifier("vr-custom", "latency", 100.0, 10.0)
            .await
            .expect("Custom Drift Verifier registers");
        seed.declare("Data", "vr-psi-baseline", &psi_baseline())
            .await
            .expect("PSI baseline registers");
        let psi = seed
            .verifier("vr-psi", &psi_drift())
            .await
            .expect("PSI Verifier registers");
        let ready_binding = seed
            .bind_schedule(&service, &service, &drift, "0 2 * * *", Vec::new())
            .await
            .expect("ready binding projects");
        let unready_binding = seed
            .bind_schedule(&service, &service, &psi, "0 2 * * *", Vec::new())
            .await
            .expect("unready binding projects");
        Self {
            seed,
            service,
            assertion,
            drift,
            ready_binding,
            unready_binding,
        }
    }

    /// A request judging the Service with `verifier` over the inline `answer`.
    fn request(&self, verifier: &CardUid, answer: Value) -> Value {
        json!({
            "verifier_card_uid": verifier,
            "card_uid": self.service,
            "inputs": { "answer": { "kind": "json", "value": answer } }
        })
    }

    /// The exact reference of the Service every request judges.
    ///
    /// # Panics
    /// Panics when the reference does not decode, which a registered UID
    /// never causes.
    fn subject_ref(&self) -> CardRef {
        serde_json::from_value(json!({
            "kind": "Service", "name": "vr-service", "version": "1.0.0", "uid": self.service
        }))
        .expect("subject ref decodes")
    }

    /// Count the tenant's queued executions.
    ///
    /// # Panics
    /// Panics when the queue cannot be read.
    async fn queued(&self) -> usize {
        self.seed.executions().await.expect("executions read").len()
    }

    /// Count the tenant's queued executions once every earlier request has
    /// been processed, excluding a sentinel enqueued as `jwt` to order the
    /// read.
    ///
    /// Enqueue answers before Scribe acknowledges the inputs and the
    /// submission writer commits the execution, so a plain count can run
    /// ahead of an earlier request's processing. The tenant's writes are
    /// processed in arrival order on both outboxes, so once the later
    /// sentinel is visible every earlier staged submission has been
    /// processed too.
    ///
    /// # Panics
    /// Panics when the sentinel is not accepted or never becomes visible, or
    /// the queue cannot be read.
    async fn queued_before_sentinel(&self, server: &WyrdTestServer, jwt: &str) -> usize {
        let (status, sentinel) = enqueue(
            server,
            jwt,
            &self.request(&self.assertion, json!("sentinel")),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{sentinel}");
        visible_execution(server, jwt, execution_id(&sentinel)).await;
        self.queued().await - 1
    }
}

/// POST one raw body to `uri` as `jwt`, optionally keyed.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn post(
    server: &WyrdTestServer,
    jwt: &str,
    uri: &str,
    body: String,
    key: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(key) = key {
        request = request.header("Idempotency-Key", key);
    }
    let response = server
        .oneshot_authenticated(jwt, request.body(Body::from(body)).expect("request builds"))
        .await
        .expect("request responds");
    decoded(response).await
}

/// POST one enqueue request as `jwt`, optionally keyed.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn enqueue(
    server: &WyrdTestServer,
    jwt: &str,
    body: &Value,
    key: Option<&str>,
) -> (StatusCode, Value) {
    post(
        server,
        jwt,
        "/v1/tenants/test-tenant-1/verification/enqueue",
        body.to_string(),
        key,
    )
    .await
}

/// POST one raw direct execution body as `jwt` of the fixture tenant.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub(crate) async fn execute(
    server: &WyrdTestServer,
    jwt: &str,
    body: String,
) -> (StatusCode, Value) {
    execute_in(server, FIXTURE_TENANT_SLUG, jwt, body).await
}

/// POST one raw direct execution body as `jwt` under `tenant`'s mount.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn execute_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    body: String,
) -> (StatusCode, Value) {
    let uri = format!("/v1/tenants/{tenant}/verification/execute");
    post(server, jwt, &uri, body, None).await
}

/// The execution ID of an accepted enqueue response.
///
/// # Panics
/// Panics when the response carries no execution ID.
fn execution_id(accepted: &Value) -> ExecutionId {
    serde_json::from_value(accepted["execution_id"].clone()).expect("execution_id is an ID")
}

/// GET one path as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn get(server: &WyrdTestServer, jwt: &str, uri: &str) -> (StatusCode, Value) {
    decoded(read_response(server, jwt, uri).await).await
}

/// Keep binary content intact until the caller checks the status.
///
/// # Panics
/// Panics if the request cannot be built or the server fails to respond.
async fn read_response(server: &WyrdTestServer, jwt: &str, uri: &str) -> Response<Body> {
    server
        .oneshot_authenticated(
            jwt,
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .expect("read request builds"),
        )
        .await
        .expect("read request responds")
}

/// Read `execution` as `jwt` once the queue writer has accepted it.
///
/// Enqueue answers before Scribe acknowledges the inputs and the batched
/// writer accepts the submission, so the status read answers not found until
/// then; this polls through that window.
///
/// # Panics
/// Panics when the execution is not readable within [`VISIBLE`] or a read
/// answers anything but OK or the execution-not-found refusal.
async fn visible_execution(server: &WyrdTestServer, jwt: &str, execution: ExecutionId) -> Value {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let (status, body) = get(server, jwt, &uri).await;
        if status == StatusCode::OK {
            return body;
        }
        assert_eq!(
            body["code"], "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
            "{status}: {body}"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution {execution} never became readable"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Split a response into its status and JSON body.
///
/// # Panics
/// Panics when the body cannot be read or is not JSON.
async fn decoded(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body reads");
    (
        status,
        serde_json::from_slice(&bytes).expect("response body is JSON"),
    )
}

/// Bootstrap a user holding `roles` and return its principal ID and access token.
///
/// # Panics
/// Panics when bootstrapping fails or returns a machine principal.
async fn user(server: &WyrdTestServer, name: &str, roles: &[&str]) -> (Uuid, String) {
    match server
        .bootstrap_user(name, roles)
        .await
        .expect("user bootstraps")
    {
        Bootstrap::User { id, jwt } => (id.as_uuid(), jwt),
        Bootstrap::Machine { .. } => panic!("user bootstrap returned a machine principal"),
    }
}

/// `id` as a bound account, for [`bind_at`].
fn as_user(id: Uuid, jwt: &str) -> Bootstrap {
    Bootstrap::User {
        id: PrincipalId::new(id),
        jwt: jwt.to_owned(),
    }
}

/// Bind `role` to `principal` at the exact registered scope of `card`.
///
/// # Panics
/// Panics when `card` is not registered or the binding fails.
async fn bind_at(server: &WyrdTestServer, principal: &Bootstrap, role: &str, card: &CardUid) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let scope = card_scopes(&mut conn, std::slice::from_ref(card))
        .await
        .expect("the Card scope reads")
        .remove(card)
        .expect("the Card is registered");
    conn.commit().await.expect("read commits");
    server
        .grant_role_at(principal, role, &PermissionScope::Card(scope))
        .await
        .expect("the role binds");
}

/// Exchange a bootstrapped machine principal's API key for an access token
/// rooted at the Card it acts as.
///
/// # Panics
/// Panics when the principal has no API key or Card UID, or the exchange
/// fails.
async fn machine_jwt(server: &WyrdTestServer, machine: &Bootstrap) -> String {
    server
        .exchange_api_key_for_workload(
            machine.api_key().expect("machine has an API key"),
            machine
                .card_ref()
                .and_then(|card| card.uid.as_ref())
                .expect("machine acts as a Card UID"),
        )
        .await
        .expect("rooted exchange succeeds")
}

/// Read one execution's frozen (origin, owner, binding, requester) identity
/// columns.
///
/// # Panics
/// Panics when the execution cannot be read.
async fn execution_identity(
    server: &WyrdTestServer,
    execution: ExecutionId,
) -> (String, Option<Uuid>, Option<Uuid>, Option<Uuid>) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let row = sqlx::query_as(
        "SELECT origin, owner_card_uid, binding_id, sub_principal_id \
           FROM wyrd.verifier_executions WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("execution identity reads");
    conn.commit().await.expect("identity read commits");
    row
}

/// List `principal`'s retained `operation` decisions as (permission, outcome),
/// sorted by outcome.
///
/// # Panics
/// Panics when the Scribe outbox does not settle or retained audit history
/// cannot be read.
async fn decisions(
    server: &WyrdTestServer,
    operation: &str,
    principal: Uuid,
) -> Vec<(String, String)> {
    server
        .await_audit_retained()
        .await
        .expect("audit is retained");
    let mut rows: Vec<(String, String)> = server
        .retained_audit_records(
            server.data_tenant_id(),
            "permission, outcome",
            &format!("operation = '{operation}' AND sub_principal_id = '{principal}'"),
        )
        .await
        .expect("retained audit reads")
        .into_iter()
        .map(|record| {
            let mut fields = record.into_iter().map(Option::unwrap_or_default);
            (
                fields.next().unwrap_or_default(),
                fields.next().unwrap_or_default(),
            )
        })
        .collect();
    rows.sort_by(|left, right| left.1.cmp(&right.1));
    rows
}

/// One allowed or denied `verifier:run` decision.
fn run_decision(outcome: &str) -> (String, String) {
    ("verifier:run".to_owned(), outcome.to_owned())
}

/// Enqueued executions are accepted under the caller's authority, never the
/// binding owner's: a keyed retry shares its execution, a key reused for a
/// different body is refused with the idempotency conflict, unkeyed requests
/// never deduplicate, and the binding and
/// execution status reads return the frozen identities.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, identity, replay, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn enqueued_executions_replay_conflict_and_read_back() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (requester, jwt) = user(&server, "vr-writer", &["editor"]).await;

    let body = fixture.request(&fixture.assertion, json!(1));
    let (status, accepted) = enqueue(&server, &jwt, &body, Some("vr-retry-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let keyed = execution_id(&accepted);
    let (status, replay) = enqueue(&server, &jwt, &body, Some("vr-retry-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(execution_id(&replay), keyed, "same key and body replays");
    let other = fixture.request(&fixture.assertion, json!(2));
    let (status, conflicting) = enqueue(&server, &jwt, &other, Some("vr-retry-0001")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflicting}");
    assert_eq!(
        conflicting["code"], "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT",
        "{conflicting}"
    );
    let (_, first) = enqueue(&server, &jwt, &body, None).await;
    let (_, second) = enqueue(&server, &jwt, &body, None).await;
    assert_ne!(
        execution_id(&first),
        execution_id(&second),
        "no key, no deduplication"
    );

    let execution = visible_execution(&server, &jwt, keyed).await;
    assert_eq!(execution["execution_id"], keyed.to_string());
    assert_eq!(execution["status"], "pending", "{execution}");
    assert_eq!(execution.get("result"), None, "{execution}");
    assert_eq!(execution["dispatches"], json!([]));
    assert_eq!(
        execution_identity(&server, keyed).await,
        ("manual".to_owned(), None, None, Some(requester))
    );
    for accepted in [&first, &second] {
        visible_execution(&server, &jwt, execution_id(accepted)).await;
    }
    assert_eq!(fixture.queued().await, 4, "the replay added no execution");

    let (status, binding) = get(
        &server,
        &jwt,
        &format!(
            "/v1/tenants/test-tenant-1/verification/bindings/{}",
            fixture.ready_binding
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{binding}");
    assert_eq!(binding["owner_card_uid"], fixture.service.to_string());
    assert_eq!(binding["card_uid"], fixture.service.to_string());
    assert_eq!(binding["verifier_card_uid"], fixture.drift.to_string());
    assert_eq!(binding["readiness"], "ready");
    assert_eq!(binding["active"], false);
    let (status, unready) = get(
        &server,
        &jwt,
        &format!(
            "/v1/tenants/test-tenant-1/verification/bindings/{}",
            fixture.unready_binding
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{unready}");
    assert_eq!(unready["readiness"], "baseline_not_ready");

    let decisions = decisions(&server, "verification.enqueue", requester).await;
    assert_eq!(
        decisions,
        vec![run_decision("allowed"); 5],
        "one per request"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Count the tenant's retained `bifrost.verification.execution_inputs` rows,
/// in total and for `execution`, after the Scribe outbox settles.
///
/// # Panics
/// Panics when staged writes do not publish or the rows cannot be read.
async fn input_rows(server: &WyrdTestServer, execution: ExecutionId) -> (usize, usize) {
    server.flush_bifrost().await.expect("inputs publish");
    let rows = server
        .retained_records(
            server.data_tenant_id(),
            "SELECT execution_id FROM bifrost.verification.execution_inputs".to_owned(),
        )
        .await
        .expect("inputs rows read");
    let mine = rows
        .iter()
        .filter(|row| row.first().cloned().flatten() == Some(execution.to_string()))
        .count();
    (rows.len(), mine)
}

/// A keyed enqueue refused for a full Scribe staging share is refused with
/// typed retryable pressure before anything is staged; once the share drains,
/// the identical keyed request is accepted, its replay returns the same
/// execution, and the tenant holds one execution and one inputs row per
/// accepted request, none for the refused attempt.
///
/// Two unkeyed enqueues are accepted and settled first. The test then holds
/// the whole reserved share of [`ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY`] in
/// one reservation for the keyed request, so that request is refused
/// deterministically, and drops the reservation before the retry.
///
/// Both counts are ordered after the requests before them through
/// [`Fixture::queued_before_sentinel`], whose first sentinel remains a
/// queued execution with one inputs row.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, replay, queue, or inputs expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn staging_refusal_recovers_the_same_enqueue_identity() {
    let server = WyrdTestServer::builder()
        .with_scribe_outbox_capacity_for_test(ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY)
        .start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-pressure", &["editor"]).await;
    server.flush_bifrost().await.expect("setup settles");

    let body = fixture.request(&fixture.assertion, json!(1));
    let (ahead, a) = enqueue(&server, &jwt, &body, None).await;
    let (behind, b) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(
        (ahead, behind),
        (StatusCode::ACCEPTED, StatusCode::ACCEPTED),
        "the fills are acknowledged once admitted: {a} {b}"
    );
    server.flush_bifrost().await.expect("the fills settle");

    let (taken, of) = wyrd_runtime::outbox::RESERVED_SHARE;
    let share = server
        .state()
        .bifrost
        .scribe_outbox()
        .reserve(ScribeRuntimeConfig::MIN_OUTBOX_CAPACITY * taken / of)
        .expect("the settled share is free");
    let (status, refused) = enqueue(&server, &jwt, &body, Some("vr-pressure-0001")).await;
    drop(share);
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{refused}");
    assert_eq!(refused["code"], "WYRD_VERIFICATION_429_STAGING_FULL");
    assert_eq!(refused["details"]["retry_after_seconds"], json!(1));
    server.flush_bifrost().await.expect("the share drains");
    assert_eq!(
        fixture.queued_before_sentinel(&server, &jwt).await,
        2,
        "the refusal queued nothing"
    );
    let (status, accepted) = enqueue(&server, &jwt, &body, Some("vr-pressure-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let recovered = execution_id(&accepted);
    assert_eq!(
        input_rows(&server, recovered).await,
        (4, 1),
        "one inputs row per accepted request and the sentinel, none for the refused attempt"
    );
    let (status, replay) = enqueue(&server, &jwt, &body, Some("vr-pressure-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(execution_id(&replay), recovered, "the retry replays");
    assert_eq!(
        fixture.queued_before_sentinel(&server, &jwt).await,
        4,
        "the two fills, the first sentinel, and the recovered call; the replay added none"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Malformed and oversized bodies, an invalid Idempotency-Key, a caller
/// without `verifier:run`, and a caller holding only an unrelated `destinations:invoke` are refused
/// with stable codes before anything is staged, each authorization refusal
/// auditing exactly one `verifier:run` denial; unknown and malformed
/// execution reads are refused with their stable codes.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, queue, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn enqueue_refusals_fail_before_staging() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-refused-writer", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));

    let mut unknown = body.clone();
    unknown["x"] = json!(1);
    let cases = [
        (
            "{".to_owned(),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            unknown.to_string(),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            " ".repeat(1024 * 1024 + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        ),
    ];
    for (raw, status, code) in cases {
        let (actual, problem) = post(
            &server,
            &jwt,
            "/v1/tenants/test-tenant-1/verification/enqueue",
            raw,
            None,
        )
        .await;
        assert_eq!(
            (actual, problem["code"].as_str()),
            (status, Some(code)),
            "{problem}"
        );
    }
    let (status, problem) = enqueue(&server, &jwt, &body, Some("bad key")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");

    let (reader, reader_jwt) = user(&server, "vr-reader", &["viewer"]).await;
    let (status, problem) = enqueue(&server, &reader_jwt, &body, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        decisions(&server, "verification.enqueue", reader).await,
        vec![run_decision("denied")]
    );
    server
        .seed_role("vr_operators_only", &[Permission::destinations_invoke()])
        .await
        .expect("role seeds");
    let (operators_only, operators_only_jwt) =
        user(&server, "vr-operators-only-user", &["vr_operators_only"]).await;
    let (status, problem) = enqueue(&server, &operators_only_jwt, &body, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        decisions(&server, "verification.enqueue", operators_only).await,
        vec![run_decision("denied")]
    );

    let (status, problem) = get(
        &server,
        &jwt,
        &format!(
            "/v1/tenants/test-tenant-1/verification/executions/{}",
            Uuid::now_v7()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert_eq!(problem["code"], "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");
    let (status, problem) = get(
        &server,
        &jwt,
        "/v1/tenants/test-tenant-1/verification/executions/not-a-uuid",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(
        fixture.queued_before_sentinel(&server, &jwt).await,
        0,
        "no refusal staged a submission"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Enqueue is decided by RBAC alone; a caller's Card scope attributes and
/// never authorizes. Holding `verifier:run` on exactly the selected Verifier,
/// the subject family's runtime account rooted at the subject, an unrelated
/// Service rooted at its own Card, an editor Service acting on that Service's
/// behalf, and an editor user are each accepted. The Services hold no
/// `executions:read`, so enqueue cannot come to depend on it; a separate
/// reader observes each execution. A Service granted `verifier:run` only on
/// another Verifier is refused with one audited denial before anything is
/// staged.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, queue, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn enqueue_is_authorized_by_rbac_alone() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let body = fixture.request(&fixture.assertion, json!(1));
    server
        .seed_role("vq_cards", &[Permission::card_read()])
        .await
        .expect("role seeds");
    server
        .seed_role("vq_executions", &[Permission::executions_read_any()])
        .await
        .expect("role seeds");
    server
        .seed_role("vq_run", &[Permission::verifier_run_any()])
        .await
        .expect("role seeds");

    let owner = server
        .credential_registered_service(&fixture.subject_ref(), &["vq_cards"])
        .await
        .expect("subject Service is credentialed");
    bind_at(&server, &owner, "vq_run", &fixture.assertion).await;
    let owner_jwt = machine_jwt(&server, &owner).await;
    let foreign = server
        .bootstrap_service("vq-foreign-service", &["vq_cards"])
        .await
        .expect("unrelated Card-bound Service bootstraps");
    bind_at(&server, &foreign, "vq_run", &fixture.assertion).await;
    let foreign_jwt = machine_jwt(&server, &foreign).await;
    let actor = server
        .bootstrap_service("vq-editor-actor", &["editor"])
        .await
        .expect("editor actor bootstraps");
    let delegated = server
        .delegate(
            &foreign_jwt,
            &machine_jwt(&server, &actor).await,
            TokenAudience::Wyrd,
        )
        .await
        .expect("editor acts on the unrelated Service's behalf");
    let (_, editor_jwt) = user(&server, "vq-editor", &["editor"]).await;
    let (_, reader_jwt) = user(&server, "vq-reader", &["vq_executions"]).await;
    let mut executions = Vec::new();
    for jwt in [&owner_jwt, &foreign_jwt, &delegated, &editor_jwt] {
        let (status, accepted) = enqueue(&server, jwt, &body, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let execution = execution_id(&accepted);
        visible_execution(&server, &reader_jwt, execution).await;
        executions.push(execution);
    }
    for (jwt, execution) in [&owner_jwt, &foreign_jwt].into_iter().zip(executions) {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
        let (status, problem) = get(&server, jwt, &uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
        assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    }
    assert_eq!(
        decisions(&server, "verification.enqueue", owner.id().as_uuid()).await,
        vec![run_decision("allowed")]
    );
    assert_eq!(
        decisions(&server, "verification.enqueue", foreign.id().as_uuid()).await,
        vec![run_decision("allowed"); 2],
        "the direct and the delegated admission"
    );

    let other = server
        .bootstrap_service("vq-other-verifier", &["vq_cards"])
        .await
        .expect("other-Verifier Service bootstraps");
    bind_at(&server, &other, "vq_run", &fixture.drift).await;
    let (status, problem) =
        enqueue(&server, &machine_jwt(&server, &other).await, &body, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        decisions(&server, "verification.enqueue", other.id().as_uuid()).await,
        vec![run_decision("denied")]
    );
    assert_eq!(
        fixture.queued().await,
        4,
        "the refusal staged no submission"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A Verifier judging one uploaded JSON document: its extracted `answer`
/// must equal `1`.
pub(crate) fn document_answer_is_one() -> Value {
    json!({
        "inputs": { "doc": { "type": "media", "formats": ["json"] } },
        "steps": [{
            "id": "read",
            "action": { "kind": "extract", "from": "inputs.doc" },
            "requirements": [{
                "id": "answer-is-one",
                "statement": "The document's answer is one.",
                "check": { "kind": "assert", "path": "steps.read.output.value.answer",
                           "operator": "equals", "expected": 1 }
            }]
        }]
    })
}

/// The JSON document a File test uploads; the document Verifier passes it.
pub(crate) const DOCUMENT: &[u8] = br#"{"answer":1}"#;

/// The shared single-PUT completion body every local upload completes with.
fn single_put() -> Value {
    json!({ "protocol": "single_put", "data": {} })
}

/// Plan `bytes` as one verification File as `jwt` of the fixture tenant.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub(crate) async fn plan_file(
    server: &WyrdTestServer,
    jwt: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    plan_file_in(server, FIXTURE_TENANT_SLUG, jwt, bytes).await
}

/// Plan `bytes` as one verification File as `jwt` under `tenant`'s mount.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
pub(crate) async fn plan_file_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let sha256 = Sha256Hex::digest(bytes).to_string();
    let plan = json!({ "files": [{ "sha256": sha256, "size_bytes": bytes.len() }] });
    send(
        server,
        jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/verification/evidence"),
        Some(&plan),
    )
    .await
}

/// PUT `body` to the local blob route of `upload_id` as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn put_local(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    upload_id: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::PUT)
        .uri(format!(
            "/v1/tenants/{tenant}/cards/upload/local/{upload_id}"
        ))
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from(body.to_vec()))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    decoded(response).await
}

/// POST `action` (`complete`, `abort`, or `part-url?part_number=1`) on
/// `upload_id` as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn upload_op(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    upload_id: &str,
    action: &str,
) -> (StatusCode, Value) {
    let body = action.starts_with("complete").then(single_put);
    send(
        server,
        jwt,
        Method::POST,
        &format!("/v1/tenants/{tenant}/cards/upload/{upload_id}/{action}"),
        body.as_ref(),
    )
    .await
}

/// The one planned upload of a File plan.
///
/// # Panics
/// Panics when the plan holds no single upload.
#[track_caller]
fn planned_upload(planned: &Value) -> String {
    let uploads = planned["uploads"].as_array().expect("uploads is a list");
    assert_eq!(uploads.len(), 1, "{planned}");
    uploads[0]["upload_id"]
        .as_str()
        .expect("the upload has an id")
        .to_owned()
}

/// Upload `bytes` as one verification File through the shared lifecycle as
/// `jwt` of the fixture tenant: plan, local PUT, and completion. Returns the
/// completed object's recorded storage path.
///
/// # Panics
/// Panics when any step answers other than success.
pub(crate) async fn upload_file(server: &WyrdTestServer, jwt: &str, bytes: &[u8]) -> String {
    upload_file_in(server, FIXTURE_TENANT_SLUG, jwt, bytes).await
}

/// Upload `bytes` as [`upload_file`] does, as `jwt` under `tenant`'s mount.
///
/// # Panics
/// Panics when any step answers other than success.
pub(crate) async fn upload_file_in(
    server: &WyrdTestServer,
    tenant: &str,
    jwt: &str,
    bytes: &[u8],
) -> String {
    let (status, planned) = plan_file_in(server, tenant, jwt, bytes).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let upload_id = planned_upload(&planned);
    let (status, stored) = put_local(server, tenant, jwt, &upload_id, bytes).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, completed) = upload_op(server, tenant, jwt, &upload_id, "complete").await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    completed["stored"]["storage_path"]
        .as_str()
        .expect("the completion reports its storage path")
        .to_owned()
}

/// A direct execution judging the Service with `verifier` over `bytes` as
/// its JSON `doc` File.
fn document_request(fixture: &Fixture, verifier: &CardUid, bytes: &[u8]) -> String {
    json!({
        "verifier_card_uid": verifier,
        "card_uid": fixture.service,
        "inputs": { "doc": { "kind": "file", "sha256": Sha256Hex::digest(bytes).to_string(),
                             "size_bytes": bytes.len(), "format": "json" } }
    })
    .to_string()
}

/// A new File is planned as a shared upload session, transferred, and
/// completed through the shared storage completion, which records it in the
/// object inventory: the completion reports the session's object in the
/// tenant's digest namespace, a repeated completion replays it, the next plan reuses the
/// record, and the Verifier reads the recorded bytes and passes.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, plan, path, or verdict expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn file_upload_uses_shared_completion() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vf-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let (_, jwt) = user(&server, "vf-writer", &["editor"]).await;
    let sha256 = Sha256Hex::digest(DOCUMENT);

    let (status, planned) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let upload_id = planned_upload(&planned);
    assert_eq!(planned["uploads"][0]["sha256"], sha256.to_string());
    assert_eq!(
        planned["uploads"][0]["plan"]["protocol"], "local_fs",
        "{planned}"
    );
    let (status, stored) =
        put_local(&server, FIXTURE_TENANT_SLUG, &jwt, &upload_id, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, completed) =
        upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, &upload_id, "complete").await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(
        completed["stored"]["storage_path"],
        format!(
            "{}/evidence/sha256/{sha256}/{upload_id}",
            server.data_tenant_id()
        ),
        "{completed}"
    );
    let (status, replayed) =
        upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, &upload_id, "complete").await;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    for field in ["storage_path", "sha256", "size_bytes"] {
        assert_eq!(
            replayed["stored"][field], completed["stored"][field],
            "{field}"
        );
    }

    let (status, held) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{held}");
    assert_eq!(held["uploads"], json!([]), "the completed File is reused");
    let (status, judged) = execute(
        &server,
        &jwt,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    server.shutdown().await.expect("test server shuts down");
}

/// Independently planned sessions of the same File never revoke one
/// another: two plans obtained before either completes each transfer and
/// complete at their own object location, a replayed completion keeps its
/// session's location, and the Verifier reads a completed object. Aborting
/// one of two live sessions leaves the other to complete, while a Card
/// file's re-initialization still replaces its prior pending session.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, path, or verdict expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn file_sessions_are_independent() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vf-overlap-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let (_, jwt) = user(&server, "vf-overlap-writer", &["editor"]).await;

    let (status, first) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, second) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let (first, second) = (planned_upload(&first), planned_upload(&second));
    assert_ne!(first, second);
    let mut paths = Vec::new();
    for upload_id in [&first, &second] {
        let (status, stored) =
            put_local(&server, FIXTURE_TENANT_SLUG, &jwt, upload_id, DOCUMENT).await;
        assert_eq!(status, StatusCode::OK, "{stored}");
        let (status, completed) =
            upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, upload_id, "complete").await;
        assert_eq!(status, StatusCode::OK, "{completed}");
        paths.push(completed["stored"]["storage_path"].clone());
    }
    assert_ne!(paths[0], paths[1]);
    let (status, replayed) =
        upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, &first, "complete").await;
    assert_eq!(
        (status, &replayed["stored"]["storage_path"]),
        (StatusCode::OK, &paths[0]),
        "{replayed}"
    );
    let (status, judged) = execute(
        &server,
        &jwt,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");

    let spaced = br#"{"answer": 1}"#;
    let (status, aborted) = plan_file(&server, &jwt, spaced).await;
    assert_eq!(status, StatusCode::OK, "{aborted}");
    let (status, kept) = plan_file(&server, &jwt, spaced).await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    let (aborted, kept) = (planned_upload(&aborted), planned_upload(&kept));
    let (status, response) = upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, &aborted, "abort").await;
    assert_eq!(
        (status, &response["aborted"]),
        (StatusCode::OK, &json!(true)),
        "{response}"
    );
    let (status, stored) = put_local(&server, FIXTURE_TENANT_SLUG, &jwt, &kept, spaced).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, completed) =
        upload_op(&server, FIXTURE_TENANT_SLUG, &jwt, &kept, "complete").await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let (status, judged) =
        execute(&server, &jwt, document_request(&fixture, &document, spaced)).await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");

    let card_init = json!({
        "card_uid": fixture.service,
        "relative_path": "doc.json",
        "expected_sha256": base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            sha2::Sha256::digest(DOCUMENT),
        ),
        "expected_size_bytes": DOCUMENT.len(),
    });
    let mut card_uploads = Vec::new();
    for _ in 0..2 {
        let (status, planned) = send(
            &server,
            &jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/cards/upload/init",
            Some(&card_init),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{planned}");
        card_uploads.push(
            planned["upload_id"]
                .as_str()
                .expect("an upload id")
                .to_owned(),
        );
    }
    let (status, replaced) = put_local(
        &server,
        FIXTURE_TENANT_SLUG,
        &jwt,
        &card_uploads[0],
        DOCUMENT,
    )
    .await;
    assert_eq!(
        (status, &replaced["code"]),
        (
            StatusCode::CONFLICT,
            &json!("WYRD_STORAGE_409_UPLOAD_NOT_PENDING")
        ),
        "{replaced}"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A judged File execution reads back from its canonical records alone: once
/// its stored bytes are deleted, a new judgment can no longer pass, while the
/// status read still returns the original verdict and File declaration.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, verdict, or evidence expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn canonical_readback_does_not_read_payload_bytes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vf-readback-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let (_, jwt) = user(&server, "vf-readback-writer", &["editor"]).await;
    let stored = upload_file(&server, &jwt, DOCUMENT).await;
    let request = document_request(&fixture, &document, DOCUMENT);
    let (status, judged) = execute(&server, &jwt, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");

    server
        .state()
        .storage
        .delete_object(
            &wyrd_storage::tenant_path::validate_evidence(&stored, server.data_tenant_id())
                .expect("the recorded File location validates"),
        )
        .await
        .expect("the stored bytes delete");
    let (status, rejudged) = execute(&server, &jwt, request).await;
    assert!(
        status != StatusCode::OK || rejudged["outcome"]["verdict"] != "passed",
        "{rejudged}"
    );

    server.flush_bifrost().await.expect("Scribe flushes");
    let uri = format!(
        "/v1/tenants/test-tenant-1/verification/executions/{}",
        judged["execution_id"].as_str().expect("id")
    );
    let (status, read) = get(&server, &jwt, &uri).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["status"], "completed", "{read}");
    assert_eq!(read["result"]["outcome"]["verdict"], "passed", "{read}");
    let (status, details) = get(&server, &jwt, &format!("{uri}/details")).await;
    assert_eq!(status, StatusCode::OK, "{details}");
    assert_eq!(details["outcome"]["verdict"], "passed", "{details}");
    assert_eq!(
        details["outcome"]["evidence"]["doc"]["sha256"],
        Sha256Hex::digest(DOCUMENT).to_string(),
        "{details}"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Assert a direct execution was refused as not ready because its File has
/// no completed upload record, rather than judged from a guessed path.
///
/// # Panics
/// Panics when the execution answered otherwise.
#[track_caller]
fn assert_not_ready(status: StatusCode, judged: &Value) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{judged}");
    assert_eq!(
        judged["code"], "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
        "{judged}"
    );
    assert_eq!(
        judged["details"]["reason"],
        "input doc: the evidence file has no completed upload record yet",
        "{judged}"
    );
}

/// Only a completed File upload record of this tenant with the declared
/// digest and size is reused. Stored bytes whose upload never completed, a
/// Card file or envelope of identical content, the same File completed in
/// another tenant, a deleted record, and another declared size are planned
/// again, and a Verifier over a File with no
/// completed record is not judged from a guessed path.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, plan, or verdict expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn file_reuse_requires_completed_file_inventory() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vf-reuse-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let (writer, jwt) = user(&server, "vf-reuse-writer", &["editor"]).await;

    let (status, planned) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let upload_id = planned_upload(&planned);
    let (status, stored) =
        put_local(&server, FIXTURE_TENANT_SLUG, &jwt, &upload_id, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, replanned) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{replanned}");
    planned_upload(&replanned);
    let (status, unready) = execute(
        &server,
        &jwt,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_not_ready(status, &unready);

    let tenant = server.data_tenant_id();
    let detail = |sha256: Option<String>| ObjectDetail {
        attribution: Some(Attribution::direct(PrincipalId::new(writer))),
        sha256,
        ..ObjectDetail::default()
    };
    let digest = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        sha2::Sha256::digest(DOCUMENT),
    );
    let size = u64::try_from(DOCUMENT.len()).expect("the document size fits");
    for relative in ["doc.json", "blob/doc.json"] {
        let card_path = tenant_path::validate(
            &tenant_path::build(tenant, fixture.service.as_str(), relative),
            tenant,
        )
        .expect("the Card path validates");
        server
            .record_object_for_test(
                &card_path,
                ObjectState::Completed,
                size,
                detail(Some(digest.clone())),
            )
            .await
            .expect("the Card objects record");
    }
    let (status, card_only) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{card_only}");
    planned_upload(&card_only);

    let other: DataTenantId = server.seed_tenant("vf-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "vf-other-editor", &["editor"])
        .await
        .expect("foreign editor bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign editor has an API key"))
        .await
        .expect("rootless exchange succeeds");
    upload_file_in(&server, "vf-other", &foreign_jwt, DOCUMENT).await;
    let (status, home) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{home}");
    planned_upload(&home);

    let completed = upload_file(&server, &jwt, DOCUMENT).await;
    let (status, held) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(
        (status, &held["uploads"]),
        (StatusCode::OK, &json!([])),
        "{held}"
    );
    let sha256 = Sha256Hex::digest(DOCUMENT).to_string();
    let resized = json!({ "files": [{ "sha256": sha256, "size_bytes": DOCUMENT.len() + 1 }] });
    let (status, resized) = send(
        &server,
        &jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/verification/evidence",
        Some(&resized),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resized}");
    planned_upload(&resized);

    server
        .record_object_for_test(
            &tenant_path::validate_evidence(&completed, tenant).expect("the File path validates"),
            ObjectState::Deleted,
            0,
            detail(None),
        )
        .await
        .expect("the deletion records");
    let (status, deleted) = plan_file(&server, &jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    planned_upload(&deleted);
    let (status, gone) = execute(
        &server,
        &jwt,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_not_ready(status, &gone);
    server.shutdown().await.expect("test server shuts down");
}

/// File upload operations are admitted by any `verifier:run` grant and
/// selected by the upload's persisted owner: a caller holding it for exactly
/// one Verifier plans, transfers, completes, and aborts its File uploads and
/// judges with that Verifier, but cannot write a Card, continue a Card's
/// upload, or invoke another Verifier. Malformed and foreign upload IDs,
/// bodies that disagree with the declaration, and files over the limits are
/// refused with their catalog codes, and a caller with no `verifier:run`
/// grant is refused with one audited denial on each operation.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, plan, verdict, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn file_upload_authority_and_validation_are_preserved() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vr-document", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    server
        .seed_role("ve_cards", &[Permission::card_read()])
        .await
        .expect("role seeds");
    server
        .seed_role("ve_run", &[Permission::verifier_run_any()])
        .await
        .expect("role seeds");
    let (exact, exact_jwt) = user(&server, "ve-exact", &["ve_cards"]).await;
    bind_at(&server, &as_user(exact, &exact_jwt), "ve_run", &document).await;
    let (_, editor_jwt) = user(&server, "ve-editor", &["editor"]).await;
    let code = |problem: &Value| problem["code"].as_str().map(str::to_owned);

    let (status, planned) = plan_file(&server, &exact_jwt, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let upload_id = planned_upload(&planned);
    let (status, problem) = upload_op(
        &server,
        FIXTURE_TENANT_SLUG,
        &exact_jwt,
        &upload_id,
        "part-url?part_number=1",
    )
    .await;
    assert_ne!(
        status,
        StatusCode::FORBIDDEN,
        "part URLs are authorized: {problem}"
    );
    for (body, status, expected) in [
        (
            &br#"{"answer":2}"#[..],
            StatusCode::BAD_REQUEST,
            "WYRD_STORAGE_400_SHA256_MISMATCH",
        ),
        (
            &b"{}"[..],
            StatusCode::BAD_REQUEST,
            "WYRD_STORAGE_400_SIZE_MISMATCH",
        ),
        (
            &br#"{"answer":1}  "#[..],
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_SPEC_413_PAYLOAD_TOO_LARGE",
        ),
    ] {
        let (actual, problem) =
            put_local(&server, FIXTURE_TENANT_SLUG, &exact_jwt, &upload_id, body).await;
        assert_eq!(
            (actual, code(&problem)),
            (status, Some(expected.to_owned())),
            "{problem}"
        );
    }
    let (status, stored) = put_local(
        &server,
        FIXTURE_TENANT_SLUG,
        &exact_jwt,
        &upload_id,
        DOCUMENT,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, completed) = upload_op(
        &server,
        FIXTURE_TENANT_SLUG,
        &exact_jwt,
        &upload_id,
        "complete",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    let (status, judged) = execute(
        &server,
        &exact_jwt,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    let (status, problem) = execute(
        &server,
        &exact_jwt,
        document_request(&fixture, &fixture.assertion, DOCUMENT),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");

    let abandoned_bytes: &[u8] = br#"{"answer":3}"#;
    let (status, planned) = plan_file(&server, &exact_jwt, abandoned_bytes).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let abandoned = planned_upload(&planned);
    let (status, aborted) = upload_op(
        &server,
        FIXTURE_TENANT_SLUG,
        &exact_jwt,
        &abandoned,
        "abort",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{aborted}");

    let card_init = json!({
        "card_uid": fixture.service, "relative_path": "notes.json",
        "expected_sha256": base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            sha2::Sha256::digest(DOCUMENT)
        ),
        "expected_size_bytes": DOCUMENT.len(), "content_type": "application/json"
    });
    let (status, problem) = send(
        &server,
        &exact_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/cards/upload/init",
        Some(&card_init),
    )
    .await;
    assert_eq!(
        (status, code(&problem)),
        (
            StatusCode::FORBIDDEN,
            Some("WYRD_PERMISSION_403_DENIED_RBAC".to_owned())
        )
    );
    let (status, card_upload) = send(
        &server,
        &editor_jwt,
        Method::POST,
        "/v1/tenants/test-tenant-1/cards/upload/init",
        Some(&card_init),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{card_upload}");
    let card_upload = card_upload["upload_id"]
        .as_str()
        .expect("upload id")
        .to_owned();
    for action in ["complete", "abort"] {
        let (status, problem) = upload_op(
            &server,
            FIXTURE_TENANT_SLUG,
            &exact_jwt,
            &card_upload,
            action,
        )
        .await;
        assert_eq!(
            (status, code(&problem)),
            (
                StatusCode::FORBIDDEN,
                Some("WYRD_PERMISSION_403_DENIED_RBAC".to_owned())
            ),
            "a File grant never continues a Card upload: {action}"
        );
    }

    let other: DataTenantId = server.seed_tenant("ve-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "ve-other-editor", &["editor"])
        .await
        .expect("foreign editor bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign editor has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let foreign_bytes: &[u8] = br#"{"answer":4}"#;
    let (status, planned) = plan_file_in(&server, "ve-other", &foreign_jwt, foreign_bytes).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let foreign_upload = planned_upload(&planned);
    for (upload, status, expected) in [
        (
            foreign_upload.as_str(),
            StatusCode::NOT_FOUND,
            "WYRD_STORAGE_404_UPLOAD_NOT_FOUND",
        ),
        (
            "not-an-upload",
            StatusCode::BAD_REQUEST,
            "WYRD_STORAGE_400_INVALID_UPLOAD_ID",
        ),
    ] {
        let (actual, problem) =
            upload_op(&server, FIXTURE_TENANT_SLUG, &exact_jwt, upload, "complete").await;
        assert_eq!(
            (actual, code(&problem)),
            (status, Some(expected.to_owned())),
            "{problem}"
        );
    }

    let mib = 1024 * 1024;
    let sha256 = Sha256Hex::digest(DOCUMENT).to_string();
    for files in [
        json!([{ "sha256": sha256, "size_bytes": 21 * mib }]),
        json!([{ "sha256": sha256, "size_bytes": 20 * mib },
               { "sha256": "ab".repeat(32), "size_bytes": 20 * mib },
               { "sha256": "cd".repeat(32), "size_bytes": 20 * mib },
               { "sha256": "ef".repeat(32), "size_bytes": 20 * mib },
               { "sha256": "01".repeat(32), "size_bytes": 20 * mib },
               { "sha256": "23".repeat(32), "size_bytes": 20 * mib }]),
    ] {
        let (status, problem) = send(
            &server,
            &exact_jwt,
            Method::POST,
            "/v1/tenants/test-tenant-1/verification/evidence",
            Some(&json!({ "files": files })),
        )
        .await;
        assert_eq!(
            (status, code(&problem)),
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Some("WYRD_VERIFICATION_413_INPUT_TOO_LARGE".to_owned())
            ),
            "{problem}"
        );
    }

    assert_eq!(
        decisions(&server, "storage.upload.part_url", exact).await,
        vec![run_decision("allowed")]
    );
    let card_denied = ("cards:write".to_owned(), "denied".to_owned());
    assert_eq!(
        decisions(&server, "storage.upload.abort", exact).await,
        vec![run_decision("allowed"), card_denied.clone()]
    );
    assert_eq!(
        decisions(&server, "storage.upload.complete", exact).await,
        vec![run_decision("allowed"), card_denied]
    );
    assert_eq!(
        decisions(&server, "storage.upload.local_blob", exact).await,
        vec![run_decision("allowed"); 4]
    );

    let (status, planned) = plan_file(&server, &editor_jwt, abandoned_bytes).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let pending = planned_upload(&planned);
    let (outsider, outsider_jwt) = user(&server, "ve-outsider", &["viewer"]).await;
    let (status, problem) = plan_file(&server, &outsider_jwt, abandoned_bytes).await;
    assert_eq!(
        (status, code(&problem)),
        (
            StatusCode::FORBIDDEN,
            Some("WYRD_PERMISSION_403_DENIED_RBAC".to_owned())
        )
    );
    let (status, _) = put_local(
        &server,
        FIXTURE_TENANT_SLUG,
        &outsider_jwt,
        &pending,
        abandoned_bytes,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for action in ["part-url?part_number=1", "complete", "abort"] {
        let (status, _) = upload_op(
            &server,
            FIXTURE_TENANT_SLUG,
            &outsider_jwt,
            &pending,
            action,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}");
    }
    let denied = vec![run_decision("denied")];
    for operation in [
        "verification.evidence",
        "storage.upload.local_blob",
        "storage.upload.part_url",
        "storage.upload.complete",
        "storage.upload.abort",
    ] {
        assert_eq!(
            decisions(&server, operation, outsider).await,
            denied,
            "{operation}"
        );
    }
    server.shutdown().await.expect("test server shuts down");
}

/// A binding status read authorizes and audits `cards:read` and an execution
/// status read `executions:read` on its trusted parent: a viewer is allowed and stages one allowed
/// decision per read, while a principal with no role is refused with the
/// stable RBAC code and stages one denied decision per read, before any
/// lookup.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn status_reads_audit_their_decisions() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, writer) = user(&server, "vr-status-writer", &["editor"]).await;
    let (status, accepted) = enqueue(
        &server,
        &writer,
        &fixture.request(&fixture.assertion, json!(1)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    visible_execution(&server, &writer, execution).await;
    let binding_uri = format!(
        "/v1/tenants/test-tenant-1/verification/bindings/{}",
        fixture.ready_binding
    );
    let execution_uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");

    let (reader, reader_jwt) = user(&server, "vr-status-reader", &["viewer"]).await;
    for uri in [&binding_uri, &execution_uri] {
        let (status, body) = get(&server, &reader_jwt, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    let decision =
        |permission: &str, outcome: &str| vec![(permission.to_owned(), outcome.to_owned())];
    assert_eq!(
        decisions(&server, "verification.binding.read", reader).await,
        decision("cards:read", "allowed")
    );
    assert_eq!(
        decisions(&server, "verification.execution.read", reader).await,
        decision("executions:read", "allowed")
    );

    let (outsider, outsider_jwt) = user(&server, "vr-status-outsider", &[]).await;
    for uri in [&binding_uri, &execution_uri] {
        let (status, problem) = get(&server, &outsider_jwt, uri).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (
                StatusCode::FORBIDDEN,
                Some("WYRD_PERMISSION_403_DENIED_RBAC")
            ),
            "{uri}"
        );
    }
    assert_eq!(
        decisions(&server, "verification.binding.read", outsider).await,
        decision("cards:read", "denied")
    );
    assert_eq!(
        decisions(&server, "verification.execution.read", outsider).await,
        decision("executions:read", "denied")
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A binding's definition is readable through `cards:read` on its owner Card
/// alone, at family or exact-version scope, and the execution it last created
/// is named only with `executions:read` on the Card that execution judged.
/// HTTP and MCP answer every caller alike; a caller whose Card scope misses
/// the owner cannot tell the binding from an absent one.
///
/// # Panics
/// Panics when the server or fixture fails, no execution is scheduled, or a
/// caller's answer differs on either surface.
#[tokio::test(flavor = "current_thread")]
async fn binding_status_follows_owner_and_execution_scopes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let seed = &fixture.seed;
    let (owner, account) = seed.service("vr-owner").await.expect("owner registers");
    let (sibling, _) = seed
        .release("vr-owner", "2.0.0")
        .await
        .expect("sibling version registers");
    let (judged, _) = seed.service("vr-judged").await.expect("subject registers");
    let binding = seed
        .bind_schedule(&owner, &judged, &fixture.drift, "0 2 * * *", Vec::new())
        .await
        .expect("binding projects");
    seed.activate(account, &owner)
        .await
        .expect("owner activates");
    let execution = scheduled_run(&server, binding).await;

    for (role, resource) in [("vr_defs", "cards"), ("vr_runs", "executions")] {
        server
            .seed_role(role, &[json!({ "resource": resource, "action": "read" })])
            .await
            .expect("role seeds");
    }
    let family = |name: &str| {
        PermissionScope::Card(CardPermissionScope::family(
            CardKind::Service,
            CardName::new(name).expect("a Card name"),
        ))
    };
    let exact = async |card: &CardUid| {
        let mut conn = server
            .tenant_conn_for(server.data_tenant_id())
            .await
            .expect("tenant connection opens");
        PermissionScope::Card(
            card_scopes(&mut conn, std::slice::from_ref(card))
                .await
                .expect("the Card scope reads")
                .remove(card)
                .expect("the Card is registered"),
        )
    };
    let named = Ok(json!(execution));
    let unnamed = Ok(Value::Null);
    let hidden = Err((
        StatusCode::NOT_FOUND,
        "WYRD_VERIFICATION_404_BINDING_NOT_FOUND",
    ));
    let refused = Err((StatusCode::FORBIDDEN, "WYRD_PERMISSION_403_DENIED_RBAC"));
    let cases = [
        (
            "family",
            vec![
                ("vr_defs", family("vr-owner")),
                ("vr_runs", family("vr-judged")),
            ],
            named.clone(),
        ),
        (
            "exact",
            vec![
                ("vr_defs", exact(&owner).await),
                ("vr_runs", exact(&judged).await),
            ],
            named,
        ),
        (
            "definition",
            vec![("vr_defs", exact(&owner).await)],
            unnamed.clone(),
        ),
        (
            "owner-runs",
            vec![
                ("vr_defs", exact(&owner).await),
                ("vr_runs", exact(&owner).await),
            ],
            unnamed,
        ),
        (
            "sibling",
            vec![
                ("vr_defs", exact(&sibling).await),
                ("vr_runs", exact(&judged).await),
            ],
            hidden.clone(),
        ),
        (
            "unrelated",
            vec![
                ("vr_defs", family("vr-judged")),
                ("vr_runs", family("vr-judged")),
            ],
            hidden,
        ),
        ("runs", vec![("vr_runs", exact(&judged).await)], refused),
    ];
    let uri = format!("/v1/tenants/test-tenant-1/verification/bindings/{binding}");
    for (name, grants, expected) in cases {
        let (id, jwt) = user(&server, &format!("vr-scope-{name}"), &[]).await;
        for (role, scope) in &grants {
            server
                .grant_role_at(&as_user(id, &jwt), role, scope)
                .await
                .expect("the role binds");
        }
        let (status, body) = get(&server, &jwt, &uri).await;
        let answer = mcp_tool(
            &server,
            &jwt,
            "wyrd.read",
            "verification.get_binding",
            &json!({ "binding_id": binding }),
        )
        .await;
        match expected {
            Ok(last) => {
                assert_eq!(status, StatusCode::OK, "{name}: {body}");
                assert_eq!(body["owner_card_uid"], json!(owner), "{name}: {body}");
                assert_eq!(body["last_execution_id"], last, "{name}: {body}");
                assert_eq!(
                    answer["result"]["structuredContent"], body,
                    "{name}: {answer}"
                );
            }
            Err((refusal, code)) => {
                assert_eq!(
                    (status, &body["code"]),
                    (refusal, &json!(code)),
                    "{name}: {body}"
                );
                assert_eq!(answer["error"]["data"]["code"], code, "{name}: {answer}");
            }
        }
    }
    server.shutdown().await.expect("test server shuts down");
}

/// Bring the active `binding` due and run one real scheduler pass; returns
/// the execution it created once the queue accepted it.
///
/// # Panics
/// Panics when the pass fails, creates anything but one execution, or the
/// queue refuses it.
async fn scheduled_run(server: &WyrdTestServer, binding: BindingId) -> ExecutionId {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query(
        "UPDATE wyrd.verification_bindings \
            SET next_run_at = statement_timestamp() - INTERVAL '1 minute' WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the binding comes due");
    conn.commit().await.expect("the due time commits");
    let state = server.state();
    let ticks = VerificationScheduler::new(
        state.postgres.wyrd().clone(),
        server.operator_pool(),
        VerifierExecutionQueue::default(),
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
        DriftEngine::new(state.verification_state().clone(), Duration::from_secs(30)),
        Arc::clone(&state.tenant_policies),
        Duration::from_secs(1),
    )
    .pass(&CancellationToken::new())
    .await
    .expect("the scheduler pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(execution),
            ..
        },
    ] = ticks[..]
    else {
        panic!("one due binding creates one execution: {ticks:?}");
    };
    server
        .settle_bifrost_outbox()
        .await
        .expect("the queue accepts the execution");
    execution
}

/// One binding read, authentication included, issues the same statements
/// whether the tenant holds the fixture's bindings or 50 more on the same
/// owner, and serves its own cadence either way: its activity gate, its
/// status and the commit, three in all.
///
/// # Panics
/// Panics when the server or fixture fails, a read is refused or serves
/// another cadence, or the count is not three at either size.
#[tokio::test(flavor = "current_thread")]
async fn binding_read_costs_the_same_however_many_bindings_exist() {
    use tracing::Instrument as _;

    let capture = wyrd_testing::StatementCapture::installed(&["binding.request", "get_binding"]);
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, reader) = user(&server, "vr-budget-reader", &["viewer"]).await;
    let uri = format!(
        "/v1/tenants/test-tenant-1/verification/bindings/{}",
        fixture.ready_binding
    );
    let read = async || {
        capture.take();
        let (status, body) = get(&server, &reader, &uri)
            .instrument(tracing::info_span!("binding.request"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["schedule"],
            json!({ "cron": "0 2 * * *", "tz": "UTC" })
        );
        capture
            .take()
            .into_iter()
            .map(|(_, sql)| sql)
            .collect::<Vec<_>>()
    };
    // Authentication reads are cached after the first request.
    read().await;
    let small = read().await;
    assert!(
        small
            .iter()
            .any(|sql| sql.contains("wyrd.verification_bindings")),
        "the binding read is observed: {small:?}"
    );
    for n in 0..50 {
        let (owner, _) = fixture
            .seed
            .release("vr-service", &format!("2.{n}.0"))
            .await
            .expect("owner version registers");
        fixture
            .seed
            .bind_schedule(&owner, &owner, &fixture.drift, "0 3 * * *", Vec::new())
            .await
            .expect("binding projects");
    }
    assert_eq!(
        small.len(),
        3,
        "one activity read, one status read and the commit: {small:#?}"
    );
    assert_eq!(read().await, small, "the read does not grow with bindings");
    server.shutdown().await.expect("test server shuts down");
}

/// Another tenant's rootless administrator, which Card admission lets
/// attribute to any Card it can find, cannot read this tenant's binding or
/// execution, nor execute its Verifier: each is indistinguishable from an
/// absent one.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, or queue expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn verification_state_is_tenant_isolated() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-home-writer", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));
    let (status, accepted) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    visible_execution(&server, &jwt, execution).await;

    let other: DataTenantId = server.seed_tenant("vr-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "vr-other-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign admin has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let reads = [
        (
            format!(
                "/v1/tenants/vr-other/verification/bindings/{}",
                fixture.ready_binding
            ),
            "WYRD_VERIFICATION_404_BINDING_NOT_FOUND",
        ),
        (
            format!("/v1/tenants/vr-other/verification/executions/{execution}"),
            "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
        ),
    ];
    for (uri, code) in reads {
        let (status, problem) = get(&server, &foreign_jwt, &uri).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (StatusCode::NOT_FOUND, Some(code)),
            "{uri}"
        );
    }
    let (status, problem) = execute_in(&server, "vr-other", &foreign_jwt, body.to_string()).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_VERIFICATION_404_TARGET_NOT_FOUND")
        ),
        "{problem}"
    );
    assert_eq!(fixture.queued().await, 1);
    server.shutdown().await.expect("test server shuts down");
}

/// Direct execution judges the assertion Verifier's inline evidence and
/// returns the exact identities and verdict: a matching answer passes and a
/// different one fails. Nothing is enqueued and each request audits exactly
/// one allowed `verifier:run` decision.
///
/// It is also the warm direct-verify budget. On a bound server whose
/// notification listeners are connected, the first request reads the
/// caller's authority, the tenant's route key and the target; once a request
/// is served from those caches, the next one, captured through completion,
/// issues no PostgreSQL statement in authentication and route selection
/// (outside the handler span) or in execution (inside it).
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, the cold request's execution statements are not observed, the
/// caches do not warm within the bound, the measured request issues a
/// statement, or any verdict, identity, queue, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_judges_inline_without_enqueueing() {
    use tracing::Instrument as _;

    let capture =
        wyrd_testing::StatementCapture::installed(&["direct.request", "verification.handle"]);
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "vx-writer", &["editor"]).await;

    // One request, its verdict and identities checked, with the statements it
    // issued split into authentication and route selection, then execution.
    let sent = std::cell::Cell::new(0);
    let judge = async |answer: Value, verdict: &str| {
        let body = fixture.request(&fixture.assertion, answer);
        capture.take();
        let (status, response) = execute(&server, &jwt, body.to_string())
            .instrument(tracing::info_span!("direct.request"))
            .await;
        sent.set(sent.get() + 1);
        assert_eq!(status, StatusCode::OK, "{body} -> {response}");
        assert_eq!(response["outcome"]["verdict"], verdict, "{response}");
        assert_eq!(
            response["outcome"]["requirements"][0]["id"], "answer-is-one",
            "{response}"
        );
        assert_eq!(response["verifier"]["uid"], fixture.assertion.to_string());
        assert_eq!(response["subject"]["uid"], fixture.service.to_string());
        assert!(response["execution_id"].is_string(), "{response}");
        let (execution, routing): (Vec<_>, Vec<_>) = capture
            .take()
            .into_iter()
            .partition(|(span, _)| span == "verification.handle");
        (routing, execution)
    };

    let (_, cold) = judge(json!(1), "passed").await;
    assert!(
        cold.iter()
            .any(|(_, sql)| sql.contains("wyrd.verification_target")),
        "the cold execution's target read is observed: {cold:?}"
    );
    // The listeners connect after the server binds; until they do, every
    // resolution reads Postgres. Warm until one request is served from memory.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (routing, execution) = judge(json!(1), "passed").await;
        if routing.is_empty() && execution.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the caches never warmed: {routing:?} {execution:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (routing, execution) = judge(json!(2), "failed").await;
    assert!(
        routing.is_empty(),
        "warm authentication and route selection add no statement: {routing:?}"
    );
    assert!(
        execution.is_empty(),
        "warm direct execution issues no PostgreSQL statement: {execution:?}"
    );

    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        vec![run_decision("allowed"); sent.get()],
        "one decision per request"
    );
    assert_eq!(fixture.queued_before_sentinel(&server, &jwt).await, 0);
    server.shutdown().await.expect("test server shuts down");
}

/// Scoped direct verification and a scoped Oracle query return to their
/// callers while the recording they staged is still undelivered.
///
/// Every Scribe append acknowledgement on this server waits out a fixed WAL
/// sync hold, so the process outbox cannot deliver while it lasts. The
/// positive control stages a recording and observes it still pending after
/// half the hold. A direct verification then returns its `passed` verdict
/// with its own `verifier:run` decision pending, and a scoped Oracle count of
/// verification results answers before the result it staged is delivered,
/// all before the hold ends. Before release the outbox holds exactly the
/// verification's recording plus the query's own read decision. Once
/// delivery is released the outbox settles, both decisions are retained,
/// the query's read decision under its own request id, and the result is
/// counted.
///
/// # Panics
/// Panics when the hold control does not hold, either caller waits for
/// delivery or answers wrongly, the query stages no read decision, or the
/// released recording is not retained.
#[tokio::test(flavor = "multi_thread")]
async fn scoped_callers_finish_while_recording_is_held() {
    use wyrd_client::{Bifrost, WyrdClient, environment::Environment};
    use wyrd_spec::vala::api::BifrostQueryRequest;

    const HOLD: Duration = Duration::from_secs(3);
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .with_wal_sync_delay(HOLD)
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "held-recording", &["editor"]).await;
    let outbox = server.state().bifrost.scribe_outbox();
    let settled = |within: Duration| outbox.settle(std::time::Instant::now() + within);
    assert_eq!(settled(Duration::from_secs(60)).await, 0, "setup settles");

    // Positive control: a staged recording is still pending halfway through
    // the hold, so the hold delays delivery rather than dropping it.
    let held = tokio::time::Instant::now();
    let (status, response) = execute(
        &server,
        &jwt,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
    assert!(
        held.elapsed() < HOLD,
        "the control verdict waited for delivery"
    );
    assert!(settled(HOLD / 2).await > 0, "the hold delays delivery");
    assert_eq!(
        settled(Duration::from_secs(60)).await,
        0,
        "the control settles"
    );

    let started = tokio::time::Instant::now();
    let (status, response) = execute(
        &server,
        &jwt,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
    let verification = outbox.pending();
    assert!(
        verification > 0,
        "the verdict returned before its recording"
    );

    let client = WyrdClient::from_environment(Environment::from([
        ("WYRD_SERVER_URL", server.base_url().expect("bound URL")),
        ("WYRD_ACCESS_TOKEN", jwt.as_str()),
    ]))
    .expect("client");
    let request = BifrostQueryRequest {
        sql: "SELECT COUNT(*) AS n FROM bifrost.verification.results".to_owned(),
        params: Vec::new(),
        deadline_ms: Some(30000),
        profile: false,
        row_limit: None,
    };
    let count = async || {
        let mut stream = Bifrost::query_only(&client)
            .query(&request)
            .await
            .expect("scoped query");
        let rows = stream
            .next_batch()
            .await
            .expect("batch")
            .expect("count row");
        let counted = rows
            .column(0)
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("integer")
            .value(0);
        assert!(stream.next_batch().await.expect("terminal").is_none());
        (counted, stream.request_id().to_string())
    };
    let (before, query) = count().await;
    assert_eq!(
        outbox.pending(),
        verification + 1,
        "the query answered with its read decision staged and nothing delivered"
    );
    assert!(
        started.elapsed() < HOLD,
        "both callers finished inside the hold: {:?}",
        started.elapsed()
    );

    assert_eq!(settled(Duration::from_secs(60)).await, 0, "release settles");
    server.flush_bifrost().await.expect("flush");
    assert_eq!(count().await.0, before + 1, "the held result is retained");
    assert_eq!(
        server
            .bifrost_read_decision_for_request(server.data_tenant_id(), &query)
            .await
            .expect("read decision reads"),
        1,
        "the held query's read decision is retained"
    );
    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        vec![run_decision("allowed"); 2],
        "each verdict's decision is retained"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Sets the fixture tenant's own ingress budget, with `on_exhaustion`, to 10
/// bytes and publishes 10 measured bytes, exhausting it.
///
/// # Panics
/// Panics when the usage cannot be published.
async fn exhaust_ingress(server: &WyrdTestServer, on_exhaustion: &str) {
    let state = server.state();
    let rules = json!({ "bifrost_ingress": {
        "period": "calendar_month_utc", "bytes": 10, "on_exhaustion": on_exhaustion,
    } });
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            server.data_tenant_id(),
            &serde_json::from_value(rules).expect("valid resource rules"),
            10,
        )
        .await;
}

/// An exhausted ingress `reject` budget refuses a new enqueue and a new
/// direct execution with the typed budget refusal before either stages a
/// row, while an execution accepted earlier stays readable and pending; an
/// exhausted `allow_and_report` budget admits both.
///
/// # Panics
/// Panics when refused work is accepted, refused with another code or
/// leaves an execution or inputs row, or reported work is refused.
#[tokio::test(flavor = "current_thread")]
async fn exhausted_ingress_budget_refuses_new_verification_work() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vb-writer", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));
    let (status, accepted) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let accepted = execution_id(&accepted);
    visible_execution(&server, &jwt, accepted).await;

    exhaust_ingress(&server, "reject").await;
    for (route, (status, refused)) in [
        (
            "enqueue",
            enqueue(&server, &jwt, &body, Some("vb-refused")).await,
        ),
        ("execute", execute(&server, &jwt, body.to_string()).await),
    ] {
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{route}: {refused}");
        assert_eq!(refused["code"], "WYRD_USAGE_429_BUDGET_EXCEEDED", "{route}");
        assert_eq!(
            refused["details"]["violations"][0]["resource"], "bifrost_ingress",
            "{route}: {refused}"
        );
    }
    let execution = visible_execution(&server, &jwt, accepted).await;
    assert_eq!(
        execution["status"], "pending",
        "accepted work stays readable"
    );
    assert_eq!(
        input_rows(&server, accepted).await,
        (1, 1),
        "nothing refused staged inputs"
    );

    exhaust_ingress(&server, "allow_and_report").await;
    let (status, judged) = execute(&server, &jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "a tracking budget admits: {judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    assert_eq!(
        fixture.queued_before_sentinel(&server, &jwt).await,
        1,
        "the refused enqueue queued nothing"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A direct execution's one deadline, `verify_timeout` after its arrival,
/// also bounds its wait for process memory and for a cold tenant policy
/// read: a request that waits it out behind occupied memory, or behind a
/// held policy table once the policy cache is cold, is 504
/// `WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT` at that deadline, never a
/// retryable 503, the policy wait stages no inputs, and once memory frees or
/// the table is released the same request judges normally.
///
/// # Panics
/// Panics when the server or seeding fails, a waiting request is not a
/// timely 504 or stages inputs, or a freed request does not pass.
#[tokio::test(flavor = "multi_thread")]
async fn direct_execution_waits_end_at_the_arrival_deadline() {
    let limits = wyrd_server_verification::hosted::HostedLimits {
        monty_min_workers: 0,
        verify_timeout: Duration::from_secs(2),
        ..wyrd_server_verification::hosted::HostedLimits::default()
    };
    let server = WyrdTestServer::builder()
        .with_verification_limits_for_test(limits)
        .start_in_process()
        .await
        .expect("test server starts");
    let seed = server
        .verification_fixture()
        .await
        .expect("verification fixture provisions");
    let (service, _) = seed.service("dl-service").await.expect("Service registers");
    let adder = seed
        .verifier(
            "dl-adder",
            &json!({
                "inputs": { "x": { "type": "json" } },
                "steps": [{
                    "id": "add",
                    "action": { "kind": "code", "entrypoint": "f",
                                "source": { "inline": "def f(x):\n    return x + 1" },
                                "inputs": { "x": "inputs.x" } },
                    "requirements": [{ "id": "add-ok", "statement": "The code answers.",
                        "check": { "kind": "assert", "path": "steps.add.output",
                                   "operator": "equals", "expected": 2 } }]
                }]
            }),
        )
        .await
        .expect("adder registers");
    let (_, jwt) = user(&server, "dl-writer", &["editor"]).await;
    let body = json!({
        "verifier_card_uid": adder,
        "card_uid": service,
        "inputs": { "x": { "kind": "json", "value": 1 } }
    })
    .to_string();
    let sandbox = std::sync::Arc::clone(
        server
            .state()
            .verification
            .blocks()
            .expect("blocks are hosted")
            .sandbox(),
    );
    // Critical pressure keeps the operation waiting in admission; the byte
    // ledger keeps its room for the run's other work.
    let workloads = server.state().resources.workloads().clone();
    let held = sandbox.overcommit_for_test();
    workloads.sample(0);

    let started = std::time::Instant::now();
    let (status, response) = execute(&server, &jwt, body.clone()).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{response}");
    assert_eq!(
        response["code"],
        "WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT"
    );
    assert!(
        started.elapsed() < limits.verify_timeout + Duration::from_secs(3),
        "the wait ends at the deadline: {:?}",
        started.elapsed()
    );

    held.set(0);
    workloads.sample(0);
    workloads.sample(0);
    let (status, response) = execute(&server, &jwt, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");

    let (inputs, _) = input_rows(&server, ExecutionId::new_v7()).await;
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let mut policy_lock = superuser.begin().await.expect("lock transaction opens");
    sqlx::query("LOCK TABLE wyrd.tenant_policies IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *policy_lock)
        .await
        .expect("the policy table locks");
    server.state().tenant_policies.forget_for_test();
    let started = std::time::Instant::now();
    let (status, response) = execute(&server, &jwt, body.clone()).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{response}");
    assert_eq!(
        response["code"],
        "WYRD_VERIFICATION_504_EXECUTION_TIMED_OUT"
    );
    assert!(
        started.elapsed() < limits.verify_timeout + Duration::from_secs(3),
        "the cold policy wait ends at the deadline: {:?}",
        started.elapsed()
    );
    policy_lock
        .rollback()
        .await
        .expect("the policy table is released");
    assert_eq!(
        input_rows(&server, ExecutionId::new_v7()).await.0,
        inputs,
        "the timed-out request staged no inputs"
    );
    let (status, response) = execute(&server, &jwt, body).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["outcome"]["verdict"], "passed", "{response}");
    server.shutdown().await.expect("test server shuts down");
}

/// Malformed, oversized, unknown, and non-Verifier executions and a Drift
/// Verifier, which judges only scheduled windows, are refused with stable
/// codes. A caller without `verifier:run`, holding only an unrelated `destinations:invoke`, or
/// granted only an unrelated Verifier UID is refused with one audited denial,
/// while the subject's runtime account granted exactly that Verifier UID is
/// allowed; nothing is ever enqueued.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, queue, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_refusals_are_stable() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vx-refused-writer", &["editor"]).await;
    let allowed = fixture.request(&fixture.assertion, json!(1));
    let mut unknown = allowed.clone();
    unknown["x"] = json!(1);
    let unregistered = CardUid::from_uuid(Uuid::now_v7()).expect("UID is valid");

    let cases = [
        (
            "{".to_owned(),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            unknown.to_string(),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            " ".repeat(1024 * 1024 + 1),
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        ),
        (
            fixture.request(&unregistered, json!(1)).to_string(),
            StatusCode::NOT_FOUND,
            "WYRD_VERIFICATION_404_TARGET_NOT_FOUND",
        ),
        (
            fixture.request(&fixture.service, json!(1)).to_string(),
            StatusCode::NOT_FOUND,
            "WYRD_VERIFICATION_404_TARGET_NOT_FOUND",
        ),
        (
            fixture.request(&fixture.drift, json!(1)).to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "WYRD_VERIFICATION_422_INPUT_UNSUPPORTED",
        ),
    ];
    for (body, status, code) in cases {
        let (actual, problem) = execute(&server, &jwt, body.clone()).await;
        assert_eq!(
            (actual, problem["code"].as_str()),
            (status, Some(code)),
            "{} -> {problem}",
            &body[..body.len().min(200)]
        );
    }

    let allowed = allowed.to_string();
    let (reader, reader_jwt) = user(&server, "vx-reader", &["viewer"]).await;
    let (status, problem) = execute(&server, &reader_jwt, allowed.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        decisions(&server, "verification.execute", reader).await,
        vec![run_decision("denied")]
    );
    // A caller without run authority learns nothing about a target it names:
    // an unregistered one is refused exactly as a registered one is.
    let (status, problem) = execute(
        &server,
        &reader_jwt,
        fixture.request(&unregistered, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(
        decisions(&server, "verification.execute", reader).await,
        vec![run_decision("denied"), run_decision("denied")]
    );
    server
        .seed_role("vx_cards", &[Permission::card_read()])
        .await
        .expect("role seeds");
    for (role, permission, card) in [
        ("vx_operators_only", Permission::destinations_invoke(), None),
        (
            "vx_other_verifier",
            Permission::verifier_run_any(),
            Some(&fixture.drift),
        ),
    ] {
        server
            .seed_role(role, &[permission])
            .await
            .expect("role seeds");
        let (denied, denied_jwt) = match card {
            None => user(&server, &format!("{role}-user"), &["vx_cards", role]).await,
            Some(card) => {
                let (id, jwt) = user(&server, &format!("{role}-user"), &["vx_cards"]).await;
                bind_at(&server, &as_user(id, &jwt), role, card).await;
                (id, jwt)
            }
        };
        let (status, problem) = execute(&server, &denied_jwt, allowed.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {problem}");
        assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
        assert_eq!(
            decisions(&server, "verification.execute", denied).await,
            vec![run_decision("denied")],
            "{role}"
        );
    }
    server
        .seed_role("vx_exact_verifier", &[Permission::verifier_run_any()])
        .await
        .expect("role seeds");
    let machine = server
        .credential_registered_service(&fixture.subject_ref(), &[])
        .await
        .expect("subject Service is credentialed");
    bind_at(&server, &machine, "vx_exact_verifier", &fixture.assertion).await;
    let machine_token = machine_jwt(&server, &machine).await;
    let (status, judged) = execute(&server, &machine_token, allowed).await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    assert_eq!(
        decisions(&server, "verification.execute", machine.id().as_uuid()).await,
        vec![run_decision("allowed")]
    );
    assert_eq!(fixture.queued_before_sentinel(&server, &jwt).await, 0);
    server.shutdown().await.expect("test server shuts down");
}

/// Direct execution is decided by RBAC alone, exactly as enqueue is; a
/// caller's Card scope attributes and never authorizes. With `editor`, the
/// subject's runtime account rooted at the subject or rootless, an unrelated
/// Service rooted at its own Card or rootless, and an editor user each judge
/// the subject. A `viewer` Service, which holds no `verifier:run`, is refused
/// with one audited denial before any input is staged or the engine runs.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route fails
/// to respond, or any status, code, verdict, input, queue, or audit
/// expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_is_authorized_by_rbac_alone() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let body = fixture.request(&fixture.assertion, json!(1)).to_string();
    let owner = server
        .credential_registered_service(&fixture.subject_ref(), &["editor"])
        .await
        .expect("subject Service is credentialed");
    let rootless_owner = server
        .exchange_api_key(owner.api_key().expect("owner has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let foreign = server
        .bootstrap_service("vx-scope-foreign", &["editor"])
        .await
        .expect("unrelated Card-bound Service bootstraps");
    let unrestricted = server
        .exchange_api_key(foreign.api_key().expect("foreign Service has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let (_, editor) = user(&server, "vx-scope-editor", &["editor"]).await;
    let viewer = server
        .bootstrap_service("vx-scope-viewer", &["viewer"])
        .await
        .expect("viewer Service bootstraps");

    let (status, problem) =
        execute(&server, &machine_jwt(&server, &viewer).await, body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
    assert_eq!(
        problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC",
        "{problem}"
    );
    let (staged, _) = input_rows(&server, ExecutionId::new_v7()).await;
    assert_eq!(staged, 0, "a refused execution stages no inputs");

    for jwt in [
        machine_jwt(&server, &owner).await,
        rootless_owner,
        machine_jwt(&server, &foreign).await,
        unrestricted,
        editor,
    ] {
        let (status, judged) = execute(&server, &jwt, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{judged}");
        assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    }
    assert_eq!(
        decisions(&server, "verification.execute", owner.id().as_uuid()).await,
        vec![run_decision("allowed"); 2]
    );
    assert_eq!(
        decisions(&server, "verification.execute", foreign.id().as_uuid()).await,
        vec![run_decision("allowed"); 2]
    );
    assert_eq!(
        decisions(&server, "verification.execute", viewer.id().as_uuid()).await,
        vec![run_decision("denied")]
    );
    assert_eq!(fixture.queued().await, 0, "direct execution never enqueues");
    server.shutdown().await.expect("test server shuts down");
}

/// Evidence that does not conform to the selected Verifier's declared slots
/// is refused by the server before any block runs: an undeclared slot, a
/// declaration of another kind, a JSON value violating its slot schema, a
/// file in a format its media slot refuses, a file above the slot's
/// `max_bytes`, an unused file in an uncapped slot above the individual
/// input-file limit but within the combined one, and files whose declared
/// lengths together exceed the combined input-file limit. Omitted evidence
/// is not refused: a check that needs it, even an `is_null` assertion, is
/// inconclusive while an independent check on supplied evidence passes, and
/// with every slot supplied the verdict passes. Nothing is enqueued.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route
/// fails to respond, or a status, code, verdict, or queue expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn direct_execution_refuses_nonconforming_evidence() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vx-conform-writer", &["editor"]).await;
    let typed = fixture
        .seed
        .verifier(
            "vx-typed",
            &json!({
                "inputs": {
                    "x": { "type": "json", "schema": { "type": "integer" } },
                    "note": { "type": "json", "schema": { "type": ["string", "null"] } },
                    "policy": { "type": "media", "formats": ["pdf"], "max_bytes": 10 },
                    "pages": { "type": "media", "formats": ["pdf"] }
                },
                "requirements": [
                    { "id": "x-present", "statement": "x is present.",
                      "check": { "kind": "assert", "path": "inputs.x", "operator": "is_not_null" } },
                    { "id": "no-note", "statement": "No note.",
                      "check": { "kind": "assert", "path": "inputs.note", "operator": "is_null" } }
                ]
            }),
        )
        .await
        .expect("typed Verifier registers");
    let body = |inputs: Value| {
        json!({ "verifier_card_uid": typed, "card_uid": fixture.service, "inputs": inputs })
            .to_string()
    };
    let file = |format: &str, size_bytes: u64| json!({ "kind": "file", "sha256": "ab".repeat(32), "size_bytes": size_bytes, "format": format });
    let x = json!({ "kind": "json", "value": 1 });
    let mib = 1024 * 1024;
    let cases = [
        (
            json!({ "x": x, "extra": x }),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            json!({ "x": { "kind": "trace", "trace_id": "0af7651916cd43dd8448eb211c80319c" } }),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            json!({ "x": { "kind": "json", "value": "one" } }),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            json!({ "x": x, "policy": file("png", 5) }),
            StatusCode::BAD_REQUEST,
            "WYRD_VERIFICATION_400_INPUT_INVALID",
        ),
        (
            json!({ "x": x, "policy": file("pdf", 11) }),
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        ),
        (
            json!({ "x": x, "pages": file("pdf", 21 * mib) }),
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        ),
        (
            json!({ "x": x, "policy": file("pdf", 10), "pages": file("pdf", 200 * mib) }),
            StatusCode::PAYLOAD_TOO_LARGE,
            "WYRD_VERIFICATION_413_INPUT_TOO_LARGE",
        ),
    ];
    for (inputs, status, code) in cases {
        let (actual, problem) = execute(&server, &jwt, body(inputs.clone())).await;
        assert_eq!(
            (actual, problem["code"].as_str()),
            (status, Some(code)),
            "{inputs} -> {problem}"
        );
    }

    let outcomes = |result: &Value| -> Vec<(String, String)> {
        result["outcome"]["requirements"]
            .as_array()
            .expect("requirement results")
            .iter()
            .map(|requirement| {
                (
                    requirement["id"].as_str().expect("id").to_owned(),
                    requirement["outcome"].as_str().expect("outcome").to_owned(),
                )
            })
            .collect()
    };
    let null_note = json!({ "kind": "json", "value": null });
    let (status, passed) = execute(&server, &jwt, body(json!({ "x": x, "note": null_note }))).await;
    assert_eq!(status, StatusCode::OK, "{passed}");
    assert_eq!(passed["outcome"]["verdict"], "passed", "{passed}");
    let (status, omitted) = execute(&server, &jwt, body(json!({ "x": x }))).await;
    assert_eq!(status, StatusCode::OK, "{omitted}");
    assert_eq!(
        outcomes(&omitted),
        [
            ("x-present".to_owned(), "passed".to_owned()),
            ("no-note".to_owned(), "inconclusive".to_owned()),
        ],
        "{omitted}"
    );
    assert_eq!(omitted["outcome"]["verdict"], "inconclusive", "{omitted}");
    let (status, missing) = execute(&server, &jwt, body(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{missing}");
    assert_eq!(missing["outcome"]["verdict"], "inconclusive", "{missing}");
    assert_eq!(fixture.queued_before_sentinel(&server, &jwt).await, 0);
    server.shutdown().await.expect("test server shuts down");
}

/// Send one request with an optional JSON body as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn send(
    server: &WyrdTestServer,
    jwt: &str,
    method: Method,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("request responds");
    decoded(response).await
}

/// Read the tenant's provisioned SYSTEM writer as (id, name, status, API-key count).
///
/// Reads through the superuser pool because every public tenant query omits
/// the SYSTEM row.
///
/// # Panics
/// Panics when the superuser pool cannot open or the tenant has no single
/// SYSTEM row.
async fn system_writer(
    server: &WyrdTestServer,
    tenant: DataTenantId,
) -> (Uuid, String, String, i64) {
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query_as(
        "SELECT a.id, a.name, a.status, \
                (SELECT count(*) FROM wyrd.auth_api_keys k WHERE k.principal_id = a.id) \
           FROM wyrd.auth_service_accounts a \
          WHERE a.data_tenant_id = $1 AND a.principal_kind = 'system'",
    )
    .bind(tenant.as_uuid())
    .fetch_one(&pool)
    .await
    .expect("the tenant has exactly one SYSTEM writer")
}

/// The provisioned SYSTEM writer is unreachable through every public principal
/// route: a tenant administrator's credential list, credential (API-key)
/// issuance, credential revocation, and principal revocation for its id all
/// answer the non-enumerating principal-not-found refusal, and the row stays
/// active and credentialless. The public surface has no principal list, get,
/// or update route; list omission is pinned by the SQL principal listing.
///
/// # Panics
/// Panics when the server fails to start, a route fails to respond, any route
/// reaches the SYSTEM row, or the row changes.
#[tokio::test(flavor = "current_thread")]
async fn system_writer_is_unreachable_through_public_principal_routes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let tenant = server.data_tenant_id();
    // The fixture tenant is created after migration backfill, so provision it
    // through the one idempotent owner tenant provisioning calls.
    let mut conn = server
        .tenant_conn_for(tenant)
        .await
        .expect("tenant connection opens");
    let provisioned = wyrd_sql::queries::auth::provision_system_principal(
        &mut conn,
        wyrd_spec::auth::Attribution::unresolved(),
    )
    .await
    .expect("SYSTEM writer provisions");
    conn.commit().await.expect("provisioning commits");
    let (system, name, status, keys) = system_writer(&server, tenant).await;
    assert_eq!(system, provisioned);
    assert_eq!(
        (name.as_str(), status.as_str(), keys),
        ("verification-results-writer", "active", 0)
    );
    assert_eq!(system.get_version_num(), 7, "the SYSTEM id is UUIDv7");
    let (_, jwt) = user(&server, "vr-principal-admin", &["admin"]).await;
    let principal_missing = "WYRD_AUTH_404_PRINCIPAL_NOT_FOUND";
    let credentials = format!("/v1/tenants/test-tenant-1/principals/{system}/credentials");
    let revoke = format!("/v1/tenants/test-tenant-1/principals/{system}/revoke");
    let attempts = [
        (Method::GET, credentials.clone(), None, principal_missing),
        (Method::POST, credentials.clone(), None, principal_missing),
        (
            Method::DELETE,
            format!("{credentials}/{}", Uuid::now_v7()),
            None,
            "WYRD_SPEC_404_NOT_FOUND",
        ),
        (
            Method::POST,
            revoke.clone(),
            Some(json!({ "principal_kind": "system", "reason": "probe" })),
            principal_missing,
        ),
        (
            Method::POST,
            revoke,
            Some(json!({ "principal_kind": "service", "reason": "probe" })),
            principal_missing,
        ),
    ];
    for (method, uri, body, code) in attempts {
        let (status, problem) = send(&server, &jwt, method.clone(), &uri, body.as_ref()).await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (StatusCode::NOT_FOUND, Some(code)),
            "{method} {uri} must not reach SYSTEM: {problem}"
        );
    }
    assert_eq!(
        system_writer(&server, tenant).await,
        (system, name, status, 0),
        "no public route changed or credentialed the SYSTEM writer"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A code-check Verifier spec over the inline `answer` slot whose check
/// declares `response_format`, returning a cited Verdict with `data`.
fn scored(response_format: &Value, data: &Value) -> Value {
    let source = format!(
        "def check(answer):\n    return {{\"outcome\": \"failed\", \"reason\": \"scored\", \"citations\": [{{\"slot\": \"answer\", \"locator\": {{\"json_pointer\": \"\"}}}}], \"data\": {data}}}\n"
    );
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "scored",
            "statement": "The answer is scored.",
            "check": {
                "kind": "code", "entrypoint": "check", "inputs": { "answer": "inputs.answer" },
                "source": { "inline": source }, "response_format": response_format
            }
        }]
    })
}

/// The `{kind: verdict}` format whose custom data is one numeric `score`.
fn score_format() -> Value {
    json!({ "kind": "verdict", "data": {
        "type": "object", "properties": { "score": { "type": "number" } },
        "required": ["score"], "additionalProperties": false
    } })
}

/// A check Agent judging `inputs.answer` with an inline Prompt answering in
/// `response_format`, or, when `native` is set, with a native Responses body
/// that also sets its own text format.
fn judged(response_format: &Value, native: bool) -> Value {
    let prompt = if native {
        json!({
            "provider": "openai", "model": "gpt-4o", "format": "responses",
            "body": {
                "input": [{ "role": "user", "content": [{ "type": "input_text", "text": "Judge {{answer}}" }] }],
                "text": { "format": { "type": "json_object" } }
            },
            "response_format": response_format
        })
    } else {
        json!({
            "provider": "openai", "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "Judge {{answer}}" }],
            "response_format": response_format
        })
    };
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "judged",
            "statement": "The answer is judged.",
            "check": {
                "kind": "agent", "inputs": { "answer": "inputs.answer" },
                "agent": {
                    "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
                    "run_config": { "max_iterations": 1 },
                    "prompt": prompt
                }
            }
        }]
    })
}

/// Register one Verifier named `name` with `spec` through `POST /v1/tenants/{tenantKey}/cards`
/// as `jwt`.
///
/// # Panics
/// Panics when the request cannot be built or the route fails to respond.
async fn declare_verifier(
    server: &WyrdTestServer,
    jwt: &str,
    name: &str,
    spec: &Value,
) -> (StatusCode, Value) {
    let body = json!({ "submissions": [{
        "apiVersion": "wyrd/v1", "kind": "Verifier",
        "metadata": { "name": name, "version": "1.0.0" },
        "spec": spec, "artifacts": []
    }] });
    post(
        server,
        jwt,
        "/v1/tenants/test-tenant-1/cards",
        body.to_string(),
        Some(&format!("vr-declare-{name}")),
    )
    .await
}

/// Unknown format names, invalid or non-object data schemas, data schemas
/// declaring another draft or a root `$id`, Prompts that
/// cannot produce a Verdict (including a composed handwritten schema whose
/// data is optional), and native bodies that set their own response format
/// are refused with a structured validation error naming the field,
/// and the refused Verifier does not exist afterwards; the valid code and
/// Agent declarations register.
///
/// # Panics
/// Panics when a refused declaration registers or a valid one is refused.
#[tokio::test(flavor = "current_thread")]
async fn verdict_declarations_validate_before_persistence() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, jwt) = user(&server, "vr-declarer", &["editor"]).await;
    let plain = json!({ "outcome": "passed" });
    let mut optional_data = Value::Object(
        wyrd_spec::verification::execution::Verdict::response_format(
            &serde_json::from_value(json!("verdict")).expect("plain format"),
        )
        .expect("the plain format resolves"),
    );
    optional_data["properties"]["data"] = json!({ "type": "object" });
    let refused = [
        ("vr-unknown-name", scored(&json!("score"), &plain)),
        (
            "vr-scalar-data",
            scored(
                &json!({ "kind": "verdict", "data": { "type": "string" } }),
                &plain,
            ),
        ),
        (
            "vr-invalid-data",
            scored(
                &json!({ "kind": "verdict", "data": { "type": "object", "properties": { "x": { "type": "nope" } } } }),
                &plain,
            ),
        ),
        (
            "vr-not-a-verdict",
            judged(
                &json!({ "type": "object", "properties": { "score": { "type": "number" } },
                         "required": ["score"], "additionalProperties": false }),
                false,
            ),
        ),
        (
            "vr-older-draft-data",
            scored(
                &json!({ "kind": "verdict", "data": { "$schema": "http://json-schema.org/draft-04/schema#", "type": "object" } }),
                &plain,
            ),
        ),
        (
            "vr-authored-id-data",
            judged(
                &json!({ "kind": "verdict", "data": { "$id": "#", "type": "object" } }),
                false,
            ),
        ),
        ("vr-native-conflict", judged(&json!("verdict"), true)),
        (
            "vr-composed-optional-data",
            judged(
                &json!({ "type": "object", "allOf": [optional_data] }),
                false,
            ),
        ),
    ];
    for (name, spec) in refused {
        let (status, problem) = declare_verifier(&server, &jwt, name, &spec).await;
        assert!(status.is_client_error(), "{name}: {status} {problem}");
        assert!(
            problem["code"]
                .as_str()
                .is_some_and(|code| code.starts_with("WYRD_")),
            "{name}: {problem}"
        );
        assert!(
            problem.to_string().contains("response_format"),
            "{name} names the field: {problem}"
        );
        let (status, _) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/cards/Verifier/{name}/latest"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name} was not persisted");
    }
    for (name, spec) in [
        (
            "vr-scored-code",
            scored(&score_format(), &json!({ "score": 1 })),
        ),
        ("vr-scored-agent", judged(&score_format(), false)),
        ("vr-plain-agent", judged(&json!("verdict"), false)),
    ] {
        let (status, body) = declare_verifier(&server, &jwt, name, &spec).await;
        assert!(status.is_success(), "{name}: {status} {body}");
        let (status, card) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/cards/Verifier/{name}/latest"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {card}");
    }
    server.shutdown().await.expect("test server shuts down");
}

/// A Verifier of one Agent step selecting `tools`, or, when `check` is set,
/// of one Agent requirement check selecting them.
fn selecting(tools: &[&str], check: bool) -> Value {
    let agent = json!({
        "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
        "tool_names": tools,
        "prompt": {
            "provider": "openai", "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "Draft {{answer}}" }]
        }
    });
    let call = json!({ "kind": "agent", "inputs": { "answer": "inputs.answer" }, "agent": agent });
    if check {
        let mut call = call;
        call["agent"]["prompt"]["response_format"] = json!("verdict");
        return json!({
            "inputs": { "answer": { "type": "json" } },
            "requirements": [{ "id": "judged", "statement": "The answer is judged.", "check": call }]
        });
    }
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [{ "id": "draft", "action": call }]
    })
}

/// `POST /v1/tenants/{tenantKey}/cards` refuses each invalid Agent tool selection as a stable
/// validation problem with its `agent_tools` rule before persistence: an
/// unknown tool, the provider-facing spelling of a built-in, a repeated
/// tool, and `publish` on a requirement check. A step selecting the new
/// built-ins registers and reads back under their dotted identities.
///
/// # Panics
/// Panics when a refused selection registers or answers another refusal,
/// or the valid one is refused or reads back other identities.
#[tokio::test(flavor = "current_thread")]
async fn agent_tool_selections_validate_before_persistence() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let (_, jwt) = user(&server, "vr-selector", &["editor"]).await;
    for (name, spec, reason) in [
        (
            "vr-unknown-tool",
            selecting(&["http.fetch"], false),
            "http.fetch is not a built-in tool",
        ),
        (
            "vr-provider-spelling",
            selecting(&["fs_write"], false),
            "fs_write is not a built-in tool",
        ),
        (
            "vr-duplicate-tool",
            selecting(&["publish", "publish"], false),
            "publish is selected more than once",
        ),
        (
            "vr-check-publishes",
            selecting(&["publish"], true),
            "publish is available only to step Agents",
        ),
    ] {
        let (status, problem) = declare_verifier(&server, &jwt, name, &spec).await;
        assert_eq!(
            (status, &problem["code"], &problem["details"]["rule"]),
            (
                StatusCode::BAD_REQUEST,
                &json!("WYRD_SPEC_400_VALIDATION"),
                &json!("agent_tools")
            ),
            "{name}: {problem}"
        );
        assert!(
            problem["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains(reason)),
            "{name}: {problem}"
        );
        let (status, _) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/cards/Verifier/{name}/latest"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name} was not persisted");
    }
    let (status, body) = declare_verifier(
        &server,
        &jwt,
        "vr-drafting-agent",
        &selecting(&["fs.write", "publish"], false),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, card) = get(
        &server,
        &jwt,
        "/v1/tenants/test-tenant-1/cards/Verifier/vr-drafting-agent/latest",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{card}");
    assert!(
        card.to_string()
            .contains(r#""tool_names":["fs.write","publish"]"#),
        "{card}"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A direct execution returns its code check's custom data to the home
/// tenant, through the execution read too, while another tenant's rootless
/// administrator can neither execute the Verifier nor read the execution.
///
/// # Panics
/// Panics when data is lost at home or any foreign read succeeds.
#[tokio::test(flavor = "current_thread")]
async fn custom_verdict_data_is_tenant_isolated() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let verifier = fixture
        .seed
        .verifier(
            "vr-scored",
            &scored(&score_format(), &json!({ "score": 0.5 })),
        )
        .await
        .expect("scored Verifier registers");
    let (_, jwt) = user(&server, "vr-scorer", &["editor"]).await;
    let body = fixture.request(&verifier, json!({ "text": "one" }));

    let (status, result) = execute(&server, &jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let requirement = &result["outcome"]["requirements"][0];
    assert_eq!(requirement["outcome"], "failed", "{result}");
    assert_eq!(requirement["data"], json!({ "score": 0.5 }), "{result}");

    let other: DataTenantId = server.seed_tenant("vr-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "vr-other-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign admin has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let (status, problem) = execute_in(&server, "vr-other", &foreign_jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert!(!problem.to_string().contains("score"), "{problem}");
    let uri = format!(
        "/v1/tenants/vr-other/verification/executions/{}",
        result["execution_id"].as_str().expect("id")
    );
    let (status, problem) = get(&server, &foreign_jwt, &uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert!(!problem.to_string().contains("score"), "{problem}");
    server.shutdown().await.expect("test server shuts down");
}

/// A local publication download plan is redeemed through its Verifier's own
/// content route, under `executions:read` on the execution's trusted parent,
/// its subject Card, and nothing else.
///
/// The fixture holds the execution's lease and publishes a file and a
/// directory. A caller holding only `executions:read` on the subject plans
/// both downloads, and each plan's root-relative URL answers exactly the
/// published bytes. The same grant on the execution's Verifier, which is not
/// its parent, reads it as unknown (`404`); `cards:read` on the subject or
/// another Card confers no `executions:read` grant and is refused (`403`)
/// identically to an ungranted caller.
///
/// # Panics
/// Panics when a plan, its URL, its bytes, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
async fn local_publication_downloads_redeem_under_verifier_read() {
    redeem_local_publications(&["sibling", "other card", "definition", "neither"]).await;
}

/// The local publication plans and redemptions follow the caller's tenant
/// route, through the same production path as
/// `local_publication_downloads_redeem_under_verifier_read`, without its
/// `cards:read`-on-the-subject refusal, which the permission split decides.
///
/// Each plan names the scoped `/v1/tenants/{route}/…/content` URL for the
/// report and for the directory's nested file, each redemption answers
/// exactly the published bytes, and the sibling, other-Card and ungranted
/// callers stay refused.
///
/// # Panics
/// Panics when a plan, its URL, its bytes, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
async fn local_publication_downloads_follow_the_tenant_route() {
    redeem_local_publications(&["sibling", "other card", "neither"]).await;
}

/// Publish a file and a directory under a held execution, plan and redeem
/// both for the two permitted callers, and refuse each caller named in
/// `refusals`.
///
/// # Panics
/// Panics when a plan, its URL, its bytes, or a named refusal differs.
async fn redeem_local_publications(refusals: &[&str]) {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = VerificationFixture::provision(server.state(), server.data_tenant_id())
        .await
        .expect("the tenant provisions");
    let (subject, _) = fixture.service("local-subject").await.expect("service");
    let verifier = fixture
        .drift_verifier("local-plans")
        .await
        .expect("verifier");
    let other = fixture
        .drift_verifier("local-other")
        .await
        .expect("verifier");
    fixture
        .submit(&verifier, &subject, std::collections::BTreeMap::new())
        .await
        .expect("the execution is admitted");
    let id = fixture
        .publish(
            server.state(),
            &[
                ("draft", "report", Published::File(b"# Report\n".to_vec())),
                (
                    "draft",
                    "tree",
                    Published::Directory(vec![("nested/b.md".to_owned(), b"beta".to_vec())]),
                ),
            ],
        )
        .await
        .expect("the held execution publishes");
    for (role, permission) in [
        ("lp_executions", Permission::executions_read_any()),
        ("lp_cards", Permission::card_read()),
    ] {
        server
            .seed_role(role, &[permission])
            .await
            .expect("role seeds");
    }
    let (exact_id, exact) = user(&server, "lp-exact", &[]).await;
    bind_at(
        &server,
        &as_user(exact_id, &exact),
        "lp_executions",
        &subject,
    )
    .await;
    let (elsewhere_id, elsewhere) = user(&server, "lp-elsewhere", &[]).await;
    bind_at(
        &server,
        &as_user(elsewhere_id, &elsewhere),
        "lp_executions",
        &verifier,
    )
    .await;
    let (cards_id, cards) = user(&server, "lp-cards", &[]).await;
    bind_at(&server, &as_user(cards_id, &cards), "lp_cards", &other).await;
    let (reader_id, reader) = user(&server, "lp-definition", &[]).await;
    bind_at(&server, &as_user(reader_id, &reader), "lp_cards", &subject).await;

    let (both_id, both) = user(&server, "lp-both", &[]).await;
    for role in ["lp_cards", "lp_executions"] {
        bind_at(&server, &as_user(both_id, &both), role, &subject).await;
    }
    let (_, neither) = user(&server, "lp-neither", &[]).await;
    let mut leaks = Vec::new();
    for (name, selector, bytes) in [
        ("report", "attempt=1", b"# Report\n".as_slice()),
        ("tree", "attempt=1&path=nested%2Fb.md", b"beta".as_slice()),
    ] {
        let publication = format!(
            "/v1/tenants/test-tenant-1/verification/executions/{id}/publications/draft/{name}"
        );
        for allowed in [&exact, &both] {
            let (status, plan) = post(
                &server,
                allowed,
                &format!("{publication}/download?{selector}"),
                String::new(),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{plan}");
            let url = plan["plan"]["get_url"]
                .as_str()
                .expect("the plan has a URL");
            assert_eq!(url, format!("{publication}/content?{selector}"));
            let response = server
                .oneshot_authenticated(
                    allowed,
                    Request::builder()
                        .method(Method::GET)
                        .uri(url)
                        .body(Body::empty())
                        .expect("content request builds"),
                )
                .await
                .expect("content request responds");
            let status = response.status();
            let fetched = to_bytes(response.into_body(), 1 << 20)
                .await
                .expect("content body reads");
            assert_eq!(
                (status, fetched.as_ref()),
                (StatusCode::OK, bytes),
                "{}",
                String::from_utf8_lossy(&fetched)
            );
        }
        for (actor, refused) in [
            ("sibling", &elsewhere),
            ("other card", &cards),
            ("definition", &reader),
            ("neither", &neither),
        ]
        .into_iter()
        .filter(|(actor, _)| refusals.contains(actor))
        {
            let (expected, code) = if actor == "sibling" {
                (
                    StatusCode::NOT_FOUND,
                    "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
                )
            } else {
                (StatusCode::FORBIDDEN, "WYRD_PERMISSION_403_DENIED_RBAC")
            };
            let (status, problem) = post(
                &server,
                refused,
                &format!("{publication}/download?{selector}"),
                String::new(),
                None,
            )
            .await;
            if status != expected || problem["code"] != code {
                leaks.push((name, actor, "plan", status));
            }
            let response = read_response(
                &server,
                refused,
                &format!("{publication}/content?{selector}"),
            )
            .await;
            let status = response.status();
            if status != expected || decoded(response).await.1["code"] != code {
                leaks.push((name, actor, "content", status));
            }
        }
    }
    assert!(leaks.is_empty(), "unexpected publication access: {leaks:?}");
}

/// A Verifier whose `tally` code step counts the answer's words, judged by
/// a step code check returning the count as custom data, beside the
/// top-level `answer-is-one` assertion.
fn tallied() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "steps": [{
            "id": "tally",
            "action": {
                "kind": "code", "entrypoint": "tally", "inputs": { "answer": "inputs.answer" },
                "source": { "inline": "def tally(answer):\n    return {\"words\": len(str(answer).split())}\n" }
            },
            "requirements": [{
                "id": "tally-counted",
                "statement": "The answer has words.",
                "check": {
                    "kind": "code", "entrypoint": "check",
                    "inputs": { "answer": "inputs.answer", "tally": "steps.tally.output" },
                    "response_format": { "kind": "verdict", "data": {
                        "type": "object", "properties": { "words": { "type": "integer" } },
                        "required": ["words"], "additionalProperties": false
                    } },
                    "source": { "inline": "def check(answer, tally):\n    return {\"outcome\": \"passed\", \"reason\": \"counted\", \"citations\": [{\"slot\": \"answer\", \"locator\": {\"json_pointer\": \"\"}}], \"data\": tally}\n" }
                }
            }]
        }],
        "requirements": answer_is_one()["requirements"].clone()
    })
}

/// `details` without what only details carry: each requirement's check and
/// provenance, the outcome's steps and evidence, and the server's read-time
/// review inspection.
///
/// # Panics
/// Panics when `details` has no `outcome` object or its `requirements` is
/// not a list of objects.
fn compacted(details: &Value) -> Value {
    let mut compact = details.clone();
    if let Some(fields) = compact.as_object_mut() {
        fields.remove("review");
    }
    let outcome = compact["outcome"]
        .as_object_mut()
        .expect("an outcome object");
    outcome.remove("steps");
    outcome.remove("evidence");
    for requirement in outcome["requirements"]
        .as_array_mut()
        .expect("a requirements list")
    {
        let fields = requirement.as_object_mut().expect("a requirement object");
        fields.remove("check");
        fields.remove("provenance");
    }
    compact
}

/// Read `execution`'s details as `jwt` once its result is visible.
///
/// # Panics
/// Panics when the result never becomes visible or the details read fails.
async fn visible_details(server: &WyrdTestServer, jwt: &str, execution: &str) -> Value {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let (status, state) = get(server, jwt, &uri).await;
        assert!(
            status == StatusCode::OK
                || state["code"] == "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
            "{status}: {state}"
        );
        if state.get("result").is_some_and(|result| !result.is_null()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution {execution} never published its result: {state}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (status, details) = get(server, jwt, &format!("{uri}/details")).await;
    assert_eq!(status, StatusCode::OK, "{details}");
    details
}

/// Direct and queued executions answer compact results, and their details
/// read back exactly what ran from the retained records: the authored
/// checks, the code step with its provenance, and the pinned answer. The
/// details agree with the result on identity and every judgment, and a
/// repeated read returns the same details without judging again.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route
/// fails to respond, or any compact, detailed, or repeated field differs.
#[tokio::test(flavor = "current_thread")]
async fn details_preserve_retained_execution_evidence() {
    let server = WyrdTestServer::builder()
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let spec = tallied();
    let verifier = fixture
        .seed
        .verifier("vr-tallied", &spec)
        .await
        .expect("tallied Verifier registers");
    let (_, jwt) = user(&server, "vr-details-writer", &["editor"]).await;
    let body = fixture.request(&verifier, json!(1));

    let (status, direct) = execute(&server, &jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    let (status, accepted) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let queued = accepted["execution_id"].as_str().expect("id").to_owned();
    let direct_id = direct["execution_id"].as_str().expect("id").to_owned();
    assert_eq!(
        direct["outcome"]
            .as_object()
            .map(|outcome| outcome.keys().map(String::as_str).collect::<BTreeSet<_>>()),
        Some(BTreeSet::from(["requirements", "verdict"])),
        "{direct}"
    );
    assert_eq!(direct["outcome"]["verdict"], "passed", "{direct}");

    server.flush_bifrost().await.expect("Scribe flushes");
    for execution in [&direct_id, &queued] {
        let details = visible_details(&server, &jwt, execution).await;
        let (_, state) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/verification/executions/{execution}"),
        )
        .await;
        assert_eq!(compacted(&details), state["result"], "{execution}");
        let checks: Vec<&Value> = details["outcome"]["requirements"]
            .as_array()
            .expect("requirements")
            .iter()
            .map(|requirement| &requirement["check"])
            .collect();
        assert_eq!(
            checks,
            [
                &spec["steps"][0]["requirements"][0]["check"],
                &spec["requirements"][0]["check"]
            ],
            "{details}"
        );
        let step = &details["outcome"]["steps"][0];
        assert_eq!(
            (&step["id"], &step["status"], &step["output"]),
            (&json!("tally"), &json!("succeeded"), &json!({ "words": 1 })),
            "{details}"
        );
        assert_eq!(step["provenance"]["kind"], "code", "{details}");
        assert_eq!(details["outcome"]["evidence"], body["inputs"], "{details}");
        let (status, again) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/details"),
        )
        .await;
        assert_eq!((status, &again), (StatusCode::OK, &details));
    }
    assert_eq!(
        compacted(&visible_details(&server, &jwt, &direct_id).await),
        direct,
        "the direct answer is the compact form of its details"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Details report absence rather than empty evidence when what they read was
/// never retained. A known queued execution that has not run keeps its
/// pending status without a result while its details are not found; a
/// completed execution whose retained result is unavailable keeps its
/// completed status without a result while its details are not found; and a
/// direct execution whose result recording is refused still answers its
/// compact judgment at once, while its details are not found until the
/// recording lands.
///
/// The queued execution stays queued because this server runs no Verifier
/// runner. The unavailable result is a completed row naming a result no
/// record holds. Recording is refused by the Scribe WAL disk-full breaker.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route
/// fails to respond, or any status, code, or body differs.
#[tokio::test(flavor = "current_thread")]
async fn details_report_absence_when_retained_records_are_missing() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-absence-writer", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));
    let not_found = |execution: &str, (status, body): &(StatusCode, Value)| {
        assert_eq!(
            (*status, body["code"].as_str()),
            (
                StatusCode::NOT_FOUND,
                Some("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND")
            ),
            "{execution}: {body}"
        );
    };

    let (status, accepted) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let queued = execution_id(&accepted);
    let state = visible_execution(&server, &jwt, queued).await;
    assert_eq!(state["status"], "pending", "{state}");
    assert_eq!(state.get("result"), None, "{state}");
    let details = format!("/v1/tenants/test-tenant-1/verification/executions/{queued}/details");
    not_found("queued", &get(&server, &jwt, &details).await);

    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let completed = sqlx::query(
        "UPDATE wyrd.verifier_executions SET status = 'completed', \
         result_id = $2, error = NULL, next_attempt_at = NULL, \
         lease_token = NULL, lease_expires_at = NULL, settled_at = statement_timestamp() \
         WHERE execution_id = $1",
    )
    .bind(queued.as_uuid())
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .expect("execution completes");
    assert_eq!(completed.rows_affected(), 1);
    let state = visible_execution(&server, &jwt, queued).await;
    assert_eq!(state["status"], "completed", "{state}");
    assert_eq!(state.get("result"), None, "{state}");
    not_found("unretained", &get(&server, &jwt, &details).await);

    server
        .trip_bifrost_wal_disk_full_for_test()
        .expect("the WAL breaker is reachable");
    let (status, direct) = execute(&server, &jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{direct}");
    assert_eq!(direct["outcome"]["verdict"], "passed", "{direct}");
    assert_eq!(
        direct["outcome"]
            .as_object()
            .map(|outcome| outcome.keys().map(String::as_str).collect::<BTreeSet<_>>()),
        Some(BTreeSet::from(["requirements", "verdict"])),
        "{direct}"
    );
    let direct_id = direct["execution_id"].as_str().expect("id").to_owned();
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{direct_id}");
    not_found(
        "unrecorded",
        &get(&server, &jwt, &format!("{uri}/details")).await,
    );
    not_found("unrecorded status", &get(&server, &jwt, &uri).await);

    server
        .clear_bifrost_wal_disk_full_injection_for_test()
        .expect("the WAL breaker is reachable");
    server.flush_bifrost().await.expect("Scribe flushes");
    assert_eq!(
        compacted(&visible_details(&server, &jwt, &direct_id).await),
        direct,
        "the recording that lands is the judgment the caller received"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// Details are readable exactly where the execution status is. An unknown
/// execution is not found, as is another tenant's. A reader holding
/// `executions:read` on the execution's trusted parent reads them, and that decision
/// is audited under the details operation; a caller without it, including one holding only
/// `verifier:run`, is refused as it is refused the status, and each refusal
/// is audited as denied.
///
/// # Panics
/// Panics when the server fails to start, a fixture write fails, a route
/// fails to respond, or any status, code, or audit expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn details_preserve_visibility_and_read_authority() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, writer) = user(&server, "vr-visibility-writer", &["editor"]).await;
    let (status, judged) = execute(
        &server,
        &writer,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    let execution = judged["execution_id"].as_str().expect("id").to_owned();
    server.flush_bifrost().await.expect("Scribe flushes");
    let details = visible_details(&server, &writer, &execution).await;
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/details");

    let (status, unknown) = get(
        &server,
        &writer,
        &format!(
            "/v1/tenants/test-tenant-1/verification/executions/{}/details",
            ExecutionId::new_v7()
        ),
    )
    .await;
    assert_eq!(
        (status, unknown["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND")
        ),
        "{unknown}"
    );

    let (reader, reader_jwt) = user(&server, "vr-visibility-reader", &["viewer"]).await;
    let (status, read) = get(&server, &reader_jwt, &uri).await;
    assert_eq!((status, &read), (StatusCode::OK, &details));
    assert_eq!(
        decisions(&server, "verification.execution.details.read", reader).await,
        vec![("executions:read".to_owned(), "allowed".to_owned())]
    );

    server
        .seed_role("vr_run_only", &[Permission::verifier_run_any()])
        .await
        .expect("run-only role seeds");
    let denied = vec![("executions:read".to_owned(), "denied".to_owned())];
    for (name, roles) in [
        ("vr-visibility-outsider", &[][..]),
        ("vr-visibility-runner", &["vr_run_only"][..]),
    ] {
        let (principal, jwt) = user(&server, name, roles).await;
        let (status, problem) = get(&server, &jwt, &uri).await;
        let (status_read, refused) = get(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/verification/executions/{execution}"),
        )
        .await;
        assert_eq!(
            (status, problem["code"].as_str()),
            (
                StatusCode::FORBIDDEN,
                Some("WYRD_PERMISSION_403_DENIED_RBAC")
            ),
            "{name}: {problem}"
        );
        assert_eq!(
            (status_read, &refused["code"]),
            (status, &problem["code"]),
            "{name}"
        );
        assert_eq!(
            decisions(&server, "verification.execution.details.read", principal).await,
            denied,
            "{name}"
        );
    }

    let other: DataTenantId = server.seed_tenant("vr-other").await.expect("tenant seeds");
    let foreign = server
        .bootstrap_service_in_tenant(other, "vr-other-admin", &["admin"])
        .await
        .expect("foreign admin bootstraps");
    let foreign_jwt = server
        .exchange_api_key(foreign.api_key().expect("foreign admin has an API key"))
        .await
        .expect("rootless exchange succeeds");
    let foreign_uri = uri.replacen("/test-tenant-1/", "/vr-other/", 1);
    let (status, problem) = get(&server, &foreign_jwt, &foreign_uri).await;
    assert_eq!(
        (status, problem["code"].as_str()),
        (
            StatusCode::NOT_FOUND,
            Some("WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND")
        ),
        "{problem}"
    );
    server.shutdown().await.expect("test server shuts down");
}

/// A `direct` server judges synchronous `verify` over HTTP and MCP and
/// refuses queued work: enqueue and cancel on both surfaces and the GitHub
/// webhook answer `WYRD_VERIFICATION_421_WRONG_TARGET` before authorization,
/// so the refused calls leave no execution and no audited decision, and the
/// server never composes the queued runtime that would claim executions.
///
/// # Panics
/// Panics when the server or seeding fails, direct work is not judged, or any
/// queued call is not refused without side effects.
#[tokio::test(flavor = "multi_thread")]
async fn direct_target_runs_only_direct_work() {
    let server = WyrdTestServer::builder()
        .with_bifrost_target_for_test(wyrd_server_foundation::ServerTarget::Direct)
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("direct server starts");
    assert!(
        !server.state().verification.health.is_composed(),
        "a direct server never claims queued executions"
    );
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "vt-direct", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));

    let (status, judged) = execute(&server, &jwt, body.to_string()).await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    assert_eq!(judged["outcome"]["verdict"], "passed", "{judged}");
    let answer = mcp_call(&server, &jwt, "verification.execute", &body).await;
    assert_eq!(
        answer["result"]["structuredContent"]["outcome"]["verdict"], "passed",
        "{answer}"
    );

    assert_wrong_target_http("direct", &enqueue(&server, &jwt, &body, None).await);
    assert_wrong_target_mcp(
        "direct",
        &mcp_call(&server, &jwt, "verification.enqueue", &body).await,
    );
    let unknown = Uuid::now_v7();
    assert_wrong_target_http(
        "direct",
        &post(
            &server,
            &jwt,
            &format!("/v1/tenants/test-tenant-1/verification/executions/{unknown}/cancel"),
            "{}".to_owned(),
            None,
        )
        .await,
    );
    assert_wrong_target_mcp(
        "direct",
        &mcp_call(
            &server,
            &jwt,
            "verification.cancel",
            &json!({"execution_id": unknown}),
        )
        .await,
    );
    let webhook = server
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/integrations/github/webhook")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("webhook request builds"),
        )
        .await
        .expect("webhook responds");
    assert_wrong_target_http("direct", &decoded(webhook).await);

    assert_eq!(fixture.queued().await, 0, "no refused call queued work");
    assert_eq!(
        decisions(&server, "verification.enqueue", caller).await,
        Vec::<(String, String)>::new(),
        "refusal precedes authorization"
    );
    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        vec![run_decision("allowed"); 2]
    );
    server.shutdown().await.expect("direct server shuts down");
}

/// `bifrost-ingest` and `bifrost-query` serve public listeners but no
/// Verifier work: `verify`, enqueue and cancel on HTTP and MCP, and the
/// GitHub webhook, all answer `WYRD_VERIFICATION_421_WRONG_TARGET` before
/// authorization, leaving no execution and, on `bifrost-query`, which can
/// read the audit log, no audited decision. `bifrost-maintenance` binds no public listener, so it has nothing to
/// refuse.
///
/// # Panics
/// Panics when a server or seeding fails, or any Verifier call is not
/// refused without side effects.
#[tokio::test(flavor = "multi_thread")]
async fn bifrost_targets_refuse_all_verifier_work() {
    for target in [
        wyrd_server_foundation::ServerTarget::BifrostIngest,
        wyrd_server_foundation::ServerTarget::BifrostQuery,
    ] {
        let name = target.name();
        let server = WyrdTestServer::builder()
            .with_bifrost_target_for_test(target)
            .with_verification_runtime_for_test()
            .start_bound()
            .await
            .expect("Bifrost server starts");
        assert!(
            !server.state().verification.health.is_composed(),
            "{name} never claims queued executions"
        );
        let seed = server
            .verification_fixture()
            .await
            .expect("verification fixture provisions");
        let (caller, jwt) = user(&server, &format!("vt-{name}"), &["editor"]).await;
        // The refusal precedes any Card lookup, so no Card need exist.
        let body = json!({
            "verifier_card_uid": Uuid::now_v7(),
            "card_uid": Uuid::now_v7(),
            "inputs": { "answer": { "kind": "json", "value": 1 } }
        });
        let unknown = Uuid::now_v7();
        let cancel = format!("/v1/tenants/test-tenant-1/verification/executions/{unknown}/cancel");

        assert_wrong_target_http(name, &execute(&server, &jwt, body.to_string()).await);
        assert_wrong_target_http(name, &enqueue(&server, &jwt, &body, None).await);
        assert_wrong_target_http(
            name,
            &post(&server, &jwt, &cancel, "{}".to_owned(), None).await,
        );
        for (tool, arguments) in [
            ("verification.execute", body.clone()),
            ("verification.enqueue", body.clone()),
            ("verification.cancel", json!({"execution_id": unknown})),
        ] {
            assert_wrong_target_mcp(name, &mcp_call(&server, &jwt, tool, &arguments).await);
        }
        let webhook = server
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/integrations/github/webhook")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .expect("webhook request builds"),
            )
            .await
            .expect("webhook responds");
        assert_wrong_target_http(name, &decoded(webhook).await);

        assert!(
            seed.executions().await.expect("executions read").is_empty(),
            "{name}: no refused call ran or queued"
        );
        // Audit reads need Oracle, which `bifrost-ingest` does not run.
        let audited: &[&str] = if target == wyrd_server_foundation::ServerTarget::BifrostQuery {
            &["verification.execute", "verification.enqueue"]
        } else {
            &[]
        };
        for operation in audited {
            assert_eq!(
                decisions(&server, operation, caller).await,
                Vec::<(String, String)>::new(),
                "{name}: refusal precedes authorization for {operation}"
            );
        }
        server.shutdown().await.expect("Bifrost server shuts down");
    }
}

/// A `worker` server admits and runs queued work over HTTP and MCP and
/// refuses synchronous `verify` on both surfaces with
/// `WYRD_VERIFICATION_421_WRONG_TARGET` before authorization, leaving no
/// execution and no audited decision.
///
/// # Panics
/// Panics when the server or seeding fails, a direct call is not refused
/// without side effects, or enqueued work does not complete.
#[tokio::test(flavor = "multi_thread")]
async fn worker_target_runs_only_queued_work() {
    let server = WyrdTestServer::builder()
        .with_bifrost_target_for_test(wyrd_server_foundation::ServerTarget::Worker)
        .with_verification_runtime_for_test()
        .start_bound()
        .await
        .expect("worker server starts");
    assert!(server.state().verification.health.is_composed());
    let fixture = Fixture::seed(&server).await;
    let (caller, jwt) = user(&server, "vt-worker", &["editor"]).await;
    let body = fixture.request(&fixture.assertion, json!(1));

    assert_wrong_target_http("worker", &execute(&server, &jwt, body.to_string()).await);
    assert_wrong_target_mcp(
        "worker",
        &mcp_call(&server, &jwt, "verification.execute", &body).await,
    );
    assert_eq!(fixture.queued().await, 0, "no refused call ran or queued");
    assert_eq!(
        decisions(&server, "verification.execute", caller).await,
        Vec::<(String, String)>::new(),
        "refusal precedes authorization"
    );

    let (status, accepted) = enqueue(&server, &jwt, &body, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let answer = mcp_call(&server, &jwt, "verification.enqueue", &body).await;
    let via_mcp = execution_id(&answer["result"]["structuredContent"]);
    for execution in [execution_id(&accepted), via_mcp] {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let state = visible_execution(&server, &jwt, execution).await;
            if state["status"] == "completed" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the worker never completed {execution}: {state}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    server.shutdown().await.expect("worker server shuts down");
}

/// Downloading a declared file input returns the exact stored bytes under
/// `executions:read` on the execution's trusted parent, hides executions whose
/// parent is outside the caller's grant, refuses callers without
/// `executions:read`, and rejects missing or non-file slots with stable codes.
///
/// # Panics
/// Panics when the test server fails to start, an upload or execution fails,
/// or any download status, header, body, or error code expectation fails.
#[tokio::test(flavor = "current_thread")]
async fn input_file_downloads_enforce_parent_authority_and_return_exact_bytes() {
    let server = WyrdTestServer::start_in_process()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let document = fixture
        .seed
        .verifier("vf-input-dl-doc", &document_answer_is_one())
        .await
        .expect("document Verifier registers");
    let (_, editor) = user(&server, "vf-input-dl-editor", &["editor"]).await;

    // Upload the evidence file and execute a direct verification referencing it.
    let (status, planned) = plan_file(&server, &editor, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{planned}");
    let upload_id = planned_upload(&planned);
    let (status, stored) =
        put_local(&server, FIXTURE_TENANT_SLUG, &editor, &upload_id, DOCUMENT).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (status, completed) = upload_op(
        &server,
        FIXTURE_TENANT_SLUG,
        &editor,
        &upload_id,
        "complete",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{completed}");

    let (status, judged) = execute(
        &server,
        &editor,
        document_request(&fixture, &document, DOCUMENT),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{judged}");
    let doc_exec_id = execution_id(&judged);
    // Wait until Bifrost visibility catches up on the direct execution.
    let _ = visible_execution(&server, &editor, doc_exec_id).await;

    // Also run a JSON-only execution to verify non-file slots are rejected.
    let (status, json_judged) = execute(
        &server,
        &editor,
        fixture.request(&fixture.assertion, json!(1)).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json_judged}");
    let json_exec_id = execution_id(&json_judged);
    let _ = visible_execution(&server, &editor, json_exec_id).await;

    for (role, permission) in [
        ("id_executions", Permission::executions_read_any()),
        ("id_cards", Permission::card_read()),
        ("id_operators", Permission::destinations_invoke()),
    ] {
        server
            .seed_role(role, &[permission])
            .await
            .expect("role seeds");
    }
    let (exact_id, exact) = user(&server, "id-exact", &[]).await;
    bind_at(
        &server,
        &as_user(exact_id, &exact),
        "id_executions",
        &fixture.service,
    )
    .await;
    let (elsewhere_id, elsewhere) = user(&server, "id-elsewhere", &[]).await;
    bind_at(
        &server,
        &as_user(elsewhere_id, &elsewhere),
        "id_executions",
        &document,
    )
    .await;
    let (cards_id, cards) = user(&server, "id-cards", &[]).await;
    bind_at(&server, &as_user(cards_id, &cards), "id_cards", &document).await;
    let (_, operators_only) = user(&server, "id-operators", &["id_operators"]).await;

    let root = format!("/v1/tenants/{}", server.pg_fixture().tenant_slug());
    let url = format!("{root}/verification/executions/{doc_exec_id}/inputs/doc/download");

    // 1. Authorized parent reader receives exact bytes and headers.
    let response = server
        .oneshot_authenticated(
            &exact,
            Request::builder()
                .method(Method::GET)
                .uri(&url)
                .header(header::ACCEPT, "text/html")
                .body(Body::empty())
                .expect("download request builds"),
        )
        .await
        .expect("download request responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers().get(axum::http::header::CONTENT_TYPE),
        Some(&axum::http::HeaderValue::from_static(
            "application/octet-stream"
        ))
    );
    assert_eq!(
        response.headers().get(axum::http::header::CONTENT_LENGTH),
        Some(
            &axum::http::HeaderValue::from_str(&DOCUMENT.len().to_string())
                .expect("content-length header")
        )
    );
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("download body reads");
    assert_eq!(bytes.as_ref(), DOCUMENT);

    // 2. A wrong-parent reader sees 404 (hidden); callers without executions:read,
    // Card readers of the parent included, see 403.
    for (refused, expected, code) in [
        (
            &elsewhere,
            StatusCode::NOT_FOUND,
            "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND",
        ),
        (
            &cards,
            StatusCode::FORBIDDEN,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        ),
        (
            &operators_only,
            StatusCode::FORBIDDEN,
            "WYRD_PERMISSION_403_DENIED_RBAC",
        ),
    ] {
        let response = read_response(&server, refused, &url).await;
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/problem+json"
        );
        let (status, problem) = decoded(response).await;
        assert_eq!(status, expected, "{problem}");
        assert_eq!(problem["code"], code);
    }

    // 3. Missing slot and non-file (JSON) slot both return 400 validation.
    let (status, problem) = get(
        &server,
        &exact,
        &format!("{root}/verification/executions/{doc_exec_id}/inputs/missing/download"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");

    let (status, problem) = get(
        &server,
        &exact,
        &format!("{root}/verification/executions/{json_exec_id}/inputs/answer/download"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");

    // 4. Unknown execution ID returns 404.
    let unknown = ExecutionId::new(Uuid::now_v7()).expect("uuid7");
    let (status, problem) = get(
        &server,
        &exact,
        &format!("{root}/verification/executions/{unknown}/inputs/document/download"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{problem}");
    assert_eq!(problem["code"], "WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND");

    server.shutdown().await.expect("test server shuts down");
}
