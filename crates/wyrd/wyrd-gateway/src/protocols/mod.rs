//! Provider wire formats, each converted by one owner.
//!
//! [`openai`], [`anthropic`], [`google`] and [`jev`] each own their format's
//! checks, tool and schema representation, request encoding, buffered reply,
//! refusal, stream events and usage. A module may read the `OpenAI` form it
//! translates from or to, Chat Completions through [`openai::chat`] and
//! [`openai::ChatChunks`] and Responses through [`openai::responses`], and
//! otherwise never reads a peer.
//!
//! [`Wire`] is the closed choice among them. A deployment's provider binding
//! selects it per operation, and the shared adapter and relay only ask it, so
//! a new event or usage member changes one protocol module. A rule only one
//! provider needs belongs in that provider's binding, never here.

pub(crate) mod anthropic;
pub(crate) mod google;
pub(crate) mod jev;
pub(crate) mod openai;
pub(crate) mod usage;

use serde::Serialize;
use serde_json::Value;
use skald_spec::wire::openai_chat::{OpenAiChatStreamChunk, OpenAiUsage};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::{GatewayCallOutcome, GatewayDialect, GatewayOperation};

use wyrd_runtime::resources::ByteCharge;

use anthropic::{AnthropicBetas, AnthropicStream};
use google::GoogleStream;
use openai::{ChatChunks, ResponseWriter};
use usage::{TokenCounts, UsageSubsets};

use crate::request::RequestJson;

/// Protocol of the request body a caller submitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressDialect {
    /// OpenAI-compatible routes: Chat Completions, Responses, and Embeddings.
    OpenAi,
    /// Native Anthropic Messages, from an Anthropic client or Skald, with the
    /// beta capabilities the call enables.
    AnthropicMessages(AnthropicBetas),
    /// Native Gemini `GenerateContent` produced by Skald.
    GeminiGenerateContent,
    /// Native Vertex `GenerateContent` produced by Skald.
    VertexGenerateContent,
    /// Native Jev `systemone` questions.
    Jev,
    /// Native Gemini Decisions questions.
    GeminiDecisions,
}

impl IngressDialect {
    /// Whether a body's `stream` member selects streaming; Google dialects
    /// carry it in the method instead, and the rest never stream.
    pub(crate) const fn streams_in_body(self) -> bool {
        match self {
            Self::OpenAi | Self::AnthropicMessages(_) => true,
            Self::GeminiGenerateContent
            | Self::VertexGenerateContent
            | Self::Jev
            | Self::GeminiDecisions => false,
        }
    }

    /// Beta capabilities the call enables; only native Messages has any.
    pub(crate) fn betas(self) -> AnthropicBetas {
        match self {
            Self::AnthropicMessages(betas) => betas,
            Self::OpenAi
            | Self::GeminiGenerateContent
            | Self::VertexGenerateContent
            | Self::Jev
            | Self::GeminiDecisions => AnthropicBetas::default(),
        }
    }

    /// Public dialect the body is written in; Gemini and Vertex bodies share
    /// one.
    pub(crate) const fn public(self) -> GatewayDialect {
        match self {
            Self::OpenAi => GatewayDialect::OpenAi,
            Self::AnthropicMessages(_) => GatewayDialect::AnthropicMessages,
            Self::GeminiGenerateContent | Self::VertexGenerateContent => {
                GatewayDialect::GeminiGenerateContent
            }
            Self::Jev => GatewayDialect::JevSystemone,
            Self::GeminiDecisions => GatewayDialect::GeminiDecisions,
        }
    }

    /// Name of the dialect in rejections.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAi",
            Self::AnthropicMessages(_) => "AnthropicMessages",
            Self::GeminiGenerateContent => "GeminiGenerateContent",
            Self::VertexGenerateContent => "VertexGenerateContent",
            Self::Jev => "Jev",
            Self::GeminiDecisions => "GeminiDecisions",
        }
    }
}

/// A requested operation or feature the selected deployment cannot represent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {reason}")]
pub struct UnsupportedRequest {
    /// Request path of the unsupported member, such as `messages[2].name`.
    pub field: String,
    /// Stable human-readable reason.
    pub reason: String,
}

impl UnsupportedRequest {
    /// Builds the rejection of `field`.
    pub(crate) fn new(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }
}

/// Upstream protocol family of a deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    /// `OpenAI` routes other than Responses, built-in or compatible.
    OpenAi,
    /// `OpenAI` Responses, whose stream events differ from Chat Completions.
    OpenAiResponses,
    /// Anthropic Messages.
    Anthropic,
    /// Google `GenerateContent` on Gemini or Vertex.
    Google,
    /// Jev `systemone`.
    Jev,
    /// Gemini Decisions, which never streams.
    GoogleDecisions,
}

impl Wire {
    /// Public dialects a deployment speaking this protocol for `operation`
    /// accepts it in, its translated `OpenAI` form first.
    ///
    /// The one owner of dialect eligibility: calls are admitted by it and
    /// discovery lists it. The caller has decided that the deployment's
    /// adapter serves `operation`.
    pub(crate) const fn dialects(self, operation: GatewayOperation) -> &'static [GatewayDialect] {
        match self {
            Self::Jev if matches!(operation, GatewayOperation::SystemOne) => {
                &[GatewayDialect::JevSystemone]
            }
            Self::OpenAi | Self::OpenAiResponses | Self::Jev => &[GatewayDialect::OpenAi],
            // A native Messages body is a chat call; Responses reaches Anthropic
            // only through its translation.
            Self::Anthropic if matches!(operation, GatewayOperation::Responses) => {
                &[GatewayDialect::OpenAi]
            }
            Self::Anthropic => &[GatewayDialect::OpenAi, GatewayDialect::AnthropicMessages],
            Self::Google => &[
                GatewayDialect::OpenAi,
                GatewayDialect::GeminiGenerateContent,
            ],
            Self::GoogleDecisions => &[GatewayDialect::GeminiDecisions],
        }
    }

    /// Whether a Chat Completions conversation is rebuilt message by message for
    /// this protocol, so [`openai::chat::history`] must judge it first. A native
    /// provider judges its own, and Jev reads only the last message.
    pub(crate) const fn translates_history(self) -> bool {
        matches!(self, Self::Anthropic | Self::Google)
    }

    /// Outcome that upstream event `data`, parsed as `event` when it is JSON,
    /// ends its stream with, or `None` when it is not the terminator. Jev and
    /// Decisions never stream.
    pub(crate) fn terminal(self, data: &str, event: Option<&Value>) -> Option<GatewayCallOutcome> {
        match self {
            Self::OpenAi => openai::chat_terminal(data),
            Self::OpenAiResponses => openai::responses_terminal(event?),
            Self::Anthropic => anthropic::terminal(event?),
            Self::Google => google::terminal(event?),
            Self::Jev | Self::GoogleDecisions => None,
        }
    }

    /// Whether stream `event` breaks its protocol so that no later event can
    /// complete the answer. Native and translated streams both fail on it.
    /// Only Google's finish reasons need this: a native `OpenAI` or Anthropic
    /// stream ends on an explicit terminator of its own.
    pub(crate) fn malformed(self, event: &Value) -> bool {
        matches!(self, Self::Google) && google::garbled_finish(event)
    }

    /// Whether one stream `event` carries answer content; role-only,
    /// usage-only, and lifecycle events carry none.
    pub(crate) fn has_content(self, event: &Value) -> bool {
        match self {
            Self::OpenAi | Self::OpenAiResponses => openai::has_content(event),
            Self::Anthropic => anthropic::has_content(event),
            Self::Google => google::has_content(event),
            Self::Jev | Self::GoogleDecisions => false,
        }
    }

    /// The usage object one stream `event` carries, if any.
    pub(crate) fn event_usage(self, event: &Value) -> Option<&Value> {
        match self {
            Self::OpenAi | Self::OpenAiResponses => openai::event_usage(event),
            Self::Anthropic => anthropic::event_usage(event),
            Self::Google => google::event_usage(event),
            Self::Jev | Self::GoogleDecisions => None,
        }
    }

    /// Whether the usage `member` one stream `event` carries is a running count
    /// that is not usage until a later event replaces it.
    pub(crate) fn provisional_usage(self, event: &Value, member: &str) -> bool {
        self == Self::Anthropic && anthropic::provisional_usage(event, member)
    }

    /// Chat completion usage of a translated stream's merged usage `object`,
    /// or `None` when it does not decode or its totals overflow.
    pub(crate) fn chat_usage(self, object: &Value) -> Option<OpenAiUsage> {
        match self {
            Self::Anthropic => anthropic::stream_usage(object),
            Self::Google => google::stream_usage(object),
            Self::OpenAi | Self::OpenAiResponses | Self::Jev | Self::GoogleDecisions => None,
        }
    }

    /// Terminal frame reporting `error` as `message` to a caller speaking this
    /// protocol, or `None` when the protocol has no in-band error or never
    /// streams.
    pub(crate) fn error_frame(self, error: &WyrdError, message: &str) -> Option<Vec<u8>> {
        match self {
            Self::OpenAi => Some(openai::chat_error_frame(error, message)),
            Self::OpenAiResponses => Some(openai::responses_error_frame(error, message)),
            Self::Anthropic => Some(anthropic::error_frame(error, message)),
            Self::Google | Self::Jev | Self::GoogleDecisions => None,
        }
    }

    /// The top-level members an answer may carry its usage object in, in
    /// precedence order. At most two, all that [`usage::usage_member`] keeps.
    pub(crate) const fn usage_names(self) -> &'static [&'static str] {
        match self {
            Self::Google => google::USAGE_NAMES,
            Self::OpenAi
            | Self::OpenAiResponses
            | Self::Anthropic
            | Self::Jev
            | Self::GoogleDecisions => &["usage"],
        }
    }

    /// Token totals of a usage `object`, or `None` when it does not decode or
    /// a total overflows.
    fn counts(self, object: &Value) -> Option<TokenCounts> {
        match self {
            Self::OpenAi | Self::OpenAiResponses => openai::counts(object),
            Self::Anthropic => anthropic::counts(object),
            Self::Google => google::counts(object),
            Self::Jev => jev::counts(object),
            Self::GoogleDecisions => google::decisions::counts(object),
        }
    }

    /// Usage subset dimensions this protocol reports. Each subset is a part of
    /// its parent in [`wyrd_spec::gateway::GATEWAY_USAGE_SUBSETS`], never an
    /// addition to it.
    const fn usage_subsets(self) -> UsageSubsets {
        match self {
            Self::OpenAi | Self::OpenAiResponses => openai::USAGE_SUBSETS,
            Self::Anthropic => anthropic::USAGE_SUBSETS,
            Self::Google => google::USAGE_SUBSETS,
            Self::Jev | Self::GoogleDecisions => &[],
        }
    }

    /// The provider's message in a refused translated call's decoded `body`,
    /// or `None` when it carries none or the protocol is never translated.
    pub(crate) fn refusal_message(self, body: &Value) -> Option<&str> {
        match self {
            Self::Anthropic => anthropic::refusal_message(body),
            Self::Google => google::refusal_message(body),
            Self::Jev => jev::refusal_message(body),
            Self::OpenAi | Self::OpenAiResponses | Self::GoogleDecisions => None,
        }
    }
}

/// Why an upstream event ends a translated stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Untranslated {
    /// The event has no form in the caller's protocol, breaks its protocol's order, or
    /// needs more state than one stream may keep.
    Event,
    /// Process memory cannot hold the state the event adds.
    Memory,
}

/// Memory one translated stream keeps between events.
///
/// Its charge is exactly what the stream's buffers were allowed to allocate,
/// never more than `limit`, and is taken before a buffer grows.
pub(crate) struct Retained {
    /// Process memory charged for the kept buffers.
    charge: ByteCharge,
    /// Most bytes one stream may keep.
    limit: usize,
}

impl Retained {
    /// Keeps nothing yet, charging what it will keep to the empty `charge`.
    pub(crate) const fn new(charge: ByteCharge, limit: usize) -> Self {
        Self { charge, limit }
    }

    /// Charges what a buffer of `capacity` items of `size` bytes, `size` above
    /// zero, needs to hold `needed` items, and returns the capacity it may
    /// allocate: at least `needed`, and exactly `capacity` when they fit.
    ///
    /// The buffer doubles while that takes at most half of the room left, so
    /// appends stay amortized yet spare capacity alone never uses up the bound.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when `needed` items exceed the bound and
    /// [`Untranslated::Memory`] when process memory cannot hold the growth,
    /// charging nothing.
    fn grow(&mut self, capacity: usize, needed: usize, size: usize) -> Result<usize, Untranslated> {
        if needed <= capacity {
            return Ok(capacity);
        }
        let held = usize::try_from(self.charge.bytes()).unwrap_or(usize::MAX);
        let room = self.limit.saturating_sub(held) / size.max(1);
        if needed - capacity > room {
            return Err(Untranslated::Event);
        }
        let target = needed.max(capacity.saturating_add(capacity.min(room / 2)));
        let bytes = (target - capacity).saturating_mul(size);
        self.charge
            .try_grow(u64::try_from(bytes).unwrap_or(u64::MAX))
            .map_err(|_| Untranslated::Memory)?;
        Ok(target)
    }

    /// Returns `bytes` a buffer gave back.
    fn release(&mut self, bytes: usize) {
        self.charge.shrink(u64::try_from(bytes).unwrap_or(u64::MAX));
    }
}

/// One event of a translated stream, in the caller's protocol.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum Translated {
    /// A Chat Completions chunk.
    Chat(OpenAiChatStreamChunk),
    /// A Responses event.
    Responses(Value),
}

impl Translated {
    /// The server-sent event name the caller's protocol gives it, if any.
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Chat(_) => None,
            Self::Responses(event) => event.get("type")?.as_str(),
        }
    }

    /// Outcome of the answer this event ends, when its protocol tells one in
    /// the event itself: a response ends incomplete as well as completed.
    pub(crate) fn outcome(&self) -> Option<GatewayCallOutcome> {
        match self {
            Self::Chat(_) => None,
            Self::Responses(event) => openai::responses_terminal(event),
        }
    }
}

/// Translation of one upstream stream into the caller's `OpenAI` protocol, by
/// the protocol that translates.
pub(crate) enum Translation {
    /// Anthropic Messages, whose events form an ordered lifecycle.
    Anthropic(AnthropicStream),
    /// Google `GenerateContent`, whose events each carry whole parts.
    Google(GoogleStream),
}

impl Translation {
    /// Translates a `wire` stream answering the `OpenAI` `body` of `operation`
    /// into the answer `id` of `model`, or `None` when the protocol has no
    /// translated stream for it.
    pub(crate) fn new(
        wire: Wire,
        operation: GatewayOperation,
        body: &RequestJson,
        id: String,
        model: &str,
    ) -> Option<Self> {
        match (wire, operation) {
            (Wire::Anthropic, GatewayOperation::Responses) => Some(Self::Anthropic(
                AnthropicStream::responses(ResponseWriter::for_body(body, id, model)),
            )),
            (Wire::Anthropic, _) => Some(Self::Anthropic(AnthropicStream::new(
                ChatChunks::for_body(body, id, model),
            ))),
            (Wire::Google, _) => Some(Self::Google(GoogleStream::new(ChatChunks::for_body(
                body, id, model,
            )))),
            (Wire::OpenAi | Wire::OpenAiResponses | Wire::Jev | Wire::GoogleDecisions, _) => None,
        }
    }

    /// The protocol the caller reads.
    pub(crate) const fn caller(&self) -> Wire {
        match self {
            Self::Anthropic(stream) if stream.chat().is_none() => Wire::OpenAiResponses,
            Self::Anthropic(_) | Self::Google(_) => Wire::OpenAi,
        }
    }

    /// The caller's events of one stream `event`, whose lasting state is charged
    /// to `kept`.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated`] when the event has no representation in the
    /// caller's protocol or its state cannot be kept.
    pub(crate) fn event(
        &mut self,
        event: Value,
        kept: &mut Retained,
    ) -> Result<Vec<Translated>, Untranslated> {
        match self {
            Self::Anthropic(stream) => stream.event(event, kept),
            Self::Google(stream) => {
                let chunks = stream.event(event, kept)?;
                Ok(chunks.into_iter().map(Translated::Chat).collect())
            }
        }
    }

    /// The next events owed after the upstream terminator, with the stream's
    /// `merged` usage, or none when none is left.
    pub(crate) fn tail(&mut self, merged: &Value) -> Vec<Translated> {
        match self {
            Self::Anthropic(stream) => stream.tail(merged),
            Self::Google(_) => Vec::new(),
        }
    }

    /// Final Chat usage chunk from the stream's `merged` usage, when the caller
    /// asked for one and the usage decodes.
    pub(crate) fn usage(&self, merged: &Value) -> Option<Translated> {
        match self {
            Self::Anthropic(stream) => stream.chat()?.usage(Wire::Anthropic, merged),
            Self::Google(stream) => stream.chat().usage(Wire::Google, merged),
        }
        .map(Translated::Chat)
    }
}

/// Items of a JSON array member, or none for any other value.
fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Whether a stream event member holds content: neither absent, null, nor an
/// empty string or array.
fn present(value: Option<&Value>) -> bool {
    value.is_some_and(|value| match value {
        Value::Null => false,
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        _ => true,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Wire;
    use super::usage::counted;
    use crate::engine::AttemptUsage;

    /// Answer deltas, tool calls, and Google parts count as first content;
    /// role-only, usage-only, empty, and lifecycle events do not.
    #[test]
    fn first_content_is_an_answer_delta_not_a_lifecycle_event() {
        let content = [
            (
                Wire::OpenAi,
                json!({"choices": [{"delta": {"content": "Hi"}}]}),
            ),
            (
                Wire::OpenAi,
                json!({"choices": [{"delta": {"tool_calls": [{"index": 0}]}}]}),
            ),
            (
                Wire::OpenAiResponses,
                json!({"type": "response.output_text.delta", "delta": "Hi"}),
            ),
            (
                Wire::Anthropic,
                json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Hi"}}),
            ),
            (
                Wire::Google,
                json!({"candidates": [{"content": {"parts": [{"text": "Hi"}]}}]}),
            ),
            (
                Wire::Google,
                json!({"candidates": [{"content": {"parts": [{"functionCall": {"name": "f"}}]}}]}),
            ),
        ];
        let lifecycle = [
            (
                Wire::OpenAi,
                json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}),
            ),
            (
                Wire::OpenAi,
                json!({"choices": [], "usage": {"prompt_tokens": 1}}),
            ),
            (
                Wire::OpenAiResponses,
                json!({"type": "response.created", "response": {}}),
            ),
            (
                Wire::OpenAiResponses,
                json!({"type": "response.output_text.delta", "delta": ""}),
            ),
            (
                Wire::Anthropic,
                json!({"type": "message_start", "message": {}}),
            ),
            (
                Wire::Anthropic,
                json!({"type": "content_block_start", "content_block": {"type": "text", "text": ""}}),
            ),
            (
                Wire::Google,
                json!({"candidates": [{"content": {"parts": [{"text": ""}]}}]}),
            ),
            (Wire::Jev, json!({"answer": "Hi"})),
        ];
        for (wire, event) in content {
            assert!(wire.has_content(&event), "{event}");
        }
        for (wire, event) in lifecycle {
            assert!(!wire.has_content(&event), "{event}");
        }
    }

    /// Provider token counts whose total overflows are unknown to the caller and
    /// to accounting alike, instead of a wrapped total or a one-sided count.
    #[test]
    fn overflowing_provider_counts_are_unknown_everywhere() {
        for (wire, usage) in [
            (
                Wire::Anthropic,
                json!({"input_tokens": u64::MAX, "output_tokens": 1}),
            ),
            (
                Wire::Google,
                json!({"promptTokenCount": u64::MAX, "candidatesTokenCount": 1}),
            ),
        ] {
            assert!(wire.chat_usage(&usage).is_none(), "{usage}");
            assert_eq!(counted(wire, &usage), AttemptUsage::default(), "{usage}");
        }
    }
}
