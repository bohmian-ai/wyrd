//! What a disconnected caller keeps of its keyed enqueue, over a bound server
//! and the queue's committed rows.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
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
    let connected = |key: Option<&str>| {
        let request = reqwest::Client::new()
            .post(format!(
                "{}/v1/tenants/{FIXTURE_TENANT_SLUG}/verification/enqueue",
                server.base_url().expect("bound URL")
            ))
            .header("x-wyrd-access-token", format!("Bearer {jwt}"))
            .json(&body);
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
    };

    let held = server
        .stall_next_bifrost_write_into("bifrost.verification.execution_inputs")
        .expect("Scribe stalls");
    let abandoned = connected(Some("vr-abandoned-0001"));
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
    let unkeyed = connected(None);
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
