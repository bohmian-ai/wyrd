//! HTTP projection of Operator connection management.
//!
//! Six operations on `/v1/tenants/{tenantKey}/operator-connections`. Each handler parses its
//! typed path and body, then delegates to [`OperatorConnectionControl`], which
//! owns authorization, audit, sealing, and tenancy. A malformed body is
//! refused by position only, so a rejected secret value is never echoed.

use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::de::DeserializeOwned;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::OperatorConnectionId;
use wyrd_spec::operator_connection::{
    CreateOperatorConnectionRequest, OperatorConnectionPage, OperatorConnectionQuery,
    OperatorConnectionView, UpdateOperatorConnectionRequest,
};

use super::service::OperatorConnectionControl;
use crate::state::PlatformState;
use wyrd_server_http::TenantKey;
use wyrd_server_http::{WyrdErrorResponse, path_rejection, query_rejection};

/// Build the Operator connection routes for the `/v1` group.
pub fn operator_connections_router(state: PlatformState) -> OpenApiRouter<()> {
    OpenApiRouter::new()
        .routes(routes!(create_connection, list_connections))
        .routes(routes!(
            get_connection,
            update_connection,
            disable_connection
        ))
        .routes(routes!(renew_connection_encryption))
        .with_state(state)
}

/// Decode a JSON body without echoing any of its values.
///
/// # Errors
/// Returns [`WyrdError::OperatorConnectionInvalid`] naming the error class
/// and position only.
pub fn decode_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, WyrdError> {
    serde_json::from_slice(body).map_err(|error| WyrdError::OperatorConnectionInvalid {
        message: format!(
            "request body is not a valid connection request ({:?} error at line {} column {})",
            error.classify(),
            error.line(),
            error.column()
        ),
        details: serde_json::json!({ "line": error.line(), "column": error.column() }),
    })
}

/// Create one Operator connection and return its redacted view.
///
/// # Errors
/// Returns a stable Wyrd error for an invalid body, missing
/// `connections:write`, an unavailable key, a name conflict, or a failed write.
#[utoipa::path(
    post,
    path = "/operator-connections",
    request_body = CreateOperatorConnectionRequest,
    responses(
        (status = 201, description = "Connection created", body = OperatorConnectionView),
        (status = 400, description = "The body is invalid \
          (WYRD_OPERATOR_400_INVALID_CONNECTION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 409, description = "A connection of this provider and name exists \
          (WYRD_OPERATOR_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "No active connection key is readable, or the \
          registry is unavailable (WYRD_OPERATOR_503_KEY_UNAVAILABLE, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "operator_connection.create")
)]
async fn create_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    body: Bytes,
) -> Result<(StatusCode, Json<OperatorConnectionView>), WyrdErrorResponse> {
    let request: CreateOperatorConnectionRequest = decode_body(&body)?;
    let view = OperatorConnectionControl::new(&state)
        .create(&caller, request)
        .await?;
    Ok((StatusCode::CREATED, Json(view)))
}

/// List the tenant's Operator connections, redacted, in provider then name
/// order: every connection, or one page when `limit` is given.
///
/// # Errors
/// Returns a stable Wyrd error when the query is malformed or its limit is
/// outside 1–200, the caller lacks `connections:read`, or the read fails.
#[utoipa::path(
    get,
    path = "/operator-connections",
    params(OperatorConnectionQuery),
    responses(
        (status = 200, description = "Redacted connections, or one page of them", body = OperatorConnectionPage),
        (status = 400, description = "The query is malformed or its limit is outside 1-200 \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(
    name = "operator.connection.list",
    skip(state, caller, query),
    fields(operation = "operator_connection.list")
)]
async fn list_connections(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<OperatorConnectionQuery>, QueryRejection>,
) -> Result<Json<OperatorConnectionPage>, WyrdErrorResponse> {
    let Query(query) = query.map_err(|rejection| query_rejection(&rejection))?;
    Ok(Json(
        OperatorConnectionControl::new(&state)
            .list(&caller, &query)
            .await?,
    ))
}

/// Read one Operator connection, redacted.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `connections:read`, the connection is not in the caller's tenant, or the
/// read fails.
#[utoipa::path(
    get,
    path = "/operator-connections/{connection_id}",
    params(("connection_id" = OperatorConnectionId, Path, description = "Connection ID")),
    responses(
        (status = 200, description = "Redacted connection", body = OperatorConnectionView),
        (status = 400, description = "The connection ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such connection in the caller's tenant \
          (WYRD_OPERATOR_404_CONNECTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "operator_connection.read"))]
async fn get_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    connection_id: Result<Path<(TenantKey, OperatorConnectionId)>, PathRejection>,
) -> Result<Json<OperatorConnectionView>, WyrdErrorResponse> {
    let Path((_, connection_id)) = connection_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        OperatorConnectionControl::new(&state)
            .get(&caller, connection_id)
            .await?,
    ))
}

/// Update one Operator connection's authority, status, or secret.
///
/// # Errors
/// Returns a stable Wyrd error when the path or body is malformed, the
/// provider differs, the caller lacks `connections:write`, the connection is
/// not in the caller's tenant, a supplied secret cannot be sealed, or the
/// write fails.
#[utoipa::path(
    patch,
    path = "/operator-connections/{connection_id}",
    params(("connection_id" = OperatorConnectionId, Path, description = "Connection ID")),
    request_body = UpdateOperatorConnectionRequest,
    responses(
        (status = 200, description = "Updated connection", body = OperatorConnectionView),
        (status = 400, description = "The ID or body is invalid, or the provider differs \
          (WYRD_SPEC_400_VALIDATION, WYRD_OPERATOR_400_INVALID_CONNECTION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such connection in the caller's tenant \
          (WYRD_OPERATOR_404_CONNECTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "No active connection key is readable, or the \
          registry is unavailable (WYRD_OPERATOR_503_KEY_UNAVAILABLE, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "operator_connection.update")
)]
async fn update_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    connection_id: Result<Path<(TenantKey, OperatorConnectionId)>, PathRejection>,
    body: Bytes,
) -> Result<Json<OperatorConnectionView>, WyrdErrorResponse> {
    let Path((_, connection_id)) = connection_id.map_err(|rejection| path_rejection(&rejection))?;
    let request: UpdateOperatorConnectionRequest = decode_body(&body)?;
    Ok(Json(
        OperatorConnectionControl::new(&state)
            .update(&caller, connection_id, request)
            .await?,
    ))
}

/// Disable one Operator connection; the row is kept and may be re-enabled.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `connections:write`, the connection is not in the caller's tenant, or the
/// write fails.
#[utoipa::path(
    delete,
    path = "/operator-connections/{connection_id}",
    params(("connection_id" = OperatorConnectionId, Path, description = "Connection ID")),
    responses(
        (status = 200, description = "Disabled connection", body = OperatorConnectionView),
        (status = 400, description = "The connection ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such connection in the caller's tenant \
          (WYRD_OPERATOR_404_CONNECTION_NOT_FOUND)", body = WyrdProblem),
        (status = 503, description = "The registry is unavailable \
          (WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "operator_connection.disable"))]
async fn disable_connection(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    connection_id: Result<Path<(TenantKey, OperatorConnectionId)>, PathRejection>,
) -> Result<Json<OperatorConnectionView>, WyrdErrorResponse> {
    let Path((_, connection_id)) = connection_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        OperatorConnectionControl::new(&state)
            .disable(&caller, connection_id)
            .await?,
    ))
}

/// Renew one connection's encryption: reseal its unchanged secret under a
/// fresh data key on the same identity, status, and secret version.
///
/// Renewal protects the stored copy only. It does not replace or revoke the
/// credential at its provider; replace a leaked or expired credential with
/// PATCH and revoke the old value at its issuer.
///
/// # Errors
/// Returns a stable Wyrd error when the path is malformed, the caller lacks
/// `connections:write`, the connection is not in the caller's tenant, the
/// stored secret cannot be opened or resealed, a concurrent write changed the
/// connection first, or the write fails.
#[utoipa::path(
    post,
    path = "/operator-connections/{connection_id}/renew-encryption",
    params(("connection_id" = OperatorConnectionId, Path, description = "Connection ID")),
    responses(
        (status = 200, description = "Connection whose secret was resealed", body = OperatorConnectionView),
        (status = 400, description = "The connection ID is not a valid UUID \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks connections:write \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such connection in the caller's tenant \
          (WYRD_OPERATOR_404_CONNECTION_NOT_FOUND)", body = WyrdProblem),
        (status = 409, description = "A concurrent write changed the connection first \
          (WYRD_OPERATOR_409_CONNECTION_CONFLICT)", body = WyrdProblem),
        (status = 503, description = "The stored secret cannot be opened or resealed, or the \
          registry is unavailable (WYRD_OPERATOR_503_KEY_UNAVAILABLE, \
          WYRD_REGISTRY_503_REGISTRY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Operator connections"
)]
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "operator_connection.renew_encryption")
)]
async fn renew_connection_encryption(
    State(state): State<PlatformState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    connection_id: Result<Path<(TenantKey, OperatorConnectionId)>, PathRejection>,
) -> Result<Json<OperatorConnectionView>, WyrdErrorResponse> {
    let Path((_, connection_id)) = connection_id.map_err(|rejection| path_rejection(&rejection))?;
    Ok(Json(
        OperatorConnectionControl::new(&state)
            .renew_encryption(&caller, connection_id)
            .await?,
    ))
}
