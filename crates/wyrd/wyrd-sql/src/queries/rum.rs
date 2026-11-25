//! Query slots for browser RUM applications, event receipts, and the private
//! source-artifact index.
//!
//! All functions take `&mut TenantConn<'_>`; FORCE RLS is the tenant boundary,
//! so statements carry no tenant-only predicate. Writes bind `data_tenant_id`
//! from the [`TenantConn`]. Event rows live in `bifrost.rum.events`; these
//! tables hold coordination state only.
// raw-query grep allowlist: RUM tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::{Error, FromRow};
use uuid::Uuid;

use crate::TenantConn;

/// One `wyrd.rum_applications` row.
#[derive(Debug, Clone, FromRow)]
pub struct RumApplicationRow {
    /// Tenant-unique application name.
    pub name: String,
    /// Identity stamped on every event row.
    pub application_id: Uuid,
    /// Service family whose exact versions are the application's releases.
    pub service_name: String,
    /// Environments the application may report.
    pub environments: Vec<String>,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last replacement time.
    pub updated_at: DateTime<Utc>,
}

/// One `wyrd.rum_source_artifacts` row; a tombstone has `deleted_at` set and
/// no `storage_path`.
#[derive(Debug, Clone, FromRow)]
pub struct RumSourceArtifactRow {
    /// Server-minted artifact identity.
    pub artifact_id: Uuid,
    /// Exact release.
    pub release: String,
    /// Minified asset path, when uploaded by path.
    pub minified_path: Option<String>,
    /// Build debug id, when uploaded by debug id.
    pub debug_id: Option<Uuid>,
    /// Private object path while live.
    pub storage_path: Option<String>,
    /// Stored bytes.
    pub size_bytes: i64,
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256: String,
    /// Upload time.
    pub uploaded_at: DateTime<Utc>,
    /// Deletion or supersession time.
    pub deleted_at: Option<DateTime<Utc>>,
}

/// A new source artifact to index.
#[derive(Debug, Clone, Copy)]
pub struct RumSourceArtifactWrite<'a> {
    /// Owning application.
    pub application_id: Uuid,
    /// Server-minted artifact identity.
    pub artifact_id: Uuid,
    /// Exact release.
    pub release: &'a str,
    /// Minified asset path, when uploaded by path.
    pub minified_path: Option<&'a str>,
    /// Build debug id, when uploaded by debug id.
    pub debug_id: Option<Uuid>,
    /// Private object path holding the bytes.
    pub storage_path: &'a str,
    /// Stored bytes.
    pub size_bytes: i64,
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256: &'a str,
}

const APPLICATION_COLUMNS: &str =
    "name, application_id, service_name, environments, created_at, updated_at";
const ARTIFACT_COLUMNS: &str = "artifact_id, release, minified_path, debug_id, storage_path, \
     size_bytes, sha256, uploaded_at, deleted_at";

/// Creates the application or replaces its Service and environments,
/// keeping its `application_id` on replacement.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn upsert_rum_application(
    conn: &mut TenantConn<'_>,
    name: &str,
    service_name: &str,
    environments: &[String],
) -> Result<RumApplicationRow, Error> {
    let sql = format!(
        "INSERT INTO wyrd.rum_applications AS a
             (data_tenant_id, name, application_id, service_name, environments)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (data_tenant_id, name) DO UPDATE SET
             service_name = EXCLUDED.service_name,
             environments = EXCLUDED.environments,
             updated_at = statement_timestamp()
         RETURNING {APPLICATION_COLUMNS}"
    );
    sqlx::query_as::<_, RumApplicationRow>(&sql)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(name)
        .bind(Uuid::now_v7())
        .bind(service_name)
        .bind(environments)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Reads one application by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_application(
    conn: &mut TenantConn<'_>,
    name: &str,
) -> Result<Option<RumApplicationRow>, Error> {
    let sql = format!("SELECT {APPLICATION_COLUMNS} FROM wyrd.rum_applications WHERE name = $1");
    sqlx::query_as::<_, RumApplicationRow>(&sql)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// Lists the tenant's applications by name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_applications(conn: &mut TenantConn<'_>) -> Result<Vec<RumApplicationRow>, Error> {
    let sql = format!("SELECT {APPLICATION_COLUMNS} FROM wyrd.rum_applications ORDER BY name");
    sqlx::query_as::<_, RumApplicationRow>(&sql)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Deletes one application with its receipts and artifact index rows.
///
/// The caller deletes the application's private objects first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn delete_rum_application(conn: &mut TenantConn<'_>, name: &str) -> Result<bool, Error> {
    let deleted = sqlx::query("DELETE FROM wyrd.rum_applications WHERE name = $1")
        .bind(name)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(deleted.rows_affected() == 1)
}

/// Claims `event_ids` for `batch_id` and returns the ids this batch owns.
///
/// Purges receipts older than `window_seconds`, then inserts one receipt per
/// unclaimed event. An event already claimed by this same batch is returned
/// again, so a retried batch re-selects exactly its own events; an event a
/// different batch claimed is omitted. The deadline is derived in SQL.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn claim_rum_events(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    batch_id: Uuid,
    event_ids: &[Uuid],
    window_seconds: i64,
) -> Result<Vec<Uuid>, Error> {
    sqlx::query(
        "DELETE FROM wyrd.rum_event_receipts
          WHERE accepted_at < statement_timestamp() - make_interval(secs => $1)",
    )
    .bind(window_seconds as f64)
    .execute(&mut **conn.transaction())
    .await?;
    sqlx::query(
        "INSERT INTO wyrd.rum_event_receipts (data_tenant_id, application_id, event_id, batch_id)
         SELECT $1, $2, event_id, $3 FROM unnest($4::uuid[]) AS e(event_id)
         ON CONFLICT DO NOTHING",
    )
    .bind(conn.data_tenant_id().as_uuid())
    .bind(application_id)
    .bind(batch_id)
    .bind(event_ids)
    .execute(&mut **conn.transaction())
    .await?;
    sqlx::query_scalar(
        "SELECT event_id FROM wyrd.rum_event_receipts
          WHERE application_id = $1 AND batch_id = $2 AND event_id = ANY($3)",
    )
    .bind(application_id)
    .bind(batch_id)
    .bind(event_ids)
    .fetch_all(&mut **conn.transaction())
    .await
}

/// Indexes a new artifact, tombstoning any live artifact it supersedes.
///
/// Returns the new row and the storage paths of superseded artifacts, whose
/// objects the caller deletes after commit.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn replace_rum_source_artifact(
    conn: &mut TenantConn<'_>,
    write: RumSourceArtifactWrite<'_>,
) -> Result<(RumSourceArtifactRow, Vec<String>), Error> {
    let superseded: Vec<String> = sqlx::query_scalar(
        "UPDATE wyrd.rum_source_artifacts a
            SET deleted_at = statement_timestamp(), storage_path = NULL
           FROM wyrd.rum_source_artifacts p
          WHERE a.application_id = $1 AND a.deleted_at IS NULL
            AND ((a.release = $2 AND a.minified_path = $3) OR a.debug_id = $4)
            AND p.data_tenant_id = a.data_tenant_id AND p.artifact_id = a.artifact_id
         RETURNING p.storage_path",
    )
    .bind(write.application_id)
    .bind(write.release)
    .bind(write.minified_path)
    .bind(write.debug_id)
    .fetch_all(&mut **conn.transaction())
    .await?;
    let sql = format!(
        "INSERT INTO wyrd.rum_source_artifacts
             (data_tenant_id, application_id, artifact_id, release, minified_path, debug_id,
              storage_path, size_bytes, sha256)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING {ARTIFACT_COLUMNS}"
    );
    let row = sqlx::query_as::<_, RumSourceArtifactRow>(&sql)
        .bind(conn.data_tenant_id().as_uuid())
        .bind(write.application_id)
        .bind(write.artifact_id)
        .bind(write.release)
        .bind(write.minified_path)
        .bind(write.debug_id)
        .bind(write.storage_path)
        .bind(write.size_bytes)
        .bind(write.sha256)
        .fetch_one(&mut **conn.transaction())
        .await?;
    Ok((row, superseded))
}

/// Lists an application's live artifacts, newest first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_source_artifacts(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
) -> Result<Vec<RumSourceArtifactRow>, Error> {
    let sql = format!(
        "SELECT {ARTIFACT_COLUMNS} FROM wyrd.rum_source_artifacts
          WHERE application_id = $1 AND deleted_at IS NULL
          ORDER BY uploaded_at DESC, artifact_id DESC"
    );
    sqlx::query_as::<_, RumSourceArtifactRow>(&sql)
        .bind(application_id)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Reads every artifact, live or tombstoned, matching a stack's identities:
/// `release` with one of `paths`, or one of `debug_ids`. Newest first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_source_artifacts_matching(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    release: &str,
    paths: &[String],
    debug_ids: &[Uuid],
) -> Result<Vec<RumSourceArtifactRow>, Error> {
    let sql = format!(
        "SELECT {ARTIFACT_COLUMNS} FROM wyrd.rum_source_artifacts
          WHERE application_id = $1
            AND ((release = $2 AND minified_path = ANY($3)) OR debug_id = ANY($4))
          ORDER BY uploaded_at DESC, artifact_id DESC"
    );
    sqlx::query_as::<_, RumSourceArtifactRow>(&sql)
        .bind(application_id)
        .bind(release)
        .bind(paths)
        .bind(debug_ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Tombstones one live artifact and returns its storage path, which the
/// caller deletes after commit; `None` when no live artifact has that id.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn delete_rum_source_artifact(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    artifact_id: Uuid,
) -> Result<Option<String>, Error> {
    sqlx::query_scalar(
        "UPDATE wyrd.rum_source_artifacts a
            SET deleted_at = statement_timestamp(), storage_path = NULL
           FROM wyrd.rum_source_artifacts p
          WHERE a.application_id = $1 AND a.artifact_id = $2 AND a.deleted_at IS NULL
            AND p.data_tenant_id = a.data_tenant_id AND p.artifact_id = a.artifact_id
         RETURNING p.storage_path",
    )
    .bind(application_id)
    .bind(artifact_id)
    .fetch_optional(&mut **conn.transaction())
    .await
}
