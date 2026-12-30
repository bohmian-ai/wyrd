//! Pull request admission: one queued execution per frozen `pull_request`
//! binding of a Repository, for one admitted PR source generation.
//!
//! A provider PR observation is decided under a per-PR transaction lock
//! ([`VerifierExecutionQueue::lock_pull_request`]) against the PR's current
//! generation: an observation older than the latest one is obsolete, a
//! closed or draft PR deactivates it ([`VerifierExecutionQueue::deactivate_pull_request`]),
//! an unchanged source replays it, an explicit review request's key replays
//! the generation it admitted ([`VerifierExecutionQueue::requested_pull_request`]),
//! and a new source or a new request key reserves a new
//! generation ([`VerifierExecutionQueue::reserve_pull_request`]) that cancels
//! every older unfinished execution of the PR in the same transaction, or,
//! when the selected policy binds nothing, deactivates the older ones as
//! superseded.
//!
//! A reservation freezes each binding's Verifier, subject, Trigger,
//! Operators and accepted authority with the PR pins, and the exact Verifier
//! and Repository Card references, before any record is staged, so a retry
//! after a crash reuses the first accepted policy and identities without
//! reading a Card again. Its rows are `pending` but due at `infinity`, which no claim
//! reaches, until [`VerifierExecutionQueue::activate_pull_requests`] admits
//! them once Scribe acknowledged their input records. Cancellation fences
//! every later settlement exactly as [`VerifierExecutionQueue::cancel`] does,
//! so supersession, closure and access loss stop queued, running and later
//! parked work alike, while settled history keeps its pins.
// raw-query grep allowlist: verifier execution tables post-date the sqlx offline cache; run `mise run sqlx:prepare` to promote to macros.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use sqlx::types::{Json, Uuid};
use sqlx::{Error as SqlxError, Row as _};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, RepositoryId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::VerificationError;
use wyrd_spec::verification::execution::PullRequestActivation;

use super::grouped::LOCK_BINDINGS_SQL;
use super::jobs::RefusedJob;
use super::progress::ACTIVATE_PULL_REQUESTS_SQL;
use super::{
    AcknowledgedInput, Admitted, CancelledExecution, CancelledRow, ExecutionAuthority,
    ExecutionOrigin, Job, VerifierExecutionQueue, resolve_bindings, stored, timed,
};
use crate::{OperatorPool, TenantConn};

/// Advisory lock class of [`LOCK_PULL_REQUEST_SQL`], apart from every other
/// advisory lock in the database.
const PULL_REQUEST_LOCK_CLASS: i32 = 0x0CA2_D032;

/// Serialize every decision about one tenant's PR until the transaction ends.
const LOCK_PULL_REQUEST_SQL: &str = "SELECT pg_advisory_xact_lock($1, hashtext($2))";

/// The PR predicate the installed statements share: `$1` host, `$2`
/// repository id, `$3` number. It matches the partial
/// `verifier_executions_pull_request` index.
macro_rules! this_pull_request {
    () => {
        "origin = 'pull_request' AND pull_request->>'host' = $1 \
         AND pull_request->>'repository_id' = $2 \
         AND (pull_request->>'number')::bigint = $3"
    };
}

/// The same predicate on a review member.
#[cfg(any(test, feature = "test-support"))]
macro_rules! this_review {
    () => {
        "host = $1 AND repository_id = $2 AND pr_number = $3"
    };
}

/// The columns [`GenerationRow`] reads from the queue rows `e`.
macro_rules! generation_columns {
    () => {
        "SELECT execution_id, binding_id, next_attempt_at = 'infinity' AS reserved,
                    CASE WHEN authority IS NULL THEN error END AS refusal, verifier_card_uid,
                    card_uid, owner_card_uid, sub_principal_id, act_principal_id, pull_request,
                    pull_request->'verifier' AS verifier_ref,
                    pull_request->'repository' AS repository_ref, pr_observed_at,
                    pr_deactivated_at
               FROM wyrd.verification_queue e WHERE "
    };
}

/// The same columns from the review members `m`. A member whose job was
/// removed is no longer reserved.
#[cfg(any(test, feature = "test-support"))]
macro_rules! member_columns {
    () => {
        "SELECT m.execution_id, m.binding_id, e.next_attempt_at = 'infinity' AS reserved,
                    m.refusal, m.verifier_card_uid, m.card_uid,
                    (m.review->'repository'->>'uid')::uuid AS owner_card_uid,
                    m.sub_principal_id, m.act_principal_id, m.review AS pull_request,
                    m.review->'verifier' AS verifier_ref,
                    m.review->'repository' AS repository_ref, m.observed_at AS pr_observed_at,
                    m.deactivated_at AS pr_deactivated_at
               FROM wyrd.verification_pr_members m
               LEFT JOIN wyrd.verification_queue e ON e.execution_id = m.execution_id
              WHERE "
    };
}

/// Every execution of the PR's newest generation, in binding order.
pub(crate) const CURRENT_INSTALLED_SQL: &str = concat!(
    generation_columns!(),
    this_pull_request!(),
    " AND pr_observed_at = (SELECT max(pr_observed_at) FROM wyrd.verification_queue WHERE ",
    this_pull_request!(),
    ") ORDER BY binding_id"
);

/// The same read of the review's own members.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const CURRENT_SQL: &str = concat!(
    member_columns!(),
    this_review!(),
    " AND observed_at = (SELECT max(observed_at) FROM wyrd.verification_pr_members WHERE ",
    this_review!(),
    ") ORDER BY m.binding_id"
);

/// Every execution of the PR's generation admitted by explicit review
/// request key `$4`, in binding order.
pub(crate) const REQUESTED_INSTALLED_SQL: &str = concat!(
    generation_columns!(),
    this_pull_request!(),
    " AND pull_request->>'request_key' = $4 ORDER BY binding_id"
);

/// The same read of the review's own members.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const REQUESTED_SQL: &str = concat!(
    member_columns!(),
    this_review!(),
    " AND request_key = $4 ORDER BY m.binding_id"
);

/// The columns [`MemberRow`] reads of the review member execution `$1` ran.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const MEMBER_SQL: &str = "
    SELECT card_uid, sub_principal_id, act_principal_id, verifier_card_uid,
           review AS pull_request
      FROM wyrd.verification_pr_members
     WHERE execution_id = $1
";

/// Record the just queued executions `$1` as the members of the generation
/// `$2` pins, observed at `$3`, each frozen from its own queue row with the
/// exact Verifier and Repository Card references.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const HOLD_MEMBERS_SQL: &str = concat!(
    "INSERT INTO wyrd.verification_pr_members (
        data_tenant_id, execution_id, binding_id, observed_at, card_uid, sub_principal_id,
        act_principal_id, refusal, review)
     SELECT wyrd.current_tenant(), e.execution_id, e.binding_id, $3, e.card_uid,
            e.sub_principal_id, e.act_principal_id,
            CASE WHEN e.authority IS NULL THEN e.error END, $2::jsonb || ",
    super::jobs::review_refs!("e.owner_card_uid"),
    " FROM wyrd.verification_queue e
       JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
      WHERE e.execution_id = ANY($1)"
);

/// Every tenant holding an execution of a PR generation not deactivated.
pub(crate) const PULL_REQUEST_TENANTS_INSTALLED_SQL: &str =
    "SELECT DISTINCT data_tenant_id FROM wyrd.verification_queue
      WHERE origin = 'pull_request' AND pr_deactivated_at IS NULL
        AND data_tenant_id NOT IN (SELECT data_tenant_id FROM platform.workspace_deletions
                                    WHERE state <> 'restored')";

/// The next `$2` tenants after `$1`, in key order, holding a member of a PR
/// generation not deactivated, leaving out a workspace being deleted. Each
/// tenant is probed once, so a page never costs the reviews its tenants hold.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const PULL_REQUEST_TENANTS_SQL: &str = "
    SELECT t.data_tenant_id
      FROM platform.tenants t
     CROSS JOIN LATERAL (
           SELECT 1 FROM wyrd.verification_pr_members m
            WHERE m.data_tenant_id = t.data_tenant_id AND m.deactivated_at IS NULL
            LIMIT 1) held
     WHERE t.data_tenant_id
           > COALESCE($1::uuid, '00000000-0000-0000-0000-000000000000'::uuid)
       AND COALESCE((SELECT d.state FROM platform.workspace_deletions d
                      WHERE d.data_tenant_id = t.data_tenant_id), 'restored') = 'restored'
     ORDER BY t.data_tenant_id
     LIMIT $2
";

/// Every execution of each PR's newest generation that is not deactivated,
/// oldest observation first.
pub(crate) const CURRENT_EXECUTIONS_INSTALLED_SQL: &str =
    "SELECT e.execution_id FROM wyrd.verification_queue e
      WHERE e.origin = 'pull_request' AND e.pr_deactivated_at IS NULL
        AND e.pr_observed_at = (
            SELECT max(c.pr_observed_at) FROM wyrd.verification_queue c
             WHERE c.origin = 'pull_request'
               AND c.pull_request->>'host' = e.pull_request->>'host'
               AND c.pull_request->>'repository_id' = e.pull_request->>'repository_id'
               AND (c.pull_request->>'number')::bigint = (e.pull_request->>'number')::bigint)
      ORDER BY e.pr_observed_at, e.execution_id";

/// The next `$3` of the same executions, after execution `$2` observed at
/// `$1`, whether or not their jobs still exist. A newer generation deactivates
/// every older one, so no other member is active.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const CURRENT_EXECUTIONS_SQL: &str =
    "SELECT execution_id, observed_at FROM wyrd.verification_pr_members
      WHERE deactivated_at IS NULL
        AND (observed_at, execution_id)
            > (COALESCE($1::timestamptz, '-infinity'),
               COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000'::uuid))
      ORDER BY observed_at, execution_id
      LIMIT $3";

/// Cancel the PR's unfinished executions with error `$4`, fencing their
/// workers as [`super::CANCEL_SQL`] does, and mark every generation not yet
/// deactivated as deactivated at `$5`, or at statement time when `$5` is
/// null.
pub(crate) const DEACTIVATE_INSTALLED_SQL: &str = concat!(
    "UPDATE wyrd.verification_queue
        SET status = CASE WHEN status IN ('pending', 'retrying', 'running')
                          THEN 'cancelled' ELSE status END,
            error = CASE WHEN status IN ('pending', 'retrying', 'running') THEN $4 ELSE error END,
            lease_expires_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                                    THEN NULL ELSE lease_expires_at END,
            next_attempt_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                                   THEN NULL ELSE next_attempt_at END,
            settled_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                              THEN statement_timestamp() ELSE settled_at END,
            pr_deactivated_at = COALESCE(pr_deactivated_at, $5, statement_timestamp()),
            updated_at = statement_timestamp()
      WHERE ",
    this_pull_request!(),
    " AND (status IN ('pending', 'retrying', 'running') OR pr_deactivated_at IS NULL)
     RETURNING execution_id, verifier_card_uid, card_uid, sub_principal_id, act_principal_id, error,
               status = 'cancelled' AND settled_at = statement_timestamp() AS cancelled"
);

/// Cancel the unfinished executions of the active review members `$which`
/// selects with error `$error`, fencing their workers as
/// [`super::CANCEL_SQL`] does, and deactivate those members at `$at`.
///
/// Queue rows are locked first, in `execution_id` order, and only then the
/// members: a completion holds its execution's row before it marks the member.
#[cfg(any(test, feature = "test-support"))]
macro_rules! end_reviews_sql {
    ($which:expr, $error:literal, $at:literal) => {
        concat!(
            "
    WITH member AS MATERIALIZED (
        SELECT execution_id FROM wyrd.verification_pr_members
         WHERE deactivated_at IS NULL AND ",
            $which,
            "
         ORDER BY execution_id
    ), held AS MATERIALIZED (
        SELECT q.execution_id, q.status
          FROM member
         CROSS JOIN LATERAL (
               SELECT e.execution_id, e.status
                 FROM wyrd.verification_queue e
                WHERE e.execution_id = member.execution_id
                LIMIT 1
                  FOR UPDATE) q
    ), ended AS (
        UPDATE wyrd.verification_pr_members
           SET deactivated_at = ",
            $at,
            "
         WHERE (SELECT count(*) FROM held) >= 0
           AND execution_id = ANY(ARRAY(SELECT execution_id FROM member))
    )
    UPDATE wyrd.verification_queue q
       SET status = 'cancelled', error = ",
            $error,
            ", lease_expires_at = NULL, next_attempt_at = NULL,
           settled_at = statement_timestamp(), updated_at = statement_timestamp()
      FROM held
     WHERE q.execution_id = held.execution_id
       AND q.execution_id = ANY(ARRAY(SELECT execution_id FROM held))
       AND held.status IN ('pending', 'retrying', 'running')
    RETURNING q.execution_id, q.verifier_card_uid, q.card_uid, q.sub_principal_id,
              q.act_principal_id, q.error, true AS cancelled
"
        )
    };
}

/// The same end of the PR's active generation, on the review's own members.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const DEACTIVATE_SQL: &str = end_reviews_sql!(
    this_review!(),
    "$4",
    "COALESCE($5::timestamptz, statement_timestamp())"
);

/// Cancel the unfinished PR executions of host `$1` whose repository is one
/// of `$2`, or of every repository when `$2` is null, with error `$3`, and
/// deactivate their generations at statement time.
pub(crate) const CANCEL_REPOSITORIES_INSTALLED_SQL: &str = "
    UPDATE wyrd.verification_queue
       SET status = CASE WHEN status IN ('pending', 'retrying', 'running')
                         THEN 'cancelled' ELSE status END,
           error = CASE WHEN status IN ('pending', 'retrying', 'running') THEN $3 ELSE error END,
           lease_expires_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                                   THEN NULL ELSE lease_expires_at END,
           next_attempt_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                                  THEN NULL ELSE next_attempt_at END,
           settled_at = CASE WHEN status IN ('pending', 'retrying', 'running')
                             THEN statement_timestamp() ELSE settled_at END,
           pr_deactivated_at = COALESCE(pr_deactivated_at, statement_timestamp()),
           updated_at = statement_timestamp()
     WHERE origin = 'pull_request' AND pull_request->>'host' = $1
       AND ($2::text[] IS NULL OR pull_request->>'repository_id' = ANY($2))
       AND (status IN ('pending', 'retrying', 'running') OR pr_deactivated_at IS NULL)
     RETURNING execution_id, verifier_card_uid, card_uid, sub_principal_id, act_principal_id, error,
               status = 'cancelled' AND settled_at = statement_timestamp() AS cancelled
";

/// The same end of every active generation of those repositories, on the
/// reviews' own members.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const CANCEL_REPOSITORIES_SQL: &str = end_reviews_sql!(
    "host = $1 AND ($2::text[] IS NULL OR repository_id = ANY($2))",
    "$3",
    "statement_timestamp()"
);

/// The `pull_request` bindings a Repository Card version owns, with each
/// bound Verifier, in binding order.
const BINDINGS_SQL: &str = "
    SELECT binding_id, verifier_card_uid
      FROM wyrd.verification_bindings
     WHERE owner_card_uid = $1 AND activation = 'pull_request'
     ORDER BY binding_id
";

/// Every subscriber of deferred evidence for commit `$4` of repository `$3`
/// on host `$2`: each `pull_request` binding of selected Repository Card
/// `$1`, when one is selected, and each unfinished execution admitted for
/// that head commit, which keeps the exact Verifier it was admitted with.
/// One row per Verifier version and subject, in that order.
pub(crate) const SUBSCRIBERS_INSTALLED_SQL: &str = "
    SELECT verifier_card_uid, card_uid
      FROM wyrd.verification_bindings
     WHERE owner_card_uid = $1 AND activation = 'pull_request'
    UNION
    SELECT verifier_card_uid, card_uid
      FROM wyrd.verification_queue
     WHERE origin = 'pull_request' AND pull_request->>'host' = $2
       AND pull_request->>'repository_id' = $3 AND pull_request->'head'->>'sha' = $4
       AND status IN ('pending', 'retrying', 'running')
     ORDER BY verifier_card_uid, card_uid
";

/// The same subscribers, whose admitted executions are the review members of
/// that head commit, each as often as it subscribes and in no order. Each
/// member's job is probed by its own key, never joined from the queue.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const SUBSCRIBERS_SQL: &str = "
    SELECT verifier_card_uid, card_uid
      FROM wyrd.verification_bindings
     WHERE owner_card_uid = $1 AND activation = 'pull_request'
    UNION ALL
    SELECT m.verifier_card_uid, m.card_uid
      FROM wyrd.verification_pr_members m
     CROSS JOIN LATERAL (
           SELECT 1 FROM wyrd.verification_queue e
            WHERE e.execution_id = m.execution_id
              AND e.status IN ('pending', 'retrying', 'running')
            LIMIT 1) unfinished
     WHERE m.host = $2 AND m.repository_id = $3 AND m.deactivated_at IS NULL
       AND m.review->'head'->>'sha' = $4
";

/// Make the queued executions of Verifiers `$4` admitted for commit `$3` of
/// repository `$2` on host `$1` due now, so a parked consumer of newly
/// accepted evidence is claimed again at once. A reserved, running, settled,
/// or already due execution is left as it is.
// ponytail: also wakes a consumer in retry backoff; a parked flag if early retries ever matter.
pub(crate) const WAKE_INSTALLED_SQL: &str = "
    UPDATE wyrd.verification_queue
       SET next_attempt_at = statement_timestamp(), updated_at = statement_timestamp()
     WHERE origin = 'pull_request' AND pull_request->>'host' = $1
       AND pull_request->>'repository_id' = $2 AND pull_request->'head'->>'sha' = $3
       AND verifier_card_uid = ANY($4) AND status IN ('pending', 'retrying')
       AND next_attempt_at > statement_timestamp() AND next_attempt_at <> 'infinity'
    RETURNING execution_id
";

/// The same wake of the review members admitted for that commit.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const WAKE_SQL: &str = "
    UPDATE wyrd.verification_queue
       SET next_attempt_at = statement_timestamp(), updated_at = statement_timestamp()
     WHERE execution_id = ANY(ARRAY(
           SELECT execution_id FROM wyrd.verification_pr_members
            WHERE host = $1 AND repository_id = $2 AND deactivated_at IS NULL
              AND review->'head'->>'sha' = $3 AND verifier_card_uid = ANY($4)))
       AND status IN ('pending', 'retrying')
       AND next_attempt_at > statement_timestamp() AND next_attempt_at <> 'infinity'
    RETURNING execution_id
";

/// Settle each reserved execution `$1` `errored` with the error at the same
/// position of `$2`; one already activated, cancelled or settled is left as
/// it is. Rows are locked in `execution_id` order, each by its own key.
pub(super) const REFUSE_RESERVED_SQL: &str = "
    WITH reserved AS MATERIALIZED (
        SELECT r.execution_id, r.error
          FROM (SELECT * FROM unnest($1::uuid[], $2::jsonb[]) AS u(execution_id, error)
                 ORDER BY u.execution_id) r
         CROSS JOIN LATERAL (
               SELECT q.status, q.next_attempt_at
                 FROM wyrd.verification_queue q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE) q
         WHERE q.status = 'pending'
           AND q.next_attempt_at = 'infinity'
    )
    UPDATE wyrd.verification_queue e
       SET status = 'errored', error = reserved.error, next_attempt_at = NULL,
           settled_at = statement_timestamp(), updated_at = statement_timestamp()
      FROM reserved
     WHERE e.execution_id = reserved.execution_id
       AND e.execution_id = ANY($1::uuid[])
    RETURNING e.execution_id
";

/// The newest completed review of execution `$1`'s PR that extracted its
/// source, observed before it under the same Verifier name, preferring the exact same Verifier
/// version: its id, its reviewed head, and whether it ran that version.
pub(crate) const BASELINE_INSTALLED_SQL: &str = "
    WITH current AS (
        SELECT e.pull_request, e.pr_observed_at, e.verifier_card_uid, v.kind, v.name
          FROM wyrd.verification_queue e
          JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
         WHERE e.execution_id = $1 AND e.origin = 'pull_request'
    )
    SELECT e.execution_id, e.pull_request->'head'->>'sha' AS head,
           e.verifier_card_uid = c.verifier_card_uid AS same_policy
      FROM current c
      JOIN wyrd.verification_queue e
        ON e.origin = 'pull_request' AND e.status = 'completed' AND e.pr_source_extracted
       AND e.pull_request->>'host' = c.pull_request->>'host'
       AND e.pull_request->>'repository_id' = c.pull_request->>'repository_id'
       AND (e.pull_request->>'number')::bigint = (c.pull_request->>'number')::bigint
       AND e.pr_observed_at < c.pr_observed_at
      JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
     WHERE v.kind = c.kind AND v.name = c.name
     ORDER BY same_policy DESC, e.pr_observed_at DESC
     LIMIT 1
";

/// The same comparison among the PR's own members, whether or not their jobs
/// still exist: the newest extracted review under the exact Verifier version,
/// or a row naming none when only another version extracted one.
#[cfg(any(test, feature = "test-support"))]
pub(crate) const BASELINE_SQL: &str = "
    SELECT exact.execution_id, exact.head, exact.execution_id IS NOT NULL AS same_policy
      FROM wyrd.verification_pr_members c
      LEFT JOIN LATERAL (
           SELECT m.execution_id, m.review->'head'->>'sha' AS head
             FROM wyrd.verification_pr_members m
            WHERE m.host = c.host AND m.repository_id = c.repository_id
              AND m.pr_number = c.pr_number AND m.verifier_name = c.verifier_name
              AND m.verifier_card_uid = c.verifier_card_uid
              AND m.observed_at < c.observed_at AND m.source_extracted
            ORDER BY m.observed_at DESC
            LIMIT 1) exact ON true
     WHERE c.execution_id = $1
       AND (exact.execution_id IS NOT NULL
            OR EXISTS (
               SELECT 1 FROM wyrd.verification_pr_members m
                WHERE m.host = c.host AND m.repository_id = c.repository_id
                  AND m.pr_number = c.pr_number AND m.verifier_name = c.verifier_name
                  AND m.observed_at < c.observed_at AND m.source_extracted))
";

/// The review a PR execution compares its source against, chosen from the
/// PR's completed execution history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullRequestBaseline {
    /// No earlier execution of the PR under this Verifier name completed
    /// with its source extracted.
    FirstReview,
    /// Only another version of the Verifier completed an extracted review
    /// of the PR.
    PolicyChanged,
    /// The newest earlier completed, extracted review under the exact same
    /// Verifier.
    Previous {
        /// The completed execution.
        execution_id: ExecutionId,
        /// The head commit it reviewed.
        head: String,
    },
}

/// The error a superseded execution is cancelled with.
#[must_use]
pub fn superseded() -> VerificationError {
    VerificationError {
        code: "pull_request_superseded".to_owned(),
        message: "a newer source of the pull request superseded this execution".to_owned(),
    }
}

/// One pull request, by provider host, repository and number.
#[derive(Debug, Clone, Copy)]
pub struct PullRequestKey<'a> {
    /// Provider web host.
    pub host: &'a str,
    /// Stable provider repository id.
    pub repository_id: &'a RepositoryId,
    /// Pull request number.
    pub number: u64,
}

impl PullRequestKey<'_> {
    /// The number as the stored `bigint`.
    ///
    /// # Errors
    /// Returns [`SqlxError::Encode`] for a number beyond `i64`.
    fn number(&self) -> Result<i64, SqlxError> {
        i64::try_from(self.number).map_err(|error| SqlxError::Encode(Box::new(error)))
    }
}

/// Why a PR's generations stopped being reviewable, recorded as the
/// cancellation code of their unfinished executions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestEnd {
    /// The PR was closed or merged.
    Closed,
    /// The PR was converted to a draft.
    Draft,
    /// A new source replaced them that the selected policy binds no
    /// Verifier to, so no newer generation was stored.
    Superseded,
}

impl PullRequestEnd {
    /// The error the PR's unfinished executions are cancelled with.
    #[must_use]
    pub fn error(self) -> VerificationError {
        match self {
            Self::Closed => VerificationError {
                code: "pull_request_closed".to_owned(),
                message: "the pull request was closed".to_owned(),
            },
            Self::Draft => VerificationError {
                code: "pull_request_draft".to_owned(),
                message: "the pull request was converted to a draft".to_owned(),
            },
            Self::Superseded => superseded(),
        }
    }
}

/// The error executions of a repository the tenant can no longer reach are
/// cancelled with.
#[must_use]
pub fn access_lost() -> VerificationError {
    VerificationError {
        code: "repository_access_lost".to_owned(),
        message: "the tenant's GitHub connection no longer reaches the repository".to_owned(),
    }
}

/// One frozen execution of a PR generation.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestExecution {
    /// The execution.
    pub execution_id: ExecutionId,
    /// Its `pull_request` binding.
    pub binding_id: BindingId,
    /// Whether it still awaits its handoff: reserved and never activated.
    pub reserved: bool,
    /// Whether admission refused it: a terminal `errored` execution
    /// without accepted authority, which never becomes runnable.
    pub refused: bool,
    /// The refusal a refused execution settled with; `None` otherwise.
    pub refusal: Option<VerificationError>,
    /// Exact Verifier.
    pub verifier_card_uid: CardUid,
    /// The exact Verifier Card reference frozen at reservation.
    pub verifier: CardRef,
    /// Exact subject.
    pub card_uid: CardUid,
    /// The Repository Card version that owns the binding.
    pub owner_card_uid: CardUid,
    /// Who the execution serves and who accepted it.
    pub attribution: Attribution,
}

/// The admission metadata every execution of one PR generation stores: the
/// source pins its executions consume, and the bookkeeping only admission,
/// replay and delivery read.
///
/// The stored object also holds each execution's frozen `verifier` and the
/// generation's `repository` Card references, which the reservation adds
/// and [`PullRequestGeneration`] reads beside it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PullRequestPins {
    /// The source pins, recorded as the execution's inputs.
    #[serde(flatten)]
    pub source: PullRequestActivation,
    /// The admission every execution of this source shares.
    pub generation: Uuid,
    /// Provider delivery that admitted the source; absent for an explicit
    /// review request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    /// Idempotency key of the explicit review request that admitted the
    /// source; absent for a provider delivery. A retry of the same key for
    /// the same pull request replays this generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_key: Option<String>,
    /// What admitted the generation.
    pub cause: PullRequestCause,
    /// The pull request's title when the generation was admitted; display
    /// only, so a later title edit admits nothing.
    pub title: String,
    /// The base repository's `owner/name` when the generation was admitted;
    /// display only, since a rename keeps `repository_id`.
    pub full_name: String,
}

/// What admitted one PR generation: the provider delivery's
/// `pull_request` action, or an explicit fresh-review request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestCause {
    /// The pull request was opened.
    Opened,
    /// The pull request was reopened.
    Reopened,
    /// A draft was marked ready for review.
    ReadyForReview,
    /// A new head was pushed.
    Synchronize,
    /// The base branch changed.
    Edited,
    /// A draft conversion was delivered while GitHub shows the PR ready.
    ConvertedToDraft,
    /// A close was delivered while GitHub shows the PR open.
    Closed,
    /// A fresh review was requested through Wyrd.
    FreshReview,
}

impl PullRequestCause {
    /// The cause as `bifrost.github.pull_request_reviews.admission_cause`
    /// records it: the provider action, or `fresh_review`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Reopened => "reopened",
            Self::ReadyForReview => "ready_for_review",
            Self::Synchronize => "synchronize",
            Self::Edited => "edited",
            Self::ConvertedToDraft => "converted_to_draft",
            Self::Closed => "closed",
            Self::FreshReview => "fresh_review",
        }
    }
}

/// A PR's newest generation as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestGeneration {
    /// The frozen pins every execution shares.
    pub pins: PullRequestPins,
    /// The exact selected Repository Card reference frozen at reservation.
    pub repository: CardRef,
    /// PostgreSQL time before the provider read that confirmed the source.
    pub observed_at: DateTime<Utc>,
    /// Whether the PR was closed, drafted or lost access since, or a newer
    /// generation superseded it.
    pub deactivated: bool,
    /// Each binding's frozen execution, in binding order.
    pub executions: Vec<PullRequestExecution>,
}

impl PullRequestGeneration {
    /// Whether `source` is this generation's source: the same base branch,
    /// head commit and head repository. A moved base commit alone is not a
    /// new source.
    #[must_use]
    pub fn reviews(&self, source: &PullRequestActivation) -> bool {
        let current = &self.pins.source;
        current.base.ref_name == source.base.ref_name
            && current.head.sha == source.head.sha
            && current.head_repository_id == source.head_repository_id
    }
}

/// What the queue holds for one locked PR.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PullRequestHistory {
    /// The PR's latest observation, a generation or a deactivation; `None`
    /// when it has none.
    pub latest_at: Option<DateTime<Utc>>,
    /// The PR's newest generation, when it has one.
    pub current: Option<PullRequestGeneration>,
}

impl PullRequestHistory {
    /// Whether an observation begun at `observed_at` is older than what the
    /// queue already holds, so it can never become current.
    #[must_use]
    pub fn obsolete(&self, observed_at: DateTime<Utc>) -> bool {
        self.latest_at.is_some_and(|latest| observed_at <= latest)
    }
}

/// One `pull_request` binding of a Repository and the Verifier it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestBinding {
    /// The binding.
    pub binding_id: BindingId,
    /// Its bound Verifier, which the accepted authority must be allowed to run.
    pub verifier_card_uid: CardUid,
}

/// A binding's admission decision: the authority it runs under, or the
/// refusal its errored execution records.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestTarget {
    /// The binding.
    pub binding_id: BindingId,
    /// The accepted owner/SYSTEM authority, or who it would have served,
    /// who recorded the refusal, and why.
    pub authority: Result<ExecutionAuthority, (Attribution, VerificationError)>,
}

/// Where a page of current pull request executions ended: its last execution
/// in the order delivery recovery visits them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurrentExecutionCursor {
    /// When the execution's generation was observed.
    observed_at: DateTime<Utc>,
    /// The execution.
    execution_id: ExecutionId,
}

/// What a review member keeps of its execution once its job is gone.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestMember {
    /// The source its generation pins.
    pub source: PullRequestActivation,
    /// Exact Verifier.
    pub verifier_card_uid: CardUid,
    /// Exact subject.
    pub card_uid: CardUid,
    /// Who the execution served and who accepted it.
    pub attribution: Attribution,
}

/// Raw row of a member read by its execution.
#[derive(sqlx::FromRow)]
struct MemberRow {
    /// Subject.
    card_uid: Uuid,
    /// Served subject.
    sub_principal_id: Uuid,
    /// Accepting actor.
    act_principal_id: Uuid,
    /// Verifier.
    verifier_card_uid: Uuid,
    /// Frozen pins.
    pull_request: Json<PullRequestPins>,
}

/// Raw row of a generation read.
#[derive(sqlx::FromRow)]
struct GenerationRow {
    /// Execution identity.
    execution_id: Uuid,
    /// Binding.
    binding_id: Uuid,
    /// Whether its job is still due at `infinity`.
    reserved: Option<bool>,
    /// The error admission refused it with.
    refusal: Option<Json<VerificationError>>,
    /// Verifier.
    verifier_card_uid: Uuid,
    /// Subject.
    card_uid: Uuid,
    /// Repository owner.
    owner_card_uid: Uuid,
    /// Served subject.
    sub_principal_id: Uuid,
    /// Accepting actor.
    act_principal_id: Uuid,
    /// Frozen pins.
    pull_request: Json<PullRequestPins>,
    /// Frozen exact Verifier reference.
    verifier_ref: Json<CardRef>,
    /// Frozen exact Repository reference.
    repository_ref: Json<CardRef>,
    /// Observation time.
    pr_observed_at: DateTime<Utc>,
    /// Deactivation time.
    pr_deactivated_at: Option<DateTime<Utc>>,
}

/// The review a PR execution is compared with, as a baseline read names it.
#[derive(sqlx::FromRow)]
struct BaselineRow {
    /// The earlier extracted review, unless only another version's is known.
    execution_id: Option<Uuid>,
    /// The head it reviewed.
    head: Option<String>,
    /// Whether it ran the exact same Verifier version.
    same_policy: bool,
}

/// A reserved pull request generation: its executions in target order and
/// the older executions it superseded.
pub type Reserved = (Vec<ExecutionId>, Vec<CancelledExecution>);

/// One row a PR-ending update touched: its identities, and whether this
/// update cancelled it rather than only deactivating its settled history.
#[derive(sqlx::FromRow)]
struct EndedRow {
    /// The touched execution's identities.
    #[sqlx(flatten)]
    identities: CancelledRow,
    /// Whether this update cancelled it.
    cancelled: Option<bool>,
}

/// The executions among `rows` that their update cancelled.
///
/// # Errors
/// Returns [`SqlxError::Decode`] when a stored identity is malformed.
fn cancelled_of(rows: Vec<EndedRow>) -> Result<Vec<CancelledExecution>, SqlxError> {
    rows.into_iter()
        .filter(|row| row.cancelled.unwrap_or(false))
        .map(|row| row.identities.decode())
        .collect()
}

/// The one generation `rows` hold, in their order; `None` when empty.
///
/// # Errors
/// Returns [`SqlxError::Decode`] when a stored identity is malformed.
fn generation_of(rows: Vec<GenerationRow>) -> Result<Option<PullRequestGeneration>, SqlxError> {
    let mut current: Option<PullRequestGeneration> = None;
    for row in rows {
        let execution = PullRequestExecution {
            execution_id: stored(ExecutionId::new(row.execution_id))?,
            binding_id: stored(BindingId::new(row.binding_id))?,
            reserved: row.reserved.unwrap_or(false),
            refused: row.refusal.is_some(),
            refusal: row.refusal.map(|Json(error)| error),
            verifier_card_uid: stored(CardUid::from_uuid(row.verifier_card_uid))?,
            verifier: row.verifier_ref.0,
            card_uid: stored(CardUid::from_uuid(row.card_uid))?,
            owner_card_uid: stored(CardUid::from_uuid(row.owner_card_uid))?,
            attribution: Attribution::new(
                PrincipalId::new(row.sub_principal_id),
                PrincipalId::new(row.act_principal_id),
            ),
        };
        let generation = current.get_or_insert_with(|| PullRequestGeneration {
            pins: row.pull_request.0,
            repository: row.repository_ref.0,
            observed_at: row.pr_observed_at,
            deactivated: row.pr_deactivated_at.is_some(),
            executions: Vec::new(),
        });
        generation.executions.push(execution);
    }
    Ok(current)
}

impl VerifierExecutionQueue {
    /// The database time a PR observation is ordered by, read before the
    /// provider's current PR state is: a later observation always reads
    /// later provider state, so [`PullRequestHistory::obsolete`] refuses an
    /// earlier one that commits after it.
    ///
    /// # Errors
    /// Returns the database error when the read fails.
    pub async fn observe_pull_request(
        &self,
        conn: &mut TenantConn<'_>,
    ) -> Result<DateTime<Utc>, SqlxError> {
        sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(&mut **conn.transaction())
            .await
    }

    /// Lock `key`'s PR for the rest of the caller's transaction and read its
    /// latest observation and newest generation.
    ///
    /// Every admission, deactivation and replay of the PR decides under this
    /// lock, so two deliveries of one PR never interleave.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when a stored identity, status or pin is malformed.
    #[tracing::instrument(skip(self, conn), fields(operation = "verification.pull_request.lock"))]
    pub async fn lock_pull_request(
        &self,
        conn: &mut TenantConn<'_>,
        key: PullRequestKey<'_>,
    ) -> Result<PullRequestHistory, SqlxError> {
        timed("pull_request_lock", async {
            let number = key.number()?;
            let tenant = conn.data_tenant_id();
            sqlx::query(LOCK_PULL_REQUEST_SQL)
                .bind(PULL_REQUEST_LOCK_CLASS)
                .bind(format!(
                    "{tenant}/{}/{}/{number}",
                    key.host,
                    key.repository_id.as_str()
                ))
                .execute(&mut **conn.transaction())
                .await?;
            let rows: Vec<GenerationRow> = sqlx::query_as(conn.verification().current_review)
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(number)
                .fetch_all(&mut **conn.transaction())
                .await?;
            // Observations only move forward, so the newest generation, or
            // its deactivation, is the latest one.
            let latest_at = rows
                .iter()
                .map(|row| {
                    let ended = row.pr_deactivated_at.unwrap_or(row.pr_observed_at);
                    ended.max(row.pr_observed_at)
                })
                .max();
            Ok(PullRequestHistory {
                latest_at,
                current: generation_of(rows)?,
            })
        })
        .await
    }

    /// The locked PR's generation an explicit review request under
    /// `request_key` admitted, current or not; `None` when that key admitted
    /// none for this PR.
    ///
    /// The caller holds [`Self::lock_pull_request`]'s lock, so a concurrent
    /// retry of the same key waits and then finds the generation the first
    /// one admitted.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error
    /// when a stored identity, status or pin is malformed.
    #[tracing::instrument(
        skip(self, conn, request_key),
        fields(operation = "verification.pull_request.requested")
    )]
    pub async fn requested_pull_request(
        &self,
        conn: &mut TenantConn<'_>,
        key: PullRequestKey<'_>,
        request_key: &str,
    ) -> Result<Option<PullRequestGeneration>, SqlxError> {
        timed("pull_request_requested", async {
            let rows: Vec<GenerationRow> = sqlx::query_as(conn.verification().requested_review)
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(key.number()?)
                .bind(request_key)
                .fetch_all(&mut **conn.transaction())
                .await?;
            generation_of(rows)
        })
        .await
    }

    /// The `pull_request` bindings `repository` owns, in binding order.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn pull_request_bindings(
        &self,
        conn: &mut TenantConn<'_>,
        repository: &CardUid,
    ) -> Result<Vec<PullRequestBinding>, SqlxError> {
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(BINDINGS_SQL)
            .bind(repository.as_uuid())
            .fetch_all(&mut **conn.transaction())
            .await?;
        rows.into_iter()
            .map(|(binding_id, verifier)| {
                Ok(PullRequestBinding {
                    binding_id: stored(BindingId::new(binding_id))?,
                    verifier_card_uid: stored(CardUid::from_uuid(verifier))?,
                })
            })
            .collect()
    }

    /// Every Verifier version, with its subject, subscribed to deferred
    /// evidence for `commit` of `repository_id` on `host`: the
    /// `pull_request` bindings of `selected`, the Repository Card version
    /// selected for the repository when there is one, and every unfinished
    /// execution admitted for that head commit. Each pair is returned once,
    /// in Verifier and then subject order.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn evidence_subscribers(
        &self,
        conn: &mut TenantConn<'_>,
        selected: Option<&CardUid>,
        (host, repository_id, commit): (&str, &RepositoryId, &str),
    ) -> Result<BTreeSet<(CardUid, CardUid)>, SqlxError> {
        timed("evidence_subscribers", async {
            let rows = sqlx::query(conn.verification().evidence_subscribers)
                .bind(selected.map(CardUid::as_uuid))
                .bind(host)
                .bind(repository_id.as_str())
                .bind(commit)
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.iter()
                .map(|row| {
                    Ok((
                        stored(CardUid::from_uuid(row.try_get("verifier_card_uid")?))?,
                        stored(CardUid::from_uuid(row.try_get("card_uid")?))?,
                    ))
                })
                .collect()
        })
        .await
    }

    /// Make every queued execution of `verifiers` admitted for `commit` of
    /// `repository_id` on `host` due now, so a consumer parked on evidence
    /// those Verifiers just accepted is claimed again at once; returns the
    /// executions woken. The caller commits.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(
        skip(self, conn, verifiers),
        fields(operation = "verification.evidence.wake")
    )]
    pub async fn wake_evidence_consumers(
        &self,
        conn: &mut TenantConn<'_>,
        (host, repository_id, commit): (&str, &RepositoryId, &str),
        verifiers: &[CardUid],
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        timed("evidence_wake", async {
            let verifiers: Vec<Uuid> = verifiers.iter().map(CardUid::as_uuid).collect();
            let rows = sqlx::query(conn.verification().wake_evidence)
                .bind(host)
                .bind(repository_id.as_str())
                .bind(commit)
                .bind(&verifiers)
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.iter()
                .map(|row| stored(ExecutionId::new(row.try_get("execution_id")?)))
                .collect()
        })
        .await
    }

    /// Cancel the locked PR's unfinished executions because of `end`, and
    /// deactivate its generations as of `observed_at`, so none of them is
    /// replayed as current again. Returns the executions this call
    /// cancelled. History keeps
    /// its pins and status.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(
        skip(self, conn),
        fields(operation = "verification.pull_request.deactivate")
    )]
    pub async fn deactivate_pull_request(
        &self,
        conn: &mut TenantConn<'_>,
        key: PullRequestKey<'_>,
        observed_at: DateTime<Utc>,
        end: PullRequestEnd,
    ) -> Result<Vec<CancelledExecution>, SqlxError> {
        timed(
            "pull_request_deactivate",
            Self::end_review(conn, key, observed_at, end),
        )
        .await
    }

    /// [`Self::deactivate_pull_request`], within another timed operation.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    async fn end_review(
        conn: &mut TenantConn<'_>,
        key: PullRequestKey<'_>,
        observed_at: DateTime<Utc>,
        end: PullRequestEnd,
    ) -> Result<Vec<CancelledExecution>, SqlxError> {
        let rows: Vec<EndedRow> = sqlx::query_as(conn.verification().deactivate_review)
            .bind(key.host)
            .bind(key.repository_id.as_str())
            .bind(key.number()?)
            .bind(Json(end.error()))
            .bind(observed_at)
            .fetch_all(&mut **conn.transaction())
            .await?;
        cancelled_of(rows)
    }

    /// Cancel every unfinished PR execution of `host` whose repository is in
    /// `repositories`, or of every repository when `None`, because the
    /// tenant's connection no longer reaches it, and deactivate their
    /// generations. Runs in the access change's own transaction. Returns the
    /// executions this call cancelled.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(
        skip(self, conn),
        fields(operation = "verification.pull_request.access_lost")
    )]
    pub async fn cancel_pull_request_repositories(
        &self,
        conn: &mut TenantConn<'_>,
        host: &str,
        repositories: Option<&[String]>,
    ) -> Result<Vec<CancelledExecution>, SqlxError> {
        timed("pull_request_access_lost", async {
            let rows: Vec<EndedRow> = sqlx::query_as(conn.verification().cancel_repositories)
                .bind(host)
                .bind(repositories)
                .bind(Json(access_lost()))
                .fetch_all(&mut **conn.transaction())
                .await?;
            cancelled_of(rows)
        })
        .await
    }

    /// Reserve a new generation of the locked PR for `pins` observed at
    /// `observed_at`: cancel every older unfinished execution of the PR as
    /// superseded, then freeze one execution per target.
    ///
    /// A runnable target freezes its binding's exact Verifier version,
    /// subject, Trigger and Operators with its accepted authority, reserved
    /// until [`Self::activate_pull_requests`]; a target whose binding refuses
    /// work or whose authority was refused settles `errored` at once. A
    /// binding deleted since it was listed reserves nothing. Admissions are
    /// ordered against principal revocation as every other admission is, so
    /// a revoked owner's reservation is cancelled before the commit. Returns the
    /// generation's executions in target order and the superseded ones, with
    /// what that fence cancelled.
    ///
    /// # Errors
    /// Returns the database error when a statement fails, or a decode error
    /// when a stored readiness is unknown.
    #[tracing::instrument(skip_all, fields(operation = "verification.pull_request.reserve", generation = %pins.generation))]
    pub async fn reserve_pull_request(
        &self,
        conn: &mut TenantConn<'_>,
        pins: &PullRequestPins,
        observed_at: DateTime<Utc>,
        targets: &[PullRequestTarget],
    ) -> Result<Admitted<Reserved>, SqlxError> {
        timed("pull_request_reserve", async {
            let activation = &pins.source;
            let key = PullRequestKey {
                host: &activation.host,
                repository_id: &activation.repository_id,
                number: activation.number,
            };
            let superseded =
                Self::end_review(conn, key, observed_at, PullRequestEnd::Superseded).await?;
            let bindings: Vec<Uuid> = targets.iter().map(|t| t.binding_id.as_uuid()).collect();
            sqlx::query(LOCK_BINDINGS_SQL)
                .bind(&bindings)
                .execute(&mut **conn.transaction())
                .await?;
            let mut resolved = resolve_bindings(conn, &bindings).await?;
            let mut jobs = Vec::new();
            let mut refused = Vec::new();
            for target in targets {
                let Some(binding) = resolved.remove(&target.binding_id.as_uuid()) else {
                    continue;
                };
                let execution_id = ExecutionId::new_v7();
                let (attribution, error) = match (&target.authority, binding) {
                    (Ok(authority), Ok(frozen)) => {
                        let attempts = self.retry.max_attempts;
                        let mut job = Job::new(execution_id, frozen, authority.clone(), attempts);
                        job.reserved_at = Some(observed_at);
                        jobs.push(job);
                        continue;
                    }
                    (Ok(authority), Err(refusal)) => (authority.attribution(), refusal.error()),
                    (Err((attribution, error)), _) => (*attribution, error.clone()),
                };
                refused.push(RefusedJob {
                    execution_id,
                    binding_id: target.binding_id,
                    group_id: None,
                    attribution,
                    error,
                });
            }
            let origin = ExecutionOrigin::PullRequest;
            let mut members: Vec<ExecutionId> = jobs.iter().map(|job| job.execution_id).collect();
            if !jobs.is_empty() {
                let queued: Vec<_> = jobs.iter().map(|job| (job, None)).collect();
                Self::enqueue(conn, origin, &queued, Some(pins)).await?;
            }
            if !refused.is_empty() {
                let review = Some((pins, observed_at));
                members.extend(self.enqueue_refused(conn, origin, &refused, review).await?);
            }
            // Identities were drawn in target order.
            members.sort_unstable();
            if let Some(hold) = conn.verification().hold_members {
                sqlx::query(hold)
                    .bind(members.iter().map(ExecutionId::as_uuid).collect::<Vec<_>>())
                    .bind(Json(pins))
                    .bind(observed_at)
                    .execute(&mut **conn.transaction())
                    .await?;
            }
            let accepted = jobs.iter().map(|job| job.authority.attribution());
            let cancelled = self.fence_principals(conn, accepted).await?;
            Ok(Admitted {
                outcome: (members, superseded),
                cancelled,
            })
        })
        .await
    }

    /// The baseline of PR execution `execution`: the newest completed
    /// execution of the same PR observed before it under the exact same
    /// Verifier that extracted its source, else whether another version of
    /// that Verifier completed one. Cancelled, failed and unfinished
    /// executions, and completed ones whose extraction failed, never count,
    /// so a generation admitted while an earlier one still runs, or after
    /// one could not read its source, reviews from the last extracted
    /// review. A failed or inconclusive judgment after a successful
    /// extraction still counts.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error
    /// when a stored identity or pin is malformed.
    #[tracing::instrument(
        skip(self, conn),
        fields(operation = "verification.pull_request.baseline")
    )]
    pub async fn pull_request_baseline(
        &self,
        conn: &mut TenantConn<'_>,
        execution: ExecutionId,
    ) -> Result<PullRequestBaseline, SqlxError> {
        timed("pull_request_baseline", async {
            let row: Option<BaselineRow> = sqlx::query_as(conn.verification().review_baseline)
                .bind(execution.as_uuid())
                .fetch_optional(&mut **conn.transaction())
                .await?;
            Ok(match row {
                None => PullRequestBaseline::FirstReview,
                Some(BaselineRow {
                    execution_id: Some(id),
                    head,
                    same_policy: true,
                }) => PullRequestBaseline::Previous {
                    execution_id: stored(ExecutionId::new(id))?,
                    head: head.ok_or_else(|| {
                        SqlxError::Decode("a completed PR review has no head pin".into())
                    })?,
                },
                Some(_) => PullRequestBaseline::PolicyChanged,
            })
        })
        .await
    }

    /// Admit reserved PR executions whose input records Scribe
    /// acknowledged: each still reserved selects
    /// its input as revision zero and becomes due at statement time.
    /// Returns the executions this call activated; one already activated,
    /// superseded or settled is left unchanged, so a replayed handoff admits
    /// nothing twice.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.pull_request.activate", executions = inputs.len()))]
    pub async fn activate_pull_requests(
        &self,
        conn: &mut TenantConn<'_>,
        inputs: &[(ExecutionId, AcknowledgedInput)],
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        timed("pull_request_activate", async {
            let rows: Vec<Uuid> = sqlx::query_scalar(ACTIVATE_PULL_REQUESTS_SQL)
                .bind(
                    inputs
                        .iter()
                        .map(|(id, _)| id.as_uuid())
                        .collect::<Vec<_>>(),
                )
                .bind(
                    inputs
                        .iter()
                        .map(|(_, input)| input.digest.as_slice())
                        .collect::<Vec<_>>(),
                )
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.into_iter()
                .map(|id| stored(ExecutionId::new(id)))
                .collect()
        })
        .await
    }

    /// Settle each reserved PR execution `errored` with its error before any
    /// input of it was recorded, returning those this call settled. One
    /// already activated, cancelled or settled is unchanged.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.pull_request.refuse", executions = refused.len()))]
    pub async fn refuse_reserved_pull_requests(
        &self,
        conn: &mut TenantConn<'_>,
        refused: &[(ExecutionId, VerificationError)],
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        timed("pull_request_refuse", async {
            let rows: Vec<Uuid> = sqlx::query_scalar(REFUSE_RESERVED_SQL)
                .bind(
                    refused
                        .iter()
                        .map(|(id, _)| id.as_uuid())
                        .collect::<Vec<_>>(),
                )
                .bind(
                    refused
                        .iter()
                        .map(|(_, error)| Json(error))
                        .collect::<Vec<_>>(),
                )
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.into_iter()
                .map(|id| stored(ExecutionId::new(id)))
                .collect()
        })
        .await
    }

    /// What the review member that ran `execution` keeps of it, for a caller
    /// that found no queue row; `None` when no member did, and on a schema
    /// where only the queue row knows.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity or pin is malformed.
    pub async fn pull_request_member(
        &self,
        conn: &mut TenantConn<'_>,
        execution: ExecutionId,
    ) -> Result<Option<PullRequestMember>, SqlxError> {
        let Some(read) = conn.verification().review_member else {
            return Ok(None);
        };
        timed("pull_request_member", async {
            let row: Option<MemberRow> = sqlx::query_as(read)
                .bind(execution.as_uuid())
                .fetch_optional(&mut **conn.transaction())
                .await?;
            row.map(|row| {
                Ok(PullRequestMember {
                    source: row.pull_request.0.source,
                    verifier_card_uid: stored(CardUid::from_uuid(row.verifier_card_uid))?,
                    card_uid: stored(CardUid::from_uuid(row.card_uid))?,
                    attribution: Attribution::new(
                        PrincipalId::new(row.sub_principal_id),
                        PrincipalId::new(row.act_principal_id),
                    ),
                })
            })
            .transpose()
        })
        .await
    }

    /// The next `limit` tenants after `after`, in key order, holding an
    /// execution of a PR generation that is not deactivated, for delivery
    /// recovery to visit, and where the next page starts, `None` after the
    /// last. A schema that keeps reviews on their jobs answers with every
    /// tenant at once.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored tenant key is malformed.
    // tenant-isolation: cross-tenant OperatorPool
    pub async fn tenants_with_pull_requests(
        &self,
        operator: &OperatorPool,
        after: Option<DataTenantId>,
        limit: u32,
    ) -> Result<(Vec<DataTenantId>, Option<DataTenantId>), SqlxError> {
        timed("pull_request_tenants", async {
            let statements = operator.verification();
            let mut read = sqlx::query_scalar(statements.review_tenants);
            if statements.reviews_paged {
                read = read
                    .bind(after.map(|tenant| tenant.as_uuid()))
                    .bind(i64::from(limit));
            }
            let rows: Vec<Uuid> = read.fetch_all(operator.pool()).await?;
            let tenants = rows
                .into_iter()
                .map(|tenant| stored(DataTenantId::new(tenant)))
                .collect::<Result<Vec<_>, _>>()?;
            let full = statements.reviews_paged && tenants.len() == limit as usize;
            let next = tenants.last().copied().filter(|_| full);
            Ok((tenants, next))
        })
        .await
    }

    /// The next `limit` executions after `after` of each of the tenant's PRs'
    /// newest generation that is not deactivated: the executions whose GitHub
    /// delivery may still be outstanding, oldest observation first. With them,
    /// where the next page starts, `None` after the last. A schema that keeps
    /// reviews on their jobs answers with every execution at once.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn current_pull_request_executions(
        &self,
        conn: &mut TenantConn<'_>,
        after: Option<CurrentExecutionCursor>,
        limit: u32,
    ) -> Result<(Vec<ExecutionId>, Option<CurrentExecutionCursor>), SqlxError> {
        timed("pull_request_current", async {
            let statements = conn.verification();
            let mut read = sqlx::query(statements.current_reviews);
            if statements.reviews_paged {
                read = read
                    .bind(after.map(|last| last.observed_at))
                    .bind(after.map(|last| last.execution_id.as_uuid()))
                    .bind(i64::from(limit));
            }
            let rows = read.fetch_all(&mut **conn.transaction()).await?;
            let executions = rows
                .iter()
                .map(|row| stored(ExecutionId::new(row.try_get("execution_id")?)))
                .collect::<Result<Vec<_>, _>>()?;
            let full = statements.reviews_paged && rows.len() == limit as usize;
            let next = rows
                .last()
                .zip(executions.last())
                .filter(|_| full)
                .map(|(row, execution_id)| {
                    Ok::<_, SqlxError>(CurrentExecutionCursor {
                        observed_at: row.try_get("observed_at")?,
                        execution_id: *execution_id,
                    })
                })
                .transpose()?;
            Ok((executions, next))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, TimeZone as _, Utc};

    use super::PullRequestHistory;

    /// An observation at or before the PR's latest is obsolete, so no two
    /// generations of one PR share an observation time and the latest review
    /// never ties its predecessor.
    #[test]
    fn an_observation_tying_the_latest_is_obsolete() {
        let latest = Utc
            .timestamp_opt(1_764_000_000, 123_456_000)
            .single()
            .expect("a valid instant");
        let history = PullRequestHistory {
            latest_at: Some(latest),
            current: None,
        };
        assert!(history.obsolete(latest - Duration::microseconds(1)));
        assert!(history.obsolete(latest), "a tie is obsolete");
        assert!(!history.obsolete(latest + Duration::microseconds(1)));
        assert!(!PullRequestHistory::default().obsolete(latest));
    }
}
