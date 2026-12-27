//! Selected progress: the one Bifrost history revision each execution may
//! resume, and the fenced advance and reconciliation of it.
//!
//! The queue row holds only the pointer: a revision number and the digest of
//! its history. `verification_progress` installs the columns, and the relation
//! name, these statements use.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use sqlx::{AssertSqlSafe, Error as SqlxError, SqlSafeStr as _, SqlStr};
use uuid::Uuid;

use super::{EnqueueRefusal, ExecutionLease, VerifierExecutionQueue, fixed_width, timed};
use crate::TenantConn;

/// [`super::INSERT_SUBMISSIONS_SQL`] on `wyrd.verification_queue`: each
/// admitted row also selects its acknowledged input, `$17`, as revision zero
/// and keeps its admission instant, `$18`. A row settled `errored` here was
/// never activated, so it selects nothing.
pub(super) const INSERT_SUBMISSIONS_SQL: &str = r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, run_id,
        sub_principal_id, act_principal_id, authority, cause_trace_id, cause_span_id,
        idempotency_key, request_sha256, status, error, max_attempts,
        next_attempt_at, settled_at, created_at, updated_at, cause_sampled, group_id,
        deployment_environment, accepted_revision, accepted_digest, admission_at
    )
    SELECT r.execution_id, wyrd.current_tenant(), v.card_uid, v.version, s.card_uid,
           'manual', r.run_id,
           r.sub_principal_id, r.act_principal_id, r.authority, r.cause_trace_id,
           r.cause_span_id, r.idempotency_key, r.request_sha256,
           CASE WHEN r.error IS NULL THEN 'pending' ELSE 'errored' END, r.error, $15,
           CASE WHEN r.error IS NULL THEN statement_timestamp() END,
           CASE WHEN r.error IS NOT NULL THEN statement_timestamp() END,
           statement_timestamp(), statement_timestamp(), r.cause_sampled, r.group_id,
           r.deployment_environment,
           CASE WHEN r.error IS NULL THEN 0 END,
           CASE WHEN r.error IS NULL THEN r.input_digest END, r.admission_at
      FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::text[], $5::uuid[],
                  $6::uuid[], $7::jsonb[], $8::bytea[], $9::bytea[], $10::text[],
                  $11::bytea[], $12::jsonb[], $13::bool[], $14::text[], $16::text[],
                  $17::bytea[], $18::timestamptz[])
           AS r(execution_id, verifier_card_uid, card_uid, run_id, sub_principal_id, act_principal_id, authority,
                cause_trace_id, cause_span_id, idempotency_key, request_sha256,
                error, cause_sampled, group_id, deployment_environment, input_digest, admission_at)
      JOIN wyrd.cards v ON v.card_uid = r.verifier_card_uid
      JOIN wyrd.cards s ON s.card_uid = r.card_uid
    ON CONFLICT DO NOTHING
";

/// [`super::INSERT_SCHEDULED_SQL`] on `wyrd.verification_queue`: the admitted
/// row also selects its acknowledged input, `$16`, as revision zero and keeps
/// its admission instant, `$17`.
pub(super) const INSERT_SCHEDULED_SQL: &str = r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        window_start, window_end, sub_principal_id, act_principal_id, authority,
        max_attempts, next_attempt_at, created_at, updated_at,
        accepted_revision, accepted_digest, admission_at
    )
    SELECT $1, wyrd.current_tenant(), $2, $3, $4, 'schedule', $5, $6, $7, $8, $9,
           $10, $11, $12, $13, $14, $15,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           0, $16, $17
     WHERE EXISTS (SELECT 1 FROM wyrd.verification_bindings WHERE binding_id = $6)
    ON CONFLICT DO NOTHING
    RETURNING execution_id
";

/// [`super::INSERT_GROUP_SQL`] on `wyrd.verification_queue`: the admitted row
/// also selects its acknowledged input, `$16`, as revision zero and keeps its
/// admission instant, `$17`.
pub(super) const INSERT_GROUP_SQL: &str = r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        group_id, group_snapshot_sha256,
        sub_principal_id, act_principal_id, authority,
        max_attempts, next_attempt_at, created_at, updated_at,
        accepted_revision, accepted_digest, admission_at
    )
    SELECT $1, wyrd.current_tenant(), $2, $3, $4, 'group', $5, $6, $7, $8, $9,
           $10, $11, $12, $13, $14, $15,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           0, $16, $17
     WHERE EXISTS (SELECT 1 FROM wyrd.verification_bindings WHERE binding_id = $6)
    ON CONFLICT DO NOTHING
    RETURNING execution_id
";

/// [`super::INSERT_GROUP_ERROR_SQL`] on `wyrd.verification_queue`: the refused
/// row was admitted when it was recorded and selects no input.
pub(super) const INSERT_GROUP_ERROR_SQL: &str = r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        group_id, sub_principal_id, act_principal_id, status, error, max_attempts,
        created_at, updated_at, settled_at, admission_at
    )
    SELECT $1, wyrd.current_tenant(), b.verifier_card_uid, v.version, b.card_uid,
           'group', b.owner_card_uid, b.binding_id, b.trigger_uid, b.trigger_digest,
           b.operators, $3, $4, $5, 'errored', $6, $7,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           statement_timestamp()
      FROM wyrd.verification_bindings b
      JOIN wyrd.cards v ON v.card_uid = b.verifier_card_uid
     WHERE b.binding_id = $2
    RETURNING execution_id
";

/// The activation of reserved pull request executions on
/// `wyrd.verification_queue`: each of `$1` becomes due and selects its
/// acknowledged input, the digest at the same position of `$2`, as revision
/// zero. Rows are locked in `execution_id` order, as every other writer of
/// several rows does.
pub(super) const ACTIVATE_PULL_REQUESTS_SQL: &str = r"
    WITH reserved AS MATERIALIZED (
        SELECT r.execution_id, r.digest
          FROM (SELECT * FROM unnest($1::uuid[], $2::bytea[]) AS u(execution_id, digest)
                 ORDER BY u.execution_id) r
         CROSS JOIN LATERAL (
               SELECT q.origin, q.status, q.next_attempt_at
                 FROM wyrd.verification_queue q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE) q
         WHERE q.origin = 'pull_request' AND q.status = 'pending'
           AND q.next_attempt_at = 'infinity'
    )
    UPDATE wyrd.verification_queue q
       SET accepted_revision = 0, accepted_digest = reserved.digest,
           next_attempt_at = statement_timestamp(), created_at = statement_timestamp(),
           updated_at = statement_timestamp()
      FROM reserved
     WHERE q.execution_id = reserved.execution_id
       AND q.execution_id = ANY($1::uuid[])
    RETURNING q.execution_id
";

/// Advance each listed execution one revision, from exactly the predecessor
/// its writer built on, while that writer still holds an unexpired lease.
///
/// `$1` executions, `$2` lease tokens, `$3` and `$4` the predecessor's
/// revision and digest, and `$5` the new digest, aligned by position. The new
/// revision is always the predecessor's plus one. Rows are locked in
/// `execution_id` order, the order
/// [`RENEW_LEASES_SQL`](super::RENEW_LEASES_SQL) also locks in, so a group
/// and a renewal sharing executions never deadlock. Each row is locked by its
/// key alone and its fence checked on the locked version, so neither the
/// tenant's other leases nor stale statistics can widen the read. A row that
/// matches nothing is left alone and returns nothing.
const SELECT_SQL: &str = r"
    WITH held AS MATERIALIZED (
        SELECT r.execution_id, r.next_digest
          FROM (SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::bigint[], $4::bytea[], $5::bytea[])
                    AS u(execution_id, lease_token, revision, digest, next_digest)
                 ORDER BY u.execution_id) r
         CROSS JOIN LATERAL (
               SELECT q.status, q.lease_token, q.lease_expires_at,
                      q.accepted_revision, q.accepted_digest
                 FROM wyrd.verification_queue q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE) q
         WHERE q.status = 'running'
           AND q.lease_token = r.lease_token
           AND q.lease_expires_at > statement_timestamp()
           AND q.accepted_revision = r.revision
           AND q.accepted_digest = r.digest
    )
    UPDATE wyrd.verification_queue q
       SET accepted_revision = q.accepted_revision + 1,
           accepted_digest = held.next_digest,
           updated_at = statement_timestamp()
      FROM held
     WHERE q.execution_id = held.execution_id
       AND q.execution_id = ANY($1::uuid[])
    RETURNING q.lease_token
";

/// Read, in one statement, whether each lease `$2` still owns its execution
/// `$1` and which revision that execution has selected, one keyed probe per
/// execution.
const OBSERVE_SQL: &str = r"
    SELECT r.lease_token,
           (q.status = 'running' AND q.lease_token = r.lease_token
            AND q.lease_expires_at > statement_timestamp()) IS TRUE AS owned,
           q.accepted_revision, q.accepted_digest
      FROM unnest($1::uuid[], $2::uuid[]) AS r(execution_id, lease_token)
     CROSS JOIN LATERAL (
           SELECT status, lease_token, lease_expires_at, accepted_revision, accepted_digest
             FROM wyrd.verification_queue
            WHERE execution_id = r.execution_id
            LIMIT 1) q
     WHERE q.accepted_revision IS NOT NULL
";

/// One exact revision of an execution's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressPointer {
    /// Revision number; zero is the pinned input.
    pub revision: i64,
    /// SHA-256 identity of the revision's history.
    pub digest: [u8; 32],
}

/// An input every frame of which Scribe acknowledged, which activates its
/// execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcknowledgedInput {
    /// Identity of the input, which is the history's revision zero.
    pub digest: [u8; 32],
    /// When the execution was admitted, fixed before its input was staged. It
    /// buckets the execution's Bifrost rows and never moves its deadline.
    pub admission_at: DateTime<Utc>,
}

/// What a submission enters `wyrd.verification_queue` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmittedInput {
    /// An acknowledged input.
    Acknowledged(AcknowledgedInput),
    /// No input: the target refused the submission before any was recorded,
    /// so its row settles `errored` whatever the target became since.
    Refused {
        /// Why the target refused it.
        refusal: EnqueueRefusal,
        /// When the refused execution was admitted.
        admission_at: DateTime<Utc>,
    },
}

impl SubmittedInput {
    /// The acknowledged input's identity, when there is one.
    pub(super) const fn digest(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Acknowledged(input) => Some(&input.digest),
            Self::Refused { .. } => None,
        }
    }

    /// When the execution was admitted.
    pub(super) const fn admission_at(&self) -> DateTime<Utc> {
        match self {
            Self::Acknowledged(input) => input.admission_at,
            Self::Refused { admission_at, .. } => *admission_at,
        }
    }

    /// Why no input was recorded, when none was.
    pub(super) const fn refusal(&self) -> Option<EnqueueRefusal> {
        match self {
            Self::Acknowledged(_) => None,
            Self::Refused { refusal, .. } => Some(*refusal),
        }
    }
}

/// Where a claim resumes its execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimedProgress {
    /// The revision the queue had selected when the claim took it.
    pub selected: ProgressPointer,
    /// The admission instant the execution's history is stored under.
    pub admission_at: DateTime<Utc>,
}

/// One writer's advance of its execution by one revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressAdvance {
    /// The writer's claim.
    pub lease: ExecutionLease,
    /// The revision the new history was built on.
    pub previous: ProgressPointer,
    /// Identity of the new history, whose every frame is acknowledged.
    pub next_digest: [u8; 32],
}

/// An execution's ownership and selection, read together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservedProgress {
    /// Whether the asking claim still holds an unexpired lease.
    pub owned: bool,
    /// The revision the queue has selected.
    pub selected: ProgressPointer,
}

/// `sql` against the queue `conn` serves, whose row alias is `e`, also
/// returning each row's selected revision and admission instant first in its
/// `returning` list when that queue holds them, so an execution and what it
/// resumes are one read.
pub(super) fn progress_sql(conn: &TenantConn<'_>, sql: &'static str, returning: &str) -> SqlStr {
    if conn.selects_progress() {
        selecting_sql(sql, returning)
    } else {
        conn.queue_sql(sql)
    }
}

/// `sql` as [`progress_sql`] runs it against a queue that selects progress.
fn selecting_sql(sql: &'static str, returning: &str) -> SqlStr {
    AssertSqlSafe(queue_sql(sql, true).as_str().replacen(
        returning,
        &format!("{returning}e.accepted_revision, e.accepted_digest, e.admission_at, "),
        1,
    ))
    .into_sql_str()
}

/// `sql`, the insert of a pull request generation's row whose last column is
/// its observation instant `observed_at`, against the queue `conn` serves. A
/// queue that selects progress keeps that instant, which every replay of the
/// generation shares, as the row's admission instant too, and no input.
pub(super) fn reserving_sql(conn: &TenantConn<'_>, sql: &'static str, observed_at: &str) -> SqlStr {
    if !conn.selects_progress() {
        return conn.queue_sql(sql);
    }
    AssertSqlSafe(
        queue_sql(sql, true)
            .as_str()
            .replacen("pr_observed_at", "pr_observed_at, admission_at", 1)
            .replacen(observed_at, &format!("{observed_at}{observed_at}"), 1),
    )
    .into_sql_str()
}

/// `sql` against the installed queue relation: as written, or naming
/// `wyrd.verification_queue` when `selects_progress`.
pub(crate) fn queue_sql(sql: &'static str, selects_progress: bool) -> SqlStr {
    if selects_progress {
        AssertSqlSafe(sql.replace("wyrd.verifier_executions", "wyrd.verification_queue"))
            .into_sql_str()
    } else {
        sql.into_sql_str()
    }
}

/// The columns [`progress_sql`] adds to a row, absent, and so `None`, on a
/// queue that selects no progress.
#[derive(sqlx::FromRow)]
pub(super) struct ProgressColumns {
    /// Selected revision.
    #[sqlx(default)]
    accepted_revision: Option<i64>,
    /// Selected digest.
    #[sqlx(default)]
    accepted_digest: Option<Vec<u8>>,
    /// Admission instant.
    #[sqlx(default)]
    admission_at: Option<DateTime<Utc>>,
}

impl ProgressColumns {
    /// The row's admission instant, which it holds before it selects any
    /// history; `None` on a queue that selects no progress.
    pub(super) const fn admission(&self) -> Option<DateTime<Utc>> {
        self.admission_at
    }

    /// What the row selects; `None` when nothing.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] when the digest is not 32 bytes.
    pub(super) fn decode(self) -> Result<Option<ClaimedProgress>, SqlxError> {
        let (Some(revision), Some(digest), Some(admission_at)) = (
            self.accepted_revision,
            self.accepted_digest,
            self.admission_at,
        ) else {
            return Ok(None);
        };
        Ok(Some(ClaimedProgress {
            selected: ProgressPointer {
                revision,
                digest: fixed_width(digest)?,
            },
            admission_at,
        }))
    }
}

impl VerifierExecutionQueue {
    /// Select each advance's new revision in one statement, returning in
    /// order whether each was applied.
    ///
    /// An advance applies only while its execution is `running` under its own
    /// unexpired lease and still selects exactly
    /// [`previous`](ProgressAdvance::previous); any other is left unchanged
    /// and fails alone. The caller commits, and must not advance before
    /// Scribe acknowledged every frame of the new history. Progress is not a
    /// lifecycle change, so nothing is published.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.progress.select", advances = advances.len()))]
    pub async fn select_progress(
        &self,
        conn: &mut TenantConn<'_>,
        advances: &[ProgressAdvance],
    ) -> Result<Vec<bool>, SqlxError> {
        timed("progress_select", async {
            let applied: HashSet<Uuid> = sqlx::query_scalar(SELECT_SQL)
                .bind(executions(advances.iter().map(|advance| &advance.lease)))
                .bind(tokens(advances.iter().map(|advance| &advance.lease)))
                .bind(
                    advances
                        .iter()
                        .map(|advance| advance.previous.revision)
                        .collect::<Vec<_>>(),
                )
                .bind(
                    advances
                        .iter()
                        .map(|advance| advance.previous.digest.as_slice())
                        .collect::<Vec<_>>(),
                )
                .bind(
                    advances
                        .iter()
                        .map(|advance| advance.next_digest.as_slice())
                        .collect::<Vec<_>>(),
                )
                .fetch_all(&mut **conn.transaction())
                .await?
                .into_iter()
                .collect();
            Ok(advances
                .iter()
                .map(|advance| applied.contains(&advance.lease.token.0))
                .collect())
        })
        .await
    }

    /// Read, in one statement, whether each lease still owns its execution
    /// and what that execution has selected, in order. `None` for an
    /// execution the tenant does not hold.
    ///
    /// Both are read from one row version, so a writer whose advance has an
    /// unknown outcome learns from one answer whether it applied and whether
    /// it may still be retried.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored digest is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.progress.observe", leases = leases.len()))]
    pub async fn observe_progress(
        &self,
        conn: &mut TenantConn<'_>,
        leases: &[ExecutionLease],
    ) -> Result<Vec<Option<ObservedProgress>>, SqlxError> {
        timed("progress_observe", async {
            let rows: Vec<ObservedRow> = sqlx::query_as(OBSERVE_SQL)
                .bind(executions(leases.iter()))
                .bind(tokens(leases.iter()))
                .fetch_all(&mut **conn.transaction())
                .await?;
            let observed: HashMap<Uuid, ObservedProgress> = rows
                .into_iter()
                .map(|row| {
                    Ok((
                        row.lease_token,
                        ObservedProgress {
                            owned: row.owned,
                            selected: ProgressPointer {
                                revision: row.accepted_revision,
                                digest: fixed_width(row.accepted_digest)?,
                            },
                        },
                    ))
                })
                .collect::<Result<_, SqlxError>>()?;
            Ok(leases
                .iter()
                .map(|lease| observed.get(&lease.token.0).copied())
                .collect())
        })
        .await
    }
}

/// One row of [`OBSERVE_SQL`].
#[derive(sqlx::FromRow)]
struct ObservedRow {
    /// The asking claim.
    lease_token: Uuid,
    /// Whether it still holds an unexpired lease.
    owned: bool,
    /// Selected revision.
    accepted_revision: i64,
    /// Selected digest.
    accepted_digest: Vec<u8>,
}

/// The executions of `leases`, in order.
fn executions<'l>(leases: impl Iterator<Item = &'l ExecutionLease>) -> Vec<Uuid> {
    leases.map(|lease| lease.execution_id.as_uuid()).collect()
}

/// The tokens of `leases`, in order.
fn tokens<'l>(leases: impl Iterator<Item = &'l ExecutionLease>) -> Vec<Uuid> {
    leases.map(|lease| lease.token.0).collect()
}

/// Postgres-backed plan checks, skipped by the fast lanes.
#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_nodes};

    use super::super::CLAIM_SQL;
    use super::super::pull_requests::REFUSE_RESERVED_SQL;
    use super::{ACTIVATE_PULL_REQUESTS_SQL, OBSERVE_SQL, SELECT_SQL, selecting_sql};

    /// Rows one tenant holds, analyzed only while the table was empty.
    const SEEDED: i32 = 100_000;

    /// The grouped advance and reconciliation reach each row by its execution
    /// key and discard none, however large the tenant's queue is and however
    /// stale its statistics.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan reads the queue other than by execution key.
    #[tokio::test]
    async fn selection_and_reconciliation_read_only_their_group() {
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query("ANALYZE wyrd.verification_queue")
            .execute(&superuser)
            .await
            .expect("empty table analyzes");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        sqlx::query(
            "INSERT INTO wyrd.verification_queue (
                 execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                 origin, sub_principal_id, act_principal_id, authority, status, attempts,
                 max_attempts, lease_token, lease_expires_at, created_at, updated_at,
                 accepted_revision, accepted_digest, admission_at)
             SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                    'manual', $2, $2, '{}', 'running', 1, 3, gen_random_uuid(),
                    now() + INTERVAL '1 hour', now(), now(), 0, sha256(g::text::bytea), now()
               FROM generate_series(1, $3) AS g",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(Uuid::now_v7())
        .bind(SEEDED)
        .execute(&mut *seed)
        .await
        .expect("the queue seeds");
        seed.commit().await.expect("seed commits");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let held: Vec<(Uuid, Uuid, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT execution_id, lease_token, accepted_revision, accepted_digest
               FROM wyrd.verification_queue LIMIT 50",
        )
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("a group reads");
        let executions: Vec<Uuid> = held.iter().map(|row| row.0).collect();
        let tokens: Vec<Uuid> = held.iter().map(|row| row.1).collect();
        let (Json(select),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {SELECT_SQL}"
        )))
        .bind(&executions)
        .bind(&tokens)
        .bind(held.iter().map(|row| row.2).collect::<Vec<_>>())
        .bind(held.iter().map(|row| row.3.clone()).collect::<Vec<_>>())
        .bind(held.iter().map(|row| row.3.clone()).collect::<Vec<_>>())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("selection explains");
        let (Json(observe),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {OBSERVE_SQL}"
        )))
        .bind(&executions)
        .bind(&tokens)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("observation explains");

        reads_only_its_group(&select);
        reads_only_its_group(&observe);
    }

    /// Activating and refusing a generation's reserved members reach each row
    /// by its execution key and discard none, however large the tenant's
    /// queue is and however stale its statistics.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan reads the queue other than by execution key.
    #[tokio::test]
    async fn activation_and_refusal_read_only_their_group() {
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query("ANALYZE wyrd.verification_queue")
            .execute(&superuser)
            .await
            .expect("empty table analyzes");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        sqlx::query(
            "INSERT INTO wyrd.verification_queue (
                 execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                 origin, owner_card_uid, binding_id, trigger_digest, pull_request,
                 pr_observed_at, sub_principal_id, act_principal_id, authority, status, attempts, max_attempts, next_attempt_at,
                 created_at, updated_at, admission_at)
             SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                    'pull_request', gen_random_uuid(), gen_random_uuid(), 'd',
                    jsonb_build_object('host', 'github.com', 'repository_id', '42', 'number', g),
                    now(), $2, $2, '{}', 'pending', 0, 3, 'infinity', now(), now(), now()
               FROM generate_series(1, $3) AS g",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(Uuid::now_v7())
        .bind(SEEDED)
        .execute(&mut *seed)
        .await
        .expect("the queue seeds");
        seed.commit().await.expect("seed commits");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let members: Vec<Uuid> =
            sqlx::query_scalar("SELECT execution_id FROM wyrd.verification_queue LIMIT 100")
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("two groups read");
        let (activated, refused) = members.split_at(50);
        let (Json(activate),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {ACTIVATE_PULL_REQUESTS_SQL}"
        )))
        .bind(activated)
        .bind(vec![vec![7_u8; 32]; activated.len()])
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("activation explains");
        let refusal = super::super::queue_sql(REFUSE_RESERVED_SQL, true);
        let (Json(refuse),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
            refusal.as_str()
        )))
        .bind(refused)
        .bind(vec![
            Json(serde_json::json!({"code": "c", "message": "m"}));
            refused.len()
        ])
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("refusal explains");
        reads_only_its_group(&activate);
        reads_only_its_group(&refuse);
    }

    /// Check that `plan` found its group of fifty, reading the queue only by
    /// execution key and discarding no row.
    ///
    /// # Panics
    /// Panics when it does not.
    fn reads_only_its_group(plan: &Value) {
        assert_eq!(
            plan[0]["Plan"]["Actual Rows"].as_f64(),
            Some(50.0),
            "the group is found: {plan}"
        );
        let reads: Vec<_> = plan_nodes(plan)
            .into_iter()
            .filter(|node| {
                node["Relation Name"] == "verification_queue" && node["Node Type"] != "ModifyTable"
            })
            .collect();
        assert!(!reads.is_empty(), "the plan reads the queue: {plan}");
        for read in reads {
            assert_eq!(read["Node Type"], "Index Scan", "in {plan}");
            assert!(
                [
                    "verifier_runs_pkey",
                    "verifier_runs_data_tenant_id_run_id_key"
                ]
                .contains(&read["Index Name"].as_str().unwrap_or_default()),
                "in {plan}"
            );
            assert!(
                read["Rows Removed by Filter"].as_f64().unwrap_or_default() == 0.0,
                "in {plan}"
            );
        }
    }

    /// A claim on a selecting queue walks the due and the expired index in
    /// time order, and sorts only the few rows it takes from them, however
    /// many are waiting or running.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// the claim reads the queue through anything but its indexes, or sorts
    /// more than its candidates.
    #[tokio::test]
    async fn a_claim_reads_only_its_candidates() {
        /// Executions one claim may take.
        const LIMIT: i64 = 20;
        /// Most rows one index read or sort may handle: the claim's limit and
        /// the 33 an incremental sort may read ahead to break ties by
        /// execution, one group of 32 and the row that ends it.
        ///
        /// This holds for the seeded rows, whose times are distinct. Rows
        /// sharing one time form one group, which is sorted whole however
        /// large it is.
        const READ: f64 = 20.0 + 33.0;
        let fixture = PgFixture::start_selecting_progress()
            .await
            .expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        // A quarter each is due, not yet due, running and expired.
        sqlx::query(
            "INSERT INTO wyrd.verification_queue (
                 execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                 origin, sub_principal_id, act_principal_id, authority, status, attempts,
                 max_attempts, next_attempt_at, lease_token, lease_expires_at, created_at,
                 updated_at, accepted_revision, accepted_digest, admission_at)
             SELECT gen_random_uuid(), $1, gen_random_uuid(), '1.0.0', gen_random_uuid(),
                    'manual', $2, $2, '{}',
                    CASE WHEN g % 4 < 2 THEN 'pending' ELSE 'running' END,
                    CASE WHEN g % 4 < 2 THEN 0 ELSE 1 END, 3,
                    CASE g % 4 WHEN 0 THEN now() - g * INTERVAL '1 ms'
                               WHEN 1 THEN now() + INTERVAL '1 hour' END,
                    CASE WHEN g % 4 >= 2 THEN gen_random_uuid() END,
                    CASE g % 4 WHEN 2 THEN now() + INTERVAL '1 hour'
                               WHEN 3 THEN now() - g * INTERVAL '1 ms' END,
                    now(), now(), 0, sha256(g::text::bytea), now()
               FROM generate_series(1, $3) AS g",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(Uuid::now_v7())
        .bind(SEEDED)
        .execute(&mut *seed)
        .await
        .expect("the queue seeds");
        seed.commit().await.expect("seed commits");
        sqlx::query("ANALYZE wyrd.verification_queue")
            .execute(&superuser)
            .await
            .expect("the queue analyzes");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let claim = selecting_sql(CLAIM_SQL, "RETURNING ");
        assert!(claim.as_str().contains("e.accepted_revision"));
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, FORMAT JSON) {}",
            claim.as_str()
        )))
        .bind(60_000_i64)
        .bind(LIMIT)
        .bind(300_000_i64)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the claim explains");

        assert_eq!(
            plan[0]["Plan"]["Actual Rows"].as_f64(),
            Some(20.0),
            "the claim takes its limit: {plan}"
        );
        let nodes = plan_nodes(&plan);
        let mut indexes: Vec<_> = nodes
            .iter()
            .filter(|node| {
                node["Relation Name"] == "verification_queue" && node["Node Type"] != "ModifyTable"
            })
            .map(|read| {
                assert_eq!(read["Node Type"], "Index Scan", "in {plan}");
                let rows = read["Actual Rows"].as_f64().expect("counted rows")
                    * read["Actual Loops"].as_f64().expect("counted loops");
                assert!(rows <= READ, "a read outgrows the claim: {plan}");
                read["Index Name"].as_str().expect("a named index")
            })
            .collect();
        indexes.sort_unstable();
        assert_eq!(
            indexes,
            [
                "verifier_runs_due",
                "verifier_runs_leased",
                "verifier_runs_pkey"
            ],
            "in {plan}"
        );
        for sort in nodes.iter().filter(|node| {
            node["Node Type"]
                .as_str()
                .is_some_and(|kind| kind.contains("Sort"))
        }) {
            let sorted: f64 = plan_nodes(&serde_json::json!([{ "Plan": sort }]))[1]["Actual Rows"]
                .as_f64()
                .expect("counted rows");
            assert!(sorted <= READ, "a sort outgrows its candidates: {plan}");
        }
    }
}
