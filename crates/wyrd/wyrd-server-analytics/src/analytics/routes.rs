//! HTTP routes of saved analytics.
//!
//! Each handler parses its typed request and delegates to [`Analytics`],
//! which owns every authorization, audit and storage decision.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_spec::analytics::{
    AnalyticsAsset, AnalyticsAssetList, AnalyticsAssetQuery, AnalyticsAssetSummary,
    AnalyticsExecution, AnalyticsHome, AssetAccessList, AssetPageQuery, AssetReferenceList,
    AssetRevisionList, CopyAnalyticsAssetRequest, CreateAnalyticsAssetRequest, DashboardExecution,
    ExecuteAnalyticsRequest, ExecuteDashboardDefinitionRequest, ExecuteDashboardRequest,
    GrantAssetAccessRequest, ListAnalyticsAssetsQuery, ListAssetAccessQuery,
    SelectAnalyticsHomeRequest, SetMaintainerRequest, UpdateAnalyticsAssetRequest,
};
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::ids::{AnalyticsAssetId, RoleBindingId};

use super::service::Analytics;
use crate::state::AnalyticsState;
use wyrd_server_http::TenantKey;
use wyrd_server_http::error::{WyrdErrorResponse, body_rejection, path_rejection, query_rejection};

/// Routes of saved analytics, mounted in the tenant group.
pub fn analytics_router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(list_assets, create_asset))
        .routes(routes!(get_asset, update_asset))
        .routes(routes!(list_revisions))
        .routes(routes!(get_revision))
        .routes(routes!(get_asset_query))
        .routes(routes!(copy_asset))
        .routes(routes!(archive_asset))
        .routes(routes!(list_references))
        .routes(routes!(list_access, grant_access))
        .routes(routes!(revoke_access))
        .routes(routes!(set_maintainer))
        .routes(routes!(execute))
        .routes(routes!(execute_dashboard))
        .routes(routes!(execute_dashboard_definition))
        .routes(routes!(get_home, select_home, reset_home))
        .with_state(state)
}

/// List the saved queries, charts and dashboards the caller may read.
///
/// # Errors
/// An internal error when the read fails.
#[utoipa::path(
    get,
    path = "/analytics/assets",
    params(ListAnalyticsAssetsQuery),
    responses(
        (status = 200, description = "Assets the caller may read, most recently updated first", body = AnalyticsAssetList),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn list_assets(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<ListAnalyticsAssetsQuery>, QueryRejection>,
) -> Result<Json<AnalyticsAssetList>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(Analytics::new(&state, &caller).list(&query).await?))
}

/// Save a new query, chart or dashboard. It is private to its creator unless
/// associated with a Service family.
///
/// # Errors
/// Validation, authorization and reference refusals, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/assets",
    request_body = CreateAnalyticsAssetRequest,
    responses(
        (status = 200, description = "The created asset at revision 1", body = AnalyticsAsset),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 403, description = "Query access, or Card write on the associated Service family, required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "A reference is archived or not shareable with the association (WYRD_ANALYTICS_409_ASSET_ARCHIVED, WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn create_asset(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<CreateAnalyticsAssetRequest>, JsonRejection>,
) -> Result<Json<AnalyticsAsset>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(Analytics::new(&state, &caller).create(request).await?))
}

/// Read one asset at its current revision.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    responses(
        (status = 200, description = "The asset at its current revision", body = AnalyticsAsset),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn get_asset(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
) -> Result<Json<AnalyticsAsset>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .get(id.as_uuid(), None)
            .await?,
    ))
}

/// Save a new immutable revision from the editor's base revision.
///
/// # Errors
/// The conflict, archive, validation and authorization refusals, and an internal error.
#[utoipa::path(
    put,
    path = "/analytics/assets/{id}",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    request_body = UpdateAnalyticsAssetRequest,
    responses(
        (status = 200, description = "The asset at its new revision", body = AnalyticsAsset),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 403, description = "The caller may read but not change the asset this way (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The base revision is stale (details.current_revision), or the asset or a newly placed reference is archived (WYRD_ANALYTICS_409_REVISION_CONFLICT, WYRD_ANALYTICS_409_ASSET_ARCHIVED, WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn update_asset(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    request: Result<Json<UpdateAnalyticsAssetRequest>, JsonRejection>,
) -> Result<Json<AnalyticsAsset>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .update(id.as_uuid(), request)
            .await?,
    ))
}

/// List one asset's revisions.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}/revisions",
    params(("id" = Uuid, Path, description = "Analytics asset id"), AssetPageQuery),
    responses(
        (status = 200, description = "One page of revisions, newest first", body = AssetRevisionList),
        (status = 400, description = "`after` is not a cursor this collection of this asset returned (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn list_revisions(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    query: Result<Query<AssetPageQuery>, QueryRejection>,
) -> Result<Json<AssetRevisionList>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .revisions(id.as_uuid(), query.after.as_deref())
            .await?,
    ))
}

/// Read one asset at one exact revision.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}/revisions/{revision}",
    params(("id" = Uuid, Path, description = "Analytics asset id"), ("revision" = u32, Path, description = "Revision number")),
    responses(
        (status = 200, description = "The asset at the named revision", body = AnalyticsAsset),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn get_revision(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, AnalyticsAssetId, u32)>, PathRejection>,
) -> Result<Json<AnalyticsAsset>, WyrdErrorResponse> {
    let Path((_, id, revision)) = path.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .get(id.as_uuid(), Some(revision))
            .await?,
    ))
}

/// Read one saved query or chart with the query it runs, as an editor
/// reopens it: a chart's pinned saved query revision is read and authorized
/// in this same request.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for an asset or pinned query the
/// caller cannot read, `WYRD_ANALYTICS_400_INVALID_DEFINITION` for a
/// dashboard, and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}/query",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    responses(
        (status = 200, description = "The query or chart at its current revision with the query it runs", body = AnalyticsAssetQuery),
        (status = 400, description = "A dashboard runs no single query (WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 404, description = "No such asset or pinned query, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(name = "analytics.asset.query", level = "info", skip(state, caller))]
pub async fn get_asset_query(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
) -> Result<Json<AnalyticsAssetQuery>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .query_of(id.as_uuid())
            .await?,
    ))
}

/// Copy one readable revision into a new asset the caller maintains.
///
/// # Errors
/// The read, association and reference refusals, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/assets/{id}/copy",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    request_body = CopyAnalyticsAssetRequest,
    responses(
        (status = 200, description = "The new independent copy at revision 1", body = AnalyticsAsset),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 403, description = "Query access, or Card write on the target Service family, required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "A reference is archived or not shareable with the association (WYRD_ANALYTICS_409_ASSET_ARCHIVED, WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn copy_asset(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    request: Result<Json<CopyAnalyticsAssetRequest>, JsonRejection>,
) -> Result<Json<AnalyticsAsset>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .copy(id.as_uuid(), request)
            .await?,
    ))
}

/// Archive one asset so nothing new can place it.
///
/// # Errors
/// The read and edit refusals, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/assets/{id}/archive",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    responses(
        (status = 200, description = "The archived asset; existing pins keep working", body = AnalyticsAssetSummary),
        (status = 403, description = "The caller may read but not change the asset this way (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn archive_asset(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
) -> Result<Json<AnalyticsAssetSummary>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .archive(id.as_uuid())
            .await?,
    ))
}

/// List the readable assets whose current revision pins this asset.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}/references",
    params(("id" = Uuid, Path, description = "Analytics asset id"), AssetPageQuery),
    responses(
        (status = 200, description = "One page of readable references to this asset, and how many references in unreadable assets are hidden", body = AssetReferenceList),
        (status = 400, description = "`after` is not a cursor this collection of this asset returned (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn list_references(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    query: Result<Query<AssetPageQuery>, QueryRejection>,
) -> Result<Json<AssetReferenceList>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .references(id.as_uuid(), query.after.as_deref())
            .await?,
    ))
}

/// Show who may use one asset's definition.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/assets/{id}/access",
    params(("id" = Uuid, Path, description = "Analytics asset id"), ListAssetAccessQuery),
    responses(
        (status = 200, description = "Maintainer, association and one page of explicit grants", body = AssetAccessList),
        (status = 400, description = "`after` is not a returned cursor (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn list_access(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    query: Result<Query<ListAssetAccessQuery>, QueryRejection>,
) -> Result<Json<AssetAccessList>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .access_list(id.as_uuid(), query.after.as_deref())
            .await?,
    ))
}

/// Grant an account or group read, edit or manage access to one library asset.
///
/// # Errors
/// The private-dependency, manage and subject refusals, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/assets/{id}/access",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    request_body = GrantAssetAccessRequest,
    responses(
        (status = 200, description = "The asset's access after the grant", body = AssetAccessList),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 403, description = "The caller may read but not change the asset this way (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The recipient cannot read a referenced asset (details.dependencies); nothing was granted (WYRD_ANALYTICS_409_PRIVATE_DEPENDENCY)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn grant_access(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    request: Result<Json<GrantAssetAccessRequest>, JsonRejection>,
) -> Result<Json<AssetAccessList>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .grant(id.as_uuid(), request)
            .await?,
    ))
}

/// Revoke one explicit grant on one asset.
///
/// # Errors
/// The manage refusal, an unknown grant, and an internal error.
#[utoipa::path(
    delete,
    path = "/analytics/assets/{id}/access/{binding_id}",
    params(("id" = Uuid, Path, description = "Analytics asset id"), ("binding_id" = Uuid, Path, description = "Grant to revoke")),
    responses(
        (status = 200, description = "The asset's access after the revocation", body = AssetAccessList),
        (status = 403, description = "The caller may read but not change the asset this way (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such readable asset, or the binding is not a grant on it (WYRD_ANALYTICS_404_ASSET_NOT_FOUND, WYRD_SPEC_404_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn revoke_access(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    path: Result<Path<(TenantKey, AnalyticsAssetId, RoleBindingId)>, PathRejection>,
) -> Result<Json<AssetAccessList>, WyrdErrorResponse> {
    let Path((_, id, binding_id)) = path.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .revoke(id.as_uuid(), binding_id)
            .await?,
    ))
}

/// Reassign who maintains one asset.
///
/// # Errors
/// The manage refusal, an unknown account, and an internal error.
#[utoipa::path(
    put,
    path = "/analytics/assets/{id}/maintainer",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    request_body = SetMaintainerRequest,
    responses(
        (status = 200, description = "The asset with its new maintainer", body = AnalyticsAssetSummary),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 403, description = "The caller may read but not change the asset this way (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn set_maintainer(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    request: Result<Json<SetMaintainerRequest>, JsonRejection>,
) -> Result<Json<AnalyticsAssetSummary>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .set_maintainer(id.as_uuid(), request)
            .await?,
    ))
}

/// Run one saved or draft query or chart as the caller.
///
/// Data access is the caller's own: a refusal or failure is the outcome,
/// not an error.
///
/// # Errors
/// Validation and definition read refusals, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/execute",
    request_body = ExecuteAnalyticsRequest,
    responses(
        (status = 200, description = "The executed query and its populated, schema_mismatch, denied or failed outcome", body = AnalyticsExecution),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 404, description = "The asset or Service is missing or unreadable (WYRD_ANALYTICS_404_ASSET_NOT_FOUND, WYRD_REGISTRY_404_CARD_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn execute(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<ExecuteAnalyticsRequest>, JsonRejection>,
) -> Result<Json<AnalyticsExecution>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller).execute(request).await?,
    ))
}

/// Run one dashboard revision's visible panels as the caller, each panel
/// isolated.
///
/// # Errors
/// The dashboard read refusal, an undeclared or mistyped variable, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/dashboards/{id}/execute",
    params(("id" = Uuid, Path, description = "Analytics asset id")),
    request_body = ExecuteDashboardRequest,
    responses(
        (status = 200, description = "Each visible panel's executed query and outcome", body = DashboardExecution),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 404, description = "The dashboard or Service is missing or unreadable (WYRD_ANALYTICS_404_ASSET_NOT_FOUND, WYRD_REGISTRY_404_CARD_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn execute_dashboard(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    id: Result<Path<(TenantKey, AnalyticsAssetId)>, PathRejection>,
    request: Result<Json<ExecuteDashboardRequest>, JsonRejection>,
) -> Result<Json<DashboardExecution>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| path_rejection(&rejection))?;
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .execute_dashboard(id.as_uuid(), request)
            .await?,
    ))
}

/// Run one unsaved dashboard definition's panels as the caller, each panel
/// isolated, storing nothing.
///
/// # Errors
/// An invalid definition, the Service read refusal of a scoped run, an
/// undeclared or mistyped variable, and an internal error.
#[utoipa::path(
    post,
    path = "/analytics/dashboards/execute",
    request_body = ExecuteDashboardDefinitionRequest,
    responses(
        (status = 200, description = "Each panel's executed query and outcome", body = DashboardExecution),
        (status = 400, description = "Invalid request or definition (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 404, description = "The Service is missing or unreadable (WYRD_REGISTRY_404_CARD_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn execute_dashboard_definition(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<ExecuteDashboardDefinitionRequest>, JsonRejection>,
) -> Result<Json<DashboardExecution>, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Ok(Json(
        Analytics::new(&state, &caller)
            .execute_dashboard_definition(request)
            .await?,
    ))
}

/// Read the caller's personal Home dashboard selection with the selected
/// dashboard at its current revision. Never writes.
///
/// # Errors
/// `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` for an unreadable selected
/// dashboard and an internal error.
#[utoipa::path(
    get,
    path = "/analytics/home",
    responses(
        (status = 200, description = "The selected dashboard, or null when Home shows its defaults", body = AnalyticsHome),
        (status = 404, description = "The selected dashboard no longer exists or the caller cannot read it (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn get_home(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<AnalyticsHome>, WyrdErrorResponse> {
    Ok(Json(Analytics::new(&state, &caller).home().await?))
}

/// Select one readable, unassociated, unarchived dashboard as the caller's
/// personal Home.
///
/// # Errors
/// The read, kind, association and archive refusals, and an internal error.
#[utoipa::path(
    put,
    path = "/analytics/home",
    request_body = SelectAnalyticsHomeRequest,
    responses(
        (status = 204, description = "The dashboard is the caller's Home"),
        (status = 400, description = "Not a dashboard, or a Service family dashboard (WYRD_SPEC_400_VALIDATION, WYRD_ANALYTICS_400_INVALID_DEFINITION)", body = WyrdProblem),
        (status = 404, description = "No such asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "The dashboard is archived (WYRD_ANALYTICS_409_ASSET_ARCHIVED)", body = WyrdProblem),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller, request))]
pub async fn select_home(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<SelectAnalyticsHomeRequest>, JsonRejection>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let Json(request) = request.map_err(|rejection| body_rejection(&rejection))?;
    Analytics::new(&state, &caller).select_home(request).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Clear the caller's personal Home selection so Home shows its defaults.
/// Deletes no dashboard.
///
/// # Errors
/// An internal error.
#[utoipa::path(
    delete,
    path = "/analytics/home",
    responses(
        (status = 204, description = "Home shows its defaults"),
        (status = 500, description = "A tenant store operation failed (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem)
    ),
    tag = "Analytics"
)]
#[tracing::instrument(level = "info", skip(state, caller))]
pub async fn reset_home(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<StatusCode, WyrdErrorResponse> {
    Analytics::new(&state, &caller).reset_home().await?;
    Ok(StatusCode::NO_CONTENT)
}
