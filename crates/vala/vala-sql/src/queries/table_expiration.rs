//! Tenant-scoped reads and writes of `vala.table_expiration_policies`.
//!
//! Every statement runs on the caller's [`TenantConn`] under FORCE RLS and
//! carries an explicit `data_tenant_id` predicate. A policy row exists only for
//! an active registered table: writes join `vala.bifrost_tables`, so a name the
//! tenant has not registered changes nothing and reports as absent.
// raw-query grep allowlist: the expiration policy table post-dates the sqlx offline cache.

use chrono::{DateTime, Utc};
use wyrd_spec::vala::expiration::{ExpirationHorizon, ExpirationUnit, TableExpirationPolicy};

use crate::{SqlError, TenantConn};

/// One registered table and its stored policy, as one tenant sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredTableExpiration {
    /// Logical fully-qualified table name, such as `bifrost.datasets.events`.
    pub fqn: String,
    /// The tenant's stored policy, `None` when it stores none.
    pub policy: Option<TableExpirationPolicy>,
}

/// Lists one page of the bound tenant's active registered tables that may
/// expire, with each stored policy, ordered by name, in one statement.
///
/// A table may expire when its name is one of `builtins` or starts with
/// `prefix` (the caller-registered namespace); both predicates run in SQL
/// before the page limit, so a page never needs a follow-up read. The page
/// resumes strictly after `after` (empty for the first page) and holds at
/// most `limit` rows. Both sides seek from the cursor: the registration walk
/// uses the active-row `(data_tenant_id, fqn)` index, and the joined policy
/// scan repeats the cursor bound so it does not read the policies of earlier
/// pages.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or a stored row does not decode.
pub async fn list_expirable_page(
    conn: &mut TenantConn<'_>,
    builtins: &[String],
    prefix: &str,
    after: &str,
    limit: i64,
) -> Result<Vec<RegisteredTableExpiration>, SqlError> {
    let rows: Vec<PolicyRow> = sqlx::query_as(
        r"
        SELECT t.fqn, p.horizon_amount, p.horizon_unit, p.updated_at
          FROM vala.bifrost_tables t
          LEFT JOIN vala.table_expiration_policies p
            ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn AND p.fqn > $4
         WHERE t.data_tenant_id = $1 AND t.status = 'active' AND t.fqn > $4
           AND (t.fqn = ANY($2::text[]) OR starts_with(t.fqn, $3))
         ORDER BY t.fqn
         LIMIT $5
        ",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(builtins)
    .bind(prefix)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    rows.into_iter().map(PolicyRow::decode).collect()
}

/// Reads one table's registration and stored policy, locking the policy row
/// for the rest of the caller's transaction.
///
/// Returns `None` when the tenant has no active table of that name.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or a stored row does not decode.
pub async fn get_registered(
    conn: &mut TenantConn<'_>,
    fqn: &str,
) -> Result<Option<RegisteredTableExpiration>, SqlError> {
    let row: Option<PolicyRow> = sqlx::query_as(
        r"
        SELECT t.fqn, p.horizon_amount, p.horizon_unit, p.updated_at
          FROM vala.bifrost_tables t
          LEFT JOIN vala.table_expiration_policies p
            ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn
         WHERE t.data_tenant_id = $1 AND t.fqn = $2 AND t.status = 'active'
           FOR UPDATE OF t
        ",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(PolicyRow::decode).transpose()
}

/// Stores `horizon` as the bound tenant's policy for one active table, in
/// one statement that locks the table's registration row for the rest of the
/// caller's transaction.
///
/// `PostgreSQL` stamps `updated_at` with `statement_timestamp()`. Returns
/// `None`, writing nothing, when the tenant has no active table of that name.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails.
pub async fn put(
    conn: &mut TenantConn<'_>,
    fqn: &str,
    horizon: ExpirationHorizon,
) -> Result<Option<TableExpirationPolicy>, SqlError> {
    let row: Option<(DateTime<Utc>,)> = sqlx::query_as(
        r"
        WITH t AS (
            SELECT data_tenant_id, fqn FROM vala.bifrost_tables
             WHERE data_tenant_id = $1 AND fqn = $2 AND status = 'active'
               FOR UPDATE
        )
        INSERT INTO vala.table_expiration_policies
               (data_tenant_id, fqn, horizon_amount, horizon_unit, updated_at)
        SELECT t.data_tenant_id, t.fqn, $3, $4, statement_timestamp() FROM t
        ON CONFLICT (data_tenant_id, fqn) DO UPDATE
           SET horizon_amount = EXCLUDED.horizon_amount,
               horizon_unit   = EXCLUDED.horizon_unit,
               updated_at     = EXCLUDED.updated_at
        RETURNING updated_at
        ",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .bind(
        i32::try_from(horizon.amount).map_err(|_| SqlError::InvariantViolation {
            detail: "expiration horizon amount exceeds i32".to_owned(),
        })?,
    )
    .bind(unit_token(horizon.unit))
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    Ok(row.map(|(updated_at,)| TableExpirationPolicy {
        horizon,
        updated_at,
    }))
}

/// Removes the bound tenant's policy for one active table, in one statement
/// that locks the table's registration row for the rest of the caller's
/// transaction; a table with no policy is a no-op.
///
/// Returns `false`, removing nothing, when the tenant has no active table of
/// that name.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails.
pub async fn clear(conn: &mut TenantConn<'_>, fqn: &str) -> Result<bool, SqlError> {
    sqlx::query_scalar(
        r"
        WITH t AS (
            SELECT data_tenant_id, fqn FROM vala.bifrost_tables
             WHERE data_tenant_id = $1 AND fqn = $2 AND status = 'active'
               FOR UPDATE
        ), gone AS (
            DELETE FROM vala.table_expiration_policies p USING t
             WHERE p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn
        )
        SELECT EXISTS (SELECT 1 FROM t)
        ",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Reads the bound tenant's stored horizon for one table, without locking.
///
/// Forge re-reads this under its task claim so a policy changed after
/// planning is honored before the destructive commit.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or the stored row does not decode.
pub async fn stored_horizon(
    conn: &mut TenantConn<'_>,
    fqn: &str,
) -> Result<Option<ExpirationHorizon>, SqlError> {
    let row: Option<(i32, String)> = sqlx::query_as(
        "SELECT horizon_amount, horizon_unit FROM vala.table_expiration_policies \
         WHERE data_tenant_id = $1 AND fqn = $2",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(|(amount, unit)| decode_horizon(amount, &unit))
        .transpose()
}

/// The earliest cutoff `horizons` reach back to from `PostgreSQL`'s
/// `statement_timestamp()`, or `None` when `horizons` is empty.
///
/// Retention cutoffs are coordination time, so the caller binds only the
/// horizons and the statement derives the instant: days are exact 24-hour
/// days and months are calendar months counted in UTC, clamping to the end of
/// a shorter month. Forge runs it under the tenant's task claim to revalidate
/// a planned removal.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub async fn earliest_cutoff(
    conn: &mut TenantConn<'_>,
    horizons: &[ExpirationHorizon],
) -> Result<Option<DateTime<Utc>>, SqlError> {
    earliest_cutoff_on(&mut **conn.transaction(), horizons).await
}

/// [`earliest_cutoff`] on any executor; the statement reads no table.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub(crate) async fn earliest_cutoff_on<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    horizons: &[ExpirationHorizon],
) -> Result<Option<DateTime<Utc>>, SqlError> {
    let amounts = horizons
        .iter()
        .map(|horizon| {
            i32::try_from(horizon.amount).map_err(|_| SqlError::InvariantViolation {
                detail: "expiration horizon amount exceeds i32".to_owned(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let units = horizons
        .iter()
        .map(|horizon| unit_token(horizon.unit))
        .collect::<Vec<_>>();
    let (cutoff,): (Option<DateTime<Utc>>,) = sqlx::query_as(
        r"
        SELECT min((statement_timestamp() AT TIME ZONE 'UTC'
                    - CASE h.unit WHEN 'days' THEN make_interval(days => h.amount)
                                  ELSE make_interval(months => h.amount) END)
                   AT TIME ZONE 'UTC')
          FROM unnest($1::int4[], $2::text[]) AS h(amount, unit)
        ",
    )
    .bind(amounts)
    .bind(units)
    .fetch_one(executor)
    .await
    .map_err(SqlError::from)?;
    Ok(cutoff)
}

/// Stable SQL token of one horizon unit.
#[must_use]
pub const fn unit_token(unit: ExpirationUnit) -> &'static str {
    match unit {
        ExpirationUnit::Days => "days",
        ExpirationUnit::Months => "months",
    }
}

/// Decodes one stored horizon pair.
///
/// # Errors
///
/// Returns [`SqlError::InvariantViolation`] for a negative amount or an
/// unknown unit, which the table's CHECK constraints refuse.
pub fn decode_horizon(amount: i32, unit: &str) -> Result<ExpirationHorizon, SqlError> {
    let unit = match unit {
        "days" => ExpirationUnit::Days,
        "months" => ExpirationUnit::Months,
        other => {
            return Err(SqlError::InvariantViolation {
                detail: format!("unknown expiration horizon unit {other}"),
            });
        }
    };
    let amount = u32::try_from(amount).map_err(|_| SqlError::InvariantViolation {
        detail: "negative expiration horizon amount".to_owned(),
    })?;
    Ok(ExpirationHorizon { amount, unit })
}

/// One registration joined to its optional policy columns.
#[derive(sqlx::FromRow)]
struct PolicyRow {
    /// Logical table name.
    fqn: String,
    /// Stored amount, `NULL` without a policy.
    horizon_amount: Option<i32>,
    /// Stored unit, `NULL` without a policy.
    horizon_unit: Option<String>,
    /// Last write time, `NULL` without a policy.
    updated_at: Option<DateTime<Utc>>,
}

impl PolicyRow {
    /// Decodes the joined columns; any `NULL` policy column means no policy.
    fn decode(self) -> Result<RegisteredTableExpiration, SqlError> {
        let policy = match (self.horizon_amount, self.horizon_unit, self.updated_at) {
            (Some(amount), Some(unit), Some(updated_at)) => Some(TableExpirationPolicy {
                horizon: decode_horizon(amount, &unit)?,
                updated_at,
            }),
            _ => None,
        };
        Ok(RegisteredTableExpiration {
            fqn: self.fqn,
            policy,
        })
    }
}
