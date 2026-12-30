//! The job every producer enqueues, and the one statement that does.
//!
//! A producer decides in the caller's transaction whether its work is
//! admitted, then hands its jobs to [`VerifierExecutionQueue::enqueue`]. A
//! binding also remembers the job it admitted last, in the same statement, so
//! reading it needs no job row.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::Error as SqlxError;
use sqlx::types::{Json, Uuid};
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, GroupId};
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::{DriftWindow, VerificationError};

use super::{
    AcknowledgedInput, Cause, ExecutionAuthority, ExecutionOrigin, ResolvedTarget,
    VerifierExecutionQueue, stored,
};
use crate::TenantConn;

/// Name each binding's latest `job` row as its last execution, unless the
/// binding names one admitted later, by database time and then identity.
macro_rules! name_latest_sql {
    () => {
        r"
    UPDATE wyrd.verification_bindings b
       SET last_execution_id = job.execution_id,
           last_execution_at = job.created_at,
           last_execution_card_uid = job.card_uid
      FROM (SELECT DISTINCT ON (binding_id) * FROM job
             ORDER BY binding_id, created_at DESC, execution_id DESC) job
     WHERE b.binding_id = job.binding_id
       AND (b.last_execution_id IS NULL
            OR (job.created_at, job.execution_id) > (b.last_execution_at, b.last_execution_id))
"
    };
}

/// Insert jobs, column by column. One with an input is claimable on the
/// clock the claim predicate reads and selects that input as revision zero;
/// one without is reserved, due at `infinity`, which no claim reaches; one
/// with an error is settled `errored` and selects nothing.
///
/// A job that froze no Verifier version takes its Card's, and is skipped when
/// the tenant does not hold its Verifier or subject Card. Each binding's latest
/// job is named in the same statement.
const INSERT_JOB_SQL: &str = concat!(
    r"
    WITH job AS (
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        window_start, window_end, run_id, group_id, deployment_environment,
        cause_trace_id, cause_span_id, cause_sampled,
        sub_principal_id, act_principal_id, authority, max_attempts,
        status, error, next_attempt_at, settled_at, created_at, updated_at,
        accepted_revision, accepted_digest, admission_at
    )
    SELECT r.execution_id, wyrd.current_tenant(), r.verifier_card_uid,
           COALESCE(r.verifier_version, v.version), r.card_uid,
           $1, r.owner_card_uid, r.binding_id, r.trigger_uid, r.trigger_digest, r.operators,
           r.window_start, r.window_end, r.run_id, r.group_id, r.deployment_environment,
           r.cause_trace_id, r.cause_span_id, r.cause_sampled,
           r.sub_principal_id, r.act_principal_id, r.authority, r.max_attempts,
           CASE WHEN r.error IS NULL THEN 'pending' ELSE 'errored' END, r.error,
           CASE WHEN r.error IS NOT NULL THEN NULL
                WHEN r.input_digest IS NULL THEN 'infinity'
                ELSE statement_timestamp() END,
           CASE WHEN r.error IS NOT NULL THEN statement_timestamp() END,
           statement_timestamp(), statement_timestamp(),
           CASE WHEN r.error IS NULL AND r.input_digest IS NOT NULL THEN 0 END,
           CASE WHEN r.error IS NULL THEN r.input_digest END, r.admission_at
      FROM unnest($2::uuid[], $3::uuid[], $4::text[], $5::uuid[], $6::uuid[], $7::uuid[],
                  $8::uuid[], $9::text[], $10::jsonb[], $11::timestamptz[], $12::timestamptz[],
                  $13::text[], $14::text[], $15::text[], $16::bytea[], $17::bytea[],
                  $18::bool[], $19::uuid[], $20::uuid[], $21::jsonb[], $22::int[],
                  $23::jsonb[], $24::bytea[], $25::timestamptz[])
           AS r(execution_id, verifier_card_uid, verifier_version, card_uid, owner_card_uid,
                binding_id, trigger_uid, trigger_digest, operators, window_start, window_end,
                run_id, group_id, deployment_environment, cause_trace_id, cause_span_id,
                cause_sampled, sub_principal_id, act_principal_id, authority, max_attempts,
                error, input_digest, admission_at)
      LEFT JOIN wyrd.cards v ON v.card_uid = r.verifier_card_uid
      LEFT JOIN wyrd.cards s ON s.card_uid = r.card_uid
     WHERE r.verifier_version IS NOT NULL
        OR (v.card_uid IS NOT NULL AND s.card_uid IS NOT NULL)
    RETURNING execution_id, binding_id, card_uid, created_at
    )",
    name_latest_sql!()
);

/// Settle each binding `$3` refused before admission as one terminal `errored`
/// execution `$2` of origin `$1`, frozen from the binding like a runnable job
/// but with no accepted authority, input or attempt.
///
/// `$4` is its group, `$5` the principal it would have served, `$6` the one
/// recording the refusal and `$7` the error, aligned by position; `$8` is the
/// attempt budget and `$9` the admission instant the batch shares, statement
/// time when null. A missing binding or Verifier Card inserts nothing. Each is
/// also named as its binding's last execution.
const REFUSE_JOBS_SQL: &str = concat!(
    r"
    WITH job AS (
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        group_id, sub_principal_id, act_principal_id, status, error, max_attempts,
        created_at, updated_at, settled_at, admission_at
    )
    SELECT r.execution_id, wyrd.current_tenant(), b.verifier_card_uid, v.version, b.card_uid,
           $1, b.owner_card_uid, b.binding_id, b.trigger_uid, b.trigger_digest,
           b.operators, r.group_id, r.sub_principal_id, r.act_principal_id,
           'errored', r.error, $8, statement_timestamp(), statement_timestamp(),
           statement_timestamp(), COALESCE($9::timestamptz, statement_timestamp())
      FROM unnest($2::uuid[], $3::uuid[], $4::text[], $5::uuid[], $6::uuid[], $7::jsonb[])
           AS r(execution_id, binding_id, group_id, sub_principal_id, act_principal_id, error)
      JOIN wyrd.verification_bindings b ON b.binding_id = r.binding_id
      JOIN wyrd.cards v ON v.card_uid = b.verifier_card_uid
    RETURNING execution_id, binding_id, card_uid, created_at
    ), named AS (",
    name_latest_sql!(),
    ") SELECT execution_id FROM job"
);

/// One binding's work refused before it was admitted, which no accepted
/// authority runs.
pub(super) struct RefusedJob<'r> {
    /// The execution that records it.
    pub(super) execution_id: ExecutionId,
    /// The refused binding.
    pub(super) binding_id: BindingId,
    /// The group it would have judged.
    pub(super) group_id: Option<&'r GroupId>,
    /// Who it would have served, and who records the refusal.
    pub(super) attribution: Attribution,
    /// Why.
    pub(super) error: VerificationError,
}

/// Why a job is already settled when it is queued.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Refusal {
    /// The error it settles `errored` with.
    pub(super) error: VerificationError,
    /// When it was admitted, fixed before any input was staged.
    pub(super) admission_at: DateTime<Utc>,
}

/// One prepared execution, whoever produces it: what it runs, for whom and
/// within which limits, all frozen at preparation. Its tenant is that of the
/// connection that prepares and enqueues it.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// The execution ID the input record and the queue row share.
    pub execution_id: ExecutionId,
    /// The frozen identities, Trigger, and Operators.
    pub(super) target: ResolvedTarget,
    /// The accepted authority and the actor it runs under.
    pub(super) authority: ExecutionAuthority,
    /// The attempt budget.
    pub(super) max_attempts: i32,
    /// The application Run.
    pub(super) run_id: Option<RunId>,
    /// The caller group it belongs to.
    pub(super) group_id: Option<GroupId>,
    /// The accepted deployment environment tag.
    pub(super) deployment_environment: Option<String>,
    /// The request span its attempts link to.
    pub(super) cause: Option<Cause>,
    /// Why it never runs; `None` for a runnable job.
    pub(super) refusal: Option<Refusal>,
    /// When it was reserved, for a job queued before Scribe acknowledges its
    /// input. It cannot be claimed until that input activates it.
    pub(super) reserved_at: Option<DateTime<Utc>>,
    /// Its acknowledged input, which a runnable job not reserved requires;
    /// `None` until Scribe acknowledges it.
    pub input: Option<AcknowledgedInput>,
}

impl Job {
    /// A job of `target` under `authority`, within `max_attempts`, that
    /// belongs to no Run, group or environment and has no input yet.
    pub(super) const fn new(
        execution_id: ExecutionId,
        target: ResolvedTarget,
        authority: ExecutionAuthority,
        max_attempts: i32,
    ) -> Self {
        Self {
            execution_id,
            target,
            authority,
            max_attempts,
            run_id: None,
            group_id: None,
            deployment_environment: None,
            cause: None,
            refusal: None,
            reserved_at: None,
            input: None,
        }
    }

    /// The accepted authority and actor the job runs under.
    #[must_use]
    pub const fn authority(&self) -> &ExecutionAuthority {
        &self.authority
    }

    /// The owner's root Card the job serves.
    #[must_use]
    pub fn owner_card_uid(&self) -> Option<CardUid> {
        self.target
            .owner_card_uid
            .and_then(|uid| CardUid::from_uuid(uid).ok())
    }
}

impl VerifierExecutionQueue {
    /// Queue `jobs` as `origin` admitted them, each over the observation
    /// window a schedule fixes, in one statement on the caller's transaction.
    ///
    /// The caller has already decided each job is admitted, and fences their
    /// principals before it commits. A runnable job neither reserved nor
    /// holding its acknowledged input, or one already queued, violates a
    /// constraint rather than being skipped. Only a job that froze no Verifier
    /// version is skipped, when the tenant does not hold its Cards.
    ///
    /// # Errors
    /// Returns the database error when the insert fails.
    pub(super) async fn enqueue(
        conn: &mut TenantConn<'_>,
        origin: &ExecutionOrigin,
        jobs: &[(&Job, Option<&DriftWindow>)],
    ) -> Result<(), SqlxError> {
        /// The value of one column for each of `jobs`.
        fn column<'j, T>(
            jobs: &[(&'j Job, Option<&DriftWindow>)],
            of: impl Fn(&'j Job) -> T,
        ) -> Vec<T> {
            jobs.iter().map(|(job, _)| of(job)).collect()
        }
        let windows = || jobs.iter().map(|(_, window)| *window);
        sqlx::query(INSERT_JOB_SQL)
            .bind(origin.as_str())
            .bind(column(jobs, |job| job.execution_id.as_uuid()))
            .bind(column(jobs, |job| job.target.verifier_card_uid))
            .bind(column(jobs, |job| job.target.verifier_version.as_deref()))
            .bind(column(jobs, |job| job.target.card_uid))
            .bind(column(jobs, |job| job.target.owner_card_uid))
            .bind(column(jobs, |job| job.target.binding_id))
            .bind(column(jobs, |job| job.target.trigger_uid))
            .bind(column(jobs, |job| job.target.trigger_digest.as_deref()))
            .bind(column(jobs, |job| Json(&job.target.operators.0)))
            .bind(windows().map(|w| Some(w?.start)).collect::<Vec<_>>())
            .bind(windows().map(|w| Some(w?.end)).collect::<Vec<_>>())
            .bind(column(jobs, |job| job.run_id.as_ref().map(RunId::as_str)))
            .bind(column(jobs, |job| {
                job.group_id.as_ref().map(GroupId::as_str)
            }))
            .bind(column(jobs, |job| job.deployment_environment.as_deref()))
            .bind(column(jobs, |job| {
                Some(job.cause.as_ref()?.trace_id.as_bytes().as_slice())
            }))
            .bind(column(jobs, |job| {
                Some(job.cause.as_ref()?.span_id.as_bytes().as_slice())
            }))
            .bind(column(jobs, |job| Some(job.cause.as_ref()?.sampled)))
            .bind(column(jobs, |job| -> Uuid {
                job.authority.attribution().sub_principal_id.as_uuid()
            }))
            .bind(column(jobs, |job| -> Uuid {
                job.authority.attribution().act_principal_id.as_uuid()
            }))
            .bind(column(jobs, |job| Json(job.authority.authority())))
            .bind(column(jobs, |job| job.max_attempts))
            .bind(column(jobs, |job| Some(Json(&job.refusal.as_ref()?.error))))
            .bind(column(jobs, |job| {
                Some(job.input.as_ref()?.digest.as_slice())
            }))
            .bind(column(jobs, |job| {
                let refused = job.refusal.as_ref().map(|refusal| refusal.admission_at);
                let fixed = refused.or(job.reserved_at);
                fixed.or_else(|| Some(job.input?.admission_at))
            }))
            .execute(&mut **conn.transaction())
            .await?;
        Ok(())
    }

    /// Record `refused` as terminal `errored` executions of `origin` in one
    /// statement on the caller's transaction, and return those recorded.
    ///
    /// Each freezes its binding as a runnable job would, but asserts no
    /// accepted authority, selects no input and is never claimed. One whose
    /// binding or Verifier Card no longer exists is not recorded. `admission_at`
    /// is the instant the batch was admitted, statement time when `None`.
    ///
    /// # Errors
    /// Returns the database error when the insert fails, or a decode error
    /// when a returned identity is malformed.
    pub(super) async fn enqueue_refused(
        &self,
        conn: &mut TenantConn<'_>,
        origin: &ExecutionOrigin,
        refused: &[RefusedJob<'_>],
        admission_at: Option<DateTime<Utc>>,
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        /// The value of one column for each of `refused`.
        fn column<'r, T>(
            refused: &'r [RefusedJob<'_>],
            of: impl Fn(&'r RefusedJob<'_>) -> T,
        ) -> Vec<T> {
            refused.iter().map(of).collect()
        }
        let recorded: Vec<Uuid> = sqlx::query_scalar(REFUSE_JOBS_SQL)
            .bind(origin.as_str())
            .bind(column(refused, |job| job.execution_id.as_uuid()))
            .bind(column(refused, |job| job.binding_id.as_uuid()))
            .bind(column(refused, |job| job.group_id.map(GroupId::as_str)))
            .bind(column(refused, |job| -> Uuid {
                job.attribution.sub_principal_id.as_uuid()
            }))
            .bind(column(refused, |job| -> Uuid {
                job.attribution.act_principal_id.as_uuid()
            }))
            .bind(column(refused, |job| Json(&job.error)))
            .bind(self.retry.max_attempts)
            .bind(admission_at)
            .fetch_all(&mut **conn.transaction())
            .await?;
        recorded
            .into_iter()
            .map(|id| stored(ExecutionId::new(id)))
            .collect()
    }
}
