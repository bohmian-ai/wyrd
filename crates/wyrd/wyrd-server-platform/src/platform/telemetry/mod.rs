//! Platform telemetry: fleet metrics from the deployment's Prometheus-compatible
//! backend and the safe diagnostics this deployment's servers self-collect.
//!
//! Nothing here reads tenant data. Metrics come from fixed, server-owned
//! queries ([`metrics`]); diagnostics are the closed projection the server
//! stages under the reserved system owner ([`writer`]) and reads back only
//! through that owner ([`traces`]). Every route decides
//! `platform_telemetry:read` for a platform session's live grant and stages
//! that decision before any backend call, so a revoked grant is refused even
//! when the answer is cached. A read has no effect to commit, so the decision
//! opens no PostgreSQL transaction.

mod metrics;
mod traces;

use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use std::sync::Arc;

use secrecy::SecretString;
use serde::Deserialize;
use wyrd_auth::platform_authz::{PLATFORM_TELEMETRY_RESOURCE, PlatformAuthorization};
use wyrd_runtime::Permission;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::platform_telemetry::{
    MetricsQueryRequest, MetricsQueryResponse, RETENTION_DAYS, ServerTraceDetail, SourceState,
    TelemetryStatus, TraceCollectionStatus, TraceSearchRequest, TraceSearchResponse,
};
use wyrd_spec::vala::ids::TraceId;

use crate::platform::identity::{decide, operator};
use crate::state::PlatformState;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_auth::PlatformCaller;
use wyrd_server_http::{WyrdErrorResponse, path_rejection, query_rejection};

pub use traces::admits_diagnostic_frame;
use wyrd_server_outbox::diagnostics::DiagnosticWriter;

/// The process's platform telemetry read owners, built once at boot.
#[derive(Default)]
pub struct PlatformTelemetry {
    /// The configured metrics backend; `None` reports metrics unconfigured.
    metrics: Option<metrics::MetricsSource>,
    /// The bounded diagnostic read path.
    traces: traces::TraceReads,
    /// The operator sampling ratio diagnostics are drawn from.
    sample_ratio: f64,
    /// The operator trace verbosity directive.
    trace_filter: String,
    /// Whether this server was configured to self-collect diagnostics.
    self_collect: bool,
}

impl PlatformTelemetry {
    /// The owners for one server: a metrics source over `metrics_url` with
    /// `token` when one is configured, and the configured collection
    /// settings `status` reports.
    ///
    /// # Errors
    /// Returns the reason when the metrics client cannot be built or the URL
    /// cannot carry the backend API path.
    pub fn new(
        metrics_url: Option<&url::Url>,
        token: Option<SecretString>,
        sample_ratio: f64,
        trace_filter: String,
        self_collect: bool,
    ) -> Result<Self, String> {
        Ok(Self {
            metrics: metrics_url
                .map(|url| metrics::MetricsSource::new(url, token))
                .transpose()?,
            traces: traces::TraceReads::default(),
            sample_ratio,
            trace_filter,
            self_collect,
        })
    }
}

/// Build the platform telemetry routes.
pub fn platform_telemetry_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(telemetry_status))
        .routes(routes!(query_metrics))
        .routes(routes!(search_traces))
        .routes(routes!(read_trace))
        .with_state(state)
}

/// The plans Oracle selects for `request`'s trace search, explained through
/// the search's own system-owner authority and query path on behalf of
/// platform principal `principal`: one `logical_plan` and one
/// `physical_plan` row of `plan_type` and `plan` text.
///
/// # Errors
/// Returns the search's validation errors, and
/// `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` when the read is refused,
/// times out or fails.
#[cfg(any(test, feature = "test-support"))]
pub async fn explain_trace_search(
    state: &PlatformState,
    principal: wyrd_runtime::principal::PrincipalId,
    request: &TraceSearchRequest,
) -> Result<Vec<arrow::record_batch::RecordBatch>, WyrdError> {
    state
        .platform_telemetry
        .traces
        .explain_search(state, principal, request)
        .await
}

/// The rows `request`'s trace search selects when it runs under `authority`
/// instead of the system-owner authority the production read resolves.
///
/// # Errors
/// Returns the search's validation errors, and
/// `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE` when the read is refused
/// or fails.
#[cfg(any(test, feature = "test-support"))]
pub async fn trace_search_under(
    state: &PlatformState,
    authority: wyrd_server_auth::SystemReadAuthority,
    request: &TraceSearchRequest,
) -> Result<Vec<arrow::record_batch::RecordBatch>, WyrdError> {
    traces::TraceReads::search_under(state, authority, request).await
}

/// Authorize `caller` to read platform telemetry and stage the decision.
///
/// The caller's live session and grant were resolved by [`PlatformCaller`];
/// this checks the permission against that grant and stages the allowed or
/// denied decision on the process audit outbox. It is synchronous: a read
/// commits nothing, so it opens no transaction and makes no SQL round trip.
///
/// # Errors
/// Returns the permission error when the grant does not cover
/// `platform_telemetry:read`, and an internal error when the platform plane
/// is unconfigured.
fn authorized(state: &PlatformState, caller: &PlatformCaller) -> Result<(), WyrdErrorResponse> {
    let authz = PlatformAuthorization::new(
        operator(state)?,
        Arc::clone(state.bifrost.scribe_outbox()) as _,
    );
    decide(
        &authz,
        caller,
        &Permission::platform_telemetry_read(),
        PLATFORM_TELEMETRY_RESOURCE,
    )
}

/// Report each telemetry source's configuration and this process's
/// diagnostic collection health.
///
/// Health is process-local and resets at restart; it is not proof that no
/// diagnostic was lost before.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized.
#[utoipa::path(
    get,
    path = "/platform/telemetry/status",
    responses(
        (status = 200, description = "Source configuration and collection health", body = TelemetryStatus),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform telemetry reading not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 500, description = "A platform store read failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
async fn telemetry_status(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
) -> Result<Json<TelemetryStatus>, WyrdErrorResponse> {
    authorized(&state, &caller)?;
    let telemetry = &state.platform_telemetry;
    let writer = state.bifrost.diagnostics();
    let (staged, dropped) = writer.map_or((0, 0), DiagnosticWriter::health);
    let traces = match (telemetry.self_collect, writer) {
        (false, _) => SourceState::Unconfigured,
        (true, Some(_)) => SourceState::Available,
        (true, None) => SourceState::Unavailable,
    };
    Ok(Json(TelemetryStatus {
        metrics: if telemetry.metrics.is_some() {
            SourceState::Available
        } else {
            SourceState::Unconfigured
        },
        traces: TraceCollectionStatus {
            state: traces,
            sample_ratio: telemetry.sample_ratio,
            trace_filter: telemetry.trace_filter.clone(),
            retention_days: RETENTION_DAYS,
            staged,
            dropped,
        },
        scrape_interval_seconds: metrics::SCRAPE_INTERVAL_SECONDS,
    }))
}

/// Read a view's registered fleet metric panels over one window: one
/// authorization and audit decision, then every panel concurrently within the
/// backend call bound and one deadline.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the window,
/// a replica or the panel list is invalid, or metrics are unconfigured. A
/// busy, slow, failing or out-of-bounds backend answers that panel's problem
/// instead of failing the request.
#[utoipa::path(
    post,
    path = "/platform/telemetry/metrics/query",
    request_body = MetricsQueryRequest,
    responses(
        (status = 200, description = "Each panel's closed series, or its own problem, over the served window", body = MetricsQueryResponse),
        (status = 400, description = "Invalid window, step, replica or panel list (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform telemetry reading not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Metrics are unconfigured \
          (WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request), fields(panels = request.panels.len()))]
async fn query_metrics(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<MetricsQueryRequest>,
) -> Result<Json<MetricsQueryResponse>, WyrdErrorResponse> {
    authorized(&state, &caller)?;
    let source = state.platform_telemetry.metrics.as_ref().ok_or_else(|| {
        WyrdErrorResponse::from(WyrdError::PlatformTelemetryUnavailable {
            message: "no platform metrics backend is configured".to_owned(),
            details: serde_json::json!({ "source": "metrics", "cause": "unconfigured" }),
        })
    })?;
    Ok(Json(source.query(&request).await?))
}

/// Search retained server traces, each once, newest first or by the longest
/// first entry span.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, a filter,
/// cursor or limit is invalid, or the read is refused for load, slow or
/// failing.
#[utoipa::path(
    post,
    path = "/platform/telemetry/traces/search",
    request_body = TraceSearchRequest,
    responses(
        (status = 200, description = "Safe server-trace summaries", body = TraceSearchResponse),
        (status = 400, description = "Invalid window, filter, cursor or limit (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform telemetry reading not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Trace reads are busy, slow or failing \
          (WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
async fn search_traces(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    Json(request): Json<TraceSearchRequest>,
) -> Result<Json<TraceSearchResponse>, WyrdErrorResponse> {
    authorized(&state, &caller)?;
    let response = state
        .platform_telemetry
        .traces
        .search(&state, &caller, &request)
        .await?;
    Ok(Json(response))
}

/// The query string of a trace-detail page.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TracePage {
    /// The previous page's `next_cursor`.
    cursor: Option<String>,
}

/// Read one page of a retained server trace's safe spans.
///
/// # Errors
/// Returns a stable Wyrd error when the caller is unauthorized, the id or
/// cursor is invalid, no retained span has the id, or the read is refused
/// for load, slow or failing.
#[utoipa::path(
    get,
    path = "/platform/telemetry/traces/{trace_id}",
    params(
        ("trace_id" = TraceId, Path, description = "32 lowercase hex digits"),
        ("cursor" = Option<String>, Query, description = "The previous page's next_cursor")
    ),
    responses(
        (status = 200, description = "Safe server spans, oldest first, with coverage", body = ServerTraceDetail),
        (status = 400, description = "Invalid trace id or cursor (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "Platform session required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem),
        (status = 403, description = "Platform telemetry reading not granted \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No retained server trace has this id, indistinguishably for \
          every cause (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "Trace reads are busy, slow or failing \
          (WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Platform"
)]
#[tracing::instrument(level = "info", skip(state, caller, trace_id, page))]
async fn read_trace(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpPlatformCaller(caller): wyrd_server_http::HttpPlatformCaller,
    trace_id: Result<Path<TraceId>, PathRejection>,
    page: Result<Query<TracePage>, QueryRejection>,
) -> Result<Json<ServerTraceDetail>, WyrdErrorResponse> {
    let Path(trace_id) = trace_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(page) = page.map_err(|rejection| query_rejection(&rejection))?;
    authorized(&state, &caller)?;
    let detail = state
        .platform_telemetry
        .traces
        .detail(&state, &caller, trace_id, page.cursor.as_deref())
        .await?;
    Ok(Json(detail))
}
