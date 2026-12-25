//! Axum adapter for experiment tracking.
//!
//! Authentication is enforced by the `/v1` middleware layer. Each handler
//! decodes its typed input and hands it to [`Tracking`], which authorizes,
//! audits, and performs the operation for HTTP and MCP alike.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::experiment::{
    CompareRunsRequest, CompareRunsResponse, EndRunRequest, HardwareSample, MetricHistoriesRequest,
    MetricHistoriesResponse, MetricHistoryQuery, MetricPoint, Page, RecordRunRequest,
    RecordRunResponse, RunArtifact, RunArtifactsQuery, RunFile, RunFilesQuery, RunHardwareRequest,
    RunQuery, RunRecord, RunSummary, RunTable, RunTablePreview, RunTablePreviewRequest,
    RunTablesRequest, StartRunRequest,
};
use wyrd_spec::vala::ids::RunId;

use super::service::Tracking;
use crate::state::RegistryState;
use wyrd_server_http::TenantKey;
use wyrd_server_http::error::{WyrdErrorResponse, body_rejection, path_rejection, query_rejection};

/// Build state-bound experiment tracking routes for the `/v1` group.
pub fn experiments_router(state: RegistryState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(start_run_http))
        .routes(routes!(search_runs_http))
        .routes(routes!(get_run_http))
        .routes(routes!(resume_run_http))
        .routes(routes!(record_run_http))
        .routes(routes!(end_run_http))
        .routes(routes!(metric_history_http))
        .routes(routes!(run_artifacts_http))
        .routes(routes!(run_files_http))
        .routes(routes!(compare_runs_http))
        .routes(routes!(metric_histories_http))
        .routes(routes!(run_hardware_http))
        .routes(routes!(run_tables_http))
        .routes(routes!(run_table_preview_http))
        .with_state(state)
}

/// Start one fresh Run in an Experiment.
///
/// # Errors
/// Returns the canonical body rejection and the errors of
/// [`Tracking::start`].
#[utoipa::path(
    post,
    path = "/experiments/runs",
    request_body = StartRunRequest,
    responses(
        (status = 200, description = "The started Run", body = RunSummary),
        (status = 404, description = "The Experiment, source Repository, or parent Run does not exist (WYRD_REGISTRY_404_CARD_NOT_FOUND, WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The parent Run ended, or the idempotency key was used with other content (WYRD_EXPERIMENT_409_RUN_CLOSED, WYRD_EXPERIMENT_409_REQUEST_CONFLICT)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.start"))]
async fn start_run_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<StartRunRequest>, JsonRejection>,
) -> Result<Json<RunSummary>, WyrdErrorResponse> {
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(Tracking::new(&state, &caller).start(&request).await?))
}

/// Search the tenant's Runs.
///
/// # Errors
/// Returns the canonical body rejection and the errors of
/// [`Tracking::search`].
#[utoipa::path(
    post,
    path = "/experiments/runs/search",
    request_body = RunQuery,
    responses(
        (status = 200, description = "One page of matching Runs", body = Page<RunSummary>),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.search"))]
async fn search_runs_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<RunQuery>, JsonRejection>,
) -> Result<Json<Page<RunSummary>>, WyrdErrorResponse> {
    let Json(query) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(Tracking::new(&state, &caller).search(&query).await?))
}

/// Read one Run.
///
/// # Errors
/// Returns the canonical path rejection and the errors of [`Tracking::get`].
#[utoipa::path(
    get,
    path = "/experiments/runs/{run_id}",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    responses(
        (status = 200, description = "The Run", body = RunRecord),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.read"))]
async fn get_run_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
) -> Result<Json<RunRecord>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(Tracking::new(&state, &caller).get(&run_id).await?))
}

/// Continue an unfinished Run.
///
/// # Errors
/// Returns the canonical path rejection and the errors of
/// [`Tracking::resume`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/resume",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    responses(
        (status = 200, description = "The resumed Run", body = RunSummary),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The Run ended (WYRD_EXPERIMENT_409_RUN_CLOSED)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.resume"))]
async fn resume_run_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
) -> Result<Json<RunSummary>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(Tracking::new(&state, &caller).resume(&run_id).await?))
}

/// Record one batch on a running Run.
///
/// # Errors
/// Returns the canonical path and body rejections and the errors of
/// [`Tracking::record`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/records",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    request_body = RecordRunRequest,
    responses(
        (status = 200, description = "The batch is recorded", body = RecordRunResponse),
        (status = 404, description = "The Run or an associated Card does not exist (WYRD_EXPERIMENT_404_RUN_NOT_FOUND, WYRD_REGISTRY_404_CARD_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The Run ended or the idempotency key was used with other content (WYRD_EXPERIMENT_409_RUN_CLOSED, WYRD_EXPERIMENT_409_REQUEST_CONFLICT)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.record"))]
async fn record_run_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    body: Result<Json<RecordRunRequest>, JsonRejection>,
) -> Result<Json<RecordRunResponse>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .record(&run_id, &request)
            .await?,
    ))
}

/// End a Run with a terminal status.
///
/// # Errors
/// Returns the canonical path and body rejections and the errors of
/// [`Tracking::end`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/end",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    request_body = EndRunRequest,
    responses(
        (status = 200, description = "The ended Run", body = RunSummary),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The Run already ended with another status (WYRD_EXPERIMENT_409_STATUS_CONFLICT)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.end"))]
async fn end_run_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    body: Result<Json<EndRunRequest>, JsonRejection>,
) -> Result<Json<RunSummary>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .end(&run_id, &request)
            .await?,
    ))
}

/// Read one page of a Run's observations of one metric.
///
/// # Errors
/// Returns the canonical path and query rejections and the errors of
/// [`Tracking::metric_history`].
#[utoipa::path(
    get,
    path = "/experiments/runs/{run_id}/metrics/{name}",
    params(
        ("run_id" = String, Path, description = "Server-minted Run id"),
        ("name" = String, Path, description = "Metric name"),
        MetricHistoryQuery
    ),
    responses(
        (status = 200, description = "One page of observations in recording order", body = Page<MetricPoint>),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics"))]
async fn metric_history_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, RunId, String)>, PathRejection>,
    query: Result<Query<MetricHistoryQuery>, QueryRejection>,
) -> Result<Json<Page<MetricPoint>>, WyrdErrorResponse> {
    let Path((_, run_id, name)) = path.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .metric_history(&run_id, &name, &query)
            .await?,
    ))
}

/// Read one page of a Run's named outputs.
///
/// # Errors
/// Returns the canonical path and query rejections and the errors of
/// [`Tracking::artifacts`].
#[utoipa::path(
    get,
    path = "/experiments/runs/{run_id}/artifacts",
    params(("run_id" = String, Path, description = "Server-minted Run id"), RunArtifactsQuery),
    responses(
        (status = 200, description = "One page of named outputs", body = Page<RunArtifact>),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The request is not valid tracking input (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry or the tracking tables are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.artifacts"))]
async fn run_artifacts_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    query: Result<Query<RunArtifactsQuery>, QueryRejection>,
) -> Result<Json<Page<RunArtifact>>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .artifacts(&run_id, &query)
            .await?,
    ))
}

/// Read one page of the stored files of a Run's current Artifact outputs.
///
/// # Errors
/// Returns the canonical path and query rejections and the errors of
/// [`Tracking::files`].
#[utoipa::path(
    get,
    path = "/experiments/runs/{run_id}/files",
    params(("run_id" = String, Path, description = "Server-minted Run id"), RunFilesQuery),
    responses(
        (status = 200, description = "One page of stored output files", body = Page<RunFile>),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The page size is invalid, or the cursor belongs to another listing (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry, the tracking tables, or the object inventory are unavailable; retry the same request (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE, WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.files"))]
async fn run_files_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    query: Result<Query<RunFilesQuery>, QueryRejection>,
) -> Result<Json<Page<RunFile>>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .files(&run_id, &query)
            .await?,
    ))
}

/// Read selected Runs of one Experiment side by side.
///
/// # Errors
/// Returns the canonical body rejection and the errors of
/// [`Tracking::compare`].
#[utoipa::path(
    post,
    path = "/experiments/runs/compare",
    request_body = CompareRunsRequest,
    responses(
        (status = 200, description = "One outcome per requested Run, in request order", body = CompareRunsResponse),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The selection does not hold two or three distinct Runs (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The tracking tables are unavailable; retry the same request (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.compare"))]
async fn compare_runs_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<CompareRunsRequest>, JsonRejection>,
) -> Result<Json<CompareRunsResponse>, WyrdErrorResponse> {
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller).compare(&request).await?,
    ))
}

/// Read the next page of several metric series at once.
///
/// # Errors
/// Returns the canonical body rejection and the errors of
/// [`Tracking::metric_histories`].
#[utoipa::path(
    post,
    path = "/experiments/runs/metric-histories",
    request_body = MetricHistoriesRequest,
    responses(
        (status = 200, description = "One outcome per requested series, in request order", body = MetricHistoriesResponse),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The batch does not hold one to twelve distinct series (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The tracking tables are unavailable; retry the same request (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics"))]
async fn metric_histories_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Result<Json<MetricHistoriesRequest>, JsonRejection>,
) -> Result<Json<MetricHistoriesResponse>, WyrdErrorResponse> {
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .metric_histories(&request)
            .await?,
    ))
}

/// Read one page of a Run's hardware samples.
///
/// # Errors
/// Returns the canonical path and body rejections and the errors of
/// [`Tracking::hardware`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/hardware",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    request_body = RunHardwareRequest,
    responses(
        (status = 200, description = "Up to 2,000 samples in observation order", body = Page<HardwareSample>),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The cursor belongs to another Run (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The tracking tables are unavailable; retry the same request (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.hardware"))]
async fn run_hardware_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    body: Result<Json<RunHardwareRequest>, JsonRejection>,
) -> Result<Json<Page<HardwareSample>>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .hardware(&run_id, &request)
            .await?,
    ))
}

/// Read a Run's current native table outputs.
///
/// # Errors
/// Returns the canonical path and body rejections and the errors of
/// [`Tracking::tables`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/tables",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    request_body = RunTablesRequest,
    responses(
        (status = 200, description = "Up to 50 table references in path order, or the one at the exact path", body = Page<RunTable>),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The path is malformed or combined with a cursor, or the cursor belongs to another Run (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not perform this operation (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The tracking tables are unavailable; retry the same request (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.tables"))]
async fn run_tables_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    body: Result<Json<RunTablesRequest>, JsonRejection>,
) -> Result<Json<Page<RunTable>>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .tables(&run_id, &request)
            .await?,
    ))
}

/// Preview the native table a Run currently holds at one path.
///
/// # Errors
/// Returns the canonical path and body rejections and the errors of
/// [`Tracking::table_preview`].
#[utoipa::path(
    post,
    path = "/experiments/runs/{run_id}/table-preview",
    params(("run_id" = String, Path, description = "Server-minted Run id")),
    request_body = RunTablePreviewRequest,
    responses(
        (status = 200, description = "Typed columns and the Run's first rows", body = RunTablePreview),
        (status = 404, description = "The tenant has no such Run (WYRD_EXPERIMENT_404_RUN_NOT_FOUND)", body = WyrdProblem),
        (status = 400, description = "The request is outside the operation's closed shape: an unknown, missing, or mistyped field (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 422, description = "The path no longer holds the named table (WYRD_EXPERIMENT_422_INVALID_INPUT)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal may not read the Run or the table (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem),
        (status = 503, description = "The tracking tables are unavailable; retry the same request (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Experiments"
)]
#[tracing::instrument(skip_all, fields(operation = "experiment.run.table_preview"))]
async fn run_table_preview_http(
    State(state): State<RegistryState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    run_id: Result<Path<(TenantKey, RunId)>, PathRejection>,
    body: Result<Json<RunTablePreviewRequest>, JsonRejection>,
) -> Result<Json<RunTablePreview>, WyrdErrorResponse> {
    let Path((_, run_id)) = run_id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = body.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Tracking::new(&state, &caller)
            .table_preview(&run_id, &request)
            .await?,
    ))
}
