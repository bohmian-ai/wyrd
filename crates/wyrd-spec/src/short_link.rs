//! Tenant-scoped investigation short-link wire contracts.
//!
//! Only explicit Share actions persist a short link. Links carry strictly
//! typed, closed, route-specific navigation state and pinned saved-asset
//! revisions — never arbitrary JSON, credentials, result snapshots, or inline
//! private definitions.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::analytics::ResolvedRange;
use crate::observe::{
    ObserveFilter, ObserveLogDetailRequest, ObserveMetricAggregation, ObserveMetricIdentity,
    ObserveSortDirection, ObserveTraceSortField,
};
use crate::verification::PublicationName;
use crate::verification::execution::Producer;

/// Default fixed expiry for newly created short links: 30 days in seconds.
pub const DEFAULT_SHORT_LINK_TTL_SECS: i64 = 30 * 24 * 60 * 60;

/// Maximum serialized byte size accepted for a short-link target payload.
pub const MAX_SHORT_LINK_STATE_BYTES: usize = 32_768;

/// Internal console route categories permitted in a shared short link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ShortLinkRouteKind {
    /// Verify search board (`/t/{tenantKey}/verify`).
    Verify,
    /// Observe signal explorer (`/t/{tenantKey}/observe`).
    Observe,
    /// Trace detail waterfall/tree/graph (`/t/{tenantKey}/observe/traces/{traceId}`).
    Trace,
    /// Execution inspection detail (`/t/{tenantKey}/verify/executions/{executionId}`).
    Execution,
    /// Workspace Home (`/t/{tenantKey}`).
    Home,
    /// SQL Workbench (`/t/{tenantKey}/query`).
    Query,
    /// Saved dashboard (`/t/{tenantKey}/dashboards/{dashboardId}`).
    Dashboard,
}

impl ShortLinkRouteKind {
    /// Stable storage and wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Observe => "observe",
            Self::Trace => "trace",
            Self::Execution => "execution",
            Self::Home => "home",
            Self::Query => "query",
            Self::Dashboard => "dashboard",
        }
    }

    /// Parse from the database `route_kind` column.
    #[must_use]
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "verify" => Some(Self::Verify),
            "observe" => Some(Self::Observe),
            "trace" => Some(Self::Trace),
            "execution" => Some(Self::Execution),
            "home" => Some(Self::Home),
            "query" => Some(Self::Query),
            "dashboard" => Some(Self::Dashboard),
            _ => None,
        }
    }
}

/// Closed navigation state for a shared Verify board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifyShortLinkState {
    /// Inclusive UTC start bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Exclusive UTC end bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
    /// Committed SQL WHERE filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_sql: Option<String>,
    /// Removable Service scope chip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Selected execution statuses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<String>,
    /// Selected verdicts (including `"__null__"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verdicts: Vec<String>,
    /// Selected Verifier Card UIDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifiers: Vec<String>,
    /// Selected repositories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<String>,
    /// Selected subject names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<String>,
    /// Selected Run IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<String>,
    /// Selected Group IDs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Selected pull requests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<String>,
    /// Sort field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Sort direction (`asc` / `desc`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Optional grouping key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    /// Expanded facet fields (explicit empty list preserves closed facets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Vec<String>>,
    /// Whether the facet rail is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_open: Option<bool>,
}

/// Closed navigation state for a shared Observe explorer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ObserveShortLinkState {
    /// Active signal tab (`overview`, `logs`, `traces`, `spans`, `metrics`, `rum`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<String>,
    /// Inclusive UTC start bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Exclusive UTC end bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
    /// Committed SQL WHERE filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_sql: Option<String>,
    /// Selected services.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// Selected deployment environments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub environments: Vec<String>,
    /// Selected log severities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub severities: Vec<String>,
    /// Selected span statuses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<String>,
    /// Selected span kinds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<String>,
    /// Selected span operation names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operations: Vec<String>,
    /// Selected GenAI request models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gen_ai_models: Vec<String>,
    /// Selected HTTP request methods.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub http_methods: Vec<String>,
    /// Exact trace ID filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    /// Exact span ID filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// Minimum duration filter in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration_ms: Option<i64>,
    /// Maximum duration filter in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<i64>,
    /// Selected metric name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric: Option<String>,
    /// Optional exact metric identity constraints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metric_identity: Option<ObserveMetricIdentity>,
    /// Ordered metric grouping keys.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_by: Vec<String>,
    /// Selected metric aggregation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregation: Option<ObserveMetricAggregation>,
    /// Sort field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    /// Sort direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    /// Active page continuation cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Selected log record coordinates for exact log detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<ObserveLogDetailRequest>,
    /// Expanded facet fields (explicit empty list preserves closed facets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Vec<String>>,
    /// Whether the facet rail is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_open: Option<bool>,
    /// Column ordering for Logs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cols: Vec<String>,
    /// Whether table cell wrapping is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap: Option<bool>,
    /// Selected RUM application name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_app: Option<String>,
    /// Active RUM tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_tab: Option<String>,
    /// Selected RUM session UUID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_session: Option<String>,
    /// Selected RUM error message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_error: Option<String>,
    /// Selected RUM error type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_error_type: Option<String>,
    /// Opaque continuation cursor for RUM sessions or error groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_cursor: Option<String>,
    /// Opaque continuation cursor for RUM session timeline events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_event_cursor: Option<String>,
    /// Opaque continuation cursor for RUM error occurrences.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rum_occurrence_cursor: Option<String>,
}

/// Originating Observe signal tab for a shared Trace detail link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TraceOriginTab {
    /// Originated from the Observe Traces list.
    Traces,
    /// Originated from the Observe Spans list.
    Spans,
}

/// Closed presentation views supported by the Trace detail screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TraceViewKind {
    /// Virtualized span waterfall timeline.
    Waterfall,
    /// Hierarchical span tree.
    Tree,
    /// Service dependency graph.
    Graph,
}

/// Closed correlated log scope supported by the Trace detail screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TraceLogScope {
    /// Logs correlated to the whole trace window and trace identifier.
    Trace,
    /// Logs correlated to the exact selected span window, trace identifier, and span identifier.
    Span,
}

/// Originating Observe Traces/Spans search context preserved by a Trace link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TraceOriginState {
    /// Originating Observe signal tab (`traces` or `spans`).
    pub tab: TraceOriginTab,
    /// Inclusive UTC start bound.
    pub from: DateTime<Utc>,
    /// Exclusive UTC end bound.
    pub to: DateTime<Utc>,
    /// Originating Observe structured filters and optional `where_sql`.
    pub filters: ObserveFilter,
    /// Originating sort field.
    pub sort: ObserveTraceSortField,
    /// Originating sort direction.
    pub dir: ObserveSortDirection,
    /// Originating page cursor, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Expanded facet fields (explicit empty list preserves closed facets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<Vec<String>>,
    /// Whether the facet rail was open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_open: Option<bool>,
}

/// Closed navigation state for a shared Trace detail view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TraceShortLinkState {
    /// Required 32-character lowercase hex trace identifier.
    pub trace_id: String,
    /// Optional 16-character lowercase hex selected span identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    /// Active view (`waterfall`, `tree`, `graph`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<TraceViewKind>,
    /// Complete originating Observe search context (for span match highlighting and return navigation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<TraceOriginState>,
    /// Correlated log scope (`trace` or `span`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_scope: Option<TraceLogScope>,
    /// Selected correlated log record coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<ObserveLogDetailRequest>,
}

/// Closed detail tabs supported by execution inspection links.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ExecutionDetailTab {
    /// Overview summary, authored graph, and requirements.
    Overview,
    /// Paginated step invocations.
    Invocations,
    /// Paginated publications and exact preview.
    Publications,
    /// Accepted input slots.
    Inputs,
    /// Recorded group members.
    Group,
    /// Drift history.
    Drift,
    /// Pull-request review association.
    Review,
}

/// Exact selected publication coordinates persisted in an execution short link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecutionPublicationLinkSelection {
    /// Exact producer coordinates (step, optional item/iteration, positive attempt).
    pub producer: Producer,
    /// Logical publication name.
    pub name: PublicationName,
    /// Optional manifest-relative file path within a directory publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Closed navigation state for a shared Execution detail view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ExecutionShortLinkState {
    /// Required execution UUID.
    pub execution_id: Uuid,
    /// Optional pinned result UUID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<Uuid>,
    /// Active detail section.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<ExecutionDetailTab>,
    /// Selected requirement identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement: Option<String>,
    /// Selected invocation producer coordinates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation: Option<Producer>,
    /// Selected publication coordinates and optional directory file path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<ExecutionPublicationLinkSelection>,
    /// Selected code-review finding identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding: Option<String>,
    /// Selected input or group slot name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// Zero-based group member page offset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_offset: Option<u32>,
    /// Opaque continuation cursor for invocations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inv_cursor: Option<String>,
    /// Opaque continuation cursor for publications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pub_cursor: Option<String>,
    /// Opaque continuation cursor for finding feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_cursor: Option<String>,
}

/// Closed navigation state for a shared Home view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct HomeShortLinkState {
    /// Optional inclusive UTC start bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Optional exclusive UTC end bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
    /// Optional saved dashboard asset ID (reauthorized before disclosure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_id: Option<Uuid>,
    /// Optional pinned dashboard revision (requires `dashboard_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

/// Closed navigation state for a shared Query Workbench view.
///
/// Exclusive tagged union: a shared link carries either an inline SQL draft or
/// a pinned saved query/chart revision, never both and never neither.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueryShortLinkState {
    /// Unsaved SQL draft text.
    Draft {
        /// SQL draft text (must be non-empty).
        sql: String,
        /// Optional resolved absolute UTC range (`from < to`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<ResolvedRange>,
    },
    /// Saved query or chart asset at a pinned revision.
    Saved {
        /// Saved query/chart asset ID (reauthorized before disclosure).
        asset_id: Uuid,
        /// Pinned asset revision (`>= 1`).
        revision: u32,
        /// Optional resolved absolute UTC range (`from < to`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<ResolvedRange>,
    },
}

/// Closed navigation state for a shared Saved Dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct DashboardShortLinkState {
    /// Required saved dashboard asset UUID (reauthorized before disclosure).
    pub dashboard_id: Uuid,
    /// Required pinned dashboard revision (`>= 1`).
    pub revision: u32,
    /// Optional inclusive UTC start bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Optional exclusive UTC end bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
}

/// Closed, route-specific target payload carried by a shared short link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "route_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ShortLinkTarget {
    /// Verify investigation board.
    Verify(Box<VerifyShortLinkState>),
    /// Observe telemetry explorer.
    Observe(Box<ObserveShortLinkState>),
    /// Trace detail view.
    Trace(Box<TraceShortLinkState>),
    /// Execution detail view.
    Execution(Box<ExecutionShortLinkState>),
    /// Workspace Home.
    Home(HomeShortLinkState),
    /// SQL Workbench.
    Query(QueryShortLinkState),
    /// Pinned saved dashboard.
    Dashboard(DashboardShortLinkState),
}

impl ShortLinkTarget {
    /// Return the closed [`ShortLinkRouteKind`] matching this variant.
    #[must_use]
    pub const fn route_kind(&self) -> ShortLinkRouteKind {
        match self {
            Self::Verify(_) => ShortLinkRouteKind::Verify,
            Self::Observe(_) => ShortLinkRouteKind::Observe,
            Self::Trace(_) => ShortLinkRouteKind::Trace,
            Self::Execution(_) => ShortLinkRouteKind::Execution,
            Self::Home(_) => ShortLinkRouteKind::Home,
            Self::Query(_) => ShortLinkRouteKind::Query,
            Self::Dashboard(_) => ShortLinkRouteKind::Dashboard,
        }
    }
}

/// Request body for `POST /v1/tenants/{tenantKey}/short-links`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CreateShortLinkRequest {
    /// Closed route-specific navigation target to share.
    pub target: ShortLinkTarget,
}

/// Response body for `POST /v1/tenants/{tenantKey}/short-links`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CreateShortLinkResponse {
    /// Opaque tenant-local short-link identifier.
    pub link_id: String,
    /// Internal console route category.
    pub route_kind: ShortLinkRouteKind,
    /// PostgreSQL-derived creation timestamp.
    pub created_at: DateTime<Utc>,
    /// PostgreSQL-derived fixed expiry timestamp.
    pub expires_at: DateTime<Utc>,
}

/// Response body for `GET /v1/tenants/{tenantKey}/short-links/{link_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ResolvedShortLink {
    /// Opaque tenant-local short-link identifier.
    pub link_id: String,
    /// Internal console route category.
    pub route_kind: ShortLinkRouteKind,
    /// Closed route-specific navigation target authorized for the caller.
    pub target: ShortLinkTarget,
    /// PostgreSQL-derived creation timestamp.
    pub created_at: DateTime<Utc>,
    /// PostgreSQL-derived fixed expiry timestamp.
    pub expires_at: DateTime<Utc>,
}
