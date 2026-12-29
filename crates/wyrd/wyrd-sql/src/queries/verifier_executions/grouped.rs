//! Group admission: one job per distinct selection of a binding's group.
//!
//! The digest of a selection decides it. The first candidate holding one is
//! admitted, and every later one is answered with that execution, whether or
//! not its job still exists. The pending row only schedules activity.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::{HashMap, HashSet};

use sqlx::types::{Json, Uuid};
use sqlx::{Error as SqlxError, Row as _};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{BindingId, ExecutionId, GroupId};
use wyrd_spec::verification::VerificationError;

use super::{
    Admitted, DueGroup, EnqueueOutcome, EnqueueRefusal, ExecutionAuthority, ExecutionOrigin, Job,
    PinnedGroup, Prepared, VerifierExecutionQueue, resolve_binding, stored, timed,
};
use crate::TenantConn;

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
const LOCK_BINDINGS_SQL: &str = r"
    SELECT binding_id FROM wyrd.verification_bindings
     WHERE binding_id = ANY($1)
     ORDER BY binding_id
       FOR NO KEY UPDATE
";

/// Find the execution each selection `($1, $2, $3)` was admitted as, by
/// binding, group and digest, with its 1-based position, where the
/// execution's own row keeps its digest. Each probes
/// `verifier_executions_group_snapshot` once.
pub(crate) const HOLDERS_INSTALLED_SQL: &str = r"
    SELECT c.ordinal, held.execution_id
      FROM unnest($1::uuid[], $2::text[], $3::bytea[]) WITH ORDINALITY
           AS c(binding_id, group_id, selection, ordinal)
     CROSS JOIN LATERAL (
           SELECT e.execution_id FROM wyrd.verification_queue e
            WHERE e.data_tenant_id = wyrd.current_tenant()
              AND e.origin = 'group'
              AND e.binding_id = c.binding_id
              AND e.group_id = c.group_id
              AND e.group_snapshot_sha256 = c.selection
            LIMIT 1) held
";

/// The same read of the group's own mapping, by its primary key, which never
/// reads the queue.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const HOLDERS_SQL: &str = r"
    SELECT c.ordinal, held.execution_id
      FROM unnest($1::uuid[], $2::text[], $3::bytea[]) WITH ORDINALITY
           AS c(binding_id, group_id, selection, ordinal)
     CROSS JOIN LATERAL (
           SELECT s.execution_id FROM wyrd.verification_group_selections s
            WHERE s.data_tenant_id = wyrd.current_tenant()
              AND s.binding_id = c.binding_id
              AND s.group_id = c.group_id
              AND s.selection_sha256 = c.selection
            LIMIT 1) held
";

/// Hold each selection `($1, $2, $3)` for the execution `$4` admitted for it.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const HOLD_SELECTIONS_SQL: &str = r"
    INSERT INTO wyrd.verification_group_selections (
        data_tenant_id, binding_id, group_id, selection_sha256, execution_id)
    SELECT wyrd.current_tenant(), c.*
      FROM unnest($1::uuid[], $2::text[], $3::bytea[], $4::uuid[]) AS c
";

/// Record one pending group refused before admission as terminal errored
/// execution `$1` of binding `$2` and group `$3`, frozen from the binding
/// like a runnable one but with no accepted authority, inputs, or selection:
/// `$4` is the stored owner principal it would have served, `$5` the SYSTEM
/// principal recording the refusal, `$6` the structured error. A missing
/// binding or Verifier Card inserts nothing.
///
/// The refused row was admitted when it was recorded and selects no input.
macro_rules! refuse_sql {
    () => {
        r"
    INSERT INTO wyrd.verification_queue (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        group_id, sub_principal_id, act_principal_id, status, error, max_attempts,
        created_at, updated_at, settled_at, admission_at
    )
    SELECT $1, wyrd.current_tenant(), b.verifier_card_uid, v.version, b.card_uid,
           'group', b.owner_card_uid, b.binding_id, b.trigger_uid, b.trigger_digest,
           b.operators, $3, $4, $5, 'errored', $6, $7,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           statement_timestamp()
      FROM wyrd.verification_bindings b
      JOIN wyrd.cards v ON v.card_uid = b.verifier_card_uid
     WHERE b.binding_id = $2
    RETURNING execution_id, binding_id, card_uid, created_at
"
    };
}

/// The refusal on the registered schema, where a binding's last job is found
/// through its queue rows.
pub(crate) const REFUSE_INSTALLED_SQL: &str = refuse_sql!();

/// The refusal on the prospective schema, which also names it as the
/// binding's last execution.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const REFUSE_SQL: &str = concat!(
    "WITH job AS (",
    refuse_sql!(),
    "), named AS (",
    super::jobs::name_latest_sql!(),
    ") SELECT execution_id FROM job"
);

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
        let execution_id: Uuid = sqlx::query_scalar(conn.verification().refuse_group)
            .bind(ExecutionId::new_v7().as_uuid())
            .bind(binding_id.as_uuid())
            .bind(group_id.as_str())
            .bind(owner.as_uuid())
            .bind(system.as_uuid())
            .bind(Json(error))
            .bind(self.retry.max_attempts)
            .fetch_one(&mut **conn.transaction())
            .await?;
        stored(ExecutionId::new(execution_id))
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
        job.group_selection = Some(pinned.digest);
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
                Self::enqueue(conn, ExecutionOrigin::Group, &jobs).await?;
                if let Some(hold) = conn.verification().hold_selections {
                    let executions = admitted.iter().map(|a| a.job.execution_id.as_uuid());
                    Self::bind_selections(hold, admitted.iter().map(|a| a.selection()))
                        .bind(executions.collect::<Vec<_>>())
                        .execute(&mut **conn.transaction())
                        .await?;
                }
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
        let read = conn.verification().group_holders;
        let rows = Self::bind_selections(read, selections.iter().copied())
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
