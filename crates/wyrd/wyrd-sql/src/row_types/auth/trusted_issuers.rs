//! Row mirror for `wyrd.auth_trusted_issuers`.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::types::Uuid;

/// SQL row for `wyrd.auth_trusted_issuers`.
///
/// Carries the full lossless column set from the migration so commit 04's
/// resolver can reconstruct a complete `TrustedIssuer` without a second query.
/// `client_secret_enc` is returned byte-for-byte; callers must not interpret
/// or trim the BYTEA — the 12-byte AES-GCM nonce is the leading prefix.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TrustedIssuerRow {
    /// Tenant isolation UUID as stored by Postgres.
    pub data_tenant_id: Uuid,
    /// OIDC issuer URL (natural composite key with `data_tenant_id`).
    pub issuer_url: String,
    /// Resolved JWKS endpoint URI.
    pub jwks_uri: String,
    /// Expected `aud` claim value for tokens from this issuer.
    pub expected_audience: String,
    /// Wyrd's OAuth 2.0 client identifier at this IdP.
    pub client_id: String,
    /// `ClientAuth` discriminant: `SecretBasic`, `SecretPost`, `PrivateKeyJwt`, or `Public`.
    pub client_auth: String,
    /// Lossless `ClaimMapping` (subject path required; email and groups optional).
    #[sqlx(json)]
    pub claim_mapping: Value,
    /// Per-issuer IdP group → Wyrd role mapping (`HashMap<String, Vec<String>>`).
    #[sqlx(json)]
    pub group_role_map: Value,
    /// Baseline roles granted to every federated principal from this issuer.
    #[sqlx(json)]
    pub default_roles: Value,
    /// Principal kind discriminant: `Human` or `Workload`.
    pub principal_kind: String,
    /// JWKS key cache TTL in seconds.
    pub jwks_ttl_secs: i64,
    /// Encrypted client secret: 12-byte AES-GCM nonce prepended to ciphertext.
    ///
    /// `NULL` for `PrivateKeyJwt` and `Public` variants. Returned byte-for-byte;
    /// decryption is 04's responsibility.
    pub client_secret_enc: Option<Vec<u8>>,
    /// Row creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Row update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// The redacted columns of one trusted issuer, as the issuer list reads them:
/// no sealed client secret and no row bookkeeping.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TrustedIssuerListRow {
    /// OIDC issuer URL.
    pub issuer_url: String,
    /// Resolved JWKS endpoint URI.
    pub jwks_uri: String,
    /// Expected `aud` claim value for tokens from this issuer.
    pub expected_audience: String,
    /// Wyrd's OAuth 2.0 client identifier at this IdP.
    pub client_id: String,
    /// `ClientAuth` discriminant.
    pub client_auth: String,
    /// Lossless `ClaimMapping`.
    #[sqlx(json)]
    pub claim_mapping: Value,
    /// Per-issuer IdP group → Wyrd role mapping.
    #[sqlx(json)]
    pub group_role_map: Value,
    /// Baseline roles granted to every federated principal from this issuer.
    #[sqlx(json)]
    pub default_roles: Value,
    /// Principal kind discriminant: `Human` or `Workload`.
    pub principal_kind: String,
    /// JWKS key cache TTL in seconds.
    pub jwks_ttl_secs: i64,
}

impl From<TrustedIssuerRow> for TrustedIssuerListRow {
    /// The redacted columns of a full row; the sealed secret is dropped.
    fn from(row: TrustedIssuerRow) -> Self {
        Self {
            issuer_url: row.issuer_url,
            jwks_uri: row.jwks_uri,
            expected_audience: row.expected_audience,
            client_id: row.client_id,
            client_auth: row.client_auth,
            claim_mapping: row.claim_mapping,
            group_role_map: row.group_role_map,
            default_roles: row.default_roles,
            principal_kind: row.principal_kind,
            jwks_ttl_secs: row.jwks_ttl_secs,
        }
    }
}
