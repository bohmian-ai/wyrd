//! Experiment tracking Run registration in `wyrd.experiment_runs`.
//!
//! One row per Run is the authority for its lifecycle and for what its
//! single writer may record next. Each statement runs on the caller's RLS
//! [`TenantConn`] and never commits; the caller locks the Run, decides, and
//! writes in one transaction. Tracking history is never stored here: the
//! server stages it to the `bifrost.experiments` tables after the
//! registration commits. Lifecycle timestamps come from
//! `statement_timestamp()`.
// raw-query grep allowlist: the Run registration table post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::{SqlError, TenantConn};

/// The columns of one registration row, by [`ExperimentRunRow`] field name.
macro_rules! columns {
    () => {
        "run_id, start_key, experiment_card_uid, parent_run_id, status, started_at, ended_at, \
         run_sequence, closed_sequence, last_request_key, last_request_hash, state, \
         metric_rows, association_rows"
    };
}

/// Register a Run, or return the row its start key already registered.
const REGISTER_SQL: &str = concat!(
    "INSERT INTO wyrd.experiment_runs (
         data_tenant_id, run_id, start_key, experiment_card_uid, parent_run_id, status,
         started_at, last_request_key, last_request_hash, state
     ) VALUES (wyrd.current_tenant(), $1, $2, $3, $4, 'running', statement_timestamp(),
               $2, $5, $6)
     ON CONFLICT (data_tenant_id, start_key) DO UPDATE SET start_key = EXCLUDED.start_key
     RETURNING ",
    columns!()
);

/// Read one Run.
const RUN_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.experiment_runs WHERE run_id = $1"
);

/// Read the Run one start key registered.
const STARTED_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.experiment_runs WHERE start_key = $1"
);

/// Read the Runs among the given ids.
const RUNS_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.experiment_runs WHERE run_id = ANY($1)"
);

/// Read one Run, locking its row for the transaction.
const LOCK_RUN_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.experiment_runs WHERE run_id = $1 FOR UPDATE"
);

/// Accept the next operation of a running Run, ending it when $7 is set.
const ACCEPT_SQL: &str = concat!(
    "UPDATE wyrd.experiment_runs
        SET run_sequence = run_sequence + 1,
            last_request_key = $2,
            last_request_hash = $3,
            state = $4,
            metric_rows = metric_rows + $5,
            association_rows = association_rows + $6,
            status = COALESCE($7, status),
            ended_at = CASE WHEN $7::text IS NULL THEN NULL ELSE statement_timestamp() END,
            closed_sequence = CASE WHEN $7::text IS NULL THEN NULL ELSE run_sequence + 1 END
      WHERE run_id = $1 AND status = 'running'
      RETURNING ",
    columns!()
);

/// List Runs newest first under the optional Experiment, status and parent
/// filters.
const LIST_SQL: &str = concat!(
    "SELECT ",
    columns!(),
    " FROM wyrd.experiment_runs
      WHERE ($1::text[] IS NULL OR experiment_card_uid = ANY($1))
        AND ($2::text[] IS NULL OR status = ANY($2))
        AND ($3::uuid IS NULL OR parent_run_id = $3)
      ORDER BY started_at DESC, run_id
      LIMIT $4"
);

/// One registered Run.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ExperimentRunRow {
    /// Server-minted Run id.
    pub run_id: Uuid,
    /// Idempotency key of the start that registered the Run.
    pub start_key: Uuid,
    /// Exact Experiment version the Run belongs to.
    pub experiment_card_uid: String,
    /// Parent Run, for a child trial.
    pub parent_run_id: Option<Uuid>,
    /// `running`, `finished`, `failed`, or `killed`.
    pub status: String,
    /// When the Run was registered.
    pub started_at: DateTime<Utc>,
    /// When the Run reached its terminal status.
    pub ended_at: Option<DateTime<Utc>>,
    /// Sequence of the last accepted operation; the start is 0.
    pub run_sequence: i64,
    /// Sequence of the terminal operation, once ended.
    pub closed_sequence: Option<i64>,
    /// Idempotency key of the last accepted operation.
    pub last_request_key: Uuid,
    /// Content hash of the last accepted operation.
    pub last_request_hash: String,
    /// The server's serialized current Run state.
    pub state: Value,
    /// Metric rows the accepted operations recorded.
    pub metric_rows: i64,
    /// Association rows the accepted operations recorded.
    pub association_rows: i64,
}

/// One Run to register.
#[derive(Debug, Clone, Copy)]
pub struct NewExperimentRun<'a> {
    /// Server-minted Run id, used only when the start is new.
    pub run_id: Uuid,
    /// Idempotency key of the start.
    pub start_key: Uuid,
    /// Content hash of the start request.
    pub start_hash: &'a str,
    /// Exact Experiment version.
    pub experiment_card_uid: &'a str,
    /// Parent Run, for a child trial.
    pub parent_run_id: Option<Uuid>,
    /// The server's serialized initial Run state.
    pub state: &'a Value,
}

/// One accepted operation of a running Run.
#[derive(Debug, Clone, Copy)]
pub struct ExperimentRunOperation<'a> {
    /// Idempotency key of the operation.
    pub key: Uuid,
    /// Content hash of the operation.
    pub hash: &'a str,
    /// The server's serialized Run state after the operation.
    pub state: &'a Value,
    /// Metric rows the operation records.
    pub metric_rows: i64,
    /// Association rows the operation records.
    pub association_rows: i64,
    /// Terminal status the operation ends the Run with, if it ends it.
    pub ended: Option<&'a str>,
}

/// Register `run`, or return the Run its start key already registered.
///
/// The second value is whether this call registered it.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write, including a parent
/// that is not a Run of the tenant.
pub async fn register_experiment_run(
    conn: &mut TenantConn<'_>,
    run: NewExperimentRun<'_>,
) -> Result<(ExperimentRunRow, bool), SqlError> {
    let row = sqlx::query_as::<_, ExperimentRunRow>(REGISTER_SQL)
        .bind(run.run_id)
        .bind(run.start_key)
        .bind(run.experiment_card_uid)
        .bind(run.parent_run_id)
        .bind(run.start_hash)
        .bind(run.state)
        .fetch_one(&mut **conn.transaction())
        .await?;
    let registered = row.run_id == run.run_id;
    Ok((row, registered))
}

/// Read the Run the start key `start_key` registered, if any.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn started_experiment_run(
    conn: &mut TenantConn<'_>,
    start_key: Uuid,
) -> Result<Option<ExperimentRunRow>, SqlError> {
    Ok(sqlx::query_as::<_, ExperimentRunRow>(STARTED_SQL)
        .bind(start_key)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// Read the Run `run_id`, locking its row for the transaction when
/// `for_update`, so one writer decides at a time.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn experiment_run(
    conn: &mut TenantConn<'_>,
    run_id: Uuid,
    for_update: bool,
) -> Result<Option<ExperimentRunRow>, SqlError> {
    let sql = if for_update { LOCK_RUN_SQL } else { RUN_SQL };
    Ok(sqlx::query_as::<_, ExperimentRunRow>(sql)
        .bind(run_id)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// Read the tenant's Runs among `run_ids`, in no particular order.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn experiment_runs(
    conn: &mut TenantConn<'_>,
    run_ids: &[Uuid],
) -> Result<Vec<ExperimentRunRow>, SqlError> {
    Ok(sqlx::query_as::<_, ExperimentRunRow>(RUNS_SQL)
        .bind(run_ids)
        .fetch_all(&mut **conn.transaction())
        .await?)
}

/// Accept `operation` as the next operation of the running Run `run_id`,
/// returning the Run after it; `None` when the Run is absent or not running.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the write.
pub async fn accept_experiment_run_operation(
    conn: &mut TenantConn<'_>,
    run_id: Uuid,
    operation: ExperimentRunOperation<'_>,
) -> Result<Option<ExperimentRunRow>, SqlError> {
    Ok(sqlx::query_as::<_, ExperimentRunRow>(ACCEPT_SQL)
        .bind(run_id)
        .bind(operation.key)
        .bind(operation.hash)
        .bind(operation.state)
        .bind(operation.metric_rows)
        .bind(operation.association_rows)
        .bind(operation.ended)
        .fetch_optional(&mut **conn.transaction())
        .await?)
}

/// List the tenant's Runs newest first, at most `limit`, narrowed to the
/// Experiments in `experiments`, the statuses in `statuses` and the parent
/// `parent_run_id` when each is given.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the read.
pub async fn list_experiment_runs(
    conn: &mut TenantConn<'_>,
    experiments: Option<&[String]>,
    statuses: Option<&[String]>,
    parent_run_id: Option<Uuid>,
    limit: i64,
) -> Result<Vec<ExperimentRunRow>, SqlError> {
    Ok(sqlx::query_as::<_, ExperimentRunRow>(LIST_SQL)
        .bind(experiments)
        .bind(statuses)
        .bind(parent_run_id)
        .bind(limit)
        .fetch_all(&mut **conn.transaction())
        .await?)
}
