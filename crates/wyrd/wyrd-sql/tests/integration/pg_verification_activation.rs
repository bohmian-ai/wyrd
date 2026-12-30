//! How background work enters a queue that selects progress: a scheduled
//! occurrence and a reserved pull request execution each select their
//! acknowledged input in the transaction that makes them runnable.

use chrono::{DateTime, Duration, Utc};
use tracing::Instrument as _;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_dev_fixtures::statements::StatementCapture;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{CardUid, ExecutionId, RepositoryId, VerificationResultId};
use wyrd_spec::verification::{VerificationError, VerificationVerdict};
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::provision_system_principal;
use wyrd_sql::queries::verification::record_machine_authentication;
use wyrd_sql::queries::verification_target::VerificationTargets;
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, Completion, EnqueueOutcome, ProgressPointer, PublishedLifecycle,
    PullRequestEnd, PullRequestTarget, ScheduleOutcome, ScheduleSkip, Settlement,
    VerifierExecutionQueue,
};

use super::pg_verifier_executions::{
    DRIFT_COUNTS, SCHEDULE_CLAIM_DELAY, actor, admit, bind, cursor, custom_drift, database_now,
    declare_service, latest, pins, pr_key, pr_targets, psi_drift, register_verifier,
    repository_with_bindings, retired, scheduled_candidate, set_cursor,
};

/// An acknowledged input whose digest is `n` repeated, admitted long before
/// any test runs, so a row that took the queue's own clock would differ.
///
/// # Panics
/// Panics when the fixed instant is invalid.
fn input(n: u8) -> AcknowledgedInput {
    AcknowledgedInput {
        digest: [n; 32],
        admission_at: DateTime::from_timestamp(1_790_000_000, 0).expect("a valid instant"),
    }
}

/// A queue row's status, error code, selected revision and digest, and
/// admission instant.
type Held = (
    String,
    Option<String>,
    Option<i64>,
    Option<Vec<u8>>,
    DateTime<Utc>,
);

/// What the queue holds of `execution`, if anything.
///
/// # Panics
/// Panics when the read fails.
async fn held(conn: &mut TenantConn<'_>, execution: ExecutionId) -> Option<Held> {
    sqlx::query_as(
        "SELECT status, error->>'code', accepted_revision, accepted_digest, admission_at
           FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await
    .expect("the queue row reads")
}

/// A scheduled occurrence is queued with its acknowledged input selected and
/// its schedule moved on, or neither. A second candidate of the same
/// occurrence, prepared before that commit, answers the first and replaces
/// nothing. Skipping an occurrence moves the schedule only from the value it
/// was prepared from.
///
/// # Panics
/// Panics when a rollback moves the schedule, the second candidate changes
/// the first, or a stale skip moves an edited schedule.
#[tokio::test]
async fn a_scheduled_occurrence_selects_its_input_once() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    provision_system_principal(&mut conn, Attribution::unresolved())
        .await
        .expect("the SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("the owner activates");
    let due = database_now(&mut conn).await - SCHEDULE_CLAIM_DELAY;
    set_cursor(&mut conn, binding, Some(due)).await;
    conn.commit().await.expect("setup commits");
    let mut candidates = Vec::new();
    for n in [1, 2] {
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let mut candidate = scheduled_candidate(&queue, &mut conn, principal).await;
        conn.rollback().await.expect("preparation writes nothing");
        candidate.job.input = Some(input(n));
        candidates.push(candidate);
    }
    let [first, second] = &candidates[..] else {
        panic!("two candidates");
    };
    let next = first
        .tick(ScheduleOutcome::Enqueued(first.job.execution_id))
        .next_run_at;

    for commits in [false, true] {
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let outcome = admit(&queue, &mut conn, first).await;
        assert_eq!(outcome, EnqueueOutcome::Enqueued(first.job.execution_id));
        if commits {
            conn.commit().await.expect("admission commits");
        } else {
            conn.rollback().await.expect("admission rolls back");
        }
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let row = held(&mut conn, first.job.execution_id).await;
        let selected = commits.then(|| {
            let AcknowledgedInput {
                digest,
                admission_at,
            } = input(1);
            let status = "pending".to_owned();
            (status, None, Some(0), Some(digest.to_vec()), admission_at)
        });
        assert_eq!(row, selected, "committed: {commits}");
        let at = cursor(&mut conn, binding).await;
        assert_eq!(at, if commits { next } else { Some(due) });
    }

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let outcome = admit(&queue, &mut conn, second).await;
    assert_eq!(
        outcome,
        EnqueueOutcome::AlreadyEnqueued(first.job.execution_id)
    );
    assert_eq!(held(&mut conn, second.job.execution_id).await, None);
    let claimed = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
        .await
        .expect("claim runs");
    let [claimed] = &claimed[..] else {
        panic!("one execution runs: {claimed:?}");
    };
    let progress = claimed.progress;
    assert_eq!(
        progress.selected,
        ProgressPointer {
            revision: 0,
            digest: input(1).digest
        },
        "the second candidate's input is never selected"
    );

    for (at, moved) in [(due + Duration::hours(1), false), (due, true)] {
        set_cursor(&mut conn, binding, Some(at)).await;
        let tick = queue
            .skip_scheduled(&mut conn, second, ScheduleSkip::InputTooLarge)
            .await
            .expect("the occurrence is skipped");
        assert_eq!(
            tick.outcome,
            ScheduleOutcome::Skipped(ScheduleSkip::InputTooLarge)
        );
        let after = cursor(&mut conn, binding).await;
        assert_eq!(after, if moved { next } else { Some(at) });
    }
}

/// Settling again after a lost reply is one disposition, whether the first
/// settlement was batched or alone and whichever way it is repeated: the
/// dispatches keep their identities and the lifecycle its version.
///
/// # Panics
/// Panics when a repeat is refused, dispatches again, or is a new version.
#[tokio::test]
async fn a_repeated_completion_keeps_its_dispatches_and_version() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    provision_system_principal(&mut conn, Attribution::unresolved())
        .await
        .expect("the SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let reactions = vec!["sha256:pager", "sha256:operator"];
    let binding = bind(&mut conn, &owner, &verifier, reactions).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("the owner activates");
    let due = database_now(&mut conn).await - SCHEDULE_CLAIM_DELAY;
    for n in [1, 2] {
        let at = due - Duration::seconds(i64::from(n));
        set_cursor(&mut conn, binding, Some(at)).await;
        let mut candidate = scheduled_candidate(&queue, &mut conn, principal).await;
        candidate.job.input = Some(input(n));
        let outcome = admit(&queue, &mut conn, &candidate).await;
        assert_eq!(
            outcome,
            EnqueueOutcome::Enqueued(candidate.job.execution_id)
        );
    }
    let claimed = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
        .await
        .expect("claim runs");
    assert_eq!(claimed.len(), 2);

    for (claimed, batched) in claimed.iter().zip([false, true]) {
        let completion = Completion {
            lease: claimed.lease,
            result_id: VerificationResultId::new_v7(),
            verdict: VerificationVerdict::Failed,
            summary: "drift detected".into(),
            drift: Some(DRIFT_COUNTS),
            pr_source_extracted: false,
        };
        let mut seen: Vec<(Vec<uuid::Uuid>, i64)> = Vec::new();
        for (batched, settlement) in [
            (batched, Settlement::Applied),
            (false, Settlement::Replayed),
            (true, Settlement::Replayed),
        ] {
            let settled = if batched {
                let batch = std::slice::from_ref(&completion);
                let settled = queue.complete_many(&mut conn, batch).await;
                settled.expect("the batch answers")[0]
            } else {
                let settled = queue.complete(&mut conn, &completion).await;
                settled.expect("the completion answers")
            };
            assert_eq!(settled, settlement);
            let row = sqlx::query_as(
                "SELECT ARRAY(SELECT dispatch_id FROM wyrd.operator_dispatches d
                               WHERE d.execution_id = q.execution_id ORDER BY dispatch_id),
                        lifecycle_version
                   FROM wyrd.verification_queue q WHERE execution_id = $1",
            )
            .bind(claimed.lease.execution_id.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("the disposition reads");
            seen.push(row);
        }
        assert_eq!(seen[0].0.len(), 2, "each reaction dispatches: {seen:?}");
        assert!(seen.iter().all(|row| *row == seen[0]), "{seen:?}");
    }
}

/// A binding names the execution it admitted last, across midnight, whichever
/// ends or is published first. A server whose clock lags mints a lower
/// identity for a later admission, so the lower one is admitted later here:
/// database time decides, identity only between admissions at one instant, and
/// neither completion nor publication ever does.
///
/// # Panics
/// Panics when the binding names any other execution at any step.
async fn a_binding_names_its_last_admission(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let superuser = fixture.superuser_pool().expect("superuser pool");
    sqlx::raw_sql(
        "CREATE SCHEMA frozen;
         CREATE FUNCTION frozen.statement_timestamp() RETURNS timestamptz LANGUAGE sql STABLE
             AS $$ SELECT current_setting('frozen.at')::timestamptz $$;
         GRANT USAGE ON SCHEMA frozen TO PUBLIC;",
    )
    .execute(&superuser)
    .await
    .expect("the frozen clock installs");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("the owner activates");
    let due = database_now(&mut conn).await - SCHEDULE_CLAIM_DELAY;
    let midnight = due.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    let mut ids: Vec<_> = (0..4).map(|_| ExecutionId::new_v7()).collect();
    ids.sort_by_key(ExecutionId::as_uuid);
    for (n, (id, second, named)) in [(3, -1, 3), (0, 1, 0), (2, 1, 2), (1, 1, 2)]
        .into_iter()
        .enumerate()
    {
        let n = u8::try_from(n).expect("a small count");
        let at = due - Duration::seconds(i64::from(n));
        set_cursor(&mut conn, binding, Some(at)).await;
        let mut candidate = scheduled_candidate(&queue, &mut conn, principal).await;
        candidate.job.input = Some(input(n));
        candidate.job.execution_id = ids[id];
        sqlx::query(
            "SELECT set_config('frozen.at', $1, true),
                    set_config('search_path', 'frozen, pg_catalog', true)",
        )
        .bind((midnight + Duration::seconds(second)).to_rfc3339())
        .execute(&mut **conn.transaction())
        .await
        .expect("the clock freezes");
        let outcome = admit(&queue, &mut conn, &candidate).await;
        assert_eq!(outcome, EnqueueOutcome::Enqueued(ids[id]));
        sqlx::query("SET LOCAL search_path TO DEFAULT")
            .execute(&mut **conn.transaction())
            .await
            .expect("the clock runs again");
        assert_eq!(
            latest(&queue, &mut conn, binding).await,
            Some(ids[named]),
            "admission {n}"
        );
    }

    let claimed = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
        .await
        .expect("claim runs");
    assert_eq!(claimed.len(), ids.len());
    for execution in [ids[2], ids[0], ids[3], ids[1]] {
        let claimed = claimed
            .iter()
            .find(|claimed| claimed.lease.execution_id == execution)
            .expect("it was claimed");
        let completion = Completion {
            lease: claimed.lease,
            result_id: VerificationResultId::new_v7(),
            verdict: VerificationVerdict::Passed,
            summary: "no drift".into(),
            drift: Some(DRIFT_COUNTS),
            pr_source_extracted: false,
        };
        let settled = queue.complete(&mut conn, &completion).await;
        assert_eq!(settled.expect("it settles"), Settlement::Applied);
        assert_eq!(latest(&queue, &mut conn, binding).await, Some(ids[2]));
        let page = queue.pending_publications(&mut conn, None, 10).await;
        let page = page.expect("what is unpublished reads").rows;
        let published: Vec<_> = page
            .iter()
            .filter(|pending| pending.execution_id == execution)
            .map(|pending| PublishedLifecycle {
                execution_id: pending.execution_id,
                version: pending.version,
            })
            .collect();
        let cleared = queue.clear_publications(&mut conn, &published).await;
        assert_eq!(cleared.expect("it is published"), [true]);
        assert_eq!(latest(&queue, &mut conn, binding).await, Some(ids[2]));
    }
}

/// [`a_binding_names_its_last_admission`] on the installed schema.
///
/// # Panics
/// As [`a_binding_names_its_last_admission`].
#[tokio::test]
async fn a_binding_names_what_it_admitted_last_whatever_ends_last() {
    a_binding_names_its_last_admission(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`a_binding_names_its_last_admission`] on the retirement schema.
///
/// # Panics
/// As [`a_binding_names_its_last_admission`].
#[tokio::test]
async fn a_binding_names_what_it_admitted_last_whatever_ends_last_after_retirement() {
    a_binding_names_its_last_admission(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("fixture starts"),
    )
    .await;
}

/// An input acknowledged for a reserved execution is selected once, and only
/// while the reservation still waits: one refused, closed or superseded
/// before then stays ended, selects nothing and never runs. A refusal in turn
/// ends only what still waits. Every member keeps its generation's
/// observation instant as its admission instant.
///
/// # Panics
/// Panics when an ended member is revived, an activated one is refused, or an
/// admission instant differs.
async fn ended_reservations_stay_ended(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 2).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let repository = RepositoryId::new("42").expect("valid repository id");
    let refusal = VerificationError {
        code: "refused".to_owned(),
        message: "it can never run".to_owned(),
    };

    let (first, first_at) = reserved(&queue, &mut conn, "a", &targets).await;
    let ended = queue
        .refuse_reserved_pull_requests(&mut conn, &[(first[0], refusal.clone())])
        .await
        .expect("the refusal settles");
    assert_eq!(ended, first[..1]);
    let late = [(first[0], input(1)), (first[1], input(2))];
    for activated in [&first[1..], &[]] {
        let selected = queue
            .activate_pull_requests(&mut conn, &late)
            .await
            .expect("activation runs");
        assert_eq!(selected, activated, "only what waits, and once");
    }
    let ended = queue
        .refuse_reserved_pull_requests(&mut conn, &[(first[1], refusal)])
        .await
        .expect("the refusal runs");
    assert!(ended.is_empty(), "activated work is not refused");
    let status = |status: &str| status.to_owned();
    assert_eq!(
        held(&mut conn, first[0]).await,
        Some((
            status("errored"),
            Some(status("refused")),
            None,
            None,
            first_at
        ))
    );
    assert_eq!(
        held(&mut conn, first[1]).await,
        Some((
            status("pending"),
            None,
            Some(0),
            Some(input(2).digest.to_vec()),
            first_at
        ))
    );

    let (second, _) = reserved(&queue, &mut conn, "c", &targets).await;
    let (third, third_at) = reserved(&queue, &mut conn, "d", &targets).await;
    let closed_at = database_now(&mut conn).await;
    queue
        .deactivate_pull_request(
            &mut conn,
            pr_key(&repository),
            closed_at,
            PullRequestEnd::Closed,
        )
        .await
        .expect("the pull request closes");
    let late: Vec<_> = second
        .iter()
        .chain(&third)
        .map(|execution| (*execution, input(3)))
        .collect();
    let selected = queue
        .activate_pull_requests(&mut conn, &late)
        .await
        .expect("activation runs");
    assert!(selected.is_empty(), "ended work is revived: {selected:?}");
    for (members, code) in [
        (&second, "pull_request_superseded"),
        (&third, "pull_request_closed"),
    ] {
        for member in members {
            let row = held(&mut conn, *member).await.expect("a queue row");
            assert_eq!(
                (row.0.as_str(), row.1.as_deref(), row.2, row.3),
                ("cancelled", Some(code), None, None)
            );
        }
    }
    let row = held(&mut conn, third[0]).await.expect("a queue row");
    assert_eq!(row.4, third_at);
    let runs = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
        .await
        .expect("claim runs");
    assert!(runs.is_empty(), "nothing that ended runs: {runs:?}");
}

/// [`ended_reservations_stay_ended`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn an_ended_reservation_never_selects_a_late_input() {
    ended_reservations_stay_ended(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`ended_reservations_stay_ended`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn an_ended_reservation_never_selects_a_late_input_after_retirement() {
    ended_reservations_stay_ended(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Activating and refusing a generation's members each cost one statement
/// whether it has one or fifty, and answer every one.
///
/// # Panics
/// Panics when a statement count grows or a member is missed.
#[tokio::test]
async fn activating_a_generation_costs_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    for count in [1_usize, 50] {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let actor = actor(fixture.data_tenant_id());
        let queue = VerifierExecutionQueue::default();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (_, bindings) = repository_with_bindings(&mut conn, &actor, count).await;
        let targets = pr_targets(&mut conn, actor.id, &bindings).await;
        let (mut members, _) = reserved(&queue, &mut conn, "a", &targets).await;
        members.sort();
        let inputs: Vec<_> = members.iter().map(|member| (*member, input(1))).collect();
        capture.take();
        let mut selected = queue
            .activate_pull_requests(&mut conn, &inputs)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("activation runs");
        let select_statements = capture.take_touching(&["verification_queue"]).len();
        selected.sort();
        assert_eq!(selected, members);

        let (mut members, _) = reserved(&queue, &mut conn, "c", &targets).await;
        members.sort();
        let error = VerificationError {
            code: "refused".to_owned(),
            message: "it can never run".to_owned(),
        };
        let refusals: Vec<_> = members
            .iter()
            .map(|member| (*member, error.clone()))
            .collect();
        capture.take();
        let mut refused = queue
            .refuse_reserved_pull_requests(&mut conn, &refusals)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the refusal runs");
        let refuse_statements = capture.take_touching(&["verification_queue"]).len();
        refused.sort();
        assert_eq!(refused, members);
        assert_eq!((select_statements, refuse_statements), (1, 1), "{count}");
    }
}

/// Store the fitted baseline of `verifier`'s one drift check as `state`.
///
/// # Panics
/// Panics when the row does not insert.
async fn baseline(conn: &mut TenantConn<'_>, verifier: &CardUid, data: &CardUid, state: &str) {
    sqlx::query(
        "INSERT INTO wyrd.drift_baselines
                (data_tenant_id, verifier_uid, data_card_uid, requirement_id, state, fitted,
                 max_attempts, next_attempt_at, created_at, updated_at)
         VALUES (wyrd.current_tenant(), $1, $2, 'latency_drift', $3,
                 CASE WHEN $3 = 'ready' THEN '{}'::jsonb END, 1,
                 CASE WHEN $3 = 'pending' THEN statement_timestamp() END,
                 statement_timestamp(), statement_timestamp())",
    )
    .bind(verifier.as_uuid())
    .bind(data.as_uuid())
    .bind(state)
    .execute(&mut **conn.transaction())
    .await
    .expect("the baseline inserts");
}

/// Targets read together are what each reads alone, whatever keeps a Verifier
/// or its subject from running, on a connection that never bound a tenant.
/// Another tenant reads none of them, and a connection bound to one tenant is
/// refused for another.
///
/// # Panics
/// Panics when a state reads differently together, a Card crosses tenants or
/// the other binding is accepted.
#[tokio::test]
async fn targets_read_together_agree_with_each_alone() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    provision_system_principal(&mut conn, Attribution::unresolved())
        .await
        .expect("the SYSTEM principal provisions");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let mut step = psi_drift();
    step["requirements"][0]["check"]["method"] = "Spc".into();
    let step = serde_json::json!({ "steps": [step] });
    let mut pairs = Vec::new();
    for (name, spec, fitted, status, expected) in [
        ("custom", custom_drift(), None, "active", "ready"),
        ("old", custom_drift(), None, "deprecated", "ready"),
        (
            "gone",
            custom_drift(),
            None,
            "deleted",
            "verifier_unavailable",
        ),
        (
            "pending",
            custom_drift(),
            None,
            "pending",
            "verifier_unavailable",
        ),
        (
            "failed",
            custom_drift(),
            None,
            "failed",
            "verifier_unavailable",
        ),
        (
            "expired",
            custom_drift(),
            None,
            "expired",
            "verifier_unavailable",
        ),
        ("retired", retired(), None, "active", "verifier_unavailable"),
        ("fitted", psi_drift(), Some("ready"), "active", "ready"),
        (
            "fitting",
            psi_drift(),
            Some("pending"),
            "active",
            "baseline_not_ready",
        ),
        (
            "unfitted",
            psi_drift(),
            None,
            "active",
            "baseline_not_ready",
        ),
        ("step", step.clone(), None, "active", "baseline_not_ready"),
        ("fitted-step", step, Some("ready"), "active", "ready"),
    ] {
        let verifier = register_verifier(&mut conn, &actor, name, spec).await;
        if let Some(state) = fitted {
            baseline(&mut conn, &verifier, &owner, state).await;
        }
        sqlx::query("UPDATE wyrd.cards SET status = $2 WHERE card_uid = $1")
            .bind(verifier.as_uuid())
            .bind(status)
            .execute(&mut **conn.transaction())
            .await
            .expect("the status changes");
        pairs.push((verifier, owner.clone(), expected));
    }
    conn.commit().await.expect("setup commits");
    let absent = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a Card UID");
    let ready = pairs[0].0.clone();
    pairs.extend([
        (ready.clone(), ready.clone(), "ready"),
        (ready, absent.clone(), "ready"),
        (owner.clone(), owner, "verifier_unavailable"),
        (absent.clone(), absent, "verifier_unavailable"),
    ]);
    let asked: Vec<_> = pairs
        .iter()
        .map(|(verifier, subject, _)| (verifier.clone(), subject.clone()))
        .collect();

    let mut plain = fixture.wyrd_postgres().conn().await.expect("a connection");
    let together = VerificationTargets::new(&mut plain, tenant)
        .read_many(&asked)
        .await
        .expect("the targets read");
    assert_eq!(together.len(), pairs.len());
    for ((verifier, subject, expected), target) in pairs.iter().zip(&together) {
        assert_eq!(target.readiness, expected.parse().expect("a readiness"));
        let alone = VerificationTargets::new(&mut plain, tenant)
            .read(verifier, subject)
            .await
            .expect("one target reads");
        assert_eq!(format!("{target:?}"), format!("{alone:?}"));
    }

    let other = fixture
        .seed_additional_tenant(&format!("targets-{}", uuid::Uuid::now_v7()))
        .await
        .expect("second tenant seeds");
    let foreign = VerificationTargets::new(&mut plain, other)
        .read_many(&asked)
        .await
        .expect("another tenant reads");
    assert!(
        foreign
            .iter()
            .all(|target| target.verifier.is_none() && target.subject.is_none()),
        "a Card crossed tenants"
    );
    let mut bound = fixture.tenant_conn().await.expect("tenant connection");
    let refused = VerificationTargets::new(bound.transaction(), other)
        .read_many(&asked)
        .await;
    assert!(refused.is_err(), "another tenant's binding is accepted");
}

/// The targets of a generation's members are read in one statement, one or
/// fifty of them, in the order asked, each what a read of it alone returns; a
/// pair whose Verifier does not exist is refused in its own place. In a tenant
/// of twenty thousand Cards and baselines the Cards are read by key in one scan, and the
/// fitted baselines in another, however many are asked.
///
/// # Panics
/// Panics when the statement or scan count grows, a target is missed,
/// misplaced or differs, or the read sorts, scans the Cards or hides a lookup
/// in a function.
#[tokio::test]
async fn a_generations_targets_read_in_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    provision_system_principal(&mut conn, Attribution::unresolved())
        .await
        .expect("the SYSTEM principal provisions");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let mut pairs = Vec::new();
    for index in 0..50 {
        let name = format!("target-{index}");
        let verifier = register_verifier(&mut conn, &actor, &name, psi_drift()).await;
        baseline(&mut conn, &verifier, &owner, "ready").await;
        pairs.push((verifier, owner.clone()));
    }
    conn.commit().await.expect("setup commits");
    let pool = fixture.superuser_pool().expect("superuser pool opens");
    let columns: String = sqlx::query_scalar(
        "SELECT string_agg(quote_ident(column_name), ', ') FROM information_schema.columns
          WHERE table_schema = 'wyrd' AND table_name = 'cards' AND is_generated = 'NEVER'",
    )
    .fetch_one(&pool)
    .await
    .expect("the Card columns read");
    let selected = format!("seeded.{}", columns.replace(", ", ", seeded."));
    let seeded = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO wyrd.cards ({columns})
         SELECT {selected}
           FROM wyrd.cards c, generate_series(1, 20000) n
          CROSS JOIN LATERAL jsonb_populate_record(c, jsonb_build_object(
                    'card_uid', gen_random_uuid(), 'name', 'seeded-' || n)) seeded
          WHERE c.card_uid = $1"
    )))
    .bind(owner.as_uuid())
    .execute(&pool)
    .await
    .expect("Cards seed");
    assert_eq!(seeded.rows_affected(), 20_000);
    let fitted = sqlx::query(
        "INSERT INTO wyrd.drift_baselines
                (data_tenant_id, verifier_uid, data_card_uid, requirement_id, state, fitted,
                 max_attempts, created_at, updated_at)
         SELECT data_tenant_id, card_uid, $1, 'latency_drift', 'ready', '{}', 1,
                statement_timestamp(), statement_timestamp()
           FROM wyrd.cards WHERE name LIKE 'seeded-%'",
    )
    .bind(owner.as_uuid())
    .execute(&pool)
    .await
    .expect("baselines seed");
    assert_eq!(fitted.rows_affected(), 20_000);
    sqlx::query("ANALYZE wyrd.cards, wyrd.drift_baselines")
        .execute(&pool)
        .await
        .expect("the tables are analyzed");

    let uid = |target: &Option<wyrd_sql::CardRow>| target.as_ref().map(|row| row.card_uid);
    for count in [1_usize, 50] {
        let mut asked = pairs[..count].to_vec();
        let absent = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a Card UID");
        asked.insert(count / 2, (absent, owner.clone()));
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        capture.take();
        let targets = VerificationTargets::new(conn.transaction(), tenant)
            .read_many(&asked)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the targets read");
        let statements = capture.take();
        let scans: (i64, i64) = sqlx::query_as(
            "SELECT seq_scan, idx_scan FROM pg_stat_xact_user_tables
              WHERE schemaname = 'wyrd' AND relname = 'cards'",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the transaction's scans read");
        assert_eq!(scans.0, 0, "{count}: the Cards were scanned");
        assert!(scans.1 > 0, "{count}: the scans of the read are counted");
        assert_eq!(statements.len(), 1, "{count}: {statements:?}");
        assert_eq!(targets.len(), asked.len());
        for (place, ((verifier, subject), target)) in asked.iter().zip(&targets).enumerate() {
            let known = place != count / 2;
            assert_eq!(target.refusal().is_none(), known, "{count}: {place}");
            let found = known.then(|| verifier.as_uuid());
            assert_eq!(uid(&target.verifier), found, "{count}: {place}");
            assert_eq!(uid(&target.subject), Some(subject.as_uuid()));
            let alone = VerificationTargets::new(conn.transaction(), tenant)
                .read(verifier, subject)
                .await
                .expect("one target reads");
            assert_eq!(format!("{target:?}"), format!("{alone:?}"), "{place}");
        }
        let (_, sql) = &statements[0];
        let uids: Vec<_> = asked
            .iter()
            .flat_map(|(verifier, subject)| [verifier.as_uuid(), subject.as_uuid()])
            .collect();
        let explain = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {sql}");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
            .bind(tenant.as_uuid())
            .bind(uids)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("the plan reads");
        for (table, key) in [
            ("cards c", "card_uid"),
            ("drift_baselines b", "verifier_uid"),
        ] {
            let scans: Vec<_> = plan
                .iter()
                .filter(|line| line.contains(&format!(" on {table} ")))
                .collect();
            let [scan] = scans[..] else {
                panic!("{count}: one scan of {table}: {plan:#?}");
            };
            assert!(scan.contains("loops=1)"), "{count}: {plan:#?}");
            assert!(!scan.contains("Seq Scan"), "{count}: {plan:#?}");
            assert!(
                plan.iter().any(|line| {
                    line.contains("Index Cond:") && line.contains(&format!("({key} = ANY"))
                }),
                "{count}: {plan:#?}"
            );
        }
        let plan = plan.join("\n");
        assert!(
            !plan.contains("Sort") && !plan.contains("verification_target"),
            "{plan}"
        );
    }
}

/// Reserve the test pull request's generation at `head` for `targets`, and
/// return its members in binding order and when it was observed.
///
/// # Panics
/// Panics when it cannot be reserved for every target.
async fn reserved(
    queue: &VerifierExecutionQueue,
    conn: &mut TenantConn<'_>,
    head: &str,
    targets: &[PullRequestTarget],
) -> (Vec<ExecutionId>, DateTime<Utc>) {
    let observed = database_now(conn).await;
    let (members, _) = queue
        .reserve_pull_request(conn, &pins(head), observed, targets)
        .await
        .expect("the generation reserves")
        .outcome;
    assert_eq!(members.len(), targets.len());
    (members, observed)
}
