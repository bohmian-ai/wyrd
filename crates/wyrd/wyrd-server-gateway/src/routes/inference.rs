//! `OpenAI`-compatible text inference handlers and the governed call every
//! `OpenAI`-compatible inference and media route runs.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::Value;
use wyrd_gateway::{IngressDialect, MediaRequest, RequestJson};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::openai::{
    GatewayChatCompletion, GatewayChatCompletionsRequest, GatewayEmbeddings,
    GatewayEmbeddingsRequest, GatewayResponse, GatewayResponsesRequest, OpenAiErrorEnvelope,
};
use wyrd_spec::gateway::{GatewayContractError, GatewayOperation, ModelRef};

use super::body::{JsonBody, openai_error, relay, typed_body, usage_bound};
use crate::ingress::{
    CARD_UID_HEADER_DOC, FALLBACK_HEADER_DOC, PROMPT_PROVIDER_HEADER_DOC, RUN_HEADER_DOC,
    requested_context, requested_fallback, requested_prompt_provider,
};
use crate::invocation::{
    GatewayCallRequest, GatewayCallResponse, GatewayInvocation, invalid_request,
};
use crate::state::GatewayState;
use crate::telemetry::IngressClock;
use wyrd_server_auth::Caller;
use wyrd_server_http::WyrdErrorResponse;

/// Deadline of one public gateway call.
pub(crate) const PUBLIC_CALL_TIMEOUT: Duration = Duration::from_mins(5);

#[utoipa::path(
    post,
    path = "/v1/chat/completions",
    description = "Tenant and principal come only from the verified caller; the body names the\nmodel and reaches the provider unchanged or through faithful translation.\nSee [`openai_call`] for errors, buffering, and streaming.",
    params(
        ("wyrd-gateway-fallback" = Option<String>, Header, description = FALLBACK_HEADER_DOC),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC),
        ("wyrd-prompt-provider" = Option<String>, Header, description = PROMPT_PROVIDER_HEADER_DOC)
    ),
    request_body(content = GatewayChatCompletionsRequest, description = "OpenAI-compatible chat completion request whose `model` is an exact `<provider>/<model>` projection"),
    responses(
        (status = 200, description = "Chat completion response as JSON, or server-sent events when `stream` is true", content(
            (GatewayChatCompletion = "application/json"),
            (String = "text/event-stream")
        )),
        (status = 400, description = "Invalid gateway request, or a feature no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/chat/completions`: one governed chat completion.
///
/// Tenant and principal come only from the verified caller; the body names the
/// model and reaches the provider unchanged or through faithful translation.
/// See [`openai_call`] for errors, buffering, and streaming.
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
pub async fn chat_completions(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    openai_call(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        typed_body::<GatewayChatCompletionsRequest>(request).map(|body| (body, None)),
        GatewayOperation::ChatCompletions,
        Some(&headers),
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/responses",
    description = "See [`openai_call`] for errors, buffering, and streaming.",
    params(
        ("wyrd-gateway-fallback" = Option<String>, Header, description = FALLBACK_HEADER_DOC),
        ("wyrd-run-id" = Option<String>, Header, description = RUN_HEADER_DOC),
        ("wyrd-card-uid" = Option<String>, Header, description = CARD_UID_HEADER_DOC),
        ("wyrd-prompt-provider" = Option<String>, Header, description = PROMPT_PROVIDER_HEADER_DOC)
    ),
    request_body(content = GatewayResponsesRequest, description = "OpenAI-compatible Responses request whose `model` is an exact `<provider>/<model>` projection"),
    responses(
        (status = 200, description = "Response object as JSON, or server-sent events when `stream` is true", content(
            (GatewayResponse = "application/json"),
            (String = "text/event-stream")
        )),
        (status = 400, description = "Invalid gateway request, or a feature no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/responses`: one governed Responses call. A deployment that speaks
/// the `OpenAI` Responses protocol receives it unchanged. An Anthropic one
/// receives a stateless call (`store: false`, the whole conversation in
/// `input`) as Messages, for models verified on it.
///
/// A call that refers to state its provider holds, such as
/// `previous_response_id`, never leaves the requested deployment.
///
/// See [`openai_call`] for errors, buffering, and streaming.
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
pub async fn responses(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    headers: HeaderMap,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    openai_call(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        typed_body::<GatewayResponsesRequest>(request).map(|body| (body, None)),
        GatewayOperation::Responses,
        Some(&headers),
    )
    .await
}

#[utoipa::path(
    post,
    path = "/v1/embeddings",
    description = "See [`openai_call`] for errors and buffering.",
    request_body(content = GatewayEmbeddingsRequest, description = "OpenAI-compatible embeddings request whose `model` is an exact `<provider>/<model>` projection"),
    responses(
        (status = 200, description = "Embeddings in input order with usage, as JSON", body = GatewayEmbeddings),
        (status = 400, description = "Invalid gateway request, including `stream`, or a feature no authorized deployment can represent, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 401, description = "Authentication required, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 403, description = "Invoke permission required for the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 404, description = "No authorized deployment serves the model, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 422, description = "Call cost cannot be bounded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 429, description = "Limit or budget exhausted, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 502, description = "No provider attempt completed, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 503, description = "The server is draining, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = 504, description = "Deadline exceeded, as an OpenAI error envelope", body = OpenAiErrorEnvelope),
        (status = "default", description = "Other gateway refusal as an OpenAI error envelope, or the refusing provider's status with its error body", body = OpenAiErrorEnvelope)
    ),
    tag = "Gateway"
)]
/// `POST /v1/embeddings`: one governed embeddings call. Batch input,
/// `dimensions`, and per-item order reach an `OpenAI`-protocol provider
/// unchanged; other adapters reject embeddings before dispatch.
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
pub async fn embeddings(
    State(state): State<GatewayState>,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<Extension<IngressClock>>,
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Response {
    openai_call(
        &state,
        caller,
        clock.map(|Extension(clock)| clock),
        typed_body::<GatewayEmbeddingsRequest>(request).map(|body| (body, None)),
        GatewayOperation::Embeddings,
        None,
    )
    .await
}

/// Runs one `OpenAI`-compatible `operation` from its decoded body and media
/// parts, and renders its answer.
///
/// Gateway-originated failures, authentication included, render as the
/// `OpenAI` error envelope carrying the stable Wyrd code; authentication is
/// reported before a malformed body. A provider refusal keeps the provider's
/// status. A buffered answer relays the provider's bytes (or its faithful
/// translation) as JSON; a non-JSON media answer relays its bytes with the
/// provider's content type; `stream: true` answers with server-sent events
/// relayed incrementally, and a stream that ends without its terminator or
/// terminal error aborts the response. The request-id middleware correlates
/// every response through the `wyrd-request-id` header.
///
/// `headers` are the request headers of a route that accepts the
/// `wyrd-gateway-fallback` override, the `wyrd-run-id`/`wyrd-card-uid`
/// attribution, and the `wyrd-prompt-provider` Agent binding; routes that do
/// not pass `None`, keeping tenant fallback policy and recording an
/// uncorrelated direct call.
///
/// # Cancellation
/// Dropping this future cancels the call. Once admission has charged it, a
/// tracked task still settles its charges, as [`GatewayInvocation::invoke`]
/// describes. Dropping a streamed answer's body aborts its upstream request,
/// and the same task settles that call.
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled, as
/// [`invoke_openai`] does.
pub(super) async fn openai_call(
    state: &GatewayState,
    caller: Result<wyrd_server_http::HttpCaller, WyrdErrorResponse>,
    clock: Option<IngressClock>,
    request: Result<(RequestJson, Option<MediaRequest>), WyrdError>,
    operation: GatewayOperation,
    headers: Option<&HeaderMap>,
) -> Response {
    let result = match caller {
        // Boxed: the invocation's state machine is larger than a handler
        // future should carry inline.
        Ok(caller) => {
            Box::pin(invoke_openai(
                state, &caller, clock, request, operation, headers,
            ))
            .await
        }
        Err(WyrdErrorResponse(error)) => Err(error),
    };
    match result {
        Ok(response) => relay(response.status, response.body, response.custody),
        Err(error) => openai_error(&error),
    }
}

/// Validates a decoded public body and runs it as a governed `operation`
/// call.
///
/// JSON bodies arrive already decoded against their shared contract by
/// [`typed_body`] and reach the provider as sent; form bodies arrive from
/// their form reader.
///
/// # Errors
/// Returns the decoding error of `request`, `GatewayInvalidRequest` for a
/// `model` that is not an exact projection, every error of
/// [`requested_fallback`], [`requested_context`], and
/// [`requested_prompt_provider`] for `headers`, and every
/// error of
/// [`GatewayInvocation::invoke`].
///
/// # Cancellation
/// Dropping this future cancels the call and leaves its settlement to the
/// tracked task of [`GatewayInvocation::invoke`].
///
/// # Panics
/// Panics when polled outside a Tokio runtime with time enabled:
/// [`GatewayInvocation::invoke`] bounds preparation and admission with Tokio
/// timers and spawns the call on the gateway task tracker.
async fn invoke_openai(
    state: &GatewayState,
    caller: &Caller,
    clock: Option<IngressClock>,
    request: Result<(RequestJson, Option<MediaRequest>), WyrdError>,
    operation: GatewayOperation,
    headers: Option<&HeaderMap>,
) -> Result<GatewayCallResponse, WyrdError> {
    let (body, media) = request?;
    let model = body
        .member("model")
        .as_deref()
        .and_then(Value::as_str)
        .ok_or_else(|| GatewayContractError::new("model", "must be <provider>/<model>"))
        .and_then(ModelRef::from_projection)
        .map_err(invalid_request)?;
    let (fallback, subject, prompt_provider) = match headers {
        Some(headers) => (
            requested_fallback(headers, &model)?,
            requested_context(headers)?,
            requested_prompt_provider(headers)?,
        ),
        None => (None, None, None),
    };
    let usage_bound = usage_bound(operation, &body);
    GatewayInvocation::new(state)
        .parsed(clock, operation)
        .invoke(
            caller,
            GatewayCallRequest {
                operation,
                ingress: IngressDialect::OpenAi,
                model,
                fallback,
                stream: body.member("stream").as_deref() == Some(&Value::Bool(true)),
                body,
                media,
                batch: None,
                deployment: None,
                usage_bound,
                timeout: PUBLIC_CALL_TIMEOUT,
                subject,
                prompt_provider,
            },
        )
        .await
}
