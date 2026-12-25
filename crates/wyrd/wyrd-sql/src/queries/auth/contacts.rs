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

/// Every active User with a verified contact who can manage the workspace's
/// billing, as `(user_id, address)`: one holding `policy:write` across the whole
/// workspace, directly or through a Group.
///
/// # Errors
/// Returns a SQLx error when the read fails.
pub async fn billing_contacts(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT c.user_id, c.address
           FROM wyrd.auth_user_contacts c
           JOIN wyrd.auth_users u ON u.id = c.user_id AND u.status = 'active'
          WHERE EXISTS (
                SELECT 1 FROM wyrd.auth_role_bindings b
                  JOIN wyrd.auth_roles r ON r.id = b.role_id
                 CROSS JOIN jsonb_array_elements(r.permissions) AS o
                 WHERE b.scope = '\"all\"'
                   AND (b.user_id = c.user_id OR b.group_id IN (
                        SELECT m.group_id FROM wyrd.auth_group_memberships m
                         WHERE m.user_id = c.user_id))
                   AND o->>'resource' IN ('policy', 'wildcard')
                   AND o->>'action' IN ('write', 'wildcard'))
          ORDER BY c.user_id",
    )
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
