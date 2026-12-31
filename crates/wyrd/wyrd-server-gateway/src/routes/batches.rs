//! `OpenAI`-compatible file and batch handlers.

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::GatewayContractError;
use wyrd_spec::gateway::openai::{
    GatewayBatch, GatewayBatchCreateRequest, GatewayBatchList, GatewayBatchListQuery, GatewayFile,
    GatewayFileDeleted, GatewayFileUploadForm, OpenAiErrorEnvelope,
};

use super::body::{JsonBody, openai_error, relay, typed_body};
use crate::batches::{BatchAnswer, GatewayBatches};
use crate::ingress::{CARD_UID_HEADER_DOC, RUN_HEADER_DOC, requested_context};
use crate::invocation::invalid_request;
use crate::state::GatewayState;
use wyrd_server_http::WyrdErrorResponse;

#[utoipa::path(
    post,
    path = "/v1/files",
    description = "See [`GatewayBatches::upload`] for errors; failures render as the `OpenAI`\nerror envelope.",
    params(
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    request_body(content = GatewayFileUploadForm, content_type = "multipart/form-data", description = "OpenAI-compatible file upload form: `purpose` `batch` and exactly one batch JSONL `file` whose request lines all target one endpoint and one exact `<provider>/<model>` projection"),
    responses(
        (status = 200, description = "OpenAI file object with a Wyrd file id", body = GatewayFile),
        (status = 400, description = "Malformed form or batch input file, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Batches for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 413, description = "Form exceeds the request body limit (WYRD_SPEC_413_PAYLOAD_TOO_LARGE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/files`: uploads one batch input file to a deployment serving its
/// model.
///
/// See [`GatewayBatches::upload`] for errors; failures render as the `OpenAI`
/// error envelope.
///
/// # Cancellation
/// Dropping this future cancels the governed call, which still settles as
/// [`crate::invocation::GatewayInvocation::invoke`] describes. A file the provider already
/// accepted may then be left there with no stored row.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// governed call's deadline and tracked task need.
#[tracing::instrument(skip_all, fields(operation = "gateway.files.upload"))]
pub async fn upload_file(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    request: Result<Bytes, BytesRejection>,
) -> Response {
    let answer = match (caller, requested_context(&headers), request) {
        (Err(WyrdErrorResponse(error)), _, _) | (Ok(_), Err(error), _) => Err(error),
        (Ok(_), Ok(_), Err(_)) => Err(invalid_request(GatewayContractError::new(
            "body",
            "could not be read",
        ))),
        (Ok(caller), Ok(context), Ok(bytes)) => {
            let content_type = headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok());
            // Boxed for the same reason as `openai_call`'s invocation.
            Box::pin(GatewayBatches::new(&state, context).upload(&caller, content_type, bytes))
                .await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    get,
    path = "/v1/files/{file_id}",
    params(("file_id" = String, Path, description = "Wyrd id of an uploaded batch input file")),
    responses(
        (status = 200, description = "OpenAI file object", body = GatewayFile),
        (status = 404, description = "Unknown file, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/files/{file_id}`: reads an uploaded file's stored metadata.
///
/// See [`GatewayBatches::file`] for errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.files.read"))]
pub async fn get_file(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    Path(file_id): Path<String>,
) -> Response {
    let answer = match caller {
        Ok(caller) => {
            GatewayBatches::new(&state, None)
                .file(&caller, &file_id)
                .await
        }
        Err(WyrdErrorResponse(error)) => Err(error),
    };
    batch_response(answer)
}

#[utoipa::path(
    get,
    path = "/v1/files/{file_id}/content",
    description = "See [`GatewayBatches::file_content`] for errors.",
    params(
        ("file_id" = String, Path, description = "Wyrd id of an uploaded file, or of a batch output or error file"),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    responses(
        (status = 200, description = "File bytes in the provider's content type", content(
            (String = "application/octet-stream")
        )),
        (status = 404, description = "Unknown file, or a batch file not yet observed, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the content exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/files/{file_id}/content`: relays a file's bounded content from
/// the deployment holding it.
///
/// See [`GatewayBatches::file_content`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the governed call, which still settles as
/// [`crate::invocation::GatewayInvocation::invoke`] describes. Nothing is stored either way.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// governed call's deadline and tracked task need.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn file_content(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    Path(file_id): Path<String>,
) -> Response {
    let answer = match (caller, requested_context(&headers)) {
        (Err(WyrdErrorResponse(error)), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(caller), Ok(context)) => {
            GatewayBatches::new(&state, context)
                .file_content(&caller, &file_id)
                .await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    delete,
    path = "/v1/files/{file_id}",
    description = "See [`GatewayBatches::delete_file`] for errors.",
    params(
        ("file_id" = String, Path, description = "Wyrd id of an uploaded batch input file"),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    responses(
        (status = 200, description = "OpenAI file deletion object", body = GatewayFileDeleted),
        (status = 404, description = "Unknown file, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `DELETE /v1/files/{file_id}`: deletes an uploaded file from its
/// deployment and the tenant.
///
/// See [`GatewayBatches::delete_file`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the governed call, which still settles as
/// [`crate::invocation::GatewayInvocation::invoke`] describes. The stored row may then
/// outlive a file the provider already deleted.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// governed call's deadline and tracked task need.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn delete_file(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    Path(file_id): Path<String>,
) -> Response {
    let answer = match (caller, requested_context(&headers)) {
        (Err(WyrdErrorResponse(error)), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(caller), Ok(context)) => {
            GatewayBatches::new(&state, context)
                .delete_file(&caller, &file_id)
                .await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    post,
    path = "/v1/batches",
    description = "See [`GatewayBatches::create`] for errors.",
    params(
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    request_body(content = GatewayBatchCreateRequest, description = "OpenAI-compatible batch creation: a Wyrd `input_file_id`, the file's `endpoint`, `completion_window`, and optional `metadata`; an identical request converges on one batch"),
    responses(
        (status = 200, description = "OpenAI batch object with Wyrd batch and file ids", body = GatewayBatch),
        (status = 400, description = "Invalid request or an endpoint other than the file's, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "Unknown input file, or its deployment no longer serves Batches, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 409, description = "An identical creation is still pending, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/batches`: creates a batch at most once per canonical request.
///
/// See [`GatewayBatches::create`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the creation, and the tracked work still
/// settles its claim, as [`GatewayBatches::create`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// tracked creation work and the governed call's deadline need.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn create_batch(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    let answer = match (
        caller,
        requested_context(&headers),
        typed_body::<GatewayBatchCreateRequest>(request),
    ) {
        (Err(WyrdErrorResponse(error)), _, _)
        | (Ok(_), Err(error), _)
        | (Ok(_), Ok(_), Err(error)) => Err(error),
        (Ok(caller), Ok(context), Ok(body)) => {
            // Boxed for the same reason as `openai_call`'s invocation.
            Box::pin(GatewayBatches::new(&state, context).create(&caller, body.into_tree())).await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    get,
    path = "/v1/batches",
    params(GatewayBatchListQuery),
    responses(
        (status = 200, description = "OpenAI batch list, newest first, of batches whose model the caller may invoke, with their last observed status", body = GatewayBatchList),
        (status = 400, description = "Invalid cursor or limit, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/batches`: lists the tenant's visible batches.
///
/// See [`GatewayBatches::list`] for errors.
#[tracing::instrument(skip_all, fields(operation = "gateway.batches.list"))]
pub async fn list_batches(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    query: Result<Query<GatewayBatchListQuery>, QueryRejection>,
) -> Response {
    let answer = match (caller, query) {
        (Err(WyrdErrorResponse(error)), _) => Err(error),
        (Ok(_), Err(_)) => Err(invalid_request(GatewayContractError::new(
            "query",
            "must carry an optional after id and a numeric limit",
        ))),
        (Ok(caller), Ok(Query(query))) => {
            GatewayBatches::new(&state, None)
                .list(&caller, query.after.as_deref(), query.limit)
                .await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    get,
    path = "/v1/batches/{batch_id}",
    description = "See [`GatewayBatches::retrieve`] for errors.",
    params(
        ("batch_id" = String, Path, description = "Wyrd batch id"),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    responses(
        (status = 200, description = "OpenAI batch object refreshed from the provider", body = GatewayBatch),
        (status = 404, description = "Unknown batch, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `GET /v1/batches/{batch_id}`: reads a batch from its deployment.
///
/// See [`GatewayBatches::retrieve`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the governed call, which still settles as
/// [`crate::invocation::GatewayInvocation::invoke`] describes. The stored status may stay
/// as last observed until a later read refreshes it.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// governed call's deadline and tracked task need.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn get_batch(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    Path(batch_id): Path<String>,
) -> Response {
    let answer = match (caller, requested_context(&headers)) {
        (Err(WyrdErrorResponse(error)), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(caller), Ok(context)) => {
            GatewayBatches::new(&state, context)
                .retrieve(&caller, &batch_id)
                .await
        }
    };
    batch_response(answer)
}

#[utoipa::path(
    post,
    path = "/v1/batches/{batch_id}/cancel",
    description = "See [`GatewayBatches::cancel`] for errors.",
    params(
        ("batch_id" = String, Path, description = "Wyrd batch id"),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC)
    ),
    responses(
        (status = 200, description = "OpenAI batch object after cancellation was requested", body = GatewayBatch),
        (status = 404, description = "Unknown batch, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, or storage is unavailable, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/batches/{batch_id}/cancel`: cancels a batch on its deployment.
///
/// See [`GatewayBatches::cancel`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the governed call, which still settles as
/// [`crate::invocation::GatewayInvocation::invoke`] describes. The provider may already
/// have cancelled the batch, which a later read then stores.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which the
/// governed call's deadline and tracked task need.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn cancel_batch(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    headers: HeaderMap,
    Path(batch_id): Path<String>,
) -> Response {
    let answer = match (caller, requested_context(&headers)) {
        (Err(WyrdErrorResponse(error)), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(caller), Ok(context)) => {
            GatewayBatches::new(&state, context)
                .cancel(&caller, &batch_id)
                .await
        }
    };
    batch_response(answer)
}

/// Renders a Batches answer, or its failure as the `OpenAI` error envelope.
fn batch_response(answer: Result<BatchAnswer, WyrdError>) -> Response {
    match answer {
        Ok(answer) => relay(answer.status, answer.body, None),
        Err(error) => openai_error(&error),
    }
}
