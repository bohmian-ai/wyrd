//! Workspace deletion: the request, its recovery, holds, and staged removal.
//!
//! One `platform.workspace_deletions` row owns the lifecycle
//! `pending → restored | removing → removed`. [`request`] and [`restore`] run
//! in the caller's audited operator transaction and change the tenant's
//! directory status, its authorization revision and its row together, so every
//! replica starts or stops refusing the workspace at that commit.
//! [`start_removal`] is the only way out of `pending` that cannot be undone,
//! and it re-checks recovery, holds and billing under the row's lock; its caller
//! commits it together with the first removed rows, so `pending` means nothing
//! is gone and `removing` that something is. An approval whose reason the
//! workspace paid away ends in `restored` instead, back under review.
//!
//! Every decision advances `revision`. The server keeps each one outside the
//! database as well ([`DeletionDecision`]), and [`reapply`] puts back the ones
//! a restored database lost.
//!
//! Nonpayment has its own state and clock. It shares only the removal, through
//! [`DeletionOrigin::OperatorApproval`], which has no recovery window.
// raw-query grep allowlist: the tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{AssertSqlSafe, Error, FromRow};
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::{OperatorPool, TenantConn};

/// Why a workspace is being deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum DeletionOrigin {
    /// One of its administrators asked; they can undo it for a time.
    WorkspaceRequest,
    /// An operator approved erasing it after review; there is no undo.
    OperatorApproval,
}

/// Where a deletion stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum DeletionState {
    /// Accepted; nothing is removed yet.
    Pending,
    /// Undone by an administrator.
    Restored,
    /// Being removed; it can no longer be undone.
    Removing,
    /// A complete pass over every live store found nothing left.
    Removed,
}

/// One workspace's deletion.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, Serialize, Deserialize)]
pub struct WorkspaceDeletionRow {
    /// The workspace.
    pub data_tenant_id: Uuid,
    /// Advanced by every decision.
    pub revision: i64,
    /// Latest revision kept outside the database.
    #[serde(skip)]
    pub journaled_revision: i64,
    /// Why it is being deleted.
    pub origin: DeletionOrigin,
    /// Where it stands.
    pub state: DeletionState,
    /// Who asked.
    pub requested_by: Uuid,
    /// When they asked.
    pub requested_at: DateTime<Utc>,
    /// Until when an administrator can undo it; `None` without a window.
    pub recover_until: Option<DateTime<Utc>>,
    /// Who undid it.
    pub restored_by: Option<Uuid>,
    /// When it was undone.
    pub restored_at: Option<DateTime<Utc>>,
    /// Administrators already told of the request.
    pub notified: Vec<Uuid>,
    /// When every administrator with a verified address had been told.
    pub notified_at: Option<DateTime<Utc>>,
    /// What last kept removal from starting.
    #[serde(skip)]
    pub blocked_by: Vec<String>,
    /// When removal began.
    pub removing_at: Option<DateTime<Utc>>,
    /// When nothing was left in any live store.
    pub removed_at: Option<DateTime<Utc>>,
    /// When the last backup holding the data expires, once known.
    pub copies_expire_at: Option<DateTime<Utc>>,
}

/// One reason removal must wait, placed by an operator.
#[derive(Debug, Clone, PartialEq, Eq, FromRow, Serialize, Deserialize)]
pub struct WorkspaceHoldRow {
    /// The hold.
    pub hold_id: Uuid,
    /// Why it was placed.
    pub reason: String,
    /// Who placed it.
    pub placed_by: Uuid,
    /// When.
    pub placed_at: DateTime<Utc>,
    /// The platform principal that released it; absent while it is in force.
    #[serde(default)]
    pub released_by: Option<Uuid>,
    /// When it was released.
    #[serde(default)]
    pub released_at: Option<DateTime<Utc>>,
}

/// One decision as it is kept outside the database, with every hold ever placed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletionDecision {
    /// The deletion as decided.
    pub deletion: WorkspaceDeletionRow,
    /// Every hold placed on the workspace so far, with its release.
    pub holds: Vec<WorkspaceHoldRow>,
}

impl DeletionDecision {
    /// Whether `other` records the same decision. Only what the background
    /// pass changes without a new revision may differ: who was told, what
    /// blocks removal, and what is known to be in the journal.
    pub fn same_as(&self, other: &Self) -> bool {
        let deletion = WorkspaceDeletionRow {
            journaled_revision: self.deletion.journaled_revision,
            notified: self.deletion.notified.clone(),
            notified_at: self.deletion.notified_at,
            blocked_by: self.deletion.blocked_by.clone(),
            ..other.deletion.clone()
        };
        self.deletion == deletion && self.holds == other.holds
    }
}

/// What became of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestOutcome {
    /// The workspace is fenced and its deletion recorded.
    Requested(Box<WorkspaceDeletionRow>),
    /// The typed name is not the workspace's current name.
    NameMismatch,
    /// The workspace is not in ordinary use, so there is nothing to request.
    Unavailable,
    /// These keep an operator-approved erasure from being accepted: `hold`,
    /// `subscription`, `payment`.
    Blocked(Vec<String>),
}

/// The columns of [`WorkspaceDeletionRow`].
const COLUMNS: &str = "data_tenant_id, revision, journaled_revision, origin, state, \
    requested_by, requested_at, recover_until, restored_by, restored_at, notified, notified_at, \
    blocked_by, removing_at, removed_at, copies_expire_at";

/// Moves a workspace between directory states and makes every replica drop
/// what it cached about it: its authority, which decides whether any token
/// minted earlier still works, and its policy, which admits new work.
const MOVE_STATUS_SQL: &str = "
WITH moved AS (
    UPDATE platform.tenants
       SET status = $2, updated_at = statement_timestamp(),
           deleted_at = CASE WHEN $2 = 'deleted'
                             THEN COALESCE(deleted_at, statement_timestamp()) END,
           signup_creator_key = CASE WHEN $2 <> 'deleted' THEN signup_creator_key END
     WHERE data_tenant_id = $1 AND status = ANY($3)
    RETURNING data_tenant_id
), advanced AS (
    INSERT INTO wyrd.auth_authorization_revisions (data_tenant_id, revision)
    SELECT data_tenant_id, 1 FROM moved
    ON CONFLICT (data_tenant_id) DO UPDATE
       SET revision = wyrd.auth_authorization_revisions.revision + 1,
           updated_at = statement_timestamp()
    RETURNING data_tenant_id, revision
)
SELECT pg_notify('wyrd_authorization', data_tenant_id::text || ':' || revision::text)::text,
       pg_notify('wyrd_tenant_policy', data_tenant_id::text)::text
  FROM advanced";

/// Cancels the workspace's unfinished executions and tells their runners.
const STOP_WORK_SQL: &str = r#"
UPDATE wyrd.verifier_executions
   SET status = 'cancelled', lease_expires_at = NULL, next_attempt_at = NULL,
       error = '{"code":"workspace_deleting","message":"the workspace is being deleted"}'::jsonb,
       settled_at = statement_timestamp(), updated_at = statement_timestamp()
 WHERE data_tenant_id = $1 AND status IN ('pending', 'retrying', 'running')"#;

/// What keeps a due deletion from becoming irreversible, and whether an unpaid
/// renewal is still under operator review. A plan still inside its paid period,
/// a checkout that may still settle, and a cycle whose invoice, correction or
/// payment is outstanding each wait their turn. The unpaid renewal of a
/// subscription already closed for it does not: neither a workspace's own
/// deletion nor an approved one waits for money that may never come.
///
/// `$2` says an operator approved the erasure, which only a review justifies.
const BLOCKED_SQL: &str = "
WITH review AS (
    SELECT EXISTS (
        SELECT 1 FROM wyrd.subscription_cycles
         WHERE data_tenant_id = $1 AND delinquency->>'stage' = 'review'
           AND delinquency->>'ended' IS NULL
           AND invoice->'receipt'->>'paid_at' IS NULL) AS stands)
SELECT review.stands AS in_review, array_remove(ARRAY[
    CASE WHEN EXISTS (SELECT 1 FROM platform.workspace_holds
                       WHERE data_tenant_id = $1 AND released_at IS NULL)
         THEN 'hold' END,
    CASE WHEN EXISTS (SELECT 1 FROM wyrd.subscription_cycles
                       WHERE data_tenant_id = $1 AND ends_at > statement_timestamp()
                         AND segments #>> '{-1,plan,pricing,base_fee}' <> '0')
         THEN 'subscription' END,
    CASE WHEN EXISTS (SELECT 1 FROM wyrd.subscription_operations
                       WHERE data_tenant_id = $1 AND state = 'pending')
           OR ($2 AND NOT review.stands)
           OR EXISTS (
              SELECT 1 FROM wyrd.subscription_cycles
               WHERE data_tenant_id = $1 AND due_at IS NOT NULL
                 AND ends_at <= statement_timestamp()
                 AND (delinquency->>'stage' IN ('closed', 'review')
                      AND delinquency->>'ended' IS NULL) IS NOT TRUE)
         THEN 'payment' END], NULL) AS waits_for
  FROM review";

/// What [`BLOCKED_SQL`] found.
#[derive(FromRow)]
struct Blocks {
    /// Whether an unpaid renewal is still under operator review.
    in_review: bool,
    /// Why removal must wait: `hold`, `subscription`, `payment`.
    waits_for: Vec<String>,
}

impl Blocks {
    /// Whether an approved erasure lost its reason: the reviewed renewal was
    /// paid or ended, or the workspace runs a paid subscription again.
    fn void_approval(&self) -> bool {
        !self.in_review || self.waits_for.iter().any(|by| by == "subscription")
    }
}

/// What [`BLOCKED_SQL`] finds against `tenant`'s removal, for an erasure an
/// operator approved or not. The caller holds the billing lock.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
async fn blocks(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    approved: bool,
) -> Result<Blocks, Error> {
    sqlx::query_as(BLOCKED_SQL)
        .bind(tenant.as_uuid())
        .bind(approved)
        .fetch_one(&mut **conn.transaction())
        .await
}

/// Runs [`MOVE_STATUS_SQL`]; whether the workspace was in one of `from`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the statement.
async fn move_status(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    from: &[&str],
    to: &str,
) -> Result<bool, Error> {
    Ok(sqlx::query(MOVE_STATUS_SQL)
        .bind(tenant.as_uuid())
        .bind(to)
        .bind(from)
        .fetch_optional(&mut **conn.transaction())
        .await?
        .is_some())
}

/// Takes the policy row that every billing write takes first. A transition
/// that also changes billing takes it before [`lock_workspace`].
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the statement.
async fn lock_billing(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<(), Error> {
    sqlx::query("SELECT 1 FROM wyrd.tenant_policies WHERE data_tenant_id = $1 FOR UPDATE")
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Makes the caller's transaction the only one changing `tenant`'s deletion or
/// holds until it ends, also while there is no deletion row to lock yet.
///
/// Every transition takes this before the deletion's own row, so two never
/// wait for each other. [`request`] takes the same row while reading the name.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the statement.
async fn lock_workspace(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<(), Error> {
    sqlx::query("SELECT 1 FROM platform.tenants WHERE data_tenant_id = $1 FOR NO KEY UPDATE")
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await
        .map(|_| ())
}

/// Reads a workspace's latest deletion and whether it can still be undone.
fn deletion_sql() -> String {
    format!(
        "SELECT {COLUMNS},
                state = 'pending' AND COALESCE(recover_until > statement_timestamp(), false)
                    AS recoverable
           FROM platform.workspace_deletions WHERE data_tenant_id = $1"
    )
}

/// Reads one workspace's latest deletion with whether it can still be undone,
/// on the database clock.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn deletion(
    operator: &OperatorPool,
    tenant: DataTenantId,
) -> Result<Option<(WorkspaceDeletionRow, bool)>, Error> {
    /// The row beside its derived recoverability.
    #[derive(FromRow)]
    struct Read {
        #[sqlx(flatten)]
        row: WorkspaceDeletionRow,
        recoverable: bool,
    }
    Ok(sqlx::query_as::<_, Read>(AssertSqlSafe(deletion_sql()))
        .bind(tenant.as_uuid())
        .fetch_optional(operator.pool())
        .await?
        .map(|read| (read.row, read.recoverable)))
}

/// Fences `tenant` and records its deletion in the caller's operator
/// transaction: from the commit on, no credential, session or background work
/// of the workspace is admitted, and its unfinished executions are cancelled.
///
/// `name` must be the workspace's exact current name, compared under the same
/// lock the fence takes. `recovery` is how long an administrator can undo it;
/// `None` records an operator-approved erasure, which also takes a workspace
/// already suspended and is refused while anything but the unpaid renewal under
/// review would block its removal. A suspended workspace, which is as closed as
/// a deleting one, stays marked suspended until its removal starts, so
/// withdrawing the approval never lifts the suspension.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn request(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    by: Uuid,
    name: &str,
    recovery: Option<Duration>,
) -> Result<RequestOutcome, Error> {
    if recovery.is_none() {
        lock_billing(conn, tenant).await?;
    }
    let current: Option<String> = sqlx::query_scalar(
        "SELECT display_name FROM platform.tenants
          WHERE data_tenant_id = $1 AND data_tenant_id <> $2 FOR UPDATE",
    )
    .bind(tenant.as_uuid())
    .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await?;
    let Some(current) = current else {
        return Ok(RequestOutcome::Unavailable);
    };
    if current != name {
        return Ok(RequestOutcome::NameMismatch);
    }
    if recovery.is_none() {
        let blocked = blocks(conn, tenant, true).await?.waits_for;
        if !blocked.is_empty() {
            return Ok(RequestOutcome::Blocked(blocked));
        }
    }
    if !move_status(conn, tenant, &["active"], "deleting").await?
        && (recovery.is_some() || !suspended(conn, tenant).await?)
    {
        return Ok(RequestOutcome::Unavailable);
    }
    sqlx::query(STOP_WORK_SQL)
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
    let row: Option<WorkspaceDeletionRow> = sqlx::query_as(AssertSqlSafe(format!(
        "INSERT INTO platform.workspace_deletions
                (data_tenant_id, revision, origin, state, requested_by, requested_at, recover_until)
         VALUES ($1, 1, $2, 'pending', $3, statement_timestamp(), statement_timestamp() + $4)
         ON CONFLICT (data_tenant_id) DO UPDATE
            SET revision = platform.workspace_deletions.revision + 1,
                origin = EXCLUDED.origin, state = 'pending',
                requested_by = EXCLUDED.requested_by, requested_at = EXCLUDED.requested_at,
                recover_until = EXCLUDED.recover_until, restored_by = NULL, restored_at = NULL,
                notified = '{{}}', notified_at = NULL, blocked_by = '{{}}',
                next_attempt_at = statement_timestamp()
          WHERE platform.workspace_deletions.state = 'restored'
         RETURNING {COLUMNS}"
    )))
    .bind(tenant.as_uuid())
    .bind(if recovery.is_some() {
        DeletionOrigin::WorkspaceRequest
    } else {
        DeletionOrigin::OperatorApproval
    })
    .bind(by)
    .bind(recovery)
    .fetch_optional(&mut **conn.transaction())
    .await?;
    Ok(row.map_or(RequestOutcome::Unavailable, |row| {
        RequestOutcome::Requested(Box::new(row))
    }))
}

/// Whether an operator suspended `tenant`.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
async fn suspended(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<bool, Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM platform.tenants
                         WHERE data_tenant_id = $1 AND status = 'suspended')",
    )
    .bind(tenant.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
}

/// Undoes a pending deletion before its recovery ends, in the caller's
/// operator transaction, and admits the workspace again. Renewals stay off and
/// nothing measured is reset. `None` when there is nothing left to undo.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn restore(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    by: Uuid,
) -> Result<Option<WorkspaceDeletionRow>, Error> {
    lock_workspace(conn, tenant).await?;
    let row = sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE platform.workspace_deletions
            SET state = 'restored', revision = revision + 1, restored_by = $2,
                restored_at = statement_timestamp(), blocked_by = '{{}}',
                next_attempt_at = statement_timestamp()
          WHERE data_tenant_id = $1 AND state = 'pending'
            AND recover_until > statement_timestamp()
         RETURNING {COLUMNS}"
    )))
    .bind(tenant.as_uuid())
    .bind(by)
    .fetch_optional(&mut **conn.transaction())
    .await?;
    if row.is_some() {
        move_status(conn, tenant, &["deleting"], "active").await?;
    }
    Ok(row)
}

/// Places a hold, which stops removal of the workspace from starting. The
/// caller chose `hold_id`; repeating it changes nothing.
///
/// Returns `false` when removal already began or the workspace is gone, which
/// a hold can no longer help.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn place_hold(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    hold_id: Uuid,
    by: Uuid,
    reason: &str,
) -> Result<bool, Error> {
    lock_workspace(conn, tenant).await?;
    // The pending row's lock orders this against `start_removal`.
    let state: Option<DeletionState> = sqlx::query_scalar(
        "SELECT state FROM platform.workspace_deletions WHERE data_tenant_id = $1 FOR UPDATE",
    )
    .bind(tenant.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await?;
    if matches!(
        state,
        Some(DeletionState::Removing | DeletionState::Removed)
    ) {
        return Ok(false);
    }
    let placed = sqlx::query(
        "INSERT INTO platform.workspace_holds
                (data_tenant_id, hold_id, reason, placed_by, placed_at)
         SELECT data_tenant_id, $2, $3, $4, statement_timestamp()
           FROM platform.tenants WHERE data_tenant_id = $1 AND deleted_at IS NULL
         ON CONFLICT DO NOTHING",
    )
    .bind(tenant.as_uuid())
    .bind(hold_id)
    .bind(reason)
    .bind(by)
    .execute(&mut **conn.transaction())
    .await?
    .rows_affected()
        > 0;
    if placed {
        advance(conn, tenant).await?;
    }
    Ok(placed)
}

/// Releases a hold; `false` when it is not in force.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn release_hold(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    hold_id: Uuid,
    by: Uuid,
) -> Result<bool, Error> {
    lock_workspace(conn, tenant).await?;
    let released = sqlx::query(
        "UPDATE platform.workspace_holds
            SET released_by = $3, released_at = statement_timestamp()
          WHERE data_tenant_id = $1 AND hold_id = $2 AND released_at IS NULL",
    )
    .bind(tenant.as_uuid())
    .bind(hold_id)
    .bind(by)
    .execute(&mut **conn.transaction())
    .await?
    .rows_affected()
        > 0;
    if released {
        advance(conn, tenant).await?;
    }
    Ok(released)
}

/// Makes changed holds part of a new decision, if a deletion was ever
/// requested, and looks at it now. An undone one advances too: its journaled
/// entry has the holds as they were.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
async fn advance(conn: &mut TenantConn<'_>, tenant: DataTenantId) -> Result<(), Error> {
    sqlx::query(
        "UPDATE platform.workspace_deletions
            SET revision = revision + 1, next_attempt_at = statement_timestamp()
          WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .execute(&mut **conn.transaction())
    .await
    .map(|_| ())
}

/// The workspace's holds in force, oldest first.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn holds(
    operator: &OperatorPool,
    tenant: DataTenantId,
) -> Result<Vec<WorkspaceHoldRow>, Error> {
    let mut holds: Vec<WorkspaceHoldRow> = sqlx::query_as(HOLDS_SQL)
        .bind(tenant.as_uuid())
        .fetch_all(operator.pool())
        .await?;
    holds.sort_by_key(|hold| (hold.placed_at, hold.hold_id));
    Ok(holds)
}

/// A workspace's holds in force, in no order.
const HOLDS_SQL: &str = "
SELECT hold_id, reason, placed_by, placed_at, released_by, released_at
  FROM platform.workspace_holds
 WHERE data_tenant_id = $1 AND released_at IS NULL";

/// Reads `tenant`'s latest decision as it is kept outside the database, with
/// every hold it ever had, in the caller's operator transaction. The row's
/// lock makes both the state of one revision.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn decision(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
) -> Result<Option<DeletionDecision>, Error> {
    let deletion: Option<WorkspaceDeletionRow> = sqlx::query_as(AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM platform.workspace_deletions
          WHERE data_tenant_id = $1 FOR SHARE"
    )))
    .bind(tenant.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await?;
    let Some(deletion) = deletion else {
        return Ok(None);
    };
    let holds = sqlx::query_as(
        "SELECT hold_id, reason, placed_by, placed_at, released_by, released_at
           FROM platform.workspace_holds WHERE data_tenant_id = $1 ORDER BY placed_at, hold_id",
    )
    .bind(tenant.as_uuid())
    .fetch_all(&mut **conn.transaction())
    .await?;
    Ok(Some(DeletionDecision { deletion, holds }))
}

/// Who stopped `operation`'s plan from renewing, in the caller's operator
/// transaction: the administrator whose deletion request it was reserved
/// before, undone or not, or the one whose deletion is still in force. Absent
/// for a purchase made after a deletion was undone.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the statement.
pub async fn renewal_stopped_by(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    operation: Uuid,
) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT d.requested_by
           FROM platform.workspace_deletions d
           JOIN wyrd.subscription_operations o USING (data_tenant_id)
          WHERE d.data_tenant_id = $1 AND o.operation_id = $2
            AND (d.state <> 'restored' OR o.created_at < d.requested_at)",
    )
    .bind(tenant.as_uuid())
    .bind(operation)
    .fetch_optional(&mut **conn.transaction())
    .await
}

/// The deletion whose work has been due longest and that no pass holds.
const DUE_SQL: &str = "
SELECT data_tenant_id FROM platform.workspace_deletions
 WHERE (state IN ('pending','removing') OR journaled_revision < revision)
   AND next_attempt_at <= statement_timestamp()
 ORDER BY next_attempt_at LIMIT 1 FOR UPDATE SKIP LOCKED";

/// Takes one deletion with work due, for `lease`. A pass that dies leaves it
/// due again once the lease ends; two replicas never take the same one.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the statement.
// tenant-isolation: cross-tenant OperatorPool
pub async fn claim(
    operator: &OperatorPool,
    lease: Duration,
) -> Result<Option<WorkspaceDeletionRow>, Error> {
    sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE platform.workspace_deletions SET next_attempt_at = statement_timestamp() + $1
          WHERE data_tenant_id = (
              {DUE_SQL})
         RETURNING {COLUMNS}"
    )))
    .bind(lease)
    .fetch_optional(operator.pool())
    .await
}

/// Looks at the deletion again after `next`, or when its recovery ends if that
/// is sooner. A decision made since the claim keeps its own earlier time.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn look_again(
    operator: &OperatorPool,
    claimed: &WorkspaceDeletionRow,
    next: Duration,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE platform.workspace_deletions
            SET next_attempt_at = LEAST(statement_timestamp() + $3,
                    CASE WHEN state = 'pending' AND recover_until > statement_timestamp()
                         THEN recover_until END)
          WHERE data_tenant_id = $1 AND revision = $2",
    )
    .bind(claimed.data_tenant_id)
    .bind(claimed.revision)
    .bind(next)
    .execute(operator.pool())
    .await
    .map(|_| ())
}

/// Records that `revision` is kept outside the database.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn journaled(
    operator: &OperatorPool,
    tenant: DataTenantId,
    revision: i64,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE platform.workspace_deletions
            SET journaled_revision = GREATEST(journaled_revision, $2)
          WHERE data_tenant_id = $1 AND revision >= $2",
    )
    .bind(tenant.as_uuid())
    .bind(revision)
    .execute(operator.pool())
    .await
    .map(|_| ())
}

/// The workspace's administrators not yet told of the current request, each with
/// a verified address if they have one: active Users whose roles for the whole
/// workspace, direct or through a group, together grant the `policy:write` and
/// `users:write` that requesting and undoing a deletion take.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the read.
// tenant-isolation: cross-tenant OperatorPool
pub async fn administrators_to_notify(
    operator: &OperatorPool,
    tenant: DataTenantId,
) -> Result<Vec<(Uuid, Option<String>)>, Error> {
    sqlx::query_as(
        "SELECT u.id, c.address
           FROM wyrd.auth_users u
           LEFT JOIN wyrd.auth_user_contacts c
             ON c.data_tenant_id = u.data_tenant_id AND c.user_id = u.id
          WHERE u.data_tenant_id = $1 AND u.status = 'active'
            AND u.id <> ALL (SELECT unnest(notified) FROM platform.workspace_deletions
                              WHERE data_tenant_id = $1)
            AND (SELECT COALESCE(bool_or(p->>'resource' IN ('policy', 'wildcard')
                                     AND p->>'action' IN ('write', 'wildcard')), false)
                    AND COALESCE(bool_or(p->>'resource' IN ('users', 'wildcard')
                                     AND p->>'action' IN ('write', 'wildcard')), false)
                   FROM wyrd.auth_role_bindings b
                   JOIN wyrd.auth_roles r
                     ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
                  CROSS JOIN LATERAL jsonb_array_elements(r.permissions) p
                  WHERE b.data_tenant_id = $1 AND b.scope = to_jsonb('all'::text)
                    AND (b.user_id = u.id OR b.group_id IN (
                        SELECT m.group_id FROM wyrd.auth_group_memberships m
                         WHERE m.data_tenant_id = $1 AND m.user_id = u.id)))
          ORDER BY u.id",
    )
    .bind(tenant.as_uuid())
    .fetch_all(operator.pool())
    .await
}

/// Records who was told of the claimed request, and with `all` that nobody is
/// left to tell.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects the write.
// tenant-isolation: cross-tenant OperatorPool
pub async fn notified(
    operator: &OperatorPool,
    claimed: &WorkspaceDeletionRow,
    told: &[Uuid],
    all: bool,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE platform.workspace_deletions
            SET notified = notified || $3,
                notified_at = CASE WHEN $4 THEN statement_timestamp() END
          WHERE data_tenant_id = $1 AND requested_at = $2",
    )
    .bind(claimed.data_tenant_id)
    .bind(claimed.requested_at)
    .bind(told)
    .bind(all)
    .execute(operator.pool())
    .await
    .map(|_| ())
}

/// What [`start_removal`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalStart {
    /// It did; the deletion can no longer be undone.
    Started(Box<WorkspaceDeletionRow>),
    /// It must wait for these: `hold`, `subscription`, `payment`.
    Blocked(Vec<String>),
    /// The workspace paid, so the operator's approval no longer holds. It is out
    /// of deletion again; a review still in force keeps it shut.
    Withdrawn(Box<WorkspaceDeletionRow>),
    /// It is not due, was undone, or was decided anew since it was claimed; the
    /// new decision is due on its own.
    NotDue,
}

/// Starts removing `tenant`'s data, in the caller's operator transaction: the
/// one step that cannot be undone. Everyone's roles go with it, and the caller
/// removes more before it commits, so a deletion is `removing` only once data
/// is gone; interrupted before, it is `pending` and is checked again.
///
/// `claimed` is the revision the caller claimed and kept outside the database.
/// Any other one, or one not kept yet, is not acted on: a restore could
/// otherwise lose the decision that let the data go, such as a released hold.
///
/// Holds, the subscription and outstanding payment are read under the
/// deletion's lock, which a hold, an undo and another replica also take, so
/// exactly one of them wins. An approval the workspace paid away is withdrawn
/// rather than left waiting, and a new one is needed to erase it. Free cycles
/// stop being renewed. A deletion without a recovery window waits until writes
/// accepted before the fence have reached their tables, which Scribe seals
/// within ten minutes.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn start_removal(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    claimed: i64,
) -> Result<RemovalStart, Error> {
    // Keeps a payment from settling between the check and the commit.
    lock_billing(conn, tenant).await?;
    lock_workspace(conn, tenant).await?;
    let due: Option<DeletionOrigin> = sqlx::query_scalar(
        "SELECT origin FROM platform.workspace_deletions
          WHERE data_tenant_id = $1 AND state = 'pending'
            AND revision = $2 AND journaled_revision = $2
            AND COALESCE(recover_until, requested_at + interval '15 minutes')
                <= statement_timestamp()
            FOR UPDATE",
    )
    .bind(tenant.as_uuid())
    .bind(claimed)
    .fetch_optional(&mut **conn.transaction())
    .await?;
    let Some(origin) = due else {
        return Ok(RemovalStart::NotDue);
    };
    let approved = origin == DeletionOrigin::OperatorApproval;
    let found = blocks(conn, tenant, approved).await?;
    if approved && found.void_approval() {
        let row = sqlx::query_as(AssertSqlSafe(format!(
            "UPDATE platform.workspace_deletions
                SET state = 'restored', revision = revision + 1, blocked_by = '{{}}',
                    restored_at = statement_timestamp(), next_attempt_at = statement_timestamp()
              WHERE data_tenant_id = $1
             RETURNING {COLUMNS}"
        )))
        .bind(tenant.as_uuid())
        .fetch_one(&mut **conn.transaction())
        .await?;
        move_status(conn, tenant, &["deleting"], "active").await?;
        return Ok(RemovalStart::Withdrawn(Box::new(row)));
    }
    let blocked = found.waits_for;
    if !blocked.is_empty() {
        sqlx::query(
            "UPDATE platform.workspace_deletions SET blocked_by = $2 WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .bind(&blocked)
        .execute(&mut **conn.transaction())
        .await?;
        return Ok(RemovalStart::Blocked(blocked));
    }
    for sql in [
        "UPDATE wyrd.subscription_cycles SET due_at = NULL WHERE data_tenant_id = $1",
        "DELETE FROM wyrd.auth_role_bindings WHERE data_tenant_id = $1",
    ] {
        sqlx::query(sql)
            .bind(tenant.as_uuid())
            .execute(&mut **conn.transaction())
            .await?;
    }
    move_status(conn, tenant, &["suspended"], "deleting").await?;
    sqlx::query_as(AssertSqlSafe(format!(
        "UPDATE platform.workspace_deletions
            SET state = 'removing', revision = revision + 1, blocked_by = '{{}}',
                removing_at = statement_timestamp(), next_attempt_at = statement_timestamp()
          WHERE data_tenant_id = $1
         RETURNING {COLUMNS}"
    )))
    .bind(tenant.as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .map(|row| RemovalStart::Started(Box::new(row)))
}

/// Records that a complete pass found nothing left, in the caller's operator
/// transaction, and closes the workspace's directory entry. `copies` is how
/// long backups keep data, when the deployment says. `false` when the deletion
/// was not being removed.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn finish_removal(
    conn: &mut TenantConn<'_>,
    tenant: DataTenantId,
    copies: Option<Duration>,
) -> Result<bool, Error> {
    lock_workspace(conn, tenant).await?;
    let finished = sqlx::query(
        "UPDATE platform.workspace_deletions
            SET state = 'removed', revision = revision + 1, removed_at = statement_timestamp(),
                copies_expire_at = statement_timestamp() + $2,
                next_attempt_at = statement_timestamp()
          WHERE data_tenant_id = $1 AND state = 'removing'",
    )
    .bind(tenant.as_uuid())
    .bind(copies)
    .execute(&mut **conn.transaction())
    .await?
    .rows_affected()
        > 0;
    if finished {
        move_status(conn, tenant, &["deleting", "deleted"], "deleted").await?;
    }
    Ok(finished)
}

/// Tables keyed by tenant whose rows outlive a deleted workspace: its
/// directory entry and deletion record, and the accounting its confirmed
/// invoices rest on. The authorization revision stays so that a replica never
/// sees it go backwards; it names nobody.
const KEPT_TABLES: [&str; 8] = [
    "platform.tenants",
    "platform.workspace_deletions",
    "platform.workspace_holds",
    "wyrd.auth_authorization_revisions",
    "wyrd.subscription_cycles",
    "wyrd.subscription_operations",
    "wyrd.tenant_policies",
    "wyrd.usage_pricing_revisions",
];

/// Removes every row `tenant` has in the `platform` and `wyrd` schemas except
/// in [`KEPT_TABLES`], and returns how many there were; `0` proves none is
/// left. Repeating it is safe.
///
/// The tables come from the database catalog, so one added later is covered
/// without being named here. Each is emptied in its own statement; one still
/// referenced by another waits for the next round.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement for any reason but a
/// reference, or when references alone stop every remaining table.
// ponytail: one statement empties one table, so a workspace with many millions
// of rows holds a long transaction; delete in key ranges if that shows up.
// tenant-isolation: cross-tenant OperatorPool
pub async fn remove_rows(operator: &OperatorPool, tenant: DataTenantId) -> Result<u64, Error> {
    let mut tables: Vec<String> = sqlx::query_scalar(
        "SELECT format('%I.%I', n.nspname, c.relname)
           FROM pg_attribute a
           JOIN pg_class c ON c.oid = a.attrelid AND c.relkind IN ('r', 'p')
                          AND NOT c.relispartition
           JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE a.attname = 'data_tenant_id' AND NOT a.attisdropped
            AND n.nspname IN ('platform', 'wyrd')
            AND n.nspname || '.' || c.relname <> ALL ($1)
          ORDER BY 1",
    )
    .bind(&KEPT_TABLES[..])
    .fetch_all(operator.pool())
    .await?;
    let mut removed = 0;
    while !tables.is_empty() {
        let mut waiting = Vec::new();
        let mut refused = None;
        for table in &tables {
            match sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE data_tenant_id = $1"
            )))
            .bind(tenant.as_uuid())
            .execute(operator.pool())
            .await
            {
                Ok(done) => removed += done.rows_affected(),
                Err(error)
                    if error
                        .as_database_error()
                        .is_some_and(sqlx::error::DatabaseError::is_foreign_key_violation) =>
                {
                    waiting.push(table.clone());
                    refused = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        if waiting.len() == tables.len()
            && let Some(error) = refused
        {
            return Err(error);
        }
        tables = waiting;
    }
    Ok(removed)
}

/// What [`reapply`] put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reapplied {
    /// Nothing: the database already has that decision or a later one, or
    /// never had the workspace.
    Nothing,
    /// A later decision on a request the database already had, and with it
    /// what that request did to billing. Plans chosen since stand.
    Decision,
    /// The request itself, so the caller also stops the subscription's
    /// renewal, as the request did.
    Request,
}

/// Puts back one decision a restored database lost, in the caller's operator
/// transaction, and fences the workspace as it stood.
///
/// A pending deletion keeps its original recovery deadline. A finished one is
/// removed again, because the restore brought its data back, and its directory
/// entry is closed at once.
///
/// # Errors
/// Returns a SQLx error when Postgres rejects a statement.
pub async fn reapply(
    conn: &mut TenantConn<'_>,
    decision: &DeletionDecision,
) -> Result<Reapplied, Error> {
    let DeletionDecision { deletion, holds } = decision;
    let tenant = DataTenantId::new(deletion.data_tenant_id)
        .map_err(|error| Error::Decode(Box::new(error)))?;
    let removing = matches!(
        deletion.state,
        DeletionState::Removing | DeletionState::Removed
    );
    lock_billing(conn, tenant).await?;
    lock_workspace(conn, tenant).await?;
    let known: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT requested_at FROM platform.workspace_deletions WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .fetch_optional(&mut **conn.transaction())
    .await?;
    let applied = sqlx::query(
        "INSERT INTO platform.workspace_deletions AS d
                (data_tenant_id, revision, journaled_revision, origin, state, requested_by,
                 requested_at, recover_until, restored_by, restored_at, notified, notified_at,
                 removing_at)
         SELECT data_tenant_id, $2, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
           FROM platform.tenants WHERE data_tenant_id = $1
         ON CONFLICT (data_tenant_id) DO UPDATE
            SET revision = EXCLUDED.revision, journaled_revision = EXCLUDED.revision,
                origin = EXCLUDED.origin, state = EXCLUDED.state,
                requested_by = EXCLUDED.requested_by, requested_at = EXCLUDED.requested_at,
                recover_until = EXCLUDED.recover_until, restored_by = EXCLUDED.restored_by,
                restored_at = EXCLUDED.restored_at, notified = EXCLUDED.notified,
                notified_at = EXCLUDED.notified_at, removing_at = EXCLUDED.removing_at,
                removed_at = NULL, copies_expire_at = NULL,
                next_attempt_at = statement_timestamp()
          WHERE d.revision < EXCLUDED.revision",
    )
    .bind(tenant.as_uuid())
    .bind(deletion.revision)
    .bind(deletion.origin)
    .bind(if removing {
        DeletionState::Removing
    } else {
        deletion.state
    })
    .bind(deletion.requested_by)
    .bind(deletion.requested_at)
    .bind(deletion.recover_until)
    .bind(deletion.restored_by)
    .bind(deletion.restored_at)
    .bind(&deletion.notified)
    .bind(deletion.notified_at)
    .bind(deletion.removing_at)
    .execute(&mut **conn.transaction())
    .await?
    .rows_affected()
        > 0;
    if !applied {
        return Ok(Reapplied::Nothing);
    }
    let reapplied = if known == Some(deletion.requested_at) {
        Reapplied::Decision
    } else {
        Reapplied::Request
    };
    for hold in holds {
        sqlx::query(
            "INSERT INTO platform.workspace_holds
                    (data_tenant_id, hold_id, reason, placed_by, placed_at, released_by, released_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (data_tenant_id, hold_id) DO UPDATE
                SET released_by = EXCLUDED.released_by, released_at = EXCLUDED.released_at",
        )
        .bind(tenant.as_uuid())
        .bind(hold.hold_id)
        .bind(&hold.reason)
        .bind(hold.placed_by)
        .bind(hold.placed_at)
        .bind(hold.released_by)
        .bind(hold.released_at)
        .execute(&mut **conn.transaction())
        .await?;
    }
    if removing {
        sqlx::query("UPDATE wyrd.subscription_cycles SET due_at = NULL WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(&mut **conn.transaction())
            .await?;
    }
    if deletion.state == DeletionState::Restored {
        move_status(conn, tenant, &["deleting"], "active").await?;
        return Ok(reapplied);
    }
    sqlx::query(STOP_WORK_SQL)
        .bind(tenant.as_uuid())
        .execute(&mut **conn.transaction())
        .await?;
    // As in [`request`], an approved erasure leaves a suspension in place.
    let (from, to): (&[&str], _) = if removing {
        (&["active", "suspended", "deleting"], "deleted")
    } else if deletion.origin == DeletionOrigin::OperatorApproval {
        (&["active", "deleting"], "deleting")
    } else {
        (&["active", "suspended", "deleting"], "deleting")
    };
    move_status(conn, tenant, from, to).await?;
    Ok(reapplied)
}

#[cfg(test)]
mod pg_tests {
    //! Plans of the deletion reads and the background claim over many
    //! workspaces, deletions and holds.

    use serde_json::Value;
    use sqlx::AssertSqlSafe;
    use wyrd_dev_fixtures::pg::PgFixture;

    use super::{DUE_SQL, HOLDS_SQL, deletion_sql};

    /// The claim every replica repeats walks the open deletions in due order,
    /// with 5,000 finished ones beside 50 open. A workspace's deletion and its
    /// holds in force come off their primary keys.
    ///
    /// # Panics
    /// Panics when the fixture, seeding or `EXPLAIN` fails, or the plan scans
    /// the table or sorts.
    #[tokio::test]
    async fn deletion_reads_and_the_claim_seek_their_indexes() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.operator_pool().pool();
        let mut tx = pool.begin().await.expect("transaction");
        sqlx::raw_sql(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'gone-' || n, 'gone', 'active' FROM generate_series(1, 5050) n;
             INSERT INTO platform.workspace_deletions
                    (data_tenant_id, revision, journaled_revision, origin, state, requested_by,
                     requested_at, recover_until, restored_at)
             SELECT data_tenant_id, 1, 1, 'workspace_request',
                    CASE WHEN n <= 50 THEN 'pending' ELSE 'restored' END, data_tenant_id,
                    statement_timestamp(), statement_timestamp(),
                    CASE WHEN n > 50 THEN statement_timestamp() END
               FROM (SELECT data_tenant_id, row_number() OVER () AS n
                       FROM platform.tenants WHERE slug LIKE 'gone-%') t;
             INSERT INTO platform.workspace_holds
                    (data_tenant_id, hold_id, reason, placed_by, placed_at, released_by, released_at)
             SELECT data_tenant_id, wyrd.uuid_v7(), 'dispute', data_tenant_id,
                    statement_timestamp() - make_interval(hours => g),
                    CASE WHEN g > 1 THEN data_tenant_id END,
                    CASE WHEN g > 1 THEN statement_timestamp() END
               FROM platform.workspace_deletions, generate_series(1, 4) g;
             ANALYZE platform.workspace_deletions; ANALYZE platform.workspace_holds;",
        )
        .execute(&mut *tx)
        .await
        .expect("deletions seed");
        let tenant: uuid::Uuid =
            sqlx::query_scalar("SELECT data_tenant_id FROM platform.workspace_deletions LIMIT 1")
                .fetch_one(&mut *tx)
                .await
                .expect("a workspace");
        for (sql, index) in [
            (DUE_SQL.to_owned(), "workspace_deletions_open"),
            (deletion_sql(), "workspace_deletions_pkey"),
            (HOLDS_SQL.to_owned(), "workspace_holds_pkey"),
        ] {
            let explain = sqlx::query_scalar::<_, Value>(AssertSqlSafe(format!(
                "EXPLAIN (FORMAT JSON) {sql}"
            )));
            let explain = if sql.contains("$1") {
                explain.bind(tenant)
            } else {
                explain
            };
            let plan = explain
                .fetch_one(&mut *tx)
                .await
                .expect("statement explains")
                .to_string();
            assert!(plan.contains(index), "reads through {index}: {plan}");
            assert!(
                !plan.contains("Seq Scan") && !plan.contains("\"Sort\""),
                "{plan}"
            );
        }
    }
}
