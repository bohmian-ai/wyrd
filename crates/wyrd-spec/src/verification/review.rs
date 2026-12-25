//! Typed reads of retained pull request reviews.
//!
//! A review is one admission of one pull request: its generation. Two reviews
//! of the same head commit stay two reviews. [`SearchPullRequestReviewsRequest`]
//! lists them, across a time range or for one pull request, and
//! [`PullRequestReviewMembersRequest`] pages the Verifiers one of them admitted.
//! Every read is authorized by `executions:read` on the Repository Card that
//! admitted the review. No shape carries a combined verdict.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::WyrdProblem;
use crate::ids::{ExecutionId, RepositoryId};
use crate::reference::CardRef;

/// Rows a review or member page returns by default, and at most.
pub const REVIEW_PAGE_MAX: u32 = 50;

/// One pull request by its provider identity, which a rename never changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ReviewedPullRequest {
    /// Provider web host, such as `github.com`.
    pub host: String,
    /// Stable provider id of the base repository.
    pub repository_id: RepositoryId,
    /// Pull request number in that repository.
    pub number: u64,
}

/// Which reviews a search lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewScope {
    /// Every readable review observed in a half-open time range.
    Window {
        /// Inclusive start of the range.
        from: DateTime<Utc>,
        /// Exclusive end of the range.
        to: DateTime<Utc>,
    },
    /// Every retained review of one pull request.
    PullRequest {
        /// The pull request.
        pull_request: ReviewedPullRequest,
    },
}

/// Request body for `POST /v1/tenants/{tenantKey}/verification/reviews/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct SearchPullRequestReviewsRequest {
    /// Which reviews to list.
    pub scope: ReviewScope,
    /// Page size, `1..=50`; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page of the same scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One review as admission froze it. A later rename or edit of the pull
/// request never changes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PullRequestReview {
    /// The review's opaque identity; the head commit does not identify it.
    pub generation: String,
    /// The reviewed pull request.
    pub pull_request: ReviewedPullRequest,
    /// Base repository `owner/name` at admission.
    pub full_name: String,
    /// Pull request title at admission.
    pub title: String,
    /// Reviewed head commit.
    pub head_sha: String,
    /// What admitted the review: the delivered pull request action, or
    /// `fresh_review` for an explicit request.
    pub admission_cause: String,
    /// When admission observed the pull request.
    pub observed_at: DateTime<Utc>,
    /// The exact Repository Card version whose bindings admitted it.
    pub policy: CardRef,
    /// Verifier executions accepted to run.
    pub admitted: u64,
    /// Verifier executions refused at admission, which never started.
    pub refused: u64,
}

/// Response body for `POST /v1/tenants/{tenantKey}/verification/reviews/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct SearchPullRequestReviewsResponse {
    /// Authorized reviews on this page, newest first.
    pub items: Vec<PullRequestReview>,
    /// Opaque cursor for the next page, absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/verification/reviews/members`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PullRequestReviewMembersRequest {
    /// The reviewed pull request.
    pub pull_request: ReviewedPullRequest,
    /// The exact review; there is no implicit latest.
    pub generation: String,
    /// Page size, `1..=50`; 50 when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque cursor from the previous page of the same review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Open the page holding this execution instead of the first, or the first
    /// when the review holds no readable such member. Excludes `cursor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<ExecutionId>,
}

/// Whether admission accepted a Verifier execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReviewAdmission {
    /// Accepted to run.
    Reserved,
    /// Refused; it never started.
    Refused,
}

/// What one member's execution has recorded so far.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ReviewExecution {
    /// Lifecycle status, independent of the verdict.
    pub status: String,
    /// Verdict of the selected result; absent until one is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// The selected result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// Requirements the selected result recorded as failed; absent when its
    /// judgments could not be read or are not retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_requirements: Option<Vec<String>>,
}

/// One Verifier of a review and its execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PullRequestReviewMember {
    /// The member's execution.
    pub execution_id: ExecutionId,
    /// The exact Verifier admission froze; deleting its Card never renames it.
    pub verifier: CardRef,
    /// The admission decision.
    pub admission: ReviewAdmission,
    /// Refusal code of a refused member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_code: Option<String>,
    /// Refusal message of a refused member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_message: Option<String>,
    /// Its recorded execution; absent when none is readable yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ReviewExecution>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/verification/reviews/members`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PullRequestReviewMembersResponse {
    /// The review, with the counts of its whole membership.
    pub review: PullRequestReview,
    /// Members on this page by Verifier name, version, UID and execution.
    pub items: Vec<PullRequestReviewMember>,
    /// Opaque cursor for the next page, absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Why no member carries an execution, when that read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executions_problem: Option<WyrdProblem>,
    /// Why no execution carries failed requirements, when that read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judgments_problem: Option<WyrdProblem>,
}
