//! Tenant-scoped reads + writes for the Vala OLAP catalog control table
//! `vala.bifrost_tables`.
//! All callers must pass a [`TenantConn`] — the wyrd-sql RLS bind enforces
//! tenant scope.
// raw-query grep allowlist: olap control tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use serde_json::Value;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_sql::{OperatorPool, TenantConn};

use crate::SqlError;
use crate::queries::oracle_reader_authority::{
    BIFROST_CATALOG_NAME, BifrostTableMaintenanceAuthority,
};
use crate::row_types::olap_catalog::{BifrostTableListingRow, BifrostTableRow};
use crate::row_types::oracle_reader_authority::TableAuthorityIdentity;

// ── vala.bifrost_tables ──────────────────────────────────────────────────────

/// Insert or update a Bifrost table registration for the current tenant.
///
/// `attribution` is the verified subject and actor registering the table; a
/// repeat registration keeps the stored pair.
///
/// Registration also writes the table's
/// `vala.bifrost_table_maintenance_authority` row in the same transaction, so
/// the one serialization boundary Forge's destructive protocols lock exists
/// from the moment the table does. That is what lets every
/// later consumer treat a missing authority row as an identity failure rather
/// than falling back to an advisory lock.
///
/// # Errors
/// Returns [`SqlError`] when the query fails or an RLS policy rejects the row,
/// and [`SqlError::InvariantViolation`] when `fqn` carries no namespace segment
/// and therefore cannot name a table inside one.
pub async fn upsert_table(
    conn: &mut TenantConn<'_>,
    table_uid: &[u8; 16],
    fqn: &str,
    fingerprint: &[u8; 32],
    physical_layout: &Value,
    attribution: Attribution,
) -> Result<(), SqlError> {
    sqlx::query(
        r"
        INSERT INTO vala.bifrost_tables
            (data_tenant_id, table_uid, fqn, fingerprint, physical_layout, origin,
             sub_principal_id, act_principal_id)
        VALUES (wyrd.current_tenant(), $1, $2, $3, $4, 'system', $5, $6)
        ON CONFLICT (data_tenant_id, table_uid)
        DO UPDATE SET
            fqn             = EXCLUDED.fqn,
            fingerprint     = EXCLUDED.fingerprint,
            physical_layout = EXCLUDED.physical_layout,
            updated_at      = now()
        ",
    )
    .bind(table_uid.as_slice())
    .bind(fqn)
    .bind(fingerprint.as_slice())
    .bind(physical_layout)
    .bind(attribution.sub_principal_id.as_uuid())
    .bind(attribution.act_principal_id.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;
    let Some((namespace_name, table_name)) = fqn.rsplit_once('.') else {
        return Err(SqlError::InvariantViolation {
            detail: "Bifrost table registration has no namespace segment".to_owned(),
        });
    };
    let identity = TableAuthorityIdentity {
        tenant: conn.data_tenant_id(),
        table_uid: *table_uid,
        catalog_name: BIFROST_CATALOG_NAME.to_owned(),
        namespace_name: namespace_name.to_owned(),
        table_name: table_name.to_owned(),
    };
    BifrostTableMaintenanceAuthority::new(conn)
        .register(&identity)
        .await?;
    Ok(())
}

/// Look up a Bifrost table registration by FQN for the current tenant.
///
/// # Errors
/// Returns [`SqlError`] when the query fails.
pub async fn get_by_fqn(
    conn: &mut TenantConn<'_>,
    fqn: &str,
) -> Result<Option<BifrostTableRow>, SqlError> {
    sqlx::query_as::<_, BifrostTableRow>(
        r"
        SELECT data_tenant_id, table_uid, fqn, fingerprint, status,
               physical_layout, registered_at, updated_at, origin,
               sub_principal_id, act_principal_id
          FROM vala.bifrost_tables
         WHERE fqn = $1
        ",
    )
    .bind(fqn)
    .fetch_optional(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// The FQN of the current tenant's table registered under `table_uid`, so a
/// grant naming that UID can be checked against the table it claims.
///
/// # Errors
/// Returns [`SqlError`] when the query fails.
pub async fn table_fqn_by_uid(
    conn: &mut TenantConn<'_>,
    table_uid: uuid::Uuid,
) -> Result<Option<String>, SqlError> {
    sqlx::query_scalar::<_, String>("SELECT fqn FROM vala.bifrost_tables WHERE table_uid = $1")
        .bind(table_uid.as_bytes().as_slice())
        .fetch_optional(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)
}

/// Publish one table definition edit's Iceberg pointer and version reference
/// in the caller's tenant transaction.
///
/// Calls `vala.bifrost_publish_table_definition`, the narrow definer that
/// derives the physical namespace from the transaction's tenant, swaps the
/// registered table's pointer from `expected_location` to
/// `published_location`, and records `table_version`'s retained reference
/// for the table whose metadata UUID is `table_uuid`. Both writes commit or
/// roll back with the rest of `conn`'s transaction, so the caller's control
/// row refresh and change announcement share them.
///
/// Returns `false`, writing nothing, when the pointer is no longer
/// `expected_location` or the table is not at `table_version - 1`.
///
/// # Errors
/// Returns [`SqlError`] when the query fails, including when the table is not
/// registered for the tenant, `table_uuid` is not its identity, or the
/// arguments are outside the publication contract.
pub async fn publish_definition(
    conn: &mut TenantConn<'_>,
    namespace_name: &str,
    table_name: &str,
    table_uuid: &str,
    table_version: i64,
    expected_location: &str,
    published_location: &str,
) -> Result<bool, SqlError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT vala.bifrost_publish_table_definition($1, $2, $3, $4, $5, $6)",
    )
    .bind(namespace_name)
    .bind(table_name)
    .bind(table_uuid)
    .bind(table_version)
    .bind(expected_location)
    .bind(published_location)
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Reads the canonical physical layout registered for one tenant's table.
///
/// Scribe resolves its write recipe from this control row once per write task
/// on its operator lane, which serves every tenant's staged work, so the read
/// names `tenant` explicitly instead of relying on a tenant bind.
///
/// # Errors
/// Returns [`SqlError`] when the query fails. A missing registration is
/// `Ok(None)` so the caller decides how an unregistered table fails.
// tenant-isolation: cross-tenant OperatorPool
pub async fn registered_physical_layout(
    operator: &OperatorPool,
    tenant: DataTenantId,
    fqn: &str,
) -> Result<Option<Value>, SqlError> {
    sqlx::query_scalar(
        r"
        SELECT physical_layout
          FROM vala.bifrost_tables
         WHERE data_tenant_id = $1 AND fqn = $2
        ",
    )
    .bind(tenant.as_uuid())
    .bind(fqn)
    .fetch_optional(operator.pool())
    .await
    .map_err(SqlError::from)
}

/// List one bounded page of the current tenant's registrations, in byte
/// order of their FQN: those whose FQN starts with `prefix` and sorts after
/// `after`, at most `limit` of them, compact columns only.
///
/// One range scan of `bifrost_tables_fqn_bytes_idx`; an empty `prefix` or
/// `after` bounds nothing.
///
/// # Errors
/// Returns [`SqlError`] when the query fails.
pub async fn list_table_page(
    conn: &mut TenantConn<'_>,
    prefix: &str,
    after: &str,
    limit: i64,
) -> Result<Vec<BifrostTableListingRow>, SqlError> {
    sqlx::query_as::<_, BifrostTableListingRow>(
        r#"
        SELECT table_uid, fqn, fingerprint, status, registered_at, updated_at
          FROM vala.bifrost_tables
         WHERE data_tenant_id = wyrd.current_tenant()
           AND fqn COLLATE "C" >= $1
           AND fqn COLLATE "C" < $1 || chr(1114111)
           AND fqn COLLATE "C" > $2
         ORDER BY fqn COLLATE "C"
         LIMIT $3
        "#,
    )
    .bind(prefix)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// List all `vala.bifrost_tables` rows visible to the current tenant bind.
///
/// # Errors
/// Returns [`SqlError`] when the query fails.
pub async fn list_tables_for_tenant(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<BifrostTableRow>, SqlError> {
    sqlx::query_as::<_, BifrostTableRow>(
        r"
        SELECT data_tenant_id, table_uid, fqn, fingerprint, status,
               physical_layout, registered_at, updated_at, origin,
               sub_principal_id, act_principal_id
          FROM vala.bifrost_tables
        ",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// One registered table of the bound tenant and its current catalog pointer.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct TableMetadataLocation {
    /// Registered logical namespace, such as `bifrost.datasets`.
    pub namespace_name: String,
    /// Registered table name.
    pub table_name: String,
    /// Location of the table's current metadata document; `None` when the
    /// catalog holds no pointer for it.
    pub metadata_location: Option<String>,
}

/// Every registered table of the tenant `conn` binds, with its current
/// catalog pointer, in one statement ordered by namespace and name.
///
/// The pointers are joined as a set through the tenant-derived definer
/// `vala.bifrost_table_metadata_locations`, so the statement's cost never
/// includes a pointer read per table, and no hot candidate or publication
/// revision is read. Callers that only measure committed snapshots use this
/// instead of a query cut.
///
/// # Errors
/// Returns [`SqlError`] when the statement fails, including when the runtime
/// catalog relation does not exist yet.
pub async fn list_table_metadata_locations(
    conn: &mut TenantConn<'_>,
) -> Result<Vec<TableMetadataLocation>, SqlError> {
    sqlx::query_as::<_, TableMetadataLocation>(
        "SELECT namespace_name, table_name, metadata_location \
           FROM vala.bifrost_table_metadata_locations()",
    )
    .fetch_all(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}
