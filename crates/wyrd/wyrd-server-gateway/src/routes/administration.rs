//! Tenant gateway administration handlers.
//!
//! Handlers parse the path name, then delegate to [`GatewayAdministration`],
//! which owns authorization, audit, validation, and persistence.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use wyrd_spec::error::WyrdProblem;
use wyrd_spec::gateway::{
    GatewayCapturePolicy, GatewayCapturePolicyWrite, GatewayContractError, GatewayControlsView,
    GatewayDeploymentsView, GatewayFallbackPolicy, GatewayGovernancePatch, GatewayGovernancePolicy,
    GatewayModelPricing, GatewayOverviewView, GatewayPriceRetired, GatewayPriceRetirement,
    GatewayPriceVersionWrite, GatewayPricingView, GatewayStatusView, GatewayUsageModelsRequest,
    GatewayUsageModelsResponse, GatewayUsageSummaryRequest, GatewayUsageSummaryResponse,
    GatewayViewQuery, ProviderCredentialInventory, ProviderCredentialView, ProviderCredentialWrite,
    ProviderDeployment, ProviderDeploymentsApplied, ProviderDeploymentsApply,
};
use wyrd_spec::ids::{ProviderCredentialName, ProviderDeploymentName};

use super::GatewayResult;
use crate::service::{GatewayAdministration, invalid};
use crate::state::GatewayState;
use wyrd_server_http::{TenantKey, WyrdErrorResponse};

/// Decodes administration view paging through the stable Wyrd error
/// contract.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `query` when malformed.
fn view_query(
    extracted: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<GatewayViewQuery> {
    extracted.map(|Query(query)| query).map_err(|_| {
        invalid(GatewayContractError::new(
            "query",
            "must be after, limit, model and before parameters",
        ))
        .into()
    })
}

/// Parses a path segment as a credential name.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `name` when invalid.
fn credential_name(raw: &str) -> GatewayResult<ProviderCredentialName> {
    ProviderCredentialName::new(raw).map_err(|_| invalid_name())
}

/// Parses a path segment as a deployment name.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `name` when invalid.
fn deployment_name(raw: &str) -> GatewayResult<ProviderDeploymentName> {
    ProviderDeploymentName::new(raw).map_err(|_| invalid_name())
}

/// Decodes a gateway JSON request body through the stable Wyrd error contract.
///
/// Axum's bare `Json` rejection would bypass the Wyrd problem mapper, so the
/// handlers extract `Result<Json<T>, JsonRejection>` after authentication and
/// convert malformed or shape-invalid bodies here. The rejection text is not
/// echoed because it may quote submitted secret-bearing input.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for field `body` when the body is
/// missing, not JSON, or not the expected contract shape.
fn body<T>(extracted: Result<Json<T>, JsonRejection>) -> GatewayResult<T> {
    extracted.map(|Json(value)| value).map_err(|_| {
        invalid(GatewayContractError::new(
            "body",
            "must be a JSON document matching the resource contract",
        ))
        .into()
    })
}

/// Stable rejection for an invalid path name.
fn invalid_name() -> WyrdErrorResponse {
    invalid(GatewayContractError::new(
        "name",
        "is not a valid resource name",
    ))
    .into()
}

#[utoipa::path(
    put,
    path = "/admin/gateway/provider-credentials/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    request_body = ProviderCredentialWrite,
    responses(
        (status = 200, body = ProviderCredentialView),
        (status = 400, description = "Invalid name or credential document (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "Credential is revoked or source changed (WYRD_GATEWAY_409_RESOURCE_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PUT /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}`.
///
/// Creates or rotates one tenant credential source; persists only the redacted
/// source and audits the decision.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, body, or source,
/// `GatewayResourceConflict` for a revoked name or a provider change that
/// would orphan a deployment, and authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.provider_credential.put"))]
pub async fn put_credential(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    write: Result<Json<ProviderCredentialWrite>, JsonRejection>,
) -> GatewayResult<Json<ProviderCredentialView>> {
    let name = credential_name(&name)?;
    let write = body(write)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .put_credential(&caller, &name, write)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/provider-credentials/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 200, body = ProviderCredentialView),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "Credential not found (WYRD_GATEWAY_404_RESOURCE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}`.
///
/// Reads one redacted credential view.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, `GatewayResourceNotFound`
/// when absent, and authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_credential.get")
)]
pub async fn get_credential(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<Json<ProviderCredentialView>> {
    let name = credential_name(&name)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .credential(&caller, &name)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/provider-credentials",
    responses(
        (status = 200, body = Vec<ProviderCredentialView>),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/provider-credentials`.
///
/// Lists the tenant's redacted credential views ordered by name.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_credential.list")
)]
pub async fn list_credentials(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<Vec<ProviderCredentialView>>> {
    Ok(Json(
        GatewayAdministration::new(&state)
            .credentials(&caller)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/provider-credentials/{name}/revoke",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 200, body = ProviderCredentialView),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "Credential not found (WYRD_GATEWAY_404_RESOURCE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/revoke`.
///
/// Terminally revokes one credential; repeating returns the same revocation.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, `GatewayResourceNotFound`
/// when absent, and authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_credential.revoke")
)]
pub async fn revoke_credential(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<Json<ProviderCredentialView>> {
    let name = credential_name(&name)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .revoke_credential(&caller, &name)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/provider-credentials/{name}/renew-encryption",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 200, body = ProviderCredentialView),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "Credential not found (WYRD_GATEWAY_404_RESOURCE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "Credential is revoked, holds no managed secret, or changed during the renewal (WYRD_GATEWAY_409_RESOURCE_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Stored-secret encryption, the administration store, or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}/renew-encryption`.
///
/// Reseals an active managed secret's unchanged provider key under a fresh
/// data key; deployments keep using the credential by name.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name,
/// `GatewayResourceNotFound` when absent, `GatewayResourceConflict` when
/// revoked, not managed, or changed concurrently, and authentication,
/// permission, encryption, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_credential.renew_encryption")
)]
pub async fn renew_credential_encryption(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<Json<ProviderCredentialView>> {
    let name = credential_name(&name)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .renew_credential_encryption(&caller, &name)
            .await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/admin/gateway/provider-credentials/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 204, description = "Deleted or already absent"),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "Credential is referenced (WYRD_GATEWAY_409_RESOURCE_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `DELETE /v1/tenants/{tenantKey}/admin/gateway/provider-credentials/{name}`.
///
/// Deletes an unreferenced credential; an absent name succeeds with 204.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, `GatewayResourceConflict`
/// while a deployment references it, and authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_credential.delete")
)]
pub async fn delete_credential(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<StatusCode> {
    let name = credential_name(&name)?;
    GatewayAdministration::new(&state)
        .delete_credential(&caller, &name)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    put,
    path = "/admin/gateway/provider-deployments/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    request_body = ProviderDeployment,
    responses(
        (status = 200, body = ProviderDeployment),
        (status = 400, description = "Invalid name, deployment document, or credential reference (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PUT /v1/tenants/{tenantKey}/admin/gateway/provider-deployments/{name}`.
///
/// Creates or replaces one deployment; only newly admitted calls observe it.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, document, or credential
/// reference, and authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.provider_deployment.put"))]
pub async fn put_deployment(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
    deployment: Result<Json<ProviderDeployment>, JsonRejection>,
) -> GatewayResult<Json<ProviderDeployment>> {
    let name = deployment_name(&name)?;
    let deployment = body(deployment)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .put_deployment(&caller, &name, deployment)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/provider-deployments/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 200, body = ProviderDeployment),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 404, description = "Deployment not found (WYRD_GATEWAY_404_RESOURCE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/provider-deployments/{name}`.
///
/// Reads one deployment.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, `GatewayResourceNotFound`
/// when absent, and authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_deployment.get")
)]
pub async fn get_deployment(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<Json<ProviderDeployment>> {
    let name = deployment_name(&name)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .deployment(&caller, &name)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/provider-deployments",
    responses(
        (status = 200, body = Vec<ProviderDeployment>),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/provider-deployments`.
///
/// Lists the tenant's deployments ordered by name.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_deployment.list")
)]
pub async fn list_deployments(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<Vec<ProviderDeployment>>> {
    Ok(Json(
        GatewayAdministration::new(&state)
            .deployments(&caller)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/provider-deployments",
    request_body = ProviderDeploymentsApply,
    responses(
        (status = 200, body = ProviderDeploymentsApplied),
        (status = 400, description = "Invalid document, credential source, or credential reference; nothing is applied (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "A submitted credential is revoked or its provider change would orphan a deployment; nothing is applied (WYRD_GATEWAY_409_RESOURCE_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Credential protection, administration store, or token verification unavailable; a refusal before commit applies nothing, but a failed commit acknowledgement can leave the document applied, so list the resources or reapply the same document (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/provider-deployments`.
///
/// Creates or replaces credentials and the deployments using them in one
/// tenant transaction; answers with redacted credential views. The answer is
/// sent after commit, so a caller that loses it cannot infer noncommit;
/// reapplying the same named document converges.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid document, source, or
/// reference, `GatewayResourceConflict` for a revoked credential, and
/// authentication, permission, sealing, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.provider_deployments.apply"))]
pub async fn apply_deployments(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    apply: Result<Json<ProviderDeploymentsApply>, JsonRejection>,
) -> GatewayResult<Json<ProviderDeploymentsApplied>> {
    let apply = body(apply)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .apply_deployments(&caller, apply)
            .await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/admin/gateway/provider-deployments/{name}",
    params(("name" = String, Path, description = "Tenant-scoped resource name")),
    responses(
        (status = 204, description = "Deleted or already absent"),
        (status = 400, description = "Invalid name (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `DELETE /v1/tenants/{tenantKey}/admin/gateway/provider-deployments/{name}`.
///
/// Deletes one deployment; an absent name succeeds with 204.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid name, and authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.provider_deployment.delete")
)]
pub async fn delete_deployment(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, name)): Path<(TenantKey, String)>,
) -> GatewayResult<StatusCode> {
    let name = deployment_name(&name)?;
    GatewayAdministration::new(&state)
        .delete_deployment(&caller, &name)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    put,
    path = "/admin/gateway/fallback-policy",
    request_body = GatewayFallbackPolicy,
    responses(
        (status = 200, body = GatewayFallbackPolicy),
        (status = 400, description = "Invalid fallback policy (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PUT /v1/tenants/{tenantKey}/admin/gateway/fallback-policy`.
///
/// Atomically replaces the tenant fallback policy for newly admitted calls.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body or policy, and
/// authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.fallback_policy.put"))]
pub async fn put_fallback(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    policy: Result<Json<GatewayFallbackPolicy>, JsonRejection>,
) -> GatewayResult<Json<GatewayFallbackPolicy>> {
    let policy = body(policy)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .put_fallback(&caller, policy)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/fallback-policy",
    responses(
        (status = 200, body = GatewayFallbackPolicy),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/fallback-policy`.
///
/// Reads the tenant fallback policy, or the empty default.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(skip(state, caller), fields(operation = "gateway.fallback_policy.get"))]
pub async fn get_fallback(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<GatewayFallbackPolicy>> {
    Ok(Json(
        GatewayAdministration::new(&state).fallback(&caller).await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/admin/gateway/fallback-policy",
    responses(
        (status = 204, description = "Deleted or already absent"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `DELETE /v1/tenants/{tenantKey}/admin/gateway/fallback-policy`.
///
/// Restores the empty fallback policy; repeating succeeds.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.fallback_policy.delete")
)]
pub async fn delete_fallback(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<StatusCode> {
    GatewayAdministration::new(&state)
        .delete_fallback(&caller)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    put,
    path = "/admin/gateway/governance-policy",
    request_body = GatewayGovernancePolicy,
    responses(
        (status = 200, body = GatewayGovernancePolicy),
        (status = 400, description = "Invalid governance policy (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 409, description = "A stored pricing version was resent with different content; nothing is applied (WYRD_GATEWAY_409_RESOURCE_CONFLICT)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PUT /v1/tenants/{tenantKey}/admin/gateway/governance-policy`.
///
/// Atomically replaces governance, retaining omitted pricing versions inactive.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body or policy,
/// `GatewayResourceConflict` for a resent pricing version with different
/// content, and authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.governance_policy.put"))]
pub async fn put_governance(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    policy: Result<Json<GatewayGovernancePolicy>, JsonRejection>,
) -> GatewayResult<Json<GatewayGovernancePolicy>> {
    let policy = body(policy)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .put_governance(&caller, policy)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/governance-policy",
    responses(
        (status = 200, body = GatewayGovernancePolicy),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/governance-policy`.
///
/// Reads the tenant governance policy with its pricing history.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.governance_policy.get")
)]
pub async fn get_governance(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<GatewayGovernancePolicy>> {
    Ok(Json(
        GatewayAdministration::new(&state)
            .governance(&caller)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/usage/summary",
    request_body = GatewayUsageSummaryRequest,
    responses(
        (status = 200, body = GatewayUsageSummaryResponse),
        (status = 400, description = "Unsupported window or section (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission or a read grant on recorded calls required (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Recorded calls or token verification unavailable (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/usage/summary`.
///
/// One independently computed section of recorded usage over one window.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body, and
/// authentication, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.usage.summary"))]
pub async fn usage_summary(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<GatewayUsageSummaryRequest>, JsonRejection>,
) -> GatewayResult<Json<GatewayUsageSummaryResponse>> {
    let request = body(request)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .usage_summary(&caller, &request)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/usage/models",
    request_body = GatewayUsageModelsRequest,
    responses(
        (status = 200, body = GatewayUsageModelsResponse),
        (status = 400, description = "Unsupported window or foreign cursor (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission or a read grant on recorded calls required (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_VALA_403_QUERY_FORBIDDEN)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Recorded calls or token verification unavailable (WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/usage/models`.
///
/// One page of requested deployment models with their recorded usage.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body, and
/// authentication, permission, or query errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.usage.models"))]
pub async fn usage_models(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    request: Result<Json<GatewayUsageModelsRequest>, JsonRejection>,
) -> GatewayResult<Json<GatewayUsageModelsResponse>> {
    let request = body(request)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .usage_models(&caller, &request)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/views/overview",
    params(GatewayViewQuery),
    responses(
        (status = 200, body = GatewayOverviewView),
        (status = 400, description = "Invalid paging or model address (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/views/overview`.
///
/// One page of deployment names and this replica's call recording health, for
/// the Overview screen.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for invalid paging, and
/// authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "gateway.view.overview")
)]
pub async fn overview_view(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<Json<GatewayOverviewView>> {
    let query = view_query(query)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .overview_view(&caller, &query)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/views/deployments",
    params(GatewayViewQuery),
    responses(
        (status = 200, body = GatewayDeploymentsView),
        (status = 400, description = "Invalid paging or model address (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/views/deployments`.
///
/// One page of deployments with credential state and replica-local cooldown,
/// plus the fallback policy.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for invalid paging, and
/// authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "gateway.view.deployments")
)]
pub async fn deployments_view(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<Json<GatewayDeploymentsView>> {
    let query = view_query(query)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .deployments_view(&caller, &query)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/views/controls",
    params(GatewayViewQuery),
    responses(
        (status = 200, body = GatewayControlsView),
        (status = 400, description = "Invalid paging or model address (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/views/controls`.
///
/// Governance sections without pricing history, fallback, capture, quota
/// state and one page of deployment models.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for invalid paging, and
/// authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "gateway.view.controls")
)]
pub async fn controls_view(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<Json<GatewayControlsView>> {
    let query = view_query(query)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .controls_view(&caller, &query)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/views/pricing",
    params(GatewayViewQuery),
    responses(
        (status = 200, body = GatewayPricingView),
        (status = 400, description = "Invalid paging or model address (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/views/pricing`.
///
/// One page of priced or listed models with the prices in force, and with
/// `model` one page of its retained versions.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for invalid paging, and
/// authentication, permission, or storage errors.
#[tracing::instrument(skip(state, caller, query), fields(operation = "gateway.view.pricing"))]
pub async fn pricing_view(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<Json<GatewayPricingView>> {
    let query = view_query(query)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .pricing_view(&caller, &query)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/views/credentials",
    params(GatewayViewQuery),
    responses(
        (status = 200, body = ProviderCredentialInventory),
        (status = 400, description = "Invalid paging or model address (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/views/credentials`.
///
/// One page of redacted credentials with the deployments naming each.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for invalid paging, and
/// authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller, query),
    fields(operation = "gateway.view.credentials")
)]
pub async fn credential_inventory(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    query: Result<Query<GatewayViewQuery>, QueryRejection>,
) -> GatewayResult<Json<ProviderCredentialInventory>> {
    let query = view_query(query)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .credential_inventory(&caller, &query)
            .await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/admin/gateway/governance-policy",
    request_body = GatewayGovernancePatch,
    responses(
        (status = 200, body = GatewayGovernancePolicy),
        (status = 400, description = "Invalid section or a budget currency differing from active pricing (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PATCH /v1/tenants/{tenantKey}/admin/gateway/governance-policy`.
///
/// Replaces only the named governance sections; pricing and omitted sections
/// stay as stored. The response carries no pricing.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body, and
/// authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.governance_policy.patch"))]
pub async fn patch_governance(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    write: Result<Json<GatewayGovernancePatch>, JsonRejection>,
) -> GatewayResult<Json<GatewayGovernancePolicy>> {
    let write = body(write)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .patch_governance(&caller, write)
            .await?,
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/model-prices",
    request_body = GatewayPriceVersionWrite,
    responses(
        (status = 201, body = GatewayModelPricing),
        (status = 400, description = "Invalid rates, a differing currency, or a version already effective then (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/model-prices`.
///
/// Adds an active tenant pricing version for one model; earlier versions are
/// kept.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body, and
/// authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.model_price.add"))]
pub async fn add_price(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    write: Result<Json<GatewayPriceVersionWrite>, JsonRejection>,
) -> GatewayResult<(StatusCode, Json<GatewayModelPricing>)> {
    let write = body(write)?;
    Ok((
        StatusCode::CREATED,
        Json(
            GatewayAdministration::new(&state)
                .add_price(&caller, write)
                .await?,
        ),
    ))
}

#[utoipa::path(
    post,
    path = "/admin/gateway/model-prices/retire",
    request_body = GatewayPriceRetirement,
    responses(
        (status = 200, body = GatewayPriceRetired),
        (status = 400, description = "Invalid body (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `POST /v1/tenants/{tenantKey}/admin/gateway/model-prices/retire`.
///
/// Stops every active tenant pricing version of one model, retaining them.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body, and
/// authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.model_price.retire"))]
pub async fn retire_price(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    write: Result<Json<GatewayPriceRetirement>, JsonRejection>,
) -> GatewayResult<Json<GatewayPriceRetired>> {
    let write = body(write)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .retire_price(&caller, write)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/status",
    responses(
        (status = 200, body = GatewayStatusView),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/status`.
///
/// Reads price catalog freshness, prices in force, quota consumption,
/// deployment cooldown, and metadata recording health as the answering
/// replica's enforcement owners hold them.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(skip(state, caller), fields(operation = "gateway.status.get"))]
pub async fn get_status(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<GatewayStatusView>> {
    Ok(Json(
        GatewayAdministration::new(&state).status(&caller).await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/admin/gateway/governance-policy",
    responses(
        (status = 204, description = "Deleted or already absent"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `DELETE /v1/tenants/{tenantKey}/admin/gateway/governance-policy`.
///
/// Clears limits and budgets and retires pricing; repeating succeeds.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(
    skip(state, caller),
    fields(operation = "gateway.governance_policy.delete")
)]
pub async fn delete_governance(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<StatusCode> {
    GatewayAdministration::new(&state)
        .delete_governance(&caller)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    put,
    path = "/admin/gateway/capture-policy",
    request_body = GatewayCapturePolicyWrite,
    responses(
        (status = 200, body = GatewayCapturePolicy),
        (status = 400, description = "Invalid capture policy (WYRD_GATEWAY_400_INVALID_CONFIGURATION)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `PUT /v1/tenants/{tenantKey}/admin/gateway/capture-policy`.
///
/// Replaces the capture policy, bumping its version only on a content change.
///
/// # Errors
/// Returns `GatewayInvalidConfiguration` for an invalid body or mode/field combination,
/// and authentication, permission, or storage errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.capture_policy.put"))]
pub async fn put_capture(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    write: Result<Json<GatewayCapturePolicyWrite>, JsonRejection>,
) -> GatewayResult<Json<GatewayCapturePolicy>> {
    let write = body(write)?;
    Ok(Json(
        GatewayAdministration::new(&state)
            .put_capture(&caller, write)
            .await?,
    ))
}

#[utoipa::path(
    get,
    path = "/admin/gateway/capture-policy",
    responses(
        (status = 200, body = GatewayCapturePolicy),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Gateway permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Administration store or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/admin/gateway/capture-policy`.
///
/// Reads the capture policy, or the disabled version-1 default.
///
/// # Errors
/// Returns authentication, permission, or storage errors.
#[tracing::instrument(skip(state, caller), fields(operation = "gateway.capture_policy.get"))]
pub async fn get_capture(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
) -> GatewayResult<Json<GatewayCapturePolicy>> {
    Ok(Json(
        GatewayAdministration::new(&state).capture(&caller).await?,
    ))
}
