//! Restarting hosted work from the history its queue row selects.
//!
//! A bound server runs real workers against the repository Postgres, its own Scribe and a model that
//! counts every request. Each test loses a worker, a reply or a stored frame
//! at one exact point and reads what the next claim did.

use std::borrow::Cow;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use chrono::{DateTime, SubsecRound as _, Utc};
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_verify_history::{
    Candidate, Chain, Disposition, Fact, Facts, Frame, History, HistoryKey, HistoryReader, Pointer,
    Terminal, Won,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request as ModelRequest, ResponseTemplate};
use wyrd_runtime::Permission;
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::{
    CapabilityCrash, FrameOwner, RuntimeLimits, StoredHistory, VerificationRuntime,
};
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::ids::{CardUid, ExecutionId, SlotName};
use wyrd_spec::verification::execution::{ApprovalReceipt, ApprovalStatus};
use wyrd_testing::logs::LogCapture;
use wyrd_testing::{WyrdTestServer, WyrdTestServerBuilder};

use crate::pg_citation_index::{completion, tool_call, tool_results};
use crate::pg_verification_routes::{Fixture, enqueue, execution_id, user};
use crate::pg_verification_runtime::{Harness, WAIT};

use super::{Leased, PrincipalId, system_principal_id};

pub(crate) mod admission;
mod faults;
mod limits;
mod memory;
mod publication;
pub(crate) mod reads;
mod retirement;
mod settlement;
mod visibility;

/// The table every recorded revision is stored in.
const HISTORY: &str = "bifrost.verification.execution_history";
/// The role the gateway deployment grants invoke on.
const MODEL_ROLE: &str = "selected_progress_model";
/// The role that may use the hosted tools.
const TOOL_ROLE: &str = "selected_progress_tools";
/// The advisory lock a held park or settlement waits for.
const GATE: i64 = 7_120_113;
/// How soon a wake must resume work, well inside the one-minute recheck a
/// lost wake would wait for.
const PROMPT: Duration = Duration::from_secs(20);

/// What `review` spends of its tool budget.
const REVIEWED: [(&str, u32, u32); 1] = [("review", 1, 1)];
/// What a whole release spends of its tool budget.
const RELEASED: [(&str, u32, u32); 4] = [
    ("review", 1, 1),
    ("signoff", 1, 0),
    ("publish", 1, 1),
    ("approved", 1, 0),
];

/// A Verifier whose `review` Agent writes a file and reports, whose
/// `signoff` a person decides, and whose `publish` Agent then publishes.
fn reviewed_release() -> Value {
    let agent = |id: &str, tool: &str, prompt: &str, after: &[&str]| {
        json!({
            "id": id,
            "depends_on": after,
            "action": {
                "kind": "agent",
                "inputs": {"answer": "inputs.answer"},
                "agent": {
                    "execution_route": {"kind": "wyrd_gateway", "deployment": "openai"},
                    "tool_names": [tool],
                    "prompt": {
                        "provider": "openai",
                        "model": "gpt-4o",
                        "messages": [{"role": "user", "content": prompt}],
                    },
                },
            },
        })
    };
    json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            agent("review", "fs.write", "Review {{answer}}.", &[]),
            {"id": "signoff", "depends_on": ["review"],
             "action": {"kind": "approval", "message": "Publish this?"}},
            agent("publish", "publish", "Release {{answer}}.", &["signoff"]),
        ],
        "requirements": [{
            "id": "approved",
            "statement": "A person approved the release.",
            "check": {"kind": "assert", "path": "steps.signoff.output.status",
                      "operator": "equals", "expected": "approved"},
        }],
    })
}

/// The scripted answer to one model `request`: each Agent makes its one tool
/// call and then reports.
fn agent_turn(request: &ModelRequest) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let releasing = body.to_string().contains("Release ");
    match (tool_results(&body).len(), releasing) {
        (0, false) => tool_call(
            "fs.write",
            &json!({"path": "/work/report.md", "content": "Looks good."}),
        ),
        (0, true) => tool_call(
            "publish",
            &json!({"name": "notes", "value": {"released": true}}),
        ),
        _ => completion(json!({"role": "assistant", "content": "done"})),
    }
}

/// One queue row, as the selected-progress queue holds it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct QueueRow {
    /// Queue status.
    status: String,
    /// Attempts charged.
    attempts: i32,
    /// Attempts allowed.
    max_attempts: i32,
    /// Selected revision.
    accepted_revision: i64,
    /// Selected digest.
    accepted_digest: Vec<u8>,
    /// Admission instant, the bucket of the stored history.
    admission_at: DateTime<Utc>,
    /// Start of the execution's deadline.
    created_at: DateTime<Utc>,
    /// When a queued row may be claimed.
    next_attempt_at: Option<DateTime<Utc>>,
    /// Current or last claim.
    lease_token: Option<Uuid>,
    /// Settled result.
    result_id: Option<Uuid>,
}

impl QueueRow {
    /// The selected pair.
    ///
    /// # Panics
    /// Panics when the digest is not 32 bytes, which the table refuses.
    fn selected(&self) -> Pointer {
        let digest: [u8; 32] = self.accepted_digest[..].try_into().expect("a digest");
        Pointer {
            revision: self.accepted_revision,
            digest: Sha256Hex::from(digest),
        }
    }
}

/// One worker process: a runtime with its own outbox and nothing in common
/// with another but the server's Postgres and Scribe.
struct Worker {
    /// Faults on what it writes to Scribe.
    fault: PublicationFault,
    /// Faults on its group commits.
    crash: CapabilityCrash,
    /// Stops it.
    stop: CancellationToken,
    /// Its supervised task.
    task: JoinHandle<()>,
}

impl Worker {
    /// Lose the process: nothing it holds in memory survives and nothing it
    /// was about to write is written.
    async fn kill(self) {
        self.task.abort();
        let _ = self.task.await;
    }

    /// Stop claiming and let running work end.
    ///
    /// # Panics
    /// Panics when the runtime panics or does not drain in time.
    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the worker drains")
            .expect("the worker does not panic");
    }
}

/// Hold every later park and settlement in the queue of `pool` before it
/// touches a row, until the returned transaction ends.
///
/// A settlement locks its rows before it updates them, so a trigger would hold
/// it too late; a row policy is checked before the lock.
///
/// # Panics
/// Panics when the hold cannot be installed.
pub(crate) async fn hold(pool: &PgPool) -> Transaction<'static, Postgres> {
    for statement in [
        format!(
            "CREATE OR REPLACE FUNCTION public.hold_release() RETURNS boolean \
             LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN \
             IF current_query() LIKE '%attempts = attempts - 1%' \
                OR current_query() LIKE '%complete_verifier_executions%' THEN \
             PERFORM pg_advisory_xact_lock({GATE}); END IF; RETURN true; END $$"
        ),
        "DROP POLICY IF EXISTS hold_release ON wyrd.verification_queue".to_owned(),
        "CREATE POLICY hold_release ON wyrd.verification_queue AS RESTRICTIVE \
         FOR UPDATE USING (public.hold_release())"
            .to_owned(),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("the hold installs");
    }
    let mut gate = pool.begin().await.expect("the gate opens");
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(GATE)
        .execute(&mut *gate)
        .await
        .expect("the gate is held");
    gate
}

/// The backend a park or settlement held by [`hold`] waits in.
///
/// # Panics
/// Panics when nothing waits within [`WAIT`].
async fn held(pool: &PgPool) -> i32 {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let waiter = sqlx::query_scalar(
            "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND classid = 0 \
             AND objid = $1::oid AND NOT granted AND database = \
             (SELECT oid FROM pg_database WHERE datname = current_database()) LIMIT 1",
        )
        .bind(GATE)
        .fetch_optional(pool)
        .await
        .expect("advisory waiters read");
        if let Some(waiter) = waiter {
            return waiter;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing waits at the gate"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Lose the worker `kill` ends while it waits at `gate`, so what it was about
/// to commit never commits.
///
/// # Panics
/// Panics when nothing waits at the gate or its backend survives.
pub(crate) async fn lose(
    pool: &PgPool,
    kill: impl Future<Output = ()>,
    gate: Transaction<'static, Postgres>,
) {
    let backend = held(pool).await;
    kill.await;
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(backend)
        .fetch_one(pool)
        .await
        .expect("the backend is terminated");
    assert!(ended, "the lost worker's transaction ended");
    gate.rollback().await.expect("the gate reopens");
}

/// A progress-selecting server, its counting model, and the people who
/// submit and approve.
struct Site {
    /// The server; it runs no worker of its own.
    server: WyrdTestServer,
    /// The model behind the gateway.
    model: MockServer,
    /// Superuser access to the queue.
    pool: PgPool,
    /// The Service every execution judges.
    service: CardUid,
    /// The [`reviewed_release`] Verifier.
    release: CardUid,
    /// A Verifier that asserts the same input and asks nobody anything.
    assertion: CardUid,
    /// A submitting editor.
    editor: String,
    /// A person who may approve.
    approver: String,
    /// That person's principal.
    approver_id: PrincipalId,
}

impl Site {
    /// Start the server with its model answering `respond`.
    ///
    /// # Panics
    /// Panics when the server does not start or a fixture fails.
    async fn start(
        respond: impl Fn(&ModelRequest) -> ResponseTemplate + Send + Sync + 'static,
    ) -> Self {
        Box::pin(Self::start_from(WyrdTestServer::builder(), respond)).await
    }

    /// As [`Self::start`], from `builder`.
    ///
    /// # Panics
    /// As [`Self::start`].
    async fn start_from(
        builder: WyrdTestServerBuilder,
        respond: impl Fn(&ModelRequest) -> ResponseTemplate + Send + Sync + 'static,
    ) -> Self {
        let model = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(respond)
            .mount(&model)
            .await;
        let server = Box::pin(
            builder
                .with_gateway_provider_root_for_test(model.uri().parse().expect("model URL"))
                .start_bound(),
        )
        .await
        .expect("bound test server starts");
        server
            .deploy_gateway_model_for_test("gpt-4o", MODEL_ROLE)
            .await
            .expect("the model deploys");
        server
            .seed_role(TOOL_ROLE, &[Permission::tool_invoke_any()])
            .await
            .expect("the tool role seeds");
        let fixture = Fixture::seed(&server).await;
        let release = fixture
            .seed
            .verifier("selected-release", &reviewed_release())
            .await
            .expect("the Verifier registers");
        let (_, editor) = user(
            &server,
            "selected-editor",
            &["editor", MODEL_ROLE, TOOL_ROLE],
        )
        .await;
        let (approver_id, approver) =
            user(&server, "selected-approver", &["approver", "viewer"]).await;
        let pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        Self {
            service: fixture.service,
            assertion: fixture.assertion,
            server,
            model,
            pool,
            release,
            editor,
            approver,
            approver_id: PrincipalId::new(approver_id),
        }
    }

    /// Start a worker process. Every one gives an execution the same five
    /// minutes from its creation.
    ///
    /// # Panics
    /// Panics when the runtime does not compose.
    fn worker(&self) -> Worker {
        self.worker_within(Harness::limits())
    }

    /// As [`Self::worker`], with the other bounds of `limits`.
    ///
    /// # Panics
    /// Panics when the runtime does not compose.
    fn worker_within(&self, limits: RuntimeLimits) -> Worker {
        self.worker_through(PublicationFault::default(), limits)
    }

    /// As [`Self::worker_within`], writing to Scribe through `fault`.
    ///
    /// # Panics
    /// Panics when the runtime does not compose.
    fn worker_through(&self, fault: PublicationFault, limits: RuntimeLimits) -> Worker {
        let crash = CapabilityCrash::default();
        let runtime = VerificationRuntime::builder(self.server.state().verification_state())
            .limits(RuntimeLimits {
                execution_timeout: self.server.state().verification.execution_timeout(),
                ..limits
            })
            .publication_fault(fault.clone())
            .crash_switch(crash.clone())
            .build()
            .expect("the runtime composes");
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Worker {
            fault,
            crash,
            stop,
            task,
        }
    }

    /// Submit one release and return it once its input is acknowledged and
    /// its row selects it.
    ///
    /// # Panics
    /// Panics when the submission is refused or never becomes a row.
    async fn submit(&self) -> ExecutionId {
        self.submit_to(&self.release).await
    }

    /// As [`Self::submit`], for any Verifier of one `answer`.
    ///
    /// # Panics
    /// Panics when the submission is refused or never becomes a row.
    async fn submit_to(&self, verifier: &CardUid) -> ExecutionId {
        let request = json!({
            "verifier_card_uid": verifier,
            "card_uid": self.service,
            "inputs": {"answer": {"kind": "json", "value": 1}},
        });
        let (status, accepted) = enqueue(&self.server, &self.editor, &request, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let execution = execution_id(&accepted);
        self.until(execution, |_| true).await;
        execution
    }

    /// Executions queued so far.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn queued(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue")
            .fetch_one(&self.pool)
            .await
            .expect("the queue reads")
    }

    /// The queue row of `execution`, if it exists yet.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn find(&self, execution: ExecutionId) -> Option<QueueRow> {
        sqlx::query_as(
            "SELECT status, attempts, max_attempts, accepted_revision, accepted_digest, \
             admission_at, created_at, next_attempt_at, lease_token, result_id \
             FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .expect("the queue row reads")
    }

    /// The queue row of `execution`.
    ///
    /// # Panics
    /// Panics when there is none.
    async fn row(&self, execution: ExecutionId) -> QueueRow {
        self.find(execution).await.expect("a queue row")
    }

    /// Wait until the row of `execution` satisfies `done` and return it.
    ///
    /// # Panics
    /// Panics when it does not within [`WAIT`].
    async fn until(&self, execution: ExecutionId, done: impl Fn(&QueueRow) -> bool) -> QueueRow {
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let row = self.find(execution).await;
            if let Some(row) = row.as_ref().filter(|row| done(row)) {
                return row.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{execution} never got there: {row:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Change the row of `execution` with the assignments `set`.
    ///
    /// # Panics
    /// Panics when it does not change exactly that row.
    async fn change(&self, execution: ExecutionId, set: &'static str) {
        let changed = sqlx::query(AssertSqlSafe(format!(
            "UPDATE wyrd.verification_queue SET {set} WHERE execution_id = $1"
        )))
        .bind(execution.as_uuid())
        .execute(&self.pool)
        .await
        .expect("the queue row changes");
        assert_eq!(changed.rows_affected(), 1);
    }

    /// Make the row of `execution` select `pointer`.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn repoint(&self, execution: ExecutionId, pointer: Pointer) {
        sqlx::query(
            "UPDATE wyrd.verification_queue SET accepted_revision = $2, accepted_digest = $3 \
             WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .bind(pointer.revision)
        .bind(&pointer.digest.as_bytes()[..])
        .execute(&self.pool)
        .await
        .expect("the row selects the pointer");
    }

    /// As [`hold`], for this server's queue.
    ///
    /// # Panics
    /// As [`hold`].
    async fn hold(&self) -> Transaction<'static, Postgres> {
        hold(&self.pool).await
    }

    /// As [`held`], for this server's queue.
    ///
    /// # Panics
    /// As [`held`].
    async fn held(&self) -> i32 {
        held(&self.pool).await
    }

    /// As [`lose`], for this server's queue.
    ///
    /// # Panics
    /// As [`lose`].
    async fn lose(&self, worker: Worker, gate: Transaction<'static, Postgres>) {
        lose(&self.pool, worker.kill(), gate).await;
    }

    /// Let a worker claim `execution` until it logs that its state is refused
    /// with `code` because of `reason`, and prove the refusal cost nothing.
    ///
    /// # Panics
    /// Panics when the claim is not refused so, or spends an attempt, calls
    /// the model, invokes a tool, or changes the selection, the deadline or
    /// the outcome.
    async fn refused(&self, logs: &LogCapture, execution: ExecutionId, code: &str, reason: &str) {
        let refusals = || {
            let id = execution.to_string();
            let count = |what: &str| {
                let text = logs.text();
                let lines = text.lines();
                lines
                    .filter(|line| line.contains(what) && line.contains(&id))
                    .count()
            };
            (count(code), count(reason))
        };
        let (before, calls, seen) = (self.row(execution).await, self.calls().await, refusals());
        let tools = self.tools().await;
        let worker = self.worker();
        let deadline = tokio::time::Instant::now() + WAIT;
        while refusals().0 <= seen.0 || refusals().1 <= seen.1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the claim is refused with {code} because of {reason}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        worker.stop().await;
        let after = self.row(execution).await;
        assert!(
            matches!(after.status.as_str(), "pending" | "retrying"),
            "the refused claim is released: {after:?}"
        );
        assert_eq!(after.attempts, before.attempts, "no attempt is spent");
        assert_eq!(after.selected(), before.selected(), "the selection is kept");
        assert_eq!(after.created_at, before.created_at, "the deadline is kept");
        assert_eq!(after.result_id, None, "nothing is settled");
        assert_eq!(self.calls().await, calls, "nothing is dispatched");
        assert_eq!(self.tools().await, tools, "no tool runs");
    }

    /// Wait until `execution` is parked for its approval after recording
    /// more than revision `past`, and return its row.
    async fn parked(&self, execution: ExecutionId, past: i64) -> QueueRow {
        self.until(execution, |row| {
            matches!(row.status.as_str(), "pending" | "retrying") && row.accepted_revision > past
        })
        .await
    }

    /// The stored history of `execution`, read as the SYSTEM principal a
    /// worker reads it as.
    ///
    /// # Panics
    /// Panics when the tenant has no SYSTEM principal.
    async fn history(&self, execution: ExecutionId) -> StoredHistory {
        let row = self.row(execution).await;
        self.history_of(HistoryKey {
            tenant: self.server.data_tenant_id(),
            execution,
            admission_at: row.admission_at,
        })
        .await
    }

    /// As [`Self::history`], for the frames stored under exactly `key`.
    ///
    /// # Panics
    /// Panics when the tenant has no SYSTEM principal.
    async fn history_of(&self, key: HistoryKey) -> StoredHistory {
        self.history_within(key, ByteLedger::new(u64::MAX)).await
    }

    /// As [`Self::history_of`], charging every read to `memory`. It may read
    /// what was published of the execution too.
    ///
    /// # Panics
    /// Panics when the tenant has no SYSTEM principal.
    async fn history_within(&self, key: HistoryKey, memory: ByteLedger) -> StoredHistory {
        let mut conn = self
            .server
            .tenant_conn_for(key.tenant)
            .await
            .expect("tenant connection opens");
        let system = system_principal_id(&mut conn)
            .await
            .expect("the SYSTEM principal reads")
            .expect("a SYSTEM principal");
        conn.commit().await.expect("the read commits");
        StoredHistory::new(
            Leased::query_of(
                &self.server,
                PrincipalId::new(system),
                ["execution_history", "executions"],
            )
            .await,
            key,
            memory,
        )
    }

    /// The history `pointer` ends for `execution`, folded from the stored
    /// frames.
    ///
    /// # Panics
    /// Panics when it cannot be read or is not valid.
    async fn folded(&self, execution: ExecutionId, pointer: Pointer) -> History {
        let row = self.row(execution).await;
        let frames = self
            .history(execution)
            .await
            .frames(pointer.revision)
            .await
            .unwrap_or_else(|error| panic!("{execution} at {pointer:?} is unread: {error}"));
        let key = HistoryKey {
            tenant: self.server.data_tenant_id(),
            execution,
            admission_at: row.admission_at,
        };
        let ledger = ByteLedger::new(u64::MAX);
        let mut reader = HistoryReader::new(&ledger, &[(key, pointer)]).expect("the reader starts");
        for frame in frames {
            reader.push(frame);
        }
        let (_, history) = reader.finish().next().expect("one history");
        history.unwrap_or_else(|error| panic!("{execution} at {pointer:?} is invalid: {error}"))
    }

    /// Store `frames` in the server's Scribe as a writer would.
    async fn store(&self, frames: &[Frame<'_>]) {
        let principal = PrincipalId::new(Uuid::now_v7());
        let owner = FrameOwner {
            parent: self.service.clone(),
            attribution: Attribution::new(principal, principal),
            activity: None,
        };
        StoredHistory::store(self.server.state().bifrost.scribe_outbox(), &owner, frames).await;
    }

    /// Store the withheld batches of `fault` but the last `kept`.
    ///
    /// # Panics
    /// Panics when Scribe refuses one or there are none to store.
    async fn restore(&self, fault: &PublicationFault, kept: usize) -> usize {
        let scribe = self.server.state().bifrost.scribe().expect("a Scribe");
        fault
            .restore(scribe.scribe().as_ref(), kept)
            .await
            .expect("Scribe accepts the withheld batches")
    }

    /// How many rows Scribe has published into verification `table`.
    ///
    /// # Panics
    /// Panics when its published files cannot be read.
    async fn rows_stored(&self, table: &str) -> u64 {
        let tenant = self.server.data_tenant_id();
        self.server
            .published_hot_files_for_test(tenant, "bifrost.verification", table)
            .await
            .expect("published files read")
            .iter()
            .map(|file| file.row_count)
            .sum()
    }

    /// Requests the model answered so far.
    ///
    /// # Panics
    /// Panics when requests are not recorded.
    async fn calls(&self) -> usize {
        self.model
            .received_requests()
            .await
            .expect("requests are recorded")
            .len()
    }

    /// Every tool a worker ran so far, by name: each run is authorized and
    /// audited immediately before it starts, whatever the model or the
    /// history says of it.
    ///
    /// # Panics
    /// Panics when the audit does not settle or cannot be read.
    async fn tools(&self) -> Vec<String> {
        self.server
            .await_audit_retained()
            .await
            .expect("audit is retained");
        let mut tools: Vec<String> = self
            .server
            .retained_audit_records(
                self.server.data_tenant_id(),
                "resource",
                "operation = 'verification.tool.invoke' AND outcome = 'allowed'",
            )
            .await
            .expect("retained audit reads")
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        tools.sort();
        tools
    }

    /// Wait until the workers' outboxes delivered `writes` runs of `fs.write`
    /// and `publishes` of `publish`, and prove no tool ran more often.
    ///
    /// # Panics
    /// Panics when other tools ran, or these did not run exactly so often.
    async fn ran(&self, writes: usize, publishes: usize) {
        let expected = [vec!["fs.write"; writes], vec!["publish"; publishes]].concat();
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let tools = self.tools().await;
            if tools.len() >= expected.len() || tokio::time::Instant::now() >= deadline {
                assert_eq!(tools, expected, "each tool runs once per execution");
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Send `request` as `jwt` and return its status and JSON body.
    ///
    /// # Panics
    /// Panics when the route does not answer with JSON.
    async fn send(
        &self,
        jwt: &str,
        request: (Method, String),
        body: &Value,
    ) -> (StatusCode, Value) {
        let response = self
            .server
            .oneshot_authenticated(
                jwt,
                Request::builder()
                    .method(request.0)
                    .uri(request.1)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request builds"),
            )
            .await
            .expect("the route responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("the body reads");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// What inspection serves of `execution`.
    async fn inspect(&self, execution: ExecutionId) -> (StatusCode, Value) {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
        self.send(&self.editor, (Method::GET, uri), &Value::Null)
            .await
    }

    /// Approve the one pending occurrence of `execution` and return the
    /// receipt.
    ///
    /// # Panics
    /// Panics when it lists none, the decision is refused, or the receipt
    /// names another occurrence, decision or person.
    async fn approve(&self, execution: ExecutionId) -> ApprovalReceipt {
        let (status, served) = self.inspect(execution).await;
        assert_eq!(status, StatusCode::OK, "{served}");
        let approval = served["approvals"][0]["approval_id"]
            .as_str()
            .unwrap_or_else(|| panic!("an approval is pending: {served}"));
        let uri = format!(
            "/v1/tenants/test-tenant-1/verification/executions/{execution}/approvals/{approval}"
        );
        let (status, receipt) = self
            .send(
                &self.approver,
                (Method::POST, uri),
                &json!({"decision": "approved"}),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        let receipt: ApprovalReceipt = serde_json::from_value(receipt).expect("a receipt");
        assert_eq!(receipt.approval_id.to_string(), approval);
        assert_eq!(receipt.status, ApprovalStatus::Approved);
        assert_eq!(receipt.actor_id, Some(self.approver_id));
        assert!(receipt.decided_at.is_some(), "{receipt:?}");
        receipt
    }

    /// Prove `execution` resumed on exactly the decision `receipt` returned:
    /// the recorded `history` holds its one occurrence and inspection serves
    /// the same decision.
    ///
    /// # Panics
    /// Panics when either names another approval, or none.
    async fn resumed_on(
        &self,
        execution: ExecutionId,
        history: &History,
        receipt: &ApprovalReceipt,
    ) {
        let recorded: Vec<_> = history
            .state
            .approvals
            .iter()
            .map(|approval| &approval.approval_id)
            .collect();
        assert_eq!(recorded, [&receipt.approval_id]);
        let (status, served) = self.inspect(execution).await;
        assert_eq!(status, StatusCode::OK, "{served}");
        let listed = served["approvals"].as_array().expect("approvals listed");
        assert_eq!(listed.len(), 1, "{served}");
        let receipt = serde_json::to_value(receipt).expect("the receipt serializes");
        for field in ["approval_id", "status", "actor_id", "decided_at", "reason"] {
            assert_eq!(listed[0][field], receipt[field], "{field} in {served}");
        }
    }

    /// Cancel `execution`.
    ///
    /// # Panics
    /// Panics when cancellation is refused.
    async fn cancel(&self, execution: ExecutionId) {
        let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}/cancel");
        let (status, answer) = self
            .send(&self.editor, (Method::POST, uri), &json!({}))
            .await;
        assert!(status.is_success(), "{status}: {answer}");
        assert_eq!(self.row(execution).await.status, "cancelled");
    }
}

/// A valid successor of `parent` that no worker wrote: its execution waited
/// for its input again.
///
/// # Panics
/// Panics when the fact or the revision does not fit.
fn successor(parent: &Chain) -> Candidate {
    let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
    let waiting = std::iter::once(SlotName::new("answer").expect("slot")).collect();
    assert!(facts.capture_if(&Fact::Waiting(Cow::Owned(waiting)), |_, _| true));
    parent.next(facts).expect("a successor revision")
}

/// What each recorded attempt spent of its tool budget: the step, its attempt
/// and the calls charged.
fn spent(history: &History) -> Vec<(&str, u32, u32)> {
    history
        .state
        .invocations
        .iter()
        .map(|record| {
            let producer = &record.producer;
            (
                producer.step_id.as_str(),
                producer.attempt,
                record.tool_calls_spent,
            )
        })
        .collect()
}

/// The state of `execution` without how long anything took, and with every
/// generated identity and instant replaced by its kind, so two executions of
/// one release compare by what they did.
///
/// # Panics
/// Panics when the state does not serialize.
fn done(execution: ExecutionId, history: &History) -> Value {
    /// Replace every identity and instant in `value` by its kind, and drop
    /// durations.
    fn plain(value: &mut Value) {
        match value {
            Value::String(text) if Uuid::parse_str(text).is_ok() => "id".clone_into(text),
            Value::String(text) if DateTime::parse_from_rfc3339(text).is_ok() => {
                "time".clone_into(text);
            }
            Value::Array(items) => items.iter_mut().for_each(plain),
            Value::Object(fields) => {
                fields.remove("duration_ms");
                fields.values_mut().for_each(plain);
            }
            _ => {}
        }
    }
    let state = serde_json::to_string(&history.state).expect("the state serializes");
    let state = state.replace(&execution.to_string(), "execution");
    let mut state = serde_json::from_str(&state).expect("the state is JSON");
    plain(&mut state);
    state
}

/// Losing the worker between recording work and parking it, on what becomes
/// the final claim, repeats nothing, and neither does losing the next one
/// between selecting an outcome and settling it.
///
/// The first worker selects its finished `review` and dies before it parks;
/// only the revision before the selected one is readable. The next claim, on
/// the last attempt, runs nothing, spends no attempt and moves no deadline,
/// whether the selected revision is missing or a genuine sibling stands in
/// its place. Once it is stored, a person approves, only `publish` runs, and
/// that worker dies after recording the outcome. The expired last claim is
/// completed with that same outcome and no further call. What is recorded
/// equals an execution nothing interrupted.
///
/// # Panics
/// Panics when a claim repeats work, resumes from anything but the selected
/// revision, or loses or changes the recorded outcome.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_worker_resumes_only_from_its_selected_history() {
    let logs = LogCapture::install_global().expect("the log capture installs");
    let site = Site::start(agent_turn).await;

    let gate = site.hold().await;
    let first = site.worker();
    first.fault.withhold_after(HISTORY, 1);
    let withheld = first.fault.clone();
    let execution = site.submit().await;
    site.held().await;
    let at_loss = site.row(execution).await;
    site.lose(first, gate).await;
    assert_eq!(at_loss.status, "running");
    assert_eq!(site.calls().await, 2, "`review` called and reported");
    site.ran(1, 0).await;
    let chosen = at_loss.selected();
    assert!(chosen.revision > 1, "{at_loss:?}");

    // Everything but the selected revision becomes readable, and the next
    // claim is the last one allowed.
    site.restore(&withheld, 1).await;
    site.change(
        execution,
        "attempts = max_attempts - 1, lease_expires_at = statement_timestamp()",
    )
    .await;
    let unavailable = "execution_state_unavailable";
    let invisible = "not fully visible";
    site.refused(&logs, execution, unavailable, invisible).await;
    let predecessor = Pointer {
        revision: chosen.revision - 1,
        digest: site
            .history(execution)
            .await
            .frames(chosen.revision)
            .await
            .expect("the readable history reads")
            .first()
            .expect("the predecessor is readable")
            .header
            .pointer
            .digest,
    };
    let parent = site.folded(execution, predecessor).await;
    let sibling = successor(&parent.chain);
    assert_eq!(sibling.pointer().revision, chosen.revision);
    site.store(&sibling.frames().collect::<Vec<_>>()).await;
    site.refused(&logs, execution, unavailable, invisible).await;
    let kept = site.row(execution).await;
    assert_eq!(kept.attempts, kept.max_attempts - 1, "no attempt is spent");
    assert_eq!(kept.created_at, at_loss.created_at, "the deadline is kept");

    assert_eq!(site.restore(&withheld, 0).await, 1, "the selected revision");
    let before = site.folded(execution, chosen).await;
    assert_eq!(spent(&before), REVIEWED, "no refusal charged the budget");
    let receipt = site.approve(execution).await;
    let gate = site.hold().await;
    let second = site.worker();
    site.until(execution, |row| {
        row.status == "running" && row.accepted_revision > chosen.revision
    })
    .await;
    site.held().await;
    let selected = site.row(execution).await;
    site.lose(second, gate).await;
    assert_eq!(site.calls().await, 4, "only `publish` ran");
    site.ran(1, 1).await;
    assert_eq!(selected.attempts, selected.max_attempts, "{selected:?}");
    let decided = site.folded(execution, selected.selected()).await;
    assert_eq!(
        decided.state.invocations[..before.state.invocations.len()],
        before.state.invocations[..],
        "recorded work, receipts and spend are kept"
    );
    assert_eq!(spent(&decided), RELEASED);
    let published: Vec<_> = decided
        .state
        .publications
        .iter()
        .map(|accepted| accepted.publication.name.as_str())
        .collect();
    assert_eq!(published, ["notes"], "published once");
    site.resumed_on(execution, &decided, &receipt).await;
    let terminal = decided.state.terminal.clone().expect("an outcome");
    let undecided = site.published(execution).await;
    assert!(
        undecided.iter().all(|row| row["result_id"].is_none()),
        "an outcome nothing settled is published: {undecided:?}"
    );

    site.change(execution, "lease_expires_at = statement_timestamp()")
        .await;
    let third = site.worker();
    let settled = site.until(execution, |row| row.status == "completed").await;
    assert_eq!(settled.result_id, Some(terminal.result_id.as_uuid()));
    assert_eq!(settled.selected(), selected.selected());
    assert_eq!(site.calls().await, 4, "nothing is judged again");
    site.cleared(execution).await;
    let published = site.current(execution).await;
    assert_eq!(
        published.terminal,
        Some(Terminal {
            selected: Some(selected.selected()),
            disposition: Disposition::Won(Won {
                result_id: terminal.result_id,
                verdict: terminal.outcome.verdict,
                started_at: terminal.started_at.trunc_subsecs(6),
                ended_at: terminal.ended_at.trunc_subsecs(6),
            }),
        }),
        "the recorded outcome is what is published"
    );
    site.resumed_on(execution, &decided, &receipt).await;

    let uninterrupted = site.submit().await;
    site.parked(uninterrupted, 0).await;
    let receipt = site.approve(uninterrupted).await;
    let other = site
        .until(uninterrupted, |row| row.status == "completed")
        .await;
    third.stop().await;
    assert_eq!(site.calls().await, 8);
    site.ran(2, 2).await;
    let straight = site.folded(uninterrupted, other.selected()).await;
    site.resumed_on(uninterrupted, &straight, &receipt).await;
    assert_eq!(spent(&straight), RELEASED, "the same budget is consumed");
    assert_eq!(
        done(execution, &decided),
        done(uninterrupted, &straight),
        "an interrupted execution records what an uninterrupted one does"
    );
    site.server.shutdown().await.expect("the server stops");
}

/// A submission whose target is not a Verifier is accepted and settled as
/// refused with its own admission instant. It selects no progress, and its
/// input is not stored.
///
/// # Panics
/// Panics when the refusal is lost, selects progress, or its input is stored.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_target_settles_without_an_input() {
    let site = Site::start(agent_turn).await;
    let request = json!({
        "verifier_card_uid": site.service,
        "card_uid": site.service,
        "inputs": {"answer": {"kind": "json", "value": 1}},
    });
    let before = Utc::now();
    let (status, accepted) = enqueue(&site.server, &site.editor, &request, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    let (status, code, admission_at, revision): (
        String,
        Option<String>,
        DateTime<Utc>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT status, error->>'code', admission_at, accepted_revision \
         FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&site.pool)
    .await
    .expect("the refusal is a row");
    assert_eq!(status, "errored");
    assert_eq!(
        code.as_deref(),
        Some("WYRD_VERIFICATION_400_INVALID_TARGET")
    );
    assert!(
        (before..=Utc::now()).contains(&admission_at),
        "{admission_at}"
    );
    assert_eq!(revision, None, "nothing is selected");

    // An accepted sibling shows the read sees what is stored.
    let sibling = site.submit_to(&site.assertion).await;
    site.server.flush_bifrost().await.expect("inputs publish");
    let rows = site
        .server
        .retained_system_records(
            site.server.data_tenant_id(),
            format!(
                "SELECT execution_id FROM bifrost.verification.execution_history \
                 WHERE execution_id IN ('{execution}', '{sibling}')"
            ),
        )
        .await
        .expect("stored rows read");
    assert_eq!(rows, [[Some(sibling.to_string())]]);
    site.server.shutdown().await.expect("the server stops");
}
