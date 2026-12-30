//! Fenced completion of leased executions and what a completion causes.
//!
//! The queue decides which completion won; only a win records its producer's
//! effects, in the same tenant transaction: Operator dispatches, a group
//! verdict, or a pull request's extracted source.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::HashMap;

use sqlx::Error as SqlxError;
use sqlx::types::{Json, Uuid};
use wyrd_spec::card::operator::MAX_SUMMARY_CHARS;
use wyrd_spec::ids::OperatorDispatchId;
use wyrd_spec::verification::{FrozenTarget, VerificationVerdict};

use super::{Completion, Settlement, VerifierExecutionQueue, timed};
use crate::TenantConn;

/// What one execution froze that its completion's producer effects need.
#[derive(sqlx::FromRow)]
struct SettlingRow {
    /// The execution.
    execution_id: Uuid,
    /// Its binding; `None` for a submission.
    binding_id: Option<Uuid>,
    /// Its frozen Operators.
    operators: Json<Vec<FrozenTarget>>,
    /// Whether it judges a group.
    grouped: bool,
}

/// Read what executions `$1` froze, locking the binding of each group
/// execution so group completions of one binding settle one at a time.
///
/// Bindings lock in identity order, before any queue row, so two batches
/// sharing bindings never deadlock on them.
const SETTLING_SQL: &str = r"
    SELECT e.execution_id, e.binding_id, e.operators, held.binding_id IS NOT NULL AS grouped
      FROM (SELECT execution_id, binding_id, operators, origin
              FROM wyrd.verification_queue
             WHERE execution_id = ANY($1)
             ORDER BY binding_id, execution_id) e
      LEFT JOIN LATERAL (
           SELECT b.binding_id FROM wyrd.verification_bindings b
            WHERE b.binding_id = e.binding_id AND e.origin = 'group'
              FOR UPDATE) held ON true
";

/// Lock the executions `$1` still leased under tokens `$2` in `execution_id`
/// order, the order `wyrd.renew_verifier_leases` also locks in.
///
/// A batch with a group execution settles in several statements, so it takes
/// every row lock here first; otherwise it could hold a later execution while
/// waiting for an earlier one that a renewal holds, and deadlock with it.
const LOCK_LEASED_SQL: &str = r"
    SELECT 1 FROM wyrd.verification_queue
     WHERE execution_id = ANY($1) AND lease_token = ANY($2)
     ORDER BY execution_id
       FOR NO KEY UPDATE
";

/// Record group execution `$1`'s verdict `$2`, which later group results of
/// its binding and group are compared with, on its own queue row.
pub(crate) const RECORD_GROUP_VERDICT_INSTALLED_SQL: &str = r"
    UPDATE wyrd.verification_queue SET group_verdict = $2 WHERE execution_id = $1
";

/// Make verdict `$2` and the result of the just settled group execution `$1`
/// its group's baseline, on the selection it judged. [`PREVIOUS_GROUP_SQL`]
/// has released the earlier one.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const RECORD_GROUP_VERDICT_SQL: &str = r"
    UPDATE wyrd.verification_group_selections s
       SET baseline_verdict = $2, baseline_result_id = e.result_id
      FROM wyrd.verification_queue e
     WHERE e.execution_id = $1 AND s.execution_id = e.execution_id
";

/// Record that completed `pull_request` executions `$1` extracted their
/// admitted source, on their own queue rows.
pub(crate) const RECORD_SOURCE_EXTRACTED_INSTALLED_SQL: &str = r"
    UPDATE wyrd.verification_queue SET pr_source_extracted = true WHERE execution_id = ANY($1)
";

/// The same record on the review members the executions `$1` ran, where the
/// next review finds it once their jobs are gone. An execution that is no
/// review's member records nothing.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const RECORD_SOURCE_EXTRACTED_SQL: &str = r"
    UPDATE wyrd.verification_pr_members SET source_extracted = true WHERE execution_id = ANY($1)
";

/// The latest other settled group verdict of execution `$1`'s binding and
/// group, in settlement order, which its verdict is compared with.
pub(crate) const PREVIOUS_GROUP_INSTALLED_SQL: &str = r"
    SELECT p.result_id, p.group_verdict
      FROM wyrd.verification_queue e
      JOIN wyrd.verification_queue p
        ON p.binding_id = e.binding_id AND p.group_id = e.group_id
     WHERE e.execution_id = $1
       AND p.execution_id <> e.execution_id
       AND p.origin = 'group' AND p.group_verdict IS NOT NULL
     ORDER BY p.settled_at DESC, p.execution_id DESC
     LIMIT 1
";

/// Release and return the baseline of the binding and group whose selection
/// execution `$1` judges, whether or not its job still exists.
///
/// The execution's own verdict replaces it in a second statement, because the
/// index allowing one baseline per binding and group checks every row as it
/// is written.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const PREVIOUS_GROUP_SQL: &str = r"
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

/// Complete the leased executions `$1` holding tokens `$2` with results `$3`,
/// aligned by position, through `wyrd.complete_verifier_executions`.
///
/// Returns the 1-based position of each completion that holds, `replayed`
/// when the same completion had already been applied; a lost lease or another
/// result returns nothing. The function locks one row at a time by primary key
/// in `execution_id` order, the order `wyrd.renew_verifier_leases` also locks in, so
/// its plan never depends on row estimates and concurrent batches and
/// renewals sharing executions never deadlock.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const COMPLETE_SQL: &str = r"
    SELECT ordinal, replayed FROM wyrd.complete_verifier_executions($1, $2, $3)
";

/// The same completion on the installed schema.
///
/// The installed function completes no group execution, so one is completed
/// here, and only as the batch's sole item. It also overwrites the extracted
/// source, does not tell a replay from a new completion, and answers by
/// execution rather than position. So `item` first locks each row, in
/// `execution_id` order, and reads its status as of that lock, which a
/// concurrent completion can no longer change. `decided` then gives each
/// running execution one winner, its first position: only winners reach the
/// function, a position repeating the winner's result is a replay, and one
/// with another result returns nothing.
pub(crate) const COMPLETE_INSTALLED_SQL: &str = r"
    WITH item AS MATERIALIZED (
        SELECT u.ordinal, u.execution_id, u.lease_token, u.result_id, held.replayed
          FROM (SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::uuid[]) WITH ORDINALITY
                       AS i(execution_id, lease_token, result_id, ordinal)
                 ORDER BY execution_id, ordinal) u
         CROSS JOIN LATERAL (
               SELECT e.status = 'completed' AS replayed
                 FROM wyrd.verification_queue e
                WHERE e.execution_id = u.execution_id AND e.lease_token = u.lease_token
                  AND (e.status = 'running'
                       OR (e.status = 'completed' AND e.result_id = u.result_id))
                  FOR NO KEY UPDATE) held
    ), decided AS MATERIALIZED (
        SELECT item.*,
               first_value(ordinal) OVER first AS winner,
               first_value(result_id) OVER first AS won_result
          FROM item
        WINDOW first AS (PARTITION BY execution_id ORDER BY ordinal)
    ), winner AS MATERIALIZED (
        SELECT * FROM decided WHERE NOT replayed AND ordinal = winner
    ), won AS (
        SELECT execution_id
          FROM wyrd.complete_verifier_executions(
               ARRAY(SELECT execution_id FROM winner ORDER BY ordinal),
               ARRAY(SELECT lease_token FROM winner ORDER BY ordinal),
               ARRAY(SELECT result_id FROM winner ORDER BY ordinal),
               ARRAY(SELECT false FROM winner))
    ), won_group AS (
        UPDATE wyrd.verification_queue
           SET status = 'completed', result_id = ($3::uuid[])[1], error = NULL,
               lease_expires_at = NULL, next_attempt_at = NULL,
               settled_at = statement_timestamp(), updated_at = statement_timestamp()
         WHERE execution_id = ($1::uuid[])[1] AND lease_token = ($2::uuid[])[1]
           AND origin = 'group' AND status = 'running'
        RETURNING execution_id
    )
    SELECT ordinal, replayed OR ordinal <> winner AS replayed
      FROM decided
     WHERE replayed
        OR (result_id = won_result
            AND execution_id IN (SELECT execution_id FROM won
                                 UNION ALL SELECT execution_id FROM won_group))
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
/// `$columns` and `$values` add what a self-contained dispatch also copies.
macro_rules! insert_dispatch_sql {
    ($columns:literal, $values:literal) => {
        concat!(
            r"
    INSERT INTO wyrd.operator_dispatches (
        dispatch_id, data_tenant_id, execution_id, operator_uid, operator_digest,
        channel, destination_id, destination_name, destination_revision, message_source,
        failure_context, next_attempt_at, created_at, updated_at",
            $columns,
            r"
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
           statement_timestamp(), statement_timestamp(), statement_timestamp()",
            $values,
            r"
      FROM wyrd.verification_queue e
      JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
      JOIN wyrd.cards s ON s.card_uid = e.card_uid
      LEFT JOIN wyrd.card_destination_references r
        ON r.owner_card_uid = e.owner_card_uid AND r.reaction_digest = $4
      LEFT JOIN wyrd.destinations d ON d.destination_id = r.destination_id
     WHERE e.execution_id = $2
    ON CONFLICT DO NOTHING
"
        )
    };
}

/// Dispatch insert on the installed schema, whose dispatches read the rest
/// from their execution's queue row.
pub(crate) const INSERT_DISPATCH_INSTALLED_SQL: &str = insert_dispatch_sql!("", "");

/// Insert of a dispatch that also keeps its execution's owner, origin,
/// principals and accepted authority, so delivery never needs the job.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const INSERT_DISPATCH_SQL: &str = insert_dispatch_sql!(
    ",
        owner_card_uid, origin, sub_principal_id, act_principal_id, authority",
    ",
           e.owner_card_uid, e.origin, e.sub_principal_id, e.act_principal_id, e.authority"
);

impl VerifierExecutionQueue {
    /// Settle one claimed execution `completed`: [`Self::complete_many`] of a
    /// single completion.
    ///
    /// # Errors
    /// As [`Self::complete_many`].
    pub async fn complete(
        &self,
        conn: &mut TenantConn<'_>,
        completion: &Completion,
    ) -> Result<Settlement, SqlxError> {
        let settled = self
            .complete_many(conn, std::slice::from_ref(completion))
            .await?;
        Ok(settled.first().copied().unwrap_or(Settlement::StaleLease))
    }

    /// Settle claimed executions of the caller's tenant `completed`, each
    /// pointing at its staged result, with their producers' effects.
    ///
    /// Only the current lease holder can complete. The queue decides each
    /// completion on its own: [`Settlement::Applied`] when this call won,
    /// [`Settlement::Replayed`] when the same token and result had already
    /// completed it, and [`Settlement::StaleLease`] otherwise. Of several
    /// results for one lease the first given wins. Only a win has
    /// effects, all in the caller's transaction, so a replay or a stale lease
    /// adds nothing and holds back none of the others. The returned
    /// settlements align with `completions`.
    ///
    /// A `failed` binding-created execution inserts one `pending` dispatch per
    /// distinct frozen Operator, due at PostgreSQL's statement time. Each
    /// freezes the bounded failure context built from the settled execution,
    /// its exact Cards, [`Completion::summary`], clipped to
    /// [`MAX_SUMMARY_CHARS`], and [`Completion::drift`]. Passed and
    /// inconclusive verdicts and submissions create no dispatch. The verdict
    /// itself is not stored: Bifrost owns it. A `pull_request` execution
    /// records [`Completion::pr_source_extracted`].
    ///
    /// Group executions first lock their binding rows for the rest of the
    /// caller's transaction, then settle after the others, one at a time in
    /// the order given, once the batch holds every row it can settle. Each
    /// compares its verdict with the preceding one of its binding and group,
    /// then stores its own. On the installed schema the preceding one is the
    /// latest other settled job by `(settled_at, execution_id)`. On the
    /// retirement schema it is the baseline the group's selections keep, which
    /// follows settlement order and outlives the job. The first result
    /// dispatches nothing, an unchanged verdict dispatches nothing, and a
    /// changed one — including to or from `inconclusive` — dispatches once per
    /// frozen `on_verdict_change` Operator with the group, previous result,
    /// and previous verdict in its context.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when the frozen Operators are malformed; the caller's transaction is
    /// then unusable and nothing in it should commit.
    #[tracing::instrument(skip_all, fields(operation = "verification.executions.complete_many", completions = completions.len()))]
    pub async fn complete_many(
        &self,
        conn: &mut TenantConn<'_>,
        completions: &[Completion],
    ) -> Result<Vec<Settlement>, SqlxError> {
        timed("complete_many", async {
            let executions: Vec<Uuid> = completions
                .iter()
                .map(|c| c.lease.execution_id.as_uuid())
                .collect();
            let settling: Vec<SettlingRow> = sqlx::query_as(SETTLING_SQL)
                .bind(&executions)
                .fetch_all(&mut **conn.transaction())
                .await?;
            let settling: HashMap<Uuid, SettlingRow> = settling
                .into_iter()
                .map(|row| (row.execution_id, row))
                .collect();
            let frozen =
                |index: usize| settling.get(&completions[index].lease.execution_id.as_uuid());
            let (grouped, others): (Vec<usize>, Vec<usize>) = (0..completions.len())
                .partition(|&index| frozen(index).is_some_and(|row| row.grouped));

            if !grouped.is_empty() && completions.len() > 1 {
                let tokens: Vec<Uuid> = completions.iter().map(|c| c.lease.token.0).collect();
                sqlx::query(LOCK_LEASED_SQL)
                    .bind(&executions)
                    .bind(tokens)
                    .execute(&mut **conn.transaction())
                    .await?;
            }

            let mut settlements = vec![Settlement::StaleLease; completions.len()];
            settle_completions(conn, completions, &others, &mut settlements).await?;
            for index in others {
                let completion = &completions[index];
                if settlements[index] == Settlement::Applied
                    && completion.verdict == VerificationVerdict::Failed
                    && let Some(row) = frozen(index)
                    && row.binding_id.is_some()
                {
                    insert_dispatches(conn, completion, &row.operators, None).await?;
                }
            }
            for index in grouped {
                settle_completions(conn, completions, &[index], &mut settlements).await?;
                if settlements[index] == Settlement::Applied
                    && let Some(row) = frozen(index)
                {
                    react_to_group(conn, &completions[index], &row.operators).await?;
                }
            }

            let extracted: Vec<Uuid> = completions
                .iter()
                .zip(&settlements)
                .filter(|(c, settled)| c.pr_source_extracted && **settled == Settlement::Applied)
                .map(|(c, _)| c.lease.execution_id.as_uuid())
                .collect();
            if !extracted.is_empty() {
                sqlx::query(conn.verification().record_source_extracted)
                    .bind(extracted)
                    .execute(&mut **conn.transaction())
                    .await?;
            }
            Ok(settlements)
        })
        .await
    }
}

/// Complete the `selected` positions of `completions` in one statement and
/// write each one's outcome to the same position of `settlements`; a lost
/// lease or another result leaves its position as it is.
///
/// A group execution must be selected alone.
///
/// # Errors
/// Returns the database error when the statement fails, or a decode error when
/// it answers a position it was not given.
async fn settle_completions(
    conn: &mut TenantConn<'_>,
    completions: &[Completion],
    selected: &[usize],
    settlements: &mut [Settlement],
) -> Result<(), SqlxError> {
    if selected.is_empty() {
        return Ok(());
    }
    let batch = || selected.iter().map(|&index| &completions[index]);
    let executions: Vec<Uuid> = batch().map(|c| c.lease.execution_id.as_uuid()).collect();
    let tokens: Vec<Uuid> = batch().map(|c| c.lease.token.0).collect();
    let results: Vec<Uuid> = batch().map(|c| c.result_id.as_uuid()).collect();
    let settled: Vec<(i64, bool)> = sqlx::query_as(conn.verification().complete)
        .bind(executions)
        .bind(tokens)
        .bind(results)
        .fetch_all(&mut **conn.transaction())
        .await?;
    for (ordinal, replayed) in settled {
        let index = usize::try_from(ordinal - 1)
            .ok()
            .and_then(|position| selected.get(position))
            .ok_or_else(|| SqlxError::Decode("a completion answered no position".into()))?;
        settlements[*index] = if replayed {
            Settlement::Replayed
        } else {
            Settlement::Applied
        };
    }
    Ok(())
}

/// Replace the preceding verdict of the group the execution `completion` just
/// settled with its own and, when they differ, dispatch `operators`. The
/// caller's transaction holds the binding's row lock.
///
/// # Errors
/// Returns the database error when a statement fails.
async fn react_to_group(
    conn: &mut TenantConn<'_>,
    completion: &Completion,
    operators: &[FrozenTarget],
) -> Result<(), SqlxError> {
    let execution = completion.lease.execution_id.as_uuid();
    let verdict: &'static str = completion.verdict.into();
    let previous: Option<(Uuid, String)> = sqlx::query_as(conn.verification().previous_group)
        .bind(execution)
        .fetch_optional(&mut **conn.transaction())
        .await?;
    sqlx::query(conn.verification().record_group_verdict)
        .bind(execution)
        .bind(verdict)
        .execute(&mut **conn.transaction())
        .await?;
    match previous {
        Some(previous) if previous.1 != verdict => {
            insert_dispatches(conn, completion, operators, Some(previous)).await
        }
        _ => Ok(()),
    }
}

/// Insert one `pending` dispatch per frozen reaction of the execution
/// `completion` just settled, each freezing its failure context from the
/// settled row, the completion's summary clipped to [`MAX_SUMMARY_CHARS`],
/// drift counts and verdict, and, for a group verdict change, the `previous`
/// group result and verdict.
///
/// # Errors
/// Returns the database error when an insert fails.
async fn insert_dispatches(
    conn: &mut TenantConn<'_>,
    completion: &Completion,
    operators: &[FrozenTarget],
    previous: Option<(Uuid, String)>,
) -> Result<(), SqlxError> {
    let verdict: &'static str = completion.verdict.into();
    let (previous_result, previous_verdict) = previous.unzip();
    let summary: String = completion.summary.chars().take(MAX_SUMMARY_CHARS).collect();
    for operator in operators {
        let (uid, digest) = match operator {
            FrozenTarget::Uid(uid) => (Some(uid.as_uuid()), None),
            FrozenTarget::Digest(digest) => (None, Some(digest.as_str())),
        };
        sqlx::query(conn.verification().insert_dispatch)
            .bind(OperatorDispatchId::new_v7().as_uuid())
            .bind(completion.lease.execution_id.as_uuid())
            .bind(uid)
            .bind(digest)
            .bind(&summary)
            .bind(completion.drift.map(Json))
            .bind(verdict)
            .bind(previous_result)
            .bind(previous_verdict.as_deref())
            .execute(&mut **conn.transaction())
            .await?;
    }
    Ok(())
}
