//! Background persistence and refresh of per-server Gateway quota usage.
//!
//! A server admits Gateway calls against memory and, off the request path,
//! writes what it charged and reads every other server's contribution on one
//! tenant transaction: [`sync_gateway_usage`]. Window, concurrency and
//! budget spend rows are absolute per server, so a retried or uncertain write
//! replaces its own totals rather than adding to them and no server
//! overwrites another's usage. No row names a call: per-call cost lives in
//! Bifrost. FORCE RLS is the tenant boundary, so statements carry no
//! tenant-only predicate.
// raw-query grep allowlist: the usage tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::Error;
use sqlx::types::Json;
use uuid::Uuid;
use wyrd_spec::gateway::{GatewayPolicySubject, GatewayPolicyTarget};

use crate::TenantConn;

/// One server's absolute requests and tokens in one limit window.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GatewayUsageWindow {
    /// Canonical JSON of the limit's `(subject, target)` key.
    pub limit_key: String,
    /// Start of the fixed one-minute window.
    pub window_start: DateTime<Utc>,
    /// Requests charged.
    pub requests: i64,
    /// Tokens charged.
    pub tokens: i64,
}

/// Calls running under one concurrency limit.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GatewayUsageConcurrency {
    /// Canonical JSON of the limit's `(subject, target)` key.
    pub limit_key: String,
    /// Calls running.
    pub active: i64,
}

/// Spend of one budget subject and target in one period: one server's
/// absolute total when written, other servers' summed total when read.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct GatewayBudgetSpend {
    /// Budget subject.
    pub subject: Json<GatewayPolicySubject>,
    /// Budget target: the provider attempts whose spend this row counts.
    pub target: Json<GatewayPolicyTarget>,
    /// Period start.
    pub period_start: DateTime<Utc>,
    /// Period end.
    pub period_end: DateTime<Utc>,
    /// Reserved cost of unsettled calls plus actual cost of settled ones, as
    /// exact decimal text.
    pub spend: String,
}
/// One server's usage to persist.
#[derive(Debug)]
pub struct GatewayUsageWrite<'a> {
    /// The contributing server process.
    pub server_id: Uuid,
    /// The server's absolute window totals; each replaces its row.
    pub windows: &'a [GatewayUsageWindow],
    /// Windows starting before this are pruned, for every server.
    pub window_floor: DateTime<Utc>,
    /// The server's running calls per concurrency limit; its rows for other
    /// limits are deleted.
    pub concurrency: &'a [GatewayUsageConcurrency],
    /// How long a concurrency row counts unless renewed, in seconds.
    pub concurrency_lease_seconds: f64,
    /// The server's absolute spend per budget period; each replaces its
    /// row, never adding to it.
    pub spend: &'a [GatewayBudgetSpend],
    /// Whether to write at all: `false` only reads the shared view, so a
    /// read prompted by another server's change neither rewrites rows nor
    /// renews leases.
    pub publish: bool,
}

/// Every other server's usage and the committed budget spend.
#[derive(Debug, Default)]
pub struct GatewayUsageView {
    /// Other servers' window totals at or after the write's floor, summed.
    pub windows: Vec<GatewayUsageWindow>,
    /// Other servers' unexpired running calls, summed per limit.
    pub concurrency: Vec<GatewayUsageConcurrency>,
    /// Other servers' spend of every budget period that has not ended,
    /// summed.
    pub spend: Vec<GatewayBudgetSpend>,
    /// This server's own persisted spend of every budget period that has
    /// not ended, which a process that forgot a tenant reads back rather
    /// than later overwriting it with a smaller total.
    pub own: Vec<GatewayBudgetSpend>,
}

/// Replaces the server's window rows with its absolute totals.
const UPSERT_WINDOWS_SQL: &str = r"
    INSERT INTO wyrd.gateway_usage_windows AS w (
        data_tenant_id, limit_key, window_start, server_id, requests, tokens
    )
    SELECT $1, u.limit_key, u.window_start, $2, u.requests, u.tokens
      FROM UNNEST($3::text[], $4::timestamptz[], $5::int8[], $6::int8[])
           AS u(limit_key, window_start, requests, tokens)
    ON CONFLICT (data_tenant_id, limit_key, window_start, server_id) DO UPDATE SET
        requests = EXCLUDED.requests,
        tokens = EXCLUDED.tokens
";

/// Prunes windows no admission reads.
const PRUNE_WINDOWS_SQL: &str = r"
    DELETE FROM wyrd.gateway_usage_windows WHERE window_start < $1
";

/// Deletes the server's concurrency rows for limits it no longer runs, and
/// every lapsed row.
const PRUNE_CONCURRENCY_SQL: &str = r"
    DELETE FROM wyrd.gateway_usage_concurrency
     WHERE (server_id = $1 AND NOT (limit_key = ANY($2::text[])))
        OR expires_at <= statement_timestamp()
";

/// Replaces and renews the server's concurrency rows.
const UPSERT_CONCURRENCY_SQL: &str = r"
    INSERT INTO wyrd.gateway_usage_concurrency AS c (
        data_tenant_id, limit_key, server_id, active, expires_at
    )
    SELECT $1, u.limit_key, $2, u.active,
           statement_timestamp() + make_interval(secs => $5)
      FROM UNNEST($3::text[], $4::int8[]) AS u(limit_key, active)
    ON CONFLICT (data_tenant_id, limit_key, server_id) DO UPDATE SET
        active = EXCLUDED.active,
        expires_at = EXCLUDED.expires_at
";

/// Replaces the server's spend totals.
const UPSERT_SPEND_SQL: &str = r"
    INSERT INTO wyrd.gateway_usage_spend AS s (
        data_tenant_id, subject, target, period_start, period_end, server_id, spend
    )
    SELECT $1, u.subject, u.target, u.period_start, u.period_end, $2, u.spend::numeric
      FROM UNNEST($3::jsonb[], $4::jsonb[], $5::timestamptz[], $6::timestamptz[], $7::text[])
           AS u(subject, target, period_start, period_end, spend)
    ON CONFLICT (data_tenant_id, subject, target, period_start, period_end, server_id)
    DO UPDATE SET spend = EXCLUDED.spend
";

/// Prunes spend of ended periods, which no admission reads.
const PRUNE_SPEND_SQL: &str = r"
    DELETE FROM wyrd.gateway_usage_spend WHERE period_end <= statement_timestamp()
";

/// Other servers' window totals: every other current server's rows plus the
/// previous release's shared counters, which carry no server identity and
/// are never this server's.
const WINDOWS_SQL: &str = r"
    SELECT limit_key, window_start,
           SUM(requests)::int8 AS requests, SUM(tokens)::int8 AS tokens
      FROM (
          SELECT limit_key, window_start, requests, tokens
            FROM wyrd.gateway_usage_windows
           WHERE server_id <> $1 AND window_start >= $2
          UNION ALL
          SELECT limit_key, window_start, requests, tokens
            FROM wyrd.gateway_limit_windows
           WHERE window_start >= $2
      ) AS w
     GROUP BY limit_key, window_start
";

/// Other servers' unexpired running calls: every other current server's
/// counts plus one per unexpired lease of the previous release.
const CONCURRENCY_SQL: &str = r"
    SELECT limit_key, SUM(active)::int8 AS active
      FROM (
          SELECT limit_key, active
            FROM wyrd.gateway_usage_concurrency
           WHERE server_id <> $1 AND expires_at > statement_timestamp()
          UNION ALL
          SELECT limit_key, 1
            FROM wyrd.gateway_call_leases
           WHERE expires_at > statement_timestamp()
      ) AS c
     GROUP BY limit_key
";

/// Other servers' spend per budget subject, target and unfinished period.
const SPEND_SQL: &str = r"
    SELECT subject, target, period_start, period_end, SUM(spend)::text AS spend
      FROM wyrd.gateway_usage_spend
     WHERE server_id <> $1 AND period_end > statement_timestamp()
     GROUP BY subject, target, period_start, period_end
";

/// This server's own spend per unfinished budget period.
const OWN_SPEND_SQL: &str = r"
    SELECT subject, target, period_start, period_end, spend::text AS spend
      FROM wyrd.gateway_usage_spend
     WHERE server_id = $1 AND period_end > statement_timestamp()
";

/// Persists one server's usage, unless the write does not publish, and reads
/// every other server's on the caller's transaction; the caller commits, and
/// only a committed result is a shared view that includes this write.
///
/// # Errors
/// Returns the SQLx error of the first statement Postgres rejects.
pub async fn sync_gateway_usage(
    conn: &mut TenantConn<'_>,
    write: &GatewayUsageWrite<'_>,
) -> Result<GatewayUsageView, Error> {
    if write.publish {
        publish(conn, write).await?;
    }
    let tx = conn.transaction();
    Ok(GatewayUsageView {
        windows: sqlx::query_as(WINDOWS_SQL)
            .bind(write.server_id)
            .bind(write.window_floor)
            .fetch_all(&mut **tx)
            .await?,
        concurrency: sqlx::query_as(CONCURRENCY_SQL)
            .bind(write.server_id)
            .fetch_all(&mut **tx)
            .await?,
        spend: sqlx::query_as(SPEND_SQL)
            .bind(write.server_id)
            .fetch_all(&mut **tx)
            .await?,
        own: sqlx::query_as(OWN_SPEND_SQL)
            .bind(write.server_id)
            .fetch_all(&mut **tx)
            .await?,
    })
}

/// Writes one server's absolute totals and prunes rows no admission reads.
///
/// # Errors
/// Returns the SQLx error of the first statement Postgres rejects.
async fn publish(conn: &mut TenantConn<'_>, write: &GatewayUsageWrite<'_>) -> Result<(), Error> {
    let tenant = conn.data_tenant_id().as_uuid();
    let tx = conn.transaction();
    if !write.windows.is_empty() {
        sqlx::query(UPSERT_WINDOWS_SQL)
            .bind(tenant)
            .bind(write.server_id)
            .bind(
                write
                    .windows
                    .iter()
                    .map(|w| w.limit_key.as_str())
                    .collect::<Vec<_>>(),
            )
            .bind(
                write
                    .windows
                    .iter()
                    .map(|w| w.window_start)
                    .collect::<Vec<_>>(),
            )
            .bind(write.windows.iter().map(|w| w.requests).collect::<Vec<_>>())
            .bind(write.windows.iter().map(|w| w.tokens).collect::<Vec<_>>())
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query(PRUNE_WINDOWS_SQL)
        .bind(write.window_floor)
        .execute(&mut **tx)
        .await?;
    let keys: Vec<&str> = write
        .concurrency
        .iter()
        .map(|c| c.limit_key.as_str())
        .collect();
    sqlx::query(PRUNE_CONCURRENCY_SQL)
        .bind(write.server_id)
        .bind(&keys)
        .execute(&mut **tx)
        .await?;
    if !write.concurrency.is_empty() {
        sqlx::query(UPSERT_CONCURRENCY_SQL)
            .bind(tenant)
            .bind(write.server_id)
            .bind(&keys)
            .bind(
                write
                    .concurrency
                    .iter()
                    .map(|c| c.active)
                    .collect::<Vec<_>>(),
            )
            .bind(write.concurrency_lease_seconds)
            .execute(&mut **tx)
            .await?;
    }
    if !write.spend.is_empty() {
        sqlx::query(UPSERT_SPEND_SQL)
            .bind(tenant)
            .bind(write.server_id)
            .bind(write.spend.iter().map(|s| &s.subject).collect::<Vec<_>>())
            .bind(write.spend.iter().map(|s| &s.target).collect::<Vec<_>>())
            .bind(
                write
                    .spend
                    .iter()
                    .map(|s| s.period_start)
                    .collect::<Vec<_>>(),
            )
            .bind(write.spend.iter().map(|s| s.period_end).collect::<Vec<_>>())
            .bind(
                write
                    .spend
                    .iter()
                    .map(|s| s.spend.as_str())
                    .collect::<Vec<_>>(),
            )
            .execute(&mut **tx)
            .await?;
    }
    sqlx::query(PRUNE_SPEND_SQL).execute(&mut **tx).await?;
    Ok(())
}
