//! Validated Gateway price catalog revisions in
//! `platform.gateway_price_catalogs`, read and written on the operator pool.
//!
//! The catalog is deployment-wide public price data, never tenant data. A
//! revision is the SHA-256 hex of its document, so storing the same document
//! twice keeps one row and refreshes its fetch time.

use chrono::{DateTime, Utc};

use crate::{OperatorPool, SqlError};

// raw-query grep allowlist: platform administrative tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

/// One stored catalog revision.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GatewayPriceCatalogRow {
    /// SHA-256 hex of `document`.
    pub revision: String,
    /// Catalog source name.
    pub source: String,
    /// The validated document bytes.
    pub document: Vec<u8>,
    /// When the revision was last fetched.
    pub fetched_at: DateTime<Utc>,
}

/// Stores `document` as `revision` of `source`, or refreshes the fetch time of
/// the identical stored revision, and returns the stored fetch time.
///
/// # Errors
/// Returns [`SqlError`] when the write fails or a check constraint rejects
/// the revision, source, or document size.
pub async fn put_gateway_price_catalog(
    pool: &OperatorPool,
    revision: &str,
    source: &str,
    document: &[u8],
) -> Result<DateTime<Utc>, SqlError> {
    sqlx::query_scalar(
        "INSERT INTO platform.gateway_price_catalogs (revision, source, document)
         VALUES ($1, $2, $3)
         ON CONFLICT (revision) DO UPDATE SET fetched_at = statement_timestamp()
         RETURNING fetched_at",
    )
    .bind(revision)
    .bind(source)
    .bind(document)
    .fetch_one(pool.pool())
    .await
    .map_err(SqlError::from)
}

/// The most recently fetched revision, if any was stored.
///
/// # Errors
/// Returns [`SqlError`] when the read fails.
pub async fn latest_gateway_price_catalog(
    pool: &OperatorPool,
) -> Result<Option<GatewayPriceCatalogRow>, SqlError> {
    sqlx::query_as(
        "SELECT revision, source, document, fetched_at
           FROM platform.gateway_price_catalogs
          ORDER BY fetched_at DESC, revision
          LIMIT 1",
    )
    .fetch_optional(pool.pool())
    .await
    .map_err(SqlError::from)
}

/// The stored revision `revision`, if it exists.
///
/// # Errors
/// Returns [`SqlError`] when the read fails.
pub async fn gateway_price_catalog(
    pool: &OperatorPool,
    revision: &str,
) -> Result<Option<GatewayPriceCatalogRow>, SqlError> {
    sqlx::query_as(
        "SELECT revision, source, document, fetched_at
           FROM platform.gateway_price_catalogs
          WHERE revision = $1",
    )
    .bind(revision)
    .fetch_optional(pool.pool())
    .await
    .map_err(SqlError::from)
}
