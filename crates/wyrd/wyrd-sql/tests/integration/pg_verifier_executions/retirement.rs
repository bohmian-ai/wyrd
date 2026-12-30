//! Removal of settled jobs: what still holds one, and that the removing
//! transaction decides it again.

use wyrd_sql::queries::verifier_executions::{
    PublishedLifecycle, Removal, SettledHold, SettledJob, SettledPage, SettledTenant,
};

use super::*;

/// The settled jobs of the caller's tenant, in one page.
///
/// # Panics
/// Panics when the page does not read.
async fn settled(conn: &mut TenantConn<'_>) -> Vec<SettledJob> {
    let queue = VerifierExecutionQueue::default();
    let page = queue
        .settled_jobs(conn, None, ExecutionId::new_v7(), 100)
        .await;
    page.expect("the page reads").jobs
}

/// `job` at the version its row held when it was read.
fn proven(job: &SettledJob) -> PublishedLifecycle {
    PublishedLifecycle {
        execution_id: job.lifecycle.execution_id,
        version: job.lifecycle.version,
    }
}

/// Acknowledge the publication of `jobs`, returning which it cleared.
///
/// # Panics
/// Panics when the clear fails.
async fn acknowledge(conn: &mut TenantConn<'_>, jobs: &[PublishedLifecycle]) -> Vec<bool> {
    let queue = VerifierExecutionQueue::default();
    let cleared = queue.clear_publications(conn, jobs).await;
    cleared.expect("the clear runs")
}

/// Remove `jobs` in a transaction of their own and return what went and what
/// was left.
///
/// # Panics
/// Panics when the removal fails.
async fn remove(fixture: &PgFixture, jobs: &[PublishedLifecycle]) -> Removal {
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let removed = queue.remove_settled(&mut conn, jobs).await;
    conn.commit().await.expect("the removal commits");
    removed.expect("the removal runs")
}

/// A page lists the settled jobs alone, each with what holds it by database
/// time: until five minutes after settlement its age, and then an end not
/// acknowledged. Whatever the caller claims proven, the removal takes only the
/// job nothing holds: not one younger, unacknowledged, still leased, never
/// claimed, or named at a version it does not hold.
///
/// # Panics
/// Panics when a job is listed, held or removed otherwise.
#[tokio::test]
async fn only_an_old_published_unleased_end_is_removed() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let alice = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let mut jobs = Vec::new();
    for _ in 0..6 {
        let next = submission(authority(&alice), request(&custom, &owner), None);
        jobs.push(submitted(&queue, &mut conn, &next).await);
    }
    let leased = claim(&queue, &mut conn).await.lease.execution_id;
    jobs.retain(|job| *job != leased);
    let [free, recent, unpublished, stale, waiting] = jobs[..] else {
        panic!("one job is leased");
    };
    for (job, seconds) in [(free, 300), (recent, 290), (unpublished, 300), (stale, 300)] {
        settled_ago(&queue, &mut conn, job, Duration::seconds(seconds)).await;
    }
    let ended: Vec<_> = settled(&mut conn).await.iter().map(proven).collect();
    let published: Vec<_> = ended
        .iter()
        .copied()
        .filter(|job| job.execution_id != unpublished)
        .collect();
    assert_eq!(acknowledge(&mut conn, &published).await, [true; 3]);

    let listed = settled(&mut conn).await;
    let holds: HashMap<_, _> = listed
        .iter()
        .map(|job| (job.lifecycle.execution_id, job.hold))
        .collect();
    assert_eq!(
        holds,
        HashMap::from([
            (free, None),
            (recent, Some(SettledHold::Recent)),
            (unpublished, Some(SettledHold::Unpublished)),
            (stale, None),
        ])
    );
    for job in &listed {
        let least = if job.lifecycle.execution_id == recent {
            290
        } else {
            300
        };
        assert!((least..least + 60).contains(&job.age.as_secs()), "{job:?}");
    }
    conn.commit().await.expect("the jobs commit");

    let mut claimed: Vec<_> = listed.iter().map(proven).collect();
    for job in &mut claimed {
        if job.execution_id == stale {
            job.version -= 1;
        }
    }
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let live = queue
        .current_lifecycles(&mut conn, &[leased, waiting])
        .await;
    drop(conn);
    claimed.extend(
        live.expect("they read")
            .rows
            .iter()
            .map(|row| PublishedLifecycle {
                execution_id: row.execution_id,
                version: row.version,
            }),
    );
    assert_eq!(claimed.len(), 6);
    // Neither age nor an acknowledgement frees work that has not ended.
    sqlx::query(
        "UPDATE wyrd.verification_queue SET publication_pending = false, \
         settled_at = statement_timestamp() - INTERVAL '1 hour' WHERE execution_id = ANY($1)",
    )
    .bind([leased, waiting].map(|job| job.as_uuid()))
    .execute(&fixture.superuser_pool().expect("superuser pool"))
    .await
    .expect("the live jobs age");
    let mut kept: Vec<_> = claimed.iter().map(|job| job.execution_id).collect();
    kept.retain(|job| *job != free);
    kept.sort_unstable_by_key(ExecutionId::as_uuid);
    let mut first = remove(&fixture, &claimed).await;
    first.deferred.sort_unstable_by_key(ExecutionId::as_uuid);
    assert_eq!((first.removed, first.deferred), (vec![free], kept));
    assert_eq!(
        remove(&fixture, &claimed).await.removed,
        [],
        "a repeat after a lost reply removes nothing else"
    );
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert_eq!(execution_count(&mut conn).await, 5);
}

/// A job that changed after its page was read is kept, whoever is first: one
/// another writer holds is passed over without waiting, its new version is
/// not the one proven, and an acknowledgement of the old version frees
/// nothing. Only the new version, acknowledged, is removed.
///
/// # Panics
/// Panics when a changed job is removed or the removal waits for a writer.
#[tokio::test]
async fn a_job_changed_since_its_page_is_kept() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let alice = actor(fixture.data_tenant_id());
    let queue = VerifierExecutionQueue::default();
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    let (owner, _) = declare_service(&mut conn, &alice, "svc").await;
    let custom = register_verifier(&mut conn, &alice, "custom", custom_drift()).await;
    let next = submission(authority(&alice), request(&custom, &owner), None);
    let job = submitted(&queue, &mut conn, &next).await;
    settled_ago(&queue, &mut conn, job, Duration::seconds(300)).await;
    let old = [proven(&settled(&mut conn).await[0])];
    assert_eq!(acknowledge(&mut conn, &old).await, [true]);
    conn.commit().await.expect("the job commits");

    let mut writer = fixture.tenant_conn().await.expect("tenant connection");
    sqlx::query("UPDATE wyrd.verification_queue SET status = 'errored' WHERE execution_id = $1")
        .bind(job.as_uuid())
        .execute(&mut **writer.transaction())
        .await
        .expect("the job changes");
    let passed = tokio::time::timeout(std::time::Duration::from_secs(10), remove(&fixture, &old));
    let left = Removal {
        removed: Vec::new(),
        deferred: vec![job],
    };
    assert_eq!(passed.await.expect("nothing waits for the writer"), left);
    writer.commit().await.expect("the change commits");

    assert_eq!(
        remove(&fixture, &old).await,
        left,
        "another version is held"
    );
    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert_eq!(acknowledge(&mut conn, &old).await, [false]);
    let changed = settled(&mut conn).await;
    assert_eq!(changed[0].hold, Some(SettledHold::Unpublished));
    let new = [proven(&changed[0])];
    assert_eq!(new[0].version, old[0].version + 1);
    conn.commit().await.expect("the reads commit");
    assert_eq!(remove(&fixture, &new).await, left, "it is not acknowledged");

    let mut conn = fixture.tenant_conn().await.expect("tenant connection");
    assert_eq!(acknowledge(&mut conn, &new).await, [true]);
    conn.commit().await.expect("the acknowledgement commits");
    assert_eq!(remove(&fixture, &old).await, left);
    assert_eq!(remove(&fixture, &new).await.removed, [job]);
    assert_eq!(
        remove(&fixture, &new).await,
        Removal::default(),
        "it is gone"
    );
}

/// Discovery, a page and a removal each cost one statement for one tenant or
/// job and for fifty. Discovery finds tenants with nothing pending, publishing
/// or running, page after page, and no tenant removes another's job.
///
/// # Panics
/// Panics when a statement count grows, or a tenant or job is missed or
/// reached across tenants.
#[tokio::test]
async fn retirement_costs_one_statement_a_step_at_any_size() {
    let capture = StatementCapture::installed(&["measured"]);
    let fixture = PgFixture::start().await.expect("fixture starts");
    let queue = VerifierExecutionQueue::default();
    let operator = fixture
        .wyrd_postgres()
        .operator_pool()
        .expect("operator pool");
    let superuser = fixture.superuser_pool().expect("superuser pool");
    let mut tenants = vec![fixture.data_tenant_id()];
    for n in 1..50 {
        let slug = format!("quiet-{n}");
        tenants.push(
            fixture
                .seed_additional_tenant(&slug)
                .await
                .expect("a tenant"),
        );
    }
    tenants.sort_unstable_by_key(DataTenantId::as_uuid);
    for (tenant, jobs) in tenants.iter().zip([50, 1].into_iter().chain([1; 48])) {
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys and triggers");
        sqlx::query(
            "INSERT INTO wyrd.verification_queue (
                 execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                 origin, sub_principal_id, act_principal_id, authority, status, result_id,
                 attempts, max_attempts, created_at, updated_at, settled_at,
                 accepted_revision, accepted_digest, admission_at, publication_pending)
             SELECT id, $1, id, '1.0.0', id, 'manual', id, id,
                    $3, 'completed', id, 1, 3, now(), now(),
                    now() - INTERVAL '5 minutes', 1, sha256('end'), now(), false
               FROM unnest($2::uuid[]) AS id",
        )
        .bind(tenant.as_uuid())
        .bind((0..jobs).map(|_| Uuid::now_v7()).collect::<Vec<_>>())
        .bind(sqlx::types::Json(authority(&actor(*tenant))))
        .execute(&mut *seed)
        .await
        .expect("the queue seeds");
        seed.commit().await.expect("seed commits");
    }
    let measured = || tracing::info_span!("measured");

    let mut found: Vec<SettledTenant> = Vec::new();
    for limit in [1, 50] {
        capture.take();
        let page = queue
            .settled_tenants(&operator, found.last().map(|last| last.tenant), limit)
            .instrument(measured())
            .await
            .expect("discovery runs");
        assert_eq!(capture.take().len(), 1, "up to {limit} tenants");
        found.extend(page);
    }
    let listed: Vec<_> = found.iter().rev().map(|found| found.tenant).collect();
    assert_eq!(listed, tenants, "every quiet tenant, once and in order");

    let mut foreign = Vec::new();
    for (SettledTenant { tenant, through }, jobs) in found.iter().rev().zip([50, 1]) {
        let postgres = fixture.wyrd_postgres();
        let mut conn = postgres.tenant_conn(*tenant).await.expect("a connection");
        capture.take();
        let page: SettledPage = queue
            .settled_jobs(&mut conn, None, *through, 50)
            .instrument(measured())
            .await
            .expect("the page reads");
        assert_eq!((page.jobs.len(), capture.take().len()), (jobs, 1));
        let own: Vec<_> = page.jobs.iter().map(proven).collect();
        let first = own[0].execution_id;
        let bounded = queue.settled_jobs(&mut conn, None, first, 50).await;
        let bounded = bounded.expect("the page reads").jobs;
        assert_eq!(bounded.len(), 1, "nothing after the bound is listed");
        capture.take();
        let listed: Vec<_> = foreign.iter().chain(&own).copied().collect();
        let Removal {
            mut removed,
            deferred,
        } = queue
            .remove_settled(&mut conn, &listed)
            .instrument(measured())
            .await
            .expect("the removal runs");
        assert_eq!(capture.take().len(), 1, "{jobs} jobs");
        removed.sort_unstable_by_key(ExecutionId::as_uuid);
        let expected: Vec<_> = own.iter().map(|job| job.execution_id).collect();
        assert_eq!(removed, expected, "its own jobs alone");
        assert_eq!(deferred, [], "nor does it see another's");
        // Rolled back, so the next tenant could reach them.
        drop(conn);
        foreign = own;
    }
}
