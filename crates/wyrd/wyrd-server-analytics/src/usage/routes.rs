//! HTTP projection of the tenant usage reads: `GET
//! /v1/tenants/{tenantKey}/usage` and its overview summary at `/usage/summary`.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::usage::{UsageQuery, UsageReport, UsageSummary};

use super::service::UsageReports;
use crate::state::AnalyticsState;
use wyrd_server_http::error::WyrdErrorResponse;

/// Build the usage routes for the tenant `/v1` group.
pub fn usage_router(state: AnalyticsState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(read_usage))
        .routes(routes!(read_usage_summary))
        .with_state(state)
}

/// Read the caller tenant's accepted ingress by hour or day and source.
///
/// # Errors
/// Returns a stable Wyrd error for a malformed or over-long range, missing
/// `usage:read`, or unavailable accounting.
#[utoipa::path(
    get,
    path = "/usage",
    params(UsageQuery),
    responses(
        (status = 200, description = "Accepted ingress over the range", body = UsageReport),
        (status = 400, description = "The range is malformed, empty, reversed, or longer than \
          the granularity allows (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks usage:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Accounting state or the usage table cannot be read \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Usage"
)]
#[tracing::instrument(skip(state, caller, query), fields(operation = "usage.read"))]
async fn read_usage(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<UsageQuery>, QueryRejection>,
) -> Result<Json<UsageReport>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| WyrdError::Validation {
        message: format!(
            "usage query does not match the contract: {}",
            rejection.body_text()
        ),
        details: serde_json::json!({ "location": "query" }),
    })?;
    Ok(Json(UsageReports::new(&state).read(&caller, query).await?))
}

/// Read the caller tenant's accepted ingress this UTC month by source, with
/// its current storage.
///
/// # Errors
/// Returns a stable Wyrd error for missing `usage:read` or unavailable
/// accounting.
#[utoipa::path(
    get,
    path = "/usage/summary",
    responses(
        (status = 200, description = "This month's accepted ingress and current storage",
          body = UsageSummary),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks usage:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "Accounting state or the usage table cannot be read \
          (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Usage"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "usage.read"))]
async fn read_usage_summary(
    State(state): State<AnalyticsState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> Result<Json<UsageSummary>, WyrdErrorResponse> {
    Ok(Json(UsageReports::new(&state).summary(&caller).await?))
}
