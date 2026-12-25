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
/// counted once. Roles without holders return no row. Eligibility is looked
/// up per holder by primary key, so the read grows with the displayed Roles'
/// holders, not with the tenant's accounts.
const ROLE_HOLDER_COUNTS_SQL: &str = r"
WITH holders AS (
  SELECT b.role_id,
         coalesce(b.user_id, b.service_account_id,
                  m.user_id, m.service_account_id) AS principal_id
    FROM wyrd.auth_role_bindings b
    LEFT JOIN wyrd.auth_group_memberships m
      ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
   WHERE b.role_id = ANY($1::uuid[])
)
SELECT h.role_id, count(DISTINCT h.principal_id) AS member_count
  FROM holders h
  LEFT JOIN wyrd.auth_users u
    ON u.id = h.principal_id AND u.status <> 'deleted'
  LEFT JOIN wyrd.auth_service_accounts s
    ON s.id = h.principal_id AND s.principal_kind = 'service' AND s.status <> 'deleted'
 WHERE u.id IS NOT NULL OR s.id IS NOT NULL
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

const CREATE_ROLE_SQL: &str = r"
INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions, builtin)
VALUES ($1, $2, $3, $4, false)
ON CONFLICT (data_tenant_id, name) DO NOTHING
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

/// Create a custom role, leaving any role that already has `name` untouched.
///
/// Returns whether this call created it. A competing uncommitted insert of
/// the same name is waited for, so of any concurrent creates exactly one
/// returns `true`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn create_role(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    name: &RoleRef,
    permissions: &serde_json::Value,
) -> Result<bool, sqlx::Error> {
    let created = sqlx::query(CREATE_ROLE_SQL)
        .bind(id)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(name.as_str())
        .bind(permissions)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(created.rows_affected() == 1)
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

/// Native plans of the Role page and its holder counts over a large tenant.
#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{ROLE_HOLDER_COUNTS_SQL, ROLE_PAGE_SQL};

    /// Every `(node type, relation, index)` of `plan`.
    fn nodes(plan: &Value) -> Vec<(Value, Value, Value)> {
        let mut found = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            found.push((
                node["Node Type"].clone(),
                node["Relation Name"].clone(),
                node["Index Name"].clone(),
            ));
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        found
    }

    /// Under the tenant policy, with 5,000 analyzed Roles, 60,000 bindings
    /// and 20,000 Users, a Role page, plain, searched or continued, reads
    /// `auth_roles` in name order through its `(data_tenant_id, name)` key
    /// with a limit and no sort or sequential scan, and the holder counts of
    /// fifty displayed Roles read bindings only through
    /// `auth_role_bindings_by_role`. Account eligibility is joined at the
    /// planner's cost, which may hash the tenant's accounts.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan differs.
    #[tokio::test]
    async fn role_pages_and_counts_read_only_the_displayed_roles() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        for statement in [
            "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
             SELECT gen_random_uuid(), $1, 'r' || g, '[]' FROM generate_series(1, 5000) g",
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             SELECT $1, gen_random_uuid(), gen_random_uuid() FROM generate_series(1, 20000)",
            "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
             SELECT gen_random_uuid(), $1, 'u' || g || '@plan.test', 'oidc', 'active'
               FROM generate_series(1, 20000) g",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, user_id, scope, source)
             SELECT $1, gen_random_uuid(), r.id, u.id,
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM (SELECT id, row_number() OVER () AS n FROM wyrd.auth_roles) r
               JOIN (SELECT id, row_number() OVER () AS n FROM wyrd.auth_users) u
                 ON u.n % 5000 = r.n % 5000
              CROSS JOIN generate_series(1, 3)",
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .bind(tenant)
                .execute(&mut *seed)
                .await
                .expect("seed statement");
        }
        let displayed: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM wyrd.auth_roles ORDER BY name LIMIT 50")
                .fetch_all(&mut *seed)
                .await
                .expect("displayed roles");
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        sqlx::query(
            "ANALYZE wyrd.auth_roles, wyrd.auth_users, wyrd.auth_role_bindings, \
             wyrd.auth_group_memberships, wyrd.auth_service_accounts",
        )
        .execute(&superuser)
        .await
        .expect("analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        for (pattern, after) in [(None, None), (Some("r1%"), None), (None, Some("r2"))] {
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {ROLE_PAGE_SQL}"
            )))
            .bind(pattern)
            .bind(None::<&str>)
            .bind(after)
            .bind(51_i64)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("role page explains");
            let found = nodes(&plan);
            assert_eq!(plan[0]["Plan"]["Node Type"], "Limit", "{plan}");
            assert!(
                found
                    .iter()
                    .all(|(kind, _, _)| kind != "Sort" && kind != "Seq Scan"),
                "{plan}"
            );
        }
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {ROLE_HOLDER_COUNTS_SQL}"
        )))
        .bind(&displayed)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("holder counts explain");
        let bindings: Vec<_> = nodes(&plan)
            .into_iter()
            .filter(|(_, relation, _)| relation == "auth_role_bindings")
            .collect();
        assert_eq!(
            bindings,
            [(
                Value::from("Index Scan"),
                Value::from("auth_role_bindings"),
                Value::from("auth_role_bindings_by_role")
            )],
            "{plan}"
        );
    }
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
