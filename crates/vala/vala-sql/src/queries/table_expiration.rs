//! Reads and writes of one tenant's stored retention:
//! `vala.table_expiration_policies` (the tenant's exact table rules),
//! `vala.tenant_expiration_defaults` (the tenant default), and the operator's
//! ceilings in `vala.operator_expiration_rules` and
//! `vala.operator_expiration_defaults`. The default retention of the tenant's
//! plan, in `wyrd.tenant_policies`, stands in for an operator default until one
//! is set.
//!
//! Every statement carries an explicit `data_tenant_id` predicate under FORCE
//! RLS. A tenant rule row exists only for an active registered table: writes
//! join `vala.bifrost_tables`, so a name the tenant has not registered changes
//! nothing and reports as absent. A rule with a `NULL` horizon explicitly
//! retains (for the operator: imposes no ceiling); an absent rule inherits.
//! Tenants read the operator rows; only an operator session writes them.
// raw-query grep allowlist: the expiration policy tables post-date the sqlx offline cache.

use chrono::{DateTime, Utc};
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::expiration::{
    ExpirationBounds, ExpirationHorizon, ExpirationUnit, TableExpirationPolicy, TenantRetention,
};

use crate::{SqlError, TenantConn};

/// Columns of [`InheritedRow`] for the table aliased `t` (columns
/// `data_tenant_id`, `fqn`), read through [`inherited_joins`].
macro_rules! inherited_columns {
    () => {
        "d.horizon_amount AS default_amount, d.horizon_unit AS default_unit, \
         o.fqn IS NOT NULL AS has_operator_rule, \
         o.horizon_amount AS operator_amount, o.horizon_unit AS operator_unit, \
         COALESCE(od.horizon_amount, \
                  (tp.plan_resources #>> '{default_retention,amount}')::integer) \
             AS operator_default_amount, \
         COALESCE(od.horizon_unit, tp.plan_resources #>> '{default_retention,unit}') \
             AS operator_default_unit"
    };
}
pub(crate) use inherited_columns;

/// Joins of the tenant default, the operator's rule and default, and the policy
/// whose plan supplies the default the operator leaves unset, for the table
/// aliased `t`, each on its primary key.
macro_rules! inherited_joins {
    () => {
        " LEFT JOIN vala.tenant_expiration_defaults d \
            ON d.data_tenant_id = t.data_tenant_id \
          LEFT JOIN vala.operator_expiration_rules o \
            ON o.data_tenant_id = t.data_tenant_id AND o.fqn = t.fqn \
          LEFT JOIN vala.operator_expiration_defaults od \
            ON od.data_tenant_id = t.data_tenant_id \
          LEFT JOIN wyrd.tenant_policies tp \
            ON tp.data_tenant_id = t.data_tenant_id "
    };
}
pub(crate) use inherited_joins;

/// One registered table and its stored retention, as one tenant sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredTableExpiration {
    /// Logical fully-qualified table name, such as `bifrost.datasets.events`.
    pub fqn: String,
    /// The tenant's exact rule, `None` when it stores none.
    pub policy: Option<TableExpirationPolicy>,
    /// The tenant default and the operator's ceiling for the table; its
    /// `rule` is always `None` (see `policy`).
    pub inherited: TenantRetention,
}

/// Lists one page of the bound tenant's active registered tables that may
/// expire, with each stored rule and inherited retention, ordered by name, in
/// one statement.
///
/// A table may expire when its name is one of `builtins` or starts with
/// `prefix` (the caller-registered namespace); both predicates run in SQL
/// before the page limit, so a page never needs a follow-up read. The page
/// resumes strictly after `after` (empty for the first page) and holds at
/// most `limit` rows. Both sides seek from the cursor: the registration walk
/// uses the active-row `(data_tenant_id, fqn)` index, and the joined policy
/// scan repeats the cursor bound so it does not read the policies of earlier
/// pages. The tenant default and operator rows join on their primary keys.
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
    let rows: Vec<PolicyRow> = sqlx::query_as(concat!(
        "SELECT t.fqn, p.horizon_amount, p.horizon_unit, p.updated_at, ",
        inherited_columns!(),
        " FROM vala.bifrost_tables t \
          LEFT JOIN vala.table_expiration_policies p \
            ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn AND p.fqn > $4",
        inherited_joins!(),
        "WHERE t.data_tenant_id = $1 AND t.status = 'active' AND t.fqn > $4 \
           AND (t.fqn = ANY($2::text[]) OR starts_with(t.fqn, $3)) \
         ORDER BY t.fqn \
         LIMIT $5",
    ))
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

/// Reads one table's registration, stored rule and inherited retention,
/// locking the registration row for the rest of the caller's transaction.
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
    let row: Option<PolicyRow> = sqlx::query_as(concat!(
        "SELECT t.fqn, p.horizon_amount, p.horizon_unit, p.updated_at, ",
        inherited_columns!(),
        " FROM vala.bifrost_tables t \
          LEFT JOIN vala.table_expiration_policies p \
            ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn",
        inherited_joins!(),
        "WHERE t.data_tenant_id = $1 AND t.fqn = $2 AND t.status = 'active' \
           FOR UPDATE OF t",
    ))
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(PolicyRow::decode).transpose()
}

/// Stores the bound tenant's rule for one active table, in one statement that
/// locks the table's registration row for the rest of the caller's
/// transaction and returns the rule with the retention the table inherits
/// (the tenant default and the operator's ceiling). `None` stores an
/// explicit retain.
///
/// `PostgreSQL` stamps `updated_at` with `statement_timestamp()`. Returns
/// `None`, writing nothing, when the tenant has no active table of that name.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or a stored inherited row
/// does not decode.
pub async fn put(
    conn: &mut TenantConn<'_>,
    fqn: &str,
    horizon: Option<ExpirationHorizon>,
) -> Result<Option<(TableExpirationPolicy, TenantRetention)>, SqlError> {
    let (amount, unit) = encode_horizon(horizon)?;
    let row: Option<WrittenRow> = sqlx::query_as(concat!(
        "
        WITH t AS (
            SELECT data_tenant_id, fqn FROM vala.bifrost_tables
             WHERE data_tenant_id = $1 AND fqn = $2 AND status = 'active'
               FOR UPDATE
        ), w AS (
            INSERT INTO vala.table_expiration_policies
                   (data_tenant_id, fqn, horizon_amount, horizon_unit, updated_at)
            SELECT t.data_tenant_id, t.fqn, $3, $4, statement_timestamp() FROM t
            ON CONFLICT (data_tenant_id, fqn) DO UPDATE
               SET horizon_amount = EXCLUDED.horizon_amount,
                   horizon_unit   = EXCLUDED.horizon_unit,
                   updated_at     = EXCLUDED.updated_at
            RETURNING fqn, updated_at
        )
        SELECT w.updated_at, ",
        inherited_columns!(),
        " FROM t JOIN w ON w.fqn = t.fqn",
        inherited_joins!(),
    ))
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .bind(amount)
    .bind(unit)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(|row| {
        Ok((
            TableExpirationPolicy {
                horizon,
                updated_at: row.updated_at,
            },
            TenantRetention {
                rule: Some(horizon),
                ..row.inherited.decode()?
            },
        ))
    })
    .transpose()
}

/// A written rule's stamp with the retention its table inherits.
#[derive(sqlx::FromRow)]
struct WrittenRow {
    /// When the rule was stored.
    updated_at: DateTime<Utc>,
    /// The tenant default and operator columns.
    #[sqlx(flatten)]
    inherited: InheritedRow,
}

/// Removes the bound tenant's policy for one active table, in one statement
/// that locks the table's registration row for the rest of the caller's
/// transaction and returns the retention the table then inherits; a table
/// with no policy is a no-op.
///
/// Returns `None`, removing nothing, when the tenant has no active table of
/// that name.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or a stored inherited row
/// does not decode.
pub async fn clear(
    conn: &mut TenantConn<'_>,
    fqn: &str,
) -> Result<Option<TenantRetention>, SqlError> {
    let row: Option<InheritedRow> = sqlx::query_as(concat!(
        "
        WITH t AS (
            SELECT data_tenant_id, fqn FROM vala.bifrost_tables
             WHERE data_tenant_id = $1 AND fqn = $2 AND status = 'active'
               FOR UPDATE
        ), gone AS (
            DELETE FROM vala.table_expiration_policies p USING t
             WHERE p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn
        )
        SELECT ",
        inherited_columns!(),
        " FROM t",
        inherited_joins!(),
    ))
    .bind(conn.data_tenant_id().as_uuid())
    .bind(fqn)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(InheritedRow::decode).transpose()
}

/// One table's stored rule with the tenant default and operator ceilings it
/// inherits, whether or not the table has a rule.
const STORED_RETENTION_SQL: &str = concat!(
    "SELECT p.fqn IS NOT NULL AS has_rule, p.horizon_amount AS rule_amount, \
            p.horizon_unit AS rule_unit, ",
    inherited_columns!(),
    " FROM (VALUES ($1::uuid, $2::text)) AS t (data_tenant_id, fqn) \
      LEFT JOIN vala.table_expiration_policies p \
        ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn",
    inherited_joins!(),
);

/// The tenant's rules on active tables, by table name.
const TENANT_RULES_SQL: &str = r"
        SELECT p.fqn, p.horizon_amount, p.horizon_unit
          FROM vala.table_expiration_policies p
          JOIN vala.bifrost_tables t
            ON t.data_tenant_id = p.data_tenant_id AND t.fqn = p.fqn
         WHERE p.data_tenant_id = $1 AND t.status = 'active'
         ORDER BY p.fqn
        ";

/// The operator default beside each operator rule, unordered, with the
/// tenant's policy revision in the same snapshot; one row with no rule when
/// there are none.
const OPERATOR_RETENTION_SQL: &str = r"
        SELECT o.fqn, o.horizon_amount, o.horizon_unit, d.horizon_amount, d.horizon_unit,
               p.revision
          FROM (VALUES ($1::uuid)) AS one (data_tenant_id)
          LEFT JOIN wyrd.tenant_policies p
            ON p.data_tenant_id = one.data_tenant_id
          LEFT JOIN vala.operator_expiration_defaults d
            ON d.data_tenant_id = one.data_tenant_id
          LEFT JOIN vala.operator_expiration_rules o
            ON o.data_tenant_id = one.data_tenant_id
        ";

/// Reads all stored retention bearing on one table of the bound tenant (its
/// rule, its default and the operator's ceiling), in one statement without
/// locking.
///
/// Forge re-reads this under its task claim so a rule, default or ceiling
/// changed after planning is honored before the destructive commit.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or a stored row does not decode.
pub async fn stored_retention(
    conn: &mut TenantConn<'_>,
    fqn: &str,
) -> Result<TenantRetention, SqlError> {
    let row: RetentionRow = sqlx::query_as(STORED_RETENTION_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(fqn)
        .fetch_one(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    row.decode()
}

/// One table's rule presence and columns with its inherited columns.
#[derive(sqlx::FromRow)]
pub(crate) struct RetentionRow {
    /// Whether the tenant stores a rule for the table.
    has_rule: bool,
    /// Rule amount, `NULL` without a rule or for an explicit retain.
    rule_amount: Option<i32>,
    /// Rule unit, `NULL` without a rule or for an explicit retain.
    rule_unit: Option<String>,
    /// The tenant default and operator columns.
    #[sqlx(flatten)]
    inherited: InheritedRow,
}

impl RetentionRow {
    /// Decodes the rule and the inherited retention.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::InvariantViolation`] for a stored pair that does
    /// not decode.
    pub(crate) fn decode(self) -> Result<TenantRetention, SqlError> {
        let rule = self
            .has_rule
            .then(|| decode_optional(self.rule_amount, self.rule_unit.as_deref()))
            .transpose()?;
        Ok(TenantRetention {
            rule,
            ..self.inherited.decode()?
        })
    }
}

/// The tenant default and the operator's rule and default for one table, as
/// [`inherited_columns`] names them.
#[derive(sqlx::FromRow)]
pub(crate) struct InheritedRow {
    /// Tenant default amount, `NULL` without one.
    default_amount: Option<i32>,
    /// Tenant default unit, `NULL` without one.
    default_unit: Option<String>,
    /// Whether the operator stores a rule for the table.
    has_operator_rule: bool,
    /// Operator rule amount, `NULL` without a rule or for no ceiling.
    operator_amount: Option<i32>,
    /// Operator rule unit, `NULL` without a rule or for no ceiling.
    operator_unit: Option<String>,
    /// Operator default amount, or the plan's; `NULL` without either.
    operator_default_amount: Option<i32>,
    /// Operator default unit, or the plan's; `NULL` without either.
    operator_default_unit: Option<String>,
}

impl InheritedRow {
    /// The retention these columns store, without a tenant rule.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::InvariantViolation`] for a stored pair that does
    /// not decode.
    fn decode(self) -> Result<TenantRetention, SqlError> {
        Ok(TenantRetention {
            rule: None,
            default: decode_optional(self.default_amount, self.default_unit.as_deref())?,
            operator_rule: self
                .has_operator_rule
                .then(|| decode_optional(self.operator_amount, self.operator_unit.as_deref()))
                .transpose()?,
            operator_default: decode_optional(
                self.operator_default_amount,
                self.operator_default_unit.as_deref(),
            )?,
        })
    }
}

/// Reads the bound tenant's default retention; `None` stores no default.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or the stored row does not decode.
pub async fn tenant_default(
    conn: &mut TenantConn<'_>,
) -> Result<Option<ExpirationHorizon>, SqlError> {
    let row: Option<(i32, String)> = sqlx::query_as(
        "SELECT horizon_amount, horizon_unit FROM vala.tenant_expiration_defaults \
         WHERE data_tenant_id = $1",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    row.map(|(amount, unit)| decode_horizon(amount, &unit))
        .transpose()
}

/// Stores the bound tenant's default retention in one statement; `None`
/// removes it, so tables keep their declared defaults.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub async fn put_tenant_default(
    conn: &mut TenantConn<'_>,
    horizon: Option<ExpirationHorizon>,
) -> Result<(), SqlError> {
    let (amount, unit) = encode_horizon(horizon)?;
    sqlx::query(
        r"
        WITH gone AS (
            DELETE FROM vala.tenant_expiration_defaults
             WHERE data_tenant_id = $1 AND $2::int4 IS NULL
        )
        INSERT INTO vala.tenant_expiration_defaults
               (data_tenant_id, horizon_amount, horizon_unit, updated_at)
        SELECT $1, $2, $3, statement_timestamp() WHERE $2::int4 IS NOT NULL
        ON CONFLICT (data_tenant_id) DO UPDATE
           SET horizon_amount = EXCLUDED.horizon_amount,
               horizon_unit   = EXCLUDED.horizon_unit,
               updated_at     = EXCLUDED.updated_at
        ",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(amount)
    .bind(unit)
    .execute(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    Ok(())
}

/// Every exact rule the bound tenant stores for an active table, ordered by
/// name, in one statement.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or a stored row does not decode.
// ponytail: unpaged; a tenant's rules are bounded by its registered tables.
// Page this read if tenants store rules for tens of thousands of tables.
pub async fn tenant_rules(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<(String, Option<ExpirationHorizon>)>, SqlError> {
    let rows: Vec<(String, Option<i32>, Option<String>)> = sqlx::query_as(TENANT_RULES_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    rows.into_iter()
        .map(|(fqn, amount, unit)| Ok((fqn, decode_optional(amount, unit.as_deref())?)))
        .collect()
}

/// The operator's retention ceilings for `tenant`: its default and every
/// exact rule, ordered by table name.
pub type OperatorRetention = (
    Option<ExpirationHorizon>,
    Vec<(String, Option<ExpirationHorizon>)>,
);

/// Reads the operator's retention ceilings for `tenant` in one statement,
/// with the policy revision they belong to.
///
/// Every ceiling write advances that revision in its own transaction, so a
/// concurrent read that saw the same revision saw the same policy. `None`
/// means the session sees no policy for `tenant`.
///
/// Runs on a tenant transaction of `tenant` or on an operator transaction.
///
/// # Errors
///
/// Returns [`SqlError`] when the query fails or a stored row does not decode.
// ponytail: unpaged; an operator's rules for one tenant are few. Page this
// read if operators store rules for tens of thousands of tables.
pub async fn operator_retention(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<(Option<Uuid>, OperatorRetention), SqlError> {
    type Row = (
        Option<String>,
        Option<i32>,
        Option<String>,
        Option<i32>,
        Option<String>,
        Option<Uuid>,
    );
    let rows: Vec<Row> = sqlx::query_as(OPERATOR_RETENTION_SQL)
        .bind(tenant.as_uuid())
        .fetch_all(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    let mut revision = None;
    let mut default = None;
    let mut rules = Vec::with_capacity(rows.len());
    for (fqn, amount, unit, default_amount, default_unit, policy) in rows {
        revision = policy;
        default = decode_optional(default_amount, default_unit.as_deref())?;
        if let Some(fqn) = fqn {
            rules.push((fqn, decode_optional(amount, unit.as_deref())?));
        }
    }
    rules.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok((revision, (default, rules)))
}

/// Replaces the operator's retention ceilings for `tenant` with `default`
/// and `rules`, in one statement on the caller's operator transaction.
///
/// Rules may name tables the tenant has not registered yet; the caller
/// validates names. The tables' statement triggers refuse any session that
/// is not an operator session.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails (including outside an
/// operator session) or an amount exceeds `i32`.
pub async fn replace_operator_retention(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    default: Option<ExpirationHorizon>,
    rules: &[(String, Option<ExpirationHorizon>)],
) -> Result<(), SqlError> {
    let (default_amount, default_unit) = encode_horizon(default)?;
    let mut tables = Vec::with_capacity(rules.len());
    let mut amounts = Vec::with_capacity(rules.len());
    let mut units = Vec::with_capacity(rules.len());
    for (table, horizon) in rules {
        let (amount, unit) = encode_horizon(*horizon)?;
        tables.push(table.as_str());
        amounts.push(amount);
        units.push(unit);
    }
    sqlx::query(
        r"
        WITH gone_rules AS (
            DELETE FROM vala.operator_expiration_rules
             WHERE data_tenant_id = $1 AND fqn <> ALL($4::text[])
        ), rules AS (
            INSERT INTO vala.operator_expiration_rules
                   (data_tenant_id, fqn, horizon_amount, horizon_unit)
            SELECT $1, r.fqn, r.amount, r.unit
              FROM unnest($4::text[], $5::int4[], $6::text[]) AS r (fqn, amount, unit)
            ON CONFLICT (data_tenant_id, fqn) DO UPDATE
               SET horizon_amount = EXCLUDED.horizon_amount,
                   horizon_unit   = EXCLUDED.horizon_unit
        ), gone_default AS (
            DELETE FROM vala.operator_expiration_defaults
             WHERE data_tenant_id = $1 AND $2::int4 IS NULL
        )
        INSERT INTO vala.operator_expiration_defaults
               (data_tenant_id, horizon_amount, horizon_unit)
        SELECT $1, $2, $3 WHERE $2::int4 IS NOT NULL
        ON CONFLICT (data_tenant_id) DO UPDATE
           SET horizon_amount = EXCLUDED.horizon_amount,
               horizon_unit   = EXCLUDED.horizon_unit
        ",
    )
    .bind(tenant.as_uuid())
    .bind(default_amount)
    .bind(default_unit)
    .bind(tables)
    .bind(amounts)
    .bind(units)
    .execute(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    Ok(())
}

/// The cutoff `bounds` reach back to from `PostgreSQL`'s
/// `statement_timestamp()`, or `None` when they retain.
///
/// Retention cutoffs are coordination time, so the caller binds only the
/// horizons and the statement derives the instant, as
/// [`ExpirationBounds::cutoff`] defines it: the latest ceiling cutoff, moved
/// back to the minimum's cutoff when that is earlier. Days are exact 24-hour
/// days and months are calendar months counted in UTC, clamping to the end
/// of a shorter month. Forge runs it under the tenant's task claim to
/// revalidate a planned removal.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub async fn cutoff(
    conn: &mut TenantConn<'_>,
    bounds: &ExpirationBounds,
) -> Result<Option<DateTime<Utc>>, SqlError> {
    cutoff_on(&mut **conn.transaction(), bounds).await
}

/// [`cutoff`] on any executor; the statement reads no table.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub(crate) async fn cutoff_on<'e, E: sqlx::PgExecutor<'e>>(
    executor: E,
    bounds: &ExpirationBounds,
) -> Result<Option<DateTime<Utc>>, SqlError> {
    let mut amounts = Vec::with_capacity(bounds.ceilings.len());
    let mut units = Vec::with_capacity(bounds.ceilings.len());
    for horizon in &bounds.ceilings {
        let (amount, unit) = encode_horizon(Some(*horizon))?;
        amounts.push(amount);
        units.push(unit);
    }
    let (minimum_amount, minimum_unit) = encode_horizon(bounds.minimum)?;
    let (cutoff,): (Option<DateTime<Utc>>,) = sqlx::query_as(
        r"
        SELECT CASE WHEN c.ceiling IS NULL THEN NULL
                    ELSE LEAST(c.ceiling,
                        (statement_timestamp() AT TIME ZONE 'UTC'
                         - CASE $4::text WHEN 'days' THEN make_interval(days => $3::int4)
                                         ELSE make_interval(months => $3::int4) END)
                        AT TIME ZONE 'UTC') END
          FROM (SELECT max((statement_timestamp() AT TIME ZONE 'UTC'
                            - CASE h.unit WHEN 'days' THEN make_interval(days => h.amount)
                                          ELSE make_interval(months => h.amount) END)
                           AT TIME ZONE 'UTC') AS ceiling
                  FROM unnest($1::int4[], $2::text[]) AS h (amount, unit)) AS c
        ",
    )
    .bind(amounts)
    .bind(units)
    .bind(minimum_amount)
    .bind(minimum_unit)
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

/// Binds one optional horizon as its nullable amount and unit columns.
///
/// # Errors
///
/// Returns [`SqlError::InvariantViolation`] when the amount exceeds `i32`.
fn encode_horizon(
    horizon: Option<ExpirationHorizon>,
) -> Result<(Option<i32>, Option<&'static str>), SqlError> {
    let Some(horizon) = horizon else {
        return Ok((None, None));
    };
    let amount = i32::try_from(horizon.amount).map_err(|_| SqlError::InvariantViolation {
        detail: "expiration horizon amount exceeds i32".to_owned(),
    })?;
    Ok((Some(amount), Some(unit_token(horizon.unit))))
}

/// Decodes one nullable stored horizon pair; both `NULL` is no horizon.
///
/// # Errors
///
/// Returns [`SqlError::InvariantViolation`] for a half-null pair, which the
/// table's CHECK constraint refuses, or a pair that does not decode.
pub(crate) fn decode_optional(
    amount: Option<i32>,
    unit: Option<&str>,
) -> Result<Option<ExpirationHorizon>, SqlError> {
    match (amount, unit) {
        (Some(amount), Some(unit)) => decode_horizon(amount, unit).map(Some),
        (None, None) => Ok(None),
        _ => Err(SqlError::InvariantViolation {
            detail: "expiration horizon amount and unit are not both set".to_owned(),
        }),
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

/// One registration joined to its optional rule and inherited columns.
#[derive(sqlx::FromRow)]
struct PolicyRow {
    /// Logical table name.
    fqn: String,
    /// Stored amount, `NULL` without a rule or for an explicit retain.
    horizon_amount: Option<i32>,
    /// Stored unit, `NULL` without a rule or for an explicit retain.
    horizon_unit: Option<String>,
    /// Last write time, `NULL` exactly when no rule is stored.
    updated_at: Option<DateTime<Utc>>,
    /// The tenant default and operator columns.
    #[sqlx(flatten)]
    inherited: InheritedRow,
}

impl PolicyRow {
    /// Decodes the joined columns; a `NULL` write time means no rule.
    fn decode(self) -> Result<RegisteredTableExpiration, SqlError> {
        let policy = self
            .updated_at
            .map(|updated_at| {
                Ok::<_, SqlError>(TableExpirationPolicy {
                    horizon: decode_optional(self.horizon_amount, self.horizon_unit.as_deref())?,
                    updated_at,
                })
            })
            .transpose()?;
        Ok(RegisteredTableExpiration {
            fqn: self.fqn,
            policy,
            inherited: self.inherited.decode()?,
        })
    }
}

#[cfg(test)]
mod pg_tests {
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{OPERATOR_RETENTION_SQL, STORED_RETENTION_SQL, TENANT_RULES_SQL};

    /// The tenant's retention reads seek their tables by key, and its rule
    /// listing can be read in key order, without a sort or a full scan.
    ///
    /// # Panics
    /// Panics when the fixture or `EXPLAIN` fails, or a plan scans or sorts.
    #[tokio::test]
    async fn retention_reads_seek_by_key_without_sorting() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut **conn.transaction())
            .await
            .expect("disable sequential scans");
        for (sql, fqn) in [
            (STORED_RETENTION_SQL, Some("bifrost.events")),
            (TENANT_RULES_SQL, None),
        ] {
            let explain = format!("EXPLAIN {sql}");
            let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(explain)).bind(tenant);
            if let Some(fqn) = fqn {
                query = query.bind(fqn);
            }
            let plan: Vec<String> = query
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("plan");
            let plan = plan.join("\n");
            assert!(
                !plan.contains("Seq Scan") && !plan.contains("Sort"),
                "keyed read without scan or sort: {plan}"
            );
        }
    }

    /// With 2,000 tenants' policies, defaults and ten rules each, and the
    /// planner's own settings, the operator listing seeks every table through
    /// its key, without a full scan or a sort, on the operator transaction
    /// that runs it.
    ///
    /// # Panics
    /// Panics when the fixture, seed or `EXPLAIN` fails, or the plan misses an
    /// index, scans or sorts.
    #[tokio::test]
    async fn the_operator_listing_seeks_by_key_among_many_tenants() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed begins");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *seed)
            .await
            .expect("operator session");
        // Creating a tenant creates its policy row.
        let tenants: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'plan-' || g, 'Plan', 'active' FROM generate_series(1, 2000) g
             RETURNING data_tenant_id",
        )
        .fetch_all(&mut *seed)
        .await
        .expect("tenants seed");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_defaults (data_tenant_id, horizon_amount, horizon_unit)
             SELECT t, 90, 'days' FROM unnest($1::uuid[]) t",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("defaults seed");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_rules (data_tenant_id, fqn, horizon_amount, horizon_unit)
             SELECT t, 'bifrost.datasets.rule_' || g, 30, 'days'
               FROM unnest($1::uuid[]) t, generate_series(1, 10) g",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("rules seed");
        seed.commit().await.expect("seed commits");
        sqlx::query(
            "ANALYZE wyrd.tenant_policies, vala.operator_expiration_defaults,
                     vala.operator_expiration_rules",
        )
        .execute(&superuser)
        .await
        .expect("analyzes");

        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator conn");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN {OPERATOR_RETENTION_SQL}"
        )))
        .bind(tenants[17])
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("plan");
        let plan = plan.join("\n");
        for index in [
            "tenant_policies_pkey",
            "operator_expiration_defaults_pkey",
            "operator_expiration_rules_pkey",
        ] {
            assert!(plan.contains(index), "the listing seeks {index}: {plan}");
        }
        assert!(
            !plan.contains("Seq Scan") && !plan.contains("Sort"),
            "keyed read without scan or sort: {plan}"
        );
    }
}
