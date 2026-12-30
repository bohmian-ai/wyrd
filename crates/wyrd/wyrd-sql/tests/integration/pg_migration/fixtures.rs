//! Rows the migration cases seed and remove, and the catalog shapes they assert.

use sqlx::PgPool;
use sqlx::types::Uuid;
use wyrd_spec::DataTenantId;

/// Insert a secret-bearing `SecretBasic` Workload issuer through the
/// migrator pool, so read-path tests can assert byte-exact ciphertext.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_secret_issuer(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    issuer_url: &str,
    client_secret_enc: &[u8],
) {
    sqlx::query(
        "INSERT INTO wyrd.auth_trusted_issuers
         (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
          client_auth, claim_mapping, group_role_map, default_roles,
          principal_kind, jwks_ttl_secs, client_secret_enc)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(issuer_url)
    .bind(format!("{issuer_url}/.well-known/jwks.json"))
    .bind("audience-test")
    .bind("client-id-test")
    .bind("SecretBasic")
    .bind(serde_json::json!({"subject": "sub", "email": "email", "groups": "groups"}))
    .bind(serde_json::json!({"admins": ["admin-role"], "viewers": ["viewer-role"]}))
    .bind(serde_json::json!(["default-role"]))
    .bind("Workload")
    .bind(300_i64)
    .bind(client_secret_enc)
    .execute(pool)
    .await
    .expect("secret-bearing issuer inserts");
}

/// Insert one Workload issuer without a stored secret.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_trusted_issuer(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    issuer_url: &str,
) {
    insert_trusted_issuer_result(pool, data_tenant_id, issuer_url)
        .await
        .expect("trusted issuer inserts");
}

/// Insert one Workload issuer without a stored secret, returning what the
/// database answered so a case can assert a refusal.
///
/// # Errors
/// Returns the insert's failure unchanged.
pub(super) async fn insert_trusted_issuer_result(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    issuer_url: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO wyrd.auth_trusted_issuers
         (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
          client_auth, claim_mapping, group_role_map, default_roles,
          principal_kind, jwks_ttl_secs)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(issuer_url)
    .bind(format!("{issuer_url}/.well-known/jwks.json"))
    .bind("wyrd-test-audience")
    .bind("wyrd-test-client")
    .bind("PrivateKeyJwt")
    .bind(serde_json::json!({"subject": "sub"}))
    .bind(serde_json::json!({}))
    .bind(serde_json::json!([]))
    .bind("Workload")
    .bind(3600_i64)
    .execute(pool)
    .await
}

/// Insert one workload binding of `subject` to a fresh Service account;
/// return the account id.
///
/// # Panics
/// Panics when either insert fails.
pub(super) async fn insert_workload_binding(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    issuer_url: &str,
    subject: &str,
) -> Uuid {
    let account = insert_service_account(pool, data_tenant_id).await;
    sqlx::query(
        "INSERT INTO wyrd.auth_workload_bindings
         (data_tenant_id, issuer_url, subject, principal_id)
     VALUES ($1, $2, $3, $4)",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(issuer_url)
    .bind(subject)
    .bind(account)
    .execute(pool)
    .await
    .expect("workload binding inserts");
    account
}

/// Insert one unrestricted Service account; return its id.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_service_account(pool: &PgPool, data_tenant_id: DataTenantId) -> Uuid {
    let account = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO wyrd.auth_service_accounts
         (id, data_tenant_id, principal_kind, name, status, sub_principal_id, act_principal_id)
     VALUES ($1, $2, 'service', $3, 'active', $1, $1)",
    )
    .bind(account)
    .bind(data_tenant_id.as_uuid())
    .bind(format!("runtime-{account}"))
    .execute(pool)
    .await
    .expect("account inserts");
    account
}

/// Insert one workload binding as the pre-stable-account schema stored it.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_legacy_workload_binding(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    issuer_url: &str,
    subject: &str,
) {
    sqlx::query(
        "INSERT INTO wyrd.auth_workload_bindings
         (data_tenant_id, issuer_url, subject, card_ref)
     VALUES ($1, $2, $3, $4)",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(issuer_url)
    .bind(subject)
    .bind(serde_json::json!({ "kind": "Service", "name": "svc", "version": "1.0.0" }))
    .execute(pool)
    .await
    .expect("legacy workload binding inserts");
}

/// Assert whether the relation `name` exists.
///
/// # Panics
/// Panics when the lookup fails or the relation's existence is not `expected`.
pub(super) async fn assert_regclass_exists(pool: &PgPool, name: &str, expected: bool) {
    let row: (bool,) = sqlx::query_as("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("to_regclass query succeeds");

    assert_eq!(row.0, expected, "unexpected existence for {name}");
}

/// Assert that `wyrd.current_tenant()` never runs in a parallel worker.
///
/// # Panics
/// Panics when the lookup fails or the function is not parallel restricted.
pub(super) async fn assert_current_tenant_parallel_restricted(pool: &PgPool) {
    let row: (bool,) = sqlx::query_as(
        "SELECT p.proparallel = 'r'
     FROM pg_proc p
     JOIN pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname = 'wyrd'
       AND p.proname = 'current_tenant'",
    )
    .fetch_one(pool)
    .await
    .expect("current_tenant function metadata query succeeds");

    assert!(
        row.0,
        "wyrd.current_tenant() must be PARALLEL RESTRICTED — it reads a transaction-local GUC \
     that parallel workers do not inherit"
    );
}

/// Assert that the tenant resolver runs as its definer, is volatile and pins its
/// search path.
///
/// # Panics
/// Panics when the lookup fails or the resolver has another shape.
pub(super) async fn assert_platform_resolver_shape(pool: &PgPool) {
    let row: (bool, bool, bool) = sqlx::query_as(
        "SELECT
         p.prosecdef,
         p.provolatile = 'v',
         COALESCE(p.proconfig, ARRAY[]::text[]) @> ARRAY['search_path=pg_catalog, platform']
     FROM pg_proc p
     JOIN pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname = 'platform'
       AND p.proname = 'resolve_tenant_by_slug'
       AND pg_get_function_arguments(p.oid) = 'p_slug text'",
    )
    .fetch_one(pool)
    .await
    .expect("platform resolver metadata query succeeds");

    assert!(
        row.0,
        "platform.resolve_tenant_by_slug must be SECURITY DEFINER"
    );
    assert!(
        row.1,
        "platform.resolve_tenant_by_slug must be VOLATILE: it raises the operator flag"
    );
    assert!(
        row.2,
        "platform.resolve_tenant_by_slug must pin search_path to pg_catalog, platform"
    );
}

/// Asserts that the `wyrd` tables whose names match the SQL `like` pattern
/// are exactly `expected_tables`, each enabling and forcing row-level
/// security under the canonical `tenant_isolation` policy.
///
/// # Panics
///
/// Panics when the catalog query fails, the matching tables differ, or a
/// table lacks forced RLS or the policy.
pub(super) async fn assert_rls_metadata(pool: &PgPool, like: &str, expected_tables: &[&str]) {
    let rows: Vec<(String, bool, bool, bool)> = sqlx::query_as(
        "SELECT
         c.relname,
         c.relrowsecurity,
         c.relforcerowsecurity,
         EXISTS (
             SELECT 1
             FROM pg_policies p
             WHERE p.schemaname = 'wyrd'
               AND p.tablename = c.relname
               AND p.policyname = 'tenant_isolation'
               AND p.qual = '(data_tenant_id = wyrd.current_tenant())'
               AND p.with_check = '(data_tenant_id = wyrd.current_tenant())'
         )
     FROM pg_class c
     JOIN pg_namespace n ON n.oid = c.relnamespace
     WHERE n.nspname = 'wyrd'
       AND c.relkind = 'r'
       AND c.relname LIKE $1
     ORDER BY c.relname",
    )
    .bind(like)
    .fetch_all(pool)
    .await
    .expect("RLS metadata query succeeds");

    assert_eq!(
        rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
        expected_tables
    );

    for (table, rls_enabled, rls_forced, policy_exists) in rows {
        assert!(rls_enabled, "{table} must enable row-level security");
        assert!(rls_forced, "{table} must force row-level security");
        assert!(
            policy_exists,
            "{table} must have the tenant_isolation RLS policy"
        );
    }
}

/// Insert one active tenant.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_tenant(pool: &PgPool, data_tenant_id: DataTenantId, slug: &str) {
    sqlx::query(
        "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
     VALUES ($1, $2, $3, 'active')",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(slug)
    .bind(slug)
    .execute(pool)
    .await
    .expect("tenant inserts");
}

/// Insert one active password user whose email carries `email_tag`.
///
/// # Panics
/// Panics when the insert fails.
pub(super) async fn insert_auth_user(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    id: Uuid,
    email_tag: &str,
) {
    sqlx::query(
        "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
     VALUES ($1, $2, $3, 'password', 'active')",
    )
    .bind(id)
    .bind(data_tenant_id.as_uuid())
    .bind(format!("{}-{email_tag}@example.com", id.simple()))
    .execute(pool)
    .await
    .expect("auth user inserts");
}

/// Insert one refresh token of the user `principal_id` that expires in a day.
///
/// # Errors
/// Returns the insert's failure unchanged, such as a repeated hash.
pub(super) async fn insert_refresh_token(
    pool: &PgPool,
    data_tenant_id: DataTenantId,
    id: Uuid,
    principal_id: Uuid,
    token_hash: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO wyrd.auth_refresh_tokens
         (id, data_tenant_id, principal_kind, principal_id, token_hash, expires_at)
     VALUES ($1, $2, 'user', $3, $4, now() + interval '1 day')",
    )
    .bind(id)
    .bind(data_tenant_id.as_uuid())
    .bind(principal_id)
    .bind(token_hash)
    .execute(pool)
    .await
}

/// Delete both tenants with their users and refresh tokens.
///
/// # Errors
/// Returns the first failed delete.
pub(super) async fn cleanup_refresh_token_test_rows(
    pool: &PgPool,
    tenant_a: DataTenantId,
    tenant_b: DataTenantId,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM wyrd.auth_refresh_tokens WHERE data_tenant_id IN ($1, $2)")
        .bind(tenant_a.as_uuid())
        .bind(tenant_b.as_uuid())
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM wyrd.auth_users WHERE data_tenant_id IN ($1, $2)")
        .bind(tenant_a.as_uuid())
        .bind(tenant_b.as_uuid())
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM wyrd.auth_authorization_revisions WHERE data_tenant_id IN ($1, $2)")
        .bind(tenant_a.as_uuid())
        .bind(tenant_b.as_uuid())
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id IN ($1, $2)")
        .bind(tenant_a.as_uuid())
        .bind(tenant_b.as_uuid())
        .execute(pool)
        .await?;

    Ok(())
}

/// Delete `tenants` with their users and identities.
///
/// # Errors
/// Returns the first failed delete.
pub(super) async fn cleanup_auth_test_rows(
    pool: &PgPool,
    tenants: &[DataTenantId],
) -> Result<(), sqlx::Error> {
    let tenant_ids = tenants
        .iter()
        .map(wyrd_spec::DataTenantId::as_uuid)
        .collect::<Vec<_>>();

    sqlx::query("DELETE FROM wyrd.auth_user_identities WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM wyrd.auth_users WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM wyrd.auth_authorization_revisions WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;

    Ok(())
}

/// Delete `tenants` with their uploads and idempotency keys.
///
/// # Errors
/// Returns the first failed delete.
pub(super) async fn cleanup_storage_test_rows(
    pool: &PgPool,
    tenants: &[DataTenantId],
) -> Result<(), sqlx::Error> {
    let tenant_ids = tenants
        .iter()
        .map(wyrd_spec::DataTenantId::as_uuid)
        .collect::<Vec<_>>();

    sqlx::query("DELETE FROM wyrd.storage_idempotency_keys WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM wyrd.storage_multipart_uploads WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = ANY($1)")
        .bind(&tenant_ids)
        .execute(pool)
        .await?;

    Ok(())
}
