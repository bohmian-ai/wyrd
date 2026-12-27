//! Reserved pull-request executions whose inputs Scribe acknowledges only
//! after the queue already ended them.

use axum::http::StatusCode;
use wyrd_testing::github::PullRequest;

use crate::pg_github_pull_requests::{Deployment, REPOSITORY, accepted, ids, sorted, summary};

/// A pull request closed while its reserved executions' inputs are still
/// held cancels them, and the late acknowledgement of those inputs revives
/// nothing: an open pull request held behind the same write becomes runnable,
/// the closed one keeps its execution IDs and reason, and retrying its key
/// stages its inputs again and changes neither. Every state is read from the
/// queue, not taken from a reply.
///
/// # Panics
/// Panics when a reservation runs before its input is acknowledged, a
/// cancelled one runs at all, or its ID or reason changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_acknowledgement_never_revives_a_cancelled_reservation() {
    let deployment = Deployment::start().await;
    let mock = &deployment.mock;
    for number in [71, 72] {
        mock.set_pull_request(
            REPOSITORY,
            number,
            PullRequest::open(REPOSITORY, "b1", "a1"),
        );
    }
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("setup settles");
    let review = |github: wyrd_client::GithubConnection, number| {
        let request = deployment.review(number);
        tokio::spawn(async move {
            github
                .review_pull_request(&request, "late-acknowledged")
                .await
                .expect("the review is accepted")
        })
    };

    let held = deployment
        .server
        .stall_next_bifrost_write_into("bifrost.verification.execution_inputs")
        .expect("Scribe stalls");
    let closed = review(deployment.github(&deployment.jwt).await, 71);
    held.wait_entered().await;
    let open = review(deployment.github(&deployment.jwt).await, 72);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while deployment.rows(72).await.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second pull request was never reserved"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let reserved = deployment.rows(71).await;
    assert_eq!(reserved.len(), 2, "{reserved:?}");
    assert!(reserved.iter().all(|row| row.reserved), "{reserved:?}");
    assert!(
        deployment.claim(10).await.is_empty(),
        "a reservation is not runnable before its input is acknowledged"
    );

    mock.edit_pull_request(REPOSITORY, 71, |pr| pr.open = false);
    assert_eq!(deployment.send(71, "closed").await.0, StatusCode::ACCEPTED);
    let cancelled = [("cancelled", Some("pull_request_closed"), "a1"); 2];
    assert_eq!(summary(&deployment.rows(71).await), cancelled);
    assert!(
        !closed.is_finished() && !open.is_finished(),
        "both handoffs still wait for their inputs"
    );

    held.release();
    let late = closed.await.expect("the closed review joins");
    assert_eq!(accepted(&late), ids(&reserved));
    open.await.expect("the open review joins");
    let after = deployment.rows(71).await;
    assert_eq!(ids(&after), ids(&reserved));
    assert_eq!(summary(&after), cancelled, "the late acknowledgement");
    let eligible = deployment.rows(72).await;
    assert!(eligible.iter().all(|row| !row.reserved), "{eligible:?}");
    let claimed = deployment.claim(10).await;
    assert_eq!(
        sorted(
            claimed
                .iter()
                .map(|execution| execution.lease.execution_id.as_uuid())
                .collect()
        ),
        sorted(ids(&eligible)),
        "exactly the open pull request's reservations run"
    );

    let retried = review(deployment.github(&deployment.jwt).await, 71)
        .await
        .expect("the retry joins");
    assert_eq!(retried.generation, late.generation);
    assert_eq!(accepted(&retried), ids(&reserved));
    let after = deployment.rows(71).await;
    assert_eq!(ids(&after), ids(&reserved));
    assert_eq!(summary(&after), cancelled, "the retry");
    assert!(deployment.claim(10).await.is_empty(), "nothing else runs");
}

/// When the declaring principal can no longer act, an open PR settles one
/// errored execution per binding with the refusal, runs nothing, and is
/// still answered: no work is owed. The refusal is committed before the
/// inputs are acknowledged; neither that late acknowledgement nor a
/// redelivery changes its executions, or makes them runnable.
///
/// # Panics
/// Panics when the delivery is refused, a refused execution or its reason
/// changes, or work becomes runnable.
#[tokio::test(flavor = "multi_thread")]
async fn revoked_accountable_principal_settles_a_durable_refusal() {
    let deployment = Deployment::start().await;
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
    .expect("the editor is suspended");
    deployment
        .mock
        .set_pull_request(REPOSITORY, 3, PullRequest::open(REPOSITORY, "b1", "a1"));
    deployment
        .server
        .flush_bifrost()
        .await
        .expect("setup settles");

    let held = deployment
        .server
        .stall_next_bifrost_write_into("bifrost.verification.execution_inputs")
        .expect("Scribe stalls");
    let delivery = deployment.spawn_send(3, "opened");
    held.wait_entered().await;
    let refused = deployment.rows(3).await;
    let errored = [("errored", Some("WYRD_AUTH_401_CREDENTIAL_REVOKED"), "a1"); 2];
    assert_eq!(summary(&refused), errored, "refused before the receipt");
    held.release();
    let (status, delivery) = delivery.await.expect("the delivery joins");
    assert_eq!(status, StatusCode::ACCEPTED);

    for case in ["the late acknowledgement", "a redelivery"] {
        if case == "a redelivery" {
            let redelivered = deployment.mock.redeliver(&delivery).await;
            assert_eq!(redelivered.expect("redelivers"), StatusCode::ACCEPTED);
        }
        let rows = deployment.rows(3).await;
        assert_eq!(ids(&rows), ids(&refused), "{case}");
        assert_eq!(summary(&rows), errored, "{case}");
        assert!(
            deployment.claim(10).await.is_empty(),
            "{case}: a refusal is not runnable work"
        );
    }
}
