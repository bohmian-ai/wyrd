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

/// Columns of a [`RumApplicationRow`].
macro_rules! application_columns {
    () => {
        "name, application_id, service_name, environments, created_at, updated_at"
    };
}

/// Columns of a [`RumSourceArtifactRow`].
macro_rules! artifact_columns {
    () => {
        "artifact_id, release, minified_path, debug_id, storage_path, size_bytes, sha256, \
         uploaded_at, deleted_at"
    };
}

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
    let sql = concat!(
        "INSERT INTO wyrd.rum_applications AS a
             (data_tenant_id, name, application_id, service_name, environments)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (data_tenant_id, name) DO UPDATE SET
             service_name = EXCLUDED.service_name,
             environments = EXCLUDED.environments,
             updated_at = statement_timestamp()
         RETURNING ",
        application_columns!()
    );
    sqlx::query_as::<_, RumApplicationRow>(sql)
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
    let sql = concat!(
        "SELECT ",
        application_columns!(),
        " FROM wyrd.rum_applications WHERE name = $1"
    );
    sqlx::query_as::<_, RumApplicationRow>(sql)
        .bind(name)
        .fetch_optional(&mut **conn.transaction())
        .await
}

/// One row of [`rum_application_page`]: a selector-page row, or the
/// separately selected application.
#[derive(Debug, Clone, FromRow)]
pub struct RumApplicationListed {
    /// True for the row read by name, false for a page row.
    pub selected: bool,
    /// The application.
    #[sqlx(flatten)]
    pub row: RumApplicationRow,
}

/// The statement of [`rum_application_page`] over `$4` readable families, or
/// over every family.
macro_rules! application_page {
    ($family:literal) => {
        concat!(
            "(SELECT false AS selected, ",
            application_columns!(),
            " FROM wyrd.rum_applications WHERE name > COALESCE($1, '')",
            $family,
            " ORDER BY name LIMIT $2) UNION ALL (SELECT true AS selected, ",
            application_columns!(),
            " FROM wyrd.rum_applications WHERE name = $3)"
        )
    };
}

/// [`rum_application_page`] over every Service family.
const APPLICATION_PAGE_SQL: &str = application_page!("");

/// [`rum_application_page`] over the `$4` Service families.
const APPLICATION_PAGE_FAMILIES_SQL: &str = application_page!(" AND service_name = ANY($4)");

/// Reads, in one statement, up to `limit` applications named after `after`
/// (by name, on the tenant/name key) and the application named `selected`.
///
/// `services` restricts page rows to those Service families before the
/// limit, through the tenant/Service/name index; `None` pages every family.
/// The selected row is read by its primary key whatever its family, so the
/// caller authorizes it. A `limit` of zero reads only the selected row.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_application_page(
    conn: &mut TenantConn<'_>,
    after: Option<&str>,
    limit: i64,
    services: Option<&[String]>,
    selected: Option<&str>,
) -> Result<Vec<RumApplicationListed>, Error> {
    let sql = if services.is_some() {
        APPLICATION_PAGE_FAMILIES_SQL
    } else {
        APPLICATION_PAGE_SQL
    };
    let query = sqlx::query_as::<_, RumApplicationListed>(sql)
        .bind(after)
        .bind(limit)
        .bind(selected);
    let query = match services {
        Some(services) => query.bind(services),
        None => query,
    };
    query.fetch_all(&mut **conn.transaction()).await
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

/// Claims `event_ids` for `batch_id` and returns the ids this batch owns,
/// each with the instant it was first accepted.
///
/// Purges receipts older than `window_seconds`, then inserts one receipt per
/// unclaimed event. An event already claimed by this same batch is returned
/// again with its original acceptance instant, so a retried batch re-selects
/// exactly its own events and restages identical rows; an event a different
/// batch claimed is omitted. The deadline is derived in SQL.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn claim_rum_events(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    batch_id: Uuid,
    event_ids: &[Uuid],
    window_seconds: i64,
) -> Result<Vec<(Uuid, DateTime<Utc>)>, Error> {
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
    sqlx::query_as(
        "SELECT event_id, accepted_at FROM wyrd.rum_event_receipts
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
/// Returns the new row and the ids of superseded artifacts, whose objects
/// the caller deletes after commit.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn replace_rum_source_artifact(
    conn: &mut TenantConn<'_>,
    write: RumSourceArtifactWrite<'_>,
) -> Result<(RumSourceArtifactRow, Vec<Uuid>), Error> {
    let superseded: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE wyrd.rum_source_artifacts
            SET deleted_at = statement_timestamp(), storage_path = NULL
          WHERE application_id = $1 AND deleted_at IS NULL
            AND ((release = $2 AND minified_path = $3) OR debug_id = $4)
         RETURNING artifact_id",
    )
    .bind(write.application_id)
    .bind(write.release)
    .bind(write.minified_path)
    .bind(write.debug_id)
    .fetch_all(&mut **conn.transaction())
    .await?;
    let sql = concat!(
        "INSERT INTO wyrd.rum_source_artifacts
             (data_tenant_id, application_id, artifact_id, release, minified_path, debug_id,
              storage_path, size_bytes, sha256)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING ",
        artifact_columns!()
    );
    let row = sqlx::query_as::<_, RumSourceArtifactRow>(sql)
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
    let sql = concat!(
        "SELECT ",
        artifact_columns!(),
        " FROM wyrd.rum_source_artifacts
          WHERE application_id = $1 AND deleted_at IS NULL
          ORDER BY uploaded_at DESC, artifact_id DESC"
    );
    sqlx::query_as::<_, RumSourceArtifactRow>(sql)
        .bind(application_id)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// The newest artifact, live or tombstoned, of one requested identity.
#[derive(Debug, Clone, FromRow)]
pub struct RumSourceArtifactMatch {
    /// The requested minified path, for a path identity.
    pub minified_path: Option<String>,
    /// The requested debug id, for a debug-id identity.
    pub debug_id: Option<Uuid>,
    /// The newest artifact with that identity.
    pub artifact_id: Uuid,
    /// Whether that artifact is a tombstone.
    pub deleted: bool,
}

/// The statement of [`rum_source_artifacts_current`]: `$1` application,
/// `$2` release, `$3` paths, `$4` debug ids.
const CURRENT_ARTIFACTS_SQL: &str =
    "SELECT p.path AS minified_path, NULL::uuid AS debug_id, a.artifact_id,
                a.deleted_at IS NOT NULL AS deleted
           FROM unnest($3::text[]) AS p(path)
           CROSS JOIN LATERAL (
               SELECT artifact_id, deleted_at FROM wyrd.rum_source_artifacts
                WHERE application_id = $1 AND release = $2 AND minified_path = p.path
                ORDER BY uploaded_at DESC, artifact_id DESC LIMIT 1) a
         UNION ALL
         SELECT NULL::text, d.id, a.artifact_id, a.deleted_at IS NOT NULL
           FROM unnest($4::uuid[]) AS d(id)
           CROSS JOIN LATERAL (
               SELECT artifact_id, deleted_at FROM wyrd.rum_source_artifacts
                WHERE application_id = $1 AND debug_id = d.id
                ORDER BY uploaded_at DESC, artifact_id DESC LIMIT 1) a";

/// Reads, in one statement, the newest artifact, live or tombstoned, of each
/// of `paths` under `release` and of each of `debug_ids`: at most one row per
/// requested identity, each an index probe that takes the first row of the
/// newest-first history index.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the query.
pub async fn rum_source_artifacts_current(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    release: &str,
    paths: &[String],
    debug_ids: &[Uuid],
) -> Result<Vec<RumSourceArtifactMatch>, Error> {
    sqlx::query_as::<_, RumSourceArtifactMatch>(CURRENT_ARTIFACTS_SQL)
        .bind(application_id)
        .bind(release)
        .bind(paths)
        .bind(debug_ids)
        .fetch_all(&mut **conn.transaction())
        .await
}

/// Tombstones one live artifact, whose object the caller deletes after
/// commit; `false` when no live artifact has that id.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
pub async fn delete_rum_source_artifact(
    conn: &mut TenantConn<'_>,
    application_id: Uuid,
    artifact_id: Uuid,
) -> Result<bool, Error> {
    let deleted = sqlx::query(
        "UPDATE wyrd.rum_source_artifacts
            SET deleted_at = statement_timestamp(), storage_path = NULL
          WHERE application_id = $1 AND artifact_id = $2 AND deleted_at IS NULL",
    )
    .bind(application_id)
    .bind(artifact_id)
    .execute(&mut **conn.transaction())
    .await?;
    Ok(deleted.rows_affected() == 1)
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::Json;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{
        APPLICATION_PAGE_FAMILIES_SQL, CURRENT_ARTIFACTS_SQL, RumApplicationListed,
        RumSourceArtifactMatch,
    };

    /// Registers application `name` of Service `service` in the fixture's
    /// tenant and returns its id.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn application(fixture: &PgFixture, name: &str, service: &str) -> Uuid {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query_scalar(
            "INSERT INTO wyrd.rum_applications
                 (data_tenant_id, name, application_id, service_name, environments)
             VALUES ($1, $2, gen_random_uuid(), $3, ARRAY['production'])
             RETURNING application_id",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(name)
        .bind(service)
        .fetch_one(&superuser)
        .await
        .expect("application inserts")
    }

    /// Superseded uploads seeded per identity, so a history scan would read
    /// thousands of rows where an index probe reads one.
    const HISTORY: i32 = 5_000;

    /// Every node of `plan` that reads `relation`, as its node type and index.
    fn reads(plan: &Value, relation: &str) -> Vec<(Value, Value)> {
        let mut reads = Vec::new();
        let mut nodes = vec![&plan[0]["Plan"]];
        while let Some(node) = nodes.pop() {
            if node["Relation Name"] == relation {
                reads.push((node["Node Type"].clone(), node["Index Name"].clone()));
            }
            nodes.extend(node["Plans"].as_array().into_iter().flatten());
        }
        assert!(!reads.is_empty(), "the plan reads no {relation}: {plan}");
        reads
    }

    /// Stack mapping reads the newest artifact of each requested identity in
    /// one statement, at most one row per identity however long its upload
    /// history, keeps a tombstoned newest row as deleted, and probes only
    /// the history indexes.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding, the read, or `EXPLAIN`
    /// fails, or the answer or plan differs.
    #[tokio::test]
    async fn current_artifacts_probe_one_newest_row_per_identity() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let application_id = application(&fixture, "shop", "shop").await;
        let (live, dead, debug) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let superuser = fixture.superuser_pool().expect("superuser pool");
        sqlx::query("ANALYZE wyrd.rum_source_artifacts")
            .execute(&superuser)
            .await
            .expect("empty table analyzes");
        // History of tombstones for app.js and the debug id, a live newest
        // app.js, and a tombstoned newest debug-id map.
        sqlx::query(
            "INSERT INTO wyrd.rum_source_artifacts
                 (data_tenant_id, application_id, artifact_id, release, minified_path, debug_id,
                  storage_path, size_bytes, sha256, uploaded_at, deleted_at)
             SELECT $1, $2, gen_random_uuid(), '1.0.0', CASE WHEN g % 2 = 0 THEN '/app.js' END,
                    CASE WHEN g % 2 = 1 THEN $3 END, NULL, 1, repeat('0', 64),
                    now() - make_interval(secs => g), now()
               FROM generate_series(1, $4) AS g
             UNION ALL
             SELECT $1, $2, $5, '1.0.0', '/app.js', NULL, 'live', 1, repeat('0', 64), now(), NULL
             UNION ALL
             SELECT $1, $2, $6, '2.0.0', NULL, $3, NULL, 1, repeat('0', 64), now(), now()",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .bind(application_id)
        .bind(debug)
        .bind(HISTORY * 2)
        .bind(live)
        .bind(dead)
        .execute(&superuser)
        .await
        .expect("history seeds");

        let paths = vec!["/app.js".to_owned(), "/other.js".to_owned()];
        let debug_ids = vec![debug, Uuid::now_v7()];
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let mut found: Vec<(Option<String>, Option<Uuid>, Uuid, bool)> =
            sqlx::query_as::<_, RumSourceArtifactMatch>(CURRENT_ARTIFACTS_SQL)
                .bind(application_id)
                .bind("1.0.0")
                .bind(&paths)
                .bind(&debug_ids)
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("current artifacts read")
                .into_iter()
                .map(|row| {
                    (
                        row.minified_path,
                        row.debug_id,
                        row.artifact_id,
                        row.deleted,
                    )
                })
                .collect();
        found.sort();
        assert_eq!(
            found,
            [
                (None, Some(debug), dead, true),
                (Some("/app.js".to_owned()), None, live, false),
            ]
        );

        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {CURRENT_ARTIFACTS_SQL}"
        )))
        .bind(application_id)
        .bind("1.0.0")
        .bind(&paths)
        .bind(&debug_ids)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("read explains");
        for (node, index) in reads(&plan, "rum_source_artifacts") {
            assert!(
                node == "Index Scan"
                    && matches!(
                        index.as_str(),
                        Some(
                            "rum_source_artifacts_path_history_idx"
                                | "rum_source_artifacts_debug_history_idx"
                        )
                    ),
                "{node} via {index} in {plan}"
            );
        }
    }

    /// The selector page and the selected application are one statement:
    /// the page holds at most its limit of the readable families' rows,
    /// filtered before the limit, and the selected application arrives
    /// whatever its family or page.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or the read fails, or
    /// the page differs.
    #[tokio::test]
    async fn application_page_filters_families_before_its_limit() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        for index in 0..30 {
            let service = if index % 3 == 0 { "readable" } else { "denied" };
            application(&fixture, &format!("app-{index:02}"), service).await;
        }
        let readable = vec!["readable".to_owned()];
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let page = |after: Option<&'static str>, limit: i64, selected: Option<&'static str>| {
            sqlx::query_as::<_, RumApplicationListed>(APPLICATION_PAGE_FAMILIES_SQL)
                .bind(after)
                .bind(limit)
                .bind(selected)
                .bind(readable.clone())
        };
        let rows = page(None, 4, Some("app-29"))
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("page reads");
        let names: Vec<(bool, String)> = rows
            .into_iter()
            .map(|listed| (listed.selected, listed.row.name))
            .collect();
        assert_eq!(
            names,
            [
                (false, "app-00".to_owned()),
                (false, "app-03".to_owned()),
                (false, "app-06".to_owned()),
                (false, "app-09".to_owned()),
                (true, "app-29".to_owned()),
            ]
        );
        let next = page(Some("app-09"), 0, None)
            .fetch_all(&mut **conn.transaction())
            .await
            .expect("empty page reads");
        assert!(next.is_empty(), "a zero limit reads no page rows");

        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {APPLICATION_PAGE_FAMILIES_SQL}"
        )))
        .bind(None::<String>)
        .bind(4_i64)
        .bind("app-29")
        .bind(&readable)
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("page explains");
        for (node, _) in reads(&plan, "rum_applications") {
            assert_ne!(node, "Seq Scan", "{plan}");
        }
    }
}
