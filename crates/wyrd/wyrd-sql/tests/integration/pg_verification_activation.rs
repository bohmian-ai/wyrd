//! How background work enters a queue that selects progress: a scheduled
//! occurrence and a reserved pull request execution each select their
//! acknowledged input in the transaction that makes them runnable.

use chrono::{DateTime, Duration, Utc};
use tracing::Instrument as _;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_dev_fixtures::statements::StatementCapture;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{CardUid, ExecutionId, RepositoryId};
use wyrd_spec::verification::VerificationError;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::auth::provision_system_principal;
use wyrd_sql::queries::verification::record_machine_authentication;
use wyrd_sql::queries::verification_target::VerificationTargets;
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, EnqueueOutcome, ProgressPointer, PullRequestEnd, PullRequestTarget,
    ScheduleOutcome, ScheduleSkip, VerifierExecutionQueue,
};

use super::pg_verifier_executions::{
    SCHEDULE_CLAIM_DELAY, actor, bind, cursor, custom_drift, database_now, declare_service, pins,
    pr_key, pr_targets, register_verifier, repository_with_bindings, scheduled_candidate,
    set_cursor,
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
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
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
        candidate.input = Some(input(n));
        candidates.push(candidate);
    }
    let [first, second] = &candidates[..] else {
        panic!("two candidates");
    };
    let next = first
        .tick(ScheduleOutcome::Enqueued(first.execution_id))
        .next_run_at;

    for commits in [false, true] {
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let outcome = queue
            .accept_scheduled(&mut conn, first)
            .await
            .expect("admission answers")
            .outcome;
        assert_eq!(outcome, EnqueueOutcome::Enqueued(first.execution_id));
        if commits {
            conn.commit().await.expect("admission commits");
        } else {
            conn.rollback().await.expect("admission rolls back");
        }
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let row = held(&mut conn, first.execution_id).await;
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
    let outcome = queue
        .accept_scheduled(&mut conn, second)
        .await
        .expect("the second candidate answers")
        .outcome;
    assert_eq!(outcome, EnqueueOutcome::AlreadyEnqueued(first.execution_id));
    assert_eq!(held(&mut conn, second.execution_id).await, None);
    let claimed = queue
        .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 10)
        .await
        .expect("claim runs");
    let [claimed] = &claimed[..] else {
        panic!("one execution runs: {claimed:?}");
    };
    let progress = claimed.progress.expect("a claim carries its selection");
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

/// An input acknowledged for a reserved execution is selected once, and only
/// while the reservation still waits: one refused, closed or superseded
/// before then stays ended, selects nothing and never runs. A refusal in turn
/// ends only what still waits. Every member keeps its generation's
/// observation instant as its admission instant.
///
/// # Panics
/// Panics when an ended member is revived, an activated one is refused, or an
/// admission instant differs.
#[tokio::test]
async fn an_ended_reservation_never_selects_a_late_input() {
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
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
            .select_pull_request_inputs(&mut conn, &late)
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
        .select_pull_request_inputs(&mut conn, &late)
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

/// Activating and refusing a generation's members each cost one statement
/// whether it has one or fifty, and answer every one.
///
/// # Panics
/// Panics when a statement count grows or a member is missed.
#[tokio::test]
async fn activating_a_generation_costs_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    for count in [1_usize, 50] {
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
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
            .select_pull_request_inputs(&mut conn, &inputs)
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

/// The targets of a generation's members are read in one statement, one or
/// fifty of them, in the order asked, each what a read of it alone returns; a
/// pair whose Verifier does not exist is refused in its own place. In a tenant
/// of twenty thousand Cards every Card is found by its key.
///
/// # Panics
/// Panics when the statement count grows, a target is missed, misplaced or
/// differs, or the read sorts or scans the Cards.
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
        let verifier = register_verifier(&mut conn, &actor, &name, custom_drift()).await;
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
    sqlx::query("ANALYZE wyrd.cards")
        .execute(&pool)
        .await
        .expect("Cards are analyzed");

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
        assert!(statements[0].1.contains("wyrd.verification_target"));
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
        let (verifiers, subjects): (Vec<_>, Vec<_>) = asked
            .iter()
            .map(|(verifier, subject)| (verifier.as_uuid(), subject.as_uuid()))
            .unzip();
        let explain = format!("EXPLAIN {sql}");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain))
            .bind(tenant.as_uuid())
            .bind(verifiers)
            .bind(subjects)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("the plan reads");
        let plan = plan.join("\n");
        assert!(
            plan.contains("Function Scan on verification_target"),
            "{plan}"
        );
        assert!(
            !plan.contains("Sort") && !plan.contains("Seq Scan"),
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
