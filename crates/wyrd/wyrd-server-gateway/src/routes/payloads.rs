//! Retrieval of captured payload objects.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use bifrost_oracle::catalog::{BifrostCatalogError, TableRef};
use bifrost_oracle::namespaces::BifrostNamespace;
use serde_json::json;
use sha2::{Digest, Sha256};
use wyrd_runtime::{Action, Permission, Resource};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::openai::GatewayFormFile;
use wyrd_storage::StorageError;

use super::GatewayResult;
use crate::service::unavailable;
use crate::state::GatewayState;
use wyrd_server_auth::audit;
use wyrd_server_http::{TenantKey, WyrdErrorResponse};
use wyrd_server_outbox::capture::object_path;

/// Audited operation name of a captured payload object retrieval.
const PAYLOAD_OBJECT_OPERATION: &str = "gateway.payload_object.get";

/// Stable absence of a captured payload object.
///
/// A non-canonical digest, another tenant's object, one that was never
/// captured, and one the storage bucket's lifecycle has already expired all
/// produce this single outcome, so a caller can distinguish none of them. It
/// never names the server-derived storage key.
fn object_not_found(digest: &str) -> WyrdErrorResponse {
    WyrdError::GatewayResourceNotFound {
        message: "captured payload object not found in tenant".to_owned(),
        details: json!({ "resource": "payload_object", "digest": digest }),
    }
    .into()
}

#[utoipa::path(
    get,
    path = "/gateway/payload-objects/{digest}",
    params(("digest" = String, Path, description = "Canonical sha256: digest of the captured object")),
    responses(
        (status = 200, description = "Exact captured bytes", content_type = "application/octet-stream", body = GatewayFormFile),
        (status = 404, description = "Object not found in tenant (WYRD_GATEWAY_404_RESOURCE_NOT_FOUND)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 403, description = "Payload and captured-table read permission required (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 503, description = "Catalog or storage unavailable, or token verification unavailable (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_AUTH_503_VERIFY_UNAVAILABLE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = "default", description = "Other gateway refusal (WYRD_SPEC_500_INTERNAL)", body = WyrdProblem, content_type = "application/problem+json")
    ),
    tag = "Gateway"
)]
/// `GET /v1/tenants/{tenantKey}/gateway/payload-objects/{digest}`.
///
/// Returns the exact bytes a captured call's typed reference names.
///
/// The tenant is taken only from the verified principal, never from the path,
/// and the storage key is derived from that tenant and the canonical digest, so
/// a digest belonging to another tenant simply resolves to an absent object.
/// Retrieval requires both tenant-wide `gateway_payload:read` and query access
/// scoped to this tenant's registered `bifrost.gateway.calls`, and each decision
/// is staged on the process audit outbox before the bytes are read. The table
/// UID is resolved by lookup alone, so a read provisions nothing. Because the
/// bucket lifecycle owns expiration, a reference can outlive its object; that
/// case returns the same stable not-found outcome as any absent object.
///
/// The returned bytes are hashed and must equal the requested digest, so
/// content replaced under a valid key is never served.
///
/// # Errors
/// Returns `GatewayResourceNotFound` for a non-canonical digest, a tenant with
/// no registered calls table, and an absent or expired object; the mapped
/// permission denial when either grant is missing; and the stable
/// `ServiceUnavailable` for catalog or storage failure and for stored
/// bytes that do not match the digest, without naming any storage locator.
#[tracing::instrument(skip_all, fields(operation = PAYLOAD_OBJECT_OPERATION))]
pub async fn gateway_payload_object(
    State(state): State<GatewayState>,
    wyrd_server_http::HttpCaller(caller): wyrd_server_http::HttpCaller,
    Path((_, digest)): Path<(TenantKey, String)>,
) -> GatewayResult<Response> {
    let tenant = caller.data_tenant_id;
    let path = object_path(tenant, &digest).ok_or_else(|| object_not_found(&digest))?;
    let resource = format!("payload_object:{digest}");
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &Permission::gateway_payload_read(),
        PAYLOAD_OBJECT_OPERATION,
        &resource,
    )?;
    let table = TableRef::new(BifrostNamespace::Gateway, "calls");
    let table_uid = state
        .bifrost
        .catalog()
        .ok_or_else(|| unavailable("this replica has no Bifrost catalog"))?
        .table_uid(&table, tenant)
        .await
        .map_err(|error| match error {
            BifrostCatalogError::TableNotFound(_) => object_not_found(&digest),
            other => unavailable(other).into(),
        })?;
    let scoped = Permission {
        resource: Resource::BifrostQuery,
        action: Action::Read,
        scope: table.permission_scope(&table_uid),
    };
    audit::authorize(
        &state.auth,
        state.bifrost.scribe_outbox(),
        &caller,
        &scoped,
        PAYLOAD_OBJECT_OPERATION,
        &resource,
    )?;
    let bytes = state
        .storage
        .get_object(&path)
        .await
        .map_err(|error| match error {
            StorageError::ObjectNotFound { .. } => object_not_found(&digest),
            other => unavailable(other).into(),
        })?;
    if format!("sha256:{}", hex::encode(Sha256::digest(&bytes))) != digest {
        return Err(unavailable("stored payload object does not match its digest").into());
    }
    let length = bytes.len().to_string();
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/octet-stream"),
            (CONTENT_LENGTH, length.as_str()),
        ],
        Body::from(bytes),
    )
        .into_response())
}
