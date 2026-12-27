//! What a disconnected caller keeps of its keyed enqueue, over a bound server
//! and the queue's committed rows.

use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use uuid::Uuid;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::human_login::FIXTURE_TENANT_SLUG;

use crate::pg_verification_groups::{block_admission, blocked_writer};
use crate::pg_verification_routes::{Fixture, VISIBLE, enqueue, execution_id, user};

/// Every pending execution a runner may claim now, by admission time.
///
/// # Panics
/// Panics when the queue cannot be read.
async fn runnable(assertion: &sqlx::PgPool) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT execution_id FROM wyrd.verifier_executions
          WHERE status = 'pending' AND next_attempt_at <= statement_timestamp()
          ORDER BY created_at, execution_id",
    )
    .fetch_all(assertion)
    .await
    .expect("runnable executions read")
}

/// Send `body` to `server` as `jwt` over a connection of its own, keyed with
/// `key` when given. Aborting the task disconnects the caller.
///
/// # Panics
/// Panics when the server is unbound; the task panics when nothing answers.
fn connected(
    server: &WyrdTestServer,
    jwt: &str,
    body: &Value,
    key: Option<&str>,
) -> JoinHandle<(StatusCode, Value)> {
    let request = reqwest::Client::new()
        .post(format!(
            "{}/v1/tenants/{FIXTURE_TENANT_SLUG}/verification/enqueue",
            server.base_url().expect("bound URL")
        ))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .json(body);
    let request = match key {
        Some(key) => request.header("Idempotency-Key", key),
        None => request,
    };
    tokio::spawn(async move {
        let response = request.send().await.expect("the enqueue responds");
        let status = response.status();
        let body: Value = response.json().await.expect("the body is JSON");
        (status, body)
    })
}

/// An enqueue is answered only once its execution is committed, and a caller
/// that disconnects after its inputs were staged loses nothing. While Scribe
/// holds the inputs nothing is answered or runnable; the caller leaves, the
/// inputs are acknowledged, and the execution commits with nobody waiting.
/// Read from the queue before any retry, its ID is the one the same key and
/// content return, and the one changed content conflicts with. An unkeyed
/// caller whose inputs are durable still waits for its commit, and gets a
/// fresh execution.
///
/// # Panics
/// Panics when a request is answered or work is runnable early, the abandoned
/// execution is lost, or a retry, conflict or unkeyed call differs.
#[tokio::test(flavor = "multi_thread")]
async fn an_enqueue_abandoned_after_staging_is_recovered_by_its_key() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-leaver", &["editor"]).await;
    let assertion = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    server.flush_bifrost().await.expect("setup settles");
    let body = fixture.request(&fixture.assertion, json!(1));
    let held = server
        .stall_next_bifrost_write_into("bifrost.verification.execution_inputs")
        .expect("Scribe stalls");
    let abandoned = connected(&server, &jwt, &body, Some("vr-abandoned-0001"));
    held.wait_entered().await;
    assert!(
        !abandoned.is_finished(),
        "nothing is answered before the inputs are durable"
    );
    assert_eq!(fixture.queued().await, 0, "nothing is queued either");
    abandoned.abort();
    assert!(
        abandoned.await.is_err_and(|error| error.is_cancelled()),
        "the caller left unanswered"
    );
    held.release();
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let committed = loop {
        if let [committed] = runnable(&assertion).await[..] {
            break committed;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the abandoned execution never became runnable"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    let blocker = block_admission(&assertion).await;
    let unkeyed = connected(&server, &jwt, &body, None);
    blocked_writer(&assertion).await;
    assert!(
        !unkeyed.is_finished(),
        "durable inputs alone are not an accepted execution"
    );
    assert_eq!(runnable(&assertion).await, [committed]);
    blocker.rollback().await.expect("admission resumes");
    let (status, fresh) = unkeyed.await.expect("the unkeyed caller joins");
    assert_eq!(status, StatusCode::ACCEPTED, "{fresh}");
    let queue = [committed, execution_id(&fresh).as_uuid()];
    assert_eq!(
        runnable(&assertion).await,
        queue,
        "the answer names a committed execution of its own"
    );

    let key = Some("vr-abandoned-0001");
    let (status, replay) = enqueue(&server, &jwt, &body, key).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(execution_id(&replay).as_uuid(), committed);
    let changed = fixture.request(&fixture.assertion, json!(2));
    let (status, conflict) = enqueue(&server, &jwt, &changed, key).await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
    assert_eq!(
        conflict["details"]["execution_id"],
        committed.to_string(),
        "{conflict}"
    );
    let (status, replay) = enqueue(&server, &jwt, &body, key).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(
        execution_id(&replay).as_uuid(),
        committed,
        "the conflict replaced nothing"
    );
    assert_eq!(runnable(&assertion).await, queue);
    server.shutdown().await.expect("test server shuts down");
}

/// One execution of the queue that selects progress, as committed.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct Activated {
    /// The execution.
    execution_id: Uuid,
    /// Its admission instant, which names its history's bucket.
    admission_at: DateTime<Utc>,
    /// The authority it runs under.
    authority: Option<Value>,
    /// The revision it selects.
    accepted_revision: Option<i64>,
    /// The digest of that revision.
    accepted_digest: Option<Vec<u8>>,
}

/// Every execution of the queue that selects progress, oldest first, without
/// the errored record a conflicting request leaves of itself.
///
/// # Panics
/// Panics when the queue cannot be read.
async fn activated(assertion: &sqlx::PgPool) -> Vec<Activated> {
    sqlx::query_as(
        "SELECT execution_id, admission_at, authority, accepted_revision, accepted_digest
           FROM wyrd.verification_queue
          WHERE status <> 'errored' ORDER BY created_at, execution_id",
    )
    .fetch_all(assertion)
    .await
    .expect("the queue reads")
}

/// Wait until the queue that selects progress holds `count` executions, and
/// return them.
///
/// # Panics
/// Panics when it does not within [`VISIBLE`].
async fn activations(assertion: &sqlx::PgPool, count: usize) -> Vec<Activated> {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let rows = activated(assertion).await;
        if rows.len() == count {
            return rows;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{count} executions never committed: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// On a queue that selects progress, an enqueue is answered only once its
/// history is durable and the row selecting it is committed. It is
/// interrupted before Scribe acknowledges the history, after that but before
/// the commit, which is also lost once, and after the commit but before the
/// answer, when the row is already committed. Each time nothing earlier is
/// answered or queued, one execution commits, and the same key returns that
/// execution with its admission instant, authority and selected input
/// unchanged; changed content conflicts with it.
///
/// # Panics
/// Panics when anything is answered or queued early, an execution is lost or
/// doubled, or a retry differs.
#[tokio::test(flavor = "multi_thread")]
async fn an_enqueue_interrupted_anywhere_activates_one_selected_execution() {
    let server = Box::pin(
        WyrdTestServer::builder()
            .with_selected_progress_for_test()
            .start_bound(),
    )
    .await
    .expect("test server starts");
    assert!(
        server.state().postgres.wyrd().selects_progress(),
        "the isolated queue is installed"
    );
    server
        .ensure_builtin_table_for_test(server.data_tenant_id(), "verification", "execution_history")
        .await
        .expect("the history table exists");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-interrupted", &["editor"]).await;
    let assertion = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    server.flush_bifrost().await.expect("setup settles");
    let body = fixture.request(&fixture.assertion, json!(1));
    let send = |key| connected(&server, &jwt, &body, Some(key));

    let held = server
        .stall_next_bifrost_write_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let staging = send("vr-staging-0001");
    held.wait_entered().await;
    assert!(!staging.is_finished(), "answered before it is durable");
    assert!(
        activated(&assertion).await.is_empty(),
        "queued before it is durable"
    );
    staging.abort();
    held.release();
    let first = activations(&assertion, 1).await;

    let blocker = block_admission(&assertion).await;
    let committing = send("vr-commit-0001");
    let lost = blocked_writer(&assertion).await;
    assert!(!committing.is_finished(), "answered before it is committed");
    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
        .bind(lost)
        .fetch_one(&assertion)
        .await
        .expect("the commit is lost");
    assert!(ended, "the lost transaction ended");
    while blocked_writer(&assertion).await == lost {}
    assert!(!committing.is_finished(), "a lost commit is not answered");
    assert_eq!(activated(&assertion).await, first);
    blocker.rollback().await.expect("the retry proceeds");
    let (status, accepted) = committing.await.expect("the caller joins");
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let second = activated(&assertion).await;
    assert_eq!(second.len(), 2, "the answer follows its commit");
    assert_eq!(execution_id(&accepted).as_uuid(), second[1].execution_id);

    let answers = server
        .state()
        .verification
        .submissions()
        .sink()
        .hold_next_answers();
    let answering = send("vr-response-0001");
    answers.arrived().await;
    let committed = activated(&assertion).await;
    assert_eq!(committed.len(), 3, "the row commits before its answer");
    assert!(!answering.is_finished(), "its answer is still held");
    answering.abort();
    assert!(
        answering.await.is_err_and(|error| error.is_cancelled()),
        "the caller left unanswered"
    );
    answers.release();
    assert!(
        committed.iter().all(|row| {
            row.accepted_revision == Some(0)
                && row.accepted_digest.is_some()
                && row.authority.is_some()
        }),
        "each selects its admitted input: {committed:?}"
    );

    let changed = fixture.request(&fixture.assertion, json!(2));
    for (key, row) in ["vr-staging-0001", "vr-commit-0001", "vr-response-0001"]
        .into_iter()
        .zip(&committed)
    {
        let (status, replay) = enqueue(&server, &jwt, &body, Some(key)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
        assert_eq!(execution_id(&replay).as_uuid(), row.execution_id, "{key}");
        let (status, conflict) = enqueue(&server, &jwt, &changed, Some(key)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
        assert_eq!(
            conflict["details"]["execution_id"],
            row.execution_id.to_string()
        );
    }
    assert_eq!(
        activated(&assertion).await,
        committed,
        "retries add and change nothing"
    );
    server.shutdown().await.expect("test server shuts down");
}
