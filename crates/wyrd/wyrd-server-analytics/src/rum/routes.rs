//! HTTP projection of tenant browser RUM.
//!
//! Handlers parse paths, queries, and bodies into the `wyrd_spec::rum`
//! contracts, refusing malformed input with `WYRD_RUM_400_INVALID_REQUEST`,
//! then delegate to [`Rum`], which owns authorization, audit, validation,
//! and persistence.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use serde::de::DeserializeOwned;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use uuid::Uuid;
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::ids::{RumApplicationName, RumSourceArtifactId};
use wyrd_spec::rum::{
    MAX_BATCH_BYTES, MAX_SOURCE_MAP_BYTES, RumApplication, RumApplicationList, RumApplicationPage,
    RumApplicationWrite, RumBatch, RumBatchReceipt, RumContractError, RumErrorDetail,
    RumErrorGroupList, RumExplorer, RumExplorerQuery, RumPageQuery, RumPerformance, RumRange,
    RumSessionList, RumSessionTimeline, RumSourceArtifact, RumSourceArtifactIdentity,
    RumSourceArtifactList,
};

use super::service::{Rum, invalid};
use crate::state::AnalyticsState;
use wyrd_server_http::TenantKey;
use wyrd_server_http::error::WyrdErrorResponse;

/// Handler result carrying a stable Wyrd error.
type RumResult<T> = Result<T, WyrdErrorResponse>;

/// Builds the tenant RUM routes for the `/v1` group.
pub fn rum_router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(list_applications))
        .routes(routes!(
            put_application,
            get_application,
            delete_application
        ))
        .routes(routes!(ingest_batch))
        .layer(DefaultBodyLimit::max(MAX_BATCH_BYTES))
        .merge(
            OpenApiRouter::new()
                .routes(routes!(upload_source, list_sources))
                .layer(DefaultBodyLimit::max(MAX_SOURCE_MAP_BYTES)),
        )
        .routes(routes!(delete_source))
        .routes(routes!(list_sessions))
        .routes(routes!(get_session))
        .routes(routes!(list_errors))
        .routes(routes!(get_error))
        .routes(routes!(get_performance))
        .routes(routes!(get_explorer))
        .with_state(state)
}

/// Parses an application path name.
///
/// # Errors
/// Returns `WYRD_RUM_400_INVALID_REQUEST` naming `name` for an invalid
/// application name.
fn application(name: &str) -> RumResult<RumApplicationName> {
    RumApplicationName::new(name.to_owned()).map_err(|_| {
        invalid(&RumContractError::new(
            "name",
            "is not a valid application name",
        ))
        .into()
    })
}

/// Parses a JSON body into `T`, naming the body on refusal.
///
/// # Errors
/// Returns `WYRD_RUM_400_INVALID_REQUEST` naming `body` for an unreadable
/// or malformed JSON body.
fn body<T: DeserializeOwned>(bytes: Result<Bytes, BytesRejection>) -> RumResult<T> {
    let refused = |reason: String| -> WyrdErrorResponse {
        invalid(&RumContractError::new("body", reason)).into()
    };
    let bytes = bytes.map_err(|rejection| refused(rejection.body_text()))?;
    serde_json::from_slice(&bytes).map_err(|error| refused(error.to_string()))
}

/// Unwraps a query string, naming it on refusal.
///
/// # Errors
/// Returns `WYRD_RUM_400_INVALID_REQUEST` naming `query` for a malformed
/// query string.
fn query<T>(query: Result<Query<T>, QueryRejection>) -> RumResult<T> {
    query
        .map(|Query(value)| value)
        .map_err(|rejection| invalid(&RumContractError::new("query", rejection.body_text())).into())
}

#[utoipa::path(
    get,
    path = "/rum/applications",
    params(RumApplicationPage),
    responses(
        (status = 200, body = RumApplicationList),
        (status = 400, description = "Invalid page (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "RUM storage unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications`: one keyset page of the applications whose
/// Service the caller may read.
///
/// # Errors
/// Returns validation, authentication, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.application.list"))]
pub async fn list_applications(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    page: Result<Query<RumApplicationPage>, QueryRejection>,
) -> RumResult<Json<RumApplicationList>> {
    let page = query(page)?;
    Ok(Json(
        Rum::new(&state).list_applications(&caller, &page).await?,
    ))
}

#[utoipa::path(
    put,
    path = "/rum/applications/{name}",
    params(("name" = String, Path, description = "Application name")),
    request_body = RumApplicationWrite,
    responses(
        (status = 200, body = RumApplication),
        (status = 400, description = "Invalid application (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Card write on the Service family required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "RUM storage unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `PUT /v1/tenants/{tenantKey}/rum/applications/{name}`: create or replace an application.
///
/// # Errors
/// Returns validation, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.application.put", %name))]
pub async fn put_application(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    bytes: Result<Bytes, BytesRejection>,
) -> RumResult<Json<RumApplication>> {
    let name = application(&name)?;
    let write = body(bytes)?;
    Ok(Json(
        Rum::new(&state)
            .put_application(&caller, &name, write)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}",
    params(("name" = String, Path, description = "Application name")),
    responses(
        (status = 200, body = RumApplication),
        (status = 404, description = "No such application (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Card read on the Service family required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}`.
///
/// # Errors
/// Returns not-found, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.application.get", %name))]
pub async fn get_application(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> RumResult<Json<RumApplication>> {
    let name = application(&name)?;
    Ok(Json(
        Rum::new(&state).get_application(&caller, &name).await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/rum/applications/{name}",
    params(("name" = String, Path, description = "Application name")),
    responses(
        (status = 204, description = "Deleted with its source artifacts"),
        (status = 404, description = "No such application (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Card write on the Service family required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `DELETE /v1/tenants/{tenantKey}/rum/applications/{name}`.
///
/// # Errors
/// Returns not-found, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.application.delete", %name))]
pub async fn delete_application(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> RumResult<StatusCode> {
    let name = application(&name)?;
    Rum::new(&state).delete_application(&caller, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post,
    path = "/rum/applications/{name}/batches",
    params(("name" = String, Path, description = "Application name")),
    request_body = RumBatch,
    responses(
        (status = 429, description = "An exhausted tenant bifrost_ingress budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 202, body = RumBatchReceipt),
        (status = 400, description = "Invalid batch, release, or environment (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "bifrost_record:write required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No such application (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Writer unavailable; retry the same batch (WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `POST /v1/tenants/{tenantKey}/rum/applications/{name}/batches`: accept one relayed browser batch.
///
/// # Errors
/// Returns validation, permission, not-found, or writer errors.
#[tracing::instrument(skip_all, fields(operation = "rum.batch.ingest", %name))]
pub async fn ingest_batch(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    bytes: Result<Bytes, BytesRejection>,
) -> RumResult<(StatusCode, Json<RumBatchReceipt>)> {
    let name = application(&name)?;
    let batch = body(bytes)?;
    let receipt = Rum::new(&state).ingest(&caller, &name, batch).await?;
    Ok((StatusCode::ACCEPTED, Json(receipt)))
}

#[utoipa::path(
    post,
    path = "/rum/applications/{name}/sources",
    params(("name" = String, Path, description = "Application name"), RumSourceArtifactIdentity),
    request_body(content = Vec<u8>, content_type = "application/json", description = "Source Map v3 document"),
    responses(
        (status = 429, description = "An exhausted tenant object_storage budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 201, body = RumSourceArtifact),
        (status = 400, description = "Invalid identity or map (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "rum_source:write required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No such application (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `POST /v1/tenants/{tenantKey}/rum/applications/{name}/sources`: upload one private source map.
///
/// # Errors
/// Returns validation, permission, not-found, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.source.upload", %name))]
pub async fn upload_source(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    identity: Result<Query<RumSourceArtifactIdentity>, QueryRejection>,
    bytes: Result<Bytes, BytesRejection>,
) -> RumResult<(StatusCode, Json<RumSourceArtifact>)> {
    let name = application(&name)?;
    let identity = query(identity)?;
    let bytes = bytes.map_err(|rejection| -> WyrdErrorResponse {
        invalid(&RumContractError::new("source_map", rejection.body_text())).into()
    })?;
    let artifact = Rum::new(&state)
        .upload_source(&caller, &name, identity, bytes.to_vec())
        .await?;
    Ok((StatusCode::CREATED, Json(artifact)))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/sources",
    params(("name" = String, Path, description = "Application name")),
    responses(
        (status = 200, body = RumSourceArtifactList),
        (status = 403, description = "rum_source:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No such application (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/sources`: the live source artifacts.
///
/// # Errors
/// Returns permission, not-found, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.source.list", %name))]
pub async fn list_sources(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> RumResult<Json<RumSourceArtifactList>> {
    let name = application(&name)?;
    Ok(Json(Rum::new(&state).list_sources(&caller, &name).await?))
}

#[utoipa::path(
    delete,
    path = "/rum/applications/{name}/sources/{artifact_id}",
    params(
        ("name" = String, Path, description = "Application name"),
        ("artifact_id" = String, Path, description = "Source artifact id")
    ),
    responses(
        (status = 204, description = "Deleted; its object is removed"),
        (status = 403, description = "rum_source:write required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "No such application or artifact (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `DELETE /v1/tenants/{tenantKey}/rum/applications/{name}/sources/{artifact_id}`.
///
/// # Errors
/// Returns permission, not-found, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.source.delete", %name))]
pub async fn delete_source(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name, artifact_id)): Path<(TenantKey, String, String)>,
) -> RumResult<StatusCode> {
    let name = application(&name)?;
    let artifact_id = Uuid::parse_str(&artifact_id)
        .ok()
        .and_then(|id| RumSourceArtifactId::new(id).ok())
        .ok_or(())
        .map_err(|()| -> WyrdErrorResponse {
            invalid(&RumContractError::new(
                "artifact_id",
                "is not a source artifact id",
            ))
            .into()
        })?;
    Rum::new(&state)
        .delete_source(&caller, &name, artifact_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/sessions",
    params(("name" = String, Path, description = "Application name"), RumPageQuery),
    responses(
        (status = 200, body = RumSessionList),
        (status = 400, description = "Invalid range, page or cursor (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Service read and bifrost_query:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/sessions`: one page of sessions, latest first.
///
/// # Errors
/// Returns validation, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "rum.sessions.list", %name))]
pub async fn list_sessions(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    range: Result<Query<RumPageQuery>, QueryRejection>,
) -> RumResult<Json<RumSessionList>> {
    let name = application(&name)?;
    let range = query(range)?;
    Ok(Json(
        Rum::new(&state).sessions(&caller, &name, &range).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/sessions/{session_id}",
    params(
        ("name" = String, Path, description = "Application name"),
        ("session_id" = Uuid, Path, description = "Session id"),
        RumPageQuery
    ),
    responses(
        (status = 200, body = RumSessionTimeline),
        (status = 404, description = "No such session (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Service read and bifrost_query:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/sessions/{session_id}`: one page of one
/// session's timeline.
///
/// # Errors
/// Returns not-found, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "rum.session.get", %name))]
pub async fn get_session(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name, session_id)): Path<(TenantKey, String, Uuid)>,
    range: Result<Query<RumPageQuery>, QueryRejection>,
) -> RumResult<Json<RumSessionTimeline>> {
    let name = application(&name)?;
    let range = query(range)?;
    Ok(Json(
        Rum::new(&state)
            .timeline(&caller, &name, session_id, &range)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/errors",
    params(("name" = String, Path, description = "Application name"), RumPageQuery),
    responses(
        (status = 200, body = RumErrorGroupList),
        (status = 400, description = "Invalid range (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Service read and bifrost_query:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/errors`: one page of errors grouped by
/// exact type and message.
///
/// # Errors
/// Returns validation, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "rum.errors.list", %name))]
pub async fn list_errors(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    range: Result<Query<RumPageQuery>, QueryRejection>,
) -> RumResult<Json<RumErrorGroupList>> {
    let name = application(&name)?;
    let range = query(range)?;
    Ok(Json(
        Rum::new(&state)
            .error_groups(&caller, &name, &range)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/errors/{event_id}",
    params(
        ("name" = String, Path, description = "Application name"),
        ("event_id" = Uuid, Path, description = "Error event id"),
        RumRange
    ),
    responses(
        (status = 200, body = RumErrorDetail),
        (status = 404, description = "No such error event (WYRD_RUM_404_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Service read and bifrost_query:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/errors/{event_id}`: one error with its
/// stack mapping; resolved frames need `rum_source:read`.
///
/// # Errors
/// Returns not-found, permission, storage, or query errors.
#[tracing::instrument(skip_all, fields(operation = "rum.error.get", %name))]
pub async fn get_error(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name, event_id)): Path<(TenantKey, String, Uuid)>,
    range: Result<Query<RumRange>, QueryRejection>,
) -> RumResult<Json<RumErrorDetail>> {
    let name = application(&name)?;
    let range = query(range)?;
    Ok(Json(
        Rum::new(&state)
            .error_detail(&caller, &name, event_id, &range)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/applications/{name}/performance",
    params(("name" = String, Path, description = "Application name"), RumRange),
    responses(
        (status = 200, body = RumPerformance),
        (status = 400, description = "Invalid range (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Service read and bifrost_query:read required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/applications/{name}/performance`: Web Vitals, their trends,
/// slow pages and requests, and sampling; a failed section is named in
/// `problems`.
///
/// # Errors
/// Returns validation, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "rum.performance.get", %name))]
pub async fn get_performance(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    range: Result<Query<RumRange>, QueryRejection>,
) -> RumResult<Json<RumPerformance>> {
    let name = application(&name)?;
    let range = query(range)?;
    Ok(Json(
        Rum::new(&state).performance(&caller, &name, &range).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/rum/explorer",
    params(RumExplorerQuery),
    responses(
        (status = 200, body = RumExplorer),
        (status = 400, description = "Invalid range or query (WYRD_RUM_400_INVALID_REQUEST)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "RUM storage unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "RUM"
)]
/// `GET /v1/tenants/{tenantKey}/rum/explorer`: one application's requested view, open error
/// group, and open session or error, with the first selector page when asked, in one read;
/// a refused section is named in `problems`.
///
/// # Errors
/// Returns validation, authentication, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "rum.explorer.get"))]
pub async fn get_explorer(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    explorer: Result<Query<RumExplorerQuery>, QueryRejection>,
) -> RumResult<Json<RumExplorer>> {
    let explorer = query(explorer)?;
    Ok(Json(
        Box::pin(Rum::new(&state).explorer(&caller, &explorer)).await?,
    ))
}
