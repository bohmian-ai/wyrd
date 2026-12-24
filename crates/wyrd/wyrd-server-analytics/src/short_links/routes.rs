//! HTTP routes for tenant-scoped investigation short links.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_server_http::{HttpCaller, TenantKey, WyrdErrorResponse, body_rejection, path_rejection};
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::short_link::{CreateShortLinkRequest, CreateShortLinkResponse, ResolvedShortLink};

use super::service::ShortLinks;
use crate::state::AnalyticsState;

/// Build the tenant-scoped short-links router.
pub fn short_links_router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(create_short_link))
        .routes(routes!(get_short_link))
        .with_state(state)
}

/// Create one tenant-scoped short link for an explicit Share action.
///
/// # Errors
/// Returns a stable Wyrd error on invalid state, insufficient permissions, a
/// missing or unreadable pinned asset, or storage failure.
#[utoipa::path(
    post,
    path = "/short-links",
    request_body = CreateShortLinkRequest,
    responses(
        (status = 201, description = "Short link created", body = CreateShortLinkResponse),
        (status = 400, description = "Invalid link state (WYRD_SPEC_400_VALIDATION, WYRD_VALA_400_QUERY_INVALID_SQL)", body = WyrdProblem),
        (status = 401, description = "Unauthenticated (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such pinned asset, or one the caller cannot read (WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "ShortLinks"
)]
#[tracing::instrument(skip(state, caller, request), fields(operation = "short_link.create"))]
async fn create_short_link(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    request: Result<Json<CreateShortLinkRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<CreateShortLinkResponse>), WyrdErrorResponse> {
    let Json(request) = request.map_err(|err| body_rejection(&err))?;
    let created = ShortLinks::new(&state, &caller).create(request).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Resolve one unexpired tenant-scoped short link after authorizing the caller
/// for the target investigation.
///
/// # Errors
/// Returns 404 when missing, expired, belonging to another tenant, or pinned to
/// an asset the caller cannot read, and 403 when the caller lacks authority for
/// the shared investigation.
#[utoipa::path(
    get,
    path = "/short-links/{link_id}",
    params(("link_id" = String, Path, description = "Opaque short link identifier")),
    responses(
        (status = 200, description = "Authorized short link state", body = ResolvedShortLink),
        (status = 401, description = "Unauthenticated (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "Permission denied (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "Short link not found or expired, or its pinned asset is missing or unreadable (WYRD_SPEC_404_NOT_FOUND, WYRD_ANALYTICS_404_ASSET_NOT_FOUND)", body = WyrdProblem),
    ),
    tag = "ShortLinks"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "short_link.resolve"))]
async fn get_short_link(
    State(state): State<AnalyticsState>,
    HttpCaller(caller): HttpCaller,
    path: Result<Path<(TenantKey, String)>, PathRejection>,
) -> Result<Json<ResolvedShortLink>, WyrdErrorResponse> {
    let Path((_, link_id)) = path.map_err(|err| path_rejection(&err))?;
    let resolved = ShortLinks::new(&state, &caller).resolve(&link_id).await?;
    Ok(Json(resolved))
}
