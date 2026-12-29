//! Groups selected from published lifecycles and stored history.
//!
//! The server runs no worker of its own. A test starts one only to publish or
//! run sources, with every group still held, and stops it before it brings a
//! group due and runs the pass itself.

use std::cell::Cell;

use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tracing::Instrument as _;
use vala_verify_history::{
    FRAME_BYTES, GroupSelector, HistoryKey, HistoryReader, Pointer, Source, SourceRef,
};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::submissions::SubmissionSink;
use wyrd_server_verification::{FrameOwner, StoredHistory};
use wyrd_spec::auth::{Attribution, Sha256Hex};
use wyrd_spec::ids::VerificationResultId;
use wyrd_testing::StatementCapture;
use wyrd_testing::server_journeys::github_pr::expire_receipts;

use super::*;
use crate::pg_durable_verifier_work::selected_progress::reads::opened;
use crate::pg_durable_verifier_work::selected_progress::{hold, lose};
use crate::pg_verification_routes::user;
use crate::pg_verification_runtime::Harness;

/// The table every recorded revision is stored in.
const HISTORY: &str = "bifrost.verification.execution_history";
/// The table every published lifecycle version is stored in.
const EXECUTIONS: &str = "bifrost.verification.executions";
/// The span one group's sources are selected in.
const SELECT: &str = "verification.group.select";
/// The span a measured detail request is sent in.
const DETAIL: &str = "detail.request";

/// One group execution as its queue row holds it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
struct Grouped {
    /// The execution.
    execution_id: Uuid,
    /// Queue status.
    status: String,
    /// Its admission instant, which names its history's bucket.
    admission_at: DateTime<Utc>,
    /// Selected revision, its input.
    accepted_revision: Option<i64>,
    /// Digest of that revision.
    accepted_digest: Option<Vec<u8>>,
}

/// One worker process with its own outbox.
struct Worker {
    /// Faults on what it writes to Scribe.
    fault: PublicationFault,
    /// Stops it.
    stop: CancellationToken,
    /// Its supervised task.
    task: JoinHandle<()>,
}

impl Worker {
    /// Lose the process with everything it holds in memory.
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
        tokio::time::timeout(VISIBLE, self.task)
            .await
            .expect("the worker drains")
            .expect("the worker does not panic");
    }
}

/// A Service whose turns each record one fact, and whose group Verifier judges
/// the latest.
struct Facts {
    /// The Service's access token.
    token: String,
    /// The Verifier each turn is supplied to.
    turn: CardUid,
    /// The Agent each turn judges.
    agent: CardUid,
}

/// The support Service, whose groups each test selects itself.
struct Selecting {
    /// The Service and its server.
    support: Support,
    /// Superuser access to the queue.
    pool: PgPool,
}

impl Selecting {
    /// Start the server with the support Service.
    ///
    /// # Panics
    /// Panics when the server does not start or a fixture fails.
    async fn start() -> Self {
        let server = Box::pin(WyrdTestServer::builder().start_bound()).await;
        Self::on(server.expect("bound server starts")).await
    }

    /// Install the support Service on `server`.
    ///
    /// # Panics
    /// Panics when a fixture fails.
    async fn on(server: WyrdTestServer) -> Self {
        let pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        Self {
            support: Support::install(server).await,
            pool,
        }
    }

    /// The same Service on a restarted server: a new process over the same
    /// database and Bifrost storage.
    ///
    /// # Panics
    /// Panics when the server does not restart.
    async fn restarted(self) -> Self {
        let Self { support, pool } = self;
        let restarted = support.server.restart_bound(WyrdTestServer::builder());
        let server = Box::pin(restarted).await.expect("the server restarts");
        Self {
            support: Support { server, ..support },
            pool,
        }
    }

    /// Wait until a statement containing `sql` waits for a lock in this site's
    /// database, whose server parallel tests share.
    ///
    /// # Panics
    /// Panics when none ever does.
    async fn waiting(&self, sql: &str) {
        until("the statement never waits", async || {
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE datname = current_database()
                                   AND pid <> pg_backend_pid() AND wait_event_type = 'Lock'
                                   AND strpos(query, $1) > 0)",
            )
            .bind(sql)
            .fetch_one(&self.pool)
            .await
            .expect("activity reads")
        })
        .await;
    }

    /// Start a worker sweeping publications every `poll`, which gives an
    /// execution five minutes from its creation.
    ///
    /// # Panics
    /// Panics when the runtime does not compose.
    fn worker(&self, poll: Duration) -> Worker {
        let fault = PublicationFault::default();
        let runtime =
            VerificationRuntime::builder(self.support.server.state().verification_state())
                .limits(RuntimeLimits {
                    poll_interval: poll,
                    execution_timeout: Duration::from_mins(5),
                    ..Harness::limits()
                })
                .publication_fault(fault.clone())
                .build()
                .expect("the runtime composes");
        let stop = CancellationToken::new();
        let task = tokio::spawn(runtime.run(stop.clone()));
        Worker { fault, stop, task }
    }

    /// Ask the server to verify `turn` of `group` through `path`, `enqueue` or
    /// `execute`, as the Service.
    async fn ask(&self, path: &str, group: &str, turn: &Value) -> (StatusCode, Value) {
        self.ask_as(path, group, turn, None).await
    }

    /// As [`Self::ask`], under the `Idempotency-Key` `key` when set.
    async fn ask_as(
        &self,
        path: &str,
        group: &str,
        turn: &Value,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let body = json!({
            "verifier_card_uid": self.support.turn_check,
            "card_uid": self.support.agent,
            "group_id": group,
            "inputs": {"turn": {"kind": "json", "value": turn}},
        });
        let path = format!("verification/{path}");
        self.post(&self.support.service, &path, &body, key).await
    }

    /// Post `body` to `path` of the tenant as `jwt`, under `key` when set.
    async fn post(
        &self,
        jwt: &str,
        path: &str,
        body: &Value,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/tenants/test-tenant-1/{path}"))
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        let request = request.body(Body::from(body.to_string())).expect("builds");
        self.support.send(jwt, request).await
    }

    /// How many whole inputs Scribe has stored.
    ///
    /// # Panics
    /// Panics when the history cannot be read.
    async fn inputs(&self) -> usize {
        let server = &self.support.server;
        let inputs = format!("SELECT digest FROM {HISTORY} WHERE sequence = 0 AND ordinal = 0");
        let stored = server.retained_system_records(server.data_tenant_id(), inputs);
        stored.await.expect("the history reads").len()
    }

    /// Set the turn Verifier's Card `status` and wait until this server's
    /// targets follow it.
    ///
    /// # Panics
    /// Panics when the update fails or never reaches the server.
    async fn target_status(&self, status: &str) {
        let targets = self.queue().verifier_cards();
        let before = targets.invalidations();
        sqlx::query("UPDATE wyrd.cards SET status = $2 WHERE card_uid = $1")
            .bind(self.support.turn_check.as_uuid())
            .bind(status)
            .execute(&self.pool)
            .await
            .expect("the Card's status changes");
        until("the change never reaches the server", async || {
            targets.invalidations() != before
        })
        .await;
    }

    /// Declare `input`, whose turns `turn` verifies, with its groups held.
    ///
    /// # Panics
    /// Panics when it does not declare or names no such Verifier.
    async fn facts(&self, input: &DeclarationInput, turn: &str) -> Facts {
        let server = &self.support.server;
        let receipt = submit(server, &self.support.admin, input).await;
        let token = credential(server, &receipt).await;
        hold_groups(server).await;
        let uid = |name: &str| {
            let mut cards = receipt.outcomes.iter().map(|outcome| &outcome.card_ref);
            let card = cards.find(|card| card.name.as_str() == name);
            card.and_then(|card| card.uid.clone())
                .expect("the receipt names the Card")
        };
        Facts {
            token,
            turn: uid(turn),
            agent: uid("assistant-agent"),
        }
    }

    /// Enqueue a turn of `group` that records `fact`, as the Service.
    ///
    /// # Panics
    /// Panics when it is not accepted.
    async fn record(&self, facts: &Facts, group: &str, fact: &Value) -> ExecutionId {
        let body = json!({
            "verifier_card_uid": facts.turn,
            "card_uid": facts.agent,
            "group_id": group,
            "inputs": {"fact": {"kind": "json", "value": fact}},
        });
        let (status, accepted) = self
            .post(&facts.token, "verification/enqueue", &body, None)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        serde_json::from_value(accepted["execution_id"].clone()).expect("an execution ID")
    }

    /// What `view` of `execution`, `/details` or `/invocations`, answers the
    /// admin.
    ///
    /// # Panics
    /// Panics when it is refused.
    async fn view(&self, execution: ExecutionId, view: &str) -> Value {
        let request = Request::builder()
            .uri(format!(
                "/v1/tenants/test-tenant-1/verification/executions/{execution}{view}"
            ))
            .body(Body::empty())
            .expect("builds");
        let (status, body) = self.support.send(&self.support.admin, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// The attempts of step `step` that `execution` recorded.
    ///
    /// # Panics
    /// Panics when its invocations are refused.
    async fn attempts(&self, execution: ExecutionId, step: &str) -> Vec<Value> {
        let page = self.view(execution, "/invocations").await;
        let items = page["items"].as_array().expect("an invocation page");
        let producers = items.iter().map(|item| item["producer"].clone());
        producers
            .filter(|producer| producer["step_id"] == step)
            .collect()
    }

    /// Enqueue `turn` of `group` and return its execution, already queued.
    ///
    /// # Panics
    /// Panics when it is not accepted.
    async fn turn(&self, group: &str, turn: Value) -> ExecutionId {
        let (status, accepted) = self.ask("enqueue", group, &turn).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        serde_json::from_value(accepted["execution_id"].clone()).expect("an execution ID")
    }

    /// Keep every waiting execution from being claimed for an hour.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn postpone(&self) {
        sqlx::query(
            "UPDATE wyrd.verification_queue
                SET next_attempt_at = statement_timestamp() + INTERVAL '1 hour'
              WHERE status IN ('pending', 'retrying')",
        )
        .execute(&self.pool)
        .await
        .expect("the waiting rows are postponed");
    }

    /// Let `execution` be claimed now.
    ///
    /// # Panics
    /// Panics when it is not queued.
    async fn resume(&self, execution: ExecutionId) {
        let resumed = sqlx::query(
            "UPDATE wyrd.verification_queue SET next_attempt_at = statement_timestamp()
              WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .execute(&self.pool)
        .await
        .expect("the row resumes");
        assert_eq!(resumed.rows_affected(), 1);
    }

    /// The server's queue writer.
    fn queue(&self) -> &SubmissionSink {
        self.support
            .server
            .state()
            .verification
            .submissions()
            .sink()
    }

    /// Whether `execution` completed.
    ///
    /// # Panics
    /// Panics when it is not queued.
    async fn completed(&self, execution: ExecutionId) -> bool {
        let status: String = sqlx::query_scalar(
            "SELECT status FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("the row reads");
        status == "completed"
    }

    /// Wait until every committed lifecycle version was acknowledged.
    ///
    /// # Panics
    /// Panics when one never is.
    async fn cleared(&self) {
        until("a version is never acknowledged", async || {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM wyrd.verification_queue WHERE publication_pending",
            )
            .fetch_one(&self.pool)
            .await
            .expect("the queue reads")
                == 0
        })
        .await;
    }

    /// Publish what the queue holds without running any of it.
    ///
    /// # Panics
    /// Panics when a version is never acknowledged.
    async fn publish(&self) {
        self.postpone().await;
        let worker = self.worker(Harness::limits().poll_interval);
        self.cleared().await;
        worker.stop().await;
    }

    /// Run and publish `executions`, and nothing else that waits.
    ///
    /// # Panics
    /// Panics when one does not complete or is never published.
    async fn run(&self, executions: &[ExecutionId]) {
        self.publish().await;
        for execution in executions {
            self.resume(*execution).await;
        }
        let worker = self.worker(Harness::limits().poll_interval);
        for execution in executions {
            until("a source never completes", async || {
                self.completed(*execution).await
            })
            .await;
        }
        self.cleared().await;
        worker.stop().await;
    }

    /// Bring `group`'s pending row due at `due`, scheduling it first when it
    /// was consumed.
    ///
    /// # Panics
    /// Panics when the group does not end up with one pending row.
    async fn due_at(&self, group: &str, due: DateTime<Utc>) {
        let mut conn = self.support.conn().await;
        VerifierExecutionQueue::default()
            .record_group_activity(&mut conn, &[self.support.activity(group)])
            .await
            .expect("activity records");
        conn.commit().await.expect("the activity commits");
        self.move_due(group, due).await;
    }

    /// Move `group`'s pending row to `due`, scheduling nothing.
    ///
    /// # Panics
    /// Panics when the group does not have one pending row.
    async fn move_due(&self, group: &str, due: DateTime<Utc>) {
        let mut conn = self.support.conn().await;
        let changed = sqlx::query(
            "UPDATE wyrd.verification_group_pending SET due_at = $2 WHERE group_id = $1",
        )
        .bind(group)
        .bind(due)
        .execute(&mut **conn.transaction())
        .await
        .expect("the due time moves");
        assert_eq!(changed.rows_affected(), 1);
        conn.commit().await.expect("the due time commits");
    }

    /// Run one group pass of a new scheduler, and store what it staged.
    ///
    /// # Panics
    /// Panics when the pass or an admission fails.
    async fn pass(&self) -> Vec<GroupHandoff> {
        let scheduler = self.support.scheduler(&Arc::new(Semaphore::new(4)));
        let handed = scheduler.group_pass(&CancellationToken::new()).await;
        self.settle().await;
        handed.expect("the pass runs")
    }

    /// Wait until everything staged is acknowledged, and everything offered
    /// for admission decided.
    ///
    /// # Panics
    /// Panics when it does not settle.
    async fn settle(&self) {
        let settled = self.support.server.settle_bifrost_outbox().await;
        settled.expect("staged writes settle");
    }

    /// Hand `group` off at `due` and return the new execution.
    ///
    /// # Panics
    /// Panics when the pass creates no new execution, or leaves the group
    /// pending.
    async fn hand_off(&self, group: &str, due: DateTime<Utc>) -> ExecutionId {
        self.due_at(group, due).await;
        self.consume(group).await
    }

    /// Hand the due `group` off and return the new execution, which a running
    /// worker's own scheduler may have created first.
    ///
    /// # Panics
    /// As [`Self::hand_off`].
    async fn consume(&self, group: &str) -> ExecutionId {
        let handed = self.pass().await;
        // An acknowledged input is offered for admission just after it leaves
        // the outbox, so a settled outbox does not mean it was admitted.
        until("the group is never consumed", async || {
            self.generation(group).await.is_none()
        })
        .await;
        let grouped = self.grouped(group).await;
        let newest = grouped.last().expect("the handoff created one");
        let newest = ExecutionId::new(newest.execution_id).expect("a stored execution ID");
        match handed[..] {
            [GroupHandoff::Enqueued(execution)] => assert_eq!(execution, newest),
            [] => {}
            _ => panic!("no new execution: {handed:?}"),
        }
        newest
    }

    /// The generation of `group`'s pending row, if it is pending.
    ///
    /// # Panics
    /// Panics when several bindings hold it.
    async fn generation(&self, group: &str) -> Option<Uuid> {
        let rows = self.support.generations(group).await;
        assert!(rows.len() <= 1, "one binding: {rows:?}");
        rows.first().map(|(_, generation, _)| *generation)
    }

    /// The group executions of `group`, oldest first.
    ///
    /// # Panics
    /// Panics when the queue cannot be read.
    async fn grouped(&self, group: &str) -> Vec<Grouped> {
        sqlx::query_as(
            "SELECT execution_id, status, admission_at, accepted_revision, accepted_digest
               FROM wyrd.verification_queue
              WHERE origin = 'group' AND group_id = $1 ORDER BY created_at, execution_id",
        )
        .bind(group)
        .fetch_all(&self.pool)
        .await
        .expect("the queue reads")
    }

    /// The stored history of group execution `execution`, where its queue row
    /// says it is, and the input that row was admitted with.
    ///
    /// # Panics
    /// Panics when the execution is not queued at an input.
    async fn stored(
        &self,
        group: &str,
        execution: ExecutionId,
    ) -> (StoredHistory, HistoryKey, Pointer) {
        let rows = self.grouped(group).await;
        let row = rows
            .iter()
            .find(|row| row.execution_id == execution.as_uuid())
            .unwrap_or_else(|| panic!("{execution} is not queued: {rows:?}"));
        let digest = row.accepted_digest.as_deref().expect("a selected input");
        let digest: [u8; 32] = digest.try_into().expect("a digest");
        let input = Pointer {
            revision: row.accepted_revision.expect("a selected revision"),
            digest: Sha256Hex::from(digest),
        };
        assert_eq!(input.revision, 0, "a group is admitted at its input");
        let key = HistoryKey {
            tenant: self.support.server.data_tenant_id(),
            execution,
            admission_at: row.admission_at,
        };
        (self.history(key).await, key, input)
    }

    /// A reader of what is stored at `key`, granted both execution tables.
    ///
    /// # Panics
    /// Panics when the tenant's SYSTEM principal may not read them.
    async fn history(&self, key: HistoryKey) -> StoredHistory {
        let state = self.support.server.state();
        let tables = ["execution_history", "executions"]
            .map(|table| TableRef::new(BifrostNamespace::Verification, table));
        let read = SystemReadAuthority::resolve(
            &state.bifrost,
            &state.postgres,
            key.tenant,
            Some(self.system().await),
            &tables,
        )
        .await
        .expect("SYSTEM read authority resolves");
        let query = AuthorizedQueryRunner::new(
            Arc::clone(&state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        StoredHistory::new(query, key, ByteLedger::new(u64::MAX))
    }

    /// Store the input of `source` again as admitted `days` after it was, or
    /// before it when negative and then ingested as long ago, and return the
    /// day it is stored under.
    ///
    /// # Panics
    /// Panics when the source or its input cannot be read or stored.
    async fn readmit(&self, source: ExecutionId, days: i64) -> String {
        let admission_at: DateTime<Utc> = sqlx::query_scalar(
            "SELECT admission_at FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(source.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("the source reads");
        let key = HistoryKey {
            tenant: self.support.server.data_tenant_id(),
            execution: source,
            admission_at,
        };
        let input = self.history(key).await.frames(0).await;
        let mut input = input.expect("the input reads");
        assert!(!input.is_empty(), "{source} has a stored input");
        let admission_at = admission_at + chrono::TimeDelta::days(days);
        for frame in &mut input {
            frame.header.key.admission_at = admission_at;
        }
        let principal = self.system().await;
        let owner = FrameOwner {
            parent: self.support.owner.clone(),
            attribution: Attribution::new(principal, principal),
            activity: None,
        };
        let scribe = self.support.server.bifrost_scribe().expect("a Scribe");
        let ago = u64::try_from(-days).unwrap_or_default();
        scribe.shift_receipt_clock_back_for_test(Duration::from_hours(24 * ago));
        let outbox = self.support.server.state().bifrost.scribe_outbox();
        StoredHistory::store(outbox, &owner, &input).await;
        scribe.shift_receipt_clock_back_for_test(Duration::ZERO);
        admission_at
            .format("/partition_start=%Y-%m-%dT")
            .to_string()
    }

    /// The selection group execution `execution` was admitted with, folded
    /// from the stored input its queue row selects.
    ///
    /// # Panics
    /// Panics when the row selects no whole, valid group input.
    async fn selection(&self, group: &str, execution: ExecutionId) -> GroupSelector {
        let (stored, key, input) = self.stored(group, execution).await;
        let ledger = ByteLedger::new(u64::MAX);
        let frames = stored.frames(0).await.expect("the input reads");
        let mut reader = HistoryReader::new(&ledger, &[(key, input)]).expect("the reader starts");
        for frame in frames {
            reader.push(frame);
        }
        let (_, history) = reader.finish().next().expect("one history");
        let admission = history.expect("the selected input is valid").admission;
        assert_eq!(
            admission.identity.group_id.as_ref().map(GroupId::as_str),
            Some(group)
        );
        let Some(Source::Group(selector)) = admission.source else {
            panic!("no group selection: {:?}", admission.source);
        };
        selector
    }

    /// The tenant's SYSTEM principal.
    ///
    /// # Panics
    /// Panics when it has none.
    async fn system(&self) -> PrincipalId {
        let mut conn = self.support.conn().await;
        let system = system_principal_id(&mut conn).await.expect("SYSTEM reads");
        PrincipalId::new(system.expect("the tenant has SYSTEM"))
    }

    /// When Scribe ingested each stored row of `execution`'s end, earliest
    /// first.
    ///
    /// # Panics
    /// Panics when the table cannot be read or holds another type.
    async fn ends(&self, execution: ExecutionId) -> Vec<DateTime<Utc>> {
        let rows = self
            .support
            .server
            .retained_system_records(
                self.support.server.data_tenant_id(),
                format!(
                    "SELECT CAST(CAST(wyrd_ingested_at AS BIGINT) AS VARCHAR) AS at FROM {EXECUTIONS} \
                     WHERE execution_id = '{execution}' AND result_id IS NOT NULL \
                     ORDER BY wyrd_ingested_at"
                ),
            )
            .await
            .expect("the lifecycle reads");
        rows.into_iter()
            .flatten()
            .map(|micros| {
                let micros = micros.expect("an instant").parse().expect("microseconds");
                DateTime::from_timestamp_micros(micros).expect("a valid instant")
            })
            .collect()
    }

    /// PostgreSQL's clock.
    ///
    /// # Panics
    /// Panics when it cannot be read.
    async fn now(&self) -> DateTime<Utc> {
        let now = sqlx::query_scalar("SELECT clock_timestamp()");
        now.fetch_one(&self.pool).await.expect("the clock reads")
    }

    /// The result `execution` settled with.
    ///
    /// # Panics
    /// Panics when it settled without one.
    async fn result(&self, execution: ExecutionId) -> VerificationResultId {
        let result: Uuid = sqlx::query_scalar(
            "SELECT result_id FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("a settled result");
        VerificationResultId::new(result).expect("a result ID")
    }
}

/// Check that both slots of `selector` list exactly `sources`, in order.
///
/// # Panics
/// Panics when either differs or another slot is selected.
fn lists(selector: &GroupSelector, sources: &[(ExecutionId, Option<VerificationResultId>)]) {
    let sources: Vec<_> = sources
        .iter()
        .map(|&(execution_id, result_id)| SourceRef {
            execution_id,
            result_id,
        })
        .collect();
    let slots: Vec<_> = selector.slots.keys().map(SlotName::as_str).collect();
    assert_eq!(slots, ["answered", "turns"]);
    for (slot, selection) in &selector.slots {
        assert_eq!(selection.executions, sources, "{slot}");
    }
}

/// Check that `details` serves exactly `turns` and `answered` as the two slots
/// of a conversation's group.
///
/// # Panics
/// Panics when either differs or another slot is served.
fn evidenced(details: &Value, turns: &[Value], answered: &[Value]) {
    assert_eq!(
        details["outcome"]["evidence"],
        json!({
            "turns": {"kind": "json", "value": turns},
            "answered": {"kind": "json", "value": answered},
        }),
        "{details}"
    );
}

/// A due group's selection is admitted once, whatever interrupts it. An input
/// Scribe refuses, and an admission whose transaction is lost before it
/// commits, leave the pending generation as it was. While the admission
/// waits, a second scheduler prepares the same generation, as one that never
/// learned of the commit would, and another turn arrives. One execution
/// commits, holding only what was selected. The turn's newer generation
/// survives it and hands off a cumulative second snapshot. Both commits lose
/// their reply, so each admission is offered again after it was committed:
/// neither adds an execution, and the first leaves the newer generation.
///
/// Both published jobs are then removed and the server restarts. Selecting the
/// same stored turns again names the second execution, still the binding's
/// latest, and queues nothing. Activity that arrives while that is decided
/// stays pending.
///
/// # Panics
/// Panics when anything is admitted or consumed early, the generation admits
/// two executions, a committed admission is never offered again, a removed
/// job's selection is admitted again, or the later activity is lost.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_selection_admits_its_generation_once() {
    let builder = WyrdTestServer::builder().with_verification_retirement_for_test();
    let server = Box::pin(builder.start_bound()).await;
    let site = Selecting::on(server.expect("bound server starts")).await;
    let first = site.turn("once", json!({"answer": "yes", "turn": 1})).await;
    site.publish().await;
    site.support.make_due().await;
    let original = site.support.generations("once").await;
    assert_eq!(original.len(), 1, "{original:?}");

    let scribe = site.support.server.bifrost_scribe().expect("a Scribe");
    scribe.set_decoded_request_limit_for_test(1);
    let refused = site.pass().await;
    scribe.set_decoded_request_limit_for_test(1 << 30);
    let [GroupHandoff::Enqueued(refused)] = refused[..] else {
        panic!("the due group hands off: {refused:?}");
    };
    assert_eq!(site.grouped("once").await, [], "nothing is admitted");
    assert_eq!(site.support.generations("once").await, original);

    let blocker = block_admission(&site.pool).await;
    let stop = CancellationToken::new();
    let mut offered = Vec::new();
    for _replica in 0..2 {
        let scheduler = site.support.scheduler(&Arc::new(Semaphore::new(4)));
        let handed = scheduler.group_pass(&stop).await.expect("the pass runs");
        let [GroupHandoff::Enqueued(execution)] = handed[..] else {
            panic!("the pending group hands off again: {handed:?}");
        };
        offered.push(execution);
    }
    assert!(!offered.contains(&refused), "each handoff is a new one");
    let lost = blocked_writer(&site.pool).await;
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(lost)
        .fetch_one(&site.pool)
        .await
        .expect("the backend is terminated");
    assert!(ended, "the lost transaction ended");
    while blocked_writer(&site.pool).await == lost {}
    assert_eq!(site.support.generations("once").await, original);

    let later = json!({"answer": "later", "turn": 2});
    let (second, ()) = tokio::join!(site.turn("once", later), async {
        until("the arriving turn is never scheduled", async || {
            site.support.generations("once").await != original
        })
        .await;
        site.queue().lose_next_candidate_reply();
        blocker.rollback().await.expect("the admission proceeds");
    });
    until("nothing is ever admitted", async || {
        !site.grouped("once").await.is_empty()
    })
    .await;
    site.settle().await;
    assert!(!site.queue().loses_candidate_reply(), "a reply was lost");
    let admitted = site.grouped("once").await;
    let [only] = &admitted[..] else {
        panic!("one generation admits one execution: {admitted:?}");
    };
    let only = ExecutionId::new(only.execution_id).expect("an execution ID");
    assert!(offered.contains(&only), "{only} was never offered");
    lists(&site.selection("once", only).await, &[(first, None)]);
    assert!(
        site.generation("once").await.is_some(),
        "the turn that arrived meanwhile is still pending"
    );

    site.publish().await;
    site.queue().lose_next_candidate_reply();
    let last = site.hand_off("once", site.now().await).await;
    let committed = site.grouped("once").await;
    site.settle().await;
    assert!(!site.queue().loses_candidate_reply(), "a reply was lost");
    assert_eq!(
        site.grouped("once").await,
        committed,
        "the retry adds nothing"
    );
    assert_eq!(site.generation("once").await, None, "nor schedules it");
    lists(
        &site.selection("once", last).await,
        &[(first, None), (second, None)],
    );
    assert_eq!(site.pass().await, [], "a consumed group is not selected");
    assert_eq!(site.grouped("once").await.len(), 2);

    site.publish().await;
    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE origin = 'group'")
        .execute(&site.pool)
        .await
        .expect("the published jobs are removed");
    assert_eq!(removed.rows_affected(), 2);
    let site = site.restarted().await;
    site.due_at("once", site.now().await).await;
    let selected = site.generation("once").await;
    let mut deciding = site.pool.begin().await.expect("a transaction begins");
    sqlx::query("LOCK TABLE wyrd.verification_group_selections")
        .execute(&mut *deciding)
        .await
        .expect("the lookup is held");
    let mut arriving = site.support.conn().await;
    let queue = VerifierExecutionQueue::default();
    let activity = [site.support.activity("once")];
    let (handed, arrived, ()) = tokio::join!(
        site.pass(),
        async {
            site.waiting("verification_group_selections").await;
            let recorded = queue.record_group_activity(&mut arriving, &activity).await;
            recorded.expect("activity records");
            arriving.commit().await
        },
        async {
            site.waiting("INSERT INTO wyrd.verification_group_pending")
                .await;
            deciding.rollback().await.expect("the lookup proceeds");
        }
    );
    arrived.expect("the activity commits");
    assert_eq!(handed, [GroupHandoff::AlreadyEnqueued(last)]);
    let newer = site.generation("once").await;
    assert!(newer.is_some() && newer != selected, "newer work is kept");
    assert_eq!(site.grouped("once").await, [], "no job is queued again");
    let latest: Uuid = sqlx::query_scalar(
        "SELECT b.last_execution_id FROM wyrd.verification_bindings b
           JOIN wyrd.verification_group_pending p USING (binding_id)
          WHERE p.group_id = 'once'",
    )
    .fetch_one(&site.pool)
    .await
    .expect("the binding reads");
    assert_eq!(latest, last.as_uuid());
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// A snapshot holds what was stored and ingested strictly before it was due,
/// whenever its acknowledgement came. Both slots of one source list the same
/// executions by the declared key: two that won, one that has not run, one
/// the queue refused after its input was stored, and one whose stored end is
/// acknowledged but not visible yet; the last three without a result.
///
/// Before any lifecycle of theirs is published, the refusal's included, a
/// snapshot already lists all five inputs, by the same key and without a
/// result.
///
/// At exactly the first ingest of an end, stored twice since, that end is not
/// selected, and a microsecond later it is, once. The hidden end is then
/// stored with an ingest before both cutoffs, and joins the next snapshot at
/// the same cutoff. Another pass of the same sources selects that snapshot
/// again, and the earlier ones keep what they selected.
///
/// Another turn then arrives before any snapshot is judged. Each is judged, and
/// inspected, on exactly the turns it lists and the outcomes of the results it
/// names, null for the others, the stored end no snapshot had named included.
/// Only a snapshot handed off afterwards holds the late turn.
///
/// What a snapshot is judged on then drives its binding, see
/// [`Selecting::changes_verdict`], and outlives the worker judging it, see
/// [`Selecting::survives_its_worker`].
///
/// # Panics
/// Panics when a snapshot selects other executions, results or an order, an
/// unchanged one is admitted twice, or one is judged on anything else.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_holds_what_was_ingested_before_it_was_due() {
    let site = Selecting::start().await;
    let turns = [
        json!({"answer": "", "turn": 1}),
        json!({"answer": "yes", "turn": 2}),
        json!({"answer": "yes", "turn": 3}),
        json!({"answer": "yes", "turn": 4}),
        json!({"answer": "yes"}),
    ];
    let third = site.turn("cut", turns[2].clone()).await;
    let first = site.turn("cut", turns[0].clone()).await;
    let waiting = site.turn("cut", turns[1].clone()).await;
    let hidden = site.turn("cut", turns[3].clone()).await;

    let staged = site.support.server.stall_next_bifrost_write_into(HISTORY);
    let staged = staged.expect("Scribe stalls");
    let (refused, ()) = tokio::join!(site.turn("cut", turns[4].clone()), async {
        staged.wait_entered().await;
        site.set_source("deleted").await;
        staged.release();
    });
    site.set_source("active").await;
    let status: String =
        sqlx::query_scalar("SELECT status FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(refused.as_uuid())
            .fetch_one(&site.pool)
            .await
            .expect("the row reads");
    assert_eq!(status, "errored", "refused after its input was stored");

    let supplied = [first, waiting, third, hidden, refused];
    let published = site
        .support
        .server
        .retained_system_records(
            site.support.server.data_tenant_id(),
            format!("SELECT execution_id FROM {EXECUTIONS}"),
        )
        .await
        .expect("the lifecycles read");
    assert_eq!(published, Vec::<Vec<_>>::new(), "no refusal is published");
    let unpublished = site.hand_off("cut", site.now().await).await;
    lists(
        &site.selection("cut", unpublished).await,
        &supplied.map(|execution| (execution, None)),
    );

    site.run(&[first, third]).await;
    site.resume(hidden).await;
    let worker = site.worker(Harness::limits().poll_interval);
    worker.fault.withhold_after(EXECUTIONS, 0);
    until("the hidden source never completes", async || {
        site.completed(hidden).await
    })
    .await;
    site.cleared().await;
    assert!(
        site.ends(hidden).await.is_empty(),
        "acknowledged, not stored"
    );
    let withheld = worker.fault.clone();
    worker.stop().await;

    // Store each winner's end again, later than its first ingest. Scribe
    // answers an identical resend from memory while this process lives, so
    // the copy differs in a column no selection reads.
    expire_receipts(&site.support.server, &[EXECUTIONS]).await;
    let again = site.worker(Harness::limits().poll_interval);
    for execution in [first, third] {
        sqlx::query(
            "UPDATE wyrd.verification_queue
                SET publication_pending = true, deployment_environment = 'again'
              WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .execute(&site.pool)
        .await
        .expect("the end is pending again");
    }
    until("the ends are never stored again", async || {
        site.ends(first).await.len() == 2 && site.ends(third).await.len() == 2
    })
    .await;
    site.cleared().await;
    again.stop().await;

    let mut won = [first, third];
    let ingested = Cell::new([site.ends(first).await[0], site.ends(third).await[0]]);
    if ingested.get()[0] > ingested.get()[1] {
        won.reverse();
        let [a, b] = ingested.get();
        ingested.set([b, a]);
    }
    let [early, late] = ingested.get();
    assert!(early < late, "the ends are ingested apart");
    let mut results = BTreeMap::from([(won[0], site.result(won[0]).await)]);
    let expected = |results: &BTreeMap<ExecutionId, VerificationResultId>| {
        supplied.map(|execution| (execution, results.get(&execution).copied()))
    };

    let at = site.hand_off("cut", late).await;
    let at_cutoff = expected(&results);
    let selected = site.selection("cut", at).await;
    lists(&selected, &at_cutoff);
    assert_eq!(selected.range.end, late, "the cutoff is the due time");

    let past = late + chrono::TimeDelta::microseconds(1);
    let after = site.hand_off("cut", past).await;
    results.insert(won[1], site.result(won[1]).await);
    let after_cutoff = expected(&results);
    lists(&site.selection("cut", after).await, &after_cutoff);

    let scribe = site.support.server.bifrost_scribe().expect("a Scribe");
    scribe.shift_receipt_clock_back_for_test(Duration::from_hours(1));
    let restored = withheld.restore(scribe.as_ref(), 0).await;
    assert!(restored.expect("Scribe stores the withheld end") > 0);
    scribe.shift_receipt_clock_back_for_test(Duration::ZERO);
    assert!(site.ends(hidden).await[0] < late, "ingested before both");
    let joined = site.hand_off("cut", past).await;
    results.insert(hidden, site.result(hidden).await);
    let joined_cutoff = expected(&results);
    lists(&site.selection("cut", joined).await, &joined_cutoff);

    site.due_at("cut", site.now().await).await;
    assert_eq!(
        site.pass().await,
        [GroupHandoff::AlreadyEnqueued(joined)],
        "unchanged sources are the same snapshot at any cutoff"
    );
    assert_eq!(site.grouped("cut").await.len(), 4);
    lists(&site.selection("cut", at).await, &at_cutoff);
    lists(&site.selection("cut", after).await, &after_cutoff);

    let late_turn = json!({"answer": "yes", "turn": 0});
    let late = site.turn("cut", late_turn.clone()).await;
    site.run(&[unpublished, at, after, joined]).await;
    let outcomes = |cutoff: &[(ExecutionId, Option<VerificationResultId>)]| {
        let outcome = |&(execution, result): &(ExecutionId, Option<_>)| match result {
            None => Value::Null,
            Some(_) if execution == first => json!("failed"),
            Some(_) => json!("passed"),
        };
        cutoff.iter().map(outcome).collect::<Vec<_>>()
    };
    let nothing_won = supplied.map(|execution| (execution, None));
    for (snapshot, cutoff) in [
        (unpublished, &nothing_won),
        (at, &at_cutoff),
        (after, &after_cutoff),
        (joined, &joined_cutoff),
    ] {
        let details = site.view(snapshot, "/details").await;
        evidenced(&details, &turns, &outcomes(cutoff));
    }

    let cumulative = site.hand_off("cut", site.now().await).await;
    let mut listed = vec![(late, None)];
    listed.extend(joined_cutoff);
    lists(&site.selection("cut", cumulative).await, &listed);
    site.run(&[cumulative]).await;
    let mut all_turns = vec![late_turn];
    all_turns.extend(turns);
    let details = site.view(cumulative, "/details").await;
    evidenced(&details, &all_turns, &outcomes(&listed));

    Box::pin(site.changes_verdict()).await;
    Box::pin(site.survives_its_worker()).await;
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// A group is scheduled by what Scribe acknowledged of its sources and by
/// nothing that may still lose: a queued input, then its winning summary, then
/// a direct execution's. Nothing is scheduled while each is unacknowledged,
/// even once it is stored. The admission a worker publishes and every
/// revision it records on the way to an end schedule nothing.
///
/// Selecting needs no acknowledgement: the group, already pending for its
/// input, takes the stored summary's result while its acknowledgement is held,
/// which schedules the group again once it comes.
///
/// # Panics
/// Panics when the pending generation changes without such an
/// acknowledgement, or does not change with one, or the held result is not
/// selected.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_acknowledged_input_or_summary_schedules_its_group() {
    let site = Selecting::start().await;
    let staged = site.support.server.stall_next_bifrost_write_into(HISTORY);
    let staged = staged.expect("Scribe stalls");
    let (source, ()) = tokio::join!(site.turn("acked", json!({"answer": "yes"})), async {
        staged.wait_entered().await;
        assert_eq!(site.generation("acked").await, None, "not stored yet");
        staged.release();
    });
    let input = site.generation("acked").await;
    assert!(input.is_some(), "its input schedules the group");

    site.publish().await;
    assert_eq!(
        site.generation("acked").await,
        input,
        "an admission does not"
    );

    // This worker sweeps publications once, when it starts, and the version
    // it clears then shows that sweep is over before the source may run.
    let other = site.turn("other", json!({"answer": "yes"})).await;
    site.postpone().await;
    let runner = site.worker(Duration::from_hours(1));
    site.cleared().await;
    site.resume(source).await;
    site.queue().accepted().notify_one();
    until("the source never completes", async || {
        site.completed(source).await
    })
    .await;
    runner.stop().await;
    let recorded = site
        .support
        .server
        .retained_system_records(
            site.support.server.data_tenant_id(),
            format!(
                "SELECT digest FROM {HISTORY} WHERE execution_id = '{source}' AND sequence > 0"
            ),
        )
        .await
        .expect("the history reads");
    assert!(!recorded.is_empty(), "a candidate was recorded");
    assert!(!site.completed(other).await);
    assert_eq!(site.generation("acked").await, input, "nor does progress");

    let publisher = site.worker(Harness::limits().poll_interval);
    let summary = publisher.fault.hold_reply_next(EXECUTIONS);
    tokio::time::timeout(VISIBLE, summary.arrived())
        .await
        .expect("the summary is stored");
    assert_eq!(site.ends(source).await.len(), 1, "its summary is stored");
    assert_eq!(site.generation("acked").await, input, "and unacknowledged");
    site.move_due("acked", site.now().await).await;
    let held = site.consume("acked").await;
    let result = site.result(source).await;
    lists(
        &site.selection("acked", held).await,
        &[(source, Some(result))],
    );
    assert_eq!(site.generation("acked").await, None, "still unacknowledged");
    summary.release();
    site.cleared().await;
    publisher.stop().await;
    let won = site.generation("acked").await;
    assert!(won.is_some(), "a winning summary schedules it");

    let direct = site
        .support
        .server
        .stall_next_bifrost_write_into(EXECUTIONS);
    let direct = direct.expect("Scribe stalls");
    let (status, answer) = site
        .ask("execute", "acked", &json!({"answer": "yes"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    direct.wait_entered().await;
    assert_eq!(site.generation("acked").await, won, "not acknowledged yet");
    direct.release();
    site.settle().await;
    let answered = site.generation("acked").await;
    assert!(
        answered.is_some() && answered != won,
        "a direct one does too"
    );
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// Of a key's concurrent attempts, each with an input Scribe already stored
/// and acknowledged, only the one whose published execution Scribe
/// acknowledged makes source activity: nothing is scheduled while the queue
/// holds none of them, nor while the winner is committed and its publication
/// unacknowledged, and a read then selects no input. Once acknowledged the
/// group is scheduled once, which the lifecycle publisher's repeat does not
/// move, and selects that one input in one Bifrost read. A supplied input
/// whose target became unready is refused in the queue and counts the same.
///
/// # Panics
/// Panics when anything is scheduled or selected early, twice, or not at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_keyed_input_schedules_its_group_once_its_execution_is_published() {
    let capture = StatementCapture::installed(&[SELECT]);
    let builder = WyrdTestServer::builder().with_verification_retirement_for_test();
    let server = Box::pin(builder.start_bound()).await;
    let owned = Selecting::on(server.expect("bound server starts")).await;
    let site = &owned;
    let server = &site.support.server;
    for (group, answers, refused) in [
        ("one-of-many", &["yes", "yes", "no"][..], false),
        ("refused-target", &["yes"], true),
    ] {
        let stored = site.inputs().await;
        let blocker = block_admission(&site.pool).await;
        let staging = server.stall_bifrost_writes_into(HISTORY);
        let staging = staging.expect("Scribe stalls");
        let attempts = answers.iter().map(|answer| {
            let turn = json!({"answer": answer});
            async move { site.ask_as("enqueue", group, &turn, Some(group)).await }
        });
        let ((read, other, publishing), answered) = tokio::join!(
            async {
                staging.wait_entered().await;
                if refused {
                    site.target_status("deleted").await;
                }
                staging.release();
                until("an attempt's input is never stored", async || {
                    site.inputs().await == stored + answers.len()
                })
                .await;
                blocked_writer(&site.pool).await;
                assert_eq!(site.generation(group).await, None, "none is admitted");

                let publishing = server.stall_next_bifrost_write_into(EXECUTIONS);
                let publishing = publishing.expect("Scribe stalls");
                blocker.rollback().await.expect("admission proceeds");
                publishing.wait_entered().await;
                assert_eq!(site.generation(group).await, None, "unacknowledged");
                if refused {
                    site.target_status("active").await;
                }
                // Another source's activity makes the group due meanwhile.
                site.due_at(group, site.now().await).await;
                let other = site.generation(group).await;
                let scheduler = site.support.scheduler(&Arc::new(Semaphore::new(4)));
                let handed = scheduler.group_pass(&CancellationToken::new()).await;
                let [GroupHandoff::Enqueued(read)] = handed.expect("the pass runs")[..] else {
                    panic!("the due group is read");
                };
                (read, other, publishing)
            },
            futures_util::future::join_all(attempts),
        );
        let mut winners = Vec::new();
        for (status, answer) in answered {
            let named = match status {
                StatusCode::ACCEPTED => &answer["execution_id"],
                StatusCode::CONFLICT => &answer["details"]["execution_id"],
                _ => panic!("{status}: {answer}"),
            };
            winners.push(serde_json::from_value(named.clone()).expect("an execution ID"));
        }
        winners.dedup();
        let [winner] = winners[..] else {
            panic!("every attempt names the one admitted: {winners:?}");
        };
        // The read's own admission may consume the other activity by now.
        let pending = site.generation(group).await;
        assert!(pending.is_none() || pending == other, "unacknowledged");

        publishing.release();
        until("the published input schedules nothing", async || {
            let pending = site.generation(group).await;
            pending.is_some() && pending != other
        })
        .await;
        until("the read is never admitted", async || {
            !site.grouped(group).await.is_empty()
        })
        .await;
        lists(&site.selection(group, read).await, &[]);
        let scheduled = site.generation(group).await;
        site.publish().await;
        assert_eq!(
            site.generation(group).await,
            scheduled,
            "the publisher's repeat does not"
        );
        site.move_due(group, site.now().await).await;
        let _ = capture.take_submissions();
        let selected = site.consume(group).await;
        assert_eq!(capture.take_submissions(), 1, "one read selects the group");
        lists(&site.selection(group, selected).await, &[(winner, None)]);
    }
    owned
        .support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// The commit of a grouped, keyed submission succeeds and its reply is lost.
/// Before its writer looks again, a worker runs the execution to an approval
/// and publishes that. The caller is answered accepted, and the input still
/// schedules its group, once.
///
/// # Panics
/// Panics when the execution has not moved on first, or its input schedules
/// the group early, twice or not at all.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_schedules_an_input_whose_execution_moved_on() {
    let builder = WyrdTestServer::builder().with_verification_retirement_for_test();
    let server = Box::pin(builder.start_bound()).await;
    let owned = Selecting::on(server.expect("bound server starts")).await;
    let site = &owned;
    let mut input = loaded("verify_in_real_time/refund.yaml");
    for card in &mut input.submissions {
        let mut value = serde_json::to_value(&*card).expect("a Card serializes");
        match card.metadata.name.as_str() {
            "refund" => {
                let bound = value["spec"]["components"][0]["verified_by"].as_array_mut();
                for binding in bound.expect("the Agent's bindings") {
                    let binding = binding.as_object_mut().expect("a binding");
                    binding.remove("on_verdict_change");
                }
            }
            "refund-turn" => {
                value["spec"]["steps"] = json!([{
                    "id": "decision",
                    "action": {"kind": "approval", "message": "Refund this order?"},
                }]);
            }
            _ => {}
        }
        *card = serde_json::from_value(value).expect("a Card decodes");
    }
    let facts = site.facts(&input, "refund-turn").await;
    let body = json!({
        "verifier_card_uid": facts.turn,
        "card_uid": facts.agent,
        "group_id": "order-1",
        "inputs": {"fact": {"kind": "json", "value": {"order": "A-1"}}},
    });

    site.queue().lose_next_submission_reply();
    let lost = site.queue().hold_next_answers();
    let ((status, accepted), (moved, worker)) = tokio::join!(
        site.post(
            &facts.token,
            "verification/enqueue",
            &body,
            Some("order-1-turn-1")
        ),
        async {
            tokio::time::timeout(VISIBLE, lost.arrived())
                .await
                .expect("the submission commits");
            let worker = site.worker(Harness::limits().poll_interval);
            let moved = Cell::new(None);
            until("the execution never waits for its approval", async || {
                let waiting = sqlx::query_scalar::<_, Uuid>(
                    "SELECT execution_id FROM wyrd.verification_queue
                      WHERE origin = 'manual' AND accepted_revision > 0
                        AND status <> 'running' AND result_id IS NULL
                        AND NOT publication_pending",
                )
                .fetch_optional(&site.pool)
                .await
                .expect("the queue reads");
                moved.set(waiting);
                waiting.is_some()
            })
            .await;
            assert_eq!(
                site.generation("order-1").await,
                None,
                "the publisher schedules nothing"
            );
            lost.release();
            (moved.get(), worker)
        }
    );
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["execution_id"], json!(moved));
    until("the confirmed input schedules nothing", async || {
        site.generation("order-1").await.is_some()
    })
    .await;
    let scheduled = site.generation("order-1").await;
    site.settle().await;
    site.cleared().await;
    worker.stop().await;
    assert_eq!(site.generation("order-1").await, scheduled, "only once");
    owned
        .support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// An input stored as several frames schedules its group only once Scribe
/// acknowledged all of them. With its first frame rejected and its last one
/// stored it is refused, and creates no pending row nor moves one another
/// input made. The same input wholly stored does.
///
/// # Panics
/// Panics when the pending generation changes with part of an input, or does
/// not with all of it.
#[tokio::test(flavor = "multi_thread")]
async fn an_input_missing_a_frame_schedules_nothing() {
    let site = Selecting::start().await;
    let scribe = site.support.server.bifrost_scribe().expect("a Scribe");
    let long = json!({"answer": "yes", "note": "x".repeat(FRAME_BYTES)});
    let part = async || {
        scribe.set_decoded_request_limit_for_test(FRAME_BYTES / 2);
        let (status, refused) = site.ask("enqueue", "parts", &long).await;
        site.settle().await;
        scribe.set_decoded_request_limit_for_test(1 << 30);
        assert!(!status.is_success(), "{refused}");
    };
    let stored = async || {
        site.support
            .server
            .retained_system_records(
                site.support.server.data_tenant_id(),
                format!(
                    "SELECT CAST(ordinal AS VARCHAR) AS ordinal FROM {HISTORY} WHERE frames = 2 \
                     ORDER BY ordinal"
                ),
            )
            .await
            .expect("the history reads")
    };
    let last = || vec![Some("1".to_owned())];

    part().await;
    assert_eq!(stored().await, [last()], "only its last frame is stored");
    assert_eq!(site.generation("parts").await, None, "nothing is scheduled");

    site.turn("parts", json!({"answer": "yes"})).await;
    let other = site.generation("parts").await;
    assert!(other.is_some(), "a whole input schedules the group");
    part().await;
    assert_eq!(stored().await, [last(), last()]);
    assert_eq!(site.generation("parts").await, other, "nothing is moved");

    site.turn("parts", long.clone()).await;
    let whole = site.generation("parts").await;
    assert!(
        whole.is_some() && whole != other,
        "all of its frames schedule it"
    );
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// A group whose winner's input is not visible before the cutoff stays
/// pending while PostgreSQL's clock is within five minutes of its due time.
/// Past that one refusal naming the execution takes its place: it has no
/// authority, selection, input, result or dispatch, and is never selected
/// again. A refusal that cannot be recorded consumes nothing.
///
/// # Panics
/// Panics when the group is refused early, consumed without its refusal,
/// refused twice, or the refusal carries anything to run.
#[tokio::test(flavor = "multi_thread")]
async fn an_incomplete_selection_is_refused_five_minutes_past_due() {
    let site = Selecting::start().await;
    let source = site.turn("partial", json!({"answer": "yes"})).await;
    let scribe = site.support.server.bifrost_scribe().expect("a Scribe");
    // Its end is ingested before every cutoff below, its input after them.
    scribe.shift_receipt_clock_back_for_test(Duration::from_hours(1));
    site.run(&[source]).await;
    scribe.shift_receipt_clock_back_for_test(Duration::ZERO);

    let now = site.now().await;
    site.due_at("partial", now - chrono::TimeDelta::seconds(270))
        .await;
    let pending = site.support.generations("partial").await;
    assert_eq!(site.pass().await, [], "an incomplete read selects nothing");
    assert_eq!(site.support.generations("partial").await, pending);
    assert_eq!(site.grouped("partial").await, [], "nothing is refused yet");

    let now = site.now().await;
    site.due_at("partial", now - chrono::TimeDelta::seconds(301))
        .await;
    let pending = site.support.generations("partial").await;
    for statement in [
        "CREATE FUNCTION public.fail_group_refusal() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected refusal failure'; END $$",
        "CREATE TRIGGER fail_group_refusal BEFORE INSERT ON wyrd.verification_queue \
         FOR EACH ROW WHEN (NEW.status = 'errored') EXECUTE FUNCTION public.fail_group_refusal()",
    ] {
        sqlx::query(statement)
            .execute(&site.pool)
            .await
            .expect("the refusal fault installs");
    }
    assert_eq!(site.pass().await, [], "the refusal is not recorded");
    assert_eq!(site.support.generations("partial").await, pending);
    sqlx::query("DROP TRIGGER fail_group_refusal ON wyrd.verification_queue")
        .execute(&site.pool)
        .await
        .expect("the refusal fault uninstalls");

    let handed = site.pass().await;
    let [GroupHandoff::Errored(refused)] = handed[..] else {
        panic!("the overdue group is refused: {handed:?}");
    };
    assert_eq!(site.generation("partial").await, None, "it is consumed");
    let (code, message, bare): (String, String, bool) = sqlx::query_as(
        "SELECT error ->> 'code', error ->> 'message',
                status = 'errored' AND authority IS NULL AND group_snapshot_sha256 IS NULL
                AND accepted_revision IS NULL AND accepted_digest IS NULL
                AND result_id IS NULL AND lease_token IS NULL AND attempts = 0
                AND NOT EXISTS (SELECT 1 FROM wyrd.operator_dispatches d
                                 WHERE d.execution_id = q.execution_id)
           FROM wyrd.verification_queue q WHERE execution_id = $1",
    )
    .bind(refused.as_uuid())
    .fetch_one(&site.pool)
    .await
    .expect("the refusal reads");
    assert_eq!(code, "WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE");
    assert!(message.contains(&source.to_string()), "{message}");
    assert!(bare, "a refusal has nothing to run");
    let stored = site
        .support
        .server
        .retained_system_records(
            site.support.server.data_tenant_id(),
            format!("SELECT digest FROM {HISTORY} WHERE execution_id = '{refused}'"),
        )
        .await
        .expect("the history reads");
    assert_eq!(stored, Vec::<Vec<_>>::new(), "no selection is stored");
    assert_eq!(site.pass().await, [], "it is not polled again");
    assert_eq!(site.grouped("partial").await.len(), 1, "refused once");
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

/// Selecting a group costs one Bifrost statement and nothing in PostgreSQL,
/// whether it holds one source or fifty. The statement's scans return only the
/// owner's sources, and look for unpublished inputs among one subject's.
///
/// Inspecting the judged group costs two statements, one after the other, and
/// nothing in PostgreSQL at either size: its own history, then all of its
/// sources. The second has the same scans at either size, each restricted to
/// the listed executions and the selection's instants. One input and one
/// winning revision a source leave them, and no file of an earlier or a later
/// day is opened, though both hold a source's own ID.
///
/// # Panics
/// Panics when a selection misses a source or costs anything else, a scan is
/// not restricted, or the inspected values differ or cost more.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_costs_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&[SELECT, DETAIL]);
    let site = Selecting::start().await;
    let mut sized = Vec::new();
    for size in [1_usize, 50] {
        let group = format!("sized-{size}");
        let mut sources = Vec::new();
        for turn in 0..size {
            let turn = json!({"answer": "yes", "turn": turn});
            sources.push((site.turn(&group, turn).await, None));
        }
        site.publish().await;
        let execution = site.hand_off(&group, site.now().await).await;
        lists(&site.selection(&group, execution).await, &sources);

        let same = [GroupHandoff::AlreadyEnqueued(execution)];
        let again = async || {
            site.due_at(&group, site.now().await).await;
            let _ = (
                capture.take(),
                capture.take_submissions(),
                capture.take_tenant_bindings(),
            );
            assert_eq!(site.pass().await, same);
        };
        // A lookup inside the selection is seen, so an empty log below means
        // none ran.
        let _ = (capture.take(), capture.take_tenant_bindings());
        async {
            let mut conn = site.support.conn().await;
            system_principal_id(&mut conn).await.expect("SYSTEM reads");
        }
        .instrument(tracing::info_span!(SELECT))
        .await;
        assert!(!capture.take().is_empty(), "the capture sees lookups");
        assert_eq!(capture.take_tenant_bindings(), 1, "and their connection");
        // Any publication drops a cached cut, so a read may refill one. That
        // is all it may ever ask, and once they are warm it asks nothing.
        until("a selection always asks PostgreSQL", async || {
            again().await;
            assert_eq!(capture.take_submissions(), 1, "at {size} sources");
            let asked = capture.take();
            for (_, sql) in &asked {
                assert!(sql.contains("oracle_read_table_cut"), "{size}: {sql}");
            }
            asked.is_empty() && capture.take_tenant_bindings() == 0
        })
        .await;
        sized.push((group, sources));
    }

    site.support
        .server
        .flush_bifrost()
        .await
        .expect("Scribe flushes");
    site.due_at("sized-50", site.now().await).await;
    let plan = site.plan().await;
    // Every lifecycle row returned is of this group alone, though the owner
    // has others, and only the inputs' payloads leave the history.
    let (sources, others): (Vec<_>, Vec<_>) = plan
        .lines()
        .filter(|line| line.contains("DataSourceExec"))
        .partition(|line| line.contains("group_id@"));
    // Finding the inputs no lifecycle names compares nothing but identities.
    let (history, named): (Vec<_>, Vec<_>) = others
        .into_iter()
        .partition(|line| line.contains("sequence@"));
    assert!(!sources.is_empty() && !history.is_empty(), "{plan}");
    assert!(!named.is_empty(), "{plan}");
    for scan in sources {
        for restriction in [
            "= sized-50",
            "workload_card_uid@",
            "subject_card_uid@",
            "verifier_card_uid@",
            "metrics=[output_rows=50,",
        ] {
            assert!(scan.contains(restriction), "{restriction}: {scan}");
        }
    }
    let agent = site.support.agent.to_string();
    for scan in named {
        assert!(scan.contains(&agent), "one subject's lifecycles: {scan}");
        assert!(scan.contains("projection=[execution_id],"), "{scan}");
    }
    // Of the subject's inputs, only the last group's own selection is not
    // published, so no other payload is read to learn its group.
    let unnamed = |scan: &&&str| scan.contains(" data,") && scan.contains("[output_rows=1,");
    assert_eq!(history.iter().filter(unnamed).count(), 1, "{plan}");
    // Wherever the column stands among the scanned ones.
    let first_only = |scan: &str| {
        let bounds = scan.split("AND sequence@").skip(1);
        let mut bounds = bounds.map(|rest| rest.trim_start_matches(|at: char| at.is_ascii_digit()));
        bounds.any(|bound| bound.starts_with(" = 0 AND"))
    };
    for scan in history {
        assert!(scan.contains(&agent), "one subject's history: {scan}");
        assert!(scan.contains("wyrd_ingested_at@"), "cut off: {scan}");
        assert!(
            !scan.contains(" data,") || first_only(scan),
            "outputs keep their payload: {scan}"
        );
    }

    let consumed = site.pass().await;
    assert!(
        matches!(consumed[..], [GroupHandoff::AlreadyEnqueued(_)]),
        "the planned group was due: {consumed:?}"
    );
    for (group, sources) in sized {
        let size = sources.len();
        let sources: Vec<_> = sources.into_iter().map(|(source, _)| source).collect();
        site.run(&sources).await;
        let execution = site.hand_off(&group, site.now().await).await;
        let (stored, ..) = site.stored(&group, execution).await;
        let selector = site.selection(&group, execution).await;
        site.run(&[execution]).await;

        let server = &site.support.server;
        server.flush_bifrost().await.expect("Scribe flushes");
        let details = site.view(execution, "/details").await;
        // As above, a late announcement may cost one more look at a cut.
        until("a detail always asks PostgreSQL", async || {
            let _ = (
                capture.take(),
                capture.take_submissions(),
                capture.take_tenant_bindings(),
            );
            let again = site
                .view(execution, "/details")
                .instrument(tracing::info_span!(DETAIL))
                .await;
            assert_eq!(again, details);
            assert_eq!(capture.take_submissions(), 2, "at {size} sources");
            let asked = capture.take();
            for (_, sql) in &asked {
                assert!(sql.contains("oracle_read_table_cut"), "{size}: {sql}");
            }
            asked.is_empty() && capture.take_tenant_bindings() == 0
        })
        .await;
        let turns: Vec<_> = (0..size)
            .map(|turn| json!({"answer": "yes", "turn": turn}))
            .collect();
        evidenced(&details, &turns, &vec![json!("passed"); size]);

        let other_days = [
            site.readmit(sources[0], -3).await,
            site.readmit(sources[0], 3).await,
        ];
        server.flush_bifrost().await.expect("Scribe flushes");
        let tenant = server.data_tenant_id();
        let published = server
            .published_hot_files_for_test(tenant, "bifrost.verification", "execution_history")
            .await
            .expect("published files read");
        let on = |day: &String| {
            let files = published.iter();
            files.filter(|file| file.object_key.contains(day)).count()
        };
        let [earlier, later] = other_days.each_ref().map(on);
        assert!(earlier > 0 && later > 0, "{published:?}");
        let own_days = published.len() - earlier - later;

        let plan = stored.plan_sources(&selector).await;
        let plan = plan.expect("the read plans");
        let scans = plan.lines().filter(|line| line.contains("DataSourceExec"));
        let scans: Vec<_> = scans.collect();
        assert_eq!(scans.len(), 4, "at {size} sources: {plan}");
        for scan in &scans {
            let (_, pushed) = scan.split_once("predicate:").expect("a pushed predicate");
            for column in ["execution_id@", "admission_at@", "wyrd_ingested_at@"] {
                assert!(pushed.contains(column), "{column} is not pushed: {scan}");
            }
        }
        let histories = scans.iter().filter(|scan| scan.contains(" kind@"));
        let histories: Vec<_> = histories.collect();
        assert_eq!(histories.len(), 2, "its inputs and its winners: {plan}");
        for scan in &histories {
            assert!(
                (1..=own_days).contains(&opened(scan)),
                "a file of another day is opened: {scan}"
            );
        }
        let returned = format!("metrics=[output_rows={size},");
        let inputs = histories.iter().find(|scan| scan.contains("= input"));
        let inputs = inputs.expect("a scan of the inputs");
        assert!(inputs.contains(&returned), "one input a source: {inputs}");
        let mut winners = plan.lines().filter(|line| line.contains("HashJoinExec"));
        let winners = winners.next().expect("only the winning revisions leave");
        assert!(winners.contains(&returned), "one a source: {winners}");
    }
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

impl Selecting {
    /// Four snapshots of one group, judged passed, failed, failed and passed,
    /// each published with the result it settled with. Only the second and the
    /// fourth dispatch, once each, and each names the result settled just
    /// before its own, whether or not that one dispatched.
    ///
    /// # Panics
    /// Panics when a verdict, a published winner or a dispatch differs.
    async fn changes_verdict(&self) {
        let desk = MockServer::start().await;
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .mount(&desk)
            .await;
        let connection = json!({
            "provider": "http",
            "name": "refund-hooks",
            "origin": desk.uri(),
            "auth": {"scheme": "bearer", "token": "refund-hook-token"},
        });
        let admin = &self.support.admin;
        let (status, view) = self
            .post(admin, "operator-connections", &connection, None)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        let refund = loaded("verify_in_real_time/refund.yaml");
        let refund = self.facts(&refund, "refund-turn").await;

        let mut settled = Vec::new();
        for (overdue, verdict) in [
            (false, "passed"),
            (true, "failed"),
            (true, "failed"),
            (false, "passed"),
        ] {
            let fact = json!({"order": "A-1", "overdue": overdue});
            self.record(&refund, "order-1", &fact).await;
            self.move_due("order-1", self.now().await).await;
            let execution = self.consume("order-1").await;
            self.run(&[execution]).await;
            let result = self.result(execution).await;
            settled.push([
                execution.to_string(),
                result.to_string(),
                verdict.to_owned(),
            ]);
        }

        let published = self
            .support
            .server
            .retained_system_records(
                self.support.server.data_tenant_id(),
                format!(
                    "SELECT DISTINCT execution_id, result_id, verdict FROM {EXECUTIONS} \
                     WHERE group_id = 'order-1' AND result_id IS NOT NULL ORDER BY execution_id"
                ),
            )
            .await
            .expect("the lifecycles read");
        let winners: Vec<_> = settled
            .iter()
            .map(|winner| winner.clone().map(Some).to_vec())
            .collect();
        assert_eq!(published, winners, "each published its settled result");

        let sent: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                        'row', execution_id::text,
                        'execution_id', failure_context -> 'execution_id',
                        'result_id', failure_context -> 'result_id',
                        'verdict', failure_context -> 'verdict',
                        'group', failure_context -> 'group')
               FROM wyrd.operator_dispatches ORDER BY execution_id",
        )
        .fetch_all(&self.pool)
        .await
        .expect("the dispatches read");
        let changed = [1, 3].map(|at: usize| {
            let ([execution, result, verdict], [_, previous, was]) =
                (&settled[at], &settled[at - 1]);
            json!({
                "row": execution,
                "execution_id": execution,
                "result_id": result,
                "verdict": verdict,
                "group": {
                    "group_id": "order-1",
                    "previous_result_id": previous,
                    "previous_verdict": was,
                },
            })
        });
        assert_eq!(sent, changed, "only a changed verdict dispatches");
    }

    /// A worker judging a snapshot is lost after its first step was selected
    /// and while it waits for a person. Another fact has arrived since the
    /// handoff. The next worker takes the step's recorded output, does not run
    /// it again, and judges the snapshot on the facts it was handed off with.
    ///
    /// # Panics
    /// Panics when the step is not recorded before the loss or runs twice, or
    /// the late fact is judged.
    async fn survives_its_worker(&self) {
        let facts = [1, 2].map(|order| json!({"order": order, "overdue": false}));
        let mut signoff = loaded("verify_in_real_time/refund.yaml");
        for card in &mut signoff.submissions {
            let mut value = serde_json::to_value(&*card).expect("a Card serializes");
            let spec = &mut value["spec"];
            match card.metadata.name.as_str() {
                "refund" => {
                    let bound = spec["components"][0]["verified_by"].as_array_mut();
                    for binding in bound.expect("the Agent's bindings") {
                        let binding = binding.as_object_mut().expect("a binding");
                        binding.remove("on_verdict_change");
                    }
                }
                "refund-verifier" => {
                    let steps = spec["steps"].as_array_mut().expect("its steps");
                    steps.push(json!({
                        "id": "decision",
                        "depends_on": ["latest"],
                        "action": {"kind": "approval", "message": "Refund this order?"},
                    }));
                    let requirements = spec["requirements"].as_array_mut();
                    requirements.expect("its requirements").push(json!({
                        "id": "handed-off",
                        "statement": "The facts are those of the handoff",
                        "check": {"kind": "assert", "path": "inputs.facts",
                                  "operator": "equals", "expected": facts},
                    }));
                }
                _ => {}
            }
            let renamed = value.to_string().replace("refund", "signoff");
            *card = serde_json::from_str(&renamed).expect("a Card decodes");
        }
        let signoff = self.facts(&signoff, "signoff-turn").await;
        for fact in &facts {
            self.record(&signoff, "order-2", fact).await;
        }
        self.move_due("order-2", self.now().await).await;
        let execution = self.consume("order-2").await;
        self.publish().await;

        let gate = hold(&self.pool).await;
        self.resume(execution).await;
        let worker = self.worker(Harness::limits().poll_interval);
        lose(&self.pool, worker.kill(), gate).await;
        let late = json!({"order": 3, "overdue": true});
        self.record(&signoff, "order-2", &late).await;
        let selected = self.attempts(execution, "latest").await;
        assert_eq!(selected.len(), 1, "the step was selected: {selected:?}");

        self.postpone().await;
        let expired = sqlx::query(
            "UPDATE wyrd.verification_queue SET lease_expires_at = statement_timestamp()
              WHERE execution_id = $1 AND status = 'running'",
        )
        .bind(execution.as_uuid())
        .execute(&self.pool)
        .await
        .expect("the lease expires");
        assert_eq!(expired.rows_affected(), 1, "the lost worker held it");
        let worker = self.worker(Harness::limits().poll_interval);
        until("the next worker never asks for the decision", async || {
            let parked: bool = sqlx::query_scalar(
                "SELECT status <> 'running' FROM wyrd.verification_queue
                  WHERE execution_id = $1",
            )
            .bind(execution.as_uuid())
            .fetch_one(&self.pool)
            .await
            .expect("the row reads");
            parked && self.view(execution, "").await["approvals"][0].is_object()
        })
        .await;
        let served = self.view(execution, "").await;
        let approval = served["approvals"][0]["approval_id"]
            .as_str()
            .unwrap_or_else(|| panic!("an approval is pending: {served}"));
        let server = &self.support.server;
        let (_, approver) = user(server, "refund-approver", &["approver", "viewer"]).await;
        let path = format!("verification/executions/{execution}/approvals/{approval}");
        let decision = json!({"decision": "approved"});
        let (status, receipt) = self.post(&approver, &path, &decision, None).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        until("the group never completes", async || {
            self.completed(execution).await
        })
        .await;
        self.cleared().await;
        worker.stop().await;

        assert_eq!(self.attempts(execution, "latest").await, selected);
        let details = self.view(execution, "/details").await;
        assert_eq!(details["outcome"]["verdict"], "passed", "{details}");
        assert_eq!(
            details["outcome"]["evidence"],
            json!({"facts": {"kind": "json", "value": facts}})
        );
    }

    /// Set the registered status of the source Verifier and wait until the
    /// server drops the target it cached.
    ///
    /// # Panics
    /// Panics when it is not registered or the server never hears of it.
    async fn set_source(&self, status: &str) {
        let cards = self.support.server.state().verification.verifier_cards();
        let before = cards.invalidations();
        let changed = sqlx::query("UPDATE wyrd.cards SET status = $2 WHERE card_uid = $1")
            .bind(self.support.turn_check.as_uuid())
            .bind(status)
            .execute(&self.pool)
            .await
            .expect("the Verifier's status changes");
        assert_eq!(changed.rows_affected(), 1);
        until("the change is never heard", async || {
            cards.invalidations() > before
        })
        .await;
    }

    /// The plan the earliest due group is selected with, run to its end.
    ///
    /// # Panics
    /// Panics when no group is due or its read fails.
    async fn plan(&self) -> String {
        let state = self.support.server.state();
        let mut conn = self.support.conn().await;
        let due = VerifierExecutionQueue::default()
            .claim_due_group(&mut conn, &[])
            .await
            .expect("claim runs")
            .expect("a group is due");
        let authority =
            BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox()))
                .resolve(
                    &mut conn,
                    due.owner.expect("the Service has a principal"),
                    &due.owner_card_uid,
                )
                .await
                .expect("authority resolves")
                .expect("the owner is accepted");
        drop(conn);
        GroupPoller::new(state.verification_state().clone(), Duration::from_secs(30))
            .plan_for_test(
                self.support.server.data_tenant_id(),
                &due,
                &authority,
                self.system().await,
            )
            .await
            .expect("the read plans")
    }
}
