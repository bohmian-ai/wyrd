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
use crate::pg_verification_routes::{Fixture, VISIBLE, enqueue, execution_id, mcp_call, user};

/// Send `body` to `server` as `jwt` over a connection of its own, keyed with
/// `key`. Aborting the task disconnects the caller.
///
/// # Panics
/// Panics when the server is unbound; the task panics when nothing answers.
fn connected(
    server: &WyrdTestServer,
    jwt: &str,
    body: &Value,
    key: &str,
) -> JoinHandle<(StatusCode, Value)> {
    let request = reqwest::Client::new()
        .post(format!(
            "{}/v1/tenants/{FIXTURE_TENANT_SLUG}/verification/enqueue",
            server.base_url().expect("bound URL")
        ))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .header("Idempotency-Key", key)
        .json(body);
    tokio::spawn(async move {
        let response = request.send().await.expect("the enqueue responds");
        let status = response.status();
        let body: Value = response.json().await.expect("the body is JSON");
        (status, body)
    })
}

/// One queued execution, as committed.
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

/// Every queued execution, oldest first.
///
/// # Panics
/// Panics when the queue cannot be read.
async fn activated(assertion: &sqlx::PgPool) -> Vec<Activated> {
    sqlx::query_as(
        "SELECT execution_id, admission_at, authority, accepted_revision, accepted_digest
           FROM wyrd.verification_queue ORDER BY created_at, execution_id",
    )
    .fetch_all(assertion)
    .await
    .expect("the queue reads")
}

/// Wait until the queue holds `count` executions, and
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

/// An enqueue is answered only once its history is durable and the row
/// selecting it is committed. It is interrupted before Scribe acknowledges the history, after that but before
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
    let server = Box::pin(WyrdTestServer::builder().start_bound())
        .await
        .expect("test server starts");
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
    let send = |key| connected(&server, &jwt, &body, key);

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

/// Run `statements` as the superuser.
///
/// # Panics
/// Panics when one fails.
async fn run(assertion: &sqlx::PgPool, statements: &[&'static str]) {
    for statement in statements {
        sqlx::query(*statement)
            .execute(assertion)
            .await
            .expect("the statement runs");
    }
}

/// A submission whose commit PostgreSQL refused is written again and accepted.
/// One whose commit reply was lost never is: found in the queue it is accepted
/// as the one execution it became; not found, because it may have run and been
/// removed, HTTP and MCP both answer that its admission is unconfirmed, and
/// nothing is queued until the caller asks again under its key.
///
/// # Panics
/// Panics when a submission is queued twice, is answered accepted without an
/// execution, or an unconfirmed one is called anything else.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_refused_commit_is_written_again() {
    let builder = WyrdTestServer::builder().with_verification_retirement_for_test();
    let server = Box::pin(builder.start_bound())
        .await
        .expect("test server starts");
    let fixture = Fixture::seed(&server).await;
    let (_, jwt) = user(&server, "vr-uncertain", &["editor"]).await;
    let assertion = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let body = fixture.request(&fixture.assertion, json!(1));
    let submissions = server.state().verification.submissions();

    // The check runs inside the commit, and refuses the first one only: a
    // sequence keeps its count through the rollback.
    run(
        &assertion,
        &[
            "CREATE SEQUENCE public.refused_commits",
            "CREATE FUNCTION public.refuse_commit() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN \
             IF nextval('public.refused_commits') = 1 THEN \
             RAISE EXCEPTION 'injected commit refusal'; END IF; RETURN NULL; END $$",
            "CREATE CONSTRAINT TRIGGER refuse_commit AFTER INSERT ON wyrd.verification_queue \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.refuse_commit()",
        ],
    )
    .await;
    let (status, accepted) = enqueue(&server, &jwt, &body, Some("vr-refused-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let commits: i64 = sqlx::query_scalar("SELECT last_value FROM public.refused_commits")
        .fetch_one(&assertion)
        .await
        .expect("the sequence reads");
    assert_eq!(commits, 2, "the refused commit was written again");
    let first = activated(&assertion).await;
    assert_eq!(first.len(), 1);
    assert_eq!(execution_id(&accepted).as_uuid(), first[0].execution_id);
    run(
        &assertion,
        &["DROP TRIGGER refuse_commit ON wyrd.verification_queue"],
    )
    .await;

    submissions.sink().lose_next_submission_reply();
    let (status, found) = enqueue(&server, &jwt, &body, Some("vr-lost-0001")).await;
    assert!(!submissions.sink().loses_submission_reply());
    assert_eq!(status, StatusCode::ACCEPTED, "{found}");
    let second = activated(&assertion).await;
    assert_eq!(second.len(), 2, "one execution for the lost reply");
    assert_eq!(execution_id(&found).as_uuid(), second[1].execution_id);

    // The job is gone by the time its commit's reply is lost.
    run(
        &assertion,
        &[
            "CREATE FUNCTION public.remove_job() RETURNS trigger LANGUAGE plpgsql \
             SECURITY DEFINER AS $$ BEGIN \
             DELETE FROM wyrd.verification_queue WHERE execution_id = NEW.execution_id; \
             RETURN NULL; END $$",
            "CREATE CONSTRAINT TRIGGER remove_job AFTER INSERT ON wyrd.verification_queue \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION public.remove_job()",
        ],
    )
    .await;
    submissions.sink().lose_next_submission_reply();
    let (status, unknown) = enqueue(&server, &jwt, &body, Some("vr-unknown-0001")).await;
    submissions.sink().lose_next_submission_reply();
    let mut keyed = body.clone();
    keyed["idempotency_key"] = json!("vr-unknown-0002");
    let answer = mcp_call(&server, &jwt, "verification.enqueue", &keyed).await;
    let problem = &answer["error"]["data"];
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{unknown}");
    for problem in [&unknown, problem] {
        assert_eq!(
            problem["code"], "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
            "{answer}"
        );
        let said = problem.to_string();
        assert!(said.contains("may or may not have been accepted"), "{said}");
        assert_eq!(problem["details"]["retry_after_seconds"], json!(1));
    }
    assert_eq!(
        activated(&assertion).await,
        second,
        "an unconfirmed submission is not written again"
    );

    run(
        &assertion,
        &["DROP TRIGGER remove_job ON wyrd.verification_queue"],
    )
    .await;
    let (status, retried) = enqueue(&server, &jwt, &body, Some("vr-unknown-0001")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    assert_eq!(activated(&assertion).await.len(), 3);
    server.shutdown().await.expect("test server shuts down");
}
