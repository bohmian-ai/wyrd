//! `GenerateContent` translation and Gemini Decisions through HTTP dispatch.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::num::NonZeroU32;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::gateway::{GatewayCallId, GatewayCallOutcome, GatewayOperation};

use crate::adapter::tests::{
    adapters, answer, api_key, attempt, attempt_mode, bearer, collect, deployment, dispatch,
    events, later, model_of, parsed, prepare, received, request, tokens, tokens_with, unbounded,
};
use crate::adapter::{HttpProviderDispatch, Prepared};
use crate::credential::ProviderSecret;
use crate::engine::{AttemptResult, FailureClass, ProviderAttempt};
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

/// [`decisions_body`] with its `member` set to `value`.
fn decisions_with(member: &str, value: Value) -> Value {
    let mut body = decisions_body();
    body[member] = value;
    body
}

/// Decisions bodies preparation refuses, whether each streams, and the field
/// its refusal names.
fn bad_decisions() -> Vec<(Value, bool, &'static str)> {
    let question = |value: Value| {
        let mut body = decisions_body();
        body["questions"]["billing"] = value;
        body
    };
    vec![
        (
            decisions_with("generation_config", json!({"temperature": 0.1})),
            false,
            "body",
        ),
        (decisions_with("tools", json!([])), false, "body"),
        (decisions_with("input", json!([])), false, "input"),
        (
            decisions_with(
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
            decisions_with(
                "questions",
                json!({"bad key": {"type": "noul", "instructions": "x"}}),
            ),
            false,
            "questions.bad key",
        ),
        (decisions_body(), true, "stream"),
    ]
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
    for (body, stream, field) in bad_decisions() {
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
    let result = decisions_attempt(
        &dispatch(&server),
        &gemini,
        &decisions_with("tools", json!([])),
    )
    .await;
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
