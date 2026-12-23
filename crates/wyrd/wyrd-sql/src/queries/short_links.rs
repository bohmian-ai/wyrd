//! Tenant-scoped persistence and bounded operator cleanup for `wyrd.short_links`.
//!
//! Only explicit Share actions insert rows; ordinary navigation performs zero
//! reads or writes. PostgreSQL derives `created_at` and `expires_at` from
//! `statement_timestamp()` and the caller-supplied duration. Resolution filters
//! `expires_at > statement_timestamp()` so expired links fail closed even
//! before physical cleanup runs.
// raw-query grep allowlist: short_links table post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::Row;
use uuid::Uuid;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::ids::DataTenantId;

use crate::error::SqlError;
use crate::operator_pool::OperatorPool;
use crate::tenant_conn::TenantConn;

/// Persisted row of `wyrd.short_links`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortLinkRow {
    /// Owning tenant identifier.
    pub data_tenant_id: DataTenantId,
    /// Opaque tenant-local link identifier.
    pub link_id: String,
    /// Validated internal route category (`verify`, `observe`, `trace`, `execution`, `home`, `query`, `dashboard`).
    pub route_kind: String,
    /// Bounded typed investigation navigation state JSON.
    pub target_state: serde_json::Value,
    /// Principal that created the link.
    pub created_by_principal_id: PrincipalId,
    /// PostgreSQL-derived creation timestamp.
    pub created_at: DateTime<Utc>,
    /// PostgreSQL-derived fixed expiry timestamp (no sliding expiry).
    pub expires_at: DateTime<Utc>,
}

/// Insert one tenant-scoped short link, deriving `created_at` and `expires_at`
/// in PostgreSQL from `statement_timestamp()` and `ttl_secs`.
///
/// # Errors
/// Returns [`SqlError`] when PostgreSQL rejects the insert (including constraint
/// or RLS violations).
pub async fn insert_short_link(
    conn: &mut TenantConn<'_>,
    data_tenant_id: DataTenantId,
    link_id: &str,
    route_kind: &str,
    target_state: &serde_json::Value,
    created_by_principal_id: PrincipalId,
    ttl_secs: i64,
) -> Result<ShortLinkRow, SqlError> {
    let row = sqlx::query(
        r"
        INSERT INTO wyrd.short_links (
            data_tenant_id,
            link_id,
            route_kind,
            target_state,
            created_by_principal_id,
            created_at,
            expires_at
        )
        VALUES (
            $1,
            $2,
            $3,
            $4,
            $5,
            statement_timestamp(),
            statement_timestamp() + make_interval(secs => $6::double precision)
        )
        RETURNING
            data_tenant_id,
            link_id,
            route_kind,
            target_state,
            created_by_principal_id,
            created_at,
            expires_at
        ",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(link_id)
    .bind(route_kind)
    .bind(target_state)
    .bind(created_by_principal_id.as_uuid())
    .bind(ttl_secs)
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;

    Ok(ShortLinkRow {
        data_tenant_id,
        link_id: row.get("link_id"),
        route_kind: row.get("route_kind"),
        target_state: row.get("target_state"),
        created_by_principal_id: PrincipalId::new(row.get::<Uuid, _>("created_by_principal_id")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
    })
}

/// Resolve one unexpired tenant-scoped short link by `link_id` relying strictly
/// on forced PostgreSQL RLS (`data_tenant_id = wyrd.current_tenant()`) via
/// [`TenantConn`] (no duplicate tenant predicate masking RLS).
///
/// Returns `Ok(None)` when no row is visible in the caller's tenant or when
/// the link has already expired (`expires_at <= statement_timestamp()`),
/// enforcing fixed expiry even before background cleanup deletes the row.
///
/// # Errors
/// Returns [`SqlError`] when PostgreSQL rejects the lookup.
pub async fn resolve_short_link(
    conn: &mut TenantConn<'_>,
    data_tenant_id: DataTenantId,
    link_id: &str,
) -> Result<Option<ShortLinkRow>, SqlError> {
    let row = sqlx::query(
        r"
        SELECT
            data_tenant_id,
            link_id,
            route_kind,
            target_state,
            created_by_principal_id,
            created_at,
            expires_at
        FROM wyrd.short_links
        WHERE link_id = $1
          AND expires_at > statement_timestamp()
        ",
    )
    .bind(link_id)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;

    Ok(row.map(|row| ShortLinkRow {
        data_tenant_id,
        link_id: row.get("link_id"),
        route_kind: row.get("route_kind"),
        target_state: row.get("target_state"),
        created_by_principal_id: PrincipalId::new(row.get::<Uuid, _>("created_by_principal_id")),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
    }))
}

/// Delete up to `batch_size` expired short links across tenants via the
/// tenant-leading `(data_tenant_id, expires_at)` index safely under concurrent
/// replica maintenance (`FOR UPDATE SKIP LOCKED`).
///
/// # Errors
/// Returns [`SqlError`] when PostgreSQL rejects the cleanup query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn reap_expired_short_links(
    operator: &OperatorPool,
    batch_size: i64,
) -> Result<u64, SqlError> {
    let result = sqlx::query(
        r"
        WITH expired AS (
            SELECT s.data_tenant_id, s.link_id
            FROM platform.tenants t
            CROSS JOIN LATERAL (
                SELECT sl.data_tenant_id, sl.link_id
                FROM wyrd.short_links sl
                WHERE sl.data_tenant_id = t.data_tenant_id
                  AND sl.expires_at <= statement_timestamp()
                ORDER BY sl.expires_at
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            ) s
            LIMIT $1
        )
        DELETE FROM wyrd.short_links target
        USING expired
        WHERE target.data_tenant_id = expired.data_tenant_id
          AND target.link_id = expired.link_id
        ",
    )
    .bind(batch_size)
    .execute(operator.pool())
    .await
    .map_err(SqlError::from)?;

    Ok(result.rows_affected())
}
