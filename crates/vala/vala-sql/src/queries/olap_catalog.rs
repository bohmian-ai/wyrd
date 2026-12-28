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

/// Namespace of the identities [`ExecutionGrant::table_uid`] derives. Changing
/// it would orphan every grant naming one.
const NS_EXECUTION_GRANT: uuid::Uuid =
    uuid::Uuid::from_u128(0x6b1f_0c52_8a7e_4d39_9e64_2f5d_c0a8_7b13);

/// One right a Role grants over the published records of executions.
///
/// Each is a table identity of its own for `bifrost_query:read`, granted
/// alone or by a scope covering `bifrost.verification`. None is a stored
/// table: the two SQL tables they grant are answered from private storage,
/// whose own identities grant neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecutionGrant {
    /// `executions`: what each execution is and how it stands or ended.
    Summary,
    /// The `input` rows of `execution_history`.
    Input,
    /// The `progress` rows of `execution_history`.
    Progress,
    /// The `output` rows of `execution_history`.
    Output,
}

impl ExecutionGrant {
    /// Every right.
    pub const ALL: [Self; 4] = [Self::Summary, Self::Input, Self::Progress, Self::Output];

    /// The identity a Role names to grant this in `tenant`: derived, so it is
    /// the same before the tables exist and after a catalog is reopened.
    #[must_use]
    pub fn table_uid(self, tenant: DataTenantId) -> uuid::Uuid {
        let name = match self {
            Self::Summary => "summary",
            Self::Input => "input",
            Self::Progress => "progress",
            Self::Output => "output",
        };
        uuid::Uuid::new_v5(&NS_EXECUTION_GRANT, format!("{tenant}/{name}").as_bytes())
    }

    /// The SQL table this grants rows of.
    #[must_use]
    pub const fn fqn(self) -> &'static str {
        match self {
            Self::Summary => "bifrost.verification.executions",
            Self::Input | Self::Progress | Self::Output => "bifrost.verification.execution_history",
        }
    }
}

/// The FQN of the current tenant's table registered under `table_uid`, or
/// that an [`ExecutionGrant`] of that identity covers, so a grant naming that
/// UID can be checked against the table it claims.
///
/// # Errors
/// Returns [`SqlError`] when the query fails.
pub async fn table_fqn_by_uid(
    conn: &mut TenantConn<'_>,
    table_uid: uuid::Uuid,
) -> Result<Option<String>, SqlError> {
    let tenant = conn.data_tenant_id();
    if let Some(grant) = ExecutionGrant::ALL
        .into_iter()
        .find(|grant| grant.table_uid(tenant) == table_uid)
    {
        return Ok(Some(grant.fqn().to_owned()));
    }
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

/// Closed outcome of [`publish_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishSnapshotOutcome {
    /// The Iceberg metadata pointer was atomically swapped.
    Published,
    /// The table identity/version changed or the metadata pointer moved
    /// concurrently; nothing was written.
    Conflict,
    /// Fresh post-lock PostgreSQL `statement_timestamp()` exceeded the
    /// caller's admitted publication deadline; nothing was written.
    Expired,
}

/// Derives one bulk-load admission timestamp and publication deadline in
/// PostgreSQL from a caller-bound duration using `statement_timestamp()`.
///
/// PostgreSQL owns coordination timestamps: callers bind `lifetime` as a
/// duration rather than passing local wall-clock instants.
///
/// # Errors
/// Returns [`SqlError`] when PostgreSQL cannot execute the query.
pub async fn bulk_admission_window(
    conn: &mut TenantConn<'_>,
    lifetime: std::time::Duration,
) -> Result<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>), SqlError> {
    sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>(
        "SELECT statement_timestamp(), statement_timestamp() + ($1::double precision * interval '1 second')",
    )
    .bind(lifetime.as_secs_f64())
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Typed arguments for [`publish_snapshot`].
#[derive(Debug, Clone, Copy)]
pub struct PublishSnapshotParams<'a> {
    /// Logical Bifrost namespace (e.g. `bifrost.default`).
    pub namespace_name: &'a str,
    /// Logical Bifrost table name.
    pub table_name: &'a str,
    /// Immutable Iceberg table UUID pinned at admission.
    pub table_uuid: &'a str,
    /// Table definition version pinned at admission.
    pub table_version: i64,
    /// Expected current Iceberg `metadata_location` for CAS.
    pub expected_location: &'a str,
    /// Newly written Iceberg `metadata_location` to publish.
    pub published_location: &'a str,
    /// Optional PostgreSQL-derived publication deadline (required for bulk loads).
    pub publication_deadline: Option<chrono::DateTime<chrono::Utc>>,
}

/// Atomically publish a data snapshot's Iceberg metadata pointer in the
/// caller's tenant transaction, serialized against table maintenance and
/// fenced on optional `publication_deadline`, `table_version` (for
/// `table_uuid`), and `expected_location`.
///
/// Runs two SQL statements in `conn`'s transaction:
/// 1. `vala.bifrost_lock_table_snapshot_publication` acquires `FOR SHARE` on
///    `vala.bifrost_table_maintenance_authority` (conflicting with
///    maintenance's exclusive `FOR NO KEY UPDATE`) and then `FOR UPDATE` on
///    `iceberg_catalog.iceberg_tables`.
/// 2. `vala.bifrost_publish_table_snapshot` evaluates `publication_deadline`
///    against fresh post-wait `statement_timestamp()`, verifies `table_version`,
///    and atomically swaps `metadata_location` from `expected_location` to
///    `published_location`.
///
/// # Errors
/// Returns [`SqlError`] when either statement fails, including when the table
/// is not registered for the tenant, the arguments are outside the publication
/// contract, or the SQL function returns an unknown status token.
pub async fn publish_snapshot(
    conn: &mut TenantConn<'_>,
    params: PublishSnapshotParams<'_>,
) -> Result<PublishSnapshotOutcome, SqlError> {
    sqlx::query("SELECT vala.bifrost_lock_table_snapshot_publication($1, $2)")
        .bind(params.namespace_name)
        .bind(params.table_name)
        .execute(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;

    let status: String = sqlx::query_scalar(
        "SELECT vala.bifrost_publish_table_snapshot($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(params.namespace_name)
    .bind(params.table_name)
    .bind(params.table_uuid)
    .bind(params.table_version)
    .bind(params.expected_location)
    .bind(params.published_location)
    .bind(params.publication_deadline)
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)?;

    match status.as_str() {
        "published" => Ok(PublishSnapshotOutcome::Published),
        "conflict" => Ok(PublishSnapshotOutcome::Conflict),
        "expired" => Ok(PublishSnapshotOutcome::Expired),
        other => Err(SqlError::InvariantViolation {
            detail: format!("unexpected bifrost_publish_table_snapshot status: {other}"),
        }),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Roles store these identities, so they never change, and no two rights
    /// or tenants share one.
    ///
    /// # Panics
    /// Panics when an identity moves or two are the same.
    #[test]
    fn an_execution_grant_keeps_its_identity() {
        let tenant = |id: &str| id.parse::<DataTenantId>().expect("a tenant");
        let identities = |tenant| ExecutionGrant::ALL.map(|grant| grant.table_uid(tenant));
        let held = identities(tenant("018f0000-0000-7000-8000-000000000001"));
        let pinned = [
            "a92049ef-cebb-522c-8614-db2aa96e9aea",
            "100a1749-2056-5985-a7f5-6602ec133e09",
            "afe4ae44-215f-5bf2-98e8-c33a76260deb",
            "4d6f7773-98b3-5202-992e-471609931c95",
        ];
        assert_eq!(held.map(|uid| uid.to_string()), pinned);
        let others = identities(tenant("018f0000-0000-7000-8000-000000000002"));
        assert!(others.iter().all(|uid| !held.contains(uid)));
    }
}
