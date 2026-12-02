//! Queries for `wyrd.auth_roles`.
//!
//! Tenant-scoped functions here take `&mut TenantConn<'_>`.
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use serde_json::Value;
use sqlx::Row;
use sqlx::types::Uuid;
use wyrd_runtime::principal::RoleRef;

use crate::TenantConn;

/// Ids of accounts holding a Role at any scope, directly or through a Group,
/// for the Role rows `r` the predicate selects. Group bindings contribute
/// each member once; a Group without members contributes nothing.
macro_rules! role_holders {
    ($role_predicate:literal) => {
        concat!(
            r"
                SELECT COALESCE(b.user_id, b.service_account_id, m.user_id, m.service_account_id)
                  FROM wyrd.auth_role_bindings b
                  JOIN wyrd.auth_roles r
                    ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
                  LEFT JOIN wyrd.auth_group_memberships m
                    ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
                 WHERE b.data_tenant_id = wyrd.current_tenant()
                   AND ",
            $role_predicate
        )
    };
}
pub(crate) use role_holders;

const ROLES_BY_NAME_SQL: &str = r"
SELECT id, name, permissions, description
  FROM wyrd.auth_roles
 WHERE name = ANY($1)
";

const ROLE_BY_ID_SQL: &str = r"
SELECT id, name, permissions, description
  FROM wyrd.auth_roles
 WHERE data_tenant_id = wyrd.current_tenant()
   AND id = $1
";

const ROLE_BY_NAME_SQL: &str = r"
SELECT id, name, permissions, description
  FROM wyrd.auth_roles
 WHERE data_tenant_id = wyrd.current_tenant()
   AND name = $1
";

/// One page of Roles in name order: `$1` a LIKE-escaped lowercase name
/// prefix with one trailing `%`, `$2` an exact name, `$3` the last name of
/// the previous page; each `NULL` leaves its dimension open.
const ROLE_PAGE_SQL: &str = r"
SELECT id, name, permissions, description
  FROM wyrd.auth_roles
 WHERE ($1::text IS NULL OR name LIKE $1 ESCAPE '\')
   AND ($2::text IS NULL OR name = $2)
   AND ($3::text IS NULL OR name > $3)
 ORDER BY name
 LIMIT $4
";

/// Distinct eligible holders of each listed Role at any scope, directly or
/// through a Group: Users and Service accounts that are not deleted, each
/// counted once. Roles without holders return no row.
const ROLE_HOLDER_COUNTS_SQL: &str = r"
WITH holders AS (
  SELECT b.role_id,
         coalesce(b.user_id, b.service_account_id,
                  m.user_id, m.service_account_id) AS principal_id
    FROM wyrd.auth_role_bindings b
    LEFT JOIN wyrd.auth_group_memberships m
      ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
   WHERE b.role_id = ANY($1::uuid[])
), eligible AS (
  SELECT id FROM wyrd.auth_users WHERE status <> 'deleted'
  UNION ALL
  SELECT id FROM wyrd.auth_service_accounts
   WHERE principal_kind = 'service' AND status <> 'deleted'
)
SELECT h.role_id, count(DISTINCT h.principal_id) AS member_count
  FROM holders h
  JOIN eligible p ON p.id = h.principal_id
 GROUP BY h.role_id
 ORDER BY h.role_id
";

/// The tenant's Role total.
const ROLE_TOTAL_SQL: &str = "SELECT count(*) FROM wyrd.auth_roles";

const SET_ROLE_DESCRIPTION_SQL: &str = r"
UPDATE wyrd.auth_roles
   SET description = $2
 WHERE data_tenant_id = wyrd.current_tenant()
   AND id = $1
";

/// Raw role row used by server-tier permission resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleRow {
    /// Role id.
    pub id: Uuid,
    /// Role name.
    pub name: String,
    /// Raw JSONB permissions payload.
    pub permissions: Value,
    /// One-line summary, when the Role has one.
    pub description: Option<String>,
}

/// Look up auth role permission payloads by role name.
///
/// Returns the subset of requested names present in `wyrd.auth_roles`.
/// `TenantConn` binds the current tenant for RLS; this helper intentionally
/// does not duplicate that tenant predicate in SQL.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or row decoding fails.
pub async fn roles_by_name(
    conn: &mut TenantConn<'_>,
    names: &[&str],
) -> Result<Vec<RoleRow>, sqlx::Error> {
    if names.is_empty() {
        return Ok(Vec::new());
    }

    let rows = sqlx::query(ROLES_BY_NAME_SQL)
        .bind(names)
        .fetch_all(&mut **conn.transaction())
        .await?;

    rows.into_iter()
        .map(|row| {
            Ok(RoleRow {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                permissions: row.try_get("permissions")?,
                description: row.try_get("description")?,
            })
        })
        .collect()
}

const INSERT_ROLE_SQL: &str = r"
INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions, builtin)
VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (data_tenant_id, name) DO UPDATE
  SET permissions = EXCLUDED.permissions
";

const DELETE_ROLE_SQL: &str = r"
DELETE FROM wyrd.auth_roles
 WHERE data_tenant_id = wyrd.current_tenant()
   AND name = $1
";

/// Insert or update a role's permission payload.
///
/// `name` is a validated [`RoleRef`], so no caller can store a name the
/// authority compiler later reads back as a corrupt binding.
///
/// Uses an upsert so callers can call this idempotently during seeding or
/// operator-driven role management. The builtin-immutability trigger fires
/// for builtin role names and returns a database error.
///
/// # Errors
/// Returns a SQLx error when the constraint trigger fires (builtin role name)
/// or when Postgres rejects the query.
pub async fn insert_role(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    name: &RoleRef,
    permissions: &serde_json::Value,
    builtin: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_ROLE_SQL)
        .bind(id)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(name.as_str())
        .bind(permissions)
        .bind(builtin)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

/// Look up a role by id.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or row decoding fails.
pub async fn role_by_id(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<RoleRow>, sqlx::Error> {
    sqlx::query(ROLE_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut **conn.transaction())
        .await?
        .map(role_row_from_sqlx_row)
        .transpose()
}

/// Look up a role by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or row decoding fails.
pub async fn role_by_name(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<RoleRow>, sqlx::Error> {
    sqlx::query(ROLE_BY_NAME_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await?
        .map(role_row_from_sqlx_row)
        .transpose()
}

/// Which Roles [`role_page`] reads. `None` leaves a dimension open.
#[derive(Debug, Clone, Copy, Default)]
pub struct RoleSelection<'a> {
    /// Literal, case-insensitive name prefix.
    pub prefix: Option<&'a str>,
    /// Exactly this name.
    pub name: Option<&'a str>,
    /// Only names sorting after this one.
    pub after: Option<&'a str>,
}

/// Read up to `limit` Roles matching `selection`, in name order.
///
/// The prefix is lowercased and escaped, so `%`, `_` and `\` match
/// themselves.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query or row decoding fails.
pub async fn role_page(
    conn: &mut TenantConn<'_>,
    selection: RoleSelection<'_>,
    limit: i64,
) -> Result<Vec<RoleRow>, sqlx::Error> {
    let pattern = selection.prefix.map(|prefix| {
        let mut pattern = String::with_capacity(prefix.len() + 1);
        for character in prefix.to_lowercase().chars() {
            if matches!(character, '\\' | '%' | '_') {
                pattern.push('\\');
            }
            pattern.push(character);
        }
        pattern.push('%');
        pattern
    });
    sqlx::query(ROLE_PAGE_SQL)
        .bind(pattern)
        .bind(selection.name)
        .bind(selection.after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?
        .into_iter()
        .map(role_row_from_sqlx_row)
        .collect()
}

/// Distinct eligible holders of each of `role_ids`, as `(role id, count)`;
/// a Role without holders is absent, which a caller reads as zero only
/// because this read succeeded.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn role_holder_counts(
    conn: &mut TenantConn<'_>,
    role_ids: &[Uuid],
) -> Result<Vec<(Uuid, i64)>, sqlx::Error> {
    sqlx::query_as::<_, (Uuid, i64)>(ROLE_HOLDER_COUNTS_SQL)
        .bind(role_ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Count the tenant's Roles.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn role_total(conn: &mut TenantConn<'_>) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(ROLE_TOTAL_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Replace Role `id`'s description; `None` clears it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn set_role_description(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    description: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(SET_ROLE_DESCRIPTION_SQL)
        .bind(id)
        .bind(description)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

/// Delete a role by name.
///
/// Returns `Ok(true)` when a row was deleted, `Ok(false)` when no row matched.
/// The builtin-immutability trigger fires for builtin role names and returns
/// a database error.
///
/// # Errors
/// Returns a SQLx error when the constraint trigger fires (builtin role name)
/// or when Postgres rejects the query.
pub async fn delete_role(conn: &mut TenantConn<'_>, name: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(DELETE_ROLE_SQL)
        .bind(name)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

fn role_row_from_sqlx_row(row: sqlx::postgres::PgRow) -> Result<RoleRow, sqlx::Error> {
    Ok(RoleRow {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        permissions: row.try_get("permissions")?,
        description: row.try_get("description")?,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DELETE_ROLE_SQL, INSERT_ROLE_SQL, ROLE_BY_ID_SQL, ROLE_BY_NAME_SQL, ROLES_BY_NAME_SQL,
    };

    #[test]
    fn roles_by_name_query_uses_single_any_lookup() {
        assert!(ROLES_BY_NAME_SQL.contains("FROM wyrd.auth_roles"));
        assert!(ROLES_BY_NAME_SQL.contains("name = ANY($1)"));
        assert!(!ROLES_BY_NAME_SQL.contains("data_tenant_id"));
    }

    #[test]
    fn insert_role_query_targets_auth_roles_with_upsert() {
        assert!(INSERT_ROLE_SQL.contains("INTO wyrd.auth_roles"));
        assert!(INSERT_ROLE_SQL.contains("id, data_tenant_id, name, permissions, builtin"));
        assert!(INSERT_ROLE_SQL.contains("ON CONFLICT (data_tenant_id, name) DO UPDATE"));
        let old_conflict_target = ["ON CONFLICT ", "(name)"].concat();
        assert!(!INSERT_ROLE_SQL.contains(&old_conflict_target));
    }

    #[test]
    fn delete_role_query_targets_auth_roles_by_name() {
        assert!(DELETE_ROLE_SQL.contains("FROM wyrd.auth_roles"));
        assert!(DELETE_ROLE_SQL.contains("AND name = $1"));
        assert!(DELETE_ROLE_SQL.contains("data_tenant_id = wyrd.current_tenant()"));
    }

    #[test]
    fn role_lookup_queries_include_id_and_permissions() {
        for sql in [ROLE_BY_ID_SQL, ROLE_BY_NAME_SQL] {
            assert!(sql.contains("SELECT id, name, permissions, description"));
            assert!(sql.contains("FROM wyrd.auth_roles"));
            assert!(sql.contains("data_tenant_id = wyrd.current_tenant()"));
        }
        assert!(ROLE_BY_ID_SQL.contains("AND id = $1"));
        assert!(ROLE_BY_NAME_SQL.contains("AND name = $1"));
    }
}
