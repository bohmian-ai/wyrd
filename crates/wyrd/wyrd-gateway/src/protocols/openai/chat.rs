//! `OpenAI` Chat Completions as a caller submits it, read for translation.
//!
//! Anthropic Messages and Google `GenerateContent` both translate from Chat
//! Completions. This module owns that source form once: decoding it, the rules
//! no translated target can represent, and its messages, tools and schemas.
//! What a target makes of them stays in the target's own protocol module,
//! which names itself through the `adapter` argument of each rejection.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::{self, Formatter};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use skald_spec::wire::borrowed::IgnoredObject;
use skald_spec::wire::openai_chat::{
    OpenAiChatMessage, OpenAiChatMessageView, OpenAiChatRequest, OpenAiChatRequestView,
    OpenAiChatToolChoiceView, OpenAiContentPart, OpenAiContentPartView, OpenAiImageUrlView,
    OpenAiMessageContent, OpenAiMessageContentView, OpenAiStop, OpenAiStreamOptionsView,
    OpenAiToolCall, OpenAiToolCallView, OpenAiToolView,
};

use crate::protocols::UnsupportedRequest;
use crate::request::RequestJson;

/// Decodes an `OpenAI` Chat Completions body through its borrowed
/// projection, for checks that copy no request text.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the decode failure.
pub(crate) fn view(body: &RequestJson) -> Result<OpenAiChatRequestView<'_>, UnsupportedRequest> {
    body.view().map_err(not_chat)
}

/// Decodes a checked `OpenAI` Chat Completions body into its typed Skald
/// form, for the target being built.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the decode failure.
pub(crate) fn request(body: &RequestJson) -> Result<OpenAiChatRequest, UnsupportedRequest> {
    body.view().map_err(not_chat)
}

/// The rejection of a body that is not a chat completion request.
fn not_chat(error: serde_json::Error) -> UnsupportedRequest {
    UnsupportedRequest::new(
        "body",
        format!("is not a valid chat completion request: {error}"),
    )
}

/// Rejects what a translated stream cannot represent faithfully: obfuscation
/// padding and streamed tool calls.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `stream_options.include_obfuscation`
/// or `tools`.
pub(crate) fn streamable(
    adapter: &str,
    stream: Option<bool>,
    options: Option<&OpenAiStreamOptionsView<'_>>,
    tools: bool,
) -> Result<(), UnsupportedRequest> {
    let streaming = stream == Some(true);
    reject_present(
        adapter,
        &[
            (
                "stream_options.include_obfuscation",
                options.is_some_and(|options| options.include_obfuscation == Some(true)),
            ),
            ("tools", streaming && tools),
        ],
    )
}

/// Rejects every present member of `checks`, named by field.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for the first present field.
pub(crate) fn reject_present(
    adapter: &str,
    checks: &[(&str, bool)],
) -> Result<(), UnsupportedRequest> {
    match checks.iter().find(|(_, present)| *present) {
        Some((field, _)) => Err(UnsupportedRequest::new(
            *field,
            format!("is not supported by the {adapter} adapter"),
        )),
        None => Ok(()),
    }
}

/// Rejects the first unknown pass-through member.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first key of `extra`.
pub(crate) fn reject_extra(
    adapter: &str,
    extra: &IgnoredObject<'_>,
) -> Result<(), UnsupportedRequest> {
    match &extra.first_key {
        Some(key) => reject_present(adapter, &[(key, true)]),
        None => Ok(()),
    }
}

/// Whether `role` is that of a system or developer message.
fn is_system(role: &str) -> bool {
    matches!(role, "system" | "developer")
}

/// Checks the leading system and developer messages and returns the index of
/// the first conversational message, at most the number of messages.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a later system message, whose position
/// no target can represent, or non-text system content.
pub(crate) fn system_prefix(
    messages: &[OpenAiChatMessageView<'_>],
) -> Result<usize, UnsupportedRequest> {
    let offset = messages.iter().take_while(|m| is_system(m.role)).count();
    if let Some(index) = messages.iter().skip(offset).position(|m| is_system(m.role)) {
        return Err(UnsupportedRequest::new(
            format!("messages[{}].role", index + offset),
            "system messages must precede the conversation for this adapter",
        ));
    }
    for (index, message) in messages[..offset].iter().enumerate() {
        let field = format!("messages[{index}]");
        plain_message(message, &field)?;
        text_only(message.content.as_ref(), &field)?;
    }
    Ok(offset)
}

/// Joined text of the leading system and developer messages of checked
/// `messages`, or `None`, and the index of the first conversational message,
/// which counts leading messages and so never exceeds their number.
pub(crate) fn system_text(messages: &[OpenAiChatMessage]) -> (Option<String>, usize) {
    let offset = messages.iter().take_while(|m| is_system(&m.role)).count();
    let texts: Vec<String> = messages[..offset]
        .iter()
        .map(|message| text_content(message.content.as_ref()).unwrap_or_default())
        .collect();
    ((!texts.is_empty()).then(|| texts.join("\n\n")), offset)
}

/// Rejects message members no translated target represents.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for `name`, `refusal`, `audio`,
/// annotations, `tool_calls` outside assistant messages, or `tool_call_id`
/// outside tool messages.
pub(crate) fn plain_message(
    message: &OpenAiChatMessageView<'_>,
    field: &str,
) -> Result<(), UnsupportedRequest> {
    let checks = [
        ("name", message.name.is_some()),
        ("refusal", message.refusal.is_some()),
        ("audio", message.audio.is_some()),
        ("annotations", !message.annotations.is_empty()),
        (
            "tool_calls",
            message.role != "assistant" && message.tool_calls.is_some(),
        ),
        (
            "tool_call_id",
            message.role != "tool" && message.tool_call_id.is_some(),
        ),
    ];
    match checks.iter().find(|(_, present)| *present) {
        Some((member, _)) => Err(UnsupportedRequest::new(
            format!("{field}.{member}"),
            "is not supported for this message on a translated adapter",
        )),
        None => Ok(()),
    }
}

/// Checks that content is text only and returns whether its text is
/// non-empty, as [`text_content`] then yields it.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] when a content part is not text.
pub(crate) fn text_only(
    content: Option<&OpenAiMessageContentView<'_>>,
    field: &str,
) -> Result<bool, UnsupportedRequest> {
    match content {
        None => Ok(false),
        Some(OpenAiMessageContentView::Text(text)) => Ok(!text.is_empty()),
        Some(OpenAiMessageContentView::Parts(parts)) => {
            let mut text = false;
            for (index, part) in parts.iter().enumerate() {
                match part {
                    OpenAiContentPartView::Text { text: part } => text |= !part.is_empty(),
                    _ => {
                        return Err(UnsupportedRequest::new(
                            format!("{field}.content[{index}]"),
                            "only text content is supported for this message",
                        ));
                    }
                }
            }
            Ok(text)
        }
    }
}

/// Text of checked text-only content, or `None` when absent or empty.
pub(crate) fn text_content(content: Option<&OpenAiMessageContent>) -> Option<String> {
    let text = match content {
        None => String::new(),
        Some(OpenAiMessageContent::Text(text)) => text.clone(),
        Some(OpenAiMessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                OpenAiContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect(),
    };
    (!text.is_empty()).then_some(text)
}

/// Checks an image's detail hint and returns whether its URL is a base64
/// `data:` URL, which [`data_url`] splits.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a non-`auto` detail hint.
pub(crate) fn image(
    image: &OpenAiImageUrlView<'_>,
    field: &str,
) -> Result<bool, UnsupportedRequest> {
    if image.detail.is_some_and(|detail| detail != "auto") {
        return Err(UnsupportedRequest::new(
            format!("{field}.image_url.detail"),
            "image detail is not supported by a translated adapter",
        ));
    }
    Ok(data_url(image.url).is_some())
}

/// Splits a base64 `data:` image URL into media type and payload.
pub(crate) fn data_url(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("data:")?.split_once(";base64,")
}

/// The tool history of a Chat body, read apart from its other members so that
/// one no translated target knows never hides a malformed call.
#[derive(serde::Deserialize)]
struct ToolHistory<'a> {
    /// The conversation, in order.
    #[serde(borrow)]
    messages: Vec<ToolMessage<'a>>,
}

/// The members of one message that take part in the tool history.
#[derive(serde::Deserialize)]
struct ToolMessage<'a> {
    /// Who speaks.
    #[serde(borrow)]
    role: Cow<'a, str>,
    /// The call a tool message answers; no other role may carry one.
    #[serde(borrow, default)]
    tool_call_id: Option<Loose<Cow<'a, str>>>,
    /// The calls an assistant message makes; no other role may carry any.
    #[serde(borrow, default)]
    tool_calls: Option<Loose<Vec<ToolCall<'a>>>>,
}

/// A member of the expected shape, or any other JSON, so that its reader can
/// name the message a malformed one belongs to.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Loose<T> {
    /// The expected shape.
    Read(T),
    /// Any other JSON value.
    Malformed(IgnoredAny),
}

/// A tool call of either kind Chat Completions defines.
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ToolCall<'a> {
    /// A function called with JSON arguments.
    Function {
        /// Identifier its result repeats.
        #[serde(borrow)]
        id: Cow<'a, str>,
        /// The function called.
        #[serde(borrow)]
        function: CalledFunction<'a>,
    },
    /// A custom tool called with free text, which only `OpenAI` represents.
    Custom {
        /// Identifier its result repeats.
        #[serde(borrow)]
        id: Cow<'a, str>,
        /// The tool called.
        #[serde(borrow)]
        custom: CalledCustom<'a>,
    },
}

/// The function of a [`ToolCall`].
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CalledFunction<'a> {
    /// Its name.
    #[serde(borrow)]
    name: Cow<'a, str>,
    /// Its arguments as JSON text.
    #[serde(borrow)]
    arguments: Cow<'a, str>,
}

/// The custom tool of a [`ToolCall`].
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CalledCustom<'a> {
    /// Its name.
    #[serde(borrow)]
    name: Cow<'a, str>,
    /// Its free-text input, required but not read.
    #[serde(borrow, rename = "input")]
    _input: Cow<'a, str>,
}

/// One message as [`pairing`] reads it, with its calls `C` borrowed one by one.
struct Turn<'a, C> {
    /// Who speaks.
    role: &'a str,
    /// Identifier of the call a tool message answers.
    answers: Option<&'a str>,
    /// Identifier and tool name of each call the message makes.
    calls: C,
}

impl ToolMessage<'_> {
    /// Checks this message, at `index` in its conversation, apart from its
    /// place in the history.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming the message's `tool_call_id` when
    /// that is not a string or its role is not `tool`, and its `tool_calls` for
    /// a call that is malformed or has arguments [`replayable`] refuses, and for
    /// any list, even an empty one, when its role is not `assistant`.
    fn check(&self, index: usize) -> Result<(), UnsupportedRequest> {
        match &self.tool_call_id {
            None => {}
            Some(Loose::Read(_)) if self.role == "tool" => {}
            Some(_) => {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_call_id"),
                    "must be the string identifier a tool message answers",
                ));
            }
        }
        match &self.tool_calls {
            None => Ok(()),
            Some(Loose::Read(calls)) if self.role == "assistant" => {
                let replays = calls.iter().all(|call| match call {
                    ToolCall::Function { function, .. } => replayable(&function.arguments),
                    ToolCall::Custom { .. } => true,
                });
                if replays {
                    Ok(())
                } else {
                    Err(not_replayable(&format!("messages[{index}]")))
                }
            }
            Some(_) => Err(UnsupportedRequest::new(
                format!("messages[{index}].tool_calls"),
                "must be complete tool calls of an assistant message",
            )),
        }
    }

    /// This message as [`pairing`] reads it, once [`Self::check`] accepted it: a
    /// malformed member counts as absent.
    fn turn(&self) -> Turn<'_, impl Iterator<Item = (&str, &str)>> {
        let calls = match &self.tool_calls {
            Some(Loose::Read(calls)) => calls.as_slice(),
            _ => &[],
        };
        Turn {
            role: &self.role,
            answers: match &self.tool_call_id {
                Some(Loose::Read(id)) => Some(id),
                _ => None,
            },
            calls: calls.iter().map(|call| match call {
                ToolCall::Function { id, function } => (id.as_ref(), function.name.as_ref()),
                ToolCall::Custom { id, custom } => (id.as_ref(), custom.name.as_ref()),
            }),
        }
    }
}

/// Checks the whole tool history of a Chat `body`: every call is well formed,
/// has replayable arguments, and pairs with its result, and only the role each
/// tool member belongs to carries it.
///
/// Reads only the tool members, so a request with a member no translated target
/// knows, or with well-formed custom tool calls, still passes on to a provider
/// that does know it.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `messages` when they cannot be read as
/// messages at all, a message's `tool_calls` when they are an empty list and it
/// has no text either, and otherwise what [`ToolMessage::check`] and [`pairing`]
/// return.
pub(crate) fn tool_history(body: &RequestJson) -> Result<(), UnsupportedRequest> {
    let history: ToolHistory<'_> = body.view().map_err(|_| {
        UnsupportedRequest::new(
            "messages",
            "must be a list of messages that each have a role",
        )
    })?;
    // Content is read, once, only for the rare message with an empty call list.
    let mut chat = None;
    for (index, message) in history.messages.iter().enumerate() {
        message.check(index)?;
        if matches!(&message.tool_calls, Some(Loose::Read(calls)) if calls.is_empty())
            && let Some(chat) = chat.get_or_insert_with(|| view(body).ok())
            && let Some(message) = chat.messages.get(index)
            && let Ok(false) = text_only(message.content.as_ref(), "")
        {
            return Err(UnsupportedRequest::new(
                format!("messages[{index}].tool_calls"),
                "must hold a tool call when the message has no text",
            ));
        }
    }
    pairing(history.messages.iter().map(ToolMessage::turn))
}

/// Checks that the tool calls of decoded `messages` and their results pair up.
///
/// # Errors
///
/// Returns what [`pairing`] returns.
pub(crate) fn history(messages: &[OpenAiChatMessageView<'_>]) -> Result<(), UnsupportedRequest> {
    pairing(messages.iter().map(|message| {
        Turn {
            role: message.role,
            answers: message.tool_call_id,
            calls: message
                .tool_calls
                .iter()
                .flatten()
                .map(|call| (call.id, call.function.name)),
        }
    }))
}

/// Checks that the tool calls of a conversation and their results pair up.
///
/// Every call has a name and an identifier unique across the conversation, and
/// each turn's calls are answered exactly once, in any order, by the tool
/// messages right after it. Consecutive assistant messages form one turn.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the message whose call has an empty
/// identifier or name, repeats an identifier, or stays unanswered, or the tool message whose `tool_call_id`
/// matches no waiting call.
fn pairing<'a, C: Iterator<Item = (&'a str, &'a str)>>(
    turns: impl Iterator<Item = Turn<'a, C>>,
) -> Result<(), UnsupportedRequest> {
    let unanswered = |index: usize| {
        UnsupportedRequest::new(
            format!("messages[{index}].tool_calls"),
            "every tool call must be answered by the tool messages right after it",
        )
    };
    let mut seen = HashSet::new();
    let mut waiting = HashSet::new();
    let mut caller = 0;
    let mut previous = "";
    for (index, message) in turns.enumerate() {
        let same_turn = message.role == "assistant" && previous == "assistant";
        if message.role == "tool" {
            if !message.answers.is_some_and(|id| waiting.remove(id)) {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_call_id"),
                    "must match one unanswered tool call of the preceding assistant message",
                ));
            }
        } else if !waiting.is_empty() && !same_turn {
            return Err(unanswered(caller));
        }
        for (call, name) in message.calls {
            if call.is_empty() || name.is_empty() {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_calls"),
                    "every tool call needs an identifier and a name",
                ));
            }
            if !seen.insert(call) {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_calls"),
                    "repeats a tool call id used earlier in the conversation",
                ));
            }
            waiting.insert(call);
            caller = index;
        }
        previous = message.role;
    }
    if waiting.is_empty() {
        Ok(())
    } else {
        Err(unanswered(caller))
    }
}

/// Checks a tool call: a function whose arguments [`replayable`] accepts,
/// checked without building them.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a non-function call or arguments that
/// cannot be replayed.
pub(crate) fn arguments(
    call: &OpenAiToolCallView<'_>,
    field: &str,
) -> Result<(), UnsupportedRequest> {
    if call.kind == "function" && replayable(call.function.arguments) {
        Ok(())
    } else {
        Err(not_replayable(field))
    }
}

/// Decoded arguments of `call`, for the target being built.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for arguments that are not a JSON object,
/// which [`arguments`] rejects first.
pub(crate) fn arguments_value(call: &OpenAiToolCall) -> Result<Value, UnsupportedRequest> {
    serde_json::from_str::<Map<String, Value>>(&call.function.arguments)
        .map(Value::Object)
        .map_err(|_| not_replayable("messages"))
}

/// The rejection of a tool call below `field` that cannot be replayed.
fn not_replayable(field: &str) -> UnsupportedRequest {
    UnsupportedRequest::new(
        format!("{field}.tool_calls"),
        "tool calls must be functions whose arguments are a JSON object of representable values",
    )
}

/// Whether tool-call arguments `text` are a JSON object that decodes, and
/// reaches a provider again, with the values it was written with.
///
/// This one rule judges both a replayed call and a call a stream completes, so
/// a finished call can always be sent back. Beyond syntax it refuses nesting
/// and numbers a decode cannot hold, such as `1e400`, and whole numbers past 64
/// bits, which a decode would round. Other numbers keep their nearest double
/// and a repeated member its last value, as JSON readers treat both.
pub(crate) fn replayable(text: &str) -> bool {
    text.trim_start().starts_with('{')
        && serde_json::from_str::<Decodable>(text).is_ok()
        && whole_numbers_fit(text)
}

/// Whether every number `text`, valid JSON, writes without a fraction or an
/// exponent fits 64 bits.
fn whole_numbers_fit(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| matches!(c, '"' | '-' | '0'..='9')) {
        let (_, token) = rest.split_at(start);
        if let Some(string) = token.strip_prefix('"') {
            let mut escaped = false;
            let end = string.find(|c| {
                let closes = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                closes
            });
            rest = end.and_then(|end| string.get(end + 1..)).unwrap_or("");
            continue;
        }
        let end = token
            .find(|c: char| !matches!(c, '-' | '+' | '.' | 'e' | 'E' | '0'..='9'))
            .unwrap_or(token.len());
        let (number, after) = token.split_at(end);
        if !number.contains(['.', 'e', 'E'])
            && number.parse::<i64>().is_err()
            && number.parse::<u64>().is_err()
        {
            return false;
        }
        rest = after;
    }
    true
}

/// JSON that decodes as a [`Value`], read under the same rules but not kept.
struct Decodable;

impl<'de> Deserialize<'de> for Decodable {
    /// Reads one value of any kind.
    ///
    /// # Errors
    ///
    /// Returns the error a [`Value`] decode of the same input returns.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}

impl<'de> Visitor<'de> for Decodable {
    /// Proof that the value read; nothing of it is kept.
    type Value = Self;

    /// Names what was expected in a decode error.
    ///
    /// # Errors
    ///
    /// Returns the formatter's write error.
    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    /// Any boolean decodes, so this never fails.
    fn visit_bool<E>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }

    /// A negative whole number that fits decodes, so this never fails.
    fn visit_i64<E>(self, _: i64) -> Result<Self, E> {
        Ok(self)
    }

    /// A whole number that fits decodes, so this never fails.
    fn visit_u64<E>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }

    /// A finite number decodes, so this never fails; the deserializer already
    /// refused one past the range of a double.
    fn visit_f64<E>(self, _: f64) -> Result<Self, E> {
        Ok(self)
    }

    /// Any string decodes, member names included, so this never fails.
    fn visit_str<E>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }

    /// A null decodes, so this never fails.
    fn visit_unit<E>(self) -> Result<Self, E> {
        Ok(self)
    }

    /// Reads every element in turn, each by these same rules, keeping none.
    ///
    /// # Errors
    ///
    /// Returns the error of the first element that does not decode or nests
    /// past the deserializer's limit.
    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self, A::Error> {
        while items.next_element::<Self>()?.is_some() {}
        Ok(self)
    }

    /// Reads every member's name and value in turn, each by these same rules,
    /// keeping none. A repeated name is accepted, as a [`Value`] decode does.
    ///
    /// # Errors
    ///
    /// Returns the error of the first member that does not decode or nests past
    /// the deserializer's limit.
    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Self, A::Error> {
        while members.next_entry::<Self, Self>()?.is_some() {}
        Ok(self)
    }
}

/// Checks that every tool is a non-strict function.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first other tool.
pub(crate) fn function_tools(
    adapter: &str,
    tools: &[OpenAiToolView<'_>],
) -> Result<(), UnsupportedRequest> {
    match tools.iter().position(|tool| {
        !matches!(tool, OpenAiToolView::Function { function } if function.strict != Some(true))
    }) {
        Some(index) => Err(UnsupportedRequest::new(
            format!("tools[{index}]"),
            format!("only non-strict function tools are supported by the {adapter} adapter"),
        )),
        None => Ok(()),
    }
}

/// Checks that a tool choice is a mode or a named function.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for allowed-tools and custom-tool choices.
pub(crate) fn tool_choice(
    adapter: &str,
    choice: Option<&OpenAiChatToolChoiceView<'_>>,
) -> Result<(), UnsupportedRequest> {
    match choice {
        Some(OpenAiChatToolChoiceView::Allowed(_) | OpenAiChatToolChoiceView::Custom(_)) => {
            Err(UnsupportedRequest::new(
                "tool_choice",
                format!(
                    "allowed-tools and custom-tool choices are not supported by the {adapter} adapter"
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// Stop sequences of an `OpenAI` `stop` member.
pub(crate) fn stop_sequences(stop: Option<OpenAiStop>) -> Option<Vec<String>> {
    stop.map(|stop| match stop {
        OpenAiStop::One(one) => vec![one],
        OpenAiStop::Many(many) => many,
    })
}

/// JSON Schema of a function's parameters; absent parameters accept an empty
/// object.
pub(crate) fn parameters(parameters: Option<Map<String, Value>>) -> Value {
    parameters.map_or_else(
        || json!({"type": "object", "properties": {}}),
        Value::Object,
    )
}

/// Current Unix time in seconds for translated completions.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
