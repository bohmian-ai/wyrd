//! Typed Verify search, summary, facet values, and progressive execution
//! sub-read contracts.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::WyrdProblem;
use crate::ids::{ExecutionId, VerificationResultId};
use crate::vala::api::QueryParam;

/// Default page size for Verify execution search.
pub const VERIFY_PAGE_DEFAULT: u32 = 50;
/// Maximum page size for Verify execution search.
pub const VERIFY_PAGE_MAX: u32 = 200;
/// Default number of facet values returned per field.
pub const VERIFY_FACET_DEFAULT: u32 = 10;
/// Maximum number of facet values returned per field.
pub const VERIFY_FACET_MAX: u32 = 100;
/// Maximum preview size for a single publication file in bytes.
pub const MAX_PUBLICATION_TEXT_PREVIEW_BYTES: usize = 65_536;

/// Sort direction shared across typed search requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerifySortDirection {
    /// Ascending order.
    Asc,
    /// Descending order.
    Desc,
}

/// Sortable columns of Verify execution search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerifySortField {
    /// Recorded input/event timestamp (`recorded_at`).
    RecordedAt,
    /// Completion timestamp (`ended_at`).
    EndedAt,
    /// Execution start timestamp (`started_at`).
    StartedAt,
    /// Duration in milliseconds (`duration_ms`).
    DurationMs,
    /// Lifecycle status (`status`).
    Status,
    /// Selected verdict (`verdict`).
    Verdict,
    /// Subject Card name (`subject_name`).
    SubjectName,
    /// Service name (`service_name`).
    ServiceName,
}

/// Supported grouping columns on Verify execution search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerifyGroupBy {
    /// Group rows by `run_id`.
    RunId,
    /// Group rows by `subject_name`.
    SubjectName,
    /// Group rows by `service_name`.
    ServiceName,
    /// Group rows by `group_id`.
    GroupId,
    /// Group rows by `pull_request`.
    PullRequest,
}

/// Facetable fields of the Verify rail, in rail order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerifyFacetField {
    /// Execution lifecycle status.
    Status,
    /// Selected verdict (nullable for unfinished rows).
    Verdict,
    /// Verifier Card UID.
    VerifierCardUid,
    /// Repository full name (`owner/repo`).
    Repository,
    /// Service name.
    ServiceName,
    /// Subject Card name.
    SubjectName,
    /// Experiment/Run ID.
    RunId,
    /// Verification group ID.
    GroupId,
    /// Pull request reference.
    PullRequest,
}

impl VerifyFacetField {
    /// Stable snake_case wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Verdict => "verdict",
            Self::VerifierCardUid => "verifier_card_uid",
            Self::Repository => "repository",
            Self::ServiceName => "service_name",
            Self::SubjectName => "subject_name",
            Self::RunId => "run_id",
            Self::GroupId => "group_id",
            Self::PullRequest => "pull_request",
        }
    }
}

/// Named summary series selectable on `POST /v1/tenants/{tenantKey}/verification/summary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerifySeriesKind {
    /// Synchronized bucketed execution & failure counts.
    Timeline,
    /// Whole-window counts grouped by selected verdict.
    Verdicts,
    /// Ranked Verifier UIDs with total and failed counts.
    TopVerifiers,
}

/// Shared structured filter and optional `where_sql` across Verify search,
/// summary, and facet value reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifyFilter {
    /// Structured status values (OR within field).
    #[serde(default)]
    pub statuses: Vec<String>,
    /// Structured verdict values (OR within field; `"__null__"` matches unfinished rows).
    #[serde(default)]
    pub verdicts: Vec<String>,
    /// Structured Verifier Card UIDs.
    #[serde(default)]
    pub verifier_card_uids: Vec<String>,
    /// Structured repository names.
    #[serde(default)]
    pub repositories: Vec<String>,
    /// Structured service names.
    #[serde(default)]
    pub service_names: Vec<String>,
    /// Structured subject names.
    #[serde(default)]
    pub subject_names: Vec<String>,
    /// Structured Run IDs.
    #[serde(default)]
    pub run_ids: Vec<String>,
    /// Structured verification group IDs.
    #[serde(default)]
    pub group_ids: Vec<String>,
    /// Structured pull request references.
    #[serde(default)]
    pub pull_requests: Vec<String>,
    /// Optional exact Model/subject UID filter (up to 20 UIDs for lineage reads).
    #[serde(default)]
    pub subject_card_uids: Vec<String>,
    /// Optional exact execution ID lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    /// Optional bounded SQL `WHERE` predicate compiled on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_sql: Option<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/verification/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifySearchRequest {
    /// Inclusive UTC start bound (`[from, to)`).
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound (`[from, to)`).
    pub to: DateTime<Utc>,
    /// Structured filters and optional `where_sql`.
    #[serde(default)]
    pub filters: VerifyFilter,
    /// Sort column (defaults to `recorded_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<VerifySortField>,
    /// Sort direction (defaults to `desc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<VerifySortDirection>,
    /// Optional grouping column (arranges rows without combining judgments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<VerifyGroupBy>,
    /// Page size (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor bound to tenant, range, filters, and order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Whether to resolve Verifier Card display names in one server-side batch.
    #[serde(default)]
    pub include_labels: bool,
}

/// One authorized execution row returned by Verify search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyExecutionRow {
    /// Execution identifier.
    pub execution_id: String,
    /// Selected result identifier when a result has been recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// Lifecycle status (`queued`, `running`, `waiting_approval`, `waiting_evidence`, `completed`, `cancelled`, `failed`, etc.).
    pub status: String,
    /// Selected verdict (`pass`, `fail`, `inconclusive`, `error`, or `null` when unfinished).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// Execution origin (`direct`, `queued`, `scheduled`, `pull_request`, etc.).
    pub origin: String,
    /// Verifier Card UID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_card_uid: Option<String>,
    /// Resolved Verifier Card name (when requested and readable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_name: Option<String>,
    /// Resolved Verifier Card version (when requested and readable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_version: Option<String>,
    /// Subject Card UID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_card_uid: Option<String>,
    /// Subject Card name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_name: Option<String>,
    /// Subject Card kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_kind: Option<String>,
    /// Recorded Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Associated Run identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Verification group identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Binding identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_id: Option<String>,
    /// Repository name (`owner/repo`) when associated with a pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Pull request label (for example `owner/repo#42`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// Pull request number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// Admitting pull-request review generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_set: Option<String>,
    /// Head commit SHA for pull-request reviews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Provider host of the reviewed pull request, such as `github.com`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_host: Option<String>,
    /// Stable provider id of the reviewed pull request's base repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_repository_id: Option<String>,
    /// Recorded review policy label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    /// Primary recorded timestamp (`recorded_at`).
    pub recorded_at: DateTime<Utc>,
    /// Start timestamp when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Completion timestamp when finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    /// Duration in milliseconds when finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/verification/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifySearchResponse {
    /// Ordered authorized execution rows on this page.
    pub items: Vec<VerifyExecutionRow>,
    /// Opaque cursor for the next page, if lookahead found another row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Canonical SQL executed for Open-in-Query navigation (excludes internal auth predicates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/verification/summary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifySummaryRequest {
    /// Inclusive UTC start bound (`[from, to)`).
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound (`[from, to)`).
    pub to: DateTime<Utc>,
    /// Shared filters and optional `where_sql`.
    #[serde(default)]
    pub filters: VerifyFilter,
    /// Named series to compute (defaults to all three when empty).
    #[serde(default)]
    pub series: Vec<VerifySeriesKind>,
}

/// One bucket of the synchronized Verify execution & failure timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyBucketPoint {
    /// Inclusive UTC bucket start timestamp.
    pub bucket_start: DateTime<Utc>,
    /// Total authorized executions in this bucket (`0` when empty).
    pub total: u64,
    /// Executions with `pass` verdict.
    pub passed: u64,
    /// Executions with `fail` verdict.
    pub failed: u64,
    /// Executions with `inconclusive` verdict.
    pub inconclusive: u64,
    /// Executions with `error` verdict.
    pub error: u64,
    /// Unfinished executions (null verdict).
    pub unfinished: u64,
    /// Fraction of failed/error judgments when denominator > 0; `null` for empty buckets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_rate: Option<f64>,
}

/// Whole-window execution count for one verdict value (or `null` for unfinished).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyVerdictCount {
    /// Verdict spelling, or `null` for unfinished rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    /// Authorized execution count.
    pub count: u64,
}

/// Ranked Verifier summary row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyRankedVerifier {
    /// Verifier Card UID.
    pub verifier_card_uid: String,
    /// Resolved Verifier Card name (when readable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_name: Option<String>,
    /// Resolved Verifier Card version (when readable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_version: Option<String>,
    /// Total executions for this Verifier.
    pub total: u64,
    /// Failed or errored executions for this Verifier.
    pub failed: u64,
}

/// Response body for `POST /v1/tenants/{tenantKey}/verification/summary`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifySummaryResponse {
    /// Resolved SQL bucket interval label (for example `"5 minutes"`).
    pub interval: String,
    /// Bucket width in milliseconds.
    pub interval_ms: i64,
    /// Synchronized timeline buckets (empty when `timeline` was not requested or failed).
    #[serde(default)]
    pub buckets: Vec<VerifyBucketPoint>,
    /// Section problem when timeline aggregation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buckets_problem: Option<WyrdProblem>,
    /// Whole-window verdict totals.
    #[serde(default)]
    pub verdicts: Vec<VerifyVerdictCount>,
    /// Total authorized executions across the window (absent if verdicts failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_executions: Option<u64>,
    /// Section problem when verdict aggregation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdicts_problem: Option<WyrdProblem>,
    /// Ranked Verifier counts with batched Card labels.
    #[serde(default)]
    pub top_verifiers: Vec<VerifyRankedVerifier>,
    /// Section problem when ranked Verifier aggregation failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_verifiers_problem: Option<WyrdProblem>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/verification/values`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifyValuesRequest {
    /// Inclusive UTC start bound (`[from, to)`).
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound (`[from, to)`).
    pub to: DateTime<Utc>,
    /// Shared filters and optional `where_sql` (each field omits only its own structured selection).
    #[serde(default)]
    pub filters: VerifyFilter,
    /// Explicitly requested facet fields.
    pub fields: Vec<VerifyFacetField>,
    /// Optional case-insensitive value substring filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Maximum values per field (defaults to 10, max 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Optional per-field opaque continuation cursors keyed by field name.
    #[serde(default)]
    pub cursors: BTreeMap<String, String>,
}

/// One value bucket returned for a Verify facet field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyFacetBucket {
    /// Raw facet value (`"__null__"` for unfinished verdicts).
    pub value: String,
    /// Optional human-readable display label (for example resolved Verifier name@version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Authorized execution count for this value.
    pub count: u64,
}

/// Result for one requested Verify facet field, with an independent section problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyFacetResult {
    /// Requested facet field.
    pub field: VerifyFacetField,
    /// Top matching values ordered by count descending, value ascending.
    #[serde(default)]
    pub values: Vec<VerifyFacetBucket>,
    /// Opaque continuation cursor if more values exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Independent section problem if this facet read failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<WyrdProblem>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/verification/values`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerifyValuesResponse {
    /// One entry per requested field in request order.
    pub facets: Vec<VerifyFacetResult>,
}

/// Typed query parameters for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}`
/// and `/details` supporting optional pinned `result_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct ExecutionInspectionQuery {
    /// Optional pinned result ID; when supplied, the server verifies that
    /// `(execution_id, result_id)` matches the retained selected result and
    /// never substitutes a newer or abandoned result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
}

/// Typed response for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/inputs/{slot}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionInputSlotResponse {
    /// Execution identifier.
    pub execution_id: String,
    /// Selected slot name.
    pub slot: String,
    /// Recorded accepted input payload for this slot only.
    pub value: serde_json::Value,
}

/// One pinned member of an execution's group/session source slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionGroupMemberItem {
    /// Zero-based position in the recorded slot selection.
    pub ordinal: u32,
    /// Member execution identifier.
    #[cfg_attr(feature = "server", schema(value_type = String))]
    pub execution_id: ExecutionId,
    /// Recorded selected result identifier at group evaluation (`null` when none was visible).
    #[serde(default)]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub result_id: Option<VerificationResultId>,
    /// Recorded lifecycle status when the pinned result is readable (`null` otherwise).
    #[serde(default)]
    pub status: Option<String>,
    /// Recorded verdict when the pinned result is readable (`null` otherwise).
    #[serde(default)]
    pub verdict: Option<String>,
}

/// Query parameters for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/group-members`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct ExecutionGroupMembersQuery {
    /// Source slot name whose pinned member IDs are paged.
    pub slot: String,
    /// Zero-based member offset (defaults to 0).
    #[serde(default)]
    pub offset: u32,
    /// Page size (defaults to 50, max 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Typed page of pinned group/session members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionGroupMemberPage {
    /// Source slot name.
    pub slot: String,
    /// Zero-based offset of the first returned item.
    pub offset: u32,
    /// Total pinned members recorded in the source snapshot.
    pub total: u64,
    /// Ordered member slice for this page.
    pub items: Vec<ExecutionGroupMemberItem>,
    /// Optional status-read problem while preserving pinned IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<WyrdProblem>,
}

/// Query parameters for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/drift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema, utoipa::IntoParams))]
#[serde(deny_unknown_fields)]
pub struct ExecutionDriftQuery {
    /// Requirement identifier whose drift feature scores are returned.
    pub requirement: String,
    /// Optional pinned result ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
}

/// One historical drift point for the same binding (oldest first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionDriftPoint {
    /// Historical execution identifier.
    pub execution_id: String,
    /// Selected result completion timestamp.
    pub ended_at: DateTime<Utc>,
    /// Observed drift window start, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_start: Option<String>,
    /// Observed drift window end, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_end: Option<String>,
    /// Per-feature recorded drift score (`null` when inconclusive or absent).
    pub scores: BTreeMap<String, Option<f64>>,
}

/// Typed response for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/drift`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionDriftHistoryResponse {
    /// Requirement identifier.
    pub requirement: String,
    /// Selected execution's drift window start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_start: Option<String>,
    /// Selected execution's drift window end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_end: Option<String>,
    /// Up to 30 preceding selected results from the same binding, oldest first.
    pub history: Vec<ExecutionDriftPoint>,
}

/// Typed response for `GET /v1/tenants/{tenantKey}/verification/executions/{execution_id}/review`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionReviewAssociationResponse {
    /// Execution identifier.
    pub execution_id: String,
    /// Repository Card name or identifier.
    pub repository: String,
    /// Provider host of the reviewed pull request, such as `github.com`.
    pub host: String,
    /// Stable provider id of the pull request's base repository.
    pub repository_id: String,
    /// Pinned pull-request review generation.
    pub generation: String,
    /// Pull request number when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// Head commit SHA when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

/// Bounded UTF-8 text preview of one single-file publication (`<= 65,536` bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ExecutionPublicationTextResponse {
    /// Relative path of the previewed file.
    pub path: String,
    /// Exact UTF-8 text content.
    pub text: String,
    /// Byte length of the previewed file.
    pub size_bytes: u64,
}
