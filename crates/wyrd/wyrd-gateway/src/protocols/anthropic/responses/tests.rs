//! Stateless Responses translation to Anthropic Messages through HTTP dispatch.

use std::fmt::Write as _;

use serde_json::{Value, json};
use wiremock::MockServer;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::gateway::{GatewayCallOutcome, GatewayOperation};

use crate::adapter::tests::{
    answer, attempt_mode, collect, deployment, dispatch, events, parsed, prepare, received,
    tokens_with,
};
use crate::engine::{AttemptResult, FailureClass, StreamEnd};
use crate::protocols::anthropic::AnthropicStream;
use crate::protocols::anthropic::tests::{call, end, fragment, start, stop, text, verified};
use crate::protocols::openai::ResponseWriter;
use crate::protocols::{IngressDialect, Retained, Untranslated};
use crate::request::RequestJson;

/// Identifier every attempt of these tests answers under.
const ANSWER: &str = "00000000000000000000000000000abc";

/// A stateless Responses request offering `weather`, with `extra` members.
fn turn(extra: &Value) -> Value {
    let mut body = json!({
        "model": "m", "store": false, "max_output_tokens": 64, "input": "hi",
        "tools": [{"type": "function", "name": "weather", "description": "Weather of a city.", "strict": false, "parameters": {"type": "object"}}],
    });
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());
    body
}

/// Sends `body` to `server` for the verified model.
async fn send(server: &MockServer, body: &Value) -> AttemptResult {
    let stream = body["stream"] == true;
    attempt_mode(
        &dispatch(server),
        GatewayOperation::Responses,
        IngressDialect::OpenAi,
        &verified(),
        Some("sk-ant"),
        body,
        stream,
    )
    .await
}

/// The buffered response to a turn the provider answers with `content`,
/// `stop_reason` and 10 input, 2 cached, 3 cache-written and 4 output tokens.
async fn buffered(
    server: &MockServer,
    body: &Value,
    content: Value,
    reason: &str,
) -> AttemptResult {
    answer(server, "/v1/messages", "x-api-key", "sk-ant", json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-6",
        "content": content, "stop_reason": reason, "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3}
    }))
    .await;
    send(server, body).await
}

/// Every event of a streamed turn the provider answers with `sent` after its
/// start, and the relay end.
async fn stream(sent: &[Value], terminated: bool) -> (Vec<Value>, StreamEnd) {
    let (start, terminal) = (start(), json!({"type": "message_stop"}));
    let mut body = String::new();
    for event in std::iter::once(&start)
        .chain(sent)
        .chain(terminated.then_some(&terminal))
    {
        write!(body, "data: {event}\n\n").expect("a string accepts every write");
    }
    let server = MockServer::start().await;
    events(&server, "/v1/messages", &body).await;
    let result = send(&server, &turn(&json!({"stream": true}))).await;
    let (bytes, aborted, end) = collect(result).await;
    assert!(!aborted, "stream ends terminated");
    let events = String::from_utf8(bytes).expect("text");
    let events = events
        .split_terminator("\n\n")
        .map(|frame| {
            let (name, data) = frame.split_once('\n').expect("a named event");
            let data: Value =
                serde_json::from_str(data.strip_prefix("data: ").expect("data")).expect("json");
            assert_eq!(name.strip_prefix("event: "), data["type"].as_str());
            data
        })
        .collect();
    (events, end)
}

/// Types of `events`, without their shared prefix.
fn kinds(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| {
            let kind = event["type"].as_str().expect("type");
            kind.strip_prefix("response.").unwrap_or(kind)
        })
        .collect()
}

/// Instructions, ordered text and a replayed call reach Messages in their own
/// places under the caller's call identifier, and the answer returns as a
/// response whose items keep the provider's order and call identifier.
#[tokio::test]
async fn a_replayed_turn_translates_to_messages_and_back() {
    let server = MockServer::start().await;
    let body = turn(&json!({
        "instructions": "Be brief.", "temperature": 0.5, "parallel_tool_calls": false, "tool_choice": "required",
        "input": [
            {"role": "developer", "content": "Use metric."},
            {"role": "user", "content": [{"type": "input_text", "text": "Weather?"}, {"type": "input_text", "text": "In Oslo."}]},
            {"id": "msg_x_0", "type": "message", "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "Checking.", "annotations": [], "logprobs": []}]},
            {"id": "fc_x_1", "type": "function_call", "status": "completed", "call_id": "toolu_0", "name": "weather", "arguments": "{\"city\":\"Oslo\"}"},
            {"type": "function_call_output", "call_id": "toolu_0", "output": "3 C"},
            {"role": "user", "content": "And Bergen?"},
        ],
    }));
    let content = json!([
        {"type": "text", "text": "Next."},
        {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Bergen"}},
        {"type": "text", "text": ""},
    ]);
    let result = buffered(&server, &body, content, "tool_use").await;
    assert_eq!(
        received(&server).await,
        json!({
            "model": "claude-sonnet-4-6", "max_tokens": 64, "temperature": 0.5,
            "system": "Be brief.\n\nUse metric.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Weather?"}, {"type": "text", "text": "In Oslo."}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Checking."}, {"type": "tool_use", "id": "toolu_0", "name": "weather", "input": {"city": "Oslo"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_0", "content": "3 C"}, {"type": "text", "text": "And Bergen?"}]},
            ],
            "tools": [{"name": "weather", "description": "Weather of a city.", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
        })
    );
    let AttemptResult::Completed {
        body: sent, usage, ..
    } = result
    else {
        panic!("translated response expected, got {result:?}");
    };
    assert_eq!(sent.recorded(), (GatewayCallOutcome::Succeeded, None));
    let mut response = parsed(&sent);
    assert!(response["created_at"].take().is_u64());
    assert_eq!(
        response,
        json!({
            "id": format!("resp_{ANSWER}"), "object": "response", "created_at": null, "status": "completed",
            "error": null, "incomplete_details": null, "model": "claude-sonnet-4-6",
            "output": [
                {"id": format!("msg_{ANSWER}_0"), "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "Next.", "annotations": [], "logprobs": []}]},
                {"id": format!("fc_{ANSWER}_1"), "type": "function_call", "status": "completed", "call_id": "toolu_1", "name": "weather", "arguments": "{\"city\":\"Bergen\"}"},
            ],
            "previous_response_id": null, "store": false,
            "usage": {
                "input_tokens": 15, "input_tokens_details": {"cached_tokens": 2, "cache_write_tokens": 3},
                "output_tokens": 4, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 19,
            },
            "max_output_tokens": 64, "parallel_tool_calls": false, "temperature": 0.5,
            "tool_choice": "required", "tools": body["tools"], "top_p": null,
        })
    );
    assert_eq!(
        usage.normalized,
        Some(tokens_with(
            15,
            4,
            &[
                ("cache_read_input_tokens", 2),
                ("cache_write_input_tokens", 3)
            ]
        ))
    );
}

/// An answer the provider cut short is an incomplete response ending in an
/// incomplete item, never a completed one. The attempt is no success either, and
/// still reports the usage it bills.
#[tokio::test]
async fn a_cut_answer_is_incomplete() {
    for (reason, detail) in [
        ("max_tokens", "max_output_tokens"),
        ("refusal", "content_filter"),
    ] {
        let server = MockServer::start().await;
        let content = json!([{"type": "text", "text": "Ne"}]);
        let result = buffered(&server, &turn(&json!({})), content, reason).await;
        let AttemptResult::Completed { body, usage, .. } = result else {
            panic!("response expected, got {result:?}");
        };
        let recorded = (GatewayCallOutcome::Failed, Some(FailureClass::AfterOutput));
        assert_eq!(body.recorded(), recorded);
        let cached = [
            ("cache_read_input_tokens", 2),
            ("cache_write_input_tokens", 3),
        ];
        assert_eq!(usage.normalized, Some(tokens_with(15, 4, &cached)));
        let response = parsed(&body);
        assert_eq!(response["status"], "incomplete");
        assert_eq!(response["incomplete_details"], json!({"reason": detail}));
        assert_eq!(response["output"][0]["status"], "incomplete");
    }
}

/// Streamed text and calls open, grow and close as output items in the
/// provider's order. Every event of an item carries its identifier and index, a
/// call keeps the provider's call identifier, a call without argument text
/// closes with an empty object, and the last event holds the whole answer and
/// its usage.
#[tokio::test]
async fn streamed_items_keep_their_order_identifiers_and_arguments() {
    let (events, relay) = stream(
        &[
            text(0),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Check"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ing."}}),
            end(0),
            text(1),
            end(1),
            call(2, "toolu_a", "weather"),
            fragment(2, ""),
            fragment(2, "{\"city\":"),
            fragment(2, "\"Oslo\"}"),
            end(2),
            call(3, "toolu_b", "time"),
            end(3),
            stop("tool_use"),
        ],
        true,
    )
    .await;
    assert_eq!(
        kinds(&events),
        [
            "created",
            "output_item.added",
            "content_part.added",
            "output_text.delta",
            "output_text.delta",
            "output_text.done",
            "content_part.done",
            "output_item.done",
            "output_item.added",
            "function_call_arguments.delta",
            "function_call_arguments.delta",
            "function_call_arguments.done",
            "output_item.done",
            "output_item.added",
            "function_call_arguments.delta",
            "function_call_arguments.done",
            "output_item.done",
            "completed",
        ]
    );
    for (number, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], number);
    }
    let ids = ["msg", "fc", "fc"].map(|kind| format!("{kind}_{ANSWER}"));
    for event in &events[1..17] {
        let index = usize::try_from(event["output_index"].as_u64().expect("index")).expect("fits");
        let id = event.get("item_id").unwrap_or(&event["item"]["id"]);
        assert_eq!(*id, format!("{}_{index}", ids[index]), "{event}");
    }
    let deltas: Vec<_> = events.iter().filter_map(|e| e["delta"].as_str()).collect();
    assert_eq!(deltas, ["Check", "ing.", "{\"city\":", "\"Oslo\"}", "{}"]);
    assert_eq!(events[0]["response"]["status"], "in_progress");
    assert_eq!(events[0]["response"]["output"], json!([]));

    let response = &events[17]["response"];
    let output = response["output"].as_array().expect("output");
    let closed: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| &event["item"])
        .collect();
    assert_eq!(output.iter().collect::<Vec<_>>(), closed);
    assert_eq!(output[0]["content"][0]["text"], "Checking.");
    let calls: Vec<_> = output[1..]
        .iter()
        .map(|item| {
            json!([
                item["call_id"],
                item["name"],
                item["arguments"],
                item["status"]
            ])
        })
        .collect();
    assert_eq!(
        json!(calls),
        json!([
            ["toolu_a", "weather", "{\"city\":\"Oslo\"}", "completed"],
            ["toolu_b", "time", "{}", "completed"],
        ])
    );
    assert_eq!(response["usage"]["total_tokens"], 19);
    assert_eq!(response["id"], events[0]["response"]["id"]);
    assert_eq!(relay.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(relay.usage.normalized, Some(tokens_with(10, 9, &[])));
}

/// Streamed usage that cannot be accepted leaves both the finished response
/// and accounting without usage, and never costs the caller the answer.
#[tokio::test]
async fn unaccepted_streamed_usage_is_null_in_the_finished_response() {
    let mut last = stop("end_turn");
    last["usage"] = json!({"output_tokens": "9"});
    let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hi"}});
    let (events, relay) = stream(&[text(0), delta, end(0), last], true).await;
    let finished = events.last().expect("terminal");
    assert_eq!(finished["type"], "response.completed");
    let response = &finished["response"];
    assert_eq!(response["output"][0]["content"][0]["text"], "Hi");
    assert_eq!(response["usage"], Value::Null);
    assert_eq!(relay.outcome, GatewayCallOutcome::Succeeded);
    assert_eq!(relay.usage.normalized, None);
}

/// A stream the provider cut at its limit or refused ends incomplete and
/// failed, with the usage it reported, and the call it cut is never closed as
/// one the caller may run.
#[tokio::test]
async fn a_cut_stream_ends_incomplete_with_its_usage() {
    for (reason, detail) in [
        ("max_tokens", "max_output_tokens"),
        ("refusal", "content_filter"),
    ] {
        for arguments in ["", "{\"city\":"] {
            let (events, relay) = stream(
                &[
                    call(0, "toolu_a", "weather"),
                    fragment(0, arguments),
                    end(0),
                    stop(reason),
                ],
                true,
            )
            .await;
            let last = events.last().expect("terminal");
            assert_eq!(last["type"], "response.incomplete");
            assert_eq!(
                last["response"]["incomplete_details"],
                json!({"reason": detail})
            );
            let item = &last["response"]["output"][0];
            assert_eq!(
                (&item["status"], &item["arguments"]),
                (&json!("incomplete"), &json!(arguments))
            );
            assert!(
                events
                    .iter()
                    .all(|event| event["item"]["status"] != "completed"),
                "{events:?}"
            );
            assert_eq!(relay.outcome, GatewayCallOutcome::Failed);
            assert_eq!(relay.usage.normalized, Some(tokens_with(10, 9, &[])));
        }
    }
}

/// A stream that breaks its protocol, claims completion of a call the caller
/// cannot run, or stops before its end closes no item it had open and ends in
/// the Responses error event, never in a finished response.
#[tokio::test]
async fn a_broken_stream_never_reports_a_finished_response() {
    let cut = [
        call(0, "toolu_a", "weather"),
        fragment(0, "{\"city\":"),
        end(0),
    ];
    let with = |last: Value| [&cut[..], &[last]].concat();
    for (name, sent, terminated) in [
        ("unfinished arguments", with(stop("tool_use")), true),
        ("unfinished arguments before a block", with(text(1)), true),
        ("no stop reason", cut.to_vec(), true),
        ("no terminator", cut.to_vec(), false),
    ] {
        let (events, relay) = stream(&sent, terminated).await;
        assert_eq!(
            kinds(&events),
            [
                "created",
                "output_item.added",
                "function_call_arguments.delta",
                "error"
            ],
            "{name}"
        );
        assert_eq!(
            events[3]["code"], "WYRD_GATEWAY_502_UPSTREAM_UNAVAILABLE",
            "{name}"
        );
        assert_eq!(relay.outcome, GatewayCallOutcome::Failed, "{name}");
        assert_eq!(relay.usage.normalized, None, "{name}");
    }
}

/// The member a stateless `body` is refused for, before the provider receives
/// anything.
///
/// # Panics
///
/// Panics when the request is accepted or reaches the provider.
async fn refused(body: &Value) -> String {
    let server = MockServer::start().await;
    events(&server, "/v1/messages", "").await;
    let result = send(&server, body).await;
    assert!(
        matches!(
            result,
            AttemptResult::Failed {
                class: FailureClass::Rejected,
                ..
            }
        ),
        "{body}: {result:?}"
    );
    let received = server.received_requests().await.expect("recording");
    assert!(received.is_empty(), "{body} was sent");
    prepare(
        IngressDialect::OpenAi,
        GatewayOperation::Responses,
        false,
        body,
        &verified(),
        None,
    )
    .expect_err("refused")
    .field
}

/// Stored state, background work, provider tools and settings Messages cannot
/// express never reach the provider, and each refusal names its member.
#[tokio::test]
async fn state_and_settings_messages_lacks_are_refused_by_name() {
    let function = |extra: Value| {
        let mut tool = json!({"type": "function", "name": "w", "strict": false});
        tool.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        json!({"tools": [tool]})
    };
    for (extra, field) in [
        (json!({"store": null}), "store"),
        (json!({"store": true}), "store"),
        (json!({"max_output_tokens": null}), "max_output_tokens"),
        (
            json!({"previous_response_id": "resp_1"}),
            "previous_response_id",
        ),
        (json!({"conversation": "conv_1"}), "conversation"),
        (json!({"prompt": {"id": "pmpt_1"}}), "prompt"),
        (json!({"background": true}), "background"),
        (json!({"truncation": "auto"}), "truncation"),
        (json!({"reasoning": {"effort": "low"}}), "reasoning"),
        (
            json!({"include": ["reasoning.encrypted_content"]}),
            "include",
        ),
        (json!({"metadata": {"k": "v"}}), "metadata"),
        (json!({"temperature": 1.5}), "temperature"),
        (
            json!({"text": {"format": {"type": "json_object"}}}),
            "text.format",
        ),
        (
            json!({"tools": [{"type": "web_search_preview"}]}),
            "tools[0]",
        ),
        (
            json!({"tools": [{"type": "custom", "name": "w"}]}),
            "tools[0]",
        ),
        (
            json!({"tools": [{"type": "namespace", "name": "n", "description": "d", "tools": []}]}),
            "tools[0]",
        ),
        (function(json!({"strict": true})), "tools[0].strict"),
        (function(json!({"strict": null})), "tools[0].strict"),
        (
            function(json!({"defer_loading": true})),
            "tools[0].defer_loading",
        ),
        (
            json!({"tool_choice": {"type": "web_search_preview"}}),
            "tool_choice",
        ),
    ] {
        assert_eq!(refused(&turn(&extra)).await, field, "{extra}");
    }
    let unverified = deployment(
        "anthropic/claude-sonnet-5",
        json!("anthropic"),
        json!("none"),
    );
    let error = prepare(
        IngressDialect::OpenAi,
        GatewayOperation::Responses,
        false,
        &turn(&json!({})),
        &unverified,
        None,
    )
    .expect_err("an unreviewed model translates no Responses");
    assert_eq!(error.field, "model");
}

/// Input items, roles and parts without a Messages equivalent never reach the
/// provider, and each refusal names its place in the conversation.
#[tokio::test]
async fn items_messages_cannot_hold_are_refused_by_place() {
    let item = |item: Value| json!({"input": [{"role": "user", "content": "hi"}, item]});
    let part = |part: Value| item(json!({"role": "user", "content": [part]}));
    let answered =
        json!([{"type": "output_text", "text": "a", "annotations": [{"type": "url_citation"}]}]);
    for (extra, field) in [
        (json!({"input": ""}), "input"),
        (json!({"input": []}), "input"),
        (
            json!({"input": [{"role": "system", "content": "s"}]}),
            "input",
        ),
        (
            item(json!({"role": "system", "content": "late"})),
            "input[1].role",
        ),
        (
            item(json!({"role": "critic", "content": "a"})),
            "input[1].role",
        ),
        (
            item(json!({"role": "user", "content": ""})),
            "input[1].content",
        ),
        (
            item(json!({"role": "assistant", "content": "a", "phase": "commentary"})),
            "input[1].phase",
        ),
        (
            item(json!({"type": "message", "role": "assistant", "content": answered})),
            "input[1].content[0].annotations",
        ),
        (
            item(json!({"type": "reasoning", "id": "rs_1", "summary": []})),
            "input[1]",
        ),
        (
            item(json!({"type": "compaction", "encrypted_content": "x"})),
            "input[1]",
        ),
        (
            part(json!({"type": "input_text", "text": ""})),
            "input[1].content[0]",
        ),
        (
            part(json!({"type": "input_image", "image_url": "https://x.example/a.png"})),
            "input[1].content[0]",
        ),
        (
            part(json!({"type": "input_file", "file_id": "file_1"})),
            "input[1].content[0]",
        ),
    ] {
        assert_eq!(refused(&turn(&extra)).await, field, "{extra}");
    }
}

/// Calls and results that do not pair up under one call identifier are refused
/// before dispatch, an item's identifier in place of a call's included.
#[tokio::test]
async fn a_history_that_does_not_pair_up_is_refused() {
    let user = json!({"role": "user", "content": "hi"});
    let call = |id: &str| json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": id, "name": "weather", "arguments": "{}"});
    let result = |id: &str| json!({"type": "function_call_output", "call_id": id, "output": "3 C"});
    let mut cut = call("a");
    cut["arguments"] = json!("{\"city\":");
    let mut spaced = call("a");
    spaced["namespace"] = json!("n");
    for (input, field) in [
        (json!([user, call("a"), result("fc_a")]), "input[2].call_id"),
        (json!([user, result("a")]), "input[1].call_id"),
        (
            json!([user, call("a"), result("a"), result("a")]),
            "input[3].call_id",
        ),
        (json!([user, call("a"), call("a"), result("a")]), "input[2]"),
        (json!([user, call("a")]), "input[1]"),
        (
            json!([user, call("a"), call("b"), result("a"), user]),
            "input[2]",
        ),
        (json!([user, call(""), result("")]), "input[1]"),
        (json!([user, cut, result("a")]), "input[1].arguments"),
        (json!([user, spaced, result("a")]), "input[1].namespace"),
        (
            json!([user, call("a"), {"type": "function_call_output", "call_id": "a", "output": [{"type": "input_image", "image_url": "https://x.example/a.png"}]}]),
            "input[2].output[0]",
        ),
    ] {
        assert_eq!(
            refused(&turn(&json!({"input": input}))).await,
            field,
            "{input}"
        );
    }
}

/// Text a response must repeat at its end stays within the stream's bound: the
/// first byte past it is refused, and nothing stays charged after the stream.
#[test]
fn repeated_text_stays_within_the_bound() {
    const LIMIT: usize = 4096;
    let ledger = ByteLedger::new(u64::MAX);
    let mut kept = Retained::new(ledger.empty_charge(), LIMIT);
    let body = RequestJson::from(turn(&json!({})));
    let writer = ResponseWriter::for_body(&body, "resp_1".to_owned(), "m");
    let mut stream = AnthropicStream::responses(writer);
    stream.event(start(), &mut kept).expect("starts");
    stream.event(text(0), &mut kept).expect("opens");
    let delta = json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "x"}});
    let refused = (0..=LIMIT).find_map(|_| stream.event(delta.clone(), &mut kept).err());
    assert_eq!(refused, Some(Untranslated::Event));
    assert!(ledger.used() <= u64::try_from(LIMIT).expect("fits"));
    drop(kept);
    assert_eq!(ledger.used(), 0);
}
