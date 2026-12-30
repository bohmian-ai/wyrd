//! Scheduled admission: one job per due occurrence of a binding.
//!
//! Moving a binding from the due time an occurrence was prepared from decides
//! it, so of any number of candidates one is admitted; every later one is
//! answered from the queue and changes nothing.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use chrono::{DateTime, Utc};
use sqlx::types::Uuid;
use sqlx::{Error as SqlxError, Row as _};
use wyrd_spec::ids::{BindingId, ExecutionId};
use wyrd_spec::verification::DriftWindow;

use super::{
    Admitted, EnqueueOutcome, EnqueueRefusal, ExecutionAuthority, ExecutionOrigin, Job,
    ScheduleOutcome, ScheduleSkip, ScheduleTick, VerifierExecutionQueue, resolve_binding, stored,
    timed,
};
use crate::TenantConn;

/// Find the live execution of each scheduled occurrence `($1, $2, $3)`, by
/// binding and exact window. A binding the tenant does not hold returns no
/// row, and an occurrence without a live execution a NULL one. An occurrence
/// is admitted only after its window ends, so `verifier_executions_by_binding`
/// is read from that instant on rather than over the binding's whole history.
pub(super) const LIVE_OCCURRENCES_SQL: &str = r"
    SELECT o.ordinal, q.execution_id
      FROM unnest($1::uuid[], $2::timestamptz[], $3::timestamptz[]) WITH ORDINALITY
           AS o(binding_id, window_start, window_end, ordinal)
      JOIN wyrd.verification_bindings b ON b.binding_id = o.binding_id
      LEFT JOIN LATERAL (
           SELECT e.execution_id FROM wyrd.verification_queue e
            WHERE e.binding_id = o.binding_id
              AND e.created_at >= o.window_end
              AND e.origin = 'schedule'
              AND e.window_start = o.window_start
              AND e.window_end = o.window_end
            LIMIT 1) q ON TRUE
";

/// Move a binding's cursor to `$2` only while it still holds `$3`, the due
/// time an occurrence was prepared from. Whoever moves it decides the
/// occurrence; a replayed admission, or one whose schedule was edited, moves
/// nothing.
const ADVANCE_EXPECTED_CURSOR_SQL: &str = r"
    UPDATE wyrd.verification_bindings
       SET next_run_at = $2
     WHERE binding_id = $1 AND next_run_at = $3
";

/// One prepared scheduled occurrence, admitted by
/// [`VerifierExecutionQueue::accept_scheduled`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledAdmission {
    /// The execution that verifies it.
    pub job: Job,
    /// The scheduled binding.
    pub binding_id: BindingId,
    /// The occurrence's fixed window.
    pub window: DriftWindow,
    /// The due time the binding must still hold when this is admitted.
    due_at: DateTime<Utc>,
    /// The due time admission moves the binding to, always after `due_at`.
    next_run_at: DateTime<Utc>,
}

impl ScheduledAdmission {
    /// The tick reporting `outcome` for this occurrence.
    #[must_use]
    pub fn tick(&self, outcome: ScheduleOutcome) -> ScheduleTick {
        ScheduleTick {
            binding_id: self.binding_id,
            due_at: self.due_at,
            outcome,
            next_run_at: Some(self.next_run_at),
        }
    }
}

impl ExecutionOrigin {
    /// A due cron occurrence of a scheduled binding.
    pub const SCHEDULE: Self = Self::new("schedule");
}

impl VerifierExecutionQueue {
    /// Prepare the occurrence of a scheduled binding due at `due_at` for
    /// acknowledged admission, writing nothing.
    ///
    /// Resolves the binding in the caller's tenant and freezes its owner,
    /// subject, Verifier, Trigger, and Operators with `authority` under a new
    /// execution ID. It refuses a missing binding, an unavailable or unready
    /// Verifier, or an unavailable subject. Admission moves the binding from
    /// `due_at` to `next_run_at`, and that move is what decides the
    /// occurrence, so nothing is prepared without a later `next_run_at`.
    ///
    /// # Errors
    /// Returns [`SqlxError::InvalidArgument`] when `next_run_at` is not later
    /// than `due_at`, the database error when a read fails, or a decode error
    /// when stored identities are malformed.
    pub async fn prepare_scheduled(
        &self,
        conn: &mut TenantConn<'_>,
        binding_id: BindingId,
        window: DriftWindow,
        authority: &ExecutionAuthority,
        due_at: DateTime<Utc>,
        next_run_at: DateTime<Utc>,
    ) -> Result<Result<ScheduledAdmission, EnqueueRefusal>, SqlxError> {
        if next_run_at <= due_at {
            return Err(SqlxError::InvalidArgument(format!(
                "the next due time {next_run_at} is not after {due_at}"
            )));
        }
        Ok(resolve_binding(conn, binding_id)
            .await?
            .map(|target| ScheduledAdmission {
                job: Job::new(
                    ExecutionId::new_v7(),
                    target,
                    authority.clone(),
                    self.retry.max_attempts,
                ),
                binding_id,
                window,
                due_at,
                next_run_at,
            }))
    }

    /// Admit acknowledged scheduled occurrences on the caller's transaction,
    /// answering each in order.
    ///
    /// An occurrence is admitted by moving its binding from the due time it
    /// was prepared from, so of competing candidates exactly one is: its job
    /// is queued `pending` under the prepared ID and frozen identities, due
    /// at PostgreSQL's statement time, then fenced against revocation by
    /// [`Self::fence_principals`]. The caller commits both or neither. A
    /// caller holding several bindings passes them in binding order, which is
    /// the order they lock in.
    ///
    /// Every other occurrence was already decided, by an earlier admission of
    /// the same candidate or by another one, and changes nothing. One read
    /// answers them all: [`EnqueueOutcome::AlreadyEnqueued`] with the live
    /// execution of exactly that window, [`EnqueueRefusal::BindingNotFound`]
    /// when the binding is gone, and otherwise
    /// [`EnqueueOutcome::Unresolved`].
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when a stored identity is malformed.
    #[tracing::instrument(skip_all, fields(operation = "verification.executions.accept_scheduled", occurrences = admissions.len()))]
    pub async fn accept_scheduled(
        &self,
        conn: &mut TenantConn<'_>,
        admissions: &[&ScheduledAdmission],
    ) -> Result<Admitted<Vec<EnqueueOutcome>>, SqlxError> {
        timed("accept_scheduled", async {
            let mut outcomes = Vec::with_capacity(admissions.len());
            let mut enqueued = Vec::new();
            let mut decided = Vec::new();
            for (position, admission) in admissions.iter().enumerate() {
                if Self::advance_expected(conn, admission).await? {
                    let (job, window) = (&admission.job, Some(&admission.window));
                    Self::enqueue(conn, &ExecutionOrigin::SCHEDULE, &[(job, window)]).await?;
                    enqueued.push(job.authority.attribution());
                    outcomes.push(EnqueueOutcome::Enqueued(job.execution_id));
                } else {
                    decided.push(position);
                    outcomes.push(EnqueueOutcome::Refused(EnqueueRefusal::BindingNotFound));
                }
            }
            let mut cancelled = Vec::new();
            if !enqueued.is_empty() {
                cancelled = self.fence_principals(conn, enqueued).await?;
            }
            if !decided.is_empty() {
                let occurrences: Vec<_> = decided.iter().map(|at| admissions[*at]).collect();
                for (nth, live) in Self::live_occurrences(conn, &occurrences).await? {
                    outcomes[decided[nth]] =
                        live.map_or(EnqueueOutcome::Unresolved, EnqueueOutcome::AlreadyEnqueued);
                }
            }
            Ok(Admitted {
                outcome: outcomes,
                cancelled,
            })
        })
        .await
    }

    /// Settle the occurrence `admission` prepared as skipped for `skip`,
    /// moving its cursor only while that still holds the value it was
    /// prepared from. The caller commits.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn skip_scheduled(
        &self,
        conn: &mut TenantConn<'_>,
        admission: &ScheduledAdmission,
        skip: ScheduleSkip,
    ) -> Result<ScheduleTick, SqlxError> {
        Self::advance_expected(conn, admission).await?;
        Ok(admission.tick(ScheduleOutcome::Skipped(skip)))
    }

    /// Move the binding `admission` was prepared for to its next due time and
    /// answer whether it still held the one it was prepared from.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    async fn advance_expected(
        conn: &mut TenantConn<'_>,
        admission: &ScheduledAdmission,
    ) -> Result<bool, SqlxError> {
        let moved = sqlx::query(ADVANCE_EXPECTED_CURSOR_SQL)
            .bind(admission.binding_id.as_uuid())
            .bind(admission.next_run_at)
            .bind(admission.due_at)
            .execute(&mut **conn.transaction())
            .await?;
        Ok(moved.rows_affected() == 1)
    }

    /// The live execution of each of `occurrences`, by position; one whose
    /// binding the tenant does not hold is left out.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored ID is malformed.
    #[tracing::instrument(
        name = "verification.schedule.prior.live",
        skip_all,
        fields(occurrences = occurrences.len())
    )]
    async fn live_occurrences(
        conn: &mut TenantConn<'_>,
        occurrences: &[&ScheduledAdmission],
    ) -> Result<Vec<(usize, Option<ExecutionId>)>, SqlxError> {
        let each = || occurrences.iter();
        let rows = sqlx::query(LIVE_OCCURRENCES_SQL)
            .bind(each().map(|o| o.binding_id.as_uuid()).collect::<Vec<_>>())
            .bind(each().map(|o| o.window.start).collect::<Vec<_>>())
            .bind(each().map(|o| o.window.end).collect::<Vec<_>>())
            .fetch_all(&mut **conn.transaction())
            .await?;
        rows.into_iter()
            .map(|row| {
                let ordinal: i64 = row.try_get("ordinal")?;
                let live = row
                    .try_get::<Option<Uuid>, _>("execution_id")?
                    .map(|id| stored(ExecutionId::new(id)))
                    .transpose()?;
                Ok((stored(usize::try_from(ordinal - 1))?, live))
            })
            .collect()
    }
}
