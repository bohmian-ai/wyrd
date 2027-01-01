//! `OpenAI` Chat Completions as a caller submits it, read for translation.
//!
//! Anthropic Messages and Google `GenerateContent` both translate from Chat
//! Completions. This module owns that source form once: decoding it, the rules
//! no translated target can represent, and its messages, tools and schemas.
//! What a target makes of them stays in the target's own protocol module,
//! which names itself through the `adapter` argument of each rejection.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::{self, Formatter};
use std::marker::PhantomData;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::value::MapAccessDeserializer;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};
use skald_spec::wire::borrowed::IgnoredObject;
use skald_spec::wire::openai_chat::{
    OpenAiChatMessage, OpenAiChatMessageView, OpenAiChatRequest, OpenAiChatRequestView,
    OpenAiChatToolChoiceView, OpenAiContentPart, OpenAiContentPartView, OpenAiImageUrlView,
    OpenAiMessageContent, OpenAiMessageContentView, OpenAiResponseFormatView, OpenAiStop,
    OpenAiStreamOptionsView, OpenAiToolCall, OpenAiToolView,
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

/// Rejects the obfuscation padding no translated stream carries.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `stream_options.include_obfuscation`.
pub(crate) fn streamable(
    adapter: &str,
    options: Option<&OpenAiStreamOptionsView<'_>>,
) -> Result<(), UnsupportedRequest> {
    reject_present(
        adapter,
        &[(
            "stream_options.include_obfuscation",
            options.is_some_and(|options| options.include_obfuscation == Some(true)),
        )],
    )
}

/// Checks that a request streaming tools targets a model it was `verified` on
/// and asks for nothing outside the verified text turn.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `tools` for an unverified model, or a
/// response format or content part other than text.
pub(crate) fn streamed_tools(
    adapter: &str,
    verified: bool,
    messages: &[OpenAiChatMessageView<'_>],
    format: Option<&OpenAiResponseFormatView<'_>>,
) -> Result<(), UnsupportedRequest> {
    if !verified {
        return Err(UnsupportedRequest::new(
            "tools",
            format!(
                "streamed tools are not verified for this model on the {adapter} adapter; \
                 send the request without `stream`"
            ),
        ));
    }
    let refuse = |field: String| {
        Err(UnsupportedRequest::new(
            field,
            format!("is not verified together with streamed tools on the {adapter} adapter"),
        ))
    };
    if !matches!(format, None | Some(OpenAiResponseFormatView::Text)) {
        return refuse("response_format".to_owned());
    }
    for (index, message) in messages.iter().enumerate() {
        if let Some(OpenAiMessageContentView::Parts(parts)) = &message.content
            && let Some(part) = parts
                .iter()
                .position(|part| !matches!(part, OpenAiContentPartView::Text { .. }))
        {
            return refuse(format!("messages[{index}].content[{part}]"));
        }
    }
    Ok(())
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

/// The history of a Chat body: what makes its messages valid Chat Completions,
/// whichever provider serves them.
///
/// This is the one owner of that question. It reads each message's own members
/// strictly, valid native-only shapes included, so nothing one message holds can
/// keep another from being judged. Whether a target can represent a valid
/// history is that target's own check.
#[derive(serde::Deserialize)]
struct History<'a> {
    /// The conversation, in order.
    #[serde(borrow)]
    messages: Vec<Object<HistoryMessage<'a>>>,
}

/// The members of one message that decide whether a history is valid.
#[derive(serde::Deserialize)]
struct HistoryMessage<'a> {
    /// Who speaks.
    #[serde(borrow)]
    role: Cow<'a, str>,
    /// What is said; absent and `null` alike are no content.
    content: Option<Content>,
    /// The call a tool message answers; no other role may carry one.
    #[serde(borrow)]
    tool_call_id: Option<Text<'a>>,
    /// The calls an assistant message makes; no other role may carry any.
    #[serde(borrow)]
    tool_calls: Option<Vec<Object<ToolCall<'a>>>>,
    /// An assistant's refusal, said in place of content.
    refusal: Option<Written>,
    /// An assistant's earlier spoken answer, said in place of content.
    audio: Option<Object<SpokenAnswer>>,
    /// The legacy form of one assistant call, made in place of content.
    #[serde(borrow)]
    function_call: Option<Object<CalledFunction<'a>>>,
}

/// The spoken answer of a [`HistoryMessage`], checked for shape only. A caller
/// may send back the whole answer, so its other members are left alone.
#[derive(serde::Deserialize)]
struct SpokenAnswer {
    /// Identifier of the answer.
    #[serde(rename = "id")]
    _id: Written,
}

/// A `T` written as a JSON object. A derived struct also reads an array of its
/// members in order, which no provider does.
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    /// Reads `T` from an object.
    ///
    /// # Errors
    ///
    /// Returns an error for any other JSON and what `T` returns.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(ObjectVisitor(PhantomData))
    }
}

/// Reads an [`Object`] of `T`.
struct ObjectVisitor<T>(PhantomData<T>);

impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
    /// The object read.
    type Value = Object<T>;

    /// Names what was expected in a decode error.
    ///
    /// # Errors
    ///
    /// Returns the formatter's write error.
    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object")
    }

    /// Reads `T` from the object's members.
    ///
    /// # Errors
    ///
    /// Returns what `T` returns.
    fn visit_map<A: MapAccess<'de>>(self, members: A) -> Result<Self::Value, A::Error> {
        T::deserialize(MapAccessDeserializer::new(members)).map(Object)
    }
}

/// A string, borrowed unless it holds escapes.
#[derive(serde::Deserialize)]
#[serde(transparent)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

/// A string that is only checked: whether it holds any text.
struct Written(bool);

impl<'de> Deserialize<'de> for Written {
    /// Reads a string without keeping it.
    ///
    /// # Errors
    ///
    /// Returns an error for any other JSON.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(WrittenVisitor)
    }
}

/// Reads a [`Written`].
struct WrittenVisitor;

impl Visitor<'_> for WrittenVisitor {
    /// The string read.
    type Value = Written;

    /// Names what was expected in a decode error.
    ///
    /// # Errors
    ///
    /// Returns the formatter's write error.
    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string")
    }

    /// Any string is accepted, so this never fails.
    fn visit_str<E>(self, text: &str) -> Result<Self::Value, E> {
        Ok(Written(!text.is_empty()))
    }
}

/// What a message says: a string, or a nonempty list of well-formed parts.
#[derive(Default)]
struct Content {
    /// How many parts a list holds, or zero for a string.
    parts: usize,
    /// Whether the string or any text part holds text.
    text: bool,
    /// Position of the first image, audio, or file part.
    media: Option<usize>,
    /// Position of the first refusal part.
    refusal: Option<usize>,
}

impl<'de> Deserialize<'de> for Content {
    /// Reads a string or a list of parts, keeping neither.
    ///
    /// # Errors
    ///
    /// Returns an error for any other JSON, an empty list, or a malformed part.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ContentVisitor)
    }
}

/// Reads a [`Content`].
struct ContentVisitor;

impl<'de> Visitor<'de> for ContentVisitor {
    /// What the content holds.
    type Value = Content;

    /// Names what was expected in a decode error.
    ///
    /// # Errors
    ///
    /// Returns the formatter's write error.
    fn expecting(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("a string or a nonempty list of content parts")
    }

    /// Any string is content, so this never fails.
    fn visit_str<E>(self, text: &str) -> Result<Self::Value, E> {
        Ok(Content {
            text: !text.is_empty(),
            ..Content::default()
        })
    }

    /// Reads every part, noting where the first of each kind stands.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty list or the first malformed part.
    fn visit_seq<A: SeqAccess<'de>>(self, mut parts: A) -> Result<Self::Value, A::Error> {
        let mut content = Content::default();
        while let Some(Object(part)) = parts.next_element::<Object<ContentPart<'_>>>()? {
            match part {
                ContentPart {
                    text: Some(Written(text)),
                    refusal: None,
                    image_url: None,
                    input_audio: None,
                    file: None,
                    ref kind,
                } if kind == "text" => content.text |= text,
                ContentPart {
                    text: None,
                    refusal: Some(_),
                    image_url: None,
                    input_audio: None,
                    file: None,
                    ref kind,
                } if kind == "refusal" => content.refusal = content.refusal.or(Some(content.parts)),
                part if part.is_media() => content.media = content.media.or(Some(content.parts)),
                _ => return Err(de::Error::custom("a malformed content part")),
            }
            content.parts += 1;
        }
        if content.parts == 0 {
            return Err(de::Error::invalid_length(0, &self));
        }
        Ok(content)
    }
}

/// One content part of any kind Chat Completions defines, with exactly the
/// member its `type` names when it is well formed.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentPart<'a> {
    /// The kind of part.
    #[serde(borrow, rename = "type")]
    kind: Cow<'a, str>,
    /// Text of a `text` part.
    text: Option<Written>,
    /// Text of a `refusal` part, which only an assistant message holds.
    refusal: Option<Written>,
    /// Image of an `image_url` part.
    image_url: Option<Object<PartImage>>,
    /// Audio of an `input_audio` part.
    input_audio: Option<Object<PartAudio>>,
    /// File of a `file` part.
    file: Option<Object<PartFile>>,
}

impl ContentPart<'_> {
    /// Whether this is a well-formed image, audio, or file part.
    fn is_media(&self) -> bool {
        let members = (
            self.image_url.is_some(),
            self.input_audio.is_some(),
            self.file.is_some(),
        );
        self.text.is_none()
            && self.refusal.is_none()
            && match self.kind.as_ref() {
                "image_url" => members == (true, false, false),
                "input_audio" => members == (false, true, false),
                "file" => members == (false, false, true),
                _ => false,
            }
    }
}

/// The image of a [`ContentPart`], checked for shape only.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PartImage {
    /// Where the image is.
    #[serde(rename = "url")]
    _url: Written,
    /// How closely to look at it.
    #[serde(rename = "detail")]
    _detail: Option<Written>,
}

/// The audio of a [`ContentPart`], checked for shape only.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PartAudio {
    /// The encoded audio.
    #[serde(rename = "data")]
    _data: Written,
    /// Its format.
    #[serde(rename = "format")]
    _format: Written,
}

/// The file of a [`ContentPart`], checked for shape only.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PartFile {
    /// Identifier of an uploaded file.
    #[serde(rename = "file_id")]
    _file_id: Option<Written>,
    /// The encoded file.
    #[serde(rename = "file_data")]
    _file_data: Option<Written>,
    /// Its name.
    #[serde(rename = "filename")]
    _filename: Option<Written>,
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
        function: Object<CalledFunction<'a>>,
        /// Position a streamed call had, which a client may send back.
        index: Option<u64>,
        /// Another provider's members, checked for shape only and never read.
        #[serde(borrow, rename = "extra_content")]
        _extra_content: Option<Object<ProviderMembers<'a>>>,
    },
    /// A custom tool called with free text, which only `OpenAI` represents.
    Custom {
        /// Identifier its result repeats.
        #[serde(borrow)]
        id: Cow<'a, str>,
        /// The tool called.
        #[serde(borrow)]
        custom: Object<CalledCustom<'a>>,
    },
}

impl ToolCall<'_> {
    /// Identifier and tool name of this call.
    fn identity(&self) -> (&str, &str) {
        match self {
            Self::Function { id, function, .. } => (id, &function.0.name),
            Self::Custom { id, custom } => (id, &custom.0.name),
        }
    }

    /// Whether a later turn can send this call back: a function's arguments are
    /// [`replayable`], and a custom tool's input is free text.
    fn replays(&self) -> bool {
        match self {
            Self::Function { function, .. } => replayable(&function.0.arguments),
            Self::Custom { .. } => true,
        }
    }

    /// Whether this call may stand at `position` among its message's calls: a
    /// call that names an index names its own place.
    fn stands_at(&self, position: usize) -> bool {
        match self {
            Self::Function {
                index: Some(index), ..
            } => usize::try_from(*index) == Ok(position),
            Self::Function { index: None, .. } | Self::Custom { .. } => true,
        }
    }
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
    /// Only `null`, which `OpenAI`'s Python client adds when it replays a call.
    #[serde(rename = "parsed_arguments")]
    _parsed_arguments: Option<Unparsed>,
}

/// The parsed arguments no replayed call may carry. It has no value, so an
/// `Option` of it reads only `null`; `()` would also read an empty object here,
/// because [`ToolCall`] is decoded from buffered content.
#[derive(serde::Deserialize)]
enum Unparsed {}

/// The members another provider needs back with a [`ToolCall`].
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderMembers<'a> {
    /// Google's members.
    #[serde(borrow, rename = "google")]
    _google: Object<GoogleMembers<'a>>,
}

/// Google's members of a [`ToolCall`].
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GoogleMembers<'a> {
    /// The opaque signature of the call, never read here.
    #[serde(borrow, rename = "thought_signature")]
    _thought_signature: Cow<'a, str>,
}

/// The custom tool of a [`ToolCall`].
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CalledCustom<'a> {
    /// Its name.
    #[serde(borrow)]
    name: Cow<'a, str>,
    /// Its free-text input, required but not read.
    #[serde(rename = "input")]
    _input: Written,
}

impl HistoryMessage<'_> {
    /// Checks this message, at `index` in its conversation, apart from its
    /// place in the history.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming the message's `role` when Chat
    /// Completions has no such role, what [`Self::check_content`] returns, its
    /// `tool_call_id` when its role is not `tool`, its `tool_calls` for
    /// arguments [`replayable`] refuses, an empty list beside no text, or any
    /// list when its role is not `assistant`, and the `index` of a call that
    /// stands elsewhere among the message's calls.
    fn check(&self, index: usize) -> Result<(), UnsupportedRequest> {
        self.check_content(index)?;
        if self.tool_call_id.is_some() && self.role != "tool" {
            return Err(UnsupportedRequest::new(
                format!("messages[{index}].tool_call_id"),
                "belongs to a tool message only",
            ));
        }
        let Some(calls) = &self.tool_calls else {
            return Ok(());
        };
        let moved = calls
            .iter()
            .enumerate()
            .position(|(position, Object(call))| !call.stands_at(position));
        if let Some(call) = moved {
            return Err(UnsupportedRequest::new(
                format!("messages[{index}].tool_calls[{call}].index"),
                "must be the call's position in the message",
            ));
        }
        let reason = if self.role != "assistant" {
            "belong to an assistant message only"
        } else if calls.is_empty() && !self.content.as_ref().is_some_and(|content| content.text) {
            "must hold a tool call when the message has no text"
        } else if calls.iter().all(|Object(call)| call.replays()) {
            return Ok(());
        } else {
            return Err(not_replayable(&format!("messages[{index}]")));
        };
        Err(UnsupportedRequest::new(
            format!("messages[{index}].tool_calls"),
            reason,
        ))
    }

    /// Checks that this message, at `index` in its conversation, holds the
    /// content its role may: media for a user, one refusal and nothing else for
    /// an assistant, and text for every role. Only the legacy `function` role,
    /// and an assistant that calls a tool, refuses, or speaks instead, may have
    /// none; an empty string is content.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedRequest`] naming the message's unknown `role`, its
    /// missing `content`, or the first part its role may not hold or that stands
    /// beside a refusal.
    fn check_content(&self, index: usize) -> Result<(), UnsupportedRequest> {
        let (required, media, refusal) = match self.role.as_ref() {
            "user" => (true, true, false),
            "system" | "developer" | "tool" => (true, false, false),
            "assistant" => {
                let otherwise = self.tool_calls.is_some()
                    || self.function_call.is_some()
                    || self.refusal.is_some()
                    || self.audio.is_some();
                (!otherwise, false, true)
            }
            "function" => (false, false, false),
            _ => {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].role"),
                    "is not a chat completion role",
                ));
            }
        };
        let Some(content) = &self.content else {
            return if required {
                Err(UnsupportedRequest::new(
                    format!("messages[{index}].content"),
                    "is required for this role",
                ))
            } else {
                Ok(())
            };
        };
        let misplaced = [
            content.media.filter(|_| !media),
            content.refusal.filter(|_| !refusal),
            // A refusal stands alone, so the second part is one too many, or the
            // refusal itself when only text precedes it.
            content
                .refusal
                .filter(|_| content.parts > 1)
                .map(|part| part.max(1)),
        ];
        match misplaced.into_iter().flatten().min() {
            Some(part) => Err(UnsupportedRequest::new(
                format!("messages[{index}].content[{part}]"),
                "is not content this role can hold",
            )),
            None => Ok(()),
        }
    }
}

/// Checks that the history of a Chat `body` is valid Chat Completions: every
/// message is well formed, holds only what its role may, and its tool calls and
/// results pair up.
///
/// A valid history can still be one a translated target cannot represent, such
/// as one with custom tool calls or media; that is the target's own check.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first member that is malformed, as
/// [`malformed`] finds it, or what [`HistoryMessage::check`] and [`pairing`]
/// return.
pub(crate) fn history(body: &RequestJson) -> Result<(), UnsupportedRequest> {
    let Ok(History { messages }) = body.view() else {
        return Err(malformed(body.tree()));
    };
    for (index, Object(message)) in messages.iter().enumerate() {
        message.check(index)?;
    }
    pairing(&messages)
}

/// The rejection of a `body` whose [`History`] does not decode, naming the first
/// member that keeps it from decoding.
///
/// Decides nothing itself: a member it cannot single out is still refused, under
/// the closest name above it.
fn malformed(body: &Value) -> UnsupportedRequest {
    let messages = body.get("messages").and_then(Value::as_array);
    let field = messages
        .into_iter()
        .flatten()
        .enumerate()
        .find(|(_, message)| Object::<HistoryMessage<'_>>::deserialize(*message).is_err())
        .map(|(index, message)| {
            let present = |name: &str| message.get(name).filter(|value| !value.is_null());
            let member = if !message.is_object() {
                ""
            } else if !message.get("role").is_some_and(Value::is_string) {
                ".role"
            } else if present("content").is_some_and(|value| Content::deserialize(value).is_err()) {
                ".content"
            } else if present("tool_call_id").is_some_and(|value| !value.is_string()) {
                ".tool_call_id"
            } else if present("refusal").is_some_and(|value| !value.is_string()) {
                ".refusal"
            } else if present("audio")
                .is_some_and(|value| Object::<SpokenAnswer>::deserialize(value).is_err())
            {
                ".audio"
            } else if present("function_call")
                .is_some_and(|value| Object::<CalledFunction<'_>>::deserialize(value).is_err())
            {
                ".function_call"
            } else {
                ".tool_calls"
            };
            format!("messages[{index}]{member}")
        });
    UnsupportedRequest::new(
        field.unwrap_or_else(|| "messages".to_owned()),
        "is not valid in a chat completion history",
    )
}

/// Checks that the tool calls of a conversation and their results pair up, as
/// [`Pairing`] requires. Consecutive assistant messages form one turn.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the message whose call has an empty
/// identifier or name, repeats an identifier, or stays unanswered, or the tool
/// message whose `tool_call_id` matches no waiting call.
fn pairing(messages: &[Object<HistoryMessage<'_>>]) -> Result<(), UnsupportedRequest> {
    let refuse = |error: Unpaired| {
        let member = match error {
            Unpaired::Result(_) => "tool_call_id",
            Unpaired::Call(..) => "tool_calls",
        };
        let (index, reason) = error.place();
        UnsupportedRequest::new(format!("messages[{index}].{member}"), reason)
    };
    let mut pairing = Pairing::default();
    for (index, Object(message)) in messages.iter().enumerate() {
        if message.role == "tool" {
            let id = message.tool_call_id.as_ref().map(|Text(id)| id.as_ref());
            pairing.result(index, id).map_err(refuse)?;
        } else {
            pairing.speak(message.role == "assistant").map_err(refuse)?;
        }
        for Object(call) in message.tool_calls.iter().flatten() {
            let (id, name) = call.identity();
            pairing.call(index, id, name).map_err(refuse)?;
        }
    }
    pairing.finish().map_err(refuse)
}

/// The one rule on how a conversation's tool calls and results pair up,
/// whichever `OpenAI` form writes them.
///
/// Every call has a name and an identifier unique across the conversation, and
/// each assistant turn's calls are answered exactly once, in any order, by the
/// results right after it.
#[derive(Default)]
pub(super) struct Pairing<'a> {
    /// Identifiers of every call so far.
    seen: HashSet<&'a str>,
    /// Identifiers of the calls still unanswered.
    waiting: HashSet<&'a str>,
    /// Position of the latest call.
    caller: usize,
    /// Whether the assistant spoke last, so its turn may go on.
    assistant: bool,
}

/// Why a conversation's calls and results do not pair up, with the position of
/// the message or item at fault.
#[derive(Debug, Clone, Copy)]
pub(super) enum Unpaired {
    /// The call there is unusable or unanswered, for this reason.
    Call(usize, &'static str),
    /// The result there answers no waiting call.
    Result(usize),
}

impl Unpaired {
    /// The position at fault and the reason.
    pub(super) const fn place(self) -> (usize, &'static str) {
        match self {
            Self::Call(index, reason) => (index, reason),
            Self::Result(index) => (
                index,
                "must match one unanswered tool call of the preceding assistant message",
            ),
        }
    }
}

impl<'a> Pairing<'a> {
    /// Reads text of the `assistant`, or of anyone else.
    ///
    /// # Errors
    ///
    /// Returns [`Unpaired::Call`] when it starts a new turn while a call waits.
    pub(super) fn speak(&mut self, assistant: bool) -> Result<(), Unpaired> {
        let same_turn = assistant && self.assistant;
        self.assistant = assistant;
        if same_turn { Ok(()) } else { self.finish() }
    }

    /// Reads an assistant's call of function `name` at `index`.
    ///
    /// # Errors
    ///
    /// Returns [`Unpaired::Call`] for an empty `id` or `name` or a repeated
    /// `id`.
    pub(super) fn call(&mut self, index: usize, id: &'a str, name: &str) -> Result<(), Unpaired> {
        if id.is_empty() || name.is_empty() {
            return Err(Unpaired::Call(
                index,
                "every tool call needs an identifier and a name",
            ));
        }
        if !self.seen.insert(id) {
            return Err(Unpaired::Call(
                index,
                "repeats a tool call id used earlier in the conversation",
            ));
        }
        self.waiting.insert(id);
        self.caller = index;
        Ok(())
    }

    /// Reads the result at `index` of the call `id`.
    ///
    /// # Errors
    ///
    /// Returns [`Unpaired::Result`] when `id` is missing or no such call waits.
    pub(super) fn result(&mut self, index: usize, id: Option<&str>) -> Result<(), Unpaired> {
        self.assistant = false;
        if id.is_some_and(|id| self.waiting.remove(id)) {
            Ok(())
        } else {
            Err(Unpaired::Result(index))
        }
    }

    /// Ends the turn, or the conversation.
    ///
    /// # Errors
    ///
    /// Returns [`Unpaired::Call`] naming the latest call when one still waits.
    pub(super) fn finish(&self) -> Result<(), Unpaired> {
        if self.waiting.is_empty() {
            Ok(())
        } else {
            Err(Unpaired::Call(
                self.caller,
                "every tool call must be answered by the tool messages right after it",
            ))
        }
    }
}

/// Decoded arguments of `call`, for the target being built.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for arguments that are not a JSON object,
/// which [`history`] rejects first.
pub(crate) fn arguments_value(call: &OpenAiToolCall) -> Result<Value, UnsupportedRequest> {
    object(&call.function.arguments).ok_or_else(|| not_replayable("messages"))
}

/// Call arguments `text` decoded, or `None` when they are not a JSON object.
pub(crate) fn object(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok().map(Value::Object)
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
