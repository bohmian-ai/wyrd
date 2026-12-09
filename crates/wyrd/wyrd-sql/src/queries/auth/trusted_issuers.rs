//! Query slots for `wyrd.auth_trusted_issuers`.
//!
//! All functions take `&mut TenantConn<'_>`. Postgres RLS enforces tenant
//! isolation; no per-query `data_tenant_id` predicate is needed because the
//! RLS policy (`data_tenant_id = wyrd.current_tenant()`) on `TenantConn`
//! scopes every read to the bound tenant.
// raw-query grep allowlist: auth tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use serde_json::Value;

use crate::TenantConn;
use crate::row_types::auth::{TrustedIssuerListRow, TrustedIssuerRow};

const TRUSTED_ISSUERS_FOR_TENANT_SQL: &str = r"
    SELECT data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
           client_auth, claim_mapping, group_role_map, default_roles,
           principal_kind, jwks_ttl_secs, client_secret_enc,
           created_at, updated_at
      FROM wyrd.auth_trusted_issuers
";

/// The redacted issuers in issuer order, resuming after `$1`, stopping after
/// `$3` rows (all when `NULL`), and keeping only `SecretBasic` and
/// `SecretPost` issuers when `$2`; on the tenant/issuer primary key.
const TRUSTED_ISSUER_PAGE_SQL: &str = r"
    SELECT issuer_url, jwks_uri, expected_audience, client_id, client_auth,
           claim_mapping, group_role_map, default_roles, principal_kind, jwks_ttl_secs
      FROM wyrd.auth_trusted_issuers
     WHERE ($1::text IS NULL OR issuer_url > $1)
       AND (NOT $2 OR client_auth IN ('SecretBasic', 'SecretPost'))
     ORDER BY issuer_url
     LIMIT $3
";

const UPSERT_TRUSTED_ISSUER_SQL: &str = r"
    INSERT INTO wyrd.auth_trusted_issuers (
        data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
        client_auth, claim_mapping, group_role_map, default_roles,
        principal_kind, jwks_ttl_secs, client_secret_enc
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
    ON CONFLICT (data_tenant_id, issuer_url) DO UPDATE SET
        jwks_uri = EXCLUDED.jwks_uri,
        expected_audience = EXCLUDED.expected_audience,
        client_id = EXCLUDED.client_id,
        client_auth = EXCLUDED.client_auth,
        claim_mapping = EXCLUDED.claim_mapping,
        group_role_map = EXCLUDED.group_role_map,
        default_roles = EXCLUDED.default_roles,
        principal_kind = EXCLUDED.principal_kind,
        jwks_ttl_secs = EXCLUDED.jwks_ttl_secs,
        client_secret_enc = EXCLUDED.client_secret_enc,
        updated_at = now()
";

const TRUSTED_ISSUER_EXISTS_SQL: &str = r"
    SELECT EXISTS (
        SELECT 1
          FROM wyrd.auth_trusted_issuers
         WHERE data_tenant_id = wyrd.current_tenant()
           AND issuer_url = $1
    )
";

const INSERT_TRUSTED_ISSUER_SQL: &str = r"
    INSERT INTO wyrd.auth_trusted_issuers (
        data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
        client_auth, claim_mapping, group_role_map, default_roles,
        principal_kind, jwks_ttl_secs, client_secret_enc
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
";

const TRUSTED_ISSUER_BY_URL_SQL: &str = r"
    SELECT data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
           client_auth, claim_mapping, group_role_map, default_roles,
           principal_kind, jwks_ttl_secs, client_secret_enc,
           created_at, updated_at
      FROM wyrd.auth_trusted_issuers
     WHERE issuer_url = $1
";

const SWAP_TRUSTED_ISSUER_SECRET_SQL: &str = r"
    UPDATE wyrd.auth_trusted_issuers
       SET client_secret_enc = $3, updated_at = now()
     WHERE issuer_url = $1 AND client_secret_enc = $2
 RETURNING data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
           client_auth, claim_mapping, group_role_map, default_roles,
           principal_kind, jwks_ttl_secs, client_secret_enc,
           created_at, updated_at
";

const DELETE_TRUSTED_ISSUER_SQL: &str = r"
    DELETE FROM wyrd.auth_trusted_issuers
     WHERE issuer_url = $1
";

/// Owned column values for an upsert into `wyrd.auth_trusted_issuers`.
///
/// `data_tenant_id` is bound from the [`TenantConn`], never from this struct, so
/// a write can only ever target the bound tenant. JSONB columns are pre-encoded
/// `serde_json::Value`s; `client_secret_enc` is the raw `nonce ‖ ciphertext`
/// AES-GCM payload (or `None` for secret-free client auth).
#[derive(Debug, Clone)]
pub struct TrustedIssuerWrite {
    /// OIDC issuer URL (natural composite key with `data_tenant_id`).
    pub issuer_url: String,
    /// Resolved JWKS endpoint URI.
    pub jwks_uri: String,
    /// Expected `aud` claim value for tokens from this issuer.
    pub expected_audience: String,
    /// Wyrd's OAuth 2.0 client identifier at this IdP.
    pub client_id: String,
    /// `ClientAuth` discriminant.
    pub client_auth: String,
    /// Lossless `ClaimMapping` serialized to JSONB.
    pub claim_mapping: Value,
    /// IdP group → Wyrd role mapping serialized to JSONB.
    pub group_role_map: Value,
    /// Baseline roles serialized to JSONB.
    pub default_roles: Value,
    /// Principal kind discriminant: `Human` or `Workload`.
    pub principal_kind: String,
    /// JWKS key cache TTL in seconds.
    pub jwks_ttl_secs: i64,
    /// Encrypted client secret (`nonce ‖ ciphertext`), or `None`.
    pub client_secret_enc: Option<Vec<u8>>,
}

/// Return all trusted OIDC issuer rows for the current tenant.
///
/// RLS on `TenantConn` scopes the result to the bound tenant. An empty `Vec`
/// means the tenant has no configured issuers; this is not an error.
///
/// `client_secret_enc` bytes are returned verbatim — the 12-byte AES-GCM
/// nonce is the leading prefix; callers must not trim or text-decode the value.
pub async fn trusted_issuers_for_tenant(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<TrustedIssuerRow>, sqlx::Error> {
    sqlx::query_as::<_, TrustedIssuerRow>(TRUSTED_ISSUERS_FOR_TENANT_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// List the current tenant's redacted issuers in issuer order after `after`,
/// up to `limit` rows or all of them when `None`, keeping only `SecretBasic`
/// and `SecretPost` issuers when `secret_only`. The sealed client secret is
/// never read.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn trusted_issuer_page(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    secret_only: bool,
    limit: Option<i64>,
) -> Result<Vec<TrustedIssuerListRow>, sqlx::Error> {
    sqlx::query_as::<_, TrustedIssuerListRow>(TRUSTED_ISSUER_PAGE_SQL)
        .bind(after)
        .bind(secret_only)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Insert or update a trusted issuer for the current tenant.
///
/// `data_tenant_id` is taken from the bound [`TenantConn`]; the write targets
/// the bound tenant only. On `(data_tenant_id, issuer_url)` conflict every
/// mutable column is overwritten so re-seeding from config is idempotent.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the upsert.
pub async fn upsert_trusted_issuer(
    conn: &mut TenantConn<'_>,
    issuer: &TrustedIssuerWrite,
) -> Result<(), sqlx::Error> {
    sqlx::query(UPSERT_TRUSTED_ISSUER_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(&issuer.issuer_url)
        .bind(&issuer.jwks_uri)
        .bind(&issuer.expected_audience)
        .bind(&issuer.client_id)
        .bind(&issuer.client_auth)
        .bind(&issuer.claim_mapping)
        .bind(&issuer.group_role_map)
        .bind(&issuer.default_roles)
        .bind(&issuer.principal_kind)
        .bind(issuer.jwks_ttl_secs)
        .bind(issuer.client_secret_enc.as_deref())
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Insert a trusted issuer for the current tenant, failing on conflict.
///
/// Unlike [`upsert_trusted_issuer`] this is a plain `INSERT`: a duplicate
/// `(data_tenant_id, issuer_url)` raises a unique-violation (`23505`) so the
/// admin CRUD path can map it to a `409` conflict rather than silently
/// overwriting an existing issuer. `data_tenant_id` is bound from the
/// [`TenantConn`]; the write targets the bound tenant only.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the insert (unique violation on a
/// duplicate issuer, or any other database error).
pub async fn insert_trusted_issuer(
    conn: &mut TenantConn<'_>,
    issuer: &TrustedIssuerWrite,
) -> Result<(), sqlx::Error> {
    sqlx::query(INSERT_TRUSTED_ISSUER_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(&issuer.issuer_url)
        .bind(&issuer.jwks_uri)
        .bind(&issuer.expected_audience)
        .bind(&issuer.client_id)
        .bind(&issuer.client_auth)
        .bind(&issuer.claim_mapping)
        .bind(&issuer.group_role_map)
        .bind(&issuer.default_roles)
        .bind(&issuer.principal_kind)
        .bind(issuer.jwks_ttl_secs)
        .bind(issuer.client_secret_enc.as_deref())
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Fetch one trusted issuer row by URL for the current tenant.
///
/// RLS on `TenantConn` scopes the lookup to the bound tenant. Returns `None`
/// when no issuer with that URL exists for the tenant. `client_secret_enc` is
/// returned byte-for-byte; callers must not trim or text-decode it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn trusted_issuer_by_url(
    conn: &mut TenantConn<'_>,
    issuer_url: &str,
) -> Result<Option<TrustedIssuerRow>, sqlx::Error> {
    sqlx::query_as::<_, TrustedIssuerRow>(TRUSTED_ISSUER_BY_URL_SQL)
        .bind(issuer_url)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Replace a trusted issuer's sealed client secret with `sealed` if it still
/// holds exactly `observed`; both encryption renewal and secret replacement
/// store through this swap.
///
/// Returns `None` when the issuer was deleted or reconfigured since
/// `observed` was read, so neither action restores a deletion or overwrites
/// a newer secret. Workload bindings reference the unchanged issuer row and
/// are untouched. RLS on `TenantConn` scopes the update to the bound tenant.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn swap_trusted_issuer_secret(
    conn: &mut TenantConn<'_>,
    issuer_url: &str,
    observed: &[u8],
    sealed: &[u8],
) -> Result<Option<TrustedIssuerRow>, sqlx::Error> {
    sqlx::query_as::<_, TrustedIssuerRow>(SWAP_TRUSTED_ISSUER_SECRET_SQL)
        .bind(issuer_url)
        .bind(observed)
        .bind(sealed)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Delete a trusted issuer by URL for the current tenant.
///
/// Returns the number of rows removed: `0` means no such issuer existed for the
/// tenant (the admin path maps this to `404`). A delete blocked by a live
/// workload binding raises a foreign-key violation (`23503`, `ON DELETE
/// RESTRICT` from migration 02), which the admin path maps to `409`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the delete (including the FK
/// restrict when bindings still reference the issuer).
pub async fn delete_trusted_issuer(
    conn: &mut TenantConn<'_>,
    issuer_url: &str,
) -> Result<u64, sqlx::Error> {
    sqlx::query(DELETE_TRUSTED_ISSUER_SQL)
        .bind(issuer_url)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected())
}

/// Report whether a trusted issuer row exists for the current tenant.
///
/// Used by the boot seeder to keep an unreachable IdP non-fatal on restart when
/// the issuer was already seeded.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn trusted_issuer_exists(
    conn: &mut TenantConn<'_>,
    issuer_url: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(TRUSTED_ISSUER_EXISTS_SQL)
        .bind(issuer_url)
        .fetch_one(&mut **conn.transaction())
        .await
}

#[cfg(test)]
mod tests {
    use super::{
        DELETE_TRUSTED_ISSUER_SQL, INSERT_TRUSTED_ISSUER_SQL, TRUSTED_ISSUER_BY_URL_SQL,
        TRUSTED_ISSUER_EXISTS_SQL, TRUSTED_ISSUERS_FOR_TENANT_SQL, UPSERT_TRUSTED_ISSUER_SQL,
    };

    #[test]
    fn plain_insert_has_no_on_conflict_clause() {
        // A duplicate must raise 23505, not silently upsert.
        assert!(INSERT_TRUSTED_ISSUER_SQL.contains("INSERT INTO wyrd.auth_trusted_issuers"));
        assert!(!INSERT_TRUSTED_ISSUER_SQL.contains("ON CONFLICT"));
    }

    #[test]
    fn delete_and_get_are_scoped_by_issuer_url_only() {
        // RLS supplies the tenant predicate; the statement keys on issuer_url.
        assert!(DELETE_TRUSTED_ISSUER_SQL.contains("DELETE FROM wyrd.auth_trusted_issuers"));
        assert!(DELETE_TRUSTED_ISSUER_SQL.contains("issuer_url = $1"));
        assert!(!DELETE_TRUSTED_ISSUER_SQL.contains("data_tenant_id ="));
        assert!(TRUSTED_ISSUER_BY_URL_SQL.contains("client_secret_enc"));
        assert!(TRUSTED_ISSUER_BY_URL_SQL.contains("issuer_url = $1"));
    }

    #[test]
    fn upsert_targets_composite_key_and_overwrites_columns() {
        assert!(UPSERT_TRUSTED_ISSUER_SQL.contains("INSERT INTO wyrd.auth_trusted_issuers"));
        assert!(UPSERT_TRUSTED_ISSUER_SQL.contains("ON CONFLICT (data_tenant_id, issuer_url)"));
        assert!(
            UPSERT_TRUSTED_ISSUER_SQL.contains("client_secret_enc = EXCLUDED.client_secret_enc")
        );
        assert!(UPSERT_TRUSTED_ISSUER_SQL.contains("claim_mapping = EXCLUDED.claim_mapping"));
        assert!(UPSERT_TRUSTED_ISSUER_SQL.contains("updated_at = now()"));
    }

    #[test]
    fn exists_is_scoped_to_current_tenant() {
        assert!(TRUSTED_ISSUER_EXISTS_SQL.contains("data_tenant_id = wyrd.current_tenant()"));
        assert!(TRUSTED_ISSUER_EXISTS_SQL.contains("issuer_url = $1"));
    }

    #[test]
    fn trusted_issuers_for_tenant_selects_all_columns() {
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("client_secret_enc"));
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("claim_mapping"));
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("group_role_map"));
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("default_roles"));
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("principal_kind"));
        assert!(TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("jwks_ttl_secs"));
        // No per-query tenant predicate — RLS handles isolation.
        assert!(!TRUSTED_ISSUERS_FOR_TENANT_SQL.contains("data_tenant_id ="));
    }
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::TRUSTED_ISSUER_PAGE_SQL;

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

    /// Under the tenant policy, with 20,000 analyzed issuers of another
    /// tenant and 300 of this one, every issuer read (first, continued,
    /// secret-only, bounded or not) reads only this tenant's issuers on the
    /// tenant/issuer primary key with no sequential scan, and a bounded page
    /// reads them in issuer order with no sort.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans the issuers or sorts a bounded page.
    #[tokio::test]
    async fn issuer_pages_read_the_tenant_issuers_in_key_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let neighbor = fixture
            .seed_additional_tenant("issuer-plan-neighbor")
            .await
            .expect("neighbor tenant");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        for (tenant, count) in [
            (neighbor.as_uuid(), 20_000),
            (fixture.data_tenant_id().as_uuid(), 300),
        ] {
            sqlx::query(
                "INSERT INTO wyrd.auth_trusted_issuers
                     (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
                      client_auth, claim_mapping, group_role_map, default_roles,
                      principal_kind, jwks_ttl_secs, client_secret_enc)
                 SELECT $1, format('https://idp-%s.plan.test', g), 'https://jwks.plan.test',
                        'wyrd-api', 'wyrd', CASE WHEN g % 2 = 0 THEN 'SecretPost' ELSE 'PrivateKeyJwt' END,
                        '{\"subject\":\"sub\"}', '{}', '[]', 'Workload', 3600,
                        CASE WHEN g % 2 = 0 THEN '\\x07'::bytea END
                   FROM generate_series(1, $2) AS g",
            )
            .bind(tenant)
            .bind(count)
            .execute(&mut *seed)
            .await
            .expect("issuers seed");
        }
        sqlx::query("ANALYZE wyrd.auth_trusted_issuers")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        for (after, secret_only, limit) in [
            (None, false, Some(101_i64)),
            (Some("https://idp-150.plan.test"), true, Some(101)),
            (None, false, None),
        ] {
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {TRUSTED_ISSUER_PAGE_SQL}"
            )))
            .bind(after)
            .bind(secret_only)
            .bind(limit)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("issuer page explains");
            let (types, scans) = shape(&plan);
            assert!(scans.is_empty(), "{plan}");
            if limit.is_some() {
                assert!(!types.contains(&Value::from("Sort")), "{plan}");
            }
        }
    }
}
