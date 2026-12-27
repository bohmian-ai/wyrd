//! Reserved pull-request executions whose inputs Scribe acknowledges only
//! after the queue already ended them.

use std::collections::BTreeSet;

use axum::http::StatusCode;
use uuid::Uuid;
use wyrd_testing::github::PullRequest;

use crate::pg_github_pull_requests::{
    Deployment, REPOSITORY, accepted, ids, review_verifier, sorted, summary,
};

/// A Verifier that could never record its run, so no execution of it starts.
const WIDE: &str = "apiVersion: wyrd/v1\nkind: Verifier\nmetadata:\n  name: z-wide\n  version: 1.0.0\nspec:\n  steps:\n    - id: large\n      foreach: {count: 25000}\n      action:\n        kind: code\n        entrypoint: f\n        source: {inline: \"def f():\\n    return 1\\n\"}\n        inputs: {}\n  requirements:\n    - id: ran\n      statement: It ran.\n      check: {kind: assert, path: steps.large.status, operator: equals, expected: succeeded}\n";

/// The Repository `policy` at `version`, reviewed by each of `verifiers` from
/// its own file.
fn policy(version: &str, verifiers: &[&str]) -> String {
    let bindings: Vec<_> = verifiers
        .iter()
        .map(|name| {
            format!("    - verifier: ./{name}.yaml\n      runs_on: {{kind: pull_request}}\n")
        })
        .collect();
    format!(
        "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: policy\n  version: {version}\nspec:\n  repository_id: \"4242\"\n  verified_by:\n{}",
        bindings.concat()
    )
}

impl Deployment {
    /// Start the deployment on an isolated queue that selects progress,
    /// running queued work when `runtime` is set.
    ///
    /// # Panics
    /// Panics when a step fails or the server does not serve that queue.
    async fn start_selecting(runtime: bool) -> Self {
        let deployment = Box::pin(Self::launch(|builder| {
            let builder = builder.with_selected_progress_for_test();
            if runtime {
                builder.with_verification_runtime_for_test()
            } else {
                builder
            }
        }))
        .await;
        let server = &deployment.server;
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
        deployment
    }

    /// The revision each execution of pull request `number` selects, in the
    /// order of [`Self::rows`].
    ///
    /// # Panics
    /// Panics when the queue cannot be read.
    async fn selections(&self, number: i64) -> Vec<Option<i64>> {
        let mut conn = self.conn().await;
        sqlx::query_scalar(
            "SELECT accepted_revision FROM wyrd.verification_queue
              WHERE origin = 'pull_request' AND (pull_request->>'number')::bigint = $1
              ORDER BY pr_observed_at, binding_id",
        )
        .bind(number)
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("selections read")
    }

    /// Every execution with a stored history.
    ///
    /// # Panics
    /// Panics when the history cannot be published or read.
    async fn stored(&self) -> BTreeSet<Uuid> {
        self.server
            .flush_bifrost()
            .await
            .expect("history publishes");
        self.server
            .retained_system_records(
                self.server.data_tenant_id(),
                "SELECT DISTINCT execution_id FROM bifrost.verification.execution_history"
                    .to_owned(),
            )
            .await
            .expect("history reads")
            .iter()
            .map(|row| {
                let id = row[0].as_deref().expect("an execution");
                id.parse().expect("an execution ID")
            })
            .collect()
    }

    /// Results and deliveries that work of pull request `number` produced.
    ///
    /// # Panics
    /// Panics when they cannot be read.
    async fn produced(&self, number: i64) -> i64 {
        let pool = self.server.pg_fixture().superuser_pool();
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM wyrd.verification_queue
                      WHERE (pull_request->>'number')::bigint = $1
                        AND (result_id IS NOT NULL OR attempts > 0))
                  + (SELECT count(*) FROM wyrd.operator_dispatches)",
        )
        .bind(number)
        .fetch_one(&pool.expect("superuser pool opens"))
        .await
        .expect("outcomes read")
    }
}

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

/// Suspend the person who declared the Repository `policy`, so its work can
/// no longer act for them.
///
/// # Panics
/// Panics when the person cannot be updated.
async fn suspend_declarer(pool: &sqlx::PgPool) {
    sqlx::query(
        "UPDATE wyrd.auth_users SET status = 'suspended'
          WHERE id = (SELECT o.sub_principal_id FROM wyrd.cards c
                        JOIN wyrd.card_declaration_operations o
                          ON o.operation_id = c.selection_occurrence
                       WHERE c.kind = 'Repository' AND c.name = 'policy')",
    )
    .execute(pool)
    .await
    .expect("the editor is suspended");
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
    suspend_declarer(&pool).await;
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

/// On a queue that selects progress, a reserved execution's input is
/// acknowledged only after its pull request was closed, or replaced by a new
/// head. The late input is stored but selected by nothing: the ended
/// executions keep their IDs and reasons and never run, while an untouched
/// pull request and the new head, held behind the same write, select theirs
/// and become the only claimable work. Retrying the closed review's key
/// changes nothing.
///
/// # Panics
/// Panics when a reservation runs or selects anything before its input is
/// acknowledged, or an ended one ever does.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_history_selects_nothing_for_ended_reservations() {
    let deployment = Deployment::start_selecting(false).await;
    let mock = &deployment.mock;
    for number in [71, 72, 73] {
        let open = PullRequest::open(REPOSITORY, "b1", "a1");
        mock.set_pull_request(REPOSITORY, number, open);
    }
    let server = &deployment.server;
    server.flush_bifrost().await.expect("setup settles");
    let review = |github: wyrd_client::GithubConnection, number| {
        let request = deployment.review(number);
        tokio::spawn(async move {
            github
                .review_pull_request(&request, "late-history")
                .await
                .expect("the review is accepted")
        })
    };
    let reserved = async |number, count| {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let rows = deployment.rows(number).await;
            if rows.len() == count {
                return rows;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{number} was never reserved: {rows:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };

    let held = server
        .stall_bifrost_writes_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let mut reviews = Vec::new();
    for number in [71, 72, 73] {
        reviews.push(review(deployment.github(&deployment.jwt).await, number));
        let rows = reserved(number, 2).await;
        assert!(rows.iter().all(|row| row.reserved), "{rows:?}");
    }
    held.wait_entered().await;
    let closed = deployment.rows(71).await;
    let replaced = deployment.rows(73).await;

    mock.edit_pull_request(REPOSITORY, 71, |pr| pr.open = false);
    assert_eq!(deployment.send(71, "closed").await.0, StatusCode::ACCEPTED);
    mock.edit_pull_request(REPOSITORY, 73, |pr| pr.head_sha = "c3".to_owned());
    let pushed = deployment.spawn_send(73, "synchronize");
    reserved(73, 4).await;
    for number in [71, 72, 73] {
        let selections = deployment.selections(number).await;
        assert!(selections.iter().all(Option::is_none), "{number}");
    }
    assert!(
        deployment.claim(10).await.is_empty(),
        "nothing runs before its input is acknowledged"
    );
    assert!(
        reviews.iter().all(|review| !review.is_finished()) && !pushed.is_finished(),
        "every handoff still waits for its input"
    );

    held.release();
    for review in reviews {
        review.await.expect("the review joins");
    }
    assert_eq!(pushed.await.expect("it joins").0, StatusCode::ACCEPTED);
    let cancelled = [("cancelled", Some("pull_request_closed"), "a1"); 2];
    let superseded = [("cancelled", Some("pull_request_superseded"), "a1"); 2];
    let after = deployment.rows(73).await;
    assert_eq!(ids(&after[..2]), ids(&replaced));
    assert_eq!(summary(&after[..2]), superseded);
    assert_eq!(
        deployment.selections(73).await,
        [None, None, Some(0), Some(0)]
    );
    assert_eq!(deployment.selections(72).await, [Some(0); 2]);
    let stored = deployment.stored().await;
    assert!(
        ids(&closed)
            .iter()
            .chain(&ids(&replaced))
            .all(|execution| stored.contains(execution)),
        "the ended executions' inputs did arrive late: {stored:?}"
    );
    let mut open = ids(&deployment.rows(72).await);
    open.extend(ids(&after[2..]));
    let claimed = deployment.claim(10).await;
    let claimed = claimed
        .iter()
        .map(|execution| execution.lease.execution_id.as_uuid())
        .collect();
    assert_eq!(sorted(claimed), sorted(open), "exactly the open work runs");

    let retried = review(deployment.github(&deployment.jwt).await, 71)
        .await
        .expect("the retry joins");
    assert_eq!(accepted(&retried), ids(&closed));
    let after = deployment.rows(71).await;
    assert_eq!(ids(&after), ids(&closed));
    assert_eq!(summary(&after), cancelled, "the retry");
    assert_eq!(deployment.selections(71).await, [None; 2]);
    assert_eq!(deployment.produced(71).await, 0);
    assert!(deployment.claim(10).await.is_empty(), "nothing else runs");
}

/// On a queue that selects progress, a pull request whose declaring principal
/// can no longer act settles one errored execution per binding that claims no
/// input, authority, verdict or delivery it never had, and a redelivery adds
/// none.
///
/// # Panics
/// Panics when a refused execution stores or selects a history, holds an
/// authority, or produces anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_reservation_invents_no_input_or_authority() {
    let deployment = Deployment::start_selecting(false).await;
    let pool = deployment
        .server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    suspend_declarer(&pool).await;
    let open = PullRequest::open(REPOSITORY, "b1", "a1");
    deployment.mock.set_pull_request(REPOSITORY, 3, open);
    let (status, delivery) = deployment.send(3, "opened").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let refused = deployment.rows(3).await;
    let errored = [("errored", Some("WYRD_AUTH_401_CREDENTIAL_REVOKED"), "a1"); 2];
    for case in ["the delivery", "a redelivery"] {
        if case == "a redelivery" {
            let redelivered = deployment.mock.redeliver(&delivery).await;
            assert_eq!(redelivered.expect("redelivers"), StatusCode::ACCEPTED);
        }
        let rows = deployment.rows(3).await;
        assert_eq!(ids(&rows), ids(&refused), "{case}");
        assert_eq!(summary(&rows), errored, "{case}");
        assert_eq!(deployment.selections(3).await, [None; 2], "{case}");
        let authorized: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.verification_queue WHERE authority IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .expect("authorities read");
        assert_eq!(authorized, 0, "{case}");
        assert!(deployment.stored().await.is_empty(), "{case}");
        assert_eq!(deployment.produced(3).await, 0, "{case}");
        assert!(deployment.claim(10).await.is_empty(), "{case}");
    }
}

/// On a queue that selects progress, one pull request whose policy binds a
/// Verifier that can run and one that could never record its run settles
/// both: the first completes from the input its history holds, and the
/// second is refused for its size before it starts.
///
/// # Panics
/// Panics when either settles otherwise, or the refused one selects anything.
#[tokio::test(flavor = "multi_thread")]
async fn an_impossible_member_is_refused_beside_one_that_runs() {
    let deployment = Deployment::start_selecting(true).await;
    deployment
        .declare_files(
            &[
                ("a-review.yaml", review_verifier("a-review")),
                ("z-wide.yaml", WIDE.to_owned()),
            ],
            &policy("1.1.0", &["a-review", "z-wide"]),
            "wide-policy",
        )
        .await;
    let open = PullRequest::open(REPOSITORY, "b1", "a1");
    deployment.mock.set_pull_request(REPOSITORY, 9, open);
    assert_eq!(deployment.send(9, "opened").await.0, StatusCode::ACCEPTED);
    let rows = deployment.settled(9..=9).await;
    let mut outcomes: Vec<_> = summary(&rows)
        .into_iter()
        .zip(deployment.selections(9).await)
        .collect();
    outcomes.sort_unstable();
    let [(ran, Some(selected)), (refused, None)] = outcomes[..] else {
        panic!("one member selects its history: {outcomes:?}");
    };
    assert_eq!(ran, ("completed", None, "a1"));
    assert!(selected > 0, "it recorded past its input");
    let too_large = "WYRD_VERIFICATION_413_INPUT_TOO_LARGE";
    assert_eq!(refused, ("errored", Some(too_large), "a1"));
}

/// One reserved member as stored: its Verifier, execution, refusal code,
/// selected revision, attempts and authority.
type Member = (
    String,
    Uuid,
    Option<String>,
    Option<i64>,
    i32,
    Option<serde_json::Value>,
);

/// While Scribe holds the inputs of a pull request's members, one is refused
/// because its Verifier could never record its run and another because its
/// Verifier was withdrawn after its input was staged. Each refusal commits at
/// once and claims no input, no authority but what its reservation already
/// held, no run and no delivery; the late acknowledgement changes neither. The
/// member beside them stays reserved until its own input is acknowledged, and
/// is then the only claimable work.
///
/// # Panics
/// Panics when a refusal waits for Scribe, selects or stores an input it was
/// never given, changes its authority or reason, or runs, or the healthy
/// member does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_refused_before_its_acknowledgement_stays_refused() {
    let deployment = Deployment::start_selecting(false).await;
    deployment
        .declare_files(
            &[
                ("a-review.yaml", review_verifier("a-review")),
                ("m-review.yaml", review_verifier("m-review")),
                ("z-wide.yaml", WIDE.to_owned()),
            ],
            &policy("1.1.0", &["a-review", "m-review", "z-wide"]),
            "refused-policy",
        )
        .await;
    let server = &deployment.server;
    let pool = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool opens");
    let open = PullRequest::open(REPOSITORY, "b1", "a1");
    deployment.mock.set_pull_request(REPOSITORY, 9, open);
    server.flush_bifrost().await.expect("setup settles");
    // Each member by Verifier: its ID, error, selected revision, attempts and
    // authority.
    let members = async || -> Vec<Member> {
        sqlx::query_as(
            "SELECT c.name, q.execution_id, q.error->>'code', q.accepted_revision,
                    q.attempts, q.authority
               FROM wyrd.verification_queue q
               JOIN wyrd.cards c ON c.card_uid = q.verifier_card_uid
              WHERE (q.pull_request->>'number')::bigint = 9 ORDER BY c.name",
        )
        .fetch_all(&pool)
        .await
        .expect("the members read")
    };
    let refusals = async |count| {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let members = members().await;
            if members.iter().filter(|member| member.2.is_some()).count() == count {
                return members;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{count} refusals never committed: {members:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };

    let held = server
        .stall_bifrost_writes_into("bifrost.verification.execution_history")
        .expect("Scribe stalls");
    let first = deployment.spawn_send(9, "opened");
    held.wait_entered().await;
    let wide = refusals(1).await;
    assert_eq!(wide.len(), 3, "{wide:?}");
    assert_eq!(wide[2].0, "z-wide");

    let withdrawn = sqlx::query("UPDATE wyrd.cards SET status = 'deleted' WHERE name = 'm-review'")
        .execute(&pool)
        .await
        .expect("the Verifier is withdrawn");
    assert_eq!(withdrawn.rows_affected(), 1);
    let again = deployment.spawn_send(9, "reopened");
    let refused = refusals(2).await;
    let codes: Vec<_> = refused.iter().map(|member| member.2.as_deref()).collect();
    assert_eq!(
        codes,
        [
            None,
            Some("WYRD_VERIFICATION_400_INVALID_TARGET"),
            Some("WYRD_VERIFICATION_413_INPUT_TOO_LARGE")
        ]
    );
    for (before, after) in wide.iter().zip(&refused) {
        assert_eq!((before.1, &before.5), (after.1, &after.5), "{after:?}");
        assert_eq!((after.3, after.4), (None, 0), "{after:?}");
    }
    assert!(
        !first.is_finished() && !again.is_finished(),
        "the healthy member's input is still held"
    );
    assert!(deployment.claim(10).await.is_empty(), "nothing runs yet");

    held.release();
    for delivery in [first, again] {
        assert_eq!(delivery.await.expect("it joins").0, StatusCode::ACCEPTED);
    }
    let after = members().await;
    assert_eq!(after[0].3, Some(0), "the healthy member selects its input");
    assert_eq!(after[1..], refused[1..], "a refusal changed");
    let stored = deployment.stored().await;
    assert!(stored.contains(&after[0].1));
    assert!(
        stored.contains(&after[1].1),
        "the withdrawn member's input never arrived after its refusal"
    );
    assert!(!stored.contains(&after[2].1), "an input was invented");
    assert_eq!(deployment.produced(9).await, 0);
    let claimed = deployment.claim(10).await;
    let claimed: Vec<_> = claimed
        .iter()
        .map(|execution| execution.lease.execution_id.as_uuid())
        .collect();
    assert_eq!(claimed, [after[0].1], "only the healthy member runs");
    assert_eq!(members().await[1..], refused[1..], "a refusal ran");
}

/// Handing off a pull request whose Verifiers this process never resolved
/// reads all their targets in one lookup after its reservation commits, and
/// makes no other statement, for one member or fifty. Every member selects its
/// input and is claimable.
///
/// # Panics
/// Panics when the handoff's statements grow with its members, the lookup is
/// not seen, or a member is missed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_handoff_reads_its_targets_once_at_any_size() {
    let capture = wyrd_testing::StatementCapture::installed(&["pull_request"]);
    let deployment = Deployment::start_selecting(false).await;
    for (number, version, count) in [(81, "1.1.0", 1_usize), (82, "1.2.0", 50)] {
        let names: Vec<_> = (0..count)
            .map(|n| format!("cold-{number}-{n:02}"))
            .collect();
        let names: Vec<_> = names.iter().map(String::as_str).collect();
        let files: Vec<_> = names
            .iter()
            .map(|name| (format!("{name}.yaml"), review_verifier(name)))
            .collect();
        let files: Vec<_> = files
            .iter()
            .map(|(file, card)| (file.as_str(), card.clone()))
            .collect();
        deployment
            .declare_files(
                &files,
                &policy(version, &names),
                &format!("cold-policy-{number}"),
            )
            .await;
        let open = PullRequest::open(REPOSITORY, "b1", "a1");
        deployment.mock.set_pull_request(REPOSITORY, number, open);
        capture.take();
        let (status, _) = deployment.send(number, "opened").await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let statements = capture.take();
        let reserved = statements
            .iter()
            .rposition(|(_, sql)| sql.contains("INSERT INTO wyrd.verification_queue"))
            .expect("the reservation is captured");
        let handoff: Vec<_> = statements[reserved..]
            .iter()
            .skip_while(|(_, sql)| !sql.starts_with("COMMIT"))
            .skip(1)
            .map(|(_, sql)| sql.as_str())
            .collect();
        let [lookup] = handoff[..] else {
            panic!("{count}: one wave of one statement: {handoff:?}");
        };
        assert!(lookup.contains("wyrd.cards"), "{lookup}");

        let rows = deployment.rows(number).await;
        assert_eq!(rows.len(), count);
        let number = i64::try_from(number).expect("small");
        assert_eq!(deployment.selections(number).await, vec![Some(0); count]);
        let claimed = deployment.claim(100).await;
        let claimed = claimed
            .iter()
            .map(|execution| execution.lease.execution_id.as_uuid())
            .collect();
        assert_eq!(sorted(claimed), sorted(ids(&rows)), "{count}");
    }
}
