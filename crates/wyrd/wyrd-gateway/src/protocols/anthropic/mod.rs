//! `OpenAI` Chat Completions translation to and from Anthropic Messages.

mod betas;
mod stream;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicImageSource, AnthropicMessage, AnthropicMessagesRequest,
    AnthropicMessagesResponse, AnthropicMessagesSettings, AnthropicOutputConfig,
    AnthropicOutputFormat, AnthropicStopReason, AnthropicSystem, AnthropicTool,
    AnthropicToolResultContent, AnthropicUsage,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatMessageView, OpenAiChatRequest,
    OpenAiChatRequestView, OpenAiChatResponse, OpenAiChatSettings, OpenAiChatSettingsView,
    OpenAiChatToolChoice, OpenAiContentPart, OpenAiContentPartView, OpenAiFunction,
    OpenAiJsonSchema, OpenAiJsonSchemaView, OpenAiMessageContent, OpenAiMessageContentView,
    OpenAiPromptTokensDetails, OpenAiResponseFormat, OpenAiResponseFormatView, OpenAiTool,
    OpenAiToolCall, OpenAiToolChoiceMode, OpenAiToolFunctionCall, OpenAiUsage,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::GatewayCallOutcome;
use wyrd_spec::gateway::native::{AnthropicError, AnthropicErrorEnvelope};

use super::UnsupportedRequest;
use super::openai::{chat, schema};
use super::usage::{TokenCounts, UsageSubsets, typed};
use crate::request::RequestJson;

pub use betas::AnthropicBetas;
pub(crate) use stream::AnthropicStream;

/// Adapter name used in rejections.
const ADAPTER: &str = "anthropic";

/// Largest sampling temperature Anthropic accepts.
const MAX_TEMPERATURE: f32 = 1.0;

/// Usage subset dimensions Anthropic reports.
pub(crate) const USAGE_SUBSETS: UsageSubsets = &[
    ("cache_read_input_tokens", &["/cache_read_input_tokens"]),
    (
        "cache_write_input_tokens",
        &["/cache_creation_input_tokens"],
    ),
];

/// String formats Anthropic holds an answer to.
const FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

/// The JSON Schema Anthropic enforces on an answer: closed, non-recursive
/// objects.
const SCHEMA: schema::SchemaRules = schema::SchemaRules {
    adapter: ADAPTER,
    unenforced,
    acyclic: true,
};

/// The first keyword of schema object `node` that Anthropic refuses, or accepts
/// without enforcing, as it does `minLength`; `additionalProperties` for an
/// object that is not closed.
///
/// A `pattern` passes whatever it holds: Anthropic enforces it or refuses the
/// request, and never ignores it.
fn unenforced(node: &Map<String, Value>) -> Option<&str> {
    let is_object = node.contains_key("properties")
        || node.get("type").is_some_and(|kind| match kind {
            Value::Array(kinds) => kinds.iter().any(|kind| kind == "object"),
            kind => kind == "object",
        });
    if is_object && node.get("additionalProperties") != Some(&Value::Bool(false)) {
        return Some("additionalProperties");
    }
    let scalar = |value: &Value| !value.is_array() && !value.is_object();
    let combines = |schema: &Value| {
        ["$ref", "anyOf", "allOf"]
            .iter()
            .any(|keyword| schema.get(keyword).is_some())
    };
    node.iter()
        .find(|(keyword, value)| !match keyword.as_str() {
            "type" | "properties" | "required" | "items" | "pattern" | "$ref" | "$defs"
            | "definitions" => true,
            "additionalProperties" => **value == Value::Bool(false),
            "enum" => value.as_array().is_some_and(|all| all.iter().all(scalar)),
            "const" => scalar(value),
            "format" => value.as_str().is_some_and(|name| FORMATS.contains(&name)),
            "minItems" => matches!(value.as_u64(), Some(0 | 1)),
            "anyOf" => node.keys().all(|beside| {
                matches!(beside.as_str(), "anyOf" | "$defs" | "definitions")
                    || schema::describes(beside)
            }),
            "allOf" => value
                .as_array()
                .is_some_and(|all| all.len() < 2 || !all.iter().any(combines)),
            other => schema::describes(other),
        })
        .map(|(keyword, _)| keyword.as_str())
}

/// Checks that a chat completion request has a faithful Anthropic Messages
/// form, on its borrowed projection, without building it.
///
/// `tool_stream` tells whether streamed function tools were verified on the
/// target model. The verified turn is text only, so its other features stay
/// refused while tools stream. [`chat::history`] has already judged whether the
/// messages are valid; this only asks whether Anthropic can say the same.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for streamed tools the model was not verified
/// on or combined with images or structured output, stream obfuscation, `n > 1`, a temperature above 1, a missing
/// output-token maximum (Anthropic requires one), penalties, seeds, log
/// probabilities, audio or file parts, remote non-HTTP images, custom or strict
/// tools, allowed-tools choices, `json_object` output, and any other member
/// without an Anthropic equivalent. Returns what [`chat::view`] returns for a
/// `body` that is not a chat completion, and what [`schema::check`] returns for
/// a schema Anthropic does not enforce as written.
pub(crate) fn check(body: &RequestJson, tool_stream: bool) -> Result<(), UnsupportedRequest> {
    let OpenAiChatRequestView {
        model: _,
        messages,
        response_format,
        stream,
        stream_options,
        tools,
        tool_choice,
        parallel_tool_calls: _,
        settings,
    } = &chat::view(body)?;
    let OpenAiChatSettingsView {
        temperature,
        top_p: _,
        max_tokens,
        max_completion_tokens,
        n,
        stop: _,
        presence_penalty,
        frequency_penalty,
        seed,
        logit_bias,
        user: _,
        reasoning_effort,
        modalities,
        audio,
        prediction,
        prompt_cache_key,
        service_tier,
        safety_identifier,
        store,
        metadata,
        logprobs,
        top_logprobs,
        extra,
    } = settings;
    // Whether tools may stream depends on the model, which is judged here.
    chat::streamable(ADAPTER, *stream, stream_options.as_ref(), false)?;
    if *stream == Some(true) && tools.is_some() {
        streamed_tools(tool_stream, messages, response_format.as_ref())?;
    }
    chat::reject_present(
        ADAPTER,
        &[
            ("n", n.is_some_and(|n| n > 1)),
            ("presence_penalty", presence_penalty.is_some()),
            ("frequency_penalty", frequency_penalty.is_some()),
            ("seed", seed.is_some()),
            ("logit_bias", logit_bias.is_some()),
            ("reasoning_effort", reasoning_effort.is_some()),
            ("modalities", modalities.is_some()),
            ("audio", audio.is_some()),
            ("prediction", prediction.is_some()),
            ("prompt_cache_key", prompt_cache_key.is_some()),
            ("service_tier", service_tier.is_some()),
            ("safety_identifier", safety_identifier.is_some()),
            ("store", *store == Some(true)),
            ("metadata", metadata.is_some()),
            ("logprobs", *logprobs == Some(true)),
            ("top_logprobs", top_logprobs.is_some()),
            (
                "temperature",
                temperature.is_some_and(|t| t > MAX_TEMPERATURE),
            ),
        ],
    )?;
    chat::reject_extra(ADAPTER, extra)?;
    if max_completion_tokens.or(*max_tokens).is_none() {
        return Err(UnsupportedRequest::new(
            "max_completion_tokens",
            "is required by the anthropic adapter",
        ));
    }
    let offset = chat::system_prefix(messages)?;
    for (index, message) in messages.iter().enumerate().skip(offset) {
        conversation_message(message, &format!("messages[{index}]"))?;
    }
    chat::function_tools(ADAPTER, tools.as_deref().unwrap_or_default())?;
    chat::tool_choice(ADAPTER, tool_choice.as_ref())?;
    match response_format {
        None
        | Some(
            OpenAiResponseFormatView::Text
            | OpenAiResponseFormatView::JsonSchema {
                json_schema:
                    OpenAiJsonSchemaView {
                        schema: Some(_),
                        description: None,
                        ..
                    },
            },
        ) => schema::check(body, &SCHEMA),
        Some(_) => Err(UnsupportedRequest::new(
            "response_format",
            "only a json_schema format with a schema and no description is supported by the anthropic adapter",
        )),
    }
}

/// Checks that a request streaming tools targets a model it was `verified` on
/// and asks for nothing outside the verified text turn.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming `tools` for an unverified model, or a
/// response format or content part other than text.
fn streamed_tools(
    verified: bool,
    messages: &[OpenAiChatMessageView<'_>],
    format: Option<&OpenAiResponseFormatView<'_>>,
) -> Result<(), UnsupportedRequest> {
    if !verified {
        return Err(UnsupportedRequest::new(
            "tools",
            "streamed tools are not verified for this model on the anthropic adapter; \
             send the request without `stream`",
        ));
    }
    let refuse = |field: String| {
        Err(UnsupportedRequest::new(
            field,
            "is not verified together with streamed tools on the anthropic adapter",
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

/// Checks that Anthropic can represent one conversational message of a valid
/// history, after the system prefix.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an unsupported member or role, audio or
/// file parts, a detail hint, an image URL that is neither HTTP(S) nor `data:`,
/// or an assistant turn with neither text nor calls.
fn conversation_message(
    message: &OpenAiChatMessageView<'_>,
    field: &str,
) -> Result<(), UnsupportedRequest> {
    chat::plain_message(message, field)?;
    match message.role {
        "user" => match &message.content {
            None | Some(OpenAiMessageContentView::Text(_)) => Ok(()),
            Some(OpenAiMessageContentView::Parts(parts)) => {
                for (index, part) in parts.iter().enumerate() {
                    let field = format!("{field}.content[{index}]");
                    match part {
                        OpenAiContentPartView::Text { .. } => {}
                        OpenAiContentPartView::ImageUrl { image_url } => {
                            if !chat::image(image_url, &field)?
                                && !image_url.url.starts_with("https://")
                                && !image_url.url.starts_with("http://")
                            {
                                return Err(UnsupportedRequest::new(
                                    format!("{field}.image_url.url"),
                                    "must be an HTTP(S) or base64 data URL",
                                ));
                            }
                        }
                        OpenAiContentPartView::InputAudio { .. }
                        | OpenAiContentPartView::File { .. } => {
                            return Err(UnsupportedRequest::new(
                                field,
                                "audio and file parts are not supported by the anthropic adapter",
                            ));
                        }
                    }
                }
                Ok(())
            }
        },
        "assistant" => {
            let text = chat::text_only(message.content.as_ref(), field)?;
            let calls = message.tool_calls.as_deref().unwrap_or_default();
            if !text && calls.is_empty() {
                return Err(UnsupportedRequest::new(
                    format!("{field}.content"),
                    "an assistant message needs content or tool calls",
                ));
            }
            Ok(())
        }
        "tool" => Ok(()),
        _ => Err(UnsupportedRequest::new(
            format!("{field}.role"),
            "must be user, assistant, or tool",
        )),
    }
}

/// Translates a chat completion request [`check`] admitted into Anthropic
/// Messages for `model`.
///
/// Leading system messages become `system`; consecutive same-role turns merge
/// because Anthropic requires alternation; tool results become user-side
/// `tool_result` blocks; `parallel_tool_calls: false` becomes
/// `disable_parallel_tool_use`; a JSON-schema response format becomes
/// `output_config`; `user` becomes `metadata.user_id`. Members [`check`]
/// rejects are not represented.
///
/// [`chat::history`] must have accepted the messages: it alone judges whether
/// they are valid, and [`check`] only whether Anthropic can represent them.
///
/// # Errors
///
/// Returns what [`chat::arguments_value`] and [`tool_result`] return, both of
/// which [`chat::history`] rules out.
pub(crate) fn request(
    chat: OpenAiChatRequest,
    model: &str,
) -> Result<AnthropicMessagesRequest, UnsupportedRequest> {
    let OpenAiChatRequest {
        messages,
        response_format,
        stream,
        tools,
        tool_choice,
        parallel_tool_calls,
        settings,
        ..
    } = chat;
    let OpenAiChatSettings {
        temperature,
        top_p,
        max_tokens,
        max_completion_tokens,
        stop,
        user,
        ..
    } = settings;
    let (system, offset) = chat::system_text(&messages);
    Ok(AnthropicMessagesRequest {
        model: model.to_owned(),
        messages: conversation(&messages[offset..])?,
        system: system.map(AnthropicSystem::Text),
        stream: stream.filter(|stream| *stream),
        tools: tools.map(translate_tools),
        tool_choice: choice(tool_choice, parallel_tool_calls),
        output_config: output(response_format),
        settings: AnthropicMessagesSettings {
            max_tokens: max_completion_tokens.or(max_tokens).unwrap_or_default(),
            temperature,
            top_p,
            top_k: None,
            stop_sequences: chat::stop_sequences(stop),
            metadata: user
                .map(|user| Map::from_iter([("user_id".to_owned(), Value::String(user))])),
            thinking: None,
            extra: Map::new(),
        },
    })
}

/// Translates the conversational messages that follow the system prefix, which
/// [`chat::history`] accepted and [`check`] found representable.
///
/// # Errors
///
/// Returns what [`assistant_blocks`] returns for unreadable call arguments and
/// what [`tool_result`] returns for a result without an identifier or content.
fn conversation(
    messages: &[OpenAiChatMessage],
) -> Result<Vec<AnthropicMessage>, UnsupportedRequest> {
    let mut translated: Vec<AnthropicMessage> = Vec::new();
    for message in messages {
        let (role, blocks) = match message.role.as_str() {
            "user" => ("user", user_blocks(message.content.as_ref())),
            "assistant" => ("assistant", assistant_blocks(message)?),
            _ => ("user", vec![tool_result(message)?]),
        };
        match translated.last_mut() {
            Some(last) if last.role == role => last.content.extend(blocks),
            _ => translated.push(AnthropicMessage {
                role: role.to_owned(),
                content: blocks,
            }),
        }
    }
    Ok(translated)
}

/// Text content block.
fn text(text: String) -> AnthropicContentBlock {
    AnthropicContentBlock::Text {
        text,
        cache_control: None,
        citations: None,
    }
}

/// Translates checked user content: text and HTTP or base64 `data:` images.
fn user_blocks(content: Option<&OpenAiMessageContent>) -> Vec<AnthropicContentBlock> {
    match content {
        None => Vec::new(),
        Some(OpenAiMessageContent::Text(value)) => vec![text(value.clone())],
        Some(OpenAiMessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                OpenAiContentPart::Text { text: value } => Some(text(value.clone())),
                OpenAiContentPart::ImageUrl { image_url } => Some(AnthropicContentBlock::Image {
                    source: match chat::data_url(&image_url.url) {
                        Some((media_type, data)) => AnthropicImageSource::Base64 {
                            media_type: media_type.to_owned(),
                            data: data.to_owned(),
                        },
                        None => AnthropicImageSource::Url {
                            url: image_url.url.clone(),
                        },
                    },
                    cache_control: None,
                }),
                OpenAiContentPart::InputAudio { .. } | OpenAiContentPart::File { .. } => None,
            })
            .collect(),
    }
}

/// Translates a checked assistant turn: its text, then its tool calls.
///
/// # Errors
///
/// Returns what [`chat::arguments_value`] returns.
fn assistant_blocks(
    message: &OpenAiChatMessage,
) -> Result<Vec<AnthropicContentBlock>, UnsupportedRequest> {
    let mut blocks: Vec<_> = chat::text_content(message.content.as_ref())
        .map(text)
        .into_iter()
        .collect();
    for call in message.tool_calls.iter().flatten() {
        blocks.push(AnthropicContentBlock::ToolUse {
            id: call.id.clone(),
            name: call.function.name.clone(),
            input: chat::arguments_value(call)?,
        });
    }
    Ok(blocks)
}

/// Translates a checked tool message into a `tool_result` block.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a message without `tool_call_id` or
/// `content`, which [`chat::history`] rejects first; neither is ever made up.
fn tool_result(message: &OpenAiChatMessage) -> Result<AnthropicContentBlock, UnsupportedRequest> {
    let missing = |member: &str| {
        UnsupportedRequest::new(
            format!("messages.{member}"),
            "is required for a tool message",
        )
    };
    let id = message.tool_call_id.as_ref();
    let content = message.content.as_ref();
    Ok(AnthropicContentBlock::ToolResult {
        tool_use_id: id.ok_or_else(|| missing("tool_call_id"))?.clone(),
        content: AnthropicToolResultContent::Text(
            chat::text_content(Some(content.ok_or_else(|| missing("content"))?))
                .unwrap_or_default(),
        ),
        is_error: None,
        cache_control: None,
    })
}

/// Translates checked non-strict function tools.
fn translate_tools(tools: Vec<OpenAiTool>) -> Vec<AnthropicTool> {
    tools
        .into_iter()
        .filter_map(|tool| match tool {
            OpenAiTool::Function {
                function:
                    OpenAiFunction {
                        name,
                        description,
                        parameters,
                        ..
                    },
            } => Some(AnthropicTool {
                name,
                description,
                input_schema: chat::parameters(parameters),
                cache_control: None,
                kind: None,
                display_width_px: None,
                display_height_px: None,
                display_number: None,
            }),
            OpenAiTool::Custom { .. } => None,
        })
        .collect()
}

/// Translates a checked tool choice and the parallel tool-call switch, which
/// Anthropic does not accept beside `none`, where no call can happen anyway.
///
/// Every translated choice is a JSON object, so adding the switch to it by
/// member name cannot panic.
fn choice(choice: Option<OpenAiChatToolChoice>, parallel: Option<bool>) -> Option<Value> {
    let calls = !matches!(
        choice,
        Some(OpenAiChatToolChoice::Mode(OpenAiToolChoiceMode::None))
    );
    let mut translated = match choice {
        Some(OpenAiChatToolChoice::Mode(mode)) => Some(json!({"type": match mode {
            OpenAiToolChoiceMode::None => "none",
            OpenAiToolChoiceMode::Auto => "auto",
            OpenAiToolChoiceMode::Required => "any",
        }})),
        Some(OpenAiChatToolChoice::Function(named)) => {
            Some(json!({"type": "tool", "name": named.function.name}))
        }
        _ => None,
    };
    if parallel == Some(false) && calls {
        translated.get_or_insert_with(|| json!({"type": "auto"}))["disable_parallel_tool_use"] =
            Value::Bool(true);
    }
    translated
}

/// Translates a checked response format into `output_config`.
fn output(format: Option<OpenAiResponseFormat>) -> Option<AnthropicOutputConfig> {
    match format {
        Some(OpenAiResponseFormat::JsonSchema {
            json_schema:
                OpenAiJsonSchema {
                    schema: Some(schema),
                    ..
                },
        }) => Some(AnthropicOutputConfig {
            format: AnthropicOutputFormat::JsonSchema {
                schema: schema.into(),
            },
        }),
        _ => None,
    }
}

/// Translates an Anthropic answer into a chat completion.
///
/// Text blocks join into the message content and `tool_use` blocks become
/// tool calls. Cache tokens count toward prompt tokens, with cache reads
/// reported as cached tokens.
///
/// Returns `None` for thinking, citation, or other blocks and for a pause or
/// missing stop reason, none of which a chat completion represents.
pub(crate) fn response(
    native: AnthropicMessagesResponse,
    model: &str,
) -> Option<OpenAiChatResponse> {
    let mut content = String::new();
    let mut calls = Vec::new();
    for block in native.content {
        match block {
            AnthropicContentBlock::Text {
                text,
                citations: None,
                ..
            } => content.push_str(&text),
            AnthropicContentBlock::ToolUse { id, name, input } => calls.push(OpenAiToolCall {
                id,
                kind: "function".to_owned(),
                function: OpenAiToolFunctionCall {
                    name,
                    arguments: input.to_string(),
                },
            }),
            _ => return None,
        }
    }
    let finish = finish(&native.stop_reason?)?;
    Some(OpenAiChatResponse {
        id: native.id,
        object: "chat.completion".to_owned(),
        created: chat::now(),
        model: model.to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: (!content.is_empty()).then_some(OpenAiMessageContent::Text(content)),
                tool_calls: (!calls.is_empty()).then_some(calls),
                ..OpenAiChatMessage::default()
            },
            finish_reason: Some(finish.to_owned()),
            logprobs: None,
        }],
        usage: chat_usage(&native.usage),
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Chat completion finish reason of an Anthropic stop reason, or `None` for a
/// pause, which a chat completion cannot represent.
const fn finish(reason: &AnthropicStopReason) -> Option<&'static str> {
    match reason {
        AnthropicStopReason::EndTurn | AnthropicStopReason::StopSequence => Some("stop"),
        AnthropicStopReason::MaxTokens => Some("length"),
        AnthropicStopReason::ToolUse => Some("tool_calls"),
        AnthropicStopReason::Refusal => Some("content_filter"),
        AnthropicStopReason::PauseTurn => None,
    }
}

/// Chat completion usage of Anthropic token counts: cache tokens count toward
/// prompt tokens, with cache reads reported as cached tokens. `None` when a
/// total overflows.
fn chat_usage(usage: &AnthropicUsage) -> Option<OpenAiUsage> {
    let prompt = input_tokens(usage)?;
    Some(OpenAiUsage {
        prompt_tokens: prompt,
        completion_tokens: usage.output_tokens,
        total_tokens: prompt.checked_add(usage.output_tokens)?,
        prompt_tokens_details: Some(OpenAiPromptTokensDetails {
            audio_tokens: 0,
            cached_tokens: usage.cache_read_input_tokens,
        }),
        completion_tokens_details: None,
    })
}

/// Every input token of `usage`, cache writes and reads included, or `None`
/// when the sum overflows.
fn input_tokens(usage: &AnthropicUsage) -> Option<u64> {
    usage
        .input_tokens
        .checked_add(usage.cache_creation_input_tokens)?
        .checked_add(usage.cache_read_input_tokens)
}

/// Token totals of a usage `object`, or `None` when it does not decode or its
/// input overflows.
pub(crate) fn counts(object: &Value) -> Option<TokenCounts> {
    let (usage, json) = typed::<AnthropicUsage>(object)?;
    Some(TokenCounts {
        input: input_tokens(&usage)?,
        output: Some(usage.output_tokens),
        json,
    })
}

/// Success when stream `event` is the `message_stop` terminator.
pub(crate) fn terminal(event: &Value) -> Option<GatewayCallOutcome> {
    (event.get("type")?.as_str()? == "message_stop").then_some(GatewayCallOutcome::Succeeded)
}

/// Whether stream `event` is a `content_block_delta`.
pub(crate) fn has_content(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("content_block_delta")
}

/// Usage of a `message_delta` event, or of the message a `message_start`
/// event carries. No other event, such as a `ping`, reports usage, whatever
/// members it has.
pub(crate) fn event_usage(event: &Value) -> Option<&Value> {
    match event.get("type")?.as_str()? {
        "message_start" => event.pointer("/message/usage"),
        "message_delta" => event.get("usage"),
        _ => None,
    }
}

/// Whether the `member` of the usage `event` carries is a running count that
/// only a later event makes final. `message_start` counts the output before it
/// is generated, so a stream whose `message_delta` never replaces that count
/// has no output total and its usage stays unknown.
pub(crate) fn provisional_usage(event: &Value, member: &str) -> bool {
    member == "output_tokens" && event.get("type").and_then(Value::as_str) == Some("message_start")
}

/// Chat completion usage of a stream's merged usage `object`, or `None` when
/// it does not decode or overflows.
pub(crate) fn stream_usage(object: &Value) -> Option<OpenAiUsage> {
    chat_usage(&AnthropicUsage::deserialize(object).ok()?)
}

/// Terminal `error` event of `error` with `message`: a timeout for a passed
/// deadline, an API error otherwise.
pub(crate) fn error_frame(error: &WyrdError, message: &str) -> Vec<u8> {
    let kind = if matches!(error, WyrdError::GatewayDeadlineExceeded { .. }) {
        "timeout_error"
    } else {
        "api_error"
    };
    let data = json!({"type": "error", "error": {"type": kind, "message": message}});
    format!("event: error\ndata: {data}\n\n").into_bytes()
}

/// The provider's message in an Anthropic error `body`, if it carries one.
pub(crate) fn refusal_message(body: &Value) -> Option<&str> {
    body.pointer("/error/message")?.as_str()
}

/// Renders the Anthropic error envelope
/// `{"type": "error", "error": {type, message, code}}`.
///
/// `error.type` follows `status` the way Anthropic SDKs classify errors;
/// `code` carries the stable Wyrd code of a gateway-originated error.
#[must_use]
pub fn anthropic_error_body(status: u16, message: &str, code: Option<&str>) -> Value {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        504 => "timeout_error",
        503 | 529 => "overloaded_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    let envelope = AnthropicErrorEnvelope {
        kind: "error".to_owned(),
        error: AnthropicError {
            kind: kind.to_owned(),
            message: message.to_owned(),
            code: code.map(str::to_owned),
        },
    };
    serde_json::to_value(envelope).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests;
