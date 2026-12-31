//! `OpenAI` stream events, errors and usage.
//!
//! `OpenAI` bodies pass through natively, so this module only reads their
//! answers. Chat Completions, Responses and Embeddings share one usage
//! reading; Chat Completions and Responses streams end differently.

use serde_json::{Value, json};
use skald_spec::wire::openai_chat::OpenAiUsage;
use skald_spec::wire::openai_embeddings::OpenAiEmbeddingUsage;
use skald_spec::wire::openai_responses::OpenAiResponsesUsage;
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::GatewayCallOutcome;
use wyrd_spec::gateway::openai::{OpenAiError, OpenAiErrorEnvelope};

use super::stream::DONE_FRAME;
use super::{TokenCounts, UsageSubsets, items, present, typed};

/// Usage subset dimensions `OpenAI` reports.
pub(super) const USAGE_SUBSETS: UsageSubsets = &[
    (
        "cache_read_input_tokens",
        &[
            "/prompt_tokens_details/cached_tokens",
            "/input_tokens_details/cached_tokens",
        ],
    ),
    (
        "audio_input_tokens",
        &["/prompt_tokens_details/audio_tokens"],
    ),
    (
        "reasoning_output_tokens",
        &[
            "/completion_tokens_details/reasoning_tokens",
            "/output_tokens_details/reasoning_tokens",
        ],
    ),
    (
        "audio_output_tokens",
        &["/completion_tokens_details/audio_tokens"],
    ),
];

/// Success when Chat Completions event `data` is the `[DONE]` terminator.
pub(super) fn chat_terminal(data: &str) -> Option<GatewayCallOutcome> {
    (data == "[DONE]").then_some(GatewayCallOutcome::Succeeded)
}

/// Outcome of a terminal Responses `event`: success when completed, failure
/// when incomplete or failed.
pub(super) fn responses_terminal(event: &Value) -> Option<GatewayCallOutcome> {
    match event.get("type")?.as_str()? {
        "response.completed" => Some(GatewayCallOutcome::Succeeded),
        "response.incomplete" | "response.failed" => Some(GatewayCallOutcome::Failed),
        _ => None,
    }
}

/// Whether `event` is a Chat delta with content, a tool call, a refusal, or
/// audio, or a Responses `*.delta` event with a non-empty delta.
pub(super) fn has_content(event: &Value) -> bool {
    let responses = event
        .get("type")
        .and_then(Value::as_str)
        .and_then(|kind| kind.rsplit_once('.'))
        .is_some_and(|(_, last)| last == "delta")
        && present(event.get("delta"));
    responses
        || items(event.get("choices")).iter().any(|choice| {
            choice.get("delta").is_some_and(|delta| {
                ["content", "tool_calls", "refusal", "audio"]
                    .iter()
                    .any(|member| present(delta.get(member)))
            })
        })
}

/// Usage of a Chat Completions chunk, or of the response a Responses event
/// carries.
pub(super) fn event_usage(event: &Value) -> Option<&Value> {
    event
        .get("usage")
        .or_else(|| event.pointer("/response/usage"))
}

/// Token totals of a chat, Responses, or embeddings usage `object`, tried in
/// that order.
pub(super) fn counts(object: &Value) -> Option<TokenCounts> {
    typed::<OpenAiUsage>(object)
        .map(|(usage, json)| (usage.prompt_tokens, Some(usage.completion_tokens), json))
        .or_else(|| {
            typed::<OpenAiResponsesUsage>(object)
                .map(|(usage, json)| (usage.input_tokens, Some(usage.output_tokens), json))
        })
        .or_else(|| {
            typed::<OpenAiEmbeddingUsage>(object)
                .map(|(usage, json)| (usage.prompt_tokens, None, json))
        })
        .map(|(input, output, json)| TokenCounts {
            input,
            output,
            json,
        })
}

/// Terminal Chat Completions frames: the error envelope of `error` with
/// `message`, then `[DONE]`.
pub(super) fn chat_error_frame(error: &WyrdError, message: &str) -> Vec<u8> {
    let body = openai_error_body(error.status(), message, Some(error.code()), None);
    let mut frame = format!("data: {body}\n\n").into_bytes();
    frame.extend_from_slice(DONE_FRAME);
    frame
}

/// Terminal Responses `error` event of `error` with `message`.
pub(super) fn responses_error_frame(error: &WyrdError, message: &str) -> Vec<u8> {
    let data = json!({"type": "error", "code": error.code(), "message": message, "param": null});
    format!("event: error\ndata: {data}\n\n").into_bytes()
}

/// Renders the `OpenAI` error envelope `{"error": {message, type, param, code}}`.
///
/// `type` follows `status` the way `OpenAI` SDKs classify errors. Translated
/// provider refusals carry no code or parameter; gateway-originated errors
/// pass their stable Wyrd code and offending request field.
#[must_use]
pub fn openai_error_body(
    status: u16,
    message: &str,
    code: Option<&str>,
    param: Option<&str>,
) -> Value {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    let envelope = OpenAiErrorEnvelope {
        error: OpenAiError {
            message: message.to_owned(),
            kind: kind.to_owned(),
            param: param.map(str::to_owned),
            code: code.map(str::to_owned),
        },
    };
    serde_json::to_value(envelope).unwrap_or(Value::Null)
}
