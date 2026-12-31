//! `OpenAI` Chat Completions as a caller submits it, read for translation.
//!
//! Anthropic Messages and Google `GenerateContent` both translate from Chat
//! Completions. This module owns that source form once: decoding it, the rules
//! no translated target can represent, and its messages, tools and schemas.
//! What a target makes of them stays in the target's own protocol module,
//! which names itself through the `adapter` argument of each rejection.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::value::RawValue;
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

/// Checks a tool call: a function whose arguments are a JSON object, checked
/// as raw JSON without building it.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a non-function call or arguments that
/// are not a JSON object.
pub(crate) fn arguments(
    call: &OpenAiToolCallView<'_>,
    field: &str,
) -> Result<(), UnsupportedRequest> {
    match serde_json::from_str::<&RawValue>(call.function.arguments) {
        Ok(raw) if call.kind == "function" && raw.get().starts_with('{') => Ok(()),
        _ => Err(UnsupportedRequest::new(
            format!("{field}.tool_calls"),
            "tool calls must be functions whose arguments are a JSON object",
        )),
    }
}

/// Decoded arguments of a checked tool call; [`arguments`] admitted only a
/// JSON object, so the empty-object fallback is never taken.
pub(crate) fn arguments_value(call: &OpenAiToolCall) -> Value {
    serde_json::from_str(&call.function.arguments).unwrap_or_else(|_| json!({}))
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
