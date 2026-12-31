//! `OpenAI` stream events: those a provider sends natively, and the Chat
//! Completions chunks other protocols' events translate into.
//!
//! Chat Completions and Responses streams share content and usage reading but
//! end, and report errors, differently.

use serde_json::value::RawValue;
use serde_json::{Value, json};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoiceDelta, OpenAiChatStreamChoice, OpenAiChatStreamChunk, OpenAiToolCallDelta,
    OpenAiToolFunctionCallDelta, OpenAiUsage,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::GatewayCallOutcome;

use super::chat::now;
use super::openai_error_body;
use crate::protocols::{Wire, items, present};
use crate::request::RequestJson;

/// The terminal frame of a successful Chat Completions stream.
pub(crate) const DONE_FRAME: &[u8] = b"data: [DONE]\n\n";

/// Success when Chat Completions event `data` is the `[DONE]` terminator.
pub(crate) fn chat_terminal(data: &str) -> Option<GatewayCallOutcome> {
    (data == "[DONE]").then_some(GatewayCallOutcome::Succeeded)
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
/// carries.
pub(crate) fn event_usage(event: &Value) -> Option<&Value> {
    event
        .get("usage")
        .or_else(|| event.pointer("/response/usage"))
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

/// One tool call a translated stream opened.
struct StreamedCall {
    /// The provider's content block carrying the call.
    block: u64,
    /// Provider call identifier, relayed unchanged.
    id: String,
    /// Argument text relayed so far, judged only once the call is complete.
    arguments: String,
    /// Whether the provider ended the call's block.
    closed: bool,
}

impl StreamedCall {
    /// Whether the call ended with arguments a client can decode: a JSON
    /// object, or no text at all, which means an empty object.
    fn complete(&self) -> bool {
        self.closed
            && (self.arguments.is_empty()
                || serde_json::from_str::<&RawValue>(&self.arguments)
                    .is_ok_and(|raw| raw.get().starts_with('{')))
    }
}

/// Translation state of one chat completion chunk stream.
///
/// Tool calls belong to choice 0, the only one a provider that streams calls
/// by content block answers. A call's Chat index is its position in `calls`,
/// so other content never shifts it. The finish reason is held from
/// [`Self::stop`] until [`Self::finish`], so a stream that is cut before its
/// terminator never shows the caller a finished answer.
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
    /// Tool calls in the order the provider opened them.
    // ponytail: found by linear scan, newest first; index by block if one
    // turn ever carries thousands of calls.
    calls: Vec<StreamedCall>,
    /// Bytes allocated for `calls` and the text in them.
    held: usize,
    /// Finish reason waiting for the provider's terminator.
    stopped: Option<&'static str>,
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
            calls: Vec::new(),
            held: 0,
            stopped: None,
        }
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
    fn delta(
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

    /// Bytes allocated for tool-call state, for the relay to bound and charge.
    /// It never shrinks.
    pub(crate) const fn held(&self) -> usize {
        self.held
    }

    /// Most bytes one event of `size` JSON bytes can add to [`Self::held`].
    ///
    /// An event grows the call list or one argument buffer. That at most
    /// doubles it, or gives the list the four slots a new one starts with; the
    /// text an event carries is never longer than its JSON.
    pub(crate) const fn growth(&self, size: usize) -> usize {
        self.held
            .saturating_add(size)
            .saturating_add(4 * size_of::<StreamedCall>())
    }

    /// Whether the provider already gave its finish reason, after which it may
    /// send no more content.
    pub(crate) const fn is_stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// Whether content `block` carries a tool call.
    pub(crate) fn is_call(&self, block: u64) -> bool {
        self.calls.iter().any(|call| call.block == block)
    }

    /// Opens the call of content `block`: the chunk naming its `id` and
    /// function `name`, with no argument text yet.
    ///
    /// Returns `None` for an empty `id` or `name`, and for a block or `id`
    /// another call of the stream already uses.
    pub(crate) fn open_call(
        &mut self,
        block: u64,
        id: String,
        name: String,
    ) -> Option<OpenAiChatStreamChunk> {
        let taken = self
            .calls
            .iter()
            .any(|call| call.block == block || call.id == id);
        if taken || id.is_empty() || name.is_empty() {
            return None;
        }
        let index = u32::try_from(self.calls.len()).ok()?;
        let before = self.calls.capacity();
        self.calls.push(StreamedCall {
            block,
            id: id.clone(),
            arguments: String::new(),
            closed: false,
        });
        let slots = self.calls.capacity().saturating_sub(before);
        self.held = self
            .held
            .saturating_add(slots.saturating_mul(size_of::<StreamedCall>()))
            .saturating_add(id.len());
        self.call_chunk(OpenAiToolCallDelta {
            index,
            id: Some(id),
            kind: Some("function".to_owned()),
            function: Some(OpenAiToolFunctionCallDelta {
                name: Some(name),
                arguments: Some(String::new()),
            }),
        })
    }

    /// Relays argument text `fragment` of the call in content `block`. The
    /// fragment is not read as JSON; [`Self::stop`] judges the whole.
    ///
    /// Returns `None` when `block` has no open call.
    pub(crate) fn extend_call(
        &mut self,
        block: u64,
        fragment: String,
    ) -> Option<OpenAiChatStreamChunk> {
        let index = self.calls.iter().rposition(|call| call.block == block)?;
        let call = self.calls.get_mut(index).filter(|call| !call.closed)?;
        let before = call.arguments.capacity();
        call.arguments.push_str(&fragment);
        self.held = self
            .held
            .saturating_add(call.arguments.capacity().saturating_sub(before));
        self.call_chunk(arguments(index, fragment)?)
    }

    /// Ends the call in content `block`; a block carrying no call is ignored.
    ///
    /// Returns `None` when that call already ended.
    pub(crate) fn close_call(&mut self, block: u64) -> Option<()> {
        match self.calls.iter_mut().rev().find(|call| call.block == block) {
            Some(call) if call.closed => None,
            Some(call) => {
                call.closed = true;
                Some(())
            }
            None => Some(()),
        }
    }

    /// Holds finish `reason` until [`Self::finish`].
    ///
    /// Returns `None` when the reason claims a completed answer its calls
    /// contradict: `tool_calls` without a call, or `tool_calls` or `stop` with
    /// a call left open or holding arguments that are not a JSON object. Any
    /// other reason, such as `length`, tells the caller the answer is partial
    /// and keeps whatever arrived.
    pub(crate) fn stop(&mut self, reason: &'static str) -> Option<()> {
        let completed = match reason {
            "tool_calls" => !self.calls.is_empty() && self.calls.iter().all(StreamedCall::complete),
            "stop" => self.calls.iter().all(StreamedCall::complete),
            _ => true,
        };
        completed.then(|| self.stopped = Some(reason))
    }

    /// Final chunks of a stream whose terminator arrived: an empty argument
    /// object for each completed call that streamed none, then the held
    /// finish reason.
    ///
    /// Returns `None` when the provider never gave a finish reason.
    pub(crate) fn finish(&mut self) -> Option<Vec<OpenAiChatStreamChunk>> {
        let reason = self.stopped?;
        let mut chunks = Vec::new();
        if matches!(reason, "tool_calls" | "stop") {
            for index in 0..self.calls.len() {
                if self.calls.get(index)?.arguments.is_empty() {
                    chunks.push(self.call_chunk(arguments(index, "{}".to_owned())?)?);
                }
            }
        }
        chunks.push(self.chunk(0, None, Some(reason))?);
        Some(chunks)
    }

    /// Chunk carrying one tool-call fragment.
    fn call_chunk(&mut self, call: OpenAiToolCallDelta) -> Option<OpenAiChatStreamChunk> {
        self.delta(
            0,
            OpenAiChatChoiceDelta {
                tool_calls: Some(vec![call]),
                ..OpenAiChatChoiceDelta::default()
            },
            None,
        )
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

    /// Final usage chunk from the `merged` usage of a `wire` stream, when the
    /// caller asked for one and the usage decodes.
    pub(crate) fn usage(&self, wire: Wire, merged: &Value) -> Option<OpenAiChatStreamChunk> {
        if !self.include_usage {
            return None;
        }
        Some(self.envelope(Vec::new(), Some(wire.chat_usage(merged)?)))
    }
}

/// Fragment adding argument text `text` to the call at `index`, or `None` for
/// an index past what the wire carries.
fn arguments(index: usize, text: String) -> Option<OpenAiToolCallDelta> {
    Some(OpenAiToolCallDelta {
        index: u32::try_from(index).ok()?,
        id: None,
        kind: None,
        function: Some(OpenAiToolFunctionCallDelta {
            name: None,
            arguments: Some(text),
        }),
    })
}
