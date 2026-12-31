//! Operation-family journeys for the `OpenAI`-compatible ingress.
//!
//! Chat Completions, Embeddings, and Images are covered by the Rust and
//! Python client journeys. These drive the three families no client journey
//! reaches — Responses, Audio, and Batches — against a real bound server and
//! one local mock upstream, and prove that an adapter which carries only Chat
//! Completions refuses the others before any provider is dispatched. Native
//! Gemini Decisions on `/v1/decisions` is proven against its deployment,
//! capability, permission, and tenant boundaries.

use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use secrecy::ExposeSecret;
use wyrd_testing::Bootstrap;

use crate::harness::{
    Journey, PROVIDER_KEY, assert_provider_credentials, openai_code, refusal, tokens,
};

/// The `<deployment>/<model>` address every call in these journeys names.
const PROJECTION: &str = "openai/gpt-4o";

/// Audio bytes the mock speech upstream returns.
const SPEECH: &[u8] = b"ID3\x04\x00wyrd-gateway-journey-speech";

/// Provider batch id the mock upstream issues.
const UPSTREAM_BATCH: &str = "b-up-1";

/// Provider file id the mock upstream issues for an uploaded input file.
const UPSTREAM_FILE: &str = "file-up-1";

/// Responses stream whose last event completes the response with its usage.
const RESPONSE_EVENTS: &str = concat!(
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}\n\n",
    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"gpt-4o\",\"usage\":{\"input_tokens\":9,\"output_tokens\":5,\"total_tokens\":14}}}\n\n",
);

/// Buffered Responses answer the mock returns for a non-streaming call.
fn response() -> Value {
    json!({
        "id": "resp_0",
        "object": "response",
        "created_at": 1,
        "status": "completed",
        "model": "gpt-4o",
        "output": [{"type": "message", "id": "msg_0", "status": "completed", "role": "assistant",
                    "content": [{"type": "output_text", "text": "hi", "annotations": []}]}],
        "usage": {"input_tokens": 9, "output_tokens": 5, "total_tokens": 14},
    })
}

/// Provider batch object in `status`.
fn upstream_batch(status: &str) -> Value {
    json!({
        "id": UPSTREAM_BATCH,
        "object": "batch",
        "status": status,
        "endpoint": "/v1/chat/completions",
        "input_file_id": UPSTREAM_FILE,
        "output_file_id": null,
        "error_file_id": null,
        "request_counts": {"total": 2, "completed": 0, "failed": 0},
        "metadata": {"team": "provider-extension"},
    })
}

/// One batch input line with `id` targeting `url` for `model`.
fn batch_line(id: &str, url: &str, model: &str) -> String {
    json!({"custom_id": id, "method": "POST", "url": url,
           "body": {"model": model, "messages": [{"role": "user", "content": "hi"}]}})
    .to_string()
}

/// A `multipart/form-data` body of `fields` and one file `part`.
///
/// Each part is a `(name, value)` text field; `part` is a
/// `(name, filename, content type, bytes)` file.
fn multipart(fields: &[(&str, &str)], part: (&str, &str, &str, &[u8])) -> Vec<u8> {
    let (name, filename, content_type, bytes) = part;
    let mut body = Vec::new();
    for (field, value) in fields {
        body.extend_from_slice(
            format!(
                "--wyrd\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--wyrd\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--wyrd--\r\n");
    body
}

/// Mounts every mock upstream route the three families reach.
async fn mount_upstream(journey: &Journey) {
    let upstream = &journey.upstream;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(body_string_contains("\"stream\":true"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(RESPONSE_EVENTS, "text/event-stream"))
        .with_priority(1)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response()))
        .with_priority(2)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(SPEECH, "audio/mpeg"))
        .mount(upstream)
        .await;
    for route in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"text": "hi"})))
            .mount(upstream)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id": UPSTREAM_FILE, "object": "file", "purpose": "batch", "bytes": 1}),
        ))
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/batches"))
        .respond_with(ResponseTemplate::new(200).set_body_json(upstream_batch("validating")))
        .mount(upstream)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/v1/batches/{UPSTREAM_BATCH}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(upstream_batch("in_progress")))
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/batches/{UPSTREAM_BATCH}/cancel")))
        .respond_with(ResponseTemplate::new(200).set_body_json(upstream_batch("cancelling")))
        .mount(upstream)
        .await;
}

/// Proves `POST /v1/responses`, the three Audio routes, and the Batches
/// submission lifecycle through the public server, and that a chat-only
/// adapter carries none of them.
///
/// Responses answers buffered and relays its native event stream to the
/// terminal `response.completed`; speech returns the provider's audio bytes
/// and content type while the two transcription forms stream a multipart
/// upload, and a form past the Audio upload limit is refused `413` before any
/// dispatch; a batch is uploaded, created, read, listed, and cancelled under
/// Wyrd ids that are never the provider's, with an unsupported batch endpoint
/// refused before the file is uploaded. Every dispatch carries the operator
/// key and never the caller token, and an Anthropic deployment can neither
/// declare nor serve a non-chat operation.
///
/// # Panics
/// Panics when a status, body, relayed stream, upstream route, credential, or
/// refusal expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn responses_audio_and_batches_dispatch_through_the_public_server() {
    let journey = Journey::start().await;
    mount_upstream(&journey).await;
    journey
        .deploy(
            "openai",
            "authorization",
            &["chat_completions", "responses", "audio", "batches"],
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];

    // Responses: buffered, then the native stream to its terminal event.
    let buffered = journey
        .post(
            "/v1/responses",
            &bearer,
            &json!({"model": PROJECTION, "input": "hi", "max_output_tokens": 16}),
        )
        .await;
    assert_eq!(buffered.status().as_u16(), 200);
    assert_eq!(
        buffered.json::<Value>().await.expect("response json"),
        response(),
        "the Responses answer relays unchanged"
    );
    let streamed = journey
        .post(
            "/v1/responses",
            &bearer,
            &json!({"model": PROJECTION, "input": "hi", "max_output_tokens": 16, "stream": true}),
        )
        .await;
    assert_eq!(streamed.status().as_u16(), 200);
    assert_eq!(streamed.headers()["content-type"], "text/event-stream");
    assert_eq!(
        streamed.text().await.expect("complete stream"),
        RESPONSE_EVENTS,
        "a Responses stream relays its native events, terminator included"
    );

    // Audio: speech returns bytes, both upload forms return a transcript.
    let speech = journey
        .post(
            "/v1/audio/speech",
            &bearer,
            &json!({"model": PROJECTION, "input": "hi", "voice": "alloy"}),
        )
        .await;
    assert_eq!(speech.status().as_u16(), 200);
    assert_eq!(speech.headers()["content-type"], "audio/mpeg");
    assert_eq!(
        speech.bytes().await.expect("audio bytes").as_ref(),
        SPEECH,
        "speech relays the provider's bytes unchanged"
    );
    for route in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
        let form = multipart(
            &[("model", PROJECTION)],
            ("file", "clip.mp3", "audio/mpeg", SPEECH),
        );
        let transcribed = journey
            .http
            .post(format!("{}{route}", journey.base))
            .bearer_auth(&journey.caller)
            .header("content-type", "multipart/form-data; boundary=wyrd")
            .body(form)
            .send()
            .await
            .expect("upload sends");
        assert_eq!(
            transcribed.status().as_u16(),
            200,
            "{route}: {}",
            transcribed.text().await.unwrap_or_default()
        );
        assert_eq!(
            transcribed.json::<Value>().await.expect("transcript json"),
            json!({"text": "hi"}),
            "{route} relays the provider's transcript"
        );
    }

    // An upload past the Audio form limit is refused before any dispatch.
    let dispatched = journey.upstream_calls().await.len();
    let oversized = journey
        .http
        .post(format!("{}/v1/audio/transcriptions", journey.base))
        .bearer_auth(&journey.caller)
        .header("content-type", "multipart/form-data; boundary=wyrd")
        .body(multipart(
            &[("model", PROJECTION)],
            (
                "file",
                "big.wav",
                "audio/wav",
                &vec![0_u8; 25 * 1024 * 1024 + 1],
            ),
        ))
        .send()
        .await
        .expect("upload sends");
    assert_eq!(
        oversized.status().as_u16(),
        413,
        "an oversized form is refused"
    );
    assert_eq!(
        journey.upstream_calls().await.len(),
        dispatched,
        "an oversized form reaches no provider"
    );

    // Batches: an unsupported endpoint never uploads; the supported one runs
    // the whole lifecycle under Wyrd ids.
    let upload = |jsonl: String| {
        let form = multipart(
            &[("purpose", "batch")],
            ("file", "in.jsonl", "application/jsonl", jsonl.as_bytes()),
        );
        journey
            .http
            .post(format!("{}/v1/files", journey.base))
            .bearer_auth(&journey.caller)
            .header("content-type", "multipart/form-data; boundary=wyrd")
            .body(form)
            .send()
    };
    let uploads = || async {
        journey
            .upstream_calls()
            .await
            .iter()
            .filter(|call| call.url.path() == "/v1/files")
            .count()
    };
    let unsupported = refusal(
        upload(batch_line("a", "/v1/images/generations", PROJECTION))
            .await
            .expect("upload sends"),
        400,
        "WYRD_GATEWAY_400_INVALID_REQUEST",
        openai_code,
    )
    .await;
    assert_eq!(
        unsupported["error"]["param"], "file[0].url",
        "an unsupported batch endpoint names its line: {unsupported}"
    );
    assert_eq!(uploads().await, 0, "an invalid input file never uploads");

    let jsonl = format!(
        "{}\n{}\n",
        batch_line("a", "/v1/chat/completions", PROJECTION),
        batch_line("b", "/v1/chat/completions", PROJECTION)
    );
    let uploaded = upload(jsonl.clone()).await.expect("upload sends");
    assert_eq!(uploaded.status().as_u16(), 200);
    let file: Value = uploaded.json().await.expect("file json");
    let file_id = file["id"].as_str().expect("file id").to_owned();
    assert!(
        file_id.starts_with("file-") && file_id != UPSTREAM_FILE,
        "the caller gets a Wyrd file id, never the provider's: {file}"
    );
    assert_eq!(file["bytes"], jsonl.len());
    let sent = journey
        .upstream_calls()
        .await
        .into_iter()
        .find(|call| call.url.path() == "/v1/files")
        .expect("the upload dispatched");
    let sent = String::from_utf8_lossy(&sent.body).into_owned();
    assert!(
        sent.contains("\"model\":\"gpt-4o\"") && !sent.contains(PROJECTION),
        "every line reaches the provider with its native model: {sent}"
    );

    let created = journey
        .post(
            "/v1/batches",
            &bearer,
            &json!({"input_file_id": file_id, "endpoint": "/v1/chat/completions",
                    "completion_window": "24h"}),
        )
        .await;
    assert_eq!(created.status().as_u16(), 200);
    let created: Value = created.json().await.expect("batch json");
    let batch_id = created["id"].as_str().expect("batch id").to_owned();
    assert!(
        batch_id.starts_with("batch_") && batch_id != UPSTREAM_BATCH,
        "the caller gets a Wyrd batch id, never the provider's: {created}"
    );
    assert_eq!(created["input_file_id"], file_id.as_str());
    assert_eq!(created["status"], "validating");

    let read = journey
        .http
        .get(format!("{}/v1/batches/{batch_id}", journey.base))
        .bearer_auth(&journey.caller)
        .send()
        .await
        .expect("batch read sends");
    assert_eq!(read.status().as_u16(), 200);
    let read: Value = read.json().await.expect("batch json");
    assert_eq!(
        (read["id"].as_str(), read["status"].as_str()),
        (Some(batch_id.as_str()), Some("in_progress")),
        "a read refreshes the batch from its provider: {read}"
    );

    let listed = journey
        .http
        .get(format!("{}/v1/batches?limit=10", journey.base))
        .bearer_auth(&journey.caller)
        .send()
        .await
        .expect("batch list sends");
    assert_eq!(listed.status().as_u16(), 200);
    let listed: Value = listed.json().await.expect("batch list json");
    assert_eq!(
        listed["data"]
            .as_array()
            .expect("a batch list")
            .iter()
            .filter_map(|batch| batch["id"].as_str())
            .collect::<Vec<_>>(),
        [batch_id.as_str()],
        "the tenant's batch is listed: {listed}"
    );

    let cancelled = journey
        .post(
            &format!("/v1/batches/{batch_id}/cancel"),
            &bearer,
            &json!({}),
        )
        .await;
    assert_eq!(cancelled.status().as_u16(), 200);
    let cancelled: Value = cancelled.json().await.expect("batch json");
    assert_eq!(
        (cancelled["id"].as_str(), cancelled["status"].as_str()),
        (Some(batch_id.as_str()), Some("cancelling"))
    );

    let dispatched = journey.upstream_calls().await;
    assert_eq!(
        dispatched.len(),
        9,
        "two Responses calls, three Audio calls, and the upload, creation, read, \
         and cancellation dispatched; the listing is a stored read"
    );
    assert_provider_credentials(
        &dispatched,
        "authorization",
        &format!("Bearer {PROVIDER_KEY}"),
        &journey.caller,
    );

    // A chat-only adapter carries no other operation, at administration and
    // at dispatch.
    journey
        .deploy("anthropic", "x-api-key", &["chat_completions"])
        .await;
    let declared = journey
        .try_put(
            "provider-deployments/anthropic-embeddings",
            json!({
                "name": "anthropic-embeddings",
                "adapter": "anthropic",
                "auth": {"api_key_header": {"header": "x-api-key", "credential": "anthropic-key"}},
                "capabilities": ["embeddings"],
            }),
        )
        .await;
    assert_eq!(declared.status().as_u16(), 400);
    let declared: Value = declared.json().await.expect("refusal is JSON");
    assert_eq!(
        declared.get("code").and_then(Value::as_str),
        Some("WYRD_GATEWAY_400_INVALID_CONFIGURATION"),
        "an Anthropic deployment cannot declare Embeddings: {declared}"
    );
    for (route, body) in [
        (
            "/v1/embeddings",
            json!({"model": "anthropic/claude-sonnet-5", "input": "hi"}),
        ),
        (
            "/v1/responses",
            json!({"model": "anthropic/claude-sonnet-5", "input": "hi", "max_output_tokens": 16}),
        ),
        (
            "/v1/audio/speech",
            json!({"model": "anthropic/claude-sonnet-5", "input": "hi", "voice": "alloy"}),
        ),
    ] {
        refusal(
            journey.post(route, &bearer, &body).await,
            404,
            "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
            openai_code,
        )
        .await;
    }
    assert_eq!(
        journey.upstream_calls().await.len(),
        dispatched.len(),
        "no refused operation reaches a provider"
    );
}

/// Proves native Gemini Decisions on `POST /v1/decisions`.
///
/// A caller granted the `gemini` deployment reaches Google's
/// `/v1beta/decisions` with the operator key and the resolved model, gets
/// Google's answer intact, Noul confidence included, and the captured row
/// accounts Google's input tokens. Before any provider is called, the
/// Gateway refuses a principal without invoke permission, an unknown member
/// or generation option, Anthropic and Vertex deployments, whose adapters
/// cannot serve Decisions, at administration and at dispatch, the `gemini`
/// deployment once it no longer declares the capability, and a second tenant,
/// which also sees none of the first tenant's captured calls.
///
/// # Panics
/// Panics when a status, body, upstream request, credential, capture, or
/// refusal expectation fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gemini_decisions_dispatch_natively_within_their_boundaries() {
    let journey = Journey::start().await;
    journey.capture_metadata().await;
    let answer = json!({
        "answers": {"billing": {"type": "noul", "noul": 0.97, "confidence": 0.97}},
        "usage": {"total_input_tokens": 310, "total_output_tokens": 0, "total_tokens": 310,
                  "input_tokens_by_modality": [{"modality": "text", "tokens": 310}]},
    });
    Mock::given(method("POST"))
        .and(path("/v1beta/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
        .mount(&journey.upstream)
        .await;
    journey
        .deploy("gemini", "x-goog-api-key", &["decisions"])
        .await;
    journey
        .deploy("anthropic", "x-api-key", &["chat_completions"])
        .await;
    let vertex = |name: &str, capability: &str| {
        json!({
            "name": name,
            "adapter": {"vertex": {"project": "acme", "location": "us-central1"}},
            "auth": {"bearer": {"credential": "vertex-key"}},
            "capabilities": [capability],
        })
    };
    journey
        .put(
            "provider-credentials/vertex-key",
            json!({
                "name": "vertex-key",
                "provider": "vertex",
                "source": {"managed_secret": {"secret": PROVIDER_KEY}},
            }),
        )
        .await;
    journey
        .put(
            "provider-deployments/vertex",
            vertex("vertex", "chat_completions"),
        )
        .await;
    let bearer = |token: &str| vec![("authorization", format!("Bearer {token}"))];
    let questions = json!({"billing": {"type": "noul", "instructions": "Is it about billing?"}});
    let body = |model: &str| json!({"model": model, "input": "My card was charged twice.", "questions": questions});

    let answered = journey
        .post(
            "/v1/decisions",
            &bearer(&journey.caller),
            &body("gemini/gemini-decision-1"),
        )
        .await;
    assert_eq!(answered.status().as_u16(), 200);
    assert_eq!(
        answered.json::<Value>().await.expect("answer json"),
        answer,
        "Google's answer relays intact"
    );
    let dispatched = journey.upstream_calls().await;
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].url.path(), "/v1beta/decisions");
    assert_eq!(
        dispatched[0].body_json::<Value>().expect("upstream body"),
        body("gemini-decision-1"),
        "the upstream sees the resolved model and the caller's input and questions"
    );
    assert_provider_credentials(&dispatched, "x-goog-api-key", PROVIDER_KEY, &journey.caller);
    assert_eq!(journey.settled_usage(1).await, vec![tokens(310, 0)]);

    refusal(
        journey
            .post(
                "/v1/decisions",
                &bearer(&journey.reader),
                &body("gemini/gemini-decision-1"),
            )
            .await,
        403,
        "WYRD_PERMISSION_403_DENIED_RBAC",
        openai_code,
    )
    .await;
    for member in ["tools", "temperature"] {
        let mut extra = body("gemini/gemini-decision-1");
        extra[member] = json!([]);
        refusal(
            journey
                .post("/v1/decisions", &bearer(&journey.caller), &extra)
                .await,
            400,
            "WYRD_GATEWAY_400_INVALID_REQUEST",
            openai_code,
        )
        .await;
    }
    let anthropic = json!({
        "name": "anthropic-decisions",
        "adapter": "anthropic",
        "auth": {"api_key_header": {"header": "x-api-key", "credential": "anthropic-key"}},
        "capabilities": ["decisions"],
    });
    for (declaration, model) in [
        (anthropic, "anthropic/claude-sonnet-5"),
        (
            vertex("vertex-decisions", "decisions"),
            "vertex/gemini-decision-1",
        ),
    ] {
        let route = format!(
            "provider-deployments/{}",
            declaration["name"].as_str().expect("deployment name")
        );
        let declared = journey.try_put(&route, declaration).await;
        assert_eq!(declared.status().as_u16(), 400, "{route}");
        let declared: Value = declared.json().await.expect("refusal is JSON");
        assert_eq!(
            declared.get("code").and_then(Value::as_str),
            Some("WYRD_GATEWAY_400_INVALID_CONFIGURATION"),
            "the adapter cannot declare Decisions: {declared}"
        );
        refusal(
            journey
                .post("/v1/decisions", &bearer(&journey.caller), &body(model))
                .await,
            404,
            "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
            openai_code,
        )
        .await;
    }
    journey
        .deploy("gemini", "x-goog-api-key", &["chat_completions"])
        .await;
    refusal(
        journey
            .post(
                "/v1/decisions",
                &bearer(&journey.caller),
                &body("gemini/gemini-decision-1"),
            )
            .await,
        404,
        "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
        openai_code,
    )
    .await;

    let other = journey
        .server
        .seed_tenant("decisions-other")
        .await
        .expect("second tenant seeds");
    let Bootstrap::Machine {
        id: other_id,
        api_key: other_key,
        ..
    } = journey
        .server
        .bootstrap_service_in_tenant(other, "decisions_other", &["admin"])
        .await
        .expect("second-tenant service bootstraps")
    else {
        panic!("service bootstrap returned a user principal");
    };
    refusal(
        journey
            .post(
                "/v1/decisions",
                &bearer(other_key.expose_secret()),
                &body("gemini/gemini-decision-1"),
            )
            .await,
        404,
        "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
        openai_code,
    )
    .await;
    assert_eq!(
        journey
            .captured_json(
                &other_key,
                "SELECT CAST(sub_principal_id AS VARCHAR) AS sub, error_code, attempt_count, refused \
                 FROM bifrost.gateway.calls",
                1,
            )
            .await,
        vec![json!({
            "sub": other_id.to_string(),
            "error_code": "WYRD_GATEWAY_404_MODEL_UNAVAILABLE",
            "attempt_count": 0,
            "refused": true,
        })],
        "the second tenant reads its own refused call and none of the first tenant's"
    );
    assert_eq!(
        journey.upstream_calls().await.len(),
        1,
        "no refused call reaches a provider"
    );
}

/// Proves the batch list serves the stored metadata projection and follows
/// committed changes, while create, read and cancel relay the provider's live
/// object.
///
/// A created batch reads back with the provider's request counts and
/// metadata. Listing it twice answers the same six-member projection with
/// Wyrd ids and no request counts or metadata. After a cancel commits the
/// provider's new status, the next listing shows it.
///
/// # Panics
/// Panics when a status, relayed member, listed projection, or listed status
/// after the cancel differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn gateway_cache_batches() {
    let journey = Journey::start().await;
    mount_upstream(&journey).await;
    journey
        .deploy("openai", "authorization", &["chat_completions", "batches"])
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];
    let jsonl = format!("{}\n", batch_line("a", "/v1/chat/completions", PROJECTION));
    let form = multipart(
        &[("purpose", "batch")],
        ("file", "in.jsonl", "application/jsonl", jsonl.as_bytes()),
    );
    let uploaded = journey
        .http
        .post(format!("{}/v1/files", journey.base))
        .bearer_auth(&journey.caller)
        .header("content-type", "multipart/form-data; boundary=wyrd")
        .body(form)
        .send()
        .await
        .expect("upload sends");
    assert_eq!(uploaded.status().as_u16(), 200);
    let file: Value = uploaded.json().await.expect("file json");
    let created = journey
        .post(
            "/v1/batches",
            &bearer,
            &json!({"input_file_id": file["id"], "endpoint": "/v1/chat/completions",
                    "completion_window": "24h"}),
        )
        .await;
    assert_eq!(created.status().as_u16(), 200);
    let created: Value = created.json().await.expect("batch json");
    assert_eq!(
        created["request_counts"]["total"], 2,
        "creation relays live"
    );
    let batch_id = created["id"].as_str().expect("batch id").to_owned();

    let list = || async {
        let listed = journey
            .http
            .get(format!("{}/v1/batches?limit=10", journey.base))
            .bearer_auth(&journey.caller)
            .send()
            .await
            .expect("batch list sends");
        assert_eq!(listed.status().as_u16(), 200);
        let listed: Value = listed.json().await.expect("batch list json");
        listed["data"].as_array().expect("a batch list").clone()
    };
    let projected = json!([{
        "id": batch_id,
        "object": "batch",
        "status": "validating",
        "input_file_id": file["id"],
        "output_file_id": null,
        "error_file_id": null,
    }]);
    assert_eq!(
        Value::Array(list().await),
        projected,
        "the stored projection"
    );
    assert_eq!(Value::Array(list().await), projected, "a repeated listing");

    let cancelled = journey
        .post(
            &format!("/v1/batches/{batch_id}/cancel"),
            &bearer,
            &json!({}),
        )
        .await;
    assert_eq!(cancelled.status().as_u16(), 200);
    let listed = list().await;
    assert_eq!(
        listed[0]["status"], "cancelling",
        "the committed cancel reaches the next listing"
    );
}

/// Proves a captured binary answer is billed as standalone storage, never as
/// accepted ingress, through the tenant's own `/v1/tenants/{tenantKey}/usage` report.
///
/// A `payload` capture policy selecting the response stores a 64 KiB speech
/// answer as one Gateway capture object. Once the call drains and its usage
/// is projected, the report's standalone storage is exactly the answer's
/// bytes, while Gateway ingress counts only the call record, which is far
/// smaller than the audio it references.
///
/// # Panics
/// Panics when the call or report is refused, or a measured category differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_captured_speech_answer_is_standalone_storage_not_ingress() {
    let audio = vec![7_u8; 64 * 1024];
    let journey = Journey::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/speech"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(audio.clone(), "audio/mpeg"))
        .mount(&journey.upstream)
        .await;
    journey.deploy("openai", "authorization", &["audio"]).await;
    journey
        .put(
            "capture-policy",
            json!({"mode": "payload", "payload_fields": ["response"]}),
        )
        .await;
    let bearer = vec![("authorization", format!("Bearer {}", journey.caller))];

    let speech = journey
        .post(
            "/v1/audio/speech",
            &bearer,
            &json!({"model": PROJECTION, "input": "hi", "voice": "alloy"}),
        )
        .await;
    assert_eq!(speech.status().as_u16(), 200);
    assert_eq!(
        speech.bytes().await.expect("audio bytes").len(),
        audio.len()
    );
    journey.drain_calls().await;
    journey
        .server
        .project_usage()
        .await
        .expect("the call's usage is recorded");

    let today = chrono::Utc::now().date_naive();
    let report = journey
        .http
        .get(format!(
            "{}/v1/tenants/test-tenant-1/usage?from={today}T00:00:00Z&to={}T00:00:00Z",
            journey.base,
            today + chrono::TimeDelta::days(1)
        ))
        .header("x-wyrd-access-token", format!("Bearer {}", journey.admin))
        .send()
        .await
        .expect("usage read sends");
    assert_eq!(report.status().as_u16(), 200);
    let report: Value = report.json().await.expect("usage json");
    assert_eq!(
        report["storage"]["standalone_bytes"].as_u64(),
        Some(audio.len() as u64),
        "the captured answer is stored once as standalone content: {report}"
    );
    let gateway = report["totals"]
        .as_array()
        .expect("totals")
        .iter()
        .find(|total| total["source"] == "gateway")
        .and_then(|total| total["bytes"].as_u64())
        .expect("a gateway total");
    assert!(
        gateway > 0 && gateway < audio.len() as u64,
        "Gateway ingress counts the call record, not the audio it references: {report}"
    );
}
