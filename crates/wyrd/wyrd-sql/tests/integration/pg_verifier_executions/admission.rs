//! Admission of acknowledged candidates against the state they were prepared
//! from, on the installed schema and on the prospective retirement schema.

use super::*;

/// Acknowledged admission moves source state only in its own transaction and
/// only from the state its candidate was prepared from. Preparing writes
/// nothing, so the same occurrence yields two candidates; a rolled-back
/// admission leaves the occurrence due; two concurrent admissions accept one
/// execution and advance the cursor once; a replay after the cursor was edited
/// answers the accepted execution and leaves the edit, and once that
/// execution's row is gone it stays unresolved and admits nothing. A group candidate
/// consumes its pending row only while that row holds the candidate's
/// generation, so newer activity on the row, or a row consumed and recreated
/// since, stays pending; same-content candidates accept one execution.
///
/// # Panics
/// Panics when preparation writes, a rollback or replay moves source state,
/// contenders accept twice, or a stale generation consumes a pending row.
async fn admission_moves_only_the_state_it_was_prepared_from(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut setup = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    provision_system_principal(&mut setup, Attribution::unresolved())
        .await
        .expect("the tenant SYSTEM principal provisions");
    let (owner, principal) = declare_service(&mut setup, &actor, "svc").await;
    let verifier = register_verifier(&mut setup, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut setup, &owner, &verifier, Vec::new()).await;
    record_machine_authentication(&mut setup, principal, &owner)
        .await
        .expect("owner activates");
    let due = database_now(&mut setup).await - SCHEDULE_CLAIM_DELAY;
    set_cursor(&mut setup, binding, Some(due)).await;
    setup.commit().await.expect("setup commits");

    let mut conn = fixture.tenant_conn().await.expect("scheduler opens");
    let first = scheduled_candidate(&queue, &mut conn, principal).await;
    conn.rollback().await.expect("scheduler rolls back");
    let mut conn = fixture.tenant_conn().await.expect("scheduler opens");
    let second = scheduled_candidate(&queue, &mut conn, principal).await;
    conn.rollback().await.expect("scheduler rolls back");
    assert_ne!(first.job.execution_id, second.job.execution_id);
    assert_eq!(first.window, second.window, "both prepare one occurrence");
    let next = first
        .tick(ScheduleOutcome::Enqueued(first.job.execution_id))
        .next_run_at;

    let mut conn = fixture.tenant_conn().await.expect("writer opens");
    assert_eq!(
        admit(&queue, &mut conn, &first).await,
        EnqueueOutcome::Enqueued(first.job.execution_id)
    );
    conn.rollback().await.expect("writer rolls back");
    let mut conn = fixture.tenant_conn().await.expect("reader opens");
    assert_eq!(
        execution_count(&mut conn).await,
        0,
        "rollback admits nothing"
    );
    assert_eq!(
        cursor(&mut conn, binding).await,
        Some(due),
        "the cursor stays due"
    );
    assert_eq!(
        latest(&queue, &mut conn, binding).await,
        None,
        "the binding names nothing it did not admit"
    );
    drop(conn);

    let mut earlier = fixture.tenant_conn().await.expect("earlier writer opens");
    let mut later = fixture.tenant_conn().await.expect("later writer opens");
    let mut probe = fixture.tenant_conn().await.expect("probe opens");
    assert_eq!(
        admit(&queue, &mut earlier, &first).await,
        EnqueueOutcome::Enqueued(first.job.execution_id)
    );
    let later_accept = async {
        let outcome = admit(&queue, &mut later, &second).await;
        later.commit().await.expect("later commits");
        outcome
    };
    tokio::pin!(later_accept);
    let raced = tokio::select! {
        outcome = &mut later_accept => Some(outcome),
        () = await_blocked_backend(&mut probe) => None,
    };
    assert_eq!(raced, None, "the later contender waits for the earlier one");
    earlier.commit().await.expect("earlier commits");
    assert_eq!(
        later_accept.await,
        EnqueueOutcome::AlreadyEnqueued(first.job.execution_id),
        "the later contender answers the accepted execution"
    );
    drop(probe);
    let mut conn = fixture.tenant_conn().await.expect("reader opens");
    assert_eq!(execution_count(&mut conn).await, 1);
    assert_eq!(
        cursor(&mut conn, binding).await,
        next,
        "the cursor moved once"
    );

    let edited = database_now(&mut conn).await + Duration::hours(1);
    set_cursor(&mut conn, binding, Some(edited)).await;
    assert_eq!(
        admit(&queue, &mut conn, &second).await,
        EnqueueOutcome::AlreadyEnqueued(first.job.execution_id)
    );
    assert_eq!(
        cursor(&mut conn, binding).await,
        Some(edited),
        "a replay leaves an edited cursor"
    );
    assert_eq!(
        latest(&queue, &mut conn, binding).await,
        Some(first.job.execution_id)
    );
    conn.commit().await.expect("replay commits");

    let superuser = fixture.superuser_pool().expect("superuser pool");
    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(first.job.execution_id.as_uuid())
        .execute(&superuser)
        .await
        .expect("the execution is removed");
    assert_eq!(removed.rows_affected(), 1);
    let mut conn = fixture.tenant_conn().await.expect("writer opens");
    for replayed in [&first, &second] {
        assert_eq!(
            admit(&queue, &mut conn, replayed).await,
            EnqueueOutcome::Unresolved,
            "a missing row is no leave to admit again"
        );
    }
    assert_eq!(execution_count(&mut conn).await, 0);
    assert_eq!(cursor(&mut conn, binding).await, Some(edited));
    conn.commit().await.expect("replay commits");

    let mut conn = fixture.tenant_conn().await.expect("groups open");
    let (group_binding, activity) = group_end(&mut conn, &actor, &owner, &[]).await;
    let authority = background(&mut conn, principal).await;
    conn.commit().await.expect("group setup commits");
    let activity = [activity];
    let record = async |conn: &mut TenantConn<'_>| {
        queue
            .record_group_activity(conn, &activity)
            .await
            .expect("activity records");
    };
    let claim = async |conn: &mut TenantConn<'_>| {
        sqlx::query(
            "UPDATE wyrd.verification_group_pending
                SET due_at = statement_timestamp() - INTERVAL '1 second'
              WHERE binding_id = $1",
        )
        .bind(group_binding.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("row expires");
        queue
            .claim_due_group(conn, &[])
            .await
            .expect("claim")
            .expect("an expired group is due")
    };
    let prepare = async |conn: &mut TenantConn<'_>, snapshot: &PinnedGroup, generation| match queue
        .prepare_group(conn, group_binding, snapshot, &authority, Some(generation))
        .await
        .expect("group prepares")
    {
        Prepared::Candidate(mut admission) => {
            admission.job.input = Some(acknowledged());
            admission
        }
        other => panic!("expected a group candidate, got {other:?}"),
    };
    let snapshot = |n: usize| {
        let executions: Vec<_> = (0..n).map(|_| (ExecutionId::new_v7(), None)).collect();
        pinned(group_binding, "order-1", &executions)
    };

    let mut conn = fixture.tenant_conn().await.expect("poller opens");
    record(&mut conn).await;
    let due = claim(&mut conn).await;
    let updated = prepare(&mut conn, &snapshot(1), due.generation).await;
    conn.commit().await.expect("poller commits");
    let mut conn = fixture.tenant_conn().await.expect("writer opens");
    admit_group(&queue, &mut conn, &updated).await;
    conn.rollback().await.expect("writer rolls back");
    let mut conn = fixture.tenant_conn().await.expect("writer opens");
    assert_eq!(latest(&queue, &mut conn, group_binding).await, None);
    assert_eq!(pending_groups(&mut conn, group_binding).await, 1);
    record(&mut conn).await;
    assert_eq!(
        admit_group(&queue, &mut conn, &updated).await,
        EnqueueOutcome::Enqueued(updated.job.execution_id)
    );
    assert_eq!(
        pending_groups(&mut conn, group_binding).await,
        1,
        "newer activity on the row stays pending"
    );

    let due = claim(&mut conn).await;
    let recreated = prepare(&mut conn, &snapshot(2), due.generation).await;
    queue
        .consume_group(&mut conn, &due)
        .await
        .expect("row consumed");
    record(&mut conn).await;
    assert_eq!(
        admit_group(&queue, &mut conn, &recreated).await,
        EnqueueOutcome::Enqueued(recreated.job.execution_id)
    );
    assert_eq!(
        pending_groups(&mut conn, group_binding).await,
        1,
        "a recreated row stays pending"
    );

    let due = claim(&mut conn).await;
    let current = snapshot(3);
    let winner = prepare(&mut conn, &current, due.generation).await;
    let loser = prepare(&mut conn, &current, due.generation).await;
    assert_eq!(
        admit_group(&queue, &mut conn, &winner).await,
        EnqueueOutcome::Enqueued(winner.job.execution_id)
    );
    assert_eq!(
        pending_groups(&mut conn, group_binding).await,
        0,
        "the current generation is consumed"
    );
    assert_eq!(
        admit_group(&queue, &mut conn, &loser).await,
        EnqueueOutcome::AlreadyEnqueued(winner.job.execution_id),
        "same content accepts once"
    );
    conn.commit().await.expect("groups commit");
}

/// [`admission_moves_only_the_state_it_was_prepared_from`] on the installed schema.
///
/// # Panics
/// As [`admission_moves_only_the_state_it_was_prepared_from`].
#[tokio::test]
async fn acknowledged_admission_preserves_scheduling_state() {
    admission_moves_only_the_state_it_was_prepared_from(
        PgFixture::start().await.expect("fixture starts"),
    )
    .await;
}

/// [`admission_moves_only_the_state_it_was_prepared_from`] on the retirement schema.
///
/// # Panics
/// As [`admission_moves_only_the_state_it_was_prepared_from`].
#[tokio::test]
async fn acknowledged_admission_preserves_scheduling_state_after_retirement() {
    admission_moves_only_the_state_it_was_prepared_from(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("fixture starts"),
    )
    .await;
}

/// Occurrences that were already decided are answered in order by one read,
/// however many there are: the live execution of exactly that window, nothing
/// for a window without one, and a refusal for a binding that does not exist.
/// An occurrence whose admission would not move its binding is not prepared.
/// The binding's own read names its latest execution in one statement and
/// never reads the queue.
///
/// # Panics
/// Panics when an answer is wrong or a statement count grows with the batch.
#[tokio::test]
async fn decided_occurrences_are_answered_in_one_read_after_retirement() {
    let capture = StatementCapture::installed(&["verification.schedule.prior", "measured"]);
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, Vec::new()).await;
    let mut live = Vec::new();
    for _ in 0..25 {
        live.push(scheduled(&queue, &mut conn, binding).await);
    }
    let authority = background(&mut conn, principal).await;
    let end = window().end;
    let unmoving = queue.prepare_scheduled(&mut conn, binding, window(), &authority, end, end);
    assert!(
        matches!(unmoving.await, Err(sqlx::Error::InvalidArgument(_))),
        "an admission that would leave its occurrence due is not prepared"
    );
    let prepared = queue
        .prepare_scheduled(
            &mut conn,
            binding,
            window(),
            &authority,
            window().end,
            window().end + Duration::days(1),
        )
        .await
        .expect("occurrence prepares")
        .expect("the binding is ready");
    let mut replayed: Vec<_> = (0..50)
        .map(|day| {
            let mut admission = prepared.clone();
            admission.window.start += Duration::days(day);
            admission.window.end += Duration::days(day);
            admission
        })
        .collect();
    replayed[49].binding_id = BindingId::new_v7();
    let mut answers: Vec<_> = live
        .iter()
        .map(|id| EnqueueOutcome::AlreadyEnqueued(*id))
        .collect();
    answers.resize(49, EnqueueOutcome::Unresolved);
    answers.push(EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound));

    let _ = capture.take();
    for count in [1, 50] {
        let batch: Vec<_> = replayed[..count].iter().collect();
        let admitted = queue.accept_scheduled(&mut conn, &batch).await;
        assert_eq!(admitted.expect("replays answer").outcome, answers[..count]);
        let statements = capture.take();
        assert_eq!(statements.len(), 1, "{count} replays: {statements:?}");
        assert!(statements[0].1.contains("wyrd.verification_queue"));
    }
    assert_eq!(execution_count(&mut conn).await, 25);

    // Naming the latest is one read of the binding after one execution or 50.
    let other = register_verifier(&mut conn, &actor, "other", custom_drift()).await;
    let single = bind(&mut conn, &owner, &other, Vec::new()).await;
    let one = scheduled(&queue, &mut conn, single).await;
    while live.len() < 50 {
        live.push(scheduled(&queue, &mut conn, binding).await);
    }
    for (binding, last) in [(single, one), (binding, live[49])] {
        let _ = capture.take();
        let named = latest(&queue, &mut conn, binding)
            .instrument(tracing::info_span!("measured"))
            .await;
        assert_eq!(named, Some(last));
        let statements = capture.take();
        let naming = |name: &str| {
            let named = statements.iter().filter(|(_, sql)| sql.contains(name));
            named.count()
        };
        assert_eq!(naming("last_execution_id"), 1, "{statements:?}");
        assert_eq!(naming("verification_queue"), 0, "{statements:?}");
    }
}

/// A selection stays recognized once its published job is removed. One and
/// fifty are each found in one read of the group's own mapping, naming exactly
/// the executions they were admitted as; preparing or admitting one again
/// queues nothing, keeps newer activity pending and leaves the binding's
/// latest execution alone. Changed content is admitted, once of two equal
/// candidates in a batch. Admitting and repeating each make one lookup and cost
/// the same statements at either size.
///
/// # Panics
/// Panics when a selection is admitted twice, answered with another
/// execution, consumes newer activity or moves the binding, or a statement
/// count grows with the batch.
#[tokio::test]
async fn a_selection_is_recognized_after_its_job_is_removed() {
    let capture = StatementCapture::installed(&["measured", "verification.group.holders"]);
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let (binding, activity) = group_end(&mut conn, &actor, &owner, &[]).await;
    let authority = background(&mut conn, principal).await;
    let prepare = async |conn: &mut TenantConn<'_>, snapshot: &PinnedGroup| {
        let prepared = queue.prepare_group(conn, binding, snapshot, &authority, None);
        prepared.await.expect("group prepares")
    };
    let candidate = async |conn: &mut TenantConn<'_>, snapshot: &PinnedGroup| {
        let Prepared::Candidate(mut admission) = prepare(conn, snapshot).await else {
            panic!("a new selection is a candidate");
        };
        admission.job.input = Some(acknowledged());
        admission
    };

    let measured = || {
        let statements = capture.take();
        let lookups = statements
            .iter()
            .filter(|(span, _)| span == "verification.group.holders");
        assert_eq!(lookups.count(), 1, "one lookup: {statements:?}");
        statements.len()
    };

    let mut admissions = Vec::new();
    let mut snapshots = Vec::new();
    for _ in 0..51 {
        let snapshot = pinned(binding, "order-1", &[(ExecutionId::new_v7(), None)]);
        admissions.push(candidate(&mut conn, &snapshot).await);
        snapshots.push(snapshot);
    }
    let offered: Vec<_> = admissions.iter().collect();
    let mut costs = Vec::new();
    for batch in [&offered[..1], &offered[1..]] {
        capture.take();
        let admitted = queue
            .accept_grouped(&mut conn, batch)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("selections admit");
        costs.push(measured());
        let expected: Vec<_> = batch
            .iter()
            .map(|a| EnqueueOutcome::Enqueued(a.job.execution_id))
            .collect();
        assert_eq!(admitted.outcome, expected);
    }
    assert_eq!(costs[0], costs[1], "one selection costs what fifty do");
    let last = latest(&queue, &mut conn, binding).await;
    assert!(offered.iter().any(|a| Some(a.job.execution_id) == last));

    sqlx::query("DELETE FROM wyrd.verification_queue")
        .execute(&mut **conn.transaction())
        .await
        .expect("the jobs are removed");
    queue
        .record_group_activity(&mut conn, &[activity])
        .await
        .expect("newer activity records");

    capture.take();
    assert_eq!(
        prepare(&mut conn, &snapshots[7]).await,
        Prepared::Existing(admissions[7].job.execution_id)
    );
    let statements = capture.take();
    assert_eq!(statements.len(), 1, "one lookup: {statements:?}");
    assert!(!statements[0].1.contains("verification_queue"));
    let mut costs = Vec::new();
    for batch in [&offered[..1], &offered[1..]] {
        capture.take();
        let repeated = queue
            .accept_grouped(&mut conn, batch)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("repeats answer");
        costs.push(measured());
        let expected: Vec<_> = batch
            .iter()
            .map(|a| EnqueueOutcome::AlreadyEnqueued(a.job.execution_id))
            .collect();
        assert_eq!(repeated.outcome, expected);
    }
    assert_eq!(costs[0], costs[1], "one repeat costs what fifty do");
    assert_eq!(execution_count(&mut conn).await, 0);
    assert_eq!(pending_groups(&mut conn, binding).await, 1);
    assert_eq!(latest(&queue, &mut conn, binding).await, last);

    let changed = pinned(binding, "order-1", &[(ExecutionId::new_v7(), None)]);
    let first = candidate(&mut conn, &changed).await;
    let second = candidate(&mut conn, &changed).await;
    let admitted = queue.accept_grouped(&mut conn, &[&first, &second]).await;
    let execution = first.job.execution_id;
    assert_eq!(
        admitted.expect("changed content admits").outcome,
        [
            EnqueueOutcome::Enqueued(execution),
            EnqueueOutcome::AlreadyEnqueued(execution)
        ]
    );
    assert_eq!(latest(&queue, &mut conn, binding).await, Some(execution));
}
