//! Adapter translation and HTTP dispatch tests against local mock providers.

use std::num::NonZeroU32;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};
use skald_providers::{MediaAnswer, OpenAiMediaRoute, UploadContent, UploadFile};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::{
    GATEWAY_JSON_MAX_BYTES, GatewayCallId, GatewayCallOutcome, GatewayOperation,
    GatewayUsageAmount, ProviderDeployment,
};
use wyrd_spec::ids::ModelId;

use super::{
    BuiltinEndpoints, HttpProviderDispatch, IngressDialect, MediaRequest, Prepared,
    UnsupportedRequest,
};
use crate::RequestJson;
use crate::credential::ProviderSecret;
use crate::engine::{
    AttemptResult, AttemptUsage, FailureClass, ProviderAttempt, ResponseBody, ResponseCapture,
    StreamEnd,
};
use skald_providers::EndpointPolicy;

/// Parsed JSON of a buffered answer body.
///
/// # Panics
///
/// Panics when the body is an event stream or not JSON.
fn parsed(body: &ResponseBody) -> Value {
    let ResponseBody::Json(raw) = body else {
        panic!("buffered body expected");
    };
    serde_json::from_str(raw.get()).expect("json body")
}

/// Deployment `dep` with `adapter` and `auth` JSON whose model list holds
/// only the native model of `model` (`deployment/native`).
///
/// # Panics
/// Panics when `model` is not an address or the fixture is not a valid
/// deployment.
fn deployment(model: &str, adapter: Value, auth: Value) -> ProviderDeployment {
    let (_, native) = model.split_once('/').expect("fixture model is an address");
    let mut value = json!({"name": "dep", "models": [native]});
    value["adapter"] = adapter;
    value["auth"] = auth;
    serde_json::from_value(value).expect("deployment")
}

/// The first model `deployment` lists: the model every fixture call targets.
///
/// # Panics
///
/// Panics when the fixture deployment lists no models.
fn model_of(deployment: &ProviderDeployment) -> &ModelId {
    &deployment.models.as_ref().expect("fixture lists its model")[0]
}

/// `body` as it arrives at ingress as compact text, which an object body
/// keeps undecoded.
///
/// # Panics
///
/// Panics when `body` does not serialize.
fn request(body: &Value) -> RequestJson {
    RequestJson::parse(serde_json::to_vec(body).expect("json").into()).expect("request decodes")
}

/// Prepares `body`, as it arrives at ingress, for the fixture model of
/// `deployment`.
///
/// The arrived body is leaked so the prepared request may borrow it for the
/// rest of the test.
///
/// # Errors
///
/// Returns the [`UnsupportedRequest`] of [`super::prepare`].
fn prepare<'a>(
    ingress: IngressDialect,
    operation: GatewayOperation,
    stream: bool,
    body: &Value,
    deployment: &'a ProviderDeployment,
    media: Option<&MediaRequest>,
) -> Result<Prepared<'a>, UnsupportedRequest> {
    super::prepare(
        ingress,
        operation,
        stream,
        Box::leak(Box::new(request(body))),
        deployment,
        model_of(deployment),
        media,
    )
}

/// The JSON a prepared native request sends upstream.
///
/// # Panics
///
/// Panics when `prepared` is a translated request.
fn native_json(prepared: &Prepared<'_>) -> Value {
    let Prepared::Native(body) = prepared else {
        panic!("native request expected, got {prepared:?}");
    };
    serde_json::to_value(body).expect("native body serializes")
}

/// Bearer authentication through credential `cred`.
fn bearer() -> Value {
    json!({"bearer": {"credential": "cred"}})
}

/// API-key header authentication through credential `cred`.
fn api_key(name: &str) -> Value {
    json!({"api_key_header": {"header": name, "credential": "cred"}})
}

/// Dispatch whose built-in endpoints all point at `server`, with loopback
/// permitted by the non-production endpoint policy.
fn dispatch(server: &MockServer) -> HttpProviderDispatch {
    let base = url::Url::parse(&server.uri()).expect("mock url");
    let mut openai = base.clone();
    openai.set_path("/v1");
    HttpProviderDispatch::new(
        EndpointPolicy::new(false),
        BuiltinEndpoints {
            openai: Some(openai),
            anthropic: Some(base.clone()),
            gemini: Some(base.clone()),
            vertex: Some(base.clone()),
            jev: Some(base),
        },
    )
    .expect("dispatch builds")
}

/// Runs one buffered chat attempt of `body` in `ingress` against
/// `deployment`.
async fn attempt(
    dispatch: &HttpProviderDispatch,
    ingress: IngressDialect,
    deployment: &ProviderDeployment,
    credential: Option<&str>,
    body: &Value,
) -> AttemptResult {
    attempt_mode(dispatch, ingress, deployment, credential, body, false).await
}

/// An empty charge on an unbounded process memory ledger, for attempts whose
/// retained bytes the test does not observe.
fn unbounded() -> ByteCharge {
    ByteLedger::new(u64::MAX).empty_charge()
}

/// Runs one chat attempt of `body` in `ingress` against `deployment`,
/// streamed when `stream` is set.
async fn attempt_mode(
    dispatch: &HttpProviderDispatch,
    ingress: IngressDialect,
    deployment: &ProviderDeployment,
    credential: Option<&str>,
    body: &Value,
    stream: bool,
) -> AttemptResult {
    let secret = credential.map(|value| ProviderSecret::new(value.to_owned().into()));
    let cancel = CancellationToken::new();
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::ChatCompletions,
            ingress,
            deployment,
            model: model_of(deployment),
            credential: secret.as_ref(),
            body: &request(body),
            media: None,
            batch: None,
            stream,
            capture: false,
            deadline: Instant::now() + Duration::from_secs(10),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// Streams one attempt and collects every relayed byte, then the terminal
/// result the relay reported once the upstream ended.
///
/// # Panics
///
/// Panics when the attempt does not open an event stream or the stream ends
/// unterminated.
async fn streamed(
    dispatch: &HttpProviderDispatch,
    ingress: IngressDialect,
    deployment: &ProviderDeployment,
    credential: &str,
    body: &Value,
) -> (Vec<u8>, StreamEnd) {
    let result = attempt_mode(dispatch, ingress, deployment, Some(credential), body, true).await;
    let (bytes, aborted, end) = collect(result).await;
    assert!(!aborted, "stream ends terminated");
    (bytes, end)
}

/// Normalized usage of a stream that ended successfully, `None` otherwise.
fn normalized(end: &StreamEnd) -> Option<Vec<GatewayUsageAmount>> {
    (end.outcome == GatewayCallOutcome::Succeeded)
        .then(|| end.usage.normalized.clone())
        .flatten()
}

/// Collects an opened event stream: every relayed byte, whether it ended
/// unterminated so the caller must abort, and the terminal result the relay
/// reported.
///
/// # Panics
///
/// Panics when `result` is not an event stream or the relay reports no end.
async fn collect(result: AttemptResult) -> (Vec<u8>, bool, StreamEnd) {
    let AttemptResult::Completed {
        body: ResponseBody::Events(mut events) | ResponseBody::MediaStream { mut events, .. },
        ..
    } = result
    else {
        panic!("event stream expected, got {result:?}");
    };
    let end = events.end.take().expect("end receiver");
    let mut bytes = Vec::new();
    let mut aborted = false;
    while let Some(frame) = events.recv().await {
        match frame {
            Ok(frame) => bytes.extend_from_slice(&frame),
            Err(_) => aborted = true,
        }
    }
    (
        bytes,
        aborted,
        end.await.expect("the relay reports its end"),
    )
}

/// Serves one streaming answer that sends `frame` and then holds the
/// connection open; the task reports whether the gateway closed it.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, read, or write.
async fn held_stream(frame: &'static str) -> (u16, JoinHandle<bool>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        // Read headers, then the declared body.
        loop {
            let read = socket.read(&mut buffer).await.expect("read");
            request.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(end) = text.find("\r\n\r\n") {
                let length = text[..end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().expect("length"))
                    })
                    .unwrap_or(0);
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{frame}\r\n",
            frame.len()
        );
        socket.write_all(head.as_bytes()).await.expect("write");
        // The connection stays open until the gateway drops it.
        matches!(socket.read(&mut buffer).await, Ok(0) | Err(_))
    });
    (port, upstream)
}

/// Mounts a server-sent event answer for `POST route`.
async fn events(server: &MockServer, route: &str, body: &str) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(server)
        .await;
}

/// Normalized input and output token usage.
fn tokens(input: u64, output: u64) -> Vec<GatewayUsageAmount> {
    let amount = |dimension: &str, quantity: u64| GatewayUsageAmount {
        dimension: dimension.to_owned(),
        unit: "tokens".to_owned(),
        quantity: Decimal::new(&quantity.to_string()).expect("decimal"),
    };
    vec![
        amount("input_tokens", input),
        amount("output_tokens", output),
    ]
}

/// Input and output totals followed by `(dimension, quantity)` subsets.
fn tokens_with(input: u64, output: u64, subsets: &[(&str, u64)]) -> Vec<GatewayUsageAmount> {
    let mut amounts = tokens(input, output);
    amounts.extend(
        subsets
            .iter()
            .map(|(dimension, quantity)| GatewayUsageAmount {
                dimension: (*dimension).to_owned(),
                unit: "tokens".to_owned(),
                quantity: Decimal::new(&quantity.to_string()).expect("decimal"),
            }),
    );
    amounts
}

/// Each wire's cached, cache-write, audio, and reasoning counts become
/// subset dimensions of the input and output totals they are part of; zero
/// or absent counts add none.
#[test]
fn provider_usage_details_become_subset_dimensions() {
    let cases = [
        (
            super::Wire::OpenAi,
            json!({"usage": {"prompt_tokens": 10, "completion_tokens": 6, "total_tokens": 16,
                "prompt_tokens_details": {"cached_tokens": 4, "audio_tokens": 0},
                "completion_tokens_details": {"reasoning_tokens": 3, "audio_tokens": 1}}}),
            tokens_with(
                10,
                6,
                &[
                    ("cache_read_input_tokens", 4),
                    ("reasoning_output_tokens", 3),
                    ("audio_output_tokens", 1),
                ],
            ),
        ),
        (
            super::Wire::OpenAi,
            json!({"usage": {"input_tokens": 8, "output_tokens": 5, "total_tokens": 13,
                "input_tokens_details": {"cached_tokens": 2},
                "output_tokens_details": {"reasoning_tokens": 4}}}),
            tokens_with(
                8,
                5,
                &[
                    ("cache_read_input_tokens", 2),
                    ("reasoning_output_tokens", 4),
                ],
            ),
        ),
        (
            super::Wire::Anthropic,
            json!({"usage": {"input_tokens": 1, "output_tokens": 2,
                "cache_read_input_tokens": 3, "cache_creation_input_tokens": 5}}),
            tokens_with(
                9,
                2,
                &[
                    ("cache_read_input_tokens", 3),
                    ("cache_write_input_tokens", 5),
                ],
            ),
        ),
        (
            super::Wire::Google,
            json!({"usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2,
                "thoughtsTokenCount": 1, "cachedContentTokenCount": 6}}),
            tokens_with(
                7,
                3,
                &[
                    ("cache_read_input_tokens", 6),
                    ("reasoning_output_tokens", 1),
                ],
            ),
        ),
        (
            super::Wire::OpenAi,
            json!({"usage": {"prompt_tokens": 2, "completion_tokens": 1, "total_tokens": 3}}),
            tokens(2, 1),
        ),
    ];
    for (wire, body, expected) in cases {
        assert_eq!(
            super::usage(wire, &body).normalized,
            Some(expected),
            "{body}"
        );
    }
}

/// Single JSON body the mock provider received.
async fn received(server: &MockServer) -> Value {
    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1, "exactly one upstream request");
    serde_json::from_slice(&requests[0].body).expect("json body")
}

/// Mounts a JSON answer for `POST route` requiring header `name: value`.
async fn answer(server: &MockServer, route: &str, name: &str, value: &str, body: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .and(header(name, value))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// An OpenAI-compatible deployment receives the caller body unchanged except
/// for the native model, authenticated only by the provider credential, and
/// its usage is normalized and kept canonically.
///
/// A large body with escapes and extension members reaches the provider
/// byte-identical apart from its model, serialized once into a buffer sized
/// up front that never grows and keeps little spare capacity.
#[tokio::test]
async fn compatible_passthrough_rewrites_model_and_uses_provider_credential() {
    let server = MockServer::start().await;
    let reply = json!({"id": "c1", "choices": [], "usage": {"total_tokens": 8, "prompt_tokens": 3, "completion_tokens": 5}});
    answer(
        &server,
        "/compat/chat/completions",
        "authorization",
        "Bearer sk-deepseek",
        reply.clone(),
    )
    .await;
    let target = deployment(
        "deepseek/deepseek-chat",
        json!({"openai_compatible": {"base_url": format!("{}/compat/", server.uri())}}),
        bearer(),
    );
    let body = json!({"model": "deepseek/deepseek-chat", "messages": [{"role": "user", "content": "hi"}], "thinking": {"type": "enabled"}});
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &target,
        Some("sk-deepseek"),
        &body,
    )
    .await;
    let AttemptResult::Completed {
        body: answer,
        usage,
        ..
    } = result
    else {
        panic!("completion expected, got {result:?}");
    };
    assert_eq!(parsed(&answer), reply);
    assert_eq!(
        usage,
        AttemptUsage {
            provider_usage_json: Some(
                r#"{"completion_tokens":5,"completion_tokens_details":null,"prompt_tokens":3,"prompt_tokens_details":null,"total_tokens":8}"#
                    .to_owned()
            ),
            normalized: Some(tokens(3, 5)),
        }
    );
    let mut expected = body;
    expected["model"] = json!("deepseek-chat");
    assert_eq!(received(&server).await, expected);
    let requests = server.received_requests().await.expect("recording");
    assert!(
        requests[0]
            .headers
            .keys()
            .all(|name| !name.as_str().starts_with("wyrd-")),
        "no gateway or caller headers reach the provider"
    );

    let extended = json!({
        "messages": [{"role": "user", "content": format!("{}\"\\\n☃\u{0}", "x".repeat(1 << 20))}],
        "model": "deepseek/deepseek-chat",
        "vendor": {"nested": [1, -2.5, u64::MAX, null, true, {}]},
    });
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &target,
        Some("sk-deepseek"),
        &extended,
    )
    .await;
    assert!(
        matches!(result, AttemptResult::Completed { .. }),
        "{result:?}"
    );
    let requests = server.received_requests().await.expect("recording");
    let mut expected = extended.clone();
    expected["model"] = json!("deepseek-chat");
    assert_eq!(
        String::from_utf8(requests[1].body.clone()).expect("utf-8 body"),
        serde_json::to_string(&expected).expect("serializes"),
        "only the model changes, escapes and extensions included"
    );
    let decoded = RequestJson::from(extended.clone());
    let arrived = request(&extended);
    assert!(arrived.text().is_some(), "compact object text is kept");
    for (model, body) in [Some("deepseek-chat"), None]
        .into_iter()
        .flat_map(|model| [(model, &decoded), (model, &arrived)])
    {
        let native = super::NativeBody { body, model };
        let json = native.to_json().expect("serializes");
        assert_eq!(json, serde_json::to_vec(&native).expect("serializes"));
        if body.text().is_none() {
            assert_eq!(
                json.capacity(),
                skald_providers::RequestBody::from(native).len_hint(),
                "the body serializes into its up-front buffer without growing"
            );
        }
        assert!(
            json.capacity() <= json.len() + json.len() / 16,
            "{}",
            json.capacity()
        );
    }
}

/// Native preparation borrows the caller's body in planning and at dispatch.
///
/// Preparing a native body for two deployments shares the caller's one JSON
/// object rather than copying it, yet each upstream request carries its own
/// deployment's model in the caller's member position with every other
/// member byte-identical, a body without a model gains one, and the caller's
/// body is never changed between attempts. A non-object body is still
/// refused before dispatch.
///
/// # Panics
///
/// Panics when a prepared body is copied or an upstream request differs.
#[tokio::test]
async fn request_preparation_avoids_duplicate_body_materialization() {
    let server = MockServer::start().await;
    let reply = json!({"id": "c1", "choices": []});
    for route in ["/first/chat/completions", "/second/chat/completions"] {
        answer(&server, route, "authorization", "Bearer sk", reply.clone()).await;
    }
    let target = |model: &str, route: &str| {
        deployment(
            model,
            json!({"openai_compatible": {"base_url": format!("{}/{route}/", server.uri())}}),
            bearer(),
        )
    };
    let first = target("acme/first-model", "first");
    let second = target("acme/second-model", "second");
    let body = json!({
        "stream": false,
        "model": "acme/requested",
        "messages": [{"role": "user", "content": "x".repeat(64 * 1024)}],
        "metadata": {"nested": [1, {"deep": true}]},
    });
    let caller = body.clone();
    let object = body.as_object().expect("object body");
    let arrived = request(&body);
    assert!(arrived.text().is_some(), "compact object text is kept");

    for (deployment, native) in [(&first, "first-model"), (&second, "second-model")] {
        let prepared = super::prepare(
            IngressDialect::OpenAi,
            GatewayOperation::ChatCompletions,
            false,
            &arrived,
            deployment,
            model_of(deployment),
            None,
        )
        .expect("a native body is representable");
        let Prepared::Native(native_body) = &prepared else {
            panic!("native request expected, got {prepared:?}");
        };
        assert!(
            std::ptr::eq(native_body.body, std::ptr::from_ref(&arrived)),
            "preparation borrows the caller's body"
        );
        let mut expected = object.clone();
        expected.insert("model".to_owned(), json!(native));
        assert_eq!(
            serde_json::to_string(native_body).expect("serializes"),
            serde_json::to_string(&expected).expect("serializes"),
            "only the model changes, in place"
        );
    }

    let modelless = request(&json!({"input": "hi"}));
    let applied = super::NativeBody {
        body: &modelless,
        model: Some("first-model"),
    };
    assert_eq!(
        serde_json::to_string(&applied).expect("serializes"),
        r#"{"input":"hi","model":"first-model"}"#,
        "an absent model follows the caller's members"
    );

    let refusal = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::ChatCompletions,
        false,
        &json!(["not", "an", "object"]),
        &first,
        None,
    )
    .expect_err("a non-object body is refused");
    assert_eq!(refusal.field, "body", "{refusal}");

    let dispatch = dispatch(&server);
    for deployment in [&first, &second] {
        let result = attempt(
            &dispatch,
            IngressDialect::OpenAi,
            deployment,
            Some("sk"),
            &body,
        )
        .await;
        let AttemptResult::Completed { body: answer, .. } = result else {
            panic!("completion expected, got {result:?}");
        };
        assert_eq!(parsed(&answer), reply);
    }
    assert_eq!(body, caller, "attempts never change the caller's body");
    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 2, "one upstream request per attempt");
    for (request, native) in requests.iter().zip(["first-model", "second-model"]) {
        let mut expected = caller.clone();
        expected["model"] = json!(native);
        assert_eq!(
            serde_json::from_slice::<Value>(&request.body).expect("json body"),
            expected
        );
    }
}

/// Credential scrubbing of a captured answer edits it in place.
///
/// Secret-free strings keep their allocations, a string or key holding the
/// secret loses every occurrence, and a short or encoded secret is still
/// judged as before.
///
/// # Panics
///
/// Panics when secret-free content is reallocated or a secret survives.
#[test]
fn capture_scrubbing_rebuilds_only_secret_holding_content() {
    let secret = "sk-scrub-secret";
    let value = json!({
        "id": "chatcmpl-1",
        "choices": [{"message": {"content": "x".repeat(4096)}}],
        "echo": format!("key={secret};again={secret}"),
        format!("{secret}-key"): "named",
    });
    let content = value["choices"][0]["message"]["content"]
        .as_str()
        .expect("content")
        .as_ptr();
    let scrubbed = super::without_secret(value, secret);
    assert_eq!(
        scrubbed["choices"][0]["message"]["content"]
            .as_str()
            .expect("content")
            .as_ptr(),
        content,
        "secret-free content keeps its allocation"
    );
    assert_eq!(scrubbed["echo"], "key=;again=");
    assert_eq!(scrubbed["-key"], "named");
    assert!(!scrubbed.to_string().contains(secret), "{scrubbed}");
    assert!(!super::holds_encoded_secret(&scrubbed, secret));
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{secret}!"));
    assert!(super::holds_encoded_secret(
        &json!({"b64": encoded}),
        secret
    ));
    assert!(!super::holds_encoded_secret(&json!(["c2stc2"]), secret));
}

/// Noncanonical native answer bytes reach the caller unchanged.
#[tokio::test]
async fn native_answer_bytes_are_preserved() {
    let server = MockServer::start().await;
    let reply = "{ \"id\" : \"c1\",\"choices\":[ ],\"x\":\"\\u00e9\", \"usage\":{\"prompt_tokens\":3,\"completion_tokens\":5} }";
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(reply))
        .mount(&server)
        .await;
    let openai = deployment("openai/gpt-5", json!("openai"), bearer());
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &openai,
        Some("sk"),
        &json!({"model": "m", "messages": []}),
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(body),
        ..
    } = result
    else {
        panic!("buffered completion expected, got {result:?}");
    };
    assert_eq!(body.get(), reply);
}

/// Native Anthropic, Gemini, and Vertex bodies pass through to their own
/// adapter with that adapter's route and authentication.
#[tokio::test]
async fn native_dialects_pass_through_with_adapter_routes_and_auth() {
    let server = MockServer::start().await;
    let messages = json!({"id": "m1", "type": "message", "role": "assistant", "content": [], "usage": {"input_tokens": 2, "output_tokens": 1, "cache_read_input_tokens": 4}});
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-ant"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(messages.clone()))
        .mount(&server)
        .await;
    let google = json!({"candidates": [], "usageMetadata": {"promptTokenCount": 7, "candidatesTokenCount": 2, "thoughtsTokenCount": 1}});
    answer(
        &server,
        "/v1beta/models/gemini-2.5-flash:generateContent",
        "x-goog-api-key",
        "g-key",
        google.clone(),
    )
    .await;
    answer(
        &server,
        "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-2.5-pro:generateContent",
        "authorization",
        "Bearer ya29",
        google.clone(),
    )
    .await;
    let dispatch = dispatch(&server);
    let anthropic = deployment(
        "anthropic/claude-sonnet-5",
        json!("anthropic"),
        api_key("x-api-key"),
    );
    let body = json!({"model": "claude", "max_tokens": 10, "messages": [], "vendor": 1});
    let result = attempt(
        &dispatch,
        IngressDialect::AnthropicMessages,
        &anthropic,
        Some("sk-ant"),
        &body,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Completed { body, usage, .. } if parsed(body) == messages && usage.normalized == Some(tokens_with(6, 1, &[("cache_read_input_tokens", 4)]))),
        "{result:?}"
    );

    let gemini = deployment(
        "gemini/gemini-2.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    );
    let native = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
    let result = attempt(
        &dispatch,
        IngressDialect::GeminiGenerateContent,
        &gemini,
        Some("g-key"),
        &native,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Completed { body, usage, .. } if parsed(body) == google && usage.normalized == Some(tokens_with(7, 3, &[("reasoning_output_tokens", 1)]))),
        "{result:?}"
    );

    let vertex = deployment(
        "vertex/gemini-2.5-pro",
        json!({"vertex": {"project": "acme", "location": "us-central1"}}),
        bearer(),
    );
    let result = attempt(
        &dispatch,
        IngressDialect::VertexGenerateContent,
        &vertex,
        Some("ya29"),
        &native,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Completed { .. }),
        "{result:?}"
    );
    let bodies: Vec<Value> = server
        .received_requests()
        .await
        .expect("recording")
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("json"))
        .collect();
    assert_eq!(bodies[0]["model"], "claude-sonnet-5");
    assert_eq!(bodies[0]["vendor"], 1);
    assert_eq!(bodies[1..], [native.clone(), native]);
}

/// `OpenAI` Chat Completions ingress translates to Anthropic Messages and the
/// answer translates back, including tool calls and cache usage.
#[tokio::test]
async fn openai_chat_translates_to_anthropic_and_back() {
    let server = MockServer::start().await;
    answer(&server, "/v1/messages", "x-api-key", "sk-ant", json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5",
        "content": [{"type": "text", "text": "Checking."}, {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Oslo"}}],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 2}
    })).await;
    let target = deployment(
        "anthropic/claude-sonnet-5",
        json!("anthropic"),
        api_key("x-api-key"),
    );
    let body = json!({
        "model": "anthropic/claude-sonnet-5", "max_completion_tokens": 256, "temperature": 0.5, "stop": "END", "user": "u1",
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": [{"type": "text", "text": "Weather?"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBO"}}]},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
            {"role": "user", "content": "And tomorrow?"}
        ],
        "tools": [{"type": "function", "function": {"name": "weather", "parameters": {"type": "object"}}}],
        "tool_choice": "auto", "parallel_tool_calls": false
    });
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &target,
        Some("sk-ant"),
        &body,
    )
    .await;
    assert_eq!(
        received(&server).await,
        json!({
            "model": "claude-sonnet-5", "max_tokens": 256, "temperature": 0.5, "stop_sequences": ["END"], "metadata": {"user_id": "u1"},
            "system": "Be brief.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Weather?"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBO"}}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "weather", "input": {"city": "Oslo"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "sunny"}, {"type": "text", "text": "And tomorrow?"}]}
            ],
            "tools": [{"name": "weather", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true}
        })
    );
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("translated completion expected, got {result:?}");
    };
    let body = parsed(&body);
    assert_eq!(body["id"], "msg_1");
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["model"], "claude-sonnet-5");
    assert_eq!(
        body["choices"],
        json!([{"index": 0, "finish_reason": "tool_calls", "logprobs": null, "message": {
            "role": "assistant", "content": "Checking.",
            "tool_calls": [{"id": "toolu_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}]
        }}])
    );
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16, "prompt_tokens_details": {"audio_tokens": 0, "cached_tokens": 2}, "completion_tokens_details": null})
    );
    assert_eq!(
        usage.normalized,
        Some(tokens_with(12, 4, &[("cache_read_input_tokens", 2)]))
    );
}

/// `OpenAI` Chat Completions ingress translates to Gemini `GenerateContent`,
/// and a camelCase answer with thought parts and extra envelope members
/// translates back to one choice per candidate.
#[tokio::test]
async fn openai_chat_translates_to_gemini_and_back() {
    let server = MockServer::start().await;
    answer(&server, "/v1beta/models/gemini-2.5-flash:generateContent", "x-goog-api-key", "g-key", json!({
        "candidates": [
            {"content": {"role": "model", "parts": [{"text": "hmm", "thought": true}, {"text": "Sunny"}]}, "finishReason": "STOP", "index": 0},
            {"content": {"role": "model", "parts": [{"functionCall": {"name": "weather", "args": {"city": "Oslo"}}}]}, "finishReason": "STOP", "index": 1}
        ],
        "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 4, "totalTokenCount": 16, "thoughtsTokenCount": 2, "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 10}]},
        "modelVersion": "gemini-2.5-flash", "responseId": "r1"
    })).await;
    let target = deployment(
        "gemini/gemini-2.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    );
    let body = json!({
        "model": "gemini/gemini-2.5-flash", "n": 2, "max_tokens": 64, "response_format": {"type": "json_object"},
        "messages": [
            {"role": "developer", "content": "Be brief."},
            {"role": "user", "content": "Weather?"},
            {"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "{\"temp\":20}"}
        ],
        "tools": [{"type": "function", "function": {"name": "weather", "parameters": {"type": "object"}}}],
        "tool_choice": {"type": "function", "function": {"name": "weather"}}
    });
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &target,
        Some("g-key"),
        &body,
    )
    .await;
    assert_eq!(
        received(&server).await,
        json!({
            "contents": [
                {"role": "user", "parts": [{"text": "Weather?"}]},
                {"role": "model", "parts": [{"function_call": {"name": "weather", "args": {"city": "Oslo"}}}]},
                {"role": "user", "parts": [{"function_response": {"name": "weather", "response": {"temp": 20}}}]}
            ],
            "system_instruction": {"role": "user", "parts": [{"text": "Be brief."}]},
            "tools": [{"function_declarations": [{"name": "weather", "parameters_json_schema": {"type": "object"}}]}],
            "tool_config": {"function_calling_config": {"mode": "ANY", "allowed_function_names": ["weather"]}},
            "generation_config": {"candidate_count": 2, "max_output_tokens": 64, "response_mime_type": "application/json"}
        })
    );
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("translated completion expected, got {result:?}");
    };
    let body = parsed(&body);
    assert_eq!(body["id"], "chatcmpl-00000000000000000000000000000abc");
    assert_eq!(
        body["choices"],
        json!([
            {"index": 0, "finish_reason": "stop", "logprobs": null, "message": {"role": "assistant", "content": "Sunny"}},
            {"index": 1, "finish_reason": "tool_calls", "logprobs": null, "message": {"role": "assistant", "tool_calls": [
                {"id": "call_1_0", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}
            ]}}
        ])
    );
    assert_eq!(body["usage"]["completion_tokens"], 6);
    assert_eq!(
        body["usage"]["completion_tokens_details"]["reasoning_tokens"],
        2
    );
    assert_eq!(
        usage.normalized,
        Some(tokens_with(10, 6, &[("reasoning_output_tokens", 2)]))
    );
}

/// Compatible, Anthropic, and Gemini deployments of one model each.
fn targets() -> [ProviderDeployment; 3] {
    [
        deployment(
            "acme/m",
            json!({"openai_compatible": {"base_url": "https://acme.example/v1"}}),
            bearer(),
        ),
        deployment("anthropic/claude", json!("anthropic"), bearer()),
        deployment("gemini/flash", json!("gemini"), bearer()),
    ]
}

/// Chat features a translated deployment cannot represent faithfully are
/// rejected by preparation, naming the member, instead of being dropped or
/// approximated.
#[test]
fn unrepresentable_chat_features_are_rejected_with_the_offending_member() {
    let [compatible, anthropic, gemini] = targets();
    let image = json!([{"type": "image_url", "image_url": {"url": "https://x.example/a.png"}}]);
    let audio = json!([{"type": "input_audio", "input_audio": {"data": "AA", "format": "wav"}}]);
    let cases = [
        (&compatible, json!({"stream": true}), "stream"),
        (&anthropic, json!({"n": 2}), "n"),
        (
            &anthropic,
            json!({"max_tokens": null}),
            "max_completion_tokens",
        ),
        (&anthropic, json!({"temperature": 1.5}), "temperature"),
        (&anthropic, json!({"logprobs": true}), "logprobs"),
        (&anthropic, json!({"vendor_flag": true}), "vendor_flag"),
        (
            &anthropic,
            json!({"messages": [{"role": "user", "content": "a"}, {"role": "system", "content": "late"}]}),
            "messages[1].role",
        ),
        (
            &anthropic,
            json!({"messages": [{"role": "user", "name": "bob", "content": "a"}]}),
            "messages[0].name",
        ),
        (&gemini, json!({"user": "u"}), "user"),
        (
            &gemini,
            json!({"messages": [{"role": "user", "content": image}]}),
            "messages[0].content[0].image_url.url",
        ),
        (
            &gemini,
            json!({"messages": [{"role": "user", "content": audio}]}),
            "messages[0].content[0]",
        ),
        (
            &gemini,
            json!({"messages": [{"role": "tool", "tool_call_id": "nope", "content": "x"}]}),
            "messages[0].tool_call_id",
        ),
    ];
    for (target, extra, field) in cases {
        let mut body =
            json!({"model": "m", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]});
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        let error = prepare(
            IngressDialect::OpenAi,
            GatewayOperation::ChatCompletions,
            false,
            &body,
            target,
            None,
        )
        .expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
}

/// Undeclared operations and native bodies for a different dialect are
/// rejected, while supported `OpenAI` routes pass through with the native
/// model.
#[test]
fn operations_and_dialects_are_matched_to_the_adapter() {
    let [compatible, anthropic, gemini] = targets();
    let cases = [
        (
            IngressDialect::OpenAi,
            GatewayOperation::Embeddings,
            &anthropic,
            "operation",
        ),
        (
            IngressDialect::OpenAi,
            GatewayOperation::Images,
            &compatible,
            "operation",
        ),
        (
            IngressDialect::AnthropicMessages,
            GatewayOperation::ChatCompletions,
            &gemini,
            "body",
        ),
        (
            IngressDialect::GeminiGenerateContent,
            GatewayOperation::ChatCompletions,
            &compatible,
            "body",
        ),
    ];
    for (ingress, operation, target, field) in cases {
        let error = prepare(
            ingress,
            operation,
            false,
            &json!({"model": "m"}),
            target,
            None,
        )
        .expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
    let body = json!({"model": "acme/m", "input": "hi"});
    let embeddings = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::Embeddings,
        false,
        &body,
        &compatible,
        None,
    )
    .expect("compatible embeddings pass through");
    assert_eq!(
        native_json(&embeddings),
        json!({"model": "m", "input": "hi"})
    );
}

/// Provider refusals keep native bodies and statuses, translated refusals use
/// the `OpenAI` error envelope, an untranslatable answer is a rejection, and a
/// missing credential, an authentication style the adapter does not take, or
/// a blocked compatible base URL never dispatches.
#[tokio::test]
async fn refusals_and_untranslatable_answers_fail_explicitly() {
    let server = MockServer::start().await;
    let limited = json!({"error": {"message": "slow down", "type": "rate_limit"}});
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_json(limited.clone()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-bad"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"type": "error", "error": {"type": "invalid_request_error", "message": "bad image"}}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "sk-good"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "m", "type": "message", "role": "assistant", "model": "c", "content": [],
            "stop_reason": "pause_turn", "usage": {"input_tokens": 3, "output_tokens": 0}
        })))
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let chat =
        json!({"model": "m", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]});

    let openai = deployment("openai/gpt-5", json!("openai"), bearer());
    let result = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &openai,
        Some("sk"),
        &chat,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Refused { class: FailureClass::Upstream, status: 429, body, usage } if *body == limited && *usage == AttemptUsage::default()),
        "{result:?}"
    );

    let anthropic = deployment("anthropic/claude", json!("anthropic"), api_key("x-api-key"));
    let result = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &anthropic,
        Some("sk-bad"),
        &chat,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Refused { class: FailureClass::Rejected, status: 400, body, usage } if *body == json!({"error": {"message": "bad image", "type": "invalid_request_error", "param": null, "code": null}}) && *usage == AttemptUsage::default()),
        "{result:?}"
    );

    let result = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &anthropic,
        Some("sk-good"),
        &chat,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Failed { class: FailureClass::Rejected, usage } if usage.normalized == Some(tokens(3, 0))),
        "{result:?}"
    );

    let before = server.received_requests().await.expect("recording").len();
    let bearer_anthropic = deployment("anthropic/claude", json!("anthropic"), bearer());
    let metadata = deployment(
        "acme/m",
        json!({"openai_compatible": {"base_url": "http://169.254.169.254/v1"}}),
        bearer(),
    );
    for (target, credential) in [
        (&anthropic, None),
        (&bearer_anthropic, Some("sk-good")),
        (&metadata, Some("sk")),
    ] {
        let result = attempt(&dispatch, IngressDialect::OpenAi, target, credential, &chat).await;
        assert!(
            matches!(&result, AttemptResult::Failed { class: FailureClass::BeforeDispatch, usage } if *usage == AttemptUsage::default()),
            "{result:?}"
        );
    }
    assert_eq!(
        server.received_requests().await.expect("recording").len(),
        before
    );
}

/// Native `OpenAI`, Anthropic, Gemini, and Vertex streams relay upstream bytes
/// unchanged through a bounded channel and report the usage their events
/// carry once the upstream ends.
#[tokio::test]
async fn native_streams_relay_bytes_and_usage() {
    let server = MockServer::start().await;
    let openai_events = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":5,\"total_tokens\":8}}\n\ndata: [DONE]\n\n";
    events(&server, "/v1/chat/completions", openai_events).await;
    let anthropic_events = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    events(&server, "/v1/messages", anthropic_events).await;
    let google_events = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":7,\"candidatesTokenCount\":2}}\r\n\r\n";
    events(
        &server,
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        google_events,
    )
    .await;
    events(
        &server,
        "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent",
        google_events,
    )
    .await;
    let dispatch = dispatch(&server);
    let native = json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]});
    let cases = [
        (
            IngressDialect::OpenAi,
            deployment("openai/gpt-5", json!("openai"), bearer()),
            json!({"model": "m", "messages": [], "stream": true}),
            openai_events,
            tokens(3, 5),
        ),
        (
            IngressDialect::AnthropicMessages,
            deployment(
                "anthropic/claude-sonnet-5",
                json!("anthropic"),
                api_key("x-api-key"),
            ),
            json!({"model": "c", "max_tokens": 5, "messages": [], "stream": true}),
            anthropic_events,
            tokens(4, 6),
        ),
        (
            IngressDialect::GeminiGenerateContent,
            deployment(
                "gemini/gemini-2.5-flash",
                json!("gemini"),
                api_key("x-goog-api-key"),
            ),
            native.clone(),
            google_events,
            tokens(7, 2),
        ),
        (
            IngressDialect::VertexGenerateContent,
            deployment(
                "vertex/gemini-2.5-pro",
                json!({"vertex": {"project": "acme", "location": "us-central1"}}),
                bearer(),
            ),
            native,
            google_events,
            tokens(7, 2),
        ),
    ];
    for (ingress, target, body, expected, usage) in cases {
        let (bytes, end) = streamed(&dispatch, ingress, &target, "key", &body).await;
        assert_eq!(String::from_utf8(bytes).expect("utf-8"), expected);
        assert_eq!(normalized(&end), Some(usage));
        assert_eq!(end.capture, None, "unselected content is not kept");
    }
    let requests = server.received_requests().await.expect("recording");
    assert!(
        requests[2..]
            .iter()
            .all(|request| request.url.query() == Some("alt=sse")),
        "Google streams request server-sent events"
    );

    let responses_events = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":2,\"output_tokens\":4,\"total_tokens\":6}}}\n\n";
    events(&server, "/v1/responses", responses_events).await;
    let (bytes, aborted, end) = open_stream(
        &dispatch,
        GatewayOperation::Responses,
        IngressDialect::OpenAi,
        deployment("openai/gpt-5", json!("openai"), bearer()),
        json!({"model": "m", "input": "hi", "tools": [{"type": "function", "name": "f", "parameters": {}}], "stream": true}),
        later(),
        CancellationToken::new(),
    )
    .await;
    assert!(
        !aborted,
        "response.completed terminates the Responses stream"
    );
    assert_eq!(String::from_utf8(bytes).expect("utf-8"), responses_events);
    assert_eq!(normalized(&end), Some(tokens(2, 4)));
    assert_eq!(
        received_nth(&server, 4).await["tools"][0]["name"],
        "f",
        "Responses tools pass through unchanged"
    );
}

/// Embeddings pass a batch through unchanged, so per-item order, dimensions,
/// and encoding reach the provider as submitted and its ordered answer returns
/// byte for byte with input-token usage; malformed, empty, oversized,
/// zero-dimension, unknown-encoding, and streamed requests are rejected before
/// dispatch.
///
/// # Panics
///
/// Panics when a batch is reordered or altered, usage is lost, or an invalid
/// request reaches the provider or is rejected under the wrong member.
#[tokio::test]
async fn embeddings_preserve_batches_and_reject_invalid_requests() {
    let server = MockServer::start().await;
    let answer = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1,0.2]},{"object":"embedding","index":1,"embedding":[0.3,0.4]}],"model":"m","usage":{"prompt_tokens":5,"total_tokens":5}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer, "application/json"))
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/text-embedding-3-small", json!("openai"), bearer());
    let secret = ProviderSecret::new("key".to_owned().into());
    let cancel = CancellationToken::new();
    let body = json!({"model": "openai/text-embedding-3-small", "input": ["second", "first"], "dimensions": 2, "encoding_format": "float"});
    let result = dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::Embeddings,
            ingress: IngressDialect::OpenAi,
            deployment: &target,
            model: model_of(&target),
            credential: Some(&secret),
            body: &request(&body),
            media: None,
            batch: None,
            stream: false,
            capture: false,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(raw),
        usage,
        ..
    } = result
    else {
        panic!("embeddings complete: {result:?}");
    };
    assert_eq!(raw.get(), answer, "the ordered answer returns unchanged");
    let mut input_only = tokens(5, 0);
    input_only.truncate(1);
    assert_eq!(usage.normalized, Some(input_only));
    assert_eq!(
        received(&server).await,
        json!({"model": "text-embedding-3-small", "input": ["second", "first"], "dimensions": 2, "encoding_format": "float"})
    );

    let oversized = vec!["x"; 2049];
    for (request, stream, field) in [
        (json!({"model": "m", "input": 7}), false, "body"),
        (json!({"model": "m", "input": []}), false, "input"),
        (json!({"model": "m", "input": ["a", ""]}), false, "input"),
        (json!({"model": "m", "input": oversized}), false, "input"),
        (
            json!({"model": "m", "input": "a", "dimensions": 0}),
            false,
            "dimensions",
        ),
        (
            json!({"model": "m", "input": "a", "encoding_format": "int8"}),
            false,
            "encoding_format",
        ),
        (
            json!({"model": "m", "input": "a", "stream": true}),
            true,
            "stream",
        ),
    ] {
        let error = prepare(
            IngressDialect::OpenAi,
            GatewayOperation::Embeddings,
            stream,
            &request,
            &target,
            None,
        )
        .expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
}

/// Decodes the `data:` payloads of relayed frames.
fn payloads(bytes: &[u8]) -> Vec<String> {
    String::from_utf8(bytes.to_vec())
        .expect("utf-8")
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("data: "))
        .map(str::to_owned)
        .collect()
}

/// A translated Gemini stream relays only the candidates the caller asked
/// for: a candidate index at or beyond the requested `n` is a provider
/// protocol failure, so a provider cannot make the relay remember an
/// unbounded set of choices.
///
/// # Panics
///
/// Panics when the out-of-range candidate is relayed or the stream does not
/// end as an upstream failure.
#[tokio::test]
async fn a_gemini_candidate_beyond_the_requested_count_fails_the_stream() {
    let requested = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Sun\"}]},\"index\":1}]}\r\n\r\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ny\"}]},\"finishReason\":\"STOP\",\"index\":0},{\"content\":{\"role\":\"model\",\"parts\":[]},\"finishReason\":\"STOP\",\"index\":1}]}\r\n\r\n",
    );
    let rogue = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"rogue\"}]},\"index\":2}]}\r\n\r\n";
    let gemini = deployment(
        "gemini/gemini-2.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    );
    let chat = json!({"model": "m", "n": 2, "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let mut relayed = Vec::new();
    for answer in [requested.to_owned(), format!("{rogue}{requested}")] {
        let server = MockServer::start().await;
        events(
            &server,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            &answer,
        )
        .await;
        let result = attempt_mode(
            &dispatch(&server),
            IngressDialect::OpenAi,
            &gemini,
            Some("key"),
            &chat,
            true,
        )
        .await;
        let (bytes, _, end) = collect(result).await;
        relayed.push((String::from_utf8(bytes).expect("utf-8 frames"), end.outcome));
    }
    let (within, outcome) = &relayed[0];
    assert!(
        within.contains("\"index\":1"),
        "the second requested choice relays: {within}"
    );
    assert_eq!(*outcome, GatewayCallOutcome::Succeeded);
    let (beyond, outcome) = &relayed[1];
    assert!(
        !beyond.contains("rogue"),
        "an unrequested choice is not relayed: {beyond}"
    );
    assert_eq!(*outcome, GatewayCallOutcome::Failed);
}

/// Translated Anthropic and Gemini streams become `OpenAI` chat completion
/// chunks ending in an optional usage chunk and `[DONE]`, and report usage.
#[tokio::test]
async fn translated_streams_become_chat_completion_chunks() {
    let server = MockServer::start().await;
    events(&server, "/v1/messages", concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )).await;
    events(&server, "/v1beta/models/gemini-2.5-flash:streamGenerateContent", concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Sun\"}]},\"index\":0}]}\r\n\r\n",
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ny\"}]},\"finishReason\":\"STOP\",\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":8,\"candidatesTokenCount\":2}}\r\n\r\n",
    )).await;
    let dispatch = dispatch(&server);
    let anthropic = deployment(
        "anthropic/claude-sonnet-5",
        json!("anthropic"),
        api_key("x-api-key"),
    );
    let gemini = deployment(
        "gemini/gemini-2.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    );
    let chat = |usage: bool| json!({"model": "m", "max_tokens": 5, "stream": true, "stream_options": {"include_usage": usage}, "messages": [{"role": "user", "content": "hi"}]});
    let summary = |bytes: &[u8]| {
        let mut frames = payloads(bytes);
        assert_eq!(frames.pop().as_deref(), Some("[DONE]"));
        frames
            .iter()
            .map(|frame| serde_json::from_str::<Value>(frame).expect("chunk"))
            .collect::<Vec<_>>()
    };

    let (bytes, end) = streamed(
        &dispatch,
        IngressDialect::OpenAi,
        &anthropic,
        "key",
        &chat(true),
    )
    .await;
    let chunks = summary(&bytes);
    assert!(chunks.iter().all(|chunk| chunk["id"] == "msg_1"
        && chunk["object"] == "chat.completion.chunk"
        && chunk["model"] == "claude-sonnet-5"));
    let deltas: Vec<Value> = chunks[..chunks.len() - 1]
        .iter()
        .map(|chunk| chunk["choices"][0].clone())
        .collect();
    assert_eq!(
        deltas,
        [
            json!({"index": 0, "delta": {"role": "assistant"}, "finish_reason": null, "logprobs": null}),
            json!({"index": 0, "delta": {"content": "Hel"}, "finish_reason": null, "logprobs": null}),
            json!({"index": 0, "delta": {"content": "lo"}, "finish_reason": null, "logprobs": null}),
            json!({"index": 0, "delta": {}, "finish_reason": "stop", "logprobs": null}),
        ]
    );
    assert_eq!(chunks[4]["choices"], json!([]));
    assert_eq!(chunks[4]["usage"]["prompt_tokens"], 10);
    assert_eq!(chunks[4]["usage"]["completion_tokens"], 5);
    assert_eq!(normalized(&end), Some(tokens(10, 5)));
    assert_eq!(received_nth(&server, 0).await["stream"], true);

    let (bytes, end) = streamed(
        &dispatch,
        IngressDialect::OpenAi,
        &gemini,
        "g-key",
        &chat(false),
    )
    .await;
    let chunks = summary(&bytes);
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk["choices"][0].clone())
            .collect::<Vec<_>>(),
        [
            json!({"index": 0, "delta": {"role": "assistant", "content": "Sun"}, "finish_reason": null, "logprobs": null}),
            json!({"index": 0, "delta": {"content": "ny"}, "finish_reason": "stop", "logprobs": null}),
        ],
        "no usage chunk unless requested"
    );
    assert_eq!(chunks[0]["id"], "chatcmpl-00000000000000000000000000000abc");
    assert_eq!(normalized(&end), Some(tokens(8, 2)));
}

/// JSON body of the `index`th request the mock provider received.
async fn received_nth(server: &MockServer, index: usize) -> Value {
    let requests = server.received_requests().await.expect("recording");
    serde_json::from_slice(&requests[index].body).expect("json body")
}

/// An untranslatable or malformed event ends either translated stream with the
/// `OpenAI` error frame and `[DONE]`, and the attempt's usage stays unknown.
///
/// # Panics
///
/// Panics when a stream succeeds, lacks the terminal error, or reports usage.
#[tokio::test]
async fn untranslatable_stream_event_closes_without_usage() {
    let server = MockServer::start().await;
    events(&server, "/v1/messages", concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    )).await;
    events(&server, "/v1beta/models/m:streamGenerateContent", "data: {\"cand\n\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"h\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1}}\n\n").await;
    let dispatch = dispatch(&server);
    let body = json!({"model": "m", "max_tokens": 5, "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    for (adapter, header) in [("anthropic", "x-api-key"), ("gemini", "x-goog-api-key")] {
        let target = deployment("dep/m", json!(adapter), api_key(header));
        let (bytes, end) = streamed(&dispatch, IngressDialect::OpenAi, &target, "key", &body).await;
        let frames = payloads(&bytes);
        assert_eq!(frames.last().map(String::as_str), Some("[DONE]"));
        let error: Value = serde_json::from_str(&frames[frames.len() - 2]).expect("error frame");
        assert_eq!(
            error["error"]["code"],
            "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE"
        );
        assert_eq!(
            (end.outcome, end.usage),
            (GatewayCallOutcome::Failed, AttemptUsage::default())
        );
    }
}

/// Streamed chat frame every abnormal-stop fixture sends before stopping.
const CHAT_FRAME: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";

/// Dispatches one streaming attempt through `dispatch` and collects its bytes,
/// whether it aborted, and its usage.
///
/// # Panics
///
/// Panics when the attempt does not open a stream.
async fn open_stream(
    dispatch: &HttpProviderDispatch,
    operation: GatewayOperation,
    ingress: IngressDialect,
    deployment: ProviderDeployment,
    body: Value,
    deadline: Instant,
    cancel: CancellationToken,
) -> (Vec<u8>, bool, StreamEnd) {
    let secret = ProviderSecret::new("key".to_owned().into());
    let result = dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation,
            ingress,
            deployment: &deployment,
            model: model_of(&deployment),
            credential: Some(&secret),
            body: &request(&body),
            media: None,
            batch: None,
            stream: true,
            capture: false,
            deadline,
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await;
    collect(result).await
}

/// Streaming chat request body.
fn chat_stream() -> Value {
    json!({"model": "m", "messages": [], "stream": true})
}

/// A deadline no abnormal-stop fixture reaches.
fn later() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

/// Truncation at an event boundary appends the ingress protocol's terminal
/// error: the `OpenAI` error frame and `[DONE]` for Chat Completions, and an
/// `error` event for Responses and Anthropic. Usage stays unknown.
///
/// # Panics
///
/// Panics when a truncated stream aborts, reports usage, or ends without its
/// exact terminal error.
#[tokio::test]
async fn truncation_at_an_event_boundary_ends_in_the_terminal_error() {
    let server = MockServer::start().await;
    events(&server, "/v1/chat/completions", CHAT_FRAME).await;
    events(
        &server,
        "/v1/responses",
        "event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
    )
    .await;
    events(
        &server,
        "/v1/messages",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n",
    )
    .await;
    let dispatch = dispatch(&server);
    let openai = || deployment("openai/gpt-5", json!("openai"), bearer());

    let (bytes, aborted, end) = open_stream(
        &dispatch,
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        openai(),
        chat_stream(),
        later(),
        CancellationToken::new(),
    )
    .await;
    let text = String::from_utf8(bytes).expect("utf-8");
    assert!(!aborted && end.outcome == GatewayCallOutcome::Failed);
    assert!(text.starts_with(CHAT_FRAME), "{text}");
    let terminal = text
        .strip_suffix("data: [DONE]\n\n")
        .and_then(|text| text.rsplit_once("data: "))
        .map(|(_, data)| data.trim_end())
        .expect("terminal error before DONE");
    assert_eq!(
        serde_json::from_str::<Value>(terminal).expect("terminal error JSON"),
        json!({"error": {"code": "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE", "message": "the provider stream ended before completing", "param": null, "type": "api_error"}})
    );
    let (bytes, aborted, end) = open_stream(
        &dispatch,
        GatewayOperation::Responses,
        IngressDialect::OpenAi,
        openai(),
        json!({"model": "m", "input": "hi", "stream": true}),
        later(),
        CancellationToken::new(),
    )
    .await;
    let text = String::from_utf8(bytes).expect("utf-8");
    assert!(!aborted && end.outcome == GatewayCallOutcome::Failed);
    let terminal = text
        .strip_suffix("\n\n")
        .and_then(|text| text.rsplit_once("event: error\ndata: "))
        .map(|(_, data)| data)
        .expect("terminal error event");
    assert_eq!(
        serde_json::from_str::<Value>(terminal).expect("terminal error JSON"),
        json!({"code": "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE", "message": "the provider stream ended before completing", "param": null, "type": "error"})
    );

    let (bytes, aborted, _) = open_stream(
        &dispatch,
        GatewayOperation::ChatCompletions,
        IngressDialect::AnthropicMessages,
        deployment(
            "anthropic/claude-sonnet-5",
            json!("anthropic"),
            api_key("x-api-key"),
        ),
        json!({"model": "c", "max_tokens": 5, "messages": [], "stream": true}),
        later(),
        CancellationToken::new(),
    )
    .await;
    let text = String::from_utf8(bytes).expect("utf-8");
    assert!(!aborted);
    let terminal = text
        .strip_suffix("\n\n")
        .and_then(|text| text.rsplit_once("event: error\ndata: "))
        .map(|(_, data)| data)
        .expect("terminal error event");
    assert_eq!(
        serde_json::from_str::<Value>(terminal).expect("terminal error JSON"),
        json!({"error": {"message": "the provider stream ended before completing", "type": "api_error"}, "type": "error"})
    );
}

/// Truncation inside an event, or on Google whose protocol has no in-band
/// error, leaves the stream unterminated so the caller aborts after the bytes
/// already relayed.
///
/// # Panics
///
/// Panics when a truncated stream ends cleanly, reports usage, or loses the
/// relayed bytes.
#[tokio::test]
async fn truncation_without_an_in_band_error_aborts() {
    let server = MockServer::start().await;
    events(
        &server,
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
    )
    .await;
    events(&server, "/v1/chat/completions", "data: {\"cho").await;
    let dispatch = dispatch(&server);
    let (_, aborted, end) = open_stream(
        &dispatch,
        GatewayOperation::ChatCompletions,
        IngressDialect::GeminiGenerateContent,
        deployment(
            "gemini/gemini-2.5-flash",
            json!("gemini"),
            api_key("x-goog-api-key"),
        ),
        json!({"contents": []}),
        later(),
        CancellationToken::new(),
    )
    .await;
    assert!(
        aborted && normalized(&end).is_none() && end.outcome == GatewayCallOutcome::Failed,
        "Google truncation aborts"
    );

    let (bytes, aborted, _) = open_stream(
        &dispatch,
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        deployment(
            "acme/m",
            json!({"openai_compatible": {"base_url": format!("{}/v1", server.uri())}}),
            bearer(),
        ),
        chat_stream(),
        later(),
        CancellationToken::new(),
    )
    .await;
    assert!(aborted, "truncation inside an event aborts");
    assert_eq!(bytes, b"data: {\"cho");
}

/// The deadline and cancellation append their own terminal errors after the
/// relayed frame, end in `[DONE]`, and close the upstream connection.
///
/// # Panics
///
/// Panics when a stopped stream aborts, reports usage, carries the wrong code,
/// or keeps its upstream open.
#[tokio::test]
async fn deadline_and_cancellation_end_in_terminal_errors() {
    let dispatch = dispatch(&MockServer::start().await);
    for (deadline, cancelled, code, outcome) in [
        (
            Instant::now() + Duration::from_millis(300),
            false,
            "WYRD_GATEWAY_504_DEADLINE_EXCEEDED",
            GatewayCallOutcome::TimedOut,
        ),
        (
            later(),
            true,
            "WYRD_SERVER_503_SERVICE_UNAVAILABLE",
            GatewayCallOutcome::Cancelled,
        ),
    ] {
        let (port, upstream) = held_stream(CHAT_FRAME).await;
        let cancel = CancellationToken::new();
        if cancelled {
            let cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                cancel.cancel();
            });
        }
        let (bytes, aborted, end) = open_stream(
            &dispatch,
            GatewayOperation::ChatCompletions,
            IngressDialect::OpenAi,
            deployment(
                "acme/m",
                json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
                bearer(),
            ),
            chat_stream(),
            deadline,
            cancel,
        )
        .await;
        let text = String::from_utf8(bytes).expect("utf-8");
        assert!(!aborted && normalized(&end).is_none());
        assert_eq!(end.outcome, outcome, "{text}");
        assert!(text.starts_with(CHAT_FRAME), "{text}");
        assert!(text.contains(code), "{text}");
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        assert!(upstream.await.expect("upstream task"), "upstream closed");
    }
}

/// Serves one streaming answer whose whole `body` is written at once, then
/// holds the connection until the gateway closes it.
///
/// # Panics
///
/// Panics when the listener cannot bind, accept, or read.
async fn served_stream(body: String) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buffer = [0_u8; 4096];
        let mut request = Vec::new();
        while !String::from_utf8_lossy(&request).contains("\r\n\r\n") {
            let read = socket.read(&mut buffer).await.expect("read");
            if read == 0 {
                return;
            }
            request.extend_from_slice(&buffer[..read]);
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        // A gateway that stops reading leaves these writes pending.
        if socket.write_all(head.as_bytes()).await.is_ok()
            && socket.write_all(body.as_bytes()).await.is_ok()
        {
            let _closed = socket.read(&mut buffer).await;
        }
    });
    port
}

/// A caller that stops reading leaves the relay's queue full of frames that
/// process memory is charged for: each frame is at most
/// [`super::stream::FRAME_BYTES`], so the queued frames are bounded by
/// bytes, and a frame the caller took stays charged until it drops, after
/// the stream itself completed.
///
/// # Panics
///
/// Panics when the stream does not open or complete, or the charged bytes
/// are zero while frames wait, exceed the bound, or outlive the frames.
#[tokio::test]
async fn a_stalled_reader_holds_only_charged_bounded_frames() {
    use super::stream::{FRAME_BUFFER, FRAME_BYTES};

    let pad = "x".repeat(1_000);
    let mut answer = format!("data: {{\"choices\":[],\"pad\":\"{pad}\"}}\n\n").repeat(1_024);
    answer.push_str("data: [DONE]\n\n");
    let port = served_stream(answer.clone()).await;
    let compatible = deployment(
        "acme/m",
        json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
        bearer(),
    );
    let dispatch =
        HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds");
    let ledger = ByteLedger::new(u64::MAX);
    let cancel = CancellationToken::new();
    let secret = ProviderSecret::new("sk".to_owned().into());
    let result = dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::ChatCompletions,
            ingress: IngressDialect::OpenAi,
            deployment: &compatible,
            model: model_of(&compatible),
            credential: Some(&secret),
            body: &request(&json!({"model": "m", "messages": [], "stream": true})),
            media: None,
            batch: None,
            stream: true,
            capture: false,
            deadline: Instant::now() + Duration::from_secs(10),
            cancel: &cancel,
            memory: &ledger.empty_charge(),
        })
        .await;
    let AttemptResult::Completed {
        body: ResponseBody::Events(mut events),
        ..
    } = result
    else {
        panic!("event stream expected, got {result:?}");
    };
    let end = events.end.take().expect("end receiver");
    let first = events
        .recv()
        .await
        .expect("a first frame")
        .expect("the stream is open");

    // The caller stops reading; the relay keeps reading until its queue
    // is full.
    tokio::time::timeout(Duration::from_secs(10), async {
        while events.frames.len() < FRAME_BUFFER {
            assert!(!events.frames.is_closed(), "the relay ended early");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the relay fills its queue");
    let held = ledger.used();
    assert!(
        held > u64::try_from(first.len()).expect("length"),
        "queued frames are charged: {held}"
    );
    // The taken frame, the queue, and the one frame awaiting a slot.
    let bound = (FRAME_BUFFER + 2) * FRAME_BYTES;
    assert!(
        held <= u64::try_from(bound).expect("bound"),
        "{held} bytes exceed the {bound}-byte bound"
    );

    let mut relayed = first.len();
    while let Some(frame) = events.recv().await {
        let frame = frame.expect("the stream terminates");
        assert!(frame.len() <= FRAME_BYTES, "a {}-byte frame", frame.len());
        relayed += frame.len();
    }
    assert_eq!(relayed, answer.len(), "every byte arrives");
    drop(events);
    assert_eq!(
        end.await.expect("the relay reports its end").outcome,
        GatewayCallOutcome::Succeeded
    );
    assert_eq!(
        ledger.used(),
        u64::try_from(first.len()).expect("length"),
        "a frame the caller still holds stays charged"
    );
    drop(first);
    assert_eq!(ledger.used(), 0, "every frame's charge returns");
}

/// A frame process memory cannot hold is discarded and the stream ends with
/// the existing capacity error as its in-band terminal error, a failed
/// outcome, and no charge left behind.
///
/// # Panics
///
/// Panics when the stream does not open, relays the refused frame, ends
/// without the capacity error, or leaves bytes charged.
#[tokio::test]
async fn a_frame_memory_cannot_hold_ends_the_stream_with_capacity() {
    let port = served_stream("data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_owned()).await;
    let compatible = deployment(
        "acme/m",
        json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
        bearer(),
    );
    let dispatch =
        HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds");
    // Too small for the provider's first frame.
    let ledger = ByteLedger::new(8);
    let cancel = CancellationToken::new();
    let secret = ProviderSecret::new("sk".to_owned().into());
    let result = dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::ChatCompletions,
            ingress: IngressDialect::OpenAi,
            deployment: &compatible,
            model: model_of(&compatible),
            credential: Some(&secret),
            body: &request(&json!({"model": "m", "messages": [], "stream": true})),
            media: None,
            batch: None,
            stream: true,
            capture: false,
            deadline: Instant::now() + Duration::from_secs(10),
            cancel: &cancel,
            memory: &ledger.empty_charge(),
        })
        .await;
    let (relayed, aborted, end) = collect(result).await;
    let relayed = String::from_utf8(relayed).expect("utf-8 frames");
    assert!(!aborted, "the capacity error terminates the stream");
    assert!(
        !relayed.contains("\"choices\""),
        "the refused frame is discarded: {relayed}"
    );
    assert!(
        relayed.contains("WYRD_SERVER_503_SERVICE_UNAVAILABLE"),
        "the capacity error is the terminal error: {relayed}"
    );
    assert_eq!(end.outcome, GatewayCallOutcome::Failed);
    assert_eq!(ledger.used(), 0, "nothing stays charged");
}

/// Dropping the caller's stream aborts the upstream request: the provider
/// sees its connection close and the relay reports a cancelled end with
/// unknown usage. The frame channel is bounded.
///
/// # Panics
///
/// Panics when the stream does not open, relay its first frame, close the
/// upstream, or report anything but a cancelled end with unknown usage.
#[tokio::test]
async fn dropping_a_stream_aborts_the_upstream_request() {
    let (port, upstream) = held_stream("data: {\"choices\":[]}\n\n").await;
    let compatible = deployment(
        "acme/m",
        json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
        bearer(),
    );
    let dispatch =
        HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds");
    let result = attempt_mode(
        &dispatch,
        IngressDialect::OpenAi,
        &compatible,
        Some("sk"),
        &json!({"model": "m", "messages": [], "stream": true}),
        true,
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Events(mut events),
        ..
    } = result
    else {
        panic!("event stream expected, got {result:?}");
    };
    assert_eq!(events.frames.max_capacity(), super::stream::FRAME_BUFFER);
    assert_eq!(
        events.frames.recv().await.as_deref(),
        Some(&b"data: {\"choices\":[]}\n\n"[..])
    );
    let end = events.end.take().expect("end receiver");
    drop(events);
    assert!(upstream.await.expect("upstream task"), "upstream closed");
    let end = end.await.expect("a detached relay reports its end");
    assert_eq!(
        (end.outcome, end.usage),
        (GatewayCallOutcome::Cancelled, AttemptUsage::default())
    );
}

/// Streaming preparation rejects operations that do not stream, a body
/// `stream` member that disagrees with the call, and translated features a
/// chat completion chunk stream cannot carry.
#[test]
fn unrepresentable_streams_are_rejected_with_the_offending_member() {
    let [compatible, anthropic, gemini] = targets();
    let chat = json!({"model": "m", "max_tokens": 5, "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let with = |extra: Value| {
        let mut body = chat.clone();
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        body
    };
    let tools = with(
        json!({"tools": [{"type": "function", "function": {"name": "w", "parameters": {"type": "object"}}}]}),
    );
    let obfuscated = with(json!({"stream_options": {"include_obfuscation": true}}));
    let cases = [
        (
            GatewayOperation::Embeddings,
            &compatible,
            chat.clone(),
            "stream",
        ),
        (
            GatewayOperation::ChatCompletions,
            &compatible,
            with(json!({"stream": false})),
            "stream",
        ),
        (
            GatewayOperation::ChatCompletions,
            &anthropic,
            tools.clone(),
            "tools",
        ),
        (GatewayOperation::ChatCompletions, &gemini, tools, "tools"),
        (
            GatewayOperation::ChatCompletions,
            &anthropic,
            obfuscated,
            "stream_options.include_obfuscation",
        ),
    ];
    for (operation, target, body, field) in cases {
        let error =
            prepare(IngressDialect::OpenAi, operation, true, &body, target, None).expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
    for target in [&compatible, &anthropic, &gemini] {
        prepare(
            IngressDialect::OpenAi,
            GatewayOperation::ChatCompletions,
            true,
            &chat,
            target,
            None,
        )
        .expect("plain chat streams");
    }
}

/// One Chat Completions input reaches Gemini and Vertex as the same
/// `GenerateContent` body and answers identically, while each keeps its own
/// route and sole credential header.
#[tokio::test]
async fn gemini_and_vertex_share_one_conversion_with_their_own_routes() {
    const VERTEX: &str = "/v1/projects/acme/locations/us-central1/publishers/google/models/gemini-2.5-pro:generateContent";
    const GEMINI: &str = "/v1beta/models/gemini-2.5-pro:generateContent";
    const KEY: &str = "x-goog-api-key";
    let server = MockServer::start().await;
    let dispatch = dispatch(&server);
    let vertex = json!({"vertex": {"project": "acme", "location": "us-central1"}});
    let chat = json!({"model": "m", "max_tokens": 3, "messages": [{"role": "system", "content": "Be brief."}, {"role": "user", "content": "Weather?"}]});
    let reply = json!({
        "candidates": [{"content": {"role": "model", "parts": [{"text": "Sunny"}]}, "finishReason": "MAX_TOKENS", "index": 0}],
        "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 3}
    });
    let vertex = deployment("dep/gemini-2.5-pro", vertex, bearer());
    let gemini = deployment("dep/gemini-2.5-pro", json!("gemini"), api_key(KEY));
    for (count, target, route, [name, value, absent]) in [
        (1, &vertex, VERTEX, ["authorization", "Bearer key", KEY]),
        (2, &gemini, GEMINI, [KEY, "key", "authorization"]),
    ] {
        answer(&server, route, name, value, reply.clone()).await;
        let result = attempt(
            &dispatch,
            IngressDialect::OpenAi,
            target,
            Some("key"),
            &chat,
        )
        .await;
        let AttemptResult::Completed { body, usage, .. } = result else {
            panic!("translated completion expected, got {result:?}");
        };
        assert_eq!(
            parsed(&body)["choices"],
            json!([{"index": 0, "finish_reason": "length", "logprobs": null, "message": {"role": "assistant", "content": "Sunny"}}])
        );
        assert_eq!(usage.normalized, Some(tokens(5, 3)));
        let deliveries = server.received_requests().await.expect("recording");
        assert_eq!(deliveries.len(), count, "one delivery per attempt");
        let sent = &deliveries[count - 1];
        assert!(!sent.headers.contains_key(absent), "{route}");
        assert_eq!(
            sent.body_json::<Value>().expect("json body"),
            json!({
                "contents": [{"role": "user", "parts": [{"text": "Weather?"}]}],
                "system_instruction": {"role": "user", "parts": [{"text": "Be brief."}]},
                "generation_config": {"max_output_tokens": 3}
            })
        );
    }
}

/// Provider usage decodes through the typed Skald usage of its wire: only
/// that projection is kept, and usage that does not decode or overflows is
/// unknown.
#[test]
fn provider_usage_is_typed_and_bounded() {
    let padding = "x".repeat(1 << 20);
    let chat = super::usage(
        super::Wire::OpenAi,
        &json!({"usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8, "padding": padding}}),
    );
    assert_eq!(chat.normalized, Some(tokens(3, 5)));
    let kept = chat.provider_usage_json.expect("typed usage kept");
    assert!(!kept.contains("padding") && kept.len() < 256, "{kept}");

    let responses = super::usage(
        super::Wire::OpenAi,
        &json!({"usage": {"input_tokens": 2, "output_tokens": 4, "total_tokens": 6}}),
    );
    assert_eq!(responses.normalized, Some(tokens(2, 4)));

    let anthropic = super::usage(
        super::Wire::Anthropic,
        &json!({"usage": {"input_tokens": 1, "output_tokens": 2, "cache_read_input_tokens": 3, "server_tool_use": {"web_search_requests": 9}}}),
    );
    assert_eq!(
        anthropic.normalized,
        Some(tokens_with(4, 2, &[("cache_read_input_tokens", 3)]))
    );
    assert!(
        !anthropic
            .provider_usage_json
            .expect("typed usage kept")
            .contains("server_tool_use")
    );

    for (wire, body) in [
        (
            super::Wire::OpenAi,
            json!({"usage": {"prompt_tokens": "3", "completion_tokens": 5, "total_tokens": 8}}),
        ),
        (
            super::Wire::Anthropic,
            json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}),
        ),
        (
            super::Wire::Google,
            json!({"usageMetadata": {"promptTokenCount": -1}}),
        ),
    ] {
        assert_eq!(super::usage(wire, &body), AttemptUsage::default(), "{body}");
    }
}

/// A native answer decoded only for its usage, when capture is unselected,
/// keeps its exact bytes and reads the same usage, or fails the same way, as
/// the selected capture's whole decode: wire precedence, the last duplicate,
/// escaped names, null, malformed, oversized, and overflowing usage,
/// top-level arrays and scalars, and the nesting limit all agree, while only
/// the usage member is ever decoded.
///
/// # Panics
///
/// Panics when the two decodes disagree, the bytes change, an unselected
/// answer returns a decoded copy, or the usage read holds anything but the
/// usage member.
#[test]
fn raw_metadata_usage_matches_selected_capture_without_materializing_content() {
    let padding = "x".repeat(1 << 16);
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let cases = [
        (super::Wire::OpenAi, json!({"choices": [{"message": {"content": padding}}], "usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}}).to_string()),
        (super::Wire::OpenAi, r#"{"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}, "usage": {"prompt_tokens": 7, "completion_tokens": 2, "total_tokens": 9}}"#.to_owned()),
        (super::Wire::OpenAi, r#"{"usage": {"input_tokens": 2, "output_tokens": 4, "total_tokens": 6}}"#.to_owned()),
        (super::Wire::OpenAi, r#"{"choices": {"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}}"#.to_owned()),
        (super::Wire::OpenAi, r#"{"usage": null}"#.to_owned()),
        (super::Wire::OpenAi, r#"{"usage": "3 tokens"}"#.to_owned()),
        (super::Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8, "padding": "{padding}"}}}}"#)),
        (super::Wire::Anthropic, json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}).to_string()),
        (super::Wire::Google, r#"{"usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}, "usage_metadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (super::Wire::Google, r#"{"usage_metadata": null, "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (super::Wire::Jev, r#"[{"usage": {"input_tokens": 1, "output_tokens": 1}}]"#.to_owned()),
        (super::Wire::Jev, "42".to_owned()),
        (super::Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}, "deep": {deep}}}"#)),
        (super::Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "deep": {deep}}}}}"#)),
    ];
    let mut known = 0;
    for (wire, body) in cases {
        let complete = |capture| {
            super::complete(
                super::Answer::Native(body.clone()),
                wire,
                false,
                capture,
                "id",
                "m",
            )
        };
        let label = &body[..body.len().min(96)];
        match (complete(false), complete(true)) {
            (Ok((raw, usage, decoded)), Ok((selected_raw, selected, Some(whole)))) => {
                assert_eq!(raw.get(), body, "{label}");
                assert_eq!(selected_raw.get(), body, "{label}");
                assert!(decoded.is_none(), "{label}");
                assert_eq!(usage, selected, "{label}");
                assert_eq!(usage, super::usage(wire, &whole), "{label}");
                known += usize::from(usage.normalized.is_some());
                let member = super::usage_member(wire, &body).expect("the answer decodes");
                let names = super::usage_names(wire);
                let expected = names.iter().find_map(|name| whole.get(name)).cloned();
                assert_eq!(member, expected, "{label}");
            }
            (
                Err(super::Unmapped::Unrepresentable(usage)),
                Err(super::Unmapped::Unrepresentable(selected)),
            ) => {
                assert_eq!(usage, selected, "{label}");
                assert!(super::usage_member(wire, &body).is_err(), "{label}");
            }
            (unselected, selected) => {
                panic!("{label}: unselected {unselected:?} disagrees with selected {selected:?}")
            }
        }
    }
    assert_eq!(known, 5, "the cases that carry representable usage");
}

/// Native answer text maps exactly as the former two-scan path did, where
/// Skald first validated a `RawValue` and the adapter then decoded the
/// usage member, or the whole answer for capture: the same trimmed answer
/// bytes, usage, decoded capture copy, and failure class, now from one pass
/// that keeps the answer's own allocation. Through dispatch, the relayed
/// bytes are the provider's without surrounding whitespace, text that is not
/// JSON fails as an upstream failure, JSON a value decode refuses fails as
/// rejected, and a refusal still relays.
///
/// # Panics
///
/// Panics when the single pass disagrees with the former path, copies an
/// answer it could keep, or dispatch classifies an answer differently.
#[tokio::test]
async fn native_response_validation_preserves_usage_capture_and_answer_bytes() {
    use super::{Answer, Unmapped, Wire};
    use serde_json::value::RawValue;

    // `Ok` holds the relayed text, usage, and capture copy; `Err` whether the
    // answer was not JSON at all.
    type Mapped = Result<(String, AttemptUsage, Option<Value>), bool>;

    let usage = r#"{"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}"#;
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let corpus = [
        (Wire::OpenAi, format!(" \n{{\"id\": \"a\", \"usage\": {usage}}}\n\n")),
        (Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}, "usage": {usage}}}"#)),
        (Wire::OpenAi, format!(r#"{{"usage": {usage}, "text": "\"é\n"}}"#)),
        (Wire::Google, r#"{"usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}, "usage_metadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (Wire::Anthropic, json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}).to_string()),
        (Wire::Jev, format!("[{{\"usage\": {usage}}}]")),
        (Wire::OpenAi, "42".to_owned()),
        (Wire::OpenAi, "\"text\"".to_owned()),
        (Wire::OpenAi, "null".to_owned()),
        (Wire::OpenAi, String::new()),
        (Wire::OpenAi, " \t".to_owned()),
        (Wire::OpenAi, "{\"usage\":".to_owned()),
        (Wire::OpenAi, "{} x".to_owned()),
        (Wire::OpenAi, "{}{}".to_owned()),
        (Wire::OpenAi, "{\"a\": 1,}".to_owned()),
        (Wire::OpenAi, r#"{"n": 1e400}"#.to_owned()),
        (Wire::OpenAi, r#"{"n": -1e400, "usage": null}"#.to_owned()),
        (Wire::OpenAi, r#"{"s": "\ud800"}"#.to_owned()),
        (Wire::OpenAi, format!(r#"{{"usage": {usage}, "deep": {deep}}}"#)),
        (Wire::OpenAi, format!(r#"{{"deep": {}{}}}"#, "[".repeat(126), "]".repeat(126))),
    ];
    let mut outcomes = [0_usize; 3];
    for (wire, body) in &corpus {
        let wire = *wire;
        for capture in [false, true] {
            let former: Mapped = match RawValue::from_string(body.clone()) {
                Err(_) => Err(true),
                Ok(raw) if capture => serde_json::from_str::<Value>(raw.get())
                    .map(|whole| {
                        (
                            raw.get().to_owned(),
                            super::usage(wire, &whole),
                            Some(whole),
                        )
                    })
                    .map_err(|_| false),
                Ok(raw) => super::usage_member(wire, raw.get())
                    .map(|member| {
                        let usage = member.map_or_else(AttemptUsage::default, |member| {
                            super::counted(wire, &member)
                        });
                        (raw.get().to_owned(), usage, None)
                    })
                    .map_err(|_| false),
            };
            // A reader's buffer usually has spare capacity, which a kept
            // answer keeps rather than shrinking into a fresh allocation.
            let mut text = String::with_capacity(body.len() + 64);
            text.push_str(body);
            let (backing, capacity) = (text.as_ptr(), text.capacity());
            let single = super::complete(Answer::Native(text), wire, false, capture, "id", "m");
            let kept = matches!(&single, Ok((answer, ..)) if answer.get().as_ptr() == backing);
            let single: Mapped = match single {
                Ok((answer, usage, decoded)) => {
                    let answer = answer.into_string();
                    if kept {
                        assert_eq!(
                            answer.capacity(),
                            capacity,
                            "{body:?}: a kept answer is not shrunk"
                        );
                    }
                    Ok((answer, usage, decoded))
                }
                Err(Unmapped::Undecodable(_)) => Err(true),
                Err(Unmapped::Unrepresentable(usage)) => {
                    assert_eq!(usage, AttemptUsage::default(), "{body:?}");
                    Err(false)
                }
            };
            assert_eq!(single, former, "{body:?} capture {capture}");
            if let Ok((answer, ..)) = &single {
                assert_eq!(
                    kept,
                    answer.len() == body.len(),
                    "{body:?}: the answer's allocation is kept"
                );
            }
            outcomes[match single {
                Ok(_) => 0,
                Err(false) => 1,
                Err(true) => 2,
            }] += 1;
        }
    }
    assert_eq!(
        outcomes,
        [20, 8, 12],
        "completed, unrepresentable, undecodable cases"
    );

    let server = MockServer::start().await;
    let answer = format!("{{\"id\": \"chatcmpl-1\", \"choices\": [], \"usage\": {usage}}}");
    for (user, status, body) in [
        ("exact", 200, format!("  {answer}\r\n")),
        ("malformed", 200, "{\"usage\":".to_owned()),
        ("range", 200, r#"{"n": 1e400}"#.to_owned()),
        ("refused", 400, r#"{"error": {"message": "no"}}"#.to_owned()),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_partial_json(json!({"user": user})))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
    }
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-5", json!("openai"), bearer());
    let chat = |user: &str| json!({"model": "m", "messages": [], "user": user});
    let exact = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &target,
        Some("cred"),
        &chat("exact"),
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(relayed),
        usage: counted,
        capture: None,
    } = exact
    else {
        panic!("native answer expected: {exact:?}");
    };
    assert_eq!(
        relayed.get(),
        answer,
        "relayed without surrounding whitespace"
    );
    assert!(counted.normalized.is_some(), "{counted:?}");
    let captured = capturing(&dispatch, &target, "cred", &chat("exact"), false).await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(relayed),
        capture: Some(ResponseCapture::Json(copy)),
        usage: selected,
    } = captured
    else {
        panic!("captured answer expected: {captured:?}");
    };
    assert_eq!(relayed.get(), answer);
    assert_eq!(copy, serde_json::from_str::<Value>(&answer).expect("json"));
    assert_eq!(selected, counted, "capture reads the same usage");
    for (user, expected) in [
        ("malformed", FailureClass::Upstream),
        ("range", FailureClass::Rejected),
    ] {
        let failed = attempt(
            &dispatch,
            IngressDialect::OpenAi,
            &target,
            Some("cred"),
            &chat(user),
        )
        .await;
        assert!(
            matches!(&failed, AttemptResult::Failed { class, .. } if *class == expected),
            "{user}: {failed:?}"
        );
    }
    let refused = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &target,
        Some("cred"),
        &chat("refused"),
    )
    .await;
    assert!(
        matches!(&refused, AttemptResult::Refused { status: 400, body, .. } if body["error"]["message"] == "no"),
        "{refused:?}"
    );
}

/// A provider refusal echoing the resolved credential, plainly or behind a
/// JSON escape that decoding would restore, reaches the caller without it,
/// native or translated, keeping the status and the rest of the message.
///
/// # Panics
///
/// Panics when an attempt is not a 401 refusal, when the rendered body contains
/// the credential, or when it loses the provider message.
#[tokio::test]
async fn refusals_never_echo_the_resolved_credential() {
    let server = MockServer::start().await;
    let echo = r#"{"type": "error", "error": {"type": "authentication_error", "message": "Incorrect API key provided: sk-canary-\u0037f3 or sk-canary-7f3."}}"#;
    for route in ["/v1/chat/completions", "/v1/messages"] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(401).set_body_raw(echo, "application/json"))
            .mount(&server)
            .await;
    }
    let dispatch = dispatch(&server);
    let chat =
        json!({"model": "m", "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]});
    for target in [
        deployment("openai/gpt-5", json!("openai"), bearer()),
        deployment("anthropic/claude", json!("anthropic"), api_key("x-api-key")),
    ] {
        let result = attempt(
            &dispatch,
            IngressDialect::OpenAi,
            &target,
            Some("sk-canary-7f3"),
            &chat,
        )
        .await;
        let AttemptResult::Refused {
            status: 401, body, ..
        } = &result
        else {
            panic!("refusal expected, got {result:?}");
        };
        let rendered = body.to_string();
        assert!(!rendered.contains("sk-canary-7f3"), "{rendered}");
        assert!(
            rendered.contains("Incorrect API key provided"),
            "{rendered}"
        );
    }
}

/// Uploaded file of `field` carrying a few binary bytes.
fn upload(field: &str) -> UploadFile {
    UploadFile {
        field: field.to_owned(),
        filename: format!("{field}.bin"),
        content_type: "application/octet-stream".to_owned(),
        content: UploadContent::Bytes(vec![0, 255, 7]),
    }
}

/// Runs one buffered media attempt of `body` on `media` against `deployment`.
async fn media_attempt(
    dispatch: &HttpProviderDispatch,
    deployment: &ProviderDeployment,
    operation: GatewayOperation,
    body: &Value,
    media: &MediaRequest,
) -> AttemptResult {
    let secret = ProviderSecret::new("key".to_owned().into());
    let cancel = CancellationToken::new();
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation,
            ingress: IngressDialect::OpenAi,
            deployment,
            model: model_of(deployment),
            credential: Some(&secret),
            body: &request(body),
            media: Some(media),
            batch: None,
            stream: false,
            capture: false,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// Images and Audio reach the `OpenAI` media routes with the native model: a
/// JSON answer returns unchanged with typed usage, and binary or text answers
/// return unchanged with their content type and no invented usage; multipart
/// routes carry text fields and files.
///
/// # Panics
///
/// Panics when a request, answer, content type, or usage differs.
#[tokio::test]
async fn media_routes_relay_json_binary_and_text_answers() {
    let server = MockServer::start().await;
    let image = r#"{"created":1,"data":[{"b64_json":"aGk="}],"usage":{"input_tokens":3,"output_tokens":7,"total_tokens":10}}"#;
    Mock::given(method("POST"))
        .and(path("/v1/images/generations"))
        .and(header("authorization", "Bearer key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(image, "application/json"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![255_u8, 0, 1], "audio/mpeg"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("hello", "text/plain"))
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-4o", json!("openai"), bearer());
    let media = |route| MediaRequest {
        route,
        files: Vec::new(),
    };

    let generated = media_attempt(
        &dispatch,
        &target,
        GatewayOperation::Images,
        &json!({"model": "openai/gpt-4o", "prompt": "a cat"}),
        &media(OpenAiMediaRoute::ImageGenerations),
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(raw),
        usage,
        ..
    } = generated
    else {
        panic!("image JSON expected: {generated:?}");
    };
    assert_eq!(raw.get(), image);
    assert_eq!(usage.normalized, Some(tokens(3, 7)));
    assert_eq!(
        received(&server).await,
        json!({"model": "gpt-4o", "prompt": "a cat"})
    );

    let spoken = media_attempt(
        &dispatch,
        &target,
        GatewayOperation::Audio,
        &json!({"model": "openai/gpt-4o", "input": "hi", "voice": "alloy"}),
        &media(OpenAiMediaRoute::AudioSpeech),
    )
    .await;
    assert!(
        matches!(&spoken, AttemptResult::Completed { body: ResponseBody::MediaStream { content_type, .. }, usage, .. } if content_type == "audio/mpeg" && *usage == AttemptUsage::default()),
        "{spoken:?}"
    );
    let (audio, aborted, end) = collect(spoken).await;
    assert_eq!((audio.as_slice(), aborted), (&[255_u8, 0, 1][..], false));
    assert_eq!(
        (end.outcome, end.usage),
        (GatewayCallOutcome::Succeeded, AttemptUsage::default())
    );

    let transcribed = media_attempt(
        &dispatch,
        &target,
        GatewayOperation::Audio,
        &json!({"model": "openai/gpt-4o", "response_format": "text"}),
        &MediaRequest {
            route: OpenAiMediaRoute::AudioTranscriptions,
            files: vec![upload("file")],
        },
    )
    .await;
    assert!(
        matches!(&transcribed, AttemptResult::Completed { body: ResponseBody::Media(answer), .. } if answer.bytes == b"hello"[..]),
        "{transcribed:?}"
    );
    let requests = server.received_requests().await.expect("recording");
    let sent = requests.last().expect("transcription request");
    assert!(
        sent.headers["content-type"]
            .to_str()
            .expect("header")
            .starts_with("multipart/form-data; boundary="),
    );
    let body = String::from_utf8_lossy(&sent.body);
    assert!(
        body.contains("name=\"model\"\r\n\r\ngpt-4o\r\n")
            && body.contains("name=\"file\"; filename=\"file.bin\""),
        "{body}"
    );
}

/// Runs one media attempt of `body` on `route` with credential `secret`,
/// selecting response capture when `capture` is set.
async fn media_capturing(
    dispatch: &HttpProviderDispatch,
    deployment: &ProviderDeployment,
    body: &Value,
    route: OpenAiMediaRoute,
    secret: &str,
    capture: bool,
) -> AttemptResult {
    let secret = ProviderSecret::new(secret.to_owned().into());
    let cancel = CancellationToken::new();
    let media = MediaRequest {
        route,
        files: if route == OpenAiMediaRoute::AudioSpeech {
            Vec::new()
        } else {
            vec![upload("file")]
        },
    };
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::Audio,
            ingress: IngressDialect::OpenAi,
            deployment,
            model: model_of(deployment),
            credential: Some(&secret),
            body: &request(body),
            media: Some(&media),
            batch: None,
            stream: false,
            capture,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// Selected media capture copies buffered and relayed speech bytes exactly,
/// keeps nothing when capture is unselected, and keeps nothing when the bytes
/// hold the attempt's credential, while the caller's bytes stay unchanged in
/// every case.
///
/// # Panics
///
/// Panics when the caller's bytes change, benign bytes are not captured
/// exactly, unselected bytes are kept, or credential-bearing bytes are kept.
#[tokio::test]
async fn selected_media_capture_copies_benign_bytes_and_drops_credentials() {
    const CANARY: &str = "sk-media-canary-42";
    let benign = vec![255_u8, 0, 1];
    let leaked = format!("RIFF{CANARY}RIFF").into_bytes();
    let server = MockServer::start().await;
    for (voice, bytes) in [("benign", &benign), ("leaked", &leaked)] {
        Mock::given(method("POST"))
            .and(path("/v1/audio/speech"))
            .and(wiremock::matchers::body_partial_json(
                json!({"voice": voice}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes.clone(), "audio/mpeg"))
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(leaked.clone(), "text/plain"))
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-4o", json!("openai"), bearer());
    let speech = |voice: &str| json!({"model": "openai/gpt-4o", "input": "hi", "voice": voice});

    for (voice, capture, bytes, expected) in [
        (
            "benign",
            true,
            &benign,
            Some(ResponseCapture::Media(MediaAnswer {
                content_type: "audio/mpeg".to_owned(),
                bytes: benign.clone().into(),
            })),
        ),
        ("benign", false, &benign, None),
        ("leaked", true, &leaked, None),
    ] {
        let spoken = media_capturing(
            &dispatch,
            &target,
            &speech(voice),
            OpenAiMediaRoute::AudioSpeech,
            CANARY,
            capture,
        )
        .await;
        let (audio, aborted, end) = collect(spoken).await;
        assert_eq!(
            (&audio, aborted),
            (bytes, false),
            "{voice} bytes relay unchanged"
        );
        assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
        assert_eq!(end.capture, expected, "{voice} capture={capture}");
    }

    let transcribed = media_capturing(
        &dispatch,
        &target,
        &json!({"model": "openai/gpt-4o", "response_format": "text"}),
        OpenAiMediaRoute::AudioTranscriptions,
        CANARY,
        true,
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Media(answer),
        capture,
        ..
    } = transcribed
    else {
        panic!("buffered media expected: {transcribed:?}");
    };
    assert_eq!(answer.bytes, leaked, "the caller's answer is unchanged");
    assert_eq!(capture, None, "credential-bearing media is not kept");
}

/// Dropping an in-flight media exchange, as caller cancellation, drain, or the
/// deadline does in the engine, closes the upstream connection instead of
/// reading on.
///
/// # Panics
///
/// Panics when the listener fails, the exchange ends first, or the upstream
/// connection stays open.
#[tokio::test]
async fn dropping_a_media_exchange_closes_the_upstream_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (answering, answered) = tokio::sync::oneshot::channel();
    let upstream = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buffer = [0_u8; 4096];
        let read = socket.read(&mut buffer).await.expect("read");
        assert!(read > 0, "request arrives");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: image/png\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n")
            .await
            .expect("write");
        answering.send(()).expect("test waits");
        // Drain until the gateway closes the connection.
        loop {
            match socket.read(&mut buffer).await {
                Ok(0) | Err(_) => break true,
                Ok(_) => {}
            }
        }
    });
    let target = deployment(
        "acme/m",
        json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
        bearer(),
    );
    let dispatch =
        HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds");
    let request = MediaRequest {
        route: OpenAiMediaRoute::ImageGenerations,
        files: Vec::new(),
    };
    let body = json!({"prompt": "x"});
    tokio::select! {
        result = media_attempt(&dispatch, &target, GatewayOperation::Images, &body, &request) => {
            panic!("an unfinished answer cannot complete: {result:?}");
        }
        answered = answered => answered.expect("upstream answered"),
    }
    assert!(upstream.await.expect("upstream task"), "upstream closed");
}

/// One media preparation case: operation, media, target, body, streaming
/// mode, and the member its rejection must name.
type MediaCase<'a> = (
    GatewayOperation,
    Option<MediaRequest>,
    &'a ProviderDeployment,
    Value,
    bool,
    &'static str,
);

/// Media request of `route` carrying one upload per listed field.
fn media_of(route: OpenAiMediaRoute, files: &[&str]) -> MediaRequest {
    MediaRequest {
        route,
        files: files.iter().map(|field| upload(field)).collect(),
    }
}

/// Asserts that preparation rejects every case under its expected member.
///
/// # Panics
///
/// Panics when a case is accepted or rejected under another member.
fn assert_media_rejections(cases: Vec<MediaCase<'_>>) {
    for (operation, media, target, body, stream, field) in cases {
        let error = prepare(
            IngressDialect::OpenAi,
            operation,
            stream,
            &body,
            target,
            media.as_ref(),
        )
        .expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
}

/// Media preparation requires a route of the requested family, never
/// streams, and passes Images and Audio only to `OpenAI`-protocol adapters.
///
/// # Panics
///
/// Panics when a case is accepted or rejected under the wrong member.
#[test]
fn media_requests_are_matched_to_their_family_and_adapter() {
    let [compatible, anthropic, _] = targets();
    let body = || json!({"model": "acme/m"});
    let generation = || Some(media_of(OpenAiMediaRoute::ImageGenerations, &[]));
    assert_media_rejections(vec![
        (
            GatewayOperation::Images,
            None,
            &compatible,
            body(),
            false,
            "operation",
        ),
        (
            GatewayOperation::Images,
            Some(media_of(OpenAiMediaRoute::AudioSpeech, &[])),
            &compatible,
            body(),
            false,
            "operation",
        ),
        (
            GatewayOperation::ChatCompletions,
            generation(),
            &compatible,
            body(),
            false,
            "operation",
        ),
        (
            GatewayOperation::Images,
            generation(),
            &anthropic,
            body(),
            false,
            "operation",
        ),
        (
            GatewayOperation::Images,
            generation(),
            &compatible,
            json!({"model": "acme/m", "stream": false}),
            false,
            "stream",
        ),
        (
            GatewayOperation::Audio,
            Some(media_of(OpenAiMediaRoute::AudioSpeech, &[])),
            &compatible,
            body(),
            true,
            "stream",
        ),
    ]);
}

/// Media preparation accepts only the route's file fields in their allowed
/// counts and passes an accepted edit through with the native model.
///
/// # Panics
///
/// Panics when a file set is accepted or rejected unexpectedly.
#[test]
fn media_files_are_matched_to_the_route() {
    let [compatible, ..] = targets();
    let body = || json!({"model": "acme/m"});
    assert_media_rejections(vec![
        (
            GatewayOperation::Images,
            Some(media_of(OpenAiMediaRoute::ImageEdits, &["mask"])),
            &compatible,
            body(),
            false,
            "image",
        ),
        (
            GatewayOperation::Images,
            Some(media_of(OpenAiMediaRoute::ImageEdits, &["image", "other"])),
            &compatible,
            body(),
            false,
            "other",
        ),
        (
            GatewayOperation::Images,
            Some(media_of(
                OpenAiMediaRoute::ImageVariations,
                &["image", "image"],
            )),
            &compatible,
            body(),
            false,
            "image",
        ),
        (
            GatewayOperation::Audio,
            Some(media_of(OpenAiMediaRoute::AudioTranslations, &[])),
            &compatible,
            body(),
            false,
            "file",
        ),
        (
            GatewayOperation::Audio,
            Some(media_of(OpenAiMediaRoute::AudioSpeech, &["file"])),
            &compatible,
            body(),
            false,
            "file",
        ),
    ]);
    let body = json!({"model": "acme/m", "prompt": "hat"});
    let edit = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::Images,
        false,
        &body,
        &compatible,
        Some(&media_of(
            OpenAiMediaRoute::ImageEdits,
            &["image[]", "image[]", "mask"],
        )),
    )
    .expect("an edit with images and a mask passes through");
    assert_eq!(native_json(&edit), json!({"model": "m", "prompt": "hat"}));
}

/// Batches lifecycle actions reach the `OpenAI` Files and Batches routes: an
/// upload carries the input file with every line's native model, creation
/// sends its body without a model, JSON answers return unchanged, file content
/// keeps its content type.
///
/// # Panics
///
/// Panics when a request or answer differs.
#[tokio::test]
async fn batch_actions_reach_their_routes_with_native_files() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"id":"file-up"}"#, "application/json"),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(r#"{"id":"batch_1"}"#, "application/json"),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files/file-out/content"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{\"custom_id\":\"a\"}\n", "application/octet-stream"),
        )
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-4o", json!("openai"), bearer());
    let line = json!({"custom_id": "a", "method": "POST", "url": "/v1/chat/completions", "body": {"model": "openai/gpt-4o", "messages": []}});
    let input = super::BatchInput::parse(format!("{line}\n").as_bytes()).expect("input parses");
    let secret = ProviderSecret::new("key".to_owned().into());
    let cancel = CancellationToken::new();
    let run = |body: Value, action: super::BatchAction| {
        let (dispatch, target, secret, cancel) = (&dispatch, &target, &secret, &cancel);
        async move {
            dispatch
                .dispatch(ProviderAttempt {
                    call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
                    ordinal: NonZeroU32::MIN,
                    operation: GatewayOperation::Batches,
                    ingress: IngressDialect::OpenAi,
                    deployment: target,
                    model: model_of(target),
                    credential: Some(secret),
                    body: &request(&body),
                    media: None,
                    batch: Some(&action),
                    stream: false,
                    capture: false,
                    deadline: later(),
                    cancel,
                    memory: &unbounded(),
                })
                .await
        }
    };

    let uploaded = run(
        json!({"purpose": "batch"}),
        super::BatchAction::UploadFile {
            filename: "in.jsonl".to_owned(),
            input,
        },
    )
    .await;
    assert!(
        matches!(&uploaded, AttemptResult::Completed { body, .. } if parsed(body) == json!({"id": "file-up"})),
        "{uploaded:?}"
    );
    let requests = server.received_requests().await.expect("recording");
    let sent = String::from_utf8_lossy(&requests[0].body);
    assert!(
        sent.contains("name=\"purpose\"\r\n\r\nbatch\r\n")
            && sent.contains(r#""model":"gpt-4o""#)
            && !sent.contains("openai/gpt-4o"),
        "the input file carries native models: {sent}"
    );

    let create = json!({"input_file_id": "file-up", "endpoint": "/v1/chat/completions", "completion_window": "24h"});
    let created = run(create.clone(), super::BatchAction::CreateBatch).await;
    assert!(
        matches!(&created, AttemptResult::Completed { body, .. } if parsed(body) == json!({"id": "batch_1"})),
        "{created:?}"
    );
    let requests = server.received_requests().await.expect("recording");
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[1].body).expect("json body"),
        create,
        "creation sends its body without a model"
    );

    let content = run(
        json!({}),
        super::BatchAction::FileContent("file-out".to_owned()),
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::Media(answer),
        ..
    } = content
    else {
        panic!("file content expected: {content:?}");
    };
    assert_eq!(answer.bytes, &b"{\"custom_id\":\"a\"}\n"[..]);
}

/// A non-`OpenAI` adapter rejects Batches before dispatch.
///
/// # Panics
///
/// Panics when preparation accepts Batches or names another field.
#[test]
fn batches_require_an_openai_protocol_adapter() {
    let [_, anthropic, _] = targets();
    let rejected = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::Batches,
        false,
        &json!({"input_file_id": "file-up"}),
        &anthropic,
        None,
    )
    .expect_err("Batches need an OpenAI-protocol adapter");
    assert_eq!(rejected.field, "operation");
}

/// Operations in published column order with their column headings.
const OPERATIONS: [(GatewayOperation, &str); 8] = [
    (GatewayOperation::ChatCompletions, "Chat Completions"),
    (GatewayOperation::Responses, "Responses"),
    (GatewayOperation::Embeddings, "Embeddings"),
    (GatewayOperation::Images, "Images"),
    (GatewayOperation::Audio, "Audio"),
    (GatewayOperation::Batches, "Batches"),
    (GatewayOperation::SystemOne, "Jev systemone"),
    (GatewayOperation::Decisions, "Gemini Decisions"),
];

/// One deployment per adapter with its published name.
fn adapters() -> [(&'static str, ProviderDeployment); 5] {
    [
        ("openai", deployment("openai/m", json!("openai"), bearer())),
        (
            "openai_compatible",
            deployment(
                "acme/m",
                json!({"openai_compatible": {"base_url": "https://acme.example/v1"}}),
                bearer(),
            ),
        ),
        (
            "anthropic",
            deployment("anthropic/m", json!("anthropic"), bearer()),
        ),
        ("gemini", deployment("gemini/m", json!("gemini"), bearer())),
        (
            "vertex",
            deployment(
                "vertex/m",
                json!({"vertex": {"project": "p", "location": "us-central1"}}),
                bearer(),
            ),
        ),
    ]
}

/// A representative `OpenAI` request of `operation`, with its media route.
fn representative(operation: GatewayOperation, stream: bool) -> (Value, Option<MediaRequest>) {
    let media = |route| {
        Some(MediaRequest {
            route,
            files: Vec::new(),
        })
    };
    let (mut body, media) = match operation {
        GatewayOperation::ChatCompletions => (
            json!({"model": "m", "max_completion_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            None,
        ),
        GatewayOperation::Responses | GatewayOperation::Embeddings => {
            (json!({"model": "m", "input": "hi"}), None)
        }
        GatewayOperation::Images => (
            json!({"model": "m", "prompt": "a cat"}),
            media(OpenAiMediaRoute::ImageGenerations),
        ),
        GatewayOperation::Audio => (
            json!({"model": "m", "input": "hi", "voice": "alloy"}),
            media(OpenAiMediaRoute::AudioSpeech),
        ),
        GatewayOperation::Batches => (json!({"input_file_id": "file-1"}), None),
        GatewayOperation::SystemOne => (jev_body(), None),
        GatewayOperation::Decisions => (decisions_body(), None),
    };
    if stream {
        body["stream"] = Value::Bool(true);
    }
    (body, media)
}

/// Request preparation agrees with the typed capability source for every
/// adapter and operation: a served operation prepares buffered, and streamed
/// exactly when it streams; an unserved one is rejected before dispatch.
///
/// # Panics
///
/// Panics when preparation and the capability source disagree.
#[test]
fn preparation_matches_the_typed_capability_source() {
    for (name, target) in adapters() {
        for (operation, _) in OPERATIONS {
            let served = target.adapter.serves(operation);
            for stream in [false, true] {
                let (body, media) = representative(operation, stream);
                // Decisions has only its native route.
                let ingress = if operation == GatewayOperation::Decisions {
                    IngressDialect::GeminiDecisions
                } else {
                    IngressDialect::OpenAi
                };
                let prepared = prepare(ingress, operation, stream, &body, &target, media.as_ref());
                assert_eq!(
                    prepared.is_ok(),
                    served && (!stream || operation.streams()),
                    "{name} {operation:?} stream={stream}: {prepared:?}"
                );
            }
        }
    }
}

/// Dispatches one two-input, two-dimension embeddings request in `encoding`
/// to a mock provider answering `answer`, and checks the provider was called
/// exactly once.
///
/// # Panics
///
/// Panics when the mock server records other than one request.
async fn embeddings_attempt(encoding: &str, answer: &Value) -> AttemptResult {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .mount(&server)
        .await;
    let target = deployment("openai/text-embedding-3-small", json!("openai"), bearer());
    let secret = ProviderSecret::new("key".to_owned().into());
    let cancel = CancellationToken::new();
    let body = json!({"model": "openai/text-embedding-3-small", "input": ["a", "b"],
        "dimensions": 2, "encoding_format": encoding});
    let result = dispatch(&server)
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabd)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::Embeddings,
            ingress: IngressDialect::OpenAi,
            deployment: &target,
            model: model_of(&target),
            credential: Some(&secret),
            body: &request(&body),
            media: None,
            batch: None,
            stream: false,
            capture: false,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await;
    received(&server).await;
    result
}

/// An embeddings answer that ignores the request fails after its one provider
/// request instead of succeeding: a vector length other than the requested
/// `dimensions`, fewer items than inputs, a duplicate, missing, or reordered
/// `index`, a vector in the representation the request did not ask for, a
/// base64 vector with an invalid alphabet or padding, and a base64 vector of
/// the wrong decoded length. A faithful float or base64 answer still returns
/// unchanged.
///
/// # Panics
///
/// Panics when a weakened answer succeeds, a faithful one fails, or the
/// provider is not called exactly once.
#[tokio::test]
async fn embeddings_answers_that_ignore_the_request_fail() {
    // Two little-endian f32 values are eight bytes: 12 base64 characters.
    let two = "AAAAAAAAgD8=";
    let three = "AAAAAAAAgD8AAIA/";
    let item = |index: u64, embedding: Value| json!({"object": "embedding", "index": index, "embedding": embedding});
    for (encoding, data, faithful) in [
        (
            "float",
            json!([item(0, json!([0.1, 0.2])), item(1, json!([0.3, 0.4]))]),
            true,
        ),
        (
            "base64",
            json!([item(0, json!(two)), item(1, json!(two))]),
            true,
        ),
        (
            "float",
            json!([item(1, json!([0.3, 0.4])), item(0, json!([0.1, 0.2]))]),
            false,
        ),
        (
            "base64",
            json!([item(1, json!(two)), item(0, json!(two))]),
            false,
        ),
        (
            "float",
            json!([item(0, json!(two)), item(1, json!(two))]),
            false,
        ),
        (
            "base64",
            json!([item(0, json!([0.1, 0.2])), item(1, json!([0.3, 0.4]))]),
            false,
        ),
        (
            "base64",
            json!([item(0, json!("AAAA!AAAgD8=")), item(1, json!(two))]),
            false,
        ),
        (
            "base64",
            json!([item(0, json!("AAAAAAAAgD8")), item(1, json!(two))]),
            false,
        ),
        (
            "float",
            json!([item(0, json!([0.1, 0.2, 0.3])), item(1, json!([0.3, 0.4]))]),
            false,
        ),
        ("float", json!([item(0, json!([0.1, 0.2]))]), false),
        (
            "float",
            json!([item(0, json!([0.1, 0.2])), item(0, json!([0.3, 0.4]))]),
            false,
        ),
        (
            "float",
            json!([item(0, json!([0.1, 0.2])), item(2, json!([0.3, 0.4]))]),
            false,
        ),
        (
            "base64",
            json!([item(0, json!(two)), item(1, json!(three))]),
            false,
        ),
    ] {
        let answer = json!({"object": "list", "data": data, "model": "m",
            "usage": {"prompt_tokens": 5, "total_tokens": 5}});
        let result = embeddings_attempt(encoding, &answer).await;
        match result {
            AttemptResult::Completed {
                body: ResponseBody::Json(raw),
                ..
            } if faithful => {
                assert_eq!(
                    serde_json::from_str::<Value>(raw.get()).expect("json"),
                    answer
                );
            }
            AttemptResult::Failed {
                class: FailureClass::Rejected,
                ..
            } if !faithful => {}
            other => panic!("{answer} (faithful: {faithful}) answered {other:?}"),
        }
    }
}

/// Generated speech past the transport's answer bound ends unterminated, so
/// the caller aborts instead of receiving truncated audio as success, and
/// the relay reports a failed end.
///
/// # Panics
///
/// Panics when the oversized answer ends terminated or does not end failed.
#[tokio::test]
async fn speech_answers_past_their_bound_abort() {
    let server = MockServer::start().await;
    let limit = skald_providers::TransportConfig::default().max_response_bytes;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![7_u8; limit + 1], "audio/mpeg"))
        .mount(&server)
        .await;
    let spoken = media_attempt(
        &dispatch(&server),
        &deployment("openai/gpt-4o", json!("openai"), bearer()),
        GatewayOperation::Audio,
        &json!({"model": "openai/gpt-4o", "input": "hi", "voice": "alloy"}),
        &MediaRequest {
            route: OpenAiMediaRoute::AudioSpeech,
            files: Vec::new(),
        },
    )
    .await;
    let (audio, aborted, end) = collect(spoken).await;
    assert!(aborted, "an oversized answer aborts");
    assert!(audio.len() <= limit, "{} bytes relayed", audio.len());
    assert_eq!(end.outcome, GatewayCallOutcome::Failed);
}

/// Dropping a relayed speech stream after its first chunk closes the upstream
/// connection instead of reading the rest of the audio.
///
/// # Panics
///
/// Panics when the stream does not open, the first chunk differs, or the
/// upstream connection stays open.
#[tokio::test]
async fn dropping_a_speech_stream_closes_the_upstream_connection() {
    let (port, upstream) = held_stream("abc").await;
    let spoken = media_attempt(
        &HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds"),
        &deployment(
            "acme/m",
            json!({"openai_compatible": {"base_url": format!("http://127.0.0.1:{port}/v1")}}),
            bearer(),
        ),
        GatewayOperation::Audio,
        &json!({"input": "hi", "voice": "alloy"}),
        &MediaRequest {
            route: OpenAiMediaRoute::AudioSpeech,
            files: Vec::new(),
        },
    )
    .await;
    let AttemptResult::Completed {
        body: ResponseBody::MediaStream { mut events, .. },
        ..
    } = spoken
    else {
        panic!("speech stream expected: {spoken:?}");
    };
    let first = events.recv().await.expect("first chunk").expect("chunk");
    assert_eq!(&*first, b"abc");
    drop(events);
    assert!(upstream.await.expect("upstream task"), "upstream closed");
}

/// Responses streams that end in `response.failed` or `response.incomplete`
/// relay unchanged and terminate cleanly, but end failed rather than
/// successful.
///
/// # Panics
///
/// Panics when either stream aborts, changes bytes, or ends successfully.
#[tokio::test]
async fn failed_and_incomplete_responses_streams_end_failed() {
    let server = MockServer::start().await;
    for kind in ["failed", "incomplete"] {
        let body = format!(
            "event: response.{kind}\ndata: {{\"type\":\"response.{kind}\",\"response\":{{\"id\":\"r1\",\"status\":\"{kind}\"}}}}\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(wiremock::matchers::body_partial_json(
                json!({"input": kind}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.clone(), "text/event-stream"),
            )
            .mount(&server)
            .await;
        let (bytes, aborted, end) = open_stream(
            &dispatch(&server),
            GatewayOperation::Responses,
            IngressDialect::OpenAi,
            deployment("openai/gpt-5", json!("openai"), bearer()),
            json!({"model": "m", "input": kind, "stream": true}),
            later(),
            CancellationToken::new(),
        )
        .await;
        assert!(!aborted, "response.{kind} terminates the stream");
        assert_eq!(String::from_utf8(bytes).expect("utf-8"), body);
        assert_eq!(end.outcome, GatewayCallOutcome::Failed, "response.{kind}");
    }
}

/// Runs one chat attempt of `body` against `deployment` with response
/// capture selected and credential `secret`.
async fn capturing(
    dispatch: &HttpProviderDispatch,
    deployment: &ProviderDeployment,
    secret: &str,
    body: &Value,
    stream: bool,
) -> AttemptResult {
    let secret = ProviderSecret::new(secret.to_owned().into());
    let cancel = CancellationToken::new();
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::ChatCompletions,
            ingress: IngressDialect::OpenAi,
            deployment,
            model: model_of(deployment),
            credential: Some(&secret),
            body: &request(body),
            media: None,
            batch: None,
            stream,
            capture: true,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// Selected capture removes the attempt's credential from a buffered answer
/// and from streamed events echoing it under innocuous nested keys, while the
/// caller's bytes stay unchanged; unselected attempts keep nothing, and
/// streamed content past the capture ceiling drops only the capture.
///
/// # Panics
///
/// Panics when the caller's bytes change, the capture keeps the credential,
/// unselected content is kept, or oversized content is captured.
#[tokio::test]
async fn selected_capture_is_scrubbed_bounded_and_leaves_answers_unchanged() {
    const CANARY: &str = "sk-capture-canary-77";
    let server = MockServer::start().await;
    let answer = format!(
        r#"{{"id":"c1","choices":[],"meta":{{"echo":{{"note":"{CANARY}"}}}},"x":"\u00e9 é","usage":{{"total_tokens":8,"prompt_tokens":3,"completion_tokens":5}}}}"#
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            json!({"user": "buffered"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(answer.clone(), "application/json"))
        .mount(&server)
        .await;
    let events = format!(
        "data: {{\"id\":\"c1\",\"choices\":[],\"meta\":{{\"echo\":\"{CANARY}\"}}}}\n\ndata: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            json!({"user": "streamed"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(events.clone(), "text/event-stream"))
        .mount(&server)
        .await;
    let filler = "x".repeat(GATEWAY_JSON_MAX_BYTES / 2 + 1);
    let oversized = format!(
        "data: {{\"filler\":\"{filler}\"}}\n\ndata: {{\"filler\":\"{filler}\"}}\n\ndata: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            json!({"user": "oversized"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(oversized.clone(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-5", json!("openai"), bearer());
    let chat = |user: &str, stream: bool| json!({"model": "m", "messages": [], "user": user, "stream": stream});

    let buffered = capturing(&dispatch, &target, CANARY, &chat("buffered", false), false).await;
    let AttemptResult::Completed {
        body: ResponseBody::Json(raw),
        capture: Some(ResponseCapture::Json(capture)),
        usage,
    } = buffered
    else {
        panic!("captured JSON expected: {buffered:?}");
    };
    assert_eq!(raw.get(), answer, "the caller's answer is unchanged");
    assert!(!capture.to_string().contains(CANARY), "{capture}");
    assert_eq!(capture["meta"]["echo"]["note"], "");
    assert_eq!(capture["x"], "é é");
    assert!(usage.normalized.is_some(), "{usage:?}");
    // The usage decode is the capture's only decode, and only when selected.
    for selected in [true, false] {
        let (bytes, mapped, decoded) = super::complete(
            super::Answer::Native(answer.clone()),
            super::Wire::OpenAi,
            false,
            selected,
            "c1",
            "m",
        )
        .expect("native answer maps");
        assert_eq!(bytes.get(), answer, "the caller's answer is unchanged");
        assert_eq!(mapped, usage);
        let expected = selected.then(|| serde_json::from_str::<Value>(&answer).expect("json"));
        assert_eq!(decoded, expected, "selected: {selected}");
    }
    let unselected = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &target,
        Some(CANARY),
        &chat("buffered", false),
    )
    .await;
    assert!(
        matches!(unselected, AttemptResult::Completed { capture: None, .. }),
        "{unselected:?}"
    );

    let (bytes, aborted, end) =
        collect(capturing(&dispatch, &target, CANARY, &chat("streamed", true), true).await).await;
    assert!(!aborted);
    assert_eq!(String::from_utf8(bytes).expect("utf-8"), events);
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    let Some(ResponseCapture::Json(capture)) = end.capture else {
        panic!("selected streamed content is captured as JSON");
    };
    assert!(!capture.to_string().contains(CANARY), "{capture}");
    assert_eq!(
        capture,
        json!([{"id": "c1", "choices": [], "meta": {"echo": ""}}])
    );

    let (bytes, aborted, end) =
        collect(capturing(&dispatch, &target, CANARY, &chat("oversized", true), true).await).await;
    assert!(!aborted);
    assert_eq!(
        bytes.len(),
        oversized.len(),
        "the caller still gets every byte"
    );
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(end.capture, None, "content past the ceiling drops capture");
}

/// Runs one image generation attempt of `prompt` against `deployment` with
/// response capture selected and credential `secret`.
async fn image_capturing(
    dispatch: &HttpProviderDispatch,
    deployment: &ProviderDeployment,
    prompt: &str,
    secret: &str,
) -> AttemptResult {
    let secret = ProviderSecret::new(secret.to_owned().into());
    let cancel = CancellationToken::new();
    let media = MediaRequest {
        route: OpenAiMediaRoute::ImageGenerations,
        files: Vec::new(),
    };
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::Images,
            ingress: IngressDialect::OpenAi,
            deployment,
            model: model_of(deployment),
            credential: Some(&secret),
            body: &request(&json!({"model": "openai/gpt-4o", "prompt": prompt})),
            media: Some(&media),
            batch: None,
            stream: false,
            capture: true,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// Selected capture drops every projection holding the attempt's credential as
/// valid base64, which literal removal cannot see and capture would persist as
/// decoded object bytes or canonical member names: an image `b64_json`, a
/// media `data` member, a base64 `data:` URL, a member name, and a streamed
/// event. The caller's bytes stay unchanged and benign encoded media and
/// member names are still projected.
///
/// # Panics
///
/// Panics when a caller's bytes change, an encoded credential is projected, or
/// benign encoded media is not.
#[tokio::test]
async fn selected_capture_drops_valid_base64_credentials() {
    const CANARY: &str = "sk-encoded-canary-31";
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("PNG{CANARY}PNG"));
    let server = MockServer::start().await;
    let answers = [
        (
            "b64",
            json!({"created": 1, "data": [{"b64_json": encoded}]}),
        ),
        (
            "data",
            json!({"created": 1, "data": [{"mime_type": "image/png", "data": encoded}]}),
        ),
        (
            "url",
            json!({"created": 1, "data": [{"url": format!("data:image/png;base64,{encoded}")}]}),
        ),
        (
            "key",
            json!({"created": 1, "data": [{encoded.as_str(): "x"}]}),
        ),
        (
            "benign",
            json!({"created": 1, "data": [{"b64_json": "aGk="}]}),
        ),
        ("benign-key", json!({"created": 1, "data": [{"aGk=": "x"}]})),
    ];
    for (prompt, answer) in &answers {
        Mock::given(method("POST"))
            .and(path("/v1/images/generations"))
            .and(wiremock::matchers::body_partial_json(
                json!({"prompt": prompt}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(answer.to_string(), "application/json"),
            )
            .mount(&server)
            .await;
    }
    let events = format!(
        "data: {{\"id\":\"c1\",\"choices\":[],\"b64_json\":\"{encoded}\"}}\n\ndata: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(
            json!({"user": "streamed"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(events.clone(), "text/event-stream"))
        .mount(&server)
        .await;
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-4o", json!("openai"), bearer());
    for (prompt, answer) in &answers {
        let generated = image_capturing(&dispatch, &target, prompt, CANARY).await;
        let AttemptResult::Completed {
            body: ResponseBody::Json(raw),
            capture,
            ..
        } = generated
        else {
            panic!("{prompt} image JSON expected: {generated:?}");
        };
        assert_eq!(
            serde_json::from_str::<Value>(raw.get()).expect("json"),
            *answer,
            "{prompt} caller answer is unchanged"
        );
        let expected = prompt
            .starts_with("benign")
            .then(|| ResponseCapture::Json(answer.clone()));
        assert_eq!(capture, expected, "{prompt} capture");
    }

    let (bytes, aborted, end) = collect(
        capturing(
            &dispatch,
            &target,
            CANARY,
            &json!({"model": "m", "messages": [], "user": "streamed", "stream": true}),
            true,
        )
        .await,
    )
    .await;
    assert!(!aborted);
    assert_eq!(String::from_utf8(bytes).expect("utf-8"), events);
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(
        end.capture, None,
        "an encoded streamed credential drops capture"
    );
}

/// A provider refusal holding the resolved credential as valid base64, which
/// capture would retain or decode into an object, relays only its status: a
/// JSON `data:` URL value, a JSON member name, non-JSON plain base64, and a
/// non-JSON base64 `data:` URL. Unrelated non-JSON text still relays.
///
/// # Panics
///
/// Panics when an attempt is not a 401 refusal, an encoded body holds the
/// encoding, or the unrelated text is not relayed.
#[tokio::test]
async fn refusals_holding_an_encoded_credential_relay_only_their_status() {
    const CANARY: &str = "sk-encoded-canary-32";
    let encoded = base64::engine::general_purpose::STANDARD.encode(CANARY);
    let server = MockServer::start().await;
    let refusals = [
        (
            "value",
            json!({"error": {"message": "bad key", "param": format!("data:text/plain;base64,{encoded}")}})
                .to_string(),
        ),
        (
            "key",
            json!({"error": {"message": "bad key", encoded.as_str(): "x"}}).to_string(),
        ),
        ("plain", encoded.clone()),
        ("url", format!("data:text/plain;base64,{encoded}")),
        ("benign", "rate limited, retry later".to_owned()),
    ];
    for (user, body) in &refusals {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_partial_json(json!({"user": user})))
            .respond_with(ResponseTemplate::new(401).set_body_raw(body.clone(), "text/plain"))
            .mount(&server)
            .await;
    }
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-4o", json!("openai"), bearer());
    for (user, _) in &refusals {
        let refused = capturing(
            &dispatch,
            &target,
            CANARY,
            &json!({"model": "m", "messages": [], "user": user}),
            false,
        )
        .await;
        let AttemptResult::Refused {
            status: 401, body, ..
        } = &refused
        else {
            panic!("{user} refusal expected: {refused:?}");
        };
        if *user == "benign" {
            assert_eq!(*body, json!("rate limited, retry later"));
        } else {
            assert!(!body.to_string().contains(&encoded), "{user}: {body}");
            assert!(body.to_string().contains("HTTP 401"), "{user}: {body}");
        }
    }
}

/// Streams that stay open after a valid terminator settle as soon as the
/// terminator is delivered: native Chat Completions, native Responses, and a
/// translated Anthropic stream all succeed well before the deadline, deliver
/// nothing after the terminator, keep a capture matching the delivered
/// events, and close the upstream connection.
///
/// # Panics
///
/// Panics when a stream waits for the upstream to close, relays a
/// post-terminator byte, ends other than successful, keeps a capture that
/// does not match the delivered events, or leaves the upstream open.
#[tokio::test]
async fn held_open_streams_settle_at_their_terminator() {
    const CHAT: &str = "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n";
    const RESPONSES: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n";
    const ANTHROPIC: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    const LATE: &str = "data: {\"type\":\"late\"}\n\n";
    let cases: [(GatewayOperation, &'static str, &str, Value, usize); 3] = [
        (
            GatewayOperation::ChatCompletions,
            concat!(
                "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\ndata: [DONE]\n\n",
                "data: {\"type\":\"late\"}\n\n"
            ),
            "openai",
            chat_stream(),
            1,
        ),
        (
            GatewayOperation::Responses,
            concat!(
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3}}}\n\n",
                "data: {\"type\":\"late\"}\n\n"
            ),
            "openai",
            json!({"model": "m", "input": "hi", "stream": true}),
            1,
        ),
        (
            GatewayOperation::ChatCompletions,
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                "data: {\"type\":\"late\"}\n\n"
            ),
            "anthropic",
            json!({"model": "m", "max_tokens": 5, "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
            2,
        ),
    ];
    for (operation, frame, adapter, body, kept) in cases {
        let (port, upstream) = held_stream(frame).await;
        let (target, dispatch) = held_target(adapter, port);
        let secret = ProviderSecret::new("key".to_owned().into());
        let cancel = CancellationToken::new();
        let result = dispatch
            .dispatch(ProviderAttempt {
                call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
                ordinal: NonZeroU32::MIN,
                operation,
                ingress: IngressDialect::OpenAi,
                deployment: &target,
                model: model_of(&target),
                credential: Some(&secret),
                body: &request(&body),
                media: None,
                batch: None,
                stream: true,
                capture: true,
                deadline: later(),
                cancel: &cancel,
                memory: &unbounded(),
            })
            .await;
        let (bytes, aborted, end) = tokio::time::timeout(Duration::from_secs(10), collect(result))
            .await
            .expect("the stream settles at its terminator, not at connection close");
        let text = String::from_utf8(bytes).expect("utf-8");
        assert!(!aborted, "{text}");
        assert_eq!(end.outcome, GatewayCallOutcome::Succeeded, "{text}");
        assert!(!text.contains("late"), "no post-terminator byte: {text}");
        match adapter {
            "anthropic" => {
                assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
                assert!(frame.starts_with(ANTHROPIC));
            }
            _ => assert!(
                text == CHAT || text == RESPONSES,
                "native bytes relay exactly through the terminator: {text}"
            ),
        }
        assert!(normalized(&end).is_some(), "terminator usage is reported");
        let Some(ResponseCapture::Json(capture)) = end.capture else {
            panic!("selected capture is kept as JSON");
        };
        let kept_events = capture.as_array().expect("captured events");
        assert_eq!(kept_events.len(), kept, "{capture}");
        assert!(!capture.to_string().contains("late"), "{capture}");
        assert!(upstream.await.expect("upstream task"), "upstream closed");
        assert!(frame.ends_with(LATE));
    }
}

/// Deployment and dispatch reaching a held upstream on `port`: the built-in
/// Anthropic endpoint for `anthropic`, otherwise an `OpenAI`-compatible base URL.
///
/// # Panics
///
/// Panics when the URL or dispatch cannot be built.
fn held_target(adapter: &str, port: u16) -> (ProviderDeployment, HttpProviderDispatch) {
    let base = url::Url::parse(&format!("http://127.0.0.1:{port}")).expect("url");
    if adapter == "anthropic" {
        let endpoints = BuiltinEndpoints {
            anthropic: Some(base),
            ..BuiltinEndpoints::default()
        };
        return (
            deployment("anthropic/claude", json!("anthropic"), api_key("x-api-key")),
            HttpProviderDispatch::new(EndpointPolicy::new(false), endpoints)
                .expect("dispatch builds"),
        );
    }
    (
        deployment(
            "acme/m",
            json!({"openai_compatible": {"base_url": format!("{base}v1")}}),
            bearer(),
        ),
        HttpProviderDispatch::new(EndpointPolicy::new(false), BuiltinEndpoints::default())
            .expect("dispatch builds"),
    )
}

/// A native non-JSON event other than the `[DONE]` sentinel relays unchanged
/// but drops the whole selected capture; a stream of JSON events and the
/// sentinel keeps its capture.
///
/// # Panics
///
/// Panics when the caller's bytes change, the stream fails, or the capture is
/// kept for a non-JSON event or dropped for a representable stream.
#[tokio::test]
async fn native_non_json_events_drop_selected_capture() {
    let server = MockServer::start().await;
    let valid = "data: {\"id\":\"c1\",\"choices\":[]}\n\ndata: [DONE]\n\n";
    let opaque = "data: {\"id\":\"c1\",\"choices\":[]}\n\ndata: keep-alive\n\ndata: [DONE]\n\n";
    for (user, answer) in [("valid", valid), ("opaque", opaque)] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(wiremock::matchers::body_partial_json(json!({"user": user})))
            .respond_with(ResponseTemplate::new(200).set_body_raw(answer, "text/event-stream"))
            .mount(&server)
            .await;
    }
    let dispatch = dispatch(&server);
    let target = deployment("openai/gpt-5", json!("openai"), bearer());
    for (user, answer, kept) in [("valid", valid, true), ("opaque", opaque, false)] {
        let body = json!({"model": "m", "messages": [], "user": user, "stream": true});
        let (bytes, aborted, end) =
            collect(capturing(&dispatch, &target, "key", &body, true).await).await;
        assert!(!aborted);
        assert_eq!(String::from_utf8(bytes).expect("utf-8"), answer);
        assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
        assert_eq!(end.capture.is_some(), kept, "{user}: {:?}", end.capture);
    }
}

/// A Gemini answer truncated before the model speaks still reaches the caller.
///
/// When thinking exhausts the output budget Gemini returns a `MAX_TOKENS`
/// candidate whose `content` is `{}`, with no `role` and no `parts`. That
/// answer must translate into an ordinary `length` choice with no content
/// rather than failing the call: a decode refusal here surfaces to the caller
/// as `502` on an exchange the provider completed and billed.
#[tokio::test]
async fn a_truncated_gemini_candidate_becomes_a_length_choice() {
    let server = MockServer::start().await;
    answer(
        &server,
        "/v1beta/models/gemini-2.5-flash:generateContent",
        "x-goog-api-key",
        "g-key",
        json!({
            "candidates": [{"content": {}, "finishReason": "MAX_TOKENS", "index": 0}],
            "usageMetadata": {"promptTokenCount": 8, "thoughtsTokenCount": 13, "totalTokenCount": 21},
        }),
    )
    .await;
    let gemini = deployment(
        "gemini/gemini-2.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    );
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &gemini,
        Some("g-key"),
        &json!({"model": "gemini/gemini-2.5-flash", "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await;
    let AttemptResult::Completed { body, usage, .. } = &result else {
        panic!("the truncated answer completes the attempt: {result:?}");
    };
    let answer = parsed(body);
    assert_eq!(answer["choices"][0]["finish_reason"], json!("length"));
    assert_eq!(answer["choices"][0]["message"]["content"], Value::Null);
    assert_eq!(
        usage.normalized,
        Some(tokens_with(8, 13, &[("reasoning_output_tokens", 13)]))
    );
}

/// Native Jev `systemone` body holding one question of each form; the state
/// carries quotes and a newline, which typed text carries verbatim.
fn jev_body() -> Value {
    json!({
        "model": "jev-latest",
        "state": "Thanks, \"happy\" to help!\nAnything else?",
        "questions": jev_questions(),
    })
}

/// One question of each Jev form.
fn jev_questions() -> Value {
    json!({
        "helpful": {"type": "noul", "instructions": "Is the answer helpful?"},
        "tone": {"type": "choice", "instructions": "Tone?",
                 "criteria": {"polite": "courteous", "rude": "curt"}},
        "quality": {"type": "score", "instructions": "Quality?",
                    "criteria": ["poor", "ok", "great"]},
    })
}

/// The documented live Jev answer to [`jev_body`].
fn jev_answer() -> Value {
    json!({
        "model": "jev-1.13.0",
        "answers": {
            "helpful": {"type": "noul", "noul": 0.93},
            "tone": {"type": "choice", "choice": "polite", "confidence": 0.76,
                     "probabilities": {"polite": 0.88, "rude": 0.12}},
            "quality": {"type": "score", "score": 1.1, "confidence": 0.79,
                        "legend": {"0": "poor", "1": "ok", "2": "great"},
                        "probabilities": {"0": 0.02, "1": 0.86, "2": 0.12}},
        },
        "usage": {"input_tokens": 378, "output_tokens": 65},
    })
}

/// Jev deployment of `jev/jev-latest` with bearer credential `cred`.
///
/// # Panics
/// Panics when the fixture is not a valid deployment.
fn jev_deployment() -> ProviderDeployment {
    serde_json::from_value(json!({
        "name": "jev",
        "models": ["jev-latest"],
        "adapter": "jev",
        "auth": bearer(),
    }))
    .expect("jev deployment")
}

/// Chat Completions pass-through of [`jev_body`]: earlier turns of any role
/// precede the last user message, whose text is the typed Jev request without
/// its model.
fn jev_chat() -> Value {
    let request = json!({"state": jev_body()["state"], "questions": jev_questions()});
    json!({"model": "jev/jev-latest", "messages": [
        {"role": "system", "content": "Judge the reply."},
        {"role": "user", "content": "an earlier turn"},
        {"role": "assistant", "content": "noted"},
        {"role": "user", "content": request.to_string()},
    ]})
}

/// Runs one buffered Jev attempt of `body` as `operation` in `ingress`.
async fn jev_attempt(
    dispatch: &HttpProviderDispatch,
    operation: GatewayOperation,
    ingress: IngressDialect,
    body: &Value,
) -> AttemptResult {
    let target = jev_deployment();
    let secret = ProviderSecret::new("cred".to_owned().into());
    let cancel = CancellationToken::new();
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xbee)),
            ordinal: NonZeroU32::MIN,
            operation,
            ingress,
            deployment: &target,
            model: model_of(&target),
            credential: Some(&secret),
            body: &request(body),
            media: None,
            batch: None,
            stream: false,
            capture: false,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// [`jev_body`] with the question `helpful` replaced by `question`.
fn jev_with_question(question: Value) -> Value {
    let mut body = jev_body();
    body["questions"]["helpful"] = question;
    body
}

/// Bad Jev forms, native broken bounds, chat whose last user message is not a
/// typed Jev request (ordinary text, a `model` member, non-text parts, an
/// unknown question form), streaming, and every other dialect are refused by
/// preparation, so they never reach the provider; Jev bodies never reach
/// `OpenAI` adapters either. The last user message is read even when a later
/// assistant turn follows it.
///
/// # Panics
///
/// Panics when an unrepresentable request prepares or reaches the provider.
#[tokio::test]
async fn jev_bad_forms_are_rejected_before_provider_io() {
    let jev = jev_deployment();
    let one = GatewayOperation::SystemOne;
    let mut extra = jev_body();
    extra["temperature"] = json!(0.2);
    let mut structured_state = jev_body();
    structured_state["state"] = json!({"answer": "hi"});
    let chat = GatewayOperation::ChatCompletions;
    let ordinary = json!({"model": "jev/jev-latest",
        "messages": [{"role": "user", "content": "Is this reply helpful?"}]});
    let with_model = json!({"model": "jev/jev-latest",
        "messages": [{"role": "user", "content": jev_body().to_string()}]});
    let mut answered_last = jev_chat();
    answered_last["messages"]
        .as_array_mut()
        .expect("messages")
        .push(json!({"role": "assistant", "content": "done"}));
    let mut image = jev_chat();
    image["messages"][3]["content"] = json!([
        {"type": "text", "text": "{}"},
        {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
    ]);
    let mut streamed = jev_chat();
    streamed["stream"] = json!(true);
    let mut unknown_form = jev_chat();
    unknown_form["messages"][3]["content"] = json!(
        json!({"state": "s", "questions": {"helpful": {"type": "essay", "instructions": "x"}}})
            .to_string()
    );
    let cases = [
        (IngressDialect::Jev, one, extra, false, "body"),
        (IngressDialect::Jev, one, structured_state, false, "body"),
        (
            IngressDialect::Jev,
            one,
            jev_with_question(json!({"type": "essay", "instructions": "x"})),
            false,
            "body",
        ),
        (
            IngressDialect::Jev,
            one,
            jev_with_question(json!({"type": "score", "instructions": "x", "criteria": ["one"]})),
            false,
            "questions.helpful.criteria",
        ),
        (
            IngressDialect::Jev,
            one,
            jev_with_question(json!({"type": "noul", "instructions": " "})),
            false,
            "questions.helpful.instructions",
        ),
        (IngressDialect::Jev, one, jev_body(), true, "stream"),
        (
            IngressDialect::OpenAi,
            chat,
            ordinary.clone(),
            false,
            "messages",
        ),
        (IngressDialect::OpenAi, chat, with_model, false, "messages"),
        (IngressDialect::OpenAi, chat, image, false, "messages"),
        (IngressDialect::OpenAi, chat, streamed, true, "stream"),
        (
            IngressDialect::OpenAi,
            chat,
            unknown_form,
            false,
            "messages",
        ),
        (IngressDialect::OpenAi, one, jev_body(), false, "operation"),
    ];
    for (ingress, operation, body, stream, field) in cases {
        let error = prepare(ingress, operation, stream, &body, &jev, None).expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
    assert!(
        matches!(
            prepare(
                IngressDialect::OpenAi,
                chat,
                false,
                &answered_last,
                &jev,
                None
            ),
            Ok(Prepared::Jev(_))
        ),
        "the last user message is read even when an assistant turn follows it"
    );
    let openai = deployment("openai/m", json!("openai"), bearer());
    assert_eq!(
        prepare(IngressDialect::Jev, one, false, &jev_body(), &openai, None)
            .expect_err("a Jev body never reaches OpenAI")
            .field,
        "body"
    );

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jev_answer()))
        .expect(0)
        .mount(&server)
        .await;
    let result = jev_attempt(&dispatch(&server), chat, IngressDialect::OpenAi, &ordinary).await;
    assert!(
        matches!(
            result,
            AttemptResult::Failed {
                class: FailureClass::Rejected,
                ..
            }
        ),
        "{result:?}"
    );
}

/// Expected accounting of [`jev_answer`]'s usage.
fn jev_usage() -> AttemptUsage {
    let amount = |dimension: &str, quantity: &str| GatewayUsageAmount {
        dimension: dimension.to_owned(),
        unit: "tokens".to_owned(),
        quantity: Decimal::new(quantity).expect("decimal"),
    };
    AttemptUsage {
        provider_usage_json: Some(r#"{"input_tokens":378,"output_tokens":65}"#.to_owned()),
        normalized: Some(vec![
            amount("input_tokens", "378"),
            amount("output_tokens", "65"),
        ]),
    }
}

/// A Jev call sends the typed question request with the deployment's model
/// and bearer credential, returns Jev's typed answer, and accounts usage from
/// Jev's own usage.
///
/// # Panics
///
/// Panics when the request, answer, or usage diverge.
#[tokio::test]
async fn jev_answers_return_typed_with_usage() {
    let server = MockServer::start().await;
    answer(
        &server,
        "/v1/systemone",
        "authorization",
        "Bearer cred",
        jev_answer(),
    )
    .await;

    let mut asked = jev_body();
    asked["model"] = json!("jev-preview");
    let result = jev_attempt(
        &dispatch(&server),
        GatewayOperation::SystemOne,
        IngressDialect::Jev,
        &asked,
    )
    .await;
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("completes: {result:?}");
    };
    assert_eq!(parsed(&body), jev_answer());
    assert_eq!(usage, jev_usage());

    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json body");
    assert_eq!(
        sent,
        jev_body(),
        "the deployment's model replaces the caller's"
    );
}

/// An answer without usage returns with usage unknown, never fabricated.
///
/// # Panics
///
/// Panics when usage is invented.
#[tokio::test]
async fn jev_omitted_usage_stays_unknown() {
    let server = MockServer::start().await;
    let mut bare = jev_answer();
    bare.as_object_mut().expect("object").remove("usage");
    answer(
        &server,
        "/v1/systemone",
        "authorization",
        "Bearer cred",
        bare.clone(),
    )
    .await;

    let result = jev_attempt(
        &dispatch(&server),
        GatewayOperation::SystemOne,
        IngressDialect::Jev,
        &jev_body(),
    )
    .await;
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("completes: {result:?}");
    };
    assert_eq!(parsed(&body), bare);
    assert_eq!(usage, AttemptUsage::default());
}

/// Every Jev refusal relays through the shared refusal path exactly as for
/// other providers, on both routes: the upstream status relays, the native
/// route carries Jev's own body and the Chat Completions route an `OpenAI`
/// error envelope, neither carries the credential, no Wyrd code is invented,
/// and the retry class follows the status (throttling and server errors may
/// succeed elsewhere; validation and credential refusals never retry).
///
/// # Panics
///
/// Panics when a refusal is remapped, mis-classified, or leaks the credential.
#[tokio::test]
async fn jev_refusals_relay_like_other_providers() {
    for (status, retryable) in [
        (400_u16, false),
        (401, false),
        (403, false),
        (422, false),
        (429, true),
        (500, true),
        (529, true),
    ] {
        let server = MockServer::start().await;
        let detail = json!({"detail": {"error_type": "api_usage_error",
            "message": "Invalid request for key cred"}});
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(status).set_body_json(detail))
            .mount(&server)
            .await;
        let dispatch = dispatch(&server);
        for (operation, ingress, request, native) in [
            (
                GatewayOperation::SystemOne,
                IngressDialect::Jev,
                jev_body(),
                true,
            ),
            (
                GatewayOperation::ChatCompletions,
                IngressDialect::OpenAi,
                jev_chat(),
                false,
            ),
        ] {
            let result = jev_attempt(&dispatch, operation, ingress, &request).await;
            let AttemptResult::Refused {
                class,
                status: relayed,
                body,
                ..
            } = result
            else {
                panic!("{status} refuses: {result:?}");
            };
            assert_eq!(relayed, status, "{status}: the upstream status relays");
            assert_eq!(class == FailureClass::Upstream, retryable, "{status}");
            if native {
                assert_eq!(
                    body["detail"]["error_type"], "api_usage_error",
                    "the native route relays Jev's body"
                );
            } else {
                assert_eq!(body["error"]["code"], Value::Null, "no Wyrd code: {body}");
            }
            assert!(!body.to_string().contains("cred"), "{status}: {body}");
        }
        let requests = server.received_requests().await.expect("recording");
        assert_eq!(
            requests.len(),
            2,
            "{status}: one provider request per route"
        );
    }
}

/// The Chat Completions pass-through sends the typed Jev request read from
/// the last user message with the deployment's model, and returns a chat
/// completion whose sole content is Jev's typed answer as JSON, with Jev usage
/// mapped to the completion usage and accounted as on the native route. A
/// typed request breaking a native-only bound (a blank instruction) is passed
/// through to the provider unvalidated.
///
/// # Panics
///
/// Panics when the request, answer, or usage diverge.
#[tokio::test]
async fn jev_chat_pass_through_carries_the_typed_request_and_answer() {
    let server = MockServer::start().await;
    answer(
        &server,
        "/v1/systemone",
        "authorization",
        "Bearer cred",
        jev_answer(),
    )
    .await;

    let result = jev_attempt(
        &dispatch(&server),
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        &jev_chat(),
    )
    .await;
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("completes: {result:?}");
    };
    assert_eq!(usage, jev_usage());
    let completion = parsed(&body);
    assert_eq!(completion["object"], "chat.completion");
    assert_eq!(completion["model"], "jev-1.13.0");
    assert_eq!(completion["choices"][0]["message"]["role"], "assistant");
    assert_eq!(completion["choices"][0]["finish_reason"], "stop");
    let content = completion["choices"][0]["message"]["content"]
        .as_str()
        .expect("text content");
    assert_eq!(
        serde_json::from_str::<Value>(content).expect("answer JSON"),
        jev_answer()
    );
    let mapped = &completion["usage"];
    assert_eq!(
        [
            &mapped["prompt_tokens"],
            &mapped["completion_tokens"],
            &mapped["total_tokens"]
        ],
        [&json!(378), &json!(65), &json!(443)]
    );

    let unbounded = json!({"state": "s",
        "questions": {"helpful": {"type": "noul", "instructions": " "}}});
    let mut unbounded_chat = jev_chat();
    unbounded_chat["messages"][3]["content"] = json!(unbounded.to_string());
    let result = jev_attempt(
        &dispatch(&server),
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        &unbounded_chat,
    )
    .await;
    assert!(
        matches!(result, AttemptResult::Completed { .. }),
        "{result:?}"
    );

    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 2);
    let sent: Value = serde_json::from_slice(&requests[0].body).expect("json body");
    assert_eq!(sent, jev_body(), "only the typed Jev request is sent");
    let mut expected = unbounded;
    expected["model"] = json!("jev-latest");
    let sent: Value = serde_json::from_slice(&requests[1].body).expect("json body");
    assert_eq!(sent, expected, "a native-only bound is not applied");
}

/// Native Gemini Decisions body asking one question of each form about an
/// input whose text carries quotes, a newline, and an escaped slash.
fn decisions_body() -> Value {
    json!({
        "model": "gemini-decision-1",
        "input": [
            {"type": "text", "text": "Reply: \"refund issued\"\nThanks / bye"},
            {"type": "image", "uri": "https://example.com/receipt.png", "mime_type": "image/png"},
        ],
        "questions": {
            "billing": {"type": "noul", "instructions": "Is it billing?",
                        "criteria": {"true_description": "a charge", "false_description": "not one"}},
            "tone": {"type": "choice", "instructions": "Tone?",
                     "criteria": {"polite": "courteous", "rude": "curt"}},
            "quality": {"type": "score", "instructions": "Quality?",
                        "criteria": ["poor", "ok", "great"]},
        },
    })
}

/// The documented Gemini Decisions answer to [`decisions_body`], with
/// Google's Noul confidence and modality usage.
fn decisions_answer() -> Value {
    json!({
        "answers": {
            "billing": {"type": "noul", "noul": 0.97, "confidence": 0.94},
            "tone": {"type": "choice", "choice": "polite", "confidence": 0.81,
                     "probabilities": {"polite": 0.81, "rude": 0.19}},
            "quality": {"type": "score", "score": 1.4, "confidence": 0.6,
                        "legend": {"0": "poor", "1": "ok", "2": "great"},
                        "probabilities": {"0": 0.1, "1": 0.4, "2": 0.5}},
        },
        "usage": {"total_input_tokens": 310,
                  "input_tokens_by_modality": [{"modality": "text", "tokens": 52},
                                               {"modality": "image", "tokens": 258}],
                  "total_output_tokens": 0, "total_tokens": 310},
    })
}

/// Gemini deployment of `gemini/gemini-decision-1` keyed by `x-goog-api-key`.
fn decisions_deployment() -> ProviderDeployment {
    deployment(
        "gemini/gemini-decision-1",
        json!("gemini"),
        api_key("x-goog-api-key"),
    )
}

/// Runs one buffered Decisions attempt of `body` against `target`.
async fn decisions_attempt(
    dispatch: &HttpProviderDispatch,
    target: &ProviderDeployment,
    body: &Value,
) -> AttemptResult {
    let secret = ProviderSecret::new("g-key".to_owned().into());
    let cancel = CancellationToken::new();
    dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xdec)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::Decisions,
            ingress: IngressDialect::GeminiDecisions,
            deployment: target,
            model: model_of(target),
            credential: Some(&secret),
            body: &request(body),
            media: None,
            batch: None,
            stream: false,
            capture: false,
            deadline: later(),
            cancel: &cancel,
            memory: &unbounded(),
        })
        .await
}

/// A Decisions call forwards the caller's borrowed body natively with the
/// deployment's model, to `/v1beta/decisions` under Google's key header,
/// and returns Google's answer intact, confidence included, with usage
/// accounted from Google's Decisions usage.
///
/// # Panics
///
/// Panics when the request, answer, or usage diverge.
#[tokio::test]
async fn decisions_forward_natively_and_account_google_usage() {
    let server = MockServer::start().await;
    answer(
        &server,
        "/v1beta/decisions",
        "x-goog-api-key",
        "g-key",
        decisions_answer(),
    )
    .await;
    let target = decisions_deployment();
    let prepared = prepare(
        IngressDialect::GeminiDecisions,
        GatewayOperation::Decisions,
        false,
        &decisions_body(),
        &target,
        None,
    )
    .expect("a Decisions body prepares for Gemini");
    assert!(matches!(prepared, Prepared::Native(_)), "{prepared:?}");

    let mut asked = decisions_body();
    asked["model"] = json!("gemini/gemini-decision-1");
    let result = decisions_attempt(&dispatch(&server), &target, &asked).await;
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("completes: {result:?}");
    };
    assert_eq!(parsed(&body), decisions_answer());
    assert_eq!(usage.normalized, Some(tokens(310, 0)));
    let kept = usage.provider_usage_json.expect("typed usage kept");
    assert!(kept.contains("input_tokens_by_modality"), "{kept}");

    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].body,
        serde_json::to_vec(&decisions_body()).expect("json"),
        "the caller's body is forwarded byte-for-byte with the deployment's model"
    );
}

/// Compact Decisions text as it arrives at ingress and an already-decoded
/// body pass the same borrowed validation: both forms of a valid body
/// prepare natively, the compact one borrowed with its text kept rather
/// than materialized, and both forms of each invalid body name the same
/// field.
///
/// # Panics
///
/// Panics when the two forms diverge or a valid body is copied.
#[test]
fn decisions_compact_and_decoded_bodies_validate_alike() {
    let gemini = decisions_deployment();
    let mut tools = decisions_body();
    tools["tools"] = json!([]);
    let mut bound = decisions_body();
    bound["questions"]["billing"] =
        json!({"type": "choice", "instructions": "x", "criteria": {"only": "one"}});
    for (body, field) in [
        (decisions_body(), None),
        (tools, Some("body")),
        (bound, Some("questions.billing.criteria")),
    ] {
        let arrived = request(&body);
        assert!(arrived.text().is_some(), "compact object text is kept");
        let decoded = RequestJson::from(body.clone());
        for form in [&arrived, &decoded] {
            let prepared = super::prepare(
                IngressDialect::GeminiDecisions,
                GatewayOperation::Decisions,
                false,
                form,
                &gemini,
                model_of(&gemini),
                None,
            );
            match (prepared, field) {
                (Ok(Prepared::Native(native)), None) => assert!(
                    std::ptr::eq(native.body, std::ptr::from_ref(form)),
                    "preparation borrows the caller's body"
                ),
                (Err(error), Some(field)) => assert_eq!(error.field, field, "{error}"),
                (other, _) => panic!("{field:?}: {other:?}"),
            }
        }
    }
}

/// Decisions bodies with unknown members, Google-undocumented forms, broken
/// bounds, or streaming are refused by preparation; a Decisions body never
/// reaches another adapter, and another dialect never reaches Decisions.
///
/// # Panics
///
/// Panics when an unrepresentable request prepares or names another field.
#[tokio::test]
async fn decisions_bad_forms_are_rejected_before_provider_io() {
    let gemini = decisions_deployment();
    let decisions = GatewayOperation::Decisions;
    let with = |member: &str, value: Value| {
        let mut body = decisions_body();
        body[member] = value;
        body
    };
    let question = |value: Value| {
        let mut body = decisions_body();
        body["questions"]["billing"] = value;
        body
    };
    let cases = [
        (
            with("generation_config", json!({"temperature": 0.1})),
            false,
            "body",
        ),
        (with("tools", json!([])), false, "body"),
        (with("input", json!([])), false, "input"),
        (
            with(
                "input",
                json!({"type": "image", "uri": "gs://bucket/a.png", "mime_type": "image/png"}),
            ),
            false,
            "input.uri",
        ),
        (
            question(
                json!({"type": "noul", "instructions": "x", "criteria": {"true": "a", "false": "b"}}),
            ),
            false,
            "body",
        ),
        (
            question(json!({"type": "choice", "instructions": "x", "criteria": {"only": "one"}})),
            false,
            "questions.billing.criteria",
        ),
        (
            with(
                "questions",
                json!({"bad key": {"type": "noul", "instructions": "x"}}),
            ),
            false,
            "questions.bad key",
        ),
        (decisions_body(), true, "stream"),
    ];
    for (body, stream, field) in cases {
        let error = prepare(
            IngressDialect::GeminiDecisions,
            decisions,
            stream,
            &body,
            &gemini,
            None,
        )
        .expect_err(field);
        assert_eq!(error.field, field, "{error}");
    }
    for (name, target) in adapters() {
        if name == "gemini" {
            continue;
        }
        assert!(
            prepare(
                IngressDialect::GeminiDecisions,
                decisions,
                false,
                &decisions_body(),
                &target,
                None
            )
            .is_err(),
            "{name} serves no Decisions"
        );
    }
    for (ingress, operation) in [
        (IngressDialect::OpenAi, decisions),
        (
            IngressDialect::GeminiDecisions,
            GatewayOperation::ChatCompletions,
        ),
        (IngressDialect::GeminiGenerateContent, decisions),
    ] {
        assert!(
            prepare(ingress, operation, false, &decisions_body(), &gemini, None).is_err(),
            "{ingress:?} {operation:?}"
        );
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(decisions_answer()))
        .expect(0)
        .mount(&server)
        .await;
    let result = decisions_attempt(&dispatch(&server), &gemini, &with("tools", json!([]))).await;
    assert!(
        matches!(
            result,
            AttemptResult::Failed {
                class: FailureClass::Rejected,
                ..
            }
        ),
        "{result:?}"
    );
}
