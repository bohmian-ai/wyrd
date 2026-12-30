//! Group admission: one job per distinct selection of a binding's group.
//!
//! The digest of a selection decides it. The first candidate holding one is
//! admitted, and every later one is answered with that execution, whether or
//! not its job still exists. The pending row only schedules activity.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::{HashMap, HashSet};

use sqlx::types::Uuid;
use sqlx::{Error as SqlxError, Row as _};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{BindingId, ExecutionId, GroupId};
use wyrd_spec::verification::{VerificationError, VerificationVerdict};

use super::jobs::RefusedJob;
use super::{
    Admitted, DueGroup, EnqueueOutcome, EnqueueRefusal, ExecutionAuthority, ExecutionOrigin, Job,
    PinnedGroup, VerifierExecutionQueue, resolve_binding, stored, timed,
};
use crate::TenantConn;

/// What preparing one scheduled occurrence or group snapshot decided, before
/// anything is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prepared<T> {
    /// New work to publish and then admit once Scribe acknowledges its input.
    Candidate(T),
    /// The occurrence or snapshot already has this execution.
    Existing(ExecutionId),
    /// The target refused the work.
    Refused(EnqueueRefusal),
}

/// Consume each pending group `($1, $2)` only while it still holds generation
/// `$3`, the activity a candidate was selected from; newer activity keeps it.
///
/// A row someone else holds is skipped rather than waited for: activity being
/// recorded keeps it anyway, and a scheduler deciding it finds the selection
/// held and consumes it itself. So an admission holding its binding never
/// deadlocks with a scheduler that holds the row and wants the binding.
const CONSUME_GENERATIONS_SQL: &str = r"
    DELETE FROM wyrd.verification_group_pending p
     USING (SELECT h.binding_id, h.group_id
              FROM unnest($1::uuid[], $2::text[], $3::uuid[]) AS c(binding_id, group_id, generation)
              JOIN wyrd.verification_group_pending h USING (binding_id, group_id, generation)
               FOR UPDATE OF h SKIP LOCKED) held
     WHERE p.binding_id = held.binding_id AND p.group_id = held.group_id
";

/// Lock the bindings `$1` the tenant holds, in identity order, so admissions
/// of one binding decide one at a time.
pub(super) const LOCK_BINDINGS_SQL: &str = r"
    SELECT binding_id FROM wyrd.verification_bindings
     WHERE binding_id = ANY($1)
     ORDER BY binding_id
       FOR NO KEY UPDATE
";

/// Find the execution each selection `($1, $2, $3)` was admitted as, by
/// binding, group and digest, with its 1-based position. Each probes the
/// group's own mapping once by its primary key and never reads the queue.
pub(super) const HOLDERS_SQL: &str = r"
    SELECT c.ordinal, held.execution_id
      FROM unnest($1::uuid[], $2::text[], $3::bytea[]) WITH ORDINALITY
           AS c(binding_id, group_id, selection, ordinal)
     CROSS JOIN LATERAL (
           SELECT s.execution_id FROM wyrd.verification_group_selections s
            WHERE s.binding_id = c.binding_id
              AND s.group_id = c.group_id
              AND s.selection_sha256 = c.selection
            LIMIT 1) held
";

/// Hold each selection `($1, $2, $3)` for the execution `$4` admitted for it.
const HOLD_SELECTIONS_SQL: &str = r"
    INSERT INTO wyrd.verification_group_selections (
        data_tenant_id, binding_id, group_id, selection_sha256, execution_id)
    SELECT wyrd.current_tenant(), c.*
      FROM unnest($1::uuid[], $2::text[], $3::bytea[], $4::uuid[]) AS c
";

/// One prepared group selection: its job and what decides it, admitted by
/// [`VerifierExecutionQueue::accept_grouped`].
#[derive(Debug, Clone, PartialEq)]
pub struct GroupedAdmission {
    /// The execution that judges it, for the binding owner.
    pub job: Job,
    /// The `group_end` binding.
    pub binding_id: BindingId,
    /// The judged group.
    pub group_id: GroupId,
    /// SHA-256 of the selection's canonical content.
    digest: [u8; 32],
    /// The pending activity generation admission consumes; `None` consumes
    /// none.
    generation: Option<Uuid>,
}

/// One group selection's identity: its binding, group and content digest.
type Selection<'s> = (BindingId, &'s GroupId, &'s [u8; 32]);

impl GroupedAdmission {
    /// The selection this candidate judges.
    const fn selection(&self) -> Selection<'_> {
        (self.binding_id, &self.group_id, &self.digest)
    }
}

/// Find which of executions `$1` judge a group's selection, locking each one's
/// binding for the rest of the transaction, so verdicts of one binding settle
/// one at a time.
///
/// Bindings lock in identity order, before any queue row, so two batches
/// sharing bindings never deadlock on them. Each execution and binding is
/// probed by its own key, whatever the tables' statistics.
const LOCK_JUDGED_SQL: &str = r"
    SELECT s.execution_id
      FROM (SELECT execution_id, binding_id
              FROM wyrd.verification_group_selections
             WHERE execution_id = ANY($1)
             ORDER BY binding_id, execution_id) s
     CROSS JOIN LATERAL (
           SELECT b.binding_id FROM wyrd.verification_bindings b
            WHERE b.binding_id = s.binding_id
              FOR UPDATE) held
";

/// Release and return the baseline of the binding and group whose selection
/// execution `$1` judges, whether or not its job still exists.
///
/// The execution's own verdict replaces it in a second statement, because the
/// index allowing one baseline per binding and group checks every row as it
/// is written.
pub(super) const PREVIOUS_GROUP_SQL: &str = r"
    UPDATE wyrd.verification_group_selections s
       SET baseline_verdict = NULL, baseline_result_id = NULL
      FROM (SELECT p.execution_id, p.baseline_result_id, p.baseline_verdict
              FROM wyrd.verification_group_selections e
              JOIN wyrd.verification_group_selections p
                ON p.binding_id = e.binding_id AND p.group_id = e.group_id
             WHERE e.execution_id = $1 AND p.baseline_verdict IS NOT NULL) previous
     WHERE s.execution_id = previous.execution_id
    RETURNING previous.baseline_result_id AS result_id,
              previous.baseline_verdict AS group_verdict
";

/// Make verdict `$2` and the result of the just settled group execution `$1`
/// its group's baseline, on the selection it judged. [`PREVIOUS_GROUP_SQL`]
/// has released the earlier one.
pub(super) const RECORD_GROUP_VERDICT_SQL: &str = r"
    UPDATE wyrd.verification_group_selections s
       SET baseline_verdict = $2, baseline_result_id = e.result_id
      FROM wyrd.verification_queue e
     WHERE e.execution_id = $1 AND s.execution_id = e.execution_id
";

impl ExecutionOrigin {
    /// A `group_end` binding's judgment of one pinned group snapshot.
    pub const GROUP: Self = Self::new("group");
}

/// The verdict a group held before another replaced it.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub(crate) struct PrecedingVerdict {
    /// The result that verdict came from.
    pub(crate) result_id: Uuid,
    /// The stored verdict.
    #[sqlx(rename = "group_verdict")]
    pub(crate) verdict: String,
}

/// Lock the bindings of those of `executions` that judge a group, and return
/// those executions.
///
/// Call before completing any of them: the lock lasts for the caller's
/// transaction and orders the verdicts of one group across transactions.
///
/// # Errors
/// Returns the database error when the read fails.
pub(crate) async fn lock_judged_groups(
    conn: &mut TenantConn<'_>,
    executions: &[Uuid],
) -> Result<HashSet<Uuid>, SqlxError> {
    let judged: Vec<Uuid> = sqlx::query_scalar(LOCK_JUDGED_SQL)
        .bind(executions)
        .fetch_all(&mut **conn.transaction())
        .await?;
    Ok(judged.into_iter().collect())
}

/// Make `verdict` of the just completed group `execution` its group's
/// baseline, and return the verdict it changed.
///
/// `None` for a group's first verdict and for an unchanged one, which react
/// to nothing; any other, including to or from `inconclusive`, is a change.
/// The caller holds the binding's lock from [`lock_judged_groups`].
///
/// # Errors
/// Returns the database error when a statement fails.
pub(crate) async fn settle_group_verdict(
    conn: &mut TenantConn<'_>,
    execution: Uuid,
    verdict: VerificationVerdict,
) -> Result<Option<PrecedingVerdict>, SqlxError> {
    let verdict: &'static str = verdict.into();
    let preceding: Option<PrecedingVerdict> = sqlx::query_as(PREVIOUS_GROUP_SQL)
        .bind(execution)
        .fetch_optional(&mut **conn.transaction())
        .await?;
    sqlx::query(RECORD_GROUP_VERDICT_SQL)
        .bind(execution)
        .bind(verdict)
        .execute(&mut **conn.transaction())
        .await?;
    Ok(preceding.filter(|preceding| preceding.verdict != verdict))
}

impl VerifierExecutionQueue {
    /// Record the claimed pending group `due` as refused before admission:
    /// one terminal errored group execution carrying `error`, serving the
    /// owner's stored principal `owner` and recorded by the tenant SYSTEM
    /// principal `system`.
    ///
    /// For an owner that is inactive or whose authority was rejected. The
    /// execution asserts no accepted authority, pins no inputs or snapshot,
    /// has no result, and is never claimed, so no Verifier runs and no
    /// Operator is dispatched. The caller consumes the pending row in the
    /// same transaction and commits; rolling back records nothing and leaves
    /// the group pending.
    ///
    /// # Errors
    /// Returns the database error when the insert fails, including when the
    /// binding or its Verifier Card no longer exists, or a decode error when
    /// the returned identity is malformed.
    #[tracing::instrument(skip(self, conn, due, error), fields(operation = "verification.group.refuse", binding_id = %due.binding_id, group_id = %due.group_id, code = %error.code))]
    pub async fn refuse_group(
        &self,
        conn: &mut TenantConn<'_>,
        due: &DueGroup,
        owner: PrincipalId,
        system: PrincipalId,
        error: &VerificationError,
    ) -> Result<ExecutionId, SqlxError> {
        timed("group_refuse", async {
            self.record_refusal(conn, due.binding_id, &due.group_id, owner, system, error)
                .await
        })
        .await
    }

    /// Record the prepared `admission` as refused, as [`Self::refuse_group`]
    /// does, and consume the pending activity it was selected from, both only
    /// while that activity's generation is still pending.
    ///
    /// For a selection found unadmittable after its preparation released the
    /// pending row. Newer activity keeps the row, and records nothing, so its
    /// own selection is judged instead. Returns the refused execution, `None`
    /// when nothing was consumed. The caller commits.
    ///
    /// # Errors
    /// The errors of [`Self::refuse_group`], and the database error when the
    /// delete fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.group.refuse", binding_id = %admission.binding_id, group_id = %admission.group_id, code = %error.code))]
    pub async fn refuse_grouped(
        &self,
        conn: &mut TenantConn<'_>,
        admission: &GroupedAdmission,
        error: &VerificationError,
    ) -> Result<Option<ExecutionId>, SqlxError> {
        timed("group_refuse", async {
            if Self::consume_generations(conn, &[admission]).await? == 0 {
                return Ok(None);
            }
            let Attribution {
                sub_principal_id,
                act_principal_id,
                ..
            } = admission.job.authority.attribution();
            self.record_refusal(
                conn,
                admission.binding_id,
                &admission.group_id,
                sub_principal_id,
                act_principal_id,
                error,
            )
            .await
            .map(Some)
        })
        .await
    }

    /// Insert the terminal errored group execution of `binding_id` and
    /// `group_id`, serving `owner` and recorded by `system`.
    ///
    /// # Errors
    /// Returns the database error when the insert fails, including when the
    /// binding or its Verifier Card no longer exists, or a decode error when
    /// the returned identity is malformed.
    async fn record_refusal(
        &self,
        conn: &mut TenantConn<'_>,
        binding_id: BindingId,
        group_id: &GroupId,
        owner: PrincipalId,
        system: PrincipalId,
        error: &VerificationError,
    ) -> Result<ExecutionId, SqlxError> {
        let refused = RefusedJob {
            execution_id: ExecutionId::new_v7(),
            binding_id,
            group_id: Some(group_id),
            attribution: Attribution::new(owner, system),
            error: error.clone(),
        };
        self.enqueue_refused(conn, &ExecutionOrigin::GROUP, &[refused], None)
            .await?
            .pop()
            .ok_or(SqlxError::RowNotFound)
    }

    /// Prepare one group execution of `binding_id` judging `pinned` for
    /// acknowledged admission, writing nothing.
    ///
    /// Verifier readiness and subject availability are enforced as for a
    /// scheduled occurrence. The candidate serves the binding owner under
    /// `authority`, freezes the binding's Trigger and Operators and the
    /// snapshot's digest under a new execution ID, and consumes the pending
    /// row at `generation` when admitted, or none when `None`. A snapshot
    /// whose digest the binding and group already hold, whatever became of
    /// that execution, is [`Prepared::Existing`]; distinct snapshots may
    /// be outstanding together.
    ///
    /// # Errors
    /// Returns the database error when a read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn prepare_group(
        &self,
        conn: &mut TenantConn<'_>,
        binding_id: BindingId,
        pinned: &PinnedGroup,
        authority: &ExecutionAuthority,
        generation: Option<Uuid>,
    ) -> Result<Prepared<GroupedAdmission>, SqlxError> {
        let target = match resolve_binding(conn, binding_id).await? {
            Ok(target) => target,
            Err(refusal) => return Ok(Prepared::Refused(refusal)),
        };
        let selection = (binding_id, &pinned.group_id, &pinned.digest);
        if let Some((_, existing)) = Self::group_holders(conn, &[selection]).await?.pop() {
            return Ok(Prepared::Existing(existing));
        }
        let execution_id = ExecutionId::new_v7();
        let (authority, attempts) = (authority.clone(), self.retry.max_attempts);
        let mut job = Job::new(execution_id, target, authority, attempts);
        job.group_id = Some(pinned.group_id.clone());
        Ok(Prepared::Candidate(GroupedAdmission {
            job,
            binding_id,
            group_id: pinned.group_id.clone(),
            digest: pinned.digest,
            generation,
        }))
    }

    /// Admit acknowledged group selections on the caller's transaction,
    /// answering each in order, and consume the pending activity each was
    /// selected from. The statements do not grow with the batch.
    ///
    /// The binding's row lock orders admissions of one binding, so of any
    /// candidates holding the same selection the first is admitted: its job is
    /// queued `pending` under the prepared ID and frozen identities, due at
    /// PostgreSQL's statement time, then fenced against revocation by
    /// [`Self::fence_principals`]. Every other one, including a repeat of an
    /// admitted candidate whose job has since been removed, is
    /// [`EnqueueOutcome::AlreadyEnqueued`] with the execution that holds the
    /// selection; a binding deleted since preparation is
    /// [`EnqueueRefusal::BindingNotFound`]. A pending row is deleted only
    /// while it still holds the candidate's generation, so newer activity, or
    /// a row recreated since, stays pending. The caller commits all of it or
    /// none.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when a stored identity is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.group.accept", selections = admissions.len()))]
    pub async fn accept_grouped(
        &self,
        conn: &mut TenantConn<'_>,
        admissions: &[&GroupedAdmission],
    ) -> Result<Admitted<Vec<EnqueueOutcome>>, SqlxError> {
        if admissions.is_empty() {
            return Ok(Admitted::settled(Vec::new()));
        }
        timed("accept_grouped", async {
            let bindings: Vec<_> = admissions.iter().map(|a| a.binding_id.as_uuid()).collect();
            let bound: Vec<Uuid> = sqlx::query_scalar(LOCK_BINDINGS_SQL)
                .bind(&bindings)
                .fetch_all(&mut **conn.transaction())
                .await?;
            let bound: HashSet<_> = bound.into_iter().collect();
            let selections: Vec<_> = admissions.iter().map(|a| a.selection()).collect();
            let mut holders: HashMap<_, _> = Self::group_holders(conn, &selections)
                .await?
                .into_iter()
                .map(|(position, holder)| (selections[position], holder))
                .collect();
            let mut admitted = Vec::new();
            let mut outcomes = Vec::with_capacity(admissions.len());
            for admission in admissions {
                outcomes.push(if !bound.contains(&admission.binding_id.as_uuid()) {
                    EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound)
                } else if let Some(holder) = holders.get(&admission.selection()) {
                    EnqueueOutcome::AlreadyEnqueued(*holder)
                } else {
                    let execution = admission.job.execution_id;
                    holders.insert(admission.selection(), execution);
                    admitted.push(*admission);
                    EnqueueOutcome::Enqueued(execution)
                });
            }
            let mut cancelled = Vec::new();
            if !admitted.is_empty() {
                let jobs: Vec<_> = admitted.iter().map(|a| (&a.job, None)).collect();
                Self::enqueue(conn, &ExecutionOrigin::GROUP, &jobs).await?;
                let executions = admitted.iter().map(|a| a.job.execution_id.as_uuid());
                let selections = admitted.iter().map(|a| a.selection());
                Self::bind_selections(HOLD_SELECTIONS_SQL, selections)
                    .bind(executions.collect::<Vec<_>>())
                    .execute(&mut **conn.transaction())
                    .await?;
                let served = admitted.iter().map(|a| a.job.authority.attribution());
                cancelled = self.fence_principals(conn, served).await?;
            }
            Self::consume_generations(conn, admissions).await?;
            Ok(Admitted {
                outcome: outcomes,
                cancelled,
            })
        })
        .await
    }

    /// Delete the pending rows still holding the generations `admissions`
    /// were selected from, and answer how many did.
    ///
    /// # Errors
    /// Returns the database error when the delete fails.
    async fn consume_generations(
        conn: &mut TenantConn<'_>,
        admissions: &[&GroupedAdmission],
    ) -> Result<u64, SqlxError> {
        let each = || admissions.iter();
        let consumed = sqlx::query(CONSUME_GENERATIONS_SQL)
            .bind(each().map(|a| a.binding_id.as_uuid()).collect::<Vec<_>>())
            .bind(each().map(|a| a.group_id.as_str()).collect::<Vec<_>>())
            .bind(each().map(|a| a.generation).collect::<Vec<_>>())
            .execute(&mut **conn.transaction())
            .await?;
        Ok(consumed.rows_affected())
    }

    /// The execution that already holds each of `selections`, by position; one
    /// held by none is left out.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored ID is malformed.
    #[tracing::instrument(
        name = "verification.group.holders",
        skip_all,
        fields(selections = selections.len())
    )]
    async fn group_holders(
        conn: &mut TenantConn<'_>,
        selections: &[Selection<'_>],
    ) -> Result<Vec<(usize, ExecutionId)>, SqlxError> {
        let rows = Self::bind_selections(HOLDERS_SQL, selections.iter().copied())
            .fetch_all(&mut **conn.transaction())
            .await?;
        rows.into_iter()
            .map(|row| {
                let ordinal: i64 = row.try_get("ordinal")?;
                let holder = stored(ExecutionId::new(row.try_get("execution_id")?))?;
                Ok((stored(usize::try_from(ordinal - 1))?, holder))
            })
            .collect()
    }

    /// `statement` with the bindings, groups and digests of `selections` as
    /// its first three parameters.
    fn bind_selections<'s>(
        statement: &'static str,
        selections: impl Iterator<Item = Selection<'s>> + Clone,
    ) -> sqlx::query::Query<'s, sqlx::Postgres, sqlx::postgres::PgArguments> {
        let each = || selections.clone();
        sqlx::query(statement)
            .bind(each().map(|s| s.0.as_uuid()).collect::<Vec<_>>())
            .bind(each().map(|s| s.1.as_str()).collect::<Vec<_>>())
            .bind(each().map(|s| s.2.as_slice()).collect::<Vec<_>>())
    }
}
