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

        let limit = u32::try_from(count).expect("small");
        let due = queue
            .current_pull_request_executions(&mut conn, None, limit)
            .instrument(span())
            .await
            .expect("the due reviews read");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        let mut current = second.clone();
        current.sort_unstable();
        assert_eq!(
            due.iter().map(|due| due.execution_id).collect::<Vec<_>>(),
            current,
            "only the current generation is delivered"
        );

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

        let tenants = queue.tenants_with_pull_requests(fixture.operator_pool(), None, 64);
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
        let due = queue
            .current_pull_request_executions(&mut conn, None, limit)
            .await;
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

/// Recovery walks the executions due for delivery a page at a time: the oldest
/// generation first, each execution once, however the pages cut a generation,
/// and nothing after the last. A superseded generation is never listed.
///
/// # Panics
/// Panics when a page repeats, misses or reorders an execution.
#[tokio::test]
async fn reviews_due_for_delivery_are_walked_in_pages() {
    for fixture in [
        PgFixture::start().await.expect("fixture starts"),
        retirement().await,
    ] {
        let actor = actor(fixture.data_tenant_id());
        let queue = VerifierExecutionQueue::default();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (_, bindings) = repository_with_bindings(&mut conn, &actor, 3).await;
        let targets = pr_targets(&mut conn, actor.id, &bindings).await;
        let mut expected = Vec::new();
        for (number, head) in [(9, "a"), (8, "a"), (7, "a"), (7, "c")] {
            let observed = database_now(&mut conn).await;
            let mut pins = pins(head);
            pins.source.number = number;
            let (mut reserved, superseded) = queue
                .reserve_pull_request(&mut conn, &pins, observed, &targets)
                .await
                .expect("the generation reserves")
                .outcome;
            let replaced: Vec<_> = superseded.iter().map(|ended| ended.execution_id).collect();
            expected.retain(|execution| !replaced.contains(execution));
            reserved.sort_unstable();
            expected.extend(reserved);
        }
        assert_eq!(expected.len(), 9);

        for limit in [1, 2, 9] {
            let (mut walked, mut last) = (Vec::new(), None);
            loop {
                let page = queue
                    .current_pull_request_executions(&mut conn, last, limit)
                    .await
                    .expect("a page reads");
                assert!(page.len() <= limit as usize, "{page:?}");
                let Some(end) = page.last() else { break };
                last = Some(*end);
                walked.extend(page.iter().map(|due| due.execution_id));
            }
            assert_eq!(walked, expected, "{limit}");
        }
    }
}

/// Recovery walks the tenants holding a current review a page at a time, each
/// once in key order and each page in one statement, whether one tenant holds
/// reviews or fifty. A workspace being deleted, and a tenant whose every
/// review ended, are passed over without ending the walk.
///
/// # Panics
/// Panics when a page repeats, misses or reorders a tenant, or its statement
/// count grows.
#[tokio::test]
async fn tenants_due_for_delivery_are_walked_in_pages() {
    const TABLES: [&str; 1] = ["verification_pr_members"];
    let capture = StatementCapture::installed(&["measured"]);
    for count in [1_usize, 50] {
        let fixture = retirement().await;
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut tenants = Vec::new();
        for index in 0..count + 2 {
            let slug = format!("reviewed-{index}");
            tenants.push(fixture.seed_additional_tenant(&slug).await.expect("seeds"));
        }
        tenants.sort_unstable();
        let (deleted, ended) = (tenants.remove(0), tenants.remove(count / 2));
        let held: Vec<_> = tenants.iter().map(DataTenantId::as_uuid).collect();
        sqlx::query(
            "INSERT INTO wyrd.verification_pr_members (
                 data_tenant_id, execution_id, binding_id, observed_at, deactivated_at, card_uid,
                 sub_principal_id, act_principal_id, review)
             SELECT tenant, gen_random_uuid(), gen_random_uuid(), now(),
                    CASE WHEN tenant = $2 THEN now() END, tenant, tenant, tenant,
                    jsonb_build_object(
                        'host', 'github.com', 'repository_id', '42', 'number', g,
                        'generation', gen_random_uuid(),
                        'verifier', jsonb_build_object('name', 'review', 'uid', gen_random_uuid()))
               FROM unnest($1 || $2 || $3) AS tenant, generate_series(1, 2) AS g",
        )
        .bind(&held)
        .bind(ended.as_uuid())
        .bind(deleted.as_uuid())
        .execute(&superuser)
        .await
        .expect("members seed");
        sqlx::query(
            "INSERT INTO platform.workspace_deletions (
                 data_tenant_id, revision, origin, state, requested_by, requested_at)
             VALUES ($1, 1, 'operator_approval', 'pending', $1, now())",
        )
        .bind(deleted.as_uuid())
        .execute(&superuser)
        .await
        .expect("the deletion seeds");

        let queue = VerifierExecutionQueue::default();
        let operator = fixture.operator_pool();
        for limit in [u32::try_from(count).expect("small"), 1] {
            let (mut walked, mut last) = (Vec::new(), None);
            loop {
                capture.take();
                let page = queue
                    .tenants_with_pull_requests(operator, last, limit)
                    .instrument(tracing::info_span!("measured"))
                    .await
                    .expect("a page reads");
                assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
                assert!(page.len() <= limit as usize, "{page:?}");
                let Some(end) = page.last() else { break };
                last = Some(*end);
                walked.extend(page);
            }
            assert_eq!(walked, tenants, "{limit} of {count}");
        }
    }
}

/// Evidence published for a commit subscribes the bindings the selected policy
/// owns and every unfinished review member of that commit, although the policy
/// no longer binds what the member runs, and wakes exactly the parked members
/// of the Verifiers that accepted it. A review of another commit, an ended
/// review and another tenant's are neither subscribed nor woken. Each costs one
/// statement whether one member is parked or fifty.
///
/// # Panics
/// Panics when a subscriber or a woken execution differs, or a statement count
/// grows.
#[tokio::test]
async fn evidence_reaches_the_members_of_its_commit_in_one_statement_at_any_size() {
    const TABLES: [&str; 1] = ["verification_pr_members"];
    let capture = StatementCapture::installed(&["measured"]);
    let span = || tracing::info_span!("measured");
    let repository = RepositoryId::new("42").expect("valid repository id");
    let head = "a".repeat(40);
    let commit = ("github.com", &repository, head.as_str());
    for count in [1_usize, 50] {
        let fixture = retirement().await;
        let other = fixture
            .seed_additional_tenant("evidence-members-other")
            .await
            .expect("second tenant seeds");
        let actor = actor(fixture.data_tenant_id());
        let queue = VerifierExecutionQueue::default();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        // The members keep the first policy's bindings; the selected policy
        // binds one Verifier none of them runs.
        let (_, bindings) = repository_with_bindings(&mut conn, &actor, count).await;
        let targets = pr_targets(&mut conn, actor.id, &bindings).await;
        let selected = insert_card(&mut conn, &actor, &service_card("acme-selected")).await;
        let verifier = register_verifier(&mut conn, &actor, "selected", custom_drift()).await;
        project_bindings(
            &mut conn,
            &selected,
            &CardKind::Repository,
            &[NewBinding {
                subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                card_uid: selected.clone(),
                verifier_card_uid: verifier.clone(),
                trigger_digest: "sha256:pull-request".to_owned(),
                reactions: Vec::new(),
                activation: BindingActivation::PullRequest,
            }],
        )
        .await
        .expect("the selected binding projects");

        // Pull request 7 waits at the commit, 8 waits at another, and 9
        // closed at the commit.
        let mut waiting = Vec::new();
        for (number, head) in [(7, "a"), (8, "c"), (9, "a")] {
            let observed = database_now(&mut conn).await;
            let mut pins = pins(head);
            pins.source.number = number;
            let (reserved, _) = queue
                .reserve_pull_request(&mut conn, &pins, observed, &targets)
                .await
                .expect("the generation reserves")
                .outcome;
            queue
                .activate_pull_requests(&mut conn, &handoff(&reserved))
                .await
                .expect("the generation activates");
            waiting.push(reserved);
        }
        let closed = PullRequestKey {
            number: 9,
            ..pr_key(&repository)
        };
        let now = database_now(&mut conn).await;
        let cancelled = queue
            .deactivate_pull_request(&mut conn, closed, now, PullRequestEnd::Closed)
            .await
            .expect("the pull request closes");
        assert_eq!(cancelled.len(), count);
        sqlx::query(
            "UPDATE wyrd.verification_queue SET next_attempt_at = now() + INTERVAL '1 hour'
              WHERE status = 'pending'",
        )
        .execute(&mut **conn.transaction())
        .await
        .expect("the consumers park");

        let mut admitted = BTreeSet::new();
        for execution in &waiting[0] {
            let stored = status(&queue, &mut conn, *execution).await;
            admitted.insert((stored.verifier_card_uid, stored.card_uid));
        }
        assert_eq!(admitted.len(), count);
        let chosen = BTreeSet::from([(verifier.clone(), selected.clone())]);
        assert!(admitted.is_disjoint(&chosen));

        for (policy, expected) in [
            (Some(&selected), &admitted | &chosen),
            (None, admitted.clone()),
        ] {
            capture.take();
            let subscribers = queue
                .evidence_subscribers(&mut conn, policy, commit)
                .instrument(span())
                .await
                .expect("the subscribers read");
            assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
            assert_eq!(subscribers, expected, "{count}");
        }

        // Another Verifier's acceptance wakes nothing.
        let woken = queue
            .wake_evidence_consumers(&mut conn, commit, &[verifier])
            .await;
        assert_eq!(woken.expect("the wake runs"), []);
        let accepted: Vec<_> = admitted.iter().map(|(ran, _)| ran.clone()).collect();
        capture.take();
        let mut woken = queue
            .wake_evidence_consumers(&mut conn, commit, &accepted)
            .instrument(span())
            .await
            .expect("the wake runs");
        assert_eq!(capture.take_touching(&TABLES).len(), 1, "{count}");
        woken.sort_unstable();
        let mut parked = waiting[0].clone();
        parked.sort_unstable();
        assert_eq!(woken, parked, "exactly the commit's parked members");
        let claimed = queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 200)
            .await
            .expect("claim runs");
        let mut claimed: Vec<_> = claimed.iter().map(|due| due.lease.execution_id).collect();
        claimed.sort_unstable();
        assert_eq!(
            claimed, parked,
            "every woken member is due, and nothing else"
        );

        conn.commit().await.expect("the reviews commit");
        let mut foreign = fixture
            .tenant_conn_for(other)
            .await
            .expect("another tenant connects");
        let subscribers = queue.evidence_subscribers(&mut foreign, None, commit).await;
        assert_eq!(
            subscribers.expect("its own subscribers read"),
            BTreeSet::new(),
            "another tenant sees none of the unfinished members"
        );
        foreign
            .commit()
            .await
            .expect("the other tenant's read ends");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        for execution in &parked {
            queue
                .cancel(&mut conn, *execution)
                .await
                .expect("cancel applies");
        }
        let subscribers = queue.evidence_subscribers(&mut conn, None, commit).await;
        assert_eq!(
            subscribers.expect("the subscribers read"),
            BTreeSet::new(),
            "a settled member no longer subscribes"
        );
    }
}
