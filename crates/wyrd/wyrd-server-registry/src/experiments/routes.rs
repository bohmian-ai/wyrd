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
    EndRunRequest, MetricHistoryQuery, MetricPoint, Page, RecordRunRequest, RecordRunResponse,
    RunArtifact, RunArtifactsQuery, RunFile, RunFilesQuery, RunQuery, RunRecord, RunSummary,
    StartRunRequest,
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
