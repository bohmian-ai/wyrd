//! `GenerateContent` translation and Gemini Decisions through HTTP dispatch.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::gateway::{GatewayCallId, GatewayCallOutcome, GatewayOperation};

use crate::adapter::tests::{
    adapters, answer, api_key, attempt, attempt_mode, bearer, collect, deployment, dispatch,
    events, later, model_of, parsed, payloads, prepare, received, request, streamed, tokens,
    tokens_with, unbounded,
};
use crate::adapter::{HttpProviderDispatch, Prepared};
use crate::credential::ProviderSecret;
use crate::engine::{AttemptResult, AttemptUsage, FailureClass, ProviderAttempt, StreamEnd};
use crate::protocols::IngressDialect;
use crate::{PreparedDeployment, RequestJson};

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
                {"role": "model", "parts": [{"function_call": {"id": "call_1", "name": "weather", "args": {"city": "Oslo"}}}]},
                {"role": "user", "parts": [{"function_response": {"id": "call_1", "name": "weather", "response": {"temp": 20}}}]}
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
                {"id": "wyrd_00000000000000000000000000000abc_0", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}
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
            GatewayOperation::ChatCompletions,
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

/// Native Gemini Decisions body asking one question of each form about an
/// input whose text carries quotes, a newline, and an escaped slash.
pub(crate) fn decisions_body() -> Value {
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
fn decisions_deployment() -> PreparedDeployment {
    deployment(
        "gemini/gemini-decision-1",
        json!("gemini"),
        api_key("x-goog-api-key"),
    )
}

/// Runs one buffered Decisions attempt of `body` against `target`.
async fn decisions_attempt(
    dispatch: &HttpProviderDispatch,
    target: &PreparedDeployment,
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
            let prepared = crate::adapter::prepare(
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
#[test]
fn decisions_bad_forms_are_rejected_before_provider_io() {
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
}

/// A Decisions body preparation refuses is a rejection that never reaches the
/// provider.
///
/// # Panics
///
/// Panics when the attempt is not rejected or the provider receives it.
#[tokio::test]
async fn refused_decisions_never_reach_the_provider() {
    let mut body = decisions_body();
    body["tools"] = json!([]);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(decisions_answer()))
        .expect(0)
        .mount(&server)
        .await;
    let result = decisions_attempt(&dispatch(&server), &decisions_deployment(), &body).await;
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

/// A Google refusal reaches the Chat caller as the `OpenAI` error envelope with
/// its status and the provider's message, and an answer no completion can
/// represent is a rejection that keeps the usage it reported.
#[tokio::test]
async fn google_refusals_and_unrepresentable_answers_fail_explicitly() {
    let server = MockServer::start().await;
    let dispatch = dispatch(&server);
    let chat = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
    for (model, status, reply) in [
        (
            "refused",
            400,
            json!({"error": {"code": 400, "message": "bad image", "status": "INVALID_ARGUMENT"}}),
        ),
        (
            "malformed",
            200,
            json!({
                "candidates": [{"content": {"role": "model", "parts": [{"text": "hi"}]}, "finishReason": "MALFORMED_FUNCTION_CALL", "index": 0}],
                "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1}
            }),
        ),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/v1beta/models/{model}:generateContent")))
            .respond_with(ResponseTemplate::new(status).set_body_json(reply))
            .mount(&server)
            .await;
    }
    let target = |model: &str| {
        deployment(
            &format!("gemini/{model}"),
            json!("gemini"),
            api_key("x-goog-api-key"),
        )
    };

    let refused = target("refused");
    let result = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &refused,
        Some("g-key"),
        &chat,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Refused { class: FailureClass::Rejected, status: 400, body, .. } if *body == json!({"error": {"message": "bad image", "type": "invalid_request_error", "param": null, "code": null}})),
        "{result:?}"
    );

    let malformed = target("malformed");
    let result = attempt(
        &dispatch,
        IngressDialect::OpenAi,
        &malformed,
        Some("g-key"),
        &chat,
    )
    .await;
    assert!(
        matches!(&result, AttemptResult::Failed { class: FailureClass::Rejected, usage } if usage.normalized == Some(tokens(3, 1))),
        "{result:?}"
    );
}

/// The Gemini deployment of the model streamed tools are verified on.
fn verified() -> PreparedDeployment {
    deployment(
        "gemini/gemini-3.5-flash",
        json!("gemini"),
        api_key("x-goog-api-key"),
    )
}

/// Upstream path of a streamed call to [`verified`].
const STREAM: &str = "/v1beta/models/gemini-3.5-flash:streamGenerateContent";

/// A streamed Chat request offering `weather` and `time`, with `extra` members.
fn tool_turn(extra: &Value) -> Value {
    let function = |name: &str| json!({"type": "function", "function": {"name": name, "parameters": {"type": "object"}}});
    let mut body = json!({
        "model": "m", "max_completion_tokens": 64, "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [function("weather"), function("time")],
    });
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    body
}

/// A function call part of `weather` for `city`, with `extra` part members.
fn call(id: Option<&str>, city: &str, extra: &Value) -> Value {
    let mut part = json!({"functionCall": {"name": "weather", "args": {"city": city}}});
    if let Some(id) = id {
        part["functionCall"]["id"] = json!(id);
    }
    part.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    part
}

/// A stream event of choice 0 holding `parts`, ending the answer for `finish`.
fn event(parts: &Value, finish: Option<&str>) -> Value {
    let mut candidate = json!({"content": {"role": "model", "parts": parts}, "index": 0});
    let mut event = json!({});
    if let Some(finish) = finish {
        candidate["finishReason"] = json!(finish);
        event["usageMetadata"] = json!({"promptTokenCount": 10, "candidatesTokenCount": 9});
    }
    event["candidates"] = json!([candidate]);
    event
}

/// Streams one tool turn answered by `sent`; returns the Chat payloads before
/// `[DONE]` and the relay end.
///
/// # Panics
///
/// Panics when the stream does not open or end with `[DONE]`.
async fn turn(sent: &[Value]) -> (Vec<Value>, StreamEnd) {
    turn_asking(sent, &json!({})).await
}

/// Streams the turn [`turn`] does for a request with `extra` members.
///
/// # Panics
///
/// Panics when the stream does not open or end with `[DONE]`.
async fn turn_asking(sent: &[Value], extra: &Value) -> (Vec<Value>, StreamEnd) {
    let mut body = String::new();
    for event in sent {
        write!(body, "data: {event}\r\n\r\n").expect("a string accepts every write");
    }
    let server = MockServer::start().await;
    events(&server, STREAM, &body).await;
    let (bytes, end) = streamed(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &verified(),
        "key",
        &tool_turn(extra),
    )
    .await;
    let mut frames = payloads(&bytes);
    assert_eq!(frames.pop().as_deref(), Some("[DONE]"));
    let frames = frames
        .iter()
        .map(|frame| serde_json::from_str(frame).expect("chunk"))
        .collect();
    (frames, end)
}

/// Calls spread over events between text and thoughts each become one delta with
/// their whole arguments, an index counted over calls alone, Google's identifier
/// or a unique one, and only their own signature. The finish follows them all.
///
/// # Panics
///
/// Panics when a call is split, renumbered, or given another call's signature.
#[tokio::test]
async fn interleaved_calls_keep_their_own_identity_and_signature() {
    let signature = json!({"thoughtSignature": "c2lnbmVk/+=="});
    let (chunks, end) = turn(&[
        event(
            &json!([{"text": "hmm", "thought": true}, {"text": "Checking."}]),
            None,
        ),
        event(&json!([call(Some("g1"), "Oslo", &signature)]), None),
        event(
            &json!([{"text": " And"}, call(None, "Bergen", &json!({}))]),
            None,
        ),
        event(&json!([call(None, "Oslo", &json!({}))]), None),
        event(
            &json!([{"text": "", "thoughtSignature": "text"}]),
            Some("STOP"),
        ),
    ])
    .await;
    let opened = |index: u64, id: &str, city: &str| json!({"index": index, "id": id, "type": "function", "function": {"name": "weather", "arguments": format!("{{\"city\":\"{city}\"}}")}});
    let mut signed = opened(0, "g1", "Oslo");
    signed["extra_content"] = json!({"google": {"thought_signature": "c2lnbmVk/+=="}});
    let assigned = |ordinal: usize| format!("wyrd_00000000000000000000000000000abc_{ordinal}");
    let choices: Vec<(Value, Value)> = chunks
        .iter()
        .map(|chunk| {
            let choice = &chunk["choices"][0];
            (choice["delta"].clone(), choice["finish_reason"].clone())
        })
        .collect();
    assert_eq!(
        choices,
        [
            (
                json!({"role": "assistant", "content": "Checking."}),
                Value::Null
            ),
            (json!({"tool_calls": [signed]}), Value::Null),
            (
                json!({"content": " And", "tool_calls": [opened(1, &assigned(1), "Bergen")]}),
                Value::Null
            ),
            (
                json!({"tool_calls": [opened(2, &assigned(2), "Oslo")]}),
                Value::Null
            ),
            (json!({}), json!("tool_calls")),
        ]
    );
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(end.usage.normalized, Some(tokens(10, 9)));

    // A length stop inside the turn stays one, whatever calls arrived.
    let cut = event(
        &json!([call(Some("g1"), "Oslo", &json!({}))]),
        Some("MAX_TOKENS"),
    );
    let (chunks, _) = turn(&[cut]).await;
    assert_eq!(chunks[0]["choices"][0]["finish_reason"], "length");
}

/// A caller who asks for usage gets a usage chunk exactly when accounting has
/// usage. Usage Google leaves out, or sends malformed on any event, costs
/// neither the answer nor its finish, and is not reported as zero.
///
/// # Panics
///
/// Panics when the answer is lost or the two usages disagree.
#[tokio::test]
async fn a_streamed_usage_chunk_needs_accepted_usage() {
    let counted = json!({"promptTokenCount": 10, "candidatesTokenCount": 9});
    for (first, last, known) in [
        (None, Some(counted.clone()), true),
        (Some(json!([10, 9])), Some(counted.clone()), true),
        (None, None, false),
        (None, Some(json!({})), false),
        (Some(counted.clone()), Some(json!("19")), false),
        (Some(counted), Some(json!({"totalTokenCount": null})), false),
    ] {
        let mut sent = [
            event(&json!([{"text": "h"}]), None),
            event(&json!([{"text": "i"}]), Some("STOP")),
        ];
        for (event, usage) in sent.iter_mut().zip([&first, &last]) {
            let members = event.as_object_mut().expect("object");
            members.remove("usageMetadata");
            members.extend(
                usage
                    .clone()
                    .map(|usage| ("usageMetadata".to_owned(), usage)),
            );
        }
        let asked = json!({"stream_options": {"include_usage": true}});
        let (chunks, end) = turn_asking(&sent, &asked).await;
        let text: String = chunks
            .iter()
            .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
            .collect();
        assert_eq!(text, "hi", "{sent:?}");
        assert_eq!(chunks[1]["choices"][0]["finish_reason"], "stop", "{sent:?}");
        assert_eq!(end.outcome, GatewayCallOutcome::Succeeded, "{sent:?}");
        assert_eq!(
            end.usage.normalized,
            known.then(|| tokens(10, 9)),
            "{sent:?}"
        );
        let reported: Vec<&Value> = chunks[2..].iter().map(|chunk| &chunk["usage"]).collect();
        assert_eq!(reported.len(), usize::from(known), "{sent:?}");
        for usage in reported {
            assert_eq!(usage["total_tokens"], 19, "{sent:?}");
        }
    }
}

/// A stream that ends early, repeats or garbles a call, or names a choice twice
/// ends in the terminal error, never in a finish a caller could act on.
///
/// # Panics
///
/// Panics when a broken stream finishes or reports usage.
#[tokio::test]
async fn broken_call_streams_never_finish() {
    let none = json!({});
    let first = || call(Some("g1"), "Oslo", &none);
    let garbled = |args: Value| json!({"functionCall": {"name": "weather", "args": args}});
    let stop = |parts: Value| event(&parts, Some("STOP"));
    let mut twice = stop(json!([first()]));
    let repeated = twice["candidates"][0].clone();
    twice["candidates"]
        .as_array_mut()
        .expect("candidates")
        .push(repeated);
    let mut elsewhere = stop(json!([first()]));
    elsewhere["candidates"][0]["index"] = json!(1);
    let finished = |member: &str, reason: Value| {
        let mut event = event(&json!([first()]), None);
        event["candidates"][0][member] = reason;
        event
    };
    for (name, sent) in [
        ("no finish", vec![event(&json!([first()]), None)]),
        ("null finish", vec![finished("finishReason", Value::Null)]),
        ("null alias", vec![finished("finish_reason", Value::Null)]),
        ("numeric finish", vec![finished("finishReason", json!(1))]),
        (
            "null finish before a stop",
            vec![finished("finishReason", Value::Null), stop(json!([]))],
        ),
        (
            "repeated id",
            vec![event(&json!([first()]), None), stop(json!([first()]))],
        ),
        (
            "list arguments",
            vec![stop(json!([garbled(json!(["Oslo"]))]))],
        ),
        ("text arguments", vec![stop(json!([garbled(json!("{"))]))]),
        (
            "no name",
            vec![stop(json!([{"functionCall": {"name": "", "args": {}}}]))],
        ),
        ("one choice twice", vec![twice]),
        ("unasked choice", vec![elsewhere]),
        (
            "malformed call",
            vec![event(&json!([]), Some("MALFORMED_FUNCTION_CALL"))],
        ),
    ] {
        let (chunks, end) = turn(&sent).await;
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk["choices"][0]["finish_reason"].is_null()),
            "{name}: {chunks:?}"
        );
        assert_eq!(
            chunks.last().expect("terminal error")["error"]["code"],
            "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE",
            "{name}"
        );
        assert_eq!(
            (end.outcome, end.usage),
            (GatewayCallOutcome::Failed, AttemptUsage::default()),
            "{name}"
        );
    }
}

/// A native stream fails at the first finish reason that is not text: it is
/// aborted before anything after that event is relayed, even a proper stop.
///
/// # Panics
///
/// Panics when such a stream settles as a success or relays what follows.
#[tokio::test]
async fn a_native_stream_fails_at_a_finish_reason_that_is_not_text() {
    let ended = |text: &str, reason: Value| {
        let mut event = event(&json!([{"text": text}]), Some("STOP"));
        event["candidates"][0]["finishReason"] = reason;
        event
    };
    let stop = || ended("late", json!("STOP"));
    for (sent, outcome) in [
        (vec![stop()], GatewayCallOutcome::Succeeded),
        (vec![ended("hi", Value::Null)], GatewayCallOutcome::Failed),
        (vec![ended("hi", json!(123))], GatewayCallOutcome::Failed),
        (
            vec![ended("hi", Value::Null), stop()],
            GatewayCallOutcome::Failed,
        ),
        (
            vec![ended("hi", json!(123)), stop()],
            GatewayCallOutcome::Failed,
        ),
    ] {
        let mut body = String::new();
        for event in &sent {
            write!(body, "data: {event}\r\n\r\n").expect("a string accepts every write");
        }
        let server = MockServer::start().await;
        events(&server, STREAM, &body).await;
        let result = attempt_mode(
            &dispatch(&server),
            GatewayOperation::ChatCompletions,
            IngressDialect::GeminiGenerateContent,
            &verified(),
            Some("key"),
            &json!({"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
            true,
        )
        .await;
        let (bytes, aborted, end) = collect(result).await;
        let failed = outcome == GatewayCallOutcome::Failed;
        assert_eq!((end.outcome, aborted), (outcome, failed), "{body}");
        let relayed = String::from_utf8(bytes).expect("text");
        assert_eq!(relayed.contains("late"), !failed, "{body}");
        if failed {
            assert_eq!(end.usage, AttemptUsage::default(), "{body}");
        }
    }
}

/// The body [`verified`] receives for streamed `body`, or the member it is
/// refused for before anything is sent.
///
/// # Panics
///
/// Panics when a refused body reaches the provider.
async fn sent(body: &Value) -> Result<Value, String> {
    let server = MockServer::start().await;
    events(&server, STREAM, "").await;
    let target = verified();
    let result = attempt_mode(
        &dispatch(&server),
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        &target,
        Some("key"),
        body,
        true,
    )
    .await;
    if matches!(result, AttemptResult::Completed { .. }) {
        return Ok(received(&server).await);
    }
    let requests = server.received_requests().await.expect("recording");
    assert!(requests.is_empty(), "{body} was sent");
    let refused = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::ChatCompletions,
        true,
        body,
        &target,
        None,
    );
    Err(refused.expect_err("refused").field)
}

/// A replayed turn gives Google each call back as it sent it: the signature on
/// its own call only, its identifier on call and result, and no identifier where
/// Google sent none. Results follow their calls' order, which alone ties
/// unidentified ones to calls of one function.
///
/// # Panics
///
/// Panics when a signature, identifier or result reaches another call.
#[tokio::test]
async fn replayed_calls_return_with_their_own_signature_and_result() {
    let assigned = |ordinal: usize| format!("wyrd_00000000000000000000000000000abc_{ordinal}");
    for ids in [
        ["g1".to_owned(), "g2".to_owned()],
        ["wyrd_google".to_owned(), "wyrd_abc_0".to_owned()],
        [assigned(0), assigned(1)],
    ] {
        let asked = |index: usize, city: &str| json!({"index": index, "id": ids[index], "type": "function", "function": {"name": "weather", "arguments": format!("{{\"city\":\"{city}\"}}"), "parsed_arguments": null}});
        let mut signed = asked(0, "Oslo");
        signed["extra_content"] = json!({"google": {"thought_signature": "c2lnbmVk/+=="}});
        let result = |index: usize, content: &str| json!({"role": "tool", "tool_call_id": ids[index], "content": content});
        let body = tool_turn(&json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "Checking.", "annotations": null, "tool_calls": [signed, asked(1, "Bergen")]},
            result(1, "7 C"),
            result(0, "3 C"),
            {"role": "user", "content": "And?"},
        ]}));
        let provider_id = ids[0] != assigned(0);
        let part = |index: usize, member: &str, mut value: Value| {
            if provider_id {
                value["id"] = json!(ids[index]);
            }
            value["name"] = json!("weather");
            json!({member: value})
        };
        let mut first = part(0, "function_call", json!({"args": {"city": "Oslo"}}));
        first["thought_signature"] = json!("c2lnbmVk/+==");
        assert_eq!(
            sent(&body).await.expect("representable")["contents"],
            json!([
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [
                    {"text": "Checking."},
                    first,
                    part(1, "function_call", json!({"args": {"city": "Bergen"}})),
                ]},
                {"role": "user", "parts": [
                    part(0, "function_response", json!({"response": {"content": "3 C"}})),
                    part(1, "function_response", json!({"response": {"content": "7 C"}})),
                    {"text": "And?"},
                ]},
            ])
        );
    }
}

/// An identifier of Google's survives a whole turn whatever its text, even that
/// of an identifier the gateway assigned or escaped, and stays apart from the
/// one assigned to a call beside it. That call still returns without one.
///
/// # Panics
///
/// Panics when an identifier is lost, changed or invented on call or result.
#[tokio::test]
async fn supplier_identifiers_in_the_reserved_form_round_trip() {
    // What the gateway assigns to the unidentified call at position 1.
    let assigned = "wyrd_00000000000000000000000000000abc_1";
    for id in [assigned, "wyrd_id_", "wyrd_id_wyrd_x", "wyrd_google"] {
        let none = json!({});
        let (chunks, end) = turn(&[event(
            &json!([call(Some(id), "Oslo", &none), call(None, "Bergen", &none)]),
            Some("STOP"),
        )])
        .await;
        assert_eq!(end.outcome, GatewayCallOutcome::Succeeded, "{id}");
        let calls = &chunks[0]["choices"][0]["delta"]["tool_calls"];
        assert_eq!(calls[1]["id"], assigned, "{id}");
        let result = |index: usize, content: &str| json!({"role": "tool", "tool_call_id": calls[index]["id"], "content": content});
        let body = tool_turn(&json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": null, "tool_calls": calls},
            result(1, "7 C"),
            result(0, "3 C"),
        ]}));
        assert_eq!(
            sent(&body).await.expect("representable")["contents"],
            json!([
                {"role": "user", "parts": [{"text": "hi"}]},
                {"role": "model", "parts": [
                    {"function_call": {"id": id, "name": "weather", "args": {"city": "Oslo"}}},
                    {"function_call": {"name": "weather", "args": {"city": "Bergen"}}},
                ]},
                {"role": "user", "parts": [
                    {"function_response": {"id": id, "name": "weather", "response": {"content": "3 C"}}},
                    {"function_response": {"name": "weather", "response": {"content": "7 C"}}},
                ]},
            ]),
            "{id}"
        );
    }
}

/// Each tool choice reaches Google as its own mode with the forced function's
/// name. What Google cannot say, or was not verified with streamed tools, is
/// refused by member before anything is sent.
///
/// # Panics
///
/// Panics when a choice is lost or an unsupported setting is dispatched.
#[tokio::test]
async fn tool_settings_translate_or_are_refused() {
    let named = json!({"type": "function", "function": {"name": "time"}});
    for (extra, expected) in [
        (json!({}), Value::Null),
        (json!({"parallel_tool_calls": true}), Value::Null),
        (json!({"tool_choice": "auto"}), json!({"mode": "AUTO"})),
        (json!({"tool_choice": "none"}), json!({"mode": "NONE"})),
        (json!({"tool_choice": "required"}), json!({"mode": "ANY"})),
        (
            json!({"tool_choice": named}),
            json!({"mode": "ANY", "allowed_function_names": ["time"]}),
        ),
    ] {
        let body = sent(&tool_turn(&extra)).await.expect("representable");
        let config = body.pointer("/tool_config/function_calling_config");
        assert_eq!(config.unwrap_or(&Value::Null), &expected, "{extra}");
    }

    let strict = json!([{"type": "function", "function": {"name": "w", "strict": true}}]);
    let image = json!([{"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}]);
    let asked = |index: u64| json!({"role": "assistant", "tool_calls": [{"index": index, "id": "g1", "type": "function", "function": {"name": "time", "arguments": "{}"}}]});
    let result = |id: &str| json!({"role": "tool", "tool_call_id": id, "content": "3 C"});
    let history = |turn: Value| {
        let mut messages = vec![json!({"role": "user", "content": "hi"})];
        messages.extend(turn.as_array().expect("turn").clone());
        json!({"messages": messages})
    };
    for (extra, field) in [
        (json!({"parallel_tool_calls": false}), "parallel_tool_calls"),
        (json!({"n": 2}), "n"),
        (json!({"tools": strict}), "tools[0]"),
        (
            json!({"response_format": {"type": "json_object"}}),
            "response_format",
        ),
        (
            json!({"messages": [{"role": "user", "content": image}]}),
            "messages[0].content[0]",
        ),
        (
            history(json!([asked(1), result("g1")])),
            "messages[1].tool_calls[0].index",
        ),
        (
            history(json!([asked(0), result("g2")])),
            "messages[2].tool_call_id",
        ),
    ] {
        assert_eq!(sent(&tool_turn(&extra)).await, Err(field.to_owned()));
    }
}
