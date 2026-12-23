//! Platform-scope reads over the tenant directory.
//!
//! `platform.tenants` is the admin-owned directory, not tenant data, so these
//! queries take the cross-tenant [`OperatorPool`] rather than a tenant
//! connection. Callers that go on to touch tenant data must open a
//! tenant-scoped connection for that work.

use sqlx::types::Uuid;
use wyrd_spec::DataTenantId;

use crate::row_types::platform::TenantRow;
use crate::{OperatorPool, SqlError};

/// List every live tenant id a background owner must service.
///
/// Suspended and deleted tenants are excluded: their durable state is frozen,
/// so a sweeper must not open work against them. The order is stable by tenant
/// id so repeated sweeps visit tenants in the same sequence.
///
/// The read runs on the admin-owned [`OperatorPool`] because the application
/// role is granted no read on `platform.tenants`: a sweep that listed tenants
/// on the RLS-enforced pool would be refused by Postgres and service nobody.
///
/// The directory always holds the [`DataTenantId::SYSTEM_OWNER`] system tenant.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the directory read, and
/// [`SqlError::InvalidDataTenantId`] when a stored id violates the Wyrd
/// UUIDv7 tenant-id contract.
pub async fn list_active_tenant_ids(
    directory: &OperatorPool,
) -> Result<Vec<DataTenantId>, SqlError> {
    let rows = sqlx::query_scalar::<_, Uuid>(
        "SELECT data_tenant_id
           FROM platform.tenants
          WHERE status = 'active'
            AND deleted_at IS NULL
          ORDER BY data_tenant_id",
    )
    .fetch_all(directory.pool())
    .await
    .map_err(SqlError::from)?;

    rows.into_iter()
        .map(DataTenantId::new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(SqlError::InvalidDataTenantId)
}

/// One page of active tenant ids in id order: from `$1` on, at most `$2`.
const ACTIVE_TENANT_PAGE_SQL: &str = "
    SELECT data_tenant_id
      FROM platform.tenants
     WHERE status = 'active'
       AND deleted_at IS NULL
       AND data_tenant_id >= $1
     ORDER BY data_tenant_id
     LIMIT $2";

/// List at most `limit` active tenant ids in id order, the first at or after
/// `from`, by one range scan of the primary key.
///
/// For a caller that visits a bounded part of the directory and varies where
/// it starts; a sweep that must reach every tenant uses
/// [`list_active_tenant_ids`].
///
/// # Errors
/// Same conditions as [`list_active_tenant_ids`].
pub async fn list_active_tenant_page(
    directory: &OperatorPool,
    from: DataTenantId,
    limit: i64,
) -> Result<Vec<DataTenantId>, SqlError> {
    sqlx::query_scalar::<_, Uuid>(ACTIVE_TENANT_PAGE_SQL)
        .bind(from.as_uuid())
        .bind(limit)
        .fetch_all(directory.pool())
        .await
        .map_err(SqlError::from)?
        .into_iter()
        .map(DataTenantId::new)
        .collect::<Result<_, _>>()
        .map_err(SqlError::InvalidDataTenantId)
}

/// Read the directory row for one tenant, including non-active states.
///
/// Callers that must decide whether a tenant may be acted on need to see
/// `suspended`, `failed`, and `provisioning` rather than have them filtered
/// out, so this deliberately does not narrow by status. A soft-deleted tenant
/// is excluded: its row survives only as history and nothing may act on it.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the directory read.
pub async fn tenant_by_id(
    directory: &OperatorPool,
    data_tenant_id: DataTenantId,
) -> Result<Option<TenantRow>, SqlError> {
    sqlx::query_as::<_, TenantRow>(
        "SELECT data_tenant_id, slug, display_name, status, plan,
                created_at, updated_at, deleted_at
           FROM platform.tenants
          WHERE data_tenant_id = $1 AND deleted_at IS NULL",
    )
    .bind(data_tenant_id.as_uuid())
    .fetch_optional(directory.pool())
    .await
    .map_err(SqlError::from)
}

/// Live tenants newest first after the tenant `$1` names, at most `$2` rows
/// (all when `NULL`), on the live-directory order index.
const LIST_TENANTS_SQL: &str = "
    SELECT data_tenant_id, slug, display_name, status, plan,
           created_at, updated_at, deleted_at
      FROM platform.tenants
     WHERE deleted_at IS NULL
       AND ($1::uuid IS NULL OR (created_at, data_tenant_id) < (
               SELECT a.created_at, a.data_tenant_id FROM platform.tenants a
                WHERE a.data_tenant_id = $1 AND a.deleted_at IS NULL))
     ORDER BY created_at DESC, data_tenant_id DESC
     LIMIT $2";

/// List the live tenant directory newest first, after the tenant `after`
/// names, up to `limit` rows or all of them when `None`: `(created_at,
/// data_tenant_id)` descending on the live-directory order index. An `after`
/// naming no live tenant reads an empty page.
///
/// Unlike [`list_active_tenant_ids`], which exists for background sweeps, this
/// is the administrative view: every lifecycle state is included because an
/// operator's first question about a tenant is usually why it is not active.
/// Soft-deleted rows stay hidden.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the directory read.
pub async fn list_tenants(
    directory: &OperatorPool,
    after: Option<DataTenantId>,
    limit: Option<i64>,
) -> Result<Vec<TenantRow>, SqlError> {
    sqlx::query_as::<_, TenantRow>(LIST_TENANTS_SQL)
        .bind(after.map(|id| id.as_uuid()))
        .bind(limit)
        .fetch_all(directory.pool())
        .await
        .map_err(SqlError::from)
}

/// Count the live tenants whose status is `active`, on the active-status
/// index.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects the count.
pub async fn count_active_tenants(directory: &OperatorPool) -> Result<i64, SqlError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM platform.tenants WHERE status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(directory.pool())
    .await
    .map_err(SqlError::from)
}

#[cfg(test)]
mod pg_tests {
    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use sqlx::types::{Json, Uuid};
    use wyrd_dev_fixtures::pg::PgFixture;

    use wyrd_spec::DataTenantId;

    use super::{ACTIVE_TENANT_PAGE_SQL, LIST_TENANTS_SQL, list_active_tenant_page};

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

    /// On the operator session, with 20,000 analyzed live and 2,000 deleted
    /// tenants, a directory page,
    /// first or continued, reads tenants newest first on the live-directory
    /// order index and the resume key by its primary key: no sequential scan
    /// and no sort.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, seeding or `EXPLAIN` fails, or a
    /// plan scans or sorts the directory.
    #[tokio::test]
    async fn tenant_pages_read_the_live_directory_in_index_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips triggers");
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants
                 (data_tenant_id, slug, display_name, status, created_at, deleted_at)
             SELECT gen_random_uuid(), format('plan-%s', g), 'Plan', 'active',
                    now() - g * interval '1 minute',
                    CASE WHEN g % 11 = 0 THEN now() END
               FROM generate_series(1, 22000) AS g
             RETURNING data_tenant_id",
        )
        .fetch_all(&mut *seed)
        .await
        .expect("tenants seed");
        sqlx::query("ANALYZE platform.tenants")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        // Explained on the operator pool, the role and session the directory
        // is read under in production, so its row policy is planned too.
        let mut conn = fixture
            .operator_pool()
            .pool()
            .acquire()
            .await
            .expect("operator conn");
        for after in [None, Some(ids[ids.len() / 2])] {
            let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {LIST_TENANTS_SQL}"
            )))
            .bind(after)
            .bind(101_i64)
            .fetch_one(&mut *conn)
            .await
            .expect("tenant page explains");
            let (types, scans) = shape(&plan);
            assert!(scans.is_empty(), "{plan}");
            assert!(!types.contains(&Value::from("Sort")), "{plan}");
        }
    }

    /// A page starts at its key, whether or not that tenant exists, holds at
    /// most its limit, and resumed from the directory's start covers each
    /// active tenant once; suspended and deleted ones are absent. With 20,000
    /// tenants a page seeks into the primary key, without a scan or a sort.
    ///
    /// # Panics
    /// Panics when the fixture, seeding, a page, or `EXPLAIN` fails, a page
    /// misses or repeats a tenant, or the plan reads the directory otherwise.
    #[tokio::test]
    async fn active_tenant_pages_seek_into_the_directory_in_index_order() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.acquire().await.expect("seed connection");
        sqlx::query("SET session_replication_role = replica")
            .execute(&mut *seed)
            .await
            .expect("seeding skips triggers");
        // Version-7 ids, as the directory requires: a time prefix, then the
        // version and variant bits over random ones.
        sqlx::query(
            "INSERT INTO platform.tenants
                 (data_tenant_id, slug, display_name, status, created_at, deleted_at)
             SELECT overlay(overlay(lpad(to_hex(1700000000000 + g), 12, '0')
                        || substr(md5(g::text), 1, 20) placing '7' from 13)
                        placing '8' from 17)::uuid,
                    format('page-%s', g), 'Page',
                    CASE WHEN g % 7 = 0 THEN 'suspended' ELSE 'active' END, now(),
                    CASE WHEN g % 11 = 0 THEN now() END
               FROM generate_series(1, 20000) AS g",
        )
        .execute(&mut *seed)
        .await
        .expect("tenants seed");
        sqlx::query("ANALYZE platform.tenants")
            .execute(&mut *seed)
            .await
            .expect("analyze");

        let expected: Vec<DataTenantId> = sqlx::query_scalar::<_, Uuid>(
            "SELECT data_tenant_id FROM platform.tenants
              WHERE status = 'active' AND deleted_at IS NULL ORDER BY data_tenant_id",
        )
        .fetch_all(&mut *seed)
        .await
        .expect("active tenants")
        .into_iter()
        .map(|id| DataTenantId::new(id).expect("a tenant id"))
        .collect();
        // Read on the operator pool, the role the directory is read under.
        let directory = &crate::OperatorPool::from(fixture.operator_pool().pool().clone());
        let last = expected.len() - 10;
        let page = |from, limit| list_active_tenant_page(directory, from, limit);
        let tail = page(expected[last], 100).await.expect("the last page");
        assert_eq!(tail, expected[last..]);
        let head = page(DataTenantId::SYSTEM_OWNER, 256).await;
        assert_eq!(head.expect("the first page"), expected[..256]);
        // Every seventh seeded tenant is suspended, so no active one has its id.
        let suspended: Uuid = sqlx::query_scalar(
            "SELECT data_tenant_id FROM platform.tenants WHERE slug = 'page-7000'",
        )
        .fetch_one(&mut *seed)
        .await
        .expect("a suspended tenant");
        let absent = DataTenantId::new(suspended).expect("a tenant id");
        let next = expected.partition_point(|id| *id < absent);
        let after = page(absent, 5).await.expect("a page from a gap");
        assert_eq!(after, expected[next..next + 5]);

        // Two-size StatementCapture: 1 row vs 50 rows must each execute 1 statement.
        for limit in [1_i64, 50_i64] {
            let (rows, stmts) =
                crate::queries::cards::lookup::pg_tests::capture(page(absent, limit)).await;
            let rows = rows.expect("bounded active tenant page");
            assert_eq!(rows.len(), usize::try_from(limit).expect("positive"));
            assert_eq!(
                stmts.len(),
                1,
                "list_active_tenant_page(limit={limit}) must execute 1 SQL statement: {stmts:?}"
            );
        }

        let (Json(plan),): (Json<Value>,) = sqlx::query_as(AssertSqlSafe(format!(
            "EXPLAIN (FORMAT JSON) {ACTIVE_TENANT_PAGE_SQL}"
        )))
        .bind(absent.as_uuid())
        .bind(256_i64)
        .fetch_one(directory.pool())
        .await
        .expect("active page explains");
        let (types, scans) = shape(&plan);
        let seek = plan.to_string();
        assert!(seek.contains("data_tenant_id >= "), "{plan}");
        assert!(seek.contains("tenants_pkey"), "{plan}");
        assert!(scans.is_empty(), "{plan}");
        assert!(!types.contains(&Value::from("Sort")), "{plan}");
    }
}
