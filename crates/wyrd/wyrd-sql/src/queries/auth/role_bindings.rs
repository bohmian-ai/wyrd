//! Tenant-scoped role bindings, local groups, and the authorization revision.
//!
//! A binding assigns one role to one User, Service account, or local group at
//! one typed scope. Every access-affecting mutation in a transaction calls
//! [`advance_authorization_revision`] once before commit, which notifies
//! replicas transactionally. Functions take `&mut TenantConn<'_>` and rely on
//! RLS for tenant scoping.
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use serde_json::Value;
use sqlx::Row;
use sqlx::types::{Json, Uuid};
use wyrd_spec::auth::{BindingSubject, PermissionScope, PrincipalKindTag, RoleSource};

use crate::TenantConn;

/// The channel replicas listen on for committed authorization revisions.
/// The payload is `<data_tenant_id>:<revision>`.
pub const AUTHORIZATION_CHANNEL: &str = "wyrd_authorization";

/// Inserts one binding in the caller's tenant; an identical existing
/// binding is kept, so a repeated grant is idempotent.
const INSERT_BINDING_SQL: &str = r"
INSERT INTO wyrd.auth_role_bindings
    (data_tenant_id, id, role_id, user_id, service_account_id, group_id, scope, source)
VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5, $6, $7)
ON CONFLICT DO NOTHING
";

/// Deletes one direct binding by id; provider bindings are never removed
/// here, only by provider projection.
const DELETE_BINDING_SQL: &str = r"
DELETE FROM wyrd.auth_role_bindings WHERE id = $1 AND source = 'direct'
";

/// Lists every binding of the tenant with its role's name and operations,
/// in id order.
const LIST_BINDINGS_SQL: &str = r"
SELECT b.id, b.role_id, r.name AS role_name, r.permissions AS role_operations,
       b.user_id, b.service_account_id, b.group_id, b.scope, b.source
  FROM wyrd.auth_role_bindings b
  JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
 ORDER BY b.id
";

/// Bindings that reach one account: `$1` its User id or `NULL`, `$2` its
/// Service-account id or `NULL`; direct and provider bindings of the account
/// plus bindings of every Group it belongs to. The account's Groups are an
/// array, not an `IN` subquery, so each arm reads through its own account or
/// Group index instead of filtering every binding of the tenant.
macro_rules! account_bindings_predicate {
    () => {
        r"
 (b.user_id = $1::uuid OR b.service_account_id = $2::uuid
  OR b.group_id = ANY(ARRAY(
      SELECT m.group_id FROM wyrd.auth_group_memberships m
       WHERE m.user_id = $1::uuid OR m.service_account_id = $2::uuid)))"
    };
}

/// The distinct `(scope, role operations)` bundles of every binding that
/// reaches one account; unpaged, since the account's permissions are their
/// complete union.
const ACCOUNT_CONTRIBUTIONS_SQL: &str = concat!(
    r"
SELECT DISTINCT b.scope, r.permissions AS role_operations
  FROM wyrd.auth_role_bindings b
  JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
 WHERE",
    account_bindings_predicate!()
);

/// One page of the bindings that reach one account, in id order after `$3`,
/// with each role's name and operations and each Group's name; `LIMIT $4`.
const ACCOUNT_GRANT_PAGE_SQL: &str = concat!(
    r"
SELECT b.id, b.role_id, b.scope, b.source, b.group_id,
       r.name AS role, r.permissions AS role_operations, g.name AS group_name
  FROM wyrd.auth_role_bindings b
  JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
  LEFT JOIN wyrd.auth_groups g ON g.data_tenant_id = b.data_tenant_id AND g.id = b.group_id
 WHERE",
    account_bindings_predicate!(),
    r"
   AND ($3::uuid IS NULL OR b.id > $3)
 ORDER BY b.id
 LIMIT $4"
);

/// Lists one page of the bindings of the named roles at one exact scope,
/// in id order after the cursor, with each Service account's kind. The
/// scope matches on its canonical text `scope_key`, whose leakproof `text`
/// equality lets `auth_role_bindings_by_scope` serve the page in order
/// under row-level security.
const LIST_SCOPE_BINDINGS_SQL: &str = r"
SELECT b.id, b.role_id, r.name AS role_name, r.permissions AS role_operations,
       b.user_id, b.service_account_id, b.group_id, b.scope, b.source,
       s.principal_kind AS account_kind
  FROM wyrd.auth_role_bindings b
  JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
  LEFT JOIN wyrd.auth_service_accounts s
    ON s.data_tenant_id = b.data_tenant_id AND s.id = b.service_account_id
   AND s.principal_kind <> 'system'
 WHERE b.scope_key = $1::jsonb::text AND r.name = ANY($2::text[])
   AND b.id > COALESCE($3::uuid, '00000000-0000-0000-0000-000000000000')
 ORDER BY b.id
 LIMIT $4
";

/// The distinct scopes among the given ones at which one subject holds a
/// binding of one of the named roles, in one statement.
const SUBJECT_SCOPES_SQL: &str = r"
SELECT DISTINCT b.scope
  FROM wyrd.auth_role_bindings b
  JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
 WHERE b.scope_key = ANY($1::jsonb[]::text[]) AND r.name = ANY($2::text[])
   AND b.user_id IS NOT DISTINCT FROM $3
   AND b.service_account_id IS NOT DISTINCT FROM $4
   AND b.group_id IS NOT DISTINCT FROM $5
";

/// Inserts one direct binding per `(id, role, scope)` row for one subject;
/// identical existing bindings are kept.
const INSERT_BINDINGS_SQL: &str = r"
INSERT INTO wyrd.auth_role_bindings
    (data_tenant_id, id, role_id, user_id, service_account_id, group_id, scope, source)
SELECT wyrd.current_tenant(), t.id, t.role_id, $4, $5, $6, t.scope, 'direct'
  FROM unnest($1::uuid[], $2::uuid[], $3::jsonb[]) AS t(id, role_id, scope)
ON CONFLICT DO NOTHING
";

/// Deletes one direct binding of a named role at one exact scope.
const DELETE_SCOPE_BINDING_SQL: &str = r"
DELETE FROM wyrd.auth_role_bindings b
 USING wyrd.auth_roles r
 WHERE b.id = $1 AND b.source = 'direct' AND b.scope = $2
   AND r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id AND r.name = ANY($3::text[])
";

/// Replaces one User's provider bindings with the named tenant-wide roles,
/// leaving its direct bindings untouched; answers whether anything changed.
const REPLACE_IDP_BINDINGS_SQL: &str = r"
WITH wanted AS (
    SELECT r.id AS role_id, w.id
      FROM unnest($2::text[], $3::uuid[]) AS w(name, id)
      JOIN wyrd.auth_roles r ON r.name = w.name
), removed AS (
    DELETE FROM wyrd.auth_role_bindings
     WHERE user_id = $1
       AND source = 'idp'
       AND NOT (scope = to_jsonb('all'::text) AND role_id IN (SELECT role_id FROM wanted))
    RETURNING 1
), added AS (
    INSERT INTO wyrd.auth_role_bindings (data_tenant_id, id, role_id, user_id, scope, source)
    SELECT wyrd.current_tenant(), id, role_id, $1, to_jsonb('all'::text), 'idp' FROM wanted
    ON CONFLICT DO NOTHING
    RETURNING 1
)
SELECT EXISTS (SELECT 1 FROM removed) OR EXISTS (SELECT 1 FROM added)
";

/// Advances the tenant's authorization revision and notifies replicas on
/// [`AUTHORIZATION_CHANNEL`] with `<tenant>:<revision>` at commit.
const ADVANCE_REVISION_SQL: &str = r"
WITH advanced AS (
    INSERT INTO wyrd.auth_authorization_revisions (data_tenant_id, revision)
    VALUES (wyrd.current_tenant(), 1)
    ON CONFLICT (data_tenant_id) DO UPDATE
       SET revision = wyrd.auth_authorization_revisions.revision + 1,
           updated_at = statement_timestamp()
    RETURNING data_tenant_id, revision
)
SELECT revision,
       pg_catalog.pg_notify('wyrd_authorization', data_tenant_id::text || ':' || revision::text)
  FROM advanced
";

/// Reads the tenant's committed authorization revision; no row means none
/// was ever advanced.
const CURRENT_REVISION_SQL: &str = r"
SELECT revision FROM wyrd.auth_authorization_revisions
";

/// Creates one local group in the caller's tenant.
const INSERT_GROUP_SQL: &str = r"
INSERT INTO wyrd.auth_groups (data_tenant_id, id, name)
VALUES (wyrd.current_tenant(), $1, $2)
";

/// Deletes one local group by id; its memberships and bindings cascade.
const DELETE_GROUP_SQL: &str = r"
DELETE FROM wyrd.auth_groups WHERE id = $1
";

/// Adds one User or Service to a group; an existing membership is kept.
const INSERT_MEMBERSHIP_SQL: &str = r"
INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id, service_account_id)
VALUES (wyrd.current_tenant(), $1, $2, $3)
ON CONFLICT DO NOTHING
";

/// Removes one User or Service from a group.
const DELETE_MEMBERSHIP_SQL: &str = r"
DELETE FROM wyrd.auth_group_memberships
 WHERE group_id = $1
   AND user_id IS NOT DISTINCT FROM $2
   AND service_account_id IS NOT DISTINCT FROM $3
";

/// Lists the tenant's local groups in name order.
const LIST_GROUPS_SQL: &str = r"
SELECT id, name FROM wyrd.auth_groups ORDER BY name
";

/// Lists every group membership of the tenant in a stable order.
const LIST_MEMBERSHIPS_SQL: &str = r"
SELECT group_id, user_id, service_account_id
  FROM wyrd.auth_group_memberships
 ORDER BY group_id, user_id, service_account_id
";

/// The account or group columns one binding or membership references.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SubjectColumns {
    /// User account, when the subject is a User.
    pub user_id: Option<Uuid>,
    /// Service account, when the subject is a Service or tenant admin.
    pub service_account_id: Option<Uuid>,
    /// Local group, when the subject is a group.
    pub group_id: Option<Uuid>,
}

impl SubjectColumns {
    /// The columns `subject` occupies.
    ///
    /// # Errors
    ///
    /// Returns `None` for a principal kind that is never a binding subject.
    #[must_use]
    pub fn of(subject: &BindingSubject) -> Option<Self> {
        match subject {
            BindingSubject::Principal { id, kind } => match kind {
                PrincipalKindTag::User => Some(Self {
                    user_id: Some(id.as_uuid()),
                    ..Self::default()
                }),
                PrincipalKindTag::Service | PrincipalKindTag::TenantAdmin => Some(Self {
                    service_account_id: Some(id.as_uuid()),
                    ..Self::default()
                }),
                PrincipalKindTag::System | PrincipalKindTag::GlobalAdmin => None,
            },
            BindingSubject::Group { id } => Some(Self {
                group_id: Some(id.as_uuid()),
                ..Self::default()
            }),
        }
    }
}

/// One stored binding joined to its role.
#[derive(Clone, Debug, PartialEq)]
pub struct RoleBindingRow {
    /// Binding id.
    pub id: Uuid,
    /// Role id.
    pub role_id: Uuid,
    /// Role name.
    pub role_name: String,
    /// The role's stored operation bundle.
    pub role_operations: Value,
    /// Subject columns.
    pub subject: SubjectColumns,
    /// Stored typed scope.
    pub scope: Value,
    /// Assignment provenance.
    pub source: RoleSource,
}

/// One binding that reaches an account, with its role and, for a Group
/// binding, the Group's name.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountGrantRow {
    /// Binding id.
    pub id: Uuid,
    /// Role name.
    pub role: String,
    /// The role's stored operation bundle.
    pub role_operations: Value,
    /// Stored typed scope.
    pub scope: Value,
    /// Assignment provenance of the binding itself.
    pub source: RoleSource,
    /// The Group the binding names, with its name, when the account holds
    /// it through membership.
    pub group: Option<(Uuid, String)>,
}

/// One group membership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembershipRow {
    /// Group id.
    pub group_id: Uuid,
    /// Member User, when the member is a User.
    pub user_id: Option<Uuid>,
    /// Member Service account, when the member is a Service.
    pub service_account_id: Option<Uuid>,
}

/// Inserts one binding; `false` when an identical binding already exists.
///
/// # Errors
///
/// Returns the database error, including a foreign-key violation for a
/// subject or role that does not exist in the tenant.
pub async fn insert_role_binding(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    role_id: Uuid,
    subject: SubjectColumns,
    scope: &PermissionScope,
    source: RoleSource,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(INSERT_BINDING_SQL)
        .bind(id)
        .bind(role_id)
        .bind(subject.user_id)
        .bind(subject.service_account_id)
        .bind(subject.group_id)
        .bind(Json(scope))
        .bind(source.as_str())
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Deletes one direct binding; provider bindings are replaced only by their
/// provider's login.
///
/// # Errors
///
/// Returns the database error.
pub async fn delete_role_binding(conn: &mut TenantConn<'_>, id: Uuid) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(DELETE_BINDING_SQL)
        .bind(id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Every binding of the tenant with its role, ordered by id.
///
/// # Errors
///
/// Returns the database error, or a decode error for an unknown source.
pub async fn list_role_bindings(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<RoleBindingRow>, sqlx::Error> {
    let rows = sqlx::query(LIST_BINDINGS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(RoleBindingRow {
                id: row.try_get("id")?,
                role_id: row.try_get("role_id")?,
                role_name: row.try_get("role_name")?,
                role_operations: row.try_get("role_operations")?,
                subject: SubjectColumns {
                    user_id: row.try_get("user_id")?,
                    service_account_id: row.try_get("service_account_id")?,
                    group_id: row.try_get("group_id")?,
                },
                scope: row.try_get("scope")?,
                source: decode_source(row.try_get("source")?)?,
            })
        })
        .collect()
}

/// The distinct `(scope, role operations)` bundles of every binding that
/// reaches the account `subject` names, directly or through a Group.
///
/// # Errors
///
/// Returns the database error.
pub async fn account_contributions(
    conn: &mut TenantConn<'_>,
    subject: SubjectColumns,
) -> Result<Vec<(Value, Value)>, sqlx::Error> {
    sqlx::query_as::<_, (Value, Value)>(ACCOUNT_CONTRIBUTIONS_SQL)
        .bind(subject.user_id)
        .bind(subject.service_account_id)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Up to `limit` bindings that reach the account `subject` names, in id
/// order after `after`.
///
/// # Errors
///
/// Returns the database error, or a decode error for an unknown source.
pub async fn account_grant_page(
    conn: &mut TenantConn<'_>,
    subject: SubjectColumns,
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<AccountGrantRow>, sqlx::Error> {
    let rows = sqlx::query(ACCOUNT_GRANT_PAGE_SQL)
        .bind(subject.user_id)
        .bind(subject.service_account_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter()
        .map(|row| {
            let group_id: Option<Uuid> = row.try_get("group_id")?;
            let group_name: Option<String> = row.try_get("group_name")?;
            Ok(AccountGrantRow {
                id: row.try_get("id")?,
                role: row.try_get("role")?,
                role_operations: row.try_get("role_operations")?,
                scope: row.try_get("scope")?,
                source: decode_source(row.try_get("source")?)?,
                group: group_id.zip(group_name),
            })
        })
        .collect()
}

/// One binding at an exact scope, with its Service account's stored kind.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopeBindingRow {
    /// The binding.
    pub binding: RoleBindingRow,
    /// `principal_kind` of the Service account it names, when it names one.
    pub account_kind: Option<String>,
}

/// At most `limit` bindings of `role_names` at exactly `scope` with ids
/// after `after`, in id order, in one statement.
///
/// # Errors
///
/// Returns the database error, or a decode error for an unknown source.
pub async fn list_scope_bindings(
    conn: &mut TenantConn<'_>,
    scope: &Value,
    role_names: &[&str],
    after: Option<Uuid>,
    limit: i64,
) -> Result<Vec<ScopeBindingRow>, sqlx::Error> {
    let rows = sqlx::query(LIST_SCOPE_BINDINGS_SQL)
        .bind(Json(scope))
        .bind(role_names)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(ScopeBindingRow {
                binding: RoleBindingRow {
                    id: row.try_get("id")?,
                    role_id: row.try_get("role_id")?,
                    role_name: row.try_get("role_name")?,
                    role_operations: row.try_get("role_operations")?,
                    subject: SubjectColumns {
                        user_id: row.try_get("user_id")?,
                        service_account_id: row.try_get("service_account_id")?,
                        group_id: row.try_get("group_id")?,
                    },
                    scope: row.try_get("scope")?,
                    source: decode_source(row.try_get("source")?)?,
                },
                account_kind: row.try_get("account_kind")?,
            })
        })
        .collect()
}

/// The distinct members of `scopes` at which `subject` holds a binding of
/// one of `role_names`, in one statement; at most `scopes.len()` rows.
///
/// # Errors
///
/// Returns the database error.
pub async fn subject_scopes(
    conn: &mut TenantConn<'_>,
    subject: SubjectColumns,
    scopes: &[Value],
    role_names: &[&str],
) -> Result<Vec<Value>, sqlx::Error> {
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar::<_, Json<Value>>(SUBJECT_SCOPES_SQL)
        .bind(scopes.iter().map(Json).collect::<Vec<_>>())
        .bind(role_names)
        .bind(subject.user_id)
        .bind(subject.service_account_id)
        .bind(subject.group_id)
        .fetch_all(&mut **conn.transaction())
        .await
        .map(|scopes| scopes.into_iter().map(|Json(scope)| scope).collect())
}

/// Inserts one direct binding per `(id, role_id, scope)` for `subject` in
/// one statement; identical existing bindings are kept.
///
/// # Errors
///
/// Returns the database error, including a foreign-key violation for a
/// subject or role that does not exist in the tenant.
pub async fn insert_role_bindings(
    conn: &mut TenantConn<'_>,
    subject: SubjectColumns,
    bindings: &[(Uuid, Uuid, &PermissionScope)],
) -> Result<(), sqlx::Error> {
    if bindings.is_empty() {
        return Ok(());
    }
    let ids: Vec<Uuid> = bindings.iter().map(|(id, _, _)| *id).collect();
    let roles: Vec<Uuid> = bindings.iter().map(|(_, role, _)| *role).collect();
    let scopes: Vec<Json<&PermissionScope>> =
        bindings.iter().map(|(_, _, scope)| Json(*scope)).collect();
    sqlx::query(INSERT_BINDINGS_SQL)
        .bind(ids)
        .bind(roles)
        .bind(scopes)
        .bind(subject.user_id)
        .bind(subject.service_account_id)
        .bind(subject.group_id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

/// Deletes one direct binding of one of `role_names` at exactly `scope`;
/// `false` when no such binding exists.
///
/// # Errors
///
/// Returns the database error.
pub async fn delete_scope_binding(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    scope: &Value,
    role_names: &[&str],
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(DELETE_SCOPE_BINDING_SQL)
        .bind(id)
        .bind(Json(scope))
        .bind(role_names)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Replaces one User's provider-projected bindings with tenant-scope
/// bindings of `role_names`, leaving every direct binding intact. `ids`
/// supplies one fresh binding id per name.
///
/// Returns `true` when any provider binding was added or removed.
///
/// # Errors
///
/// Returns the database error.
pub async fn replace_idp_user_bindings(
    conn: &mut TenantConn<'_>,
    user_id: Uuid,
    role_names: &[&str],
) -> Result<bool, sqlx::Error> {
    let ids: Vec<Uuid> = role_names.iter().map(|_| Uuid::now_v7()).collect();
    sqlx::query_scalar::<_, bool>(REPLACE_IDP_BINDINGS_SQL)
        .bind(user_id)
        .bind(role_names)
        .bind(&ids)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Advances the tenant's authorization revision and notifies replicas when
/// the transaction commits. Returns the new revision.
///
/// Call in every transaction that changes roles, bindings, groups,
/// memberships, or provider assignments. The account and credential writers
/// (account insert, suspension and deletion, workload restriction, and key
/// insert and revocation) advance it themselves.
///
/// # Errors
///
/// Returns the database error.
pub async fn advance_authorization_revision(conn: &mut TenantConn<'_>) -> Result<i64, sqlx::Error> {
    sqlx::query(ADVANCE_REVISION_SQL)
        .fetch_one(&mut **conn.transaction())
        .await?
        .try_get("revision")
}

/// The tenant's committed authorization revision; `0` before its first
/// access-affecting change.
///
/// # Errors
///
/// Returns the database error.
pub async fn current_authorization_revision(conn: &mut TenantConn<'_>) -> Result<i64, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, i64>(CURRENT_REVISION_SQL)
        .fetch_optional(&mut **conn.transaction())
        .await?
        .unwrap_or(0))
}

/// Creates a local group.
///
/// # Errors
///
/// Returns the database error, including a unique violation for a taken name.
pub async fn insert_group(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_GROUP_SQL)
        .bind(id)
        .bind(name)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

/// Deletes a group with its memberships and bindings.
///
/// # Errors
///
/// Returns the database error.
pub async fn delete_group(conn: &mut TenantConn<'_>, id: Uuid) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(DELETE_GROUP_SQL)
        .bind(id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Adds one account to a group; `false` when it is already a member.
///
/// # Errors
///
/// Returns the database error, including a foreign-key violation for an
/// account or group outside the tenant.
pub async fn insert_group_membership(
    conn: &mut TenantConn<'_>,
    group_id: Uuid,
    member: SubjectColumns,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(INSERT_MEMBERSHIP_SQL)
        .bind(group_id)
        .bind(member.user_id)
        .bind(member.service_account_id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Removes one account from a group.
///
/// # Errors
///
/// Returns the database error.
pub async fn delete_group_membership(
    conn: &mut TenantConn<'_>,
    group_id: Uuid,
    member: SubjectColumns,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(DELETE_MEMBERSHIP_SQL)
        .bind(group_id)
        .bind(member.user_id)
        .bind(member.service_account_id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Every group as `(id, name)`, ordered by name.
///
/// # Errors
///
/// Returns the database error.
pub async fn list_groups(conn: &mut TenantConn<'_>) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as::<_, (Uuid, String)>(LIST_GROUPS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Every group membership of the tenant.
///
/// # Errors
///
/// Returns the database error.
pub async fn list_group_memberships(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<MembershipRow>, sqlx::Error> {
    let rows = sqlx::query(LIST_MEMBERSHIPS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(MembershipRow {
                group_id: row.try_get("group_id")?,
                user_id: row.try_get("user_id")?,
                service_account_id: row.try_get("service_account_id")?,
            })
        })
        .collect()
}

/// Decodes a stored binding `source` column into its [`RoleSource`].
///
/// # Errors
///
/// [`sqlx::Error::Decode`] when the stored value is neither `idp` nor
/// `direct`.
fn decode_source(source: &str) -> Result<RoleSource, sqlx::Error> {
    match source {
        "idp" => Ok(RoleSource::Idp),
        "direct" => Ok(RoleSource::Direct),
        other => Err(sqlx::Error::Decode(
            format!("unknown role binding source {other:?}").into(),
        )),
    }
}

#[cfg(test)]
mod pg_tests {
    use serde_json::{Value, json};
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        ACCOUNT_CONTRIBUTIONS_SQL, ACCOUNT_GRANT_PAGE_SQL, LIST_SCOPE_BINDINGS_SQL,
        SUBJECT_SCOPES_SQL,
    };

    /// The node types of `plan` and the index each read of
    /// `auth_role_bindings` uses.
    fn nodes(plan: &Value) -> (Vec<Value>, Vec<Value>) {
        let (mut types, mut indexes) = (Vec::new(), Vec::new());
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            types.push(node["Node Type"].clone());
            if node["Relation Name"] == "auth_role_bindings" {
                indexes.push(node["Index Name"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        (types, indexes)
    }

    /// An asset's access list reads one bounded page of its own scope's
    /// bindings: under the tenant policy, with 60,000 analyzed bindings at
    /// other scopes and 150 at the asked-for one, the page and the
    /// recipient's dependency lookup each read bindings only through
    /// `auth_role_bindings_by_scope`, the page in id order with no sort and
    /// a limit; pages of 101 then the rest return every asked-for binding
    /// exactly once.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding, `EXPLAIN` or a read
    /// fails, or a plan or page differs.
    #[tokio::test]
    async fn an_access_list_reads_only_its_scopes_however_many_bindings_the_tenant_holds() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        let role = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
             VALUES ($1, $2, 'analytics-reader', '[]')",
        )
        .bind(role)
        .bind(tenant)
        .execute(&mut *seed)
        .await
        .expect("role seed");
        sqlx::query(
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, service_account_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, gen_random_uuid(),
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM generate_series(1, 60000)",
        )
        .bind(tenant)
        .bind(role)
        .execute(&mut *seed)
        .await
        .expect("bindings seed");
        let scope = json!({"analytics": Uuid::now_v7()});
        let recipient = Uuid::now_v7();
        let asked: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, service_account_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, CASE WHEN g = 150 THEN $4 ELSE gen_random_uuid() END,
                    $3, 'direct'
               FROM generate_series(1, 150) AS g
             RETURNING id",
        )
        .bind(tenant)
        .bind(role)
        .bind(Json(&scope))
        .bind(recipient)
        .fetch_all(&mut *seed)
        .await
        .expect("asked-for bindings seed");
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        sqlx::query("ANALYZE wyrd.auth_role_bindings, wyrd.auth_roles")
            .execute(&superuser)
            .await
            .expect("bindings analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {LIST_SCOPE_BINDINGS_SQL}"
        )))
        .bind(Json(&scope))
        .bind(["analytics-reader"])
        .bind(None::<Uuid>)
        .bind(101_i64)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("access page explains");
        let (types, indexes) = nodes(&plan);
        assert_eq!(plan[0]["Plan"]["Node Type"], "Limit", "{plan}");
        assert!(!types.contains(&Value::from("Sort")), "{plan}");
        assert_eq!(
            indexes,
            [Value::from("auth_role_bindings_by_scope")],
            "{plan}"
        );
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {SUBJECT_SCOPES_SQL}"
        )))
        .bind([Json(&scope)])
        .bind(["analytics-reader"])
        .bind(None::<Uuid>)
        .bind(Some(recipient))
        .bind(None::<Uuid>)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("recipient lookup explains");
        assert_eq!(
            nodes(&plan).1,
            [Value::from("auth_role_bindings_by_scope")],
            "{plan}"
        );

        let mut seen = Vec::new();
        let mut after = None::<Uuid>;
        for expected in [101, 50] {
            let page: Vec<(Uuid,)> = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT id FROM ({LIST_SCOPE_BINDINGS_SQL}) AS page"
            )))
            .bind(Json(&scope))
            .bind(["analytics-reader"])
            .bind(after)
            .bind(101_i64)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("access page reads");
            assert_eq!(page.len(), expected, "a page fetches at most its limit");
            let kept = &page[..page.len().min(100)];
            after = kept.last().map(|(id,)| *id);
            seen.extend(kept.iter().map(|(id,)| *id));
        }
        let mut asked = asked;
        asked.sort();
        assert_eq!(
            seen, asked,
            "every asked-for binding exactly once, in id order"
        );
        let held: Vec<(Json<Value>,)> = sqlx::query_as(SUBJECT_SCOPES_SQL)
            .bind([Json(&scope), Json(&json!({"analytics": Uuid::now_v7()}))])
            .bind(["analytics-reader"])
            .bind(None::<Uuid>)
            .bind(Some(recipient))
            .bind(None::<Uuid>)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("recipient lookup reads");
        assert_eq!(held, [(Json(scope),)], "the recipient's one held scope");
    }

    /// Every relation `plan` scans sequentially.
    fn seq_scans(plan: &Value) -> Vec<Value> {
        let mut scans = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            if node["Node Type"] == "Seq Scan" {
                scans.push(node["Relation Name"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        scans
    }

    /// One account's access reads only the account's bindings and Group
    /// memberships: under the tenant policy, with 60,000 analyzed bindings
    /// and 20,000 memberships of other accounts, the contribution and grant
    /// page statements reach `auth_role_bindings` and
    /// `auth_group_memberships` only through their account and Group
    /// indexes, never by a sequential scan, and the grant page is limited.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan scans either table sequentially.
    #[tokio::test]
    async fn account_access_reads_only_the_accounts_bindings() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = fixture.data_tenant_id().as_uuid();
        let (role, user, group) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        for statement in [
            "INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions)
             VALUES ($2, $1, 'explain_reader', '[]')",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, user_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, gen_random_uuid(),
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM generate_series(1, 60000)",
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             SELECT $1, gen_random_uuid(), gen_random_uuid() FROM generate_series(1, 20000)",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, user_id, scope, source)
             SELECT $1, gen_random_uuid(), $2, $3,
                    jsonb_build_object('analytics', gen_random_uuid()), 'direct'
               FROM generate_series(1, 120)",
            "INSERT INTO wyrd.auth_group_memberships (data_tenant_id, group_id, user_id)
             VALUES ($1, $4, $3)",
            "INSERT INTO wyrd.auth_role_bindings
                 (data_tenant_id, id, role_id, group_id, scope, source)
             VALUES ($1, gen_random_uuid(), $2, $4, '\"all\"', 'direct')",
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .bind(tenant)
                .bind(role)
                .bind(user)
                .bind(group)
                .execute(&mut *seed)
                .await
                .expect("seed statement");
        }
        sqlx::query("RESET session_replication_role")
            .execute(&mut *seed)
            .await
            .expect("seeding restores foreign keys");
        drop(seed);
        sqlx::query(
            "ANALYZE wyrd.auth_role_bindings, wyrd.auth_group_memberships, wyrd.auth_roles",
        )
        .execute(&superuser)
        .await
        .expect("analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let (Json(contributions),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {ACCOUNT_CONTRIBUTIONS_SQL}"
        )))
        .bind(Some(user))
        .bind(None::<Uuid>)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("contributions explain");
        let (Json(page),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {ACCOUNT_GRANT_PAGE_SQL}"
        )))
        .bind(Some(user))
        .bind(None::<Uuid>)
        .bind(None::<Uuid>)
        .bind(51_i64)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("grant page explains");
        for plan in [&contributions, &page] {
            let scans = seq_scans(plan);
            assert!(
                !scans.contains(&Value::from("auth_role_bindings"))
                    && !scans.contains(&Value::from("auth_group_memberships")),
                "{plan}"
            );
        }
        assert_eq!(page[0]["Plan"]["Node Type"], "Limit", "{page}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ADVANCE_REVISION_SQL, DELETE_BINDING_SQL, REPLACE_IDP_BINDINGS_SQL, SubjectColumns,
        decode_source,
    };
    use wyrd_spec::auth::{BindingSubject, PrincipalId, PrincipalKindTag, RoleSource};

    /// Proves provider projection and deletion never touch direct bindings,
    /// and the revision advance notifies the replica channel.
    #[test]
    fn writes_keep_provenance_and_notify() {
        assert!(DELETE_BINDING_SQL.contains("source = 'direct'"));
        assert!(REPLACE_IDP_BINDINGS_SQL.contains("AND source = 'idp'"));
        assert!(ADVANCE_REVISION_SQL.contains("pg_notify('wyrd_authorization'"));
        assert!(!ADVANCE_REVISION_SQL.contains("COMMIT"));
    }

    /// Proves subjects map to exactly one column and non-account kinds are
    /// refused.
    #[test]
    fn subjects_map_to_one_column() {
        let id = PrincipalId::new(uuid::Uuid::now_v7());
        let user = SubjectColumns::of(&BindingSubject::Principal {
            id,
            kind: PrincipalKindTag::User,
        })
        .expect("user");
        assert_eq!(user.user_id, Some(id.as_uuid()));
        assert!(
            SubjectColumns::of(&BindingSubject::Principal {
                id,
                kind: PrincipalKindTag::System,
            })
            .is_none()
        );
        assert_eq!(decode_source("idp").expect("idp"), RoleSource::Idp);
        assert!(decode_source("granted").is_err());
    }
}
