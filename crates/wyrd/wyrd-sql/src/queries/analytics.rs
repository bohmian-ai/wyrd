//! Saved analytics assets and their immutable revisions in
//! `wyrd.analytics_assets`, `wyrd.analytics_asset_revisions` and
//! `wyrd.analytics_asset_references`.
//!
//! Every function runs on the caller's RLS [`TenantConn`] and never commits,
//! so the caller composes a save with its authorization checks in one
//! transaction. [`append_revision`] writes revision `base + 1` only while
//! `base` is still the asset's current revision, so two editors racing from
//! the same base produce exactly one new revision and one conflict.
// raw-query grep allowlist: analytics tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::types::Json;
use uuid::Uuid;

use crate::{SqlError, TenantConn};

/// Most assets one list returns before the caller filters by access.
pub const LIST_LIMIT: i64 = 2_000;

/// Columns of one asset joined to its current revision.
macro_rules! asset_columns {
    () => {
        "a.id, a.kind, a.current_revision, a.service_family, a.provenance, a.created_by, \
         a.maintainer, a.created_at, a.updated_at, a.archived_at, r.title, r.description"
    };
}

/// Join of an asset to its current revision.
macro_rules! asset_from {
    () => {
        " FROM wyrd.analytics_assets a \
          JOIN wyrd.analytics_asset_revisions r \
            ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id \
           AND r.revision = a.current_revision"
    };
}

/// Create one asset row at revision 1.
const INSERT_ASSET_SQL: &str = r"
INSERT INTO wyrd.analytics_assets
    (data_tenant_id, id, kind, current_revision, service_family, provenance, created_by, maintainer)
VALUES (wyrd.current_tenant(), $1, $2, 1, $3, $4, $5, $5)
";

/// Insert one revision row.
const INSERT_REVISION_SQL: &str = r"
INSERT INTO wyrd.analytics_asset_revisions
    (data_tenant_id, asset_id, revision, title, description, definition, created_by)
VALUES (wyrd.current_tenant(), $1, $2, $3, $4, $5, $6)
";

/// Insert one revision's pinned references.
const INSERT_REFERENCES_SQL: &str = r"
INSERT INTO wyrd.analytics_asset_references
    (data_tenant_id, asset_id, revision, target_id, target_revision)
SELECT wyrd.current_tenant(), $1, $2, t.id, t.revision
  FROM unnest($3::uuid[], $4::integer[]) AS t(id, revision)
ON CONFLICT DO NOTHING
";

/// Advance the current revision only from the editor's base.
const ADVANCE_SQL: &str = r"
UPDATE wyrd.analytics_assets
   SET current_revision = current_revision + 1, updated_at = statement_timestamp()
 WHERE id = $1 AND current_revision = $2 AND archived_at IS NULL
RETURNING current_revision
";

/// Read one asset with its current revision's text.
const ASSET_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    asset_from!(),
    " WHERE a.id = $1"
);

/// List assets, newest change first.
const LIST_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    asset_from!(),
    " WHERE ($1::text IS NULL OR a.kind = $1)
        AND ($2::text IS NULL OR a.service_family = $2)
        AND ($3 OR a.archived_at IS NULL)
      ORDER BY a.updated_at DESC, a.id
      LIMIT $4"
);

/// Read one revision.
const REVISION_SQL: &str = r"
SELECT revision, title, description, definition, created_by, created_at
  FROM wyrd.analytics_asset_revisions
 WHERE asset_id = $1 AND revision = $2
";

/// List one asset's revisions, newest first.
const REVISIONS_SQL: &str = r"
SELECT revision, title, description, definition, created_by, created_at
  FROM wyrd.analytics_asset_revisions
 WHERE asset_id = $1
 ORDER BY revision DESC
";

/// Current revisions of assets that pin any revision of the target.
const REFERENCING_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    ", x.target_revision",
    asset_from!(),
    " JOIN wyrd.analytics_asset_references x
        ON x.data_tenant_id = a.data_tenant_id AND x.asset_id = a.id
       AND x.revision = a.current_revision
     WHERE x.target_id = $1
     ORDER BY a.updated_at DESC, a.id"
);

/// Archive one asset; an archived asset stays archived.
const ARCHIVE_SQL: &str = r"
UPDATE wyrd.analytics_assets
   SET archived_at = COALESCE(archived_at, statement_timestamp())
 WHERE id = $1
";

/// Reassign one asset's maintainer.
const SET_MAINTAINER_SQL: &str = r"
UPDATE wyrd.analytics_assets SET maintainer = $2 WHERE id = $1
";

/// Whether one asset exists in the tenant.
const EXISTS_SQL: &str = r"
SELECT EXISTS (SELECT 1 FROM wyrd.analytics_assets WHERE id = $1)
";

/// One asset joined to its current revision's text.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AnalyticsAssetRow {
    /// Asset identity.
    pub id: Uuid,
    /// `query`, `chart` or `dashboard`.
    pub kind: String,
    /// Current revision.
    pub current_revision: i32,
    /// Associated Service family, if any.
    pub service_family: Option<String>,
    /// Serialized provenance, if copied.
    pub provenance: Option<Value>,
    /// Creating account; provenance only.
    pub created_by: Uuid,
    /// Maintaining account.
    pub maintainer: Uuid,
    /// When the asset was created.
    pub created_at: DateTime<Utc>,
    /// When the current revision was saved.
    pub updated_at: DateTime<Utc>,
    /// When the asset was archived.
    pub archived_at: Option<DateTime<Utc>>,
    /// Current revision title.
    pub title: String,
    /// Current revision description.
    pub description: Option<String>,
}

/// One stored revision.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AnalyticsRevisionRow {
    /// Revision number.
    pub revision: i32,
    /// Title.
    pub title: String,
    /// Description.
    pub description: Option<String>,
    /// Serialized definition.
    pub definition: Value,
    /// Saving account.
    pub created_by: Uuid,
    /// When it was saved.
    pub created_at: DateTime<Utc>,
}

/// One referencing asset and the revision of the target it pins.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AnalyticsReferenceRow {
    /// The referencing asset at its current revision.
    #[sqlx(flatten)]
    pub asset: AnalyticsAssetRow,
    /// Pinned target revision.
    pub target_revision: i32,
}

/// One revision's content to store.
#[derive(Debug, Clone, Copy)]
pub struct NewRevision<'a> {
    /// Title.
    pub title: &'a str,
    /// Description.
    pub description: Option<&'a str>,
    /// Serialized definition.
    pub definition: &'a Value,
    /// Exact `(asset, revision)` pairs the definition pins.
    pub references: &'a [(Uuid, i32)],
    /// Saving account.
    pub created_by: Uuid,
}

/// A new asset's identity.
#[derive(Debug, Clone, Copy)]
pub struct NewAsset<'a> {
    /// Fresh asset identity.
    pub id: Uuid,
    /// `query`, `chart` or `dashboard`.
    pub kind: &'a str,
    /// Associated Service family.
    pub service_family: Option<&'a str>,
    /// Serialized provenance.
    pub provenance: Option<&'a Value>,
}

/// Insert one revision and its references.
///
/// # Errors
/// The database error when either write fails.
async fn insert_revision(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
    revision: i32,
    content: NewRevision<'_>,
) -> Result<(), SqlError> {
    sqlx::query(INSERT_REVISION_SQL)
        .bind(asset_id)
        .bind(revision)
        .bind(content.title)
        .bind(content.description)
        .bind(Json(content.definition))
        .bind(content.created_by)
        .execute(&mut **conn.transaction())
        .await?;
    if !content.references.is_empty() {
        let (ids, revisions): (Vec<Uuid>, Vec<i32>) = content.references.iter().copied().unzip();
        sqlx::query(INSERT_REFERENCES_SQL)
            .bind(asset_id)
            .bind(revision)
            .bind(ids)
            .bind(revisions)
            .execute(&mut **conn.transaction())
            .await?;
    }
    Ok(())
}

/// Create one asset at revision 1, maintained by its creator.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects a statement, including a
/// foreign-key violation for a reference to a revision that does not exist.
pub async fn insert_asset(
    conn: &mut TenantConn<'_>,
    asset: NewAsset<'_>,
    content: NewRevision<'_>,
) -> Result<(), SqlError> {
    sqlx::query(INSERT_ASSET_SQL)
        .bind(asset.id)
        .bind(asset.kind)
        .bind(asset.service_family)
        .bind(asset.provenance.map(Json))
        .bind(content.created_by)
        .execute(&mut **conn.transaction())
        .await?;
    insert_revision(conn, asset.id, 1, content).await
}

/// Append revision `base + 1` when `base` is still current and the asset is
/// not archived; `None` when it is not.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects a statement.
pub async fn append_revision(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
    base: i32,
    content: NewRevision<'_>,
) -> Result<Option<i32>, SqlError> {
    let advanced: Option<i32> = sqlx::query_scalar(ADVANCE_SQL)
        .bind(asset_id)
        .bind(base)
        .fetch_optional(&mut **conn.transaction())
        .await?;
    let Some(revision) = advanced else {
        return Ok(None);
    };
    insert_revision(conn, asset_id, revision, content).await?;
    Ok(Some(revision))
}

/// Read one asset with its current revision's text.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_asset(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<AnalyticsAssetRow>, SqlError> {
    Ok(sqlx::query_as(ASSET_SQL)
        .bind(id)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// List up to [`LIST_LIMIT`] assets, newest change first.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn list_analytics_assets(
    conn: &mut TenantConn<'_>,
    kind: Option<&str>,
    service_family: Option<&str>,
    include_archived: bool,
) -> Result<Vec<AnalyticsAssetRow>, SqlError> {
    Ok(sqlx::query_as(LIST_SQL)
        .bind(kind)
        .bind(service_family)
        .bind(include_archived)
        .bind(LIST_LIMIT)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// Read one revision.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_revision(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
    revision: i32,
) -> Result<Option<AnalyticsRevisionRow>, SqlError> {
    Ok(sqlx::query_as(REVISION_SQL)
        .bind(asset_id)
        .bind(revision)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// List one asset's revisions, newest first.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_revisions(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
) -> Result<Vec<AnalyticsRevisionRow>, SqlError> {
    Ok(sqlx::query_as(REVISIONS_SQL)
        .bind(asset_id)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// Assets whose current revision pins any revision of `target`.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_referencing(
    conn: &mut TenantConn<'_>,
    target: Uuid,
) -> Result<Vec<AnalyticsReferenceRow>, SqlError> {
    Ok(sqlx::query_as(REFERENCING_SQL)
        .bind(target)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// Archive one asset; `false` when it does not exist.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn archive_analytics_asset(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<bool, SqlError> {
    let result = sqlx::query(ARCHIVE_SQL)
        .bind(id)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Reassign one asset's maintainer; `false` when it does not exist.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn set_analytics_maintainer(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    maintainer: Uuid,
) -> Result<bool, SqlError> {
    let result = sqlx::query(SET_MAINTAINER_SQL)
        .bind(id)
        .bind(maintainer)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Whether one asset exists in the tenant, archived or not.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_asset_exists(conn: &mut TenantConn<'_>, id: Uuid) -> Result<bool, SqlError> {
    Ok(sqlx::query_scalar(EXISTS_SQL)
        .bind(id)
        .fetch_one(&mut **conn.transaction())
        .await?)
}

/// One asset at its current revision, then each saved query revision that
/// current revision of a chart pins, each with its own current revision's
/// text. Both branches are primary-key lookups.
const ASSET_QUERY_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    ", r.revision, r.title AS revision_title, r.description AS revision_description, \
       r.definition, r.created_by AS revision_created_by, r.created_at AS revision_created_at, \
       TRUE AS opened",
    asset_from!(),
    " WHERE a.id = $1
    UNION ALL
    SELECT ",
    asset_columns!(),
    ", p.revision, p.title, p.description, p.definition, p.created_by, p.created_at, FALSE",
    " FROM wyrd.analytics_assets o
      JOIN wyrd.analytics_asset_references x
        ON x.data_tenant_id = o.data_tenant_id AND x.asset_id = o.id
       AND x.revision = o.current_revision
      JOIN wyrd.analytics_assets a
        ON a.data_tenant_id = x.data_tenant_id AND a.id = x.target_id
      JOIN wyrd.analytics_asset_revisions r
        ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id
       AND r.revision = a.current_revision
      JOIN wyrd.analytics_asset_revisions p
        ON p.data_tenant_id = x.data_tenant_id AND p.asset_id = x.target_id
       AND p.revision = x.target_revision
     WHERE o.id = $1 AND o.kind = 'chart' AND a.kind = 'query'"
);

/// One asset with one of its revisions in full.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AnalyticsAssetRevisionRow {
    /// The asset, with its current revision's text.
    #[sqlx(flatten)]
    pub asset: AnalyticsAssetRow,
    /// The revision read: the current one, or the pinned one.
    pub revision: i32,
    /// That revision's title.
    pub revision_title: String,
    /// That revision's description.
    pub revision_description: Option<String>,
    /// That revision's serialized definition.
    pub definition: Value,
    /// The account that saved that revision.
    pub revision_created_by: Uuid,
    /// When that revision was saved.
    pub revision_created_at: DateTime<Utc>,
    /// True for the asset that was opened, false for a query it pins.
    pub opened: bool,
}

/// Read one asset at its current revision and, when that revision is a
/// chart pinning saved query revisions, each pinned query revision, in one
/// statement.
///
/// The opened asset comes first; a missing asset returns no rows. The
/// caller decides access to every returned asset itself.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_asset_query(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Vec<AnalyticsAssetRevisionRow>, SqlError> {
    Ok(sqlx::query_as(ASSET_QUERY_SQL)
        .bind(id)
        .fetch_all(&mut **conn.transaction())
        .await?)
}
