//! Answer decoding, response capture and credential scrubbing, for every
//! protocol.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::num::NonZeroU32;

use base64::Engine as _;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use skald_providers::OpenAiMediaRoute;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::gateway::{
    GATEWAY_JSON_MAX_BYTES, GatewayCallId, GatewayCallOutcome, GatewayOperation,
};

use super::{
    api_key, attempt, bearer, collect, deployment, dispatch, later, model_of, request, unbounded,
};
use crate::PreparedDeployment;
use crate::adapter::{
    Answer, HttpProviderDispatch, Unmapped, complete, holds_encoded_secret, without_secret,
};
use crate::credential::ProviderSecret;
use crate::engine::{
    AttemptResult, AttemptUsage, FailureClass, ProviderAttempt, ResponseBody, ResponseCapture,
};
use crate::protocols::openai::media::MediaRequest;
use crate::protocols::usage::{self, counted, usage_member};
use crate::protocols::{IngressDialect, Wire};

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
    let scrubbed = without_secret(value, secret);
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
    assert!(!holds_encoded_secret(&scrubbed, secret));
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{secret}!"));
    assert!(holds_encoded_secret(&json!({"b64": encoded}), secret));
    assert!(!holds_encoded_secret(&json!(["c2stc2"]), secret));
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
        (Wire::OpenAi, json!({"choices": [{"message": {"content": padding}}], "usage": {"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}}).to_string()),
        (Wire::OpenAi, r#"{"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}, "usage": {"prompt_tokens": 7, "completion_tokens": 2, "total_tokens": 9}}"#.to_owned()),
        (Wire::OpenAi, r#"{"usage": {"input_tokens": 2, "output_tokens": 4, "total_tokens": 6}}"#.to_owned()),
        (Wire::OpenAi, r#"{"choices": {"usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}}"#.to_owned()),
        (Wire::OpenAi, r#"{"usage": null}"#.to_owned()),
        (Wire::OpenAi, r#"{"usage": "3 tokens"}"#.to_owned()),
        (Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8, "padding": "{padding}"}}}}"#)),
        (Wire::Anthropic, json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}).to_string()),
        (Wire::Google, r#"{"usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}, "usage_metadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (Wire::Google, r#"{"usage_metadata": null, "usageMetadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (Wire::Jev, r#"[{"usage": {"input_tokens": 1, "output_tokens": 1}}]"#.to_owned()),
        (Wire::Jev, "42".to_owned()),
        (Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}, "deep": {deep}}}"#)),
        (Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2, "deep": {deep}}}}}"#)),
    ];
    let mut known = 0;
    for (wire, body) in cases {
        let complete = |capture| {
            complete(
                Answer::Native(body.clone()),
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
                assert_eq!(usage, usage::usage(wire, &whole), "{label}");
                known += usize::from(usage.normalized.is_some());
                let member = usage_member(wire, &body).expect("the answer decodes");
                let names = wire.usage_names();
                let expected = names.iter().find_map(|name| whole.get(name)).cloned();
                assert_eq!(member, expected, "{label}");
            }
            (Err(Unmapped::Unrepresentable(usage)), Err(Unmapped::Unrepresentable(selected))) => {
                assert_eq!(usage, selected, "{label}");
                assert!(usage_member(wire, &body).is_err(), "{label}");
            }
            (unselected, selected) => {
                panic!("{label}: unselected {unselected:?} disagrees with selected {selected:?}")
            }
        }
    }
    assert_eq!(known, 5, "the cases that carry representable usage");
}

/// How a native answer maps: `Ok` holds the relayed text, usage, and capture
/// copy; `Err` whether the answer was not JSON at all.
type Mapped = Result<(String, AttemptUsage, Option<Value>), bool>;

/// A complete `OpenAI` usage object.
const USAGE: &str = r#"{"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8}"#;

/// Native answers of each shape the mapping treats differently.
fn native_answers() -> Vec<(Wire, String)> {
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    vec![
        (Wire::OpenAi, format!(" \n{{\"id\": \"a\", \"usage\": {USAGE}}}\n\n")),
        (Wire::OpenAi, format!(r#"{{"usage": {{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}, "usage": {USAGE}}}"#)),
        (Wire::OpenAi, format!(r#"{{"usage": {USAGE}, "text": "\"é\n"}}"#)),
        (Wire::Google, r#"{"usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1}, "usage_metadata": {"promptTokenCount": 4, "candidatesTokenCount": 2}}"#.to_owned()),
        (Wire::Anthropic, json!({"usage": {"input_tokens": u64::MAX, "output_tokens": 1, "cache_read_input_tokens": 1}}).to_string()),
        (Wire::Jev, format!("[{{\"usage\": {USAGE}}}]")),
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
        (Wire::OpenAi, format!(r#"{{"usage": {USAGE}, "deep": {deep}}}"#)),
        (Wire::OpenAi, format!(r#"{{"deep": {}{}}}"#, "[".repeat(126), "]".repeat(126))),
    ]
}

/// Maps `body` as the former two-scan path did.
fn former(wire: Wire, body: &str, capture: bool) -> Mapped {
    match RawValue::from_string(body.to_owned()) {
        Err(_) => Err(true),
        Ok(raw) if capture => serde_json::from_str::<Value>(raw.get())
            .map(|whole| {
                (
                    raw.get().to_owned(),
                    usage::usage(wire, &whole),
                    Some(whole),
                )
            })
            .map_err(|_| false),
        Ok(raw) => usage_member(wire, raw.get())
            .map(|member| {
                let usage =
                    member.map_or_else(AttemptUsage::default, |member| counted(wire, &member));
                (raw.get().to_owned(), usage, None)
            })
            .map_err(|_| false),
    }
}

/// Native answer text maps exactly as the former two-scan path did, where
/// Skald first validated a `RawValue` and the adapter then decoded the
/// usage member, or the whole answer for capture: the same trimmed answer
/// bytes, usage, decoded capture copy, and failure class, now from one pass
/// that keeps the answer's own allocation.
///
/// # Panics
///
/// Panics when the single pass disagrees with the former path or copies an
/// answer it could keep.
#[test]
fn native_response_validation_preserves_usage_capture_and_answer_bytes() {
    let mut outcomes = [0_usize; 3];
    for (wire, body) in &native_answers() {
        let wire = *wire;
        for capture in [false, true] {
            // A reader's buffer usually has spare capacity, which a kept
            // answer keeps rather than shrinking into a fresh allocation.
            let mut text = String::with_capacity(body.len() + 64);
            text.push_str(body);
            let (backing, capacity) = (text.as_ptr(), text.capacity());
            let single = complete(Answer::Native(text), wire, false, capture, "id", "m");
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
            assert_eq!(
                single,
                former(wire, body, capture),
                "{body:?} capture {capture}"
            );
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
}

/// Answers Chat requests of `user` with `status` and `body` of `content_type`.
async fn answer_user(
    server: &MockServer,
    user: &str,
    status: u16,
    body: String,
    content_type: &str,
) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(wiremock::matchers::body_partial_json(json!({"user": user})))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body, content_type))
        .mount(server)
        .await;
}

/// Dispatch relays a native answer's bytes without surrounding whitespace.
/// Text that is not JSON fails as an upstream failure, JSON a value decode
/// refuses fails as rejected, and a refusal still relays.
///
/// # Panics
///
/// Panics when dispatch changes the relayed bytes, reads other usage under
/// capture, or classifies an answer differently.
#[tokio::test]
async fn dispatched_native_answers_keep_their_bytes_and_failure_class() {
    let server = MockServer::start().await;
    let answer = format!("{{\"id\": \"chatcmpl-1\", \"choices\": [], \"usage\": {USAGE}}}");
    for (user, status, body) in [
        ("exact", 200, format!("  {answer}\r\n")),
        ("malformed", 200, "{\"usage\":".to_owned()),
        ("range", 200, r#"{"n": 1e400}"#.to_owned()),
        ("refused", 400, r#"{"error": {"message": "no"}}"#.to_owned()),
    ] {
        answer_user(&server, user, status, body, "application/json").await;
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

/// Runs one chat attempt of `body` against `deployment` with response
/// capture selected and credential `secret`.
async fn capturing(
    dispatch: &HttpProviderDispatch,
    deployment: &PreparedDeployment,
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
    answer_user(&server, "buffered", 200, answer.clone(), "application/json").await;
    let events = format!(
        "data: {{\"id\":\"c1\",\"choices\":[],\"meta\":{{\"echo\":\"{CANARY}\"}}}}\n\ndata: [DONE]\n\n"
    );
    answer_user(
        &server,
        "streamed",
        200,
        events.clone(),
        "text/event-stream",
    )
    .await;
    let filler = "x".repeat(GATEWAY_JSON_MAX_BYTES / 2 + 1);
    let oversized = format!(
        "data: {{\"filler\":\"{filler}\"}}\n\ndata: {{\"filler\":\"{filler}\"}}\n\ndata: [DONE]\n\n"
    );
    answer_user(
        &server,
        "oversized",
        200,
        oversized.clone(),
        "text/event-stream",
    )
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
        let (bytes, mapped, decoded) = complete(
            Answer::Native(answer.clone()),
            Wire::OpenAi,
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
    deployment: &PreparedDeployment,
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
