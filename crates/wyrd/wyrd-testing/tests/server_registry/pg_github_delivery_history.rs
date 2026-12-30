//! GitHub delivery outcomes as they are stored: every outcome is a
//! private record beside the execution's history, so a restarted delivery
//! owner sends only what no outcome was recorded for, a repeat replaces
//! nothing, and no outcome moves the pair the queue selects.
//!
//! The pull request, its Verifiers and GitHub are those of
//! [`pg_github_delivery`](super::pg_github_delivery). Only the delivery owner
//! is restarted, never the server, unless a test says so.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;
use uuid::Uuid;
use vala_verify_history::{HistoryKey, Pointer};
use wyrd_runtime::Permission;
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::AuthorizedQueryRunner;
use wyrd_server_verification::{FrameOwner, GithubDeliveries, StoredHistory};
use wyrd_spec::auth::{Attribution, CardPermissionScope, PermissionScope, PrincipalId, Sha256Hex};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::ids::{CardName, CardUid, ExecutionId};
use wyrd_testing::lock_waits::forget_read_cuts;
use wyrd_testing::server_journeys::github_pr::expire_receipts;
use wyrd_testing::{Bootstrap, StatementCapture};

use super::pg_github_delivery::{bound_on, gated, located, user};
use super::pg_github_pull_request_extraction::{Deployment, INSTALLATION, PR, REPOSITORY, sha};

/// The table outcomes and histories are stored in.
const HISTORY: &str = "bifrost.verification.execution_history";

/// The longest any awaited step may take.
const WAIT: Duration = Duration::from_mins(2);

/// One stored outcome: its kind, revision, digest and content.
type Stored = (String, i64, String, Value);

/// Start with `verifiers` bound, running queued work when `runtime` is set.
///
/// # Panics
/// Panics when the deployment does not start.
async fn start(verifiers: &[(&str, String)], runtime: bool) -> Deployment {
    Box::pin(bound_on(verifiers, &[], |builder| {
        if runtime {
            builder.with_verification_runtime_for_test()
        } else {
            builder
        }
    }))
    .await
}

/// [`start`] on the retirement schema, running queued work, where a review
/// outlives its jobs.
///
/// # Panics
/// Panics when the deployment does not start.
async fn start_retired(verifiers: &[(&str, String)]) -> Deployment {
    Box::pin(bound_on(verifiers, &[], |builder| {
        builder
            .with_verification_retirement_for_test()
            .with_verification_runtime_for_test()
    }))
    .await
}

/// Remove the only queue rows left, those of `executions`, once each one's
/// end is published.
///
/// # Panics
/// Panics when an end is not published in time or another row is queued.
async fn remove_jobs(deployment: &Deployment, executions: &[Uuid]) {
    let pool = deployment.server.pg_fixture().superuser_pool();
    let pool = pool.expect("superuser pool opens");
    let deadline = tokio::time::Instant::now() + WAIT;
    let mut removed = 0;
    while removed < executions.len() as u64 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{executions:?} never published their ends"
        );
        removed += sqlx::query(
            "DELETE FROM wyrd.verification_queue
              WHERE execution_id = ANY($1) AND settled_at IS NOT NULL
                AND NOT publication_pending",
        )
        .bind(executions)
        .execute(&pool)
        .await
        .expect("the settled jobs are removed")
        .rows_affected();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(queued(deployment).await, 0);
}

/// How many jobs the queue holds.
///
/// # Panics
/// Panics when the queue cannot be read.
async fn queued(deployment: &Deployment) -> i64 {
    let pool = deployment.server.pg_fixture().superuser_pool();
    sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_queue")
        .fetch_one(&pool.expect("superuser pool opens"))
        .await
        .expect("the queue reads")
}

/// A delivery owner started over the server's own state, as a restarted
/// process starts one.
struct Owner {
    /// Stops it.
    stop: CancellationToken,
    /// Its recovery of every current execution, then its wait to stop.
    task: JoinHandle<()>,
}

impl Owner {
    /// Start one.
    fn start(deployment: &Deployment) -> Self {
        let stop = CancellationToken::new();
        let state = deployment.server.state().verification_state().clone();
        Self {
            task: tokio::spawn(GithubDeliveries::recover(state, stop.clone())),
            stop,
        }
    }

    /// Let it finish the execution it is on, and end it.
    ///
    /// # Panics
    /// Panics when it panicked or does not end in time.
    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the owner ends")
            .expect("the owner does not panic");
    }
}

/// Run the one scan a restarted owner makes, to its end: every execution
/// without an outcome is delivered when this returns. It reads one tenant and
/// one execution at a time, so each execution is found on its own page.
///
/// # Panics
/// Panics when the executions cannot be listed.
async fn scan(deployment: &Deployment) {
    let state = deployment.server.state().verification_state();
    GithubDeliveries::deliver_missing(state, 1, &CancellationToken::new())
        .await
        .expect("the scan ends");
}

/// The inspection of `execution`.
async fn inspect(deployment: &Deployment, execution: Uuid) -> Value {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    deployment.get(&uri).await
}

/// The inspection of `execution` once it is in `expected` status with an
/// outcome recorded for what it selects then. Until then a revision selected but not visible yet is
/// refused as unavailable, and is read again.
///
/// # Panics
/// Panics when that does not happen in time, or the read is refused otherwise.
async fn recorded(deployment: &Deployment, execution: Uuid, expected: &str) -> Value {
    let uri = format!("/v1/tenants/test-tenant-1/verification/executions/{execution}");
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (status, served) = deployment.answer(&uri).await;
        if status == StatusCode::OK {
            if served["status"] == expected && served["github_delivery"]["status"] != "pending" {
                return served;
            }
        } else {
            let unavailable = "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE";
            assert_eq!(
                (status, &served["code"]),
                (StatusCode::SERVICE_UNAVAILABLE, &json!(unavailable)),
                "{served}"
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{execution} never recorded an outcome while {expected}: {served}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Every write GitHub was sent after the first `seen` requests.
fn writes(deployment: &Deployment, seen: usize) -> Vec<String> {
    deployment
        .mock
        .delivery_requests()
        .into_iter()
        .skip(seen)
        .map(|(_, label)| label)
        .filter(|label| !label.starts_with("GET "))
        .collect()
}

/// Every outcome stored for `execution`, in the order they were recorded.
///
/// # Panics
/// Panics when the history cannot be read or holds anything else as one.
async fn stored(deployment: &Deployment, execution: Uuid) -> Vec<Stored> {
    let server = &deployment.server;
    server.flush_bifrost().await.expect("Scribe flushes");
    server
        .retained_system_records(
            server.data_tenant_id(),
            format!(
                "SELECT kind, CAST(sequence AS VARCHAR), digest, CAST(data AS VARCHAR) \
                 FROM {HISTORY} WHERE execution_id = '{execution}' \
                 AND kind NOT IN ('input', 'progress') ORDER BY wyrd_ingested_at"
            ),
        )
        .await
        .expect("the outcomes read")
        .into_iter()
        .map(|row| {
            let [kind, sequence, digest, data] = <[Option<String>; 4]>::try_from(row)
                .expect("four columns")
                .map(|value| value.expect("no column is null"));
            (
                kind,
                sequence.parse().expect("a revision"),
                digest,
                serde_json::from_str(&data).expect("an outcome"),
            )
        })
        .collect()
}

/// The pair the queue selects for `execution`; `None` when it selects none.
///
/// # Panics
/// Panics when the queue holds no such row.
async fn selected(deployment: &Deployment, execution: Uuid) -> Option<(i64, String)> {
    let pool = deployment.server.pg_fixture().superuser_pool();
    let (revision, digest): (Option<i64>, Option<Vec<u8>>) = sqlx::query_as(
        "SELECT accepted_revision, accepted_digest FROM wyrd.verification_queue
          WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool.expect("superuser pool opens"))
    .await
    .expect("the queue row reads");
    revision.zip(digest.map(hex::encode))
}

/// The digest naming the reservation of `execution`, which never selected an
/// input: its tenant, execution and admission instant.
///
/// # Panics
/// Panics when the queue holds no such row.
async fn reservation_digest(deployment: &Deployment, execution: Uuid) -> String {
    let pool = deployment.server.pg_fixture().superuser_pool();
    let admitted: DateTime<Utc> = sqlx::query_scalar(
        "SELECT admission_at FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool.expect("superuser pool opens"))
    .await
    .expect("the queue row reads");
    let digest = Sha256::new()
        .chain_update(b"wyrd.verification.github_delivery.reservation.v1")
        .chain_update(deployment.server.data_tenant_id().as_uuid().as_bytes())
        .chain_update(execution.as_bytes())
        .chain_update(admitted.timestamp_micros().to_be_bytes())
        .finalize();
    hex::encode(digest)
}

/// The execution whose Check is named `name`, with that Check's id.
///
/// # Panics
/// Panics when GitHub never holds such a Check.
async fn checked(deployment: &Deployment, name: &str) -> (Uuid, Value) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let checks = deployment.mock.check_runs(REPOSITORY);
        if let Some(check) = checks.iter().find(|check| check["name"] == name) {
            let execution = check["external_id"].as_str().expect("an external id");
            return (
                execution.parse().expect("an execution id"),
                check["id"].clone(),
            );
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "`{name}` was never checked: {checks:#?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Revoke the principal `execution` acts for, which cancels its unfinished
/// work and delivers nothing, and read as an administrator from then on.
///
/// # Panics
/// Panics when the revocation is refused.
async fn revoke_principal(deployment: &mut Deployment, execution: Uuid) {
    deployment.jwt = revoke(deployment, execution).await;
}

/// Revoke the principal `execution` acts for as a new administrator, whose JWT
/// this returns.
///
/// # Panics
/// Panics when the revocation is refused.
async fn revoke(deployment: &Deployment, execution: Uuid) -> String {
    let (_, admin) = user(deployment, "delivery-admin", &["admin"]).await;
    let pool = deployment.server.pg_fixture().superuser_pool();
    let principal: Uuid = sqlx::query_scalar(
        "SELECT sub_principal_id FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool.expect("superuser pool opens"))
    .await
    .expect("the queue row reads");
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/test-tenant-1/principals/{principal}/revoke"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"principal_kind": "user", "reason": "The declarer left."}).to_string(),
        ))
        .expect("request builds");
    let revoked = deployment
        .server
        .oneshot_authenticated(&admin, request)
        .await
        .expect("request answers");
    assert!(revoked.status().is_success(), "{}", revoked.status());
    admin
}

/// Two executions of one pull request were delivered, one completed and one
/// waiting; then the waiting one is cancelled with no delivery owner to tell
/// GitHub, so its cancellation alone reads as pending. A restarted owner
/// sends that one update and nothing for the outcomes already recorded, and
/// another restart sends nothing at all. The waiting and cancelled outcomes
/// are separate records at the very same selected pair, neither moves what
/// the queue selects, and no source is read from GitHub again.
///
/// # Panics
/// Panics when a recorded outcome is sent again, the missing one is not sent
/// once, or a pair, record or source read differs.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_owner_sends_only_the_missing_github_delivery() {
    let verifiers = [("review", located()), ("gated", gated(&["first"]))];
    only_the_missing_delivery_is_sent(start(&verifiers, true).await, false).await;
}

/// The same holds once both jobs are removed: the cancellation, still
/// undelivered, is sent from what the review and its history keep, the normal
/// outcomes stay as they were, and no verification runs again.
///
/// # Panics
/// Panics as [`only_the_missing_delivery_is_sent`] does.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_owner_sends_only_the_missing_github_delivery_without_its_jobs() {
    let verifiers = [("review", located()), ("gated", gated(&["first"]))];
    only_the_missing_delivery_is_sent(start_retired(&verifiers).await, true).await;
}

/// Prove [`a_restarted_owner_sends_only_the_missing_github_delivery`] on
/// `deployment`, with both jobs `removed` before the owner restarts or not.
///
/// # Panics
/// Panics when a recorded outcome is sent again, the missing one is not sent
/// once, or a pair, record or source read differs.
async fn only_the_missing_delivery_is_sent(mut deployment: Deployment, removed: bool) {
    deployment.admit(&sha('a'), "opened").await;
    let (review, _) = checked(&deployment, "wyrd/review").await;
    let (waiting, check) = checked(&deployment, "wyrd/gated").await;
    let reviewed = recorded(&deployment, review, "completed").await;
    assert_eq!(reviewed["github_delivery"], json!({"status": "delivered"}));
    recorded(&deployment, waiting, "waiting").await;

    revoke_principal(&mut deployment, waiting).await;
    let pairs = [
        selected(&deployment, review).await,
        selected(&deployment, waiting).await,
    ];
    if removed {
        remove_jobs(&deployment, &[review, waiting]).await;
    }
    let cancelled = inspect(&deployment, waiting).await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(
        cancelled["github_delivery"],
        json!({"status": "pending"}),
        "the waiting outcome does not answer for the cancellation"
    );
    let first = stored(&deployment, review).await;
    assert_eq!(first.len(), 1, "{first:?}");
    let seen = deployment.mock.delivery_requests().len();
    let reads = deployment.mock.repository_reads(REPOSITORY);

    let owner = Owner::start(&deployment);
    let told = recorded(&deployment, waiting, "cancelled").await;
    owner.stop().await;
    assert_eq!(told["github_delivery"], json!({"status": "delivered"}));
    let only = [format!("PATCH /check-runs/{check}")];
    assert_eq!(writes(&deployment, seen), only, "only the missing send");
    let (_, conclusion) = checked(&deployment, "wyrd/gated").await;
    assert_eq!(conclusion, check, "the same Check is completed");
    let checks = deployment.mock.check_runs(REPOSITORY);
    let gated = checks.iter().find(|shown| shown["id"] == check);
    assert_eq!(gated.expect("the Check")["conclusion"], "cancelled");

    // A second scan owes nothing.
    scan(&deployment).await;
    assert_eq!(writes(&deployment, seen), only, "nothing is owed any more");
    assert_eq!(deployment.mock.repository_reads(REPOSITORY), reads);
    assert_eq!(stored(&deployment, review).await, first);
    if removed {
        assert_eq!(queued(&deployment).await, 0, "nothing runs again");
    } else {
        assert_eq!(
            [
                selected(&deployment, review).await,
                selected(&deployment, waiting).await,
            ],
            pairs,
            "no outcome moves the selected pair"
        );
    }
    let (revision, digest) = pairs[1].clone().expect("a waiting execution selects");
    let own: Vec<_> = stored(&deployment, waiting)
        .await
        .into_iter()
        .map(|(kind, revision, digest, _)| (kind, revision, digest))
        .collect();
    assert_eq!(
        own,
        ["github_delivery", "github_delivery_cancelled"].map(|kind| (
            kind.to_owned(),
            revision,
            digest.clone()
        )),
        "two outcomes at one pair"
    );
}

/// The server stops while GitHub still holds the first answer to a completed
/// review's delivery, and the review's job is removed. The restarted server
/// creates its Check and its review once, and records the one outcome with the
/// result and report it refers to, reading no source and queueing no work
/// again. Inspection then serves the review from its published record in one
/// Bifrost statement, asking the queue and its review's members nothing beside
/// it.
///
/// # Panics
/// Panics when anything is sent twice or not at all, the outcome refers to
/// something else, or inspection reads a member.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_server_delivers_a_completed_review_whose_job_is_removed() {
    let capture = StatementCapture::installed(&["detail.request"]);
    let deployment = start_retired(&[("review", located())]).await;
    let held = deployment.mock.hold_next_delivery_request("GET /commits/");
    let execution = deployment.admit(&sha('a'), "opened").await;
    held.arrived().await;
    let (revision, digest) = {
        let deadline = tokio::time::Instant::now() + WAIT;
        while inspect(&deployment, execution).await["status"] != "completed" {
            assert!(tokio::time::Instant::now() < deadline, "it never completed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pair = selected(&deployment, execution).await;
        pair.expect("a completed execution selects")
    };
    remove_jobs(&deployment, &[execution]).await;
    let undelivered = inspect(&deployment, execution).await;
    assert_eq!(
        undelivered["github_delivery"],
        json!({"status": "pending"}),
        "{undelivered}"
    );
    let reads = deployment.mock.repository_reads(REPOSITORY);
    assert_eq!(writes(&deployment, 0), Vec::<String>::new());

    let deployment = Box::pin(deployment.restart()).await;
    let served = recorded(&deployment, execution, "completed").await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    assert_eq!(served["result"], undelivered["result"]);
    scan(&deployment).await;
    let sent = [
        "POST /check-runs".to_owned(),
        format!("POST /pulls/{PR}/reviews"),
    ];
    assert_eq!(writes(&deployment, 0), sent, "each is sent once");
    let outcome = json!({
        "delivery": {"status": "delivered"},
        "result_id": undelivered["result_id"],
        "report": {"step": "review"},
    });
    assert_eq!(
        stored(&deployment, execution).await,
        [("github_delivery".to_owned(), revision, digest, outcome)]
    );
    assert_eq!(deployment.mock.repository_reads(REPOSITORY), reads);
    assert_eq!(queued(&deployment).await, 0, "nothing runs again");

    let _ = (capture.take(), capture.take_submissions());
    let warm = inspect(&deployment, execution)
        .instrument(tracing::info_span!("detail.request"))
        .await;
    assert_eq!(warm, served);
    assert_eq!(capture.take_submissions(), 1, "one Bifrost statement");
    let asked = capture.take();
    let on = |table: &str| asked.iter().filter(|(_, sql)| sql.contains(table)).count();
    assert_eq!(on("wyrd.operator_dispatches"), 1, "it is seen: {asked:?}");
    assert_eq!(on("wyrd.verification_queue"), 0, "{asked:?}");
    assert_eq!(on("wyrd.verification_pr_members"), 0, "{asked:?}");
}

/// The answer to cancelling `execution` as a new user granted `verifier:run`
/// on nothing but the `review` Verifier version `verifier`.
///
/// # Panics
/// Panics when the grant cannot be made or the request cannot be served.
async fn cancelled_again(
    deployment: &Deployment,
    execution: Uuid,
    verifier: &str,
) -> (StatusCode, Value) {
    let role = "review_canceller";
    let server = &deployment.server;
    let runs = [Permission::verifier_run_any()];
    server.seed_role(role, &runs).await.expect("the role seeds");
    let (id, jwt) = user(deployment, &format!("canceller-{verifier}"), &[]).await;
    let scope = PermissionScope::Card(CardPermissionScope::Version {
        kind: CardKind::Verifier,
        name: CardName::new("review").expect("a name"),
        uid: CardUid::new(verifier).expect("a Card UID"),
    });
    let principal = Bootstrap::User {
        id,
        jwt: jwt.clone(),
    };
    let granted = server.grant_role_at(&principal, role, &scope).await;
    granted.expect("the role binds");
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/v1/tenants/test-tenant-1/verification/executions/{execution}/cancel"
        ))
        .body(Body::empty())
        .expect("request builds");
    let answer = server.oneshot_authenticated(&jwt, request).await;
    let answer = answer.expect("request answers");
    let status = answer.status();
    let body = axum::body::to_bytes(answer.into_body(), 1 << 20).await;
    let body = serde_json::from_slice(&body.expect("the body reads"));
    (status, body.expect("a JSON body"))
}

/// A review is cancelled before its input is acknowledged, and its job is
/// removed. Its outcome is recorded once under the reservation's own identity,
/// selecting nothing, although that input did arrive late. An earlier pull
/// request's review, already delivered, fills the page before it and is sent
/// nothing more. A caller granted only the review's exact Verifier cancels the
/// reservation again, whose published end names no input, and is answered
/// `cancelled`; one granted another Verifier is refused.
///
/// # Panics
/// Panics when it is sent more than once, is lost behind the delivered review,
/// is cancelled under another grant, or runs anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_reservation_whose_job_is_removed_is_delivered_once() {
    let mut deployment = start_retired(&[("review", located())]).await;
    let earlier = deployment.admit(&sha('a'), "opened").await;
    let delivered = recorded(&deployment, earlier, "completed").await;
    assert_eq!(delivered["github_delivery"], json!({"status": "delivered"}));
    let first = stored(&deployment, earlier).await;
    let seen = deployment.mock.delivery_requests().len();

    let held = deployment
        .server
        .stall_bifrost_writes_into(HISTORY)
        .expect("Scribe stalls");
    let head = sha('b');
    let (execution, admin) = tokio::join!(deployment.admit_on(PR + 1, &head, "opened"), async {
        held.wait_entered().await;
        let pool = deployment.server.pg_fixture().superuser_pool();
        let cancelled = sqlx::query_scalar::<_, Uuid>(
            "SELECT execution_id FROM wyrd.verification_queue
              WHERE next_attempt_at = 'infinity' AND accepted_digest IS NULL",
        )
        .fetch_one(&pool.expect("superuser pool opens"))
        .await
        .expect("the reservation reads");
        let admin = revoke(&deployment, cancelled).await;
        held.release();
        admin
    });
    deployment.jwt = admin;
    assert_eq!(selected(&deployment, execution).await, None);
    let reservation = reservation_digest(&deployment, execution).await;
    remove_jobs(&deployment, &[earlier, execution]).await;
    let cancelled = inspect(&deployment, execution).await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["github_delivery"], json!({"status": "pending"}));
    assert_eq!(writes(&deployment, seen), Vec::<String>::new());
    let verifier = cancelled["verifier_card_uid"].as_str().expect("a Verifier");
    let exact = cancelled_again(&deployment, execution, verifier).await;
    assert_eq!(
        exact,
        (
            StatusCode::OK,
            json!({"execution_id": execution, "status": "cancelled"})
        )
    );
    let (status, refused) =
        cancelled_again(&deployment, execution, &Uuid::now_v7().to_string()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(writes(&deployment, seen), Vec::<String>::new());
    let reads = deployment.mock.repository_reads(REPOSITORY);

    scan(&deployment).await;
    let served = recorded(&deployment, execution, "cancelled").await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    scan(&deployment).await;
    assert_eq!(writes(&deployment, seen), ["POST /check-runs"]);
    let checks = deployment.mock.check_runs(REPOSITORY);
    let check = checks
        .iter()
        .find(|check| check["external_id"] == execution.to_string());
    assert_eq!(check.expect("its Check")["conclusion"], "cancelled");
    assert_eq!(stored(&deployment, earlier).await, first);
    let outcomes = stored(&deployment, execution).await;
    let [(kind, revision, digest, content)] = &outcomes[..] else {
        panic!("one outcome: {outcomes:?}");
    };
    assert_eq!((kind.as_str(), *revision), ("github_delivery_cancelled", 0));
    assert_eq!(digest, &reservation, "the reservation's own digest");
    assert_eq!(content, &json!({"delivery": {"status": "delivered"}}));
    assert_eq!(deployment.mock.repository_reads(REPOSITORY), reads);
    assert_eq!(queued(&deployment).await, 0, "nothing runs");
}

/// A delivery stalls on GitHub while a restarted owner delivers the same
/// execution and records it. Every retry receipt then expires and the
/// installation is removed, with the pull request unchanged: the stalled
/// delivery sends nothing more, and the refusal it records beside the first
/// outcome replaces neither that outcome, its metadata nor its reference to
/// the report, which stays readable. Neither delivery reads a source again.
///
/// # Panics
/// Panics when anything is sent without access, or the first outcome, the
/// report or the selected pair changes.
#[tokio::test(flavor = "multi_thread")]
async fn the_first_github_delivery_outcome_survives_a_later_refusal() {
    let deployment = start(&[("review", located())], true).await;
    let held = deployment
        .mock
        .stall_next_delivery_request("POST /check-runs");
    let execution = deployment.admit(&sha('a'), "opened").await;
    held.arrived().await;
    let reads = deployment.mock.repository_reads(REPOSITORY);

    let owner = Owner::start(&deployment);
    let served = recorded(&deployment, execution, "completed").await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    owner.stop().await;
    let first = stored(&deployment, execution).await;
    let pair = selected(&deployment, execution).await;
    let (revision, digest) = pair.clone().expect("a completed execution selects");
    let recorded = json!({
        "delivery": {"status": "delivered"},
        "result_id": served["result_id"],
        "report": {"step": "review"},
    });
    let kept = ("github_delivery".to_owned(), revision, digest, recorded);
    assert_eq!(first, std::slice::from_ref(&kept));
    assert_eq!(
        deployment.mock.repository_reads(REPOSITORY),
        reads,
        "recovery reads no source again"
    );

    expire_receipts(&deployment.server, &[HISTORY]).await;
    uninstall(&deployment).await;
    let seen = deployment.mock.delivery_requests().len();
    held.release();
    let deadline = tokio::time::Instant::now() + WAIT;
    let both = loop {
        let both = stored(&deployment, execution).await;
        if both.len() > 1 {
            break both;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stalled delivery never recorded its refusal"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(both[0], kept, "the first record is untouched");
    assert_eq!(
        both[1].3["delivery"],
        json!({"status": "skipped", "reason": "access_removed"})
    );
    let requests = deployment.mock.delivery_requests();
    assert_eq!(requests.len(), seen, "nothing is sent without access");

    let after = inspect(&deployment, execution).await;
    for field in ["status", "result", "github_delivery", "pull_request"] {
        assert_eq!(after[field], served[field], "{field}: {after}");
    }
    let details = deployment
        .get(&format!(
            "/v1/tenants/test-tenant-1/verification/executions/{execution}/details"
        ))
        .await;
    assert_eq!(
        details["review"]["state"], "selected",
        "the referenced report still reads: {details}"
    );
    assert_eq!(selected(&deployment, execution).await, pair);
    assert_eq!(deployment.mock.repository_reads(REPOSITORY), reads);
}

/// The lookups a delivery makes before it changes GitHub, by method and path:
/// its Check's, then its review's.
const LOOKUPS: [&str; 2] = ["GET /commits/", "GET /pulls/"];

/// Remove the App's installation, as GitHub tells Wyrd of it, leaving the
/// pull request as it was.
///
/// # Panics
/// Panics when the event is not accepted.
async fn uninstall(deployment: &Deployment) {
    let deleted = json!({"action": "deleted", "installation": {"id": INSTALLATION}});
    let base = deployment.server.base_url().expect("bound");
    let status = deployment
        .mock
        .deliver(base, "installation", &deleted)
        .await;
    assert_eq!(status.expect("delivery sends"), StatusCode::ACCEPTED);
}

/// A new head replaces the pull request's generation, with access intact,
/// while the first delivery's create is in flight or while GitHub still holds
/// its successful answer to a lookup. Nothing more is written for the replaced
/// execution, whose outcome is skipped, while the new one is delivered.
///
/// # Panics
/// Panics when the replaced execution is written again or not skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_generation_is_sent_no_github_delivery() {
    for request in ["POST /check-runs"].into_iter().chain(LOOKUPS) {
        let deployment = start(&[("review", located())], true).await;
        deployment.serve_b();
        let held = if LOOKUPS.contains(&request) {
            deployment.mock.hold_next_delivery_request(request)
        } else {
            deployment.mock.stall_next_delivery_request(request)
        };
        let first = deployment.admit(&sha('a'), "opened").await;
        held.arrived().await;
        let second = deployment.admit(&sha('b'), "synchronize").await;
        let delivered = recorded(&deployment, second, "completed").await;
        assert_eq!(
            delivered["github_delivery"],
            json!({"status": "delivered"}),
            "access is intact: {request}"
        );
        let seen = deployment.mock.delivery_requests().len();
        held.release();

        let skipped = recorded(&deployment, first, "completed").await;
        assert_eq!(
            skipped["github_delivery"],
            json!({"status": "skipped", "reason": "superseded"}),
            "{request}"
        );
        assert_eq!(writes(&deployment, seen), Vec::<String>::new(), "{request}");
        let reviews = deployment.mock.reviews(REPOSITORY, PR);
        let reviewed: Vec<_> = reviews.iter().map(|review| &review["commit_id"]).collect();
        assert_eq!(reviewed, [&json!(sha('b'))], "{request}");
        // Only a review's lookup comes after the replaced head's own Check,
        // created while that head was still current.
        let expected = if request == "GET /pulls/" {
            vec![json!(sha('a')), json!(sha('b'))]
        } else {
            vec![json!(sha('b'))]
        };
        let checks = deployment.mock.check_runs(REPOSITORY);
        let heads: Vec<_> = checks
            .iter()
            .map(|check| check["head_sha"].clone())
            .collect();
        assert_eq!(heads, expected, "{request}");
    }
}

/// The installation is removed, with the pull request unchanged, while GitHub
/// still holds its successful answer to a lookup of the first delivery.
/// Nothing is sent once that answer arrives, and the outcome is skipped.
///
/// # Panics
/// Panics when anything is sent without access or the outcome differs.
#[tokio::test(flavor = "multi_thread")]
async fn access_removed_during_a_lookup_is_sent_no_github_delivery() {
    for request in LOOKUPS {
        let deployment = start(&[("review", located())], true).await;
        let held = deployment.mock.hold_next_delivery_request(request);
        let execution = deployment.admit(&sha('a'), "opened").await;
        held.arrived().await;
        uninstall(&deployment).await;
        let seen = deployment.mock.delivery_requests().len();
        held.release();

        let skipped = recorded(&deployment, execution, "completed").await;
        assert_eq!(
            skipped["github_delivery"],
            json!({"status": "skipped", "reason": "access_removed"}),
            "{request}"
        );
        let requests = deployment.mock.delivery_requests();
        assert_eq!(requests.len(), seen, "{request}: {requests:?}");
    }
}

/// An execution refused at its reservation, because the person it acts for
/// can no longer act, never has an input or a selected pair. Its outcome is
/// recorded under the reservation instead: pending until an owner delivers
/// it, then delivered once whatever restarts, with still nothing selected.
///
/// # Panics
/// Panics when it is sent more than once, is lost, or selects anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_reservation_is_delivered_once_without_an_input() {
    let mut deployment = start(&[("review", located())], false).await;
    let (_, reader) = user(&deployment, "delivery-reader", &["admin"]).await;
    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    sqlx::query(
        "UPDATE wyrd.auth_users SET status = 'suspended'
          WHERE id = (SELECT o.sub_principal_id FROM wyrd.cards c
                        JOIN wyrd.card_declaration_operations o
                          ON o.operation_id = c.selection_occurrence
                       WHERE c.kind = 'Repository' AND c.name = 'policy')",
    )
    .execute(&pool)
    .await
    .expect("the declarer is suspended");
    deployment.jwt = reader;
    let execution = deployment.admit(&sha('a'), "opened").await;
    assert_eq!(selected(&deployment, execution).await, None);
    let refused = inspect(&deployment, execution).await;
    assert_eq!(refused["status"], "errored", "{refused}");
    assert_eq!(refused["github_delivery"], json!({"status": "pending"}));

    let owner = Owner::start(&deployment);
    let served = recorded(&deployment, execution, "errored").await;
    owner.stop().await;
    assert_eq!(served["github_delivery"], json!({"status": "delivered"}));
    scan(&deployment).await;
    assert_eq!(writes(&deployment, 0), ["POST /check-runs"]);
    assert_eq!(selected(&deployment, execution).await, None);
    let outcomes = stored(&deployment, execution).await;
    let [(kind, revision, digest, content)] = &outcomes[..] else {
        panic!("one outcome: {outcomes:?}");
    };
    assert_eq!((kind.as_str(), *revision), ("github_delivery", 0));
    assert_eq!(digest.len(), 64, "the reservation's digest: {digest}");
    assert_eq!(content, &json!({"delivery": {"status": "delivered"}}));
}

/// Inspecting a live execution tells whether it was delivered at the cost of
/// one PostgreSQL and one Bifrost statement, one after the other, whether one
/// outcome or fifty are stored beside its history.
///
/// # Panics
/// Panics when the read costs anything else or loses the outcome.
#[tokio::test(flavor = "multi_thread")]
async fn inspecting_a_github_delivery_costs_the_same_at_any_number_of_outcomes() {
    let capture = StatementCapture::installed(&["detail.request"]);
    let deployment = start(&[("review", located())], false).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    at_one_and_fifty(&deployment, execution, 0, async |count| {
        let warm = inspect(&deployment, execution).await;
        assert_eq!(warm["github_delivery"], json!({"status": "delivered"}));

        // A queue read inside the span is seen, so what is absent below was
        // never sent.
        let _ = capture.take();
        selected(&deployment, execution)
            .instrument(tracing::info_span!("detail.request"))
            .await;
        assert_eq!(capture.take().len(), 1, "the capture sees queue reads");
        one_of_each(capture, &format!("inspection at {count}"), async || {
            let served = inspect(&deployment, execution)
                .instrument(tracing::info_span!("detail.request"))
                .await;
            assert_eq!(served, warm);
        })
        .await;
    })
    .await;
}

/// A restarted delivery owner finds that a waiting execution was already
/// delivered at the cost of one PostgreSQL and one Bifrost statement, one
/// after the other, whether one outcome or fifty are stored beside its
/// history, and sends nothing. The first outcome is the one its own delivery
/// recorded.
///
/// # Panics
/// Panics when the check costs anything else or anything is sent again.
#[tokio::test(flavor = "multi_thread")]
async fn an_owners_github_delivery_check_costs_the_same_at_any_number_of_outcomes() {
    let capture = StatementCapture::installed(&["deliver"]);
    let deployment = start(&[("gated", gated(&["first"]))], true).await;
    let execution = deployment.admit(&sha('a'), "opened").await;
    recorded(&deployment, execution, "waiting").await;
    let seen = deployment.mock.delivery_requests().len();
    at_one_and_fifty(&deployment, execution, 1, async |count| {
        // The first scan warms what the owner reads through.
        scan(&deployment).await;
        let at = format!("the owner's check at {count}");
        one_of_each(capture, &at, async || scan(&deployment).await).await;
        assert_eq!(writes(&deployment, seen), Vec::<String>::new());
    })
    .await;
}

/// Run `measure` with one and with fifty outcomes stored for `execution`,
/// `stored` of them already, given that number. At each, its history reads
/// back without any outcome, and the read of both is restricted to the
/// execution and returns exactly them.
///
/// # Panics
/// Panics when an outcome is not stored, is lost or is taken for history, or
/// a scan is not restricted.
async fn at_one_and_fifty(
    deployment: &Deployment,
    execution: Uuid,
    stored: usize,
    measure: impl AsyncFn(usize),
) {
    let server = &deployment.server;
    let pool = server.pg_fixture().superuser_pool().expect("a pool");
    let (admission_at, parent): (DateTime<Utc>, Uuid) = sqlx::query_as(
        "SELECT admission_at, card_uid FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution)
    .fetch_one(&pool)
    .await
    .expect("the queue row reads");
    let history = history_of(
        deployment,
        HistoryKey {
            tenant: server.data_tenant_id(),
            execution: ExecutionId::new(execution).expect("an execution id"),
            admission_at,
        },
    )
    .await;
    let principal = PrincipalId::new(Uuid::now_v7());
    let owner = FrameOwner {
        parent: CardUid::from_uuid(parent).expect("a Card uid"),
        attribution: Attribution::new(principal, principal),
        activity: None,
    };
    let (revision, digest) = selected(deployment, execution).await.expect("a pair");
    let mut current = [0; 32];
    hex::decode_to_slice(&digest, &mut current).expect("a digest");
    // The outcome of the selected pair, then ones of pairs it never selected.
    let outcomes: Vec<_> = std::iter::once((revision, current))
        .chain((1..50).map(|earlier| (earlier, [0xee; 32])))
        .map(|(revision, digest)| Pointer {
            revision,
            digest: Sha256Hex::from(digest),
        })
        .collect();
    let mut stored = stored;
    for count in [1, 50] {
        history
            .store_deliveries(
                server.state().bifrost.scribe_outbox(),
                &owner,
                &outcomes[stored..count],
            )
            .await;
        stored = count;
        server.flush_bifrost().await.expect("Scribe flushes");
        forget_read_cuts(&pool).await;
        measure(count).await;

        let frames = history.frames(i64::MAX).await.expect("the history reads");
        let pair = frames
            .iter()
            .map(|frame| frame.header.pointer.revision)
            .max();
        assert_eq!(pair, Some(revision), "the history alone");
        let plan = history.plan_published().await.expect("the read plans");
        let scans: Vec<_> = plan
            .lines()
            .filter(|line| line.contains("DataSourceExec"))
            .collect();
        assert!(!scans.is_empty(), "stored files are scanned: {plan}");
        for scan in scans {
            let (_, pushed) = scan.split_once("predicate:").expect("a pushed predicate");
            assert!(pushed.contains("execution_id@"), "{plan}");
        }
        let rows = frames.len() + count;
        assert!(
            plan.contains(&format!("output_rows={rows},")),
            "{} frames and {count} outcomes: {plan}",
            frames.len()
        );
    }
}

/// Assert that `capture` sees a warm `read` cost exactly one Bifrost statement
/// and one queue statement in one transaction, `at` some size.
///
/// Any publication drops a cached read cut, so a read may refill one. That is
/// all it may ever ask besides, and once warm it does not.
///
/// # Panics
/// Panics when a read costs anything else, or ten in a row refill a cut.
async fn one_of_each(capture: &StatementCapture, at: &str, read: impl AsyncFn()) {
    for _ in 0..10 {
        let _ = (capture.take(), capture.take_submissions());
        let _ = capture.take_tenant_bindings();
        read().await;
        assert_eq!(capture.take_submissions(), 1, "{at}");
        let mut asked = capture.take();
        asked.retain(|(_, sql)| !sql.contains("set_config") && sql != "COMMIT");
        assert_eq!(capture.take_tenant_bindings(), 1, "{at}: {asked:?}");
        let (refills, asked): (Vec<_>, Vec<_>) = asked
            .into_iter()
            .partition(|(_, sql)| sql.contains("oracle_read_table_cut"));
        let [(_, only)] = &asked[..] else {
            panic!("one statement for {at}: {asked:?}");
        };
        assert!(only.contains("wyrd.verification_queue"), "{at}: {only}");
        if refills.is_empty() {
            return;
        }
    }
    panic!("{at} always refills a read cut");
}

/// The stored history of `key`, read as the server reads one.
///
/// # Panics
/// Panics when the read authority does not resolve.
async fn history_of(deployment: &Deployment, key: HistoryKey) -> StoredHistory {
    let server = &deployment.server;
    let tables = ["execution_history", "executions"]
        .map(|name| TableRef::new(BifrostNamespace::Verification, name));
    let (_, read) = server
        .system_read_authority_for_test(key.tenant, &tables)
        .await
        .expect("read authority resolves");
    let query = AuthorizedQueryRunner::new(
        Arc::clone(&server.state().bifrost),
        read.into_context(),
        CancellationToken::new(),
    );
    StoredHistory::new(query, key, ByteLedger::new(u64::MAX))
}
