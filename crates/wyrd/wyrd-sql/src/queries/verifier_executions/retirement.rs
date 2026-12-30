//! Removal of settled jobs the queue no longer needs.
//!
//! A page lists settled jobs with what still holds each here. The caller
//! proves the free ones published outside any transaction and then removes
//! them in another, which rechecks everything the queue itself decides. Neither
//! statement asks who produced a job: producers keep their own decisions, and
//! only a submission key still mapped to the job goes with it.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::time::Duration;

use sqlx::Error as SqlxError;
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::ExecutionId;

use super::publication::{PendingRow, lifecycles_sql};
use super::{PendingLifecycle, PublishedLifecycle, VerifierExecutionQueue, stored, timed};
use crate::{OperatorPool, TenantConn};

/// List the `$2` tenants before `$1` with a settled job, each with its last
/// settled execution, walking the settled index back one tenant at a time, so it
/// costs the tenants listed and never the rows they hold.
const SETTLED_TENANTS_SQL: &str = r"
    WITH RECURSIVE listed(tenant, through) AS (
        (SELECT data_tenant_id, execution_id FROM wyrd.verification_queue
          WHERE settled_at IS NOT NULL AND data_tenant_id < $1
          ORDER BY data_tenant_id DESC, execution_id DESC LIMIT 1)
        UNION ALL
        SELECT q.data_tenant_id, q.execution_id
          FROM listed p
         CROSS JOIN LATERAL (
               SELECT data_tenant_id, execution_id FROM wyrd.verification_queue
                WHERE settled_at IS NOT NULL AND data_tenant_id < p.tenant
                ORDER BY data_tenant_id DESC, execution_id DESC LIMIT 1) q
    )
    SELECT tenant, through FROM listed LIMIT $2
";

/// Read the tenant's next `$3` settled jobs after `$1` up to `$2`, each with its age
/// since settlement and whether that is under five minutes. No row is locked.
const SETTLED_SQL: &str = lifecycles_sql!(
    r",
           EXTRACT(EPOCH FROM statement_timestamp() - q.settled_at)::float8 AS age,
           q.settled_at + INTERVAL '5 minutes' > statement_timestamp() AS recent,
           q.publication_pending",
    "     WHERE q.settled_at IS NOT NULL AND q.execution_id > $1 AND q.execution_id <= $2
     ORDER BY q.execution_id
     LIMIT $3
"
);

/// Remove each listed job `$1` that still holds the proven version `$2`,
/// ended at least five minutes ago, is not leased and has nothing left to
/// publish. Rows are locked in `execution_id` order, as every other writer of
/// several rows does; one another writer holds now is left for the next sweep.
/// Returns each listed job still queued when the statement began, and whether
/// this removed it.
///
/// The age is the exact complement of the time a submission key names its
/// job, so no key is dropped while a retry may still use it.
///
/// ponytail: the cascade locks key rows after their jobs, and a batch taking
/// over two expired keys can meet it in the other order. PostgreSQL then
/// aborts one side, which its owner repeats.
const REMOVE_SQL: &str = r"
    WITH retired AS MATERIALIZED (
        SELECT r.execution_id
          FROM (SELECT * FROM unnest($1::uuid[], $2::bigint[])
                    AS u(execution_id, lifecycle_version)
                 ORDER BY u.execution_id) r
         CROSS JOIN LATERAL (
               SELECT q.lifecycle_version, q.status, q.settled_at,
                      q.lease_expires_at, q.publication_pending
                 FROM wyrd.verification_queue q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE SKIP LOCKED) q
         WHERE q.lifecycle_version = r.lifecycle_version
           AND q.status IN ('completed', 'cancelled', 'timed_out', 'errored')
           AND q.settled_at + INTERVAL '5 minutes' <= statement_timestamp()
           AND q.lease_expires_at IS NULL
           AND NOT q.publication_pending
    ), removed AS (
        DELETE FROM wyrd.verification_queue q
         USING retired
         WHERE q.execution_id = retired.execution_id
           AND q.execution_id = ANY($1::uuid[])
        RETURNING q.execution_id
    )
    SELECT q.execution_id,
           EXISTS (SELECT FROM removed r WHERE r.execution_id = q.execution_id) AS removed
      FROM wyrd.verification_queue q
     WHERE q.execution_id = ANY($1::uuid[])
";

/// A tenant with settled jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettledTenant {
    /// The tenant.
    pub tenant: DataTenantId,
    /// Its last settled execution when it was listed. A sweep that stops here
    /// ends, however many more settle meanwhile.
    pub through: ExecutionId,
}

/// What became of the jobs a removal named that were still queued.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removal {
    /// Those it removed.
    pub removed: Vec<ExecutionId>,
    /// Those it left, because another writer held the row or the row no longer
    /// allows it.
    pub deferred: Vec<ExecutionId>,
}

/// What still holds a settled job in the queue, by its row alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettledHold {
    /// It settled less than five minutes ago.
    Recent,
    /// Its last version is not acknowledged as published.
    Unpublished,
}

/// One settled job.
#[derive(Debug, Clone, PartialEq)]
pub struct SettledJob {
    /// The version its row holds.
    pub lifecycle: PendingLifecycle,
    /// How long ago it settled.
    pub age: Duration,
    /// What holds it; `None` when only the proof of its publication is left.
    pub hold: Option<SettledHold>,
}

/// One page of a tenant's settled jobs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettledPage {
    /// The tenant's active SYSTEM principal; `None` when it has none or the
    /// page is empty.
    pub system: Option<PrincipalId>,
    /// The jobs, by execution.
    pub jobs: Vec<SettledJob>,
}

/// One row of [`SETTLED_SQL`].
#[derive(sqlx::FromRow)]
struct SettledRow {
    /// Its committed version.
    #[sqlx(flatten)]
    lifecycle: PendingRow,
    /// Seconds since settlement.
    age: f64,
    /// Whether that is under five minutes.
    recent: bool,
    /// Whether its version still waits to be published.
    publication_pending: bool,
}

impl SettledRow {
    /// The typed job the row holds.
    ///
    /// # Errors
    /// As [`PendingRow::decode`].
    fn decode(self) -> Result<SettledJob, SqlxError> {
        Ok(SettledJob {
            lifecycle: self.lifecycle.decode()?,
            age: Duration::try_from_secs_f64(self.age).unwrap_or_default(),
            hold: if self.recent {
                Some(SettledHold::Recent)
            } else {
                self.publication_pending.then_some(SettledHold::Unpublished)
            },
        })
    }
}

impl VerifierExecutionQueue {
    /// List, in one statement, up to `limit` tenants that have any settled
    /// job, in descending order from just below `before`, or from the last.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored tenant key is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.retirement.tenants", limit))]
    // tenant-isolation: cross-tenant OperatorPool
    pub async fn settled_tenants(
        &self,
        operator: &OperatorPool,
        before: Option<DataTenantId>,
        limit: u32,
    ) -> Result<Vec<SettledTenant>, SqlxError> {
        timed("retirement_scan", async {
            let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(SETTLED_TENANTS_SQL)
                .bind(before.map_or(Uuid::max(), |before| before.as_uuid()))
                .bind(i64::from(limit))
                .fetch_all(operator.pool())
                .await?;
            rows.into_iter()
                .map(|(tenant, through)| {
                    Ok(SettledTenant {
                        tenant: stored(DataTenantId::new(tenant))?,
                        through: stored(ExecutionId::new(through))?,
                    })
                })
                .collect()
        })
        .await
    }

    /// Read, in one statement, up to `limit` of the tenant's settled jobs
    /// after execution `after`, or from the first, up to `through`, held ones
    /// included.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored value is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.retirement.page", limit))]
    pub async fn settled_jobs(
        &self,
        conn: &mut TenantConn<'_>,
        after: Option<ExecutionId>,
        through: ExecutionId,
        limit: u32,
    ) -> Result<SettledPage, SqlxError> {
        timed("retirement_page", async {
            let rows: Vec<SettledRow> = sqlx::query_as(SETTLED_SQL)
                .bind(after.map_or(Uuid::nil(), |after| after.as_uuid()))
                .bind(through.as_uuid())
                .bind(i64::from(limit))
                .fetch_all(&mut **conn.transaction())
                .await?;
            Ok(SettledPage {
                system: rows.first().and_then(|row| row.lifecycle.system()),
                jobs: rows
                    .into_iter()
                    .map(SettledRow::decode)
                    .collect::<Result<_, _>>()?,
            })
        })
        .await
    }

    /// Remove, in one statement, each of `proven` whose row still holds that
    /// version and nothing holds the job. One already gone is neither removed nor
    /// deferred, so a repeat after a lost reply removes nothing else.
    ///
    /// # Errors
    /// Returns the database error when the removal fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.retirement.remove", jobs = proven.len()))]
    pub async fn remove_settled(
        &self,
        conn: &mut TenantConn<'_>,
        proven: &[PublishedLifecycle],
    ) -> Result<Removal, SqlxError> {
        timed("retirement_remove", async {
            let ids: Vec<_> = proven
                .iter()
                .map(|job| job.execution_id.as_uuid())
                .collect();
            let versions: Vec<_> = proven.iter().map(|job| job.version).collect();
            let rows: Vec<(Uuid, bool)> = sqlx::query_as(REMOVE_SQL)
                .bind(ids)
                .bind(versions)
                .fetch_all(&mut **conn.transaction())
                .await?;
            let mut removal = Removal::default();
            for (execution, removed) in rows {
                let execution = stored(ExecutionId::new(execution))?;
                if removed {
                    removal.removed.push(execution);
                } else {
                    removal.deferred.push(execution);
                }
            }
            Ok(removal)
        })
        .await
    }
}

/// Postgres-backed plan checks, skipped by the fast lanes.
#[cfg(test)]
mod pg_tests {
    use sqlx::AssertSqlSafe;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::super::publication::pg_tests::{explained, reads_only};
    use super::{REMOVE_SQL, SETTLED_SQL, SETTLED_TENANTS_SQL};

    /// Jobs one tenant has ended and another still has to run.
    const SEEDED: i32 = 50_000;

    /// Discovery, a page and a removal reach the queue only through an index,
    /// read no more than they return, and neither sort nor scan it, whether a
    /// tenant's many jobs have all ended or only a few after a backlog that
    /// has not.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan reads more than its page.
    #[tokio::test]
    async fn retirement_reads_only_its_page() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let other = fixture
            .seed_additional_tenant("other-tenant")
            .await
            .expect("second tenant");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        // The backlog comes before every job of its tenant that ended.
        let sparse = fixture.data_tenant_id();
        for (tenant, ended, jobs) in [
            (other, true, SEEDED),
            (sparse, false, SEEDED),
            (sparse, true, 60),
        ] {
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
                     accepted_revision, accepted_digest, admission_at, publication_pending,
                     next_attempt_at)
                 SELECT overlay(gen_random_uuid()::text PLACING CASE WHEN $4 THEN 'f' ELSE '0' END
                                FROM 1 FOR 1)::uuid,
                        $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                        'manual', $2, $2, '{}', CASE WHEN $4 THEN 'completed' ELSE 'pending' END,
                        CASE WHEN $4 THEN gen_random_uuid() END, 1, 3, now(), now(),
                        CASE WHEN $4 THEN now() - INTERVAL '1 hour' END,
                        1, sha256(g::text::bytea), now(), false,
                        CASE WHEN NOT $4 THEN now() END
                   FROM generate_series(1, $3) AS g",
            )
            .bind(tenant.as_uuid())
            .bind(Uuid::now_v7())
            .bind(jobs)
            .bind(ended)
            .execute(&mut *seed)
            .await
            .expect("the queue seeds");
            seed.commit().await.expect("seed commits");
        }
        sqlx::query("ANALYZE wyrd.verification_queue")
            .execute(&superuser)
            .await
            .expect("the queue analyzes");

        let explain = |sql: &str| AssertSqlSafe(format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"));
        let settled = ["verification_queue_settled"];
        let unique = [
            "verifier_runs_pkey",
            "verifier_runs_data_tenant_id_run_id_key",
        ];
        let operator = fixture
            .wyrd_postgres()
            .operator_pool()
            .expect("operator pool");
        let tenants = explained(
            operator.pool(),
            sqlx::query_as(explain(SETTLED_TENANTS_SQL))
                .bind(Uuid::max())
                .bind(50_i64),
        )
        .await;
        reads_only(&tenants, 2.0, &settled);

        for tenant in [other, sparse] {
            let postgres = fixture.wyrd_postgres();
            let mut conn = postgres.tenant_conn(tenant).await.expect("a connection");
            let page = explained(
                &mut **conn.transaction(),
                sqlx::query_as(explain(SETTLED_SQL))
                    .bind(Uuid::nil())
                    .bind(Uuid::max())
                    .bind(50_i64),
            )
            .await;
            reads_only(&page, 50.0, &settled);

            let listed: Vec<Uuid> = sqlx::query_scalar(
                "SELECT execution_id FROM wyrd.verification_queue \
                 WHERE settled_at IS NOT NULL LIMIT 50",
            )
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("a group reads");
            let removal = explained(
                &mut **conn.transaction(),
                sqlx::query_as(explain(REMOVE_SQL))
                    .bind(&listed)
                    .bind(vec![1_i64; listed.len()]),
            )
            .await;
            reads_only(&removal, 50.0, &unique);
        }
    }
}
