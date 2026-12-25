//! Tenant resource policy revisions, live budget usage totals, and pricing.
//!
//! `wyrd.tenant_policies` holds each tenant's current effective revision with
//! its tenant-editable rules, operator-protected rules and plan defaults. Real-time
//! budget measurements live directly in `wyrd.tenant_ingress_budget_usage`
//! (per-server ingress totals) and `wyrd.tenant_storage_summary` (reconciled
//! standalone storage). Replicas read all three together in one bounded query
//! ([`tenant_policy_entries`]) and invalidate cached entries via
//! `NOTIFY wyrd_tenant_policy`.
//!
//! Every policy change goes through [`write_resources`] or [`advance`]: one
//! statement that mints the revision and notifies cached replicas; a stale
//! expected-revision write changes nothing.
// raw-query grep allowlist: the policy tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use sqlx::types::Json;
use sqlx::{AssertSqlSafe, Error};
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::subscription::{CycleUsage, DelinquencyStage};
use wyrd_spec::tenant_policy::{TenantResourcePolicyV1, UsagePricingDocument};

use crate::{OperatorPool, TenantConn};

/// One tenant's current resource policy row.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TenantPolicyRow {
    /// Tenant the row belongs to.
    pub data_tenant_id: Uuid,
    /// Effective revision, a UUIDv7 minted by PostgreSQL.
    pub revision: Uuid,
    /// When the revision took effect, by the database clock.
    pub effective_from: DateTime<Utc>,
    /// Tenant-editable resource rules, without retention.
    pub resources: Json<TenantResourcePolicyV1>,
    /// Operator-protected resource rules.
    pub operator_resources: Json<TenantResourcePolicyV1>,
    /// Default allowances of the tenant's plan.
    pub plan_resources: Json<TenantResourcePolicyV1>,
}

/// One tenant's effective policy rules together with its live ingress and
/// storage budget measurements, as a replica caches them.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TenantPolicyEntryRow {
    /// Tenant the entry belongs to.
    pub data_tenant_id: Uuid,
    /// Effective revision.
    pub revision: Uuid,
    /// Whether any source configures a budget.
    pub has_budget: bool,
    /// Tenant-editable resource rules.
    pub resources: Json<TenantResourcePolicyV1>,
    /// Operator-protected resource rules.
    pub operator_resources: Json<TenantResourcePolicyV1>,
    /// Default allowances of the tenant's plan.
    pub plan_resources: Json<TenantResourcePolicyV1>,
    /// UTC start of the current day period used for ingress aggregation.
    pub day_start: DateTime<Utc>,
    /// UTC start of the current month period used for ingress aggregation.
    pub month_start: DateTime<Utc>,
    /// Summed current-day ingress bytes across all servers, when present.
    pub ingress_day_bytes: Option<i64>,
    /// Latest real sync timestamp across current-day server rows, when present.
    pub ingress_day_measured_at: Option<DateTime<Utc>>,
    /// Summed current-month ingress bytes across all servers, when present.
    pub ingress_month_bytes: Option<i64>,
    /// Latest real sync timestamp across current-month server rows, when present.
    pub ingress_month_measured_at: Option<DateTime<Utc>>,
    /// Reconciled standalone object bytes, when a storage summary exists.
    pub storage_standalone_bytes: Option<i64>,
    /// Reconciled total physical bytes, when a storage summary exists.
    pub storage_stored_bytes: Option<i64>,
    /// Real reconciliation timestamp of the storage summary, when present.
    pub storage_measured_at: Option<DateTime<Utc>>,
    /// Whether the tenant has more members with access than its plan, or the operator's
    /// override of the plan, allows.
    pub over_seat_limit: bool,
    /// Whether the workspace is being deleted or gone.
    pub deleting: bool,
    /// Start of the subscription's current cycle; absent without one.
    pub cycle_starts_at: Option<DateTime<Utc>>,
    /// Exclusive end of that cycle.
    pub cycle_ends_at: Option<DateTime<Utc>>,
    /// Ingress measured in that cycle, once measured.
    pub cycle_usage: Option<Json<CycleUsage>>,
    /// How far the subscription's unpaid renewal has gone; absent without one.
    pub delinquency: Option<Json<DelinquencyStage>>,
}

/// One tenant's cache entry with what the operator's view adds to it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OperatorPolicyRow {
    /// Rules of every source and the live measurements.
    #[sqlx(flatten)]
    pub entry: TenantPolicyEntryRow,
    /// When the revision took effect, by the database clock.
    pub effective_from: DateTime<Utc>,
    /// The tenant's display name.
    pub display_name: String,
}

/// The source a resource write replaces; the other sources are preserved.
#[derive(Debug, Clone, Copy)]
pub enum ResourceWrite<'a> {
    /// Replace the tenant-editable rules.
    Tenant(&'a TenantResourcePolicyV1),
    /// Replace the operator-protected rules; needs an operator session.
    Operator(&'a TenantResourcePolicyV1),
    /// Replace the plan's default allowances, keeping every explicit
    /// operator override; needs an operator session.
    Plan(&'a TenantResourcePolicyV1),
}

/// One stored pricing revision.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UsagePricingRow {
    /// Tenant the revision prices.
    pub data_tenant_id: Uuid,
    /// Pricing revision, a UUIDv7 minted by PostgreSQL.
    pub revision: Uuid,
    /// Start of the UTC calendar month it applies from.
    pub effective_from: DateTime<Utc>,
    /// The pricing document.
    pub document: Json<UsagePricingDocument>,
}

/// Reads one tenant's policy row: its revision, effective time and every
/// rule source.
const POLICY_SQL: &str = "
SELECT data_tenant_id, revision, effective_from, resources, operator_resources, plan_resources
  FROM wyrd.tenant_policies
 WHERE data_tenant_id = $1";

/// Mints a revision on a matching row. `$2` NULL skips the expected-revision
/// check; `$3`/`$4`/`$5` NULL keep that source.
const WRITE_SQL: &str = "
UPDATE wyrd.tenant_policies
   SET revision = wyrd.uuid_v7(),
       effective_from = statement_timestamp(),
       resources = COALESCE($3, resources),
       operator_resources = COALESCE($4, operator_resources),
       plan_resources = COALESCE($5, plan_resources)
 WHERE data_tenant_id = $1 AND ($2::uuid IS NULL OR revision = $2)
RETURNING data_tenant_id, revision, effective_from, resources, operator_resources, plan_resources";

/// Reads the cache entries of a set of tenants in one bounded statement: each
/// policy joined with live active-period ingress totals from
/// `wyrd.tenant_ingress_budget_usage` and the reconciled storage summary from
/// `wyrd.tenant_storage_summary`.
const ENTRIES_SQL: &str = "
SELECT p.data_tenant_id, p.revision, p.has_budget,
       p.resources, p.operator_resources, p.plan_resources,
       b.day_start, b.month_start,
       i.ingress_day_bytes, i.ingress_day_measured_at,
       i.ingress_month_bytes, i.ingress_month_measured_at,
       s.standalone_bytes AS storage_standalone_bytes,
       s.stored_bytes AS storage_stored_bytes,
       s.measured_at AS storage_measured_at,
       p.plan_resources->>'member_limit' IS NOT NULL AND EXISTS (
           SELECT 1 FROM wyrd.auth_users m
            WHERE m.data_tenant_id = p.data_tenant_id AND m.status = 'active'
           OFFSET COALESCE((p.operator_resources->>'member_limit')::integer,
                           (p.plan_resources->>'member_limit')::integer) LIMIT 1
       ) AS over_seat_limit,
       COALESCE((SELECT closing.status IN ('deleting', 'deleted')
                   FROM platform.tenants closing
                  WHERE closing.data_tenant_id = p.data_tenant_id), false) AS deleting,
       c.starts_at AS cycle_starts_at, c.ends_at AS cycle_ends_at, c.usage AS cycle_usage,
       (SELECT d.delinquency->'stage' FROM wyrd.subscription_cycles d
         WHERE d.data_tenant_id = p.data_tenant_id
           AND d.delinquency IS NOT NULL AND d.delinquency->>'ended' IS NULL) AS delinquency
  FROM wyrd.tenant_policies p
  CROSS JOIN (
      SELECT date_trunc('day', statement_timestamp() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS day_start,
             date_trunc('month', statement_timestamp() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS month_start
  ) b
  LEFT JOIN LATERAL (
      SELECT COALESCE(SUM(u.bytes) FILTER (
                 WHERE u.period_kind = 'calendar_day_utc'
                   AND u.period_start = b.day_start
             ), 0)::bigint AS ingress_day_bytes,
             MAX(u.updated_at) FILTER (
                 WHERE u.period_kind = 'calendar_day_utc'
                   AND u.period_start = b.day_start
             ) AS ingress_day_measured_at,
             COALESCE(SUM(u.bytes) FILTER (
                 WHERE u.period_kind = 'calendar_month_utc'
                   AND u.period_start = b.month_start
             ), 0)::bigint AS ingress_month_bytes,
             MAX(u.updated_at) FILTER (
                 WHERE u.period_kind = 'calendar_month_utc'
                   AND u.period_start = b.month_start
             ) AS ingress_month_measured_at
        FROM wyrd.tenant_ingress_budget_usage u
       WHERE u.data_tenant_id = p.data_tenant_id
  ) i ON true
  LEFT JOIN wyrd.tenant_storage_summary s
    ON s.data_tenant_id = p.data_tenant_id
   AND s.data_tenant_id = ANY($1)
  LEFT JOIN LATERAL (
      SELECT starts_at, ends_at, usage FROM wyrd.subscription_cycles
       WHERE data_tenant_id = p.data_tenant_id
       ORDER BY starts_at DESC LIMIT 1
  ) c ON true
 WHERE p.data_tenant_id = ANY($1)";

/// One tenant's [`ENTRIES_SQL`] entry with its effective time and name, for
/// the operator's view.
static OPERATOR_POLICY_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT entry.*, policy.effective_from, t.display_name
           FROM ({ENTRIES_SQL}) AS entry
           JOIN wyrd.tenant_policies policy ON policy.data_tenant_id = entry.data_tenant_id
           JOIN platform.tenants t ON t.data_tenant_id = entry.data_tenant_id"
    )
});

/// Most tenants one [`budget_measurement_page`] statement reads.
const MEASUREMENT_PAGE: i64 = 256;

/// One keyset page of tenants, each with whether its budget is unmeasured.
/// The page is keyed on `platform.tenants`, whose row policy keeps the planner
/// on the primary key, and computes the state per row rather than filtering on
/// it, so its work is bounded however few tenants have a budget.
const MEASUREMENT_PAGE_SQL: &str = "
SELECT t.data_tenant_id,
       COALESCE(p.has_budget, false) AND s.data_tenant_id IS NULL
           AND t.deleted_at IS NULL AS unmeasured
  FROM platform.tenants t
  LEFT JOIN wyrd.tenant_policies p ON p.data_tenant_id = t.data_tenant_id
  LEFT JOIN wyrd.tenant_storage_summary s ON s.data_tenant_id = t.data_tenant_id
 WHERE t.data_tenant_id > $1
 ORDER BY t.data_tenant_id
 LIMIT $2";

/// Schedules a new pricing revision from the start of the next UTC month,
/// so a month already begun keeps the revision it started with.
const PUT_PRICING_SQL: &str = "
INSERT INTO wyrd.usage_pricing_revisions (data_tenant_id, revision, effective_from, document)
VALUES ($1, wyrd.uuid_v7(),
        (date_trunc('month', statement_timestamp() AT TIME ZONE 'UTC') + interval '1 month')
            AT TIME ZONE 'UTC',
        $2)
ON CONFLICT (data_tenant_id, effective_from)
DO UPDATE SET revision = EXCLUDED.revision, document = EXCLUDED.document
RETURNING data_tenant_id, revision, effective_from, document";

/// The revision in effect now and any scheduled after it.
const PRICING_SQL: &str = "
SELECT data_tenant_id, revision, effective_from, document
  FROM wyrd.usage_pricing_revisions
 WHERE data_tenant_id = $1
   AND effective_from >= COALESCE(
       (SELECT max(effective_from) FROM wyrd.usage_pricing_revisions
         WHERE data_tenant_id = $1 AND effective_from <= statement_timestamp()),
       '-infinity')
 ORDER BY effective_from";

/// The usage report's one registry read: the tenant's SYSTEM principal and
/// the pricing revision in effect at `$2`, the latest scheduled at or before
/// it.
const USAGE_REPORT_SQL: &str = "
SELECT (SELECT id FROM wyrd.auth_service_accounts
         WHERE principal_kind = 'system' AND status = 'active') AS system_principal,
       pricing.data_tenant_id, pricing.revision, pricing.effective_from, pricing.document
  FROM (SELECT 1) AS report
  LEFT JOIN LATERAL (
      SELECT data_tenant_id, revision, effective_from, document
        FROM wyrd.usage_pricing_revisions
       WHERE data_tenant_id = $1 AND effective_from <= $2
       ORDER BY effective_from DESC
       LIMIT 1) AS pricing ON true";

/// [`USAGE_REPORT_SQL`]'s row; the pricing columns are all `NULL` when no
/// revision is in effect.
#[derive(sqlx::FromRow)]
struct UsageReportRow {
    /// The tenant's active SYSTEM principal.
    system_principal: Option<Uuid>,
    /// Tenant the pricing revision prices.
    data_tenant_id: Option<Uuid>,
    /// The pricing revision.
    revision: Option<Uuid>,
    /// Month start the revision applies from.
    effective_from: Option<DateTime<Utc>>,
    /// The pricing document.
    document: Option<Json<UsagePricingDocument>>,
}

/// Reads `tenant`'s SYSTEM principal and the pricing revision pinned to the
/// UTC month starting `month_start`, in the usage report's one registry
/// statement.
///
/// A revision applies from the month start it was scheduled for until the
/// next one, so the revision returned for a month never changes once the
/// month has begun. `None` pricing means the month has no configured
/// pricing. Runs on the tenant's RLS-bound connection.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored document
/// no longer decodes.
pub async fn usage_report_reader(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    month_start: DateTime<Utc>,
) -> Result<(Option<Uuid>, Option<UsagePricingRow>), Error> {
    let row = sqlx::query_as::<_, UsageReportRow>(USAGE_REPORT_SQL)
        .bind(tenant.as_uuid())
        .bind(month_start)
        .fetch_one(&mut **conn.transaction())
        .await?;
    let pricing = match (
        row.data_tenant_id,
        row.revision,
        row.effective_from,
        row.document,
    ) {
        (Some(data_tenant_id), Some(revision), Some(effective_from), Some(document)) => {
            Some(UsagePricingRow {
                data_tenant_id,
                revision,
                effective_from,
                document,
            })
        }
        _ => None,
    };
    Ok((row.system_principal, pricing))
}

/// Reads `tenant`'s current policy row.
///
/// A tenant connection sees only its own tenant; an operator transaction
/// sees any. `None` means the tenant does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored source
/// no longer decodes.
pub async fn tenant_policy(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<TenantPolicyRow>, Error> {
    sqlx::query_as::<_, TenantPolicyRow>(POLICY_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads `tenant`'s rules from every source with its live measurements, in one
/// statement of the caller's operator transaction.
///
/// `None` means the tenant does not exist.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored source
/// no longer decodes.
pub async fn operator_policy(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<OperatorPolicyRow>, Error> {
    sqlx::query_as::<_, OperatorPolicyRow>(AssertSqlSafe(OPERATOR_POLICY_SQL.as_str()))
        .bind([tenant.as_uuid()])
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Replaces one resource source when `expected` is still the effective
/// revision, minting a new revision and resetting its refresh state.
///
/// Returns the new row, or `None` when the tenant is missing or `expected`
/// is stale; a stale write changes nothing.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including an
/// operator or plan write outside an operator session.
pub async fn write_resources(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    expected: Uuid,
    write: ResourceWrite<'_>,
) -> Result<Option<TenantPolicyRow>, Error> {
    let (tenant_rules, operator_rules, plan_rules) = match write {
        ResourceWrite::Tenant(rules) => (Some(Json(rules)), None, None),
        ResourceWrite::Operator(rules) => (None, Some(Json(rules)), None),
        ResourceWrite::Plan(rules) => (None, None, Some(Json(rules))),
    };
    sqlx::query_as::<_, TenantPolicyRow>(WRITE_SQL)
        .bind(tenant.as_uuid())
        .bind(Some(expected))
        .bind(tenant_rules)
        .bind(operator_rules)
        .bind(plan_rules)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Advances `tenant`'s effective revision after a change to a policy section
/// owned elsewhere (Gateway governance, retention), resetting its refresh
/// state. Holds the policy row lock until the transaction ends.
///
/// Returns the new row, or `None` when the tenant has no policy row.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn advance(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<TenantPolicyRow>, Error> {
    sqlx::query_as::<_, TenantPolicyRow>(WRITE_SQL)
        .bind(tenant.as_uuid())
        .bind(None::<Uuid>)
        .bind(None::<Json<&TenantResourcePolicyV1>>)
        .bind(None::<Json<&TenantResourcePolicyV1>>)
        .bind(None::<Json<&TenantResourcePolicyV1>>)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads the policy and live budget usage totals of each tenant in `tenants`
/// in one bounded statement, whether or not it has a budget.
///
/// A tenant without a row is absent from the result.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored document
/// no longer decodes.
// tenant-isolation: cross-tenant OperatorPool
pub async fn tenant_policy_entries(
    operator: &OperatorPool,
    tenants: &[Uuid],
) -> Result<Vec<TenantPolicyEntryRow>, Error> {
    sqlx::query_as::<_, TenantPolicyEntryRow>(ENTRIES_SQL)
        .bind(tenants)
        .fetch_all(operator.pool())
        .await
}

/// Schedules `document` as `tenant`'s pricing from the next UTC calendar
/// month, replacing a revision already scheduled for that month.
///
/// Needs an operator transaction: tenants read pricing but never write it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including a foreign
/// key violation for a missing tenant.
pub async fn put_usage_pricing(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    document: &UsagePricingDocument,
) -> Result<UsagePricingRow, Error> {
    sqlx::query_as::<_, UsagePricingRow>(PUT_PRICING_SQL)
        .bind(tenant.as_uuid())
        .bind(Json(document))
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Reads `tenant`'s pricing in effect now followed by any scheduled revision,
/// oldest first; empty when none was ever set.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or a stored document
/// no longer decodes.
pub async fn usage_pricing_schedule(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Vec<UsagePricingRow>, Error> {
    sqlx::query_as::<_, UsagePricingRow>(PRICING_SQL)
        .bind(tenant.as_uuid())
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One tenant's reconciled current physical storage summary.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TenantStorageSummaryRow {
    /// Owning tenant.
    pub data_tenant_id: Uuid,
    /// Reconciled standalone object bytes (Card, File, RUM, Gateway capture).
    pub standalone_bytes: i64,
    /// Operational Bifrost Parquet/metadata bytes (excluded from standalone charges/caps).
    pub bifrost_bytes: i64,
    /// Total physical bytes (`standalone_bytes + bifrost_bytes`).
    pub stored_bytes: i64,
    /// When the summary was measured, on PostgreSQL's clock.
    pub measured_at: DateTime<Utc>,
}

/// One tenant's current storage with how far its storage history is proven,
/// both as of one statement.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct ReportedStorageRow {
    /// Current physical storage.
    #[sqlx(flatten)]
    pub summary: TenantStorageSummaryRow,
    /// Exclusive end of the storage hours proven and published, cut short by
    /// any reported gap; `None` when nothing is proven.
    pub reconciled_through: Option<DateTime<Utc>>,
}

/// One tenant's current storage and proven history as [`ReportedStorageRow`].
///
/// The proof is read from `wyrd.storage_coverage`, where a correction or a gap
/// withdraws it in the statement that reports it. The summary's own
/// `reconciled_through` is only the value its capacity was measured beside.
const REPORTED_STORAGE_SQL: &str = "SELECT s.data_tenant_id, s.standalone_bytes, \
            s.bifrost_bytes, s.stored_bytes, s.measured_at, \
            CASE WHEN c.verified_through IS NOT NULL THEN \
                LEAST(c.verified_through, date_trunc('hour', c.uncertain_from, 'UTC')) \
            END AS reconciled_through \
       FROM wyrd.tenant_storage_summary s \
       LEFT JOIN wyrd.storage_coverage c ON c.data_tenant_id = s.data_tenant_id \
      WHERE s.data_tenant_id = $1";

/// One server's current-period ingress byte total for `wyrd.tenant_ingress_budget_usage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressBudgetWrite {
    /// Owning tenant.
    pub data_tenant_id: Uuid,
    /// `'calendar_day_utc'` or `'calendar_month_utc'`.
    pub period_kind: &'static str,
    /// UTC start of the period.
    pub period_start: DateTime<Utc>,
    /// Absolute bytes accepted by this server in the period so far.
    pub bytes: i64,
}

/// Upserts one server's absolute ingress byte totals into
/// `wyrd.tenant_ingress_budget_usage`, deletes rows from expired periods, and
/// notifies `wyrd_tenant_policy` for budgeted tenants whose synced totals
/// changed so replicas refresh their cached admission entries.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn sync_tenant_ingress_budget_usage(
    operator: &OperatorPool,
    server_id: Uuid,
    writes: &[IngressBudgetWrite],
    day_start: DateTime<Utc>,
    month_start: DateTime<Utc>,
) -> Result<(), Error> {
    if writes.is_empty() {
        sqlx::query(
            "DELETE FROM wyrd.tenant_ingress_budget_usage
              WHERE (period_kind = 'calendar_day_utc' AND period_start < $1)
                 OR (period_kind = 'calendar_month_utc' AND period_start < $2)",
        )
        .bind(day_start)
        .bind(month_start)
        .execute(operator.pool())
        .await?;
        return Ok(());
    }
    let tenants: Vec<Uuid> = writes.iter().map(|w| w.data_tenant_id).collect();
    let kinds: Vec<&str> = writes.iter().map(|w| w.period_kind).collect();
    let starts: Vec<DateTime<Utc>> = writes.iter().map(|w| w.period_start).collect();
    let bytes: Vec<i64> = writes.iter().map(|w| w.bytes).collect();
    sqlx::query(
        "WITH expired AS (
             DELETE FROM wyrd.tenant_ingress_budget_usage
              WHERE (period_kind = 'calendar_day_utc' AND period_start < $1)
                 OR (period_kind = 'calendar_month_utc' AND period_start < $2)
         ),
         incoming AS (
             SELECT tenant_id, period_kind, period_start, bytes
               FROM unnest($4::uuid[], $5::text[], $6::timestamptz[], $7::bigint[])
                 AS v(tenant_id, period_kind, period_start, bytes)
         ),
         changed_tenants AS (
             SELECT DISTINCT i.tenant_id
               FROM incoming i
               LEFT JOIN wyrd.tenant_ingress_budget_usage u
                 ON u.data_tenant_id = i.tenant_id
                AND u.period_kind = i.period_kind
                AND u.period_start = i.period_start
                AND u.server_id = $3
              WHERE u.bytes IS DISTINCT FROM i.bytes
         ),
         upserted AS (
             INSERT INTO wyrd.tenant_ingress_budget_usage
                    (data_tenant_id, period_kind, period_start, server_id, bytes, updated_at)
             SELECT tenant_id, period_kind, period_start, $3, bytes, statement_timestamp()
               FROM incoming
             ON CONFLICT (data_tenant_id, period_kind, period_start, server_id)
             DO UPDATE SET bytes = EXCLUDED.bytes, updated_at = EXCLUDED.updated_at
         )
         SELECT pg_notify('wyrd_tenant_policy', p.data_tenant_id::text)
           FROM wyrd.tenant_policies p
          WHERE p.data_tenant_id IN (SELECT tenant_id FROM changed_tenants)
            AND p.has_budget",
    )
    .bind(day_start)
    .bind(month_start)
    .bind(server_id)
    .bind(tenants)
    .bind(kinds)
    .bind(starts)
    .bind(bytes)
    .execute(operator.pool())
    .await?;
    Ok(())
}

/// Summed active-period ingress bytes and newest real sync timestamps for a
/// tenant from `wyrd.tenant_ingress_budget_usage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantIngressBudgetTotals {
    /// Summed bytes for the current UTC day across all server rows.
    pub day_bytes: u64,
    /// Latest `updated_at` among current UTC day rows, or `None` when none exist.
    pub day_measured_at: Option<DateTime<Utc>>,
    /// Summed bytes for the current UTC month across all server rows.
    pub month_bytes: u64,
    /// Latest `updated_at` among current UTC month rows, or `None` when none exist.
    pub month_measured_at: Option<DateTime<Utc>>,
}

/// Reads the cluster-wide summed ingress bytes and newest sync timestamps for
/// `tenant` for `day_start` and `month_start` from
/// `wyrd.tenant_ingress_budget_usage` in one statement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn read_tenant_ingress_budget_totals(
    operator: &OperatorPool,
    tenant: DataTenantId,
    day_start: DateTime<Utc>,
    month_start: DateTime<Utc>,
) -> Result<TenantIngressBudgetTotals, Error> {
    let (day, day_measured_at, month, month_measured_at): (
        i64,
        Option<DateTime<Utc>>,
        i64,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT COALESCE(SUM(bytes) FILTER (
                    WHERE period_kind = 'calendar_day_utc' AND period_start = $2
                ), 0)::bigint,
                MAX(updated_at) FILTER (
                    WHERE period_kind = 'calendar_day_utc' AND period_start = $2
                ),
                COALESCE(SUM(bytes) FILTER (
                    WHERE period_kind = 'calendar_month_utc' AND period_start = $3
                ), 0)::bigint,
                MAX(updated_at) FILTER (
                    WHERE period_kind = 'calendar_month_utc' AND period_start = $3
                )
           FROM wyrd.tenant_ingress_budget_usage
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .bind(day_start)
    .bind(month_start)
    .fetch_one(operator.pool())
    .await?;
    Ok(TenantIngressBudgetTotals {
        day_bytes: u64::try_from(day).unwrap_or(0),
        day_measured_at,
        month_bytes: u64::try_from(month).unwrap_or(0),
        month_measured_at,
    })
}

/// Upserts `summary` into `wyrd.tenant_storage_summary` as the hourly storage
/// reconciler (its sole writer), beside the storage history proven now.
///
/// A measurement older than the stored one changes nothing, so of two
/// reconcilers racing on one tenant the slower never restores its capacity.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn upsert_tenant_storage_summary(
    operator: &OperatorPool,
    summary: &TenantStorageSummaryRow,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO wyrd.tenant_storage_summary
                (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                 measured_at, reconciled_through)
         VALUES ($1, $2, $3, $4, $5, COALESCE(
                    (SELECT verified_through FROM wyrd.storage_coverage
                      WHERE data_tenant_id = $1), 'epoch'::timestamptz))
         ON CONFLICT (data_tenant_id) DO UPDATE SET
             standalone_bytes   = EXCLUDED.standalone_bytes,
             bifrost_bytes      = EXCLUDED.bifrost_bytes,
             stored_bytes       = EXCLUDED.stored_bytes,
             measured_at        = EXCLUDED.measured_at,
             reconciled_through = EXCLUDED.reconciled_through
         WHERE wyrd.tenant_storage_summary.measured_at <= EXCLUDED.measured_at",
    )
    .bind(summary.data_tenant_id)
    .bind(summary.standalone_bytes)
    .bind(summary.bifrost_bytes)
    .bind(summary.stored_bytes)
    .bind(summary.measured_at)
    .execute(operator.pool())
    .await?;
    Ok(())
}

/// Inserts `summary` as the storage reconciler's startup pass, when its tenant
/// still has a budget and no summary.
///
/// Both are rechecked by the insert itself, so a budget disabled or a summary
/// written since the pass listed the tenant leaves the table unchanged and
/// hints no replica.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn insert_tenant_storage_summary(
    operator: &OperatorPool,
    summary: &TenantStorageSummaryRow,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO wyrd.tenant_storage_summary
                (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                 measured_at, reconciled_through)
         SELECT p.data_tenant_id, $2, $3, $4, $5, 'epoch'::timestamptz
           FROM wyrd.tenant_policies p
          WHERE p.data_tenant_id = $1 AND p.has_budget
         ON CONFLICT (data_tenant_id) DO NOTHING",
    )
    .bind(summary.data_tenant_id)
    .bind(summary.standalone_bytes)
    .bind(summary.bifrost_bytes)
    .bind(summary.stored_bytes)
    .bind(summary.measured_at)
    .execute(operator.pool())
    .await?;
    Ok(())
}

/// Reads `tenant`'s current storage and proven storage history in one
/// statement on a tenant-scoped connection.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn read_tenant_storage_summary(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<ReportedStorageRow>, Error> {
    sqlx::query_as::<_, ReportedStorageRow>(REPORTED_STORAGE_SQL)
        .bind(tenant.as_uuid())
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads `tenant`'s current storage summary on the operator pool.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn read_tenant_storage_summary_operator(
    operator: &OperatorPool,
    tenant: DataTenantId,
) -> Result<Option<TenantStorageSummaryRow>, Error> {
    sqlx::query_as::<_, TenantStorageSummaryRow>(
        "SELECT data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                measured_at
           FROM wyrd.tenant_storage_summary
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .fetch_optional(operator.pool())
    .await
}

/// Lists every non-system tenant ID not yet deleted for scheduled background storage
/// reconciliation.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn list_reconcilable_tenants(
    operator: &OperatorPool,
) -> Result<Vec<DataTenantId>, Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT data_tenant_id FROM platform.tenants
          WHERE data_tenant_id <> $1 AND deleted_at IS NULL
          ORDER BY data_tenant_id",
    )
    .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
    .fetch_all(operator.pool())
    .await?;
    Ok(ids
        .into_iter()
        .filter_map(|id| DataTenantId::new(id).ok())
        .collect())
}

/// One page of tenants for the storage reconciler's startup pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetMeasurementPage {
    /// Non-system tenants on this page with a budget but no storage summary.
    pub unmeasured: Vec<DataTenantId>,
    /// Where the next page starts; `None` when this page ends the listing.
    pub next: Option<Uuid>,
}

/// One tenant of a [`budget_measurement_page`] read.
#[derive(sqlx::FromRow)]
struct MeasurementRow {
    /// The tenant.
    data_tenant_id: Uuid,
    /// Whether it has a budget and no storage summary.
    unmeasured: bool,
}

/// Reads the page of tenants after `after`, in tenant order, and reports
/// which budgeted tenants have no storage summary yet.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn budget_measurement_page(
    operator: &OperatorPool,
    after: Option<Uuid>,
) -> Result<BudgetMeasurementPage, Error> {
    let rows: Vec<MeasurementRow> = sqlx::query_as(MEASUREMENT_PAGE_SQL)
        .bind(after.unwrap_or_else(Uuid::nil))
        .bind(MEASUREMENT_PAGE)
        .fetch_all(operator.pool())
        .await?;
    let full = i64::try_from(rows.len()).is_ok_and(|read| read == MEASUREMENT_PAGE);
    Ok(BudgetMeasurementPage {
        next: rows.last().filter(|_| full).map(|row| row.data_tenant_id),
        unmeasured: rows
            .into_iter()
            .filter(|row| row.unmeasured)
            .filter_map(|row| DataTenantId::new(row.data_tenant_id).ok())
            .filter(|tenant| *tenant != DataTenantId::SYSTEM_OWNER)
            .collect(),
    })
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        ENTRIES_SQL, MEASUREMENT_PAGE, MEASUREMENT_PAGE_SQL, OPERATOR_POLICY_SQL, POLICY_SQL,
        REPORTED_STORAGE_SQL, USAGE_REPORT_SQL,
    };

    /// Tenants seeded so a scan would show; few of them carry a budget.
    const TENANTS: i32 = 5_000;

    /// Every node type in `plan`, with the relation or index it reads.
    fn nodes(plan: &Value) -> Vec<String> {
        let mut found = Vec::new();
        let mut pending = vec![&plan[0]["Plan"]];
        while let Some(node) = pending.pop() {
            found.push(format!(
                "{} {} {}",
                node["Node Type"].as_str().unwrap_or_default(),
                node["Relation Name"].as_str().unwrap_or_default(),
                node["Index Name"].as_str().unwrap_or_default(),
            ));
            pending.extend(node["Plans"].as_array().into_iter().flatten());
        }
        found
    }

    /// The replica cache read and the policy document's revision read seek
    /// their tenants by key, and the refresh claim reads only due budget
    /// rows through their partial index in its order, with no sort or full
    /// The replica cache read (`ENTRIES_SQL`), the operator's view
    /// (`OPERATOR_POLICY_SQL`) and single-tenant policy read (`POLICY_SQL`) seek by primary key across `wyrd.tenant_policies`,
    /// `wyrd.tenant_ingress_budget_usage`, and `wyrd.tenant_storage_summary`
    /// without a sequential scan or sort however many tenants exist.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or a plan scans
    /// or sorts.
    #[tokio::test]
    async fn cache_and_policy_reads_use_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'plan-' || g, 'Plan', 'active' FROM generate_series(1, $1) g
             RETURNING data_tenant_id",
        )
        .bind(TENANTS)
        .fetch_all(&superuser)
        .await
        .expect("tenants seed");
        sqlx::query(
            "INSERT INTO wyrd.tenant_ingress_budget_usage
                    (data_tenant_id, period_kind, period_start, server_id, bytes)
             SELECT t, 'calendar_day_utc',
                    date_trunc('day', statement_timestamp() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC',
                    wyrd.uuid_v7(), 100
               FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants)
        .execute(&superuser)
        .await
        .expect("ingress usage seeds");
        sqlx::query(
            "INSERT INTO wyrd.tenant_storage_summary
                    (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                     measured_at, reconciled_through)
             SELECT t, 100, 0, 100, statement_timestamp(), statement_timestamp()
               FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants)
        .execute(&superuser)
        .await
        .expect("storage summary seeds");
        sqlx::query(
            "ANALYZE wyrd.tenant_policies, wyrd.tenant_ingress_budget_usage, \
             wyrd.tenant_storage_summary",
        )
        .execute(&superuser)
        .await
        .expect("analyzes");

        let (Json(entries),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {ENTRIES_SQL}"
        )))
        .bind(&tenants[..50])
        .fetch_one(&superuser)
        .await
        .expect("cache read explains");
        let (Json(policy),): (Json<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {POLICY_SQL}")))
                .bind(tenants[17])
                .fetch_one(&superuser)
                .await
                .expect("policy read explains");
        let (Json(operator),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {}",
            OPERATOR_POLICY_SQL.as_str()
        )))
        .bind(&tenants[17..18])
        .fetch_one(&superuser)
        .await
        .expect("operator read explains");
        for (plan, index) in [
            (&operator, "tenant_policies_pkey"),
            (&operator, "tenants_pkey"),
            (&operator, "tenant_ingress_budget_usage_pkey"),
            (&operator, "tenant_storage_summary_pkey"),
            (&entries, "tenant_policies_pkey"),
            (&entries, "tenant_ingress_budget_usage_pkey"),
            (&entries, "tenant_storage_summary_pkey"),
            (&policy, "tenant_policies_pkey"),
        ] {
            let nodes = nodes(plan);
            assert!(
                nodes
                    .iter()
                    .all(|node| !node.starts_with("Seq Scan") && !node.starts_with("Sort")),
                "no scan or sort: {nodes:?}"
            );
            assert!(
                nodes.iter().any(|node| node.ends_with(index)),
                "reads through {index}: {nodes:?}"
            );
        }
    }

    /// The usage report's registry read, run as the tenant, seeks the
    /// tenant's SYSTEM principal and its pinned pricing revision by key:
    /// no scan or sort however many tenants, principals and months of
    /// pricing exist.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or the plan scans
    /// or sorts.
    #[tokio::test]
    async fn usage_report_read_seeks_its_pricing_revision() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'priced-' || g, 'Priced', 'active' FROM generate_series(1, $1) g
             RETURNING data_tenant_id",
        )
        .bind(TENANTS)
        .fetch_all(&superuser)
        .await
        .expect("tenants seed");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *seed)
            .await
            .expect("operator session");
        sqlx::query(
            "INSERT INTO wyrd.usage_pricing_revisions (data_tenant_id, revision, effective_from, document)
             SELECT tenant, wyrd.uuid_v7(),
                    date_trunc('month', statement_timestamp()) - make_interval(months => month),
                    '{}'
               FROM unnest($1::uuid[]) AS tenant, generate_series(0, 5) AS month",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("pricing seeds");
        sqlx::query(
            "INSERT INTO wyrd.auth_service_accounts
                 (id, data_tenant_id, principal_kind, name, description, status,
                  sub_principal_id, act_principal_id)
             SELECT wyrd.uuid_v7(), tenant, 'system', 'verification-results-writer',
                    'Internal verification-result writer', 'active',
                    '00000000-0000-0000-0000-007779726401', '00000000-0000-0000-0000-007779726401'
               FROM unnest($1::uuid[]) AS tenant",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("system principals seed");
        seed.commit().await.expect("seed commits");
        sqlx::query("ANALYZE wyrd.usage_pricing_revisions, wyrd.auth_service_accounts")
            .execute(&superuser)
            .await
            .expect("analyzes");

        let tenant = wyrd_spec::DataTenantId::new(tenants[17]).expect("tenant id");
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {USAGE_REPORT_SQL}"
        )))
        .bind(tenants[17])
        .bind(chrono::Utc::now())
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("report read explains");
        let nodes = nodes(&plan);
        assert!(
            nodes
                .iter()
                .all(|node| !node.starts_with("Seq Scan") && !node.starts_with("Sort")),
            "no scan or sort: {nodes:?}"
        );
        assert!(
            nodes
                .iter()
                .any(|node| node
                    .ends_with("usage_pricing_revisions_data_tenant_id_effective_from_key")),
            "reads pricing through its tenant and month key: {nodes:?}"
        );
    }

    /// The startup listing seeks its keys without a sequential scan or sort
    /// when few of many tenants carry a budget.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, or the plan scans or sorts.
    #[tokio::test]
    async fn budget_measurement_page_seeks_its_keys() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'unmeasured-' || g, 'Unmeasured', 'active'
               FROM generate_series(1, $1) g
             RETURNING data_tenant_id",
        )
        .bind(TENANTS)
        .fetch_all(&superuser)
        .await
        .expect("tenants seed");
        sqlx::query(
            "UPDATE wyrd.tenant_policies
                SET resources = '{\"object_storage\": {\"bytes\": 1000}}'
              WHERE data_tenant_id = ANY($1)",
        )
        .bind(&tenants[..50])
        .execute(&superuser)
        .await
        .expect("budgets seed");
        sqlx::query(
            "INSERT INTO wyrd.tenant_storage_summary
                    (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                     measured_at, reconciled_through)
             SELECT t, 100, 0, 100, statement_timestamp(), statement_timestamp()
               FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants[25..])
        .execute(&superuser)
        .await
        .expect("storage summary seeds");
        sqlx::query("ANALYZE platform.tenants, wyrd.tenant_policies, wyrd.tenant_storage_summary")
            .execute(&superuser)
            .await
            .expect("analyzes");
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {MEASUREMENT_PAGE_SQL}"
        )))
        .bind(uuid::Uuid::nil())
        .bind(MEASUREMENT_PAGE)
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("listing explains");
        let nodes = nodes(&plan);
        assert!(
            nodes
                .iter()
                .all(|node| !node.starts_with("Seq Scan") && !node.starts_with("Sort")),
            "no scan or sort: {nodes:?}"
        );
        assert!(
            nodes
                .iter()
                .any(|node| node.ends_with(" tenants tenants_pkey")),
            "pages through the primary key: {nodes:?}"
        );
    }

    /// Reads of `wyrd.tenant_ingress_budget_usage` and
    /// `wyrd.tenant_storage_summary` seek by their tenant primary keys with no
    /// sequential scan or sort on a large seeded table.
    ///
    /// # Panics
    /// Panics when seeding fails or either plan scans or sorts.
    #[tokio::test]
    async fn ingress_budget_and_storage_summary_use_primary_key_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed tx");
        let tenants: Vec<uuid::Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT gen_random_uuid(), 'b-' || g, 'Budget ' || g, 'active'
               FROM generate_series(1, $1) AS g
             RETURNING data_tenant_id",
        )
        .bind(TENANTS)
        .fetch_all(&mut *seed)
        .await
        .expect("tenants seed");
        let now = chrono::Utc::now();
        let server_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.tenant_ingress_budget_usage
                    (data_tenant_id, period_kind, period_start, server_id, bytes)
             SELECT t, 'calendar_day_utc', $2, $3, 42
               FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants)
        .bind(now)
        .bind(server_id)
        .execute(&mut *seed)
        .await
        .expect("ingress budget rows seed");
        sqlx::query(
            "INSERT INTO wyrd.tenant_storage_summary
                    (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                     measured_at, reconciled_through)
             SELECT t, 100, 50, 150, $2, $2
               FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants)
        .bind(now)
        .execute(&mut *seed)
        .await
        .expect("storage summary rows seed");
        sqlx::query(
            "INSERT INTO wyrd.storage_coverage (data_tenant_id)
             SELECT t FROM unnest($1::uuid[]) AS t",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("storage coverage rows seed");
        seed.commit().await.expect("seed commits");
        sqlx::query(
            "ANALYZE wyrd.tenant_ingress_budget_usage, wyrd.tenant_storage_summary,
                     wyrd.storage_coverage",
        )
        .execute(&superuser)
        .await
        .expect("analyzes");

        let target = tenants[17];
        let (Json(ingress_plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(
            "EXPLAIN (FORMAT JSON)
             SELECT COALESCE(SUM(bytes) FILTER (
                        WHERE period_kind = 'calendar_day_utc' AND period_start = $2
                    ), 0)::bigint,
                    COALESCE(SUM(bytes) FILTER (
                        WHERE period_kind = 'calendar_month_utc' AND period_start = $3
                    ), 0)::bigint
               FROM wyrd.tenant_ingress_budget_usage
              WHERE data_tenant_id = $1",
        ))
        .bind(target)
        .bind(now)
        .bind(now)
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("ingress budget explains");
        let ingress_nodes = nodes(&ingress_plan);
        assert!(
            ingress_nodes
                .iter()
                .all(|node| !node.starts_with("Seq Scan") && !node.starts_with("Sort")),
            "ingress budget query must use PK index without scan or sort: {ingress_nodes:?}"
        );

        let (Json(storage_plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {REPORTED_STORAGE_SQL}"
        )))
        .bind(target)
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("storage summary explains");
        let storage_nodes = nodes(&storage_plan);
        assert!(
            storage_nodes
                .iter()
                .all(|node| !node.starts_with("Seq Scan") && !node.starts_with("Sort")),
            "storage summary query must use PK index without scan or sort: {storage_nodes:?}"
        );
        for index in ["tenant_storage_summary_pkey", "storage_coverage_pkey"] {
            assert!(
                storage_nodes.iter().any(|node| node.ends_with(index)),
                "the report seeks {index}: {storage_nodes:?}"
            );
        }
    }
}
