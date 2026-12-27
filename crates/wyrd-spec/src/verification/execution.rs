//! Generic Verifier execution wire contracts.
//!
//! One request shape serves `POST /v1/tenants/{tenantKey}/verification/execute` (inline, `200`
//! with a [`VerificationResult`]) and `POST /v1/tenants/{tenantKey}/verification/enqueue` (`202`
//! with an [`EnqueueVerificationResponse`]). Files are declared by digest
//! through `POST /v1/tenants/{tenantKey}/verification/evidence` before either call, and
//! `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}` reports
//! [`VerificationExecutionState`]. Execution status stays separate from the
//! verdict: a failed requirement is a normal result, never a transport error.
//! Every result read returns the compact [`VerificationResult`];
//! `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/details` alone returns
//! the descriptive [`VerificationDetails`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use skald_spec::{MediaFormat, NamedResponseFormat, SkaldError, check_output_schema};

use super::{
    DriftReport, DriftWindow, GroupSnapshot, OperatorDispatchState, VerificationError,
    VerificationExecutionStatus, VerificationVerdict,
};
use crate::auth::PrincipalId;
use crate::auth::Sha256Hex;
use crate::card::agent::{Authored, Compiled, ExecutionRoute, PromptForm, ToolId};
use crate::card::verifier::{Check, CodeRuntime};
use crate::error::WyrdError;
use crate::ids::{ApprovalId, CardUid, EvidenceId, ExecutionId, GroupId, RepositoryId, SlotName};
use crate::origin::CommitSha;
use crate::reference::CardRef;
use crate::storage::ids::UploadId;
use crate::storage::upload::UploadPlan;
use crate::vala::ids::{RunId, TraceId};
use crate::verification::report::ReviewInspection;
use crate::verification::{PublicationName, TaskId};

/// `POST /v1/tenants/{tenantKey}/verification/execute` and `POST /v1/tenants/{tenantKey}/verification/enqueue`
/// request body: the exact Verifier and subject plus one declaration per
/// named input slot. Tenant and principal come from authentication, never
/// from the body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerificationRequest {
    /// Exact Verifier Card version to execute.
    pub verifier_card_uid: CardUid,
    /// Exact Card the judgment is about.
    pub card_uid: CardUid,
    /// The caller's application Run, when the execution belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// Caller-chosen group this execution belongs to, scoped to the tenant
    /// and authenticated owner Service. Grouped Verifier bindings discover
    /// executions sharing it; omitting it keeps the invocation ungrouped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<GroupId>,
    /// Input declarations keyed by the Verifier's slot names.
    #[serde(default)]
    pub inputs: BTreeMap<SlotName, InputDeclaration>,
    /// Whole execution-route replacements keyed by Agent block ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub execution_route_overrides: BTreeMap<TaskId, ExecutionRoute>,
    /// The invoking workload's deployment environment: an optional,
    /// non-empty correlation tag copied onto the accepted execution and its
    /// result. It never selects, filters, or changes the execution and is
    /// never permission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_environment: Option<String>,
}

/// What a caller supplies for one input slot. Execution results echo the
/// pinned declarations as the original evidence identities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputDeclaration {
    /// Bounded inline JSON for a `json` slot.
    Json {
        /// The supplied value.
        value: Value,
    },
    /// A file uploaded by digest through the evidence plan.
    File {
        /// SHA-256 of the file bytes.
        #[cfg_attr(feature = "server", schema(value_type = String))]
        sha256: Sha256Hex,
        /// File length in bytes.
        size_bytes: u64,
        /// Declared canonical format.
        #[cfg_attr(feature = "server", schema(value_type = String))]
        format: MediaFormat,
        /// Original filename, for display only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    /// A registered Artifact Card's file.
    Artifact {
        /// Exact Artifact Card reference.
        artifact: CardRef,
        /// File path inside the Artifact; required when it holds several.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// A recorded trace for a `trace` slot.
    Trace {
        /// The trace to judge.
        trace_id: TraceId,
    },
}

/// One file the caller intends to reference by digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct EvidenceFile {
    /// SHA-256 of the file bytes.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// File length in bytes.
    pub size_bytes: u64,
}

/// `POST /v1/tenants/{tenantKey}/verification/evidence` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct EvidencePlanRequest {
    /// Files the caller is about to declare.
    pub files: Vec<EvidenceFile>,
}

/// `POST /v1/tenants/{tenantKey}/verification/evidence` response: upload plans only for files
/// the server does not already hold as completed File uploads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct EvidencePlanResponse {
    /// One upload per missing file; completed files are omitted.
    pub uploads: Vec<EvidenceUpload>,
}

/// The connected provider repository a deferred publication is about.
///
/// The stable identity a Repository Card names, not a Card reference: the
/// provider web host and the provider's repository id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct EvidenceRepository {
    /// Provider web host, such as `github.com`.
    pub host: String,
    /// Stable provider id of the repository.
    pub repository_id: RepositoryId,
}

/// The source tags a deferred publication matches on: only the commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct EvidenceTags {
    /// The exact full 40-character commit the evidence was produced from.
    pub commit: CommitSha,
}

/// `POST /v1/tenants/{tenantKey}/verification/evidence/publish` request body.
///
/// Supplies `value` for every Verifier subscribed to the deferred `input`
/// of `repository` at `tags.commit`. A File must already be a completed
/// upload from `POST /v1/tenants/{tenantKey}/verification/evidence`. The server resolves the
/// `owner/name` slug among the tenant's connected repositories and answers
/// with the stable identity it matched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PublishEvidenceRequest {
    /// The connected repository the evidence is about, as `owner/name`.
    pub repository: String,
    /// The source the evidence was produced from.
    pub tags: EvidenceTags,
    /// The deferred input slot name the evidence supplies.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub input: SlotName,
    /// The evidence: inline JSON, a completed File, or an Artifact file.
    pub value: InputDeclaration,
}

/// Whether a publication was newly accepted or an earlier acceptance
/// replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    /// At least one subscriber accepted the evidence for the first time.
    Accepted,
    /// Every subscriber had already accepted this exact evidence.
    Replayed,
}

/// `POST /v1/tenants/{tenantKey}/verification/evidence/publish` response: the durable receipt.
///
/// Returned only once every matched subscriber's acceptance is durable; it
/// does not mean any execution ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PublishEvidenceResponse {
    /// The evidence identity; the same for the same source and content.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub evidence_id: EvidenceId,
    /// The connected repository the slug resolved to.
    pub repository: EvidenceRepository,
    /// The matched source tags.
    pub tags: EvidenceTags,
    /// The deferred input supplied.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub input: SlotName,
    /// Whether this call accepted the evidence or replayed an earlier
    /// acceptance.
    pub status: EvidenceStatus,
    /// How many subscribed Verifier versions hold the evidence.
    pub matched_subscriptions: u32,
    /// When the evidence was first accepted.
    pub recorded_at: DateTime<Utc>,
}

/// A person's decision on one pending approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Continue as approved.
    Approved,
    /// Continue as rejected; the Verifier decides what a rejection means.
    Rejected,
}

/// Where one approval occurrence stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    /// Waiting for a decision before the execution expires.
    Pending,
    /// Approved by `actor_id`.
    Approved,
    /// Rejected by `actor_id`.
    Rejected,
    /// The execution ended before anyone decided; no actor.
    Expired,
}

impl From<ApprovalDecision> for ApprovalStatus {
    /// The status an accepted `decision` gives its occurrence.
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::Approved => Self::Approved,
            ApprovalDecision::Rejected => Self::Rejected,
        }
    }
}

/// `POST /v1/tenants/{tenantKey}/verification/executions/{execution_id}/approvals/{approval_id}`
/// request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DecideApprovalRequest {
    /// `approved` or `rejected`.
    pub decision: ApprovalDecision,
    /// Why, recorded with the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The decision receipt of one approval occurrence, and an approval step's
/// output.
///
/// Returned only once the decision is durably accepted. `actor_id` and
/// `decided_at` are absent while pending and for an expired occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ApprovalReceipt {
    /// The occurrence decided.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub approval_id: ApprovalId,
    /// `approved` or `rejected` once decided.
    pub status: ApprovalStatus,
    /// The principal who decided.
    #[serde(default)]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub actor_id: Option<PrincipalId>,
    /// When the decision was accepted.
    #[serde(default)]
    pub decided_at: Option<DateTime<Utc>>,
    /// The decider's stated reason.
    #[serde(default)]
    pub reason: Option<String>,
}

/// One approval occurrence of an execution, as inspection reports it.
///
/// It expires with the execution itself; there is no per-approval deadline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ApprovalOccurrenceState {
    /// The identity a decision names.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub approval_id: ApprovalId,
    /// The approval step.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub step_id: TaskId,
    /// Zero-based fanout item, for a fanout step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<u32>,
    /// Zero-based repeat iteration, for a repeating step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u32>,
    /// What the approver is asked.
    pub message: String,
    /// Where the occurrence stands.
    pub status: ApprovalStatus,
    /// The principal who decided, once decided.
    #[serde(default)]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub actor_id: Option<PrincipalId>,
    /// When the decision was accepted, once decided.
    #[serde(default)]
    pub decided_at: Option<DateTime<Utc>>,
    /// The decider's stated reason.
    #[serde(default)]
    pub reason: Option<String>,
}

/// One declared step or whole-Verifier requirement held before dispatch
/// because deferred inputs it reads directly have not been consumed. An
/// attached requirement's inputs count for its step; a task only downstream
/// of a waiting one is not listed. No invocation exists for it yet.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct InputWait {
    /// The waiting step or whole-Verifier requirement.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub task_id: TaskId,
    /// The missing deferred inputs it reads; never empty.
    #[cfg_attr(feature = "server", schema(value_type = Vec<String>))]
    pub slots: BTreeSet<SlotName>,
}

/// How to upload one missing file through the shared storage lifecycle.
///
/// Transfer the bytes by `plan`, then finish with
/// `POST /v1/tenants/{tenantKey}/cards/upload/{upload_id}/complete`; multipart part URLs come
/// from `POST /v1/tenants/{tenantKey}/cards/upload/{upload_id}/part-url`. Completion succeeds
/// once the File's inventory record is acknowledged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct EvidenceUpload {
    /// Digest of the file this plan uploads.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub sha256: Sha256Hex,
    /// Upload session to transfer into and complete.
    pub upload_id: UploadId,
    /// The upload plan.
    pub plan: UploadPlan,
}

/// `202 Accepted` body of `POST /v1/tenants/{tenantKey}/verification/enqueue`. It confirms
/// durable admission; a replay under the same key names the original
/// execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct EnqueueVerificationResponse {
    /// Identity to poll.
    pub execution_id: ExecutionId,
}

/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}` response.
///
/// A conflicting idempotent replay settles as `errored` with the
/// idempotency-conflict code and never carries a result. `completed` may
/// briefly lack a visible result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "VerificationExecutionState")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct VerificationExecutionState<T = Map<String, Value>> {
    /// The execution.
    pub execution_id: ExecutionId,
    /// Selected result identifier when a result has been recorded and verified
    /// against Bifrost's retained selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// Trusted Verifier Card UID for this execution when authorized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_card_uid: Option<CardUid>,
    /// Lifecycle status, independent of the verdict.
    pub status: VerificationExecutionStatus,
    /// Terminal error of an `errored`, `cancelled`, or `timed_out` execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VerificationError>,
    /// The result once completed and visible.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(default)]
    #[cfg_attr(feature = "server", schema(value_type = Option<VerificationResult>))]
    pub result: Option<VerificationResult<T>>,
    /// Every Operator dispatch of a failed background binding execution or a
    /// changed group verdict, in identity order; empty otherwise. Delivery
    /// completes independently of the execution and never changes its verdict.
    #[serde(default)]
    pub dispatches: Vec<OperatorDispatchState>,
    /// Caller group the execution belongs to, or the group a group execution
    /// judges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<GroupId>,
    /// Binding owner of a background execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_card_uid: Option<CardUid>,
    /// The source snapshot a group execution judges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<GroupSnapshot>,
    /// The pull request source a `pull_request` binding execution was
    /// admitted for, frozen at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestActivation>,
    /// The deferred inputs a `waiting` execution is parked for; empty
    /// otherwise.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    #[cfg_attr(feature = "server", schema(value_type = Vec<String>))]
    pub waiting: BTreeSet<SlotName>,
    /// Every approval occurrence the execution reached, pending or
    /// decided, in step order; empty when it reached none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approvals: Vec<ApprovalOccurrenceState>,
    /// Every declared task an unfinished execution holds because a deferred
    /// input it reads has not been consumed, one per task in task order,
    /// reported while independent work still runs; empty otherwise. It never
    /// decides the status and never implies a verdict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_waits: Vec<InputWait>,
    /// How far GitHub delivery of a `pull_request` execution's current
    /// state got; absent for every other origin. Delivery never changes the
    /// verdict, and its failure never fails the execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_delivery: Option<GithubDelivery>,
}

/// The GitHub delivery of one `pull_request` execution's current state: its
/// one Check and its one `COMMENT` review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct GithubDelivery {
    /// The outcome recorded for the execution's current state.
    pub status: GithubDeliveryStatus,
    /// Why a `skipped` or `failed` delivery did not finish, or why a
    /// `delivered` Check shows no report; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<GithubDeliveryReason>,
    /// Report findings whose anchors the retained source does not hold.
    /// Each is listed in the Check summary instead of inline, never moved
    /// to another line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<AnchorProblem>,
}

/// One outcome of GitHub delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GithubDeliveryStatus {
    /// Nothing is recorded for the current state yet: delivery has not run
    /// or is still running. Waiting and unfinished executions stay here
    /// until their state is delivered.
    Pending,
    /// The Check, and the review when there is one, are on GitHub.
    Delivered,
    /// Not delivered because a newer source superseded the execution or
    /// the repository's access was removed; nothing is written again.
    Skipped,
    /// GitHub refused a write, or stayed unavailable through every retry.
    Failed,
}

/// Why GitHub delivery was skipped or failed, or why a delivered Check
/// shows no report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GithubDeliveryReason {
    /// A newer source of the pull request, or its close, superseded the
    /// execution.
    Superseded,
    /// The App lost access to the repository.
    AccessRemoved,
    /// GitHub refused a Check or review write; retrying cannot help.
    GithubRefused,
    /// GitHub stayed unavailable or rate limited through every retry.
    GithubUnavailable,
    /// More than one accepted output is a `code_review` report, so none is
    /// shown; the Check summary names them.
    ReportAmbiguous,
    /// The one `code_review` report is malformed or unsupported, so it is
    /// not shown; the Check summary names the problem.
    ReportInvalid,
}

/// A report finding anchor the retained source does not hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct AnchorProblem {
    /// The finding's report ID.
    pub finding: String,
    /// Why the anchor was refused.
    pub reason: AnchorProblemReason,
}

/// Why a finding anchor was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum AnchorProblemReason {
    /// The anchor names another commit than the reviewed one.
    AnchorCommitMismatch,
    /// The reviewed change holds no file at the anchor's path.
    AnchorPathUnknown,
    /// The file's source was not retained, so no line can be checked.
    AnchorSourceUnavailable,
    /// The anchor's lines lie beyond the file.
    AnchorOutOfRange,
}

impl AnchorProblemReason {
    /// The reason's wire code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnchorCommitMismatch => "anchor_commit_mismatch",
            Self::AnchorPathUnknown => "anchor_path_unknown",
            Self::AnchorSourceUnavailable => "anchor_source_unavailable",
            Self::AnchorOutOfRange => "anchor_out_of_range",
        }
    }
}

/// One side of a pull request as an admission pinned it: the branch name
/// then and the exact commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PullRequestRef {
    /// Branch name when the source was admitted.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Exact commit SHA the execution reviews.
    pub sha: String,
}

/// The pull request source one queued execution was admitted for: the
/// pins its extractor reads and deferred evidence matches.
///
/// A newer source of the same pull request supersedes the execution: an
/// unfinished one is cancelled with code `pull_request_superseded`. A close
/// or draft conversion cancels it with `pull_request_closed` or
/// `pull_request_draft`, and losing the repository through removal,
/// suspension or disconnect with `repository_access_lost`. Settled history
/// keeps these pins. The review generation the execution belongs to and
/// what admitted it are recorded on the execution's row of
/// `bifrost.github.pull_request_reviews`, not here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PullRequestActivation {
    /// Provider web host, such as `github.com`.
    pub host: String,
    /// Stable provider id of the base repository.
    pub repository_id: RepositoryId,
    /// Pull request number in the base repository.
    pub number: u64,
    /// Base branch and commit.
    pub base: PullRequestRef,
    /// Head branch and commit.
    pub head: PullRequestRef,
    /// Stable provider id of the head repository; differs from
    /// `repository_id` for a fork and is absent once the fork is deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_repository_id: Option<RepositoryId>,
}

/// The attributable decision of one Verifier execution.
///
/// The compact default every execution, status, and wait read returns: the
/// verdict and each requirement's judgment, without the check configuration,
/// provenance, steps, or evidence that [`VerificationDetails`] describes.
/// `T` is the type of each requirement's custom `data`: JSON objects on the
/// wire, or a caller's type after a typed SDK read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "VerificationResult")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct VerificationResult<T = Map<String, Value>> {
    /// Server-issued execution identity.
    pub execution_id: ExecutionId,
    /// The caller's application Run, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// The exact Verifier executed.
    pub verifier: CardRef,
    /// The exact subject judged.
    pub subject: CardRef,
    /// The deployment environment tag the execution was invoked with, or
    /// absent when the invocation carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_environment: Option<String>,
    /// Verdict and requirement judgments.
    #[cfg_attr(feature = "server", schema(value_type = VerificationOutcome))]
    pub outcome: VerificationOutcome<T>,
}

/// Overall verdict with its requirement judgments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "VerificationOutcome")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct VerificationOutcome<T = Map<String, Value>> {
    /// The `decide` rule applied to every applicable requirement.
    pub verdict: VerificationVerdict,
    /// Every requirement, step requirements included.
    #[cfg_attr(feature = "server", schema(value_type = Vec<RequirementResult>))]
    pub requirements: Vec<RequirementResult<T>>,
}

/// The judgment of one requirement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "RequirementResult")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct RequirementResult<T = Map<String, Value>> {
    /// Requirement ID.
    pub id: TaskId,
    /// Owning step of a step requirement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<TaskId>,
    /// Zero-based fanout item of the owning step's invocation this instance
    /// judged; absent without fanout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<u32>,
    /// Zero-based repeat iteration of the owning step's invocation this
    /// instance judged; absent without repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration_index: Option<u32>,
    /// The requirement statement.
    pub statement: String,
    /// The outcome.
    pub outcome: RequirementOutcome,
    /// Why the outcome holds.
    pub reason: String,
    /// The compared actual value, when capture permits it.
    #[serde(
        default,
        deserialize_with = "crate::vala::api::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub actual: Option<Value>,
    /// Validated original-evidence citations: the original slot and locator,
    /// never a promise that the input body is echoed or fetchable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
    /// Citations an Agent or code check supplied that were not accepted as
    /// evidence, each with its reason; absent when none was rejected or the
    /// result predates rejection recording, which never means a historical
    /// citation was revalidated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_citations: Vec<RejectedCitation>,
    /// Custom data an Agent or code check returned under its declared
    /// `verdict` format; absent when none was declared or the output was
    /// rejected.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        default,
        schema_with = "crate::schema::skipped_option::<Map<String, Value>>"
    )]
    #[cfg_attr(feature = "server", schema(value_type = Option<Object>))]
    pub data: Option<T>,
    /// Check-specific detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<RequirementDetail>,
}

/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/details` response: what
/// one execution ran and how it judged.
///
/// The same identity and judgments as its [`VerificationResult`], plus each
/// requirement's exact authored check and provenance, every step, and the
/// pinned evidence declarations. `T` is the custom-data type, as in
/// [`VerificationResult`]. `F` is the inline Agent Prompt form: a read
/// keeps the [`Authored`] form and never compiles, renders, or executes a
/// Prompt; an engine records the [`Compiled`] form it ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(bound(
    serialize = "T: Serialize",
    deserialize = "T: serde::de::DeserializeOwned"
))]
#[schemars(rename = "VerificationDetails", bound = "T: JsonSchema, F: PromptForm")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct VerificationDetails<T = Map<String, Value>, F: PromptForm = Authored> {
    /// Server-issued execution identity.
    pub execution_id: ExecutionId,
    /// The caller's application Run, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    /// The exact Verifier executed.
    pub verifier: CardRef,
    /// The exact subject judged.
    pub subject: CardRef,
    /// The deployment environment tag the execution was invoked with, or
    /// absent when the invocation carried none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_environment: Option<String>,
    /// Verdict, requirement and step breakdown, and evidence.
    #[cfg_attr(feature = "server", schema(value_type = OutcomeDetails))]
    pub outcome: OutcomeDetails<T, F>,
    /// The server's inspection of the code review report `outcome.steps`
    /// hold: which output, if any, is the report and where retained source
    /// holds each finding anchor. Absent from a server that does not
    /// inspect reports; a client never infers the report itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewInspection>,
}

/// Overall verdict with its full requirement and step breakdown and the
/// pinned evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(bound(
    serialize = "T: Serialize",
    deserialize = "T: serde::de::DeserializeOwned"
))]
#[schemars(rename = "OutcomeDetails", bound = "T: JsonSchema, F: PromptForm")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct OutcomeDetails<T = Map<String, Value>, F: PromptForm = Authored> {
    /// The `decide` rule applied to every applicable requirement.
    pub verdict: VerificationVerdict,
    /// Every requirement, step requirements included.
    #[cfg_attr(feature = "server", schema(value_type = Vec<RequirementDetails>))]
    pub requirements: Vec<RequirementDetails<T, F>>,
    /// Every step in plan order.
    pub steps: Vec<StepResult>,
    /// The pinned original evidence, by slot.
    pub evidence: BTreeMap<SlotName, InputDeclaration>,
}

/// The judgment of one requirement with the exact check that produced it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(bound(
    serialize = "T: Serialize",
    deserialize = "T: serde::de::DeserializeOwned"
))]
#[schemars(rename = "RequirementDetails", bound = "T: JsonSchema, F: PromptForm")]
#[cfg_attr(feature = "server", schema(bound = ""))]
pub struct RequirementDetails<T = Map<String, Value>, F: PromptForm = Authored> {
    /// The judgment, exactly as the compact result carries it.
    #[serde(flatten)]
    #[cfg_attr(feature = "server", schema(value_type = RequirementResult))]
    pub result: RequirementResult<T>,
    /// The exact check configuration that ran.
    #[schemars(with = "Check")]
    #[cfg_attr(feature = "server", schema(value_type = Check))]
    pub check: Check<F>,
    /// What executed the check, for Agent, code, and drift checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CallProvenance>,
    /// Tools an Agent check called, direct and nested, in start order;
    /// empty for every other check and for historical results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRecord>,
}

/// The full outcome an engine produces and records: details holding each
/// check in the compiled form it ran.
pub type ExecutedOutcome = OutcomeDetails<Map<String, Value>, Compiled>;

/// One requirement of an [`ExecutedOutcome`].
pub type ExecutedRequirement = RequirementDetails<Map<String, Value>, Compiled>;

/// One requirement's outcome. Only `not_applicable` leaves the `decide`
/// denominator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum RequirementOutcome {
    /// The requirement held.
    Passed,
    /// The requirement was violated.
    Failed,
    /// No judgment could be made; never a pass.
    Inconclusive,
    /// The requirement did not apply because its step was intentionally
    /// skipped.
    NotApplicable,
}

/// Check-specific requirement detail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum RequirementDetail {
    /// Full per-feature statistics of a drift check.
    Drift(DriftReport),
}

/// What executed one Agent, code, extract, or drift block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CallProvenance {
    /// An Agent call.
    Agent {
        /// Exact Agent Card; absent when declared inline in the Verifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<CardRef>,
        /// Exact Prompt Card; absent when declared inline.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<CardRef>,
        /// The effective route after overrides.
        route: ExecutionRoute,
    },
    /// A sandboxed code call.
    Code {
        /// SHA-256 of the executed source.
        #[cfg_attr(feature = "server", schema(value_type = String))]
        sha256: Sha256Hex,
        /// The runtime.
        runtime: CodeRuntime,
    },
    /// An extraction.
    Extract {
        /// Extractor version that produced the output.
        version: String,
    },
    /// A drift check.
    Drift {
        /// The scored sample window, for scheduled evidence.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<DriftWindow>,
    },
}

/// The execution record of one step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct StepResult {
    /// Step ID.
    pub id: TaskId,
    /// Final status, as `steps.<id>.status` reads it.
    pub status: StepStatus,
    /// The action output, when capture permits it. A captured `null` is
    /// present as `null`; an absent field means no output was captured.
    #[serde(
        default,
        deserialize_with = "crate::vala::api::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<Value>,
    /// Attempts made, retries included; zero when skipped.
    pub attempts: u32,
    /// Wall-clock duration across attempts.
    pub duration_ms: u64,
    /// Why the step failed or was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What executed the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CallProvenance>,
    /// Tools an Agent action called, in call order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCallRecord>,
}

/// Final status of one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// The action produced output.
    Succeeded,
    /// The action failed or timed out after its retries.
    Failed,
    /// The step did not run: its `when` was false or a dependency did not
    /// succeed.
    Skipped,
}

/// The committed settlement of one queued block invocation attempt.
///
/// A queued execution checkpoints each action and requirement it runs as
/// soon as the block settles, before the block's dependents run, so a
/// reclaimed execution restores the settlement instead of running the block
/// again. Skipped steps and requirements settled by a missing value perform
/// no IO and are never checkpointed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InvocationSettlement {
    /// A step action succeeded or failed after its attempts.
    Action {
        /// The reported step result, its output uncaptured.
        result: Box<StepResult>,
        /// Original slots the action read.
        sources: BTreeSet<SlotName>,
    },
    /// A requirement's check was judged.
    Requirement {
        /// The reported requirement with the exact check that judged it.
        result: Box<ExecutedRequirement>,
    },
}

/// The content kind one execution publication retains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PublicationKind {
    /// One regular file.
    File,
    /// One directory tree.
    Directory,
    /// One bounded JSON value, `null` included.
    Json,
}

/// The producer invocation attempt that accepted a publication.
///
/// This is the host-assigned logical invocation identity: the step, its
/// zero-based fanout item and repeat iteration when those constructs exist,
/// and its one-based attempt. Authors never supply it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct Producer {
    /// The producing step.
    pub step_id: TaskId,
    /// Zero-based fanout item; `None` without fanout.
    pub item_index: Option<u32>,
    /// Zero-based repeat iteration; `None` without repeat.
    pub iteration_index: Option<u32>,
    /// One-based attempt.
    pub attempt: u32,
}

impl Producer {
    /// The one-based `attempt` of `step`, which neither fans out nor
    /// repeats.
    #[must_use]
    pub fn plain(step: &TaskId, attempt: u32) -> Self {
        Self {
            step_id: step.clone(),
            item_index: None,
            iteration_index: None,
            attempt,
        }
    }
}

/// One regular file a file or directory publication retains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PublicationFile {
    /// Path relative to the publication root; a file publication's one entry
    /// is its basename.
    pub path: String,
    /// SHA-256 of the file's bytes, the verification File that holds them.
    pub sha256: Sha256Hex,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// The immutable manifest of a file or directory publication.
///
/// Every byte it names was completed as a verification File before the
/// manifest committed, so a manifest never names partial content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PublicationManifest {
    /// Every regular file, sorted by path.
    pub files: Vec<PublicationFile>,
    /// Every directory below a directory publication's root, empty ones
    /// included, sorted; empty for a file.
    pub directories: Vec<String>,
}

/// The content one publication retains: a manifest of completed Files for
/// a file or directory, or a bounded JSON value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PublicationContent {
    /// One regular file; its manifest holds exactly one entry.
    File {
        /// The retained file.
        manifest: PublicationManifest,
    },
    /// One directory tree.
    Directory {
        /// The retained tree.
        manifest: PublicationManifest,
    },
    /// One JSON value, `null` included.
    Json {
        /// The retained value.
        value: Value,
    },
}

impl PublicationContent {
    /// The kind of content retained.
    #[must_use]
    pub const fn kind(&self) -> PublicationKind {
        match self {
            Self::File { .. } => PublicationKind::File,
            Self::Directory { .. } => PublicationKind::Directory,
            Self::Json { .. } => PublicationKind::Json,
        }
    }
}

/// One accepted, immutable execution publication.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct Publication {
    /// The logical name, unique within its producer attempt.
    pub name: PublicationName,
    /// The invocation attempt that accepted it.
    pub producer: Producer,
    /// The retained content.
    #[serde(flatten)]
    pub content: PublicationContent,
}

/// The `manifest.json` of a mounted `steps.<id>.publications` collection.
///
/// It reports the producer step's terminal status, every invocation attempt
/// with its status, and every admitted publication with the path its content
/// is mounted at beneath the collection root, so a consumer reads failed or
/// skipped producers honestly instead of inferring them from absent files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PublicationCollection {
    /// The producer step's terminal status.
    pub status: StepStatus,
    /// Why the step failed or was skipped; `null` when it succeeded.
    pub reason: Option<String>,
    /// The step's speculative disposition.
    pub speculation: Speculation,
    /// Every invocation attempt, ordered by item, iteration, then attempt;
    /// empty when the step never ran.
    pub invocations: Vec<ProducerInvocation>,
    /// Every admitted publication, grouped like `invocations` and in
    /// acceptance order within an attempt.
    pub entries: Vec<CollectionEntry>,
}

/// A step's speculative disposition, as a collection manifest reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Speculation {
    /// The step is not speculative.
    None,
    /// The step ran before its condition resolved; its contribution is
    /// withheld until the condition settles.
    Pending,
    /// The condition held; the contribution is admitted.
    Admitted,
    /// The condition was false; unfinished work was cancelled and the
    /// contribution is excluded from ordinary consumers.
    Discarded,
    /// The condition could not be evaluated; nothing is admitted.
    Blocked,
}

impl Speculation {
    /// Whether ordinary consumers may read the step's contribution.
    #[must_use]
    pub const fn admits(self) -> bool {
        matches!(self, Self::None | Self::Admitted)
    }
}

/// One invocation attempt of a collection's producer step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ProducerInvocation {
    /// Zero-based fanout item; `null` without fanout.
    pub item_index: Option<u32>,
    /// Zero-based repeat iteration; `null` without repeat.
    pub iteration_index: Option<u32>,
    /// One-based attempt.
    pub attempt: u32,
    /// How the attempt ended: a retried attempt failed.
    pub status: StepStatus,
    /// Why the attempt failed; `null` when it succeeded.
    pub reason: Option<String>,
}

/// One admitted publication of a mounted collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CollectionEntry {
    /// The logical name.
    pub name: PublicationName,
    /// Whether it mounts as a file, a directory, or a JSON file.
    pub kind: PublicationKind,
    /// The mounted file, JSON file, or directory root, relative to the
    /// collection root and always beneath `content/`. Its segments are
    /// opaque: read them here rather than constructing them.
    pub path: String,
    /// Zero-based fanout item of the producer; `null` without fanout.
    pub item_index: Option<u32>,
    /// Zero-based repeat iteration of the producer; `null` without repeat.
    pub iteration_index: Option<u32>,
    /// One-based producer attempt.
    pub attempt: u32,
}

/// Page size an execution listing uses when `limit` is omitted.
pub const EXECUTION_PAGE_DEFAULT: u32 = 50;

/// Most entries one execution listing page returns.
pub const EXECUTION_PAGE_MAX: u32 = 200;

/// Query of the paginated execution listings,
/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/invocations` and
/// `/publications`.
///
/// The first page fixes the listing's cut: every page of one listing,
/// followed through `next_cursor`, reads exactly the entries committed
/// before the first page was read, in commit order, with no gap or
/// duplicate. Entries committed later appear when a new listing is started.
/// A cursor binds its tenant, execution, and listing and confers no
/// authority, which every page re-checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct ExecutionPageQuery {
    /// Page size, 1–200; 50 when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<u32>,
    /// Opaque continuation from the previous page's `next_cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 2048))]
    pub cursor: Option<String>,
}

/// How one invocation attempt stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum InvocationProgress {
    /// Dispatched and not settled: still running, or abandoned when its
    /// execution is terminal.
    Started,
    /// A step action settled.
    Action {
        /// How the action ended.
        status: StepStatus,
    },
    /// A requirement was judged.
    Requirement {
        /// The judgment.
        outcome: RequirementOutcome,
    },
}

/// One checkpointed invocation attempt of a queued execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionInvocation {
    /// The step or requirement, item, iteration, and attempt.
    pub producer: Producer,
    /// Whether the attempt is running or how it settled.
    #[serde(flatten)]
    pub progress: InvocationProgress,
    /// Why a settled attempt failed, was skipped, or was judged as it was;
    /// `null` otherwise.
    pub reason: Option<String>,
    /// The attempt's speculative disposition.
    pub speculation: Speculation,
}

/// How far one execution's history has been projected into
/// `bifrost.verification.execution_events`.
///
/// Projection lag delays history only: invocation progress and publications
/// read from the execution's records whatever this reports.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct HistoryProjection {
    /// Events Scribe acknowledged.
    pub acknowledged: u64,
    /// Events not yet submitted.
    pub pending: u64,
    /// Events submitted without an acknowledgement, to be resubmitted under
    /// the same batch identity.
    pub failed: u64,
}

/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/invocations` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct InvocationPage {
    /// The execution.
    pub execution_id: ExecutionId,
    /// Its current lifecycle status.
    pub status: VerificationExecutionStatus,
    /// The page's invocation attempts, in commit order.
    pub items: Vec<ExecutionInvocation>,
    /// Continuation of this listing; `null` on its last page.
    pub next_cursor: Option<String>,
    /// The execution's history projection position.
    pub history: HistoryProjection,
}

/// One accepted publication as a listing names it, without its content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PublicationSummary {
    /// The logical name, unique within its producer attempt.
    pub name: PublicationName,
    /// The content kind retained.
    pub kind: PublicationKind,
    /// The invocation attempt that accepted it.
    pub producer: Producer,
    /// Its producer's speculative disposition.
    pub speculation: Speculation,
}

/// `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PublicationPage {
    /// The execution.
    pub execution_id: ExecutionId,
    /// The page's publications, in acceptance order.
    pub items: Vec<PublicationSummary>,
    /// Continuation of this listing; `null` on its last page.
    pub next_cursor: Option<String>,
}

/// Producer selection of one publication read or download, the query of
/// `GET` and `POST /v1/tenants/{tenantKey}/verification/executions/{execution_id}/publications/{step_id}/{name}[/download]`.
///
/// It names the exact producer attempt a listing reports, never the latest
/// attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::IntoParams, utoipa::ToSchema))]
#[cfg_attr(feature = "server", into_params(parameter_in = Query))]
#[serde(deny_unknown_fields)]
pub struct PublicationSelector {
    /// One-based producer attempt.
    #[schemars(range(min = 1))]
    pub attempt: u32,
    /// Zero-based fanout item; omitted without fanout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<u32>,
    /// Zero-based repeat iteration; omitted without repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration_index: Option<u32>,
    /// For a directory download, the regular file's path relative to the
    /// publication root, as its manifest lists it; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// `POST /v1/tenants/{tenantKey}/verification/executions/{execution_id}/cancel` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CancelExecutionResponse {
    /// The execution.
    pub execution_id: ExecutionId,
    /// Its status after the cancellation fence: `cancelled` for work that
    /// was unfinished, otherwise the terminal status it already had.
    pub status: VerificationExecutionStatus,
}

/// One tool call an Agent step or check made, directly or from its Python.
///
/// Records what its recipient received, never the raw tool output: the
/// digest and size describe the bounded output actually delivered. A call
/// that delivered no output, such as one that failed or was cancelled, has
/// no digest and zero returned bytes rather than a digest of nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ToolCallRecord {
    /// The tool called: a built-in, or an external tool by its exact `Mcp`
    /// Card UID and upstream name.
    pub tool: ToolId,
    /// The pinned `Mcp` Card an external tool was called through, with its
    /// exact version and UID; absent for a built-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_card: Option<CardRef>,
    /// Call arguments.
    pub arguments: Value,
    /// Where the output went, or would have gone: the model for a direct
    /// call, Python for a call `code.run` made. Absent on historical
    /// records, which were all direct.
    #[serde(default)]
    pub recipient: ToolRecipient,
    /// SHA-256 of the bounded output delivered to the recipient; absent
    /// when the call delivered none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub output_sha256: Option<Sha256Hex>,
    /// Bytes of output delivered to the recipient; zero when it delivered
    /// none.
    pub returned_bytes: u64,
    /// Error the tool returned, when it failed or was cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Who receives a tool call's output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ToolRecipient {
    /// The model requested the call and receives its output.
    #[default]
    Model,
    /// Python inside `code.run` awaited the call and receives its output;
    /// the model sees only what that program returns.
    Code,
}

/// Most bytes of compact UTF-8 JSON one Verdict's custom `data` may take.
pub const MAX_VERDICT_DATA_BYTES: usize = 65_536;

/// Most nested containers one Verdict's custom `data` may hold; the root
/// object counts as one.
pub const MAX_VERDICT_DATA_DEPTH: usize = 16;

/// The name of the generated Verdict response format.
pub const VERDICT_FORMAT: &str = "verdict";

/// The `$id` that makes a declared `data` schema its own resource inside the
/// Verdict envelope, relative to the envelope's base: the data's `#` then
/// names the data schema, not the envelope.
const DATA_RESOURCE: &str = "verdict-data";

/// The closed schema every Agent and code check returns.
///
/// `data` is present exactly when the check declares a custom-data schema
/// through the `verdict` response format; the server validates the whole
/// response against that declaration before decoding it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    /// The judgment.
    pub outcome: VerificationVerdict,
    /// Why it holds.
    pub reason: String,
    /// Original-evidence references supporting it, possibly none. Each is
    /// validated on its own: a reference the check cannot reach or locate
    /// is rejected without changing the judgment, unless the check sets
    /// `citations_required` and no reference is accepted.
    pub citations: Vec<Citation>,
    /// Custom data the check's declared format requires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "crate::schema::skipped_option::<Map<String, Value>>")]
    pub data: Option<Map<String, Value>>,
}

impl VerificationExecutionState {
    /// This state with its result's custom data decoded as `T`; a state
    /// without a result converts unchanged.
    ///
    /// # Errors
    /// Returns the [`VerificationResult::decode_data`] error.
    pub fn decode_data<T: DeserializeOwned>(
        self,
    ) -> Result<VerificationExecutionState<T>, WyrdError> {
        let Self {
            execution_id,
            result_id,
            verifier_card_uid,
            status,
            error,
            result,
            dispatches,
            group_id,
            owner_card_uid,
            group,
            pull_request,
            waiting,
            approvals,
            input_waits,
            github_delivery,
        } = self;
        Ok(VerificationExecutionState {
            execution_id,
            result_id,
            verifier_card_uid,
            status,
            error,
            result: result.map(VerificationResult::decode_data).transpose()?,
            dispatches,
            group_id,
            owner_card_uid,
            group,
            pull_request,
            waiting,
            approvals,
            input_waits,
            github_delivery,
        })
    }
}

/// Verdict predicates, read from [`VerificationOutcome::verdict`]: exactly
/// one of them holds for any result, and none can fail.
impl<T> VerificationResult<T> {
    /// Whether the verdict is `passed`: the only verdict that releases what
    /// was verified. Same as comparing [`VerificationOutcome::verdict`].
    #[must_use]
    pub const fn is_passed(&self) -> bool {
        matches!(self.outcome.verdict, VerificationVerdict::Passed)
    }

    /// Whether the verdict is `failed`: an expectation was violated.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self.outcome.verdict, VerificationVerdict::Failed)
    }

    /// Whether the verdict is `inconclusive`: no judgment could be made,
    /// which is never a pass.
    #[must_use]
    pub const fn is_inconclusive(&self) -> bool {
        matches!(self.outcome.verdict, VerificationVerdict::Inconclusive)
    }
}

impl VerificationResult {
    /// This result with every present requirement `data` decoded as `T`.
    ///
    /// The SDKs' typed reads use it after the ordinary read: absent data
    /// stays absent, failed requirements decode too, and the stored result is
    /// never changed or re-executed. One mismatch fails the whole
    /// conversion, so no partially typed result is returned.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_422_VERIFICATION_DATA_INVALID` naming the first
    /// requirement whose data does not decode, with the empty `path` of the
    /// data root and never the data itself: a decoder cannot tell a declared
    /// field name from a returned dictionary key, so no deeper path is safe.
    pub fn decode_data<T: DeserializeOwned>(self) -> Result<VerificationResult<T>, WyrdError> {
        let Self {
            execution_id,
            run_id,
            verifier,
            subject,
            deployment_environment,
            outcome,
        } = self;
        Ok(VerificationResult {
            execution_id,
            run_id,
            verifier,
            subject,
            deployment_environment,
            outcome: VerificationOutcome {
                verdict: outcome.verdict,
                requirements: outcome
                    .requirements
                    .into_iter()
                    .map(RequirementResult::decode_data)
                    .collect::<Result<_, _>>()?,
            },
        })
    }
}

impl VerificationDetails {
    /// These details with every present requirement `data` decoded as `T`,
    /// with the [`VerificationResult::decode_data`] semantics.
    ///
    /// # Errors
    /// Returns the [`VerificationResult::decode_data`] error.
    pub fn decode_data<T: DeserializeOwned>(self) -> Result<VerificationDetails<T>, WyrdError> {
        let Self {
            execution_id,
            run_id,
            verifier,
            subject,
            deployment_environment,
            outcome,
            review,
        } = self;
        Ok(VerificationDetails {
            execution_id,
            run_id,
            verifier,
            subject,
            deployment_environment,
            review,
            outcome: OutcomeDetails {
                verdict: outcome.verdict,
                requirements: outcome
                    .requirements
                    .into_iter()
                    .map(|requirement| {
                        Ok(RequirementDetails {
                            result: requirement.result.decode_data()?,
                            check: requirement.check,
                            provenance: requirement.provenance,
                            tool_calls: requirement.tool_calls,
                        })
                    })
                    .collect::<Result<_, WyrdError>>()?,
                steps: outcome.steps,
                evidence: outcome.evidence,
            },
        })
    }
}

impl<T, F: PromptForm> OutcomeDetails<T, F> {
    /// The compact decision of this outcome: its verdict and each
    /// requirement's judgment, without checks, provenance, steps, or
    /// evidence.
    #[must_use]
    pub fn compact(self) -> VerificationOutcome<T> {
        VerificationOutcome {
            verdict: self.verdict,
            requirements: self
                .requirements
                .into_iter()
                .map(|requirement| requirement.result)
                .collect(),
        }
    }
}

impl<T, F: PromptForm> VerificationDetails<T, F> {
    /// The compact [`VerificationResult`] of these details: the same
    /// identity and judgments.
    #[must_use]
    pub fn compact(self) -> VerificationResult<T> {
        VerificationResult {
            execution_id: self.execution_id,
            run_id: self.run_id,
            verifier: self.verifier,
            subject: self.subject,
            deployment_environment: self.deployment_environment,
            outcome: self.outcome.compact(),
        }
    }
}

impl RequirementResult {
    /// This requirement with its present `data` decoded as `T`.
    ///
    /// # Errors
    /// Returns `WYRD_SDK_422_VERIFICATION_DATA_INVALID` with the requirement
    /// ID and the data root's empty path, never the data.
    fn decode_data<T: DeserializeOwned>(self) -> Result<RequirementResult<T>, WyrdError> {
        let data = match self.data {
            None => None,
            Some(data) => Some(serde_json::from_value(Value::Object(data)).map_err(|_| {
                WyrdError::SdkVerificationDataInvalid {
                    message: format!(
                        "requirement `{}` data does not match the requested type",
                        self.id.as_str()
                    ),
                    details: serde_json::json!({"requirement": self.id, "path": ""}),
                }
            })?),
        };
        Ok(RequirementResult {
            id: self.id,
            step: self.step,
            item_index: self.item_index,
            iteration_index: self.iteration_index,
            statement: self.statement,
            outcome: self.outcome,
            reason: self.reason,
            actual: self.actual,
            citations: self.citations,
            rejected_citations: self.rejected_citations,
            data,
            detail: self.detail,
        })
    }
}

/// The generated closed Verdict schema without `data`, the plain `verdict`
/// format every expanded one extends. Generated once: it depends only on the
/// Verdict type, and every compiled Prompt and decoded inline Agent check
/// resolves it.
///
/// A citation's `locator` is required but nullable, the form strict
/// structured-output providers accept for an optional member; `null`
/// decodes as the absent whole-source locator.
///
/// # Panics
///
/// Panics on first use if the generated schema is not an object declaring
/// `properties` and a `Citation` definition, invariants of the derived
/// schema.
static PLAIN_VERDICT: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    let Ok(mut generated) = serde_json::to_value(crate::schema::schema_for::<Verdict>()) else {
        unreachable!("a generated root schema serializes to a JSON object");
    };
    portable(&mut generated);
    let Value::Object(mut schema) = generated else {
        unreachable!("a generated root schema serializes to a JSON object");
    };
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|name| name != "data");
    }
    schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
        .expect("the generated Verdict schema declares properties")
        .remove("data");
    schema
        .get_mut("$defs")
        .and_then(|defs| defs.get_mut("Citation"))
        .and_then(|citation| citation.get_mut("required"))
        .and_then(Value::as_array_mut)
        .expect("the generated Citation definition requires its slot")
        .extend([Value::from("locator"), Value::from("quote")]);
    schema
});

impl Verdict {
    /// Resolves a `verdict` response format to the schema its responses
    /// must satisfy.
    ///
    /// The plain form is the generated closed Verdict without `data`; an
    /// expanded `data` schema becomes the required `data` member, embedded
    /// as its own JSON Schema 2020-12 resource under a private `$id` so its
    /// local `$ref`s resolve exactly as they do standalone. Data schemas are
    /// 2020-12 only and carry no root `$id`: an older draft or an authored
    /// identity could leave those references bound to the envelope. This is
    /// the resolver Prompt compilation and code-check validation share.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] at `response_format` for a name
    /// other than `verdict`; at `response_format.data.$schema` for a data
    /// schema declaring a draft other than 2020-12; at
    /// `response_format.data.$id` for one with a root `$id`; and at
    /// `response_format.data...` for one that is not a valid object JSON
    /// Schema.
    ///
    /// # Panics
    ///
    /// Panics if the generated Verdict schema has no `properties` object, an
    /// invariant of the derived schema.
    pub fn response_format(format: &NamedResponseFormat) -> Result<Map<String, Value>, SkaldError> {
        let invalid = |field: &str, message: &str| SkaldError::PromptInvalid {
            field: field.to_owned(),
            message: message.to_owned(),
        };
        if format.name() != VERDICT_FORMAT {
            return Err(invalid(
                "response_format",
                &format!(
                    "unknown response format `{}`; the named format is `verdict`",
                    format.name()
                ),
            ));
        }
        let mut schema = PLAIN_VERDICT.clone();
        let Some(data) = format.data() else {
            return Ok(schema);
        };
        if let Some(dialect) = data.get("$schema")
            && !matches!(
                dialect.as_str(),
                Some(
                    "https://json-schema.org/draft/2020-12/schema"
                        | "https://json-schema.org/draft/2020-12/schema#"
                )
            )
        {
            return Err(invalid(
                "response_format.data.$schema",
                "a Verdict data schema is JSON Schema 2020-12; omit `$schema` or declare https://json-schema.org/draft/2020-12/schema",
            ));
        }
        if data.contains_key("$id") {
            return Err(invalid(
                "response_format.data.$id",
                "a Verdict data schema is embedded as its own resource; remove the root `$id`",
            ));
        }
        check_output_schema(&Value::Object(data.clone()), "response_format.data", true)?;
        let mut data = data.clone();
        data.insert("$id".to_owned(), Value::from(DATA_RESOURCE));
        schema["properties"]["data"] = Value::Object(data);
        schema
            .get_mut("required")
            .and_then(Value::as_array_mut)
            .expect("the generated Verdict schema requires fields")
            .push(Value::from("data"));
        Ok(schema)
    }

    /// Narrows a resolved Verdict schema's citation slots to `slots`, the
    /// bare slot names one check invocation can reach.
    ///
    /// Hosts apply it to a per-call copy before the model runs, so the
    /// provider request and local validation admit the same slots and a
    /// wrong slot is repaired rather than judged. An empty set, or a schema
    /// without the generated `SlotName` definition, is left unchanged;
    /// final evidence validation still decides every citation.
    pub fn restrict_slots(schema: &mut Value, slots: &BTreeSet<SlotName>) {
        if slots.is_empty() {
            return;
        }
        if let Some(slot) = schema.pointer_mut("/$defs/SlotName") {
            *slot = serde_json::json!({
                "type": "string",
                "enum": slots.iter().map(SlotName::as_str).collect::<Vec<_>>(),
            });
        }
    }

    /// Makes a resolved Verdict schema cite tool-read evidence by
    /// server-issued reference: a citation is the closed
    /// `{"reference": string, "quote": string | null}` an evidence tool
    /// returned beside a passage, never a model-written locator into a
    /// workspace file. With non-empty `slots`, the original sources bound
    /// into the check's own prompt, a citation may instead be the declared
    /// slot-and-locator form naming one of them.
    ///
    /// Hosts apply it to the per-call copy a workspace check with evidence
    /// tools sends, then resolve each reference to its canonical
    /// [`Citation`] before the Verdict decodes. Custom `data` is unchanged.
    /// A schema without the generated `Citation` definition is left as is.
    pub fn cite_by_reference(schema: &mut Value, slots: &BTreeSet<SlotName>) {
        if let Some(citation) = schema.pointer_mut("/$defs/Citation") {
            let reference = serde_json::json!({
                "type": "object",
                "properties": {
                    "reference": {"type": "string"},
                    "quote": {"type": ["string", "null"]},
                },
                "required": ["reference", "quote"],
                "additionalProperties": false,
            });
            let direct = citation.take();
            *citation = if slots.is_empty() {
                reference
            } else {
                serde_json::json!({"anyOf": [reference, direct]})
            };
        }
        Self::restrict_slots(schema, slots);
        if let Some(citations) = schema.pointer_mut("/properties/citations")
            && let Some(citations) = citations.as_object_mut()
        {
            citations.insert(
                "description".to_owned(),
                Value::from(
                    "Evidence supporting the judgment, possibly none: each the `reference` \
                     fs.search or fs.read returned with a passage in its evidence view, or a \
                     `slot` of your own prompt inputs. `quote` highlights text copied exactly \
                     from the cited passage, where it occurs once.",
                ),
            );
        }
    }

    /// Spells each canonical whole-source citation of a raw Verdict
    /// `response`, one omitting `locator`, as the `"locator": null` the
    /// generated schema requires, so a code check may return either form.
    /// Anything that is not a citation object is left for validation to
    /// judge.
    pub fn spell_whole_source(response: &mut Value) {
        let Some(citations) = response.get_mut("citations").and_then(Value::as_array_mut) else {
            return;
        };
        for citation in citations.iter_mut().filter_map(Value::as_object_mut) {
            citation.entry("locator").or_insert(Value::Null);
            citation.entry("quote").or_insert(Value::Null);
        }
    }

    /// Refuses custom `data` beyond the fixed size and depth bounds.
    ///
    /// Size is the compact UTF-8 JSON encoding of `data` alone, with only
    /// the escapes JSON requires; depth counts every object and array, the
    /// root included. The message names the violated limit, never the data.
    ///
    /// # Errors
    ///
    /// Returns the violated bound as a message when `data` exceeds
    /// [`MAX_VERDICT_DATA_BYTES`] or [`MAX_VERDICT_DATA_DEPTH`].
    pub fn check_data_bounds(&self) -> Result<(), String> {
        /// Containers in the deepest path through `value`.
        fn depth(value: &Value) -> usize {
            match value {
                Value::Object(map) => 1 + map.values().map(depth).max().unwrap_or(0),
                Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
                _ => 0,
            }
        }
        let Some(data) = &self.data else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(data).map_or(usize::MAX, |encoded| encoded.len());
        if bytes > MAX_VERDICT_DATA_BYTES {
            return Err(format!(
                "verdict data is {bytes} bytes; the limit is {MAX_VERDICT_DATA_BYTES} bytes of compact JSON"
            ));
        }
        let nested = 1 + data.values().map(depth).max().unwrap_or(0);
        if nested > MAX_VERDICT_DATA_DEPTH {
            return Err(format!(
                "verdict data nests {nested} containers; the limit is {MAX_VERDICT_DATA_DEPTH}"
            ));
        }
        Ok(())
    }
}

/// Projects a generated schema onto the subset OpenAI strict mode,
/// Anthropic, and Gemini all accept, without changing what it admits beyond
/// numeric ranges.
///
/// `oneOf` becomes `anyOf`, which is equivalent for the disjoint closed
/// alternatives the generator emits, and an alternation of `const` values
/// becomes one `enum`. Siblings of `$ref`, `format`, and `minimum` are
/// dropped; typed decoding still enforces the numeric ranges they stated.
/// Keys of `properties` and `$defs` are names, never keywords. It runs on
/// the generated envelope only, before any authored `data` schema is
/// embedded.
pub(crate) fn portable(schema: &mut Value) {
    let Value::Object(node) = schema else {
        return;
    };
    if node.contains_key("$ref") {
        node.retain(|key, _| key == "$ref");
        return;
    }
    node.remove("format");
    node.remove("minimum");
    if let Some(Value::Array(alternatives)) = node.remove("oneOf") {
        let constants: Option<Vec<Value>> = alternatives
            .iter()
            .map(|alternative| alternative.get("const").cloned())
            .collect();
        let kind = alternatives
            .first()
            .and_then(|first| first.get("type"))
            .cloned();
        match constants {
            Some(values)
                if alternatives
                    .iter()
                    .all(|alternative| alternative.get("type") == kind.as_ref()) =>
            {
                if let Some(kind) = kind {
                    node.insert("type".to_owned(), kind);
                }
                node.insert("enum".to_owned(), Value::Array(values));
            }
            _ => {
                node.insert("anyOf".to_owned(), Value::Array(alternatives));
            }
        }
    }
    for (keyword, value) in node.iter_mut() {
        match (keyword.as_str(), value) {
            ("properties" | "$defs", Value::Object(named)) => named.values_mut().for_each(portable),
            (_, Value::Array(items)) => items.iter_mut().for_each(portable),
            (_, value) => portable(value),
        }
    }
}

/// A reference to an original input slot, never to scratch space: the whole
/// source, or one precise location in it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Citation {
    /// The original input slot.
    pub slot: SlotName,
    /// Where in that slot; absent, or `null` in a model answer, cites the
    /// whole source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<Locator>,
    /// The highlighted passage: text copied exactly from the cited
    /// location, or from the whole source when there is no locator. The
    /// host accepts it only when it occurs there exactly once and is at
    /// most [`Citation::MAX_QUOTE_CHARS`] long; absent, or `null` in a
    /// model answer, highlights nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

impl Citation {
    /// The most Unicode scalar values a [`Citation::quote`] may hold.
    pub const MAX_QUOTE_CHARS: usize = 1000;

    /// How many times `quote` starts in `text`, the count
    /// [`Citation::quote_rejection`] judges: every start counts, so
    /// occurrences that overlap are repeats, and an empty quote occurs
    /// nowhere. The match is exact: no trimming, case folding, or
    /// normalization.
    #[must_use]
    pub fn occurrences(text: &str, quote: &str) -> usize {
        let Some(first) = quote.chars().next() else {
            return 0;
        };
        let mut rest = text;
        let mut found = 0;
        while let Some(at) = rest.find(quote) {
            found += 1;
            rest = &rest[at + first.len_utf8()..];
        }
        found
    }

    /// Why this citation's quote is refused when it occurs `occurrences`
    /// times in the text its locator names, or `None` for no quote or an
    /// accepted one: a quote is non-empty, within
    /// [`Citation::MAX_QUOTE_CHARS`], and found exactly once. The reason
    /// names the slot, never the quote, which is model output.
    #[must_use]
    pub fn quote_rejection(&self, occurrences: usize) -> Option<String> {
        let quote = self.quote.as_deref()?;
        let slot = &self.slot;
        if quote.is_empty() {
            return Some("the quote is empty".to_owned());
        }
        if quote.chars().count() > Self::MAX_QUOTE_CHARS {
            return Some(format!(
                "the quote is longer than {} characters",
                Self::MAX_QUOTE_CHARS
            ));
        }
        match occurrences {
            1 => None,
            0 => Some(format!(
                "the quoted text is not at the cited location of slot {slot}"
            )),
            _ => Some(format!(
                "the quoted text occurs more than once at the cited location of slot {slot}"
            )),
        }
    }
}

/// A supplied citation the engine did not accept as evidence, with why.
///
/// Host-derived requirement-result metadata: a model never authors it, and
/// it is never evidence for the judgment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RejectedCitation {
    /// The citation exactly as supplied.
    pub citation: Citation,
    /// Why it was rejected, such as a source the check does not reach or a
    /// location its evidence lacks.
    pub reason: String,
}

/// A typed location, serialized as a one-key object such as `{"page": 7}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Locator {
    /// One-based PDF page.
    Page(u32),
    /// One-based PPTX slide.
    Slide(u32),
    /// One-based inclusive text line range.
    Lines {
        /// First line.
        start: u32,
        /// Last line.
        end: u32,
    },
    /// RFC 6901 pointer into JSON input or canonical extracted JSON.
    JsonPointer(String),
    /// A rectangle on a one-based page, in page coordinates.
    Region {
        /// Page.
        page: u32,
        /// Left edge.
        x: f32,
        /// Top edge.
        y: f32,
        /// Width.
        width: f32,
        /// Height.
        height: f32,
    },
}

impl From<&WyrdError> for VerificationError {
    /// Record a refusal as the secret-free stable code and message an
    /// execution status carries, such as a delayed idempotency conflict.
    fn from(error: &WyrdError) -> Self {
        Self {
            code: error.code().to_owned(),
            message: error.message_details().0.into_owned(),
        }
    }
}

#[cfg(test)]
mod tests;
