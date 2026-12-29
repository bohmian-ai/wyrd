//! Fenced completion and the dispatches it creates, on the installed schema
//! and on the prospective retirement schema.

use super::*;
use sqlx::types::Json;

/// A failed binding execution creates one pending dispatch per distinct frozen
/// reaction, exactly once across settlement retries; passed binding executions and
/// failed direct executions create none. The status projection lists dispatch
/// delivery state and never exposes a verdict.
///
/// # Panics
/// Panics when dispatch fan-out differs or the status projection carries a
/// verdict.
async fn dispatches_each_distinct_operator_once(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let (pager, inline) = ("sha256:pager", "sha256:operator");
    let binding = bind(&mut conn, &owner, &verifier, vec![pager, inline, pager]).await;
    let direct = submission(authority(&actor), request(&verifier, &owner), None);

    let mut settled = Vec::new();
    for (bound, verdict) in [
        (true, VerificationVerdict::Failed),
        (true, VerificationVerdict::Passed),
        (true, VerificationVerdict::Inconclusive),
        (false, VerificationVerdict::Failed),
    ] {
        let execution = if bound {
            scheduled(&queue, &mut conn, binding).await
        } else {
            submitted(&queue, &mut conn, &direct).await
        };
        let claimed = claim(&queue, &mut conn).await;
        assert_eq!(claimed.lease.execution_id, execution);
        conn.commit().await.expect("the claim commits");
        conn = fixture.tenant_conn().await.expect("tenant connection");
        let completion = Completion {
            lease: claimed.lease,
            result_id: VerificationResultId::new_v7(),
            verdict,
            summary: "drift detected".into(),
            drift: Some(DRIFT_COUNTS),
            pr_source_extracted: false,
        };
        let expected = if bound && verdict == VerificationVerdict::Failed {
            2
        } else {
            0
        };
        // The first completion is lost with its transaction, the second
        // commits, and the third repeats it as after a lost reply.
        let mut created = Vec::new();
        for (settlement, commits) in [
            (Settlement::Applied, false),
            (Settlement::Applied, true),
            (Settlement::Replayed, true),
        ] {
            let mut attempt = fixture.tenant_conn().await.expect("tenant connection");
            assert_eq!(
                queue
                    .complete(&mut attempt, &completion)
                    .await
                    .expect("completion answers"),
                settlement
            );
            if commits {
                attempt.commit().await.expect("completion commits");
            } else {
                attempt.rollback().await.expect("completion rolls back");
            }
            let dispatches: Vec<Uuid> = sqlx::query_scalar(
                "SELECT dispatch_id FROM wyrd.operator_dispatches
                  WHERE execution_id = $1 ORDER BY dispatch_id",
            )
            .bind(execution.as_uuid())
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("dispatches read");
            created.push(dispatches);
        }
        assert!(
            created[0].is_empty(),
            "a rolled-back verdict dispatches nothing"
        );
        assert_eq!(created[1].len(), expected);
        assert_eq!(created[2], created[1], "a replay keeps each dispatch");
        settled.push(execution);
    }

    let failed = queue
        .execution_status(&mut conn, settled[0])
        .await
        .expect("status reads")
        .expect("execution exists");
    let mut operators: Vec<_> = failed
        .state
        .dispatches
        .iter()
        .map(|dispatch| dispatch.operator.clone())
        .collect();
    operators.sort_by_key(|operator| format!("{operator:?}"));
    let mut expected = [pager, inline].map(|digest| FrozenTarget::Digest(digest.to_owned()));
    expected.sort_by_key(|operator| format!("{operator:?}"));
    assert_eq!(operators, expected);
    assert!(failed.state.dispatches.iter().all(|dispatch| {
        dispatch.status == OperatorDispatchStatus::Pending && dispatch.error.is_none()
    }));
    let wire = serde_json::to_value(&failed.state).expect("status serializes");
    assert!(
        wire.get("verdict").is_none(),
        "execution status never carries a verdict"
    );
    for execution in &settled[1..] {
        let status = queue
            .execution_status(&mut conn, *execution)
            .await
            .expect("status reads")
            .expect("execution exists");
        assert_eq!(status.state.status, VerificationExecutionStatus::Completed);
        assert!(status.state.dispatches.is_empty());
    }
    let dispatches: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.operator_dispatches")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("dispatches count");
    assert_eq!(dispatches, 2);
}

/// [`dispatches_each_distinct_operator_once`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn failed_binding_runs_dispatch_each_distinct_operator_once() {
    dispatches_each_distinct_operator_once(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`dispatches_each_distinct_operator_once`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn failed_binding_runs_dispatch_each_distinct_operator_once_after_retirement() {
    dispatches_each_distinct_operator_once(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// One batch completes many executions with exactly the effects of
/// completing each alone: a failed binding run dispatches each of its
/// Operators once, a passed submission dispatches nothing, and a completion
/// whose lease no longer holds is stale, changes nothing and holds back no
/// other, not even one of the same execution. After the reply is lost, a
/// repeat answers which completions are replays and which is new, and
/// dispatches nothing again. Of several results for one live lease the first
/// wins, only it has effects, and the same batch sent again while the first is
/// still uncommitted waits for it and wins nothing.
///
/// # Panics
/// Panics when a settlement, status, stored result, or dispatch differs.
async fn batch_completes_like_complete(fixture: PgFixture) {
    let tenant = fixture.data_tenant_id();
    let actor = actor(tenant);
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture
        .tenant_conn()
        .await
        .expect("tenant connection opens");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(
        &mut conn,
        &owner,
        &verifier,
        vec!["sha256:pager", "sha256:operator"],
    )
    .await;
    let failed = scheduled(&queue, &mut conn, binding).await;
    let failed_claim = claim(&queue, &mut conn).await;
    assert_eq!(failed_claim.lease.execution_id, failed);
    let passed = submitted(
        &queue,
        &mut conn,
        &submission(authority(&actor), request(&verifier, &owner), None),
    )
    .await;
    let passed_claim = claim(&queue, &mut conn).await;
    let held = submitted(
        &queue,
        &mut conn,
        &submission(authority(&actor), request(&verifier, &owner), None),
    )
    .await;
    let held_claim = claim(&queue, &mut conn).await;
    assert_eq!(
        (
            passed_claim.lease.execution_id,
            held_claim.lease.execution_id
        ),
        (passed, held)
    );

    let completion = |lease: ExecutionLease, verdict| Completion {
        lease,
        result_id: VerificationResultId::new_v7(),
        verdict,
        summary: "drift detected".to_owned(),
        drift: Some(DRIFT_COUNTS),
        pr_source_extracted: false,
    };
    let stale = |execution_id| {
        completion(
            ExecutionLease {
                execution_id,
                token: failed_claim.lease.token,
            },
            VerificationVerdict::Passed,
        )
    };
    let mut batch = vec![
        stale(passed),
        completion(failed_claim.lease, VerificationVerdict::Failed),
        completion(passed_claim.lease, VerificationVerdict::Passed),
        stale(held),
    ];
    assert_eq!(
        queue
            .complete_many(&mut conn, &batch)
            .await
            .expect("batch completes"),
        [
            Settlement::StaleLease,
            Settlement::Applied,
            Settlement::Applied,
            Settlement::StaleLease
        ]
    );
    for execution in [failed, passed] {
        assert_eq!(
            status(&queue, &mut conn, execution).await.state.status,
            VerificationExecutionStatus::Completed
        );
    }
    assert_eq!(
        status(&queue, &mut conn, held).await.state.status,
        VerificationExecutionStatus::Running,
        "a stale completion changes nothing"
    );
    conn.commit().await.expect("the batch commits");

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    batch[3] = completion(held_claim.lease, VerificationVerdict::Passed);
    let mut other_result = batch[2].clone();
    other_result.result_id = VerificationResultId::new_v7();
    batch.push(other_result);
    assert_eq!(
        queue
            .complete_many(&mut conn, &batch)
            .await
            .expect("batch replays"),
        [
            Settlement::StaleLease,
            Settlement::Replayed,
            Settlement::Replayed,
            Settlement::Applied,
            Settlement::StaleLease
        ]
    );
    for (completion, settlement) in batch.iter().zip([
        Settlement::StaleLease,
        Settlement::Replayed,
        Settlement::Replayed,
        Settlement::Replayed,
        Settlement::StaleLease,
    ]) {
        assert_eq!(
            queue
                .complete(&mut conn, completion)
                .await
                .expect("single completion answers"),
            settlement,
            "one completion answers as its batch does"
        );
    }

    assert_eq!(
        status(&queue, &mut conn, failed)
            .await
            .state
            .dispatches
            .len(),
        2
    );
    let dispatches: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.operator_dispatches")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("dispatches count");
    assert_eq!(
        dispatches, 2,
        "only the failed binding run dispatches, once"
    );

    let contested = scheduled(&queue, &mut conn, binding).await;
    let lease = claim(&queue, &mut conn).await.lease;
    assert_eq!(lease.execution_id, contested);
    conn.commit().await.expect("the claim commits");
    let winner = completion(lease, VerificationVerdict::Failed);
    let competing = completion(lease, VerificationVerdict::Failed);
    let batch = [winner.clone(), competing, winner.clone()];
    let mut first = fixture.tenant_conn().await.expect("tenant connection");
    let mut second = fixture.tenant_conn().await.expect("tenant connection");
    let mut probe = fixture.tenant_conn().await.expect("tenant connection");
    assert_eq!(
        queue
            .complete_many(&mut first, &batch)
            .await
            .expect("the contested batch completes"),
        [
            Settlement::Applied,
            Settlement::StaleLease,
            Settlement::Replayed
        ],
        "one lease has one winner"
    );
    let (repeated, ()) = tokio::join!(queue.complete_many(&mut second, &batch), async {
        await_blocked_backend(&mut probe).await;
        first.commit().await.expect("the winner commits");
    });
    assert_eq!(
        repeated.expect("the concurrent repeat answers"),
        [
            Settlement::Replayed,
            Settlement::StaleLease,
            Settlement::Replayed
        ],
        "a concurrent repeat wins nothing"
    );
    second.commit().await.expect("the repeat commits");
    let effects: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT q.result_id, d.failure_context -> 'result_id'
           FROM wyrd.verification_queue q JOIN wyrd.operator_dispatches d USING (execution_id)
          WHERE execution_id = $1",
    )
    .bind(contested.as_uuid())
    .fetch_all(&mut **probe.transaction())
    .await
    .expect("the contested effects read");
    let won = winner.result_id.as_uuid();
    assert_eq!(
        effects,
        [(won, json!(won)), (won, json!(won))],
        "each reaction is dispatched once, for the winner"
    );
}

/// [`batch_completes_like_complete`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn a_batch_completes_many_executions_like_complete() {
    batch_completes_like_complete(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`batch_completes_like_complete`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn a_batch_completes_many_executions_like_complete_after_retirement() {
    batch_completes_like_complete(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Batched completion records each execution's extracted source exactly as
/// single completion does, and an identical replay keeps it.
///
/// # Panics
/// Panics when a recorded fact differs.
async fn completion_records_extracted_source(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (_, bindings) = repository_with_bindings(&mut conn, &actor, 3).await;
    let targets = pr_targets(&mut conn, actor.id, &bindings).await;
    let claims = running_generation(&queue, &mut conn, "a", &targets).await;
    let batch = [
        completion(&claims[0], VerificationVerdict::Passed, true),
        completion(&claims[1], VerificationVerdict::Failed, false),
    ];
    let single = completion(&claims[2], VerificationVerdict::Passed, true);

    let settled = queue
        .complete_many(&mut conn, &batch)
        .await
        .expect("batch completes");
    assert_eq!(settled, [Settlement::Applied, Settlement::Applied]);
    assert_eq!(
        queue
            .complete(&mut conn, &single)
            .await
            .expect("single completes"),
        Settlement::Applied
    );
    let recorded = [
        source_extracted(&mut conn, claims[0].lease.execution_id).await,
        source_extracted(&mut conn, claims[1].lease.execution_id).await,
        source_extracted(&mut conn, claims[2].lease.execution_id).await,
    ];
    assert_eq!(recorded, [true, false, true]);

    let replayed = queue
        .complete_many(&mut conn, &batch)
        .await
        .expect("replay completes");
    assert_eq!(replayed, [Settlement::Replayed, Settlement::Replayed]);
    assert_eq!(
        queue
            .complete(&mut conn, &single)
            .await
            .expect("single replay completes"),
        Settlement::Replayed
    );
    let replayed = [
        source_extracted(&mut conn, claims[0].lease.execution_id).await,
        source_extracted(&mut conn, claims[1].lease.execution_id).await,
        source_extracted(&mut conn, claims[2].lease.execution_id).await,
    ];
    assert_eq!(replayed, recorded, "identical replay preserves each fact");
}

/// [`completion_records_extracted_source`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn batched_and_single_completion_record_extracted_source_alike() {
    completion_records_extracted_source(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`completion_records_extracted_source`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn batched_and_single_completion_record_extracted_source_alike_after_retirement() {
    completion_records_extracted_source(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// Acknowledged source activity schedules one pending row per matching
/// binding and group, due exactly `after` past database time — a one-year
/// `after` included, and `1d` equal to `24h` across a session time zone's
/// daylight-time change — reported overdue by its claim only more than five
/// minutes past due, and consumed by its claim; the same snapshot content
/// enqueues once whatever its status, while distinct snapshots overlap;
/// group verdicts are compared in settlement order — baseline, unchanged,
/// changed — and a replay never recompares. A batch of groups never deadlocks
/// with a renewal of the same executions, whatever order it is given in. A
/// group refused before admission is one terminal errored execution with no authority, inputs,
/// snapshot, or result, which is never claimed; the database rejects any
/// runnable status, input, window, record, or snapshot field on it.
///
/// # Panics
/// Panics when scheduling, snapshot identity, the pinned input,
/// verdict-change dispatch, or the refused shape differs.
async fn group_snapshots_react_in_settlement_order(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let source = register_verifier(&mut conn, &actor, "turn", custom_drift()).await;
    let verifier = register_verifier(&mut conn, &actor, "conversation", custom_drift()).await;
    let yearly = register_verifier(&mut conn, &actor, "yearly", custom_drift()).await;
    let daily = register_verifier(&mut conn, &actor, "daily", custom_drift()).await;
    let hourly = register_verifier(&mut conn, &actor, "hourly", custom_drift()).await;
    let slot = SlotName::new("turns").expect("valid slot name");
    let settings = GroupEndSettings {
        after: TriggerDuration::parse("1h").expect("valid duration"),
        sources: BTreeMap::from([(
            slot,
            GroupSource {
                reference: source_text(),
                subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                card_uid: owner.clone(),
                verifier_card_uid: source.clone(),
            },
        )]),
        order_by: None,
    };
    let lasting = |verifier: &CardUid, after: &str| NewBinding {
        subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
        card_uid: owner.clone(),
        verifier_card_uid: verifier.clone(),
        trigger_digest: format!("sha256:{after}"),
        reactions: Vec::new(),
        activation: BindingActivation::GroupEnd(GroupEndSettings {
            after: TriggerDuration::parse(after).expect("accepted duration"),
            ..settings.clone()
        }),
    };
    let bindings = project_bindings(
        &mut conn,
        &owner,
        &CardKind::Service,
        &[
            NewBinding {
                subject_occurrence_key: OWNER_OCCURRENCE_KEY.to_owned(),
                card_uid: owner.clone(),
                verifier_card_uid: verifier.clone(),
                trigger_digest: "sha256:trigger".to_owned(),
                reactions: vec!["sha256:operator".to_owned()],
                activation: BindingActivation::GroupEnd(settings.clone()),
            },
            lasting(&yearly, "365d"),
            lasting(&daily, "1d"),
            lasting(&hourly, "24h"),
        ],
    )
    .await
    .expect("bindings project");
    let (binding, year, day, hours) = (bindings[0], bindings[1], bindings[2], bindings[3]);
    record_machine_authentication(&mut conn, principal, &owner)
        .await
        .expect("owner activates");
    assert_eq!(
        cursor(&mut conn, binding).await,
        None,
        "group_end has no cursor"
    );

    let group = GroupId::new("order-1").expect("valid group id");
    let activity = |verifier: &CardUid| GroupActivity {
        owner_card_uid: owner.clone(),
        card_uid: owner.clone(),
        verifier_card_uid: verifier.clone(),
        group_id: group.clone(),
    };
    queue
        .record_group_activity(
            &mut conn,
            &[activity(&source), activity(&source), activity(&verifier)],
        )
        .await
        .expect("activity records");
    queue
        .record_group_activity(&mut conn, &[activity(&source)])
        .await
        .expect("repeated activity moves the row");
    let pending: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT binding_id, group_id,
                due_at BETWEEN statement_timestamp() + INTERVAL '59 minutes'
                           AND statement_timestamp() + INTERVAL '61 minutes'
           FROM wyrd.verification_group_pending WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("pending rows read");
    assert_eq!(
        pending,
        vec![(binding.as_uuid(), "order-1".to_owned(), true)],
        "one row per binding and group, due after the quiet period"
    );
    let apart: bool = sqlx::query_scalar(
        "SELECT y.due_at - h.due_at = INTERVAL '365 days' - INTERVAL '1 hour'
           FROM wyrd.verification_group_pending h, wyrd.verification_group_pending y
          WHERE h.binding_id = $1 AND y.binding_id = $2",
    )
    .bind(binding.as_uuid())
    .bind(year.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("both rows read");
    assert!(
        apart,
        "one statement schedules both, each exactly its own after"
    );
    // A session zone whose daylight time starts within the next hour, so a
    // calendar day from now lasts 23 hours: accepted `1d` still waits the
    // same 86,400 elapsed seconds as `24h`.
    sqlx::query(
        "SELECT set_config('TimeZone', format('XST0XDT,%s/%s,%s/%s', d, h + 1, d, h + 49), true)
           FROM (SELECT extract(doy FROM statement_timestamp() AT TIME ZONE 'UTC')::int - 1 AS d,
                        extract(hour FROM statement_timestamp() AT TIME ZONE 'UTC')::int AS h) t",
    )
    .execute(&mut **conn.transaction())
    .await
    .expect("session zone sets");
    let crosses: bool = sqlx::query_scalar(
        "SELECT statement_timestamp() + INTERVAL '1 day'
              = statement_timestamp() + INTERVAL '23 hours'",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("calendar day reads");
    assert!(crosses, "a calendar day in this session is 23 hours");
    queue
        .record_group_activity(&mut conn, &[activity(&source)])
        .await
        .expect("activity records across daylight time");
    let elapsed: (bool, bool) = sqlx::query_as(
        "SELECT d.due_at = c.due_at, d.due_at - h.due_at = INTERVAL '23 hours'
           FROM wyrd.verification_group_pending h, wyrd.verification_group_pending d,
                wyrd.verification_group_pending c
          WHERE h.binding_id = $1 AND d.binding_id = $2 AND c.binding_id = $3",
    )
    .bind(binding.as_uuid())
    .bind(day.as_uuid())
    .bind(hours.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("rows read");
    assert_eq!(
        elapsed,
        (true, true),
        "1d and 24h are both exactly 86,400 seconds past the activity"
    );
    sqlx::query("RESET TimeZone")
        .execute(&mut **conn.transaction())
        .await
        .expect("session zone resets");
    assert!(
        queue
            .claim_due_group(&mut conn, &[])
            .await
            .expect("claim")
            .is_none()
    );
    let expire = "UPDATE wyrd.verification_group_pending
                     SET due_at = statement_timestamp() - INTERVAL '1 second'
                   WHERE binding_id = $1";
    sqlx::query(expire)
        .bind(binding.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("row expires");
    let due = queue
        .claim_due_group(&mut conn, &[])
        .await
        .expect("claim")
        .expect("an expired group is due");
    assert_eq!(
        (
            due.binding_id,
            &due.group_id,
            &due.settings,
            due.owner,
            due.active,
            due.overdue
        ),
        (binding, &group, &settings, Some(principal), true, false)
    );
    sqlx::query(
        "UPDATE wyrd.verification_group_pending
            SET due_at = statement_timestamp() - INTERVAL '301 seconds'
          WHERE binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .expect("row ages past the incomplete-snapshot bound");
    let due = queue
        .claim_due_group(&mut conn, &[])
        .await
        .expect("claim")
        .expect("an expired group is due");
    assert!(due.overdue, "more than five minutes past due is overdue");
    queue
        .consume_group(&mut conn, &due)
        .await
        .expect("row consumed");
    assert!(
        queue
            .claim_due_group(&mut conn, &[])
            .await
            .expect("claim")
            .is_none()
    );

    let authority = background(&mut conn, principal).await;
    let (one, two) = (ExecutionId::new_v7(), ExecutionId::new_v7());
    let first = pinned(binding, "order-1", &[(one, None)]);
    let enqueue = async |conn: &mut TenantConn<'_>, pinned: &PinnedGroup| match queue
        .prepare_group(conn, binding, pinned, &authority, None)
        .await
        .expect("group prepares")
    {
        Prepared::Candidate(mut admission) => {
            admission.job.input = Some(acknowledged());
            admit_group(&queue, conn, &admission).await
        }
        Prepared::Existing(existing) => EnqueueOutcome::AlreadyEnqueued(existing),
        Prepared::Refused(refusal) => EnqueueOutcome::Refused(refusal),
    };
    let EnqueueOutcome::Enqueued(earlier) = enqueue(&mut conn, &first).await else {
        panic!("the first snapshot enqueues");
    };
    assert_eq!(
        enqueue(&mut conn, &pinned(binding, "order-1", &[(one, None)])).await,
        EnqueueOutcome::AlreadyEnqueued(earlier),
        "unchanged content is the same execution"
    );
    let result = VerificationResultId::new_v7();
    let later = pinned(binding, "order-1", &[(one, Some(result)), (two, None)]);
    assert_ne!(later.digest(), first.digest());
    assert_ne!(
        pinned(
            binding,
            "order-1",
            &[(one, Some(VerificationResultId::new_v7()))]
        )
        .digest(),
        pinned(binding, "order-1", &[(one, Some(result))]).digest(),
        "a different visible result is different content"
    );
    let EnqueueOutcome::Enqueued(overlapping) = enqueue(&mut conn, &later).await else {
        panic!("a distinct snapshot enqueues while the first is outstanding");
    };

    let claimed_earlier = claim(&queue, &mut conn).await;
    let claimed_later = claim(&queue, &mut conn).await;
    assert_eq!(claimed_earlier.lease.execution_id, earlier);
    assert_eq!(claimed_later.lease.execution_id, overlapping);
    assert_eq!(claimed_earlier.origin, ExecutionOrigin::Group);
    assert_eq!(claimed_earlier.group_id.as_ref(), Some(&group));
    assert_eq!(claimed_earlier.input, ExecutionInput::Grouped);
    let completion = |claimed: &ClaimedExecution, result_id, verdict| Completion {
        lease: claimed.lease,
        result_id,
        verdict,
        summary: "verification".into(),
        drift: None,
        pr_source_extracted: false,
    };
    let complete =
        async |conn: &mut TenantConn<'_>, claimed: &ClaimedExecution, result, verdict| {
            queue
                .complete(conn, &completion(claimed, result, verdict))
                .await
                .expect("group settles")
        };
    // The later snapshot settles first, so it is the baseline.
    let (baseline, preceding) = (
        VerificationResultId::new_v7(),
        VerificationResultId::new_v7(),
    );
    conn.commit().await.expect("the claims commit");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let mut renewal = fixture.tenant_conn().await.expect("renewal connection");
    let renew = async |renewal: &mut TenantConn<'_>, claimed: &ClaimedExecution| {
        queue
            .renew(renewal, &[claimed.lease.token], Duration::minutes(5))
            .await
            .expect("a renewal never deadlocks with a batch")
    };
    // A renewal locks the earlier execution, then the later one, while the
    // batch, given in the other order, waits for it.
    renew(&mut renewal, &claimed_earlier).await;
    let batch = [
        completion(&claimed_later, baseline, VerificationVerdict::Failed),
        completion(&claimed_earlier, preceding, VerificationVerdict::Failed),
    ];
    let (settled, ()) = tokio::join!(queue.complete_many(&mut conn, &batch), async {
        await_blocked_backend(&mut renewal).await;
        renew(&mut renewal, &claimed_later).await;
        renewal.commit().await.expect("the renewal commits");
    });
    assert_eq!(
        settled.expect("the batch settles after the renewal"),
        [Settlement::Applied, Settlement::Applied]
    );
    let third = pinned(
        binding,
        "order-1",
        &[(one, Some(result)), (two, Some(result))],
    );
    enqueue(&mut conn, &third).await;
    let changed = claim(&queue, &mut conn).await;
    let current = VerificationResultId::new_v7();
    for _ in 0..2 {
        complete(&mut conn, &changed, current, VerificationVerdict::Passed).await;
    }
    complete(
        &mut conn,
        &claimed_later,
        baseline,
        VerificationVerdict::Failed,
    )
    .await;

    for execution in [earlier, overlapping] {
        let status = queue
            .execution_status(&mut conn, execution)
            .await
            .expect("status reads")
            .expect("execution exists");
        assert!(
            status.state.dispatches.is_empty(),
            "baseline, unchanged, and replayed verdicts do not react"
        );
    }
    let status = queue
        .execution_status(&mut conn, changed.lease.execution_id)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert_eq!(status.state.group_id.as_ref(), Some(&group));
    assert_eq!(status.state.owner_card_uid.as_ref(), Some(&owner));
    assert_eq!(status.state.group, None, "the selector lives in Bifrost");
    assert_eq!(status.state.dispatches.len(), 1);
    let contexts: Vec<Value> = sqlx::query_scalar(
        "SELECT failure_context FROM wyrd.operator_dispatches WHERE execution_id = $1",
    )
    .bind(changed.lease.execution_id.as_uuid())
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("contexts read");
    let context: OperatorFailureContext =
        serde_json::from_value(contexts[0].clone()).expect("context is the closed shape");
    assert_eq!(context.result_id, current);
    assert_eq!(context.verdict, VerificationVerdict::Passed);
    let change = context.group.clone().expect("a group change context");
    assert_eq!(change.group_id, group);
    assert_eq!(change.previous_verdict, VerificationVerdict::Failed);
    assert_eq!(
        change.previous_result_id, preceding,
        "compared with the latest settled result, not the latest admitted"
    );
    assert_ne!(change.previous_result_id, baseline);
    assert_eq!(
        context.render("{{group.previous_verdict}}->{{verdict}}"),
        Ok("failed->passed".to_owned())
    );

    let refused_group = GroupId::new("refused-1").expect("valid group id");
    queue
        .record_group_activity(
            &mut conn,
            &[GroupActivity {
                group_id: refused_group.clone(),
                ..activity(&source)
            }],
        )
        .await
        .expect("activity records");
    sqlx::query(expire)
        .bind(binding.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("row expires");
    let due = queue
        .claim_due_group(&mut conn, &[])
        .await
        .expect("claim")
        .expect("the refused group is due");
    assert_eq!(due.group_id, refused_group);
    let system = authority.attribution().act_principal_id;
    let error = VerificationError {
        code: "WYRD_AUTH_401_CREDENTIAL_REVOKED".to_owned(),
        message: "the binding owner is not runtime-active".to_owned(),
    };
    let refused = queue
        .refuse_group(&mut conn, &due, principal, system, &error)
        .await
        .expect("the refusal records");
    queue
        .consume_group(&mut conn, &due)
        .await
        .expect("row consumed");
    let shape: (String, bool, bool, bool, bool, bool, i32) = sqlx::query_as(
        "SELECT status, authority IS NULL, to_jsonb(q) ->> 'group_snapshot_sha256' IS NULL,
                result_id IS NULL, settled_at IS NOT NULL,
                lease_token IS NULL AND next_attempt_at IS NULL, attempts
           FROM wyrd.verification_queue q WHERE execution_id = $1",
    )
    .bind(refused.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the refusal reads");
    assert_eq!(
        shape,
        ("errored".to_owned(), true, true, true, true, true, 0),
        "terminal, authority-free, unpinned, and unleased"
    );
    let status = queue
        .execution_status(&mut conn, refused)
        .await
        .expect("status reads")
        .expect("the refusal exists");
    assert_eq!(status.state.status, VerificationExecutionStatus::Errored);
    assert_eq!(status.state.error.as_ref(), Some(&error));
    assert_eq!(status.state.group_id.as_ref(), Some(&refused_group));
    assert_eq!(status.state.owner_card_uid.as_ref(), Some(&owner));
    assert_eq!(status.state.group, None);
    assert!(status.state.dispatches.is_empty(), "no Operator reacts");
    assert_eq!(
        status.attribution,
        Attribution::new(principal, system),
        "the owner's stored principal, recorded by SYSTEM"
    );
    assert_eq!(latest(&queue, &mut conn, binding).await, Some(refused));
    assert!(
        queue
            .claim(&mut conn, Duration::minutes(5), Duration::minutes(5), 1)
            .await
            .expect("claim runs")
            .is_empty(),
        "a refusal is never claimed"
    );
    assert!(
        queue
            .claim_due_group(&mut conn, &[])
            .await
            .expect("claim")
            .is_none(),
        "the refusal consumed its group"
    );
    // An otherwise valid refusal admits no runnable status or any input,
    // window, record, or snapshot field, malformed or not. Only the installed
    // schema keeps a snapshot on the row.
    let keeps_snapshot: bool = sqlx::query_scalar(
        "SELECT to_jsonb(q) ? 'group_snapshot_sha256' FROM wyrd.verification_queue q
          WHERE execution_id = $1",
    )
    .bind(refused.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the row's columns read");
    let snapshot = "UPDATE wyrd.verification_queue
            SET group_snapshot_sha256 = '\\x00' WHERE execution_id = $1";
    for change in [
        "UPDATE wyrd.verification_queue
            SET status = 'pending', error = NULL, settled_at = NULL,
                next_attempt_at = statement_timestamp(), accepted_revision = 0,
                accepted_digest = decode(repeat('00', 32), 'hex')
          WHERE execution_id = $1",
        "UPDATE wyrd.verification_queue
            SET window_start = statement_timestamp() - INTERVAL '1 hour',
                window_end = statement_timestamp()
          WHERE execution_id = $1",
        "UPDATE wyrd.verification_queue
            SET input_record_id = 'record', input_event_time = statement_timestamp()
          WHERE execution_id = $1",
    ]
    .into_iter()
    .chain(keeps_snapshot.then_some(snapshot))
    {
        let mut attempt = sqlx::Connection::begin(&mut **conn.transaction())
            .await
            .expect("nested transaction begins");
        let error = sqlx::query(change)
            .bind(refused.as_uuid())
            .execute(&mut *attempt)
            .await
            .expect_err("the refused shape rejects the change");
        assert!(
            error
                .to_string()
                .contains("verifier_executions_refused_shape"),
            "{change}: {error}"
        );
        attempt
            .rollback()
            .await
            .expect("nested transaction rolls back");
    }
}

/// [`group_snapshots_react_in_settlement_order`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn group_snapshots_are_idempotent_and_react_in_settlement_order() {
    group_snapshots_react_in_settlement_order(PgFixture::start().await.expect("fixture starts"))
        .await;
}

/// [`group_snapshots_react_in_settlement_order`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn group_snapshots_are_idempotent_and_react_in_settlement_order_after_retirement() {
    group_snapshots_react_in_settlement_order(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// The one baseline each of a tenant's groups holds: the execution, verdict
/// and result its next verdict is compared with.
///
/// # Panics
/// Panics when the read fails.
async fn baselines(conn: &mut TenantConn<'_>) -> Vec<(Uuid, String, Uuid)> {
    sqlx::query_as(
        "SELECT execution_id, baseline_verdict, baseline_result_id
           FROM wyrd.verification_group_selections WHERE baseline_verdict IS NOT NULL",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("baselines read")
}

/// Every group change dispatched, by its execution's position in
/// `executions` and its Operator: the preceding result and verdict it froze,
/// and its dispatch ID.
///
/// # Panics
/// Panics when the read fails or another execution dispatched.
async fn changes(
    conn: &mut TenantConn<'_>,
    executions: &[ClaimedExecution],
) -> Vec<(usize, String, Uuid, String, Uuid)> {
    let rows: Vec<(Uuid, String, Uuid, String, Uuid)> = sqlx::query_as(
        "SELECT execution_id, operator_digest,
                (failure_context -> 'group' ->> 'previous_result_id')::uuid,
                failure_context -> 'group' ->> 'previous_verdict', dispatch_id
           FROM wyrd.operator_dispatches",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .expect("dispatches read");
    let mut changes: Vec<_> = rows
        .into_iter()
        .map(|(execution, operator, result, verdict, dispatch)| {
            let position = executions
                .iter()
                .position(|claimed| claimed.lease.execution_id.as_uuid() == execution)
                .expect("a known execution dispatched");
            (position, operator, result, verdict, dispatch)
        })
        .collect();
    changes.sort();
    changes
}

/// A group's next verdict is compared with the one that settled last, in batch
/// order, even when their stored settlement times are equal or that execution's
/// job was removed since. The first and an unchanged verdict dispatch nothing;
/// each change, to and from `inconclusive`, dispatches once per Operator with
/// the result and verdict it replaced, and keeps its dispatch ID. Only a new
/// winner moves the baseline or dispatches: a rolled back completion, a replay
/// and a stale attempt, alone or beside a winner, change neither.
///
/// # Panics
/// Panics when a verdict is compared with another baseline, a group holds
/// other than one, or anything but a new winner has an effect.
#[tokio::test]
async fn a_group_verdict_is_compared_after_its_baselines_job_is_removed() {
    use VerificationVerdict::{Failed, Inconclusive, Passed};

    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("fixture starts");
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let operators = ["sha256:operator", "sha256:pager"];
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, principal) = declare_service(&mut conn, &actor, "svc").await;
    let (binding, _) = group_end(&mut conn, &actor, &owner, &operators).await;
    let authority = background(&mut conn, principal).await;
    let mut claims = Vec::new();
    for _ in 0..6 {
        let snapshot = pinned(binding, "order-1", &[(ExecutionId::new_v7(), None)]);
        let prepared = queue.prepare_group(&mut conn, binding, &snapshot, &authority, None);
        let Prepared::Candidate(mut admission) = prepared.await.expect("group prepares") else {
            panic!("a new selection is a candidate");
        };
        admission.job.input = Some(acknowledged());
        admit_group(&queue, &mut conn, &admission).await;
        claims.push(claim(&queue, &mut conn).await);
    }
    conn.commit().await.expect("the claims commit");
    let results: Vec<_> = claims
        .iter()
        .map(|_| VerificationResultId::new_v7())
        .collect();
    let completion = |at: usize, verdict| Completion {
        lease: claims[at].lease,
        result_id: results[at],
        verdict,
        summary: "verification".into(),
        drift: None,
        pr_source_extracted: false,
    };
    let baseline = |at: usize, verdict: &str| {
        let execution = claims[at].lease.execution_id.as_uuid();
        vec![(execution, verdict.to_owned(), results[at].as_uuid())]
    };
    let compared = |found: &[(usize, String, Uuid, String, Uuid)]| {
        let mut dispatches: Vec<_> = found.iter().map(|change| change.4).collect();
        dispatches.sort_unstable();
        dispatches.dedup();
        assert_eq!(
            dispatches.len(),
            found.len(),
            "each dispatch has its own ID"
        );
        let compared = found.iter().map(|change| {
            let (at, operator, result, verdict, _) = change.clone();
            (at, operator, result, verdict)
        });
        compared.collect::<Vec<_>>()
    };
    let expected = |sent: &[(usize, usize, &str)]| {
        let each = sent.iter().flat_map(|&(at, previous, verdict)| {
            let result = results[previous].as_uuid();
            operators.map(|operator| (at, operator.to_owned(), result, verdict.to_owned()))
        });
        each.collect::<Vec<_>>()
    };

    // Settled out of admission order: the third is the first verdict, and the
    // first, given after it, changes it.
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let batch = [completion(2, Failed), completion(0, Passed)];
    let settled = queue.complete_many(&mut conn, &batch).await;
    assert_eq!(settled.expect("settles"), [Settlement::Applied; 2]);
    sqlx::query(
        "UPDATE wyrd.verification_queue SET settled_at = statement_timestamp()
          WHERE status = 'completed'",
    )
    .execute(&mut **conn.transaction())
    .await
    .expect("both settlement times are made equal");
    assert_eq!(baselines(&mut conn).await, baseline(0, "passed"));
    let unchanged = queue.complete(&mut conn, &completion(1, Passed)).await;
    assert_eq!(unchanged.expect("settles"), Settlement::Applied);
    assert_eq!(baselines(&mut conn).await, baseline(1, "passed"));
    let first = changes(&mut conn, &claims).await;
    assert_eq!(compared(&first), expected(&[(0, 2, "failed")]));

    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE status = 'completed'")
        .execute(&mut **conn.transaction())
        .await
        .expect("the settled jobs are removed");
    assert_eq!(removed.rows_affected(), 3);
    conn.commit().await.expect("the removal commits");

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let lost = queue
        .complete(&mut conn, &completion(3, Inconclusive))
        .await;
    assert_eq!(lost.expect("settles"), Settlement::Applied);
    conn.rollback().await.expect("the completion rolls back");
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let mut stale = completion(4, Failed);
    stale.lease.token = claims[5].lease.token;
    let refused = queue.complete(&mut conn, &stale).await;
    assert_eq!(refused.expect("answers"), Settlement::StaleLease);
    assert_eq!(baselines(&mut conn).await, baseline(1, "passed"));
    assert_eq!(changes(&mut conn, &claims).await, first);

    let won = queue
        .complete(&mut conn, &completion(3, Inconclusive))
        .await;
    assert_eq!(won.expect("settles"), Settlement::Applied);
    assert_eq!(baselines(&mut conn).await, baseline(3, "inconclusive"));
    let second = changes(&mut conn, &claims).await;
    assert_eq!(
        compared(&second),
        expected(&[(0, 2, "failed"), (3, 1, "passed")])
    );
    assert!(second.starts_with(&first), "{second:?} keeps {first:?}");
    let replayed = queue
        .complete(&mut conn, &completion(3, Inconclusive))
        .await;
    assert_eq!(replayed.expect("settles"), Settlement::Replayed);
    assert_eq!(baselines(&mut conn).await, baseline(3, "inconclusive"));
    assert_eq!(changes(&mut conn, &claims).await, second);

    let batch = [completion(5, Failed), completion(3, Inconclusive), stale];
    let settled = queue.complete_many(&mut conn, &batch).await;
    assert_eq!(
        settled.expect("settles"),
        [
            Settlement::Applied,
            Settlement::Replayed,
            Settlement::StaleLease
        ]
    );
    assert_eq!(baselines(&mut conn).await, baseline(5, "failed"));
    let third = changes(&mut conn, &claims).await;
    assert_eq!(
        compared(&third),
        expected(&[(0, 2, "failed"), (3, 1, "passed"), (5, 3, "inconclusive")])
    );
    assert!(third.starts_with(&second), "{third:?} keeps {second:?}");
}

/// Dispatches are claimed under PostgreSQL-owned leases, retried within the
/// attempt budget with a database-computed delay, released without spending
/// an attempt, fenced against stale tokens, delivered independently of their
/// siblings, and failed once the budget or the deadline is spent.
///
/// # Panics
/// Panics when any transition, fence, or ceiling differs.
async fn delivery_obeys_budget_deadline_and_fencing(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let executions = VerifierExecutionQueue::default();
    let dispatches = OperatorDispatchQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let execution = failed_execution_with_two_dispatches(&executions, &mut conn, &actor).await;
    conn.commit().await.expect("settlement commits");
    assert_eq!(
        dispatches
            .due_tenants(fixture.operator_pool())
            .await
            .expect("due tenants read"),
        vec![fixture.data_tenant_id()]
    );

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let first = dispatches
        .claim(&mut conn)
        .await
        .expect("claim runs")
        .expect("a dispatch is due");
    let sibling = dispatches
        .claim(&mut conn)
        .await
        .expect("claim runs")
        .expect("the sibling is due");
    assert!(
        dispatches
            .claim(&mut conn)
            .await
            .expect("claim runs")
            .is_none()
    );
    assert_eq!(first.execution_id, execution);
    assert_eq!(first.attempt, 1);
    assert!(first.remaining <= std::time::Duration::from_mins(5));
    assert!(first.remaining > std::time::Duration::from_secs(290));
    assert_eq!(
        dispatches
            .deliver(&mut conn, sibling.lease)
            .await
            .expect("sibling delivers"),
        Settlement::Applied
    );

    let error = engine_error();
    let RetryOutcome::Scheduled(at) = dispatches
        .retry(
            &mut conn,
            first.lease,
            &error,
            std::time::Duration::from_secs(30),
        )
        .await
        .expect("retry answers")
    else {
        panic!("the first failure schedules a retry");
    };
    let written: DateTime<Utc> = sqlx::query_scalar(
        "SELECT updated_at FROM wyrd.operator_dispatches WHERE dispatch_id = $1",
    )
    .bind(first.lease.dispatch_id.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("dispatch reads");
    assert_eq!(at - written, Duration::seconds(30));
    assert_eq!(
        dispatches
            .deliver(&mut conn, first.lease)
            .await
            .expect("stale deliver answers"),
        Settlement::StaleLease,
        "a settled lease cannot deliver"
    );

    for attempt in 2..=3 {
        sqlx::query(
            "UPDATE wyrd.operator_dispatches SET next_attempt_at = statement_timestamp()
              WHERE dispatch_id = $1",
        )
        .bind(first.lease.dispatch_id.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("retry comes due");
        let again = dispatches
            .claim(&mut conn)
            .await
            .expect("claim runs")
            .expect("the retry is due");
        assert_eq!(again.lease.dispatch_id, first.lease.dispatch_id);
        assert_eq!(again.attempt, attempt);
        if attempt == 2 {
            assert_eq!(
                dispatches
                    .release(&mut conn, again.lease)
                    .await
                    .expect("release applies"),
                Settlement::Applied
            );
            let refunded = dispatches
                .claim(&mut conn)
                .await
                .expect("claim runs")
                .expect("a released dispatch is due at once");
            assert_eq!(refunded.attempt, 2, "release refunds the attempt");
            dispatches
                .retry(&mut conn, refunded.lease, &error, std::time::Duration::ZERO)
                .await
                .expect("retry answers");
        } else {
            assert_eq!(
                dispatches
                    .retry(&mut conn, again.lease, &error, std::time::Duration::ZERO)
                    .await
                    .expect("retry answers"),
                RetryOutcome::Exhausted
            );
        }
    }
    let status = executions
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    let mut statuses: Vec<_> = status.state.dispatches.iter().map(|d| d.status).collect();
    statuses.sort_by_key(|status| <&'static str>::from(*status));
    assert_eq!(
        statuses,
        vec![
            OperatorDispatchStatus::Delivered,
            OperatorDispatchStatus::Failed
        ]
    );
    assert_eq!(status.state.status, VerificationExecutionStatus::Completed);
}

/// [`delivery_obeys_budget_deadline_and_fencing`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn dispatch_delivery_obeys_budget_deadline_and_fencing() {
    delivery_obeys_budget_deadline_and_fencing(PgFixture::start().await.expect("fixture starts"))
        .await;
}

/// [`delivery_obeys_budget_deadline_and_fencing`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn dispatch_delivery_obeys_budget_deadline_and_fencing_after_retirement() {
    delivery_obeys_budget_deadline_and_fencing(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// A dispatch whose deadline has passed is failed once by the exhaustion pass,
/// which returns it for recording, and is never handed to a worker; the
/// deadline is PostgreSQL's creation time plus the bound duration.
///
/// # Panics
/// Panics when an expired dispatch is claimed or not failed.
async fn expired_deadline_fails_without_a_claim(fixture: PgFixture) {
    let actor = actor(fixture.data_tenant_id());
    let executions = VerifierExecutionQueue::default();
    let expired = OperatorDispatchQueue::new(
        3,
        std::time::Duration::ZERO,
        std::time::Duration::from_secs(45),
    );
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let execution = failed_execution_with_two_dispatches(&executions, &mut conn, &actor).await;
    let failed = expired.exhaust(&mut conn).await.expect("exhaustion runs");
    assert_eq!(
        failed
            .iter()
            .map(|dispatch| (dispatch.attempts, dispatch.reason))
            .collect::<Vec<_>>(),
        [(0, DeliveryFailureReason::DeadlineExceeded); 2]
    );
    assert!(
        expired
            .exhaust(&mut conn)
            .await
            .expect("exhaustion runs")
            .is_empty(),
        "a failed dispatch is returned once"
    );
    assert!(
        expired
            .claim(&mut conn)
            .await
            .expect("claim runs")
            .is_none()
    );
    let status = executions
        .execution_status(&mut conn, execution)
        .await
        .expect("status reads")
        .expect("execution exists");
    assert!(status.state.dispatches.iter().all(|dispatch| {
        dispatch.status == OperatorDispatchStatus::Failed
            && dispatch.error.as_ref().map(|e| e.code.as_str()) == Some("deadline_exceeded")
    }));
}

/// [`expired_deadline_fails_without_a_claim`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn expired_dispatch_deadline_fails_without_a_claim() {
    expired_deadline_fails_without_a_claim(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`expired_deadline_fails_without_a_claim`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn expired_dispatch_deadline_fails_without_a_claim_after_retirement() {
    expired_deadline_fails_without_a_claim(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}

/// What every migration left of fenced completion: whether the superseded
/// signature exists, and who may execute the current one.
///
/// # Panics
/// Panics when the function catalog cannot be read.
async fn completion_functions(fixture: &PgFixture) -> Vec<(i16, Option<String>)> {
    sqlx::query_as(
        "SELECT pronargs, proacl::text FROM pg_proc
          WHERE pronamespace = 'wyrd'::regnamespace AND proname = 'complete_verifier_executions'",
    )
    .fetch_all(&fixture.superuser_pool().expect("superuser pool"))
    .await
    .expect("functions read")
}

/// On the retirement schema a dispatch needs nothing of the execution that
/// created it: once the completed job is removed, a claim still carries the
/// owner, origin, principals and accepted authority the job froze, one
/// dispatch delivers without touching its sibling, the sibling fails at its
/// deadline still attributed to the same principals, and another tenant sees
/// neither. The retired completion signature is gone and its replacement
/// keeps the same grants.
///
/// # Panics
/// Panics when the removal is refused, a removed job strands or changes a
/// dispatch, a tenant boundary leaks, or the function's grants differ.
#[tokio::test]
async fn a_dispatch_outlives_its_removed_execution() {
    let installed = PgFixture::start().await.expect("fixture starts");
    let fixture = PgFixture::start_with_verification_retirement()
        .await
        .expect("retirement fixture starts");
    let [(4, granted)] = &completion_functions(&installed).await[..] else {
        panic!("the installed schema has one completion function");
    };
    assert_eq!(completion_functions(&fixture).await, [(3, granted.clone())]);

    let other = fixture
        .seed_additional_tenant("dispatches-other")
        .await
        .expect("second tenant seeds");
    let actor = actor(fixture.data_tenant_id());
    let dispatches = OperatorDispatchQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let execution =
        failed_execution_with_two_dispatches(&VerifierExecutionQueue::default(), &mut conn, &actor)
            .await;
    let (owner, subject, served_by, authority): (Uuid, Uuid, Uuid, Value) = sqlx::query_as(
        "SELECT owner_card_uid, sub_principal_id, act_principal_id, authority
               FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(execution.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the completed job reads");
    let removed = sqlx::query("DELETE FROM wyrd.verification_queue WHERE execution_id = $1")
        .bind(execution.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect("the completed job is removed");
    assert_eq!(removed.rows_affected(), 1);
    conn.commit().await.expect("removal commits");

    let mut foreign = fixture.tenant_conn_for(other).await.expect("tenant B");
    assert_eq!(
        dispatches.claim(&mut foreign).await.expect("claim runs"),
        None
    );
    drop(foreign);

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let claimed = dispatches
        .claim(&mut conn)
        .await
        .expect("claim runs")
        .expect("a dispatch is due without its job");
    assert_eq!(claimed.execution_id, execution);
    assert_eq!(claimed.owner_card_uid.as_uuid(), owner);
    assert_eq!(claimed.origin, ExecutionOrigin::Schedule);
    assert_eq!(
        (claimed.subject.as_uuid(), claimed.actor.as_uuid()),
        (subject, served_by)
    );
    assert_eq!(
        claimed.authority,
        serde_json::from_value(authority).expect("authority decodes")
    );
    assert_eq!(
        dispatches
            .deliver(&mut conn, claimed.lease)
            .await
            .expect("delivery settles"),
        Settlement::Applied
    );
    conn.commit().await.expect("delivery commits");

    let expired = OperatorDispatchQueue::new(
        3,
        std::time::Duration::ZERO,
        std::time::Duration::from_secs(45),
    );
    let mut foreign = fixture.tenant_conn_for(other).await.expect("tenant B");
    assert_eq!(
        expired
            .exhaust(&mut foreign)
            .await
            .expect("exhaustion runs"),
        []
    );
    drop(foreign);
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let failed = expired.exhaust(&mut conn).await.expect("exhaustion runs");
    assert_eq!(failed.len(), 1, "the delivered sibling stays delivered");
    assert_eq!(
        failed[0].attribution,
        Attribution::new(claimed.subject, claimed.actor)
    );
    assert_eq!(failed[0].reason, DeliveryFailureReason::DeadlineExceeded);
    let statuses: Vec<String> =
        sqlx::query_scalar("SELECT status FROM wyrd.operator_dispatches ORDER BY status")
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("statuses read");
    assert_eq!(statuses, ["delivered", "failed"]);
}

/// Seed 5,000 bindings shaped like `binding` and executions shaped like its
/// `claimed` one: 20,000 completed, and 50 running plus one running group
/// execution that all hold the claim's lease token.
///
/// # Panics
/// Panics when seeding fails.
async fn seed_leased(fixture: &PgFixture, binding: BindingId, claimed: ExecutionId) -> Seeded {
    let pool = fixture.superuser_pool().expect("superuser pool");
    let mut seed = pool.begin().await.expect("seed transaction");
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *seed)
        .await
        .expect("seeding skips foreign keys and triggers");
    sqlx::query(
        "INSERT INTO wyrd.verification_bindings
         SELECT seeded.* FROM wyrd.verification_bindings b, generate_series(1, 5000) n
          CROSS JOIN LATERAL jsonb_populate_record(b, jsonb_build_object(
                    'binding_id', md5('binding' || n)::uuid,
                    'verifier_card_uid', md5('verifier' || n)::uuid)) seeded
          WHERE b.binding_id = $1",
    )
    .bind(binding.as_uuid())
    .execute(&mut *seed)
    .await
    .expect("bindings seed");
    let leased: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(
        "WITH seeded AS (
             INSERT INTO wyrd.verification_queue
             SELECT seeded.* FROM wyrd.verification_queue q, generate_series(1, 20051) n
              CROSS JOIN LATERAL jsonb_populate_record(q, jsonb_build_object(
                        'execution_id', wyrd.uuid_v7(),
                        'window_start', q.window_start - n * INTERVAL '1 day',
                        'window_end', q.window_end - n * INTERVAL '1 day')
                    || CASE WHEN n = 51 THEN jsonb_build_object(
                            'origin', 'group', 'group_id', 'seeded',
                            'group_snapshot_sha256', '\\x' || repeat('00', 32),
                            'window_start', NULL, 'window_end', NULL)
                        WHEN n > 51 THEN jsonb_build_object(
                            'status', 'completed', 'result_id', gen_random_uuid(),
                            'lease_token', gen_random_uuid(), 'lease_expires_at', NULL,
                            'settled_at', now())
                        ELSE '{}' END) seeded
              WHERE q.execution_id = $1
             RETURNING execution_id, lease_token, origin, status)
         SELECT execution_id, lease_token, origin = 'group' FROM seeded
          WHERE status = 'running' ORDER BY 3",
    )
    .bind(claimed.as_uuid())
    .fetch_all(&mut *seed)
    .await
    .expect("executions seed");
    seed.commit().await.expect("seed commits");
    sqlx::query("ANALYZE wyrd.verification_bindings, wyrd.verification_queue")
        .execute(&pool)
        .await
        .expect("the tables are analyzed");
    assert_eq!(leased.len(), 51);
    Seeded {
        token: leased[0].1,
        executions: leased.iter().map(|row| row.0).collect(),
    }
}

/// What [`seed_leased`] left running.
struct Seeded {
    /// The one lease token every running execution holds.
    token: Uuid,
    /// Fifty scheduled executions, then one group execution.
    executions: Vec<Uuid>,
}

/// Every node of `plan`, outermost first.
fn plan_nodes(plan: &Value) -> Vec<&Value> {
    let mut nodes = vec![&plan[0]["Plan"]];
    let mut next = 0;
    while next < nodes.len() {
        let node = nodes[next];
        nodes.extend(node["Plans"].as_array().into_iter().flatten());
        next += 1;
    }
    nodes
}

/// Completing one or fifty executions of a tenant holding twenty thousand
/// costs one read of what they froze and one completion, and a group execution
/// in the batch adds one lock of the batch and its own three statements. Each
/// statement reaches the queue and the bindings by index only, functions
/// included, and reads and sorts no more rows than the batch holds.
///
/// # Panics
/// Panics when a completion is not applied, the statement count depends on the
/// batch size, or a statement scans a table or handles rows beyond its batch.
async fn batch_costs_the_same_at_any_size(fixture: PgFixture) {
    let capture = StatementCapture::installed(&["measured"]);
    let actor = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &actor, "svc").await;
    let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
    let binding = bind(&mut conn, &owner, &verifier, vec!["sha256:pager"]).await;
    scheduled(&queue, &mut conn, binding).await;
    let lease = claim(&queue, &mut conn).await.lease;
    conn.commit().await.expect("the claim commits");
    let seeded = seed_leased(&fixture, binding, lease.execution_id).await;
    let (group, plain) = seeded.executions.split_last().expect("a group is seeded");

    for (count, grouped) in [(1_usize, false), (50, false), (1, true), (50, true)] {
        let case = format!("{count} executions, with a group: {grouped}");
        let mut executions = plain[..count].to_vec();
        // The group execution adds its three statements after the batch's own.
        let (shared, total) = if grouped { (3, 6) } else { (2, 2) };
        if grouped {
            executions.push(*group);
        }
        let batch: Vec<_> = executions
            .iter()
            .map(|execution| Completion {
                lease: ExecutionLease {
                    execution_id: ExecutionId::new(*execution).expect("an execution ID"),
                    token: lease.token,
                },
                result_id: VerificationResultId::new_v7(),
                verdict: VerificationVerdict::Passed,
                summary: String::new(),
                drift: None,
                pr_source_extracted: false,
            })
            .collect();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        capture.take();
        let settled = queue
            .complete_many(&mut conn, &batch)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the batch completes");
        let statements = capture.take();
        assert_eq!(settled, vec![Settlement::Applied; batch.len()], "{case}");
        assert_eq!(statements.len(), total, "{case}: {statements:?}");
        let scans: Vec<(String, i64, bool)> = sqlx::query_as(
            "SELECT relname::text, seq_scan, idx_scan > 0 FROM pg_stat_xact_user_tables
              WHERE schemaname = 'wyrd'
                AND relname IN ('verification_queue', 'verification_bindings')
              ORDER BY relname",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("the transaction's scans read");
        assert_eq!(
            scans,
            [
                ("verification_bindings".to_owned(), 0, grouped),
                ("verification_queue".to_owned(), 0, true)
            ],
            "{case}"
        );
        conn.rollback().await.expect("the batch rolls back");

        // The same statements, planned and run over the still leased batch.
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let results: Vec<Uuid> = batch.iter().map(|c| c.result_id.as_uuid()).collect();
        let bound = f64::from(u32::try_from(batch.len()).expect("a small batch"));
        for (_, sql) in &statements[..shared] {
            let mut explain = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "EXPLAIN (ANALYZE, FORMAT JSON) {sql}"
            )))
            .bind(&executions);
            if sql.contains("$2") {
                explain = explain.bind(vec![seeded.token; batch.len()]);
            }
            if sql.contains("$3") {
                explain = explain.bind(&results);
            }
            let (Json(plan),): (Json<Value>,) = explain
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("the plan reads");
            for node in plan_nodes(&plan) {
                let kind = node["Node Type"].as_str().expect("a node type");
                assert_ne!(kind, "Seq Scan", "{case}: {plan}");
                if node.get("Relation Name").is_some() || kind == "Sort" {
                    let rows = |key: &str| node[key].as_f64().unwrap_or(0.0);
                    assert!(
                        rows("Actual Rows") + rows("Rows Removed by Filter") <= bound,
                        "{case}: {plan}"
                    );
                }
            }
        }
        conn.rollback()
            .await
            .expect("the explained batch rolls back");
    }
}

/// [`batch_costs_the_same_at_any_size`] on the installed schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn a_completion_batch_costs_the_same_statements_at_any_size() {
    batch_costs_the_same_at_any_size(PgFixture::start().await.expect("fixture starts")).await;
}

/// [`batch_costs_the_same_at_any_size`] on the prospective retirement schema.
///
/// # Panics
/// Panics when the shared assertions fail.
#[tokio::test]
async fn a_completion_batch_costs_the_same_statements_at_any_size_after_retirement() {
    batch_costs_the_same_at_any_size(
        PgFixture::start_with_verification_retirement()
            .await
            .expect("retirement fixture starts"),
    )
    .await;
}
