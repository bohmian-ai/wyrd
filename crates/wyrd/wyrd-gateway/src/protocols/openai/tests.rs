//! `OpenAI` pass-through, Embeddings, Images, Audio, Batches and Responses
//! through HTTP dispatch.

use std::num::NonZeroU32;

use serde_json::{Value, json};
use skald_providers::{EndpointPolicy, MediaAnswer, OpenAiMediaRoute, UploadContent, UploadFile};
use skald_spec::wire::openai_chat::OpenAiToolCall;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_spec::gateway::{GatewayCallId, GatewayCallOutcome, GatewayOperation};

use crate::adapter::tests::{
    answer, attempt, bearer, collect, deployment, dispatch, held_stream, later, model_of,
    native_json, open_stream, parsed, prepare, received, request, targets, tokens, unbounded,
};
use crate::adapter::{HttpProviderDispatch, NativeBody};
use crate::credential::ProviderSecret;
use crate::engine::{
    AttemptResult, AttemptUsage, FailureClass, ProviderAttempt, ResponseBody, ResponseCapture,
};
use crate::protocols::IngressDialect;
use crate::protocols::openai::batch::{BatchAction, BatchInput};
use crate::protocols::openai::chat;
use crate::protocols::openai::media::MediaRequest;
use crate::{BuiltinEndpoints, PreparedDeployment, RequestJson};

/// An OpenAI-compatible deployment receives the caller body unchanged except
/// for the native model, authenticated only by the provider credential, and
/// its usage is normalized and kept canonically.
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
}

/// A large body with escapes and extension members reaches the provider
/// byte-identical apart from its model, serialized once into a buffer sized
/// up front that never grows and keeps little spare capacity.
#[tokio::test]
async fn large_bodies_change_only_their_model_and_serialize_once() {
    let server = MockServer::start().await;
    answer(
        &server,
        "/compat/chat/completions",
        "authorization",
        "Bearer sk-deepseek",
        json!({"id": "c1", "choices": []}),
    )
    .await;
    let target = deployment(
        "deepseek/deepseek-chat",
        json!({"openai_compatible": {"base_url": format!("{}/compat/", server.uri())}}),
        bearer(),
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
        String::from_utf8(requests[0].body.clone()).expect("utf-8 body"),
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
        let native = NativeBody {
            body,
            model,
            withheld: None,
        };
        let json = native.to_json().expect("serializes");
        assert_eq!(
            json,
            serde_json::to_vec(&skald_providers::RequestBody::from(native)).expect("serializes")
        );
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
    deployment: &PreparedDeployment,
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
    deployment: &PreparedDeployment,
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
    &'a PreparedDeployment,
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
    let input = BatchInput::parse(format!("{line}\n").as_bytes()).expect("input parses");
    let secret = ProviderSecret::new("key".to_owned().into());
    let cancel = CancellationToken::new();
    let run = |body: Value, action: BatchAction| {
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
        BatchAction::UploadFile {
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
    let created = run(create.clone(), BatchAction::CreateBatch).await;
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

    let content = run(json!({}), BatchAction::FileContent("file-out".to_owned())).await;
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

/// A Chat stream whose choice finishes with `error` relays unchanged and
/// terminates cleanly but ends failed with its final usage, wherever that usage
/// arrives; every other finish reason ends it successful.
///
/// # Panics
///
/// Panics when a stream aborts, changes bytes, loses its usage, or ends with
/// another outcome.
#[tokio::test]
async fn a_chat_stream_that_finishes_with_error_ends_failed() {
    let usage = json!({"prompt_tokens": 3, "completion_tokens": 5, "total_tokens": 8});
    let finish =
        |index: u32, reason: &str| json!({"index": index, "delta": {}, "finish_reason": reason});
    let ended = |reason: &str| json!({"choices": [finish(0, reason)], "usage": usage});
    let apart = |choices: Value| {
        vec![
            json!({"choices": choices}),
            json!({"choices": [], "usage": usage}),
        ]
    };
    let (failed, succeeded) = (GatewayCallOutcome::Failed, GatewayCallOutcome::Succeeded);
    for (chunks, outcome) in [
        (vec![ended("error")], failed),
        (apart(json!([finish(0, "error")])), failed),
        (
            apart(json!([finish(0, "error"), finish(1, "stop")])),
            failed,
        ),
        (vec![ended("stop")], succeeded),
        (vec![ended("tool_calls")], succeeded),
        (vec![ended("length")], succeeded),
        (apart(json!([finish(0, "content_filter")])), succeeded),
    ] {
        let server = MockServer::start().await;
        let mut body = String::from(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"error\"},\"finish_reason\":null}]}\n\n",
        );
        for chunk in &chunks {
            body.extend(["data: ", &chunk.to_string(), "\n\n"]);
        }
        body.push_str("data: [DONE]\n\n");
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.clone(), "text/event-stream"),
            )
            .mount(&server)
            .await;
        let (bytes, aborted, end) = open_stream(
            &dispatch(&server),
            GatewayOperation::ChatCompletions,
            IngressDialect::OpenAi,
            deployment("openai/gpt-5", json!("openai"), bearer()),
            json!({"model": "m", "messages": [], "stream": true}),
            later(),
            CancellationToken::new(),
        )
        .await;
        assert!(!aborted, "{chunks:?}");
        assert_eq!(String::from_utf8(bytes).expect("utf-8"), body);
        assert_eq!(end.outcome, outcome, "{chunks:?}");
        assert_eq!(end.usage.normalized, Some(tokens(3, 5)), "{chunks:?}");
    }
}

/// Tool-call arguments are accepted exactly when they replay as they were
/// written: a JSON object whose nesting and numbers a decode holds, with whole
/// numbers inside 64 bits. Accepted text always decodes for the target.
#[test]
fn only_arguments_that_replay_unchanged_are_accepted() {
    let deep = |levels: usize| format!("{{\"a\":{}{}}}", "[".repeat(levels), "]".repeat(levels));
    for (text, accepted) in [
        ("{}", true),
        (" {\"city\": \"Oslo\"} ", true),
        (
            "{\"a\":[1,-2.5,1e30,true,null],\"b\":{\"c\":18446744073709551615,\"d\":-9223372036854775808}}",
            true,
        ),
        ("{\"a\\\"1\":\"99999999999999999999 \\\\\"}", true),
        (&deep(100), true),
        ("", false),
        ("[]", false),
        ("null", false),
        ("{\"a\":", false),
        ("{} {}", false),
        ("{\"a\":1e400}", false),
        ("{\"a\":18446744073709551616}", false),
        ("{\"a\":[\"\\\\\",-9223372036854775809]}", false),
        (&deep(200), false),
    ] {
        assert_eq!(chat::replayable(text), accepted, "{text}");
        let call: OpenAiToolCall = serde_json::from_value(json!({
            "id": "a", "type": "function", "function": {"name": "w", "arguments": text},
        }))
        .expect("tool call");
        if accepted {
            chat::arguments_value(&call).expect("accepted arguments decode");
        }
    }
    let unbuildable: OpenAiToolCall = serde_json::from_value(json!({
        "id": "a", "type": "function", "function": {"name": "w", "arguments": "{\"a\":1e400}"},
    }))
    .expect("tool call");
    chat::arguments_value(&unbuildable).expect_err("never replaced by an empty object");
}

/// The verdict on a history of `messages`: `Ok`, or the member it is refused for.
/// The compact text and the decoded body must agree.
///
/// # Panics
///
/// Panics when the two representations are judged differently.
fn verdict(messages: &Value) -> Result<(), String> {
    let body = json!({"model": "m", "messages": messages});
    let text = serde_json::to_vec(&body).expect("serializes");
    let compact = RequestJson::parse(text.into()).expect("json");
    assert!(compact.text().is_some(), "compact text is kept");
    let judge = |body: &RequestJson| chat::history(body).map_err(|error| error.field);
    let judged = judge(&compact);
    assert_eq!(judged, judge(&RequestJson::from(body)), "{messages}");
    judged
}

/// Asserts that a history of `messages` is refused for `field`, or accepted when
/// `field` is empty.
///
/// # Panics
///
/// Panics on any other verdict.
fn assert_verdict(messages: &Value, field: &str) {
    let expected = if field.is_empty() {
        Ok(())
    } else {
        Err(field.to_owned())
    };
    assert_eq!(verdict(messages), expected, "{messages}");
}

/// A function call `id` with `arguments`.
fn function_call(id: &str, arguments: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": "w", "arguments": arguments}})
}

/// Each role accepts only the content Chat Completions gives it: media for a
/// user, a refusal for an assistant, text for all. An empty string is not an
/// omission.
#[test]
fn message_content_is_judged_by_its_role() {
    let text = json!({"type": "text", "text": "3 \"C\"\n"});
    let image = json!({"type": "image_url", "image_url": {"url": "https://x.example/a.png"}});
    let audio = json!({"type": "input_audio", "input_audio": {"data": "AA==", "format": "wav"}});
    let file = json!({"type": "file", "file": {"file_id": "f"}});
    let refusal = json!({"type": "refusal", "refusal": "no"});
    let any = ["system", "user", "assistant", "tool"];
    // Content, and the roles that accept it. Refused content is named as a
    // whole unless a well-formed part stands where its role cannot hold it.
    let cases: [(Value, &[&str], &str); 20] = [
        (json!("a \"quoted\" ☃\n"), &any, ""),
        (json!(""), &any, ""),
        (json!([text]), &any, ""),
        (json!([{"type": "text", "text": ""}, text]), &any, ""),
        (Value::Null, &[], ".content"),
        (json!([image]), &["user"], ".content[0]"),
        (json!([text, image]), &["user"], ".content[1]"),
        (json!([text, audio]), &["user"], ".content[1]"),
        (json!([text, file]), &["user"], ".content[1]"),
        (json!([refusal]), &["assistant"], ".content[0]"),
        (json!([text, refusal]), &[], ".content[1]"),
        (json!(42), &[], ".content"),
        (json!(true), &[], ".content"),
        (json!({"type": "text", "text": "a"}), &[], ".content"),
        (json!([]), &[], ".content"),
        (json!(["a"]), &[], ".content"),
        (json!([["text", "a"]]), &[], ".content"),
        (json!([{"type": "text"}]), &[], ".content"),
        (
            json!([{"type": "image_url", "image_url": ["https://x.example/a.png"]}]),
            &[],
            ".content",
        ),
        (
            json!([{"type": "text", "text": "a", "refusal": "b"}]),
            &[],
            ".content",
        ),
    ];
    for role in any {
        // A tool message needs the call it answers in front of it.
        let mut said = json!({"role": role});
        let before = if role == "tool" {
            said["tool_call_id"] = json!("a");
            json!({"role": "assistant", "tool_calls": [function_call("a", "{}")]})
        } else {
            json!({"role": "user", "content": "hi"})
        };
        assert_verdict(&json!([before, said]), "messages[1].content");
        for (content, roles, member) in &cases {
            said["content"] = content.clone();
            let field = if roles.contains(&role) {
                String::new()
            } else {
                format!("messages[1]{member}")
            };
            assert_verdict(&json!([before, said]), &field);
        }
    }
}

/// An assistant message says something: content, or a call, refusal or spoken
/// answer in its place. A refusal part stands alone, without text or another.
#[test]
fn an_assistant_message_says_one_thing() {
    let text = json!({"type": "text", "text": "a"});
    let refusal = json!({"type": "refusal", "refusal": "no"});
    let audio = json!({"id": "audio_1", "expires_at": 1, "data": "AA==", "transcript": "hi"});
    for (members, member) in [
        (
            json!({"content": null, "tool_calls": null, "refusal": null}),
            ".content",
        ),
        (json!({"refusal": "no"}), ""),
        (json!({"content": null, "audio": audio}), ""),
        (
            json!({"function_call": {"name": "w", "arguments": "{}"}}),
            "",
        ),
        (json!({"refusal": 42}), ".refusal"),
        (json!({"audio": ["audio_1"]}), ".audio"),
        (json!({"function_call": ["w", "{}"]}), ".function_call"),
        (json!({"content": [text, text]}), ""),
        (json!({"content": [text, text, refusal]}), ".content[2]"),
        (json!({"content": [refusal, text]}), ".content[1]"),
        (json!({"content": [refusal, refusal]}), ".content[1]"),
    ] {
        let mut said = members;
        said["role"] = json!("assistant");
        let field = if member.is_empty() {
            String::new()
        } else {
            format!("messages[1]{member}")
        };
        assert_verdict(&json!([{"role": "user", "content": "hi"}, said]), &field);
    }
}

/// A call `OpenAI`'s Python client assembled is valid with the members it adds,
/// and any other content of those members is refused.
///
/// # Panics
///
/// Panics when a verdict differs.
#[test]
fn members_of_a_replayed_call_are_judged_by_shape_and_position() {
    let user = json!({"role": "user", "content": "hi"});
    let asked = |call: &Value| json!({"role": "assistant", "content": null, "tool_calls": [call]});
    let result = json!({"role": "tool", "tool_call_id": "a", "content": "3 C"});
    // What OpenAI's Python client adds when it replays a call it assembled.
    let mut assembled = function_call("a", "{\"city\":\"Oslo\"}");
    assembled["index"] = json!(0);
    assembled["function"]["parsed_arguments"] = Value::Null;
    assembled["extra_content"] = json!({"google": {"thought_signature": "c2ln"}});
    assert_verdict(&json!([user, asked(&assembled), result]), "");
    let with = |member: &str, value: Value| {
        let mut call = assembled.clone();
        *call.pointer_mut(member).expect("member") = value;
        call
    };
    for index in [1, u64::MAX] {
        assert_verdict(
            &json!([user, asked(&with("/index", json!(index))), result]),
            "messages[1].tool_calls[0].index",
        );
    }
    for broken in [
        with("/index", json!(-1)),
        with("/function/parsed_arguments", json!({})),
        with("/extra_content/google", json!({})),
        with("/extra_content/google", json!(["c2ln"])),
    ] {
        assert_verdict(
            &json!([user, asked(&broken), result]),
            "messages[1].tool_calls",
        );
    }
}

/// Tool members are judged on their own role, shape, arguments and pairing. A
/// custom call is valid beside them and hides nothing in a later message.
#[test]
fn tool_members_are_judged_by_role_shape_and_pairing() {
    let user = json!({"role": "user", "content": "hi"});
    let call = function_call("a", "{\"city\":\"Oslo\"}");
    let custom =
        json!({"id": "a", "type": "custom", "custom": {"name": "w", "input": "free \"text\""}});
    let asked = |call: &Value| json!({"role": "assistant", "content": null, "tool_calls": [call]});
    let result = json!({"role": "tool", "tool_call_id": "a", "content": "3 C"});
    for valid in [&call, &custom] {
        assert_verdict(&json!([user, asked(valid), result]), "");
    }
    let mut named = function_call("a", "{}");
    named["function"]["name"] = json!("");
    for broken in [
        function_call("", "{}"),
        named,
        function_call("a", ""),
        function_call("a", "[]"),
        function_call("a", "{\"city\":"),
        function_call("a", "{\"n\":1e400}"),
        json!({"id": "a", "type": "function"}),
        json!({"id": "a", "type": "function", "function": ["w", "{}"]}),
        json!({"id": "a", "type": "custom", "custom": ["w", "text"]}),
        json!({"id": "a", "type": "custom", "custom": {"name": "w"}}),
        json!({"id": "a", "type": "procedure", "function": {"name": "w", "arguments": "{}"}}),
        json!({"id": 1, "type": "function", "function": {"name": "w", "arguments": "{}"}}),
        json!(["function", "a", {"name": "w", "arguments": "{}"}]),
    ] {
        assert_verdict(
            &json!([user, asked(&broken), result]),
            "messages[1].tool_calls",
        );
    }
    let image = json!([{"type": "image_url", "image_url": {"url": "https://x.example/a.png"}}]);
    for (messages, field) in [
        (
            json!([user, {"role": "assistant", "content": "a", "tool_calls": []}]),
            "",
        ),
        (
            json!([user, asked(&custom), result, {"role": "assistant", "content": "", "tool_calls": []}]),
            "messages[3].tool_calls",
        ),
        (
            json!([user, asked(&custom), result, {"role": "assistant", "tool_calls": []}]),
            "messages[3].tool_calls",
        ),
        (
            json!([user, {"role": "assistant", "content": image, "tool_calls": []}]),
            "messages[1].content[0]",
        ),
        (
            json!([user, {"role": "assistant", "content": image, "tool_calls": [call]}, result]),
            "messages[1].content[0]",
        ),
        (json!([user, asked(&call)]), "messages[1].tool_calls"),
        (
            json!([user, asked(&call), user, result]),
            "messages[1].tool_calls",
        ),
        (
            json!([user, asked(&call), result, result]),
            "messages[3].tool_call_id",
        ),
        (
            json!([user, asked(&call), result, asked(&call), result]),
            "messages[3].tool_calls",
        ),
        (
            json!([user, asked(&call), {"role": "tool", "content": "3 C"}]),
            "messages[2].tool_call_id",
        ),
        (
            json!([user, asked(&call), {"role": "tool", "tool_call_id": 1, "content": "3 C"}]),
            "messages[2].tool_call_id",
        ),
        (
            json!([{"role": "user", "content": "hi", "tool_call_id": ""}]),
            "messages[0].tool_call_id",
        ),
        (
            json!([{"role": "user", "content": "hi", "tool_calls": []}]),
            "messages[0].tool_calls",
        ),
        (
            json!([{"role": "user", "content": "hi", "tool_call_id": null, "tool_calls": null}]),
            "",
        ),
        (
            json!([{"role": "narrator", "content": "hi"}]),
            "messages[0].role",
        ),
        (json!([{"content": "hi"}]), "messages[0].role"),
        (json!([["user", "hi"]]), "messages[0]"),
        (json!("hi"), "messages"),
    ] {
        assert_verdict(&messages, field);
    }
}
