//! Axum adapters for storage service functions.
//!
//! Authentication is applied once to the whole `/v1` router by HTTP
//! middleware. These handlers add the operation-specific `card_read` or
//! `card_write` permission before calling storage services; keeping that check
//! beside the route makes the capability required by each operation explicit.
//! Operations on an existing upload select the permission from its persisted
//! owner: `card_write` for a Card file, any `verifier:run` grant for a
//! verification File upload opened by `POST /v1/tenants/{tenantKey}/verification/evidence`.

use std::str::FromStr;

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use wyrd_runtime::Permission;
use wyrd_spec::error::storage::WyrdStorageError;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::ids::{CardUid, IdempotencyKey};
use wyrd_spec::registry::{CardFilePreview, CardFilePreviewRequest};
use wyrd_spec::storage::{
    AbortResponse, DownloadInitRequest, IDEMPOTENCY_KEY_HEADER, LocalBlobUploadResponse,
    PartUrlResponse, StorageBackendKind, UploadCompleteRequest, UploadId, UploadInitRequest,
};
use wyrd_storage::BackendConfig;
use wyrd_storage::service::{self, StorageCaller, UploadOwner};

use crate::components::auth::Caller;
use crate::components::cards::routes::{authorize_card_objects, authorize_card_uid};
use crate::components::cards::service::card_file;
use crate::components::storage::inventory::ObjectInventory;
use crate::components::verification::service::VerificationControl;
use crate::http::TenantKey;
use crate::http::error::{WyrdErrorResponse, body_rejection};
use crate::state::AppState;
use crate::verification::hosted::inspection;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

/// Build storage routes for the `/v1` group.
pub fn storage_router(state: &AppState) -> OpenApiRouter<AppState> {
    let router = OpenApiRouter::new()
        .routes(routes!(init))
        .routes(routes!(part_url))
        .routes(routes!(complete))
        .routes(routes!(abort))
        .routes(routes!(download_init))
        .routes(routes!(preview))
        .routes(routes!(delete_file));

    if matches!(state.storage.backend_config(), BackendConfig::Local { .. }) {
        router
            .routes(routes!(local_blob))
            .routes(routes!(download_local_blob))
    } else {
        router
    }
}

/// Create or replay a storage upload initialization.
#[utoipa::path(
    post,
    path = "/cards/upload/init",
    request_body = UploadInitRequest,
    params(("Idempotency-Key" = Option<String>, Header, description = "Replays an \
      initialization instead of planning a second upload")),
    responses(
        (status = 429, description = "An exhausted tenant object_storage budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 200, description = "Upload plan, replayed unchanged for a repeated \
          idempotency key", body = wyrd_spec::storage::UploadInitResponse),
        (status = 400, description = "The idempotency key, the artifact path, or the declared \
          digest or size is invalid (WYRD_SPEC_400_VALIDATION, \
          WYRD_STORAGE_400_TENANT_PATH_MISMATCH, WYRD_STORAGE_400_ARTIFACT_TOO_LARGE, \
          WYRD_STORAGE_400_SHA256_INVALID, WYRD_STORAGE_400_SIZE_INVALID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card write on the Card's family or \
          version, or the object belongs to another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 409, description = "The upload record conflicts with one already stored \
          (WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or \
          the storage backend is transiently unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
async fn init(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
    Json(body): Json<UploadInitRequest>,
) -> Result<Json<wyrd_spec::storage::UploadInitResponse>, WyrdErrorResponse> {
    authorize_card_uid(
        &state,
        &caller,
        &Permission::card_write(),
        "storage.upload.init",
        &body.card_uid,
    )
    .await?;
    state
        .admit(
            caller.data_tenant_id,
            &[wyrd_spec::tenant_policy::BudgetedResource::ObjectStorage],
        )
        .await?;
    let idempotency_key = extract_idempotency_key(&headers)?;
    let storage_caller = minting_storage_caller(&state, &caller).await?;
    service::upload_init(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller,
        idempotency_key,
        body,
    )
    .await
    .map(Json)
    .map_err(WyrdErrorResponse::from)
}

#[derive(Debug, Deserialize)]
struct PartUrlQuery {
    /// One-based multipart part number requested by the client.
    part_number: u32,
}

/// Mint a URL or equivalent protocol data for one upload part.
///
/// The permission is selected by the upload's persisted owner. Minting is
/// read-only, so a retry mints a fresh URL for the same part.
///
/// # Errors
/// Returns the upload-id and owner-selected authorization refusals,
/// `WYRD_STORAGE_404_UPLOAD_NOT_FOUND` for an unknown or foreign upload, and
/// the storage service's part-URL errors.
#[utoipa::path(
    post,
    path = "/cards/upload/{id}/part-url",
    params(
        ("id" = String, Path, description = "Upload the part belongs to"),
        ("part_number" = u32, Query, description = "One-based multipart part number")
    ),
    responses(
        (status = 429, description = "An exhausted tenant object_storage budget rejects new work; \
          details.violations names each budget (WYRD_USAGE_429_BUDGET_EXCEEDED)", body = WyrdProblem),
        (status = 200, description = "Part upload instructions", body = PartUrlResponse),
        (status = 400, description = "The upload identifier is not one this server minted \
          (WYRD_STORAGE_400_INVALID_UPLOAD_ID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card write for a Card upload or any \
          `verifier:run` grant for a verification File upload, or the object belongs to another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such upload (WYRD_STORAGE_404_UPLOAD_NOT_FOUND)",
         body = WyrdProblem),
        (status = 409, description = "The upload is already terminal \
          (WYRD_STORAGE_409_UPLOAD_NOT_PENDING)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or \
          the storage backend is transiently unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE, WYRD_STORAGE_503_PRESIGN_EXPIRED)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "storage.upload.part_url"))]
async fn part_url(
    State(state): State<AppState>,
    caller: Caller,
    Path((_, id)): Path<(TenantKey, String)>,
    Query(query): Query<PartUrlQuery>,
) -> Result<Json<PartUrlResponse>, WyrdErrorResponse> {
    let upload_id = parse_upload_id(&id)?;
    authorize_upload(&state, &caller, "storage.upload.part_url", &upload_id).await?;
    state
        .admit(
            caller.data_tenant_id,
            &[wyrd_spec::tenant_policy::BudgetedResource::ObjectStorage],
        )
        .await?;
    let storage_caller = storage_caller(&state, &caller);
    service::upload_part_url(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller,
        upload_id,
        query.part_number,
    )
    .await
    .map(Json)
    .map_err(WyrdErrorResponse::from)
}

/// Complete an initialized upload after the client has transferred its bytes.
///
/// The optional `Idempotency-Key` is forwarded to the storage service so a
/// retried client completion keeps the same request context. The service
/// verifies the backend object and commits the upload's completion; the
/// handler then records the completed object in `bifrost.storage.objects`
/// and responds only once that row is acknowledged. An unacknowledged
/// record leaves the completion committed with its outcome unknown, and a
/// retried completion records the same object again.
///
/// # Errors
/// Returns the idempotency, upload-id, and authorization refusals, the
/// storage service's completion errors, an internal error when the stored
/// path or size cannot be recorded, and
/// `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the inventory does not
/// acknowledge the completed object in time.
#[utoipa::path(
    post,
    path = "/cards/upload/{id}/complete",
    params(
        ("id" = String, Path, description = "Upload to finish"),
        ("Idempotency-Key" = Option<String>, Header, description = "Correlates a retried \
          completion with the original request")
    ),
    request_body = UploadCompleteRequest,
    responses(
        (status = 200, description = "The stored artifact's recorded metadata, also for an \
          upload already completed", body = wyrd_spec::storage::UploadCompleteResponse),
        (status = 400, description = "The idempotency key or upload identifier is malformed, or \
          the stored bytes disagree with what was declared (WYRD_SPEC_400_VALIDATION, \
          WYRD_STORAGE_400_INVALID_UPLOAD_ID, WYRD_STORAGE_400_SHA256_MISMATCH, \
          WYRD_STORAGE_400_SIZE_MISMATCH)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card write for a Card upload or any \
          `verifier:run` grant for a verification File upload, or the object belongs to another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such upload, or its object never reached the backend \
          (WYRD_STORAGE_404_UPLOAD_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 409, description = "The upload was aborted or failed, the backend did not \
          advertise encryption, or the artifact row conflicts \
          (WYRD_STORAGE_409_UPLOAD_NOT_PENDING, WYRD_STORAGE_409_ENCRYPTION_MISSING, \
          WYRD_SPEC_409_CONFLICT)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, the \
          storage backend is transiently unavailable, or the object inventory did not \
          acknowledge the completion in time; retry the completion \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, WYRD_STORAGE_503_BACKEND_UNAVAILABLE, \
          WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(
    skip(state, caller, headers, body),
    fields(operation = "storage.upload.complete")
)]
async fn complete(
    State(state): State<AppState>,
    caller: Caller,
    Path((_, id)): Path<(TenantKey, String)>,
    headers: HeaderMap,
    Json(body): Json<UploadCompleteRequest>,
) -> Result<Json<wyrd_spec::storage::UploadCompleteResponse>, WyrdErrorResponse> {
    let idempotency_key = extract_idempotency_key(&headers)?;
    let upload_id = parse_upload_id(&id)?;
    let (owner, _) =
        authorize_upload(&state, &caller, "storage.upload.complete", &upload_id).await?;
    let attribution = match owner {
        // A deleted Card's upload fails completion on its absent object, so
        // the caller's attribution is never recorded for a Card file.
        UploadOwner::Card(card_uid) => {
            card_upload_creator(&state, caller.data_tenant_id, &card_uid)
                .await?
                .unwrap_or_else(|| caller.attribution())
        }
        UploadOwner::File => caller.attribution(),
    };
    let (response, acks) = service::upload_complete(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller(&state, &caller),
        upload_id,
        idempotency_key,
        body,
        attribution,
    )
    .await?;
    acks.wait(state.settings.limits.timeout / 2).await?;
    Ok(Json(response))
}

/// The principals that started Card `card_uid`'s uploads: the Card's
/// creation attribution, since its declaration opens them and a replay
/// re-mints the same uploads.
///
/// A Card upload's intake row is recorded under it whichever path completes
/// the upload, this route or Card activation, so both writes are the same
/// row and Scribe absorbs the second as a replay. Accountability for the
/// completing caller stays in the audit log. `None` when the Card no longer
/// exists.
///
/// # Errors
/// Returns the registry unavailable or invalid-spec error of the Card read.
pub(crate) async fn card_upload_creator(
    state: &AppState,
    tenant: wyrd_spec::DataTenantId,
    card_uid: &CardUid,
) -> Result<Option<wyrd_spec::auth::Attribution>, WyrdError> {
    let unavailable = || WyrdError::registry_unavailable("card registry unavailable");
    let mut conn = state.registry_tenant_conn(tenant).await?;
    let row = wyrd_sql::queries::cards::fetch_card_row(&mut conn, card_uid)
        .await
        .map_err(|_| unavailable())?;
    conn.commit().await.map_err(|_| unavailable())?;
    row.map(|row| {
        wyrd_sql::row_types::cards::ParsedCardRow::try_from(row)
            .map(|card| card.attribution)
            .map_err(|error| {
                WyrdError::registry_invalid_card_spec(format!(
                    "stored card failed to parse: {error}"
                ))
            })
    })
    .transpose()
}

/// Delete one standalone verification File and its stored object.
///
/// Requires a grant naming `storage:delete`; the built-in `admin` wildcard
/// and `verifier:run` never authorize it. The upload id resolves only under
/// the caller's tenant, so another tenant's File reads as absent, and a Card
/// file is refused because it is deleted with its Card. A retry after a
/// partial failure finishes the deletion; once it is complete the File is
/// gone and the same request answers 404.
///
/// # Errors
/// Returns the upload-id parse refusal, the permission denial,
/// `WYRD_STORAGE_404_UPLOAD_NOT_FOUND`, `WYRD_STORAGE_409_UPLOAD_CARD_OWNED`,
/// and the storage service's backend and inventory-capacity errors.
#[utoipa::path(
    delete,
    path = "/storage/files/{upload_id}",
    params(("upload_id" = String, Path, description = "The completed File upload to delete")),
    responses(
        (status = 204, description = "The File's object and metadata are deleted"),
        (status = 400, description = "The upload identifier is malformed \
          (WYRD_STORAGE_400_INVALID_UPLOAD_ID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal holds no grant naming `storage:delete`; \
          wildcards and `verifier:run` never suffice (WYRD_PERMISSION_403_DENIED_RBAC)",
          body = WyrdProblem),
        (status = 404, description = "No completed File with this id exists in the caller's \
          tenant, including one already deleted (WYRD_STORAGE_404_UPLOAD_NOT_FOUND)",
          body = WyrdProblem),
        (status = 409, description = "The upload belongs to a Card; delete the Card instead \
          (WYRD_STORAGE_409_UPLOAD_CARD_OWNED)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or the \
          storage backend or object inventory is transiently unavailable; retry the deletion \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, WYRD_STORAGE_503_BACKEND_UNAVAILABLE)",
          body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(skip(state, caller), fields(operation = "storage.file.delete"))]
async fn delete_file(
    State(state): State<AppState>,
    caller: Caller,
    Path((_, upload_id)): Path<(TenantKey, String)>,
) -> Result<StatusCode, WyrdErrorResponse> {
    let upload_id = parse_upload_id(&upload_id)?;
    crate::audit::authorize(
        &state,
        &caller,
        &Permission::storage_delete(),
        "storage.file.delete",
        &format!("upload:{upload_id}"),
    )?;
    let tenant = caller.data_tenant_id;
    service::delete_file(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller(&state, &caller),
        &upload_id,
        async || {
            ObjectInventory::new(&state)
                .produced_file(tenant, &upload_id)
                .await
        },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Abort an upload and release its pending storage state.
///
/// Aborts are safe to retry: the server treats an already completed or
/// already aborted upload as a no-op, while the idempotency key remains
/// available to the service for request correlation.
///
/// # Errors
/// Returns the idempotency, upload-id, and owner-selected authorization
/// refusals, `WYRD_STORAGE_404_UPLOAD_NOT_FOUND` for an unknown or foreign
/// upload, and the storage service's abort errors.
#[utoipa::path(
    post,
    path = "/cards/upload/{id}/abort",
    params(
        ("id" = String, Path, description = "Upload to release"),
        ("Idempotency-Key" = Option<String>, Header, description = "Correlates a retried abort \
          with the original request")
    ),
    responses(
        (status = 200, description = "The upload is released; a repeat is a no-op",
         body = AbortResponse),
        (status = 400, description = "The idempotency key or upload identifier is malformed \
          (WYRD_SPEC_400_VALIDATION, WYRD_STORAGE_400_INVALID_UPLOAD_ID)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card write for a Card upload or any \
          `verifier:run` grant for a verification File upload, or the object belongs to another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such upload (WYRD_STORAGE_404_UPLOAD_NOT_FOUND)",
         body = WyrdProblem),
        (status = 409, description = "The upload is already terminal \
          (WYRD_STORAGE_409_UPLOAD_NOT_PENDING)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or \
          the storage backend is transiently unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(
    skip(state, caller, headers),
    fields(operation = "storage.upload.abort")
)]
async fn abort(
    State(state): State<AppState>,
    caller: Caller,
    Path((_, id)): Path<(TenantKey, String)>,
    headers: HeaderMap,
) -> Result<Json<AbortResponse>, WyrdErrorResponse> {
    let idempotency_key = extract_idempotency_key(&headers)?;
    let upload_id = parse_upload_id(&id)?;
    authorize_upload(&state, &caller, "storage.upload.abort", &upload_id).await?;
    let storage_caller = storage_caller(&state, &caller);
    service::upload_abort(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller,
        upload_id,
        idempotency_key,
    )
    .await
    .map(Json)
    .map_err(WyrdErrorResponse::from)
}

/// Store bytes for the local development backend.
///
/// The URL is the `put_url` a local upload plan hands out; the upload
/// identifier is the capability, never a storage path. Bytes are checked
/// against the declared size and digest before the local write.
///
/// # Errors
/// Returns a stable storage error when the identifier is undecodable,
/// malformed, or unknown, the upload is terminal, the body exceeds or disagrees with the declaration,
/// the caller lacks the upload owner's permission, or the backend fails.
#[utoipa::path(
    put,
    path = "/cards/upload/local/{id}",
    params(("id" = UploadId, Path, description = "Upload the bytes belong to, as minted by \
      upload initialization")),
    request_body(content = [u8], content_type = "application/octet-stream",
      description = "The artifact bytes, exactly as declared at initialization"),
    responses(
        (status = 200, description = "The bytes were stored", body = LocalBlobUploadResponse),
        (status = 400, description = "The upload identifier is not one this server minted, its \
          stored path is invalid, or the bytes disagree with what was declared \
          (WYRD_STORAGE_400_INVALID_UPLOAD_ID, WYRD_STORAGE_400_TENANT_PATH_MISMATCH, \
          WYRD_STORAGE_400_SIZE_MISMATCH, WYRD_STORAGE_400_SHA256_MISMATCH)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card write for a Card upload or any \
          `verifier:run` grant for a verification File upload, or the object belongs to another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such upload (WYRD_STORAGE_404_UPLOAD_NOT_FOUND)",
         body = WyrdProblem),
        (status = 409, description = "The upload is already terminal \
          (WYRD_STORAGE_409_UPLOAD_NOT_PENDING)", body = WyrdProblem),
        (status = 413, description = "The body exceeds the declared size \
          (WYRD_SPEC_413_PAYLOAD_TOO_LARGE)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or \
          the storage backend is transiently unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(
    skip(state, caller, body),
    fields(operation = "storage.upload.local_blob")
)]
async fn local_blob(
    State(state): State<AppState>,
    caller: Caller,
    id: Result<Path<(TenantKey, String)>, PathRejection>,
    body: Body,
) -> Result<Json<LocalBlobUploadResponse>, WyrdErrorResponse> {
    let Path((_, id)) = id.map_err(|rejection| {
        WyrdErrorResponse::from(WyrdError::from(WyrdStorageError::InvalidUploadId {
            reason: rejection.body_text(),
        }))
    })?;
    let upload_id = parse_upload_id(&id)?;
    let (_, size_bytes) =
        authorize_upload(&state, &caller, "storage.upload.local_blob", &upload_id).await?;
    let too_large = || WyrdError::PayloadTooLarge {
        message: format!("the body exceeds the declared {size_bytes} bytes"),
        details: serde_json::json!({ "max_bytes": size_bytes }),
    };
    let limit = usize::try_from(size_bytes).map_err(|_| too_large())?;
    let body = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| too_large())?;
    let storage_caller = storage_caller(&state, &caller);
    service::upload_local_blob(
        &state.storage,
        state.postgres.wyrd(),
        &storage_caller,
        upload_id,
        &body,
    )
    .await
    .map_err(WyrdErrorResponse::from)?;
    Ok(Json(LocalBlobUploadResponse { uploaded: true }))
}

/// Create a signed or local download plan for a stored artifact.
///
/// The artifact must be a completed file the object inventory records for
/// the Card, after card-read authorization.
///
/// # Errors
/// Returns the authorization refusal, the Card and inventory lookup errors,
/// and the storage service's planning errors.
#[utoipa::path(
    post,
    path = "/cards/download/init",
    request_body = DownloadInitRequest,
    responses(
        (status = 200, description = "Download plan",
         body = wyrd_spec::storage::DownloadInitResponse),
        (status = 400, description = "The stored URI or its tenant prefix is unreadable \
          (WYRD_STORAGE_400_INVALID_URI, WYRD_STORAGE_400_TENANT_PREFIX_INVALID)",
         body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card read, or the object belongs to \
          another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such card artifact, or its object is gone from the \
          backend (WYRD_SPEC_404_NOT_FOUND, WYRD_REGISTRY_404_CARD_NOT_FOUND, \
          WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or the \
          storage backend is transiently unavailable; retry the download \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, WYRD_STORAGE_503_BACKEND_UNAVAILABLE, \
          WYRD_STORAGE_503_PRESIGN_EXPIRED)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(skip(state, caller, body), fields(operation = "storage.download.init"))]
async fn download_init(
    State(state): State<AppState>,
    caller: Caller,
    Json(body): Json<DownloadInitRequest>,
) -> Result<Json<wyrd_spec::storage::DownloadInitResponse>, WyrdErrorResponse> {
    let objects = authorize_card_objects(
        &state,
        &caller,
        "storage.download.init",
        &format!("card:{}", body.card_uid),
    )?;
    let stored = card_file(
        &state,
        &caller,
        &body.card_uid,
        &body.relative_path,
        objects.as_deref(),
    )
    .await?;
    service::download_init(
        &state.storage,
        &minting_storage_caller(&state, &caller).await?,
        body,
        stored,
    )
    .await
    .map(Json)
    .map_err(WyrdErrorResponse::from)
}

/// Read a bounded browser preview of one completed Artifact file.
///
/// The file must be one the object inventory records for the Card, after
/// card-read authorization; its bytes are read only when within the preview
/// limit, and an unreadable format or selection answers its limitation.
///
/// # Errors
/// Returns the authorization refusal, the Card and inventory lookup errors,
/// and the errors of [`inspection::preview`].
#[utoipa::path(
    post,
    path = "/cards/preview",
    request_body = CardFilePreviewRequest,
    responses(
        (status = 200, description = "The preview, or why it read nothing",
         body = CardFilePreview),
        (status = 400, description = "The request is outside the operation's closed shape \
          (WYRD_SPEC_400_VALIDATION)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card read \
          (WYRD_PERMISSION_403_DENIED_RBAC)", body = WyrdProblem),
        (status = 404, description = "No such Card or completed file \
          (WYRD_REGISTRY_404_CARD_NOT_FOUND, WYRD_STORAGE_404_OBJECT_NOT_FOUND)",
         body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "Process memory, the storage backend, or the object \
          inventory is transiently unavailable; retry the preview \
          (WYRD_SERVER_503_SERVICE_UNAVAILABLE, WYRD_STORAGE_503_BACKEND_UNAVAILABLE, \
          WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
#[tracing::instrument(skip(state, caller, body), fields(operation = "storage.preview"))]
async fn preview(
    State(state): State<AppState>,
    caller: Caller,
    body: Result<Json<CardFilePreviewRequest>, JsonRejection>,
) -> Result<Json<CardFilePreview>, WyrdErrorResponse> {
    let Json(body) = body.map_err(|rejection| body_rejection(&rejection))?;
    let objects = authorize_card_objects(
        &state,
        &caller,
        "storage.preview",
        &format!("card:{}", body.card_uid),
    )?;
    let stored = card_file(
        &state,
        &caller,
        &body.card_uid,
        &body.relative_path,
        objects.as_deref(),
    )
    .await?;
    let object = wyrd_storage::tenant_path::validate(
        &wyrd_storage::tenant_path::build(
            caller.data_tenant_id,
            body.card_uid.as_str(),
            stored.relative_path.as_str(),
        ),
        caller.data_tenant_id,
    )
    .map_err(|_| WyrdError::internal("the stored file path is not a valid tenant path"))?;
    Ok(Json(
        inspection::preview(&state, &object, &stored, body.selection).await?,
    ))
}

/// Query naming one stored object on the local development backend.
///
/// A stored object path carries slashes, so it travels as one query value
/// rather than a path tail: that is the one request position both the router
/// and the `OpenAPI` document represent exactly.
#[derive(Debug, Deserialize)]
struct LocalDownloadQuery {
    /// Full tenant-prefixed storage path, as issued in a local download plan.
    path: String,
}

/// Stream bytes from the local development backend.
///
/// The URL is the `get_url` a local download plan hands out. The path is
/// re-validated against the caller's tenant before anything is opened.
///
/// A missing or undecodable `path` query is refused through the canonical
/// problem response before anything is authorized or opened.
///
/// # Errors
/// Returns [`WyrdError::MissingRequiredField`] when the `path` query is missing
/// or undecodable, and a stable storage error when the path is invalid or
/// foreign, the object is missing, the caller lacks card read, or the backend
/// fails.
#[utoipa::path(
    get,
    path = "/cards/download/local",
    params(("path" = String, Query, description = "Full tenant-prefixed storage path, as \
      issued in a local download plan")),
    responses(
        (status = 200, description = "The stored bytes", body = [u8],
         content_type = "application/octet-stream"),
        (status = 400, description = "The `path` query is missing or undecodable, or the \
          stored path is not a valid tenant path (WYRD_VALIDATION_400_MISSING_REQUIRED_FIELD, \
          WYRD_STORAGE_400_TENANT_PATH_MISMATCH)", body = WyrdProblem),
        (status = 401, description = "The request carried no usable access token \
          (WYRD_AUTH_401_UNAUTHENTICATED, WYRD_AUTH_401_INVALID_TOKEN, \
          WYRD_AUTH_401_TOKEN_EXPIRED)", body = WyrdProblem),
        (status = 403, description = "The principal lacks card read, or the object belongs to \
          another tenant (WYRD_PERMISSION_403_DENIED_RBAC, WYRD_STORAGE_403_UPLOAD_FOREIGN_TENANT)", body = WyrdProblem),
        (status = 404, description = "No such stored object \
          (WYRD_STORAGE_404_OBJECT_NOT_FOUND)", body = WyrdProblem),
        (status = 500, description = "The storage backend or the platform store failed \
          (WYRD_STORAGE_500_BACKEND, WYRD_SPEC_500_INTERNAL)", body = WyrdProblem),
        (status = 503, description = "No verifier is configured for the access token, or \
          the storage backend is transiently unavailable \
          (WYRD_AUTH_503_VERIFY_UNAVAILABLE, \
          WYRD_STORAGE_503_BACKEND_UNAVAILABLE)", body = WyrdProblem)
    ),
    tag = "Storage"
)]
async fn download_local_blob(
    State(state): State<AppState>,
    caller: Caller,
    query: Result<Query<LocalDownloadQuery>, QueryRejection>,
) -> Result<Response, WyrdErrorResponse> {
    let Query(LocalDownloadQuery { path }) = query.map_err(|rejection| {
        WyrdErrorResponse::from(WyrdError::MissingRequiredField {
            message: format!(
                "the `path` query is missing or undecodable: {}",
                rejection.body_text()
            ),
            details: serde_json::json!({ "field": "path" }),
        })
    })?;
    let objects = authorize_card_objects(
        &state,
        &caller,
        "storage.download.local_blob",
        &format!("object:{path}"),
    )?;
    if objects.is_some() {
        // A scoped reader reaches only a completed file of a visible Card;
        // any other object answers as not found.
        let hidden = || {
            WyrdErrorResponse::from(WyrdError::from(WyrdStorageError::ObjectNotFound {
                storage_path: path.clone(),
            }))
        };
        let (card_uid, relative_path) = path
            .strip_prefix(&format!("{}/cards/", caller.data_tenant_id))
            .and_then(|rest| rest.split_once('/'))
            .ok_or_else(hidden)?;
        let card_uid = CardUid::new(card_uid).map_err(|_| hidden())?;
        card_file(
            &state,
            &caller,
            &card_uid,
            relative_path,
            objects.as_deref(),
        )
        .await?;
    }
    let (stream, len) = service::download_local_blob(&state.storage, caller.data_tenant_id, path)
        .await
        .map_err(WyrdErrorResponse::from)?;

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_LENGTH, &len.to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_DISPOSITION, "attachment"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

/// Parse the route upload identifier and map malformed values to the HTTP error.
fn parse_upload_id(value: &str) -> Result<UploadId, WyrdErrorResponse> {
    UploadId::from_str(value)
        .map_err(|error| service::invalid_upload_id(&error))
        .map_err(WyrdErrorResponse::from)
}

/// Parse the optional storage idempotency header.
///
/// Storage initialization permits the header to be omitted, while a supplied
/// value must be valid UTF-8 and satisfy the shared `IdempotencyKey` contract.
pub(crate) fn extract_idempotency_key(
    headers: &HeaderMap,
) -> Result<Option<IdempotencyKey>, WyrdErrorResponse> {
    headers
        .get(IDEMPOTENCY_KEY_HEADER)
        .map(|value| {
            value
                .to_str()
                .map_err(|_| WyrdError::Validation {
                    message: "idempotency key header is not valid UTF-8".to_owned(),
                    details: serde_json::json!({ "header": IDEMPOTENCY_KEY_HEADER }),
                })
                .and_then(|value| {
                    IdempotencyKey::new(value).map_err(|error| WyrdError::Validation {
                        message: "idempotency key is invalid".to_owned(),
                        details: serde_json::json!({
                            "header": IDEMPOTENCY_KEY_HEADER,
                            "source": error.to_string(),
                        }),
                    })
                })
        })
        .transpose()
        .map_err(WyrdErrorResponse::from)
}

/// Authorize one follow-up operation on `upload_id` by its persisted owner.
///
/// The owner is read under the caller's tenant before any decision, so a
/// foreign or unknown upload is refused as not found. A Card upload needs
/// `cards:write` on its Card's family or exact version; a verification File upload needs any `verifier:run` grant,
/// the permission that admitted its planning. Either decision is staged on
/// the audit outbox without waiting for its commit.
///
/// # Errors
/// Returns the owner lookup's not-found or SQL error, and the public
/// permission error for the owner's missing permission.
async fn authorize_upload(
    state: &AppState,
    caller: &Caller,
    operation: &str,
    upload_id: &UploadId,
) -> Result<(UploadOwner, u64), WyrdErrorResponse> {
    let (owner, size_bytes) = service::upload_owner(
        state.postgres.wyrd(),
        &storage_caller(state, caller),
        upload_id,
    )
    .await?;
    let resource = format!("upload:{upload_id}");
    match &owner {
        UploadOwner::Card(card_uid) => {
            authorize_card_uid(
                state,
                caller,
                &Permission::card_write(),
                operation,
                card_uid,
            )
            .await?;
        }
        UploadOwner::File => {
            VerificationControl::new(state).authorize_evidence(caller, operation, &resource)?;
        }
    }
    Ok((owner, size_bytes))
}

/// Convert the authenticated caller into the storage service's tenant context.
///
/// Storage orchestration only needs the tenant its rows are isolated by and
/// whatever route key the authority cache already holds in memory; this
/// reads nothing. Operations that mint a local URL use
/// [`minting_storage_caller`] instead. The route has already evaluated and
/// audited the principal's permission, so no principal identity crosses into
/// the storage crate.
pub(crate) fn storage_caller(state: &AppState, caller: &Caller) -> StorageCaller {
    StorageCaller {
        data_tenant_id: caller.data_tenant_id,
        route: state.auth.authority.bound_route(caller.data_tenant_id),
    }
}

/// Convert the caller into a storage context that can mint a local URL.
///
/// Used by every operation that may issue an upload, download, or evidence
/// URL. On the local backend that URL lives under the caller's own
/// `/v1/tenants/{route}` mount, so the route key is resolved here: memory
/// once bound, otherwise one directory read shared with concurrent callers.
/// A scoped HTTP route has already bound it, so only a cold caller without a
/// tenant path, such as MCP, pays the read, and only when it mints. Cloud
/// backends mint provider URLs and read nothing.
///
/// # Errors
///
/// Returns the directory read's error when the local backend needs a route
/// key that is not yet in memory and the tenant directory cannot supply it.
pub(crate) async fn minting_storage_caller(
    state: &AppState,
    caller: &Caller,
) -> Result<StorageCaller, WyrdError> {
    let tenant = caller.data_tenant_id;
    let route = if state.storage.backend() == StorageBackendKind::Local {
        Some(
            state
                .auth
                .authority
                .route(state.postgres.wyrd(), tenant)
                .await?,
        )
    } else {
        state.auth.authority.bound_route(tenant)
    };
    Ok(StorageCaller {
        data_tenant_id: tenant,
        route,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_key_rejects_non_utf8_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_static("idempotency-key"),
            axum::http::HeaderValue::from_bytes(&[0xFF, 0xFE]).expect("raw bytes header"),
        );

        let err = extract_idempotency_key(&headers).expect_err("non-UTF-8 key must fail");

        assert_eq!(err.0.status(), 400);
    }

    #[test]
    fn idempotency_key_rejects_invalid_key_format() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_static("idempotency-key"),
            axum::http::HeaderValue::from_static("bad"),
        );

        let err = extract_idempotency_key(&headers).expect_err("invalid key must fail");

        assert_eq!(err.0.status(), 400);
    }
}
