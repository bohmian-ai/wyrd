//! Pending `group_end` groups of a registered binding, scheduled by
//! Scribe-acknowledged source activity and handed off through the real
//! [`VerificationScheduler`] group pass, [`GroupPoller`] and queue on a bound
//! server.
//!
//! The verification runtime stays off, so no background pass consumes an
//! armed query fault or a pending group and no runner claims an execution;
//! each test runs passes itself. Time elapses only on PostgreSQL's clock: a
//! test brings pending groups due by moving their due time to PostgreSQL's
//! statement time instead of waiting out the binding's `after`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use secrecy::SecretString;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::cards::Cards;
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_loader::{DeclarationInput, build_declaration_input, load};
use wyrd_runtime::principal::PrincipalId;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_outbox::ResultPayload;
use wyrd_server_outbox::scribe_outbox::ScribeWrite;
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::drift::DriftEngine;
use wyrd_server_verification::groups::GroupPoller;
use wyrd_server_verification::inputs::InputResolver;
use wyrd_server_verification::results::{ResultPayloadBuilder, ResultRun};
use wyrd_server_verification::scheduler::{GroupHandoff, VerificationScheduler};
use wyrd_server_verification::{RuntimeLimits, VerificationRuntime};
use wyrd_spec::card::verifier::Check;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, GroupId, SlotName};
use wyrd_spec::registry::DeclarationReceipt;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, InputDeclaration, VerificationResult,
};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::service_accounts::system_principal_id;
use wyrd_sql::queries::verifier_executions::{
    ClaimedExecution, EnqueueOutcome, ExecutionInput, GroupActivity, Prepared, ScheduleOutcome,
    ScheduleTick, VerifierExecutionQueue,
};
use wyrd_testing::verification::VerificationFixture;
use wyrd_testing::{Bootstrap, WyrdTestServer};

mod selected;

/// How long an accepted enqueue may take to become readable.
const VISIBLE: Duration = Duration::from_secs(30);

/// The group window every test runs under: longer than any test, so only
/// [`Support::make_due`] brings a group due.
const HELD: &str = "1h";

/// How long a test claim leases an execution; no runner competes for it.
const LEASE: chrono::TimeDelta = chrono::TimeDelta::minutes(10);

/// One bound server with the support Service registered and credentialed.
pub(crate) struct Support {
    /// The bound server, verification runtime off.
    pub(crate) server: WyrdTestServer,
    /// Tenant admin token that registered the Service and reads executions.
    admin: String,
    /// The Service's access token, which also records its activity.
    service: String,
    /// The support Service, owner of every turn.
    pub(crate) owner: CardUid,
    /// The Agent each turn judges.
    pub(crate) agent: CardUid,
    /// The per-turn source Verifier.
    turn_check: CardUid,
}

impl Support {
    /// Boot a bound server and install the support Service on it, as
    /// [`Self::install`] does.
    ///
    /// # Panics
    /// Panics when the server does not start or [`Self::install`] fails.
    pub(crate) async fn start() -> Self {
        let server = WyrdTestServer::builder()
            .start_bound()
            .await
            .expect("bound server starts");
        Self::install(server).await
    }

    /// Register the support Service fixture on `server`, and credential and
    /// activate the Service.
    ///
    /// The fixture's group window is lengthened to [`HELD`] so a group comes
    /// due only through [`Self::make_due`], never by elapsed wall time.
    ///
    /// # Panics
    /// Panics when registration, the credential exchange, or the window
    /// update fails.
    async fn install(server: WyrdTestServer) -> Self {
        let Bootstrap::User { jwt: admin, .. } = server
            .bootstrap_user("group-admin", &["admin"])
            .await
            .expect("admin bootstraps")
        else {
            panic!("user bootstrap returned a machine principal");
        };
        let (receipt, service) = declare(&server, &admin, "verify_in_real_time/support.yaml").await;
        let uid = |name: &str| {
            receipt
                .outcomes
                .iter()
                .find(|outcome| outcome.card_ref.name.as_str() == name)
                .and_then(|outcome| outcome.card_ref.uid.clone())
                .expect("the receipt names the Card")
        };
        hold_groups(&server).await;
        Self {
            owner: uid("support"),
            agent: uid("assistant-agent"),
            turn_check: uid("turn-check"),
            server,
            admin,
            service,
        }
    }

    /// Enqueue one turn of `group` answering `answer` as the Service,
    /// optionally under an Idempotency-Key, and wait until it is readable.
    ///
    /// # Panics
    /// Panics when the enqueue is not accepted or never becomes readable.
    pub(crate) async fn turn(&self, group: &str, answer: &str, key: Option<&str>) -> ExecutionId {
        let body = json!({
            "verifier_card_uid": self.turn_check,
            "card_uid": self.agent,
            "group_id": group,
            "inputs": {"turn": {"kind": "json", "value": {"answer": answer}}},
        });
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/v1/tenants/test-tenant-1/verification/enqueue")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let (status, accepted) = self
            .send(
                &self.service,
                request.body(Body::from(body.to_string())).expect("builds"),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let execution: ExecutionId =
            serde_json::from_value(accepted["execution_id"].clone()).expect("an execution ID");
        self.execution(execution).await;
        execution
    }

    /// Read `execution` as the admin once the queue writer has accepted it.
    ///
    /// # Panics
    /// Panics when it is not readable within [`VISIBLE`] or a read answers
    /// anything but OK or not found.
    async fn execution(&self, execution: ExecutionId) -> Value {
        let deadline = tokio::time::Instant::now() + VISIBLE;
        loop {
            let (status, body) = self
                .send(
                    &self.admin,
                    Request::builder()
                        .uri(format!(
                            "/v1/tenants/test-tenant-1/verification/executions/{execution}"
                        ))
                        .body(Body::empty())
                        .expect("builds"),
                )
                .await;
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

    /// Send `request` as `jwt` and decode the JSON answer.
    ///
    /// # Panics
    /// Panics when the route does not respond or the body is not JSON.
    async fn send(&self, jwt: &str, request: Request<Body>) -> (StatusCode, Value) {
        let response = self
            .server
            .oneshot_authenticated(jwt, request)
            .await
            .expect("route responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body reads");
        (
            status,
            serde_json::from_slice(&bytes).expect("body is JSON"),
        )
    }

    /// A scheduler over the server's Postgres and the real [`GroupPoller`],
    /// sharing `capacity` as the runtime's execution capacity.
    pub(crate) fn scheduler(&self, capacity: &Arc<Semaphore>) -> VerificationScheduler {
        let state = self.server.state();
        VerificationScheduler::new(
            state.postgres.wyrd().clone(),
            self.server.operator_pool(),
            VerifierExecutionQueue::default(),
            BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
            DriftEngine::new(state.verification_state().clone(), Duration::from_secs(30)),
            Arc::clone(&state.tenant_policies),
            Duration::from_secs(1),
        )
        .with_groups(
            GroupPoller::new(state.verification_state().clone(), Duration::from_secs(30)),
            Arc::clone(capacity),
        )
    }

    /// A scheduler like [`Self::scheduler`] resolving owner authority through
    /// `authority` instead of the server's tenant issuer.
    fn scheduler_with(
        &self,
        capacity: &Arc<Semaphore>,
        authority: BackgroundAuthority,
    ) -> VerificationScheduler {
        let state = self.server.state();
        VerificationScheduler::new(
            state.postgres.wyrd().clone(),
            self.server.operator_pool(),
            VerifierExecutionQueue::default(),
            authority,
            DriftEngine::new(state.verification_state().clone(), Duration::from_secs(30)),
            Arc::clone(&state.tenant_policies),
            Duration::from_secs(1),
        )
        .with_groups(
            GroupPoller::new(state.verification_state().clone(), Duration::from_secs(30)),
            Arc::clone(capacity),
        )
    }

    /// Run one tenant statement as the admin's tenant transaction and commit.
    ///
    /// # Panics
    /// Panics when the statement or commit fails.
    pub(crate) async fn exec(&self, sql: &'static str) {
        let mut conn = self.conn().await;
        sqlx::query(sql)
            .execute(&mut **conn.transaction())
            .await
            .expect("the statement applies");
        conn.commit().await.expect("the statement commits");
    }

    /// The errored group executions of `group` with their error codes, and
    /// whether each asserts no authority, snapshot, or result.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn errored(&self, group: &str) -> Vec<(String, bool)> {
        let mut conn = self.conn().await;
        sqlx::query_as(
            "SELECT error ->> 'code',
                    authority IS NULL AND group_snapshot_sha256 IS NULL AND result_id IS NULL
               FROM wyrd.verifier_executions
              WHERE origin = 'group' AND group_id = $1 AND status = 'errored'
              ORDER BY created_at",
        )
        .bind(group)
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("errored executions read")
    }

    /// The due time of `group`'s pending row, if one exists.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn pending(&self, group: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let mut conn = self.conn().await;
        sqlx::query_scalar("SELECT due_at FROM wyrd.verification_group_pending WHERE group_id = $1")
            .bind(group)
            .fetch_optional(&mut **conn.transaction())
            .await
            .expect("the pending row reads")
    }

    /// Every pending row of `group`: its binding, activity generation and due
    /// time.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn generations(&self, group: &str) -> Vec<(Uuid, Uuid, chrono::DateTime<chrono::Utc>)> {
        let mut conn = self.conn().await;
        sqlx::query_as(
            "SELECT binding_id, generation, due_at
               FROM wyrd.verification_group_pending WHERE group_id = $1",
        )
        .bind(group)
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("the pending generations read")
    }

    /// Bring every pending group due on PostgreSQL's clock.
    ///
    /// # Panics
    /// Panics when the update fails.
    pub(crate) async fn make_due(&self) {
        let mut conn = self.conn().await;
        sqlx::query("UPDATE wyrd.verification_group_pending SET due_at = statement_timestamp()")
            .execute(&mut **conn.transaction())
            .await
            .expect("pending groups come due");
        conn.commit().await.expect("the due times commit");
    }

    /// The acknowledged activity of one `turn-check` source item in `group`,
    /// as the Scribe writer records it.
    ///
    /// C13 uses it to drive the pending-row upsert directly beside a held
    /// handoff, with the support fixture's owner, agent and `turn-check`
    /// identities.
    ///
    /// # Panics
    /// Panics when `group` is not a valid [`GroupId`].
    fn activity(&self, group: &str) -> GroupActivity {
        GroupActivity {
            owner_card_uid: self.owner.clone(),
            card_uid: self.agent.clone(),
            verifier_card_uid: self.turn_check.clone(),
            group_id: GroupId::new(group).expect("a valid group"),
        }
    }

    /// A transaction on the tenant's Postgres schema.
    ///
    /// # Panics
    /// Panics when the connection does not open.
    async fn conn(&self) -> TenantConn<'_> {
        self.server
            .tenant_conn_for(self.server.data_tenant_id())
            .await
            .expect("tenant connection opens")
    }

    /// Claim the earliest claimable execution, committed so it stays leased.
    ///
    /// # Panics
    /// Panics when the claim fails or nothing is claimable.
    async fn claim(&self) -> ClaimedExecution {
        let mut conn = self.conn().await;
        let claimed = VerifierExecutionQueue::default()
            .claim(&mut conn, LEASE, LEASE, 1)
            .await
            .expect("claim runs")
            .pop()
            .expect("an execution is claimable");
        conn.commit().await.expect("the claim commits");
        claimed
    }

    /// Claim executions until the group execution `outcome` created is
    /// leased, leaving the source executions claimed before it leased too.
    ///
    /// # Panics
    /// Panics when `outcome` created nothing or the queue runs out first.
    async fn claim_group(&self, outcome: &GroupHandoff) -> ClaimedExecution {
        let GroupHandoff::Enqueued(execution) = outcome else {
            panic!("the pass did not create a group execution: {outcome:?}");
        };
        loop {
            let claimed = self.claim().await;
            if claimed.lease.execution_id == *execution {
                return claimed;
            }
        }
    }

    /// Judge one ungrouped turn answering `answer` directly and return its
    /// result.
    ///
    /// # Panics
    /// Panics when the execution is not answered OK.
    async fn execute(&self, answer: &str) -> VerificationResult {
        let body = json!({
            "verifier_card_uid": self.turn_check,
            "card_uid": self.agent,
            "inputs": {"turn": {"kind": "json", "value": {"answer": answer}}},
        });
        let (status, result) = self
            .send(
                &self.service,
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/tenants/test-tenant-1/verification/execute")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("builds"),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        serde_json::from_value(result).expect("a verification result")
    }

    /// The value list the claimed group execution `claimed` resolves for
    /// `slot` from its selector record, read as the runner reads it.
    ///
    /// # Panics
    /// Panics when `claimed` is no group execution, its records are not
    /// visible, or it lacks the slot.
    async fn values(&self, claimed: &ClaimedExecution, slot: &str) -> Value {
        assert!(
            matches!(claimed.input, ExecutionInput::Grouped),
            "{:?}",
            claimed.input
        );
        let state = self.server.state();
        let tenant = self.server.data_tenant_id();
        let mut conn = self.conn().await;
        let system = system_principal_id(&mut conn)
            .await
            .expect("SYSTEM reads")
            .map(PrincipalId::new);
        drop(conn);
        let tables = ["execution_inputs", "execution_outputs"]
            .map(|name| TableRef::new(BifrostNamespace::Verification, name));
        let read =
            SystemReadAuthority::resolve(&state.bifrost, &state.postgres, tenant, system, &tables)
                .await
                .expect("SYSTEM read authority resolves")
                .serving(&claimed.authority);
        let query = AuthorizedQueryRunner::new(
            Arc::clone(&state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        let records = InputResolver::new(&query, None);
        let row = records
            .record(claimed.lease.execution_id)
            .await
            .expect("the record reads")
            .expect("the selector record is visible");
        let evidence = records
            .evidence(&row)
            .await
            .expect("evidence reads")
            .expect("every selected record is visible");
        let Some(InputDeclaration::Json { value }) =
            evidence.get(&SlotName::new(slot).expect("a valid slot"))
        else {
            panic!("no {slot} list: {evidence:?}");
        };
        value.clone()
    }

    /// Run the real verification runtime until the group execution `outcome`
    /// created completes, and prove Bifrost retains exactly one result for it,
    /// the one its status read serves.
    ///
    /// # Panics
    /// Panics when `outcome` created nothing, the runtime does not compose or
    /// drain, the execution does not complete within [`VISIBLE`], or it
    /// retains any other number of results.
    async fn retains_one_result(&self, outcome: &GroupHandoff) {
        let GroupHandoff::Enqueued(execution) = outcome else {
            panic!("the pass did not create a group execution: {outcome:?}");
        };
        let runtime = VerificationRuntime::builder(self.server.state().verification_state())
            .limits(RuntimeLimits {
                poll_interval: Duration::from_millis(50),
                ..RuntimeLimits::default()
            })
            .build()
            .expect("the runtime composes");
        let stop = CancellationToken::new();
        let running = tokio::spawn(runtime.run(stop.clone()));
        let deadline = tokio::time::Instant::now() + VISIBLE;
        let read = loop {
            self.server.flush_bifrost().await.expect("Bifrost flushes");
            let read = self.execution(*execution).await;
            if read["status"] == "completed" && !read["result"].is_null() {
                break read;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the group execution never completed: {read}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        stop.cancel();
        running.await.expect("the runtime drains");
        self.server.flush_bifrost().await.expect("Bifrost flushes");
        let retained = self
            .server
            .retained_records(
                self.server.data_tenant_id(),
                format!(
                    "SELECT CAST(result_id AS VARCHAR) FROM bifrost.verification.results \
                      WHERE CAST(execution_id AS VARCHAR) = '{execution}'"
                ),
            )
            .await
            .expect("retained results read");
        assert_eq!(
            retained,
            [[read["result_id"].as_str().map(str::to_owned)]],
            "one group execution retains one result: {read}"
        );
    }

    /// The group snapshot of the group execution `outcome` created, read
    /// once its selector record, staged after the handoff commits, is
    /// published.
    ///
    /// # Panics
    /// Panics when `outcome` created nothing, Bifrost does not flush, or the
    /// execution has no group.
    async fn snapshot(&self, outcome: &GroupHandoff) -> Value {
        let GroupHandoff::Enqueued(execution) = outcome else {
            panic!("the poll did not create a group execution: {outcome:?}");
        };
        self.server.flush_bifrost().await.expect("Bifrost flushes");
        let execution = self.execution(*execution).await;
        execution["group"].clone()
    }
}

/// Lengthen the window of every group binding on `server` to [`HELD`].
///
/// # Panics
/// Panics when the update fails or no Service binds a group.
async fn hold_groups(server: &WyrdTestServer) {
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let held = sqlx::query(
        "UPDATE wyrd.verification_bindings
            SET group_end = jsonb_set(group_end, '{after}', to_jsonb($1::text))
          WHERE activation = 'group_end'",
    )
    .bind(HELD)
    .execute(&mut **conn.transaction())
    .await
    .expect("the group window lengthens");
    assert!(held.rows_affected() > 0, "the fixture binds a group window");
    conn.commit().await.expect("the group window commits");
}

/// Declare the Service fixture at `fixture` under `fixtures/cards/` as
/// `admin`, credential its family runtime account as an editor, and exchange
/// its API key rooted at the declared Service, which records the Service's
/// activity.
///
/// Returns the declaration receipt and the Service's access token.
///
/// # Panics
/// Panics when loading, declaration, or the credential exchange fails.
async fn declare(
    server: &WyrdTestServer,
    admin: &str,
    fixture: &str,
) -> (DeclarationReceipt, String) {
    let receipt = register_card(server, admin, fixture).await;
    let token = credential(server, &receipt).await;
    (receipt, token)
}

/// Credential the family runtime account of the Service `receipt` declared as
/// an editor and return its access token, rooted at that Service.
///
/// # Panics
/// Panics when the credential exchange fails.
async fn credential(server: &WyrdTestServer, receipt: &DeclarationReceipt) -> String {
    let machine = server
        .credential_registered_service(&receipt.root, &["editor"])
        .await
        .expect("Service credentials");
    server
        .exchange_api_key_for_workload(
            machine.api_key().expect("machine has an API key"),
            receipt
                .root
                .uid
                .as_ref()
                .expect("the declared root has a UID"),
        )
        .await
        .expect("rooted exchange succeeds")
}

/// Register the Card fixture at `fixture` under `fixtures/cards/` as `admin`.
///
/// # Panics
/// Panics when loading or registration fails.
async fn register_card(server: &WyrdTestServer, admin: &str, fixture: &str) -> DeclarationReceipt {
    submit(server, admin, &loaded(fixture)).await
}

/// The Card fixture at `fixture` under `fixtures/cards/`, ready to declare.
///
/// # Panics
/// Panics when it does not load.
fn loaded(fixture: &str) -> DeclarationInput {
    let path = format!(
        "{}/../../../fixtures/cards/{fixture}",
        env!("CARGO_MANIFEST_DIR")
    );
    build_declaration_input(load(std::path::Path::new(&path)).expect("loads"))
        .expect("registration input builds")
}

/// Declare `input` as `admin`.
///
/// # Panics
/// Panics when registration fails.
async fn submit(
    server: &WyrdTestServer,
    admin: &str,
    input: &DeclarationInput,
) -> DeclarationReceipt {
    Cards::connect_with(&client(
        server.base_url().expect("bound server has a URL"),
        admin,
    ))
    .await
    .expect("handle connects")
    .declare(input)
    .await
    .expect("the Card declares")
}

/// Assemble the production HTTP client the registry saga runs over.
///
/// # Panics
/// Panics when the auth or transport layers cannot be constructed.
fn client(base_url: &str, jwt: &str) -> WyrdClient {
    let config = ClientConfig {
        http: HttpConfig {
            base_url: base_url.to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(jwt.to_owned())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    WyrdClient::from_parts(auth, transport, config.grpc)
}

/// The execution IDs a snapshot's `slot` lists.
fn listed(snapshot: &Value, slot: &str) -> Value {
    snapshot["sources"][slot]["execution_ids"].clone()
}

/// The Scribe write of `payload`, the result rows of the claimed source
/// execution `source`; staging it leaves `source` unsettled, and staging an
/// equal `payload` again replays the identical rows.
fn result(source: &ClaimedExecution, payload: ResultPayload) -> ScribeWrite {
    ScribeWrite::Result {
        payload,
        attribution: source.attribution,
        acked: std::sync::Mutex::new(None),
    }
}

/// The `turn-check` result rows of the claimed source execution `source`
/// in `group`, judging `outcome`.
///
/// # Panics
/// Panics when the rows do not build.
fn payload(
    source: &ClaimedExecution,
    group: &GroupId,
    outcome: &VerificationResult,
) -> ResultPayload {
    ResultPayloadBuilder::new(
        ResultRun {
            execution_id: source.lease.execution_id,
            run_id: None,
            verifier_version: &source.verifier_version,
            card_uid: &source.card_uid,
            subject: None,
            owner_card_uid: source.authority.owning_root(),
            group_id: Some(group),
            deployment_environment: None,
            binding_id: None,
            trigger: None,
            window: None,
        },
        &source.verifier_card_uid,
        chrono::DateTime::UNIX_EPOCH,
        chrono::DateTime::UNIX_EPOCH,
    )
    .build(&recorded(outcome))
    .expect("the result builds")
}

/// The recorded outcome of the compact `turn-check` result `result`: its
/// judgments beside the fixture's one assertion check.
///
/// # Panics
/// Panics when the fixture check does not decode.
fn recorded(result: &VerificationResult) -> ExecutedOutcome {
    let check: Check = serde_json::from_value(json!({
        "kind": "assert", "path": "inputs.turn.answer", "operator": "not_equals", "expected": ""
    }))
    .expect("the fixture check decodes");
    ExecutedOutcome {
        verdict: result.outcome.verdict,
        requirements: result
            .outcome
            .requirements
            .iter()
            .map(|requirement| ExecutedRequirement {
                result: requirement.clone(),
                check: check.clone(),
                provenance: None,
                tool_calls: Vec::new(),
            })
            .collect(),
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    }
}

/// Acknowledged evidence, not historical metadata, makes a group due: a
/// visible but unsettled result and an input-only turn form one snapshot
/// after expiration, a physically replayed result pins the same snapshot, a
/// refused read leaves the group pending with no partial snapshot, and the
/// next acknowledged turn reaches a later snapshot while the earlier one
/// stays immutable.
///
/// # Panics
/// Panics when setup fails or a pass hands off other snapshots.
#[tokio::test]
async fn available_rows_form_expiring_group_snapshots() {
    let support = Support::start().await;
    let group = GroupId::new("visible").expect("a valid group");
    let first = support.turn("visible", "yes", None).await;
    let source = support.claim().await;
    assert_eq!(source.lease.execution_id, first);
    let judged = support.execute("yes").await;
    let staged = payload(&source, &group, &judged);
    let state = support.server.state();
    state.bifrost.scribe_outbox().stage(
        support.server.data_tenant_id(),
        result(&source, staged.clone()),
    );
    let second = support.turn("visible", "later", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let capacity = Arc::new(Semaphore::new(4));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();

    assert!(
        support.pending("visible").await.is_some(),
        "ACKs schedule the group"
    );
    let early = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        early.is_empty(),
        "nothing hands off before expiration: {early:?}"
    );

    support.make_due().await;
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert_eq!(handed.len(), 1, "{handed:?}");
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the staged snapshot is acknowledged and admitted");
    assert!(
        support.pending("visible").await.is_none(),
        "the handoff consumes it"
    );
    let snapshot = support.snapshot(&handed[0]).await;
    assert_eq!(
        listed(&snapshot, "turns"),
        json!([first, second]),
        "{snapshot}"
    );
    assert_eq!(
        listed(&snapshot, "answered"),
        json!([first, second]),
        "{snapshot}"
    );
    let judging = support.claim_group(&handed[0]).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    assert_eq!(
        support.values(&judging, "answered").await,
        json!(["passed", null])
    );
    assert_eq!(
        support.values(&judging, "turns").await,
        json!([{"answer": "yes"}, {"answer": "later"}])
    );

    state
        .bifrost
        .scribe_outbox()
        .stage(support.server.data_tenant_id(), result(&source, staged));
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    support.make_due().await;
    let replayed = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        matches!(replayed.as_slice(), [GroupHandoff::AlreadyEnqueued(execution)]
            if GroupHandoff::Enqueued(*execution) == handed[0]),
        "a replayed row pins the same snapshot: {replayed:?}"
    );

    let third = support.turn("visible", "last", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    support.make_due().await;
    support.server.fail_next_query_after_batch();
    let refused = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        refused.is_empty(),
        "a refused read hands off nothing: {refused:?}"
    );
    assert!(
        support.pending("visible").await.is_some(),
        "the group stays pending"
    );

    let later = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert_eq!(later.len(), 1, "{later:?}");
    let next = support.snapshot(&later[0]).await;
    assert_eq!(
        listed(&next, "turns"),
        json!([first, second, third]),
        "{next}"
    );
    assert_eq!(
        support.snapshot(&handed[0]).await,
        snapshot,
        "snapshots are immutable"
    );
}

/// A snapshot whose read shows a source result without that execution's
/// input caught rows mid-publication: it pins nothing and the group stays
/// pending, retried on later passes. Still incomplete more than five minutes
/// past its due time, it records one terminal errored execution with
/// `WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` naming the execution whose
/// input never appeared, and consumes the group.
///
/// # Panics
/// Panics when setup fails or a pass hands off anything but the expected
/// retry or error.
#[tokio::test]
async fn incomplete_snapshots_retry_then_error() {
    let support = Support::start().await;
    let group = GroupId::new("partial").expect("a valid group");
    support.turn("partial", "yes", None).await;
    let source = support.claim().await;
    let judged = support.execute("yes").await;
    let orphan = ExecutionId::new_v7();
    let payload = ResultPayloadBuilder::new(
        ResultRun {
            execution_id: orphan,
            run_id: None,
            verifier_version: &source.verifier_version,
            card_uid: &source.card_uid,
            subject: None,
            owner_card_uid: source.authority.owning_root(),
            group_id: Some(&group),
            deployment_environment: None,
            binding_id: None,
            trigger: None,
            window: None,
        },
        &source.verifier_card_uid,
        chrono::DateTime::UNIX_EPOCH,
        chrono::DateTime::UNIX_EPOCH,
    )
    .build(&recorded(&judged))
    .expect("the result builds");
    let state = support.server.state();
    state
        .bifrost
        .scribe_outbox()
        .stage(support.server.data_tenant_id(), result(&source, payload));
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let capacity = Arc::new(Semaphore::new(4));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();

    support.make_due().await;
    let retried = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        retried.is_empty(),
        "an incomplete read pins nothing: {retried:?}"
    );
    assert!(
        support.pending("partial").await.is_some(),
        "it stays pending"
    );
    assert!(
        support.errored("partial").await.is_empty(),
        "nothing errors yet"
    );

    let expired = support
        .scheduler(&capacity)
        .with_overdue_groups()
        .group_pass(&stop)
        .await
        .expect("the pass runs");
    let [GroupHandoff::Errored(errored)] = expired.as_slice() else {
        panic!("an expired incomplete group records one error: {expired:?}");
    };
    assert!(support.pending("partial").await.is_none(), "it is consumed");
    assert_eq!(
        support.errored("partial").await,
        [("WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE".to_owned(), true)]
    );
    let readback = support.execution(*errored).await;
    assert!(
        readback["error"].to_string().contains(&orphan.to_string()),
        "the error names the execution missing its input: {readback}"
    );
}

/// Pending groups debounce on acknowledged activity and stop after handoff:
/// a later ACK moves the one due time; a full capacity pool and a pass with
/// nothing due issue no Bifrost read, which a query fault armed before them
/// and consumed only by the next real read observes; a handoff consumes the
/// row, and the running group execution it creates retains exactly one result
/// whose identity the execution reads back; two claimers never take one group; a source item Scribe
/// acknowledges while a handoff holds its group waits on that row lock and
/// leaves fresh pending work; a pass hands off at most 32 groups of a
/// tenant; the scheduler's own run schedules a real cron occurrence that
/// became due while its group read is stalled, and cancellation leaves the
/// group pending. Unconfigured authority keeps a group pending, while an
/// inactive or retired owner records exactly one terminal errored execution,
/// once, consuming the group — unless writing it fails, which rolls back and
/// keeps it pending. An owner stripped of its roles is still verified: the
/// snapshot reads as the tenant's internal read principal, never the owner.
///
/// # Panics
/// Panics when setup fails or the pending state differs.
#[tokio::test]
async fn pending_groups_debounce_and_stop_after_handoff() {
    let support = Support::start().await;
    support.turn("debounce", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let first_due = support
        .pending("debounce")
        .await
        .expect("the ACK schedules it");
    support.execute("ungrouped").await;
    support.turn("debounce", "two", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let moved = support
        .pending("debounce")
        .await
        .expect("still one pending row");
    assert!(moved > first_due, "{moved} moves past {first_due}");
    let mut conn = support.conn().await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_group_pending")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("pending rows count");
    assert_eq!(rows, 1, "ungrouped work schedules nothing");
    drop(conn);

    let capacity = Arc::new(Semaphore::new(1));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();
    support.make_due().await;
    let held = capacity.try_acquire().expect("the one permit");
    support.server.fail_next_query_after_batch();
    let starved = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(starved.is_empty(), "no permit, no claim: {starved:?}");
    assert!(support.pending("debounce").await.is_some());
    drop(held);
    let faulted = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        faulted.is_empty() && support.pending("debounce").await.is_some(),
        "the fault armed before the starved pass is still armed, so it read nothing: {faulted:?}"
    );
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert_eq!(handed.len(), 1, "{handed:?}");
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the staged snapshot is acknowledged and admitted");
    assert!(
        support.pending("debounce").await.is_none(),
        "the handoff consumes it"
    );
    support.retains_one_result(&handed[0]).await;
    support.turn("debounce", "three", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    assert!(
        support.pending("debounce").await.is_some(),
        "new activity reschedules"
    );
    support.server.fail_next_query_after_batch();
    let idle = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(idle.is_empty(), "nothing due, no handoff: {idle:?}");
    support.make_due().await;
    let faulted = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(
        faulted.is_empty() && support.pending("debounce").await.is_some(),
        "the fault armed before the idle pass is still armed, so it read nothing: {faulted:?}"
    );
    let queue = VerifierExecutionQueue::default();
    let mut claimer = support.conn().await;
    let due = queue
        .claim_due_group(&mut claimer, &[])
        .await
        .expect("claim runs")
        .expect("the group is due");
    let mut rival = support.conn().await;
    assert!(
        queue
            .claim_due_group(&mut rival, &[])
            .await
            .expect("claim runs")
            .is_none(),
        "a claimed group is skipped"
    );
    drop(rival);
    let state = support.server.state();
    let authority =
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox()))
            .resolve(
                &mut claimer,
                due.owner.expect("the Service has a principal"),
                &due.owner_card_uid,
            )
            .await
            .expect("authority resolves")
            .expect("the owner is accepted");
    let system = system_principal_id(&mut claimer)
        .await
        .expect("SYSTEM reads")
        .map(PrincipalId::new)
        .expect("the tenant has SYSTEM");
    let poller = GroupPoller::new(state.verification_state().clone(), Duration::from_secs(30));
    let assertion = support
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let ((), ()) = tokio::join!(
        async {
            support.turn("debounce", "four", None).await;
            support
                .server
                .flush_bifrost()
                .await
                .expect("the arrival is acknowledged");
        },
        async {
            let deadline = tokio::time::Instant::now() + VISIBLE;
            loop {
                let waiting: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                      WHERE pid <> pg_backend_pid() AND wait_event_type = 'Lock'
                        AND query LIKE '%INSERT INTO wyrd.verification_group_pending%'",
                )
                .fetch_one(&assertion)
                .await
                .expect("activity reads");
                if waiting > 0 {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the acknowledged arrival never waited on the held group"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let Prepared::Candidate((admission, _)) = poller
                .poll(&mut claimer, &queue, &due, &authority, system)
                .await
                .expect("the snapshot pins")
            else {
                panic!("the snapshot is a new candidate");
            };
            let outcome = queue
                .accept_grouped(&mut claimer, &admission)
                .await
                .expect("admits")
                .outcome;
            assert!(
                matches!(outcome, EnqueueOutcome::Enqueued(_)),
                "{outcome:?}"
            );
            claimer.commit().await.expect("the handoff commits");
        },
    );
    assert!(
        support.pending("debounce").await.is_some(),
        "an arrival acknowledged during a handoff leaves fresh pending work"
    );

    let mut conn = support.conn().await;
    let many: Vec<GroupActivity> = (0..33)
        .map(|index| support.activity(&format!("many-{index:02}")))
        .collect();
    queue
        .record_group_activity(&mut conn, &many)
        .await
        .expect("activity records");
    conn.commit().await.expect("activity commits");
    support.make_due().await;
    let wide = Arc::new(Semaphore::new(64));
    let batched = support.scheduler(&wide);
    let first_pass = batched.group_pass(&stop).await.expect("the pass runs");
    assert_eq!(first_pass.len(), 32, "one tenant pass hands off at most 32");
    let second_pass = batched.group_pass(&stop).await.expect("the pass runs");
    assert_eq!(second_pass.len(), 2, "the remainder: {second_pass:?}");

    register_card(
        &support.server,
        &support.admin,
        "observe_a_run/observed-model.yaml",
    )
    .await;
    let (observed, _) = declare(
        &support.server,
        &support.admin,
        "observe_a_run/observed-service.yaml",
    )
    .await;
    support.turn("blocked", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    support.make_due().await;
    support.server.stall_next_query_after_schema();
    let running = Arc::new(support.scheduler(&wide));
    let halt = CancellationToken::new();
    let run = tokio::spawn(Arc::clone(&running).run(halt.clone()));
    support
        .server
        .wait_query_schema_stall()
        .await
        .expect("the group read stalls");
    // ponytail: a daily occurrence due at today's UTC midnight is claimable
    // only 30s after it, so this run fails in the first 30s of a UTC day.
    support
        .exec(
            "UPDATE wyrd.verification_bindings
                SET next_run_at = date_trunc('day', statement_timestamp() AT TIME ZONE 'UTC')
                                  AT TIME ZONE 'UTC'
              WHERE activation = 'schedule'",
        )
        .await;
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let mut conn = support.conn().await;
        let scheduled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.verifier_executions
              WHERE origin = 'schedule' AND owner_card_uid = $1",
        )
        .bind(
            observed
                .root
                .uid
                .as_ref()
                .expect("the receipt has a uid")
                .as_uuid(),
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("executions read");
        if scheduled == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cron loop never scheduled while the group read was blocked"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        support.pending("blocked").await.is_some(),
        "the group read is still held"
    );
    halt.cancel();
    run.await.expect("the scheduler stops");
    assert!(
        support.pending("blocked").await.is_some(),
        "a cancelled handoff rolls back and the group stays pending"
    );
    let unavailable = support.scheduler_with(&wide, BackgroundAuthority::new(None));
    let blocked = unavailable.group_pass(&stop).await.expect("the pass runs");
    assert!(
        blocked.is_empty() && support.pending("blocked").await.is_some(),
        "unconfigured authority is retryable, not a refusal: {blocked:?}"
    );
    assert!(support.errored("blocked").await.is_empty());
    let recovered = batched.group_pass(&stop).await.expect("the pass runs");
    assert!(
        matches!(recovered.as_slice(), [GroupHandoff::Enqueued(_)]),
        "{recovered:?}"
    );

    support.turn("lapsed", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    support
        .exec(
            "UPDATE wyrd.workload_activity
                SET last_authenticated_at = statement_timestamp() - INTERVAL '400 days'",
        )
        .await;
    support.make_due().await;
    for statement in [
        "CREATE OR REPLACE FUNCTION public.fail_group_refusal() RETURNS trigger \
         LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected refusal failure'; END $$",
        "CREATE TRIGGER fail_group_refusal BEFORE INSERT ON wyrd.verifier_executions \
         FOR EACH ROW WHEN (NEW.status = 'errored' AND NEW.authority IS NULL) \
         EXECUTE FUNCTION public.fail_group_refusal()",
    ] {
        sqlx::query(statement)
            .execute(&assertion)
            .await
            .expect("the refusal fault installs");
    }
    let failed = batched.group_pass(&stop).await.expect("the pass runs");
    assert!(
        failed.is_empty() && support.pending("lapsed").await.is_some(),
        "a failed refusal write rolls back and keeps the group pending: {failed:?}"
    );
    assert!(
        support.errored("lapsed").await.is_empty(),
        "no partial record"
    );
    sqlx::query("DROP TRIGGER fail_group_refusal ON wyrd.verifier_executions")
        .execute(&assertion)
        .await
        .expect("the refusal fault uninstalls");
    let refused = batched.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Errored(lapsed)] = refused.as_slice() else {
        panic!("an inactive owner records one refusal: {refused:?}");
    };
    assert!(support.pending("lapsed").await.is_none(), "it is consumed");
    assert_eq!(
        support.errored("lapsed").await,
        [("WYRD_AUTH_401_CREDENTIAL_REVOKED".to_owned(), true)]
    );
    let readback = support.execution(*lapsed).await;
    assert_eq!(readback["status"], "errored", "{readback}");
    assert_eq!(readback["group_id"], "lapsed", "{readback}");
    assert!(readback["group"].is_null() && readback["result"].is_null());
    assert!(readback["dispatches"].as_array().is_some_and(Vec::is_empty));
    let again = batched.group_pass(&stop).await.expect("the pass runs");
    assert!(again.is_empty(), "a refusal is not polled again: {again:?}");
    assert_eq!(support.errored("lapsed").await.len(), 1);
    support
        .exec("UPDATE wyrd.workload_activity SET last_authenticated_at = statement_timestamp()")
        .await;

    support.turn("retired", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let mut conn = support.conn().await;
    sqlx::query("UPDATE wyrd.cards SET status = 'deprecated' WHERE card_uid = $1")
        .bind(support.owner.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the owner retires");
    conn.commit().await.expect("the retirement commits");
    support.make_due().await;
    let refused = batched.group_pass(&stop).await.expect("the pass runs");
    assert!(
        matches!(refused.as_slice(), [GroupHandoff::Errored(_)]),
        "a retired owner records one refusal: {refused:?}"
    );
    assert_eq!(support.errored("retired").await.len(), 1);
    let mut conn = support.conn().await;
    sqlx::query("UPDATE wyrd.cards SET status = 'active' WHERE card_uid = $1")
        .bind(support.owner.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the owner returns");
    conn.commit().await.expect("the return commits");

    support.turn("unroled", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let mut conn = support.conn().await;
    sqlx::query(
        "DELETE FROM wyrd.auth_role_bindings
          WHERE service_account_id = (
                SELECT p.id FROM wyrd.auth_service_accounts p
                  JOIN wyrd.cards c ON p.restriction_kind = c.kind AND p.restriction_name = c.name
                 WHERE c.card_uid = $1 AND p.status <> 'deleted')",
    )
    .bind(support.owner.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the owner loses its roles");
    wyrd_sql::queries::auth::advance_authorization_revision(&mut conn)
        .await
        .expect("the revocation advances the revision");
    conn.commit().await.expect("the revocation commits");
    support.make_due().await;
    let handed = batched.group_pass(&stop).await.expect("the pass runs");
    assert!(
        matches!(handed.as_slice(), [GroupHandoff::Enqueued(_)]),
        "an owner without roles is still verified: {handed:?}"
    );
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the staged snapshot is acknowledged and admitted");
    assert!(support.pending("unroled").await.is_none(), "it is consumed");
    assert!(
        support.errored("unroled").await.is_empty(),
        "nothing is refused"
    );
}

/// Register one active owner per name, each with a `0 2 * * *` schedule of
/// one shared Drift Verifier, and return their bindings.
///
/// # Panics
/// Panics when provisioning, registration, binding, or activation fails.
async fn scheduled<const N: usize>(support: &Support, names: [&str; N]) -> [BindingId; N] {
    let seed =
        VerificationFixture::provision(support.server.state(), support.server.data_tenant_id())
            .await
            .expect("tenant provisions");
    let verifier = seed
        .drift_verifier("nightly")
        .await
        .expect("verifier registers");
    let mut bindings = Vec::new();
    for name in names {
        let (owner, principal) = seed.service(name).await.expect("owner registers");
        bindings.push(
            seed.bind_schedule(&owner, &owner, &verifier, "0 2 * * *", Vec::new())
                .await
                .expect("binding projects"),
        );
        seed.activate(principal, &owner)
            .await
            .expect("owner activates");
    }
    bindings.try_into().expect("every binding projects")
}

/// The queue's relation, `wyrd.verification_queue` on an isolated server that
/// selects progress.
///
/// # Panics
/// Panics when the catalog cannot be read.
async fn queue_relation(assertion: &PgPool) -> String {
    sqlx::query_scalar(
        "SELECT coalesce(to_regclass('wyrd.verification_queue'),
                         to_regclass('wyrd.verifier_executions'))::text",
    )
    .fetch_one(assertion)
    .await
    .expect("the queue relation reads")
}

/// Hold every queue admission: a superuser transaction locking the queue
/// against writes until it ends.
///
/// # Panics
/// Panics when the transaction or lock cannot be taken.
pub(crate) async fn block_admission(
    assertion: &PgPool,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let relation = queue_relation(assertion).await;
    let mut blocker = assertion.begin().await.expect("blocker begins");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {relation} IN SHARE MODE"
    )))
    .execute(&mut *blocker)
    .await
    .expect("table locks");
    blocker
}

/// Wait until the queue writer is blocked writing the queue and return its
/// backend PID.
///
/// # Panics
/// Panics when no writer blocks within [`VISIBLE`].
pub(crate) async fn blocked_writer(assertion: &PgPool) -> i32 {
    let relation = queue_relation(assertion).await;
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let pid: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_locks
              WHERE relation = $1::regclass
                AND mode = 'RowExclusiveLock' AND NOT granted
              LIMIT 1",
        )
        .bind(&relation)
        .fetch_optional(assertion)
        .await
        .expect("lock waiters read");
        if let Some(pid) = pid {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no admission blocked"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Bring `binding`'s schedule cursor claimable now: one claim delay behind
/// PostgreSQL's clock.
///
/// # Panics
/// Panics when the update fails.
async fn claimable(support: &Support, binding: BindingId) {
    let mut conn = support.conn().await;
    sqlx::query(
        "UPDATE wyrd.verification_bindings
            SET next_run_at = statement_timestamp() - INTERVAL '30 seconds'
          WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("the cursor comes due");
    conn.commit().await.expect("the cursor commits");
}

/// The stored schedule cursor of `binding`.
///
/// # Panics
/// Panics when the binding cannot be read.
async fn cursor(support: &Support, binding: BindingId) -> Option<chrono::DateTime<chrono::Utc>> {
    let mut conn = support.conn().await;
    sqlx::query_scalar("SELECT next_run_at FROM wyrd.verification_bindings WHERE binding_id = $1")
        .bind(binding.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the cursor reads")
}

/// The transaction that last wrote `row` of `table`, read as the superuser.
///
/// # Panics
/// Panics when the row cannot be read.
async fn writer_xid(assertion: &PgPool, table: &str, key: &str, row: Uuid) -> String {
    sqlx::query_scalar(AssertSqlSafe(format!(
        "SELECT xmin::text FROM {table} WHERE {key} = $1"
    )))
    .bind(row)
    .fetch_one(assertion)
    .await
    .expect("the row reads")
}

/// The queue writer batches one tenant's acknowledged background work: while
/// a first scheduled run's admission is held in its transaction, the
/// scheduler still prepares the next due binding and the group pass the due
/// group, and further passes prepare neither outstanding item again. Once
/// released, the held run commits alone and the scheduled and group runs,
/// with the scheduled cursor advance and the group's pending-row consumption,
/// commit together in one transaction.
///
/// # Panics
/// Panics when preparation waits on the held admission, an outstanding item
/// is prepared twice, or the later admissions and their source transitions
/// do not share one commit.
#[tokio::test]
async fn queued_origins_share_batched_admission() {
    let support = Support::start().await;
    let state = support.server.state();
    support.turn("batched", "yes", None).await;
    support.turn("batched", "later", None).await;
    let [held, batched] = scheduled(&support, ["held", "batched"]).await;
    support.server.flush_bifrost().await.expect("setup settles");
    support.make_due().await;
    let capacity = Arc::new(Semaphore::new(4));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();
    let assertion = support
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let blocker = block_admission(&assertion).await;

    claimable(&support, held).await;
    let ticks = scheduler.pass(&stop).await.expect("the pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(first),
            ..
        },
    ] = ticks[..]
    else {
        panic!("the held binding calls for a run: {ticks:?}");
    };
    blocked_writer(&assertion).await;

    claimable(&support, batched).await;
    let ticks = scheduler.pass(&stop).await.expect("the pass runs");
    let [
        ScheduleTick {
            binding_id,
            outcome: ScheduleOutcome::Enqueued(second),
            next_run_at,
            ..
        },
    ] = ticks[..]
    else {
        panic!("only the next binding calls for a run: {ticks:?}");
    };
    assert_eq!(
        binding_id, batched,
        "the held binding is not prepared again"
    );
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Enqueued(grouped)] = handed[..] else {
        panic!("the due group hands off: {handed:?}");
    };
    assert!(
        scheduler
            .pass(&stop)
            .await
            .expect("the pass runs")
            .is_empty()
            && scheduler
                .group_pass(&stop)
                .await
                .expect("the pass runs")
                .is_empty(),
        "outstanding work is not prepared again"
    );
    let unwritten = state
        .bifrost
        .scribe_outbox()
        .settle(std::time::Instant::now() + VISIBLE)
        .await;
    assert_eq!(unwritten, 0, "every input is acknowledged");
    assert!(
        support.pending("batched").await.is_some(),
        "the group stays pending until admitted"
    );

    blocker.rollback().await.expect("the writer is released");
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the acknowledged runs are admitted");
    let executions = "wyrd.verifier_executions";
    let held_commit = writer_xid(&assertion, executions, "execution_id", first.as_uuid()).await;
    let batch = writer_xid(&assertion, executions, "execution_id", second.as_uuid()).await;
    assert_ne!(held_commit, batch, "the held run committed alone");
    assert_eq!(
        writer_xid(&assertion, executions, "execution_id", grouped.as_uuid()).await,
        batch,
        "the scheduled and group runs share one commit"
    );
    assert_eq!(
        writer_xid(
            &assertion,
            "wyrd.verification_bindings",
            "binding_id",
            batched.as_uuid()
        )
        .await,
        batch,
        "the cursor advance commits with its run"
    );
    assert_eq!(cursor(&support, batched).await, next_run_at);
    assert!(
        support.pending("batched").await.is_none(),
        "the admission consumed the group"
    );
}

/// Every queued execution, read as the superuser.
///
/// # Panics
/// Panics when the read fails.
async fn queued(assertion: &PgPool) -> Vec<ExecutionId> {
    let ids: Vec<Uuid> = sqlx::query_scalar("SELECT execution_id FROM wyrd.verifier_executions")
        .fetch_all(assertion)
        .await
        .expect("executions read");
    ids.into_iter()
        .map(|id| ExecutionId::new(id).expect("a stored execution ID"))
        .collect()
}

/// The frozen Trigger digest of `execution`, read as the superuser.
///
/// # Panics
/// Panics when the execution cannot be read.
async fn frozen_trigger(assertion: &PgPool, execution: ExecutionId) -> Option<String> {
    sqlx::query_scalar(
        "SELECT trigger_digest FROM wyrd.verifier_executions WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(assertion)
    .await
    .expect("the execution reads")
}

/// An exhausted ingress `reject` budget refuses a due group's handoff the
/// way a refused owner does: one terminal errored group execution records
/// the typed budget refusal with nothing staged or evaluated, and the
/// pending group is consumed rather than polled again.
///
/// # Panics
/// Panics when the group is handed off, refused otherwise, left pending, or
/// recorded with authority, a snapshot, a result or a dispatch.
#[tokio::test]
async fn exhausted_ingress_budget_refuses_due_groups() {
    let support = Support::start().await;
    support.turn("budgeted", "one", None).await;
    support
        .server
        .flush_bifrost()
        .await
        .expect("Bifrost flushes");
    let state = support.server.state();
    state
        .tenant_policies
        .set_usage_for_test(
            &state.postgres,
            support.server.data_tenant_id(),
            &serde_json::from_value(json!({ "bifrost_ingress": {
                "period": "calendar_month_utc", "bytes": 10, "on_exhaustion": "reject",
            } }))
            .expect("valid resource rules"),
            10,
        )
        .await;
    support.make_due().await;
    let capacity = Arc::new(Semaphore::new(4));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();

    let refused = scheduler.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Errored(refused)] = refused.as_slice() else {
        panic!("the budget refuses the group: {refused:?}");
    };
    assert!(
        support.pending("budgeted").await.is_none(),
        "it is consumed"
    );
    assert_eq!(
        support.errored("budgeted").await,
        [("WYRD_USAGE_429_BUDGET_EXCEEDED".to_owned(), true)]
    );
    let readback = support.execution(*refused).await;
    assert_eq!(readback["status"], "errored", "{readback}");
    assert!(readback["dispatches"].as_array().is_some_and(Vec::is_empty));
    let again = scheduler.group_pass(&stop).await.expect("the pass runs");
    assert!(again.is_empty(), "a refusal is not polled again: {again:?}");
}

/// A failed handoff never consumes its source work. When Scribe refuses the
/// staged input records for good, the scheduled run and group run are never
/// admitted, the cursor stays due and the group pending, and the next passes
/// prepare both again under new identities. When the queue writer's
/// transaction then fails after acknowledgement, its retry admits the same
/// staged runs with the Trigger frozen at preparation despite a live binding
/// edit, and advances the cursor and consumes the group only then. A source
/// item arriving after admission leaves the accepted snapshot unchanged.
///
/// # Panics
/// Panics when a refused input admits a run or moves source state, the work
/// is not prepared again, the retry admits other identities or live
/// metadata, or the accepted snapshot changes.
#[tokio::test]
async fn failed_handoffs_retry_without_consuming_source_work() {
    let support = Support::start().await;
    let first = support.turn("retried", "yes", None).await;
    let second = support.turn("retried", "later", None).await;
    let [binding] = scheduled(&support, ["nightly"]).await;
    support.server.flush_bifrost().await.expect("setup settles");
    support.make_due().await;
    claimable(&support, binding).await;
    let due = cursor(&support, binding).await;
    let original = support.generations("retried").await;
    let [(group_binding, ..)] = original[..] else {
        panic!("one binding holds the group pending: {original:?}");
    };
    let capacity = Arc::new(Semaphore::new(4));
    let scheduler = support.scheduler(&capacity);
    let stop = CancellationToken::new();
    let assertion = support
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("fixture exposes a superuser pool");
    let scribe = support
        .server
        .bifrost_scribe()
        .expect("the server runs Scribe");

    scribe.set_decoded_request_limit_for_test(1);
    let ticks = scheduler.pass(&stop).await.expect("the pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(refused_run),
            ..
        },
    ] = ticks[..]
    else {
        panic!("the binding calls for a run: {ticks:?}");
    };
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Enqueued(refused_group)] = handed[..] else {
        panic!("the due group hands off: {handed:?}");
    };
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the refused inputs settle");
    scribe.set_decoded_request_limit_for_test(1 << 30);
    let executions = queued(&assertion).await;
    assert!(
        !executions.contains(&refused_run) && !executions.contains(&refused_group),
        "a refused input admits nothing: {executions:?}"
    );
    assert_eq!(cursor(&support, binding).await, due, "the cursor stays due");
    assert_eq!(
        support.generations("retried").await,
        original,
        "the original generation stays pending"
    );

    let blocker = block_admission(&assertion).await;
    let ticks = scheduler.pass(&stop).await.expect("the pass runs");
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(run),
            next_run_at,
            ..
        },
    ] = ticks[..]
    else {
        panic!("the still-due binding calls for a run again: {ticks:?}");
    };
    let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
    let [GroupHandoff::Enqueued(grouped)] = handed[..] else {
        panic!("the still-pending group hands off again: {handed:?}");
    };
    assert!(
        run != refused_run && grouped != refused_group,
        "re-prepared work has new identities"
    );
    let writer = blocked_writer(&assertion).await;
    let frozen: Option<String> = sqlx::query_scalar(
        "SELECT trigger_digest FROM wyrd.verification_bindings WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .fetch_one(&assertion)
    .await
    .expect("the binding reads");
    let mut conn = support.conn().await;
    sqlx::query(
        "UPDATE wyrd.verification_bindings SET trigger_digest = 'sha256:edited'
          WHERE trigger_digest IS NOT NULL",
    )
    .execute(&mut **conn.transaction())
    .await
    .expect("the live bindings change");
    conn.commit().await.expect("the edit commits");
    let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(writer)
        .fetch_one(&assertion)
        .await
        .expect("the writer's backend terminates");
    assert!(terminated, "the writer's transaction fails");
    assert_eq!(cursor(&support, binding).await, due, "the cursor stays due");
    assert_eq!(
        support.generations("retried").await,
        original,
        "the original generation stays pending"
    );
    blocker.rollback().await.expect("the writer is released");
    support
        .server
        .settle_bifrost_outbox()
        .await
        .expect("the retried batch is admitted");
    let admitted: Vec<(Uuid, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT binding_id, execution_id, group_id FROM wyrd.verifier_executions
          WHERE binding_id IS NOT NULL ORDER BY origin",
    )
    .fetch_all(&assertion)
    .await
    .expect("admitted executions read");
    assert_eq!(
        admitted,
        [
            (group_binding, grouped.as_uuid(), Some("retried".to_owned())),
            (binding.as_uuid(), run.as_uuid(), None),
        ],
        "each source admits exactly its one staged identity"
    );
    assert_eq!(frozen_trigger(&assertion, run).await, frozen);
    assert_ne!(
        frozen_trigger(&assertion, grouped).await.as_deref(),
        Some("sha256:edited"),
        "the group run keeps the Trigger frozen at preparation"
    );
    assert_eq!(cursor(&support, binding).await, next_run_at);
    assert!(
        support.generations("retried").await.is_empty(),
        "the admission consumed the original generation"
    );

    let handoff = GroupHandoff::Enqueued(grouped);
    let accepted = support.snapshot(&handoff).await;
    assert_eq!(listed(&accepted, "turns"), json!([first, second]));
    support.turn("retried", "last", None).await;
    assert_eq!(
        support.snapshot(&handoff).await,
        accepted,
        "a later source item leaves the accepted snapshot unchanged"
    );
}
