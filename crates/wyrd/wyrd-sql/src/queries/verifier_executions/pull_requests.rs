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

use chrono::{DateTime, Utc};
use sqlx::types::{Json, Uuid};
use sqlx::{Error as SqlxError, Row as _};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::{Attribution, CardPermissionScope};
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, RepositoryId};
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::execution::PullRequestActivation;
use wyrd_spec::verification::{VerificationError, VerificationExecutionStatus};

use super::progress::{ACTIVATE_PULL_REQUESTS_SQL, reserving_sql};
use super::{
    AcknowledgedInput, Admitted, CancelledExecution, CancelledRow, EnqueueRefusal,
    ExecutionAuthority, VerifierExecutionQueue, resolve_binding, stored, subject_columns,
    subject_scope, timed,
};
use crate::{OperatorPool, TenantConn};

/// Advisory lock class of [`LOCK_PULL_REQUEST_SQL`], apart from every other
/// advisory lock in the database.
const PULL_REQUEST_LOCK_CLASS: i32 = 0x0CA2_D032;

/// Serialize every decision about one tenant's PR until the transaction ends.
const LOCK_PULL_REQUEST_SQL: &str = "SELECT pg_advisory_xact_lock($1, hashtext($2))";

/// The PR predicate every statement below shares: `$1` host, `$2`
/// repository id, `$3` number. It matches the partial
/// `verifier_executions_pull_request` index.
macro_rules! this_pull_request {
    () => {
        "origin = 'pull_request' AND pull_request->>'host' = $1 \
         AND pull_request->>'repository_id' = $2 \
         AND (pull_request->>'number')::bigint = $3"
    };
}

/// The latest observation of the PR: its newest generation or deactivation.
const LATEST_SQL: &str = concat!(
    "SELECT max(GREATEST(pr_observed_at, COALESCE(pr_deactivated_at, '-infinity')))
       FROM wyrd.verifier_executions WHERE ",
    this_pull_request!()
);

/// The columns [`GenerationRow`] reads.
macro_rules! generation_columns {
    () => {
        concat!(
            "SELECT execution_id, binding_id, status, next_attempt_at = 'infinity' AS reserved,
                    authority IS NULL AS refused, error, verifier_card_uid, card_uid,
                    owner_card_uid, sub_principal_id, act_principal_id, pull_request,
                    pull_request->'verifier' AS verifier_ref,
                    pull_request->'repository' AS repository_ref, pr_observed_at,
                    pr_deactivated_at, ",
            subject_columns!("e"),
            " FROM wyrd.verifier_executions e WHERE "
        )
    };
}

/// Every execution of the PR's newest generation, in binding order.
const CURRENT_SQL: &str = concat!(
    generation_columns!(),
    this_pull_request!(),
    " AND pr_observed_at = (SELECT max(pr_observed_at) FROM wyrd.verifier_executions WHERE ",
    this_pull_request!(),
    ") ORDER BY binding_id"
);

/// Every execution of the PR's generation admitted by explicit review
/// request key `$4`, in binding order.
const REQUESTED_SQL: &str = concat!(
    generation_columns!(),
    this_pull_request!(),
    " AND pull_request->>'request_key' = $4 ORDER BY binding_id"
);

/// Every tenant holding an execution of a PR generation not deactivated.
const PULL_REQUEST_TENANTS_SQL: &str =
    "SELECT DISTINCT data_tenant_id FROM wyrd.verifier_executions
      WHERE origin = 'pull_request' AND pr_deactivated_at IS NULL
        AND data_tenant_id NOT IN (SELECT data_tenant_id FROM platform.workspace_deletions
                                    WHERE state <> 'restored')";

/// Every execution of each PR's newest generation that is not deactivated,
/// oldest observation first.
const CURRENT_EXECUTIONS_SQL: &str = "SELECT e.execution_id FROM wyrd.verifier_executions e
      WHERE e.origin = 'pull_request' AND e.pr_deactivated_at IS NULL
        AND e.pr_observed_at = (
            SELECT max(c.pr_observed_at) FROM wyrd.verifier_executions c
             WHERE c.origin = 'pull_request'
               AND c.pull_request->>'host' = e.pull_request->>'host'
               AND c.pull_request->>'repository_id' = e.pull_request->>'repository_id'
               AND (c.pull_request->>'number')::bigint = (e.pull_request->>'number')::bigint)
      ORDER BY e.pr_observed_at, e.execution_id";

/// Cancel the PR's unfinished executions with error `$4`, fencing their
/// workers as [`super::CANCEL_SQL`] does, and mark every generation not yet
/// deactivated as deactivated at `$5`, or at statement time when `$5` is
/// null.
const DEACTIVATE_SQL: &str = concat!(
    "UPDATE wyrd.verifier_executions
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
               status = 'cancelled' AND error = $4 AS cancelled"
);

/// Cancel the PR's unfinished executions superseded by a new generation with
/// error `$4`, fencing their workers as [`super::CANCEL_SQL`] does.
const SUPERSEDE_SQL: &str = concat!(
    "UPDATE wyrd.verifier_executions
        SET status = 'cancelled', error = $4, lease_expires_at = NULL, next_attempt_at = NULL,
            settled_at = statement_timestamp(), updated_at = statement_timestamp()
      WHERE ",
    this_pull_request!(),
    " AND status IN ('pending', 'retrying', 'running')
     RETURNING execution_id, verifier_card_uid, card_uid, sub_principal_id, act_principal_id, error"
);

/// Cancel the unfinished PR executions of host `$1` whose repository is one
/// of `$2`, or of every repository when `$2` is null, with error `$3`, and
/// deactivate their generations at statement time.
const CANCEL_REPOSITORIES_SQL: &str = "
    UPDATE wyrd.verifier_executions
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
               status = 'cancelled' AND error = $3 AS cancelled
";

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
const SUBSCRIBERS_SQL: &str = "
    SELECT verifier_card_uid, card_uid
      FROM wyrd.verification_bindings
     WHERE owner_card_uid = $1 AND activation = 'pull_request'
    UNION
    SELECT verifier_card_uid, card_uid
      FROM wyrd.verifier_executions
     WHERE origin = 'pull_request' AND pull_request->>'host' = $2
       AND pull_request->>'repository_id' = $3 AND pull_request->'head'->>'sha' = $4
       AND status IN ('pending', 'retrying', 'running')
     ORDER BY verifier_card_uid, card_uid
";

/// Make the queued executions of Verifiers `$4` admitted for commit `$3` of
/// repository `$2` on host `$1` due now, so a parked consumer of newly
/// accepted evidence is claimed again at once. A reserved, running, settled,
/// or already due execution is left as it is.
// ponytail: also wakes a consumer in retry backoff; a parked flag if early retries ever matter.
const WAKE_SQL: &str = "
    UPDATE wyrd.verifier_executions
       SET next_attempt_at = statement_timestamp(), updated_at = statement_timestamp()
     WHERE origin = 'pull_request' AND pull_request->>'host' = $1
       AND pull_request->>'repository_id' = $2 AND pull_request->'head'->>'sha' = $3
       AND verifier_card_uid = ANY($4) AND status IN ('pending', 'retrying')
       AND next_attempt_at > statement_timestamp() AND next_attempt_at <> 'infinity'
    RETURNING execution_id
";

/// The exact Card reference of the `wyrd.cards` row aliased `$1`, as the
/// stored pins hold it.
macro_rules! card_ref {
    ($card:literal) => {
        concat!(
            "jsonb_build_object('kind', ",
            $card,
            ".kind, 'name', ",
            $card,
            ".name, 'version', ",
            $card,
            ".version, 'uid', ",
            $card,
            ".card_uid)"
        )
    };
}

/// Reserve one runnable execution of binding `$6` for PR pins `$14` observed
/// at `$15`: `pending` and due at `infinity` until its handoff activates it.
/// Its pins also freeze the exact Verifier `$2` and Repository `$5` Card
/// references. A binding deleted since its target was read joins no row.
const RESERVE_SQL: &str = concat!(
    "INSERT INTO wyrd.verifier_executions (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        sub_principal_id, act_principal_id, authority, max_attempts,
        next_attempt_at, created_at, updated_at, pull_request, pr_observed_at
    )
    SELECT $1, wyrd.current_tenant(), $2, $3, $4, 'pull_request', $5, $6, $7, $8, $9,
           $10, $11, $12, $13, 'infinity', statement_timestamp(), statement_timestamp(),
           $14::jsonb || jsonb_build_object('verifier', ",
    card_ref!("v"),
    ", 'repository', ",
    card_ref!("r"),
    "), $15
      FROM wyrd.cards v, wyrd.cards r
     WHERE v.card_uid = $2 AND r.card_uid = $5
       AND EXISTS (SELECT 1 FROM wyrd.verification_bindings WHERE binding_id = $6)"
);

/// Record binding `$2` refused at admission of PR pins `$7` observed at `$8`
/// as one terminal errored execution `$1` with error `$5`, serving `$3` and
/// recorded by `$4`, its pins freezing the exact Verifier and Repository
/// Card references. A missing binding, Verifier or Repository Card inserts
/// nothing.
const REFUSE_SQL: &str = concat!(
    "INSERT INTO wyrd.verifier_executions (
        execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
        origin, owner_card_uid, binding_id, trigger_uid, trigger_digest, operators,
        sub_principal_id, act_principal_id, status, error, max_attempts,
        created_at, updated_at, settled_at, pull_request, pr_observed_at
    )
    SELECT $1, wyrd.current_tenant(), b.verifier_card_uid, v.version, b.card_uid,
           'pull_request', b.owner_card_uid, b.binding_id, b.trigger_uid, b.trigger_digest,
           b.operators, $3, $4, 'errored', $5, $6,
           statement_timestamp(), statement_timestamp(), statement_timestamp(),
           $7::jsonb || jsonb_build_object('verifier', ",
    card_ref!("v"),
    ", 'repository', ",
    card_ref!("r"),
    "), $8
      FROM wyrd.verification_bindings b
      JOIN wyrd.cards v ON v.card_uid = b.verifier_card_uid
      JOIN wyrd.cards r ON r.card_uid = b.owner_card_uid
     WHERE b.binding_id = $2"
);

/// Make reserved executions `$1` due at statement time; an execution already
/// activated, cancelled or settled is left as it is.
const ACTIVATE_SQL: &str = "
    UPDATE wyrd.verifier_executions
       SET next_attempt_at = statement_timestamp(), created_at = statement_timestamp(),
           updated_at = statement_timestamp()
     WHERE execution_id = ANY($1) AND origin = 'pull_request'
       AND status = 'pending' AND next_attempt_at = 'infinity'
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
               SELECT q.origin, q.status, q.next_attempt_at
                 FROM wyrd.verifier_executions q
                WHERE q.execution_id = r.execution_id
                LIMIT 1
                  FOR UPDATE) q
         WHERE q.origin = 'pull_request' AND q.status = 'pending'
           AND q.next_attempt_at = 'infinity'
    )
    UPDATE wyrd.verifier_executions e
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
const BASELINE_SQL: &str = "
    WITH current AS (
        SELECT e.pull_request, e.pr_observed_at, e.verifier_card_uid, v.kind, v.name
          FROM wyrd.verifier_executions e
          JOIN wyrd.cards v ON v.card_uid = e.verifier_card_uid
         WHERE e.execution_id = $1 AND e.origin = 'pull_request'
    )
    SELECT e.execution_id, e.pull_request->'head'->>'sha' AS head,
           e.verifier_card_uid = c.verifier_card_uid AS same_policy
      FROM current c
      JOIN wyrd.verifier_executions e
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
    /// Current status.
    pub status: VerificationExecutionStatus,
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
    /// The subject's exact registered scope, its retained read parent;
    /// `None` once its Card is gone.
    pub subject: Option<CardPermissionScope>,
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
    /// Whether the PR was closed, drafted or lost access since.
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

/// Raw row of [`CURRENT_SQL`].
#[derive(sqlx::FromRow)]
struct GenerationRow {
    /// Execution identity.
    execution_id: Uuid,
    /// Binding.
    binding_id: Uuid,
    /// Stored status.
    status: String,
    /// Whether the row is still due at `infinity`.
    reserved: Option<bool>,
    /// Whether the row has no accepted authority.
    refused: Option<bool>,
    /// The settled or cancellation error.
    error: Option<Json<VerificationError>>,
    /// Verifier.
    verifier_card_uid: Uuid,
    /// Subject.
    card_uid: Uuid,
    /// Repository owner.
    owner_card_uid: Uuid,
    /// The subject Card's registered kind; `None` once it is gone.
    subject_kind: Option<String>,
    /// The subject Card's registered name; `None` once it is gone.
    subject_name: Option<String>,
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
/// Returns [`SqlxError::Decode`] when a stored identity or status is
/// malformed.
fn generation_of(rows: Vec<GenerationRow>) -> Result<Option<PullRequestGeneration>, SqlxError> {
    let mut current: Option<PullRequestGeneration> = None;
    for row in rows {
        let refused = row.refused.unwrap_or(false);
        let execution = PullRequestExecution {
            execution_id: stored(ExecutionId::new(row.execution_id))?,
            binding_id: stored(BindingId::new(row.binding_id))?,
            status: stored(row.status.parse())?,
            reserved: row.reserved.unwrap_or(false),
            refused,
            refusal: row.error.filter(|_| refused).map(|Json(error)| error),
            verifier_card_uid: stored(CardUid::from_uuid(row.verifier_card_uid))?,
            verifier: row.verifier_ref.0,
            subject: subject_scope(
                &stored(CardUid::from_uuid(row.card_uid))?,
                row.subject_kind,
                row.subject_name,
            )?,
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
            let latest_at: Option<DateTime<Utc>> = sqlx::query_scalar(conn.queue_sql(LATEST_SQL))
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(number)
                .fetch_one(&mut **conn.transaction())
                .await?;
            let rows: Vec<GenerationRow> = sqlx::query_as(conn.queue_sql(CURRENT_SQL))
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(number)
                .fetch_all(&mut **conn.transaction())
                .await?;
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
            let rows: Vec<GenerationRow> = sqlx::query_as(conn.queue_sql(REQUESTED_SQL))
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
    /// execution admitted for that head commit.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn evidence_subscribers(
        &self,
        conn: &mut TenantConn<'_>,
        selected: Option<&CardUid>,
        (host, repository_id, commit): (&str, &RepositoryId, &str),
    ) -> Result<Vec<(CardUid, CardUid)>, SqlxError> {
        timed("evidence_subscribers", async {
            let rows = sqlx::query(conn.queue_sql(SUBSCRIBERS_SQL))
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
            let rows = sqlx::query(conn.queue_sql(WAKE_SQL))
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
    /// cancelled, with the identities their status rows carry. History keeps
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
        timed("pull_request_deactivate", async {
            let rows: Vec<EndedRow> = sqlx::query_as(conn.queue_sql(DEACTIVATE_SQL))
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(key.number()?)
                .bind(Json(end.error()))
                .bind(observed_at)
                .fetch_all(&mut **conn.transaction())
                .await?;
            cancelled_of(rows)
        })
        .await
    }

    /// Cancel every unfinished PR execution of `host` whose repository is in
    /// `repositories`, or of every repository when `None`, because the
    /// tenant's connection no longer reaches it, and deactivate their
    /// generations. Runs in the access change's own transaction. Returns the
    /// executions this call cancelled, with the identities their status rows
    /// carry.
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
            let rows: Vec<EndedRow> = sqlx::query_as(conn.queue_sql(CANCEL_REPOSITORIES_SQL))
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
            let superseded_rows: Vec<CancelledRow> = sqlx::query_as(conn.queue_sql(SUPERSEDE_SQL))
                .bind(key.host)
                .bind(key.repository_id.as_str())
                .bind(key.number()?)
                .bind(Json(superseded()))
                .fetch_all(&mut **conn.transaction())
                .await?;
            let max_attempts = self.retry.max_attempts;
            let mut accepted = Vec::new();
            let mut reserved = Vec::with_capacity(targets.len());
            for target in targets {
                let execution_id = ExecutionId::new_v7();
                let refusal = match &target.authority {
                    Ok(authority) => match resolve_binding(conn, target.binding_id).await? {
                        Ok(resolved) => {
                            let inserted = sqlx::query(reserving_sql(conn, RESERVE_SQL, ", $15"))
                                .bind(execution_id.as_uuid())
                                .bind(resolved.verifier_card_uid)
                                .bind(resolved.verifier_version.as_deref().unwrap_or_default())
                                .bind(resolved.card_uid)
                                .bind(resolved.owner_card_uid)
                                .bind(target.binding_id.as_uuid())
                                .bind(resolved.trigger_uid)
                                .bind(resolved.trigger_digest.as_deref())
                                .bind(&resolved.operators)
                                .bind(authority.attribution().sub_principal_id.as_uuid())
                                .bind(authority.attribution().act_principal_id.as_uuid())
                                .bind(Json(authority.authority()))
                                .bind(max_attempts)
                                .bind(Json(pins))
                                .bind(observed_at)
                                .execute(&mut **conn.transaction())
                                .await?;
                            if inserted.rows_affected() > 0 {
                                reserved.push(execution_id);
                                accepted.push(authority.attribution());
                            }
                            continue;
                        }
                        Err(EnqueueRefusal::BindingNotFound) => continue,
                        Err(refusal) => (authority.attribution(), refusal.error()),
                    },
                    Err((attribution, error)) => (*attribution, error.clone()),
                };
                let (attribution, error) = refusal;
                let inserted = sqlx::query(reserving_sql(conn, REFUSE_SQL, ", $8"))
                    .bind(execution_id.as_uuid())
                    .bind(target.binding_id.as_uuid())
                    .bind(attribution.sub_principal_id.as_uuid())
                    .bind(attribution.act_principal_id.as_uuid())
                    .bind(Json(&error))
                    .bind(max_attempts)
                    .bind(Json(pins))
                    .bind(observed_at)
                    .execute(&mut **conn.transaction())
                    .await?;
                if inserted.rows_affected() > 0 {
                    reserved.push(execution_id);
                }
            }
            let cancelled = self.fence_principals(conn, accepted).await?;
            let superseded_ids = superseded_rows
                .into_iter()
                .map(CancelledRow::decode)
                .collect::<Result<_, _>>()?;
            Ok(Admitted {
                outcome: (reserved, superseded_ids),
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
            let row: Option<(Uuid, Option<String>, bool)> =
                sqlx::query_as(conn.queue_sql(BASELINE_SQL))
                    .bind(execution.as_uuid())
                    .fetch_optional(&mut **conn.transaction())
                    .await?;
            Ok(match row {
                None => PullRequestBaseline::FirstReview,
                Some((_, _, false)) => PullRequestBaseline::PolicyChanged,
                Some((id, head, true)) => PullRequestBaseline::Previous {
                    execution_id: stored(ExecutionId::new(id))?,
                    head: head.ok_or_else(|| {
                        SqlxError::Decode("a completed PR review has no head pin".into())
                    })?,
                },
            })
        })
        .await
    }

    /// Admit reserved PR executions whose input records Scribe
    /// acknowledged: each still reserved becomes due at statement time.
    /// Returns the executions this call activated; one already activated,
    /// superseded or settled is left unchanged, so a replayed handoff admits
    /// nothing twice.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    pub async fn activate_pull_requests(
        &self,
        conn: &mut TenantConn<'_>,
        executions: &[ExecutionId],
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        timed("pull_request_activate", async {
            let ids: Vec<Uuid> = executions.iter().map(ExecutionId::as_uuid).collect();
            let rows: Vec<Uuid> = sqlx::query_scalar(conn.queue_sql(ACTIVATE_SQL))
                .bind(&ids)
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.into_iter()
                .map(|id| stored(ExecutionId::new(id)))
                .collect()
        })
        .await
    }

    /// Admit reserved PR executions as [`Self::activate_pull_requests`] does,
    /// on a queue that selects progress: each still reserved also selects
    /// its acknowledged input as revision zero.
    ///
    /// # Errors
    /// Returns the database error when the update fails.
    #[tracing::instrument(skip_all, fields(operation = "verification.pull_request.select", executions = inputs.len()))]
    pub async fn select_pull_request_inputs(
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
            let rows: Vec<Uuid> = sqlx::query_scalar(conn.queue_sql(REFUSE_RESERVED_SQL))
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

    /// Every tenant holding an execution of a PR generation that is not
    /// deactivated, for delivery recovery to visit.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored tenant key is malformed.
    // tenant-isolation: cross-tenant OperatorPool
    pub async fn tenants_with_pull_requests(
        &self,
        operator: &OperatorPool,
    ) -> Result<Vec<DataTenantId>, SqlxError> {
        timed("pull_request_tenants", async {
            let rows: Vec<Uuid> = sqlx::query_scalar(operator.queue_sql(PULL_REQUEST_TENANTS_SQL))
                .fetch_all(operator.pool())
                .await?;
            rows.into_iter()
                .map(|tenant| stored(DataTenantId::new(tenant)))
                .collect()
        })
        .await
    }

    /// Every execution of each of the tenant's PRs' newest generation that
    /// is not deactivated: the executions whose GitHub delivery may still
    /// be outstanding.
    ///
    /// # Errors
    /// Returns the database error when the read fails, or a decode error when
    /// a stored identity is malformed.
    pub async fn current_pull_request_executions(
        &self,
        conn: &mut TenantConn<'_>,
    ) -> Result<Vec<ExecutionId>, SqlxError> {
        timed("pull_request_current", async {
            let rows: Vec<Uuid> = sqlx::query_scalar(conn.queue_sql(CURRENT_EXECUTIONS_SQL))
                .fetch_all(&mut **conn.transaction())
                .await?;
            rows.into_iter()
                .map(|id| stored(ExecutionId::new(id)))
                .collect()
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
