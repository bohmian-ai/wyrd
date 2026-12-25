//! Usage accounting cutoff, Scribe ingress completeness watermark, and table
//! retention cutoff queries.
//!
//! Scribe emits metered hourly ingress summaries directly to
//! `bifrost.system.usage_hourly` before retiring `StagedHotSourceRecordV1`;
//! PostgreSQL holds no usage queue or delivery tables.
// raw-query grep allowlist: fixed statements binding tenant and system owner explicitly.

use chrono::{DateTime, Utc};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::expiration::{ExpirationDeclaration, ExpirationHorizon};

use crate::queries::table_expiration::unit_token;
use crate::{OperatorPool, SqlError, TenantConn};

/// Deployment accounting cutoff and cluster-wide Scribe ingress watermark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageAccountingState {
    /// Instant this deployment began metering usage.
    pub accounting_start: DateTime<Utc>,
    /// Oldest unemitted usage instant across live Scribe nodes, or `None` when
    /// every live Scribe node has emitted all staged usage through `now`.
    pub oldest_unemitted_usage_at: Option<DateTime<Utc>>,
}

/// Owner of `vala.usage_accounting` and Scribe ingress watermark reads.
#[derive(Clone)]
pub struct UsageAccounting {
    /// Cross-tenant operator pool for deployment-wide accounting metadata.
    operator_pool: OperatorPool,
}

impl UsageAccounting {
    /// Creates the accounting reader over `operator_pool`.
    #[must_use]
    pub const fn new(operator_pool: OperatorPool) -> Self {
        Self { operator_pool }
    }

    /// Reads the deployment `accounting_start` and the oldest unemitted usage
    /// instant across live Scribe nodes in one statement.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError`] when the query fails.
    pub async fn state(&self) -> Result<UsageAccountingState, SqlError> {
        let (accounting_start, oldest_unemitted_usage_at): (DateTime<Utc>, Option<DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT (SELECT accounting_start FROM vala.usage_accounting), \
                        (SELECT min(oldest_unemitted_usage_at) \
                           FROM vala.cluster_nodes \
                          WHERE data_tenant_id = $1 \
                            AND role = 'scribe' \
                            AND heartbeat_at > statement_timestamp() - interval '15 seconds')",
            )
            .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
            .fetch_one(self.operator_pool.pool())
            .await
            .map_err(SqlError::from)?;
        Ok(UsageAccountingState {
            accounting_start,
            oldest_unemitted_usage_at,
        })
    }

    /// Reads the expiry cutoff Forge enforces for `tenant`'s table `fqn`
    /// declared by `declaration`, on its own RLS-bound connection.
    ///
    /// Days are exact 24-hour days and months are calendar months counted in
    /// UTC. Returns `None` when every partition is retained.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError`] when the read fails or a horizon amount exceeds
    /// `i32`.
    pub async fn retained_cutoff(
        conn: &mut TenantConn<'_>,
        tenant: DataTenantId,
        fqn: &str,
        declaration: ExpirationDeclaration,
    ) -> Result<Option<DateTime<Utc>>, SqlError> {
        let (honors_policy, fallback, minimum) = match declaration {
            ExpirationDeclaration::Retained => (false, None, None),
            ExpirationDeclaration::Deployment { horizon } => (false, Some(horizon), None),
            ExpirationDeclaration::Tenant { minimum, default } => (true, default, minimum),
        };
        let amount = |horizon: Option<ExpirationHorizon>| {
            horizon
                .map(|horizon| {
                    i32::try_from(horizon.amount).map_err(|_| SqlError::InvariantViolation {
                        detail: "expiration horizon amount exceeds i32".to_owned(),
                    })
                })
                .transpose()
        };
        let unit = |horizon: Option<ExpirationHorizon>| horizon.map(|h| unit_token(h.unit));
        let cutoff: Option<DateTime<Utc>> = sqlx::query_scalar(
            r"
            WITH stored AS (
                SELECT CASE WHEN p.fqn IS NOT NULL THEN p.horizon_amount
                            ELSE COALESCE(d.horizon_amount, $4::int4) END AS amount,
                       CASE WHEN p.fqn IS NOT NULL THEN p.horizon_unit
                            ELSE COALESCE(d.horizon_unit, $5::text) END AS unit,
                       CASE WHEN o.fqn IS NOT NULL THEN o.horizon_amount
                            ELSE COALESCE(od.horizon_amount,
                                (tp.plan_resources #>> '{default_retention,amount}')::integer)
                            END AS ceiling_amount,
                       CASE WHEN o.fqn IS NOT NULL THEN o.horizon_unit
                            ELSE COALESCE(od.horizon_unit,
                                tp.plan_resources #>> '{default_retention,unit}')
                            END AS ceiling_unit
                  FROM (VALUES (1)) AS one (x)
                  LEFT JOIN vala.table_expiration_policies p
                    ON $3::bool AND p.data_tenant_id = $1 AND p.fqn = $2
                  LEFT JOIN vala.tenant_expiration_defaults d
                    ON $3::bool AND d.data_tenant_id = $1
                  LEFT JOIN vala.operator_expiration_rules o
                    ON $3::bool AND o.data_tenant_id = $1 AND o.fqn = $2
                  LEFT JOIN vala.operator_expiration_defaults od
                    ON $3::bool AND od.data_tenant_id = $1
                  LEFT JOIN wyrd.tenant_policies tp
                    ON $3::bool AND tp.data_tenant_id = $1
            ), ceiling AS (
                SELECT max((statement_timestamp() AT TIME ZONE 'UTC'
                            - CASE h.unit WHEN 'days' THEN make_interval(days => h.amount)
                                          ELSE make_interval(months => h.amount) END)
                           AT TIME ZONE 'UTC') AS at
                  FROM stored s
                 CROSS JOIN LATERAL (VALUES (s.amount, s.unit),
                                            (s.ceiling_amount, s.ceiling_unit)) AS h (amount, unit)
                 WHERE h.amount IS NOT NULL
            )
            SELECT CASE WHEN c.at IS NULL THEN NULL
                        ELSE LEAST(c.at,
                            (statement_timestamp() AT TIME ZONE 'UTC'
                             - CASE $7::text WHEN 'days' THEN make_interval(days => $6::int4)
                                             ELSE make_interval(months => $6::int4) END)
                            AT TIME ZONE 'UTC') END
              FROM ceiling c
            ",
        )
        .bind(tenant.as_uuid())
        .bind(fqn)
        .bind(honors_policy)
        .bind(amount(fallback)?)
        .bind(unit(fallback))
        .bind(amount(minimum)?)
        .bind(unit(minimum))
        .fetch_one(&mut **conn.transaction())
        .await
        .map_err(SqlError::from)?;
        Ok(cutoff)
    }
}
