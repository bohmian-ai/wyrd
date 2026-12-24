// raw-query grep allowlist: platform administrative tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.
//! The invitation that enrolls a reserved tenant's first administrator.
//!
//! An operator reserves a tenant without becoming one of its members. The
//! tenant is fully initialized but stays `provisioning`, bound by its
//! `owner_attempt_id` to one row of `wyrd.auth_user_invitations`. Enrollment
//! consumes that row and activates the tenant in the same tenant transaction,
//! so it happens once or not at all; a revoked invitation fails the tenant,
//! which releases its slug.
//!
//! Replacement, revocation and acceptance all update the invitation row first,
//! so its row lock decides which of them wins.

use chrono::{DateTime, Utc};
use sqlx::types::{Json, Uuid};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{InvitationDelivery, ScopedRoleAssignment, Sha256Hex};

use crate::row_types::platform::TenantRow;
use crate::{OperatorPool, SqlError, TenantConn};

/// The pending first-administrator invitation of a reserved tenant.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OwnerInvitationRow {
    /// The email address it is for.
    pub recipient: String,
    /// When its current link was issued.
    pub created_at: DateTime<Utc>,
    /// When its current link stops working.
    pub expires_at: DateTime<Utc>,
}

/// One tenant of the operator's directory.
///
/// The `owner_*` columns are set together, only while the tenant waits for its
/// first administrator.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DirectoryTenantRow {
    /// The tenant.
    #[sqlx(flatten)]
    pub tenant: TenantRow,
    /// Address the pending invitation is for.
    pub owner_recipient: Option<String>,
    /// What became of emailing the invitation's current link.
    pub owner_delivery: Option<String>,
    /// When the invitation's current link was issued.
    pub owner_invited_at: Option<DateTime<Utc>>,
    /// When the invitation's current link stops working.
    pub owner_expires_at: Option<DateTime<Utc>>,
}

/// The new link of a first-administrator invitation.
#[derive(Debug, Clone, Copy)]
pub struct OwnerLink<'a> {
    /// The SHA-256 of the link's one-time code.
    pub code_hash: &'a Sha256Hex,
    /// The platform principal issuing it.
    pub issuer: Uuid,
}

/// Reserve the initialized `provisioning` tenant `tenant` for `attempt` and
/// record its first-administrator invitation for `recipient`, granting
/// `assignments` and expiring twenty-four hours after creation.
///
/// Returns `None`, writing nothing, when the tenant left `provisioning` or is
/// already reserved. The caller commits.
///
/// # Errors
/// Returns [`SqlError::Query`] when a write fails.
pub async fn reserve_for_owner(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    attempt: Uuid,
    recipient: &str,
    assignments: &[ScopedRoleAssignment],
    link: OwnerLink<'_>,
) -> Result<Option<OwnerInvitationRow>, SqlError> {
    sqlx::query_as::<_, OwnerInvitationRow>(
        "WITH reserved AS (
             UPDATE platform.tenants
                SET owner_attempt_id = $2, updated_at = statement_timestamp()
              WHERE data_tenant_id = $1 AND status = 'provisioning'
                AND owner_attempt_id IS NULL
             RETURNING data_tenant_id
         )
         INSERT INTO wyrd.auth_user_invitations
             (id, data_tenant_id, owner_attempt_id, code_hash, issuer_principal_id,
              recipient, assignments, created_at, expires_at)
         SELECT $3, data_tenant_id, $2, $4, $5, $6, $7, statement_timestamp(),
                statement_timestamp() + interval '24 hours'
           FROM reserved
         RETURNING recipient, created_at, expires_at",
    )
    .bind(tenant.as_uuid())
    .bind(attempt)
    .bind(Uuid::now_v7())
    .bind(link.code_hash.as_bytes().as_slice())
    .bind(link.issuer)
    .bind(recipient)
    .bind(Json(assignments))
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Replace the link of `tenant`'s pending first-administrator invitation,
/// voiding the previous one and restarting its twenty-four hours, for
/// `recipient` when given and the same address otherwise.
///
/// An expired invitation can still be replaced. Returns `None` when the
/// tenant is not waiting for its first administrator. The caller commits.
///
/// # Errors
/// Returns [`SqlError::Query`] when the write fails.
pub async fn replace_owner_invitation(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    recipient: Option<&str>,
    link: OwnerLink<'_>,
) -> Result<Option<OwnerInvitationRow>, SqlError> {
    sqlx::query_as::<_, OwnerInvitationRow>(
        "UPDATE wyrd.auth_user_invitations i
            SET code_hash = $2, issuer_principal_id = $3,
                recipient = coalesce($4, i.recipient), delivery = 'not_emailed',
                created_at = statement_timestamp(),
                expires_at = statement_timestamp() + interval '24 hours'
           FROM platform.tenants t
          WHERE t.data_tenant_id = $1 AND t.status = 'provisioning'
            AND i.data_tenant_id = t.data_tenant_id
            AND i.owner_attempt_id = t.owner_attempt_id
            AND i.consumed_at IS NULL AND i.revoked_at IS NULL
         RETURNING i.recipient, i.created_at, i.expires_at",
    )
    .bind(tenant.as_uuid())
    .bind(link.code_hash.as_bytes().as_slice())
    .bind(link.issuer)
    .bind(recipient)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Revoke `tenant`'s pending first-administrator invitation and fail the
/// tenant, so its slug can be claimed again under the same tenant id.
///
/// Returns whether one was pending. The caller commits.
///
/// # Errors
/// Returns [`SqlError::Query`] when a write fails.
pub async fn revoke_owner_invitation(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<bool, SqlError> {
    let revoked = sqlx::query(
        "WITH revoked AS (
             UPDATE wyrd.auth_user_invitations i
                SET revoked_at = statement_timestamp()
               FROM platform.tenants t
              WHERE t.data_tenant_id = $1 AND t.status = 'provisioning'
                AND i.data_tenant_id = t.data_tenant_id
                AND i.owner_attempt_id = t.owner_attempt_id
                AND i.consumed_at IS NULL AND i.revoked_at IS NULL
             RETURNING i.data_tenant_id
         )
         UPDATE platform.tenants t
            SET status = 'failed', owner_attempt_id = NULL,
                provisioning_failed_reason = 'the first administrator invitation was revoked',
                updated_at = statement_timestamp()
           FROM revoked r
          WHERE t.data_tenant_id = r.data_tenant_id",
    )
    .bind(tenant.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    Ok(revoked.rows_affected() == 1)
}

/// Record what became of emailing the link whose code hashes to `code_hash`;
/// a later replacement changed the hash, so a stale outcome changes nothing.
///
/// # Errors
/// Returns [`SqlError::Query`] when the write fails.
// tenant-isolation: cross-tenant OperatorPool
pub async fn record_owner_invitation_delivery(
    pool: &OperatorPool,
    tenant: DataTenantId,
    code_hash: &Sha256Hex,
    delivery: InvitationDelivery,
) -> Result<(), SqlError> {
    sqlx::query(
        "UPDATE wyrd.auth_user_invitations SET delivery = $3
          WHERE data_tenant_id = $1 AND code_hash = $2",
    )
    .bind(tenant.as_uuid())
    .bind(code_hash.as_bytes().as_slice())
    .bind(delivery.as_str())
    .execute(pool.pool())
    .await
    .map_err(SqlError::from)?;
    Ok(())
}

/// Activate the tenant `conn` is bound to when it is still reserved for
/// `attempt`, whose invitation `conn` has just consumed.
///
/// The directory changes through the SECURITY DEFINER function
/// `platform.activate_reserved_tenant`, which also requires the invitation's
/// issuer to be an active platform principal still holding `tenants:write`.
/// Returns whether the tenant is now active; on `false` the caller must drop
/// `conn` uncommitted.
///
/// # Errors
/// Returns a SQLx error when the call fails.
pub async fn activate_reserved_tenant(
    conn: &mut TenantConn<'_>,
    attempt: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT platform.activate_reserved_tenant($1)")
        .bind(attempt)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Read one live tenant in any lifecycle state with its pending
/// first-administrator invitation, for the operator who inspects it. Reads
/// that need only the tenant use
/// [`tenant_by_id`](crate::queries::platform::tenants::tenant_by_id).
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the directory read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn directory_tenant(
    directory: &OperatorPool,
    data_tenant_id: DataTenantId,
) -> Result<Option<DirectoryTenantRow>, SqlError> {
    sqlx::query_as::<_, DirectoryTenantRow>(
        "SELECT t.data_tenant_id, t.slug, t.display_name, t.status, t.plan,
                t.created_at, t.updated_at, t.deleted_at,
                i.recipient AS owner_recipient, i.delivery AS owner_delivery,
                i.created_at AS owner_invited_at, i.expires_at AS owner_expires_at
           FROM platform.tenants t
           LEFT JOIN wyrd.auth_user_invitations i
             ON i.data_tenant_id = t.data_tenant_id
            AND i.owner_attempt_id = t.owner_attempt_id
            AND i.consumed_at IS NULL AND i.revoked_at IS NULL
          WHERE t.data_tenant_id = $1 AND t.deleted_at IS NULL",
    )
    .bind(data_tenant_id.as_uuid())
    .fetch_optional(directory.pool())
    .await
    .map_err(SqlError::from)
}

/// Live tenants newest first after the tenant `$1` names, at most `$2` rows
/// (all when `NULL`), whose slug or display name contains `$3` in any case
/// and whose status is `$4`, each when given, with a reserved tenant's
/// pending first-administrator invitation.
///
/// The filters are substring tests so the planner keeps walking the
/// live-directory order index and stops at the limit, never sorting; no
/// status label contains another, so `$4` still matches exactly.
// ponytail: a filter matching almost nothing walks the whole live index; a
// trigram index is the upgrade when a directory outgrows that.
const LIST_TENANTS_SQL: &str = "
    SELECT t.data_tenant_id, t.slug, t.display_name, t.status, t.plan,
           t.created_at, t.updated_at, t.deleted_at,
           i.recipient AS owner_recipient, i.delivery AS owner_delivery,
           i.created_at AS owner_invited_at, i.expires_at AS owner_expires_at
      FROM platform.tenants t
      LEFT JOIN wyrd.auth_user_invitations i
        ON i.data_tenant_id = t.data_tenant_id
       AND i.owner_attempt_id = t.owner_attempt_id
       AND i.consumed_at IS NULL AND i.revoked_at IS NULL
     WHERE t.deleted_at IS NULL
       AND ($1::uuid IS NULL OR (t.created_at, t.data_tenant_id) < (
               SELECT a.created_at, a.data_tenant_id FROM platform.tenants a
                WHERE a.data_tenant_id = $1 AND a.deleted_at IS NULL))
       AND ($3::text IS NULL
            OR strpos(lower(t.slug || ' ' || t.display_name), lower($3)) > 0)
       AND ($4::text IS NULL OR strpos(t.status, $4) > 0)
     ORDER BY t.created_at DESC, t.data_tenant_id DESC
     LIMIT $2";

/// List the live tenant directory newest first, after the tenant `after`
/// names, up to `limit` rows or all of them when `None`: `(created_at,
/// data_tenant_id)` descending on the live-directory order index. An `after`
/// naming no live tenant reads an empty page.
///
/// `search` keeps tenants whose slug or display name contains it, ignoring
/// case, and `status` those in that lifecycle state. Both apply before the
/// limit, so a page is full whenever enough tenants match.
///
/// Unlike [`list_active_tenant_ids`](crate::queries::platform::tenants::list_active_tenant_ids), which exists for background sweeps, this
/// is the administrative view: every lifecycle state is included because an
/// operator's first question about a tenant is usually why it is not active.
/// Soft-deleted rows stay hidden.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the directory read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn list_tenants(
    directory: &OperatorPool,
    after: Option<DataTenantId>,
    limit: Option<i64>,
    search: Option<&str>,
    status: Option<&str>,
) -> Result<Vec<DirectoryTenantRow>, SqlError> {
    sqlx::query_as::<_, DirectoryTenantRow>(LIST_TENANTS_SQL)
        .bind(after.map(|id| id.as_uuid()))
        .bind(limit)
        .bind(search)
        .bind(status)
        .fetch_all(directory.pool())
        .await
        .map_err(SqlError::from)
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::LIST_TENANTS_SQL;

    /// The node types of `plan` and every relation it scans sequentially.
    fn shape(plan: &Value) -> (Vec<Value>, Vec<Value>) {
        let (mut types, mut scans) = (Vec::new(), Vec::new());
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            types.push(node["Node Type"].clone());
            if node["Node Type"] == "Seq Scan" {
                scans.push(node["Relation Name"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        (types, scans)
    }

    /// On the operator session, with 20,000 analyzed live and 2,000 deleted
    /// tenants and an invitation for each, a directory page, first or
    /// continued, searched or filtered by status, reads tenants newest first
    /// on the live-directory order index, the resume key by its primary key
    /// and pending invitations by creation attempt: no sequential scan and no
    /// sort.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans or sorts the directory.
    #[tokio::test]
    async fn tenant_pages_read_the_live_directory_in_index_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips triggers");
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants
                 (data_tenant_id, slug, display_name, status, created_at, deleted_at,
                  owner_attempt_id)
             SELECT gen_random_uuid(), format('plan-%s', g), 'Plan', 'active',
                    now() - g * interval '1 minute',
                    CASE WHEN g % 11 = 0 THEN now() END,
                    gen_random_uuid()
               FROM generate_series(1, 22000) AS g
             RETURNING data_tenant_id",
        )
        .fetch_all(&mut *seed)
        .await
        .expect("tenants seed");
        sqlx::query(
            "INSERT INTO wyrd.auth_user_invitations
                 (id, data_tenant_id, owner_attempt_id, code_hash, issuer_principal_id,
                  recipient, assignments, created_at, expires_at)
             SELECT gen_random_uuid(), data_tenant_id, owner_attempt_id,
                    sha256(slug::bytea), gen_random_uuid(),
                    'plan@example.test', '[{}]', now(), now() + interval '24 hours'
               FROM platform.tenants
              WHERE owner_attempt_id IS NOT NULL",
        )
        .execute(&mut *seed)
        .await
        .expect("invitations seed");
        sqlx::query("ANALYZE platform.tenants, wyrd.auth_user_invitations")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        // Explained on the operator pool, the role and session the directory
        // is read under in production, so its row policy is planned too.
        let mut conn = fixture
            .operator_pool()
            .pool()
            .acquire()
            .await
            .expect("operator conn");
        let resumed = Some(ids[ids.len() / 2]);
        for (after, search, status) in [
            (None, None, None),
            (resumed, None, None),
            (None, Some("plan-7"), None),
            (resumed, Some("plan-7"), Some("active")),
            (None, None, Some("suspended")),
        ] {
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {LIST_TENANTS_SQL}"
            )))
            .bind(after)
            .bind(101_i64)
            .bind(search)
            .bind(status)
            .fetch_one(&mut *conn)
            .await
            .expect("tenant page explains");
            let (types, scans) = shape(&plan);
            assert!(scans.is_empty(), "{plan}");
            assert!(!types.contains(&Value::from("Sort")), "{plan}");
        }
    }
}
