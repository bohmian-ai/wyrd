//! Removal of one deleted tenant's Bifrost catalog and coordination rows.
//!
//! Every Bifrost table of the tenant goes except [`RETAINED_TABLES`], whose
//! rows stay so that ordinary expiration still ends them. Object storage is
//! removed separately, by prefix, after these rows stop naming it.
// raw-query grep allowlist: fixed statements over the tenant the caller names, bound explicitly.

use wyrd_spec::DataTenantId;

use crate::{SqlError, TenantConn};

/// The tables of the `system` namespace a removed tenant keeps: its usage and
/// storage accounting, held for their minimum period, and its audit decisions.
/// Their own retention ends them.
pub const RETAINED_TABLES: [&str; 3] = ["usage_hourly", "storage_hourly", "audit_log"];

/// Removes a tenant's rows, each naming the tenant as `$1` and the retained
/// table names as `$2`, dependents first.
const REMOVALS: &[&str] = &[
    "DELETE FROM vala.forge_snapshot_expiration_claims
      WHERE data_tenant_id = $1
        AND NOT (table_name = ANY($2) AND namespace_name ~ '(^|\\.)system$')",
    "DELETE FROM vala.forge_snapshot_supersessions s
      WHERE s.data_tenant_id = $1
        AND NOT EXISTS (SELECT 1 FROM vala.bifrost_table_maintenance_authority a
                         WHERE a.data_tenant_id = s.data_tenant_id AND a.table_uid = s.table_uid
                           AND a.table_name = ANY($2) AND a.namespace_name ~ '(^|\\.)system$')",
    "DELETE FROM vala.forge_tasks
      WHERE data_tenant_id = $1
        AND NOT (table_name = ANY($2) AND namespace_name ~ '(^|\\.)system$')",
    // `resource` is `bifrost://{tenant}/{namespace}/{table}`.
    "DELETE FROM vala.forge_operation_state
      WHERE data_tenant_id = $1
        AND NOT (split_part(resource, '/', 5) = ANY($2)
                 AND split_part(resource, '/', 4) ~ '(^|\\.)system$')",
    "DELETE FROM vala.bifrost_table_publication_revisions
      WHERE data_tenant_id = $1
        AND NOT (table_name = ANY($2) AND namespace_name ~ '(^|\\.)system$')",
    "DELETE FROM vala.file_list
      WHERE data_tenant_id = $1
        AND NOT (table_name = ANY($2) AND namespace ~ '(^|\\.)system$')",
    "DELETE FROM vala.scribe_batch_commits
      WHERE data_tenant_id = $1
        AND NOT logical_table_fqn = ANY(SELECT 'bifrost.system.' || kept FROM unnest($2::text[]) kept)",
    "DELETE FROM vala.table_expiration_policies
      WHERE data_tenant_id = $1
        AND NOT fqn = ANY(SELECT 'bifrost.system.' || kept FROM unnest($2::text[]) kept)",
    "DELETE FROM vala.operator_expiration_rules
      WHERE data_tenant_id = $1
        AND NOT fqn = ANY(SELECT 'bifrost.system.' || kept FROM unnest($2::text[]) kept)",
    "DELETE FROM vala.bifrost_table_maintenance_authority
      WHERE data_tenant_id = $1
        AND NOT (table_name = ANY($2) AND namespace_name ~ '(^|\\.)system$')",
    "DELETE FROM vala.bifrost_tables
      WHERE data_tenant_id = $1
        AND NOT fqn = ANY(SELECT 'bifrost.system.' || kept FROM unnest($2::text[]) kept)",
    "DELETE FROM vala.oracle_admission_blocks
      WHERE data_tenant_id = $1 AND $2::text[] IS NOT NULL",
    "DELETE FROM vala.oracle_admission_policies
      WHERE data_tenant_id = $1 AND $2::text[] IS NOT NULL",
];

/// Removes a tenant's Iceberg catalog rows. The catalog creates these tables
/// when it first opens, so a database no server has opened has none.
const CATALOG_REMOVALS: &[&str] = &[
    "DELETE FROM iceberg_catalog.iceberg_table_versions
      WHERE table_namespace LIKE 'bifrost.tenants.' || $1::text || '.%'
        AND NOT (table_name = ANY($2) AND table_namespace LIKE '%.system')",
    "DELETE FROM iceberg_catalog.iceberg_tables
      WHERE table_namespace LIKE 'bifrost.tenants.' || $1::text || '.%'
        AND NOT (table_name = ANY($2) AND table_namespace LIKE '%.system')",
    "DELETE FROM iceberg_catalog.iceberg_namespace_properties
      WHERE namespace LIKE 'bifrost.tenants.' || $1::text || '.%'
        AND $2::text[] IS NOT NULL AND namespace NOT LIKE '%.system'",
];

/// Removes `tenant`'s Bifrost rows in the caller's operator transaction and
/// returns how many there were; `0` proves none is left. Repeating it is safe.
///
/// The caller has already fenced the tenant and committed to removing it. A
/// Forge task still running for one of these tables loses its row and cannot
/// commit; an object it writes late is found by the next object listing.
///
/// # Errors
/// Returns [`SqlError::Query`] when Postgres rejects a statement; the
/// caller must then roll back.
pub async fn remove_tenant_tables(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<u64, SqlError> {
    let catalog: bool = sqlx::query_scalar(
        "SELECT to_regclass('iceberg_catalog.iceberg_table_versions') IS NOT NULL",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    let mut removed = 0;
    for statement in CATALOG_REMOVALS.iter().filter(|_| catalog).chain(REMOVALS) {
        removed += sqlx::query(*statement)
            .bind(tenant.as_uuid())
            .bind(&RETAINED_TABLES[..])
            .execute(&mut **conn.transaction())
            .await
            .map_err(SqlError::from)?
            .rows_affected();
    }
    Ok(removed)
}
