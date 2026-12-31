//! `OpenAI`-compatible image and audio handlers.

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use wyrd_gateway::{MediaRequest, OpenAiMediaRoute, RequestJson};
use wyrd_spec::error::{WyrdError, WyrdProblem};
use wyrd_spec::gateway::openai::{
    GatewayImageEditForm, GatewayImageGenerationRequest, GatewayImageVariationForm, GatewayImages,
    GatewaySpeechRequest, GatewayTranscription, GatewayTranscriptionForm, GatewayTranslationForm,
    OpenAiErrorEnvelope,
};
use wyrd_spec::gateway::{GatewayContractError, GatewayOperation};

use super::body::{JsonBody, typed_body};
use super::inference::openai_call;
use crate::invocation::invalid_request;
use crate::multipart::{FileSink, FormReader};
use crate::state::GatewayState;
use crate::telemetry::IngressClock;
use wyrd_server_http::WyrdErrorResponse;

#[utoipa::path(
    post,
    path = "/v1/images/generations",
    description = "Media calls never retry after dispatch. See [`openai_call`] for errors and\nbuffering.",
    request_body(content = GatewayImageGenerationRequest, description = "OpenAI-compatible image generation request whose `model` is an exact `<provider>/<model>` projection; `stream` is not accepted"),
    responses(
        (status = 200, description = "Generated images as the provider's JSON, with base64 data or URLs", body = GatewayImages),
        (status = 400, description = "Invalid gateway request, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Images for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/images/generations`: one governed image generation, served only
/// by `OpenAI`-protocol deployments that declare Images.
///
/// Media calls never retry after dispatch. See [`openai_call`] for errors and
/// buffering.
///
/// # Cancellation
/// Dropping this future cancels the call as [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`openai_call`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn image_generations(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    json_media(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        request,
        OpenAiMediaRoute::ImageGenerations,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/images/edits",
    description = "See [`openai_call`] for errors and buffering.",
    request_body(content = GatewayImageEditForm, content_type = "multipart/form-data", description = "OpenAI-compatible image edit form: a `model` field with an exact `<provider>/<model>` projection, one to sixteen `image` or `image[]` files, and an optional `mask` file"),
    responses(
        (status = 200, description = "Edited images as the provider's JSON", body = GatewayImages),
        (status = 400, description = "Malformed form, missing or unexpected files, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Images for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 413, description = "Form exceeds the request body limit (WYRD_SPEC_413_PAYLOAD_TOO_LARGE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/images/edits`: one governed image edit from a bounded form.
///
/// See [`openai_call`] for errors and buffering.
///
/// # Cancellation
/// Dropping this future cancels the call as [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`openai_call`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn image_edits(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    request: Result<Bytes, BytesRejection>,
) -> Response {
    let request = form_body(
        OpenAiMediaRoute::ImageEdits,
        &headers,
        request.map(Body::from),
        state.settings.limits.body_bytes,
        FileSink::Memory,
    )
    .await;
    openai_call(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        request,
        GatewayOperation::Images,
        None,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/images/variations",
    description = "See [`openai_call`] for errors and buffering.",
    request_body(content = GatewayImageVariationForm, content_type = "multipart/form-data", description = "OpenAI-compatible image variation form: a `model` field with an exact `<provider>/<model>` projection and exactly one `image` file"),
    responses(
        (status = 200, description = "Image variations as the provider's JSON", body = GatewayImages),
        (status = 400, description = "Malformed form, missing or unexpected files, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Images for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 413, description = "Form exceeds the request body limit (WYRD_SPEC_413_PAYLOAD_TOO_LARGE)", body = WyrdProblem, content_type = "application/problem+json"),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/images/variations`: one governed image variation from a bounded
/// form.
///
/// See [`openai_call`] for errors and buffering.
///
/// # Cancellation
/// Dropping this future cancels the call as [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`openai_call`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn image_variations(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    request: Result<Bytes, BytesRejection>,
) -> Response {
    let request = form_body(
        OpenAiMediaRoute::ImageVariations,
        &headers,
        request.map(Body::from),
        state.settings.limits.body_bytes,
        FileSink::Memory,
    )
    .await;
    openai_call(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        request,
        GatewayOperation::Images,
        None,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/audio/speech",
    description = "See [`openai_call`] for errors and buffering.",
    request_body(content = GatewaySpeechRequest, description = "OpenAI-compatible speech request whose `model` is an exact `<provider>/<model>` projection; `stream` is not accepted"),
    responses(
        (status = 200, description = "Audio bytes in the provider's content type, such as audio/mpeg", content(
            (String = "application/octet-stream")
        )),
        (status = 400, description = "Invalid gateway request, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Audio for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/audio/speech`: one governed speech generation whose bounded
/// audio returns with the provider's content type.
///
/// See [`openai_call`] for errors and buffering.
///
/// # Cancellation
/// Dropping this future cancels the call as [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`openai_call`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn audio_speech(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    json_media(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        request,
        OpenAiMediaRoute::AudioSpeech,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/audio/transcriptions",
    description = "See [`audio_form`] for streaming and [`openai_call`] for errors.",
    request_body(content = GatewayTranscriptionForm, content_type = "multipart/form-data", description = "OpenAI-compatible transcription form: a `model` field with an exact `<provider>/<model>` projection and exactly one `file`"),
    responses(
        (status = 200, description = "Transcript as JSON, or text in the provider's content type for text formats", content(
            (GatewayTranscription = "application/json"),
            (String = "text/plain")
        )),
        (status = 400, description = "Malformed form, missing or unexpected files, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Audio for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 413, description = "Form exceeds the Audio upload limit, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/audio/transcriptions`: one governed transcription of a streamed
/// upload bounded by `limits.audio_upload_bytes`.
///
/// See [`audio_form`] for streaming and [`openai_call`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the call as [`audio_form`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`audio_form`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn audio_transcriptions(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    audio_form(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        &headers,
        body,
        OpenAiMediaRoute::AudioTranscriptions,
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/audio/translations",
    description = "See [`audio_form`] for streaming and [`openai_call`] for errors.",
    request_body(content = GatewayTranslationForm, content_type = "multipart/form-data", description = "OpenAI-compatible translation form: a `model` field with an exact `<provider>/<model>` projection and exactly one `file`"),
    responses(
        (status = 200, description = "English translation as JSON, or text in the provider's content type for text formats", content(
            (GatewayTranscription = "application/json"),
            (String = "text/plain")
        )),
        (status = 400, description = "Malformed form, missing or unexpected files, or an operation no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves Audio for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 413, description = "Form exceeds the Audio upload limit, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed or the answer exceeded its bound, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/audio/translations`: one governed translation of a streamed
/// upload bounded by `limits.audio_upload_bytes`.
///
/// See [`audio_form`] for streaming and [`openai_call`] for errors.
///
/// # Cancellation
/// Dropping this future cancels the call as [`audio_form`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`audio_form`] does.
#[tracing::instrument(
    name = "gateway.invoke",
    skip_all,
    fields(operation = "gateway.invoke")
)]
pub async fn audio_translations(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    audio_form(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        &headers,
        body,
        OpenAiMediaRoute::AudioTranslations,
    )
    .await
}

/// Runs an Audio upload `route` whose form streams from `body`.
///
/// The router does not buffer these bodies. An authenticated caller's form is
/// read chunk by chunk under `limits.audio_upload_bytes`, its file spooled to
/// an anonymous temporary file that the provider request streams from; an
/// unauthenticated body is never read. Nothing dispatches until the whole
/// form has arrived, so an oversized or abandoned upload never reaches a
/// provider.
///
/// See [`openai_call`] for errors.
///
/// # Cancellation
/// Dropping this future while the form arrives drops the body and its spool
/// files, and nothing dispatches. After that it cancels the call as
/// [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, which
/// spooling the upload and [`openai_call`] need.
async fn audio_form(
    state: &GatewayState,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<IngressClock>,
    headers: &HeaderMap,
    body: Body,
    route: OpenAiMediaRoute,
) -> Response {
    let request = match &caller {
        Ok(_) => {
            form_body(
                route,
                headers,
                Ok(body),
                state.settings.limits.audio_upload_bytes,
                FileSink::Spool,
            )
            .await
        }
        // `openai_call` answers with the caller's error before the request.
        Err(_) => Err(invalid_request(GatewayContractError::new(
            "body",
            "was not read",
        ))),
    };
    openai_call(state, caller, clock, request, GatewayOperation::Audio, None).await
}

/// Runs a JSON media `route` of its operation family, whose body must decode
/// as the route's shared request contract.
///
/// See [`openai_call`] for errors and buffering.
///
/// # Cancellation
/// Dropping this future cancels the call as [`openai_call`] describes.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`openai_call`] does.
async fn json_media(
    state: &GatewayState,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<IngressClock>,
    request: Result<JsonBody, WyrdErrorResponse>,
    route: OpenAiMediaRoute,
) -> Response {
    let (operation, body) = match route {
        OpenAiMediaRoute::AudioSpeech => (
            GatewayOperation::Audio,
            typed_body::<GatewaySpeechRequest>(request),
        ),
        _ => (
            GatewayOperation::Images,
            typed_body::<GatewayImageGenerationRequest>(request),
        ),
    };
    let media = MediaRequest {
        route,
        files: Vec::new(),
    };
    openai_call(
        state,
        caller,
        clock,
        body.map(|body| (body, Some(media))),
        operation,
        None,
    )
    .await
}

/// Decodes a public `multipart/form-data` media body for `route`, reading at
/// most `limit` bytes and putting uploaded files in `sink`.
///
/// # Errors
/// Returns `GatewayInvalidRequest` naming `body` when the body cannot be read
/// or is not a well-formed form, or naming a text field that is not UTF-8,
/// and `PayloadTooLarge` when the body exceeds `limit`.
///
/// # Cancellation
/// Dropping this future drops the body and every spool file written so far.
///
/// # Panics
/// Panics outside a Tokio runtime when `sink` spools a file, which runs on
/// Tokio's blocking pool.
pub(super) async fn form_body(
    route: OpenAiMediaRoute,
    headers: &HeaderMap,
    request: Result<Body, BytesRejection>,
    limit: usize,
    sink: FileSink,
) -> Result<(RequestJson, Option<MediaRequest>), WyrdError> {
    let body = request
        .map_err(|_| invalid_request(GatewayContractError::new("body", "could not be read")))?;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let (body, files) = FormReader::new(body, limit)
        .decode(content_type, sink)
        .await?;
    Ok((RequestJson::from(body), Some(MediaRequest { route, files })))
}
