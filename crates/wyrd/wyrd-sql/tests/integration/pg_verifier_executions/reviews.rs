//! Pull request reviews kept by their members on the prospective retirement
//! schema: whole admission, and every read of them once their jobs are gone.

use std::time::Duration as Wait;

use super::*;

/// A started fixture on the prospective retirement schema.
///
/// # Panics
/// Panics when it cannot start.
async fn retirement() -> PgFixture {
    PgFixture::start_with_verification_retirement()
        .await
        .expect("retirement fixture starts")
}

/// Remove every settled job, and return how many.
///
/// # Panics
/// Panics when the delete fails.
pub(super) async fn remove_settled(conn: &mut TenantConn<'_>) -> u64 {
    sqlx::query("DELETE FROM wyrd.verification_queue WHERE settled_at IS NOT NULL")
        .execute(&mut **conn.transaction())
        .await
        .expect("settled jobs are removed")
        .rows_affected()
}

/// How many jobs and how many members `conn`'s tenant holds.
///
/// # Panics
/// Panics when a count cannot be read.
async fn held(conn: &mut TenantConn<'_>) -> [i64; 2] {
    let members = sqlx::query_scalar("SELECT count(*) FROM wyrd.verification_pr_members")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("members count");
    [execution_count(conn).await, members]
}

/// The executions of `generation`, in member order.
fn members(generation: &PullRequestGeneration) -> Vec<ExecutionId> {
    let executions = generation.executions.iter();
    executions.map(|member| member.execution_id).collect()
}

/// A generation, its jobs, its bindings' latest executions and the end of the
/// generation before it commit together or not at all. A member refused at
/// admission keeps its refusal once its job is gone.
///
/// # Panics
/// Panics when a rollback leaves a part of it, or a commit misses one.
#[tokio::test]
async fn a_generation_is_admitted_whole_or_not_at_all() {
    let fixture = retirement().await;
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let repository = RepositoryId::new("42").expect("valid repository id");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 2).await;
    let mut targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let refusal = engine_error();
    targets[1].authority = Err((Attribution::direct(actor.id), refusal.clone()));
    let first = queue
        .reserve_pull_request(&mut conn, &pins("a"), Utc::now(), &targets)
        .await
        .expect("the first generation reserves")
        .outcome
        .0;
    conn.commit().await.expect("the first generation commits");

    for commits in [false, true] {
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let observed = database_now(&mut conn).await;
        let (second, superseded) = queue
            .reserve_pull_request(&mut conn, &pins("c"), observed, &targets)
            .await
            .expect("the second generation reserves")
            .outcome;
        assert_eq!((second.len(), superseded.len()), (2, 1));
        if commits {
            conn.commit().await.expect("the reservation commits");
        } else {
            conn.rollback().await.expect("the reservation rolls back");
        }

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let expected = if commits { &second } else { &first };
        let rows = if commits { 4 } else { 2 };
        assert_eq!(held(&mut conn).await, [rows, rows]);
        for (binding, execution) in bindings.iter().zip(expected) {
            assert_eq!(
                latest(&queue, &mut conn, *binding).await,
                Some(*execution),
                "each binding names what it admitted last"
            );
        }
        let ended = status(&queue, &mut conn, first[0]).await.state.status;
        assert_eq!(ended == VerificationExecutionStatus::Cancelled, commits);

        remove_settled(&mut conn).await;
        let history = queue
            .lock_pull_request(&mut conn, pr_key(&repository))
            .await
            .expect("the pull request locks");
        let current = history.current.expect("a current generation");
        assert_eq!(&members(&current), expected);
        assert!(!current.deactivated);
        let [reserved, refused] = &current.executions[..] else {
            panic!("two members: {current:?}");
        };
        assert!(reserved.reserved && !reserved.refused && reserved.refusal.is_none());
        assert!(!refused.reserved && refused.refused);
        assert_eq!(refused.refusal.as_ref(), Some(&refusal));
        conn.rollback().await.expect("the removal rolls back");
    }
}

/// How a reservation ends while its input is on its way.
#[derive(Debug, Clone, Copy)]
enum End {
    /// A newer source replaces its generation.
    Replaced,
    /// Its pull request closes.
    Closed,
    /// Its input is refused.
    Refused,
    /// A user cancels it.
    Cancelled,
}

impl End {
    /// End reserved `execution`, admitted for `targets`, on `conn`.
    ///
    /// # Panics
    /// Panics when the statement fails.
    async fn apply(
        self,
        queue: &VerifierExecutionQueue,
        conn: &mut TenantConn<'_>,
        execution: ExecutionId,
        targets: &[PullRequestTarget],
    ) {
        let repository = RepositoryId::new("42").expect("valid repository id");
        let now = database_now(conn).await;
        match self {
            Self::Replaced => {
                queue
                    .reserve_pull_request(conn, &pins("c"), now, targets)
                    .await
                    .expect("the replacement reserves");
            }
            Self::Closed => {
                queue
                    .deactivate_pull_request(conn, pr_key(&repository), now, PullRequestEnd::Closed)
                    .await
                    .expect("the pull request closes");
            }
            Self::Refused => {
                queue
                    .refuse_reserved_pull_requests(conn, &[(execution, engine_error())])
                    .await
                    .expect("the refusal runs");
            }
            Self::Cancelled => {
                queue
                    .cancel(conn, execution)
                    .await
                    .expect("the cancellation runs");
            }
        }
    }
}

/// An input arriving while its reservation is being ended waits for that end
/// and then selects nothing, and an end arriving while the input is being
/// selected waits and then ends the activated work. Neither order leaves an
/// obsolete execution to claim. Only a refusal leaves activated work running,
/// since it refuses what never got its input.
///
/// # Panics
/// Panics when ended work is activated or claimed.
#[tokio::test]
async fn a_late_input_never_revives_the_reservation_it_races() {
    let fixture = retirement().await;
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 1).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    conn.commit().await.expect("the bindings commit");

    for end in [End::Replaced, End::Closed, End::Refused, End::Cancelled] {
        for input_first in [false, true] {
            let mut conn = fixture.tenant_conn().await.expect("tenant connection");
            let observed = database_now(&mut conn).await;
            let (reserved, _) = queue
                .reserve_pull_request(&mut conn, &pins("a"), observed, &targets)
                .await
                .expect("the generation reserves")
                .outcome;
            conn.commit().await.expect("the reservation commits");
            let input = handoff(&reserved);

            let mut held = fixture.tenant_conn().await.expect("tenant connection");
            let mut waits = fixture.tenant_conn().await.expect("tenant connection");
            let release = async |held: TenantConn<'_>| {
                tokio::time::sleep(Wait::from_millis(100)).await;
                held.commit().await.expect("the first writer commits");
            };
            let selected = if input_first {
                let selected = queue.activate_pull_requests(&mut held, &input).await;
                let ending = end.apply(&queue, &mut waits, reserved[0], &targets);
                tokio::join!(ending, release(held));
                selected
            } else {
                end.apply(&queue, &mut held, reserved[0], &targets).await;
                let selecting = queue.activate_pull_requests(&mut waits, &input);
                tokio::join!(selecting, release(held)).0
            };
            waits.commit().await.expect("the second writer commits");
            let selected = selected.expect("the activation runs");
            assert_eq!(selected.len(), usize::from(input_first), "{end:?}");

            let mut conn = fixture.tenant_conn().await.expect("tenant connection");
            let claimed = queue
                .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
                .await
                .expect("claim runs");
            let runs = input_first && matches!(end, End::Refused);
            assert_eq!(claimed.len(), usize::from(runs), "{end:?} {input_first}");
            conn.commit().await.expect("the claim commits");
        }
    }
}

/// With every completed job removed, a pull request's current and requested
/// generations, the reviews due for delivery, a member's own record and the
/// earlier review to compare with are each still answered in one statement,
/// with exactly the same ordered members, whether a generation has one member
/// or fifty. Admitting and ending a generation costs the same at both sizes.
/// Another tenant sees none of it.
///
/// # Panics
/// Panics when a member is missed or reordered, a statement count grows, or
/// another tenant reads a member.
#[tokio::test]
async fn reviews_are_read_without_their_jobs_in_one_statement_at_any_size() {
    const TABLES: [&str; 2] = ["verification_pr_members", "verification_queue"];
    let capture = StatementCapture::installed(&["measured"]);
    let span = || tracing::info_span!("measured");
    let mut writes = Vec::new();
    for count in [1_usize, 50] {
        let fixture = retirement().await;
        let other = fixture
            .seed_additional_tenant("review-members-other")
            .await
            .expect("second tenant seeds");
        let actor = actor(fixture.data_tenant_id());
        let queue = VerifierExecutionQueue::default();
        let repository = RepositoryId::new("42").expect("valid repository id");
        let key = pr_key(&repository);
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (_, bindings) = repository_with_bindings(&mut conn, &actor, count).await;
        let targets = pr_targets(&mut conn, actor.id, &bindings).await;
        let mut requested = pins("a");
        requested.request_key = Some("again".to_owned());

        let mut generations = Vec::new();
        for pins in [&requested, &pins("c")] {
            let observed = database_now(&mut conn).await;
            capture.take();
            let (reserved, _) = queue
                .reserve_pull_request(&mut conn, pins, observed, &targets)
                .instrument(span())
                .await
                .expect("the generation reserves")
                .outcome;
            writes.push(capture.take().len());
            queue
                .activate_pull_requests(&mut conn, &handoff(&reserved))
                .await
                .expect("the generation activates");
            let claims = queue
                .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 60)
                .await
                .expect("the generation is claimed");
            let completions: Vec<_> = claims
                .iter()
                .map(|claimed| completion(claimed, VerificationVerdict::Passed, true))
                .collect();
            let settled = queue.complete_many(&mut conn, &completions).await;
            assert_eq!(
                settled.expect("the generation completes"),
                vec![Settlement::Applied; count]
            );
            generations.push(reserved);
        }
        let (first, second) = (&generations[0], &generations[1]);
        assert_eq!(remove_settled(&mut conn).await, 2 * count as u64);
        assert_eq!(
            held(&mut conn).await,
            [0, i64::try_from(2 * count).expect("small")]
        );

        capture.take();
        let history = queue
            .lock_pull_request(&mut conn, key)
            .instrument(span())
            .await
            .expect("the pull request locks");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        let current = history.current.expect("a current generation");
        assert_eq!(&members(&current), second);
        assert!(!current.deactivated);
        assert!(current.executions.iter().all(|member| !member.reserved));

        let replayed = queue
            .requested_pull_request(&mut conn, key, "again")
            .instrument(span())
            .await
            .expect("the request replays")
            .expect("its generation exists");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        assert_eq!(&members(&replayed), first);
        assert_eq!(replayed.pins, requested);
        assert!(replayed.deactivated, "a newer source superseded it");

        let due = queue
            .current_pull_request_executions(&mut conn)
            .instrument(span())
            .await
            .expect("the due reviews read");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        assert_eq!(&due, second, "only the current generation is delivered");

        let member = queue
            .pull_request_member(&mut conn, first[0])
            .instrument(span())
            .await
            .expect("the member reads")
            .expect("the member exists");
        assert_eq!(capture.take_touching(&TABLES).len(), 1);
        assert_eq!(member.source, requested.source);
        assert_eq!(
            member.attribution,
            targets[0]
                .authority
                .as_ref()
                .expect("accepted")
                .attribution()
        );

        let compared = queue
            .pull_request_baseline(&mut conn, second[0])
            .instrument(span())
            .await
            .expect("the baseline reads");
        assert_eq!(capture.take_touching(&TABLES).len(), 1);
        assert_eq!(
            compared,
            PullRequestBaseline::Previous {
                execution_id: first[0],
                head: "a".repeat(40),
            }
        );
        conn.commit().await.expect("the reviews commit");

        let tenants = queue.tenants_with_pull_requests(fixture.operator_pool());
        assert_eq!(
            tenants.await.expect("the tenants read"),
            [fixture.data_tenant_id()]
        );
        let mut foreign = fixture
            .tenant_conn_for(other)
            .await
            .expect("another tenant connects");
        let history = queue.lock_pull_request(&mut foreign, key).await;
        assert_eq!(
            history.expect("its own history reads"),
            PullRequestHistory::default()
        );
        let replayed = queue.requested_pull_request(&mut foreign, key, "again");
        assert_eq!(replayed.await.expect("its own request reads"), None);
        let member = queue.pull_request_member(&mut foreign, first[0]).await;
        assert_eq!(member.expect("its own member reads"), None);
        foreign
            .commit()
            .await
            .expect("the other tenant's reads commit");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let closed = database_now(&mut conn).await;
        capture.take();
        let cancelled = queue
            .deactivate_pull_request(&mut conn, key, closed, PullRequestEnd::Closed)
            .instrument(span())
            .await
            .expect("the pull request closes");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        assert!(cancelled.is_empty(), "nothing unfinished is left to cancel");
        let due = queue.current_pull_request_executions(&mut conn).await;
        assert_eq!(due.expect("the due reviews read"), []);
        let baseline = queue.pull_request_baseline(&mut conn, second[0]).await;
        assert!(
            matches!(baseline, Ok(PullRequestBaseline::Previous { .. })),
            "an ended review is still compared with"
        );
    }
    assert!(
        writes.iter().all(|statements| *statements == writes[0]),
        "a generation is admitted in the same statements at any size: {writes:?}"
    );
}
