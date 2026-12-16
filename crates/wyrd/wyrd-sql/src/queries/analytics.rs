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

/// Columns of one pinned revision, `NULL` when the pin names none.
macro_rules! pinned_columns {
    () => {
        ", p.revision AS pinned_revision, p.title AS pinned_title, \
         p.description AS pinned_description, p.definition AS pinned_definition, \
         p.created_by AS pinned_created_by, p.created_at AS pinned_created_at"
    };
}

/// Create one asset at revision 1 with its first revision and references,
/// in one statement; answers the shared creation instant.
const INSERT_ASSET_SQL: &str = r"
WITH asset AS (
    INSERT INTO wyrd.analytics_assets
        (data_tenant_id, id, kind, current_revision, service_family, provenance, created_by, maintainer)
    VALUES (wyrd.current_tenant(), $1, $2, 1, $3, $4, $5, $5)
    RETURNING created_at
), revision AS (
    INSERT INTO wyrd.analytics_asset_revisions
        (data_tenant_id, asset_id, revision, title, description, definition, created_by)
    VALUES (wyrd.current_tenant(), $1, 1, $6, $7, $8, $5)
    RETURNING created_at
), refs AS (
    INSERT INTO wyrd.analytics_asset_references
        (data_tenant_id, asset_id, revision, target_id, target_revision)
    SELECT wyrd.current_tenant(), $1, 1, t.id, t.revision
      FROM unnest($9::uuid[], $10::integer[]) AS t(id, revision)
    ON CONFLICT DO NOTHING
)
SELECT asset.created_at FROM asset, revision
";

/// Advance the current revision only from the editor's base, inserting the
/// new revision and its references in the same statement; no row when the
/// base is stale or the asset archived.
const APPEND_SQL: &str = r"
WITH advanced AS (
    UPDATE wyrd.analytics_assets
       SET current_revision = current_revision + 1, updated_at = statement_timestamp()
     WHERE id = $1 AND current_revision = $2 AND archived_at IS NULL
    RETURNING current_revision, updated_at
), revision AS (
    INSERT INTO wyrd.analytics_asset_revisions
        (data_tenant_id, asset_id, revision, title, description, definition, created_by)
    SELECT wyrd.current_tenant(), $1, current_revision, $3, $4, $5, $6 FROM advanced
    RETURNING revision, created_at
), refs AS (
    INSERT INTO wyrd.analytics_asset_references
        (data_tenant_id, asset_id, revision, target_id, target_revision)
    SELECT wyrd.current_tenant(), $1, advanced.current_revision, t.id, t.revision
      FROM advanced, unnest($7::uuid[], $8::integer[]) AS t(id, revision)
    ON CONFLICT DO NOTHING
)
SELECT revision.revision, revision.created_at, advanced.updated_at FROM revision, advanced
";

/// Read one asset with its current revision's text and one of its revisions,
/// the current one when `$2` is `NULL`.
const ASSET_AT_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    pinned_columns!(),
    ", COALESCE($2, a.current_revision) AS requested_revision",
    asset_from!(),
    " LEFT JOIN wyrd.analytics_asset_revisions p
        ON p.data_tenant_id = a.data_tenant_id AND p.asset_id = a.id
       AND p.revision = COALESCE($2, a.current_revision)
     WHERE a.id = $1"
);

/// Read every distinct pinned `(asset, revision)` with its asset and current
/// text, by the primary keys.
const PINS_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    pinned_columns!(),
    ", k.revision AS requested_revision",
    " FROM unnest($1::uuid[], $2::integer[]) AS k(id, revision)
      JOIN wyrd.analytics_assets a ON a.id = k.id
      JOIN wyrd.analytics_asset_revisions r
        ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id
       AND r.revision = a.current_revision
      LEFT JOIN wyrd.analytics_asset_revisions p
        ON p.data_tenant_id = a.data_tenant_id AND p.asset_id = a.id
       AND p.revision = k.revision"
);

/// The family's most recently saved active dashboard with its current
/// definition, by the family listing index.
const LATEST_FAMILY_DASHBOARD_SQL: &str = concat!(
    "SELECT ",
    asset_columns!(),
    pinned_columns!(),
    ", a.current_revision AS requested_revision",
    asset_from!(),
    " JOIN wyrd.analytics_asset_revisions p
        ON p.data_tenant_id = a.data_tenant_id AND p.asset_id = a.id
       AND p.revision = a.current_revision
     WHERE a.service_family = $1 AND a.kind = 'dashboard' AND a.archived_at IS NULL
     ORDER BY a.updated_at DESC, a.id DESC
     LIMIT 1"
);

/// One page of an asset's revision summaries, newest first, before revision
/// `$2` when it is not `NULL`, by the revision primary key.
const REVISIONS_SQL: &str = r"
SELECT revision, title, created_by, created_at
  FROM wyrd.analytics_asset_revisions
 WHERE asset_id = $1
   AND ($2::integer IS NULL OR revision < $2)
 ORDER BY revision DESC
 LIMIT $3
";

/// Which referencing assets the caller may read, as `$2`–`$6`: maintained
/// by `$2`, every asset when `$3`, a granted id in `$4`, or associated with
/// a Service family, every one when `$5` or one in `$6`. Exact, not a
/// superset: the server derives each binding from the caller's authority.
macro_rules! readable_referrer {
    () => {
        "(a.maintainer = $2 OR $3::boolean OR a.id = ANY($4::uuid[]) \
          OR (a.service_family IS NOT NULL \
              AND ($5::boolean OR a.service_family = ANY($6::text[]))))"
    };
}

/// One page of readable references to `$1` from current revisions, by
/// referencing asset id and pinned revision, after `($7, $8)` when they are
/// not `NULL`.
const REFERENCES_SQL: &str = concat!(
    "SELECT a.id, a.kind, a.current_revision, a.maintainer, a.service_family, r.title, \
            x.target_revision
       FROM wyrd.analytics_asset_references x
       JOIN wyrd.analytics_assets a
         ON a.data_tenant_id = x.data_tenant_id AND a.id = x.asset_id
        AND a.current_revision = x.revision
       JOIN wyrd.analytics_asset_revisions r
         ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id
        AND r.revision = a.current_revision
      WHERE x.target_id = $1
        AND ",
    readable_referrer!(),
    "
        AND ($7::uuid IS NULL OR (a.id, x.target_revision) > ($7, $8::integer))
      ORDER BY a.id, x.target_revision
      LIMIT $9"
);

/// References to `$1` from current revisions of assets the caller cannot
/// read, one per pinned revision, over the whole collection.
const HIDDEN_REFERENCES_SQL: &str = concat!(
    "SELECT count(*)
       FROM wyrd.analytics_asset_references x
       JOIN wyrd.analytics_assets a
         ON a.data_tenant_id = x.data_tenant_id AND a.id = x.asset_id
        AND a.current_revision = x.revision
      WHERE x.target_id = $1
        AND NOT ",
    readable_referrer!()
);

/// Archive one asset; an archived asset stays archived.
const ARCHIVE_SQL: &str = r"
UPDATE wyrd.analytics_assets
   SET archived_at = COALESCE(archived_at, statement_timestamp())
 WHERE id = $1
RETURNING archived_at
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

/// One asset joined to its current text and to one pinned revision.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AnalyticsPinRow {
    /// The asset at its current revision.
    #[sqlx(flatten)]
    pub asset: AnalyticsAssetRow,
    /// The revision number asked for.
    pub requested_revision: i32,
    /// Pinned revision number; `None` when the asset has no such revision.
    pub pinned_revision: Option<i32>,
    /// Pinned revision title.
    pub pinned_title: Option<String>,
    /// Pinned revision description.
    pub pinned_description: Option<String>,
    /// Pinned revision's serialized definition.
    pub pinned_definition: Option<Value>,
    /// Account that saved the pinned revision.
    pub pinned_created_by: Option<Uuid>,
    /// When the pinned revision was saved.
    pub pinned_created_at: Option<DateTime<Utc>>,
}

impl AnalyticsPinRow {
    /// The pinned revision, or `None` when the asset has no such revision.
    #[must_use]
    pub fn pinned(&self) -> Option<AnalyticsRevisionRow> {
        Some(AnalyticsRevisionRow {
            revision: self.pinned_revision?,
            title: self.pinned_title.clone()?,
            description: self.pinned_description.clone(),
            definition: self.pinned_definition.clone()?,
            created_by: self.pinned_created_by?,
            created_at: self.pinned_created_at?,
        })
    }
}

/// Which assets one list page reads.
#[derive(Debug, Clone, Copy)]
pub struct AssetListFilter<'a> {
    /// Only this kind.
    pub kind: Option<&'a str>,
    /// Only this Service family.
    pub service_family: Option<&'a str>,
    /// Include archived assets.
    pub include_archived: bool,
    /// Only assets saved before this `(updated_at, id)` in list order.
    pub after: Option<(DateTime<Utc>, Uuid)>,
    /// Only assets the caller may possibly read; every asset when `None`.
    pub visible: Option<Visible<'a>>,
    /// Most rows to return.
    pub limit: i64,
}

/// A superset of the assets one caller may read: the caller decides exact
/// access on each returned row.
#[derive(Debug, Clone, Copy)]
pub struct Visible<'a> {
    /// The caller, as maintainer.
    pub maintainer: Uuid,
    /// Assets the caller holds a grant at.
    pub granted: &'a [Uuid],
    /// Service families whose associated assets the caller may read; every
    /// associated asset when `None`.
    pub families: Option<&'a [String]>,
}

/// One revision without its definition.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AnalyticsRevisionSummaryRow {
    /// Revision number.
    pub revision: i32,
    /// Title.
    pub title: String,
    /// Saving account.
    pub created_by: Uuid,
    /// When it was saved.
    pub created_at: DateTime<Utc>,
}

/// The referencing assets one caller may read, decided by the server from
/// the caller's current authority before the read; see
/// [`analytics_references`].
#[derive(Debug, Clone, Copy)]
pub struct ReadableReferrers<'a> {
    /// The caller, as maintainer.
    pub maintainer: Uuid,
    /// The caller reads every asset.
    pub every_asset: bool,
    /// Assets the caller may read by an asset grant.
    pub assets: &'a [Uuid],
    /// The caller reads every Service-associated asset.
    pub every_family: bool,
    /// Service families whose associated assets the caller may read.
    pub families: &'a [String],
}

/// One readable reference: the referencing asset at its current revision
/// and the revision of the target it pins.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AnalyticsReferenceRow {
    /// Referencing asset.
    pub id: Uuid,
    /// `query`, `chart` or `dashboard`.
    pub kind: String,
    /// Its current revision, which holds the reference.
    pub current_revision: i32,
    /// Its maintainer.
    pub maintainer: Uuid,
    /// Its associated Service family, if any.
    pub service_family: Option<String>,
    /// Current revision title.
    pub title: String,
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

/// The references of `content` as parallel id and revision arrays.
fn reference_arrays(content: &NewRevision<'_>) -> (Vec<Uuid>, Vec<i32>) {
    content.references.iter().copied().unzip()
}

/// Create one asset at revision 1, maintained by its creator, with its
/// first revision and references, in one statement. Returns the creation
/// instant, which is also its `updated_at` and the revision's `created_at`.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the statement, including a
/// foreign-key violation for a reference to a revision that does not exist.
pub async fn insert_asset(
    conn: &mut TenantConn<'_>,
    asset: NewAsset<'_>,
    content: NewRevision<'_>,
) -> Result<DateTime<Utc>, SqlError> {
    let (ids, revisions) = reference_arrays(&content);
    Ok(sqlx::query_scalar(INSERT_ASSET_SQL)
        .bind(asset.id)
        .bind(asset.kind)
        .bind(asset.service_family)
        .bind(asset.provenance.map(Json))
        .bind(content.created_by)
        .bind(content.title)
        .bind(content.description)
        .bind(Json(content.definition))
        .bind(ids)
        .bind(revisions)
        .fetch_one(&mut **conn.transaction())
        .await?)
}

/// One appended revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct AppendedRevision {
    /// The new current revision.
    pub revision: i32,
    /// When it was saved; also the asset's new `updated_at`.
    pub created_at: DateTime<Utc>,
    /// The asset's new `updated_at`.
    pub updated_at: DateTime<Utc>,
}

/// Append revision `base + 1` with its references when `base` is still
/// current and the asset is not archived, in one statement; `None` when it
/// is not.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the statement.
pub async fn append_revision(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
    base: i32,
    content: NewRevision<'_>,
) -> Result<Option<AppendedRevision>, SqlError> {
    let (ids, revisions) = reference_arrays(&content);
    Ok(sqlx::query_as(APPEND_SQL)
        .bind(asset_id)
        .bind(base)
        .bind(content.title)
        .bind(content.description)
        .bind(Json(content.definition))
        .bind(content.created_by)
        .bind(ids)
        .bind(revisions)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// Read one asset with its current text and its revision `revision`, the
/// current one when `None`, in one statement.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_asset_at(
    conn: &mut TenantConn<'_>,
    id: Uuid,
    revision: Option<i32>,
) -> Result<Option<AnalyticsPinRow>, SqlError> {
    Ok(sqlx::query_as(ASSET_AT_SQL)
        .bind(id)
        .bind(revision)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// Read every pinned `(asset, revision)` in one statement; an asset that
/// does not exist in the tenant returns no row. Callers pass distinct pins.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_pins(
    conn: &mut TenantConn<'_>,
    pins: &[(Uuid, i32)],
) -> Result<Vec<AnalyticsPinRow>, SqlError> {
    if pins.is_empty() {
        return Ok(Vec::new());
    }
    let (ids, revisions): (Vec<Uuid>, Vec<i32>) = pins.iter().copied().unzip();
    Ok(sqlx::query_as(PINS_SQL)
        .bind(ids)
        .bind(revisions)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// The family's most recently saved active dashboard with its current
/// definition as the pinned revision.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn latest_family_dashboard(
    conn: &mut TenantConn<'_>,
    family: &str,
) -> Result<Option<AnalyticsPinRow>, SqlError> {
    Ok(sqlx::query_as(LATEST_FAMILY_DASHBOARD_SQL)
        .bind(family)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// One page of assets in list order, most recently saved first, as one
/// statement whose predicates are only the filters given, so it walks the
/// tenant-leading `(kind, updated_at, id)` or family listing index.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn list_analytics_assets(
    conn: &mut TenantConn<'_>,
    filter: AssetListFilter<'_>,
) -> Result<Vec<AnalyticsAssetRow>, SqlError> {
    Ok(list_query(filter)
        .build_query_as()
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// The listing statement for `filter`, binding in order: kind, family,
/// cursor time and id, maintainer, grants, families, limit, each only when
/// the filter names it.
fn list_query(filter: AssetListFilter<'_>) -> sqlx::QueryBuilder<sqlx::Postgres> {
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(concat!(
        "SELECT ",
        asset_columns!(),
        asset_from!(),
        " WHERE TRUE"
    ));
    if let Some(kind) = filter.kind {
        query.push(" AND a.kind = ").push_bind(kind);
    }
    if let Some(family) = filter.service_family {
        query.push(" AND a.service_family = ").push_bind(family);
    }
    if !filter.include_archived {
        query.push(" AND a.archived_at IS NULL");
    }
    if let Some((updated_at, id)) = filter.after {
        query
            .push(" AND (a.updated_at, a.id) < (")
            .push_bind(updated_at)
            .push(", ")
            .push_bind(id)
            .push(")");
    }
    if let Some(visible) = filter.visible {
        query
            .push(" AND (a.maintainer = ")
            .push_bind(visible.maintainer)
            .push(" OR a.id = ANY(")
            .push_bind(visible.granted)
            .push(")");
        match visible.families {
            None => {
                query.push(" OR a.service_family IS NOT NULL");
            }
            Some([]) => {}
            Some(families) => {
                query
                    .push(" OR a.service_family = ANY(")
                    .push_bind(families)
                    .push(")");
            }
        }
        query.push(")");
    }
    query
        .push(" ORDER BY a.updated_at DESC, a.id DESC LIMIT ")
        .push_bind(filter.limit);
    query
}

/// One page of at most `limit` of an asset's revisions, newest first,
/// before `before` when given.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_revisions(
    conn: &mut TenantConn<'_>,
    asset_id: Uuid,
    before: Option<i32>,
    limit: i64,
) -> Result<Vec<AnalyticsRevisionSummaryRow>, SqlError> {
    Ok(sqlx::query_as(REVISIONS_SQL)
        .bind(asset_id)
        .bind(before)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// One page of at most `limit` references to `target` from current
/// revisions of assets `readable` admits, ordered by referencing asset id
/// and pinned revision, after `after` when given.
///
/// Visibility is a predicate of the read, so a page holds only readable
/// references however many unreadable ones precede them.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_references(
    conn: &mut TenantConn<'_>,
    target: Uuid,
    readable: ReadableReferrers<'_>,
    after: Option<(Uuid, i32)>,
    limit: i64,
) -> Result<Vec<AnalyticsReferenceRow>, SqlError> {
    Ok(sqlx::query_as(REFERENCES_SQL)
        .bind(target)
        .bind(readable.maintainer)
        .bind(readable.every_asset)
        .bind(readable.assets)
        .bind(readable.every_family)
        .bind(readable.families)
        .bind(after.map(|(id, _)| id))
        .bind(after.map(|(_, revision)| revision))
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// How many references to `target` from current revisions of assets
/// `readable` does not admit, one per pinned revision.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn analytics_hidden_references(
    conn: &mut TenantConn<'_>,
    target: Uuid,
    readable: ReadableReferrers<'_>,
) -> Result<i64, SqlError> {
    Ok(sqlx::query_scalar(HIDDEN_REFERENCES_SQL)
        .bind(target)
        .bind(readable.maintainer)
        .bind(readable.every_asset)
        .bind(readable.assets)
        .bind(readable.every_family)
        .bind(readable.families)
        .fetch_one(&mut **conn.transaction())
        .await?)
}

/// Archive one asset, answering its archive instant; `None` when it does
/// not exist.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn archive_analytics_asset(
    conn: &mut TenantConn<'_>,
    id: Uuid,
) -> Result<Option<DateTime<Utc>>, SqlError> {
    Ok(sqlx::query_scalar::<_, Option<DateTime<Utc>>>(ARCHIVE_SQL)
        .bind(id)
        .fetch_optional(&mut **conn.transaction())
        .await?
        .flatten())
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

/// The dashboard one principal selected for Home in the current tenant, by
/// the selection's primary key.
const HOME_SELECTION_SQL: &str = r"
SELECT dashboard_id FROM wyrd.analytics_home_selections WHERE principal_id = $1
";

/// Point one principal's Home at one dashboard; a later selection replaces
/// the earlier one.
const SELECT_HOME_SQL: &str = r"
INSERT INTO wyrd.analytics_home_selections (data_tenant_id, principal_id, dashboard_id)
VALUES (wyrd.current_tenant(), $1, $2)
ON CONFLICT (data_tenant_id, principal_id)
DO UPDATE SET dashboard_id = EXCLUDED.dashboard_id
";

/// Clear one principal's Home selection.
const RESET_HOME_SQL: &str = r"
DELETE FROM wyrd.analytics_home_selections WHERE principal_id = $1
";

/// The dashboard `principal` selected for Home in this tenant, `None` when
/// Home shows its built-in starters. One primary-key point read; RLS binds
/// the tenant.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn home_selection(
    conn: &mut TenantConn<'_>,
    principal: Uuid,
) -> Result<Option<Uuid>, SqlError> {
    Ok(sqlx::query_scalar(HOME_SELECTION_SQL)
        .bind(principal)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// Select `dashboard` for `principal`'s Home in this tenant, replacing any
/// earlier selection. The caller has already decided the dashboard may be
/// selected; the composite foreign key refuses an asset of another tenant.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn select_home(
    conn: &mut TenantConn<'_>,
    principal: Uuid,
    dashboard: Uuid,
) -> Result<(), SqlError> {
    sqlx::query(SELECT_HOME_SQL)
        .bind(principal)
        .bind(dashboard)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

/// Clear `principal`'s Home selection in this tenant; nothing else changes,
/// and a principal with no selection is already reset.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn reset_home(conn: &mut TenantConn<'_>, principal: Uuid) -> Result<(), SqlError> {
    sqlx::query(RESET_HOME_SQL)
        .bind(principal)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(())
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        AssetListFilter, HIDDEN_REFERENCES_SQL, HOME_SELECTION_SQL, LATEST_FAMILY_DASHBOARD_SQL,
        REFERENCES_SQL, RESET_HOME_SQL, REVISIONS_SQL, SELECT_HOME_SQL, Visible, list_query,
    };

    /// Seed 60,000 assets of every kind across 50 Service families and
    /// none, each with its current revision, after analyzing the tables
    /// empty, so the statistics are stale as on a tenant that filled after
    /// its last analyze.
    ///
    /// # Panics
    /// Panics when analyzing, seeding, or committing fails.
    async fn seed(fixture: &PgFixture) {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query("ANALYZE wyrd.analytics_assets, wyrd.analytics_asset_revisions")
            .execute(&superuser)
            .await
            .expect("empty tables analyze");
        let mut seed = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips foreign keys");
        let tenant = fixture.data_tenant_id().as_uuid();
        sqlx::query(
            "INSERT INTO wyrd.analytics_assets (data_tenant_id, id, kind, current_revision,
                 service_family, created_by, maintainer, updated_at)
             SELECT $1, gen_random_uuid(), (ARRAY['query', 'chart', 'dashboard'])[g % 3 + 1], 1,
                    CASE WHEN g % 2 = 0 THEN 'family-' || g % 50 END, $2, $2,
                    now() - g * INTERVAL '1 second'
               FROM generate_series(1, 60000) AS g",
        )
        .bind(tenant)
        .bind(Uuid::now_v7())
        .execute(&mut *seed)
        .await
        .expect("assets seed");
        sqlx::query(
            "INSERT INTO wyrd.analytics_asset_revisions (data_tenant_id, asset_id, revision,
                 title, definition, created_by)
             SELECT data_tenant_id, id, 1, 'asset', '{}', created_by
               FROM wyrd.analytics_assets WHERE data_tenant_id = $1",
        )
        .bind(tenant)
        .execute(&mut *seed)
        .await
        .expect("revisions seed");
        seed.commit().await.expect("seed commits");
    }

    /// Every node of `plan` with the node types and the index each read of
    /// `analytics_assets` uses.
    fn nodes(plan: &Value) -> (Vec<Value>, Vec<Value>) {
        let (mut types, mut indexes) = (Vec::new(), Vec::new());
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            types.push(node["Node Type"].clone());
            if node["Relation Name"] == "analytics_assets" {
                indexes.push(node["Index Name"].clone());
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        (types, indexes)
    }

    /// A library page, a Service family page and the latest family
    /// dashboard walk their listing index in list order: no read of
    /// `analytics_assets` other than through it and no sort, however many
    /// assets of other kinds and families the tenant holds.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan sorts or reads assets other than through its listing index.
    #[tokio::test]
    async fn listings_walk_their_index_in_order_however_large_the_tenant() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        seed(&fixture).await;
        let caller = Uuid::now_v7();
        let granted = [Uuid::now_v7()];
        // A caller reading no family's assets binds no family list.
        let families: [String; 0] = [];
        let visible = Some(Visible {
            maintainer: caller,
            granted: &granted,
            families: Some(&families),
        });
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        for (family, index) in [
            (None, "analytics_assets_listing"),
            (Some("family-4"), "analytics_assets_family_listing"),
        ] {
            let sql = list_query(AssetListFilter {
                kind: Some("dashboard"),
                service_family: family,
                include_archived: false,
                after: None,
                visible,
                limit: 101,
            })
            .sql();
            let explain = format!("EXPLAIN (FORMAT JSON) {}", sql.as_str());
            let mut query =
                sqlx::query_as::<_, (Json<Value>,)>(AssertSqlSafe(explain)).bind("dashboard");
            if let Some(family) = family {
                query = query.bind(family);
            }
            let (Json(plan),) = query
                .bind(caller)
                .bind(&granted[..])
                .bind(101_i64)
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("listing explains");
            let (types, indexes) = nodes(&plan);
            assert!(!types.contains(&Value::from("Sort")), "{plan}");
            assert_eq!(indexes, [Value::from(index)], "{plan}");
        }
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {LATEST_FAMILY_DASHBOARD_SQL}"
        )))
        .bind("family-4")
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("latest family dashboard explains");
        let (types, indexes) = nodes(&plan);
        assert!(!types.contains(&Value::from("Sort")), "{plan}");
        assert_eq!(
            indexes,
            [Value::from("analytics_assets_family_listing")],
            "{plan}"
        );
    }

    /// Point each principal's Home selection through the stored statements:
    /// an upsert replaces only that principal's row and is idempotent, the
    /// read is a primary-key point lookup, another tenant can neither see
    /// the row nor point at this tenant's dashboard, and hard deletion of
    /// the dashboard clears the pointer.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a statement fails, or a
    /// selection leaks across principals or tenants.
    #[tokio::test]
    async fn home_selections_are_per_principal_and_tenant() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let other_tenant = fixture
            .seed_additional_tenant("home-other")
            .await
            .expect("second tenant");
        let (alice, bob, dashboard) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query(
            "INSERT INTO wyrd.analytics_assets (data_tenant_id, id, kind, current_revision,
                 created_by, maintainer)
             VALUES ($1, $2, 'dashboard', 1, $3, $3)",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(dashboard)
        .bind(alice)
        .execute(&superuser)
        .await
        .expect("dashboard seeds");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        for principal in [alice, alice, bob] {
            sqlx::query(SELECT_HOME_SQL)
                .bind(principal)
                .bind(dashboard)
                .execute(&mut **conn.transaction())
                .await
                .expect("select is idempotent");
        }
        sqlx::query(RESET_HOME_SQL)
            .bind(alice)
            .execute(&mut **conn.transaction())
            .await
            .expect("reset");
        let selected =
            |principal| sqlx::query_scalar::<_, Uuid>(HOME_SELECTION_SQL).bind(principal);
        assert_eq!(
            selected(alice)
                .fetch_optional(&mut **conn.transaction())
                .await
                .expect("read"),
            None
        );
        assert_eq!(
            selected(bob)
                .fetch_optional(&mut **conn.transaction())
                .await
                .expect("read"),
            Some(dashboard),
            "reset clears only the caller's row"
        );
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {HOME_SELECTION_SQL}"
        )))
        .bind(bob)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("selection explains");
        assert_eq!(
            plan[0]["Plan"]["Index Name"],
            Value::from("analytics_home_selections_pkey"),
            "{plan}"
        );
        conn.commit().await.expect("commit");

        let mut other = fixture
            .tenant_conn_for(other_tenant)
            .await
            .expect("other tenant connection");
        assert_eq!(
            selected(bob)
                .fetch_optional(&mut **other.transaction())
                .await
                .expect("read"),
            None,
            "another tenant sees no selection of the same principal"
        );
        sqlx::query(SELECT_HOME_SQL)
            .bind(bob)
            .bind(dashboard)
            .execute(&mut **other.transaction())
            .await
            .expect_err("another tenant cannot point at this tenant's dashboard");
        drop(other);

        sqlx::query("DELETE FROM wyrd.analytics_assets WHERE id = $1")
            .bind(dashboard)
            .execute(&superuser)
            .await
            .expect("hard delete");
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        assert_eq!(
            selected(bob)
                .fetch_optional(&mut **conn.transaction())
                .await
                .expect("read"),
            None,
            "hard deletion clears the pointer"
        );
    }

    /// Every `(node type, relation, index)` of `plan`.
    fn scans(plan: &Value) -> Vec<(Value, Value, Value)> {
        let mut found = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            found.push((
                node["Node Type"].clone(),
                node["Relation Name"].clone(),
                node["Index Name"].clone(),
            ));
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        found
    }

    /// A revision page walks the revision primary key backwards with no
    /// sort, and a reference page and the hidden count reach the target's
    /// references through the target index and each referrer by its primary
    /// key, never scanning a table, however many references other targets
    /// hold. The reference page orders only the target's own rows.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or
    /// a plan scans a table or reads other than through the intended index.
    #[tokio::test]
    async fn collections_reach_only_their_target_through_its_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query("ANALYZE wyrd.analytics_asset_references")
            .execute(&superuser)
            .await
            .expect("empty references analyze");
        seed(&fixture).await;
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut writes = superuser.begin().await.expect("seed transaction");
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *writes)
            .await
            .expect("seeding skips foreign keys");
        // Every asset pins one of 200 targets: 300 references each.
        let targets: Vec<Uuid> = (0..200).map(|_| Uuid::now_v7()).collect();
        sqlx::query(
            "INSERT INTO wyrd.analytics_asset_references
                 (data_tenant_id, asset_id, revision, target_id, target_revision)
             SELECT data_tenant_id, id, 1,
                    ($2::uuid[])[(row_number() OVER (ORDER BY id)) % 200 + 1], 1
               FROM wyrd.analytics_assets WHERE data_tenant_id = $1",
        )
        .bind(tenant)
        .bind(&targets)
        .execute(&mut *writes)
        .await
        .expect("references seed");
        let asset: Uuid = sqlx::query_scalar(
            "SELECT id FROM wyrd.analytics_assets WHERE data_tenant_id = $1 LIMIT 1",
        )
        .bind(tenant)
        .fetch_one(&mut *writes)
        .await
        .expect("an asset");
        writes.commit().await.expect("seed commits");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let explain = |sql: &str| AssertSqlSafe(format!("EXPLAIN (FORMAT JSON) {sql}"));
        let (Json(plan),): (Json<Value>,) = sqlx::query_as(explain(REVISIONS_SQL))
            .bind(asset)
            .bind(Some(40_i32))
            .bind(51_i64)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("revisions explain");
        let found = scans(&plan);
        assert!(
            found
                .iter()
                .all(|(kind, ..)| kind != "Sort" && kind != "Seq Scan"),
            "{plan}"
        );
        assert!(
            found
                .iter()
                .any(|(_, _, index)| index == "analytics_asset_revisions_pkey"),
            "{plan}"
        );

        let caller = Uuid::now_v7();
        let granted = [Uuid::now_v7()];
        let families = ["family-4".to_owned()];
        for (sql, page) in [(REFERENCES_SQL, true), (HIDDEN_REFERENCES_SQL, false)] {
            let mut query = sqlx::query_as::<_, (Json<Value>,)>(explain(sql))
                .bind(targets[7])
                .bind(caller)
                .bind(false)
                .bind(&granted[..])
                .bind(false)
                .bind(&families[..]);
            if page {
                query = query.bind(Some(Uuid::nil())).bind(Some(1_i32)).bind(51_i64);
            }
            let (Json(plan),) = query
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("references explain");
            let found = scans(&plan);
            assert!(found.iter().all(|(kind, ..)| kind != "Seq Scan"), "{plan}");
            let indexes: Vec<&Value> = found.iter().map(|(_, _, index)| index).collect();
            assert!(
                indexes.contains(&&Value::from("analytics_asset_references_by_target")),
                "{plan}"
            );
            assert!(
                indexes.contains(&&Value::from("analytics_assets_pkey")),
                "{plan}"
            );
        }
    }
}
