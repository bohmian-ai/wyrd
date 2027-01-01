//! Public request bodies, their token bounds, and rendered answers, shared by
//! every public gateway route.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use skald_spec::wire::borrowed::Borrowed;
use wyrd_gateway::{RequestJson, ResponseBody};
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::accounting::Decimal;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{GatewayContractError, GatewayOperation, GatewayUsageAmount};

use crate::invocation::invalid_request;
use wyrd_server_http::WyrdErrorResponse;

/// Renders a provider `status` and answer `body`: JSON as JSON, media bytes
/// with their content type, and events as an incremental server-sent event
/// stream. A buffered answer's memory `custody` rides with its allocation,
/// so it returns once the last reference to the delivered bytes drops,
/// wherever the HTTP consumer moved, cloned or sliced them, not when the
/// body is rendered or exhausted.
pub(crate) fn relay(status: u16, body: ResponseBody, custody: Option<ByteCharge>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    match body {
        ResponseBody::Json(raw) => (
            status,
            [(CONTENT_TYPE, "application/json")],
            Custodied::body(raw.into_string(), custody),
        )
            .into_response(),
        ResponseBody::Media(answer) => {
            let content_type = HeaderValue::from_str(&answer.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            (
                status,
                [(CONTENT_TYPE, content_type)],
                Custodied::body(answer.bytes, custody),
            )
                .into_response()
        }
        ResponseBody::MediaStream {
            content_type,
            events,
        } => {
            let content_type = HeaderValue::from_str(&content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
            (status, [(CONTENT_TYPE, content_type)], events_body(events)).into_response()
        }
        ResponseBody::Events(events) => (
            status,
            [(CONTENT_TYPE, "text/event-stream")],
            events_body(events),
        )
            .into_response(),
    }
}

/// A buffered answer's allocation together with its memory custody, the
/// owner behind every [`Bytes`] the HTTP body hands its consumer.
struct Custodied<T> {
    /// The answer's allocation, moved in without copying.
    bytes: T,
    /// The charge of the allocation, held until its last reference drops.
    _custody: Option<ByteCharge>,
}

impl<T: AsRef<[u8]> + Send + 'static> Custodied<T> {
    /// A full HTTP body over `bytes` whose delivered references keep
    /// `custody`.
    fn body(bytes: T, custody: Option<ByteCharge>) -> Body {
        Body::from(Bytes::from_owner(Self {
            bytes,
            _custody: custody,
        }))
    }
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for Custodied<T> {
    /// The answer's bytes.
    fn as_ref(&self) -> &[u8] {
        self.bytes.as_ref()
    }
}

/// Response body relaying `events` as the relay produces them.
///
/// Dropping the body drops the receiver, which aborts the upstream request. An
/// unterminated stream yields an error, which aborts the response.
fn events_body(events: wyrd_gateway::EventStream) -> Body {
    Body::from_stream(futures_util::stream::unfold(
        events,
        |mut events| async move {
            let frame = events.recv().await?;
            // The body holds each frame, and so its charge, until written.
            Some((frame.map(bytes::Bytes::from), events))
        },
    ))
}

/// A public JSON request body, read as [`Json`] reads one: a JSON media type,
/// the router's body limit, and one JSON value without trailing input.
///
/// The body is kept as [`RequestJson`], so compact text reaches validation
/// and the provider without being decoded into an owned tree.
pub struct JsonBody(RequestJson);

impl<S: Send + Sync> axum::extract::FromRequest<S> for JsonBody {
    /// The stable refusal of a body that is not JSON.
    type Rejection = WyrdErrorResponse;

    /// Reads the request's JSON body.
    ///
    /// # Errors
    /// Returns `GatewayInvalidRequest` for field `body` when the content type
    /// is not JSON or the body cannot be read or is not JSON.
    async fn from_request(
        request: axum::extract::Request,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let refused = || {
            WyrdErrorResponse(invalid_request(GatewayContractError::new(
                "body",
                "must be a JSON object",
            )))
        };
        if !json_content_type(request.headers()).await {
            return Err(refused());
        }
        let text = Bytes::from_request(request, state)
            .await
            .map_err(|_| refused())?;
        RequestJson::parse(text).map(Self).map_err(|_| refused())
    }
}

#[cfg(test)]
impl From<Value> for JsonBody {
    /// The body as it arrives as compact text, which an object keeps
    /// undecoded.
    fn from(body: Value) -> Self {
        let text = serde_json::to_vec(&body).unwrap_or_default();
        Self(RequestJson::parse(text.into()).unwrap_or_else(|_| RequestJson::from(body)))
    }
}

/// Whether `headers` name a JSON media type, judged by [`Json`] itself from
/// a probe carrying only the content type.
async fn json_content_type(headers: &HeaderMap) -> bool {
    let mut probe = axum::extract::Request::new(Body::empty());
    if let Some(content_type) = headers.get(CONTENT_TYPE) {
        probe
            .headers_mut()
            .insert(CONTENT_TYPE, content_type.clone());
    }
    !matches!(
        <Json<serde::de::IgnoredAny> as axum::extract::FromRequest<()>>::from_request(probe, &())
            .await,
        Err(JsonRejection::MissingJsonContentType(_))
    )
}

/// Takes a public `OpenAI`-compatible JSON body.
///
/// # Errors
/// Returns `GatewayInvalidRequest` for field `body` when the body is not JSON.
pub(crate) fn json_body(
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Result<RequestJson, WyrdError> {
    request
        .map(|JsonBody(body)| body)
        .map_err(|WyrdErrorResponse(error)| error)
}

/// Validates a public JSON body against the shared operation request
/// contract `T` and returns it as the provider-bound body.
///
/// The body is checked by decoding `T`'s borrowed projection, which applies
/// `T`'s rules while borrowing its text, so a missing or mistyped required
/// member fails before authorization or dispatch without copying the payload;
/// the checked body itself is forwarded, so every member `T` accepts,
/// including flattened extensions, reaches the provider exactly as sent. Kept
/// compact text is read in place through [`RequestJson::view`].
///
/// # Errors
/// Returns the [`json_body`] error for a non-JSON body, and
/// `GatewayInvalidRequest` naming the missing member, or `body`, when the
/// body does not decode as `T`.
pub(crate) fn typed_body<T: for<'a> Borrowed<'a>>(
    request: Result<JsonBody, WyrdErrorResponse>,
) -> Result<RequestJson, WyrdError> {
    let body = json_body(request)?;
    body.view::<<T as Borrowed<'_>>::View>().map_err(|error| {
        let message = error.to_string();
        let field = message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split('`').next())
            .unwrap_or("body");
        invalid_request(GatewayContractError::new(
            field,
            "must match the operation request contract",
        ))
    })?;
    Ok(body)
}

/// Renders a gateway-originated error as the `OpenAI` error envelope with the
/// error's HTTP status, message, stable Wyrd code, and offending field.
pub(crate) fn openai_error(error: &WyrdError) -> Response {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let problem = error.as_problem_json();
    let body = wyrd_gateway::openai_error_body(
        status.as_u16(),
        problem["detail"].as_str().unwrap_or_else(|| error.title()),
        Some(error.code()),
        problem.pointer("/details/field").and_then(Value::as_str),
    );
    (status, Json(body)).into_response()
}

/// Largest token usage an `operation` request can incur, or `None` when it is
/// unbounded.
///
/// Input tokens are bounded by the serialized body length, since no token is
/// shorter than one byte. Chat Completions bound output by
/// `max_completion_tokens` (or legacy `max_tokens`) times the choice count
/// `n`, Responses by `max_output_tokens`, and a request without that maximum
/// is unbounded; Embeddings produce no output tokens. Other operations have no
/// token bound here, including Jev `systemone` and Gemini Decisions, whose
/// answers no request member bounds.
pub fn usage_bound(
    operation: GatewayOperation,
    body: &RequestJson,
) -> Option<Vec<GatewayUsageAmount>> {
    let field = |name: &str| body.member(name).and_then(|member| member.as_u64());
    let output = match operation {
        GatewayOperation::ChatCompletions => Some(
            field("max_completion_tokens")
                .or_else(|| field("max_tokens"))?
                .checked_mul(field("n").unwrap_or(1))?,
        ),
        GatewayOperation::Responses => Some(field("max_output_tokens")?),
        GatewayOperation::Embeddings => None,
        GatewayOperation::Images
        | GatewayOperation::Audio
        | GatewayOperation::Batches
        | GatewayOperation::SystemOne
        | GatewayOperation::Decisions => {
            return None;
        }
    };
    token_bound(body, output)
}

/// Token usage bound of a request `body` whose output is at most `output`
/// tokens, or `None` when a quantity cannot be represented.
///
/// Input tokens are bounded by the compact serialized body length, since no
/// token is shorter than one byte. Kept compact text is that serialization,
/// so its length is read directly; a decoded body's length is counted as it
/// serializes, without keeping its text. `output` of `None` adds no output
/// dimension.
pub(crate) fn token_bound(
    body: &RequestJson,
    output: Option<u64>,
) -> Option<Vec<GatewayUsageAmount>> {
    let length = if let Some(text) = body.text() {
        text.len()
    } else {
        let mut length = SerializedLength(0);
        serde_json::to_writer(&mut length, body.tree()).ok()?;
        length.0
    };
    let input = u64::try_from(length).ok()?;
    let amount = |dimension: &str, quantity: u64| {
        Some(GatewayUsageAmount {
            dimension: dimension.to_owned(),
            unit: "tokens".to_owned(),
            quantity: Decimal::new(&quantity.to_string()).ok()?,
        })
    };
    let mut bound = vec![amount("input_tokens", input)?];
    if let Some(output) = output {
        bound.push(amount("output_tokens", output)?);
    }
    Some(bound)
}

/// Byte count of everything written to it; the written bytes are dropped.
struct SerializedLength(usize);

impl std::io::Write for SerializedLength {
    /// Counts `bytes` as written.
    ///
    /// # Errors
    /// Never fails.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    /// Does nothing, since no byte is held.
    ///
    /// # Errors
    /// Never fails.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod usage_bound_tests {
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_gateway::{
        AttemptResult, BatchAction, BatchInput, BuiltinEndpoints, CallPlan, GatewayTenantSnapshot,
        HttpProviderDispatch, IngressDialect, MediaRequest, OpenAiMediaRoute, PreparedDeployment,
        ProviderAttempt, ProviderSecret, RequestJson, UploadContent, UploadFile,
    };
    use wyrd_spec::error::WyrdError;
    use wyrd_spec::gateway::native::{
        GatewayAnthropicMessagesRequest, GatewayGeminiDecisionsRequest,
        GatewayGeminiGenerateContentRequest, GatewayJevRequest,
    };
    use wyrd_spec::gateway::openai::{
        GatewayBatchCreateRequest, GatewayChatCompletionsRequest, GatewayEmbeddingsRequest,
        GatewayImageGenerationRequest, GatewayResponsesRequest, GatewaySpeechRequest,
    };
    use wyrd_spec::gateway::{
        GatewayCallId, GatewayGovernancePolicy, GatewayOperation, GatewayUsageAmount, ModelRef,
    };

    use super::{Body, CONTENT_TYPE, HeaderValue, Json, JsonBody, typed_body, usage_bound};
    use crate::ingress::{anthropic_usage_bound, google_usage_bound};
    use wyrd_dev_fixtures::alloc::CountingAllocator;
    use wyrd_server_http::WyrdErrorResponse;

    /// `body` as it arrives: its compact text, which an object keeps
    /// undecoded.
    ///
    /// # Panics
    ///
    /// Panics when `body` does not serialize.
    fn arrived(body: &Value) -> RequestJson {
        RequestJson::parse(serde_json::to_vec(body).expect("json").into()).expect("decodes")
    }

    /// The usage bound of `body` as it arrives, asserting a decoded body is
    /// bounded alike.
    ///
    /// # Panics
    ///
    /// Panics when the two bounds differ.
    fn bounded(operation: GatewayOperation, body: &Value) -> Option<Vec<GatewayUsageAmount>> {
        let kept = usage_bound(operation, &arrived(body));
        let decoded = usage_bound(operation, &RequestJson::from(body.clone()));
        assert_eq!(
            format!("{kept:?}"),
            format!("{decoded:?}"),
            "kept and decoded bounds of {body}"
        );
        kept
    }

    /// Chat output is bounded by the maximum times the choice count, Responses
    /// output by `max_output_tokens`, and input by the body length; a chat or
    /// Responses request without a maximum is unbounded, and embeddings bound
    /// only input. The input bound is the compact JSON length, escapes,
    /// Unicode and number forms included, counted without serializing the
    /// body.
    ///
    /// # Panics
    ///
    /// Panics when a bound differs from the expected amounts or counting
    /// allocates request-sized text.
    #[test]
    fn usage_bound_requires_an_output_maximum_where_output_exists() {
        let length = |body: &serde_json::Value| body.to_string().len().to_string();
        let chat = json!({"model": "acme/a", "max_tokens": 50, "n": 2});
        let bound = bounded(GatewayOperation::ChatCompletions, &chat).expect("bounded");
        assert_eq!(bound[0].quantity.as_str(), length(&chat));
        assert_eq!(bound[1].quantity.as_str(), "100");
        let responses = json!({"model": "acme/a", "max_output_tokens": 7});
        let bound = bounded(GatewayOperation::Responses, &responses).expect("bounded");
        assert_eq!(bound[1].quantity.as_str(), "7");
        let embeddings = json!({"model": "acme/a", "input": ["a", "b"]});
        let bound = bounded(GatewayOperation::Embeddings, &embeddings).expect("bounded");
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].quantity.as_str(), length(&embeddings));
        for operation in [
            GatewayOperation::ChatCompletions,
            GatewayOperation::Responses,
        ] {
            assert!(bounded(operation, &json!({"model": "acme/a"})).is_none());
        }
        let overflowing = json!({"model": "acme/a", "max_tokens": u64::MAX, "n": 2});
        assert!(bounded(GatewayOperation::ChatCompletions, &overflowing).is_none());

        for body in [
            json!({"input": "quote \" slash \\ tab \t nul \u{0} bell \u{7}"}),
            json!({"input": "é ☃ 🦀 \u{2028}", "ключ": ["ü"]}),
            json!({"input": [[1, {"a": {"b": [true, false, null]}}], {}, []]}),
            json!({"input": [0, -1, u64::MAX, i64::MIN, 1.5, -0.0, 1e300, 2.5e-8]}),
        ] {
            let bound = bounded(GatewayOperation::Embeddings, &body).expect("bounded");
            assert_eq!(bound[0].quantity.as_str(), length(&body), "{body}");
        }

        let long = "x".repeat(1 << 20);
        let large = json!({"model": "acme/a", "messages": [{"content": long}], "max_tokens": 1});
        for large in [arrived(&large), RequestJson::from(large.clone())] {
            let (bound, allocated) = CountingAllocator::measure(|| {
                usage_bound(GatewayOperation::ChatCompletions, &large).expect("bounded")
            });
            assert_eq!(bound[0].quantity.as_str(), length(large.tree()));
            assert!(
                allocated < 4096,
                "counting serializes no request text: {allocated} bytes allocated"
            );
        }
    }

    /// The error projection of an owned decode of `body` as `T`: the missing
    /// member, else `body`.
    fn owned<T: DeserializeOwned>(body: &Value) -> Result<(), String> {
        T::deserialize(body).map(drop).map_err(|error| {
            let message = error.to_string();
            message
                .strip_prefix("missing field `")
                .and_then(|rest| rest.split('`').next())
                .unwrap_or("body")
                .to_owned()
        })
    }

    /// One operation's request validation, as the routes call it.
    type Validate = fn(Result<JsonBody, WyrdErrorResponse>) -> Result<RequestJson, WyrdError>;

    /// One operation's owned reference decode.
    type Owned = fn(&Value) -> Result<(), String>;

    /// One family's usage bound of a request body.
    type Bound = fn(&RequestJson) -> Option<Vec<GatewayUsageAmount>>;

    /// Validates `body` with `validate` as it arrives, asserting a decoded
    /// body is judged alike and the checked body is returned unchanged, and
    /// projects a refusal to its `field`.
    fn checked(validate: Validate, body: &Value) -> Result<(), String> {
        let decoded = validate(Ok(JsonBody(RequestJson::from(body.clone()))));
        match validate(Ok(JsonBody(arrived(body)))) {
            Ok(returned) => {
                assert_eq!(
                    returned.tree(),
                    body,
                    "validation returns the body unchanged"
                );
                assert_eq!(decoded.expect("decoded body valid").tree(), body);
                Ok(())
            }
            Err(WyrdError::GatewayInvalidRequest { details, .. }) => {
                let field = details["field"].as_str().expect("field").to_owned();
                assert!(
                    matches!(decoded, Err(WyrdError::GatewayInvalidRequest { details, .. }) if details["field"] == field.as_str()),
                    "decoded body refused alike: {body}"
                );
                Err(field)
            }
            Err(error) => panic!("unexpected refusal {error}"),
        }
    }

    /// Every typed ingress operation's owned decoder and its validation.
    fn decoders() -> [(&'static str, Owned, Validate); 6] {
        [
            (
                "chat",
                owned::<GatewayChatCompletionsRequest>,
                typed_body::<GatewayChatCompletionsRequest>,
            ),
            (
                "responses",
                owned::<GatewayResponsesRequest>,
                typed_body::<GatewayResponsesRequest>,
            ),
            (
                "embeddings",
                owned::<GatewayEmbeddingsRequest>,
                typed_body::<GatewayEmbeddingsRequest>,
            ),
            (
                "speech",
                owned::<GatewaySpeechRequest>,
                typed_body::<GatewaySpeechRequest>,
            ),
            (
                "image",
                owned::<GatewayImageGenerationRequest>,
                typed_body::<GatewayImageGenerationRequest>,
            ),
            (
                "batch",
                owned::<GatewayBatchCreateRequest>,
                typed_body::<GatewayBatchCreateRequest>,
            ),
        ]
    }

    /// A valid body of `operation` whose message text is `text` and whose
    /// extension member, where the contract has one, is `extension`.
    fn sized(operation: &str, text: &str, extension: &str) -> Value {
        match operation {
            "chat" => json!({
                "model": "acme/a",
                "messages": [{"role": "user", "content": text}],
                "x_extension": {"note": extension},
            }),
            "responses" => json!({
                "model": "acme/a",
                "input": [{"role": "user", "content": text}],
                "x_extension": {"note": extension},
            }),
            "embeddings" => json!({"model": "acme/a", "input": [text, extension]}),
            "speech" => json!({
                "model": "acme/a",
                "input": text,
                "voice": "alloy",
                "x_extension": [extension],
            }),
            "image" => json!({"model": "acme/a", "prompt": text, "x_extension": extension}),
            "batch" => json!({
                "input_file_id": "file-1",
                "endpoint": "/v1/chat/completions",
                "completion_window": "24h",
                "metadata": {"note": text},
                "x_extension": extension,
            }),
            other => unreachable!("no {other} operation"),
        }
    }

    /// A native `OpenAI` attempt of `operation` with `body` and its media
    /// request or batch action.
    struct Native<'a> {
        /// Gateway operation of the attempt.
        operation: GatewayOperation,
        /// The caller's body.
        body: &'a RequestJson,
        /// Media route and files of an Images or Audio attempt.
        media: Option<&'a MediaRequest>,
        /// Batches lifecycle action of a Batches attempt.
        batch: Option<&'a BatchAction>,
    }

    /// Bytes this thread allocates dispatching `native` to the deployment of
    /// `dispatch`, a provider that answers every request.
    ///
    /// # Panics
    ///
    /// Panics when the attempt does not complete.
    fn dispatched(
        dispatch: &HttpProviderDispatch,
        deployment: &PreparedDeployment,
        native: &Native<'_>,
    ) -> usize {
        let secret = ProviderSecret::new("key".to_owned().into());
        let cancel = tokio_util::sync::CancellationToken::new();
        let model = &deployment.models.as_ref().expect("models")[0];
        let (result, bytes) = CountingAllocator::measure(|| {
            wyrd_runtime::runtime().block_on(dispatch.dispatch(ProviderAttempt {
                call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
                ordinal: std::num::NonZeroU32::MIN,
                operation: native.operation,
                ingress: IngressDialect::OpenAi,
                deployment,
                model,
                credential: Some(&secret),
                body: native.body,
                media: native.media,
                batch: native.batch,
                stream: false,
                capture: false,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
                cancel: &cancel,
                memory: &wyrd_runtime::resources::ByteLedger::new(u64::MAX).empty_charge(),
            }))
        });
        assert!(
            matches!(result, AttemptResult::Completed { .. }),
            "{result:?}"
        );
        bytes
    }

    /// Request validation accepts and refuses exactly what each operation's
    /// owned contract decodes, naming the same missing member or `body`, and
    /// returns the body unchanged; checking a body copies no message or
    /// extension text, so validation allocation does not grow with either at
    /// a fixed structure.
    ///
    /// # Panics
    ///
    /// Native encoding, measured separately, writes media JSON and multipart
    /// text, batch creation JSON, and batch upload lines straight into their
    /// final buffers: dispatch allocation grows only by those required bytes
    /// (a batch upload's file content, then the form carrying it), never by a
    /// copied body, line, or field.
    ///
    /// # Panics
    ///
    /// Panics when a projection differs from the pinned or owned outcome, the
    /// body changes, validation allocation grows with payload text, or native
    /// encoding allocates more than its required bytes.
    #[test]
    fn request_validation_preserves_contract_without_payload_copies() {
        let chat = |extra: Value| {
            let mut body =
                json!({"model": "acme/a", "messages": [{"role": "user", "content": "hi"}]});
            for (key, value) in extra.as_object().expect("members") {
                body[key] = value.clone();
            }
            body
        };
        let responses = |input: Value| json!({"model": "acme/a", "input": input});
        let cases: [(&str, Value, Result<(), &str>); 47] = [
            ("chat", chat(json!({})), Ok(())),
            ("chat", json!({"model": "acme/a"}), Err("messages")),
            ("chat", json!({"messages": []}), Err("model")),
            (
                "chat",
                chat(json!({"temperature": null, "top_p": 1})),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"max_tokens": 4_294_967_295_u64})),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"max_tokens": 4_294_967_296_u64})),
                Err("body"),
            ),
            ("chat", chat(json!({"max_tokens": -1})), Err("body")),
            ("chat", chat(json!({"max_tokens": 1.0})), Err("body")),
            (
                "chat",
                chat(json!({"x_extension": {"a": [1, null]}})),
                Ok(()),
            ),
            ("chat", chat(json!({"logit_bias": []})), Err("body")),
            (
                "chat",
                chat(json!({"logit_bias": null, "metadata": {"a": {}}})),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"audio": {"voice": "alloy", "format": "mp3"}})),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"audio": {"voice": {"id": "v"}, "format": "mp3", "x": 1}})),
                Err("body"),
            ),
            (
                "chat",
                chat(json!({"response_format": {"type": "json_object"}})),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"response_format": {"type": "xml"}})),
                Err("body"),
            ),
            (
                "chat",
                chat(json!({"stop": ["a", "b"], "tool_choice": "auto"})),
                Ok(()),
            ),
            ("chat", chat(json!({"stop": 5})), Err("body")),
            (
                "chat",
                chat(
                    json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "x"}]}]}),
                ),
                Ok(()),
            ),
            (
                "chat",
                chat(json!({"messages": [{"content": "x"}]})),
                Err("role"),
            ),
            (
                "chat",
                chat(
                    json!({"tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}]}),
                ),
                Ok(()),
            ),
            ("responses", responses(json!("hi")), Ok(())),
            ("responses", json!({"model": "acme/a"}), Err("input")),
            (
                "responses",
                responses(json!([{"role": "user", "content": "hi"}])),
                Ok(()),
            ),
            (
                "responses",
                responses(
                    json!([{"type": "message", "role": "assistant", "content": "x", "x": 1}]),
                ),
                Ok(()),
            ),
            (
                "responses",
                responses(json!([{"type": null, "role": "user", "content": "x"}])),
                Err("body"),
            ),
            (
                "responses",
                responses(json!([{"content": "x"}])),
                Err("body"),
            ),
            (
                "responses",
                responses(json!([{"role": "user"}])),
                Err("body"),
            ),
            (
                "responses",
                responses(
                    json!([{"type": "function_call", "call_id": "c", "name": "n", "arguments": "{}"}]),
                ),
                Ok(()),
            ),
            (
                "responses",
                responses(json!([{"type": "function_call", "call_id": "c", "name": "n"}])),
                Err("body"),
            ),
            (
                "responses",
                json!({"model": "acme/a", "input": "hi", "max_output_tokens": 1.5}),
                Err("body"),
            ),
            (
                "embeddings",
                json!({"model": "acme/a", "input": "a"}),
                Ok(()),
            ),
            (
                "embeddings",
                json!({"model": "acme/a", "input": [[1], [2]], "dimensions": null}),
                Ok(()),
            ),
            (
                "embeddings",
                json!({"model": "acme/a", "input": [1, "a"]}),
                Err("body"),
            ),
            (
                "embeddings",
                json!({"model": "acme/a", "input": "a", "x": 1}),
                Err("body"),
            ),
            ("embeddings", json!({"model": "acme/a"}), Err("input")),
            (
                "speech",
                json!({"model": "acme/a", "input": "a", "voice": "v", "speed": 1}),
                Ok(()),
            ),
            (
                "speech",
                json!({"model": "acme/a", "input": "a"}),
                Err("voice"),
            ),
            (
                "speech",
                json!({"model": "acme/a", "input": "a", "voice": "v", "speed": "x"}),
                Err("body"),
            ),
            (
                "speech",
                json!({"model": "acme/a", "input": "a", "voice": "v", "x": {}}),
                Ok(()),
            ),
            (
                "image",
                json!({"model": "acme/a", "prompt": "p", "n": 2}),
                Ok(()),
            ),
            (
                "image",
                json!({"model": "acme/a", "prompt": "p", "n": -1}),
                Err("body"),
            ),
            ("image", json!({"model": "acme/a"}), Err("prompt")),
            (
                "image",
                json!({"model": "acme/a", "prompt": "p", "size": null}),
                Ok(()),
            ),
            ("batch", sized("batch", "a", "b"), Ok(())),
            (
                "batch",
                json!({"input_file_id": "f", "endpoint": "e", "completion_window": "24h", "metadata": {"k": 1}}),
                Err("body"),
            ),
            (
                "batch",
                json!({"input_file_id": "f", "completion_window": "24h"}),
                Err("endpoint"),
            ),
            ("batch", json!([]), Err("body")),
        ];
        let decoders = decoders();
        for (operation, body, expected) in &cases {
            let (_, owned, validate) = decoders
                .iter()
                .find(|(name, ..)| name == operation)
                .expect("operation");
            let expected = expected.map_err(str::to_owned);
            assert_eq!(owned(body), expected, "{operation} owned {body}");
            assert_eq!(
                checked(*validate, body),
                expected,
                "{operation} checked {body}"
            );
        }

        let kib = |size: usize| "é".repeat(size << 9);
        for (operation, _, validate) in decoders {
            let allocated = |text: usize, extension: usize| {
                let body = sized(operation, &kib(text), &kib(extension));
                let input = Ok(JsonBody(arrived(&body)));
                let (checked, bytes) = CountingAllocator::measure(|| validate(input));
                assert_eq!(
                    checked.expect("valid").tree(),
                    &body,
                    "{operation} body unchanged"
                );
                bytes
            };
            let base = allocated(1024, 1024);
            for (label, grown) in [
                ("message", allocated(2048, 1024)),
                ("extension", allocated(1024, 2048)),
            ] {
                assert!(
                    grown.abs_diff(base) < 1024,
                    "{operation} validation copies {label} text: {base} then {grown} bytes"
                );
            }
        }

        let runtime = wyrd_runtime::runtime();
        let server = runtime.block_on(MockServer::start());
        runtime.block_on(
            Mock::given(wiremock::matchers::method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
                .mount(&server),
        );
        let mut base = url::Url::parse(&server.uri()).expect("mock url");
        base.set_path("/v1");
        let dispatch = HttpProviderDispatch::new(
            skald_providers::EndpointPolicy::new(false),
            BuiltinEndpoints {
                openai: Some(base),
                ..BuiltinEndpoints::default()
            },
        )
        .expect("dispatch builds");
        let deployment: PreparedDeployment = serde_json::from_value(json!({
            "name": "dep",
            "models": ["gpt-4o"],
            "adapter": "openai",
            "auth": {"bearer": {"credential": "cred"}},
        }))
        .expect("deployment");
        let model = "openai/gpt-4o";
        let audio = UploadFile {
            field: "file".to_owned(),
            filename: "a.wav".to_owned(),
            content_type: "audio/wav".to_owned(),
            content: UploadContent::Bytes(vec![1, 2, 3]),
        };
        let encoded = |label: &str, required: usize, native: &dyn Fn(&str) -> usize| {
            let (small, large) = (kib(1024), kib(2048));
            let grown = native(&large).abs_diff(native(&small));
            let text = large.len() - small.len();
            assert!(
                grown < required * text + text / 8,
                "native encoding: {label} copies its text: {grown} bytes for {text} more text"
            );
        };
        encoded("media JSON", 1, &|text| {
            let body = json!({"model": model, "prompt": text, "size": "1024x1024"});
            let media = MediaRequest {
                route: OpenAiMediaRoute::ImageGenerations,
                files: Vec::new(),
            };
            dispatched(
                &dispatch,
                &deployment,
                &Native {
                    operation: GatewayOperation::Images,
                    body: &arrived(&body),
                    media: Some(&media),
                    batch: None,
                },
            )
        });
        encoded("media multipart", 1, &|text| {
            let body = json!({"model": model, "prompt": text, "temperature": 0.5});
            let media = MediaRequest {
                route: OpenAiMediaRoute::AudioTranscriptions,
                files: vec![audio.clone()],
            };
            dispatched(
                &dispatch,
                &deployment,
                &Native {
                    operation: GatewayOperation::Audio,
                    body: &RequestJson::from(body),
                    media: Some(&media),
                    batch: None,
                },
            )
        });
        encoded("batch create", 1, &|text| {
            let body = json!({
                "input_file_id": "file-1",
                "endpoint": "/v1/chat/completions",
                "completion_window": "24h",
                "metadata": {"note": text},
            });
            dispatched(
                &dispatch,
                &deployment,
                &Native {
                    operation: GatewayOperation::Batches,
                    body: &RequestJson::from(body),
                    media: None,
                    batch: Some(&BatchAction::CreateBatch),
                },
            )
        });
        encoded("batch upload", 2, &|text| {
            let line = json!({
                "custom_id": "a",
                "method": "POST",
                "url": "/v1/chat/completions",
                "body": {"model": model, "messages": [{"role": "user", "content": text}]},
            });
            let action = BatchAction::UploadFile {
                filename: "input.jsonl".to_owned(),
                input: BatchInput::parse(format!("{line}\n").as_bytes()).expect("input parses"),
            };
            dispatched(
                &dispatch,
                &deployment,
                &Native {
                    operation: GatewayOperation::Batches,
                    body: &RequestJson::from(json!({"purpose": "batch"})),
                    media: None,
                    batch: Some(&action),
                },
            )
        });

        // Planning checks every translated candidate without building its
        // payload: allocation grows with neither the text nor the number of
        // candidates.
        let planned = |text: &str, candidates: usize| {
            let names: Vec<String> = (0..candidates)
                .map(|index| format!("translated-{index}"))
                .collect();
            let mut deployments: Vec<PreparedDeployment> = names
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    let adapter = if index % 2 == 0 {
                        "anthropic"
                    } else {
                        "gemini"
                    };
                    serde_json::from_value(
                        json!({"name": name, "adapter": adapter, "auth": "none"}),
                    )
                    .expect("translated deployment")
                })
                .collect();
            deployments.sort_by(|a, b| a.name.cmp(&b.name));
            let models: Vec<ModelRef> = names
                .iter()
                .map(|name| ModelRef::from_projection(&format!("{name}/m")).expect("model"))
                .collect();
            let snapshot = GatewayTenantSnapshot {
                deployments,
                credentials: Vec::new(),
                fallback: serde_json::from_value(
                    json!({"rules": [{"scope": "global", "candidates": models}]}),
                )
                .expect("fallback"),
                governance: GatewayGovernancePolicy::default(),
                capture: serde_json::from_value(
                    json!({"mode": "disabled", "payload_fields": [], "version": 1}),
                )
                .expect("capture"),
                enforcement_prices: None,
            };
            let body = json!({
                "model": models[0].to_string(),
                "max_completion_tokens": 16,
                "messages": [
                    {"role": "system", "content": text},
                    {"role": "user", "content": [{"type": "text", "text": text}]},
                    {"role": "assistant", "content": text, "tool_calls": [{"id": "c", "type": "function", "function": {"name": "f", "arguments": format!("{{\"a\":{}}}", Value::String(text.to_owned()))}}]},
                    {"role": "tool", "tool_call_id": "c", "content": text},
                ],
            });
            // Translation reads the decoded body, which escaped arguments
            // need, so it is measured as planning receives it.
            let body = RequestJson::from(body);
            let mut plan = CallPlan::new(
                &snapshot,
                GatewayCallId::new_v7(),
                GatewayOperation::ChatCompletions,
                models[0].clone(),
                None,
            );
            let (planned, bytes) = CountingAllocator::measure(|| {
                plan.retain_representable(IngressDialect::OpenAi, false, &body, None)
            });
            planned.expect("every candidate represents the call");
            assert_eq!(plan.candidates.len(), candidates, "no candidate is dropped");
            bytes
        };
        let (small, large) = (kib(1024), kib(2048));
        let base = planned(&small, 2);
        for (label, grown) in [
            ("text", planned(&large, 2)),
            ("candidates", planned(&small, 4)),
        ] {
            assert!(
                grown.abs_diff(base) < small.len() / 8,
                "translated planning copies the request with more {label}: {base} then {grown} bytes"
            );
        }
    }

    /// One typed validation as an outcome: the checked body's decoded value,
    /// or the refused field.
    fn validated(validate: Validate, body: RequestJson) -> Result<Value, String> {
        match validate(Ok(JsonBody(body))) {
            Ok(checked) => Ok(checked.into_tree()),
            Err(WyrdError::GatewayInvalidRequest { details, .. }) => {
                Err(details["field"].as_str().unwrap_or("body").to_owned())
            }
            Err(error) => panic!("unexpected refusal {error}"),
        }
    }

    /// Native JSON ingress keeps a body's arrived text only when it is the
    /// compact serialization of its decoded value, and is then the decoded
    /// body for every reader: the same decode refusals, decoded value,
    /// members, typed validation of every native family, usage bounds of every
    /// bounded family, and provider bytes with or without a model override.
    /// Whitespace, escapes `serde_json` writes differently, duplicate names,
    /// renormalized numbers, deep nesting, and non-object bodies take the
    /// decoded path. Its JSON media types are exactly those [`Json`] accepts,
    /// and a large unescaped body is kept in the very buffer that arrived and
    /// is validated, bounded, and encoded without a decoded copy.
    ///
    /// # Panics
    ///
    /// Panics when any reader of a kept body differs from the decoded one,
    /// the kept decision differs from the expected one, a media type is judged
    /// unlike [`Json`] judges it, or the large body is copied or decoded.
    #[test]
    fn native_raw_ingress_matches_value_contract_and_bounds() {
        use axum::extract::FromRequest as _;
        use bytes::Bytes;

        let deep = |depth: usize| {
            format!(
                r#"{{"model":"acme/a","x":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let members = |count: usize| {
            let members: Vec<String> = (0..count)
                .map(|index| format!(r#""m{index}":{index}"#))
                .collect();
            format!("{{{}}}", members.join(","))
        };
        // `Some(kept)` pins the representation; `None` pins only agreement.
        let cases: Vec<(String, Option<bool>)> = [
            (r#"{"model":"acme/a","messages":[{"role":"user","content":"hi"}],"max_tokens":5,"n":2}"#, Some(true)),
            (r#"{"model":"acme/a","messages":[{"role":"user","content":"hi"}],"stream":true}"#, Some(true)),
            (r#"{ "model": "acme/a", "messages": [] }"#, Some(false)),
            ("{\"model\":\"acme/a\",\n\"input\":\"a\"}", Some(false)),
            (r#"{"model":"acme/a","input":"q\"s\\n\nt\tc\u0001"}"#, Some(true)),
            (r#"{"model":"acme/a","input":"\u00e9"}"#, Some(false)),
            (r#"{"model":"acme/a","input":"a\/b"}"#, Some(false)),
            (r#"{"model":"acme/a","input":"\u001F"}"#, Some(false)),
            (r#"{"model":"acme/a","input":"é ☃ 🦀 \u2028"}"#, Some(false)),
            ("{\"model\":\"acme/a\",\"input\":\"é ☃ 🦀 \u{2028}\"}", Some(true)),
            (r#"{"q\"name":1,"ключ":["ü"]}"#, Some(true)),
            (r#"{"model":"acme/a","model":"acme/b","input":"a"}"#, Some(false)),
            (r#"{"model":"acme/a","x":{"a":1,"a":2}}"#, Some(false)),
            (r#"{"model":"acme/a","x":[{"a":1},{"a":2}]}"#, Some(true)),
            (r#"{"model":"acme/a","max_tokens":1.0,"t":1.5,"p":0.1,"z":-0.0}"#, Some(true)),
            (r#"{"model":"acme/a","max_tokens":1e2}"#, Some(false)),
            (r#"{"model":"acme/a","max_tokens":10E0}"#, Some(false)),
            (r#"{"model":"acme/a","t":1.50}"#, Some(false)),
            (r#"{"model":"acme/a","max_tokens":-0}"#, None),
            (r#"{"model":"acme/a","max_tokens":18446744073709551615,"n":2}"#, Some(true)),
            (r#"{"model":"acme/a","max_tokens":18446744073709551616}"#, Some(false)),
            (r#"{"model":"acme/a","max_tokens":-9223372036854775808}"#, Some(true)),
            (r#"{"model":"acme/a","t":1e400}"#, None),
            (r#"{"model":"acme/a","t":1e-400}"#, None),
            (r#"{"model":"acme/a","input":"\ud800"}"#, None),
            (r#"{"model":"acme/a","input":"\ud83e\udd80"}"#, Some(false)),
            (r#"{"model":"acme/a","input":"a"} "#, Some(false)),
            (r#"{"model":"acme/a"}x"#, None),
            (r#"{"model":"acme/a"}{}"#, None),
            (r#"{"model":"acme/a""#, None),
            ("", None),
            (r#"{"model":"acme/a","input":null,"x":true,"y":false,"z":{},"w":[]}"#, Some(true)),
            ("{}", Some(true)),
            (r#"[{"model":"acme/a"}]"#, Some(false)),
            (r#""acme/a""#, Some(false)),
            ("null", Some(false)),
            (r#"{"contents":[{"parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":8,"candidateCount":2}}"#, Some(true)),
            (r#"{"contents":[],"generation_config":{"max_output_tokens":8}}"#, Some(true)),
            (r#"{"model":"claude/m","max_tokens":4,"messages":[{"role":"user","content":"hi"}]}"#, Some(true)),
            (r#"{"model":"jev/m","input":{"text":"hi"}}"#, Some(true)),
        ]
        .into_iter()
        .map(|(text, kept)| (text.to_owned(), kept))
        .chain([
            (deep(120), Some(true)),
            (deep(126), None),
            (deep(127), None),
            (deep(400), None),
            (members(64), Some(true)),
            (members(65), Some(false)),
        ])
        .collect();

        let validators: Vec<(&str, Validate)> = decoders()
            .into_iter()
            .map(|(name, _, validate)| (name, validate))
            .chain([
                (
                    "anthropic",
                    typed_body::<GatewayAnthropicMessagesRequest> as Validate,
                ),
                ("gemini", typed_body::<GatewayGeminiGenerateContentRequest>),
                ("jev", typed_body::<GatewayJevRequest>),
                ("decisions", typed_body::<GatewayGeminiDecisionsRequest>),
            ])
            .collect();
        let bounds: [(&str, Bound); 5] = [
            ("chat", |body| {
                usage_bound(GatewayOperation::ChatCompletions, body)
            }),
            ("responses", |body| {
                usage_bound(GatewayOperation::Responses, body)
            }),
            ("embeddings", |body| {
                usage_bound(GatewayOperation::Embeddings, body)
            }),
            ("anthropic", anthropic_usage_bound),
            ("gemini", google_usage_bound),
        ];
        let mut tally = [0_usize; 3];
        for (text, kept) in &cases {
            let owned = serde_json::from_slice::<Value>(text.as_bytes());
            let parsed = RequestJson::parse(Bytes::copy_from_slice(text.as_bytes()));
            assert_eq!(parsed.is_ok(), owned.is_ok(), "decode agreement: {text}");
            let (Ok(parsed), Ok(owned)) = (parsed, owned) else {
                tally[2] += 1;
                continue;
            };
            let decoded = RequestJson::from(owned.clone());
            tally[usize::from(parsed.text().is_none())] += 1;
            if let Some(kept) = kept {
                assert_eq!(parsed.text().is_some(), *kept, "kept decision: {text}");
            }
            if let Some(kept) = parsed.text() {
                assert_eq!(kept, text.as_bytes(), "kept text is the arrived text");
                assert_eq!(
                    kept,
                    &serde_json::to_vec(&owned).expect("json")[..],
                    "kept text is the compact serialization: {text}"
                );
            }
            assert_eq!(parsed.tree(), &owned, "decoded value: {text}");
            assert_eq!(parsed.is_object(), owned.is_object(), "{text}");
            for name in ["model", "stream", "max_tokens", "input", "m63", "absent"] {
                assert_eq!(
                    parsed.member(name).as_deref(),
                    owned.get(name),
                    "member {name}: {text}"
                );
            }
            for (family, validate) in &validators {
                assert_eq!(
                    validated(*validate, parsed.clone()),
                    validated(*validate, decoded.clone()),
                    "{family} validation: {text}"
                );
            }
            for (family, bound) in &bounds {
                assert_eq!(
                    format!("{:?}", bound(&parsed)),
                    format!("{:?}", bound(&decoded)),
                    "{family} bound: {text}"
                );
            }
            if let Value::Object(members) = &owned {
                for model in [None, Some("native-m"), Some("q\"m")] {
                    assert_eq!(
                        parsed.to_json(model, None).expect("encodes"),
                        skald_providers::RequestBody::Object {
                            members,
                            model,
                            withheld: None
                        }
                        .to_json()
                        .expect("encodes"),
                        "provider bytes with model {model:?}: {text}"
                    );
                }
            }
        }
        assert_eq!(tally, [18, 20, 8], "kept, decoded, and refused bodies");

        // Media types and body refusals are exactly those of `Json`.
        let runtime = wyrd_runtime::runtime();
        let request = |content_type: Option<&[u8]>, body: &str| {
            let mut request = axum::extract::Request::new(Body::from(body.to_owned()));
            if let Some(content_type) = content_type {
                request.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_bytes(content_type).expect("header value"),
                );
            }
            request
        };
        let judged = |content_type: Option<&[u8]>, body: &str| {
            let axum = runtime
                .block_on(Json::<Value>::from_request(
                    request(content_type, body),
                    &(),
                ))
                .is_ok();
            let kept = runtime
                .block_on(JsonBody::from_request(request(content_type, body), &()))
                .is_ok();
            (axum, kept)
        };
        let differing: Vec<_> = [
            Some(&b"application/json"[..]),
            Some(b"Application/JSON"),
            Some(b"application/json; charset=utf-8"),
            Some(b"application/json;charset=\"utf-8\""),
            Some(b"application/vnd.api+json"),
            Some(b"application/problem+JSON; v=1"),
            Some(b"application/+json"),
            Some(b"application/json+"),
            Some(b"application/jsonx"),
            Some(b"application/json "),
            Some(b" application/json"),
            Some(b"application/ json"),
            Some(b"application /json"),
            Some(b"application"),
            Some(b"application/"),
            Some(b"/json"),
            Some(b"text/json"),
            Some(b"text/plain"),
            Some(b"multipart/form-data; boundary=x"),
            Some(b"application/x-www-form-urlencoded"),
            Some(b"application/json, text/plain"),
            Some(b"application/ld+json;"),
            Some(b"application/a+b+json"),
            Some(b"application/a b+json"),
            Some(b"application/a/b+json"),
            Some(b"application/a@b+json"),
            Some(b"application/json ;charset=utf-8"),
            Some(b"application/json; charset"),
            Some(b"application/json;"),
            Some(b"application/json;;"),
            Some(b"application/json; charset=utf-8; q"),
            Some(b"application/json\t"),
            Some(b"application/json\xff"),
            Some(b""),
            None,
        ]
        .into_iter()
        .filter(|content_type| {
            let (axum, kept) = judged(*content_type, "{}");
            kept != axum
        })
        .map(|content_type| content_type.map(String::from_utf8_lossy))
        .collect();
        assert!(
            differing.is_empty(),
            "media types judged unlike Json: {differing:?}"
        );
        for (text, _) in &cases {
            let (axum, kept) = judged(Some(b"application/json"), text);
            assert_eq!(kept, axum, "body refusal: {text}");
        }

        // The 64 KiB unescaped body is kept in the buffer that arrived, and
        // validation, bounding, and encoding copy none of its text.
        let content = "x".repeat(64 << 10);
        let body = json!({
            "model": "acme/a",
            "messages": [{"role": "user", "content": content}],
            "max_tokens": 16,
        });
        let arrived_text = Bytes::from(serde_json::to_vec(&body).expect("json"));
        let (parsed, allocated) =
            CountingAllocator::measure(|| RequestJson::parse(arrived_text.clone()));
        let parsed = parsed.expect("decodes");
        assert!(allocated < 4096, "keeping copies text: {allocated} bytes");
        assert!(
            std::ptr::eq(parsed.text().expect("kept").as_ptr(), arrived_text.as_ptr()),
            "the kept text is the arrived buffer"
        );
        let (checked, allocated) = CountingAllocator::measure(|| {
            typed_body::<GatewayChatCompletionsRequest>(Ok(JsonBody(parsed)))
        });
        let checked = checked.expect("valid");
        assert!(
            allocated < 4096,
            "validation copies text: {allocated} bytes"
        );
        assert!(std::ptr::eq(
            checked.text().expect("still kept").as_ptr(),
            arrived_text.as_ptr()
        ));
        let (bound, allocated) = CountingAllocator::measure(|| {
            usage_bound(GatewayOperation::ChatCompletions, &checked).expect("bounded")
        });
        assert_eq!(bound[0].quantity.as_str(), arrived_text.len().to_string());
        assert!(allocated < 4096, "bounding copies text: {allocated} bytes");
        let (encoded, allocated) = CountingAllocator::measure(|| {
            checked.to_json(Some("native-m"), None).expect("encodes")
        });
        assert!(
            allocated < encoded.len() + 1024,
            "encoding writes one buffer: {allocated} bytes for {}",
            encoded.len()
        );
        let mut expected = body;
        expected["model"] = json!("native-m");
        assert_eq!(encoded, serde_json::to_vec(&expected).expect("json"));
    }
}
