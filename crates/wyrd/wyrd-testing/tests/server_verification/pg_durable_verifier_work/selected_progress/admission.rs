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
use vala_verify_history::{Disposition, Source, Terminal};
use wyrd_client::Bifrost;
use wyrd_client::bifrost::{BifrostOptions, client_from_options};
use wyrd_server_verification::authority::BackgroundAuthority;
use wyrd_server_verification::drift::DriftEngine;
use wyrd_server_verification::scheduler::VerificationScheduler;
use wyrd_spec::ids::{BindingId, CardUid};
use wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_sql::queries::verifier_executions::{
    ScheduleOutcome, ScheduleSkip, ScheduleTick, VerifierExecutionQueue,
};
use wyrd_testing::Bootstrap;

use super::{PrincipalId, Site, agent_turn};
use crate::pg_verification_groups::{block_admission, blocked_writer};
use crate::pg_verification_routes::{enqueue, execution_id};

/// A schedule due once a year, so its window holds the last minutes.
const YEARLY: &str = "0 0 1 1 *";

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
        sqlx::query(
            "UPDATE wyrd.verification_bindings \
             SET next_run_at = statement_timestamp() - INTERVAL '30 seconds' WHERE binding_id = $1",
        )
        .bind(binding.as_uuid())
        .execute(&self.pool)
        .await
        .expect("the schedule comes due");
        Scheduled {
            service,
            principal: id,
            binding,
            key: api_key.expose_secret().to_owned(),
        }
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
        .pass(&CancellationToken::new())
        .await
        .expect("the pass runs")
    }
}

impl Scheduled {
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
