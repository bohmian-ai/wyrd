//! What one accepted execution keeps when it is asked for again, and how a
//! due schedule becomes exactly one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Float64Array, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use axum::http::StatusCode;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::drift::ObservationsTable;
use chrono::{DateTime, DurationRound as _, Utc};
use secrecy::ExposeSecret as _;
use serde_json::json;
use sqlx::AssertSqlSafe;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_verify_history::{Disposition, Source, Terminal};
use wyrd_client::Bifrost;
use wyrd_client::bifrost::{BifrostOptions, client_from_options};
use wyrd_runtime::DelegationStep;
use wyrd_runtime::principal::{PrincipalKind, PrincipalRef};
use wyrd_server_verification::RuntimeLimits;
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::drift::DriftEngine;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::scheduler::VerificationScheduler;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId};
use wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID;
use wyrd_spec::verification::{DriftWindow, VerificationVerdict};
use wyrd_sql::queries::verifier_executions::{
    ExecutionAuthority, ScheduleOutcome, ScheduleSkip, ScheduleTick, ScheduledAdmission,
    VerifierExecutionQueue,
};
use wyrd_testing::verification::PublishedLifecycle;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

use super::publication::EXECUTIONS;
use super::retirement::{hold_removal, sweeping};
use super::{HISTORY, PrincipalId, Site, WAIT, agent_turn};
use crate::pg_verification_groups::{block_admission, blocked_writer};
use crate::pg_verification_routes::{enqueue, execution_id};
use crate::pg_verification_runtime::Harness;

/// A schedule due once a year, so its window holds the last minutes.
const YEARLY: &str = "0 0 1 1 *";

/// A binding's queued executions, oldest first, when it next runs, and the
/// execution it admitted last.
type Held = (Vec<ExecutionId>, Option<DateTime<Utc>>, Option<ExecutionId>);

/// A Service with one schedule, able to write its own observations.
pub(super) struct Scheduled {
    /// The Service, which owns the schedule and is what it judges.
    service: CardUid,
    /// The Service's principal, whose authority its executions run under.
    pub(super) principal: PrincipalId,
    /// Its schedule.
    binding: BindingId,
    /// Its API key.
    key: String,
}

impl Site {
    /// Schedule `verifier` for a new, active Service named `name`, due now,
    /// dispatching the reactions of these digests on failure.
    ///
    /// # Panics
    /// Panics when a fixture step fails.
    pub(super) async fn schedule(
        &self,
        name: &str,
        verifier: &CardUid,
        reactions: Vec<String>,
    ) -> Scheduled {
        let tenant = self.server.data_tenant_id();
        let registered = self
            .server
            .bootstrap_service_in_tenant(tenant, name, &[])
            .await
            .expect("the Service registers");
        let reference = registered.card_ref().expect("a Service has a Card");
        let service = reference.uid.clone().expect("a registered Card has a UID");
        let Bootstrap::Machine { id, api_key, .. } = self
            .server
            .credential_registered_service(reference, &["admin"])
            .await
            .expect("the Service is credentialed")
        else {
            panic!("a Service credential is a machine's");
        };
        let seed = self.server.verification_fixture().await.expect("a fixture");
        let binding = seed
            .bind_schedule(&service, &service, verifier, YEARLY, reactions)
            .await
            .expect("the schedule projects");
        seed.activate(id, &service)
            .await
            .expect("the Service activates");
        self.bring_due(binding).await;
        Scheduled {
            service,
            principal: id,
            binding,
            key: api_key.expose_secret().to_owned(),
        }
    }

    /// Make `binding` due now.
    ///
    /// # Panics
    /// Panics when the update fails.
    async fn bring_due(&self, binding: BindingId) {
        sqlx::query(
            "UPDATE wyrd.verification_bindings \
             SET next_run_at = statement_timestamp() - INTERVAL '30 seconds' WHERE binding_id = $1",
        )
        .bind(binding.as_uuid())
        .execute(&self.pool)
        .await
        .expect("the schedule comes due");
    }

    /// What `binding` holds: its queued executions, when it next runs, and
    /// the execution it admitted last.
    ///
    /// # Panics
    /// Panics when the read fails or an identity is malformed.
    async fn holds(&self, binding: BindingId) -> Held {
        let (queued, next, last): (Vec<Uuid>, _, Option<Uuid>) = sqlx::query_as(
            "SELECT ARRAY(SELECT q.execution_id FROM wyrd.verification_queue q \
                           WHERE q.binding_id = b.binding_id ORDER BY q.created_at), \
                    b.next_run_at, b.last_execution_id \
             FROM wyrd.verification_bindings b WHERE b.binding_id = $1",
        )
        .bind(binding.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("the binding reads");
        let id = |id| ExecutionId::new(id).expect("a stored identity");
        (queued.into_iter().map(id).collect(), next, last.map(id))
    }

    /// When `binding` next runs.
    ///
    /// # Panics
    /// Panics when the read fails.
    async fn cursor(&self, binding: BindingId) -> Option<DateTime<Utc>> {
        sqlx::query_scalar(
            "SELECT next_run_at FROM wyrd.verification_bindings WHERE binding_id = $1",
        )
        .bind(binding.as_uuid())
        .fetch_one(&self.pool)
        .await
        .expect("the cursor reads")
    }

    /// Race two matching requests and a different one under one key through
    /// this server and `other` each, and return the one execution every
    /// answer names.
    ///
    /// # Panics
    /// Panics when nothing is accepted or an answer names another execution.
    async fn race(&self, other: &WyrdTestServer) -> ExecutionId {
        let requests = [&self.server, other]
            .into_iter()
            .flat_map(|server| [(server, 1), (server, 2), (server, 1)])
            .map(|(server, answer)| {
                let request = json!({
                    "verifier_card_uid": self.release,
                    "card_uid": self.service,
                    "inputs": {"answer": {"kind": "json", "value": answer}},
                });
                async move {
                    let key = Some("selected/window:0001?");
                    enqueue(server, &self.editor, &request, key).await
                }
            });
        let (mut accepted, mut conflicted) = (Vec::new(), Vec::new());
        for (status, answer) in futures_util::future::join_all(requests).await {
            match status {
                StatusCode::ACCEPTED => accepted.push(execution_id(&answer)),
                StatusCode::CONFLICT => conflicted.push(execution_id(&answer["details"])),
                _ => panic!("{status}: {answer}"),
            }
        }
        // Whichever content won, both servers asked for it and for the other.
        assert!(accepted.len() >= 2 && conflicted.len() >= 2);
        let first = accepted[0];
        let named = accepted.iter().chain(&conflicted);
        assert!(
            named.clone().all(|id| *id == first),
            "{accepted:?} {conflicted:?}"
        );
        first
    }

    /// One pass of the server's scheduler, with no worker beside it.
    ///
    /// # Panics
    /// Panics when the pass fails.
    pub(super) async fn pass(&self) -> Vec<ScheduleTick> {
        let scheduler = scheduler(&self.server);
        let ticks = scheduler.pass(&CancellationToken::new()).await;
        ticks.expect("the pass runs")
    }
}

/// The scheduler of `server`, which may be a replica, run one pass at a time.
pub(crate) fn scheduler(server: &WyrdTestServer) -> VerificationScheduler {
    let state = server.state();
    VerificationScheduler::new(
        state.postgres.wyrd().clone(),
        server.operator_pool(),
        VerifierExecutionQueue::default(),
        BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox())),
        DriftEngine::new(state.verification_state().clone(), Duration::from_secs(30)),
        Arc::clone(&state.tenant_policies),
        Duration::from_secs(1),
    )
}

impl Scheduled {
    /// Its occurrence over `window`, prepared under its owner's authority as a
    /// scheduler prepares one, delegated through `chain`, without being queued.
    ///
    /// # Panics
    /// Panics when the authority or the occurrence is refused.
    async fn occurrence(
        &self,
        site: &Site,
        window: DriftWindow,
        chain: Vec<DelegationStep>,
    ) -> ScheduledAdmission {
        let state = site.server.state();
        let conn = site.server.tenant_conn_for(site.server.data_tenant_id());
        let mut conn = conn.await.expect("a tenant");
        let authority =
            BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox()))
                .resolve(&mut conn, self.principal, &self.service)
                .await
                .expect("the authority reads")
                .expect("the owner is active");
        let mut accepted = authority.authority().clone();
        accepted.delegation_chain = chain;
        let system = authority.attribution().act_principal_id;
        let authority = ExecutionAuthority::background(accepted, system);
        let next = window.end + chrono::Duration::days(1);
        VerifierExecutionQueue::default()
            .prepare_scheduled(
                &mut conn,
                self.binding,
                window,
                &authority,
                window.end,
                next,
            )
            .await
            .expect("the occurrence prepares")
            .expect("the binding is ready")
    }

    /// Record one observation `record` of the Service, a minute old, whose
    /// `score` is `score`, and make it readable.
    ///
    /// # Panics
    /// Panics when the observation is refused.
    pub(super) async fn observe(&self, site: &Site, record: &str, score: f64) {
        let mut fields = ObservationsTable::arrow_fields();
        fields.push(Field::new(SUBJECT_CARD_UID, DataType::Utf8, true));
        let seen = (Utc::now() - chrono::Duration::minutes(1)).timestamp_micros();
        let columns = fields
            .iter()
            .map(|field| -> ArrayRef {
                match field.name().as_str() {
                    "record_id" => Arc::new(StringArray::from(vec![record])),
                    "series" => Arc::new(StringArray::from(vec!["score"])),
                    "num_value" => Arc::new(Float64Array::from(vec![score])),
                    "created_at" => Arc::new(
                        TimestampMicrosecondArray::from(vec![seen])
                            .with_data_type(field.data_type().clone()),
                    ),
                    SUBJECT_CARD_UID => Arc::new(StringArray::from(vec![self.service.as_str()])),
                    _ => arrow::array::new_null_array(field.data_type(), 1),
                }
            })
            .collect();
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
            .expect("the observation assembles");
        let grpc = site.server.grpc_url();
        let writer = client_from_options(site.server.base_url(), Some(&self.key), grpc.as_deref())
            .expect("a client")
            .for_workload(self.service.clone());
        Bifrost::connect_with(&writer, BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .write_batch("bifrost.drift.observations", &batch)
            .await
            .expect("the observation is accepted");
        site.server.flush_bifrost().await.expect("it publishes");
    }
}

/// An execution accepted just before midnight UTC is asked for again the
/// next day, under the same key, while it waits part way for a person. The
/// retry answers the same execution and changes nothing of its row: not its
/// bucket, authority, deadline or selected progress. Changed content
/// conflicts. The execution then finishes from the progress it had, and
/// keeps recording under its first day.
///
/// # Panics
/// Panics when the retry is another execution, moves or resets the first, or
/// recorded work is repeated.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_the_next_day_keeps_the_accepted_execution() {
    let site = Site::start(agent_turn).await;
    let request = |answer: u8| {
        json!({
            "verifier_card_uid": site.release,
            "card_uid": site.service,
            "inputs": {"answer": {"kind": "json", "value": answer}},
        })
    };
    let key = Some("selected-midnight-0001");
    let (status, accepted) = enqueue(&site.server, &site.editor, &request(1), key).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let execution = execution_id(&accepted);
    let worker = site.worker();
    let parked = site.parked(execution, 0).await;
    worker.stop().await;
    assert_eq!(site.calls().await, 2, "`review` called and reported");

    // Yesterday's last instant is when it was admitted, in its row and its
    // stored history alike.
    let stored = site.history(execution).await;
    let mut frames = stored
        .frames(parked.accepted_revision)
        .await
        .expect("the history reads");
    // The queue refuses to move an admission, so the fixture moves it with
    // the queue's own triggers off.
    let mut moved = site.pool.begin().await.expect("a transaction begins");
    for statement in [
        "SET LOCAL session_replication_role = replica".to_owned(),
        format!(
            "UPDATE wyrd.verification_queue SET admission_at = \
             date_trunc('day', statement_timestamp(), 'UTC') - INTERVAL '1 millisecond' \
             WHERE execution_id = '{execution}'"
        ),
    ] {
        sqlx::query(AssertSqlSafe(statement))
            .execute(&mut *moved)
            .await
            .expect("the admission moves");
    }
    moved.commit().await.expect("the admission is yesterday's");
    let before = site.row(execution).await;
    assert!(
        before.admission_at.date_naive() < Utc::now().date_naive(),
        "{before:?}"
    );
    for frame in &mut frames {
        frame.header.key.admission_at = before.admission_at;
    }
    site.store(&frames).await;
    let authority = async || -> (String, uuid::Uuid, uuid::Uuid) {
        sqlx::query_as(
            "SELECT authority::text, sub_principal_id, act_principal_id \
             FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&site.pool)
        .await
        .expect("the authority reads")
    };
    let accepted_as = authority().await;

    let (status, replay) = enqueue(&site.server, &site.editor, &request(1), key).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(execution_id(&replay), execution);
    assert_eq!(site.queued().await, 1, "a retry queues nothing");
    let (status, conflict) = enqueue(&site.server, &site.editor, &request(2), key).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(conflict["details"]["execution_id"], execution.to_string());
    assert_eq!(site.row(execution).await, before, "a retry changes nothing");
    assert_eq!(authority().await, accepted_as);

    let receipt = site.approve(execution).await;
    let worker = site.worker();
    let done = site.until(execution, |row| row.status == "completed").await;
    worker.stop().await;
    assert_eq!(site.calls().await, 4, "only `publish` ran after the retry");
    assert_eq!(done.admission_at, before.admission_at);
    assert!(done.accepted_revision > before.accepted_revision);
    let history = site.folded(execution, done.selected()).await;
    site.resumed_on(execution, &history, &receipt).await;
    site.server.shutdown().await.expect("the server stops");
}

/// One commit decides three requests under a key: it admits the first, replays
/// it for the second and refuses the third, whose content differs. Its reply is
/// lost, and before the writer looks again the execution ends and its key's
/// protection passes. Each caller still gets the first decision and nothing new
/// is queued. When the worker removed the job meanwhile, none can be confirmed, so
/// all three are answered 503 and still nothing is queued.
///
/// # Panics
/// Panics when the three are not decided together, an answer changes, or
/// another execution is queued.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_keeps_what_was_decided_for_every_request_under_a_key() {
    let site = Box::pin(Site::start_from(WyrdTestServer::builder(), agent_turn)).await;
    let submissions = site.server.state().verification.submissions();
    let request = |verifier: &CardUid, answer: u8| {
        json!({
            "verifier_card_uid": verifier,
            "card_uid": site.service,
            "inputs": {"answer": {"kind": "json", "value": answer}},
        })
    };
    let missing = CardUid::from_uuid(Uuid::now_v7()).expect("a Card UID");
    for (key, removed) in [("lost-expired-0001", false), ("lost-removed-0001", true)] {
        // A request that takes no key holds the key's lane while the three
        // queue behind it, in order, so one write decides them together.
        let waiting = async |count: usize| {
            while submissions.pending() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let send = async |behind: usize, body: serde_json::Value| {
            waiting(behind).await;
            enqueue(&site.server, &site.editor, &body, Some(key)).await
        };
        let first = submissions.sink().hold_next_answers();
        let answered = tokio::time::timeout(WAIT * 2, async {
            tokio::join!(
                send(0, request(&missing, 1)),
                send(1, request(&site.assertion, 1)),
                send(2, request(&site.assertion, 1)),
                send(3, request(&site.assertion, 2)),
                async {
                    first.arrived().await;
                    waiting(4).await;
                    submissions.sink().lose_next_submission_reply();
                    let lost = submissions.sink().hold_next_answers();
                    first.release();
                    lost.arrived().await;
                    assert_eq!(submissions.pending(), 3, "one write holds all three");
                    let execution: Uuid = sqlx::query_scalar(
                        "SELECT execution_id FROM wyrd.verification_queue \
                         ORDER BY created_at DESC LIMIT 1",
                    )
                    .fetch_one(&site.pool)
                    .await
                    .expect("the first was admitted");
                    let execution = ExecutionId::new(execution).expect("an execution ID");
                    let worker = site.worker();
                    site.until(execution, |row| row.status == "completed").await;
                    site.cleared(execution).await;
                    worker.stop().await;
                    site.change(
                        execution,
                        "settled_at = statement_timestamp() - INTERVAL '5 minutes'",
                    )
                    .await;
                    if removed {
                        let sweeper = site.worker_within(sweeping(Duration::from_millis(200)));
                        site.removed(execution).await;
                        sweeper.stop().await;
                    }
                    lost.release();
                    execution
                }
            )
        });
        let (absent, admitted, replayed, conflicted, execution) =
            answered.await.expect("every request is answered");
        assert_eq!(absent.0, StatusCode::NOT_FOUND, "{}", absent.1);
        if removed {
            for (status, answer) in [admitted, replayed, conflicted] {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{answer}");
            }
        } else {
            for (status, answer) in [admitted, replayed] {
                assert_eq!(status, StatusCode::ACCEPTED, "{answer}");
                assert_eq!(execution_id(&answer), execution);
            }
            let (status, answer) = conflicted;
            assert_eq!(status, StatusCode::CONFLICT, "{answer}");
            assert_eq!(execution_id(&answer["details"]), execution);
        }
        assert_eq!(
            site.queued().await,
            i64::from(!removed),
            "{key} queues nothing more"
        );
    }
    site.server.shutdown().await.expect("the server stops");
}

/// Matching and conflicting requests under one key race through two servers
/// over one database. Every accepted one names one execution and every
/// conflict names it too, through an approval wait of more than five minutes,
/// a restarted server, and its end. Five minutes after that both servers are
/// new, and while a worker removes the ended job another race admits one
/// replacement, which keeps the key. Both results stay readable by their own
/// IDs.
///
/// # Panics
/// Panics when a window admits any other number of executions, an answer names
/// another one, or either result cannot be read.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_names_one_execution_per_window_across_servers() {
    // An approval waits no longer than its execution may take.
    let builder = || {
        WyrdTestServer::builder().with_verification_runtime_limits_for_test(RuntimeLimits {
            execution_timeout: Duration::from_hours(1),
            ..RuntimeLimits::default()
        })
    };
    let mut site = Box::pin(Site::start_from(builder(), agent_turn)).await;
    let replica = async |site: &Site| {
        let replica = site.server.start_replica(WyrdTestServer::builder()).await;
        replica.expect("a replica starts")
    };
    let mut second = replica(&site).await;
    let mut finished: Vec<ExecutionId> = Vec::new();
    for _window in 1..=2 {
        let (execution, worker) = if let Some(&ended) = finished.last() {
            let gate = hold_removal(&site.pool, ended).await;
            let worker = site.worker_within(sweeping(Duration::from_millis(200)));
            site.held().await;
            let (execution, ()) = tokio::join!(site.race(&second), async {
                gate.rollback().await.expect("the removal proceeds");
            });
            site.removed(ended).await;
            (execution, worker)
        } else {
            (site.race(&second).await, site.worker())
        };
        assert_eq!(site.queued().await, 1, "one execution per window");
        assert!(!finished.contains(&execution), "a replacement is new");
        // This fixture's replica serves no peer reads, so what it accepted is
        // read here once it is published.
        second.flush_bifrost().await.expect("the replica publishes");
        site.parked(execution, 0).await;
        worker.stop().await;
        site.change(
            execution,
            "created_at = created_at - INTERVAL '6 minutes', \
             next_attempt_at = next_attempt_at - INTERVAL '6 minutes', \
             updated_at = updated_at - INTERVAL '6 minutes'",
        )
        .await;
        second.shutdown().await.expect("the replica stops");
        second = replica(&site).await;
        assert_eq!(site.race(&second).await, execution, "while it waits");

        site.approve(execution).await;
        let worker = site.worker();
        site.until(execution, |row| row.status == "completed").await;
        site.cleared(execution).await;
        worker.stop().await;
        assert_eq!(site.race(&second).await, execution, "after it ends");
        assert_eq!(site.queued().await, 1);
        site.change(
            execution,
            "settled_at = statement_timestamp() - INTERVAL '5 minutes'",
        )
        .await;
        finished.push(execution);
        second.shutdown().await.expect("the replica stops");
        let root = site.model.uri().parse().expect("model URL");
        let builder = builder().with_gateway_provider_root_for_test(root);
        let server = Box::pin(site.server.restart_bound(builder)).await;
        site.server = server.expect("the server restarts");
        second = replica(&site).await;
    }
    let mut results = Vec::new();
    for execution in finished {
        let (status, served) = site.inspect(execution).await;
        assert_eq!(status, StatusCode::OK, "{served}");
        assert_eq!(served["result"]["outcome"]["verdict"], "passed", "{served}");
        results.push(served["result_id"].clone());
    }
    assert_ne!(results[0], results[1], "each has its own result");
    for server in [second, site.server] {
        server.shutdown().await.expect("the server stops");
    }
}

/// A due schedule becomes one execution over the observations its window held
/// when it was prepared. While that execution's commit is held, and after the
/// commit is lost, the schedule stays due and nothing is queued; the retried
/// commit queues it and moves the schedule on together, once. An observation
/// of the same window recorded afterwards is not judged.
///
/// # Panics
/// Panics when a lost commit moves the schedule or queues work, the window is
/// used twice, or the late observation changes the verdict.
#[tokio::test(flavor = "multi_thread")]
async fn a_scheduled_window_is_consumed_once_with_its_pinned_population() {
    let site = Site::start(agent_turn).await;
    let tenant = site.server.data_tenant_id();
    site.server
        .ensure_builtin_table_for_test(tenant, "drift", "observations")
        .await
        .expect("the observation table exists");
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let verifier = seed
        .custom_drift_verifier("scheduled-score", "score", 1.0, 0.5)
        .await
        .expect("the Verifier registers");
    let scheduled = site
        .schedule("scheduled-subject", &verifier, Vec::new())
        .await;
    scheduled.observe(&site, "in-time", 1.0).await;
    let due = site.cursor(scheduled.binding).await;

    let blocker = block_admission(&site.pool).await;
    let ticks = site.pass().await;
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(execution),
            next_run_at,
            ..
        },
    ] = ticks[..]
    else {
        panic!("the schedule calls for one execution: {ticks:?}");
    };
    let lost = blocked_writer(&site.pool).await;
    assert_eq!(site.cursor(scheduled.binding).await, due, "it is still due");
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(lost)
        .fetch_one(&site.pool)
        .await
        .expect("the commit is lost");
    assert!(ended, "the lost transaction ended");
    while blocked_writer(&site.pool).await == lost {}
    assert_eq!(site.cursor(scheduled.binding).await, due, "it is still due");
    assert_eq!(site.queued().await, 0, "a lost commit queues nothing");

    blocker.rollback().await.expect("the retry proceeds");
    let row = site.until(execution, |_| true).await;
    assert_eq!((row.status.as_str(), row.accepted_revision), ("pending", 0));
    assert_eq!(site.cursor(scheduled.binding).await, next_run_at);
    assert!(next_run_at > due, "the schedule moved on");
    assert!(site.pass().await.is_empty(), "the window is used once");
    assert_eq!(site.queued().await, 1);
    let input = site.folded(execution, row.selected()).await.admission;
    let Some(Source::Schedule(selected)) = input.source else {
        panic!("a scheduled execution pins its window: {input:?}");
    };
    assert_eq!(selected.record_ids, ["in-time"]);
    assert_eq!(Some(selected.window.end), due);

    scheduled.observe(&site, "late", 100.0).await;
    let worker = site.worker();
    site.until(execution, |row| row.status == "completed").await;
    site.cleared(execution).await;
    worker.stop().await;
    let published = site.current(execution).await.terminal;
    let Some(Terminal {
        disposition: Disposition::Won(won),
        ..
    }) = published
    else {
        panic!("the execution wins: {published:?}");
    };
    assert_eq!(won.verdict, VerificationVerdict::Passed);
    site.server.shutdown().await.expect("the server stops");
}

/// The execution one scheduler pass prepared, from its `ticks`.
///
/// # Panics
/// Panics when the pass prepared anything but one.
fn prepared(ticks: &[ScheduleTick]) -> ExecutionId {
    let [
        ScheduleTick {
            outcome: ScheduleOutcome::Enqueued(execution),
            ..
        },
    ] = ticks
    else {
        panic!("the schedule calls for one execution: {ticks:?}");
    };
    *execution
}

/// The binding, candidate and original execution of every replay `scheduler`
/// still holds, reported by passes until one finds none, in binding order.
///
/// # Panics
/// Panics when a pass reports anything but replays.
async fn drained(
    scheduler: &VerificationScheduler,
) -> Vec<(BindingId, ExecutionId, Option<ExecutionId>)> {
    let mut reported = Vec::new();
    loop {
        let ticks = scheduler.replay_pass(&CancellationToken::new()).await;
        if ticks.is_empty() {
            reported.sort_unstable();
            return reported;
        }
        reported.extend(ticks.into_iter().map(|tick| match tick.outcome {
            ScheduleOutcome::Replayed {
                candidate,
                original,
            } => (tick.binding_id, candidate, original),
            other => panic!("only replays are reported: {other:?}"),
        }));
    }
}

/// The one occurrence later replay passes of `scheduler` report as replayed: its
/// candidate and the original execution it was answered with.
///
/// # Panics
/// Panics when a pass reports anything else, or none reports one
/// within [`WAIT`].
async fn replayed(scheduler: &VerificationScheduler) -> (ExecutionId, Option<ExecutionId>) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match scheduler.replay_pass(&CancellationToken::new()).await[..] {
            [] => {}
            [
                ScheduleTick {
                    outcome:
                        ScheduleOutcome::Replayed {
                            candidate,
                            original,
                        },
                    ..
                },
            ] => return (candidate, original),
            ref other => panic!("one occurrence is replayed: {other:?}"),
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no occurrence is reported replayed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The actor and recorded detail of every Bifrost read decision recorded for
/// `subject`, oldest first.
///
/// # Panics
/// Panics when the audit is not retained or cannot be read.
async fn reads_for(server: &WyrdTestServer, subject: PrincipalId) -> Vec<(String, String)> {
    server
        .await_audit_retained()
        .await
        .expect("audit is retained");
    let theirs =
        format!("operation = 'bifrost.query.read_decision' AND sub_principal_id = '{subject}'");
    let decisions =
        server.retained_audit_records(server.data_tenant_id(), "act_principal_id, detail", &theirs);
    let decisions = decisions.await.expect("retained audit reads");
    let read = |row: Vec<Option<String>>| {
        let [Some(actor), Some(detail)] = <[_; 2]>::try_from(row).expect("two columns") else {
            panic!("a read decision names its actor and detail");
        };
        (actor, detail)
    };
    decisions.into_iter().map(read).collect()
}

/// Wait until everything `server` staged is stored and queued.
///
/// # Panics
/// Panics when an outbox does not empty within [`WAIT`].
async fn settled(server: &WyrdTestServer) {
    let deadline = std::time::Instant::now() + WAIT;
    let state = server.state();
    assert_eq!(state.bifrost.scribe_outbox().settle(deadline).await, 0);
    let submissions = state.verification.submissions();
    assert_eq!(submissions.settle(deadline).await, 0);
}

/// Two replicas prepare the same due window under different identities, and
/// neither queues anything before Scribe holds its input. One commit queues
/// one job over the exact population and moves the schedule once, but its
/// reply is lost. By the time it is retried the schedule has admitted a later
/// window and the first job has ended and been removed. While what was
/// published is delayed, the retry learns nothing and changes nothing; once
/// it is readable, the other replica's candidate recovers the first
/// execution's identity and still changes nothing. Each scheduler learns its
/// candidate's outcome from a later replay pass. The writer reads nothing from
/// Bifrost, whereas each replay costs one queue read and one Bifrost read.
///
/// # Panics
/// Panics when a window is admitted twice, a replay queues work, moves the
/// schedule or replaces the later execution, a wrong identity is found or
/// reported, or a read costs more.
#[tokio::test(flavor = "multi_thread")]
async fn a_window_replayed_after_its_job_is_removed_recovers_its_first_execution() {
    let capture =
        StatementCapture::installed(&["verification.submissions", "verification.schedule"]);
    let site = Box::pin(Site::start_from(WyrdTestServer::builder(), agent_turn)).await;
    let tenant = site.server.data_tenant_id();
    for (namespace, table) in [("drift", "observations"), ("verification", "executions")] {
        site.server
            .ensure_builtin_table_for_test(tenant, namespace, table)
            .await
            .expect("the table exists");
    }
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let verifier = seed
        .custom_drift_verifier("replayed-score", "score", 1.0, 0.5)
        .await
        .expect("the Verifier registers");
    let scheduled = site
        .schedule("replayed-subject", &verifier, Vec::new())
        .await;
    let binding = scheduled.binding;
    scheduled.observe(&site, "in-time", 1.0).await;
    let due = site.cursor(binding).await;

    let mut replicas = Vec::new();
    for _ in 0..2 {
        let replica = site.server.start_replica(WyrdTestServer::builder()).await;
        let replica = replica.expect("a replica starts");
        let unacknowledged = replica
            .stall_bifrost_writes_into(HISTORY)
            .expect("the replica has a Scribe");
        let scheduler = scheduler(&replica);
        let ticks = scheduler.pass(&CancellationToken::new()).await;
        let candidate = prepared(&ticks.expect("the pass runs"));
        unacknowledged.wait_entered().await;
        replicas.push((replica, scheduler, unacknowledged, candidate));
    }
    assert_eq!(
        capture.take_submissions(),
        2,
        "the capture sees each pass select its population"
    );
    let (late, late_scheduler, late_ack, late_candidate) = replicas.pop().expect("two replicas");
    let (first, first_scheduler, first_ack, execution) = replicas.pop().expect("two replicas");
    assert_ne!(execution, late_candidate);
    assert_eq!(
        site.holds(binding).await,
        (vec![], due, None),
        "nothing is queued before its input is acknowledged"
    );

    let submissions = first.state().verification.submissions();
    let committed = submissions.sink().hold_next_answers();
    submissions.sink().lose_next_candidate_reply();
    first_ack.release();
    committed.arrived().await;
    let row = site.row(execution).await;
    assert_eq!((row.status.as_str(), row.accepted_revision), ("pending", 0));
    let (queued, next, last) = site.holds(binding).await;
    assert_eq!((queued, last), (vec![execution], Some(execution)));
    assert!(next > due, "the schedule moved on");
    let flushed = first.state().flush_scribe_for_test().await;
    flushed.expect("the acknowledged input publishes");
    let input = site.folded(execution, row.selected()).await.admission;
    let Some(Source::Schedule(selected)) = input.source else {
        panic!("a scheduled execution pins its window: {input:?}");
    };
    assert_eq!(selected.record_ids, ["in-time"]);
    assert_eq!(Some(selected.window.end), due);

    let unpublished = PublicationFault::default();
    unpublished.withhold_after(EXECUTIONS, 0);
    let worker = site.worker_through(unpublished.clone(), Harness::limits());
    site.until(execution, |row| row.status == "completed").await;
    site.cleared(execution).await;
    // The worker schedules too, so it ends before the later window is due.
    worker.stop().await;
    site.bring_due(binding).await;
    let later = prepared(&site.pass().await);
    site.until(later, |_| true).await;
    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(execution.as_uuid())
        .execute(&site.pool)
        .await
        .expect("the first job is removed");
    assert_eq!(removed.rows_affected(), 1);
    let held = site.holds(binding).await;
    assert_eq!((&held.0, held.2), (&vec![later], Some(later)));
    assert_eq!(
        capture.take_submissions(),
        1,
        "the later pass selects its population; neither admission reads Bifrost"
    );
    let admitting = capture.take_touching(&["verification_queue"]);
    assert!(!admitting.is_empty(), "the capture sees admission");
    let lookups = admitting
        .iter()
        .filter(|(span, _)| span == "verification.schedule.prior.live");
    assert_eq!(lookups.count(), 0, "admission replays nothing");

    committed.release();
    assert_eq!(
        replayed(&first_scheduler).await,
        (execution, None),
        "a delayed proof leaves the occurrence unresolved"
    );
    // Every queue statement the writer and the reporting passes issue: one
    // lookup, and the candidate check and reservation fence of any write.
    let cost = || {
        let queue = capture.take_touching(&["verification_queue"]);
        (queue.len(), capture.take_submissions())
    };
    assert_eq!(cost(), (3, 1));
    assert_eq!(site.holds(binding).await, held);

    assert!(site.restore(&unpublished, 0).await > 0);
    site.server.flush_bifrost().await.expect("it publishes");
    late_ack.release();
    assert_eq!(
        replayed(&late_scheduler).await,
        (late_candidate, Some(execution)),
        "the published occurrence names its first execution"
    );
    assert_eq!(cost(), (3, 1));
    assert_eq!(site.holds(binding).await, held);

    for server in [first, late, site.server] {
        server.shutdown().await.expect("the server stops");
    }
}

/// One scheduler's replays are read for whoever is accountable for them. One
/// occurrence of an owner costs one Bifrost read and so do fifty, each naming
/// its own original. Occurrences of two owners, one of them also through a
/// delegate, cost one read for each of the three, recorded for that owner
/// through that delegation with SYSTEM as actor. A read that never answers
/// holds up no submission, and stopping reports its occurrence unresolved.
///
/// # Panics
/// Panics when an original is missing or wrong, the reads cost more in all or
/// name another subject, actor or delegation, a submission waits, or a stopped
/// replay goes unreported.
#[tokio::test(flavor = "multi_thread")]
async fn replays_are_read_once_for_each_accountable_authority() {
    let capture = StatementCapture::installed(&["verification.schedule"]);
    let site = Box::pin(Site::start_from(WyrdTestServer::builder(), agent_turn)).await;
    let tenant = site.server.data_tenant_id();
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let verifier = seed
        .custom_drift_verifier("shared-score", "score", 1.0, 0.5)
        .await
        .expect("the Verifier registers");
    let mine = site.schedule("replayed-mine", &verifier, Vec::new()).await;
    let other = site.schedule("replayed-other", &verifier, Vec::new()).await;
    let end = Utc::now().duration_trunc(chrono::Duration::hours(1));
    let end = end.expect("an hour") - chrono::Duration::hours(1);
    let window = DriftWindow {
        start: end - chrono::Duration::hours(1),
        end,
    };
    let delegate = DelegationStep {
        principal: PrincipalRef {
            id: PrincipalId::new(Uuid::now_v7()),
            kind: PrincipalKind::User,
            workload_uid: None,
            credential_id: None,
        },
    };
    let delegate_id = delegate.principal.id.to_string();
    let direct = mine.occurrence(&site, window, Vec::new()).await;
    let delegated = mine.occurrence(&site, window, vec![delegate]).await;
    let theirs = other.occurrence(&site, window, Vec::new()).await;

    // Fifty bindings of one owner, then one more of each authority, each with
    // its own published original.
    let mut expected = Vec::new();
    let mut offered = Vec::new();
    let authorities =
        std::iter::repeat_n(&direct, 50).chain([&direct, &theirs, &direct, &delegated]);
    for (nth, prepared) in (0..).zip(authorities) {
        let mut occurrence = prepared.clone();
        occurrence.binding_id = BindingId::new_v7();
        occurrence.job.execution_id = ExecutionId::new_v7();
        let admitted = window.end + chrono::Duration::seconds(nth);
        let binding = Some(occurrence.binding_id);
        let mut original =
            PublishedLifecycle::new(&seed, (&mine.service, &verifier), binding, admitted, None);
        original.window = Some(window);
        original.publish(PublishedLifecycle::ENDED);
        expected.push((
            occurrence.binding_id,
            occurrence.job.execution_id,
            Some(original.execution()),
        ));
        offered.push(occurrence);
    }
    site.server.flush_bifrost().await.expect("they publish");

    let producer = scheduler(&site.server);
    let named = async |range: std::ops::Range<usize>| {
        for occurrence in &offered[range.clone()] {
            producer.hand_back_unresolved(tenant, occurrence);
        }
        let mut wanted = expected[range].to_vec();
        wanted.sort_unstable();
        assert_eq!(drained(&producer).await, wanted);
        capture.take_submissions()
    };
    assert_eq!(named(0..1).await, 1);
    assert_eq!(named(0..50).await, 1, "fifty cost what one does");

    let owners = [(mine.principal, 2), (other.principal, 1)];
    let mut before = Vec::new();
    for (owner, _) in owners {
        before.push(reads_for(&site.server, owner).await.len());
    }
    assert_eq!(named(50..54).await, 3, "one read for each authority");
    let system = direct.job.authority().attribution().act_principal_id;
    let mut through = Vec::new();
    for ((owner, reads), before) in owners.into_iter().zip(before) {
        let recorded = reads_for(&site.server, owner).await.split_off(before);
        assert_eq!(recorded.len(), reads, "{owner}: {recorded:?}");
        for (actor, detail) in recorded {
            assert_eq!(actor, system.to_string());
            through.extend(detail.contains(&delegate_id).then_some(owner));
        }
    }
    assert_eq!(through, [mine.principal], "one read was delegated");

    let stall = site
        .server
        .state()
        .bifrost
        .query_stream_fault()
        .stall_next_after_schema();
    producer.hand_back_unresolved(tenant, &direct);
    let stop = CancellationToken::new();
    let (reported, ()) = tokio::join!(producer.replay_pass(&stop), async {
        stall.wait_entered().await;
        site.submit().await;
        stop.cancel();
    });
    let unresolved = ScheduleOutcome::Replayed {
        candidate: direct.job.execution_id,
        original: None,
    };
    let outcomes: Vec<_> = reported.iter().map(|tick| tick.outcome).collect();
    assert_eq!(
        outcomes,
        [unresolved],
        "the read was stalled until the stop"
    );
    site.server.shutdown().await.expect("the server stops");
}

/// A scheduler with three places meets four due schedules another replica
/// admits first. It prepares three and leaves the fourth due. Its three come
/// back replayed while publication is held, two of them with their job gone,
/// and keep their places: the fourth schedule, due again, is not prepared.
/// Once publication is released each is reported once with its first
/// execution, the one still queued without a read. Every place is then free
/// again.
///
/// # Panics
/// Panics when a full scheduler prepares, stages or moves an occurrence, a
/// replay is lost, repeated or misnamed, or a place is not returned.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_scheduler_leaves_occurrences_due_and_loses_no_replay() {
    const PLACES: usize = 3;
    let capture = StatementCapture::installed(&["verification.schedule"]);
    let site = Box::pin(Site::start_from(WyrdTestServer::builder(), agent_turn)).await;
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let verifier = seed
        .custom_drift_verifier("crowded-score", "score", 1.0, 0.5)
        .await
        .expect("the Verifier registers");
    let mut bindings = Vec::new();
    for name in ["crowded-a", "crowded-b", "crowded-c", "crowded-d"] {
        let scheduled = site.schedule(name, &verifier, Vec::new()).await;
        scheduled.observe(&site, name, 1.0).await;
        bindings.push(scheduled.binding);
    }
    let admitted = |ticks: Vec<ScheduleTick>| -> BTreeMap<BindingId, ExecutionId> {
        let execution = |tick: ScheduleTick| match tick.outcome {
            ScheduleOutcome::Enqueued(execution) => (tick.binding_id, execution),
            other => panic!("the schedule calls for an execution: {other:?}"),
        };
        ticks.into_iter().map(execution).collect()
    };

    let late = site.server.start_replica(WyrdTestServer::builder()).await;
    let late = late.expect("a replica starts");
    let stalled = late.stall_bifrost_writes_into(HISTORY).expect("a Scribe");
    let full = scheduler(&late).with_candidate_places(PLACES);
    let pass = async || {
        let ticks = full.pass(&CancellationToken::new()).await;
        admitted(ticks.expect("the pass runs"))
    };
    let candidates = pass().await;
    assert_eq!(candidates.len(), PLACES);
    let deferred = bindings.iter().find(|one| !candidates.contains_key(one));
    let deferred = *deferred.expect("one stays due");
    let due = site.cursor(deferred).await;
    assert_eq!(capture.take_submissions(), PLACES, "each is selected");
    assert!(pass().await.is_empty(), "no place is free");
    assert_eq!(site.holds(deferred).await, (vec![], due, None));

    let originals = admitted(site.pass().await);
    assert_eq!(originals.len(), bindings.len());
    assert_eq!(capture.take_submissions(), bindings.len());
    // The worker schedules too, so nothing is still due when it starts.
    settled(&site.server).await;
    let unpublished = PublicationFault::default();
    unpublished.withhold_after(EXECUTIONS, 0);
    let worker = site.worker_through(unpublished.clone(), Harness::limits());
    for execution in originals.values() {
        site.until(*execution, |row| row.status == "completed")
            .await;
        site.cleared(*execution).await;
    }
    worker.stop().await;
    let gone: Vec<_> = candidates.keys().take(PLACES - 1).collect();
    for binding in gone {
        let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
            .bind(originals[binding].as_uuid())
            .execute(&site.pool)
            .await
            .expect("the job is removed");
        assert_eq!(removed.rows_affected(), 1);
    }

    stalled.release();
    settled(&late).await;
    site.bring_due(deferred).await;
    let held = site.holds(deferred).await;
    assert!(
        pass().await.is_empty(),
        "unreported replays keep the places"
    );
    assert_eq!(capture.take_submissions(), 0, "nothing is selected");
    assert_eq!(site.holds(deferred).await, held);

    assert!(site.restore(&unpublished, 0).await > 0);
    site.server.flush_bifrost().await.expect("it publishes");
    let expected: Vec<_> = candidates
        .iter()
        .map(|(binding, candidate)| (*binding, *candidate, Some(originals[binding])))
        .collect();
    assert_eq!(drained(&full).await, expected);
    assert_eq!(
        capture.take_submissions(),
        PLACES - 1,
        "the queued one needs no read"
    );

    let stalled = late.stall_bifrost_writes_into(HISTORY).expect("a Scribe");
    for binding in bindings {
        site.bring_due(binding).await;
    }
    assert_eq!(pass().await.len(), PLACES, "every place was returned");
    stalled.release();
    settled(&late).await;
    for server in [late, site.server] {
        server.shutdown().await.expect("the server stops");
    }
}

/// A schedule whose Verifier could never record its run is skipped and moves
/// on, so it neither queues impossible work nor stays due for ever.
///
/// # Panics
/// Panics when it is queued, reported otherwise, or stays due.
#[tokio::test(flavor = "multi_thread")]
async fn an_impossible_scheduled_occurrence_is_skipped() {
    let site = Site::start(agent_turn).await;
    let seed = site.server.verification_fixture().await.expect("a fixture");
    let wide = json!({
        "steps": [{"id": "large", "foreach": {"count": 25_000}, "action": {
            "kind": "code", "entrypoint": "f",
            "source": {"inline": "def f():\n    return 1\n"}, "inputs": {}}}],
        "requirements": [{"id": "ran", "statement": "It ran.", "check": {
            "kind": "assert", "path": "steps.large.status",
            "operator": "equals", "expected": "succeeded"}}],
    });
    let verifier = seed
        .verifier("scheduled-wide", &wide)
        .await
        .expect("the Verifier registers");
    let scheduled = site
        .schedule("scheduled-wide-subject", &verifier, Vec::new())
        .await;
    let due = site.cursor(scheduled.binding).await;
    let ticks = site.pass().await;
    let [tick] = &ticks[..] else {
        panic!("one occurrence is decided: {ticks:?}");
    };
    assert_eq!(
        tick.outcome,
        ScheduleOutcome::Skipped(ScheduleSkip::InputTooLarge)
    );
    let next = site.cursor(scheduled.binding).await;
    assert!(next > due && next == tick.next_run_at, "{next:?}");
    assert_eq!(site.queued().await, 0, "impossible work is queued");
    assert!(site.pass().await.is_empty(), "it is decided once");
    site.server.shutdown().await.expect("the server stops");
}
