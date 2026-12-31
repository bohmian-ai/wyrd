//! Google `GenerateContent` stream events translated into Chat Completions
//! chunks.

use serde_json::Value;
use skald_spec::wire::google_generate::{GoogleGenerateContentResponse, GooglePart};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoiceDelta, OpenAiChatStreamChunk, OpenAiToolCall, OpenAiToolCallDelta,
    OpenAiToolFunctionCallDelta,
};

use super::{choice_index, finish, garbled_finish, tool_call};
use crate::protocols::openai::ChatChunks;
use crate::protocols::{Retained, Untranslated};

/// Translation of one `GenerateContent` stream.
///
/// Google sends each function call whole in one part, so a call becomes one
/// tool-call delta. Calls may spread over events and mix with text; a call's
/// Chat index is its position in `calls`, so other parts never shift it. Tools
/// stream only for a request of one choice, so every call belongs to choice 0.
/// The identifiers kept between events grow only through [`Retained`].
pub(crate) struct GoogleStream {
    /// Writer of the caller's chunks.
    chat: ChatChunks,
    /// Chat identifiers of the calls relayed so far, in order.
    // ponytail: scanned for each new call; a set if one turn ever carries
    // thousands of calls.
    calls: Vec<String>,
}

impl GoogleStream {
    /// Starts translating a stream onto `chat`.
    pub(crate) const fn new(chat: ChatChunks) -> Self {
        Self {
            chat,
            calls: Vec::new(),
        }
    }

    /// Writer of the caller's chunks, for the final usage chunk.
    pub(crate) const fn chat(&self) -> &ChatChunks {
        &self.chat
    }

    /// Chat completion chunks of one stream `event`: one per candidate,
    /// carrying its text, its function calls and its finish reason. Thought
    /// parts are omitted.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] for an event that is not a
    /// `GenerateContent` answer, a candidate beyond the choices the caller asked
    /// for or repeated in the event, a finish reason that is not text, `null`
    /// included, parts or finish reasons a chat completion cannot represent, what [`Self::call`] refuses, and state past the
    /// stream's bound. Returns [`Untranslated::Memory`] when process memory
    /// cannot hold that state.
    pub(crate) fn event(
        &mut self,
        event: Value,
        kept: &mut Retained,
    ) -> Result<Vec<OpenAiChatStreamChunk>, Untranslated> {
        if garbled_finish(&event) {
            return Err(Untranslated::Event);
        }
        let native: GoogleGenerateContentResponse =
            serde_json::from_value(event).map_err(|_| Untranslated::Event)?;
        let mut answered = Vec::with_capacity(native.candidates.len());
        let mut chunks = Vec::with_capacity(native.candidates.len());
        for (position, candidate) in native.candidates.into_iter().enumerate() {
            let index = choice_index(candidate.index, position);
            if answered.contains(&index) {
                return Err(Untranslated::Event);
            }
            answered.push(index);
            let mut content = String::new();
            let mut calls = Vec::new();
            for part in candidate.content.parts {
                match part {
                    GooglePart::Text { text } => content.push_str(&text),
                    GooglePart::Thought { .. } => {}
                    GooglePart::FunctionCall {
                        function_call,
                        thought_signature,
                    } if index == 0 => {
                        let id = self.chat.id();
                        let call =
                            tool_call(function_call, thought_signature, id, self.calls.len())
                                .ok_or(Untranslated::Event)?;
                        calls.push(self.call(call, kept)?);
                    }
                    _ => return Err(Untranslated::Event),
                }
            }
            let called = index == 0 && !self.calls.is_empty();
            let finish = candidate
                .finish_reason
                .map(|reason| finish(&reason, called).ok_or(Untranslated::Event))
                .transpose()?;
            let delta = OpenAiChatChoiceDelta {
                content: (!content.is_empty()).then_some(content),
                tool_calls: (!calls.is_empty()).then_some(calls),
                ..OpenAiChatChoiceDelta::default()
            };
            chunks.push(
                self.chat
                    .delta(index, delta, finish)
                    .ok_or(Untranslated::Event)?,
            );
        }
        Ok(chunks)
    }

    /// The one delta of a complete `call`, whose identifier is remembered.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when an earlier call has the same
    /// identifier, because a result could then answer either, and what
    /// [`Retained::grow`] returns.
    fn call(
        &mut self,
        call: OpenAiToolCall,
        kept: &mut Retained,
    ) -> Result<OpenAiToolCallDelta, Untranslated> {
        if self.calls.contains(&call.id) {
            return Err(Untranslated::Event);
        }
        let position = self.calls.len();
        let index = u32::try_from(position).map_err(|_| Untranslated::Event)?;
        let room = kept.grow(self.calls.capacity(), position + 1, size_of::<String>())?;
        self.calls.reserve_exact(room - position);
        kept.grow(0, call.id.len(), 1)?;
        self.calls.push(call.id.clone());
        Ok(OpenAiToolCallDelta {
            index,
            id: Some(call.id),
            kind: Some(call.kind),
            function: Some(OpenAiToolFunctionCallDelta {
                name: Some(call.function.name),
                arguments: Some(call.function.arguments),
            }),
            extra_content: call.extra_content,
        })
    }
}
