//! Subscription changes reserved for, and settled from, a billing authority.
//!
//! [`reserve`] pins the quoted terms and holds the workspace's one pending
//! slot before anything remote happens; [`confirm`] and [`decline`] settle the
//! operation once. Reserving and confirming both take the workspace's
//! `wyrd.tenant_policies` row lock first, so a reservation always sees the
//! term a concurrent confirmation just committed.
// raw-query grep allowlist: the table post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::types::Json;
use sqlx::{Error, FromRow, Row as _};
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::subscription::SubscriptionPlan;

use super::tenant_policies::{ResourceWrite, write_resources};
use crate::{OperatorPool, TenantConn};

/// Where one subscription operation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
pub enum OperationState {
    /// Reserved; the authority has not settled it.
    Pending,
    /// Paid and applied.
    Confirmed,
    /// Refused by the authority; nothing was applied.
    Declined,
}

/// One subscription operation.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct SubscriptionOperationRow {
    /// Workspace the operation changes.
    pub data_tenant_id: Uuid,
    /// Operation identity shared with the authority.
    pub operation_id: Uuid,
    /// Client request that reserved it.
    pub request_id: Uuid,
    /// Policy revision the terms were quoted at.
    pub expected_revision: Uuid,
    /// Catalog revision the terms were quoted at.
    pub catalog_revision: String,
    /// The pinned terms.
    pub plan: Json<SubscriptionPlan>,
    /// Where it stands.
    pub state: OperationState,
    /// When it was reserved, by the database clock.
    pub created_at: DateTime<Utc>,
    /// Start of the confirmed term.
    pub starts_at: Option<DateTime<Utc>>,
    /// Exclusive end of the confirmed term.
    pub ends_at: Option<DateTime<Utc>>,
}

/// What a reservation pins.
#[derive(Debug, Clone, Copy)]
pub struct Quote<'a> {
    /// Client request identity; repeating it continues the same operation.
    pub request_id: Uuid,
    /// Administrator reserving the change.
    pub principal: Uuid,
    /// Policy revision the quote was read at.
    pub expected_revision: Uuid,
    /// Catalog revision the quote was read at.
    pub catalog_revision: &'a str,
    /// The quoted plan name.
    pub plan_name: &'a str,
    /// The quoted terms; absent once the catalog no longer offers them, which
    /// still lets an operation already reserved continue.
    pub plan: Option<&'a SubscriptionPlan>,
}

/// Outcome of [`reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reservation {
    /// The request holds this pending operation, reserved now or before.
    Pending(Box<SubscriptionOperationRow>),
    /// This request's operation already settled.
    Settled,
    /// Another request's change is pending.
    Busy,
    /// The workspace already has a paid term.
    Subscribed,
    /// The policy or the catalog changed since the quote.
    Stale,
    /// `request_id` already names a different quote.
    Reused,
}

/// Locks the workspace's policy row and reads its effective revision.
const LOCK_POLICY_SQL: &str =
    "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1 FOR UPDATE";

/// The operations that decide a reservation: this request's own, the pending
/// one and any paid term.
const CONTENDERS_SQL: &str = "
SELECT * FROM wyrd.subscription_operations
 WHERE data_tenant_id = $1 AND request_id = $2
UNION
SELECT * FROM wyrd.subscription_operations
 WHERE data_tenant_id = $1 AND state = 'pending'
UNION
(SELECT * FROM wyrd.subscription_operations
  WHERE data_tenant_id = $1 AND state = 'confirmed'
  ORDER BY starts_at DESC LIMIT 1)";

/// The policy revision beside the pending operation and the latest paid term:
/// one row per operation, or one row of nulls when there is neither.
const STATUS_SQL: &str = "
SELECT p.revision AS policy_revision, o.*
  FROM wyrd.tenant_policies p
  LEFT JOIN LATERAL (
      SELECT * FROM wyrd.subscription_operations
       WHERE data_tenant_id = p.data_tenant_id AND state = 'pending'
      UNION ALL
      (SELECT * FROM wyrd.subscription_operations
        WHERE data_tenant_id = p.data_tenant_id AND state = 'confirmed'
        ORDER BY starts_at DESC LIMIT 1)
  ) o ON true
 WHERE p.data_tenant_id = $1";

/// One keyset page of workspaces with a pending operation.
const PENDING_SQL: &str = "
SELECT data_tenant_id, operation_id FROM wyrd.subscription_operations
 WHERE state = 'pending' AND data_tenant_id > $1
 ORDER BY data_tenant_id
 LIMIT $2";

/// Settles a pending operation as paid. The term keeps the UTC day and time it
/// was paid at, and PostgreSQL's month arithmetic clamps a short month.
const CONFIRM_SQL: &str = "
UPDATE wyrd.subscription_operations
   SET state = 'confirmed', provider_reference = $3, confirmation_version = $4,
       settled_at = statement_timestamp(), starts_at = $5,
       ends_at = (($5 AT TIME ZONE 'UTC') + interval '1 month') AT TIME ZONE 'UTC'
 WHERE data_tenant_id = $1 AND operation_id = $2 AND state = 'pending'
RETURNING *";

/// Settles a pending operation as refused.
const DECLINE_SQL: &str = "
UPDATE wyrd.subscription_operations
   SET state = 'declined', provider_reference = $3, confirmation_version = $4,
       settled_at = statement_timestamp()
 WHERE data_tenant_id = $1 AND operation_id = $2 AND state = 'pending'";

/// Locks `tenant`'s policy row until the transaction ends and returns its
/// effective revision; `None` when the tenant does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
async fn lock_policy(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(LOCK_POLICY_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reserves `tenant`'s one pending subscription change for `quote`, or finds
/// the one the same request already reserved.
///
/// The caller commits before it calls the authority, so the operation survives
/// a crash and is never inside a transaction that waits on the network.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement or a stored plan no
/// longer decodes.
pub async fn reserve(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    quote: Quote<'_>,
) -> Result<Reservation, Error> {
    let Some(revision) = lock_policy(conn, tenant).await? else {
        return Ok(Reservation::Stale);
    };
    let contenders = sqlx::query_as::<_, SubscriptionOperationRow>(CONTENDERS_SQL)
        .bind(tenant.as_uuid())
        .bind(quote.request_id)
        .fetch_all(&mut **conn.transaction())
        .await?;
    if let Some(own) = contenders
        .iter()
        .find(|row| row.request_id == quote.request_id)
    {
        return Ok(
            if own.plan.name != quote.plan_name
                || own.catalog_revision != quote.catalog_revision
                || own.expected_revision != quote.expected_revision
            {
                Reservation::Reused
            } else if own.state == OperationState::Pending {
                Reservation::Pending(Box::new(own.clone()))
            } else {
                Reservation::Settled
            },
        );
    }
    if contenders
        .iter()
        .any(|row| row.state == OperationState::Pending)
    {
        return Ok(Reservation::Busy);
    }
    if !contenders.is_empty() {
        return Ok(Reservation::Subscribed);
    }
    let Some(plan) = quote.plan.filter(|_| revision == quote.expected_revision) else {
        return Ok(Reservation::Stale);
    };
    let row = sqlx::query_as::<_, SubscriptionOperationRow>(
        "INSERT INTO wyrd.subscription_operations
                (data_tenant_id, operation_id, request_id, created_by_principal_id,
                 expected_revision, catalog_revision, plan)
         VALUES ($1, wyrd.uuid_v7(), $2, $3, $4, $5, $6)
         RETURNING *",
    )
    .bind(tenant.as_uuid())
    .bind(quote.request_id)
    .bind(quote.principal)
    .bind(quote.expected_revision)
    .bind(quote.catalog_revision)
    .bind(Json(plan))
    .fetch_one(&mut **conn.transaction())
    .await?;
    Ok(Reservation::Pending(Box::new(row)))
}

/// A workspace's policy revision with its pending change and latest paid term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionStatusRow {
    /// Effective policy revision.
    pub policy_revision: Uuid,
    /// The change waiting for the authority.
    pub pending: Option<SubscriptionOperationRow>,
    /// The latest confirmed operation.
    pub term: Option<SubscriptionOperationRow>,
}

/// Reads `tenant`'s subscription status in one statement; `None` when the
/// tenant does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored plan no
/// longer decodes.
pub async fn status(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<SubscriptionStatusRow>, Error> {
    let rows: Vec<PgRow> = sqlx::query(STATUS_SQL)
        .bind(tenant.as_uuid())
        .fetch_all(&mut **conn.transaction())
        .await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let mut status = SubscriptionStatusRow {
        policy_revision: first.try_get("policy_revision")?,
        pending: None,
        term: None,
    };
    for row in &rows {
        if row.try_get::<Option<Uuid>, _>("operation_id")?.is_none() {
            continue;
        }
        let operation = SubscriptionOperationRow::from_row(row)?;
        if operation.state == OperationState::Pending {
            status.pending = Some(operation);
        } else {
            status.term = Some(operation);
        }
    }
    Ok(Some(status))
}

/// Reads one operation of `tenant`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or the stored plan no
/// longer decodes.
pub async fn operation(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
) -> Result<Option<SubscriptionOperationRow>, Error> {
    sqlx::query_as::<_, SubscriptionOperationRow>(
        "SELECT * FROM wyrd.subscription_operations
          WHERE data_tenant_id = $1 AND operation_id = $2",
    )
    .bind(tenant.as_uuid())
    .bind(operation_id)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Lists at most `limit` pending operations of workspaces after `after`, in
/// workspace order, for the background reconciler.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn pending(
    operator: &OperatorPool,
    after: Uuid,
    limit: i64,
) -> Result<Vec<(Uuid, Uuid)>, Error> {
    sqlx::query_as(PENDING_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(operator.pool())
        .await
}

/// The authority's answer that settles an operation.
#[derive(Debug, Clone, Copy)]
pub struct Settlement<'a> {
    /// The authority's name for the operation.
    pub provider_reference: &'a str,
    /// Version of the authority's record that was read.
    pub version: u32,
}

/// Grants the terms `operation_id` pinned, starting at `confirmed_at`, in the
/// caller's operator transaction.
///
/// The plan's default limits, a new policy revision and the settled operation
/// commit together. Operator overrides and the workspace's own limits are
/// kept. Returns `false`, changing nothing, when the operation already settled
/// or does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement, including outside
/// an operator session.
pub async fn confirm(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
    settlement: Settlement<'_>,
    confirmed_at: DateTime<Utc>,
) -> Result<bool, Error> {
    let Some(revision) = lock_policy(conn, tenant).await? else {
        return Ok(false);
    };
    let Some(row) = sqlx::query_as::<_, SubscriptionOperationRow>(CONFIRM_SQL)
        .bind(tenant.as_uuid())
        .bind(operation_id)
        .bind(settlement.provider_reference)
        .bind(i64::from(settlement.version))
        .bind(confirmed_at)
        .fetch_optional(&mut **conn.transaction())
        .await?
    else {
        return Ok(false);
    };
    write_resources(
        conn,
        tenant,
        revision,
        ResourceWrite::Plan(&row.plan.resources),
    )
    .await?
    .map(|_| true)
    .ok_or(Error::RowNotFound)
}

/// Settles `operation_id` as refused in the caller's operator transaction,
/// freeing the workspace's pending slot; terms are untouched.
///
/// Returns `false` when the operation already settled or does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including outside an
/// operator session.
pub async fn decline(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation_id: Uuid,
    settlement: Settlement<'_>,
) -> Result<bool, Error> {
    sqlx::query(DECLINE_SQL)
        .bind(tenant.as_uuid())
        .bind(operation_id)
        .bind(settlement.provider_reference)
        .bind(i64::from(settlement.version))
        .execute(&mut **conn.transaction())
        .await
        .map(|done| done.rows_affected() == 1)
}

#[cfg(test)]
mod pg_tests {
    //! Plans of the subscription reads over many workspaces.

    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{CONTENDERS_SQL, PENDING_SQL, STATUS_SQL};

    /// Status, reservation and the reconciler's page each seek their rows
    /// through a tenant-leading index, with 5,000 workspaces holding settled
    /// history and one holding 200 settled operations. The latest term comes
    /// off its index in order, so history never adds a sort.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or a plan scans
    /// the table or sorts.
    #[tokio::test]
    async fn subscription_reads_seek_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.operator_pool().pool();
        let mut tx = pool.begin().await.expect("transaction");
        sqlx::raw_sql(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'plan-' || n, 'plan', 'active' FROM generate_series(1, 5000) n;
             ALTER TABLE wyrd.subscription_operations DISABLE TRIGGER USER;
             WITH t AS (SELECT data_tenant_id, row_number() OVER (ORDER BY data_tenant_id) AS n
                          FROM platform.tenants WHERE slug LIKE 'plan-%')
             INSERT INTO wyrd.subscription_operations
                    (data_tenant_id, operation_id, request_id, created_by_principal_id,
                     expected_revision, catalog_revision, plan, state, provider_reference,
                     confirmation_version, settled_at, starts_at, ends_at)
             SELECT t.data_tenant_id, wyrd.uuid_v7(), wyrd.uuid_v7(), wyrd.uuid_v7(),
                    wyrd.uuid_v7(), 'r', '{}', 'confirmed', 'p', 1, statement_timestamp(),
                    statement_timestamp() - make_interval(days => g),
                    statement_timestamp() + interval '1 day'
               FROM t, generate_series(1, CASE WHEN t.n = 1 THEN 200 ELSE 4 END) g;
             INSERT INTO wyrd.subscription_operations
                    (data_tenant_id, operation_id, request_id, created_by_principal_id,
                     expected_revision, catalog_revision, plan)
             SELECT data_tenant_id, wyrd.uuid_v7(), wyrd.uuid_v7(), wyrd.uuid_v7(),
                    wyrd.uuid_v7(), 'r', '{}'
               FROM platform.tenants WHERE slug LIKE 'plan-%0';
             ANALYZE wyrd.subscription_operations; ANALYZE wyrd.tenant_policies;",
        )
        .execute(&mut *tx)
        .await
        .expect("workspaces seed");
        let busiest: Uuid = sqlx::query_scalar(
            "SELECT data_tenant_id FROM wyrd.subscription_operations
              GROUP BY data_tenant_id ORDER BY count(*) DESC LIMIT 1",
        )
        .fetch_one(&mut *tx)
        .await
        .expect("busiest workspace");
        for (name, sql, sorted) in [
            ("status", STATUS_SQL, false),
            ("contenders", CONTENDERS_SQL, true),
            ("pending", PENDING_SQL, false),
        ] {
            let sql = AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {sql}"));
            let query = sqlx::query_scalar::<_, Value>(sql);
            let plan = match name {
                "status" => query.bind(busiest),
                "contenders" => query.bind(busiest).bind(Uuid::now_v7()),
                _ => query.bind(Uuid::nil()).bind(64_i64),
            }
            .fetch_one(&mut *tx)
            .await
            .expect(name)
            .to_string();
            assert!(!plan.contains("Seq Scan"), "{name} scans: {plan}");
            // UNION removes duplicates among at most three rows.
            assert!(sorted || !plan.contains("\"Sort\""), "{name} sorts: {plan}");
        }
    }
}
