//! Operator-only active-table roster for cross-tenant Forge maintenance.
//!
//! The roster intentionally reads every active Bifrost registration through
//! [`OperatorPool`], the platform operator session. It remains separate from tenant-scoped OLAP catalog queries so the
//! query-module boundary makes that elevated access explicit.
// raw-query grep allowlist: the cross-tenant Forge roster is intentionally operator-owned.

use crate::row_types::olap_catalog::BifrostTableRow;
use crate::{OperatorPool, SqlError};

/// Lists active Bifrost registrations for the cross-tenant Forge scheduler.
///
/// This operator-owned roster is deliberately independent of staging-file
/// history, so an active Iceberg table remains eligible for maintenance after
/// its `file_list` rows become terminal.
///
/// # Errors
///
/// Returns [`SqlError`] when the operator-scoped catalog read fails.
pub async fn list_active_tables_for_operator(
    op: &OperatorPool,
) -> Result<Vec<BifrostTableRow>, SqlError> {
    sqlx::query_as::<_, BifrostTableRow>(
        r"
        SELECT data_tenant_id, table_uid, fqn, fingerprint, status,
               physical_layout, registered_at, updated_at, origin,
               sub_principal_id, act_principal_id
          FROM vala.bifrost_tables
         WHERE status = 'active'
         ORDER BY data_tenant_id, fqn
        ",
    )
    .fetch_all(op.pool())
    .await
    .map_err(SqlError::from)
}

/// One active table Forge may expire, with the tenant's stored retention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpirationCandidate {
    /// Tenant that owns the table.
    pub data_tenant_id: wyrd_spec::DataTenantId,
    /// Logical fully-qualified table name.
    pub fqn: String,
    /// The tenant's rule and default and the operator's ceiling for the table.
    pub stored: wyrd_spec::vala::expiration::TenantRetention,
}

/// The cutoff `bounds` reach back to from `PostgreSQL`'s
/// `statement_timestamp()`, read by the Forge leader when it plans a
/// partition expiry; `None` when they retain.
///
/// The statement reads no table, so it carries no tenant scope.
///
/// # Errors
///
/// Returns [`SqlError`] when the statement fails or an amount exceeds `i32`.
pub async fn expiration_cutoff_for_operator(
    op: &OperatorPool,
    bounds: &wyrd_spec::vala::expiration::ExpirationBounds,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, SqlError> {
    crate::queries::table_expiration::cutoff_on(op.pool(), bounds).await
}

/// One candidate row: its identity and stored retention columns.
#[derive(sqlx::FromRow)]
struct CandidateRow {
    /// Tenant that owns the table.
    data_tenant_id: uuid::Uuid,
    /// Logical table name.
    fqn: String,
    /// The table's stored retention columns.
    #[sqlx(flatten)]
    stored: crate::queries::table_expiration::RetentionRow,
}

/// Lists, in one statement, every active table that has a stored tenant or
/// operator rule, whose tenant stores a default retention or has an operator
/// default ceiling, or whose name is in `declared_fqns` (tables whose
/// declared default or deployment horizon applies without a rule). A default
/// lists all of that tenant's active tables; the caller skips those whose
/// declaration and stored retention retain them.
///
/// Read every maintenance pass from durable state, so a new leader or a quiet
/// table needs no commit notice to be revisited.
///
/// # Errors
///
/// Returns [`SqlError`] when the operator-scoped read fails or a stored row does
/// not decode.
pub async fn list_expiration_candidates_for_operator(
    op: &OperatorPool,
    declared_fqns: &[String],
) -> Result<Vec<ExpirationCandidate>, SqlError> {
    use crate::queries::table_expiration::{inherited_columns, inherited_joins};
    let rows: Vec<CandidateRow> = sqlx::query_as(concat!(
        "SELECT t.data_tenant_id, t.fqn, p.fqn IS NOT NULL AS has_rule, \
                p.horizon_amount AS rule_amount, p.horizon_unit AS rule_unit, ",
        inherited_columns!(),
        " FROM vala.bifrost_tables t \
          LEFT JOIN vala.table_expiration_policies p \
            ON p.data_tenant_id = t.data_tenant_id AND p.fqn = t.fqn",
        inherited_joins!(),
        "WHERE t.status = 'active' \
           AND (p.fqn IS NOT NULL OR d.data_tenant_id IS NOT NULL \
                OR o.fqn IS NOT NULL OR od.data_tenant_id IS NOT NULL \
                OR tp.plan_resources #>> '{default_retention,amount}' IS NOT NULL \
                OR t.fqn = ANY($1)) \
         ORDER BY t.data_tenant_id, t.fqn",
    ))
    .bind(declared_fqns)
    .fetch_all(op.pool())
    .await
    .map_err(SqlError::from)?;
    rows.into_iter()
        .map(|row| {
            Ok(ExpirationCandidate {
                data_tenant_id: wyrd_spec::DataTenantId::new(row.data_tenant_id).map_err(
                    |error| SqlError::InvariantViolation {
                        detail: error.to_string(),
                    },
                )?,
                fqn: row.fqn,
                stored: row.stored.decode()?,
            })
        })
        .collect()
}
