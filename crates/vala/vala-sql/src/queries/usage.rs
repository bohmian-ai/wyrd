//! Durable custody of tenant usage between publication and the usage table.
//!
//! Scribe's fenced publication transaction inserts one
//! `vala.usage_contributions` row per freshly published claim. The server's
//! background projector then groups each tenant's pending contributions into
//! an immutable delivery whose id, body, and membership commit before it is
//! sent ([`UsageCustody::claim`]), sends the body as one stable Scribe batch,
//! and on acknowledgement removes the delivery and its contributions in one
//! transaction ([`UsageCustody::complete`]). A delivery whose sender stopped
//! is taken over, identical, once its Postgres-clock lease lapses. The read
//! side ([`UsageCustody::tenant_state`]) reports the backlog and the first
//! instant the usage history still holds.
//!
//! Claiming crosses tenants, so the owner runs on the operator pool and binds
//! the tenant explicitly in every statement.
// raw-query grep allowlist: every statement is fixed and binds its tenant explicitly; the usage custody tables post-date the sqlx offline cache.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::types::Uuid;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::expiration::{ExpirationDeclaration, ExpirationHorizon};

use crate::queries::table_expiration::unit_token;
use crate::{OperatorPool, SqlError, TenantConn};

/// One aggregate row of a delivery: a tenant's sums for one ingestion hour,
/// source, and meter version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageDeliveryRow {
    /// UTC start of the ingestion hour, in microseconds since the epoch.
    pub hour_start_micros: i64,
    /// Stored spelling of the closed source category.
    pub source: String,
    /// Meter version the sums were computed under.
    pub meter_version: i16,
    /// Logical bytes accepted.
    pub bytes: u64,
    /// Rows accepted.
    pub rows: u64,
    /// Opaque objects accepted.
    pub objects: u64,
}

/// One persisted delivery a projector must send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageDelivery {
    /// Tenant the rows belong to.
    pub tenant: DataTenantId,
    /// Stable identity every send of the delivery carries.
    pub delivery_id: Uuid,
    /// The aggregate rows, sorted by hour, source, and meter version.
    pub rows: Vec<UsageDeliveryRow>,
}

/// Bounds of one delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryBounds {
    /// Most aggregate rows one delivery holds.
    pub max_rows: usize,
    /// Most encoded JSON bytes one delivery body holds.
    pub max_bytes: usize,
    /// How long a claimed delivery stays its sender's before another
    /// projector may take it over.
    pub lease: Duration,
}

/// How current one tenant's recorded usage is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageBacklog {
    /// When the tenant's latest delivery was acknowledged.
    pub last_projected_at: Option<DateTime<Utc>>,
    /// Contributions not yet acknowledged, delivered or not.
    pub pending: i64,
    /// When the oldest of them was published.
    pub oldest_pending_at: Option<DateTime<Utc>>,
}

/// One contribution entry as publication stores it.
#[derive(Deserialize)]
struct Entry {
    hour_start_micros: i64,
    source: String,
    bytes: u64,
    rows: u64,
    objects: u64,
}

/// The owner of `vala.usage_contributions`, `vala.usage_deliveries`, and
/// `vala.usage_projection_state`.
#[derive(Clone)]
pub struct UsageCustody {
    /// Cross-tenant operator pool; every statement binds its tenant.
    operator_pool: OperatorPool,
}

impl UsageCustody {
    /// Creates the custody owner over the operator pool.
    #[must_use]
    pub const fn new(operator_pool: OperatorPool) -> Self {
        Self { operator_pool }
    }

    /// Tenants with a pending contribution or a delivery whose lease lapsed,
    /// oldest work first, at most `limit`.
    ///
    /// # Errors
    ///
    /// Returns the SQL error when the read fails.
    pub async fn due_tenants(&self, limit: i64) -> Result<Vec<DataTenantId>, SqlError> {
        let tenants: Vec<Uuid> = sqlx::query_scalar(
            "SELECT data_tenant_id FROM ( \
               SELECT data_tenant_id, min(published_at) AS since FROM vala.usage_contributions \
                WHERE delivery_id IS NULL GROUP BY data_tenant_id \
               UNION ALL \
               SELECT data_tenant_id, min(created_at) FROM vala.usage_deliveries \
                WHERE lease_expires_at <= statement_timestamp() GROUP BY data_tenant_id) AS due \
             GROUP BY data_tenant_id ORDER BY min(since) LIMIT $1",
        )
        .bind(limit)
        .fetch_all(self.operator_pool.pool())
        .await
        .map_err(SqlError::from)?;
        tenants
            .into_iter()
            .map(|tenant| {
                DataTenantId::new(tenant).map_err(|error| SqlError::InvariantViolation {
                    detail: format!("usage tenant {tenant} is invalid: {error}"),
                })
            })
            .collect()
    }

    /// Contributions and deliveries still awaiting resolution, across every
    /// tenant: zero once every published summary is recorded.
    ///
    /// # Errors
    ///
    /// Returns the SQL error when the read fails.
    pub async fn outstanding(&self) -> Result<i64, SqlError> {
        sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM vala.usage_contributions) \
                  + (SELECT count(*) FROM vala.usage_deliveries)",
        )
        .fetch_one(self.operator_pool.pool())
        .await
        .map_err(SqlError::from)
    }

    /// Claims `tenant`'s next delivery under a fresh lease.
    ///
    /// A delivery whose lease lapsed is taken over first, identical: its id,
    /// body, and membership were committed before its first send. Otherwise,
    /// unless another projector holds a live delivery of the tenant, pending
    /// contributions are grouped, oldest first, into a new delivery until the
    /// next would cross `bounds`; one contribution larger than the bounds is
    /// delivered alone. The delivery and its membership commit together, so a
    /// contribution is a member of at most one delivery. Rows locked by a
    /// concurrent claim are skipped rather than waited on. `None` when there
    /// is nothing to send.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::InvariantViolation`] for a stored body or entry
    /// that does not decode, and the SQL error when a statement fails.
    pub async fn claim(
        &self,
        tenant: DataTenantId,
        bounds: DeliveryBounds,
    ) -> Result<Option<UsageDelivery>, SqlError> {
        let lease = bounds.lease.as_secs_f64();
        let mut transaction = self
            .operator_pool
            .pool()
            .begin()
            .await
            .map_err(SqlError::from)?;
        let lapsed: Option<(Uuid, serde_json::Value)> = sqlx::query_as(
            "UPDATE vala.usage_deliveries AS delivery \
                SET lease_expires_at = statement_timestamp() + ($2 * interval '1 second') \
              WHERE (data_tenant_id, delivery_id) = ( \
                    SELECT data_tenant_id, delivery_id FROM vala.usage_deliveries \
                     WHERE data_tenant_id = $1 AND lease_expires_at <= statement_timestamp() \
                     ORDER BY created_at LIMIT 1 FOR UPDATE SKIP LOCKED) \
              RETURNING delivery.delivery_id, delivery.body",
        )
        .bind(tenant.as_uuid())
        .bind(lease)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        if let Some((delivery_id, body)) = lapsed {
            transaction.commit().await.map_err(SqlError::from)?;
            let rows =
                serde_json::from_value(body).map_err(|error| SqlError::InvariantViolation {
                    detail: format!("usage delivery {delivery_id} body does not decode: {error}"),
                })?;
            return Ok(Some(UsageDelivery {
                tenant,
                delivery_id,
                rows,
            }));
        }
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM vala.usage_deliveries WHERE data_tenant_id = $1)",
        )
        .bind(tenant.as_uuid())
        .fetch_one(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        if live {
            return Ok(None);
        }
        // ponytail: reads up to `max_rows` contributions per claim; a tenant
        // with more pending drains over further claims.
        let pending: Vec<(Uuid, i64, i64, i64, i16, serde_json::Value)> = sqlx::query_as(
            "SELECT node_id, writer_epoch, wal_lsn_min, wal_lsn_max, meter_version, entries \
               FROM vala.usage_contributions \
              WHERE data_tenant_id = $1 AND delivery_id IS NULL \
              ORDER BY published_at, node_id, writer_epoch, wal_lsn_min \
              LIMIT $2 FOR UPDATE SKIP LOCKED",
        )
        .bind(tenant.as_uuid())
        .bind(i64::try_from(bounds.max_rows).unwrap_or(i64::MAX))
        .fetch_all(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        let mut sums: BTreeMap<(i64, String, i16), UsageDeliveryRow> = BTreeMap::new();
        // The body's JSON array brackets, then each row's widest encoding.
        let mut encoded = 2_usize;
        let mut members = Vec::new();
        for (node_id, writer_epoch, lsn_min, lsn_max, meter_version, entries) in pending {
            let entries: Vec<Entry> =
                serde_json::from_value(entries).map_err(|error| SqlError::InvariantViolation {
                    detail: format!("usage contribution entries do not decode: {error}"),
                })?;
            let mut added = BTreeMap::new();
            for entry in &entries {
                let key = (entry.hour_start_micros, entry.source.clone(), meter_version);
                if !sums.contains_key(&key) && !added.contains_key(&key) {
                    let width = Self::widest_row(&key)?;
                    added.insert(key, width);
                }
            }
            let grown = encoded + added.values().sum::<usize>();
            if !members.is_empty()
                && (sums.len() + added.len() > bounds.max_rows || grown > bounds.max_bytes)
            {
                break;
            }
            encoded = grown;
            for entry in entries {
                let sum = sums
                    .entry((entry.hour_start_micros, entry.source.clone(), meter_version))
                    .or_insert_with(|| UsageDeliveryRow {
                        hour_start_micros: entry.hour_start_micros,
                        source: entry.source,
                        meter_version,
                        bytes: 0,
                        rows: 0,
                        objects: 0,
                    });
                sum.bytes = sum.bytes.saturating_add(entry.bytes);
                sum.rows = sum.rows.saturating_add(entry.rows);
                sum.objects = sum.objects.saturating_add(entry.objects);
            }
            members.push((node_id, writer_epoch, lsn_min, lsn_max));
        }
        if members.is_empty() {
            return Ok(None);
        }
        let rows: Vec<UsageDeliveryRow> = sums.into_values().collect();
        let body = serde_json::to_value(&rows).map_err(|error| SqlError::InvariantViolation {
            detail: format!("usage delivery body does not encode: {error}"),
        })?;
        let delivery_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO vala.usage_deliveries (data_tenant_id, delivery_id, body, lease_expires_at) \
             VALUES ($1, $2, $3, statement_timestamp() + ($4 * interval '1 second'))",
        )
        .bind(tenant.as_uuid())
        .bind(delivery_id)
        .bind(&body)
        .bind(lease)
        .execute(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        let (nodes, epochs, mins, maxes): (Vec<Uuid>, Vec<i64>, Vec<i64>, Vec<i64>) =
            members.into_iter().fold(
                (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
                |mut columns, (node, epoch, min, max)| {
                    columns.0.push(node);
                    columns.1.push(epoch);
                    columns.2.push(min);
                    columns.3.push(max);
                    columns
                },
            );
        sqlx::query(
            "UPDATE vala.usage_contributions AS contribution SET delivery_id = $2 \
               FROM unnest($3::uuid[], $4::bigint[], $5::bigint[], $6::bigint[]) \
                    AS member(node_id, writer_epoch, wal_lsn_min, wal_lsn_max) \
              WHERE contribution.data_tenant_id = $1 \
                AND (contribution.node_id, contribution.writer_epoch, \
                     contribution.wal_lsn_min, contribution.wal_lsn_max) \
                  = (member.node_id, member.writer_epoch, member.wal_lsn_min, member.wal_lsn_max)",
        )
        .bind(tenant.as_uuid())
        .bind(delivery_id)
        .bind(&nodes)
        .bind(&epochs)
        .bind(&mins)
        .bind(&maxes)
        .execute(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        transaction.commit().await.map_err(SqlError::from)?;
        Ok(Some(UsageDelivery {
            tenant,
            delivery_id,
            rows,
        }))
    }

    /// The widest JSON encoding row `key` can reach, separator included,
    /// so a body bounded by these widths stays bounded as its sums grow.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::InvariantViolation`] when the row does not encode.
    fn widest_row((hour, source, meter_version): &(i64, String, i16)) -> Result<usize, SqlError> {
        let widest = UsageDeliveryRow {
            hour_start_micros: *hour,
            source: source.clone(),
            meter_version: *meter_version,
            bytes: u64::MAX,
            rows: u64::MAX,
            objects: u64::MAX,
        };
        serde_json::to_vec(&widest)
            .map(|encoded| encoded.len() + 1)
            .map_err(|error| SqlError::InvariantViolation {
                detail: format!("usage delivery row does not encode: {error}"),
            })
    }

    /// Resolves an acknowledged delivery: removes it and its contributions,
    /// and records the tenant's projection time, in one transaction.
    ///
    /// Repeating it for a delivery already resolved changes nothing.
    ///
    /// # Errors
    ///
    /// Returns the SQL error when a statement fails.
    pub async fn complete(&self, tenant: DataTenantId, delivery_id: Uuid) -> Result<(), SqlError> {
        let mut transaction = self
            .operator_pool
            .pool()
            .begin()
            .await
            .map_err(SqlError::from)?;
        sqlx::query(
            "DELETE FROM vala.usage_contributions WHERE data_tenant_id = $1 AND delivery_id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(delivery_id)
        .execute(&mut *transaction)
        .await
        .map_err(SqlError::from)?;
        let removed = sqlx::query(
            "DELETE FROM vala.usage_deliveries WHERE data_tenant_id = $1 AND delivery_id = $2",
        )
        .bind(tenant.as_uuid())
        .bind(delivery_id)
        .execute(&mut *transaction)
        .await
        .map_err(SqlError::from)?
        .rows_affected();
        if removed != 0 {
            sqlx::query(
                "INSERT INTO vala.usage_projection_state (data_tenant_id, last_projected_at) \
                 VALUES ($1, statement_timestamp()) \
                 ON CONFLICT (data_tenant_id) DO UPDATE SET last_projected_at = EXCLUDED.last_projected_at",
            )
            .bind(tenant.as_uuid())
            .execute(&mut *transaction)
            .await
            .map_err(SqlError::from)?;
        }
        transaction.commit().await.map_err(SqlError::from)
    }

    /// The instant this deployment began counting usage.
    ///
    /// # Errors
    ///
    /// Returns the SQL error when the read fails.
    pub async fn accounting_start(&self) -> Result<DateTime<Utc>, SqlError> {
        sqlx::query_scalar("SELECT accounting_start FROM vala.usage_accounting")
            .fetch_one(self.operator_pool.pool())
            .await
            .map_err(SqlError::from)
    }

    /// The caller tenant's recording backlog and the expiry cutoff Forge
    /// enforces for its table `fqn` declared by `declaration`, read in one
    /// statement on its own RLS-bound connection.
    ///
    /// The cutoff is the one Forge enforces, exactly as
    /// [`ExpirationDeclaration::bounds`] and
    /// [`crate::queries::table_expiration::cutoff`] derive it: when the
    /// declaration honors tenant state, the shorter of the tenant's rule for
    /// `fqn` (an explicit retain included), else its default, and the
    /// operator's ceiling, never shorter than the minimum. Days are exact
    /// 24-hour days and months are calendar months counted in UTC.
    /// `None` when every partition is retained.
    ///
    /// # Errors
    ///
    /// Returns the SQL error when the read fails, and
    /// [`SqlError::InvariantViolation`] when a horizon amount exceeds `i32`.
    pub async fn tenant_state(
        conn: &mut TenantConn<'_>,
        tenant: DataTenantId,
        fqn: &str,
        declaration: ExpirationDeclaration,
    ) -> Result<(UsageBacklog, Option<DateTime<Utc>>), SqlError> {
        /// An instant the statement may leave empty.
        type Instant = Option<DateTime<Utc>>;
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
        let (last_projected_at, pending, oldest_pending_at, cutoff): (
            Instant,
            i64,
            Instant,
            Instant,
        ) = sqlx::query_as(
            r"
            WITH stored AS (
                SELECT CASE WHEN p.fqn IS NOT NULL THEN p.horizon_amount
                            ELSE COALESCE(d.horizon_amount, $4::int4) END AS amount,
                       CASE WHEN p.fqn IS NOT NULL THEN p.horizon_unit
                            ELSE COALESCE(d.horizon_unit, $5::text) END AS unit,
                       CASE WHEN o.fqn IS NOT NULL THEN o.horizon_amount
                            ELSE od.horizon_amount END AS ceiling_amount,
                       CASE WHEN o.fqn IS NOT NULL THEN o.horizon_unit
                            ELSE od.horizon_unit END AS ceiling_unit
                  FROM (VALUES (1)) AS one (x)
                  LEFT JOIN vala.table_expiration_policies p
                    ON $3::bool AND p.data_tenant_id = $1 AND p.fqn = $2
                  LEFT JOIN vala.tenant_expiration_defaults d
                    ON $3::bool AND d.data_tenant_id = $1
                  LEFT JOIN vala.operator_expiration_rules o
                    ON $3::bool AND o.data_tenant_id = $1 AND o.fqn = $2
                  LEFT JOIN vala.operator_expiration_defaults od
                    ON $3::bool AND od.data_tenant_id = $1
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
            SELECT (SELECT last_projected_at FROM vala.usage_projection_state
                     WHERE data_tenant_id = $1),
                   count(*), min(published_at),
                   (SELECT CASE WHEN c.at IS NULL THEN NULL
                                ELSE LEAST(c.at,
                                    (statement_timestamp() AT TIME ZONE 'UTC'
                                     - CASE $7::text WHEN 'days' THEN make_interval(days => $6::int4)
                                                     ELSE make_interval(months => $6::int4) END)
                                    AT TIME ZONE 'UTC') END
                      FROM ceiling c)
              FROM vala.usage_contributions WHERE data_tenant_id = $1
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
        Ok((
            UsageBacklog {
                last_projected_at,
                pending,
                oldest_pending_at,
            },
            cutoff,
        ))
    }
}
