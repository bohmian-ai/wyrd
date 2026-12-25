//! Platform telemetry: the safe server-diagnostic projection and the
//! platform-only fleet metric and server-trace read contracts.
//!
//! A platform administrator explains fleet pressure from historical metrics a
//! deployment's Prometheus-compatible backend holds, and inspects sampled
//! `wyrd-server` traces the server self-collects under
//! [`crate::DataTenantId::SYSTEM_OWNER`]. Neither surface carries customer
//! content or tenant identity, and neither grants any tenant read.
//!
//! This module is the one policy owner of what a self-collected server span
//! may contain ([`DiagnosticPolicy`]). The tracing projection builds records
//! from it, the private peer ingress revalidates against it, and the platform
//! read DTOs are decoded through it, so the three can never disagree. The
//! policy is closed: a field or operation it does not name is omitted, and a
//! value outside its closed vocabulary is dropped rather than truncated.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::vala::ids::{SpanId, TraceId};

/// Version of the closed diagnostic projection every self-collected span
/// records as [`ATTR_PROJECTION_VERSION`]. A new field is a contract change
/// that raises this version.
pub const PROJECTION_VERSION: i64 = 1;

/// Largest encoded safe diagnostic record; a larger one is dropped and
/// counted, never truncated.
pub const RECORD_BYTES: usize = 4 * 1024;

/// Days a self-collected server span stays visible to platform reads.
///
/// Reads apply this window even when physical cleanup lags.
pub const RETENTION_DAYS: u32 = 7;

/// Span attribute recording [`PROJECTION_VERSION`].
pub const ATTR_PROJECTION_VERSION: &str = "wyrd.diagnostic.projection_version";
/// Span attribute recording the operation's [`Subsystem`].
pub const ATTR_SUBSYSTEM: &str = "wyrd.diagnostic.subsystem";
/// Span attribute recording the operation's closed outcome category.
pub const ATTR_OUTCOME: &str = "wyrd.diagnostic.outcome";
/// Span attribute recording a closed HTTP request method.
pub const ATTR_HTTP_METHOD: &str = "http.request.method";
/// Span attribute recording a registered numeric HTTP status.
pub const ATTR_HTTP_STATUS: &str = "http.response.status_code";
/// Span attribute recording a stable Wyrd error code.
pub const ATTR_ERROR_CODE: &str = "error.type";

/// Resource attribute naming the producing service, always
/// [`SERVER_SERVICE_NAME`].
pub const RESOURCE_SERVICE_NAME: &str = "service.name";
/// Resource attribute naming the server build version.
pub const RESOURCE_SERVICE_VERSION: &str = "service.version";
/// Resource attribute naming the server-generated replica identity.
pub const RESOURCE_REPLICA: &str = "service.instance.id";
/// Resource attribute naming the replica's closed server role.
pub const RESOURCE_ROLE: &str = "wyrd.server.role";

/// The one service name a self-collected span carries. It is stamped by the
/// writer from process boot metadata, never read from a forwarded attribute.
pub const SERVER_SERVICE_NAME: &str = "wyrd-server";

/// Instrumentation scope a self-collected span carries.
pub const DIAGNOSTIC_SCOPE: &str = "wyrd.server.diagnostics";

/// The Wyrd subsystem a registered server operation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Subsystem {
    /// The server's HTTP request edge.
    Http,
    /// Verification scheduling, execution and settlement.
    Verification,
    /// Gateway admission, routing and provider calls.
    Gateway,
    /// Bifrost Gate, Scribe, Oracle and Forge.
    Bifrost,
    /// OTLP ingest receivers.
    Otlp,
}

impl Subsystem {
    /// Stable wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Verification => "verification",
            Self::Gateway => "gateway",
            Self::Bifrost => "bifrost",
            Self::Otlp => "otlp",
        }
    }

    /// The subsystem whose label is `label`.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        [
            Self::Http,
            Self::Verification,
            Self::Gateway,
            Self::Bifrost,
            Self::Otlp,
        ]
        .into_iter()
        .find(|subsystem| subsystem.as_str() == label)
    }
}

/// One registered static server operation: the span name the server's own
/// instrumentation emits and the subsystem it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerOperation {
    /// Static span name.
    pub name: &'static str,
    /// Owning subsystem.
    pub subsystem: Subsystem,
}

/// Shorthand for one catalog row.
const fn op(name: &'static str, subsystem: Subsystem) -> ServerOperation {
    ServerOperation { name, subsystem }
}

/// The server-owned catalog of operations a self-collected span may name.
///
/// Matching is exact against these static names, so a dynamic span name never
/// enters the projection; a span outside the catalog is omitted. The catalog
/// covers the request edge and the phases each Performance section explains.
pub static OPERATIONS: &[ServerOperation] = &[
    op("request", Subsystem::Http),
    op("verification.run", Subsystem::Verification),
    op("verification.prepare", Subsystem::Verification),
    op("verification.load", Subsystem::Verification),
    op("verification.step", Subsystem::Verification),
    op("verification.score", Subsystem::Verification),
    op("verification.settle", Subsystem::Verification),
    op("verification.engine", Subsystem::Verification),
    op("verification.execute", Subsystem::Verification),
    op("verification.block", Subsystem::Verification),
    op("verification.schedule.pass", Subsystem::Verification),
    op("verification.submissions", Subsystem::Verification),
    op("verification.evidence.publish", Subsystem::Verification),
    op("gateway.invoke", Subsystem::Gateway),
    op("gateway.call", Subsystem::Gateway),
    op("gateway.route", Subsystem::Gateway),
    op("gateway.admit", Subsystem::Gateway),
    op("gateway.authorize", Subsystem::Gateway),
    op("gateway.execute", Subsystem::Gateway),
    op("gateway.account", Subsystem::Gateway),
    op("gateway.capture", Subsystem::Gateway),
    op("gateway.translate", Subsystem::Gateway),
    op("bifrost.gate.query", Subsystem::Bifrost),
    op("bifrost.gate.query.stream", Subsystem::Bifrost),
    op("bifrost.gate.write", Subsystem::Bifrost),
    op("bifrost.oracle.query", Subsystem::Bifrost),
    op("bifrost.oracle.admission", Subsystem::Bifrost),
    op("bifrost.oracle.stream", Subsystem::Bifrost),
    op("bifrost.oracle.source", Subsystem::Bifrost),
    op("bifrost.oracle.peer", Subsystem::Bifrost),
    op("bifrost.oracle.peer.fragment", Subsystem::Bifrost),
    op("bifrost.oracle.analytical.stage", Subsystem::Bifrost),
    op("bifrost.oracle.analytical.attempt", Subsystem::Bifrost),
    op("bifrost.oracle.graph_lease", Subsystem::Bifrost),
    op("bifrost.scribe.write", Subsystem::Bifrost),
    op("bifrost.scribe.wal.append", Subsystem::Bifrost),
    op("bifrost.scribe.wal.fsync", Subsystem::Bifrost),
    op("bifrost.scribe.visibility.publish", Subsystem::Bifrost),
    op("bifrost.forge.task.execute", Subsystem::Bifrost),
    op("bifrost.forge.maintenance.pass", Subsystem::Bifrost),
    op("bifrost.forge.scheduler.pass", Subsystem::Bifrost),
    op("otlp.http.trace.export", Subsystem::Otlp),
    op("otlp.http.metrics.export", Subsystem::Otlp),
    op("otlp.http.logs.export", Subsystem::Otlp),
];

/// Closed outcome category of one server span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanOutcome {
    /// The operation recorded success, or recorded no failure.
    Ok,
    /// The operation recorded an error status.
    Error,
}

impl SpanOutcome {
    /// Stable wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }

    /// The outcome whose label is `label`.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "ok" => Some(Self::Ok),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

/// The closed HTTP request methods a span may record.
pub const HTTP_METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// The closed server roles a replica may record.
pub const SERVER_ROLES: [&str; 6] = [
    "combined",
    "direct",
    "worker",
    "bifrost-ingest",
    "bifrost-query",
    "bifrost-maintenance",
];

/// The one owner of what a self-collected server span may contain.
///
/// Every check is a closed allowlist: [`Self::operation`] admits only catalog
/// names, [`Self::span_attribute`] only the attributes listed above with
/// values in their closed vocabularies, and [`Self::resource_attribute`] only
/// the resource identity the writer stamps.
pub struct DiagnosticPolicy;

impl DiagnosticPolicy {
    /// The registered operation named exactly `name`.
    #[must_use]
    pub fn operation(name: &str) -> Option<&'static ServerOperation> {
        OPERATIONS.iter().find(|operation| operation.name == name)
    }

    /// Whether `code` has the stable Wyrd error-code shape
    /// `WYRD_<AREA>_<3 digits>_<NAME>`: uppercase ASCII letters, digits and
    /// underscores only, at most 96 bytes.
    #[must_use]
    pub fn stable_error_code(code: &str) -> bool {
        let mut parts = code.splitn(4, '_');
        let (Some("WYRD"), Some(area), Some(status), Some(name)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        code.len() <= 96
            && !area.is_empty()
            && area.bytes().all(|b| b.is_ascii_uppercase())
            && status.len() == 3
            && status.bytes().all(|b| b.is_ascii_digit())
            && !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    }

    /// Whether `value` is a closed bounded label: 1–64 bytes of lowercase
    /// ASCII letters, digits, `_`, `-`, `.` or `:`.
    #[must_use]
    pub fn bounded_label(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 64
            && value.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'-' | b'.' | b':')
            })
    }

    /// Whether a self-collected span may carry attribute `key` = `value`.
    #[must_use]
    pub fn span_attribute(key: &str, value: &serde_json::Value) -> bool {
        match key {
            ATTR_PROJECTION_VERSION => value.as_i64() == Some(PROJECTION_VERSION),
            ATTR_SUBSYSTEM => value.as_str().and_then(Subsystem::from_label).is_some(),
            ATTR_OUTCOME => value.as_str().and_then(SpanOutcome::from_label).is_some(),
            ATTR_HTTP_METHOD => value.as_str().is_some_and(|m| HTTP_METHODS.contains(&m)),
            ATTR_HTTP_STATUS => value.as_i64().is_some_and(|s| (100..=599).contains(&s)),
            ATTR_ERROR_CODE => value.as_str().is_some_and(Self::stable_error_code),
            _ => false,
        }
    }

    /// Whether a self-collected span's resource may carry `key` = `value`.
    #[must_use]
    pub fn resource_attribute(key: &str, value: &serde_json::Value) -> bool {
        let Some(text) = value.as_str() else {
            return false;
        };
        match key {
            RESOURCE_SERVICE_NAME => text == SERVER_SERVICE_NAME,
            RESOURCE_SERVICE_VERSION | RESOURCE_REPLICA => Self::bounded_label(text),
            RESOURCE_ROLE => SERVER_ROLES.contains(&text),
            _ => false,
        }
    }
}

/// One safe self-collected server span as platform reads return it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ServerSpan {
    /// Opaque trace identifier, lowercase hex.
    pub trace_id: TraceId,
    /// Opaque span identifier, lowercase hex.
    pub span_id: SpanId,
    /// Parent span, when one was recorded. It may name a span the projection
    /// omitted or that is not retained; such a parent is reported missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<SpanId>,
    /// Registered static operation name.
    pub operation: String,
    /// The operation's subsystem.
    pub subsystem: Subsystem,
    /// Server start time.
    pub start_time: DateTime<Utc>,
    /// Server end time.
    pub end_time: DateTime<Utc>,
    /// Duration in nanoseconds.
    pub duration_ns: i64,
    /// Closed outcome.
    pub outcome: SpanOutcome,
    /// Stable Wyrd error code, when the operation recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Closed HTTP method of a request-edge span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_method: Option<String>,
    /// Registered numeric HTTP status of a request-edge span.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status_code: Option<i64>,
    /// Server-generated replica identity.
    pub replica: String,
    /// Closed server role of the replica.
    pub role: String,
    /// Server build version.
    pub version: String,
}

/// One server trace as a search returns it: its earliest retained span.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ServerTraceSummary {
    /// Opaque trace identifier.
    pub trace_id: TraceId,
    /// Operation of the trace's earliest retained span.
    pub operation: String,
    /// That operation's subsystem.
    pub subsystem: Subsystem,
    /// Replica that recorded that span.
    pub replica: String,
    /// Start of that span.
    pub start_time: DateTime<Utc>,
    /// Duration of that span in nanoseconds.
    pub duration_ns: i64,
    /// Outcome of that span.
    pub outcome: SpanOutcome,
}

/// Largest search window.
pub const TRACE_SEARCH_MAX_HOURS: i64 = 7 * 24;
/// Search window when the request names none.
pub const TRACE_SEARCH_DEFAULT_MINUTES: i64 = 15;
/// Summaries per page when the request names no limit.
pub const TRACE_SEARCH_DEFAULT_LIMIT: u32 = 100;
/// Most summaries per page.
pub const TRACE_SEARCH_MAX_LIMIT: u32 = 200;
/// Most spans per trace-detail page.
pub const TRACE_DETAIL_MAX_SPANS: u32 = 2_000;
/// Most decoded bytes per metric panel or trace-detail response.
pub const RESPONSE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// The order of a trace search.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum TraceOrder {
    /// Newest entry span first, by start time then trace id; pages by cursor.
    #[default]
    Newest,
    /// Longest first entry span first: each trace is ranked by the duration
    /// of its first entry span retained in the window, then trace id. One
    /// page, with no cursor.
    Slowest,
}

/// `POST /platform/telemetry/traces/search`: bounded safe filters only.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TraceSearchRequest {
    /// Window start; defaults to fifteen minutes before `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Window end; defaults to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
    /// Only traces whose earliest span is in this subsystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsystem: Option<Subsystem>,
    /// Only traces whose earliest span is this registered operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    /// Only traces recorded by this replica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
    /// Only traces whose earliest span had this outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SpanOutcome>,
    /// Only traces whose earliest span lasted at least this long.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_duration_ms: Option<u64>,
    /// Continuation from a previous page; only a newest-first search has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Newest first when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<TraceOrder>,
    /// Page size, 1–200; defaults to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Answer of a trace search, in the requested order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceSearchResponse {
    /// Window actually searched.
    pub from: DateTime<Utc>,
    /// Window actually searched.
    pub to: DateTime<Utc>,
    /// Matching traces.
    pub traces: Vec<ServerTraceSummary>,
    /// Continuation, present only when more traces may match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// What a trace-detail page could not show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceCoverage {
    /// Spans on this page whose parent is not among the retained server spans
    /// of the trace: a client parent, an omitted span, or one not retained.
    /// The server view is incomplete there; nothing fills the gap.
    pub missing_parents: u32,
    /// Whether further pages follow.
    pub paged: bool,
}

/// `GET /platform/telemetry/traces/{trace_id}`: one trace's safe server spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct ServerTraceDetail {
    /// The trace.
    pub trace_id: TraceId,
    /// Spans ordered by start time then span id.
    pub spans: Vec<ServerSpan>,
    /// What this page cannot show.
    pub coverage: TraceCoverage,
    /// Continuation, present only when more spans follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// The registered fleet metric panels. Each names fixed server-owned queries
/// over the series Wyrd already emits; no request supplies a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MetricPanel {
    /// Scrape availability per replica: each replica seen in range, at its
    /// newest sample only.
    FleetReplicas,
    /// HTTP request rate by replica.
    FleetRequests,
    /// Managed memory in use per replica.
    ManagedMemory,
    /// Configured managed-memory capacity per replica, newest sample only.
    ManagedMemoryCapacity,
    /// Resource acquisitions that waited or were refused, by result.
    MemoryPressure,
    /// Bytes held per pool: memtables, staging and governed resources,
    /// newest sample only.
    MemoryPools,
    /// The most bytes each pool held at any retained scrape in range.
    MemoryPoolPeaks,
    /// Process resident memory per replica, from deployment process metrics.
    ProcessMemory,
    /// Process CPU per replica, from deployment process metrics.
    ProcessCpu,
    /// Queued verification work, and active runs per replica.
    VerificationWork,
    /// Verification run duration: p95 per replica, or p50 and p95 of a
    /// selected replica.
    VerificationDuration,
    /// Verification run attempt rate.
    VerificationAttempts,
    /// Unsuccessful verification runs in range, by outcome.
    VerificationFailures,
    /// Bifrost Gate request rate by operation.
    BifrostRequests,
    /// Bifrost Gate request rate per replica, newest sample only.
    BifrostRequestsByReplica,
    /// Bifrost Gate request duration: p95 per replica, or p50 and p95 of a
    /// selected replica.
    BifrostDuration,
    /// Scribe publication latency: p95 per replica, or p50 and p95 of a
    /// selected replica.
    BifrostPublication,
    /// Active Forge maintenance tasks.
    BifrostMaintenance,
    /// Bifrost refusals and maintenance failures in range, by reason.
    BifrostRefusals,
    /// Gateway call rate by outcome.
    GatewayRequests,
    /// Gateway call rate per replica, newest sample only.
    GatewayRequestsByReplica,
    /// Gateway call duration: p95 per replica, or p50 and p95 of a selected
    /// replica.
    GatewayDuration,
    /// Gateway provider and credential failures in range, by class.
    GatewayFailures,
}

/// Unit of a panel's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum MetricUnit {
    /// Bytes.
    Bytes,
    /// Seconds.
    Seconds,
    /// Events per second.
    PerSecond,
    /// A count.
    Count,
    /// CPU cores in use.
    Cores,
    /// 1 when scraped, 0 when not.
    Up,
}

/// Largest metric window.
pub const METRICS_MAX_DAYS: i64 = 30;
/// Metric window when the request names none.
pub const METRICS_DEFAULT_HOURS: i64 = 1;
/// Most series per panel.
pub const METRICS_MAX_SERIES: usize = 64;
/// Most points per series.
pub const METRICS_MAX_POINTS: i64 = 1_440;
/// Age after which a recent view's latest sample is stale.
pub const METRICS_STALE_SECONDS: i64 = 60;
/// Most panel reads one metrics query carries.
pub const METRICS_MAX_PANELS: usize = 16;

/// `POST /platform/telemetry/metrics/query`: every panel a view shows, over
/// one shared range and resolution, authorized and audited once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct MetricsQueryRequest {
    /// The panel reads, 1 to [`METRICS_MAX_PANELS`], each panel and replica
    /// at most once; answers come back in this order.
    pub panels: Vec<PanelRead>,
    /// Range start; defaults to one hour before `to`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<DateTime<Utc>>,
    /// Range end; defaults to now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<DateTime<Utc>>,
    /// Requested resolution in seconds; the server raises it to fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_seconds: Option<u32>,
}

/// One registered panel, over every replica or only one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PanelRead {
    /// The panel.
    pub panel: MetricPanel,
    /// Only this server-generated replica.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
}

/// Whether a panel's data is current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Freshness {
    /// A recent view's latest sample is within the staleness bound, or a
    /// historical view returned data.
    Live,
    /// A recent view's latest sample is older than the staleness bound.
    Stale,
    /// The backend answered with no matching series: unknown, not zero.
    NoData,
}

/// One series of a panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct MetricSeries {
    /// The panel's closed dimensions and their bounded values; every other
    /// backend label is discarded.
    pub labels: BTreeMap<String, String>,
    /// Samples at the actual step; a missing sample is absent, never zero.
    pub points: Vec<MetricPoint>,
}

/// One sample of a series.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[schemars(rename = "PanelPoint")]
pub struct MetricPoint {
    /// Sample time in unix seconds.
    pub t: i64,
    /// Sample value.
    pub v: f64,
}

/// Answer of a metrics query: the served window and one answer per panel
/// read, in request order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct MetricsQueryResponse {
    /// Actual range start, aligned to the step.
    pub from: DateTime<Utc>,
    /// Actual range end, aligned to the step.
    pub to: DateTime<Utc>,
    /// Actual step, raised to fit the point bound.
    pub step_seconds: u32,
    /// One answer per panel read.
    pub panels: Vec<PanelAnswer>,
}

/// One panel read's answer: its series, or the problem that kept them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PanelAnswer {
    /// The panel answered.
    pub panel: MetricPanel,
    /// The replica the panel was read for, when only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replica: Option<String>,
    /// The series, or the safe problem in their place.
    pub outcome: PanelOutcome,
}

/// A panel read's series, or why the backend gave none; one failed panel
/// never fails the others.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PanelOutcome {
    /// The panel's closed series.
    Series(PanelSeries),
    /// `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` for this panel: the
    /// backend was busy, slow, failing or out of bounds.
    Problem(crate::error::WyrdProblem),
}

/// One panel's closed series over the response's window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct PanelSeries {
    /// Unit of every value.
    pub unit: MetricUnit,
    /// Whether the data is current.
    pub freshness: Freshness,
    /// Latest sample time across the series, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_sample: Option<DateTime<Utc>>,
    /// The series.
    pub series: Vec<MetricSeries>,
    /// Whether series beyond the bound were omitted.
    pub truncated: bool,
}

/// Availability of one telemetry source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    /// The deployment configured no such source.
    Unconfigured,
    /// The source is configured and attached.
    Available,
    /// The source is configured but not usable on this replica now.
    Unavailable,
}

/// Self-collected trace health on the answering replica. Counters are
/// process-local and reset at restart; they cannot prove zero historical loss.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TraceCollectionStatus {
    /// Whether self-collection is enabled and its writer attached.
    pub state: SourceState,
    /// The operator sample ratio in `[0, 1]`.
    pub sample_ratio: f64,
    /// The operator trace verbosity directive.
    pub trace_filter: String,
    /// Days spans stay visible.
    pub retention_days: u32,
    /// Safe records staged since start.
    pub staged: u64,
    /// Records dropped since start: full producer, oversize, unattached.
    pub dropped: u64,
}

/// `GET /platform/telemetry/status`: safe configuration and health only,
/// without backend addresses or secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct TelemetryStatus {
    /// The Prometheus-compatible metrics backend.
    pub metrics: SourceState,
    /// Self-collected server traces.
    pub traces: TraceCollectionStatus,
    /// Documented scrape interval the panels assume.
    pub scrape_interval_seconds: u32,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Only exact catalog names are operations.
    #[test]
    fn operations_match_exactly() {
        assert_eq!(
            DiagnosticPolicy::operation("bifrost.gate.write").map(|op| op.subsystem),
            Some(Subsystem::Bifrost)
        );
        assert!(DiagnosticPolicy::operation("gateway.gpt-4o").is_none());
        assert!(DiagnosticPolicy::operation("request ").is_none());
    }

    /// The attribute policy admits only closed values.
    #[test]
    fn attribute_policy_is_closed() {
        assert!(DiagnosticPolicy::span_attribute(
            ATTR_HTTP_STATUS,
            &json!(503)
        ));
        assert!(!DiagnosticPolicy::span_attribute(
            ATTR_HTTP_STATUS,
            &json!("503")
        ));
        assert!(!DiagnosticPolicy::span_attribute(
            "http.route",
            &json!("/v1/cards")
        ));
        assert!(!DiagnosticPolicy::span_attribute(
            "path",
            &json!("/v1/secret")
        ));
        assert!(DiagnosticPolicy::span_attribute(
            ATTR_ERROR_CODE,
            &json!("WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND")
        ));
        assert!(!DiagnosticPolicy::span_attribute(
            ATTR_ERROR_CODE,
            &json!("sk-tenant-secret")
        ));
        assert!(!DiagnosticPolicy::span_attribute(
            ATTR_ERROR_CODE,
            &json!("WYRD_X_40_Y")
        ));
        assert!(DiagnosticPolicy::resource_attribute(
            RESOURCE_SERVICE_NAME,
            &json!(SERVER_SERVICE_NAME)
        ));
        assert!(!DiagnosticPolicy::resource_attribute(
            RESOURCE_SERVICE_NAME,
            &json!("customer-app")
        ));
        assert!(!DiagnosticPolicy::resource_attribute(
            RESOURCE_REPLICA,
            &json!("Tenant Secret")
        ));
    }
}
