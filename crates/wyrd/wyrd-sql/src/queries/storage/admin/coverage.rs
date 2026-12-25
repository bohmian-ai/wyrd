//! Coordination state proving that recorded storage history is complete.
//!
//! `wyrd.storage_producers` holds one row per live server incarnation that can
//! change managed objects; `wyrd.storage_coverage` holds the interval of each
//! tenant's storage history proven from those servers' records. A gap ends the
//! interval at `uncertain_from` until a new baseline replaces it. The hourly
//! measurements themselves live in Bifrost.
//!
//! Every write that depends on an earlier read compares the row's `revision`,
//! and a baseline also compares `uncertain_at`, so a stale reducer or one that
//! raced a new gap changes nothing.
// raw-query grep allowlist: the coverage tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::time::Duration;

use sqlx::types::Uuid;
use sqlx::types::chrono::{DateTime, Utc};

use crate::error::SqlError;
use crate::operator_pool::OperatorPool;

/// One tenant's `wyrd.storage_coverage` row with the deployment frontier it
/// was read under.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct StorageCoverageRow {
    /// Start of the proven interval; `None` before the first baseline.
    pub covered_from: Option<DateTime<Utc>>,
    /// Exclusive end of the proven, published interval.
    pub verified_through: Option<DateTime<Utc>>,
    /// Arrival time up to which recorded facts were already considered.
    pub facts_seen_through: Option<DateTime<Utc>>,
    /// First instant that cannot be proven; `None` while coverage holds.
    pub uncertain_from: Option<DateTime<Utc>>,
    /// When that uncertainty was last reported.
    pub uncertain_at: Option<DateTime<Utc>>,
    /// Revision of the latest claimed publication.
    pub revision: i64,
    /// Instant every registered producer has covered; `None` when no
    /// producer is registered, which proves nothing.
    pub frontier: Option<DateTime<Utc>>,
    /// PostgreSQL's clock at the read.
    pub read_at: DateTime<Utc>,
}

/// Registers `producer` as covered from now, before it changes any object.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn register_storage_producer(
    operator: &OperatorPool,
    producer: Uuid,
) -> Result<(), SqlError> {
    sqlx::query("INSERT INTO wyrd.storage_producers (producer_id) VALUES ($1)")
        .bind(producer)
        .execute(operator.pool())
        .await?;
    Ok(())
}

/// Reports `producer` alive and covered through `covered_through`, after
/// ending the coverage of every tenant in `gaps` at its instant.
///
/// Both land in one statement, so coverage never passes an unreported gap.
/// The watermark only moves forward, and not while `local_now`, the clock
/// that stamped the producer's effects, differs from PostgreSQL's by more
/// than `clock_bound`. Returns the recorded watermark, or `None` when the
/// producer is no longer registered.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn advance_storage_producer(
    operator: &OperatorPool,
    producer: Uuid,
    covered_through: DateTime<Utc>,
    local_now: DateTime<Utc>,
    clock_bound: Duration,
    gaps: &[(Uuid, DateTime<Utc>)],
) -> Result<Option<DateTime<Utc>>, SqlError> {
    let (tenants, instants): (Vec<Uuid>, Vec<DateTime<Utc>>) = gaps.iter().copied().unzip();
    let covered = sqlx::query_scalar(
        "WITH marked AS (
             UPDATE wyrd.storage_coverage c
                SET uncertain_from = LEAST(c.uncertain_from, g.at),
                    uncertain_at = statement_timestamp()
               FROM unnest($5::uuid[], $6::timestamptz[]) AS g(tenant_id, at)
              WHERE c.data_tenant_id = g.tenant_id
         )
         UPDATE wyrd.storage_producers
            SET covered_through = CASE
                    WHEN abs(extract(epoch FROM statement_timestamp() - $3)) <= $4
                    THEN GREATEST(covered_through, $2)
                    ELSE covered_through
                END,
                seen_at = statement_timestamp()
          WHERE producer_id = $1
         RETURNING covered_through",
    )
    .bind(producer)
    .bind(covered_through)
    .bind(local_now)
    .bind(clock_bound.as_secs_f64())
    .bind(tenants)
    .bind(instants)
    .fetch_optional(operator.pool())
    .await?;
    Ok(covered)
}

/// Removes `producer`, which stopped changing objects with every effect
/// recorded, so later idle time needs no coverage from it.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn close_storage_producer(
    operator: &OperatorPool,
    producer: Uuid,
) -> Result<(), SqlError> {
    sqlx::query("DELETE FROM wyrd.storage_producers WHERE producer_id = $1")
        .bind(producer)
        .execute(operator.pool())
        .await?;
    Ok(())
}

/// Registers `producer` as the replacement of an incarnation another server
/// declared lost, ending every tenant's coverage at `lost_from`, the last
/// instant that incarnation proved.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn replace_storage_producer(
    operator: &OperatorPool,
    producer: Uuid,
    lost_from: DateTime<Utc>,
) -> Result<(), SqlError> {
    sqlx::query(
        "WITH marked AS (
             UPDATE wyrd.storage_coverage
                SET uncertain_from = LEAST(uncertain_from, $2),
                    uncertain_at = statement_timestamp()
         )
         INSERT INTO wyrd.storage_producers (producer_id) VALUES ($1)",
    )
    .bind(producer)
    .bind(lost_from)
    .execute(operator.pool())
    .await?;
    Ok(())
}

/// Removes every producer silent for longer than `silence` and ends every
/// tenant's coverage at the earliest instant one of them proved, since a lost
/// server could have written to any workspace. Returns the tenants affected.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn expire_storage_producers(
    operator: &OperatorPool,
    silence: Duration,
) -> Result<u64, SqlError> {
    let marked = sqlx::query(
        "WITH lost AS (
             DELETE FROM wyrd.storage_producers
              WHERE seen_at < statement_timestamp() - make_interval(secs => $1)
             RETURNING covered_through
         ), gap AS (SELECT min(covered_through) AS at FROM lost)
         UPDATE wyrd.storage_coverage
            SET uncertain_from = LEAST(uncertain_from, gap.at),
                uncertain_at = statement_timestamp()
           FROM gap
          WHERE gap.at IS NOT NULL",
    )
    .bind(silence.as_secs_f64())
    .execute(operator.pool())
    .await?;
    Ok(marked.rows_affected())
}

/// Reads `tenant`'s coverage and the producer frontier in one statement,
/// first creating the row, uncertain from now, when the tenant has none.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects either statement, including a
/// tenant that no longer exists.
// tenant-isolation: cross-tenant OperatorPool
pub async fn storage_coverage(
    operator: &OperatorPool,
    tenant: Uuid,
) -> Result<StorageCoverageRow, SqlError> {
    sqlx::query(
        "INSERT INTO wyrd.storage_coverage (data_tenant_id) VALUES ($1)
         ON CONFLICT (data_tenant_id) DO NOTHING",
    )
    .bind(tenant)
    .execute(operator.pool())
    .await?;
    let row = sqlx::query_as::<_, StorageCoverageRow>(
        "SELECT covered_from, verified_through, facts_seen_through,
                uncertain_from, uncertain_at, revision,
                (SELECT min(covered_through) FROM wyrd.storage_producers) AS frontier,
                statement_timestamp() AS read_at
           FROM wyrd.storage_coverage
          WHERE data_tenant_id = $1",
    )
    .bind(tenant)
    .fetch_one(operator.pool())
    .await?;
    Ok(row)
}

/// Starts a new proven interval for `tenant` at `covered_from`, clearing the
/// gap `seen` reported. Returns whether it applied: a newer gap or
/// publication leaves the row unchanged. It takes the next revision, so a
/// publication claimed before it can no longer commit.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn begin_storage_coverage(
    operator: &OperatorPool,
    tenant: Uuid,
    seen: &StorageCoverageRow,
    covered_from: DateTime<Utc>,
) -> Result<bool, SqlError> {
    let updated = sqlx::query(
        "UPDATE wyrd.storage_coverage
            SET covered_from = $2, verified_through = $2, facts_seen_through = $3,
                uncertain_from = NULL, uncertain_at = NULL,
                revision = revision + 1
          WHERE data_tenant_id = $1 AND revision = $4 AND uncertain_at = $5",
    )
    .bind(tenant)
    .bind(covered_from)
    .bind(seen.read_at)
    .bind(seen.revision)
    .bind(seen.uncertain_at)
    .execute(operator.pool())
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Claims the next publication revision for `tenant`, withdrawing every hour
/// from `from` on until [`commit_storage_hours`] verifies it again. `None`
/// when another reducer claimed one since `seen_revision`.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn claim_storage_revision(
    operator: &OperatorPool,
    tenant: Uuid,
    seen_revision: i64,
    from: DateTime<Utc>,
) -> Result<Option<i64>, SqlError> {
    let revision = sqlx::query_scalar(
        "UPDATE wyrd.storage_coverage
            SET revision = revision + 1, verified_through = LEAST(verified_through, $3)
          WHERE data_tenant_id = $1 AND revision = $2
         RETURNING revision",
    )
    .bind(tenant)
    .bind(seen_revision)
    .bind(from)
    .fetch_optional(operator.pool())
    .await?;
    Ok(revision)
}

/// Records that `revision` published `tenant`'s hours through
/// `verified_through` from facts seen through `facts_seen_through`, ending
/// coverage at `ambiguous_from` when the facts there have no provable order.
/// Returns whether `revision` is still the latest claimed.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn commit_storage_hours(
    operator: &OperatorPool,
    tenant: Uuid,
    revision: i64,
    verified_through: DateTime<Utc>,
    facts_seen_through: DateTime<Utc>,
    ambiguous_from: Option<DateTime<Utc>>,
) -> Result<bool, SqlError> {
    let updated = sqlx::query(
        "UPDATE wyrd.storage_coverage
            SET verified_through = $3, facts_seen_through = $4,
                uncertain_from = LEAST(uncertain_from, $5),
                uncertain_at = CASE WHEN $5::timestamptz IS NULL THEN uncertain_at
                                    ELSE statement_timestamp() END
          WHERE data_tenant_id = $1 AND revision = $2",
    )
    .bind(tenant)
    .bind(revision)
    .bind(verified_through)
    .bind(facts_seen_through)
    .bind(ambiguous_from)
    .execute(operator.pool())
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// The paths among `paths` that only upload sessions which never completed
/// name, so an object found there is an unfinished upload rather than an
/// unrecorded one.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the query.
// tenant-isolation: cross-tenant OperatorPool
pub async fn unfinished_upload_paths(
    operator: &OperatorPool,
    tenant: Uuid,
    paths: &[String],
) -> Result<Vec<String>, SqlError> {
    let unfinished = sqlx::query_scalar(
        "SELECT storage_path FROM wyrd.storage_multipart_uploads
          WHERE data_tenant_id = $1 AND storage_path = ANY($2)
          GROUP BY storage_path
         HAVING bool_and(status <> 'completed')",
    )
    .bind(tenant)
    .bind(paths)
    .fetch_all(operator.pool())
    .await?;
    Ok(unfinished)
}
