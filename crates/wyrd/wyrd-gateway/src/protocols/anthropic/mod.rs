//! `OpenAI` Chat Completions translation to and from Anthropic Messages.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicDelta, AnthropicImageSource, AnthropicMessage,
    AnthropicMessageDeltaFields, AnthropicMessagesRequest, AnthropicMessagesResponse,
    AnthropicMessagesSettings, AnthropicOutputConfig, AnthropicOutputFormat, AnthropicStopReason,
    AnthropicSystem, AnthropicTool, AnthropicToolResultContent, AnthropicUsage,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatMessageView, OpenAiChatRequest,
    OpenAiChatRequestView, OpenAiChatResponse, OpenAiChatSettings, OpenAiChatSettingsView,
    OpenAiChatStreamChunk, OpenAiChatToolChoice, OpenAiContentPart, OpenAiContentPartView,
    OpenAiFunction, OpenAiJsonSchema, OpenAiJsonSchemaView, OpenAiMessageContent,
    OpenAiMessageContentView, OpenAiPromptTokensDetails, OpenAiResponseFormat,
    OpenAiResponseFormatView, OpenAiTool, OpenAiToolCall, OpenAiToolChoiceMode,
    OpenAiToolFunctionCall, OpenAiUsage,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::gateway::GatewayCallOutcome;
use wyrd_spec::gateway::native::{AnthropicError, AnthropicErrorEnvelope};

use super::UnsupportedRequest;
use super::openai::{ChatChunks, chat};
use super::usage::{TokenCounts, UsageSubsets, typed};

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

/// Checks that a chat completion request has a faithful Anthropic Messages
/// form, on its borrowed projection, without building it.
///
/// `tool_stream` tells whether streamed function tools were verified on the
/// target model. The verified turn is text only, so its other features stay
/// refused while tools stream.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for streamed tools the model was not verified
/// on or combined with images or structured output, stream obfuscation, a tool
/// history [`history`] rejects, `n > 1`, a temperature above 1, a missing
/// output-token maximum (Anthropic requires one), penalties, seeds, log
/// probabilities, audio or file parts, remote non-HTTP images, custom or strict
/// tools, allowed-tools choices, `json_object` output, and any other member
/// without an Anthropic equivalent.
pub(crate) fn check(
    chat: &OpenAiChatRequestView<'_>,
    tool_stream: bool,
) -> Result<(), UnsupportedRequest> {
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
    } = chat;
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
    history(messages, offset)?;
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
        ) => Ok(()),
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

/// Checks that the tool calls of the conversation, which starts at `offset`,
/// and their results pair up as Anthropic requires.
///
/// Every call identifier is unique across the conversation, and each turn's
/// calls are answered exactly once, in any order, by the tool messages right
/// after it. Consecutive assistant messages form one turn.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the assistant message whose call
/// repeats an identifier or stays unanswered, or the tool message whose
/// `tool_call_id` matches no waiting call.
fn history(
    messages: &[OpenAiChatMessageView<'_>],
    offset: usize,
) -> Result<(), UnsupportedRequest> {
    let unanswered = |index: usize| {
        UnsupportedRequest::new(
            format!("messages[{index}].tool_calls"),
            "every tool call must be answered by the tool messages right after it",
        )
    };
    let mut seen = HashSet::new();
    let mut waiting = HashSet::new();
    let mut caller = offset;
    let mut previous = "";
    for (index, message) in messages.iter().enumerate().skip(offset) {
        let same_turn = message.role == "assistant" && previous == "assistant";
        if message.role == "tool" {
            if !message.tool_call_id.is_some_and(|id| waiting.remove(id)) {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_call_id"),
                    "must match one unanswered tool call of the preceding assistant message",
                ));
            }
        } else if !waiting.is_empty() && !same_turn {
            return Err(unanswered(caller));
        }
        for call in message.tool_calls.iter().flatten() {
            if !seen.insert(call.id) {
                return Err(UnsupportedRequest::new(
                    format!("messages[{index}].tool_calls"),
                    "repeats a tool call id used earlier in the conversation",
                ));
            }
            waiting.insert(call.id);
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

/// Checks one conversational message that follows the system prefix.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an unsupported member or role, absent
/// user content, audio or file parts, a detail hint, an image URL that is
/// neither HTTP(S) nor `data:`, non-text assistant or tool content, invalid
/// tool calls, an assistant turn with neither text nor calls, or a tool
/// message without `tool_call_id`.
fn conversation_message(
    message: &OpenAiChatMessageView<'_>,
    field: &str,
) -> Result<(), UnsupportedRequest> {
    chat::plain_message(message, field)?;
    match message.role {
        "user" => match &message.content {
            None => Err(UnsupportedRequest::new(
                format!("{field}.content"),
                "is required",
            )),
            Some(OpenAiMessageContentView::Text(_)) => Ok(()),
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
            for call in calls {
                chat::arguments(call, field)?;
            }
            if !text && calls.is_empty() {
                return Err(UnsupportedRequest::new(
                    format!("{field}.content"),
                    "an assistant message needs content or tool calls",
                ));
            }
            Ok(())
        }
        "tool" => {
            if message.tool_call_id.is_none() {
                return Err(UnsupportedRequest::new(
                    format!("{field}.tool_call_id"),
                    "is required",
                ));
            }
            chat::text_only(message.content.as_ref(), field).map(drop)
        }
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
pub(crate) fn request(chat: OpenAiChatRequest, model: &str) -> AnthropicMessagesRequest {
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
    AnthropicMessagesRequest {
        model: model.to_owned(),
        messages: conversation(&messages[offset..]),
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
    }
}

/// Translates the checked conversational messages that follow the system
/// prefix.
fn conversation(messages: &[OpenAiChatMessage]) -> Vec<AnthropicMessage> {
    let mut translated: Vec<AnthropicMessage> = Vec::new();
    for message in messages {
        let (role, blocks) = match message.role.as_str() {
            "user" => ("user", user_blocks(message.content.as_ref())),
            "assistant" => ("assistant", assistant_blocks(message)),
            _ => ("user", vec![tool_result(message)]),
        };
        match translated.last_mut() {
            Some(last) if last.role == role => last.content.extend(blocks),
            _ => translated.push(AnthropicMessage {
                role: role.to_owned(),
                content: blocks,
            }),
        }
    }
    translated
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
fn assistant_blocks(message: &OpenAiChatMessage) -> Vec<AnthropicContentBlock> {
    let mut blocks: Vec<_> = chat::text_content(message.content.as_ref())
        .map(text)
        .into_iter()
        .collect();
    for call in message.tool_calls.iter().flatten() {
        blocks.push(AnthropicContentBlock::ToolUse {
            id: call.id.clone(),
            name: call.function.name.clone(),
            input: chat::arguments_value(call),
        });
    }
    blocks
}

/// Translates a checked tool message into a `tool_result` block.
fn tool_result(message: &OpenAiChatMessage) -> AnthropicContentBlock {
    AnthropicContentBlock::ToolResult {
        tool_use_id: message.tool_call_id.clone().unwrap_or_default(),
        content: AnthropicToolResultContent::Text(
            chat::text_content(message.content.as_ref()).unwrap_or_default(),
        ),
        is_error: None,
        cache_control: None,
    }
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
/// event carries.
pub(crate) fn event_usage(event: &Value) -> Option<&Value> {
    event
        .get("usage")
        .or_else(|| event.pointer("/message/usage"))
}

/// Chat completion usage of a stream's merged usage `object`, or `None` when
/// it does not decode or overflows.
pub(crate) fn stream_usage(object: &Value) -> Option<OpenAiUsage> {
    chat_usage(&AnthropicUsage::deserialize(object).ok()?)
}

/// Chat completion chunks of one stream `event`: text becomes content, a
/// `tool_use` block one tool call whose JSON deltas are argument fragments, and
/// the stream adopts the message id. The stop reason becomes the finish reason
/// once `message_stop` confirms the answer ended.
///
/// Blocks may interleave: each delta reaches the call its block `index` opened.
/// Pings and text block boundaries yield nothing. Returns `None` for thinking,
/// citation, error, and unknown events, which have no representation, and for a
/// sequence no complete answer has: a reused block or call identifier, a delta
/// for a block of another kind or one that ended, content after the stop
/// reason, a stop reason [`ChatChunks::stop`] refuses, or an end without one.
pub(crate) fn chunks(
    chat: &mut ChatChunks,
    mut event: Value,
) -> Option<Vec<OpenAiChatStreamChunk>> {
    let mut member = |name: &str| event.get_mut(name).map(Value::take);
    let kind = member("type")?;
    let kind = kind.as_str()?;
    if chat.is_stopped() && !matches!(kind, "message_stop" | "ping") {
        return None;
    }
    let block = member("index").and_then(|index| index.as_u64());
    let is_call = block.is_some_and(|block| chat.is_call(block));
    let chunk = match kind {
        "message_start" => {
            if let Some(Value::String(id)) =
                member("message").and_then(|mut message| message.get_mut("id").map(Value::take))
            {
                chat.adopt_id(id);
            }
            chat.chunk(0, None, None)?
        }
        "content_block_start" => match serde_json::from_value(member("content_block")?).ok()? {
            AnthropicContentBlock::Text {
                text,
                citations: None,
                ..
            } if !is_call => {
                if text.is_empty() {
                    return Some(Vec::new());
                }
                chat.chunk(0, Some(text), None)?
            }
            AnthropicContentBlock::ToolUse { id, name, input }
                if input.as_object().is_some_and(Map::is_empty) =>
            {
                chat.open_call(block?, id, name)?
            }
            _ => return None,
        },
        "content_block_delta" => match serde_json::from_value(member("delta")?).ok()? {
            AnthropicDelta::TextDelta { text } if !is_call => chat.chunk(0, Some(text), None)?,
            AnthropicDelta::InputJsonDelta { partial_json } => {
                chat.extend_call(block?, partial_json)?
            }
            _ => return None,
        },
        "message_delta" => {
            let delta: AnthropicMessageDeltaFields =
                serde_json::from_value(member("delta")?).ok()?;
            chat.stop(finish(&delta.stop_reason?)?)?;
            return Some(Vec::new());
        }
        "content_block_stop" => {
            chat.close_call(block?)?;
            return Some(Vec::new());
        }
        "message_stop" => return chat.finish(),
        "ping" => return Some(Vec::new()),
        _ => return None,
    };
    Some(vec![chunk])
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
