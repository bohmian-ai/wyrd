//! Query slots for `platform.principals`.
//!
//! Platform-scope principals are the deployment's administrative identities.
//! They carry no tenant: the table has no tenant column, so a platform principal
//! cannot be given one. Every function here takes the [`OperatorPool`],
//! because `platform.*` admits only operator sessions by construction.
//!
//! A principal is durable and outlives its credentials. Nothing in this module
//! reads, writes, or is affected by credential state.
// raw-query grep allowlist: platform administrative tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use serde_json::Value as JsonValue;
use sqlx::types::Uuid;
use wyrd_spec::auth::PrincipalKindTag;

use crate::{OperatorPool, SqlError, TenantConn};

/// A platform-scope principal row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlatformPrincipalRow {
    /// Stable principal id.
    pub id: Uuid,
    /// Principal kind label; always `global_admin` in the current type set.
    pub principal_kind: String,
    /// Operator-facing name, unique across the deployment.
    pub name: String,
    /// Lifecycle status: `active`, `suspended`, or `deleted`.
    pub status: String,
}

impl PlatformPrincipalRow {
    /// True when this principal may authenticate.
    ///
    /// A suspended or deleted principal keeps its grants and credentials but
    /// cannot establish an authenticated context.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.status == "active"
    }
}

/// Insert a platform-scope principal inside a caller-owned transaction.
///
/// Creating a principal is rarely the whole operation: it is usually followed
/// by granting its authority and issuing its first credential, and a principal
/// that exists with neither is useless *and*, because `name` is unique,
/// permanently blocks another attempt at the same name. So the transaction is
/// the caller's to commit, and every one of those statements lands or none do.
///
/// # Errors
/// Returns [`SqlError::UniqueViolation`] when `name` is already taken, and
/// [`SqlError::Query`] when the insert otherwise fails, including when `kind`
/// is not a platform-scope kind.
pub async fn insert_platform_principal_tx(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    kind: PrincipalKindTag,
    name: &str,
) -> Result<(), SqlError> {
    sqlx::query(INSERT_PLATFORM_PRINCIPAL_SQL)
        .bind(id)
        .bind(kind.as_str())
        .bind(name)
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    Ok(())
}

/// Insert a platform-scope principal on its own.
///
/// For the case where the principal genuinely is the whole operation: a human
/// platform administrator is pre-registered with no credential at all, because
/// they will authenticate by federated identity. Where a principal is only
/// useful alongside a grant or a credential, use
/// [`insert_platform_principal_tx`] so a partial write cannot leave a name
/// taken by something unusable.
///
/// # Errors
/// Returns [`SqlError::UniqueViolation`] when `name` is already taken, and
/// [`SqlError::Query`] when the insert otherwise fails.
pub async fn insert_platform_principal(
    pool: &OperatorPool,
    id: Uuid,
    kind: PrincipalKindTag,
    name: &str,
) -> Result<(), SqlError> {
    sqlx::query(INSERT_PLATFORM_PRINCIPAL_SQL)
        .bind(id)
        .bind(kind.as_str())
        .bind(name)
        .execute(pool.pool())
        .await
        .map_err(SqlError::from)?;
    Ok(())
}

/// The one principal insert, shared by both entry points so they cannot drift.
const INSERT_PLATFORM_PRINCIPAL_SQL: &str =
    "INSERT INTO platform.principals (id, principal_kind, name, status)
     VALUES ($1, $2, $3, 'active')";

/// Read the id of one platform principal by its operator-facing name.
///
/// Recovery addresses the administrative root the only way an operator can name
/// it from outside: by the fixed name initialization gave it. The lookup is a
/// read, not an upsert — recovery reissues a credential for an existing root and
/// must never conjure one.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_principal_id_by_name(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<Uuid>, SqlError> {
    sqlx::query_scalar("SELECT id FROM platform.principals WHERE name = $1")
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)
}

/// Read one platform principal by id.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_principal_by_id(
    pool: &OperatorPool,
    id: Uuid,
) -> Result<Option<PlatformPrincipalRow>, SqlError> {
    sqlx::query_as::<_, PlatformPrincipalRow>(PRINCIPAL_BY_ID_SQL)
        .bind(id)
        .fetch_optional(pool.pool())
        .await
        .map_err(SqlError::from)
}

/// The one principal-by-id read, shared by the pool and transaction entry
/// points so they cannot drift apart.
const PRINCIPAL_BY_ID_SQL: &str = "SELECT id, principal_kind, name, status
           FROM platform.principals
          WHERE id = $1";

/// Read a platform principal inside an open operator transaction.
///
/// Federated issuance pins the identity it is about to mint a session for on
/// the same transaction that records the grant, so a principal suspended
/// concurrently cannot be admitted by a read the grant's own transaction would
/// not have seen.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn platform_principal_by_id_tx(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<PlatformPrincipalRow>, SqlError> {
    sqlx::query_as::<_, PlatformPrincipalRow>(PRINCIPAL_BY_ID_SQL)
        .bind(id)
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)
}

/// A platform principal with its federated identity, when it has one.
///
/// The identity is what makes a listing actionable: an operator auditing who
/// can administer the deployment needs to see the issuer and subject a
/// principal resolves from, not just its name.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PlatformPrincipalListRow {
    /// Stable principal id.
    pub id: Uuid,
    /// Principal kind label.
    pub principal_kind: String,
    /// Operator-facing name.
    pub name: String,
    /// Lifecycle status.
    pub status: String,
    /// Claim this principal was registered against, for a human principal.
    pub match_claim: Option<String>,
    /// Subject pinned at first login, once one has happened.
    pub subject: Option<String>,
    /// Whether a platform-user password is set.
    pub has_password: bool,
}

/// Platform principals newest first before `$1`, with deleted ones only when
/// `$2`, at most `$3` rows (all when `NULL`), whose name or matching claim
/// contains `$4` in any case and whose status is `$5`, each when given, on
/// the primary key.
///
/// Both filters are substring tests so the planner keeps walking the primary
/// key and stops at the limit; no status label contains another.
// ponytail: a filter matching almost nothing walks the whole key; platform
// administrators are few, so no search index.
const LIST_PLATFORM_PRINCIPALS_SQL: &str = "
    SELECT p.id, p.principal_kind, p.name, p.status,
           i.match_claim, i.subject, p.password_hash IS NOT NULL AS has_password
      FROM platform.principals p
      LEFT JOIN platform.principal_identities i ON i.principal_id = p.id
     WHERE ($1::uuid IS NULL OR p.id < $1)
       AND ($2 OR p.status <> 'deleted')
       AND ($4::text IS NULL
            OR strpos(lower(p.name || ' ' || coalesce(i.match_claim, '')), lower($4)) > 0)
       AND ($5::text IS NULL OR strpos(p.status, $5) > 0)
     ORDER BY p.id DESC
     LIMIT $3";

/// Which platform principals [`list_platform_principals`] reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlatformPrincipalFilter<'a> {
    /// Whether deleted principals are listed.
    pub include_deleted: bool,
    /// Text the name or matching claim contains, ignoring case.
    pub search: Option<&'a str>,
    /// The lifecycle status to keep.
    pub status: Option<&'a str>,
}

/// List platform principals newest first, after `after`, up to `limit` rows
/// or all of them when `None`, on the primary key.
///
/// `filter` applies before the limit. It includes suspended principals unless
/// it names a status, and deleted ones when it asks: an operator reviewing who
/// holds platform authority needs to see that a revoked administrator really
/// is revoked, which a listing of only live rows could not tell them.
///
/// # Errors
/// Returns [`SqlError::Query`] when the read fails.
pub async fn list_platform_principals(
    pool: &OperatorPool,
    after: Option<Uuid>,
    limit: Option<i64>,
    filter: PlatformPrincipalFilter<'_>,
) -> Result<Vec<PlatformPrincipalListRow>, SqlError> {
    sqlx::query_as::<_, PlatformPrincipalListRow>(LIST_PLATFORM_PRINCIPALS_SQL)
        .bind(after)
        .bind(filter.include_deleted)
        .bind(limit)
        .bind(filter.search)
        .bind(filter.status)
        .fetch_all(pool.pool())
        .await
        .map_err(SqlError::from)
}

/// Outcome of a guarded platform principal status change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChange {
    /// The principal's status is now the requested one.
    Changed,
    /// The principal already held the requested status; nothing was written.
    Unchanged,
    /// No platform principal has that id.
    NotFound,
    /// The change would leave the deployment with no way in, and was refused.
    WouldStrandDeployment,
}

/// Lock word serializing every guarded platform status change.
///
/// Suspension is decided by counting the administrators that would remain, so
/// two concurrent suspensions must not each see the other's subject still
/// active. A transaction-scoped advisory lock is the narrowest thing that makes
/// them take turns: it needs no table, is released by commit or rollback alike,
/// and touches nothing else in the deployment.
const PLATFORM_STATUS_LOCK: i64 = 0x7779_7264_7073_7461;

/// Set a platform principal's lifecycle status without stranding the deployment.
///
/// Suspension is what makes the active-status check on every platform request a
/// live guard rather than a dormant one: nothing else in the deployment can
/// stop a platform principal from acting. That is also why it is dangerous —
/// suspending the last administrator who can actually get back in leaves no way
/// to undo it.
///
/// The guard, the write, and the caller's authorization record are one
/// serialized transaction: the advisory lock is transaction-scoped, and the
/// caller commits. `required` is the
/// fixed platform-administrator grant the caller owns; a remaining principal
/// counts only if it is active, holds that grant, and has some way to
/// authenticate — a live credential or a pinned federated identity. A principal
/// with a grant and no way in cannot justify suspending the one that has both.
///
/// Restoring a principal can only raise that count, so it is never guarded.
/// Suspension also revokes the principal's platform browser sessions in the
/// same transaction, so restoring it never revives one.
///
/// # Errors
/// Returns [`SqlError::Query`] when the lock, the count, or the update fails,
/// including when `status` is not an accepted lifecycle value.
pub async fn set_platform_principal_status(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    status: &str,
    required: &JsonValue,
) -> Result<StatusChange, SqlError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(PLATFORM_STATUS_LOCK)
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;

    let Some(current): Option<String> =
        sqlx::query_scalar::<_, String>("SELECT status FROM platform.principals WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **conn.transaction())
            .await
            .map_err(SqlError::from)?
    else {
        return Ok(StatusChange::NotFound);
    };
    if current == status {
        return Ok(StatusChange::Unchanged);
    }

    if status == "suspended" {
        let (subject_usable, remaining): (bool, i64) = sqlx::query_as(USABLE_ADMINISTRATORS_SQL)
            .bind(id)
            .bind(required)
            .fetch_one(&mut **conn.transaction())
            .await
            .map_err(SqlError::from)?;
        // Only a principal that is itself a way in can be the last one. An
        // ungranted or unauthenticable row is not protection worth refusing for.
        if subject_usable && remaining == 0 {
            return Ok(StatusChange::WouldStrandDeployment);
        }
    }

    sqlx::query("UPDATE platform.principals SET status = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(status)
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    // Suspension ends the principal's platform browser sessions for good, so
    // a later reactivation never revives one.
    if status == "suspended" {
        sqlx::query(
            "UPDATE platform.browser_sessions SET revoked_at = statement_timestamp()
              WHERE principal_id = $1 AND revoked_at IS NULL",
        )
        .bind(id)
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
    }
    Ok(StatusChange::Changed)
}

/// Report whether `$1` is a way into the deployment, and how many others are.
///
/// "A way in" is the whole point: an active row is not one if it holds no
/// platform authority, and authority is not one if nothing can authenticate as
/// it. `@>` is grant containment, so a principal counts only when it holds
/// every permission in the required set.
///
/// An identity row is only a way in once it is *usable*: its subject must be
/// pinned, because an unpinned registration cannot resolve a login, and its
/// issuer must be the connection the deployment currently serves, because a
/// removed or replaced connection cannot verify that subject any more. Counting
/// either would let the last administrator who can really sign in be suspended.
/// A platform-user password is a way in through the platform console.
const USABLE_ADMINISTRATORS_SQL: &str = "WITH usable AS (
        SELECT p.id
          FROM platform.principals p
          JOIN platform.principal_grants g ON g.principal_id = p.id
         WHERE p.status = 'active'
           AND g.permissions @> $2
           AND (
          p.password_hash IS NOT NULL
          OR EXISTS (
            SELECT 1 FROM platform.credentials c
             WHERE c.principal_id = p.id
               AND c.revoked_at IS NULL
               AND (c.expires_at IS NULL OR c.expires_at > now())
          )
          OR EXISTS (
            SELECT 1
              FROM platform.principal_identities i
              JOIN platform.oidc_connection o
                ON o.singleton AND o.issuer_url = i.issuer
             WHERE i.principal_id = p.id
               AND i.subject IS NOT NULL
          )
        )
      )
      SELECT EXISTS (SELECT 1 FROM usable WHERE id = $1),
             (SELECT count(*) FROM usable WHERE id <> $1)";

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::LIST_PLATFORM_PRINCIPALS_SQL;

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

    /// On the operator session, with 20,000 analyzed platform principals each
    /// holding an identity, an administrator page, first or continued,
    /// live-only or not, searched or filtered by status, reads principals newest first on the primary key and
    /// each identity by its principal: no sequential scan and no sort.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans a table or sorts.
    #[tokio::test]
    async fn administrator_pages_read_principals_in_key_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query(
            "INSERT INTO platform.principals (id, principal_kind, name, status)
             SELECT gen_random_uuid(), 'user', format('admin-%s', g),
                    CASE WHEN g % 7 = 0 THEN 'deleted' ELSE 'active' END
               FROM generate_series(1, 20000) AS g",
        )
        .execute(&mut *seed)
        .await
        .expect("principals seed");
        sqlx::query(
            "INSERT INTO platform.principal_identities (principal_id, issuer, match_claim)
             SELECT id, 'https://issuer.example', format('email:%s', name)
               FROM platform.principals",
        )
        .execute(&mut *seed)
        .await
        .expect("identities seed");
        sqlx::query("ANALYZE platform.principals, platform.principal_identities")
            .execute(&mut *seed)
            .await
            .expect("analyze");
        let middle: Uuid = sqlx::query_scalar(
            "SELECT id FROM platform.principals ORDER BY id OFFSET 10000 LIMIT 1",
        )
        .fetch_one(&mut *seed)
        .await
        .expect("middle principal");

        // Explained on the operator pool, the role and session the directory
        // is read under in production, so its row policy is planned too.
        let mut conn = fixture
            .operator_pool()
            .pool()
            .acquire()
            .await
            .expect("operator conn");
        for (after, include_deleted, search, status) in [
            (None, true, None, None),
            (Some(middle), false, None, None),
            (Some(middle), false, Some("admin-7"), Some("active")),
            (None, false, None, Some("suspended")),
        ] {
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {LIST_PLATFORM_PRINCIPALS_SQL}"
            )))
            .bind(after)
            .bind(include_deleted)
            .bind(101_i64)
            .bind(search)
            .bind(status)
            .fetch_one(&mut *conn)
            .await
            .expect("administrator page explains");
            let (types, scans) = shape(&plan);
            assert!(scans.is_empty(), "{plan}");
            assert!(!types.contains(&Value::from("Sort")), "{plan}");
        }
    }
}
