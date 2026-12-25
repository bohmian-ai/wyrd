//! Tenant-local verified recovery contacts: one verified address per User,
//! distinct from its unverified profile or invitation email.
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use uuid::Uuid;

use crate::TenantConn;

/// The channel every committed contact change notifies with
/// `<data_tenant_id>:<user_id>`.
pub const CONTACT_CHANNEL: &str = "wyrd_contact";

/// A User's verified recovery contact.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VerifiedContact {
    /// The address as it was typed, which mail is delivered to.
    pub address: String,
    /// Advances with every replacement; one for the first contact.
    pub revision: i64,
}

/// `user_id`'s verified contact, locked until the transaction ends; `None`
/// when it has none.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn verified_contact_for_update(
    conn: &mut TenantConn<'_>,
    user_id: Uuid,
) -> Result<Option<VerifiedContact>, sqlx::Error> {
    sqlx::query_as(
        "SELECT address, revision FROM wyrd.auth_user_contacts
          WHERE user_id = $1
          FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Make `address`, just proven, `user_id`'s verified contact, only while
/// its revision is still `expected` (zero for none). Returns the new
/// revision, or `None` when another verification moved it first: two
/// first contacts racing insert one, and the other updates nothing.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn replace_verified_contact(
    conn: &mut TenantConn<'_>,
    user_id: Uuid,
    address: &str,
    expected: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address)
         VALUES ($1, $2, $3)
         ON CONFLICT (data_tenant_id, user_id) DO UPDATE
            SET address = EXCLUDED.address,
                verified_at = statement_timestamp(),
                revision = wyrd.auth_user_contacts.revision + 1
          WHERE wyrd.auth_user_contacts.revision = $4         RETURNING revision",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(user_id)
    .bind(address)
    .bind(expected)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// `user_id`'s verified contact while the User is active; `None` when it
/// has none or is suspended or deleted.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn live_contact(
    conn: &mut TenantConn<'_>,
    user_id: Uuid,
) -> Result<Option<VerifiedContact>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.address, c.revision
           FROM wyrd.auth_user_contacts c
           JOIN wyrd.auth_users u ON u.id = c.user_id
          WHERE c.user_id = $1 AND u.status = 'active'",
    )
    .bind(user_id)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// Every verified contact the tenant holds, as `(user_id, contact)`.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn tenant_contacts(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<(Uuid, VerifiedContact)>, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Row {
        user_id: Uuid,
        address: String,
        revision: i64,
    }
    let rows: Vec<Row> =
        sqlx::query_as("SELECT user_id, address, revision FROM wyrd.auth_user_contacts")
            .fetch_all(&mut **conn.transaction())
            .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                row.user_id,
                VerifiedContact {
                    address: row.address,
                    revision: row.revision,
                },
            )
        })
        .collect())
}

/// Every active User with a verified contact who holds `policy:write` for the
/// whole workspace. It starts from the Roles that grant it and the bindings that
/// give them, so a workspace's other members cost nothing. `scope_key` is the
/// scope as text, which row-level security lets an index match.
const BILLING_CONTACTS_SQL: &str = "
WITH held AS MATERIALIZED (
    SELECT b.user_id, b.group_id
      FROM wyrd.auth_role_bindings b
      JOIN wyrd.auth_roles r ON r.id = b.role_id
     WHERE b.scope_key = '\"all\"'
       AND EXISTS (
           SELECT 1 FROM jsonb_array_elements(r.permissions) AS o
            WHERE o->>'resource' IN ('policy', 'wildcard')
              AND o->>'action' IN ('write', 'wildcard')))
SELECT c.user_id, c.address
  FROM wyrd.auth_user_contacts c
  JOIN wyrd.auth_users u ON u.id = c.user_id AND u.status = 'active'
 WHERE c.user_id IN (
       SELECT user_id FROM held WHERE user_id IS NOT NULL
       UNION ALL
       SELECT m.user_id FROM held
         JOIN wyrd.auth_group_memberships m ON m.group_id = held.group_id
        WHERE m.user_id IS NOT NULL)";

/// Every active User with a verified contact who can manage the workspace's
/// billing, as `(user_id, address)`: one holding `policy:write` across the whole
/// workspace, directly or through a Group.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn billing_contacts(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(BILLING_CONTACTS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Record `address`, already proven, as `user_id`'s verified contact at
/// revision one.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the insert, including a unique
/// violation when the User already has a contact.
pub async fn insert_verified_contact(
    conn: &mut TenantConn<'_>,
    user_id: Uuid,
    address: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address)
         VALUES ($1, $2, $3)",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(user_id)
    .bind(address)
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use wyrd_dev_fixtures::pg::{PgFixture, plan_indexes};

    use super::BILLING_CONTACTS_SQL;

    /// With 10,000 members in each of two workspaces, ten of them
    /// administrators directly and a hundred through a Group, the billing contacts come through tenant-leading
    /// indexes, starting from the bindings, with no scan or sort.
    ///
    /// # Panics
    /// Panics when seeding or `EXPLAIN` fails, or the plan scans or sorts.
    #[tokio::test]
    async fn billing_contacts_seek_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        fixture
            .seed_additional_tenant("other")
            .await
            .expect("tenant seeds");
        sqlx::raw_sql(
            "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
             SELECT wyrd.uuid_v7(), t.data_tenant_id, r.name,
                    jsonb_build_array(jsonb_build_object('resource', r.name, 'action', 'write'))
               FROM platform.tenants t, (VALUES ('policy'), ('card')) r (name);
             INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
             SELECT wyrd.uuid_v7(), data_tenant_id, 'member-' || g, 'password', 'active'
               FROM platform.tenants, generate_series(10001, 20000) g;
             INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address)
             SELECT data_tenant_id, id, email FROM wyrd.auth_users;
             INSERT INTO wyrd.auth_role_bindings
                    (data_tenant_id, id, role_id, user_id, scope, source)
             SELECT u.data_tenant_id, wyrd.uuid_v7(), r.id, u.id,
                    CASE WHEN r.name = 'policy' THEN '\"all\"'::jsonb
                         ELSE jsonb_build_object('space', u.email) END, 'direct'
               FROM wyrd.auth_users u
               JOIN wyrd.auth_roles r ON r.data_tenant_id = u.data_tenant_id
                AND r.name = CASE WHEN u.email LIKE '%000' THEN 'policy' ELSE 'card' END
              WHERE r.name IN ('policy', 'card');
             INSERT INTO wyrd.auth_groups (data_tenant_id, id, name)
             SELECT data_tenant_id, wyrd.uuid_v7(), 'team-' || g
               FROM platform.tenants, generate_series(0, 99) g;
             INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             SELECT u.data_tenant_id, g.id, u.id
               FROM wyrd.auth_users u
               JOIN wyrd.auth_groups g ON g.data_tenant_id = u.data_tenant_id
                AND g.name = 'team-' || right(u.email, 2)::int;
             INSERT INTO wyrd.auth_role_bindings
                    (data_tenant_id, id, role_id, group_id, scope, source)
             SELECT g.data_tenant_id, wyrd.uuid_v7(), r.id, g.id, '\"all\"', 'direct'
               FROM wyrd.auth_groups g
               JOIN wyrd.auth_roles r ON r.data_tenant_id = g.data_tenant_id
                AND r.name = 'policy'
              WHERE g.name = 'team-0';
             ANALYZE wyrd.auth_users; ANALYZE wyrd.auth_roles; ANALYZE wyrd.auth_role_bindings;
             ANALYZE wyrd.auth_user_contacts; ANALYZE wyrd.auth_group_memberships;",
        )
        .execute(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("members seed");
        let mut conn = fixture.tenant_conn().await.expect("connects");
        let explain = format!("EXPLAIN (FORMAT JSON) {BILLING_CONTACTS_SQL}");
        let plan: Value = sqlx::query_scalar(AssertSqlSafe(explain))
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("the plan reads");
        let indexes = plan_indexes(&plan, true);
        assert!(
            indexes.contains(&"auth_role_bindings_by_scope"),
            "it starts from the bindings: {plan}"
        );
    }
}
