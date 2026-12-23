//! Query slots for the tenant gateway administration and Batches tables.
//!
//! All functions take `&mut TenantConn<'_>`; FORCE RLS is the tenant boundary,
//! so statements carry no tenant-only predicate. Writes bind `data_tenant_id`
//! from the [`TenantConn`], and correlated subqueries keep the relational
//! tenant equality their composite keys require.
//! Referential rules (credential references, pricing history) live in the
//! migration's composite foreign keys, so callers map `23503` to a conflict.
// raw-query grep allowlist: gateway tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Error;
use uuid::Uuid;

use crate::TenantConn;
use crate::row_types::gateway::{
    GatewayBatchFileRow, GatewayBatchRow, GatewayCredentialRow, GatewayCredentialUseRow,
    GatewayDeploymentModelsRow, GatewayDeploymentStateRow, GatewayGovernanceLockRow,
    GatewayModelKeyRow, GatewayModelPriceRow, GatewayPolicyRow, GatewayPriceVersionRow,
    GatewayPricingRow, GatewaySnapshotRow,
};

/// Creates an active credential or replaces the provider and source of an active
/// one, stamping `rotated_at`. Returns no row for a revoked name so the caller
/// reports a conflict; a provider change that would orphan a deployment fails
/// the composite foreign key with `23503`.
const UPSERT_CREDENTIAL_SQL: &str = r"
    INSERT INTO wyrd.gateway_provider_credentials AS c (
        data_tenant_id, name, provider, source, secret_ciphertext, state
    ) VALUES ($1, $2, $3, $4, $5, 'active')
    ON CONFLICT (data_tenant_id, name) DO UPDATE SET
        provider = EXCLUDED.provider,
        source = EXCLUDED.source,
        secret_ciphertext = EXCLUDED.secret_ciphertext,
        updated_at = now(),
        rotated_at = now()
     WHERE c.state = 'active'
    RETURNING name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
";

/// Reads one credential row by name within the tenant RLS scope.
const CREDENTIAL_SQL: &str = r"
    SELECT name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
      FROM wyrd.gateway_provider_credentials
     WHERE name = $1
";

/// Reads one credential row under a `FOR SHARE` lock held until commit, so a
/// concurrent revoke or delete serializes behind the deployment write that
/// references it.
const CREDENTIAL_FOR_SHARE_SQL: &str = r"
    SELECT name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
      FROM wyrd.gateway_provider_credentials
     WHERE name = $1
       FOR SHARE
";

/// Lists the tenant's credential rows ordered by name.
const CREDENTIALS_SQL: &str = r"
    SELECT name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
      FROM wyrd.gateway_provider_credentials
     ORDER BY name
";

/// Terminally revokes a credential; repeating keeps the first `revoked_at` and
/// leaves `updated_at` unchanged.
const REVOKE_CREDENTIAL_SQL: &str = r"
    UPDATE wyrd.gateway_provider_credentials
       SET state = 'revoked',
           revoked_at = COALESCE(revoked_at, now()),
           updated_at = CASE WHEN state = 'active' THEN now() ELSE updated_at END
     WHERE name = $1
    RETURNING name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
";

/// Reads one credential's provider, state, and sealed managed secret.
const CREDENTIAL_SECRET_SQL: &str = r"
    SELECT provider, state, secret_ciphertext
      FROM wyrd.gateway_provider_credentials
     WHERE name = $1
";

/// Swaps an active credential's sealed managed secret for its renewal only
/// while the row still holds the envelope the renewal opened.
const RENEW_CREDENTIAL_SQL: &str = r"
    UPDATE wyrd.gateway_provider_credentials
       SET secret_ciphertext = $3,
           updated_at = now()
     WHERE name = $1
       AND state = 'active'
       AND secret_ciphertext = $2
    RETURNING name, provider, source, state, created_at, updated_at, rotated_at, revoked_at
";

/// Deletes one credential; a referencing deployment fails the composite foreign
/// key with `23503`.
const DELETE_CREDENTIAL_SQL: &str = r"
    DELETE FROM wyrd.gateway_provider_credentials
     WHERE name = $1
";

/// Creates or replaces one deployment document together with the
/// credential-reference columns the foreign key checks.
const UPSERT_DEPLOYMENT_SQL: &str = r"
    INSERT INTO wyrd.gateway_provider_deployments (
        data_tenant_id, name, credential_name, credential_provider, deployment
    ) VALUES ($1, $2, $3, $4, $5)
    ON CONFLICT (data_tenant_id, name) DO UPDATE SET
        credential_name = EXCLUDED.credential_name,
        credential_provider = EXCLUDED.credential_provider,
        deployment = EXCLUDED.deployment,
        updated_at = now()
";

/// Reads one deployment document by name.
const DEPLOYMENT_SQL: &str = r"
    SELECT deployment
      FROM wyrd.gateway_provider_deployments
     WHERE name = $1
";

/// Lists the tenant's deployment documents ordered by name.
const DEPLOYMENTS_SQL: &str = r"
    SELECT deployment
      FROM wyrd.gateway_provider_deployments
     ORDER BY name
";

/// Deletes one deployment; an absent name deletes nothing.
const DELETE_DEPLOYMENT_SQL: &str = r"
    DELETE FROM wyrd.gateway_provider_deployments
     WHERE name = $1
";

/// Creates the tenant's single policy row when absent so it can be locked.
const ENSURE_POLICY_ROW_SQL: &str = r"
    INSERT INTO wyrd.gateway_policies (data_tenant_id)
    VALUES ($1)
    ON CONFLICT (data_tenant_id) DO NOTHING
";

/// Reads the tenant's policy documents under a `FOR UPDATE` row lock that
/// serializes concurrent policy replacements until commit.
const LOCK_POLICY_SQL: &str = r"
    SELECT fallback, governance, capture
      FROM wyrd.gateway_policies
       FOR UPDATE
";

/// Reads the tenant's fallback, governance, and capture documents without a lock.
const POLICY_SQL: &str = r"
    SELECT fallback, governance, capture
      FROM wyrd.gateway_policies
";

/// Overwrites all three policy documents on the tenant's locked policy row.
const UPDATE_POLICY_SQL: &str = r"
    UPDATE wyrd.gateway_policies
       SET fallback = $1,
           governance = $2,
           capture = $3,
           updated_at = now()
";

/// Lists every retained pricing version with its authoritative `active` flag,
/// which the stored entry does not carry.
const PRICING_SQL: &str = r"
    SELECT active, entry || jsonb_build_object('active', active) AS entry
      FROM wyrd.gateway_model_pricing
     ORDER BY deployment, model, effective_at
";

/// Inserts a new pricing version. Versions are insert-only: an existing
/// `(deployment, model, version)` is a unique violation, never overwritten.
const INSERT_PRICING_SQL: &str = r"
    INSERT INTO wyrd.gateway_model_pricing (
        data_tenant_id, deployment, model, version, effective_at, active, entry
    ) VALUES ($1, $2, $3, $4, $5, $6, $7)
";

/// Inserts new pricing versions and sets only `active` on existing ones from
/// parallel arrays in one statement. A stored version's `entry` and
/// `effective_at` are never rewritten; callers refuse changed content first
/// and send only new versions or eligibility changes.
const UPSERT_PRICING_SET_SQL: &str = r"
    INSERT INTO wyrd.gateway_model_pricing (
        data_tenant_id, deployment, model, version, effective_at, active, entry
    )
    SELECT $1, r.deployment, r.model, r.version, r.effective_at, r.active, r.entry
      FROM unnest($2::text[], $3::text[], $4::text[], $5::timestamptz[], $6::bool[], $7::jsonb[])
           AS r(deployment, model, version, effective_at, active, entry)
    ON CONFLICT (data_tenant_id, deployment, model, version) DO UPDATE SET
        active = EXCLUDED.active
";

/// Retires every active version of one model; the partial active index
/// finds them.
const RETIRE_PRICING_SQL: &str = r"
    UPDATE wyrd.gateway_model_pricing
       SET active = false
     WHERE deployment = $1
       AND model = $2
       AND active
";

/// Currency of any one active version; active versions share one currency,
/// and the partial active index answers without walking history.
macro_rules! active_currency_sql {
    () => {
        "(SELECT p.entry->>'currency' FROM wyrd.gateway_model_pricing p WHERE p.active LIMIT 1)"
    };
}

/// Locks the policy row and reads what a governance section write checks:
/// the active currency, the named model's versions labelled `$3` or
/// `$3-<n>`, and whether it has a version effective at `$4`. Model facts
/// are by the primary and unique keys of that one model.
const LOCK_GOVERNANCE_SQL: &str = concat!(
    r"
    SELECT g.fallback, g.governance, g.capture,
           ",
    active_currency_sql!(),
    r" AS currency,
           ARRAY(SELECT p.version FROM wyrd.gateway_model_pricing p
                  WHERE p.deployment = $1::text AND p.model = $2::text
                    AND (p.version = $3::text OR p.version LIKE $3 || '-%')) AS taken,
           EXISTS (SELECT 1 FROM wyrd.gateway_model_pricing p
                    WHERE p.deployment = $1 AND p.model = $2
                      AND p.effective_at = $4::timestamptz) AS clash
      FROM wyrd.gateway_policies g
       FOR UPDATE OF g
"
);

/// One keyset page of deployment names.
const DEPLOYMENT_NAMES_SQL: &str = r"
    SELECT name
      FROM wyrd.gateway_provider_deployments
     WHERE name > COALESCE($1, '')
     ORDER BY name
     LIMIT $2
";

/// One keyset page of deployments with the state of the credential each
/// names, by the composite credential key; never the credential's secret.
const DEPLOYMENT_STATES_SQL: &str = r"
    SELECT d.name, d.deployment, c.state AS credential_state
      FROM wyrd.gateway_provider_deployments d
      LEFT JOIN wyrd.gateway_provider_credentials c
        ON c.data_tenant_id = d.data_tenant_id
       AND c.name = d.credential_name
       AND c.provider = d.credential_provider
     WHERE d.name > COALESCE($1, '')
     ORDER BY d.name
     LIMIT $2
";

/// Currency of any one active pricing version; active versions share one
/// currency, and the partial active index answers without walking history.
const ACTIVE_CURRENCY_SQL: &str = concat!("SELECT ", active_currency_sql!(), " AS currency");

/// One keyset page of deployment names with their listed models.
const DEPLOYMENT_MODELS_SQL: &str = r"
    SELECT name, deployment->'models' AS models
      FROM wyrd.gateway_provider_deployments
     WHERE name > COALESCE($1, '')
     ORDER BY name
     LIMIT $2
";

/// One keyset page of the models the tenant prices or a deployment lists,
/// after `($1, $2)`, `$3` long.
///
/// Each side is bounded by the page, not by retained rows: deployments are
/// read by name, and `priced` seeks the primary key once per distinct
/// `(deployment, model)`, jumping over each model's versions, so a model's
/// retained history costs one index descent however long it is.
const MODEL_KEYS_SQL: &str = r"
    WITH RECURSIVE priced(deployment, model, n) AS (
        (SELECT p.deployment, p.model, 1
           FROM wyrd.gateway_model_pricing p
          WHERE (p.deployment, p.model) > (COALESCE($1, ''), COALESCE($2, ''))
          ORDER BY p.deployment, p.model
          LIMIT 1)
        UNION ALL
        SELECT next.deployment, next.model, priced.n + 1
          FROM priced
         CROSS JOIN LATERAL (
              SELECT p.deployment, p.model
                FROM wyrd.gateway_model_pricing p
               WHERE (p.deployment, p.model) > (priced.deployment, priced.model)
               ORDER BY p.deployment, p.model
               LIMIT 1) next
         WHERE priced.n < $3
    ), listed AS (
        (SELECT d.name AS deployment, m.model
           FROM wyrd.gateway_provider_deployments d
          CROSS JOIN LATERAL jsonb_array_elements_text(
                COALESCE(d.deployment->'models', '[]'::jsonb)) AS m(model)
          WHERE d.name >= COALESCE($1, '')
            AND (d.name, m.model) > (COALESCE($1, ''), COALESCE($2, ''))
          ORDER BY d.name, m.model
          LIMIT $3)
        UNION
        SELECT deployment, model FROM priced
    )
    SELECT deployment, model
      FROM listed
     ORDER BY deployment, model
     LIMIT $3
";

/// For each requested `(deployment, model)` pair, its stored deployment, the
/// active tenant version in force at `$3`, and whether any tenant version is
/// active. Both per-model probes use the partial active index; no retained
/// history is read.
const MODEL_PRICES_SQL: &str = r#"
    SELECT w.deployment, w.model, d.deployment AS stored,
           (SELECT p.entry || '{"active": true}'::jsonb
              FROM wyrd.gateway_model_pricing p
             WHERE p.deployment = w.deployment AND p.model = w.model
               AND p.active AND p.effective_at <= $3
             ORDER BY p.effective_at DESC
             LIMIT 1) AS in_force,
           EXISTS (SELECT 1
                     FROM wyrd.gateway_model_pricing p
                    WHERE p.deployment = w.deployment AND p.model = w.model
                      AND p.active) AS overridden
      FROM unnest($1::text[], $2::text[]) AS w(deployment, model)
      LEFT JOIN wyrd.gateway_provider_deployments d ON d.name = w.deployment
     ORDER BY w.deployment, w.model
"#;

/// One model's versions effective before `$3`, newest first, `$4` long.
const PRICE_HISTORY_SQL: &str = r"
    SELECT entry || jsonb_build_object('active', active) AS entry, effective_at
      FROM wyrd.gateway_model_pricing
     WHERE deployment = $1 AND model = $2
       AND effective_at < COALESCE($3, 'infinity'::timestamptz)
     ORDER BY effective_at DESC
     LIMIT $4
";

/// One keyset page of redacted credentials, each with the deployments
/// naming it by the `(credential_name, credential_provider)` index.
const CREDENTIAL_INVENTORY_SQL: &str = r"
    SELECT c.name, c.provider, c.source, c.state, c.created_at, c.updated_at,
           c.rotated_at, c.revoked_at,
           ARRAY(SELECT d.name FROM wyrd.gateway_provider_deployments d
                  WHERE d.data_tenant_id = c.data_tenant_id
                    AND d.credential_name = c.name
                    AND d.credential_provider = c.provider
                  ORDER BY d.name) AS deployments
      FROM wyrd.gateway_provider_credentials c
     WHERE c.name > COALESCE($1, '')
       AND ($3::text IS NULL OR c.name = $3)
     ORDER BY c.name
     LIMIT $2
";

/// Reads deployments, credentials, policies, and pricing in one statement so
/// admission observes one consistent tenant configuration.
const SNAPSHOT_SQL: &str = r"
    SELECT
        COALESCE((
            SELECT jsonb_agg(d.deployment ORDER BY d.name)
              FROM wyrd.gateway_provider_deployments d
        ), '[]'::jsonb) AS deployments,
        COALESCE((
            SELECT jsonb_agg(jsonb_build_object(
                       'name', c.name,
                       'provider', c.provider,
                       'source', c.source,
                       'state', c.state,
                       -- encode() wraps base64 every 76 characters; the
                       -- reader decodes one unbroken string.
                       'secret_ciphertext',
                           replace(encode(c.secret_ciphertext, 'base64'), E'\n', '')
                   ) ORDER BY c.name)
              FROM wyrd.gateway_provider_credentials c
        ), '[]'::jsonb) AS credentials,
        COALESCE((
            SELECT jsonb_agg(
                       p.entry || jsonb_build_object('active', p.active)
                       ORDER BY p.deployment, p.model, p.effective_at
                   )
              FROM wyrd.gateway_model_pricing p
        ), '[]'::jsonb) AS pricing,
        (SELECT g.fallback FROM wyrd.gateway_policies g) AS fallback,
        (SELECT g.governance FROM wyrd.gateway_policies g) AS governance,
        (SELECT g.capture FROM wyrd.gateway_policies g) AS capture
";

/// Column values for one credential create-or-replace.
#[derive(Debug, Clone, Copy)]
pub struct GatewayCredentialWrite<'a> {
    /// Tenant-unique credential name.
    pub name: &'a str,
    /// Provider identity.
    pub provider: &'a str,
    /// Redacted source view JSON.
    pub source: &'a Value,
    /// Deployment sealing-keyring envelope of a managed secret, or `None` for
    /// an operator-owned source whose value Wyrd never holds. The server seals
    /// the value before this write, so the query layer stores opaque bytes and
    /// never sees plaintext or key material.
    pub secret: Option<&'a [u8]>,
}

/// Column values for one deployment create-or-replace.
#[derive(Debug, Clone, Copy)]
pub struct GatewayDeploymentWrite<'a> {
    /// Tenant-unique deployment name.
    pub name: &'a str,
    /// Referenced credential, if the deployment authenticates upstream.
    pub credential_name: Option<&'a str>,
    /// Provider identity of the referenced credential; present exactly when
    /// `credential_name` is.
    pub credential_provider: Option<&'a str>,
    /// Complete deployment JSON.
    pub deployment: &'a Value,
}

/// Column values for one new pricing version.
#[derive(Debug, Clone, Copy)]
pub struct GatewayPricingWrite<'a> {
    /// Deployment name of the priced address.
    pub deployment: &'a str,
    /// Model identifier of the priced address.
    pub model: &'a str,
    /// Immutable version label.
    pub version: &'a str,
    /// Admission time from which the entry applies.
    pub effective_at: DateTime<Utc>,
    /// Authoritative eligibility flag.
    pub active: bool,
    /// Immutable version content, without `active`.
    pub entry: &'a Value,
}

/// Creates an active credential or replaces an active one as a rotation.
///
/// One atomic `INSERT ... ON CONFLICT DO UPDATE ... WHERE state = 'active'`
/// makes repeats and concurrent writers resolve by commit order without a
/// duplicate. Returns `None` when the name exists and is revoked.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including an FK
/// violation when a provider change would orphan a referencing deployment.
pub async fn upsert_gateway_credential(
    conn: &mut TenantConn<'_>,
    write: GatewayCredentialWrite<'_>,
) -> Result<Option<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(UPSERT_CREDENTIAL_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(write.name)
        .bind(write.provider)
        .bind(write.source)
        .bind(write.secret)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads one credential by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_credential(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(CREDENTIAL_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads one credential by name and share-locks it until commit.
///
/// A deployment write holds this lock so a concurrent revoke or delete of the
/// referenced credential serializes behind it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_credential_for_share(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(CREDENTIAL_FOR_SHARE_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Lists the tenant's credentials ordered by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_credentials(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(CREDENTIALS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Terminally revokes a credential; repeating keeps the first revocation time.
///
/// Returns `None` when no credential has the name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn revoke_gateway_credential(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(REVOKE_CREDENTIAL_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads `(provider, state, secret_ciphertext)` of one credential, the
/// inputs an encryption renewal opens; `None` when no credential has the name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_credential_secret(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<(String, String, Option<Vec<u8>>)>, Error> {
    sqlx::query_as(CREDENTIAL_SECRET_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Replaces an active credential's sealed managed secret with `renewed`, its
/// encryption renewal, only while the row still holds `observed`.
///
/// Returns `None` when a replacement, revocation, or another renewal
/// committed first, so the caller reports a conflict and the winner stands.
/// `rotated_at` is unchanged: the provider key is the same.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn renew_gateway_credential(
    conn: &mut TenantConn<'_>,
    name: &str,
    observed: &[u8],
    renewed: &[u8],
) -> Result<Option<GatewayCredentialRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialRow>(RENEW_CREDENTIAL_SQL)
        .bind(name)
        .bind(observed)
        .bind(renewed)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Deletes a credential and returns the number of rows removed.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the delete, including an FK
/// violation while a deployment references the credential.
pub async fn delete_gateway_credential(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<u64, Error> {
    sqlx::query(DELETE_CREDENTIAL_SQL)
        .bind(name)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected())
}

/// Creates or replaces one deployment.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including an FK
/// violation when the credential reference does not match by name and provider.
pub async fn upsert_gateway_deployment(
    conn: &mut TenantConn<'_>,
    write: GatewayDeploymentWrite<'_>,
) -> Result<(), Error> {
    sqlx::query(UPSERT_DEPLOYMENT_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(write.name)
        .bind(write.credential_name)
        .bind(write.credential_provider)
        .bind(write.deployment)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Reads one deployment document by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_deployment(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<Value>, Error> {
    sqlx::query_scalar::<_, Value>(DEPLOYMENT_SQL)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Lists the tenant's deployment documents ordered by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_deployments(conn: &mut TenantConn<'_>) -> Result<Vec<Value>, Error> {
    sqlx::query_scalar::<_, Value>(DEPLOYMENTS_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Deletes a deployment and returns the number of rows removed.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the delete.
pub async fn delete_gateway_deployment(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<u64, Error> {
    sqlx::query(DELETE_DEPLOYMENT_SQL)
        .bind(name)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected())
}

/// Ensures the tenant policy row exists and locks it until commit.
///
/// Every policy write takes this lock first, so fallback, governance (with its
/// pricing rows), and capture replacements serialize per tenant and the last
/// committed writer wins.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects either statement.
pub async fn lock_gateway_policies(conn: &mut TenantConn<'_>) -> Result<GatewayPolicyRow, Error> {
    sqlx::query(ENSURE_POLICY_ROW_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
    sqlx::query_as::<_, GatewayPolicyRow>(LOCK_POLICY_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Reads the tenant policy documents; a missing row is all defaults.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_policies(conn: &mut TenantConn<'_>) -> Result<GatewayPolicyRow, Error> {
    sqlx::query_as::<_, GatewayPolicyRow>(POLICY_SQL)
        .fetch_optional(&mut **conn.transaction())
        .await
        .map(Option::unwrap_or_default)
}

/// Writes all three policy documents on the locked tenant row.
///
/// Call only after [`lock_gateway_policies`] in the same transaction.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn update_gateway_policies(
    conn: &mut TenantConn<'_>,
    policies: &GatewayPolicyRow,
) -> Result<(), Error> {
    sqlx::query(UPDATE_POLICY_SQL)
        .bind(&policies.fallback)
        .bind(&policies.governance)
        .bind(&policies.capture)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Lists every retained pricing entry.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_pricing(conn: &mut TenantConn<'_>) -> Result<Vec<GatewayPricingRow>, Error> {
    sqlx::query_as::<_, GatewayPricingRow>(PRICING_SQL)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Inserts one new pricing version; an existing version is never changed.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write, including a unique
/// violation when the version already exists.
pub async fn insert_gateway_pricing(
    conn: &mut TenantConn<'_>,
    write: GatewayPricingWrite<'_>,
) -> Result<(), Error> {
    sqlx::query(INSERT_PRICING_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(write.deployment)
        .bind(write.model)
        .bind(write.version)
        .bind(write.effective_at)
        .bind(write.active)
        .bind(write.entry)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Reads every gateway configuration table in one SQL statement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_snapshot(conn: &mut TenantConn<'_>) -> Result<GatewaySnapshotRow, Error> {
    sqlx::query_as::<_, GatewaySnapshotRow>(SNAPSHOT_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// One pricing version to insert or update in a set write.
#[derive(Debug, Clone)]
pub struct GatewayPricingSetRow {
    /// Deployment name of the priced address.
    pub deployment: String,
    /// Model identifier of the priced address.
    pub model: String,
    /// Immutable version label.
    pub version: String,
    /// Admission time from which the entry applies.
    pub effective_at: DateTime<Utc>,
    /// Authoritative eligibility flag.
    pub active: bool,
    /// Immutable version content, without `active`; ignored for an existing version.
    pub entry: Value,
}

/// Inserts new versions and sets eligibility of existing ones in one
/// statement; an empty set issues none.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn upsert_gateway_pricing_set(
    conn: &mut TenantConn<'_>,
    rows: Vec<GatewayPricingSetRow>,
) -> Result<(), Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut deployments = Vec::with_capacity(rows.len());
    let mut models = Vec::with_capacity(rows.len());
    let mut versions = Vec::with_capacity(rows.len());
    let mut effective = Vec::with_capacity(rows.len());
    let mut active = Vec::with_capacity(rows.len());
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        deployments.push(row.deployment);
        models.push(row.model);
        versions.push(row.version);
        effective.push(row.effective_at);
        active.push(row.active);
        entries.push(row.entry);
    }
    sqlx::query(UPSERT_PRICING_SET_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(deployments)
        .bind(models)
        .bind(versions)
        .bind(effective)
        .bind(active)
        .bind(entries)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Retires every active version of one model and returns how many.
///
/// Call only after [`lock_gateway_governance`] in the same transaction.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update.
pub async fn retire_gateway_pricing(
    conn: &mut TenantConn<'_>,
    deployment: &str,
    model: &str,
) -> Result<u64, Error> {
    sqlx::query(RETIRE_PRICING_SQL)
        .bind(deployment)
        .bind(model)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected())
}

/// What a price write probes on the locked policy row: model
/// `deployment`/`model`, its base version label, and the effective time.
#[derive(Debug, Clone, Copy)]
pub struct GatewayPriceProbe<'a> {
    /// Deployment name of the priced address.
    pub deployment: &'a str,
    /// Model identifier of the priced address.
    pub model: &'a str,
    /// Base version label; `base` and `base-<n>` are reported taken.
    pub base: &'a str,
    /// Effective time reported as a clash when a version has it.
    pub effective_at: DateTime<Utc>,
}

/// Ensures and locks the tenant policy row, reading the active currency
/// and, with `probe`, the probed model's taken labels and clash.
///
/// Two statements: the ensuring insert and the locking read.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects either statement.
pub async fn lock_gateway_governance(
    conn: &mut TenantConn<'_>,
    probe: Option<GatewayPriceProbe<'_>>,
) -> Result<GatewayGovernanceLockRow, Error> {
    sqlx::query(ENSURE_POLICY_ROW_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
    sqlx::query_as::<_, GatewayGovernanceLockRow>(LOCK_GOVERNANCE_SQL)
        .bind(probe.map(|p| p.deployment))
        .bind(probe.map(|p| p.model))
        .bind(probe.map(|p| p.base))
        .bind(probe.map(|p| p.effective_at))
        .fetch_one(&mut **conn.transaction())
        .await
}

/// One keyset page of deployment names after `after`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_deployment_names(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, Error> {
    sqlx::query_scalar::<_, String>(DEPLOYMENT_NAMES_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One keyset page of deployments with the state of the credential each names.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_deployment_states(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<GatewayDeploymentStateRow>, Error> {
    sqlx::query_as::<_, GatewayDeploymentStateRow>(DEPLOYMENT_STATES_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// The currency active pricing versions share; `None` when none is active.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_active_currency(conn: &mut TenantConn<'_>) -> Result<Option<String>, Error> {
    sqlx::query_scalar::<_, Option<String>>(ACTIVE_CURRENCY_SQL)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// One keyset page of deployment names with their listed models.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_deployment_models(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    limit: i64,
) -> Result<Vec<GatewayDeploymentModelsRow>, Error> {
    sqlx::query_as::<_, GatewayDeploymentModelsRow>(DEPLOYMENT_MODELS_SQL)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One keyset page of the `(deployment, model)` identities the tenant prices
/// or a deployment lists, after `after`, in key order.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_model_keys(
    conn: &mut TenantConn<'_>,
    after: Option<(&str, &str)>,
    limit: i64,
) -> Result<Vec<GatewayModelKeyRow>, Error> {
    sqlx::query_as::<_, GatewayModelKeyRow>(MODEL_KEYS_SQL)
        .bind(after.map(|(deployment, _)| deployment))
        .bind(after.map(|(_, model)| model))
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Each of `models`' stored deployment, tenant price in force at `now` and
/// override marker, in one statement; one row per pair, in key order.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_model_prices(
    conn: &mut TenantConn<'_>,
    models: &[(&str, &str)],
    now: DateTime<Utc>,
) -> Result<Vec<GatewayModelPriceRow>, Error> {
    let (deployments, names): (Vec<&str>, Vec<&str>) = models.iter().copied().unzip();
    sqlx::query_as::<_, GatewayModelPriceRow>(MODEL_PRICES_SQL)
        .bind(deployments)
        .bind(names)
        .bind(now)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One page of `(deployment, model)`'s retained versions effective before
/// `before`, newest first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_price_history(
    conn: &mut TenantConn<'_>,
    (deployment, model): (&str, &str),
    before: Option<DateTime<Utc>>,
    limit: i64,
) -> Result<Vec<GatewayPriceVersionRow>, Error> {
    sqlx::query_as::<_, GatewayPriceVersionRow>(PRICE_HISTORY_SQL)
        .bind(deployment)
        .bind(model)
        .bind(before)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// One keyset page of credentials with the deployments naming each.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_credential_inventory(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    limit: i64,
    name: Option<&str>,
) -> Result<Vec<GatewayCredentialUseRow>, Error> {
    sqlx::query_as::<_, GatewayCredentialUseRow>(CREDENTIAL_INVENTORY_SQL)
        .bind(after)
        .bind(limit)
        .bind(name)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Records one uploaded batch input file.
const INSERT_BATCH_FILE_SQL: &str = r"
    INSERT INTO wyrd.gateway_batch_files (
        data_tenant_id, file_id, filename, size_bytes, sha256, content_type,
        endpoint, model, deployment, upstream_file_id
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
    RETURNING file_id, filename, size_bytes, sha256, content_type, endpoint,
              model, deployment, upstream_file_id, created_at
";

/// Reads one batch input file.
const BATCH_FILE_SQL: &str = r"
    SELECT file_id, filename, size_bytes, sha256, content_type, endpoint,
           model, deployment, upstream_file_id, created_at
      FROM wyrd.gateway_batch_files
     WHERE file_id = $1
";

/// Deletes one batch input file.
const DELETE_BATCH_FILE_SQL: &str = r"
    DELETE FROM wyrd.gateway_batch_files
     WHERE file_id = $1
";

/// Claims the creation fence of one canonical create request; returns no row
/// when the request was already claimed.
const CLAIM_BATCH_SQL: &str = r"
    INSERT INTO wyrd.gateway_batches (
        data_tenant_id, batch_id, request_sha256, file_id, model, deployment
    ) VALUES ($1, $2, $3, $4, $5, $6)
    ON CONFLICT (data_tenant_id, request_sha256) DO NOTHING
    RETURNING batch_id
";

/// Reads the batch claimed under a create request digest.
const BATCH_BY_REQUEST_SQL: &str = r"
    SELECT batch_id, file_id, model, deployment, upstream_batch_id, batch
      FROM wyrd.gateway_batches
     WHERE request_sha256 = $1
";

/// Reads one batch.
const BATCH_SQL: &str = r"
    SELECT batch_id, file_id, model, deployment, upstream_batch_id, batch
      FROM wyrd.gateway_batches
     WHERE batch_id = $1
";

/// Lists created batches newest first below an optional cursor, restricted to
/// models of deployments `$3`, exact addresses `$4`, or, unless `$5` is NULL,
/// any deployment not named in `$5`.
const BATCHES_SQL: &str = r"
    SELECT batch_id, file_id, model, deployment, upstream_batch_id, batch
      FROM wyrd.gateway_batches
     WHERE upstream_batch_id IS NOT NULL AND ($1::uuid IS NULL OR batch_id < $1)
       AND (split_part(model, '/', 1) = ANY($3::text[]) OR model = ANY($4::text[])
            OR ($5::text[] IS NOT NULL AND split_part(model, '/', 1) <> ALL($5::text[])))
     ORDER BY batch_id DESC
     LIMIT $2
";

/// Records the provider batch id, when first known, and the stored
/// projection of the last observed provider batch object.
const RECORD_BATCH_SQL: &str = r"
    UPDATE wyrd.gateway_batches
       SET upstream_batch_id = $2, batch = $3
     WHERE batch_id = $1
       AND (upstream_batch_id IS NULL OR upstream_batch_id = $2)
";

/// Releases a still-pending creation fence.
const RELEASE_BATCH_SQL: &str = r"
    DELETE FROM wyrd.gateway_batches
     WHERE batch_id = $1 AND upstream_batch_id IS NULL
";

/// Records one uploaded batch input file and returns its stored row.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the insert, including a
/// duplicate file id.
pub async fn insert_gateway_batch_file(
    conn: &mut TenantConn<'_>,
    file: &GatewayBatchFileRow,
) -> Result<GatewayBatchFileRow, Error> {
    sqlx::query_as::<_, GatewayBatchFileRow>(INSERT_BATCH_FILE_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(file.file_id)
        .bind(&file.filename)
        .bind(file.size_bytes)
        .bind(&file.sha256)
        .bind(&file.content_type)
        .bind(&file.endpoint)
        .bind(&file.model)
        .bind(&file.deployment)
        .bind(&file.upstream_file_id)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Reads one batch input file of the tenant.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_batch_file(
    conn: &mut TenantConn<'_>,
    file_id: Uuid,
) -> Result<Option<GatewayBatchFileRow>, Error> {
    sqlx::query_as::<_, GatewayBatchFileRow>(BATCH_FILE_SQL)
        .bind(file_id)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Deletes one batch input file and returns the number of deleted rows.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the delete.
pub async fn delete_gateway_batch_file(
    conn: &mut TenantConn<'_>,
    file_id: Uuid,
) -> Result<u64, Error> {
    sqlx::query(DELETE_BATCH_FILE_SQL)
        .bind(file_id)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected())
}

/// Claims the creation fence of a create request digest for a new pending
/// batch.
///
/// Returns `true` when this call claimed it and `false` when an earlier
/// creation of the same request holds it.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the insert.
pub async fn claim_gateway_batch(
    conn: &mut TenantConn<'_>,
    batch: &GatewayBatchRow,
    request_sha256: &str,
) -> Result<bool, Error> {
    sqlx::query_scalar::<_, Uuid>(CLAIM_BATCH_SQL)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(batch.batch_id)
        .bind(request_sha256)
        .bind(batch.file_id)
        .bind(&batch.model)
        .bind(&batch.deployment)
        .fetch_optional(&mut **conn.transaction())
        .await
        .map(|claimed| claimed.is_some())
}

/// Reads the batch claimed under a create request digest.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_batch_by_request(
    conn: &mut TenantConn<'_>,
    request_sha256: &str,
) -> Result<Option<GatewayBatchRow>, Error> {
    sqlx::query_as::<_, GatewayBatchRow>(BATCH_BY_REQUEST_SQL)
        .bind(request_sha256)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Reads one batch of the tenant, pending or created.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_batch(
    conn: &mut TenantConn<'_>,
    batch_id: Uuid,
) -> Result<Option<GatewayBatchRow>, Error> {
    sqlx::query_as::<_, GatewayBatchRow>(BATCH_SQL)
        .bind(batch_id)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Lists at most `limit` created batches, newest first, strictly older than
/// the `after` cursor when given.
///
/// A batch is listed when its model's deployment is one of `deployments`,
/// its model is one of the exact `<deployment>/<model>` addresses in `models`,
/// or, when `open_except` is given, its deployment is not named there. The
/// pruning happens before `limit`, so a caller never pages through batches it
/// can never see inside this one bounded read.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn gateway_batches(
    conn: &mut TenantConn<'_>,
    after: Option<Uuid>,
    limit: i64,
    deployments: &[String],
    models: &[String],
    open_except: Option<&[String]>,
) -> Result<Vec<GatewayBatchRow>, Error> {
    sqlx::query_as::<_, GatewayBatchRow>(BATCHES_SQL)
        .bind(after)
        .bind(limit)
        .bind(deployments)
        .bind(models)
        .bind(open_except)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Records a batch's provider id and the stored projection of its last
/// observed provider object: `id` equal to `upstream_batch_id`, and only
/// `object`, `status`, `input_file_id`, `output_file_id` and `error_file_id`
/// as strings or nulls.
///
/// Returns `false`, changing nothing, when the batch is absent or already
/// bound to a different provider id.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the update, including the
/// table's `CHECK` refusing a `batch` that is not that projection.
pub async fn record_gateway_batch(
    conn: &mut TenantConn<'_>,
    batch_id: Uuid,
    upstream_batch_id: &str,
    batch: &Value,
) -> Result<bool, Error> {
    sqlx::query(RECORD_BATCH_SQL)
        .bind(batch_id)
        .bind(upstream_batch_id)
        .bind(batch)
        .execute(&mut **conn.transaction())
        .await
        .map(|result| result.rows_affected() == 1)
}

/// Releases a pending creation fence so the same request may be created
/// again; a created batch is never released.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the delete.
pub async fn release_gateway_batch(conn: &mut TenantConn<'_>, batch_id: Uuid) -> Result<(), Error> {
    sqlx::query(RELEASE_BATCH_SQL)
        .bind(batch_id)
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

#[cfg(test)]
mod pg_tests {
    use chrono::Utc;
    use serde_json::{Value, json};
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{MODEL_KEYS_SQL, MODEL_PRICES_SQL, PRICE_HISTORY_SQL};

    /// Retained versions of the one inactive-only model; far more than any
    /// page, so a listing that walked them would show it.
    const HISTORY: i32 = 10_000;

    /// Rows every `gateway_model_pricing` node of an executed `plan` produced
    /// or discarded, summed over its loops, and the node types that read it.
    fn pricing_work(plan: &Value) -> (f64, Vec<Value>) {
        let mut rows = 0.0;
        let mut kinds = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            if node["Relation Name"] == "gateway_model_pricing" {
                let loops = node["Actual Loops"].as_f64().unwrap_or(0.0);
                let touched = [
                    "Actual Rows",
                    "Rows Removed by Filter",
                    "Rows Removed by Index Recheck",
                ]
                .iter()
                .filter_map(|key| node[*key].as_f64())
                .sum::<f64>();
                rows += touched * loops;
                kinds.push(node["Node Type"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        (rows, kinds)
    }

    /// The Pricing listing pages the tenant's distinct priced and deployed
    /// models in order with no neighbor's model; the price batch answers each
    /// listed model's price in force; and the listing, price batch and history
    /// page read pricing only by index, touching a bounded number of rows
    /// however many versions one inactive-only model retains.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding, reading or `EXPLAIN`
    /// fails, a page differs, or a read's pricing work follows the retained
    /// history.
    #[tokio::test]
    async fn pricing_listing_seeks_each_model_once_however_long_its_history() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id().as_uuid();
        let neighbor = fixture
            .seed_additional_tenant("pricing-neighbor")
            .await
            .expect("neighbor seeds")
            .as_uuid();
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO wyrd.gateway_model_pricing
                 (data_tenant_id, deployment, model, version, effective_at, active, entry)
             SELECT $1, 'dep-a', 'hist', 'v' || g, now() - g * INTERVAL '1 hour', false,
                    jsonb_build_object('version', 'v' || g)
               FROM generate_series(1, $3) AS g
             UNION ALL
             SELECT $1, 'dep-a', 'live', 'v1', now() - INTERVAL '1 hour', true, '{\"version\": \"v1\"}'
             UNION ALL
             SELECT $1, 'dep-a', 'live', 'v2', now() + INTERVAL '1 day', true, '{\"version\": \"v2\"}'
             UNION ALL
             SELECT $1, 'dep-c', 'old', 'v1', now() - INTERVAL '1 hour', false, '{\"version\": \"v1\"}'
             UNION ALL
             SELECT $2, 'dep-a', 'neighbor', 'v1', now() - INTERVAL '1 hour', true, '{\"version\": \"v1\"}'",
        )
        .bind(tenant)
        .bind(neighbor)
        .bind(HISTORY)
        .execute(&superuser)
        .await
        .expect("pricing seeds");
        sqlx::query(
            "INSERT INTO wyrd.gateway_provider_deployments (data_tenant_id, name, deployment)
             VALUES ($1, 'dep-b', '{\"models\": [\"deployed\"]}')",
        )
        .bind(tenant)
        .execute(&superuser)
        .await
        .expect("deployment seeds");
        sqlx::query("ANALYZE wyrd.gateway_model_pricing")
            .execute(&superuser)
            .await
            .expect("pricing analyzes");

        let now = Utc::now();
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let mut listed = Vec::new();
        let mut after: Option<(String, String)> = None;
        loop {
            let keys: Vec<(String, String)> = sqlx::query_as(MODEL_KEYS_SQL)
                .bind(after.as_ref().map(|(deployment, _)| deployment.as_str()))
                .bind(after.as_ref().map(|(_, model)| model.as_str()))
                .bind(2_i64)
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("pricing page reads");
            let Some(last) = keys.last().cloned() else {
                break;
            };
            listed.push(keys);
            after = Some(last);
        }
        let pair = |d: &str, m: &str| (d.to_owned(), m.to_owned());
        assert_eq!(
            listed,
            [
                vec![pair("dep-a", "hist"), pair("dep-a", "live")],
                vec![pair("dep-b", "deployed"), pair("dep-c", "old")],
            ],
            "two ordered pages of the tenant's models, without the neighbor's"
        );

        let models = listed.concat();
        let (deployments, names): (Vec<&str>, Vec<&str>) =
            models.iter().map(|(d, m)| (d.as_str(), m.as_str())).unzip();
        let prices: Vec<(String, String, Option<Json<Value>>, bool)> =
            sqlx::query_as(AssertSqlSafe(format!(
                "SELECT deployment, model, in_force, overridden FROM ({MODEL_PRICES_SQL}) p"
            )))
            .bind(&deployments)
            .bind(&names)
            .bind(now)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("prices read");
        assert_eq!(
            prices
                .iter()
                .map(|(d, m, in_force, overridden)| json!([
                    d,
                    m,
                    in_force
                        .as_ref()
                        .map(|Json(entry)| entry["version"].clone()),
                    overridden
                ]))
                .collect::<Vec<_>>(),
            [
                json!(["dep-a", "hist", null, false]),
                json!(["dep-a", "live", "v1", true]),
                json!(["dep-b", "deployed", null, false]),
                json!(["dep-c", "old", null, false]),
            ],
            "the version in force now, never the future one, and only active models are overridden"
        );

        let explain = |sql: &str| AssertSqlSafe(format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"));
        let (Json(listing),): (Json<Value>,) = sqlx::query_as(explain(MODEL_KEYS_SQL))
            .bind(None::<&str>)
            .bind(None::<&str>)
            .bind(201_i64)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("listing explains");
        let (Json(batch),): (Json<Value>,) = sqlx::query_as(explain(MODEL_PRICES_SQL))
            .bind(&deployments)
            .bind(&names)
            .bind(now)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("price batch explains");
        let (Json(history),): (Json<Value>,) = sqlx::query_as(explain(PRICE_HISTORY_SQL))
            .bind("dep-a")
            .bind("hist")
            .bind(None::<chrono::DateTime<Utc>>)
            .bind(51_i64)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("history explains");
        for (name, plan, ceiling) in [
            ("listing", listing, 50.0),
            ("price batch", batch, 50.0),
            ("history", history, 60.0),
        ] {
            let (rows, kinds) = pricing_work(&plan);
            assert!(
                kinds
                    .iter()
                    .all(|kind| kind == "Index Scan" || kind == "Index Only Scan"),
                "{name} reads pricing only by index: {kinds:?} in {plan}"
            );
            assert!(
                rows < ceiling,
                "{name} touched {rows} pricing rows of {HISTORY} retained: {plan}"
            );
        }
    }
}
