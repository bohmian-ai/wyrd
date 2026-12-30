//! Operator dispatch queue: leased claims, delivery settlement, and deadlines.
//!
//! Settling an execution whose Operators react inserts `wyrd.operator_dispatches`
//! rows through [`OperatorDispatchQueue::create`] (see
//! [`crate::queries::verification_settlement`]); the rest of this module is the
//! Operator worker's side. [`OperatorDispatchQueue`] owns the server delivery ceilings —
//! attempt budget, dispatch deadline, and lease length — and every statement
//! evaluates availability, expiry, retry eligibility, and the deadline against
//! PostgreSQL's `statement_timestamp()`. Rust binds only durations and receives
//! the remaining interval, never a timestamp to compare with its own clock.
//!
//! Lifecycle: `pending` → (claim) `running` → `delivered` | `retrying` →
//! `running` … | `failed`. Every settlement is fenced on the claim's lease
//! token, so a worker whose lease was reclaimed changes nothing.
// raw-query grep allowlist: operator dispatch delivery post-dates the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::HashMap;
use std::str::FromStr as _;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Error as SqlxError;
use sqlx::types::{Json, Uuid};
use wyrd_runtime::AcceptedAuthority;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::card::operator::{DriftCounts, MAX_SUMMARY_CHARS, NotifyChannel};
use wyrd_spec::destination::{DeliveryFailureReason, MessageSource};
use wyrd_spec::ids::{CardUid, DestinationId, ExecutionId, IdError, OperatorDispatchId};
use wyrd_spec::verification::{FrozenTarget, VerificationError, VerificationVerdict};

use crate::queries::verifier_executions::{
    ExecutionOrigin, LeaseToken, PrecedingVerdict, RetryOutcome, Settlement, settlement,
};
use crate::{OperatorPool, TenantConn};

/// Read the frozen Operators of those of executions `$1` that a binding
/// created; a submission has none.
const FROZEN_OPERATORS_SQL: &str = r"
    SELECT execution_id, operators FROM wyrd.verification_queue
     WHERE execution_id = ANY($1) AND binding_id IS NOT NULL
";

/// Insert one reaction dispatch; the (tenant, execution, reaction) key absorbs retries.
///
/// A destination reaction freezes the destination's current non-secret channel
/// with the binding's message override applied, the destination's identity and
/// revision, and which side supplied the message, all read in this statement,
/// so no later edit changes this dispatch or its retries.
///
/// The failure context is frozen here from the settled execution and its
/// exact Verifier and subject Cards plus the runner's bounded summary (`$5`),
/// for a Verifier with one drift check that check's counts (`$6`), the
/// settled verdict (`$7`) and, for a group verdict change, the preceding
/// group result and verdict (`$8`, `$9`), so every delivery attempt renders
/// the same payload.
///
/// The dispatch also keeps its execution's owner, origin, principals and
/// accepted authority, so delivery never needs the job.
const INSERT_DISPATCH_SQL: &str = r"
    INSERT INTO wyrd.operator_dispatches (
        dispatch_id, data_tenant_id, execution_id, operator_uid, operator_digest,
        channel, destination_id, destination_name, destination_revision, message_source,
        failure_context, next_attempt_at, created_at, updated_at,
        owner_card_uid, origin, sub_principal_id, act_principal_id, authority
    )
    SELECT $1, e.data_tenant_id, e.execution_id, $3, $4,
           d.channel || CASE WHEN r.message IS NULL THEN '{}'::jsonb
                             WHEN d.provider = 'slack' THEN jsonb_build_object('text', r.message)
                             ELSE jsonb_build_object('summary', r.message) END,
           d.destination_id, d.name, d.revision,
           CASE WHEN d.destination_id IS NULL THEN NULL
                WHEN r.message IS NULL THEN 'destination' ELSE 'binding' END,
           jsonb_build_object(
               'dispatch_id', $1::uuid,
               'execution_id', e.execution_id,
               'result_id', e.result_id,
               'binding_id', e.binding_id,
               'verifier_card_uid', e.verifier_card_uid,
               'verifier_ref', v.kind || '/' || v.name || '@' || v.version,
               'subject_uid', e.card_uid,
               'subject_ref', s.kind || '/' || s.name || '@' || s.version,
               'verdict', $7::text,
               'completed_at', e.settled_at,
               'summary', $5::text
           ) || CASE WHEN $6::jsonb IS NULL THEN '{}'::jsonb
                     ELSE jsonb_build_object('drift', $6::jsonb) END
             || CASE WHEN $9::text IS NULL THEN '{}'::jsonb
                     ELSE jsonb_build_object('group', jsonb_build_object(
                              'group_id', e.group_id,
                              'previous_result_id', $8::uuid,
                              'previous_verdict', $9::text)) END,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           e.owner_card_uid, e.origin, e.sub_principal_id, e.act_principal_id, e.authority
      FROM wyrd.verification_queue e
      JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
      JOIN wyrd.cards s ON s.card_uid = e.card_uid
      LEFT JOIN wyrd.card_destination_references r
        ON r.owner_card_uid = e.owner_card_uid AND r.reaction_digest = $4
      LEFT JOIN wyrd.destinations d ON d.destination_id = r.destination_id
     WHERE e.execution_id = $2
    ON CONFLICT DO NOTHING
";

/// Fail every dispatch that can no longer be attempted.
///
/// A due or lease-expired row fails when its attempt budget (`$1`) is spent or
/// its deadline (`$2` ms after creation) has passed; a live lease is left to
/// its holder. Returns what each failed row froze, so its outcome is recorded.
const EXHAUST_SQL: &str = r"
    UPDATE wyrd.operator_dispatches
       SET status = 'failed',
           last_error = CASE
               WHEN created_at + ($2::bigint * INTERVAL '1 millisecond') <= statement_timestamp()
                   THEN jsonb_build_object('code', 'deadline_exceeded',
                        'message', 'the dispatch delivery deadline passed',
                        'last', last_error)
               ELSE jsonb_build_object('code', 'attempts_exhausted',
                        'message', 'the dispatch attempt budget is spent',
                        'last', last_error)
           END,
           lease_expires_at = NULL, next_attempt_at = NULL,
           updated_at = statement_timestamp()
     WHERE ((status IN ('pending', 'retrying') AND next_attempt_at <= statement_timestamp())
            OR (status = 'running' AND lease_expires_at <= statement_timestamp()))
       AND (attempts >= $1
            OR created_at + ($2::bigint * INTERVAL '1 millisecond') <= statement_timestamp())
    RETURNING sub_principal_id, act_principal_id, channel, destination_id,
              destination_name, destination_revision, message_source,
              failure_context, attempts, last_error ->> 'code' AS reason
";

/// Claim the oldest due or lease-expired dispatch under a fresh lease.
///
/// Returns the remaining deadline in milliseconds as PostgreSQL computes it.
/// The owner, origin, principals and accepted authority are the dispatch's
/// own, so a claim never reads the execution's job.
const CLAIM_SQL: &str = r"
    WITH candidate AS (
        SELECT dispatch_id
          FROM wyrd.operator_dispatches
         WHERE ((status IN ('pending', 'retrying') AND next_attempt_at <= statement_timestamp())
                OR (status = 'running' AND lease_expires_at <= statement_timestamp()))
           AND attempts < $3
           AND created_at + ($4::bigint * INTERVAL '1 millisecond') > statement_timestamp()
         ORDER BY COALESCE(next_attempt_at, lease_expires_at), dispatch_id
         LIMIT 1
           FOR UPDATE SKIP LOCKED
    )
    UPDATE wyrd.operator_dispatches d
       SET status = 'running', attempts = d.attempts + 1, lease_token = $1,
           lease_expires_at = statement_timestamp() + ($2::bigint * INTERVAL '1 millisecond'),
           next_attempt_at = NULL, updated_at = statement_timestamp()
      FROM candidate
     WHERE d.dispatch_id = candidate.dispatch_id
    RETURNING d.dispatch_id, d.execution_id, d.owner_card_uid, d.origin, d.sub_principal_id,
              d.act_principal_id, d.authority, d.operator_digest,
              d.channel, d.destination_id, d.destination_name, d.destination_revision,
              d.message_source, d.failure_context, d.attempts,
              GREATEST(0, floor(extract(epoch FROM
                  d.created_at + ($4::bigint * INTERVAL '1 millisecond') - statement_timestamp()
              ) * 1000))::bigint AS remaining_ms
";

/// Settle a leased dispatch `delivered`.
const DELIVER_SQL: &str = r"
    UPDATE wyrd.operator_dispatches
       SET status = 'delivered', last_error = NULL, lease_expires_at = NULL,
           updated_at = statement_timestamp()
     WHERE dispatch_id = $1 AND lease_token = $2 AND status = 'running'
";

/// Settle a leased dispatch `failed` with its terminal error.
const FAIL_SQL: &str = r"
    UPDATE wyrd.operator_dispatches
       SET status = 'failed', last_error = $3, lease_expires_at = NULL,
           updated_at = statement_timestamp()
     WHERE dispatch_id = $1 AND lease_token = $2 AND status = 'running'
";

/// Schedule a retry within the budget and deadline, or fail.
///
/// `$4` is the attempt budget, `$5` the delay and `$6` the deadline, both in
/// milliseconds. The delay is first bounded by the deadline so an oversized
/// provider `Retry-After` cannot overflow the interval, then the next attempt
/// is clipped to the absolute deadline; a row already at or past it fails.
const RETRY_SQL: &str = r"
    UPDATE wyrd.operator_dispatches
       SET status = CASE WHEN attempts < $4
                          AND created_at + ($6::bigint * INTERVAL '1 millisecond') > statement_timestamp()
                         THEN 'retrying' ELSE 'failed' END,
           next_attempt_at = CASE WHEN attempts < $4
                          AND created_at + ($6::bigint * INTERVAL '1 millisecond') > statement_timestamp()
                         THEN LEAST(statement_timestamp() + (LEAST($5::bigint, $6::bigint) * INTERVAL '1 millisecond'),
                                    created_at + ($6::bigint * INTERVAL '1 millisecond'))
                         END,
           last_error = $3, lease_expires_at = NULL, updated_at = statement_timestamp()
     WHERE dispatch_id = $1 AND lease_token = $2 AND status = 'running'
    RETURNING status, next_attempt_at
";

/// Return a leased dispatch to the queue immediately, refunding its attempt.
const RELEASE_SQL: &str = r"
    UPDATE wyrd.operator_dispatches
       SET status = CASE WHEN attempts > 1 THEN 'retrying' ELSE 'pending' END,
           attempts = attempts - 1, lease_expires_at = NULL,
           next_attempt_at = statement_timestamp(), updated_at = statement_timestamp()
     WHERE dispatch_id = $1 AND lease_token = $2 AND status = 'running'
";

/// List every tenant with claimable or exhaustible dispatches,
/// longest-waiting first.
const DUE_TENANTS_SQL: &str = r"
    SELECT data_tenant_id
      FROM wyrd.operator_dispatches
     WHERE ((status IN ('pending', 'retrying') AND next_attempt_at <= statement_timestamp())
        OR (status = 'running' AND lease_expires_at <= statement_timestamp()))
       AND data_tenant_id NOT IN (SELECT data_tenant_id FROM platform.workspace_deletions
                                   WHERE state <> 'restored')
     GROUP BY data_tenant_id
     ORDER BY min(COALESCE(next_attempt_at, lease_expires_at)), data_tenant_id
";

/// Server delivery ceilings every dispatch transition applies.
///
/// A Card cannot raise them. The defaults are three attempts, a five-minute
/// deadline from dispatch creation, and a 45-second lease that outlives the
/// 30-second attempt timeout, so a live attempt is never reclaimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorDispatchQueue {
    /// Total attempts, including the first.
    max_attempts: i32,
    /// Deadline measured from dispatch creation.
    deadline: Duration,
    /// Lease length of one claim.
    lease: Duration,
}

impl Default for OperatorDispatchQueue {
    /// Three attempts within a five-minute deadline and a 45-second lease;
    /// the lease exceeds the 30-second attempt timeout so a live attempt is
    /// never reclaimed by another worker.
    fn default() -> Self {
        Self::new(3, Duration::from_mins(5), Duration::from_secs(45))
    }
}

/// The identity a worker settles a claimed dispatch with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchLease {
    /// The claimed dispatch.
    pub dispatch_id: OperatorDispatchId,
    /// This claim's fencing token.
    pub token: LeaseToken,
}

/// The non-secret destination target one dispatch froze when it was created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenDestination {
    /// The destination it came from.
    pub destination_id: DestinationId,
    /// Its name then.
    pub name: String,
    /// Its revision then.
    pub revision: i64,
    /// Whether `channel` carries the destination's message or the binding's.
    pub message_source: MessageSource,
    /// Connection, routing, and message templates, any binding override
    /// already applied.
    pub channel: NotifyChannel,
}

/// A just completed execution whose verdict its Operators react to.
#[derive(Debug)]
pub(crate) struct DueReaction<'c> {
    /// The execution, completed in the caller's transaction.
    pub(crate) execution_id: Uuid,
    /// Its verdict.
    pub(crate) verdict: VerificationVerdict,
    /// The runner's summary, clipped here to [`MAX_SUMMARY_CHARS`].
    pub(crate) summary: &'c str,
    /// The counts of the Verifier's one drift check, when it has exactly one.
    pub(crate) drift: Option<DriftCounts>,
    /// The group verdict this one changed; `None` outside a group.
    pub(crate) preceding: Option<PrecedingVerdict>,
}

/// A dispatch claimed for one delivery attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedDispatch {
    /// Settlement identity.
    pub lease: DispatchLease,
    /// The execution reacted to.
    pub execution_id: ExecutionId,
    /// Owner Card whose binding declared the reaction.
    pub owner_card_uid: CardUid,
    /// Which producer created the execution; provenance only.
    pub origin: ExecutionOrigin,
    /// The principal the execution served.
    pub subject: PrincipalId,
    /// The principal that executed it, which every outcome is attributed to.
    pub actor: PrincipalId,
    /// The authority the execution was accepted under; an attempt never
    /// exceeds it.
    pub authority: AcceptedAuthority,
    /// Canonical digest of the authored reaction.
    pub reaction: String,
    /// The frozen target of a destination reaction; absent for an HTTP
    /// request, which the owner Card carries.
    pub destination: Option<FrozenDestination>,
    /// The frozen failure context as stored.
    pub failure_context: Value,
    /// This attempt's number, starting at 1.
    pub attempt: i32,
    /// Time left before the dispatch deadline, as PostgreSQL computed it.
    pub remaining: Duration,
}

/// A dispatch [`OperatorDispatchQueue::exhaust`] failed without another
/// attempt: its budget was spent, or its deadline passed.
#[derive(Debug, Clone, PartialEq)]
pub struct ExhaustedDispatch {
    /// The principal the execution served, and the one that ran it.
    pub attribution: Attribution,
    /// The frozen target of a destination reaction; absent for an HTTP
    /// request.
    pub destination: Option<FrozenDestination>,
    /// The frozen failure context as stored.
    pub failure_context: Value,
    /// Attempts charged when it failed; zero when none started.
    pub attempts: i32,
    /// [`DeliveryFailureReason::AttemptsExhausted`] or
    /// [`DeliveryFailureReason::DeadlineExceeded`].
    pub reason: DeliveryFailureReason,
}

impl OperatorDispatchQueue {
    /// Insert one `pending` dispatch per distinct frozen Operator of each of
    /// `reactions`, due at PostgreSQL's statement time, in the transaction
    /// that completed them.
    ///
    /// Each freezes its failure context from the completed execution, its
    /// exact Cards and the reaction. An execution no binding created has no
    /// Operators and dispatches nothing. No reactions cost no statement.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when the frozen Operators are malformed.
    pub(crate) async fn create(
        conn: &mut TenantConn<'_>,
        reactions: &[DueReaction<'_>],
    ) -> Result<(), SqlxError> {
        if reactions.is_empty() {
            return Ok(());
        }
        let executions: Vec<Uuid> = reactions.iter().map(|due| due.execution_id).collect();
        let frozen: Vec<(Uuid, Json<Vec<FrozenTarget>>)> = sqlx::query_as(FROZEN_OPERATORS_SQL)
            .bind(executions)
            .fetch_all(&mut **conn.transaction())
            .await?;
        let frozen: HashMap<Uuid, Vec<FrozenTarget>> = frozen
            .into_iter()
            .map(|(execution, operators)| (execution, operators.0))
            .collect();
        for due in reactions {
            let verdict: &'static str = due.verdict.into();
            let summary: String = due.summary.chars().take(MAX_SUMMARY_CHARS).collect();
            for operator in frozen.get(&due.execution_id).into_iter().flatten() {
                let (uid, digest) = match operator {
                    FrozenTarget::Uid(uid) => (Some(uid.as_uuid()), None),
                    FrozenTarget::Digest(digest) => (None, Some(digest.as_str())),
                };
                sqlx::query(INSERT_DISPATCH_SQL)
                    .bind(OperatorDispatchId::new_v7().as_uuid())
                    .bind(due.execution_id)
                    .bind(uid)
                    .bind(digest)
                    .bind(&summary)
                    .bind(due.drift.map(Json))
                    .bind(verdict)
                    .bind(due.preceding.as_ref().map(|preceding| preceding.result_id))
                    .bind(due.preceding.as_ref().map(|preceding| &preceding.verdict))
                    .execute(&mut **conn.transaction())
                    .await?;
            }
        }
        Ok(())
    }

    /// Build a queue with explicit ceilings.
    ///
    /// # Panics
    /// Panics when `max_attempts` is not positive.
    #[must_use]
    pub fn new(max_attempts: i32, deadline: Duration, lease: Duration) -> Self {
        assert!(
            max_attempts > 0,
            "invariant: a dispatch is attempted at least once"
        );
        Self {
            max_attempts,
            deadline,
            lease,
        }
    }

    /// Fail the tenant's dispatches that can no longer be attempted and return
    /// them.
    ///
    /// Run it before [`Self::claim`] on the same transaction. The returned
    /// rows are failed only once that transaction commits: after a rollback,
    /// the holder of an expired lease may still settle one of them.
    ///
    /// # Errors
    /// Returns the database error when the statement fails, or a decode error
    /// when a stored identity is malformed.
    pub async fn exhaust(
        &self,
        conn: &mut TenantConn<'_>,
    ) -> Result<Vec<ExhaustedDispatch>, SqlxError> {
        let rows: Vec<ExhaustedRow> = sqlx::query_as(EXHAUST_SQL)
            .bind(self.max_attempts)
            .bind(millis(self.deadline))
            .fetch_all(&mut **conn.transaction())
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok(ExhaustedDispatch {
                    attribution: Attribution::new(
                        PrincipalId::new(row.sub_principal_id),
                        PrincipalId::new(row.act_principal_id),
                    ),
                    destination: row.target.into_frozen()?,
                    failure_context: row.failure_context.0,
                    attempts: row.attempts,
                    reason: row
                        .reason
                        .parse()
                        .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                })
            })
            .collect()
    }

    /// Claim the tenant's next due dispatch that may still be attempted.
    ///
    /// Runs on the caller's transaction; the caller commits so the claim is
    /// durable before any external send.
    ///
    /// # Errors
    /// Returns the database error when the statement fails, or a decode error
    /// when stored identities are malformed.
    pub async fn claim(
        &self,
        conn: &mut TenantConn<'_>,
    ) -> Result<Option<ClaimedDispatch>, SqlxError> {
        let token = Uuid::now_v7();
        let row: Option<ClaimRow> = sqlx::query_as(CLAIM_SQL)
            .bind(token)
            .bind(millis(self.lease))
            .bind(self.max_attempts)
            .bind(millis(self.deadline))
            .fetch_optional(&mut **conn.transaction())
            .await?;
        row.map(|row| row.into_claimed(LeaseToken(token)))
            .transpose()
    }

    /// Settle a claimed dispatch `delivered`.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn deliver(
        &self,
        conn: &mut TenantConn<'_>,
        lease: DispatchLease,
    ) -> Result<Settlement, SqlxError> {
        let done = sqlx::query(DELIVER_SQL)
            .bind(lease.dispatch_id.as_uuid())
            .bind(lease.token.0)
            .execute(&mut **conn.transaction())
            .await?;
        Ok(settlement(done.rows_affected()))
    }

    /// Settle a claimed dispatch `failed` with a terminal error.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn fail(
        &self,
        conn: &mut TenantConn<'_>,
        lease: DispatchLease,
        error: &VerificationError,
    ) -> Result<Settlement, SqlxError> {
        let done = sqlx::query(FAIL_SQL)
            .bind(lease.dispatch_id.as_uuid())
            .bind(lease.token.0)
            .bind(Json(error))
            .execute(&mut **conn.transaction())
            .await?;
        Ok(settlement(done.rows_affected()))
    }

    /// Schedule another attempt after `delay`, clipped to the deadline, or fail.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn retry(
        &self,
        conn: &mut TenantConn<'_>,
        lease: DispatchLease,
        error: &VerificationError,
        delay: Duration,
    ) -> Result<RetryOutcome, SqlxError> {
        let row: Option<(String, Option<DateTime<Utc>>)> = sqlx::query_as(RETRY_SQL)
            .bind(lease.dispatch_id.as_uuid())
            .bind(lease.token.0)
            .bind(Json(error))
            .bind(self.max_attempts)
            .bind(millis(delay))
            .bind(millis(self.deadline))
            .fetch_optional(&mut **conn.transaction())
            .await?;
        Ok(match row {
            None => RetryOutcome::StaleLease,
            Some((_, Some(at))) => RetryOutcome::Scheduled(at),
            Some((_, None)) => RetryOutcome::Exhausted,
        })
    }

    /// Return a claimed dispatch to the queue at once, refunding its attempt.
    ///
    /// Used when shutdown cancels an attempt that may not have sent.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn release(
        &self,
        conn: &mut TenantConn<'_>,
        lease: DispatchLease,
    ) -> Result<Settlement, SqlxError> {
        let done = sqlx::query(RELEASE_SQL)
            .bind(lease.dispatch_id.as_uuid())
            .bind(lease.token.0)
            .execute(&mut **conn.transaction())
            .await?;
        Ok(settlement(done.rows_affected()))
    }

    /// Every tenant with due, lease-expired, or exhaustible dispatches; there
    /// is no tenant limit.
    ///
    /// # Errors
    /// Returns the database error when the read fails.
    // tenant-isolation: cross-tenant OperatorPool
    pub async fn due_tenants(
        &self,
        operator: &OperatorPool,
    ) -> Result<Vec<DataTenantId>, SqlxError> {
        let rows: Vec<(Uuid,)> = sqlx::query_as(DUE_TENANTS_SQL)
            .fetch_all(operator.pool())
            .await?;
        rows.into_iter()
            .map(|(tenant,)| {
                DataTenantId::new(tenant).map_err(|error| SqlxError::Decode(Box::new(error)))
            })
            .collect()
    }
}

/// A duration as whole milliseconds for a bound SQL interval.
fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// What a dispatch froze from its destination, all null for an HTTP reaction.
#[derive(sqlx::FromRow)]
struct TargetColumns {
    /// Frozen destination channel.
    channel: Option<Json<NotifyChannel>>,
    /// Destination the channel came from.
    destination_id: Option<Uuid>,
    /// Its name then.
    destination_name: Option<String>,
    /// Its revision then.
    destination_revision: Option<i64>,
    /// Whose message the channel carries.
    message_source: Option<String>,
}

impl TargetColumns {
    /// Decode the frozen target, `None` for an HTTP reaction.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] for a partly stored or malformed target.
    fn into_frozen(self) -> Result<Option<FrozenDestination>, SqlxError> {
        match (
            self.destination_id,
            self.channel,
            self.destination_name,
            self.destination_revision,
            self.message_source,
        ) {
            (Some(id), Some(Json(channel)), Some(name), Some(revision), Some(source)) => {
                Ok(Some(FrozenDestination {
                    destination_id: DestinationId::new(id)
                        .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                    name,
                    revision,
                    message_source: MessageSource::from_str(&source)
                        .map_err(|error| SqlxError::Decode(Box::new(error)))?,
                    channel,
                }))
            }
            (None, None, None, None, None) => Ok(None),
            _ => Err(SqlxError::Decode("dispatch target is malformed".into())),
        }
    }
}

/// The row [`exhaust_sql`] returns.
#[derive(sqlx::FromRow)]
struct ExhaustedRow {
    /// Principal the execution served.
    sub_principal_id: Uuid,
    /// Principal that ran the execution.
    act_principal_id: Uuid,
    /// Frozen target.
    #[sqlx(flatten)]
    target: TargetColumns,
    /// Frozen failure context.
    failure_context: Json<Value>,
    /// Attempts charged.
    attempts: i32,
    /// Stable reason it failed.
    reason: String,
}

/// The row [`claim_sql`] returns.
#[derive(sqlx::FromRow)]
struct ClaimRow {
    /// Dispatch identity.
    dispatch_id: Uuid,
    /// Execution identity.
    execution_id: Uuid,
    /// Owner Card.
    owner_card_uid: Option<Uuid>,
    /// Stored execution origin.
    origin: String,
    /// Principal the execution served.
    sub_principal_id: Uuid,
    /// Principal that ran the execution.
    act_principal_id: Uuid,
    /// Accepted execution authority.
    authority: Option<Json<AcceptedAuthority>>,
    /// Reaction digest.
    operator_digest: Option<String>,
    /// Frozen target.
    #[sqlx(flatten)]
    target: TargetColumns,
    /// Frozen failure context.
    failure_context: Json<Value>,
    /// Attempt number.
    attempts: i32,
    /// Remaining deadline in milliseconds.
    remaining_ms: i64,
}

impl ClaimRow {
    /// Decode into a typed claim fenced by `token`.
    ///
    /// # Errors
    /// Returns [`SqlxError::Decode`] for malformed identities.
    fn into_claimed(self, token: LeaseToken) -> Result<ClaimedDispatch, SqlxError> {
        let decode = |error: IdError| SqlxError::Decode(Box::new(error));
        let malformed = || SqlxError::Decode("dispatch identity is malformed".into());
        Ok(ClaimedDispatch {
            lease: DispatchLease {
                dispatch_id: OperatorDispatchId::new(self.dispatch_id).map_err(decode)?,
                token,
            },
            execution_id: ExecutionId::new(self.execution_id).map_err(decode)?,
            owner_card_uid: CardUid::from_uuid(self.owner_card_uid.ok_or_else(malformed)?)
                .map_err(decode)?,
            origin: self.origin.into(),
            subject: PrincipalId::new(self.sub_principal_id),
            actor: PrincipalId::new(self.act_principal_id),
            authority: self.authority.ok_or_else(malformed)?.0,
            reaction: self.operator_digest.ok_or_else(malformed)?,
            destination: self.target.into_frozen()?,
            failure_context: self.failure_context.0,
            attempt: self.attempts,
            remaining: Duration::from_millis(u64::try_from(self.remaining_ms).unwrap_or(0)),
        })
    }
}
