//! Groups selected from published lifecycles and stored history, on a queue
//! that selects progress.
//!
//! The server runs no worker of its own. A test starts one only to publish or
//! run sources, with every group still held, and stops it before it brings a
//! group due and runs the pass itself.

use std::cell::Cell;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use tracing::Instrument as _;
use vala_verify_history::{
    FRAME_BYTES, GroupSelector, HistoryKey, HistoryReader, Pointer, Source, SourceRef,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_verification::StoredHistory;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::submissions::SubmissionSink;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::VerificationResultId;
use wyrd_testing::StatementCapture;
use wyrd_testing::server_journeys::github_pr::expire_receipts;

use super::*;
use crate::pg_verification_runtime::Harness;

/// The table every recorded revision is stored in.
const HISTORY: &str = "bifrost.verification.execution_history";
/// The table every published lifecycle version is stored in.
const EXECUTIONS: &str = "bifrost.verification.executions";
/// The span one group's sources are selected in.
const SELECT: &str = "verification.group.select";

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

/// The support Service on a queue that selects progress.
struct Selecting {
    /// The Service and its server.
    support: Support,
    /// Superuser access to the queue.
    pool: PgPool,
}

/// Wait until `done` answers true.
///
/// # Panics
/// Panics with `what` when it does not within [`VISIBLE`].
async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Selecting {
    /// Start the server on the isolated queue with the support Service.
    ///
    /// # Panics
    /// Panics when the server does not serve that queue or a fixture fails.
    async fn start() -> Self {
        let server = Box::pin(
            WyrdTestServer::builder()
                .with_selected_progress_for_test()
                .start_bound(),
        )
        .await
        .expect("bound server starts");
        assert!(
            server.state().postgres.wyrd().selects_progress(),
            "the isolated queue is installed"
        );
        for table in ["execution_history", "executions"] {
            server
                .ensure_builtin_table_for_test(server.data_tenant_id(), "verification", table)
                .await
                .expect("the isolated table exists");
        }
        let pool = server
            .pg_fixture()
            .superuser_pool()
            .expect("superuser pool opens");
        Self {
            support: Support::install(server).await,
            pool,
        }
    }

    /// Start a worker sweeping publications every `poll`.
    ///
    /// # Panics
    /// Panics when the runtime does not compose.
    fn worker(&self, poll: Duration) -> Worker {
        let fault = PublicationFault::default();
        let runtime =
            VerificationRuntime::builder(self.support.server.state().verification_state())
                .limits(RuntimeLimits {
                    poll_interval: poll,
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
        let body = json!({
            "verifier_card_uid": self.support.turn_check,
            "card_uid": self.support.agent,
            "group_id": group,
            "inputs": {"turn": {"kind": "json", "value": turn}},
        });
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("/v1/tenants/test-tenant-1/verification/{path}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("builds");
        self.support.send(&self.support.service, request).await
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

    /// Hand the due `group` off and return the new execution.
    ///
    /// # Panics
    /// As [`Self::hand_off`].
    async fn consume(&self, group: &str) -> ExecutionId {
        let handed = self.pass().await;
        let [GroupHandoff::Enqueued(execution)] = handed[..] else {
            panic!("no new execution: {handed:?}");
        };
        // An acknowledged input is offered for admission just after it leaves
        // the outbox, so a settled outbox does not mean it was admitted.
        until("the group is never consumed", async || {
            self.generation(group).await.is_none()
        })
        .await;
        execution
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

    /// The selection group execution `execution` was admitted with, folded
    /// from the stored input its queue row selects.
    ///
    /// # Panics
    /// Panics when the row selects no whole, valid group input.
    async fn selection(&self, group: &str, execution: ExecutionId) -> GroupSelector {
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
        let state = self.support.server.state();
        let table = TableRef::new(BifrostNamespace::Verification, "execution_history");
        let read = SystemReadAuthority::resolve(
            &state.bifrost,
            &state.postgres,
            key.tenant,
            Some(self.system().await),
            &[table],
        )
        .await
        .expect("SYSTEM read authority resolves");
        let query = AuthorizedQueryRunner::new(
            Arc::clone(&state.bifrost),
            read.into_context(),
            CancellationToken::new(),
        );
        let ledger = ByteLedger::new(u64::MAX);
        let frames = StoredHistory::new(query, key, ByteLedger::new(u64::MAX))
            .frames(0)
            .await
            .expect("the input reads");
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
/// # Panics
/// Panics when anything is admitted or consumed early, the generation admits
/// two executions, a committed admission is never offered again, or the later
/// activity is lost.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_selection_admits_its_generation_once() {
    let site = Selecting::start().await;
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
/// # Panics
/// Panics when a snapshot selects other executions, results or an order, or an
/// unchanged one is admitted twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_holds_what_was_ingested_before_it_was_due() {
    let site = Selecting::start().await;
    let third = site.turn("cut", json!({"answer": "yes", "turn": 3})).await;
    let first = site.turn("cut", json!({"answer": "", "turn": 1})).await;
    let waiting = site.turn("cut", json!({"answer": "yes", "turn": 2})).await;
    let hidden = site.turn("cut", json!({"answer": "yes", "turn": 4})).await;

    let staged = site.support.server.stall_next_bifrost_write_into(HISTORY);
    let staged = staged.expect("Scribe stalls");
    let unkeyed = json!({"answer": "yes"});
    let (refused, ()) = tokio::join!(site.turn("cut", unkeyed), async {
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
    lists(&site.selection("cut", joined).await, &expected(&results));

    site.due_at("cut", site.now().await).await;
    assert_eq!(
        site.pass().await,
        [GroupHandoff::AlreadyEnqueued(joined)],
        "unchanged sources are the same snapshot at any cutoff"
    );
    assert_eq!(site.grouped("cut").await.len(), 4);
    lists(&site.selection("cut", at).await, &at_cutoff);
    lists(&site.selection("cut", after).await, &after_cutoff);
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
/// # Panics
/// Panics when a selection misses a source or costs anything else, or a scan
/// is not restricted.
#[tokio::test(flavor = "multi_thread")]
async fn a_selection_costs_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&[SELECT]);
    let site = Selecting::start().await;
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
    for scan in history {
        assert!(scan.contains(&agent), "one subject's history: {scan}");
        assert!(scan.contains("wyrd_ingested_at@"), "cut off: {scan}");
        assert!(
            !scan.contains(" data,") || scan.contains("AND sequence@3 = 0 AND"),
            "outputs keep their payload: {scan}"
        );
    }
    site.support
        .server
        .shutdown()
        .await
        .expect("the server stops");
}

impl Selecting {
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
