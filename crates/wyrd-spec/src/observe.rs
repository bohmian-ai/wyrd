//! Typed Observe, Trace detail, and Home Services wire contracts.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::WyrdProblem;
use crate::vala::api::QueryParam;

/// Default page size for Observe lists (Logs, Traces, Spans, Metric points).
pub const OBSERVE_PAGE_DEFAULT: u32 = 50;
/// Maximum page size for Observe lists.
pub const OBSERVE_PAGE_MAX: u32 = 200;
/// Maximum spans returned per Trace detail page.
pub const TRACE_DETAIL_PAGE_MAX: u32 = 10_000;
/// Maximum named Services returned by Home Services.
pub const HOME_SERVICES_MAX: usize = 12;

/// Sort direction for Observe signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObserveSortDirection {
    /// Ascending order.
    Asc,
    /// Descending order.
    Desc,
}

/// Sort fields for Traces and Spans lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObserveTraceSortField {
    /// Start timestamp (`start_time_unix_nano`).
    StartTime,
    /// Duration (`duration_nano`).
    Duration,
}

/// Observe signal target for shared facets and attribute discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObserveSignalKind {
    /// `bifrost.logs.records`.
    Logs,
    /// `bifrost.traces.spans` (trace-level population).
    Traces,
    /// `bifrost.traces.spans` (span-level population).
    Spans,
    /// `bifrost.metrics.points`.
    Metrics,
}

/// Shared structured filter and optional `where_sql` across Observe endpoints.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveFilter {
    /// Structured service names (OR within field).
    #[serde(default)]
    pub services: Vec<String>,
    /// Structured deployment environments.
    #[serde(default)]
    pub environments: Vec<String>,
    /// Structured status codes/labels (`OK`, `ERROR`, `UNSET`, or numeric codes).
    #[serde(default)]
    pub statuses: Vec<String>,
    /// Structured log severities (`TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR`, `FATAL`).
    #[serde(default)]
    pub severities: Vec<String>,
    /// Structured span operation names.
    #[serde(default)]
    pub operations: Vec<String>,
    /// Structured span kinds (`INTERNAL`, `SERVER`, `CLIENT`, `PRODUCER`, `CONSUMER`).
    #[serde(default)]
    pub span_kinds: Vec<String>,
    /// Structured GenAI request model names (`gen_ai_request_model`).
    #[serde(default)]
    pub gen_ai_models: Vec<String>,
    /// Structured HTTP request methods (`http_request_method`).
    #[serde(default)]
    pub http_methods: Vec<String>,
    /// Exact trace ID hex lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Exact span ID hex lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// Minimum duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration_ms: Option<i64>,
    /// Maximum duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<i64>,
    /// Optional bounded SQL `WHERE` predicate compiled against the signal schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_sql: Option<String>,
}

/// Named Overview section (8 independent sections).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObserveOverviewSectionKind {
    /// Requests per bucket.
    Requests,
    /// Error rate per bucket.
    ErrorRate,
    /// p50/p95/p99 latency per bucket.
    Latency,
    /// Trace & span totals.
    TraceTotals,
    /// Log & error log totals.
    LogTotals,
    /// Top observed services.
    Services,
    /// Distinct observed service count.
    ServiceCount,
    /// Recent error spans/failures.
    Failures,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/overview/section`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveOverviewSectionRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Named Overview section to compute.
    pub section: ObserveOverviewSectionKind,
    /// Optional service/environment filter.
    #[serde(default)]
    pub filters: ObserveFilter,
}

/// One time-series bucket for the Overview `requests` section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveOverviewCountBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Operation/request count (`0` when empty).
    pub count: u64,
    /// Error operation count (`0` when empty).
    pub errors: u64,
}

/// One time-series bucket for the Overview `error_rate` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveOverviewErrorRateBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Operation/request count (`0` when empty).
    pub count: u64,
    /// Error operation count (`0` when empty).
    pub errors: u64,
    /// Error rate in percentage points (`100.0 * errors / count`; `null` when `count == 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_rate: Option<f64>,
}

/// One time-series bucket for the Overview `latency` section.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveOverviewLatencyBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Approximate p50 latency in ms (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    /// Approximate p95 latency in ms (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
    /// Approximate p99 latency in ms (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ms: Option<f64>,
}

/// Closed section-specific response body for
/// `POST /v1/tenants/{tenantKey}/observe/overview/section`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "section", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObserveOverviewSectionResponse {
    /// Requests and error counts per bucket.
    Requests {
        /// Resolved SQL bucket interval label.
        interval: String,
        /// Bucket width in milliseconds.
        interval_ms: i64,
        /// Synchronized request count buckets.
        buckets: Vec<ObserveOverviewCountBucket>,
    },
    /// Error rate percentage points per bucket.
    ErrorRate {
        /// Resolved SQL bucket interval label.
        interval: String,
        /// Bucket width in milliseconds.
        interval_ms: i64,
        /// Synchronized error rate buckets.
        buckets: Vec<ObserveOverviewErrorRateBucket>,
    },
    /// Approximate p50/p95/p99 latency in milliseconds per bucket.
    Latency {
        /// Resolved SQL bucket interval label.
        interval: String,
        /// Bucket width in milliseconds.
        interval_ms: i64,
        /// Synchronized latency percentile buckets.
        buckets: Vec<ObserveOverviewLatencyBucket>,
    },
    /// Whole-window trace, span, and error span totals.
    TraceTotals {
        /// Distinct trace count.
        traces: u64,
        /// Total span count.
        spans: u64,
        /// Total error span count.
        errors: u64,
    },
    /// Whole-window log and error log totals.
    LogTotals {
        /// Total log record count.
        logs: u64,
        /// Total error/fatal log record count.
        errors: u64,
    },
    /// Distinct observed nonempty service count.
    ServiceCount {
        /// Distinct service count.
        services: u64,
    },
    /// Ranked observed service summaries.
    Services {
        /// Top observed services ordered by errors desc, operations desc, name asc.
        services: Vec<HomeServiceSummary>,
    },
    /// Recent failing spans.
    Failures {
        /// Recent error span summaries.
        failures: Vec<ObserveSpanRow>,
    },
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/overview/selectors`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveOverviewSelectorsRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/overview/selectors`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveOverviewSelectorsResponse {
    /// Observed service names in the range.
    pub services: Vec<String>,
    /// Observed deployment environments in the range.
    pub environments: Vec<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/logs/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveLogsSearchRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Structured filters and optional `where_sql`.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Sort direction on timestamp (defaults to `desc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<ObserveSortDirection>,
    /// Page size (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One log summary row returned by `observe/logs/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveLogRow {
    /// Stable row identifier (`wyrd_row_id` or tie key).
    pub row_id: String,
    /// Exact log timestamp in UTC.
    pub timestamp: DateTime<Utc>,
    /// Lossless nanosecond timestamp string.
    pub time_unix_nano: String,
    /// Severity text (`INFO`, `WARN`, `ERROR`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_text: Option<String>,
    /// Numeric OTel severity number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity_number: Option<i32>,
    /// Recorded Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Truncated or summary body text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// Correlated trace ID hex, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Correlated span ID hex, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/logs/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveLogsSearchResponse {
    /// Ordered authorized log rows on this page.
    pub items: Vec<ObserveLogRow>,
    /// Opaque cursor for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/logs/timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveLogsTimelineRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Structured filters and optional `where_sql`.
    #[serde(default)]
    pub filters: ObserveFilter,
}

/// One bucket of the severity-grouped log timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveLogTimelineBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Total logs in this bucket.
    pub total: u64,
    /// Counts keyed by normalized severity (`TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR`, `FATAL`, `UNSET`).
    pub by_severity: BTreeMap<String, u64>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/logs/timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveLogsTimelineResponse {
    /// Resolved SQL bucket interval label.
    pub interval: String,
    /// Bucket width in milliseconds.
    pub interval_ms: i64,
    /// Whole-window log count.
    pub total: u64,
    /// Severity-grouped timeline buckets.
    pub buckets: Vec<ObserveLogTimelineBucket>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/logs/detail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveLogDetailRequest {
    /// Exact log row identifier.
    pub row_id: String,
    /// Exact log timestamp in UTC (for partition pruning).
    pub timestamp: DateTime<Utc>,
}

/// Full authorized log record returned by `observe/logs/detail`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveLogDetailResponse {
    /// Summary fields.
    pub row: ObserveLogRow,
    /// Authorized attributes JSON (omitted/empty if caller lacks sensitive attribute access).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<serde_json::Value>,
    /// Authorized resource attributes JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_attributes: Option<serde_json::Value>,
    /// Scope name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_name: Option<String>,
    /// Correlated execution/run/subject metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Correlated subject Card UID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_card_uid: Option<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/traces/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveTracesSearchRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Structured filters and optional `where_sql` (all conjuncts must hold on one span starting in range).
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Sort column (`start_time` or `duration`; defaults to `start_time`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<ObserveTraceSortField>,
    /// Sort direction (defaults to `desc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<ObserveSortDirection>,
    /// Page size (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One trace summary row globally ordered by whole-trace start or duration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveTraceRow {
    /// Hex trace identifier.
    pub trace_id: String,
    /// Whole-trace earliest start timestamp (including authorized spans outside the search window).
    pub start_time: DateTime<Utc>,
    /// Lossless start timestamp in nanoseconds.
    pub start_time_unix_nano: String,
    /// Whole-trace duration in milliseconds (`max(end) - min(start)` across authorized spans).
    pub duration_ms: f64,
    /// Whole-trace duration in nanoseconds.
    pub duration_nano: i64,
    /// Root or earliest span operation name.
    pub root_name: String,
    /// Root or earliest span service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_service: Option<String>,
    /// Total authorized spans in this trace.
    pub span_count: u64,
    /// Spans in this trace that matched the search filter inside `[from, to)`.
    pub matching_span_count: u64,
    /// Error spans in this trace.
    pub error_count: u64,
    /// Distinct services observed in this trace.
    #[serde(default)]
    pub services: Vec<String>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/traces/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveTracesSearchResponse {
    /// Ordered authorized trace rows on this page.
    pub items: Vec<ObserveTraceRow>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/spans/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveSpansSearchRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Structured filters and optional `where_sql`.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Sort column (`start_time` or `duration`; defaults to `start_time`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<ObserveTraceSortField>,
    /// Sort direction (defaults to `desc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<ObserveSortDirection>,
    /// Page size (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One matching span row returned by `observe/spans/search` or Overview failures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveSpanRow {
    /// Hex trace identifier.
    pub trace_id: String,
    /// Hex span identifier.
    pub span_id: String,
    /// Hex parent span identifier when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    /// Span operation name.
    pub name: String,
    /// Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// OTel span kind integer (`0`..`5`).
    pub kind: i32,
    /// OTel status code integer (`0`=UNSET, `1`=OK, `2`=ERROR).
    pub status_code: i32,
    /// Optional status message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// Start timestamp in UTC.
    pub start_time: DateTime<Utc>,
    /// Lossless start timestamp in nanoseconds.
    pub start_time_unix_nano: String,
    /// Duration in milliseconds.
    pub duration_ms: f64,
    /// Duration in nanoseconds.
    pub duration_nano: i64,
    /// Optional GenAI operation name semantic annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ai_operation_name: Option<String>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/spans/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveSpansSearchResponse {
    /// Ordered matching spans on this page.
    pub items: Vec<ObserveSpanRow>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/traces/summary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveTracesSummaryRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Shared filters and optional `where_sql`.
    #[serde(default)]
    pub filters: ObserveFilter,
}

/// One bucket of the Traces/Spans summary histogram & whole-trace percentiles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveTraceSummaryBucket {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Matching spans starting in this bucket (`0` when empty).
    pub span_count: u64,
    /// Matching error spans starting in this bucket (`0` when empty).
    pub error_count: u64,
    /// Whole-trace p50 duration in ms over qualifying traces in this bucket (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    /// Whole-trace p95 duration in ms (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
    /// Whole-trace p99 duration in ms (`null` when empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ms: Option<f64>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/traces/summary` (`<= 3` Bifrost statements).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveTracesSummaryResponse {
    /// Resolved SQL bucket interval label.
    pub interval: String,
    /// Bucket width in milliseconds.
    pub interval_ms: i64,
    /// Whole-window matching span count.
    pub matching_spans: u64,
    /// Whole-window distinct qualifying trace count.
    pub matching_traces: u64,
    /// Whole-window matching error span count.
    pub error_spans: u64,
    /// Matching spans per minute across `[from, to)`.
    pub spans_per_minute: f64,
    /// Overall whole-trace p50 duration in ms (`null` when no qualifying traces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<f64>,
    /// Overall whole-trace p95 duration in ms (`null` when no qualifying traces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
    /// Overall whole-trace p99 duration in ms (`null` when no qualifying traces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p99_ms: Option<f64>,
    /// Synchronized buckets.
    pub buckets: Vec<ObserveTraceSummaryBucket>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/values`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveFacetValuesRequest {
    /// Target signal (`logs`, `traces`, `spans`, `metrics`).
    pub signal: ObserveSignalKind,
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Shared filters and optional `where_sql` (each field omits only its own structured selection).
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Requested facet field names (for example `service_name`, `severity_text`, `status_code`, `name`, `attributes.http.method`).
    pub fields: Vec<String>,
    /// Optional substring value filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Values per field (defaults to 10, max 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Optional per-field continuation cursors.
    #[serde(default)]
    pub cursors: BTreeMap<String, String>,
}

/// One counted facet value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveFacetValue {
    /// Raw value text.
    pub value: String,
    /// Matching record count.
    pub count: u64,
}

/// One facet field result with independent error reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveFacetSection {
    /// Requested field name.
    pub field: String,
    /// Counted values.
    #[serde(default)]
    pub values: Vec<ObserveFacetValue>,
    /// Opaque continuation cursor if more values exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Independent section problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<WyrdProblem>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/values`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveFacetValuesResponse {
    /// One section per requested field.
    pub facets: Vec<ObserveFacetSection>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/attributes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveAttributeKeysRequest {
    /// Target signal.
    pub signal: ObserveSignalKind,
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Optional substring filter on attribute name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Maximum keys returned (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One discovered custom attribute key and all observed native OTel value types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveAttributeKey {
    /// Exact attribute key (preserving dotted OTel names like `http.method`).
    pub key: String,
    /// Source Variant column (`attributes` or `resource_attributes`).
    pub column: String,
    /// All observed native OTel value types (`string`, `int`, `double`, `bool`, `array`, `object`).
    pub value_types: Vec<String>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/attributes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveAttributeKeysResponse {
    /// Discovered keys ordered lexically.
    pub keys: Vec<ObserveAttributeKey>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/metrics/names`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveMetricNamesRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Optional filters.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Optional metric name substring search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Maximum names returned (defaults to 100, max 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Complete compatible metric measurement identity.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveMetricIdentity {
    /// Metric name.
    pub metric_name: String,
    /// Recorded metric kind (`gauge`, `sum`, `histogram`, `exponential_histogram`, `summary`).
    pub metric_type: String,
    /// Recorded unit string, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Normalized aggregation temporality (`cumulative`, `delta`, `unspecified`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporality: Option<String>,
    /// Monotonicity flag for sum metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_monotonic: Option<bool>,
}

/// Closed metric aggregation operations supported by Observe Metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObserveMetricAggregation {
    /// Arithmetic or weighted average.
    Avg,
    /// Total sum over the bucket.
    Sum,
    /// Minimum observed value (scalar metrics only).
    Min,
    /// Maximum observed value (scalar metrics only).
    Max,
    /// 50th percentile.
    P50,
    /// 95th percentile.
    P95,
    /// 99th percentile.
    P99,
}

/// One discovered metric identity with recorded point count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricNameEntry {
    /// Metric name.
    pub metric_name: String,
    /// Metric kind (`gauge`, `sum`, `histogram`, `exponential_histogram`, `summary`).
    pub metric_type: String,
    /// Unit string, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Normalized aggregation temporality (`cumulative`, `delta`, `unspecified`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporality: Option<String>,
    /// Monotonicity flag for sum metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_monotonic: Option<bool>,
    /// Recorded point count in range.
    pub point_count: u64,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/metrics/names`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricNamesResponse {
    /// Discovered metric identities.
    pub items: Vec<ObserveMetricNameEntry>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/metrics/points`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveMetricPointsRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Optional metric name filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_name: Option<String>,
    /// Optional exact metric identity constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ObserveMetricIdentity>,
    /// Optional filters.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Page size (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Decimal-string serde codec for optional 64-bit signed integers so values
/// above JavaScript's IEEE-754 safe integer range survive JSON serialization
/// through the browser SPA without precision loss.
mod opt_i64_decimal {
    use serde::{Deserialize, Deserializer, Serializer, de};

    /// Serialize an optional `i64` as a base-10 string or JSON `null`.
    ///
    /// # Errors
    /// Returns any serialization error reported by `serializer`.
    #[expect(
        clippy::ref_option,
        reason = "serde's serialize_with passes the field by reference"
    )]
    pub fn serialize<S>(value: &Option<i64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            Some(n) => serializer.serialize_some(&n.to_string()),
            None => serializer.serialize_none(),
        }
    }

    /// Deserialize an optional base-10 string (or JSON `null`) into `Option<i64>`.
    ///
    /// # Errors
    /// Returns a deserialization error when the input is neither `null` nor a
    /// valid base-10 signed 64-bit integer string.
    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Option::<String>::deserialize(deserializer)?;
        raw.map(|text| text.parse::<i64>().map_err(de::Error::custom))
            .transpose()
    }
}

/// One recorded metric point row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricPointRow {
    /// Recorded row identifier (`wyrd_row_id`).
    pub row_id: String,
    /// Recorded series identifier (`series_id`).
    pub series_id: String,
    /// Exact timestamp in UTC.
    pub timestamp: DateTime<Utc>,
    /// Lossless nanosecond timestamp string.
    pub time_unix_nano: String,
    /// Metric name.
    pub metric_name: String,
    /// Metric kind.
    pub metric_type: String,
    /// Normalized aggregation temporality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporality: Option<String>,
    /// Monotonicity flag for sum metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_monotonic: Option<bool>,
    /// Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// Unit string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Exact recorded 64-bit integer value serialized as a lossless decimal string.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_i64_decimal"
    )]
    #[schemars(with = "Option<String>")]
    #[cfg_attr(feature = "server", schema(value_type = Option<String>))]
    pub int_value: Option<i64>,
    /// Recorded floating-point value when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub double_value: Option<f64>,
    /// Convenience numeric value (`double_value`, `int_value` cast, or `histogram_sum`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// Histogram observation count when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub histogram_count: Option<u64>,
    /// Histogram sum when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub histogram_sum: Option<f64>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/metrics/points`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricPointsResponse {
    /// Ordered metric points on this page.
    pub items: Vec<ObserveMetricPointRow>,
    /// Opaque continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/metrics/series`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveMetricSeriesRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Metric name to plot.
    pub metric_name: String,
    /// Optional exact metric identity constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ObserveMetricIdentity>,
    /// Optional filters.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Optional ordered grouping keys (for example `service_name` or attribute keys).
    #[serde(default)]
    pub group_by: Vec<String>,
    /// Optional aggregation function (defaults to `avg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregation: Option<ObserveMetricAggregation>,
}

/// One plotted point of a metric time series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricSeriesPoint {
    /// Inclusive UTC bucket start.
    pub bucket_start: DateTime<Utc>,
    /// Aggregated value (`null` for gaps with no samples).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
}

/// One plotted metric series.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricSeries {
    /// Stable human-readable series label.
    pub label: String,
    /// Exact nullable typed group key-value pairs for this series.
    #[serde(default)]
    pub group_values: BTreeMap<String, QueryParam>,
    /// Ordered bucketed points.
    pub points: Vec<ObserveMetricSeriesPoint>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/metrics/series`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricSeriesResponse {
    /// Metric name.
    pub metric_name: String,
    /// Metric type.
    pub metric_type: String,
    /// Unit string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Normalized aggregation temporality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temporality: Option<String>,
    /// Monotonicity flag for sum metrics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_monotonic: Option<bool>,
    /// Effective aggregation applied to produce these series.
    pub effective_aggregation: ObserveMetricAggregation,
    /// Resolved SQL bucket interval label.
    pub interval: String,
    /// Bucket width in milliseconds.
    pub interval_ms: i64,
    /// Whether series exceeded the 20-series limit and was capped to top 10.
    pub truncated: bool,
    /// Plotted series.
    pub series: Vec<ObserveMetricSeries>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/metrics/group-keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveMetricGroupKeysRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Metric name.
    pub metric_name: String,
    /// Optional exact metric identity constraint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ObserveMetricIdentity>,
    /// Optional filters.
    #[serde(default)]
    pub filters: ObserveFilter,
    /// Optional substring search on key name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    /// Maximum keys returned (defaults to 50, max 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/metrics/group-keys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ObserveMetricGroupKeysResponse {
    /// Available grouping keys for the selected metric.
    pub keys: Vec<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/observe/traces/{trace_id}/spans`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TraceSpansPageRequest {
    /// Optional incoming search start bound (used for match highlighting only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_from: Option<DateTime<Utc>>,
    /// Optional incoming search end bound (used for match highlighting only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight_to: Option<DateTime<Utc>>,
    /// Optional incoming search filters (used for match highlighting only).
    #[serde(default)]
    pub highlight_filters: ObserveFilter,
    /// Maximum span summaries per page (defaults to 10,000, max 10,000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation cursor ordered by `(start_time_unix_nano, span_id)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// One lightweight span summary for Trace waterfall, tree, and graph views.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceSpanSummary {
    /// Hex trace identifier.
    pub trace_id: String,
    /// Hex span identifier.
    pub span_id: String,
    /// Hex parent span identifier when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    /// Span operation name.
    pub name: String,
    /// Service name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    /// OTel span kind integer.
    pub kind: i32,
    /// OTel status code integer.
    pub status_code: i32,
    /// Optional status message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// Start timestamp in UTC.
    pub start_time: DateTime<Utc>,
    /// Lossless start timestamp in nanoseconds.
    pub start_time_unix_nano: String,
    /// Lossless end timestamp in nanoseconds.
    pub end_time_unix_nano: String,
    /// Duration in nanoseconds.
    pub duration_nano: i64,
    /// Duration in milliseconds.
    pub duration_ms: f64,
    /// Whether this span matched the incoming search window and predicate.
    pub matched: bool,
    /// Optional GenAI operation semantic tag (`chat`, `embeddings`, `execute_tool`, `invoke_agent`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ai_operation_name: Option<String>,
    /// Optional GenAI model name annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gen_ai_request_model: Option<String>,
    /// Optional HTTP method annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_method: Option<String>,
    /// Optional DB system annotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_system: Option<String>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/observe/traces/{trace_id}/spans`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceSpansPageResponse {
    /// Hex trace identifier.
    pub trace_id: String,
    /// Authoritative whole-trace earliest start instant across authorized spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_start_time: Option<DateTime<Utc>>,
    /// Authoritative whole-trace latest end instant across authorized spans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_end_time: Option<DateTime<Utc>>,
    /// Lossless whole-trace start timestamp in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_start_time_unix_nano: Option<String>,
    /// Lossless whole-trace end timestamp in nanoseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_end_time_unix_nano: Option<String>,
    /// Ordered span summaries (`start_time_unix_nano ASC, span_id ASC`).
    pub items: Vec<TraceSpanSummary>,
    /// Opaque continuation cursor when more spans remain (`true` => partial coverage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Full authorized span detail returned by `GET /v1/tenants/{tenantKey}/observe/traces/{trace_id}/spans/{span_id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceSpanDetailResponse {
    /// Summary fields for this span.
    pub summary: TraceSpanSummary,
    /// Authorized span attributes JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<serde_json::Value>,
    /// Authorized resource attributes JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_attributes: Option<serde_json::Value>,
    /// Span events JSON array.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<serde_json::Value>,
    /// Span links JSON array.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<serde_json::Value>,
    /// Instrumentation scope name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_name: Option<String>,
    /// Correlated execution/run/subject metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Correlated subject Card UID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_card_uid: Option<String>,
}

/// Request body for `POST /v1/tenants/{tenantKey}/analytics/home/services`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HomeServicesRequest {
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
}

/// One observed Service ranked by errors desc, operations desc, name asc.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct HomeServiceSummary {
    /// Recorded Service name.
    pub service_name: String,
    /// Total operation spans (`kind IN (2, 5) OR parent_span_id IS NULL`).
    pub operations: u64,
    /// Total ERROR operation spans (`status_code = 2`).
    pub errors: u64,
    /// Error percentage (`100.0 * errors / operations`).
    pub error_percent: f64,
    /// Approximate p95 duration in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<f64>,
    /// Optional resolved Service Card UID/version metadata when present in registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_card_uid: Option<String>,
}

/// Operations-per-bucket trend for one ranked Service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct HomeServiceTrend {
    /// Service name.
    pub service_name: String,
    /// Operation counts aligned to `bucket_starts` (`0` for empty buckets).
    pub counts: Vec<u64>,
}

/// Response body for `POST /v1/tenants/{tenantKey}/analytics/home/services`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct HomeServicesResponse {
    /// Resolved SQL bucket interval label.
    pub interval: String,
    /// Bucket width in milliseconds.
    pub interval_ms: i64,
    /// Ordered ranked Services (up to 12).
    pub services: Vec<HomeServiceSummary>,
    /// Aligned UTC bucket start instants for `trends`.
    #[serde(default)]
    pub bucket_starts: Vec<DateTime<Utc>>,
    /// Per-service bucketed trends (omitted/empty when `services` is empty or trend read failed).
    #[serde(default)]
    pub trends: Vec<HomeServiceTrend>,
    /// Independent trend failure while preserving ranked `services`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trends_problem: Option<WyrdProblem>,
    /// Canonical SQL for Open in Query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executed_sql: Option<String>,
    /// Ordered positional binds for `executed_sql`.
    #[serde(default)]
    pub executed_params: Vec<QueryParam>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Proves 64-bit integer metric values serialize and deserialize as lossless
    /// decimal strings so values above `2^53 - 1` survive JavaScript JSON parsing.
    ///
    /// # Panics
    /// Panics if serialization omits quotes or round-trip loses precision.
    #[test]
    fn metric_point_int_value_serializes_as_lossless_decimal_string() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .expect("valid instant")
            .with_timezone(&Utc);
        let row = ObserveMetricPointRow {
            row_id: "00112233".to_owned(),
            series_id: "series-1".to_owned(),
            timestamp: now,
            time_unix_nano: "1796083200000000000".to_owned(),
            metric_name: "requests".to_owned(),
            metric_type: "sum".to_owned(),
            temporality: Some("cumulative".to_owned()),
            is_monotonic: Some(true),
            service_name: Some("api".to_owned()),
            unit: Some("1".to_owned()),
            int_value: Some(i64::MAX),
            double_value: None,
            value: None,
            histogram_count: None,
            histogram_sum: None,
        };
        let encoded = serde_json::to_value(&row).expect("serialize");
        assert_eq!(
            encoded["int_value"],
            serde_json::json!(i64::MAX.to_string())
        );
        let decoded: ObserveMetricPointRow = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded.int_value, Some(i64::MAX));
    }

    /// Proves [`ObserveOverviewSectionResponse`] refuses unknown JSON fields.
    ///
    /// # Panics
    /// Panics if an extra field is accepted.
    #[test]
    fn overview_section_response_rejects_unknown_fields() {
        let payload = serde_json::json!({
            "section": "service_count",
            "services": 3,
            "extra": true
        });
        assert!(serde_json::from_value::<ObserveOverviewSectionResponse>(payload).is_err());
    }
}
