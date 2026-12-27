//! The prospective `verification_progress` migration, on a database of its
//! own: what it keeps, what it refuses, every queue transition across two
//! tenants on the relation it installs, and the fenced advance and
//! reconciliation of selected progress.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use tracing::Instrument as _;
use wyrd_dev_fixtures::pg::PgFixture;
use wyrd_dev_fixtures::statements::StatementCapture;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::{ExecutionId, VerificationResultId};
use wyrd_spec::verification::{VerificationExecutionStatus, VerificationVerdict};
use wyrd_sql::queries::verifier_executions::{
    AcknowledgedInput, ClaimedExecution, Completion, EnqueueRefusal, ObservedProgress,
    PendingLifecycle, ProgressAdvance, ProgressPointer, PublishedLifecycle, RetryOutcome,
    Settlement, Submission, SubmittedInput, VerifierExecutionQueue,
};
use wyrd_sql::{TenantConn, WyrdPostgres};

use super::pg_verifier_executions::{
    actor, authority, claim, custom_drift, declare_service, engine_error, register_verifier,
    request, status, submission,
};

/// Everything the rename must carry over: indexes with their predicates,
/// constraints, policies, triggers, row-level security and grants, naming the
/// relation the same under either name.
///
/// # Panics
/// Panics when the superuser pool does not open or the catalog cannot be read.
async fn inventory(fixture: &PgFixture, relation: &str) -> Vec<String> {
    let pool = fixture.superuser_pool().expect("superuser pool");
    let rows: Vec<String> = sqlx::query_scalar(
        "WITH rel AS (
             SELECT oid, relrowsecurity, relforcerowsecurity, relowner, relacl
               FROM pg_class WHERE oid = to_regclass('wyrd.' || $1)
         )
         SELECT 'index ' || pg_get_indexdef(i.indexrelid) FROM pg_index i JOIN rel ON i.indrelid = rel.oid
         UNION ALL
         SELECT 'constraint ' || c.conname || ' ' || pg_get_constraintdef(c.oid)
           FROM pg_constraint c JOIN rel ON c.conrelid = rel.oid
         UNION ALL
         SELECT 'policy ' || p.polname || ' ' || pg_get_expr(p.polqual, p.polrelid)
           FROM pg_policy p JOIN rel ON p.polrelid = rel.oid
         UNION ALL
         SELECT 'trigger ' || pg_get_triggerdef(t.oid) FROM pg_trigger t JOIN rel ON t.tgrelid = rel.oid
          WHERE NOT t.tgisinternal
         UNION ALL
         SELECT 'row security ' || relrowsecurity || ' ' || relforcerowsecurity FROM rel
         UNION ALL
         SELECT 'grant ' || a.privilege_type || ' to ' || a.grantee::regrole
           FROM rel, aclexplode(rel.relacl) a",
    )
    .bind(relation)
    .fetch_all(&pool)
    .await
    .expect("the relation's catalog reads");
    rows.into_iter()
        .map(|row| {
            row.replace("wyrd.verifier_executions", "queue")
                .replace("wyrd.verification_queue", "queue")
        })
        .collect()
}

/// The migration is recorded once with its checksum however often it runs,
/// keeps every index, constraint, policy, trigger, grant and forced
/// row-level security of the relation it renames, and leaves no relation
/// under the old name.
///
/// # Panics
/// Panics when the migration fails, repeats or loses any of those.
#[tokio::test]
async fn verification_progress_renames_the_queue_in_place_once() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let pool = fixture.superuser_pool().expect("assertion pool");
    let before = inventory(&fixture, "verifier_executions").await;
    assert!(
        before.iter().any(|row| row.starts_with("trigger "))
            && before.iter().any(|row| row.starts_with("grant UPDATE")),
        "the inventory sees the queue: {before:#?}"
    );

    fixture
        .apply_verification_progress()
        .await
        .expect("the migration applies");
    let recorded = || async {
        sqlx::query_as::<_, (i64, Vec<u8>, bool, DateTime<Utc>)>(
            "SELECT version, checksum, success, installed_on FROM wyrd._sqlx_migrations
              WHERE description = 'verification progress'",
        )
        .fetch_all(&pool)
        .await
        .expect("the ledger reads")
    };
    let first = recorded().await;
    fixture
        .apply_verification_progress()
        .await
        .expect("an unchanged rerun succeeds");

    assert_eq!(first.len(), 1, "one recorded application");
    assert_eq!(recorded().await, first, "a rerun records nothing");
    let after = inventory(&fixture, "verification_queue").await;
    for kept in &before {
        assert!(after.contains(kept), "the rename lost {kept}");
    }
    assert!(
        inventory(&fixture, "verifier_executions").await.is_empty(),
        "nothing answers to the old name"
    );
    fixture
        .wyrd_postgres()
        .validate_schema()
        .await
        .expect("the renamed queue passes the serving checks");
}

/// One tenant's Verifier and subject, and the executions submitted for them.
struct Tenant {
    /// Isolation key.
    id: DataTenantId,
    /// Handle that opens this tenant's connections.
    postgres: WyrdPostgres,
    /// Builds one submission of the tenant's Verifier for its subject.
    template: Submission,
}

impl Tenant {
    /// Register `id`'s Verifier and subject.
    ///
    /// # Panics
    /// Panics when a registration fails.
    async fn register(postgres: &WyrdPostgres, id: DataTenantId) -> Self {
        let actor = actor(id);
        let mut conn = postgres.tenant_conn(id).await.expect("tenant connection");
        let (subject, _) = declare_service(&mut conn, &actor, "svc").await;
        let verifier = register_verifier(&mut conn, &actor, "drift", custom_drift()).await;
        conn.commit().await.expect("registration commits");
        Self {
            id,
            postgres: postgres.clone(),
            template: submission(id, authority(&actor), request(&verifier, &subject), None),
        }
    }

    /// Open one transaction bound to this tenant.
    ///
    /// # Panics
    /// Panics when it cannot be opened.
    async fn conn(&self) -> TenantConn<'_> {
        self.postgres
            .tenant_conn(self.id)
            .await
            .expect("tenant connection")
    }

    /// Admit `count` executions, each activated by its own input digest,
    /// admitted a day before they are queued.
    ///
    /// # Panics
    /// Panics when the batch is not accepted.
    async fn admit(&self, conn: &mut TenantConn<'_>, count: u8) -> Vec<Submission> {
        let batch: Vec<_> = (0..count).map(|n| self.submission(n)).collect();
        VerifierExecutionQueue::default()
            .accept_submissions(conn, &batch, &HashMap::new())
            .await
            .expect("the batch is accepted");
        batch
    }

    /// One submission whose input digest is `n` repeated.
    fn submission(&self, n: u8) -> Submission {
        Submission {
            execution_id: ExecutionId::new_v7(),
            input: Some(SubmittedInput::Acknowledged(AcknowledgedInput {
                digest: [n; 32],
                admission_at: admitted(),
            })),
            ..self.template.clone()
        }
    }
}

/// A fixed admission instant long before any test runs, so a statement that
/// took the queue's own clock instead would differ.
fn admitted() -> DateTime<Utc> {
    DateTime::from_timestamp(1_790_000_000, 0).expect("valid instant")
}

/// Claim up to `limit` executions with a five-minute lease.
///
/// # Panics
/// Panics when the claim fails.
async fn claims(conn: &mut TenantConn<'_>, limit: u32) -> Vec<ClaimedExecution> {
    VerifierExecutionQueue::default()
        .claim(conn, Duration::minutes(5), Duration::minutes(5), limit)
        .await
        .expect("claim runs")
}

/// `claimed`'s advance from its selected revision to `next` repeated.
///
/// # Panics
/// Panics when the claim carries no selected revision.
fn advance(claimed: &ClaimedExecution, next: u8) -> ProgressAdvance {
    ProgressAdvance {
        lease: claimed.lease,
        previous: claimed.progress.expect("a selected revision").selected,
        next_digest: [next; 32],
    }
}

/// Force every running lease of the caller's tenant to have just expired.
///
/// # Panics
/// Panics when the update fails.
async fn expire_leases(conn: &mut TenantConn<'_>) {
    sqlx::query(
        "UPDATE wyrd.verification_queue
            SET lease_expires_at = statement_timestamp() - INTERVAL '1 second'
          WHERE status = 'running'",
    )
    .execute(&mut **conn.transaction())
    .await
    .expect("leases expire");
}

/// On the renamed queue every transition the runner, an approval and a
/// cancellation make works for each of two tenants and touches only its own:
/// a claim returns the admitted input and bucket, a lease renews, an
/// approval reads the parked execution as open and wakes it, a release and a
/// retry requeue it, single and batched completions settle it, and
/// cancelling a running execution notifies.
///
/// # Panics
/// Panics when a transition fails, a pointer or bucket differs, or one
/// tenant's transition changes the other's work.
#[tokio::test]
async fn every_queue_transition_serves_two_tenants_on_the_renamed_relation() {
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
    let queue = VerifierExecutionQueue::default();
    let other = fixture
        .seed_additional_tenant("other-tenant")
        .await
        .expect("second tenant");
    let mut cancellations = sqlx::postgres::PgListener::connect_with(
        &fixture.superuser_pool().expect("assertion pool"),
    )
    .await
    .expect("listener connects");
    cancellations
        .listen("wyrd_verification_cancelled")
        .await
        .expect("listener subscribes");

    for id in [fixture.data_tenant_id(), other] {
        let tenant = Tenant::register(fixture.wyrd_postgres(), id).await;
        let mut conn = tenant.conn().await;
        let batch = tenant.admit(&mut conn, 4).await;
        conn.commit().await.expect("admission commits");

        assert!(
            queue
                .tenants_with_runnable_executions(
                    &fixture
                        .wyrd_postgres()
                        .operator_pool()
                        .expect("operator pool")
                )
                .await
                .expect("runnable tenants read")
                .contains(&id)
        );
        let mut conn = tenant.conn().await;
        let claimed = claims(&mut conn, 10).await;
        assert_eq!(claimed.len(), 4, "only the tenant's own work is claimed");
        for claim in &claimed {
            let input = batch
                .iter()
                .find(|submitted| submitted.execution_id == claim.lease.execution_id)
                .and_then(|submitted| submitted.input);
            let Some(SubmittedInput::Acknowledged(AcknowledgedInput { digest, .. })) = input else {
                panic!("the claimed execution was submitted with an input: {input:?}");
            };
            let progress = claim.progress.expect("a claim carries its selection");
            assert_eq!(
                progress.selected,
                ProgressPointer {
                    revision: 0,
                    digest,
                }
            );
            assert_eq!(progress.admission_at, admitted());
        }
        let [single, batched, parked, cancelled] = &claimed[..] else {
            panic!("four claims");
        };
        assert_eq!(
            queue
                .renew(&mut conn, &[single.lease.token], Duration::minutes(5))
                .await
                .expect("renewal runs"),
            vec![single.lease.token]
        );
        queue
            .release(&mut conn, parked.lease, Duration::minutes(1))
            .await
            .expect("release runs")
            .expect("the lease held");
        assert_eq!(
            queue
                .open_for_decision(&mut conn, parked.lease.execution_id, Duration::minutes(5))
                .await
                .expect("approval read runs"),
            Some(true)
        );
        assert!(
            queue
                .wake_decided(&mut conn, parked.lease.execution_id)
                .await
                .expect("approval wake runs")
        );
        let woken = claim(&queue, &mut conn).await;
        assert_eq!(
            (woken.lease.execution_id, woken.progress),
            (parked.lease.execution_id, parked.progress),
            "a released execution resumes what it had selected"
        );
        assert!(matches!(
            queue
                .retry(&mut conn, woken.lease, &engine_error())
                .await
                .expect("retry runs"),
            RetryOutcome::Scheduled(_)
        ));
        let done = |claim: &ClaimedExecution| Completion {
            lease: claim.lease,
            result_id: VerificationResultId::new_v7(),
            verdict: VerificationVerdict::Passed,
            summary: String::new(),
            drift: None,
            pr_source_extracted: false,
        };
        assert_eq!(
            queue
                .complete(&mut conn, &done(single))
                .await
                .expect("completion runs"),
            Settlement::Applied
        );
        assert_eq!(
            queue
                .complete_many(&mut conn, &[done(batched)])
                .await
                .expect("batched completion runs"),
            vec![Settlement::Applied]
        );
        assert!(
            queue
                .cancel(&mut conn, cancelled.lease.execution_id)
                .await
                .expect("cancellation runs")
        );
        conn.commit().await.expect("transitions commit");
        let notified =
            tokio::time::timeout(std::time::Duration::from_secs(10), cancellations.recv())
                .await
                .expect("the cancellation notifies")
                .expect("the listener holds");
        assert_eq!(notified.payload(), id.as_uuid().to_string());

        let mut conn = tenant.conn().await;
        for (claim, expected) in [
            (single, VerificationExecutionStatus::Completed),
            (batched, VerificationExecutionStatus::Completed),
            (parked, VerificationExecutionStatus::Retrying),
            (cancelled, VerificationExecutionStatus::Cancelled),
        ] {
            assert_eq!(
                status(&queue, &mut conn, claim.lease.execution_id)
                    .await
                    .state
                    .status,
                expected
            );
        }
    }
}

/// The database refuses a half or malformed pointer, runnable work without
/// one, a reservation with one, another admission instant and a version a
/// statement chose, and a submission refused at admission
/// selects nothing though its input was acknowledged.
///
/// # Panics
/// Panics when an invalid pair is stored or a refusal selects its input.
#[tokio::test]
async fn the_queue_refuses_an_invalid_selection() {
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
    let tenant = Tenant::register(fixture.wyrd_postgres(), fixture.data_tenant_id()).await;
    let mut conn = tenant.conn().await;
    let admitted = tenant.admit(&mut conn, 1).await.remove(0);
    let refused = tenant.submission(9);
    VerifierExecutionQueue::default()
        .accept_submissions(
            &mut conn,
            std::slice::from_ref(&refused),
            &HashMap::from([(
                (
                    refused.request.verifier_card_uid.as_uuid(),
                    refused.request.card_uid.as_uuid(),
                ),
                EnqueueRefusal::SubjectUnavailable,
            )]),
        )
        .await
        .expect("a refusal is recorded");
    let selected: Option<i64> = sqlx::query_scalar(
        "SELECT accepted_revision FROM wyrd.verification_queue WHERE execution_id = $1",
    )
    .bind(refused.execution_id.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("the refused row reads");
    assert_eq!(selected, None, "a refused input is never activated");
    conn.commit().await.expect("admission commits");

    for change in [
        "accepted_digest = NULL",
        "accepted_revision = NULL",
        "accepted_revision = -1",
        "accepted_digest = '\\x00'",
        "accepted_revision = NULL, accepted_digest = NULL",
        "next_attempt_at = 'infinity'",
        "admission_at = admission_at + INTERVAL '1 microsecond'",
        "lifecycle_version = lifecycle_version + 1",
        "lifecycle_version = 0, status = 'cancelled'",
    ] {
        let mut conn = tenant.conn().await;
        let refusal = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE wyrd.verification_queue SET {change} WHERE execution_id = $1"
        )))
        .bind(admitted.execution_id.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .expect_err(change);
        assert_eq!(
            refusal
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("23514"),
            "{change} is a check violation"
        );
    }
}

/// One group of advances applies exactly the ones whose writer still holds
/// an unexpired lease on the execution's exact predecessor, one revision
/// each, and leaves every other row alone; the paired read then tells each
/// writer whether it still owns the execution and what is selected.
///
/// # Panics
/// Panics when a stale, expired, diverged or repeated advance applies, a
/// healthy one does not, or an observation differs.
#[tokio::test]
async fn stale_advances_lose_alone_and_a_takeover_inherits_the_selection() {
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
    let queue = VerifierExecutionQueue::default();
    let tenant = Tenant::register(fixture.wyrd_postgres(), fixture.data_tenant_id()).await;
    let mut conn = tenant.conn().await;
    tenant.admit(&mut conn, 3).await;
    let old = claims(&mut conn, 3).await;
    expire_leases(&mut conn).await;
    let expired = queue
        .select_progress(&mut conn, &[advance(&old[0], 100)])
        .await
        .expect("selection runs");
    assert_eq!(expired, vec![false], "an expired lease advances nothing");
    let taken = claims(&mut conn, 1).await.remove(0);
    let stale = old
        .iter()
        .find(|claim| claim.lease.execution_id == taken.lease.execution_id)
        .expect("the takeover took one of the three");
    let healthy = claims(&mut conn, 2).await;
    let mut diverged = advance(&healthy[1], 102);
    diverged.previous.digest = [77; 32];

    let applied = queue
        .select_progress(
            &mut conn,
            &[
                advance(stale, 101),
                advance(&taken, 103),
                advance(&healthy[0], 104),
                diverged,
            ],
        )
        .await
        .expect("selection runs");

    assert_eq!(applied, vec![false, true, true, false]);
    let repeated = queue
        .select_progress(&mut conn, &[advance(&taken, 103)])
        .await
        .expect("selection runs");
    assert_eq!(repeated, vec![false], "one advance moves one revision once");
    let observed = queue
        .observe_progress(
            &mut conn,
            &[stale.lease, taken.lease, healthy[0].lease, healthy[1].lease],
        )
        .await
        .expect("observation runs");
    let at = |owned, revision, digest: [u8; 32]| {
        Some(ObservedProgress {
            owned,
            selected: ProgressPointer { revision, digest },
        })
    };
    assert_eq!(
        observed,
        vec![
            at(false, 1, [103; 32]),
            at(true, 1, [103; 32]),
            at(true, 1, [104; 32]),
            at(true, 0, advance(&healthy[1], 0).previous.digest),
        ]
    );
    expire_leases(&mut conn).await;
    let reclaimed = claims(&mut conn, 3).await;
    let inherited = reclaimed
        .iter()
        .find(|claim| claim.lease.execution_id == taken.lease.execution_id)
        .and_then(|claim| claim.progress)
        .expect("the reclaim carries its selection");
    assert_eq!(
        inherited.selected,
        ProgressPointer {
            revision: 1,
            digest: [103; 32]
        },
        "a reclaim inherits the committed advance"
    );
}

/// A claim, an advance and a reconciliation each cost one statement whether
/// they cover one execution or fifty, and return a row for every one.
///
/// # Panics
/// Panics when a statement count grows or a row is missing.
#[tokio::test]
async fn progress_reads_and_advances_cost_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    for count in [1_u8, 50] {
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
        let queue = VerifierExecutionQueue::default();
        let tenant = Tenant::register(fixture.wyrd_postgres(), fixture.data_tenant_id()).await;
        let mut conn = tenant.conn().await;
        tenant.admit(&mut conn, count).await;
        capture.take();

        let claimed = claims(&mut conn, 100)
            .instrument(tracing::info_span!("measured"))
            .await;
        let claim_statements = capture.take_touching(&["verification_queue"]).len();
        let advances: Vec<_> = claimed.iter().map(|claim| advance(claim, 200)).collect();
        let applied = queue
            .select_progress(&mut conn, &advances)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("selection runs");
        let select_statements = capture.take_touching(&["verification_queue"]).len();
        let leases: Vec<_> = claimed.iter().map(|claim| claim.lease).collect();
        let observed = queue
            .observe_progress(&mut conn, &leases)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("observation runs");
        let observe_statements = capture.take_touching(&["verification_queue"]).len();

        assert_eq!(
            (claim_statements, select_statements, observe_statements),
            (1, 1, 1),
            "{count} executions"
        );
        assert_eq!(applied, vec![true; usize::from(count)]);
        assert!(
            observed.len() == usize::from(count)
                && observed
                    .iter()
                    .all(|progress| progress.is_some_and(|progress| {
                        progress.owned
                            && progress.selected
                                == ProgressPointer {
                                    revision: 1,
                                    digest: [200; 32],
                                }
                    }))
        );
    }
}

/// Every unpublished version of the caller's tenant, in one page.
///
/// # Panics
/// Panics when the page does not read.
async fn pending(conn: &mut TenantConn<'_>) -> Vec<PendingLifecycle> {
    VerifierExecutionQueue::default()
        .pending_publications(conn, None, 100)
        .await
        .expect("the page reads")
        .rows
}

/// Clear `version` of `execution`, returning whether it was the current one.
///
/// # Panics
/// Panics when the clear fails.
async fn clear(conn: &mut TenantConn<'_>, execution_id: ExecutionId, version: i64) -> bool {
    let cleared = VerifierExecutionQueue::default()
        .clear_publications(
            conn,
            &[PublishedLifecycle {
                execution_id,
                version,
            }],
        )
        .await
        .expect("the clear runs");
    cleared == [true]
}

/// Only a committed admission and a committed change of status advance an
/// execution's version and mark it for publication. A transition rolled
/// back, a renewal, an advance of progress, a takeover and a replayed
/// completion leave the version, its instant and its cleared mark alone. An
/// acknowledgement clears exactly the version it names, once, and never one
/// committed since.
///
/// # Panics
/// Panics when a version, instant or mark changes otherwise.
#[tokio::test]
async fn only_committed_lifecycle_changes_are_published() {
    let fixture = PgFixture::start_selecting_progress()
        .await
        .expect("fixture starts");
    let queue = VerifierExecutionQueue::default();
    let tenant = Tenant::register(fixture.wyrd_postgres(), fixture.data_tenant_id()).await;

    let mut conn = tenant.conn().await;
    tenant.admit(&mut conn, 1).await;
    assert_eq!(pending(&mut conn).await.len(), 1);
    conn.rollback().await.expect("the admission rolls back");
    let mut conn = tenant.conn().await;
    assert_eq!(pending(&mut conn).await, [], "nothing was admitted");
    let execution = tenant.admit(&mut conn, 1).await.remove(0).execution_id;
    conn.commit().await.expect("admission commits");

    let mut conn = tenant.conn().await;
    let admission = pending(&mut conn).await.remove(0);
    assert_eq!(
        (admission.execution_id, admission.version, admission.status),
        (execution, 1, VerificationExecutionStatus::Pending)
    );
    assert_eq!(admission.admission_at, admitted());
    drop(conn);

    let mut conn = tenant.conn().await;
    claims(&mut conn, 1).await;
    assert_eq!(pending(&mut conn).await[0].version, 2);
    conn.rollback().await.expect("the claim rolls back");
    let mut conn = tenant.conn().await;
    assert_eq!(
        pending(&mut conn).await,
        std::slice::from_ref(&admission),
        "a rolled back claim is no change"
    );
    let claimed = claims(&mut conn, 1).await.remove(0);
    conn.commit().await.expect("the claim commits");

    let mut conn = tenant.conn().await;
    assert!(
        !clear(&mut conn, execution, 1).await,
        "a late acknowledgement cannot clear newer work"
    );
    let running = pending(&mut conn).await.remove(0);
    assert_eq!(
        (running.version, running.status),
        (2, VerificationExecutionStatus::Running)
    );
    assert!(running.effective_at > admission.effective_at);
    assert!(clear(&mut conn, execution, 2).await);
    assert!(!clear(&mut conn, execution, 2).await, "it clears once");
    conn.commit().await.expect("the clear commits");

    let mut conn = tenant.conn().await;
    assert_eq!(
        queue
            .renew(&mut conn, &[claimed.lease.token], Duration::minutes(5))
            .await
            .expect("renewal runs"),
        [claimed.lease.token]
    );
    assert_eq!(
        queue
            .select_progress(&mut conn, &[advance(&claimed, 7)])
            .await
            .expect("selection runs"),
        [true]
    );
    expire_leases(&mut conn).await;
    conn.commit().await.expect("progress commits");
    let mut conn = tenant.conn().await;
    let taken = claims(&mut conn, 1).await.remove(0);
    assert_eq!(taken.lease.execution_id, execution);
    conn.commit().await.expect("the takeover commits");
    let current = async |conn: &mut TenantConn<'_>| -> (i64, bool, DateTime<Utc>) {
        sqlx::query_as(
            "SELECT lifecycle_version, publication_pending, updated_at
               FROM wyrd.verification_queue WHERE execution_id = $1",
        )
        .bind(execution.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the row reads")
    };
    let mut conn = tenant.conn().await;
    assert_eq!(
        current(&mut conn).await,
        (2, false, running.effective_at),
        "renewal, progress and takeover publish nothing"
    );

    let done = Completion {
        lease: taken.lease,
        result_id: VerificationResultId::new_v7(),
        verdict: VerificationVerdict::Passed,
        summary: String::new(),
        drift: None,
        pr_source_extracted: false,
    };
    assert_eq!(
        queue
            .complete_many(&mut conn, std::slice::from_ref(&done))
            .await
            .expect("completion runs"),
        [Settlement::Applied]
    );
    conn.commit().await.expect("completion commits");
    let mut conn = tenant.conn().await;
    let terminal = pending(&mut conn).await.remove(0);
    assert_eq!(
        (terminal.version, terminal.status, terminal.result_id),
        (
            3,
            VerificationExecutionStatus::Completed,
            Some(done.result_id)
        )
    );
    assert_eq!(
        terminal.selected,
        Some(ProgressPointer {
            revision: 1,
            digest: [7; 32]
        })
    );
    assert!(clear(&mut conn, execution, 3).await);
    conn.commit().await.expect("the clear commits");
    let mut conn = tenant.conn().await;
    assert_eq!(
        queue
            .complete_many(&mut conn, std::slice::from_ref(&done))
            .await
            .expect("completion replays"),
        [Settlement::Applied]
    );
    assert_eq!(
        queue
            .complete(&mut conn, &done)
            .await
            .expect("completion replays alone"),
        Settlement::Applied
    );
    assert_eq!(
        current(&mut conn).await,
        (3, false, terminal.effective_at),
        "a replayed settlement is the same version, and its row is kept"
    );
}

/// A page and a clear each cost one statement at one row and at fifty. Pages
/// follow execution order, cover every pending row of their own tenant once
/// and none of another's, and discovery names exactly the waiting tenants.
/// A lookup made beside a page or a clear is counted, so one either made of
/// its own would be too.
///
/// # Panics
/// Panics when the added lookup is not counted, a statement count grows, a page repeats, misses or leaks a
/// row, or discovery differs.
#[tokio::test]
async fn pending_pages_and_clears_cost_one_statement_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    for count in [1_u8, 50] {
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
        let operator = fixture
            .wyrd_postgres()
            .operator_pool()
            .expect("operator pool");
        let queue = VerifierExecutionQueue::default();
        let lookup = "SELECT id FROM wyrd.auth_service_accounts LIMIT 1";
        let other = fixture
            .seed_additional_tenant("other-tenant")
            .await
            .expect("second tenant");
        let tenant = Tenant::register(fixture.wyrd_postgres(), fixture.data_tenant_id()).await;
        let neighbour = Tenant::register(fixture.wyrd_postgres(), other).await;
        for admitting in [&tenant, &neighbour] {
            let mut conn = admitting.conn().await;
            admitting.admit(&mut conn, count).await;
            conn.commit().await.expect("admission commits");
        }
        let mut waiting = queue
            .tenants_with_pending_publications(&operator)
            .await
            .expect("discovery runs");
        waiting.sort_unstable();
        let mut both = [tenant.id, neighbour.id];
        both.sort_unstable();
        assert_eq!(waiting, both);

        let mut conn = tenant.conn().await;
        capture.take();
        let page = queue
            .pending_publications(&mut conn, None, u32::from(count))
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the page reads");
        let page_statements = capture.take().len();
        async {
            queue
                .pending_publications(&mut conn, None, u32::from(count))
                .await
                .expect("the page reads");
            sqlx::query(lookup)
                .fetch_optional(&mut **conn.transaction())
                .await
                .expect("the lookup runs");
        }
        .instrument(tracing::info_span!("measured"))
        .await;
        let page_and_lookup = capture.take().len();
        assert_eq!(page.rows.len(), usize::from(count));
        assert!(page.system.is_some(), "the page names who reads histories");

        let published: Vec<_> = page
            .rows
            .iter()
            .map(|row| PublishedLifecycle {
                execution_id: row.execution_id,
                version: row.version,
            })
            .collect();
        let mut paged = Vec::new();
        loop {
            let next = queue
                .pending_publications(&mut conn, paged.last().copied(), 20)
                .await
                .expect("the page reads");
            if next.rows.is_empty() {
                break;
            }
            paged.extend(next.rows.iter().map(|row| row.execution_id));
        }
        assert_eq!(
            paged,
            published
                .iter()
                .map(|version| version.execution_id)
                .collect::<Vec<_>>(),
            "smaller pages cover the same rows once, in order"
        );
        capture.take();
        let cleared = queue
            .clear_publications(&mut conn, &published)
            .instrument(tracing::info_span!("measured"))
            .await
            .expect("the clear runs");
        let clear_statements = capture.take().len();
        async {
            queue
                .clear_publications(&mut conn, &published)
                .await
                .expect("the clear repeats");
            sqlx::query(lookup)
                .fetch_optional(&mut **conn.transaction())
                .await
                .expect("the lookup runs");
        }
        .instrument(tracing::info_span!("measured"))
        .await;
        let clear_and_lookup = capture.take().len();
        conn.commit().await.expect("the clear commits");
        assert_eq!(
            (page_statements, clear_statements),
            (1, 1),
            "{count} executions"
        );
        assert_eq!(
            (page_and_lookup, clear_and_lookup),
            (2, 2),
            "an added lookup is counted"
        );
        assert_eq!(cleared, vec![true; usize::from(count)]);
        assert_eq!(
            queue
                .tenants_with_pending_publications(&operator)
                .await
                .expect("discovery runs"),
            [neighbour.id],
            "only the other tenant still waits"
        );
    }
}
