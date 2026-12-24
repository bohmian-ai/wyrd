//! HTTP routes for Observe, Trace detail, and Home Services.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::{HttpCaller, TenantKey, WyrdErrorResponse, body_rejection, path_rejection};
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::observe::{
    HomeServicesRequest, HomeServicesResponse, ObserveAttributeKeysRequest,
    ObserveAttributeKeysResponse, ObserveFacetValuesRequest, ObserveFacetValuesResponse,
    ObserveLogDetailRequest, ObserveLogDetailResponse, ObserveLogsSearchRequest,
    ObserveLogsSearchResponse, ObserveLogsTimelineRequest, ObserveLogsTimelineResponse,
    ObserveMetricGroupKeysRequest, ObserveMetricGroupKeysResponse, ObserveMetricNamesRequest,
    ObserveMetricNamesResponse, ObserveMetricPointsRequest, ObserveMetricPointsResponse,
    ObserveMetricSeriesRequest, ObserveMetricSeriesResponse, ObserveOverviewSectionRequest,
    ObserveOverviewSectionResponse, ObserveOverviewSelectorsRequest,
    ObserveOverviewSelectorsResponse, ObserveSpansSearchRequest, ObserveSpansSearchResponse,
    ObserveTracesSearchRequest, ObserveTracesSearchResponse, ObserveTracesSummaryRequest,
    ObserveTracesSummaryResponse, TraceSpanDetailResponse, TraceSpansPageRequest,
    TraceSpansPageResponse,
};

use super::service::ObserveService;
use crate::state::AnalyticsState;

/// Build the Observe, Trace detail, and Home Services router.
pub fn observe_router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(overview_section))
        .routes(routes!(overview_selectors))
        .routes(routes!(search_logs))
        .routes(routes!(logs_timeline))
        .routes(routes!(log_detail))
        .routes(routes!(search_traces))
        .routes(routes!(search_spans))
        .routes(routes!(traces_summary))
        .routes(routes!(facet_values))
        .routes(routes!(attribute_keys))
        .routes(routes!(metric_names))
        .routes(routes!(metric_points))
        .routes(routes!(metric_series))
        .routes(routes!(metric_group_keys))
        .routes(routes!(trace_spans_page))
        .routes(routes!(trace_span_detail))
        .routes(routes!(home_services))
        .with_state(state)
}

/// Compute one independent Observe Overview section.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/overview/section",
    request_body = ObserveOverviewSectionRequest,
    responses(
        (status = 200, description = "Overview section result", body = ObserveOverviewSectionResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.overview.section")
)]
async fn overview_section(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveOverviewSectionRequest>, JsonRejection>,
) -> Result<Json<ObserveOverviewSectionResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .overview_section(request)
            .await?,
    ))
}

/// Fetch both Observe Overview selector lists (`services` and `environments`).
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/overview/selectors",
    request_body = ObserveOverviewSelectorsRequest,
    responses(
        (status = 200, description = "Overview selectors", body = ObserveOverviewSelectorsResponse),
        (status = 400, description = "Invalid request (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.overview.selectors")
)]
async fn overview_selectors(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveOverviewSelectorsRequest>, JsonRejection>,
) -> Result<Json<ObserveOverviewSelectorsResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .overview_selectors(request)
            .await?,
    ))
}

/// Search authorized log records with keyset pagination.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/logs/search",
    request_body = ObserveLogsSearchRequest,
    responses(
        (status = 200, description = "Log page", body = ObserveLogsSearchResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.logs.search")
)]
async fn search_logs(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveLogsSearchRequest>, JsonRejection>,
) -> Result<Json<ObserveLogsSearchResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .search_logs(request)
            .await?,
    ))
}

/// Compute severity-grouped log timeline buckets.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/logs/timeline",
    request_body = ObserveLogsTimelineRequest,
    responses(
        (status = 200, description = "Log severity timeline", body = ObserveLogsTimelineResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.logs.timeline")
)]
async fn logs_timeline(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveLogsTimelineRequest>, JsonRejection>,
) -> Result<Json<ObserveLogsTimelineResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .logs_timeline(request)
            .await?,
    ))
}

/// Read full authorized detail for one exact log record.
///
/// # Errors
/// Returns validation, not-found, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/logs/detail",
    request_body = ObserveLogDetailRequest,
    responses(
        (status = 200, description = "Log detail", body = ObserveLogDetailResponse),
        (status = 404, description = "Log record not found (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.logs.detail")
)]
async fn log_detail(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveLogDetailRequest>, JsonRejection>,
) -> Result<Json<ObserveLogDetailResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .log_detail(request)
            .await?,
    ))
}

/// Search traces globally ordered by whole-trace start or duration.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/traces/search",
    request_body = ObserveTracesSearchRequest,
    responses(
        (status = 200, description = "Trace page", body = ObserveTracesSearchResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.traces.search")
)]
async fn search_traces(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveTracesSearchRequest>, JsonRejection>,
) -> Result<Json<ObserveTracesSearchResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .search_traces(request)
            .await?,
    ))
}

/// Search matching spans with keyset pagination.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/spans/search",
    request_body = ObserveSpansSearchRequest,
    responses(
        (status = 200, description = "Span page", body = ObserveSpansSearchResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.spans.search")
)]
async fn search_spans(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveSpansSearchRequest>, JsonRejection>,
) -> Result<Json<ObserveSpansSearchResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .search_spans(request)
            .await?,
    ))
}

/// Compute Traces/Spans summary histogram, totals, and whole-trace duration percentiles.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/traces/summary",
    request_body = ObserveTracesSummaryRequest,
    responses(
        (status = 200, description = "Traces summary", body = ObserveTracesSummaryResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.traces.summary")
)]
async fn traces_summary(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveTracesSummaryRequest>, JsonRejection>,
) -> Result<Json<ObserveTracesSummaryResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        Box::pin(ObserveService::new(&state, &caller).traces_summary(request)).await?,
    ))
}

/// Count disjunctive facet values for requested Observe fields.
///
/// # Errors
/// Returns validation or predicate errors before analytical execution.
#[utoipa::path(
    post,
    path = "/observe/values",
    request_body = ObserveFacetValuesRequest,
    responses(
        (status = 200, description = "Facet values; a field whose query fails or is denied carries its own `problem`", body = ObserveFacetValuesResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(skip(state, caller, request), fields(operation = "observe.values"))]
async fn facet_values(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveFacetValuesRequest>, JsonRejection>,
) -> Result<Json<ObserveFacetValuesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .facet_values(request)
            .await?,
    ))
}

/// Discover custom attribute keys and native observed OTel types.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/attributes",
    request_body = ObserveAttributeKeysRequest,
    responses(
        (status = 200, description = "Discovered attribute keys", body = ObserveAttributeKeysResponse),
        (status = 400, description = "Invalid request (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(skip(state, caller, request), fields(operation = "observe.attributes"))]
async fn attribute_keys(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveAttributeKeysRequest>, JsonRejection>,
) -> Result<Json<ObserveAttributeKeysResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .attribute_keys(request)
            .await?,
    ))
}

/// Discover metric names and metadata in a time window.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/metrics/names",
    request_body = ObserveMetricNamesRequest,
    responses(
        (status = 200, description = "Metric names", body = ObserveMetricNamesResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.metrics.names")
)]
async fn metric_names(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveMetricNamesRequest>, JsonRejection>,
) -> Result<Json<ObserveMetricNamesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .metric_names(request)
            .await?,
    ))
}

/// Page recorded metric points.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/metrics/points",
    request_body = ObserveMetricPointsRequest,
    responses(
        (status = 200, description = "Metric points page", body = ObserveMetricPointsResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.metrics.points")
)]
async fn metric_points(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveMetricPointsRequest>, JsonRejection>,
) -> Result<Json<ObserveMetricPointsResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .metric_points(request)
            .await?,
    ))
}

/// Plot selected metric time series.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/metrics/series",
    request_body = ObserveMetricSeriesRequest,
    responses(
        (status = 200, description = "Metric series", body = ObserveMetricSeriesResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.metrics.series")
)]
async fn metric_series(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveMetricSeriesRequest>, JsonRejection>,
) -> Result<Json<ObserveMetricSeriesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .metric_series(request)
            .await?,
    ))
}

/// Return available grouping keys for a metric.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/metrics/group-keys",
    request_body = ObserveMetricGroupKeysRequest,
    responses(
        (status = 200, description = "Metric group keys", body = ObserveMetricGroupKeysResponse),
        (status = 400, description = "Invalid predicate or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.metrics.group_keys")
)]
async fn metric_group_keys(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<ObserveMetricGroupKeysRequest>, JsonRejection>,
) -> Result<Json<ObserveMetricGroupKeysResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .metric_group_keys(request)
            .await?,
    ))
}

/// Page up to 10,000 span summaries for one trace ordered by `(start_time_unix_nano, span_id)`.
///
/// # Errors
/// Returns validation, predicate, authorization, or Bifrost query errors.
#[utoipa::path(
    post,
    path = "/observe/traces/{trace_id}/spans",
    params(("trace_id" = String, Path, description = "32-hex trace identifier")),
    request_body = TraceSpansPageRequest,
    responses(
        (status = 200, description = "Trace spans page", body = TraceSpansPageResponse),
        (status = 400, description = "Invalid trace ID, predicate, or request (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "observe.trace.spans")
)]
async fn trace_spans_page(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    path: Result<Path<(TenantKey, String)>, PathRejection>,
    request: Result<Json<TraceSpansPageRequest>, JsonRejection>,
) -> Result<Json<TraceSpansPageResponse>, WyrdErrorResponse> {
    let Path((_, trace_id)) = path.map_err(|err| path_rejection(&err))?;
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .trace_spans_page(&trace_id, request)
            .await?,
    ))
}

/// Fetch full authorized detail for one exact `(trace_id, span_id)`.
///
/// # Errors
/// Returns validation, not-found, authorization, or Bifrost query errors.
#[utoipa::path(
    get,
    path = "/observe/traces/{trace_id}/spans/{span_id}",
    params(
        ("trace_id" = String, Path, description = "32-hex trace identifier"),
        ("span_id" = String, Path, description = "16-hex span identifier"),
    ),
    responses(
        (status = 200, description = "Span detail", body = TraceSpanDetailResponse),
        (status = 404, description = "Span not found (WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Observe"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "observe.trace.span_detail"))]
async fn trace_span_detail(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    path: Result<Path<(TenantKey, String, String)>, PathRejection>,
) -> Result<Json<TraceSpanDetailResponse>, WyrdErrorResponse> {
    let Path((_, trace_id, span_id)) = path.map_err(|err| path_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .trace_span_detail(&trace_id, &span_id)
            .await?,
    ))
}

/// Home observed Services ranking and dependent bucketed trends.
///
/// # Errors
/// Returns validation, authorization, or Bifrost query errors on ranking.
#[utoipa::path(
    post,
    path = "/analytics/home/services",
    request_body = HomeServicesRequest,
    responses(
        (status = 200, description = "Home Services ranking and trends", body = HomeServicesResponse),
        (status = 400, description = "Invalid request (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
    ),
    tag = "Analytics"
)]
#[tracing::instrument(
    skip(state, caller, request),
    fields(operation = "analytics.home.services")
)]
async fn home_services(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<HomeServicesRequest>, JsonRejection>,
) -> Result<Json<HomeServicesResponse>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    Ok(Json(
        ObserveService::new(&state, &caller)
            .home_services(request)
            .await?,
    ))
}
