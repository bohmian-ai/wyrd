//! Tenant resource policy revisions, their refresh scheduling, and pricing.
//!
//! `wyrd.tenant_policies` holds each tenant's current effective revision with
//! its tenant-editable and operator-protected resource rules;
//! `wyrd.tenant_policy_snapshots` is the one scheduling and serving row the
//! background worker claims and publishes into. A tenant's two rows are
//! created by the tenant creation trigger and removed by its cascade.
//!
//! Every policy change goes through [`write_resources`] or [`advance`]: one
//! statement that mints the revision and, with it, resets the scheduling row
//! (budget presence, due now, no claim, no snapshot). A worker therefore
//! cannot publish against a replaced revision or claim, and a stale
//! expected-revision write changes nothing.
// raw-query grep allowlist: the policy tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::Error;
use sqlx::types::Json;
use uuid::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::tenant_policy::{
    TenantPolicySnapshot, TenantResourcePolicyV1, UsagePricingDocument,
};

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
}

/// One tenant's policy with its published snapshot, as a replica caches it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TenantPolicyEntryRow {
    /// Tenant the entry belongs to.
    pub data_tenant_id: Uuid,
    /// Effective revision.
    pub revision: Uuid,
    /// Whether either source configures a budget.
    pub has_budget: bool,
    /// Tenant-editable resource rules.
    pub resources: Json<TenantResourcePolicyV1>,
    /// Operator-protected resource rules.
    pub operator_resources: Json<TenantResourcePolicyV1>,
    /// Snapshot published for this revision; absent until measured.
    pub snapshot: Option<Json<TenantPolicySnapshot>>,
}

/// One claimed refresh: the tenant, the revision it measures and its lease.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TenantPolicyClaim {
    /// Tenant to measure.
    pub data_tenant_id: Uuid,
    /// Revision the result must still match to publish.
    pub policy_revision: Uuid,
    /// Lease token the result must still hold to publish.
    pub lease_token: Uuid,
    /// Tenant-editable resource rules of that revision.
    pub resources: Json<TenantResourcePolicyV1>,
    /// Operator-protected resource rules of that revision.
    pub operator_resources: Json<TenantResourcePolicyV1>,
}

/// The source a resource write replaces; the other source is preserved.
#[derive(Debug, Clone, Copy)]
pub enum ResourceWrite<'a> {
    /// Replace the tenant-editable rules.
    Tenant(&'a TenantResourcePolicyV1),
    /// Replace the operator-protected rules; needs an operator session.
    Operator(&'a TenantResourcePolicyV1),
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

/// Reads one tenant's policy row: its revision, effective time and both
/// rule sources.
const POLICY_SQL: &str = "
SELECT data_tenant_id, revision, effective_from, resources, operator_resources
  FROM wyrd.tenant_policies
 WHERE data_tenant_id = $1";

/// Mints a revision on a matching row and resets its scheduling row in the
/// same statement. `$2` NULL skips the expected-revision check; `$3`/`$4`
/// NULL keep that source.
const WRITE_SQL: &str = "
WITH policy AS (
    UPDATE wyrd.tenant_policies
       SET revision = wyrd.uuid_v7(),
           effective_from = statement_timestamp(),
           resources = COALESCE($3, resources),
           operator_resources = COALESCE($4, operator_resources)
     WHERE data_tenant_id = $1 AND ($2::uuid IS NULL OR revision = $2)
    RETURNING data_tenant_id, revision, effective_from, resources, operator_resources, has_budget
), schedule AS (
    UPDATE wyrd.tenant_policy_snapshots s
       SET policy_revision = policy.revision,
           has_budget = policy.has_budget,
           next_refresh_at = statement_timestamp(),
           lease_token = NULL,
           lease_expires_at = NULL,
           refresh_started_at = NULL,
           refreshed_at = NULL,
           snapshot = NULL
      FROM policy
     WHERE s.data_tenant_id = policy.data_tenant_id
)
SELECT data_tenant_id, revision, effective_from, resources, operator_resources FROM policy";

/// Reads the cache entries of a set of tenants in one statement: each
/// policy with its scheduling row, keeping the snapshot only when it was
/// measured at the current revision.
const ENTRIES_SQL: &str = "
SELECT p.data_tenant_id, p.revision, s.has_budget, p.resources, p.operator_resources,
       CASE WHEN s.policy_revision = p.revision THEN s.snapshot END AS snapshot
  FROM wyrd.tenant_policies p
  JOIN wyrd.tenant_policy_snapshots s USING (data_tenant_id)
 WHERE p.data_tenant_id = ANY($1) AND s.data_tenant_id = ANY($1)";

/// Claims the oldest due budget rows. The claim moves `next_refresh_at` to
/// the lease expiry, so a held row is not due again until its lease lapses.
const CLAIM_SQL: &str = "
WITH due AS (
    SELECT data_tenant_id
      FROM wyrd.tenant_policy_snapshots
     WHERE has_budget AND next_refresh_at <= statement_timestamp()
     ORDER BY next_refresh_at, data_tenant_id
     LIMIT $1
       FOR UPDATE SKIP LOCKED
)
UPDATE wyrd.tenant_policy_snapshots s
   SET lease_token = gen_random_uuid(),
       lease_expires_at = statement_timestamp() + make_interval(secs => $2),
       next_refresh_at = statement_timestamp() + make_interval(secs => $2),
       refresh_started_at = statement_timestamp()
  FROM wyrd.tenant_policies p
 WHERE s.data_tenant_id = ANY(ARRAY(SELECT data_tenant_id FROM due))
   AND p.data_tenant_id = s.data_tenant_id
RETURNING s.data_tenant_id, s.policy_revision, s.lease_token, p.resources, p.operator_resources";

/// Publishes each result whose claim is still live on its revision; the
/// others match no row and change nothing.
const PUBLISH_SQL: &str = "
UPDATE wyrd.tenant_policy_snapshots s
   SET snapshot = r.snapshot,
       refreshed_at = statement_timestamp(),
       next_refresh_at = statement_timestamp() + make_interval(secs => $5),
       lease_token = NULL,
       lease_expires_at = NULL,
       refresh_started_at = NULL
  FROM unnest($1::uuid[], $2::uuid[], $3::uuid[], $4::jsonb[])
       AS r(data_tenant_id, lease_token, policy_revision, snapshot)
 WHERE s.data_tenant_id = r.data_tenant_id AND s.lease_token = r.lease_token
   AND s.policy_revision = r.policy_revision
   AND s.lease_expires_at > statement_timestamp()
RETURNING s.data_tenant_id";

/// Releases a held claim without publishing and schedules its retry; a
/// claim another worker has taken since matches no row.
const RELEASE_SQL: &str = "
UPDATE wyrd.tenant_policy_snapshots
   SET next_refresh_at = statement_timestamp() + make_interval(secs => $3),
       lease_token = NULL,
       lease_expires_at = NULL,
       refresh_started_at = NULL
 WHERE data_tenant_id = $1 AND lease_token = $2";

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

/// Replaces one resource source when `expected` is still the effective
/// revision, minting a new revision and resetting its refresh state.
///
/// Returns the new row, or `None` when the tenant is missing or `expected`
/// is stale; a stale write changes nothing.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including an
/// operator write outside an operator session.
pub async fn write_resources(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    expected: Uuid,
    write: ResourceWrite<'_>,
) -> Result<Option<TenantPolicyRow>, Error> {
    let (tenant_rules, operator_rules) = match write {
        ResourceWrite::Tenant(rules) => (Some(Json(rules)), None),
        ResourceWrite::Operator(rules) => (None, Some(Json(rules))),
    };
    sqlx::query_as::<_, TenantPolicyRow>(WRITE_SQL)
        .bind(tenant.as_uuid())
        .bind(Some(expected))
        .bind(tenant_rules)
        .bind(operator_rules)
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
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads the policy and its revision's snapshot of each tenant in `tenants`
/// in one statement, whether or not it has a budget.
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

/// Claims up to `limit` due budget tenants for `lease_secs`, oldest due first,
/// skipping rows another worker holds.
///
/// Commits on return; no lock is held while the caller measures.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the claim.
// tenant-isolation: cross-tenant OperatorPool
pub async fn claim_due_tenant_policies(
    operator: &OperatorPool,
    limit: i64,
    lease_secs: f64,
) -> Result<Vec<TenantPolicyClaim>, Error> {
    sqlx::query_as::<_, TenantPolicyClaim>(CLAIM_SQL)
        .bind(limit)
        .bind(lease_secs)
        .fetch_all(operator.pool())
        .await
}

/// Publishes each `(claim, snapshot)` in one statement while that claim's
/// lease is live and its revision is still effective, scheduling the next
/// refresh `refresh_secs` later.
///
/// Returns the tenants published. A result whose claim expired or was
/// replaced is discarded without holding the others back.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn publish_tenant_policy_snapshots(
    operator: &OperatorPool,
    results: &[(TenantPolicyClaim, TenantPolicySnapshot)],
    refresh_secs: f64,
) -> Result<Vec<Uuid>, Error> {
    let column = |field: fn(&TenantPolicyClaim) -> Uuid| -> Vec<Uuid> {
        results.iter().map(|(claim, _)| field(claim)).collect()
    };
    let snapshots: Vec<Json<&TenantPolicySnapshot>> =
        results.iter().map(|(_, snapshot)| Json(snapshot)).collect();
    sqlx::query_scalar(PUBLISH_SQL)
        .bind(column(|claim| claim.data_tenant_id))
        .bind(column(|claim| claim.lease_token))
        .bind(column(|claim| claim.policy_revision))
        .bind(snapshots)
        .bind(refresh_secs)
        .fetch_all(operator.pool())
        .await
}

/// Releases a failed claim, keeping the last published snapshot and retrying
/// `retry_secs` later. A replaced claim is left alone.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn release_tenant_policy_claim(
    operator: &OperatorPool,
    claim: &TenantPolicyClaim,
    retry_secs: f64,
) -> Result<(), Error> {
    sqlx::query(RELEASE_SQL)
        .bind(claim.data_tenant_id)
        .bind(claim.lease_token)
        .bind(retry_secs)
        .execute(operator.pool())
        .await
        .map(|_| ())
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
    /// When the summary was measured.
    pub measured_at: DateTime<Utc>,
    /// Exclusive end of the latest reconciled storage hour.
    pub reconciled_through: DateTime<Utc>,
}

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
/// marks unleased budgeted tenants whose synced totals changed due for
/// immediate snapshot refresh on `wyrd.tenant_policy_snapshots`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn sync_tenant_ingress_budget_usage(
    operator: &OperatorPool,
    server_id: Uuid,
    writes: &[IngressBudgetWrite],
    day_start: DateTime<Utc>,
    month_start: DateTime<Utc>,
) -> Result<(), Error> {
    let mut tx = operator.pool().begin().await?;
    sqlx::query(
        "DELETE FROM wyrd.tenant_ingress_budget_usage
          WHERE (period_kind = 'calendar_day_utc' AND period_start < $1)
             OR (period_kind = 'calendar_month_utc' AND period_start < $2)",
    )
    .bind(day_start)
    .bind(month_start)
    .execute(&mut *tx)
    .await?;
    if !writes.is_empty() {
        let tenants: Vec<Uuid> = writes.iter().map(|w| w.data_tenant_id).collect();
        let kinds: Vec<&str> = writes.iter().map(|w| w.period_kind).collect();
        let starts: Vec<DateTime<Utc>> = writes.iter().map(|w| w.period_start).collect();
        let bytes: Vec<i64> = writes.iter().map(|w| w.bytes).collect();
        sqlx::query(
            "WITH incoming AS (
                 SELECT tenant_id, period_kind, period_start, bytes
                   FROM unnest($2::uuid[], $3::text[], $4::timestamptz[], $5::bigint[])
                     AS v(tenant_id, period_kind, period_start, bytes)
             ),
             changed_tenants AS (
                 SELECT DISTINCT i.tenant_id
                   FROM incoming i
                   LEFT JOIN wyrd.tenant_ingress_budget_usage u
                     ON u.data_tenant_id = i.tenant_id
                    AND u.period_kind = i.period_kind
                    AND u.period_start = i.period_start
                    AND u.server_id = $1
                  WHERE u.bytes IS DISTINCT FROM i.bytes
             ),
             upserted AS (
                 INSERT INTO wyrd.tenant_ingress_budget_usage
                        (data_tenant_id, period_kind, period_start, server_id, bytes, updated_at)
                 SELECT tenant_id, period_kind, period_start, $1, bytes, statement_timestamp()
                   FROM incoming
                 ON CONFLICT (data_tenant_id, period_kind, period_start, server_id)
                 DO UPDATE SET bytes = EXCLUDED.bytes, updated_at = EXCLUDED.updated_at
             )
             UPDATE wyrd.tenant_policy_snapshots s
                SET next_refresh_at = LEAST(s.next_refresh_at, statement_timestamp())
              WHERE s.data_tenant_id IN (SELECT tenant_id FROM changed_tenants)
                AND s.has_budget
                AND s.lease_token IS NULL
                AND s.next_refresh_at > statement_timestamp()",
        )
        .bind(server_id)
        .bind(tenants)
        .bind(kinds)
        .bind(starts)
        .bind(bytes)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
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
/// reconciler (its sole writer).
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn upsert_tenant_storage_summary(
    operator: &OperatorPool,
    summary: &TenantStorageSummaryRow,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO wyrd.tenant_storage_summary
                (data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                 measured_at, reconciled_through)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (data_tenant_id) DO UPDATE SET
             standalone_bytes   = EXCLUDED.standalone_bytes,
             bifrost_bytes      = EXCLUDED.bifrost_bytes,
             stored_bytes       = EXCLUDED.stored_bytes,
             measured_at        = EXCLUDED.measured_at,
             reconciled_through = EXCLUDED.reconciled_through",
    )
    .bind(summary.data_tenant_id)
    .bind(summary.standalone_bytes)
    .bind(summary.bifrost_bytes)
    .bind(summary.stored_bytes)
    .bind(summary.measured_at)
    .bind(summary.reconciled_through)
    .execute(operator.pool())
    .await?;
    Ok(())
}

/// Reads `tenant`'s reconciled storage summary on a tenant-scoped connection.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn read_tenant_storage_summary(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<TenantStorageSummaryRow>, Error> {
    sqlx::query_as::<_, TenantStorageSummaryRow>(
        "SELECT data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                measured_at, reconciled_through
           FROM wyrd.tenant_storage_summary
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Reads `tenant`'s reconciled storage summary on the operator pool.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn read_tenant_storage_summary_operator(
    operator: &OperatorPool,
    tenant: DataTenantId,
) -> Result<Option<TenantStorageSummaryRow>, Error> {
    sqlx::query_as::<_, TenantStorageSummaryRow>(
        "SELECT data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                measured_at, reconciled_through
           FROM wyrd.tenant_storage_summary
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .fetch_optional(operator.pool())
    .await
}

/// Lists all active non-system tenant IDs for scheduled background storage
/// reconciliation.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn list_reconcilable_tenants(
    operator: &OperatorPool,
) -> Result<Vec<DataTenantId>, Error> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT data_tenant_id FROM platform.tenants
          WHERE data_tenant_id <> $1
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

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{CLAIM_SQL, ENTRIES_SQL, POLICY_SQL, USAGE_REPORT_SQL};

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
    /// scan however many tenants exist.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or a plan scans
    /// or sorts.
    #[tokio::test]
    async fn cache_read_and_claim_use_their_indexes() {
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
            "UPDATE wyrd.tenant_policy_snapshots SET has_budget = true
              WHERE data_tenant_id = ANY($1)",
        )
        .bind(&tenants[..20])
        .execute(&superuser)
        .await
        .expect("budgets seed");
        sqlx::query("ANALYZE wyrd.tenant_policies, wyrd.tenant_policy_snapshots")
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
        let (Json(claim),): (Json<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {CLAIM_SQL}")))
                .bind(256_i64)
                .bind(120.0_f64)
                .fetch_one(&superuser)
                .await
                .expect("claim explains");
        let (Json(policy),): (Json<Value>,) =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {POLICY_SQL}")))
                .bind(tenants[17])
                .fetch_one(&superuser)
                .await
                .expect("policy read explains");
        for (plan, index) in [
            (&entries, "tenant_policies_pkey"),
            (&policy, "tenant_policies_pkey"),
            (&claim, "tenant_policy_snapshots_due"),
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
        seed.commit().await.expect("seed commits");
        sqlx::query("ANALYZE wyrd.tenant_ingress_budget_usage, wyrd.tenant_storage_summary")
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

        let (Json(storage_plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(
            "EXPLAIN (FORMAT JSON)
             SELECT data_tenant_id, standalone_bytes, bifrost_bytes, stored_bytes,
                    measured_at, reconciled_through
               FROM wyrd.tenant_storage_summary
              WHERE data_tenant_id = $1",
        ))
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
    }
}
