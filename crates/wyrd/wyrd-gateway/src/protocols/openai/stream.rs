//! `OpenAI` stream events: those a provider sends natively, and the Chat
//! Completions chunks other protocols' events translate into.
//!
//! Chat Completions and Responses streams share content and usage reading but
//! end, and report errors, differently.

use serde_json::{Value, json};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoiceDelta, OpenAiChatStreamChoice, OpenAiChatStreamChunk, OpenAiUsage,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::GatewayCallOutcome;

use super::chat::now;
use super::openai_error_body;
use crate::protocols::usage::TokenCounts;
use crate::protocols::{items, present};
use crate::request::RequestJson;

/// The terminal frame of a successful Chat Completions stream.
pub(crate) const DONE_FRAME: &[u8] = b"data: [DONE]\n\n";

/// Success when Chat Completions event `data` is the `[DONE]` terminator, which
/// also follows a chunk that [failed](chat_failed): the relay must check both.
pub(crate) fn chat_terminal(data: &str) -> Option<GatewayCallOutcome> {
    (data == "[DONE]").then_some(GatewayCallOutcome::Succeeded)
}

/// Whether a Chat Completions chunk finishes a choice with `error`: the supplier
/// stopped generating it, though it still ends the stream with `[DONE]`.
pub(crate) fn chat_failed(event: &Value) -> bool {
    items(event.get("choices"))
        .iter()
        .any(|choice| choice.get("finish_reason").and_then(Value::as_str) == Some("error"))
}

/// Outcome of a terminal Responses `event`: success when completed, failure
/// when incomplete or failed.
pub(crate) fn responses_terminal(event: &Value) -> Option<GatewayCallOutcome> {
    match event.get("type")?.as_str()? {
        "response.completed" => Some(GatewayCallOutcome::Succeeded),
        "response.incomplete" | "response.failed" => Some(GatewayCallOutcome::Failed),
        _ => None,
    }
}

/// Whether `event` is a Chat delta with content, a tool call, a refusal, or
/// audio, or a Responses `*.delta` event with a non-empty delta.
pub(crate) fn has_content(event: &Value) -> bool {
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
/// carries. Both send `null` until they have usage to report.
pub(crate) fn event_usage(event: &Value) -> Option<&Value> {
    event
        .get("usage")
        .or_else(|| event.pointer("/response/usage"))
        .filter(|usage| !usage.is_null())
}

/// Terminal Chat Completions frames: the error envelope of `error` with
/// `message`, then `[DONE]`.
pub(crate) fn chat_error_frame(error: &WyrdError, message: &str) -> Vec<u8> {
    let body = openai_error_body(error.status(), message, Some(error.code()), None);
    let mut frame = format!("data: {body}\n\n").into_bytes();
    frame.extend_from_slice(DONE_FRAME);
    frame
}

/// Terminal Responses `error` event of `error` with `message`.
pub(crate) fn responses_error_frame(error: &WyrdError, message: &str) -> Vec<u8> {
    let data = json!({"type": "error", "code": error.code(), "message": message, "param": null});
    format!("event: error\ndata: {data}\n\n").into_bytes()
}

/// Writer of one chat completion chunk stream, shared by every protocol that
/// translates into it. It judges no provider event.
pub(crate) struct ChatChunks {
    /// Chunk identifier, until the provider's own id is adopted.
    id: String,
    /// Model named in every chunk.
    model: String,
    /// Creation time shared by every chunk.
    created: u64,
    /// Whether the caller asked for a final usage chunk.
    include_usage: bool,
    /// Choices the caller asked for, `n`; a provider choice index at or
    /// beyond it is a protocol failure.
    choices: u32,
    /// Choice indexes whose first chunk already carried the assistant role,
    /// at most `choices` of them.
    started: Vec<u32>,
}

impl ChatChunks {
    /// Starts a chunk stream named `id` for `model`, answering the Chat
    /// Completions `body`: its `stream_options.include_usage` asks for the
    /// final usage chunk, and its `n` bounds the choices relayed, one when
    /// absent.
    pub(crate) fn for_body(body: &RequestJson, id: String, model: &str) -> Self {
        let include_usage = body
            .member("stream_options")
            .is_some_and(|options| options.get("include_usage") == Some(&Value::Bool(true)));
        let choices = body
            .member("n")
            .and_then(|n| n.as_u64())
            .map_or(1, |n| u32::try_from(n).unwrap_or(u32::MAX));
        Self {
            id,
            model: model.to_owned(),
            created: now(),
            include_usage,
            choices: choices.max(1),
            started: Vec::new(),
        }
    }

    /// Identifier every chunk carries.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Names every later chunk `id`, the provider's identifier of the answer.
    pub(crate) fn adopt_id(&mut self, id: String) {
        self.id = id;
    }

    /// Chunk of choice `index` carrying `content` and `finish`; the choice's
    /// first chunk also announces the assistant role.
    ///
    /// Returns `None` for an `index` the caller did not ask for, which bounds
    /// the choices one stream remembers.
    pub(crate) fn chunk(
        &mut self,
        index: u32,
        content: Option<String>,
        finish: Option<&str>,
    ) -> Option<OpenAiChatStreamChunk> {
        self.delta(
            index,
            OpenAiChatChoiceDelta {
                content,
                ..OpenAiChatChoiceDelta::default()
            },
            finish,
        )
    }

    /// Chunk of choice `index` carrying `delta` and `finish`, as
    /// [`Self::chunk`] describes.
    pub(crate) fn delta(
        &mut self,
        index: u32,
        delta: OpenAiChatChoiceDelta,
        finish: Option<&str>,
    ) -> Option<OpenAiChatStreamChunk> {
        if index >= self.choices {
            return None;
        }
        let role = (!self.started.contains(&index)).then(|| {
            self.started.push(index);
            "assistant".to_owned()
        });
        Some(self.envelope(
            vec![OpenAiChatStreamChoice {
                index,
                delta: OpenAiChatChoiceDelta { role, ..delta },
                finish_reason: finish.map(str::to_owned),
                logprobs: None,
            }],
            None,
        ))
    }

    /// Chunk envelope around `choices` and `usage`.
    fn envelope(
        &self,
        choices: Vec<OpenAiChatStreamChoice>,
        usage: Option<OpenAiUsage>,
    ) -> OpenAiChatStreamChunk {
        OpenAiChatStreamChunk {
            id: self.id.clone(),
            object: "chat.completion.chunk".to_owned(),
            created: self.created,
            model: self.model.clone(),
            choices,
            usage,
        }
    }

    /// Final usage chunk of the stream's accepted `counts`, when the caller
    /// asked for one.
    pub(crate) fn usage(&self, counts: &TokenCounts) -> Option<OpenAiChatStreamChunk> {
        self.include_usage
            .then(|| self.envelope(Vec::new(), Some(counts.chat())))
    }
}
