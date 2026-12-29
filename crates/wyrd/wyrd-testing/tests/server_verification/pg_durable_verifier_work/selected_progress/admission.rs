//! What one accepted execution keeps when it is asked for again, and how a
//! due schedule becomes exactly one.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Float64Array, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use axum::http::StatusCode;
use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::drift::ObservationsTable;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;
use serde_json::json;
use sqlx::AssertSqlSafe;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_verify_history::{Disposition, Source, Terminal};
use wyrd_client::Bifrost;
use wyrd_client::bifrost::{BifrostOptions, client_from_options};
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::drift::DriftEngine;
use wyrd_server_verification::fault::PublicationFault;
use wyrd_server_verification::scheduler::VerificationScheduler;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId};
use wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID;
use wyrd_spec::verification::{DriftWindow, VerificationVerdict};
use wyrd_sql::queries::verifier_executions::{
    ScheduleOutcome, ScheduleSkip, ScheduleTick, ScheduledAdmission, VerifierExecutionQueue,
};
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

use super::publication::EXECUTIONS;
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
    /// scheduler prepares one, without being queued.
    ///
    /// # Panics
    /// Panics when the authority or the occurrence is refused.
    async fn occurrence(&self, site: &Site, window: DriftWindow) -> ScheduledAdmission {
        let state = site.server.state();
        let conn = site.server.tenant_conn_for(site.server.data_tenant_id());
        let mut conn = conn.await.expect("a tenant");
        let authority =
            BackgroundAuthority::new(state.auth.tenant_issuer(state.bifrost.scribe_outbox()))
                .resolve(&mut conn, self.principal, &self.service)
                .await
                .expect("the authority reads")
                .expect("the owner is active");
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

/// The original execution of each occurrence `tenant` hands back to
/// `scheduler` in one batch, in no order, as its next replay pass reports it.
///
/// # Panics
/// Panics when the pass reports anything but replays.
async fn originals(
    scheduler: &VerificationScheduler,
    tenant: DataTenantId,
    occurrences: &[ScheduledAdmission],
) -> Vec<Option<ExecutionId>> {
    for occurrence in occurrences {
        scheduler.hand_back_unresolved(tenant, occurrence.clone());
    }
    let ticks = scheduler.replay_pass(&CancellationToken::new()).await;
    let original = |tick: ScheduleTick| match tick.outcome {
        ScheduleOutcome::Replayed { original, .. } => original,
        other => panic!("only replays are reported: {other:?}"),
    };
    ticks.into_iter().map(original).collect()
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

/// The actor of every Bifrost read decision recorded for `subject`.
///
/// # Panics
/// Panics when the audit is not retained or cannot be read.
async fn read_actors(server: &WyrdTestServer, subject: PrincipalId) -> Vec<Option<String>> {
    server
        .await_audit_retained()
        .await
        .expect("audit is retained");
    let theirs =
        format!("operation = 'bifrost.query.read_decision' AND sub_principal_id = '{subject}'");
    let decisions =
        server.retained_audit_records(server.data_tenant_id(), "act_principal_id", &theirs);
    let decisions = decisions.await.expect("retained audit reads");
    decisions.into_iter().flatten().collect()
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
/// Bifrost, whereas each replay costs one queue read and one Bifrost read,
/// which fifty occurrences of one owner share. Another owner's occurrence is
/// its own read, for the owner accountable for it with SYSTEM as actor.
///
/// # Panics
/// Panics when a window is admitted twice, a replay queues work, moves the
/// schedule or replaces the later execution, a wrong identity is found or
/// reported, or a read costs more or names another subject or actor.
#[tokio::test(flavor = "multi_thread")]
async fn a_window_replayed_after_its_job_is_removed_recovers_its_first_execution() {
    let capture =
        StatementCapture::installed(&["verification.submissions", "verification.schedule"]);
    let builder = WyrdTestServer::builder().with_verification_retirement_for_test();
    let site = Box::pin(Site::start_from(builder, agent_turn)).await;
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

    // One owner's fifty occurrences cost what one does: 49 windows nothing was
    // published for, and the one that was.
    let mine = scheduled.occurrence(&site, selected.window).await;
    let mut asked = vec![mine.clone(); 1_100];
    for (day, absent) in (1..).zip(&mut asked[1..]) {
        absent.window.end += chrono::Duration::days(day);
    }
    let producer = scheduler(&site.server);
    for count in [1, 50] {
        let named = originals(&producer, tenant, &asked[..count]).await;
        assert_eq!(named.len(), count);
        let named: Vec<_> = named.into_iter().flatten().collect();
        assert_eq!(named, [execution]);
        assert_eq!(capture.take_submissions(), 1);
    }

    // A backlog is worked off one bounded read at a time, and what passes the
    // most that may wait is dropped rather than held.
    let mut named = originals(&producer, tenant, &asked).await;
    let mut reported = named.len();
    while !named.is_empty() {
        assert_eq!(capture.take_submissions(), 1);
        if reported == named.len() {
            assert!(named.contains(&Some(execution)), "a full read is answered");
        }
        named = originals(&producer, tenant, &[]).await;
        reported += named.len();
    }
    assert_eq!(reported, 1_024);

    // Occurrences of two owners handed back together are looked up one owner
    // at a time, so no pass costs more than one read.
    let other = site.schedule("replayed-other", &verifier, Vec::new()).await;
    let theirs = other.occurrence(&site, selected.window).await;
    let system = mine.job.authority().attribution().act_principal_id;
    let owners = [scheduled.principal, other.principal];
    let mut before = Vec::new();
    for owner in owners {
        before.push(read_actors(&site.server, owner).await.len());
    }
    producer.hand_back_unresolved(tenant, theirs);
    let named = originals(&producer, tenant, &[mine]).await;
    assert_eq!(named, [None], "the other owner's was handed back first");
    assert_eq!(capture.take_submissions(), 1);
    let named = originals(&producer, tenant, &[]).await;
    assert_eq!(named, [Some(execution)]);
    assert_eq!(capture.take_submissions(), 1);
    for (owner, before) in owners.into_iter().zip(before) {
        let actors = read_actors(&site.server, owner).await;
        assert_eq!(actors[before..], [Some(system.to_string())], "{owner}");
    }
    for server in [first, late, site.server] {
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
