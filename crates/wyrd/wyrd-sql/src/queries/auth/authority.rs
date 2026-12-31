//! One-statement load of a tenant's current authorization state.
//!
//! The server's authority cache compiles this row into per-account grants. It
//! is read on a cache miss, a known invalidation, or an observed revision
//! change, never on a warm request, so the whole load is one statement.
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde::Deserialize;
use serde_json::Value;
use sqlx::types::{Json, Uuid};

use crate::TenantConn;

/// Reads, in one statement, everything one tenant's authority compiles
/// from: whether no deletion fences the tenant, the committed revision, every
/// binding with its role's operations, group memberships, live Users and Services, and every stored API key,
/// revoked ones included, with its ceiling.
const AUTHORITY_STATE_SQL: &str = r"
SELECT
  NOT platform.tenant_is_deleting(wyrd.current_tenant()) AS admitted,
  COALESCE((SELECT revision FROM wyrd.auth_authorization_revisions), 0) AS revision,
  COALESCE((
    SELECT jsonb_agg(jsonb_build_object(
             'role', r.name, 'operations', r.permissions, 'scope', b.scope,
             'user_id', b.user_id, 'service_account_id', b.service_account_id,
             'group_id', b.group_id))
      FROM wyrd.auth_role_bindings b
      JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
  ), '[]'::jsonb) AS bindings,
  COALESCE((
    SELECT jsonb_agg(jsonb_build_object(
             'group_id', group_id, 'user_id', user_id,
             'service_account_id', service_account_id))
      FROM wyrd.auth_group_memberships
  ), '[]'::jsonb) AS memberships,
  COALESCE((
    SELECT jsonb_agg(id) FROM wyrd.auth_users WHERE status = 'active'
  ), '[]'::jsonb) AS users,
  COALESCE((
    SELECT jsonb_agg(jsonb_build_object(
             'id', id, 'principal_kind', principal_kind,
             'restriction_kind', restriction_kind, 'restriction_name', restriction_name))
      FROM wyrd.auth_service_accounts
     WHERE status = 'active' AND principal_kind <> 'system'
  ), '[]'::jsonb) AS service_accounts,
  COALESCE((
    SELECT jsonb_agg(jsonb_build_object(
             'id', id, 'permission_ceiling', permission_ceiling))
      FROM wyrd.auth_api_keys
  ), '[]'::jsonb) AS api_keys
";

/// One stored binding with its role's operation bundle.
#[derive(Clone, Debug, Deserialize)]
pub struct AuthorityBinding {
    /// Role name, for diagnostics.
    pub role: String,
    /// The role's stored operations.
    pub operations: Value,
    /// The binding's stored typed scope.
    pub scope: Value,
    /// User subject.
    pub user_id: Option<Uuid>,
    /// Service-account subject.
    pub service_account_id: Option<Uuid>,
    /// Group subject.
    pub group_id: Option<Uuid>,
}

/// One group membership.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct AuthorityMembership {
    /// Group.
    pub group_id: Uuid,
    /// Member User.
    pub user_id: Option<Uuid>,
    /// Member Service account.
    pub service_account_id: Option<Uuid>,
}

/// One active Service or tenant-admin account.
#[derive(Clone, Debug, Deserialize)]
pub struct AuthorityServiceAccount {
    /// Account id.
    pub id: Uuid,
    /// `service` or `tenant_admin`.
    pub principal_kind: String,
    /// Restricting family kind.
    pub restriction_kind: Option<String>,
    /// Restricting family name.
    pub restriction_name: Option<String>,
}

/// One stored API key, revoked or not, and the ceiling it bounds.
#[derive(Clone, Debug, Deserialize)]
pub struct AuthorityApiKey {
    /// Credential id.
    pub id: Uuid,
    /// Stored permission-expression ceiling, when the key carries one.
    pub permission_ceiling: Option<Vec<String>>,
}

/// A tenant's complete current authorization state at one revision.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct AuthorityState {
    /// Whether the tenant's lifecycle admits its credentials at all.
    pub admitted: bool,
    /// Committed authorization revision; `0` before the first change.
    pub revision: i64,
    /// Every binding.
    pub bindings: Json<Vec<AuthorityBinding>>,
    /// Every group membership.
    pub memberships: Json<Vec<AuthorityMembership>>,
    /// Active User ids.
    pub users: Json<Vec<Uuid>>,
    /// Active Service and tenant-admin accounts.
    pub service_accounts: Json<Vec<AuthorityServiceAccount>>,
    /// Every API key with its lifecycle state.
    pub api_keys: Json<Vec<AuthorityApiKey>>,
}

/// Reads the tenant's current authorization state in one statement.
///
/// # Errors
///
/// Returns the database error, or a decode error for malformed stored JSON.
pub async fn authority_state(conn: &mut TenantConn<'_>) -> Result<AuthorityState, sqlx::Error> {
    sqlx::query_as::<_, AuthorityState>(AUTHORITY_STATE_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

#[cfg(test)]
mod tests {
    use super::AUTHORITY_STATE_SQL;

    /// Proves the load reads committed revision, bindings, memberships and
    /// only live accounts, never the SYSTEM writer.
    #[test]
    fn loads_live_state_in_one_statement() {
        assert_eq!(AUTHORITY_STATE_SQL.matches(';').count(), 0);
        assert!(AUTHORITY_STATE_SQL.contains("principal_kind <> 'system'"));
        assert!(AUTHORITY_STATE_SQL.contains("status = 'active'"));
        assert!(AUTHORITY_STATE_SQL.contains("wyrd.auth_authorization_revisions"));
    }
}

#[cfg(test)]
mod pg_tests {
    use std::collections::BTreeMap;

    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{AUTHORITY_STATE_SQL, authority_state};
    use crate::TenantConn;

    /// One insert per table the load reads, over `owners(t, g)`: row `g` of
    /// tenant `t`.
    const SEED: [&str; 7] = [
        "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
         SELECT gen_random_uuid(), t, 'u' || g || '@plan.test', 'oidc', 'active' FROM owners",
        "INSERT INTO wyrd.auth_service_accounts
             (id, data_tenant_id, principal_kind, name, status, sub_principal_id, act_principal_id)
         SELECT gen_random_uuid(), t, 'service', 's' || g, 'active', gen_random_uuid(), gen_random_uuid()
           FROM owners",
        "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
         SELECT md5(t::text || g)::uuid, t, 'role-' || g, '[]' FROM owners",
        "INSERT INTO wyrd.auth_role_bindings
             (data_tenant_id, id, role_id, service_account_id, scope, source)
         SELECT t, gen_random_uuid(), md5(t::text || g)::uuid, gen_random_uuid(), '\"all\"', 'direct'
           FROM owners",
        "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
         SELECT t, gen_random_uuid(), gen_random_uuid() FROM owners",
        "INSERT INTO wyrd.auth_api_keys
             (id, data_tenant_id, principal_id, service_account_id, prefix, key_hash,
              sub_principal_id, act_principal_id)
         SELECT gen_random_uuid(), t, a, a, 'p' || g, 'h', a, a
           FROM owners, gen_random_uuid() AS a",
        "INSERT INTO wyrd.auth_authorization_revisions (data_tenant_id, revision)
         SELECT DISTINCT t, 1 FROM owners ON CONFLICT DO NOTHING",
    ];

    /// The cold authority load finds the rows of each of its tables through an
    /// index, never by a full scan or with a sort, however many rows other
    /// tenants hold.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, the load returns
    /// other rows, or its plan scans a table or sorts.
    #[tokio::test]
    async fn the_load_reads_only_its_tenant_through_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        for statement in SEED {
            // The asking tenant holds 50 rows, and 2,000 others 20 each.
            sqlx::query(AssertSqlSafe(format!(
                "WITH owners AS (
                     SELECT $1::uuid AS t, g FROM generate_series(1, 50) AS g
                     UNION ALL
                     SELECT md5('neighbor-' || n)::uuid, g
                       FROM generate_series(1, 2000) AS n, generate_series(1, 20) AS g
                 ) {statement}"
            )))
            .bind(fixture.data_tenant_id().as_uuid())
            .execute(&mut *seed)
            .await
            .expect("rows seed");
        }
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        let tables = [
            "auth_users",
            "auth_service_accounts",
            "auth_roles",
            "auth_role_bindings",
            "auth_group_memberships",
            "auth_api_keys",
            "auth_authorization_revisions",
        ];
        for table in tables {
            sqlx::query(AssertSqlSafe(format!("ANALYZE wyrd.{table}")))
                .execute(&superuser)
                .await
                .expect("statistics refresh");
        }

        let mut conn = TenantConn::acquire(fixture.app_pool(), fixture.data_tenant_id())
            .await
            .expect("tenant connection");
        let state = authority_state(&mut conn).await.expect("state loads");
        assert_eq!(state.bindings.0.len(), 50, "only the tenant's bindings");
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {AUTHORITY_STATE_SQL}"
        )))
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the load explains");
        let mut reads = BTreeMap::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            let kind = node["Node Type"].as_str().unwrap_or_default();
            assert!(!kind.contains("Sort"), "the load sorts: {plan:#}");
            if let Some(table) = node["Relation Name"].as_str() {
                reads.insert(table, kind);
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        for table in tables {
            let kind = reads.get(table).copied().unwrap_or("nothing");
            assert!(
                ["Index Scan", "Index Only Scan", "Bitmap Heap Scan"].contains(&kind),
                "{table} is read by {kind}: {plan:#}"
            );
        }
    }
}
