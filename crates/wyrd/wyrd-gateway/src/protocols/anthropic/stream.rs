//! Anthropic Messages stream events translated into Chat Completions chunks.
//!
//! This module owns the order an Anthropic answer's events come in: the relay
//! hands it every event and never reads one itself.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde_json::{Map, Value};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicDelta, AnthropicMessageDeltaFields,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoiceDelta, OpenAiChatStreamChunk, OpenAiToolCallDelta, OpenAiToolFunctionCallDelta,
};

use super::finish;
use crate::protocols::openai::{ChatChunks, chat};
use crate::protocols::{Retained, Untranslated};

/// Where a stream stands between its `message_start` and its last chunk.
#[derive(Clone, Copy)]
enum Phase {
    /// Nothing but pings arrived yet.
    Created,
    /// The message started; content blocks may open, grow, and end.
    Answering,
    /// The provider gave this finish reason and may send no more content.
    Stopped(&'static str),
    /// `message_stop` confirmed this finish reason, which
    /// [`AnthropicStream::tail`] still has to relay.
    Ending(&'static str),
    /// The finish reason was relayed.
    Finished,
}

/// One tool call the provider opened.
struct StreamedCall {
    /// The provider's content block carrying the call.
    block: u64,
    /// Provider call identifier, relayed unchanged.
    id: String,
    /// Argument text relayed so far, judged only once the answer stops.
    arguments: String,
    /// Whether the provider ended the call's block.
    closed: bool,
}

impl StreamedCall {
    /// Whether the call ended with arguments the caller can decode and send
    /// back, or with no text at all, which means an empty object.
    fn complete(&self) -> bool {
        self.closed && (self.arguments.is_empty() || chat::replayable(&self.arguments))
    }
}

/// Translation of one Anthropic Messages stream.
///
/// Block indexes only ever rise, so an index at or above `next` is new and
/// one below it that is neither an open text block nor an open call has ended.
/// A call's Chat index is its position in `calls`, so other content never
/// shifts it. The finish reason is withheld until `message_stop`, so a stream
/// cut before it never shows the caller a finished answer. Every buffer kept
/// between events grows only through [`Retained`].
pub(crate) struct AnthropicStream {
    /// Writer of the caller's chunks.
    chat: ChatChunks,
    /// Progress through the message's lifecycle.
    phase: Phase,
    /// Lowest block index the provider may still open.
    next: u64,
    /// Open text blocks.
    texts: Vec<u64>,
    /// Tool calls in the order the provider opened them.
    // ponytail: found by linear scan, newest first; index by block if one
    // turn ever carries thousands of calls.
    calls: Vec<StreamedCall>,
    /// Calls [`Self::tail`] already passed.
    passed: usize,
}

impl AnthropicStream {
    /// Starts translating a stream onto `chat`.
    pub(crate) const fn new(chat: ChatChunks) -> Self {
        Self {
            chat,
            phase: Phase::Created,
            next: 0,
            texts: Vec::new(),
            calls: Vec::new(),
            passed: 0,
        }
    }

    /// Writer of the caller's chunks, for the final usage chunk.
    pub(crate) const fn chat(&self) -> &ChatChunks {
        &self.chat
    }

    /// The chunk of one stream `event`, if it has one: text becomes content, a
    /// `tool_use` block one tool call, and its JSON deltas argument fragments.
    /// `message_start` announces the role and the message id. Pings, empty
    /// text, block ends, and the stop events yield nothing; [`Self::tail`]
    /// yields what `message_stop` releases.
    ///
    /// Blocks may interleave: each delta reaches the block its `index` opened.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] for thinking, citation, error, and
    /// unknown events, which have no representation; for a sequence no
    /// complete answer has, which is any event before `message_start`, a
    /// second `message_start`, a block index at or below an earlier one, a
    /// delta or end for a block that is not open or is of another kind, a
    /// repeated call identifier, content after the stop reason, a stop reason
    /// [`Self::stop`] refuses, or an end without one; and for state past the
    /// stream's bound. Returns [`Untranslated::Memory`] when process memory
    /// cannot hold that state.
    pub(crate) fn event(
        &mut self,
        mut event: Value,
        kept: &mut Retained,
    ) -> Result<Option<OpenAiChatStreamChunk>, Untranslated> {
        let mut member = |name: &str| event.get_mut(name).map(Value::take);
        let kind = member("type").ok_or(Untranslated::Event)?;
        let kind = kind.as_str().ok_or(Untranslated::Event)?;
        let block = member("index")
            .and_then(|index| index.as_u64())
            .ok_or(Untranslated::Event);
        match (self.phase, kind) {
            (_, "ping") => Ok(None),
            (Phase::Created, "message_start") => {
                let id =
                    member("message").and_then(|mut message| Some(message.get_mut("id")?.take()));
                self.start(id, kept)
            }
            (Phase::Answering, "content_block_start") => {
                self.open(block?, decode(member("content_block"))?, kept)
            }
            (Phase::Answering, "content_block_delta") => {
                self.extend(block?, decode(member("delta"))?, kept)
            }
            (Phase::Answering, "content_block_stop") => {
                self.close(block?, kept)?;
                Ok(None)
            }
            (Phase::Answering, "message_delta") => {
                let delta: AnthropicMessageDeltaFields = decode(member("delta"))?;
                let reason = delta.stop_reason.as_ref().and_then(finish);
                self.stop(reason.ok_or(Untranslated::Event)?)?;
                Ok(None)
            }
            (Phase::Stopped(reason), "message_stop") => {
                self.phase = Phase::Ending(reason);
                Ok(None)
            }
            _ => Err(Untranslated::Event),
        }
    }

    /// The next chunk a stream owes its caller after `message_stop`: an empty
    /// argument object for each completed call that streamed no text, then the
    /// finish reason. `None` before `message_stop` and once all are taken.
    ///
    /// Each call builds one chunk, so the caller delivers it before the next
    /// one exists.
    pub(crate) fn tail(&mut self) -> Option<OpenAiChatStreamChunk> {
        let Phase::Ending(reason) = self.phase else {
            return None;
        };
        if matches!(reason, "tool_calls" | "stop") {
            while let Some(call) = self.calls.get(self.passed) {
                let index = self.passed;
                self.passed += 1;
                if call.arguments.is_empty() {
                    return self.fragment(index, "{}".to_owned());
                }
            }
        }
        self.phase = Phase::Finished;
        self.chat.chunk(0, None, Some(reason))
    }

    /// Starts the message, adopting its `id` when it is text.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated`] when `id` exceeds the stream's bound or memory.
    fn start(
        &mut self,
        id: Option<Value>,
        kept: &mut Retained,
    ) -> Result<Option<OpenAiChatStreamChunk>, Untranslated> {
        if let Some(Value::String(id)) = id {
            kept.grow(0, id.capacity(), 1)?;
            self.chat.adopt_id(id);
        }
        self.phase = Phase::Answering;
        Ok(self.chat.chunk(0, None, None))
    }

    /// Opens content `block`.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] for an index already used, a block with
    /// no Chat form, a call with input before its deltas, or a call whose `id`
    /// or name is empty or whose `id` another call has, and what
    /// [`Retained::grow`] returns.
    fn open(
        &mut self,
        block: u64,
        content: AnthropicContentBlock,
        kept: &mut Retained,
    ) -> Result<Option<OpenAiChatStreamChunk>, Untranslated> {
        if block < self.next {
            return Err(Untranslated::Event);
        }
        self.next = block.checked_add(1).ok_or(Untranslated::Event)?;
        match content {
            AnthropicContentBlock::Text {
                text,
                citations: None,
                ..
            } => {
                let open = self.texts.len();
                let room = kept.grow(self.texts.capacity(), open + 1, size_of::<u64>())?;
                self.texts.reserve_exact(room - open);
                self.texts.push(block);
                Ok((!text.is_empty())
                    .then(|| self.chat.chunk(0, Some(text), None))
                    .flatten())
            }
            AnthropicContentBlock::ToolUse { id, name, input }
                if input.as_object().is_some_and(Map::is_empty) =>
            {
                if id.is_empty() || name.is_empty() || self.calls.iter().any(|call| call.id == id) {
                    return Err(Untranslated::Event);
                }
                let index = self.calls.len();
                let room =
                    kept.grow(self.calls.capacity(), index + 1, size_of::<StreamedCall>())?;
                self.calls.reserve_exact(room - index);
                kept.grow(0, id.len(), 1)?;
                self.calls.push(StreamedCall {
                    block,
                    id: id.clone(),
                    arguments: String::new(),
                    closed: false,
                });
                Ok(self.call(index, Some(id), Some(name), String::new()))
            }
            _ => Err(Untranslated::Event),
        }
    }

    /// Relays `delta` of open content `block`. An argument fragment is not
    /// read as JSON; [`Self::stop`] judges the whole.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when `block` is not open for this kind
    /// of delta, and what [`Retained::grow`] returns.
    fn extend(
        &mut self,
        block: u64,
        delta: AnthropicDelta,
        kept: &mut Retained,
    ) -> Result<Option<OpenAiChatStreamChunk>, Untranslated> {
        match delta {
            AnthropicDelta::TextDelta { text } if self.texts.contains(&block) => {
                Ok(self.chat.chunk(0, Some(text), None))
            }
            AnthropicDelta::InputJsonDelta { partial_json } => {
                let (index, call) = self.open_call(block)?;
                let held = call.arguments.len();
                let needed = held.saturating_add(partial_json.len());
                let room = kept.grow(call.arguments.capacity(), needed, 1)?;
                call.arguments.reserve_exact(room - held);
                call.arguments.push_str(&partial_json);
                Ok(self.fragment(index, partial_json))
            }
            _ => Err(Untranslated::Event),
        }
    }

    /// Ends open content `block`, returning the spare room of a call's text.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when `block` is not open.
    fn close(&mut self, block: u64, kept: &mut Retained) -> Result<(), Untranslated> {
        if let Some(open) = self.texts.iter().position(|text| *text == block) {
            self.texts.swap_remove(open);
            return Ok(());
        }
        let (_, call) = self.open_call(block)?;
        call.closed = true;
        let before = call.arguments.capacity();
        call.arguments.shrink_to_fit();
        kept.release(before - call.arguments.capacity());
        Ok(())
    }

    /// Holds finish `reason` until `message_stop`.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when the reason claims a completed
    /// answer its blocks contradict: `tool_calls` without a call, or
    /// `tool_calls` or `stop` with a block left open or a call whose arguments
    /// [`chat::replayable`] refuses. Any other reason, such as `length`, tells
    /// the caller the answer is partial and keeps whatever arrived.
    fn stop(&mut self, reason: &'static str) -> Result<(), Untranslated> {
        let complete = || self.texts.is_empty() && self.calls.iter().all(StreamedCall::complete);
        let holds = match reason {
            "tool_calls" => !self.calls.is_empty() && complete(),
            "stop" => complete(),
            _ => true,
        };
        if !holds {
            return Err(Untranslated::Event);
        }
        self.phase = Phase::Stopped(reason);
        Ok(())
    }

    /// The open call of content `block` and its Chat index.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when `block` has no open call.
    fn open_call(&mut self, block: u64) -> Result<(usize, &mut StreamedCall), Untranslated> {
        self.calls
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, call)| call.block == block && !call.closed)
            .ok_or(Untranslated::Event)
    }

    /// Chunk adding argument `text` to the call at `index`.
    fn fragment(&mut self, index: usize, text: String) -> Option<OpenAiChatStreamChunk> {
        self.call(index, None, None, text)
    }

    /// Chunk carrying one fragment of the call at `index`: its `id` and
    /// function `name` when it opens, and argument `text`. Calls belong to
    /// choice 0, the only one Anthropic answers.
    ///
    /// Returns `None` for an index past what the wire carries.
    fn call(
        &mut self,
        index: usize,
        id: Option<String>,
        name: Option<String>,
        text: String,
    ) -> Option<OpenAiChatStreamChunk> {
        let call = OpenAiToolCallDelta {
            index: u32::try_from(index).ok()?,
            kind: id.is_some().then(|| "function".to_owned()),
            id,
            function: Some(OpenAiToolFunctionCallDelta {
                name,
                arguments: Some(text),
            }),
        };
        let delta = OpenAiChatChoiceDelta {
            tool_calls: Some(vec![call]),
            ..OpenAiChatChoiceDelta::default()
        };
        self.chat.delta(0, delta, None)
    }
}

/// Decodes a present event `member`.
///
/// # Errors
///
/// Returns [`Untranslated::Event`] when it is absent or not a `T`.
fn decode<T: serde::de::DeserializeOwned>(member: Option<Value>) -> Result<T, Untranslated> {
    member
        .and_then(|member| serde_json::from_value(member).ok())
        .ok_or(Untranslated::Event)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wyrd_runtime::resources::ByteLedger;

    use super::AnthropicStream;
    use crate::protocols::openai::ChatChunks;
    use crate::protocols::{Retained, Untranslated};
    use crate::request::RequestJson;

    /// A stream that opened call `block` 0.
    ///
    /// # Panics
    ///
    /// Panics when the stream cannot be opened within `kept`.
    fn opened(kept: &mut Retained) -> AnthropicStream {
        let body = RequestJson::from(json!({}));
        let mut stream = AnthropicStream::new(ChatChunks::for_body(&body, "c".to_owned(), "m"));
        stream
            .event(json!({"type": "message_start"}), kept)
            .expect("starts");
        stream.event(call(0), kept).expect("opens");
        stream
    }

    /// The start of a call in `block`.
    fn call(block: u64) -> Value {
        json!({"type": "content_block_start", "index": block, "content_block": {"type": "tool_use", "id": format!("t{block}"), "name": "w", "input": {}}})
    }

    /// An argument fragment of `block`.
    fn fragment(block: u64, text: &str) -> Value {
        json!({"type": "content_block_delta", "index": block, "delta": {"type": "input_json_delta", "partial_json": text}})
    }

    /// Growing argument text never charges or keeps more than the stream's
    /// bound, although doubling its buffer would: text that fits is accepted up
    /// to the last byte, an event adding nothing still passes at the bound, and
    /// the first byte past it is refused without being charged.
    ///
    /// # Panics
    ///
    /// Panics when a fitting event is refused, or the bound is exceeded.
    #[test]
    fn argument_text_grows_to_the_bound_and_never_past_it() {
        const LIMIT: usize = 4096;
        let ledger = ByteLedger::new(u64::MAX);
        let mut kept = Retained::new(ledger.empty_charge(), LIMIT);
        let mut stream = opened(&mut kept);
        let before = usize::try_from(ledger.used()).expect("fits");

        for _ in before..LIMIT {
            stream
                .event(fragment(0, " "), &mut kept)
                .expect("a fitting fragment is accepted");
            let charged = usize::try_from(ledger.used()).expect("fits");
            assert!(charged <= LIMIT, "{charged} bytes are kept");
            assert!(stream.calls[0].arguments.capacity() + before <= charged);
        }
        stream
            .event(fragment(0, ""), &mut kept)
            .expect("an event adding nothing passes at the bound");
        let full = ledger.used();
        assert_eq!(
            stream.event(fragment(0, " "), &mut kept).err(),
            Some(Untranslated::Event)
        );
        assert_eq!(ledger.used(), full, "a refused fragment is not charged");
        drop(kept);
        assert_eq!(ledger.used(), 0, "nothing stays charged");
    }

    /// A finished call returns the spare room its text grew into, so the next
    /// call can use it, and process memory that cannot hold a fragment refuses
    /// it as a capacity failure.
    ///
    /// # Panics
    ///
    /// Panics when spare room stays charged or a refusal has another cause.
    #[test]
    fn an_ended_call_returns_its_spare_room() {
        let ledger = ByteLedger::new(2048);
        let mut kept = Retained::new(ledger.empty_charge(), usize::MAX);
        let mut stream = opened(&mut kept);
        let before = ledger.used();
        stream
            .event(fragment(0, &"x".repeat(100)), &mut kept)
            .expect("fits");
        stream.event(fragment(0, "x"), &mut kept).expect("fits");
        assert!(ledger.used() > before + 101, "growth leaves spare room");
        stream
            .event(json!({"type": "content_block_stop", "index": 0}), &mut kept)
            .expect("ends");
        assert_eq!(ledger.used(), before + 101);
        stream.event(call(1), &mut kept).expect("opens");
        assert_eq!(
            stream
                .event(fragment(1, &"x".repeat(2048)), &mut kept)
                .err(),
            Some(Untranslated::Memory)
        );
    }
}
