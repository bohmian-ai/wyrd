//! Adapter tests against local mock providers: what every protocol shares.
//!
//! Agreement between `check` and `prepare`, native pass-through, the relay,
//! and the fixtures each protocol's own tests also drive.

mod capture;

use std::num::NonZeroU32;
use std::time::Duration;

use serde_json::{Value, json};
use skald_providers::{EndpointPolicy, OpenAiMediaRoute};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_runtime::resources::{ByteCharge, ByteLedger};
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::{GatewayCallId, GatewayCallOutcome, GatewayOperation, GatewayUsageAmount};
use wyrd_spec::ids::ModelId;

use crate::adapter::stream::{FRAME_BUFFER, FRAME_BYTES};
use crate::adapter::{HttpProviderDispatch, NativeBody, Prepared};
use crate::credential::ProviderSecret;
use crate::engine::{
    AttemptResult, AttemptUsage, FailureClass, ProviderAttempt, ResponseBody, ResponseCapture,
    StreamEnd,
};
use crate::protocols::anthropic::AnthropicBetas;
use crate::protocols::google::tests::decisions_body;
use crate::protocols::jev::tests::jev_body;
use crate::protocols::openai::media::MediaRequest;
use crate::protocols::{IngressDialect, UnsupportedRequest};
use crate::{BuiltinEndpoints, PreparedDeployment, RequestJson};

/// Parsed JSON of a buffered answer body.
///
/// # Panics
///
/// Panics when the body is an event stream or not JSON.
pub(crate) fn parsed(body: &ResponseBody) -> Value {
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
pub(crate) fn deployment(model: &str, adapter: Value, auth: Value) -> PreparedDeployment {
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
pub(crate) fn model_of(deployment: &PreparedDeployment) -> &ModelId {
    &deployment.models.as_ref().expect("fixture lists its model")[0]
}

/// `body` as it arrives at ingress as compact text, which an object body
/// keeps undecoded.
///
/// # Panics
///
/// Panics when `body` does not serialize.
pub(crate) fn request(body: &Value) -> RequestJson {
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
pub(crate) fn prepare<'a>(
    ingress: IngressDialect,
    operation: GatewayOperation,
    stream: bool,
    body: &Value,
    deployment: &'a PreparedDeployment,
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
pub(crate) fn native_json(prepared: &Prepared<'_>) -> Value {
    let Prepared::Native(body) = prepared else {
        panic!("native request expected, got {prepared:?}");
    };
    serde_json::from_slice(&body.to_json().expect("native body serializes")).expect("JSON")
}

/// Bearer authentication through credential `cred`.
pub(crate) fn bearer() -> Value {
    json!({"bearer": {"credential": "cred"}})
}

/// API-key header authentication through credential `cred`.
pub(crate) fn api_key(name: &str) -> Value {
    json!({"api_key_header": {"header": name, "credential": "cred"}})
}

/// Dispatch whose built-in endpoints all point at `server`, with loopback
/// permitted by the non-production endpoint policy.
pub(crate) fn dispatch(server: &MockServer) -> HttpProviderDispatch {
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
            jev: Some(base.clone()),
            deepseek: Some(base.clone()),
            grok: Some(base.clone()),
            mistral: Some(base.clone()),
            meta: Some(base),
        },
    )
    .expect("dispatch builds")
}

/// Runs one buffered chat attempt of `body` in `ingress` against
/// `deployment`.
pub(crate) async fn attempt(
    dispatch: &HttpProviderDispatch,
    ingress: IngressDialect,
    deployment: &PreparedDeployment,
    credential: Option<&str>,
    body: &Value,
) -> AttemptResult {
    let operation = GatewayOperation::ChatCompletions;
    attempt_mode(
        dispatch, operation, ingress, deployment, credential, body, false,
    )
    .await
}

/// An empty charge on an unbounded process memory ledger, for attempts whose
/// retained bytes the test does not observe.
pub(crate) fn unbounded() -> ByteCharge {
    ByteLedger::new(u64::MAX).empty_charge()
}

/// Runs one `operation` attempt of `body` in `ingress` against `deployment`,
/// streamed when `stream` is set.
pub(crate) async fn attempt_mode(
    dispatch: &HttpProviderDispatch,
    operation: GatewayOperation,
    ingress: IngressDialect,
    deployment: &PreparedDeployment,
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
            operation,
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
pub(crate) async fn streamed(
    dispatch: &HttpProviderDispatch,
    ingress: IngressDialect,
    deployment: &PreparedDeployment,
    credential: &str,
    body: &Value,
) -> (Vec<u8>, StreamEnd) {
    let operation = GatewayOperation::ChatCompletions;
    let credential = Some(credential);
    let result = attempt_mode(
        dispatch, operation, ingress, deployment, credential, body, true,
    )
    .await;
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
pub(crate) async fn collect(result: AttemptResult) -> (Vec<u8>, bool, StreamEnd) {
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
pub(crate) async fn held_stream(frame: &'static str) -> (u16, JoinHandle<bool>) {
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
pub(crate) async fn events(server: &MockServer, route: &str, body: &str) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
        .mount(server)
        .await;
}

/// Normalized input and output token usage.
pub(crate) fn tokens(input: u64, output: u64) -> Vec<GatewayUsageAmount> {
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
pub(crate) fn tokens_with(
    input: u64,
    output: u64,
    subsets: &[(&str, u64)],
) -> Vec<GatewayUsageAmount> {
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

/// Single JSON body the mock provider received.
pub(crate) async fn received(server: &MockServer) -> Value {
    let requests = server.received_requests().await.expect("recording");
    assert_eq!(requests.len(), 1, "exactly one upstream request");
    serde_json::from_slice(&requests[0].body).expect("json body")
}

/// Mounts a JSON answer for `POST route` requiring header `name: value`.
pub(crate) async fn answer(server: &MockServer, route: &str, name: &str, value: &str, body: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .and(header(name, value))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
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
            native_body.to_json().expect("serializes"),
            serde_json::to_vec(&expected).expect("serializes"),
            "only the model changes, in place"
        );
    }

    let modelless = request(&json!({"input": "hi"}));
    let applied = NativeBody {
        body: &modelless,
        model: Some("first-model"),
        withheld: None,
    };
    assert_eq!(
        applied.to_json().expect("serializes"),
        br#"{"input":"hi","model":"first-model"}"#,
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
        IngressDialect::AnthropicMessages(AnthropicBetas::default()),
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

/// Compatible, Anthropic, and Gemini deployments of one model each.
pub(crate) fn targets() -> [PreparedDeployment; 3] {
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
            IngressDialect::AnthropicMessages(AnthropicBetas::default()),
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

/// A streamed Responses turn whose namespaced function shares its name with an
/// ordinary one, replaying a call to each and both results.
fn namespaced_turn() -> Value {
    let lookup = json!({"type": "function", "name": "lookup", "parameters": {"type": "object"}, "strict": false});
    json!({
        "model": "m",
        "stream": true,
        "tools": [lookup, {"type": "namespace", "name": "crm", "description": "Customers.", "tools": [lookup]}],
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "lookup", "arguments": "{}"},
            {"type": "function_call", "call_id": "c2", "name": "lookup", "namespace": "crm", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c2", "output": "namespaced"},
            {"type": "function_call_output", "call_id": "c1", "output": "ordinary"}
        ]
    })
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
            IngressDialect::AnthropicMessages(AnthropicBetas::default()),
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
        namespaced_turn(),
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
    let received = received_nth(&server, 4).await;
    for member in ["tools", "input"] {
        assert_eq!(received[member], namespaced_turn()[member], "{member}");
    }
}

/// Decodes the `data:` payloads of relayed frames.
pub(crate) fn payloads(bytes: &[u8]) -> Vec<String> {
    String::from_utf8(bytes.to_vec())
        .expect("utf-8")
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("data: "))
        .map(str::to_owned)
        .collect()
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
pub(crate) async fn open_stream(
    dispatch: &HttpProviderDispatch,
    operation: GatewayOperation,
    ingress: IngressDialect,
    deployment: PreparedDeployment,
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
pub(crate) fn later() -> Instant {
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
        IngressDialect::AnthropicMessages(AnthropicBetas::default()),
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
/// [`crate::adapter::stream::FRAME_BYTES`], so the queued frames are bounded by
/// bytes, and a frame the caller took stays charged until it drops, after
/// the stream itself completed.
///
/// # Panics
///
/// Panics when the stream does not open or complete, or the charged bytes
/// are zero while frames wait, exceed the bound, or outlive the frames.
#[tokio::test]
async fn a_stalled_reader_holds_only_charged_bounded_frames() {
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

/// Relays the Anthropic stream of a call answered by `sent` between its start
/// and nothing more, charging `ledger`: the relayed text, whether it aborted,
/// and its end.
///
/// # Panics
///
/// Panics when the stream does not open or relays anything but UTF-8.
async fn tool_stream(sent: &str, ledger: &ByteLedger) -> (String, bool, StreamEnd) {
    let body = format!(
        "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"{}\"}}}}\n\n{sent}",
        "m".repeat(4096)
    );
    let (_, dispatch) = held_target("anthropic", served_stream(body).await);
    let target = deployment(
        "anthropic/claude-sonnet-4-6",
        json!("anthropic"),
        api_key("x-api-key"),
    );
    let secret = ProviderSecret::new("key".to_owned().into());
    let result = dispatch
        .dispatch(ProviderAttempt {
            call_id: GatewayCallId::from_uuid(uuid::Uuid::from_u128(0xabc)),
            ordinal: NonZeroU32::MIN,
            operation: GatewayOperation::ChatCompletions,
            ingress: IngressDialect::OpenAi,
            deployment: &target,
            model: model_of(&target),
            credential: Some(&secret),
            body: &request(&json!({
                "model": "m", "max_tokens": 5, "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "w"}}],
            })),
            media: None,
            batch: None,
            stream: true,
            capture: false,
            deadline: later(),
            cancel: &CancellationToken::new(),
            memory: &ledger.empty_charge(),
        })
        .await;
    let (relayed, aborted, end) = collect(result).await;
    (
        String::from_utf8(relayed).expect("utf-8 frames"),
        aborted,
        end,
    )
}

/// The start of an Anthropic tool call in content block `index`.
fn tool_start(index: usize) -> String {
    format!(
        "data: {{\"type\":\"content_block_start\",\"index\":{index},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"t{index}\",\"name\":\"w\",\"input\":{{}}}}}}\n\n"
    )
}

/// Tool-call text a translated stream keeps is charged to the call, so
/// arguments that outgrow process memory end the stream with the capacity
/// error although every single frame would fit, and nothing stays charged.
///
/// # Panics
///
/// Panics when the stream does not open, finishes the call, or leaves bytes
/// charged.
#[tokio::test]
async fn kept_tool_arguments_are_charged_until_the_stream_ends() {
    let fragment = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": " ".repeat(1024)}});
    let sent = tool_start(0) + &format!("data: {fragment}\n\n").repeat(256);
    // Holds every frame the channel can queue, but not all 256 KiB of arguments.
    let ledger = ByteLedger::new(200 * 1024);
    let (relayed, aborted, end) = tool_stream(&sent, &ledger).await;
    assert!(!aborted, "the capacity error terminates the stream");
    assert!(
        relayed.contains("WYRD_SERVER_503_SERVICE_UNAVAILABLE"),
        "{relayed}"
    );
    assert_eq!(end.outcome, GatewayCallOutcome::Failed);
    assert_eq!(ledger.used(), 0, "nothing stays charged");
}

/// Many calls without arguments each get their empty object before the finish,
/// one frame at a time, so memory far smaller than those frames together is
/// enough and nothing stays charged.
///
/// # Panics
///
/// Panics when the stream fails, loses a call, or leaves bytes charged.
#[tokio::test]
async fn many_empty_calls_finish_under_constrained_memory() {
    const CALLS: usize = 200;
    let mut sent = String::new();
    for index in 0..CALLS {
        sent.push_str(&tool_start(index));
        sent.push_str("data: {\"type\":\"content_block_stop\",\"index\":");
        sent.push_str(&index.to_string());
        sent.push_str("}\n\n");
    }
    sent.push_str("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\ndata: {\"type\":\"message_stop\"}\n\n");
    let ledger = ByteLedger::new(200 * 1024);
    let (relayed, aborted, end) = tool_stream(&sent, &ledger).await;
    assert!(!aborted, "{relayed}");
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(relayed.matches("\"arguments\":\"{}\"").count(), CALLS);
    assert!(relayed.len() > 1024 * 1024, "the frames exceed the memory");
    assert!(relayed.ends_with("data: [DONE]\n\n"));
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
        GatewayOperation::ChatCompletions,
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
    assert_eq!(
        events.frames.max_capacity(),
        crate::adapter::stream::FRAME_BUFFER
    );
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
pub(crate) fn adapters() -> [(&'static str, PreparedDeployment); 5] {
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
            deployment("anthropic/claude-sonnet-4-6", json!("anthropic"), bearer()),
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
        GatewayOperation::Responses => (
            json!({"model": "m", "input": "hi", "max_output_tokens": 16, "store": false}),
            None,
        ),
        GatewayOperation::Embeddings => (json!({"model": "m", "input": "hi"}), None),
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
fn held_target(adapter: &str, port: u16) -> (PreparedDeployment, HttpProviderDispatch) {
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
