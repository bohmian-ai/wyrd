//! Verification control-plane capabilities over MCP.
//!
//! Typed projections of the same server operations HTTP serves: the
//! `verification.*` tools read binding and execution status and execution
//! details, page an execution's invocations and publications, read a
//! publication or plan its file download, plan evidence uploads, publish
//! deferred evidence, verify now, enqueue a background execution, cancel
//! one, and decide a pending approval. Authorization,
//! audit, tenancy, idempotency, and error mapping stay with
//! [`VerificationControl`], so this module only parses arguments and
//! projects answers.

use rmcp::model::{CallToolResult, Tool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use wyrd_runtime::permission::{Action, Resource};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ApprovalId, BindingId, ExecutionId, IdempotencyKey};
use wyrd_spec::storage::DownloadInitResponse;
use wyrd_spec::verification::execution::{
    ApprovalDecision, ApprovalReceipt, CancelExecutionResponse, DecideApprovalRequest,
    EnqueueVerificationResponse, EvidencePlanRequest, EvidencePlanResponse, ExecutionPageQuery,
    InvocationPage, Publication, PublicationPage, PublicationSelector, PublishEvidenceRequest,
    PublishEvidenceResponse, VerificationDetails, VerificationExecutionState, VerificationRequest,
    VerificationResult,
};
use wyrd_spec::verification::feedback::{
    FindingAssessment, FindingFeedback, FindingFeedbackPage, FindingFeedbackQuery, FindingTarget,
    SaveFindingFeedbackRequest,
};
use wyrd_spec::verification::{PublicationName, TaskId, VerificationBindingStatus};

use super::principals::{parse_args, tool};
use super::{WyrdMcpHandler, structured};
use crate::components::auth::Caller;
use crate::components::verification::service::VerificationControl;

/// Wire name of the binding status read.
pub(super) const GET_BINDING: &str = "verification.get_binding";

/// Wire name of the execution status read.
pub(super) const GET_EXECUTION: &str = "verification.get_execution";

/// Wire name of the invocation page read.
pub(super) const LIST_INVOCATIONS: &str = "verification.list_invocations";

/// Wire name of the publication page read.
pub(super) const LIST_PUBLICATIONS: &str = "verification.list_publications";

/// Wire name of the publication read.
pub(super) const GET_PUBLICATION: &str = "verification.get_publication";

/// Wire name of the publication file download plan.
pub(super) const DOWNLOAD_PUBLICATION: &str = "verification.download_publication";

/// Wire name of the cancellation.
pub(super) const CANCEL: &str = "verification.cancel";

/// Wire name of the execution details read.
pub(super) const GET_EXECUTION_DETAILS: &str = "verification.get_execution_details";

/// Wire name of the evidence upload plan.
pub(super) const EVIDENCE: &str = "verification.evidence";

/// Wire name of the deferred evidence publication.
pub(super) const PUBLISH_EVIDENCE: &str = "verification.publish_evidence";

/// Wire name of the direct execution.
pub(super) const EXECUTE: &str = "verification.execute";

/// Wire name of the background submission.
pub(super) const ENQUEUE: &str = "verification.enqueue";

/// Wire name of the approval decision.
pub(super) const DECIDE_APPROVAL: &str = "verification.decide_approval";

/// Wire name of the finding feedback read.
pub(super) const GET_FINDING_FEEDBACK: &str = "verification.get_finding_feedback";

/// Wire name of the finding feedback save.
pub(super) const SAVE_FINDING_FEEDBACK: &str = "verification.save_finding_feedback";

/// Arguments of `verification.get_binding`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetBindingArgs {
    /// Binding ID from the owner Card's `card.status.verification.binding_ids`.
    binding_id: BindingId,
}

/// Arguments of `verification.get_execution` and
/// `verification.get_execution_details`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetExecutionArgs {
    /// Execution ID returned by `verification.execute` or `verification.enqueue`.
    execution_id: ExecutionId,
}

/// Arguments of an execution page read: the execution and the HTTP query.
#[derive(Debug, Deserialize, JsonSchema)]
struct PageArgs {
    /// Execution ID returned by `verification.enqueue`.
    execution_id: ExecutionId,
    /// Page size and continuation.
    #[serde(flatten)]
    page: ExecutionPageQuery,
}

/// Arguments of a publication read or download: the HTTP path and query.
#[derive(Debug, Deserialize, JsonSchema)]
struct PublicationArgs {
    /// Execution ID returned by `verification.enqueue`.
    execution_id: ExecutionId,
    /// The producer step, as a publication listing names it.
    step_id: TaskId,
    /// The logical publication name.
    name: PublicationName,
    /// The exact producer attempt and, for a download, the file path.
    #[serde(flatten)]
    selector: PublicationSelector,
}

/// Arguments of `verification.enqueue`: the HTTP body plus the optional
/// `Idempotency-Key` header value.
///
/// Unknown members are refused by the flattened request.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct EnqueueArgs {
    /// The exact Verifier, subject, optional Run, and input declarations.
    #[serde(flatten)]
    request: VerificationRequest,
    /// Optional retry key; a retry with the same key and request returns the
    /// same `execution_id`.
    #[serde(default)]
    idempotency_key: Option<String>,
}

/// Arguments of `verification.decide_approval`: the HTTP path and body.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DecideApprovalArgs {
    /// The execution whose approval is decided.
    execution_id: ExecutionId,
    /// A pending occurrence's ID from the execution's `approvals`.
    approval_id: ApprovalId,
    /// `approved` or `rejected`.
    decision: ApprovalDecision,
    /// Why, recorded with the decision.
    #[serde(default)]
    reason: Option<String>,
}

/// Arguments of `verification.get_finding_feedback`: the HTTP path and query.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FindingFeedbackArgs {
    /// The completed execution whose selected report holds the finding.
    execution_id: ExecutionId,
    /// The step whose output holds the report, as `review.source.step`.
    step: TaskId,
    /// The fanout item holding the report, as `review.source.item`.
    #[serde(default)]
    item: Option<u32>,
    /// The report-local finding ID.
    finding: String,
    /// Other authors' assessments per page, 1–100; 50 when omitted.
    #[serde(default)]
    limit: Option<u32>,
    /// `next_cursor` of the previous page.
    #[serde(default)]
    cursor: Option<String>,
}

/// Arguments of `verification.save_finding_feedback`: the HTTP path and body.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveFindingFeedbackArgs {
    /// The completed execution whose selected report holds the finding.
    execution_id: ExecutionId,
    /// The finding, as `review` in the execution's details names it.
    target: FindingTarget,
    /// `correct`, `incorrect`, or `not_actionable`.
    assessment: FindingAssessment,
    /// Plain-text note of at most 2000 characters.
    #[serde(default)]
    note: Option<String>,
    /// `revision` of your assessment as last read; omit for a first save.
    #[serde(default)]
    expected_revision: Option<u64>,
}

/// The read tools every authenticated caller may be shown.
#[must_use]
pub(super) fn descriptors_unscoped() -> Vec<Tool> {
    vec![
        tool::<GetBindingArgs, VerificationBindingStatus>(
            GET_BINDING,
            "Read a verification binding",
            "Read one verification binding's exact owner, subject, and Verifier identities, \
             whether its owner is active, Verifier readiness, next scheduled execution, last \
             activation, and latest execution. Requires cards:read.",
            true,
        ),
        tool::<GetExecutionArgs, VerificationExecutionState>(
            GET_EXECUTION,
            "Read a verification execution",
            "Read one Verifier execution's status, terminal error, Operator dispatch statuses, \
             and its compact result once published: the verdict and each requirement's \
             outcome, reason, actual, citations, custom data, and drift detail. A pull \
             request execution also carries github_delivery: its Check and review delivery \
             outcome (pending, delivered, skipped or failed) and safe reason, separate from \
             the verdict. An open execution also lists input_waits: each step or requirement \
             that is waiting for deferred input, with the input slots it is waiting on. A just-enqueued execution may briefly be not found, and a completed one may \
             briefly lack its result; poll again. \
             Requires executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
        tool::<PageArgs, InvocationPage>(
            LIST_INVOCATIONS,
            "List an execution's invocations",
            "Page a queued execution's invocation attempts in insertion order, each with its \
             step, item, iteration, and attempt, its progress (started, an action status, or a \
             requirement outcome) and reason, plus the execution status and history \
             projection counts. Pass next_cursor back as cursor to continue the same listing; \
             limit defaults to 50, at most 200. \
             Requires executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
        tool::<PageArgs, PublicationPage>(
            LIST_PUBLICATIONS,
            "List an execution's publications",
            "Page a queued execution's publications in acceptance order: name, kind, and the \
             exact producer attempt, without content. Pass next_cursor back as cursor to \
             continue; limit defaults to 50, at most 200. Read one with \
             verification.get_publication. \
             Requires executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
        tool::<PublicationArgs, Publication>(
            GET_PUBLICATION,
            "Read a publication",
            "Read one publication of an exact producer attempt (step_id, attempt, and the \
             item_index and iteration_index a listing gives; omit them for null) with its JSON \
             value or its file or directory manifest. path is refused here. Requires \
             executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
        tool::<PublicationArgs, DownloadInitResponse>(
            DOWNLOAD_PUBLICATION,
            "Plan a publication download",
            "Plan the download of one file of a file or directory publication of an exact \
             producer attempt: omit path for a file publication, or pass a file path its \
             directory manifest lists. Fetch get_url before ttl_secs elapses and check the \
             size and base64 SHA-256. A JSON publication is read with \
             verification.get_publication. \
             Requires executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
        tool::<FindingFeedbackArgs, FindingFeedbackPage>(
            GET_FINDING_FEEDBACK,
            "Read feedback on a code review finding",
            "Read your own assessment (mine) of one finding of a completed execution's \
             selected code review report and one page of other authors' assessments \
             (correct, incorrect or not_actionable, with note, revision and author), oldest \
             first. Name the finding as verification.get_execution_details' review gives it: \
             step and item from review.source, finding from a findings[].id. Pass \
             next_cursor back as cursor; limit defaults to 50, at most 100. Not found unless \
             the selected result holds one valid report naming the finding. Requires \
             executions:read on the execution's trusted parent.",
            true,
        ),
        tool::<GetExecutionArgs, VerificationDetails>(
            GET_EXECUTION_DETAILS,
            "Read verification execution details",
            "Read what one completed Verifier execution ran: each requirement's exact authored \
             check and provenance, every step with its tool calls, and the pinned evidence \
             declarations, beside the same judgments as its result. Not found until the \
             complete records are visible, and when they are unknown or no longer readable. \
             Requires executions:read on the execution's trusted parent: the subject Card, the \
             Repository for pull request work, or the Verifier for subjectless direct work.",
            true,
        ),
    ]
}

/// The write tools shown only to a caller holding any `verifier:run` grant.
///
/// A planning convenience, not the boundary: [`VerificationControl`]
/// authorizes `verifier:run` on the exact selected Verifier and audits that
/// decision when the tool is named directly.
#[must_use]
pub(super) fn write_descriptors() -> Vec<Tool> {
    vec![
        tool::<EvidencePlanRequest, EvidencePlanResponse>(
            EVIDENCE,
            "Plan evidence uploads",
            "Declare files by SHA-256 and length before verifying them and receive an upload_id \
             and upload plan per file the server does not already hold; send the bytes as the \
             plan says, then complete with POST /v1/cards/upload/{upload_id}/complete. \
             Requires verifier:run.",
            false,
        ),
        tool::<PublishEvidenceRequest, PublishEvidenceResponse>(
            PUBLISH_EVIDENCE,
            "Publish deferred evidence",
            "Supply the deferred input named input for one connected repository (owner/name) \
             at one full commit SHA (tags.commit), as inline JSON or a completed upload from \
             verification.evidence. Every Verifier bound to the repository, or already \
             executing for the commit, that declares the input deferred receives it, and its \
             waiting executions resume; publication never starts one. The receipt reports \
             accepted or replayed and matched_subscriptions. Different content for the same \
             source is refused (409 evidence conflict); no subscriber is refused as unmatched \
             (409) and nothing is kept. Requires verifier:run on a subscribed Verifier.",
            false,
        ),
        tool::<VerificationRequest, VerificationResult>(
            EXECUTE,
            "Verify now",
            "Execute one exact Verifier about one subject Card over named input declarations \
             (inline JSON, uploaded files by digest, Artifact files, or a trace) and return the \
             compact verdict and requirement judgments within a 60-second deadline; read what \
             ran through verification.get_execution_details. A \
             failed verdict is a successful result; no Operator fires. A drift Verifier is \
             refused: it judges scheduled windows. Requires verifier:run on the Verifier.",
            false,
        ),
        tool::<EnqueueArgs, EnqueueVerificationResponse>(
            ENQUEUE,
            "Enqueue a verification",
            "Stage one background execution of an exact Verifier over the same input \
             declarations as verification.execute and return its execution_id without waiting. \
             Poll verification.get_execution. Requires verifier:run on the Verifier.",
            false,
        ),
        tool::<GetExecutionArgs, CancelExecutionResponse>(
            CANCEL,
            "Cancel a verification execution",
            "Cancel one queued execution and return its status once the cancellation is \
             durable. Unfinished work becomes cancelled and keeps what it recorded; settled \
             work keeps its status, so repeating is harmless. Requires verifier:run on the \
             execution's Verifier.",
            false,
        ),
    ]
}

/// The decision tool shown only to a caller holding any `verifier:approve`
/// grant.
///
/// A planning convenience, not the boundary: [`VerificationControl`]
/// authorizes `verifier:approve` on the execution's exact Verifier, and
/// audits that decision, when the tool is named directly.
#[must_use]
pub(super) fn approve_descriptors() -> Vec<Tool> {
    vec![tool::<DecideApprovalArgs, ApprovalReceipt>(
        DECIDE_APPROVAL,
        "Decide a pending approval",
        "Approve or reject one pending approval occurrence of a waiting execution, named by \
         an approval_id from verification.get_execution's approvals, with an optional \
         reason. The receipt (approval_id, status, actor_id, decided_at, reason) returns \
         only once the decision is durable, and the same execution continues. Repeating \
         the same decision and reason replays the receipt; any other decision, a decision \
         by someone else, or one after the execution ended or expired is refused (409 \
         approval not pending). Requires verifier:approve on the execution's Verifier and \
         executions:read on its trusted parent.",
        false,
    )]
}

/// The feedback save tool shown only to a caller holding any
/// `executions:write` grant.
///
/// A planning convenience, not the boundary: [`VerificationControl`]
/// authorizes `executions:write` on the execution's trusted parent, and
/// audits that decision, when the tool is named directly.
#[must_use]
pub(super) fn feedback_descriptors() -> Vec<Tool> {
    vec![tool::<SaveFindingFeedbackArgs, FindingFeedback>(
        SAVE_FINDING_FEEDBACK,
        "Assess a code review finding",
        "Save your own assessment of one finding of a completed execution's selected code \
         review report: correct, incorrect or not_actionable, with an optional note of at \
         most 2000 characters. Name the finding as verification.get_finding_feedback does, \
         under target. A first save omits expected_revision; a change passes the revision \
         last read, and a stale one is refused (409 feedback conflict). Saving the same \
         assessment and note again returns it unchanged. Feedback never changes the report, \
         the verdict or GitHub delivery, and nobody else can change yours. Requires \
         executions:read and executions:write on the execution's trusted parent.",
        false,
    )]
}

/// Whether this caller's token carries any `executions:write` grant.
///
/// Coarse admission only, as [`may_run_verifiers`].
pub(super) fn may_write_executions(caller: &Caller) -> bool {
    caller
        .principal
        .effective_permissions
        .covers_operation(&Resource::Executions, &Action::Write)
}

/// Whether this caller's token carries any `verifier:approve` grant.
///
/// Coarse admission only, as [`may_run_verifiers`].
pub(super) fn may_approve(caller: &Caller) -> bool {
    caller
        .principal
        .effective_permissions
        .covers_operation(&Resource::Verifier, &Action::Approve)
}

/// Whether this caller's token carries any `verifier:run` grant.
///
/// Coarse admission only: a grant of one Verifier UID shows the tools, and
/// the service still authorizes the exact Verifier each call selects.
pub(super) fn may_run_verifiers(caller: &Caller) -> bool {
    caller
        .principal
        .effective_permissions
        .covers_operation(&Resource::Verifier, &Action::Run)
}

impl WyrdMcpHandler {
    /// Read one verification binding's status.
    ///
    /// # Errors
    /// Returns a Wyrd error when the arguments are invalid, the caller lacks
    /// `cards:read`, the binding is absent, or the read fails.
    pub(super) async fn mcp_get_binding(
        &self,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let args: GetBindingArgs = parse_args(arguments, GET_BINDING)?;
        structured(
            &VerificationControl::new(&self.state)
                .get_binding(&caller, args.binding_id)
                .await?,
        )
    }

    /// Read one verification execution's status.
    ///
    /// # Errors
    /// Returns a Wyrd error when the arguments are invalid, the caller lacks
    /// `cards:read`, the execution is not visible, or a read fails.
    pub(super) async fn mcp_get_execution(
        &self,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let args: GetExecutionArgs = parse_args(arguments, GET_EXECUTION)?;
        structured(
            &VerificationControl::new(&self.state)
                .get_execution(&caller, args.execution_id)
                .await?,
        )
    }

    /// Run one verification inspection read: an invocation or publication
    /// page, a publication, a publication download plan, or finding feedback.
    ///
    /// # Errors
    /// Returns [`WyrdError::Validation`] for malformed arguments, and every
    /// error of the named [`VerificationControl`] operation.
    pub(super) async fn mcp_verification_inspect(
        &self,
        name: &str,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let control = VerificationControl::new(&self.state);
        match name {
            LIST_INVOCATIONS => {
                let args: PageArgs = parse_args(arguments, name)?;
                structured(
                    &control
                        .invocations(&caller, args.execution_id, &args.page)
                        .await?,
                )
            }
            LIST_PUBLICATIONS => {
                let args: PageArgs = parse_args(arguments, name)?;
                structured(
                    &control
                        .publications(&caller, args.execution_id, &args.page)
                        .await?,
                )
            }
            GET_FINDING_FEEDBACK => {
                let args: FindingFeedbackArgs = parse_args(arguments, name)?;
                let query = FindingFeedbackQuery {
                    step: args.step,
                    item: args.item,
                    finding: args.finding,
                    limit: args.limit,
                    cursor: args.cursor,
                };
                structured(
                    &control
                        .finding_feedback(&caller, args.execution_id, &query)
                        .await?,
                )
            }
            GET_PUBLICATION => {
                let args: PublicationArgs = parse_args(arguments, name)?;
                structured(
                    &control
                        .publication(
                            &caller,
                            args.execution_id,
                            &args.step_id,
                            &args.name,
                            &args.selector,
                        )
                        .await?,
                )
            }
            _ => {
                let args: PublicationArgs = parse_args(arguments, name)?;
                structured(
                    &control
                        .download(
                            &caller,
                            args.execution_id,
                            &args.step_id,
                            &args.name,
                            &args.selector,
                        )
                        .await?,
                )
            }
        }
    }

    /// Read one completed verification execution's details.
    ///
    /// # Errors
    /// Returns a Wyrd error when the arguments are invalid, the caller lacks
    /// `executions:read` on the execution's trusted parent, complete details are
    /// not visible, or a read fails.
    pub(super) async fn mcp_get_execution_details(
        &self,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let args: GetExecutionArgs = parse_args(arguments, GET_EXECUTION_DETAILS)?;
        structured(
            &VerificationControl::new(&self.state)
                .get_execution_details(&caller, args.execution_id)
                .await?,
        )
    }

    /// Run one verification write tool: `evidence`, `publish_evidence`,
    /// `execute`, `enqueue`, `cancel`, `decide_approval`, or
    /// `save_finding_feedback`.
    ///
    /// Decodes the arguments exactly as the HTTP body; `enqueue` also takes
    /// the optional `idempotency_key`, validated with the shared key
    /// contract.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationInputInvalid`] for malformed
    /// arguments, [`WyrdError::Validation`] for an invalid key, and every
    /// error of the named [`VerificationControl`] operation.
    pub(super) async fn mcp_verification_write(
        &self,
        name: &str,
        caller: Caller,
        arguments: Option<JsonMap<String, JsonValue>>,
    ) -> Result<CallToolResult, WyrdError> {
        let control = VerificationControl::new(&self.state);
        let arguments = JsonValue::Object(arguments.unwrap_or_default());
        let invalid = |error: serde_json::Error| WyrdError::VerificationInputInvalid {
            message: format!("{name} arguments are invalid: {error}"),
            details: serde_json::json!({ "tool": name }),
        };
        match name {
            EVIDENCE => structured(
                &control
                    .evidence(
                        &caller,
                        &serde_json::from_value(arguments).map_err(invalid)?,
                    )
                    .await?,
            ),
            EXECUTE => structured(
                &control
                    .execute(
                        &caller,
                        serde_json::from_value(arguments).map_err(invalid)?,
                        None,
                        None,
                    )
                    .await?,
            ),
            PUBLISH_EVIDENCE => structured(
                &control
                    .publish_evidence(&caller, serde_json::from_value(arguments).map_err(invalid)?)
                    .await?,
            ),
            CANCEL => {
                let args: GetExecutionArgs = serde_json::from_value(arguments).map_err(invalid)?;
                structured(&control.cancel(&caller, args.execution_id).await?)
            }
            SAVE_FINDING_FEEDBACK => {
                let args: SaveFindingFeedbackArgs =
                    serde_json::from_value(arguments).map_err(invalid)?;
                let request = SaveFindingFeedbackRequest {
                    target: args.target,
                    assessment: args.assessment,
                    note: args.note,
                    expected_revision: args.expected_revision,
                };
                structured(
                    &control
                        .save_finding_feedback(&caller, args.execution_id, &request)
                        .await?,
                )
            }
            DECIDE_APPROVAL => {
                let args: DecideApprovalArgs =
                    serde_json::from_value(arguments).map_err(invalid)?;
                let request = DecideApprovalRequest {
                    decision: args.decision,
                    reason: args.reason,
                };
                structured(
                    &control
                        .decide_approval(&caller, args.execution_id, args.approval_id, request)
                        .await?,
                )
            }
            _ => {
                let args: EnqueueArgs = serde_json::from_value(arguments).map_err(invalid)?;
                let key = args
                    .idempotency_key
                    .map(IdempotencyKey::new)
                    .transpose()
                    .map_err(|error| WyrdError::Validation {
                        message: format!("idempotency_key is invalid: {error}"),
                        details: serde_json::json!({ "tool": ENQUEUE }),
                    })?;
                structured(&control.enqueue(&caller, args.request, key.as_ref()).await?)
            }
        }
    }
}
