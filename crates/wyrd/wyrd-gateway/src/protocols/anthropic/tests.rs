//! Chat Completions translation to Anthropic Messages through HTTP dispatch.

use std::fmt::Write as _;

use serde_json::{Value, json};
use wiremock::MockServer;
use wyrd_spec::gateway::{GatewayCallOutcome, GatewayOperation};

use crate::adapter::tests::{
    answer, api_key, attempt, attempt_mode, deployment, dispatch, events, parsed, payloads,
    prepare, received, streamed, tokens_with,
};
use crate::engine::{AttemptResult, AttemptUsage, FailureClass, StreamEnd};
use crate::protocols::IngressDialect;
use crate::snapshot::PreparedDeployment;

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

/// The deployment of the model streamed tools are verified on.
pub(crate) fn verified() -> PreparedDeployment {
    deployment(
        "anthropic/claude-sonnet-4-6",
        json!("anthropic"),
        api_key("x-api-key"),
    )
}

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

/// A `tool_use` block start.
pub(crate) fn call(index: u64, id: &str, name: &str) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}})
}

/// An argument fragment of block `index`.
pub(crate) fn fragment(index: u64, text: &str) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": text}})
}

/// The end of block `index`.
pub(crate) fn end(index: u64) -> Value {
    json!({"type": "content_block_stop", "index": index})
}

/// The message start, counting output before any is generated.
pub(crate) fn start() -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 10, "output_tokens": 1}}})
}

/// The start of text block `index`.
pub(crate) fn text(index: u64) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}})
}

/// The stop reason with its final output count.
pub(crate) fn stop(reason: &str) -> Value {
    json!({"type": "message_delta", "delta": {"stop_reason": reason, "stop_sequence": null}, "usage": {"output_tokens": 9}})
}

/// Streams one tool turn answered by `message_start`, `sent`, and, when
/// `terminated`, `message_stop`; returns the Chat payloads and relay end.
async fn turn(sent: &[Value], terminated: bool) -> (Vec<Value>, StreamEnd) {
    let start = start();
    let terminal = json!({"type": "message_stop"});
    let mut body = String::new();
    for event in std::iter::once(&start)
        .chain(sent)
        .chain(terminated.then_some(&terminal))
    {
        write!(body, "data: {event}\n\n").expect("a string accepts every write");
    }
    let server = MockServer::start().await;
    events(&server, "/v1/messages", &body).await;
    let (bytes, end) = streamed(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &verified(),
        "key",
        &tool_turn(&json!({"stream_options": {"include_usage": true}})),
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

/// Two calls whose argument fragments interleave after leading text keep one
/// Chat index each, counted over calls alone; a call without argument text
/// becomes an empty object, and the finish follows every fragment.
#[tokio::test]
async fn interleaved_calls_keep_their_own_index_and_arguments() {
    let (chunks, end) = turn(
        &[
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Checking."}}),
            end(0),
            call(1, "toolu_a", "weather"),
            call(2, "toolu_b", "time"),
            fragment(1, "{\"city\":"),
            fragment(2, "{\"zone\":\"C"),
            fragment(1, "\"Oslo\"}"),
            fragment(2, "ET\"}"),
            end(2),
            end(1),
            call(3, "toolu_c", "time"),
            end(3),
            stop("tool_use"),
        ],
        true,
    )
    .await;
    let opened = |index: u64, id: &str, name: &str| json!({"tool_calls": [{"index": index, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]});
    let extended = |index: u64, text: &str| json!({"tool_calls": [{"index": index, "function": {"arguments": text}}]});
    let choices: Vec<(Value, Value)> = chunks[..chunks.len() - 1]
        .iter()
        .map(|chunk| {
            let choice = &chunk["choices"][0];
            (choice["delta"].clone(), choice["finish_reason"].clone())
        })
        .collect();
    assert_eq!(
        choices,
        [
            (json!({"role": "assistant"}), Value::Null),
            (json!({"content": "Checking."}), Value::Null),
            (opened(0, "toolu_a", "weather"), Value::Null),
            (opened(1, "toolu_b", "time"), Value::Null),
            (extended(0, "{\"city\":"), Value::Null),
            (extended(1, "{\"zone\":\"C"), Value::Null),
            (extended(0, "\"Oslo\"}"), Value::Null),
            (extended(1, "ET\"}"), Value::Null),
            (opened(2, "toolu_c", "time"), Value::Null),
            (extended(2, "{}"), Value::Null),
            (json!({}), json!("tool_calls")),
        ]
    );
    assert_eq!(chunks[chunks.len() - 1]["usage"]["total_tokens"], 19);
    assert_eq!(end.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(end.usage.normalized, Some(tokens_with(10, 9, &[])));
}

/// Name, events after `message_start`, and whether `message_stop` follows, of
/// one broken stream.
type Broken = (&'static str, Vec<Value>, bool);

/// Streams that end early or complete a call no caller could run.
fn incomplete_calls() -> Vec<Broken> {
    let open = call(0, "toolu_a", "weather");
    let whole = [open.clone(), fragment(0, "{}"), end(0)];
    let with = |more: &[Value]| [&whole[..], more].concat();
    vec![
        ("missing message_stop", with(&[stop("tool_use")]), false),
        ("missing stop reason", with(&[]), true),
        (
            "truncated arguments",
            vec![
                open.clone(),
                fragment(0, "{\"a\":"),
                end(0),
                stop("tool_use"),
            ],
            true,
        ),
        (
            "arguments no decode can hold",
            vec![
                open.clone(),
                fragment(0, "{\"a\":1e400}"),
                end(0),
                stop("tool_use"),
            ],
            true,
        ),
        (
            "arguments that are not an object",
            vec![open.clone(), fragment(0, "[]"), end(0), stop("tool_use")],
            true,
        ),
        (
            "truncated arguments under a normal stop",
            vec![open.clone(), fragment(0, "{"), end(0), stop("end_turn")],
            true,
        ),
        (
            "unended call",
            vec![open.clone(), fragment(0, "{}"), stop("tool_use")],
            true,
        ),
        ("tool finish without a call", vec![stop("tool_use")], true),
    ]
}

/// Streams whose blocks are reused, reopened, ended out of turn, or extended
/// where no block of that kind is open.
fn misordered_blocks() -> Vec<Broken> {
    let open = call(0, "toolu_a", "weather");
    let whole = [open.clone(), fragment(0, "{}"), end(0)];
    let with = |more: &[Value]| [&whole[..], more].concat();
    vec![
        (
            "reused call id",
            with(&[call(1, "toolu_a", "time"), end(1), stop("tool_use")]),
            true,
        ),
        (
            "reused block",
            with(&[call(0, "toolu_b", "time"), end(0), stop("tool_use")]),
            true,
        ),
        (
            "call in an ended text block",
            vec![
                text(0),
                end(0),
                open.clone(),
                fragment(0, "{}"),
                end(0),
                stop("tool_use"),
            ],
            true,
        ),
        (
            "text in an ended call block",
            with(&[text(0), end(0), stop("tool_use")]),
            true,
        ),
        (
            "end of a block that never opened",
            with(&[end(7), stop("tool_use")]),
            true,
        ),
        ("block ended twice", with(&[end(0), stop("tool_use")]), true),
        (
            "unended text block",
            with(&[text(1), stop("tool_use")]),
            true,
        ),
        (
            "text delta inside a call",
            vec![
                open.clone(),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "{}"}}),
                end(0),
                stop("tool_use"),
            ],
            true,
        ),
        (
            "second message_start inside a call",
            vec![
                open.clone(),
                start(),
                fragment(0, "{}"),
                end(0),
                stop("tool_use"),
            ],
            true,
        ),
        (
            "fragment of no call",
            with(&[fragment(7, "{}"), stop("tool_use")]),
            true,
        ),
        (
            "fragment after the block ended",
            with(&[fragment(0, " "), stop("tool_use")]),
            true,
        ),
        (
            "content after the stop reason",
            with(&[stop("tool_use"), call(1, "toolu_b", "time")]),
            true,
        ),
    ]
}

/// A broken tool stream ends in the terminal error, never in a finish reason a
/// caller could act on, and reports no usage.
#[tokio::test]
async fn broken_tool_streams_never_finish() {
    for (name, sent, terminated) in incomplete_calls().into_iter().chain(misordered_blocks()) {
        let (chunks, end) = turn(&sent, terminated).await;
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

/// An answer the provider cut at its length limit or refused keeps that
/// outcome, even inside a call, instead of a tool finish or an error.
#[tokio::test]
async fn length_and_refusal_inside_a_call_keep_their_outcome() {
    for (reason, finish) in [("max_tokens", "length"), ("refusal", "content_filter")] {
        for text in ["", "{\"city\":"] {
            let (chunks, relay) = turn(
                &[
                    call(0, "toolu_a", "weather"),
                    fragment(0, text),
                    end(0),
                    stop(reason),
                ],
                true,
            )
            .await;
            let arguments: String = chunks
                .iter()
                .filter_map(|chunk| {
                    chunk["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"].as_str()
                })
                .collect();
            assert_eq!(arguments, text, "a partial call is never completed");
            assert_eq!(
                chunks[chunks.len() - 2]["choices"][0]["finish_reason"],
                finish
            );
            assert_eq!(relay.outcome, GatewayCallOutcome::Succeeded);
        }
    }
}

/// `message_start` counts output before it is generated. An answer whose
/// `message_delta` never replaces that count, or replaces it with counts whose
/// total overflows, still finishes for the caller, but reports no usage to the
/// caller or to accounting. Usage on any other event changes nothing.
#[tokio::test]
async fn missing_or_malformed_final_usage_stays_unknown() {
    for usage in [
        None,
        Some(Value::Null),
        Some(json!({})),
        Some(json!({"output_tokens": null})),
        Some(json!({"output_tokens": "9"})),
        Some(json!({"output_tokens": -1})),
        Some(json!({"input_tokens": u64::MAX, "output_tokens": 1})),
    ] {
        let mut stop = stop("tool_use");
        let members = stop.as_object_mut().expect("object");
        members.remove("usage");
        members.extend(usage.clone().map(|usage| ("usage".to_owned(), usage)));
        let (chunks, relay) = turn(
            &[
                json!({"type": "ping", "usage": {"input_tokens": 10, "output_tokens": 9}}),
                call(0, "toolu_a", "weather"),
                fragment(0, "{}"),
                end(0),
                stop,
            ],
            true,
        )
        .await;
        assert_eq!(
            chunks.last().expect("finish")["choices"][0]["finish_reason"],
            "tool_calls",
            "{usage:?}"
        );
        assert!(
            chunks.iter().all(|chunk| chunk["usage"].is_null()),
            "{usage:?}: {chunks:?}"
        );
        assert_eq!(
            (relay.outcome, relay.usage),
            (GatewayCallOutcome::Succeeded, AttemptUsage::default()),
            "{usage:?}"
        );
    }
}

/// Dispatches streamed `body` for the verified model over HTTP and returns the
/// attempt with every body the provider received.
async fn dispatched(body: &Value) -> (AttemptResult, Vec<Value>) {
    let server = MockServer::start().await;
    events(&server, "/v1/messages", "").await;
    let result = attempt_mode(
        &dispatch(&server),
        GatewayOperation::ChatCompletions,
        IngressDialect::OpenAi,
        &verified(),
        Some("key"),
        body,
        true,
    )
    .await;
    let received = server
        .received_requests()
        .await
        .expect("recording")
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("json body"))
        .collect();
    (result, received)
}

/// The one body the provider received for streamed `body`.
///
/// # Panics
///
/// Panics when the request is refused or sent other than once.
async fn sent(body: &Value) -> Value {
    let (result, mut received) = dispatched(body).await;
    assert!(
        matches!(result, AttemptResult::Completed { .. }),
        "{result:?}"
    );
    assert_eq!(received.len(), 1, "{body}");
    received.remove(0)
}

/// The member streamed `body` is refused for, before the provider receives
/// anything.
///
/// # Panics
///
/// Panics when the request is accepted or reaches the provider.
async fn refused(body: &Value) -> String {
    let (result, received) = dispatched(body).await;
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
    assert!(received.is_empty(), "{body} was sent: {received:?}");
    prepare(
        IngressDialect::OpenAi,
        GatewayOperation::ChatCompletions,
        true,
        body,
        &verified(),
        None,
    )
    .expect_err("refused")
    .field
}

/// Each tool choice and the parallel switch reach Anthropic as its own
/// control, separately and together, with the forced function's name.
#[tokio::test]
async fn tool_choice_and_parallel_permission_translate_separately() {
    let named = json!({"type": "function", "function": {"name": "time"}});
    for (extra, expected) in [
        (json!({}), Value::Null),
        (json!({"tool_choice": "auto"}), json!({"type": "auto"})),
        (json!({"tool_choice": "required"}), json!({"type": "any"})),
        (
            json!({"tool_choice": named}),
            json!({"type": "tool", "name": "time"}),
        ),
        (json!({"parallel_tool_calls": true}), Value::Null),
        (
            json!({"parallel_tool_calls": false}),
            json!({"type": "auto", "disable_parallel_tool_use": true}),
        ),
        (
            json!({"tool_choice": named, "parallel_tool_calls": false}),
            json!({"type": "tool", "name": "time", "disable_parallel_tool_use": true}),
        ),
        (
            json!({"tool_choice": "none", "parallel_tool_calls": false}),
            json!({"type": "none"}),
        ),
    ] {
        let sent = sent(&tool_turn(&extra)).await;
        assert_eq!(sent["tool_choice"], expected, "{extra}");
    }
}

/// What was not verified together with streamed tools never reaches the
/// provider, and the refusal names the member.
#[tokio::test]
async fn unverified_streamed_tool_requests_are_refused() {
    let function = json!({"name": "w", "parameters": {"type": "object"}, "strict": true});
    let allowed = json!({"type": "allowed_tools", "allowed_tools": {"mode": "auto", "tools": []}});
    let schema =
        json!({"type": "json_schema", "json_schema": {"name": "s", "schema": {"type": "object"}}});
    let image = json!([{"type": "text", "text": "a"}, {"type": "image_url", "image_url": {"url": "https://x.example/a.png"}}]);
    for (extra, field) in [
        (json!({"tool_choice": allowed}), "tool_choice"),
        (
            json!({"tools": [{"type": "function", "function": function}]}),
            "tools[0]",
        ),
        (json!({"response_format": schema}), "response_format"),
        (
            json!({"messages": [{"role": "user", "content": image}]}),
            "messages[0].content[1]",
        ),
    ] {
        assert_eq!(refused(&tool_turn(&extra)).await, field);
    }
}

/// Results reach Anthropic under their own call in the order the caller
/// returned them, and a history whose calls and results do not pair up is
/// refused before dispatch.
#[tokio::test]
async fn history_pairs_every_call_with_one_result() {
    let user = json!({"role": "user", "content": "hi"});
    let calls = |ids: &[&str]| {
        let calls: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id": id, "type": "function", "function": {"name": "time", "arguments": format!("{{\"for\":\"{id}\"}}")}}))
            .collect();
        json!({"role": "assistant", "content": null, "tool_calls": calls})
    };
    let result =
        |id: &str| json!({"role": "tool", "tool_call_id": id, "content": format!("{id} result")});
    let turn = |messages: Value| tool_turn(&json!({"messages": messages}));

    let paired = turn(json!([user, calls(&["a", "b"]), result("b"), result("a")]));
    assert_eq!(
        sent(&paired).await["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "hi"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "a", "name": "time", "input": {"for": "a"}},
                {"type": "tool_use", "id": "b", "name": "time", "input": {"for": "b"}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "b", "content": "b result"},
                {"type": "tool_result", "tool_use_id": "a", "content": "a result"},
            ]},
        ])
    );
    // Consecutive assistant messages form one turn.
    let merged = [
        user.clone(),
        calls(&["a"]),
        calls(&["b"]),
        result("a"),
        result("b"),
    ];
    let sent_merged = sent(&turn(json!(merged))).await;
    let blocks: Vec<_> = ["/1/content", "/2/content"]
        .iter()
        .filter_map(|blocks| {
            sent_merged["messages"]
                .pointer(blocks)
                .and_then(Value::as_array)
        })
        .flatten()
        .map(|block| block.get("id").or_else(|| block.get("tool_use_id")))
        .collect();
    assert_eq!(json!(blocks), json!(["a", "b", "a", "b"]));

    let mut signed = calls(&["a"]);
    signed["tool_calls"][0]["extra_content"] = json!({"google": {"thought_signature": "c2ln"}});
    for (messages, field) in [
        (
            json!([user, calls(&["a", "a"]), result("a")]),
            "messages[1].tool_calls",
        ),
        (
            json!([user, calls(&["a"]), result("a"), calls(&["a"]), result("a")]),
            "messages[3].tool_calls",
        ),
        (
            json!([user, calls(&["a"]), result("z")]),
            "messages[2].tool_call_id",
        ),
        (
            json!([user, calls(&["a"]), result("a"), result("a")]),
            "messages[3].tool_call_id",
        ),
        (
            json!([user, calls(&["a", "b"]), result("a"), user]),
            "messages[1].tool_calls",
        ),
        (json!([user, calls(&["a"])]), "messages[1].tool_calls"),
        (
            json!([user, signed, result("a")]),
            "messages[1].tool_calls[0].extra_content",
        ),
    ] {
        assert_eq!(refused(&turn(messages)).await, field);
    }
}

/// Text parts of a tool result join into one, an empty result stays empty, and a
/// result without text content is refused before dispatch, never sent as empty.
#[tokio::test]
async fn tool_results_are_sent_as_written_or_refused() {
    let text = |text: &str| json!({"type": "text", "text": text});
    let image = json!({"type": "image_url", "image_url": {"url": "https://x.example/a.png"}});
    let turn = |result: Value| {
        let call =
            json!({"id": "a", "type": "function", "function": {"name": "time", "arguments": "{}"}});
        tool_turn(&json!({"messages": [
            {"role": "user", "content": "hi"}, {"role": "assistant", "tool_calls": [call]}, result,
        ]}))
    };
    let answered =
        |content: Value| turn(json!({"role": "tool", "tool_call_id": "a", "content": content}));
    for (content, expected) in [
        (json!([text(""), text("3 "), text("C")]), "3 C"),
        (json!(""), ""),
    ] {
        let sent = sent(&answered(content)).await;
        let block = &sent["messages"][2]["content"][0];
        assert_eq!(
            (&block["tool_use_id"], &block["content"]),
            (&json!("a"), &json!(expected))
        );
    }
    let missing = turn(json!({"role": "tool", "tool_call_id": "a"}));
    for (body, field) in [
        (missing, "messages[2].content"),
        (answered(Value::Null), "messages[2].content"),
        (answered(json!([image])), "messages[2].content[0]"),
        (
            answered(json!([text("3 C"), image])),
            "messages[2].content[1]",
        ),
    ] {
        assert_eq!(refused(&body).await, field);
    }
}
