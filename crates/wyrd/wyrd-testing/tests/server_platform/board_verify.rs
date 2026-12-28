//! The published executions the Board's Verify journeys read.
//!
//! One Wyrd server whose queue selects progress, so Verify and SQL both read
//! published lifecycles. Every execution is queued over HTTP and claimed and
//! published by the production runtime. [`SERVICE`] has executions that still
//! run, held before their engine records any progress, and others that ended. A
//! sibling Service has one of each, in between. The reader is granted the
//! execution summary of the first alone.

use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_sql::queries::olap_catalog::ExecutionGrant;
use vala_verify::EngineOutcome;
use wyrd_client::WyrdClient;
use wyrd_client::environment::Environment;
use wyrd_server_verification::runner::EngineScript;
use wyrd_server_verification::{RuntimeLimits, VerificationRuntime};
use wyrd_spec::auth::{
    BindingSubject, CardPermissionScope, CreateUserRequest, PermissionScope, PrincipalKindTag,
    ScopedRoleAssignment, SecretBearer,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::verification::{ExecutionGrants, VerificationFixture};

/// The tenant the deployment serves.
const TENANT: &str = "test-tenant-1";
/// The one Service whose executions the reader may query.
const SERVICE: &str = "verify-reply";
/// The Service it may not.
const SIBLING: &str = "verify-withheld";
/// The username the reader signs in with.
const READER: &str = "verify-reader";
/// How long one execution may take to reach and publish a status.
const WAIT: Duration = Duration::from_mins(1);

/// A server holding both Services' published executions.
pub(crate) struct BoardVerify {
    /// Wyrd.
    server: WyrdTestServer,
    /// The runtime holding the running executions.
    worker: Worker,
    /// Where the browser reaches Wyrd.
    origin: String,
    /// What the journeys need to find the executions.
    fixture: Value,
}

impl BoardVerify {
    /// Start the server, publish both Services' executions, and grant the
    /// reader, who signs in with `password`, the summary of the first.
    ///
    /// # Panics
    /// Panics when the server does not select progress, or startup, seeding,
    /// publication or a grant fails.
    pub(crate) async fn start(password: &str) -> Self {
        let http = super::identity_ui_e2e::free_addr();
        let grpc = super::identity_ui_e2e::free_addr();
        let origin = format!("http://{http}");
        let server = WyrdTestServer::builder()
            .with_selected_progress_for_test()
            .with_bind_addrs_for_test(http, grpc)
            .with_public_url_for_test(&origin)
            .start_bound()
            .await
            .expect("the Verify server starts");
        assert!(
            server.state().postgres.wyrd().selects_progress(),
            "the isolated queue is installed"
        );
        let tenant = server.data_tenant_id();
        for table in ["execution_history", "executions"] {
            server
                .ensure_builtin_table_for_test(tenant, "verification", table)
                .await
                .expect("the isolated table exists");
        }
        let admin = server
            .bootstrap_service_in_tenant(tenant, "board-verify-admin", &["admin"])
            .await
            .expect("administrator bootstraps");
        let (worker, mut fixture) = Self::publish(&server, &origin).await;
        let fields = fixture.as_object_mut().expect("an object");
        fields.insert("server".to_owned(), json!(origin));
        fields.insert("tenantKey".to_owned(), json!(TENANT));
        fields.insert(
            "adminKey".to_owned(),
            json!(
                admin
                    .api_key()
                    .expect("a service has a key")
                    .expose_secret()
            ),
        );
        fields.insert("reader".to_owned(), json!(READER));
        fields.insert(
            "summary".to_owned(),
            Self::grant(&server, &origin, password).await,
        );
        Self {
            server,
            worker,
            origin,
            fixture,
        }
    }

    /// Run the executions of both Services and return the runtime still holding
    /// some, with every identity and how the first Service's ended, newest
    /// first.
    ///
    /// # Panics
    /// Panics when seeding fails or an execution does not reach its status.
    async fn publish(server: &WyrdTestServer, origin: &str) -> (Worker, Value) {
        let seed = VerificationFixture::provision(server.state(), server.data_tenant_id())
            .await
            .expect("tenant provisions");
        let (own, _) = seed.service(SERVICE).await.expect("the Service registers");
        let (sibling, _) = seed.service(SIBLING).await.expect("the sibling registers");
        let verifier = seed
            .verifier(
                "verify-answer",
                &json!({
                    "inputs": {"answer": {"type": "json"}},
                    "requirements": [{
                        "id": "answer-is-one",
                        "statement": "The answer is one.",
                        "check": {"kind": "assert", "path": "inputs.answer",
                                  "operator": "equals", "expected": 1},
                    }],
                }),
            )
            .await
            .expect("the Verifier registers");
        let worker = Worker::start(server, origin, verifier).await;

        // Each is published before the next is queued, which fixes their order.
        let failed = worker.settled(&own, 0, "failed").await;
        let oldest = worker.running(&own).await;
        let hidden_ended = worker.settled(&sibling, 1, "passed").await;
        let cancelled = worker.cancelled(&own).await;
        let middle = worker.running(&own).await;
        let hidden_running = worker.running(&sibling).await;
        let passed = worker.settled(&own, 1, "passed").await;
        let newest = worker.running(&own).await;
        server.flush_bifrost().await.expect("Scribe flushes");

        let fixture = json!({
            "running": [newest, middle, oldest],
            "ended": [passed, cancelled, failed],
            "hidden": {
                "service": SIBLING,
                "cardUid": sibling,
                "running": hidden_running,
                "ended": hidden_ended["execution_id"],
            },
        });
        (worker, fixture)
    }

    /// Create the reader over [`SERVICE`] alone and grant it the summary, as an
    /// administrator does. Returns that grant as an assignment, which names no
    /// parent, for the readers a journey creates over its own.
    ///
    /// # Panics
    /// Panics when the server refuses the administrator.
    async fn grant(server: &WyrdTestServer, origin: &str, password: &str) -> Value {
        let user = server
            .bootstrap_user("board-verify-access", &["admin"])
            .await
            .expect("the access administrator bootstraps");
        let client = WyrdClient::from_environment(Environment::from([
            ("WYRD_SERVER_URL", origin),
            ("WYRD_ACCESS_TOKEN", user.jwt().expect("a user has a token")),
        ]))
        .expect("the administrator connects");
        let grants = ExecutionGrants::connect_with(&client)
            .await
            .expect("the role is defined");
        let parent = CardPermissionScope::family(
            CardKind::Service,
            CardName::new(SERVICE).expect("a Service name"),
        );
        let reader = grants
            .principals()
            .create_user(&CreateUserRequest {
                username: READER.to_owned(),
                password: SecretBearer::new(password.to_owned()),
                assignments: vec![ScopedRoleAssignment {
                    role: "viewer".to_owned(),
                    scope: PermissionScope::Card(parent),
                }],
            })
            .await
            .expect("the reader is created");
        let subject = BindingSubject::Principal {
            id: reader.principal_id,
            kind: PrincipalKindTag::User,
        };
        let bound = grants
            .bind(&subject, &[], &[ExecutionGrant::Summary])
            .await
            .expect("the summary is granted");
        json!({ "role": bound[0].role, "scope": bound[0].scope })
    }

    /// Where the browser reaches this server.
    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// What the journeys need to find the executions.
    pub(crate) const fn fixture(&self) -> &Value {
        &self.fixture
    }

    /// Stop the server.
    ///
    /// # Panics
    /// Panics when shutdown fails.
    pub(crate) async fn shutdown(self) {
        self.worker.stop().await;
        self.server
            .shutdown()
            .await
            .expect("the Verify server shuts down");
    }
}

/// The production runtime of one server, and the caller queueing its work.
///
/// The real engine judges an execution unless one is to stay running: that one
/// is claimed and leased like any other, then held as its engine phase begins.
struct Worker {
    /// Holds what is to stay running.
    script: EngineScript,
    /// Stops the runtime.
    stop: CancellationToken,
    /// The runtime.
    task: JoinHandle<()>,
    /// Superuser access to the queue.
    pool: PgPool,
    /// The tenant's verification routes.
    routes: String,
    /// The access token of the caller.
    token: String,
    /// The Verifier every execution runs, which passes an answer of one.
    verifier: CardUid,
}

impl Worker {
    /// Start the runtime of `server`, reached at `origin`, to run `verifier`.
    ///
    /// # Panics
    /// Panics when the caller is refused or the runtime does not compose.
    async fn start(server: &WyrdTestServer, origin: &str, verifier: CardUid) -> Self {
        let caller = server
            .bootstrap_user("board-verify-caller", &["admin"])
            .await
            .expect("the caller bootstraps");
        let script = EngineScript::default();
        script.hold();
        // What is held must outlast the browser.
        let runtime = VerificationRuntime::builder(server.state().verification_state())
            .limits(RuntimeLimits {
                execution_timeout: Duration::from_hours(1),
                poll_interval: Duration::from_millis(50),
                ..RuntimeLimits::default()
            })
            .engine_script(script.clone())
            .build()
            .expect("the runtime composes");
        let stop = CancellationToken::new();
        Self {
            script,
            task: tokio::spawn(runtime.run(stop.clone())),
            stop,
            pool: server
                .pg_fixture()
                .superuser_pool()
                .expect("superuser pool opens"),
            routes: format!("{origin}/v1/tenants/{TENANT}/verification"),
            token: caller.jwt().expect("a user has a token").to_owned(),
            verifier,
        }
    }

    /// POST `body` to the verification route `path` and return its answer.
    ///
    /// # Panics
    /// Panics when the server refuses it.
    async fn post(&self, path: &str, body: &Value) -> Value {
        let response = reqwest::Client::new()
            .post(format!("{}/{path}", self.routes))
            .header("x-wyrd-access-token", format!("Bearer {}", self.token))
            .json(body)
            .send()
            .await
            .expect("the server answers");
        let status = response.status();
        let text = response.text().await.expect("the answer reads");
        assert!(status.is_success(), "{path} answered {status}: {text}");
        serde_json::from_str(&text).expect("the answer is JSON")
    }

    /// Queue one execution about `card` over `answer`.
    ///
    /// # Panics
    /// Panics when the server refuses it.
    async fn enqueue(&self, card: &CardUid, answer: i64) -> Uuid {
        let accepted = self
            .post(
                "enqueue",
                &json!({
                    "verifier_card_uid": self.verifier,
                    "card_uid": card,
                    "inputs": {"answer": {"kind": "json", "value": answer}},
                }),
            )
            .await;
        serde_json::from_value(accepted["execution_id"].clone()).expect("an execution ID")
    }

    /// Wait until `execution` stands at `status` and the runtime has published
    /// that, and return the result it settled on, if any.
    ///
    /// # Panics
    /// Panics when it does not within [`WAIT`].
    async fn published(&self, execution: Uuid, status: &str) -> Option<Uuid> {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let row: Option<(String, bool, Option<Uuid>)> = sqlx::query_as(
                "SELECT status, publication_pending, result_id \
                   FROM wyrd.verification_queue WHERE execution_id = $1",
            )
            .bind(execution)
            .fetch_optional(&self.pool)
            .await
            .expect("the queue reads");
            if let Some((at, false, result)) = &row
                && at == status
            {
                return *result;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} was never published {status}: {row:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run one execution about `card` that stays running.
    ///
    /// # Panics
    /// Panics when it is not claimed, held and published.
    async fn running(&self, card: &CardUid) -> Uuid {
        let entered = self.script.entered();
        // Never returned: the hold outlives the execution.
        self.script.push(EngineOutcome::Terminal(
            VerificationExecutionStatus::Errored,
            VerificationError {
                code: "held".to_owned(),
                message: "held by the Board".to_owned(),
            },
        ));
        let execution = self.enqueue(card, 1).await;
        let result = self.published(execution, "running").await;
        assert_eq!(result, None, "running work has no result");
        let deadline = tokio::time::Instant::now() + WAIT;
        while self.script.entered() == entered {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} never reached its engine"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        execution
    }

    /// Let the engine judge `answer` about `card`, and return how it ended.
    ///
    /// # Panics
    /// Panics when it does not complete with a result.
    async fn settled(&self, card: &CardUid, answer: i64, verdict: &str) -> Value {
        let execution = self.enqueue(card, answer).await;
        let result = self.published(execution, "completed").await;
        assert!(result.is_some(), "{execution} completed without a result");
        json!({"execution_id": execution, "status": "completed",
               "verdict": verdict, "result_id": result})
    }

    /// Cancel one running execution about `card`, and return how it ended.
    ///
    /// # Panics
    /// Panics when it does not end cancelled and without a result.
    async fn cancelled(&self, card: &CardUid) -> Value {
        let execution = self.running(card).await;
        self.post(&format!("executions/{execution}/cancel"), &json!({}))
            .await;
        let result = self.published(execution, "cancelled").await;
        assert_eq!(result, None, "cancelled work has no result");
        json!({"execution_id": execution, "status": "cancelled",
               "verdict": null, "result_id": null})
    }

    /// Stop the runtime, abandoning what it holds.
    async fn stop(self) {
        self.stop.cancel();
        self.task.abort();
        let _ = self.task.await;
    }
}
