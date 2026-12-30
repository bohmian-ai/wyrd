//! Pending lifecycle publication: the committed lifecycle versions discovery
//! has not been told about, and the clear of one Scribe acknowledged.
//!
//! The `verification_progress` migration's trigger is the only writer of a
//! version and of its pending mark. These statements page what is marked and
//! clear a mark only while the acknowledged version is still the current one.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use sqlx::Error as SqlxError;
use sqlx::types::Json;
use uuid::Uuid;
use wyrd_runtime::AcceptedAuthority;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, PrincipalId};
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, GroupId, VerificationResultId};
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::{
    DriftWindow, FrozenTarget, VerificationError, VerificationExecutionStatus,
};

use super::{
    ExecutionOrigin, ProgressPointer, VerifierExecutionQueue, fixed_width, frozen_trigger, stored,
    timed,
};
use crate::{OperatorPool, TenantConn};

/// List every tenant with an unpublished lifecycle version, walking
/// `verification_queue_publication_pending` one distinct tenant at a time, so
/// it costs the tenants waiting and never the rows they hold.
const PENDING_TENANTS_SQL: &str = r"
    WITH RECURSIVE pending(tenant) AS (
        (SELECT data_tenant_id FROM wyrd.verification_queue
          WHERE publication_pending
          ORDER BY data_tenant_id LIMIT 1)
        UNION ALL
        SELECT (SELECT q.data_tenant_id FROM wyrd.verification_queue q
                 WHERE q.publication_pending AND q.data_tenant_id > p.tenant
                 ORDER BY q.data_tenant_id LIMIT 1)
          FROM pending p
         WHERE p.tenant IS NOT NULL
    )
    SELECT tenant FROM pending WHERE tenant IS NOT NULL
";

/// A selection of queue rows as the lifecycle versions they hold, beside any
/// `$more` columns.
macro_rules! lifecycles_sql {
    ($which:literal) => {
        lifecycles_sql!("", $which)
    };
    ($more:literal, $which:literal) => {
        concat!(
            r"
    SELECT q.execution_id, q.admission_at, q.lifecycle_version, q.origin, q.status,
           q.updated_at, q.verifier_card_uid, q.verifier_version, q.card_uid,
           q.owner_card_uid, q.authority, q.binding_id, q.group_id,
           q.trigger_uid, q.trigger_digest, q.window_start, q.window_end, q.run_id,
           q.sub_principal_id, q.act_principal_id, q.deployment_environment,
           q.accepted_revision, q.accepted_digest, q.error, q.result_id,
           (SELECT a.id FROM wyrd.auth_service_accounts a
             WHERE a.principal_kind = 'system' AND a.status = 'active') AS system_id",
            $more,
            r"
      FROM wyrd.verification_queue q
",
            $which
        )
    };
}

pub(super) use lifecycles_sql;

/// Read the tenant's next `$2` unpublished executions after `$1`, each with
/// everything its row records and the tenant's SYSTEM principal, which reads
/// the selected histories. No row is locked: publishing one twice repeats it.
const PENDING_SQL: &str = lifecycles_sql!(
    "     WHERE q.publication_pending AND q.execution_id > $1
     ORDER BY q.execution_id
     LIMIT $2
"
);

/// The current lifecycle version of each listed execution `$1` still queued,
/// published or not.
pub(super) const CURRENT_SQL: &str = lifecycles_sql!(
    "     WHERE q.execution_id = ANY($1::uuid[])
"
);

/// Clear the pending mark of each listed execution `$1` whose current version
/// is still the acknowledged one `$2`. Rows are locked in `execution_id`
/// order, as every other writer of several rows does; one that moved on, or
/// was already cleared, is left alone and returns nothing.
const CLEAR_SQL: &str = r"
    WITH published AS MATERIALIZED (
        SELECT r.execution_id
          FROM (SELECT * FROM unnest($1::uuid[], $2::bigint[])
                    AS u(execution_id, lifecycle_version)
                 ORDER BY u.execution_id) r
         CROSS JOIN LATERAL (
               SELECT q.publication_pending, q.lifecycle_version
                 FROM wyrd.verification_queue q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE) q
         WHERE q.publication_pending AND q.lifecycle_version = r.lifecycle_version
    )
    UPDATE wyrd.verification_queue q
       SET publication_pending = false
      FROM published
     WHERE q.execution_id = published.execution_id
       AND q.execution_id = ANY($1::uuid[])
    RETURNING q.execution_id, q.lifecycle_version
";

/// One committed lifecycle version not yet published, as its queue row holds
/// it. The row names what a terminal version selected; its verdict and timing
/// stay in the selected history.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingLifecycle {
    /// The execution.
    pub execution_id: ExecutionId,
    /// The admission instant its Bifrost rows are stored under.
    pub admission_at: DateTime<Utc>,
    /// The committed version.
    pub version: i64,
    /// What admitted it.
    pub origin: ExecutionOrigin,
    /// The status that version recorded.
    pub status: VerificationExecutionStatus,
    /// When that version took effect.
    pub effective_at: DateTime<Utc>,
    /// The Verifier.
    pub verifier_card_uid: CardUid,
    /// Its exact version.
    pub verifier_version: String,
    /// The trusted parent: the Card verified.
    pub card_uid: CardUid,
    /// The owning Service: the binding's owner, else the accepted caller's
    /// owning root.
    pub owner_card_uid: Option<CardUid>,
    /// The binding that activated it.
    pub binding_id: Option<BindingId>,
    /// The caller group it belongs to.
    pub group_id: Option<GroupId>,
    /// The Trigger frozen when it was activated.
    pub trigger: Option<FrozenTarget>,
    /// The scheduled window.
    pub window: Option<DriftWindow>,
    /// The application Run.
    pub run_id: Option<RunId>,
    /// Who it serves and who accepted it.
    pub attribution: Attribution,
    /// Its accepted deployment environment tag.
    pub deployment_environment: Option<String>,
    /// The selected history revision; `None` for one never activated.
    pub selected: Option<ProgressPointer>,
    /// The sanitized error, which a retried execution has too.
    pub error: Option<VerificationError>,
    /// The result a completed execution settled with.
    pub result_id: Option<VerificationResultId>,
}

/// One page of a tenant's unpublished versions.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingPage {
    /// The tenant's active SYSTEM principal; `None` when it has none or the
    /// page is empty.
    pub system: Option<PrincipalId>,
    /// The versions, by execution.
    pub rows: Vec<PendingLifecycle>,
}

/// One lifecycle version Scribe acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedLifecycle {
    /// The execution.
    pub execution_id: ExecutionId,
    /// The acknowledged version.
    pub version: i64,
}

impl VerifierExecutionQueue {
    /// List every tenant with an unpublished lifecycle version.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored tenant key is malformed.
    // tenant-isolation: cross-tenant OperatorPool
    pub async fn tenants_with_pending_publications(
        &self,
        operator: &OperatorPool,
    ) -> Result<Vec<DataTenantId>, SqlxError> {
        timed("publication_scan", async {
            let rows: Vec<Uuid> = sqlx::query_scalar(PENDING_TENANTS_SQL)
                .fetch_all(operator.pool())
                .await?;
            rows.into_iter()
                .map(|tenant| stored(DataTenantId::new(tenant)))
                .collect()
        })
        .await
    }

    /// Read, in one statement, up to `limit` of the tenant's unpublished
    /// versions after execution `after`, or from the first.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored value is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.publication.page", limit))]
    pub async fn pending_publications(
        &self,
        conn: &mut TenantConn<'_>,
        after: Option<ExecutionId>,
        limit: u32,
    ) -> Result<PendingPage, SqlxError> {
        timed("publication_page", async {
            let rows: Vec<PendingRow> = sqlx::query_as(PENDING_SQL)
                .bind(after.map_or(Uuid::nil(), |after| after.as_uuid()))
                .bind(i64::from(limit))
                .fetch_all(&mut **conn.transaction())
                .await?;
            PendingRow::page(rows)
        })
        .await
    }

    /// Read, in one statement, the current version of each of `executions`
    /// the queue holds; one it does not hold returns none.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored value is malformed.
    pub async fn current_lifecycles(
        &self,
        conn: &mut TenantConn<'_>,
        executions: &[ExecutionId],
    ) -> Result<PendingPage, SqlxError> {
        timed("current_lifecycles", async {
            let ids: Vec<Uuid> = executions.iter().map(ExecutionId::as_uuid).collect();
            let rows: Vec<PendingRow> = sqlx::query_as(CURRENT_SQL)
                .bind(ids)
                .fetch_all(&mut **conn.transaction())
                .await?;
            PendingRow::page(rows)
        })
        .await
    }

    /// Clear the pending mark of each of `published` in one statement,
    /// returning in order whether its version was still the current one.
    ///
    /// A version superseded since stays pending under its successor, so a
    /// late acknowledgement never hides newer work.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.publication.clear", versions = published.len()))]
    pub async fn clear_publications(
        &self,
        conn: &mut TenantConn<'_>,
        published: &[PublishedLifecycle],
    ) -> Result<Vec<bool>, SqlxError> {
        timed("publication_clear", async {
            let cleared: HashSet<(Uuid, i64)> = sqlx::query_as(CLEAR_SQL)
                .bind(
                    published
                        .iter()
                        .map(|version| version.execution_id.as_uuid())
                        .collect::<Vec<_>>(),
                )
                .bind(
                    published
                        .iter()
                        .map(|version| version.version)
                        .collect::<Vec<_>>(),
                )
                .fetch_all(&mut **conn.transaction())
                .await?
                .into_iter()
                .collect();
            Ok(published
                .iter()
                .map(|version| cleared.contains(&(version.execution_id.as_uuid(), version.version)))
                .collect())
        })
        .await
    }
}

/// The columns `lifecycles_sql!` selects of one row.
#[derive(sqlx::FromRow)]
pub(super) struct PendingRow {
    /// Execution identity.
    execution_id: Uuid,
    /// Admission instant.
    admission_at: DateTime<Utc>,
    /// Committed version.
    lifecycle_version: i64,
    /// Stored origin.
    origin: String,
    /// Stored status.
    status: String,
    /// When the version took effect.
    updated_at: DateTime<Utc>,
    /// The Verifier.
    verifier_card_uid: Uuid,
    /// Its exact version.
    verifier_version: String,
    /// The Card verified.
    card_uid: Uuid,
    /// The binding's owner.
    owner_card_uid: Option<Uuid>,
    /// The accepted authority, whose owning root an unbound execution serves;
    /// `None` for one refused at admission, which accepted none.
    authority: Option<Json<AcceptedAuthority>>,
    /// The binding.
    binding_id: Option<Uuid>,
    /// The caller group.
    group_id: Option<String>,
    /// Trigger Card of the binding.
    trigger_uid: Option<Uuid>,
    /// Digest of its inline Trigger.
    trigger_digest: Option<String>,
    /// Scheduled window start.
    window_start: Option<DateTime<Utc>>,
    /// Scheduled window end.
    window_end: Option<DateTime<Utc>>,
    /// Application Run.
    run_id: Option<String>,
    /// Subject principal.
    sub_principal_id: Uuid,
    /// Actor principal.
    act_principal_id: Uuid,
    /// Accepted deployment environment tag.
    deployment_environment: Option<String>,
    /// Selected revision.
    accepted_revision: Option<i64>,
    /// Selected digest.
    accepted_digest: Option<Vec<u8>>,
    /// Stored error.
    error: Option<Json<VerificationError>>,
    /// Settled result.
    result_id: Option<Uuid>,
    /// The tenant's SYSTEM principal.
    system_id: Option<Uuid>,
}

impl PendingRow {
    /// The tenant's active SYSTEM principal, when it has one.
    pub(super) fn system(&self) -> Option<PrincipalId> {
        self.system_id.map(PrincipalId::new)
    }

    /// The page `rows` make.
    ///
    /// # Errors
    /// As [`Self::decode`].
    fn page(rows: Vec<Self>) -> Result<PendingPage, SqlxError> {
        Ok(PendingPage {
            system: rows.first().and_then(Self::system),
            rows: rows
                .into_iter()
                .map(Self::decode)
                .collect::<Result<_, _>>()?,
        })
    }

    /// The typed version the row holds.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] when a stored identity, origin, status or
    /// digest is malformed.
    pub(super) fn decode(self) -> Result<PendingLifecycle, SqlxError> {
        let owner = self
            .owner_card_uid
            .map(|uid| stored(CardUid::from_uuid(uid)))
            .transpose()?;
        let selected = match (self.accepted_revision, self.accepted_digest) {
            (Some(revision), Some(digest)) => Some(ProgressPointer {
                revision,
                digest: fixed_width(digest)?,
            }),
            _ => None,
        };
        Ok(PendingLifecycle {
            execution_id: stored(ExecutionId::new(self.execution_id))?,
            admission_at: self.admission_at,
            version: self.lifecycle_version,
            origin: self.origin.into(),
            status: stored(self.status.parse())?,
            effective_at: self.updated_at,
            verifier_card_uid: stored(CardUid::from_uuid(self.verifier_card_uid))?,
            verifier_version: self.verifier_version,
            card_uid: stored(CardUid::from_uuid(self.card_uid))?,
            owner_card_uid: owner.or_else(|| self.authority?.0.owning_root().cloned()),
            binding_id: self
                .binding_id
                .map(|id| stored(BindingId::new(id)))
                .transpose()?,
            group_id: self
                .group_id
                .map(|id| stored(GroupId::new(id)))
                .transpose()?,
            trigger: frozen_trigger(self.trigger_uid, self.trigger_digest)?,
            window: self
                .window_start
                .zip(self.window_end)
                .map(|(start, end)| DriftWindow { start, end }),
            run_id: self.run_id.map(RunId::from_string),
            attribution: Attribution::new(
                PrincipalId::new(self.sub_principal_id),
                PrincipalId::new(self.act_principal_id),
            ),
            deployment_environment: self.deployment_environment,
            selected,
            error: self.error.map(|Json(error)| error),
            result_id: self
                .result_id
                .map(|id| stored(VerificationResultId::new(id)))
                .transpose()?,
        })
    }
}

/// Postgres-backed plan checks, skipped by the fast lanes.
#[cfg(test)]
pub(super) mod pg_tests {
    use serde_json::Value;
    use sqlx::types::Json;
    use sqlx::{AssertSqlSafe, Executor, Postgres};
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_nodes};

    use super::{CLEAR_SQL, PENDING_SQL, PENDING_TENANTS_SQL};

    /// Rows each of two tenants holds, one in a hundred pending.
    const SEEDED: i32 = 50_000;

    /// The plan of `sql`, whose arguments `query` binds, run to its end.
    ///
    /// # Panics
    /// Panics when it does not explain.
    pub(in super::super) async fn explained<'c, 'q>(
        connection: impl Executor<'c, Database = Postgres>,
        query: sqlx::query::QueryAs<'q, Postgres, (Json<Value>,), sqlx::postgres::PgArguments>,
    ) -> Value {
        let (Json(plan),) = query
            .fetch_one(connection)
            .await
            .expect("the statement explains");
        plan
    }

    /// Discovery, a page and a clear read the queue only through an index:
    /// discovery and the page through the partial index of pending rows, and
    /// none reads a published row, sorts the queue or scans it, though each
    /// tenant holds a hundred times what is pending.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan reads more than its page.
    #[tokio::test]
    async fn publication_reads_only_pending_rows() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let other = fixture
            .seed_additional_tenant("other-tenant")
            .await
            .expect("second tenant");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        for tenant in [fixture.data_tenant_id(), other] {
            let mut seed = superuser.begin().await.expect("seed transaction");
            sqlx::query("SET LOCAL session_replication_role = replica")
                .execute(&mut *seed)
                .await
                .expect("seeding skips foreign keys and triggers");
            sqlx::query(
                "INSERT INTO wyrd.verification_queue (
                     execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                     origin, sub_principal_id, act_principal_id, authority, status, attempts,
                     max_attempts, lease_token, lease_expires_at, created_at, updated_at,
                     accepted_revision, accepted_digest, admission_at, publication_pending)
                 SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                        'manual', $2, $2, '{}', 'running', 1, 3, gen_random_uuid(),
                        now() + INTERVAL '1 hour', now(), now(), 0, sha256(g::text::bytea), now(),
                        g % 100 = 0
                   FROM generate_series(1, $3) AS g",
            )
            .bind(tenant.as_uuid())
            .bind(Uuid::now_v7())
            .bind(SEEDED)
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
        let operator = fixture
            .wyrd_postgres()
            .operator_pool()
            .expect("operator pool");
        let tenants = explained(
            operator.pool(),
            sqlx::query_as(explain(PENDING_TENANTS_SQL)),
        )
        .await;
        reads_only(&tenants, 2.0, &["verification_queue_publication_pending"]);

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let page = explained(
            &mut **conn.transaction(),
            sqlx::query_as(explain(PENDING_SQL))
                .bind(Uuid::nil())
                .bind(50_i64),
        )
        .await;
        reads_only(&page, 50.0, &["verification_queue_publication_pending"]);

        let pending: Vec<Uuid> = sqlx::query_scalar(
            "SELECT execution_id FROM wyrd.verification_queue WHERE publication_pending LIMIT 50",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("a group reads");
        let clear = explained(
            &mut **conn.transaction(),
            sqlx::query_as(explain(CLEAR_SQL))
                .bind(&pending)
                .bind(vec![1_i64; pending.len()]),
        )
        .await;
        // Either unique index finds one execution of the tenant exactly.
        let unique = [
            "verifier_runs_pkey",
            "verifier_runs_data_tenant_id_run_id_key",
        ];
        reads_only(&clear, 50.0, &unique);
    }

    /// Check that `plan` returned `rows`, reading the queue only through
    /// one of `indexes`, keeping every row it read and sorting none of them.
    ///
    /// # Panics
    /// Panics when it does not.
    pub(in super::super) fn reads_only(plan: &Value, rows: f64, indexes: &[&str]) {
        assert_eq!(
            plan[0]["Plan"]["Actual Rows"].as_f64(),
            Some(rows),
            "the rows are found: {plan}"
        );
        let nodes = plan_nodes(plan);
        let reads: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node["Relation Name"] == "verification_queue" && node["Node Type"] != "ModifyTable"
            })
            .collect();
        assert!(!reads.is_empty(), "the plan reads the queue: {plan}");
        for read in reads {
            assert!(
                ["Index Scan", "Index Only Scan"]
                    .contains(&read["Node Type"].as_str().unwrap_or_default()),
                "in {plan}"
            );
            assert!(
                indexes.contains(&read["Index Name"].as_str().unwrap_or_default()),
                "in {plan}"
            );
            assert!(
                read["Rows Removed by Filter"].as_f64().unwrap_or_default() == 0.0,
                "in {plan}"
            );
            let read = read["Actual Rows"].as_f64().expect("counted rows")
                * read["Actual Loops"].as_f64().expect("counted loops");
            assert!(read <= rows, "a read outgrows its page: {plan}");
        }
        for sort in nodes.iter().filter(|node| node["Node Type"] == "Sort") {
            assert_eq!(
                sort["Plans"][0]["Node Type"], "Function Scan",
                "only the listed executions are ordered: {plan}"
            );
        }
    }
}
