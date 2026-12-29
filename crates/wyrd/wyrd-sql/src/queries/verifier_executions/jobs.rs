//! The job every producer enqueues, and the one statement that does.
//!
//! A producer decides in the caller's transaction whether its work is
//! admitted, then hands the job to [`VerifierExecutionQueue::enqueue`]. On
//! the prospective schema a binding also remembers the job it admitted last,
//! in the same statement, so reading it needs no job row.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use sqlx::Error as SqlxError;
use sqlx::types::Json;
use wyrd_spec::ids::{CardUid, ExecutionId};
use wyrd_spec::verification::DriftWindow;

use super::{
    AcknowledgedInput, ExecutionAuthority, ExecutionOrigin, ResolvedTarget, VerifierExecutionQueue,
};
use crate::TenantConn;

/// Insert one acknowledged job, claimable on the clock the claim predicate
/// reads, selecting its input as revision zero.
macro_rules! insert_job_sql {
    () => {
        r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        window_start, window_end, sub_principal_id, act_principal_id, authority,
        max_attempts, next_attempt_at, created_at, updated_at,
        accepted_revision, accepted_digest, admission_at
    )
    VALUES ($1, wyrd.current_tenant(), $2, $3, $4, $5, $6, $7, $8, $9, $10,
            $11, $12, $13, $14, $15, $16,
            statement_timestamp(), statement_timestamp(), statement_timestamp(),
            0, $17, $18)
"
    };
}

/// The insert on the registered schema, where a binding's last job is found
/// through its queue rows.
pub(crate) const INSERT_JOB_INSTALLED_SQL: &str = insert_job_sql!();

/// The insert on the prospective schema, which also names the job as its
/// binding's last unless the binding names one admitted later, by database
/// time and then identity.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const INSERT_JOB_SQL: &str = concat!(
    "WITH job AS (",
    insert_job_sql!(),
    r"    RETURNING execution_id, binding_id, card_uid, created_at
    )
    UPDATE wyrd.verification_bindings b
       SET last_execution_id = job.execution_id,
           last_execution_at = job.created_at,
           last_execution_card_uid = job.card_uid
      FROM job
     WHERE b.binding_id = job.binding_id
       AND (b.last_execution_id IS NULL
            OR (job.created_at, job.execution_id) > (b.last_execution_at, b.last_execution_id))
"
);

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
    /// Its acknowledged input, which admission requires; `None` until Scribe
    /// acknowledges it.
    pub input: Option<AcknowledgedInput>,
}

impl Job {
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
    /// Queue `job` as `origin` admitted it, over the observation `window` a
    /// schedule fixes, on the caller's transaction.
    ///
    /// The caller has already decided the job is admitted, and fences its
    /// principals before it commits. A job without its acknowledged input, or
    /// one already queued, violates a constraint rather than being skipped.
    ///
    /// # Errors
    /// Returns the database error when the insert fails.
    ///
    /// # Panics
    /// Never in practice: a ready Verifier's Card row exists, so its version
    /// is present.
    pub(super) async fn enqueue(
        conn: &mut TenantConn<'_>,
        job: &Job,
        origin: ExecutionOrigin,
        window: Option<&DriftWindow>,
    ) -> Result<(), SqlxError> {
        let target = &job.target;
        let attribution = job.authority.attribution();
        sqlx::query(conn.verification().insert_job)
            .bind(job.execution_id.as_uuid())
            .bind(target.verifier_card_uid)
            .bind(
                target
                    .verifier_version
                    .as_deref()
                    .expect("invariant: a ready Verifier has a Card version"),
            )
            .bind(target.card_uid)
            .bind(origin.as_str())
            .bind(target.owner_card_uid)
            .bind(target.binding_id)
            .bind(target.trigger_uid)
            .bind(target.trigger_digest.as_deref())
            .bind(&target.operators)
            .bind(window.map(|window| window.start))
            .bind(window.map(|window| window.end))
            .bind(attribution.sub_principal_id.as_uuid())
            .bind(attribution.act_principal_id.as_uuid())
            .bind(Json(job.authority.authority()))
            .bind(job.max_attempts)
            .bind(job.input.map(|input| input.digest.to_vec()))
            .bind(job.input.map(|input| input.admission_at))
            .execute(&mut **conn.transaction())
            .await?;
        Ok(())
    }
}
