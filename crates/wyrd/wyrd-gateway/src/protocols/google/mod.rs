//! `OpenAI` Chat Completions translation to and from Google `GenerateContent`,
//! shared by the Gemini and Vertex providers, and Gemini [`decisions`].

pub(crate) mod decisions;
mod stream;

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use skald_spec::SharedSchema;
use skald_spec::wire::google_generate::{
    GoogleContent, GoogleFinishReason, GoogleFunctionCall, GoogleFunctionCallingConfig,
    GoogleFunctionDeclaration, GoogleFunctionResponse, GoogleGenerateContentRequest,
    GoogleGenerateContentResponse, GoogleGenerateSettings, GoogleGenerationConfig,
    GoogleInlineData, GooglePart, GoogleTool, GoogleToolConfig, GoogleUsageMetadata,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatMessageView, OpenAiChatRequest,
    OpenAiChatRequestView, OpenAiChatResponse, OpenAiChatSettings, OpenAiChatSettingsView,
    OpenAiChatToolChoice, OpenAiCompletionTokensDetails, OpenAiContentPart, OpenAiContentPartView,
    OpenAiFunction, OpenAiGoogleExtraContent, OpenAiMessageContent, OpenAiMessageContentView,
    OpenAiPromptTokensDetails, OpenAiResponseFormat, OpenAiResponseFormatView, OpenAiTool,
    OpenAiToolCall, OpenAiToolCallExtraContent, OpenAiToolChoiceMode, OpenAiUsage,
};
use wyrd_spec::gateway::GatewayCallOutcome;
use wyrd_spec::gateway::native::{GoogleError, GoogleErrorEnvelope, GoogleErrorInfo};

use super::openai::{chat, schema};
use super::usage::{TokenCounts, UsageSubsets, typed};
use super::{UnsupportedRequest, items, present};
use crate::request::RequestJson;

pub(crate) use stream::GoogleStream;

/// Adapter name used in rejections.
const ADAPTER: &str = "google";

/// Start of every Chat call identifier this module writes itself. Google's own
/// identifiers never appear in Chat with it, because [`tool_call`] puts
/// [`ESCAPED`] before those that would.
const ASSIGNED: &str = "wyrd_";

/// Prefix put before an identifier of Google's that starts with [`ASSIGNED`], so
/// it can never be taken for one the gateway assigned. [`provider_id`] removes
/// it on replay.
const ESCAPED: &str = "wyrd_id_";

/// Members a buffered answer may carry its usage object in, in precedence
/// order.
pub(crate) const USAGE_NAMES: &[&str] = &["usage_metadata", "usageMetadata"];

/// Usage subset dimensions `GenerateContent` reports.
pub(crate) const USAGE_SUBSETS: UsageSubsets = &[
    (
        "cache_read_input_tokens",
        &["/cachedContentTokenCount", "/cached_content_token_count"],
    ),
    (
        "reasoning_output_tokens",
        &["/thoughtsTokenCount", "/thoughts_token_count"],
    ),
];

/// String formats Google holds an answer to; it accepts any other without
/// enforcing it.
const FORMATS: [&str; 3] = ["date-time", "date", "time"];

/// The JSON Schema Google enforces on an answer. It unrolls recursive
/// references itself.
const SCHEMA: schema::SchemaRules = schema::SchemaRules {
    adapter: ADAPTER,
    unenforced,
    acyclic: false,
};

/// The first keyword of schema object `node` that Google would ignore, or hold
/// an answer to more loosely than written, instead of refusing it.
///
/// That is every keyword outside those it documents for `responseJsonSchema`,
/// `anyOf` beside a `type`, `oneOf`, which it reads as `anyOf`, and a `format`
/// outside [`FORMATS`].
fn unenforced(node: &Map<String, Value>) -> Option<&str> {
    node.iter()
        .find(|(keyword, value)| !match keyword.as_str() {
            "$id"
            | "$defs"
            | "$ref"
            | "$anchor"
            | "type"
            | "items"
            | "prefixItems"
            | "minItems"
            | "maxItems"
            | "minimum"
            | "maximum"
            | "properties"
            | "additionalProperties"
            | "required"
            | "propertyOrdering" => true,
            "anyOf" => !node.contains_key("type"),
            "format" => value.as_str().is_some_and(|name| FORMATS.contains(&name)),
            "enum" => value
                .as_array()
                .is_some_and(|all| all.iter().all(|one| one.is_string() || one.is_number())),
            other => schema::describes(other),
        })
        .map(|(keyword, _)| keyword.as_str())
}

/// Checks that a chat completion request has a faithful `GenerateContent`
/// form, on its borrowed projection, without building it.
///
/// `tool_stream` tells whether streamed function tools were verified on the
/// target model and channel. The verified turn is one text choice, so its other
/// features stay refused while tools stream. [`chat::history`] has already
/// judged whether the messages are valid; this only asks whether Google can say
/// the same.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for streamed tools the model was not verified
/// on or combined with images, structured output or `n > 1`, stream
/// obfuscation, `user`, log probabilities, remote image URLs (Google needs
/// inline or uploaded media), audio or file parts, custom or strict tools,
/// allowed-tools choices, disabling parallel tool calls, and any other member
/// without a `GenerateContent` equivalent. Returns what [`chat::view`] returns
/// for a `body` that is not a chat completion, and what [`schema::check`]
/// returns for a schema Google does not enforce as written.
pub(crate) fn check(body: &RequestJson, tool_stream: bool) -> Result<(), UnsupportedRequest> {
    let OpenAiChatRequestView {
        model: _,
        messages,
        response_format,
        stream,
        stream_options,
        tools,
        tool_choice,
        parallel_tool_calls,
        settings,
    } = &chat::view(body)?;
    let OpenAiChatSettingsView {
        temperature: _,
        top_p: _,
        max_tokens: _,
        max_completion_tokens: _,
        n,
        stop: _,
        presence_penalty: _,
        frequency_penalty: _,
        seed: _,
        logit_bias,
        user,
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
    chat::streamable(ADAPTER, stream_options.as_ref())?;
    let streams_tools = *stream == Some(true) && tools.is_some();
    if streams_tools {
        chat::streamed_tools(ADAPTER, tool_stream, messages, response_format.as_ref())?;
    }
    chat::reject_present(
        ADAPTER,
        &[
            ("n", streams_tools && n.is_some_and(|n| n > 1)),
            ("parallel_tool_calls", *parallel_tool_calls == Some(false)),
            ("logit_bias", logit_bias.is_some()),
            ("user", user.is_some()),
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
        ],
    )?;
    chat::reject_extra(ADAPTER, extra)?;
    let offset = chat::system_prefix(messages)?;
    if let Some(OpenAiResponseFormatView::JsonSchema { json_schema }) = response_format
        && (json_schema.schema.is_none() || json_schema.description.is_some())
    {
        return Err(UnsupportedRequest::new(
            "response_format",
            "a json_schema format needs a schema and no description for the google adapter",
        ));
    }
    schema::check(body, &SCHEMA)?;
    for (index, message) in messages.iter().enumerate().skip(offset) {
        conversation_message(message, &format!("messages[{index}]"))?;
    }
    chat::function_tools(ADAPTER, tools.as_deref().unwrap_or_default())?;
    chat::tool_choice(ADAPTER, tool_choice.as_ref())
}

/// Checks that Google can represent one conversational message of a valid
/// history, after the system prefix.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an unsupported member or role, remote
/// image URLs, a detail hint, audio or file parts, or an assistant turn with
/// neither text nor calls.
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
                            if !chat::image(image_url, &field)? {
                                return Err(UnsupportedRequest::new(
                                    format!("{field}.image_url.url"),
                                    "must be a base64 data URL for the google adapter",
                                ));
                            }
                        }
                        OpenAiContentPartView::InputAudio { .. }
                        | OpenAiContentPartView::File { .. } => {
                            return Err(UnsupportedRequest::new(
                                field,
                                "audio and file parts are not supported by the google adapter",
                            ));
                        }
                    }
                }
                Ok(())
            }
        },
        "assistant" => {
            let text = chat::text_only(message.content.as_ref(), field)?;
            if text || message.tool_calls.as_ref().is_some_and(|c| !c.is_empty()) {
                Ok(())
            } else {
                Err(UnsupportedRequest::new(
                    format!("{field}.content"),
                    "an assistant message needs content or tool calls",
                ))
            }
        }
        "tool" => Ok(()),
        _ => Err(UnsupportedRequest::new(
            format!("{field}.role"),
            "must be user, assistant, or tool",
        )),
    }
}

/// Translates a chat completion request [`check`] admitted into
/// `GenerateContent`.
///
/// Leading system messages become `system_instruction`; assistant turns use
/// the `model` role; consecutive same-role turns merge. A tool call returns with
/// its identifier and its opaque signature. Tool results become
/// `function_response` parts in the order of their calls, named and identified
/// as the call was, carrying a JSON-object result as-is or text as
/// `{"content": ...}`.
/// `n`, penalties, seed, stop sequences, and JSON output map onto the
/// generation config. Members [`check`] rejects are not represented.
///
/// [`chat::history`] must have accepted the messages: it alone judges whether
/// they are valid, and [`check`] only whether Google can represent them.
///
/// # Errors
///
/// Returns what [`chat::arguments_value`] returns, which [`chat::history`]
/// rules out.
pub(crate) fn request(
    chat: OpenAiChatRequest,
) -> Result<GoogleGenerateContentRequest, UnsupportedRequest> {
    let OpenAiChatRequest {
        messages,
        response_format,
        tools,
        tool_choice,
        settings,
        ..
    } = chat;
    let OpenAiChatSettings {
        temperature,
        top_p,
        max_tokens,
        max_completion_tokens,
        n,
        stop,
        presence_penalty,
        frequency_penalty,
        seed,
        ..
    } = settings;
    let (system, offset) = chat::system_text(&messages);
    let (response_mime_type, response_json_schema) = output(response_format);
    let generation = GoogleGenerationConfig {
        temperature,
        top_p,
        candidate_count: n,
        max_output_tokens: max_completion_tokens.or(max_tokens),
        stop_sequences: chat::stop_sequences(stop),
        response_mime_type,
        response_json_schema,
        presence_penalty,
        frequency_penalty,
        seed,
        ..GoogleGenerationConfig::default()
    };
    Ok(GoogleGenerateContentRequest {
        contents: conversation(&messages[offset..])?,
        system_instruction: system.map(|text| GoogleContent {
            role: "user".to_owned(),
            parts: vec![GooglePart::Text { text }],
        }),
        tools: tools.map(translate_tools),
        tool_config: choice(tool_choice),
        settings: GoogleGenerateSettings {
            generation_config: (generation != GoogleGenerationConfig::default())
                .then_some(generation),
            ..GoogleGenerateSettings::default()
        },
    })
}

/// Translates the conversational messages that follow the system prefix, which
/// [`chat::history`] accepted and [`check`] found representable.
///
/// The history answers each run of assistant messages completely in the run of
/// tool messages after it. Results are written in the order of their calls,
/// which is all that ties them together when Google sent no identifiers.
///
/// # Errors
///
/// Returns what [`model_parts`] returns.
fn conversation(messages: &[OpenAiChatMessage]) -> Result<Vec<GoogleContent>, UnsupportedRequest> {
    let mut calls: Vec<&OpenAiToolCall> = Vec::new();
    let mut contents: Vec<GoogleContent> = Vec::new();
    for run in messages.chunk_by(|message, next| message.role == next.role) {
        let (role, parts) = match run.first().map(|message| message.role.as_str()) {
            Some("user") => (
                "user",
                run.iter()
                    .flat_map(|message| user_parts(message.content.as_ref()))
                    .collect(),
            ),
            Some("assistant") => {
                calls = run
                    .iter()
                    .flat_map(|message| message.tool_calls.iter().flatten())
                    .collect();
                let mut parts = Vec::new();
                for message in run {
                    parts.extend(model_parts(message)?);
                }
                ("model", parts)
            }
            _ => {
                let results: HashMap<Option<&str>, &OpenAiChatMessage> = run
                    .iter()
                    .map(|message| (message.tool_call_id.as_deref(), message))
                    .collect();
                let answered = calls.iter().filter_map(|call| {
                    let result = results.get(&Some(call.id.as_str()))?;
                    Some(result_part(call, result))
                });
                ("user", answered.collect())
            }
        };
        match contents.last_mut() {
            Some(last) if last.role == role => last.parts.extend(parts),
            _ => contents.push(GoogleContent {
                role: role.to_owned(),
                parts,
            }),
        }
    }
    Ok(contents)
}

/// Translates a checked assistant message: its text, then its tool calls, each
/// with the signature Google attached to it.
///
/// # Errors
///
/// Returns what [`chat::arguments_value`] returns.
fn model_parts(message: &OpenAiChatMessage) -> Result<Vec<GooglePart>, UnsupportedRequest> {
    let mut parts: Vec<_> = chat::text_content(message.content.as_ref())
        .map(|text| GooglePart::Text { text })
        .into_iter()
        .collect();
    for call in message.tool_calls.iter().flatten() {
        parts.push(GooglePart::FunctionCall {
            function_call: GoogleFunctionCall {
                id: provider_id(call),
                name: call.function.name.clone(),
                args: chat::arguments_value(call)?,
            },
            thought_signature: call
                .extra_content
                .as_ref()
                .map(|extra| extra.google.thought_signature.clone()),
        });
    }
    Ok(parts)
}

/// Translates the tool message `result` that answers `call`.
fn result_part(call: &OpenAiToolCall, result: &OpenAiChatMessage) -> GooglePart {
    let text = chat::text_content(result.content.as_ref()).unwrap_or_default();
    let response = match serde_json::from_str::<Value>(&text) {
        Ok(object @ Value::Object(_)) => object,
        _ => json!({"content": text}),
    };
    GooglePart::FunctionResponse {
        function_response: GoogleFunctionResponse {
            id: provider_id(call),
            name: call.function.name.clone(),
            response,
            parts: Vec::new(),
        },
    }
}

/// Identifier of `call` to send to Google, or `None` for one [`tool_call`]
/// assigned because Google sent none.
///
/// The text alone tells which it is: [`tool_call`] writes an assigned
/// identifier as [`is_assigned`] reads it and every identifier of Google's that
/// starts alike with [`ESCAPED`], which that form never has.
fn provider_id(call: &OpenAiToolCall) -> Option<String> {
    let escaped = call.id.strip_prefix(ESCAPED);
    if let Some(id) = escaped.filter(|id| id.starts_with(ASSIGNED)) {
        return Some(id.to_owned());
    }
    (!is_assigned(&call.id)).then(|| call.id.clone())
}

/// Whether `id` has the form [`tool_call`] assigns: [`ASSIGNED`], the 32
/// hexadecimal digits of a gateway call and a position.
fn is_assigned(id: &str) -> bool {
    id.strip_prefix(ASSIGNED)
        .and_then(|rest| rest.split_once('_'))
        .is_some_and(|(call, ordinal)| {
            call.len() == 32
                && call.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !ordinal.is_empty()
                && ordinal.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// The Chat form of one function call of the answer named `completion`, whose
/// earlier calls number `ordinal`.
///
/// The call keeps Google's identifier, behind [`ESCAPED`] when it starts with
/// [`ASSIGNED`]. Without one it gets an identifier unique to this answer and
/// position, so later turns never repeat it. [`provider_id`] undoes both. A
/// `signature` travels with exactly this call.
///
/// Returns `None` for a call without a name or whose arguments could not be sent
/// back, as [`chat::replayable`] judges.
fn tool_call(
    call: GoogleFunctionCall,
    signature: Option<String>,
    completion: &str,
    ordinal: usize,
) -> Option<OpenAiToolCall> {
    let arguments = call.args.to_string();
    if call.name.is_empty() || !chat::replayable(&arguments) {
        return None;
    }
    let id = match call.id.filter(|id| !id.is_empty()) {
        Some(id) if id.starts_with(ASSIGNED) => format!("{ESCAPED}{id}"),
        Some(id) => id,
        None => {
            // OpenAI refuses identifiers past 40 characters, so the prefix goes.
            let answer = completion.trim_start_matches("chatcmpl-");
            format!("{ASSIGNED}{answer}_{ordinal}")
        }
    };
    Some(OpenAiToolCall {
        extra_content: signature.map(|thought_signature| OpenAiToolCallExtraContent {
            google: OpenAiGoogleExtraContent { thought_signature },
        }),
        ..OpenAiToolCall::function(id, call.name, arguments)
    })
}

/// Chat choice index of a candidate: the one it names, else its `position`.
fn choice_index(index: Option<u32>, position: usize) -> u32 {
    index.unwrap_or_else(|| u32::try_from(position).unwrap_or(u32::MAX))
}

/// Translates checked user content: text and base64 `data:` images.
fn user_parts(content: Option<&OpenAiMessageContent>) -> Vec<GooglePart> {
    match content {
        None => Vec::new(),
        Some(OpenAiMessageContent::Text(text)) => vec![GooglePart::Text { text: text.clone() }],
        Some(OpenAiMessageContent::Parts(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                OpenAiContentPart::Text { text } => Some(GooglePart::Text { text: text.clone() }),
                OpenAiContentPart::ImageUrl { image_url } => {
                    chat::data_url(&image_url.url).map(|(mime_type, data)| GooglePart::InlineData {
                        inline_data: GoogleInlineData {
                            mime_type: mime_type.to_owned(),
                            data: data.to_owned(),
                        },
                    })
                }
                OpenAiContentPart::InputAudio { .. } | OpenAiContentPart::File { .. } => None,
            })
            .collect(),
    }
}

/// Translates checked non-strict function tools into one declaration list.
fn translate_tools(tools: Vec<OpenAiTool>) -> Vec<GoogleTool> {
    let declarations = tools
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
            } => Some(GoogleFunctionDeclaration::json_schema(
                name,
                description,
                chat::parameters(parameters),
            )),
            OpenAiTool::Custom { .. } => None,
        })
        .collect();
    vec![GoogleTool {
        function_declarations: Some(declarations),
        google_search: None,
        google_search_retrieval: None,
        code_execution: None,
        url_context: None,
    }]
}

/// Translates a checked tool choice into a function-calling config.
fn choice(choice: Option<OpenAiChatToolChoice>) -> Option<GoogleToolConfig> {
    let (mode, allowed) = match choice? {
        OpenAiChatToolChoice::Mode(OpenAiToolChoiceMode::None) => ("NONE", None),
        OpenAiChatToolChoice::Mode(OpenAiToolChoiceMode::Auto) => ("AUTO", None),
        OpenAiChatToolChoice::Mode(OpenAiToolChoiceMode::Required) => ("ANY", None),
        OpenAiChatToolChoice::Function(named) => ("ANY", Some(vec![named.function.name])),
        OpenAiChatToolChoice::Allowed(_) | OpenAiChatToolChoice::Custom(_) => return None,
    };
    Some(GoogleToolConfig {
        function_calling_config: GoogleFunctionCallingConfig {
            mode: mode.to_owned(),
            allowed_function_names: allowed,
        },
    })
}

/// Translates a checked response format into a response MIME type and
/// schema.
fn output(format: Option<OpenAiResponseFormat>) -> (Option<String>, Option<SharedSchema>) {
    let json = || Some("application/json".to_owned());
    match format {
        None | Some(OpenAiResponseFormat::Text) => (None, None),
        Some(OpenAiResponseFormat::JsonObject) => (json(), None),
        Some(OpenAiResponseFormat::JsonSchema { json_schema }) => {
            (json(), json_schema.schema.map(Into::into))
        }
    }
}

/// Translates a `GenerateContent` answer into a chat completion named `id`.
///
/// Each candidate becomes a choice: text parts join into content, function
/// calls become tool calls as [`tool_call`] describes, and thought summaries
/// are omitted. Thought tokens count as completion and reasoning tokens.
///
/// Returns `None` without candidates, for other part kinds, for a call
/// [`tool_call`] refuses or whose identifier another call of its choice has, or
/// for a missing or unrepresentable finish reason.
pub(crate) fn response(
    native: GoogleGenerateContentResponse,
    id: &str,
    model: &str,
) -> Option<OpenAiChatResponse> {
    if native.candidates.is_empty() {
        return None;
    }
    let mut choices = Vec::with_capacity(native.candidates.len());
    let mut made = 0;
    for (position, candidate) in native.candidates.into_iter().enumerate() {
        let index = choice_index(candidate.index, position);
        let mut content = String::new();
        let mut calls: Vec<OpenAiToolCall> = Vec::new();
        for part in candidate.content.parts {
            match part {
                GooglePart::Text { text } => content.push_str(&text),
                GooglePart::Thought { .. } => {}
                GooglePart::FunctionCall {
                    function_call,
                    thought_signature,
                } => {
                    let call = tool_call(function_call, thought_signature, id, made)?;
                    if calls.iter().any(|earlier| earlier.id == call.id) {
                        return None;
                    }
                    made += 1;
                    calls.push(call);
                }
                _ => return None,
            }
        }
        let finish = finish(&candidate.finish_reason?, !calls.is_empty())?;
        choices.push(OpenAiChatChoice {
            index,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: (!content.is_empty()).then_some(OpenAiMessageContent::Text(content)),
                tool_calls: (!calls.is_empty()).then_some(calls),
                ..OpenAiChatMessage::default()
            },
            finish_reason: Some(finish.to_owned()),
            logprobs: None,
        });
    }
    Some(OpenAiChatResponse {
        id: id.to_owned(),
        object: "chat.completion".to_owned(),
        created: chat::now(),
        model: model.to_owned(),
        choices,
        usage: native.usage_metadata.as_ref().and_then(chat_usage),
        system_fingerprint: None,
        service_tier: None,
    })
}

/// Chat completion finish reason of a Google finish reason for a candidate
/// that made function `calls` or not, or `None` for a reason a chat
/// completion cannot represent.
const fn finish(reason: &GoogleFinishReason, calls: bool) -> Option<&'static str> {
    match reason {
        GoogleFinishReason::Stop if calls => Some("tool_calls"),
        GoogleFinishReason::Stop => Some("stop"),
        GoogleFinishReason::MaxTokens => Some("length"),
        GoogleFinishReason::Safety
        | GoogleFinishReason::Recitation
        | GoogleFinishReason::Blocklist
        | GoogleFinishReason::ProhibitedContent
        | GoogleFinishReason::Spii => Some("content_filter"),
        _ => None,
    }
}

/// Chat completion usage of Google token counts: tool-use prompts count as
/// prompt tokens, and thought tokens as completion and reasoning tokens.
/// `None` when [`totals`] finds none.
fn chat_usage(usage: &GoogleUsageMetadata) -> Option<OpenAiUsage> {
    let (prompt, completion, total) = totals(usage)?;
    Some(OpenAiUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
        prompt_tokens_details: Some(OpenAiPromptTokensDetails {
            audio_tokens: 0,
            cached_tokens: usage.cached_content_token_count,
        }),
        completion_tokens_details: Some(OpenAiCompletionTokensDetails {
            reasoning_tokens: usage.thoughts_token_count,
            ..OpenAiCompletionTokensDetails::default()
        }),
    })
}

/// Input, output and total tokens of `usage`, or `None` when a sum overflows or
/// `usage` contradicts itself.
///
/// Tool-use prompts count as input and thoughts as output. Google reports the
/// total as the sum of all four, so any other reported total, zero included, is
/// a contradiction, as are more cached than prompt tokens. A total that was not
/// reported contradicts nothing.
fn totals(usage: &GoogleUsageMetadata) -> Option<(u64, u64, u64)> {
    let input = usage
        .prompt_token_count
        .checked_add(usage.tool_use_prompt_token_count)?;
    let output = usage
        .candidates_token_count
        .checked_add(usage.thoughts_token_count)?;
    let total = input.checked_add(output)?;
    let consistent = usage.cached_content_token_count <= usage.prompt_token_count
        && usage
            .total_token_count
            .is_none_or(|reported| reported == total);
    consistent.then_some((input, output, total))
}

/// Token totals of a usage `object`, or `None` when it does not decode, or
/// overflows or contradicts itself as [`totals`] defines.
pub(crate) fn counts(object: &Value) -> Option<TokenCounts> {
    let (usage, json) = typed::<GoogleUsageMetadata>(object)?;
    let (input, output, _) = totals(&usage)?;
    Some(TokenCounts {
        input,
        output: Some(output),
        json,
    })
}

/// Finish reason member of a stream `candidate`, whatever its type.
fn finish_reason(candidate: &Value) -> Option<&Value> {
    candidate
        .get("finishReason")
        .or_else(|| candidate.get("finish_reason"))
}

/// Whether a candidate of stream `event` carries a finish reason that is not
/// text. `null` is one: it names no reason, so it neither ends an answer nor
/// belongs in an event that continues one.
pub(crate) fn garbled_finish(event: &Value) -> bool {
    items(event.get("candidates"))
        .iter()
        .filter_map(finish_reason)
        .any(|reason| !reason.is_string())
}

/// Success when stream `event` has candidates and every one carries a finish
/// reason in text, which is how a `GenerateContent` stream ends.
pub(crate) fn terminal(event: &Value) -> Option<GatewayCallOutcome> {
    let candidates = items(event.get("candidates"));
    (!candidates.is_empty()
        && candidates
            .iter()
            .all(|candidate| finish_reason(candidate).is_some_and(Value::is_string)))
    .then_some(GatewayCallOutcome::Succeeded)
}

/// Whether a candidate part of stream `event` holds text or a function call.
pub(crate) fn has_content(event: &Value) -> bool {
    items(event.get("candidates")).iter().any(|candidate| {
        items(candidate.pointer("/content/parts"))
            .iter()
            .any(|part| {
                present(part.get("text"))
                    || present(part.get("functionCall"))
                    || present(part.get("function_call"))
            })
    })
}

/// Usage metadata of one stream `event`.
pub(crate) fn event_usage(event: &Value) -> Option<&Value> {
    event
        .get("usageMetadata")
        .or_else(|| event.get("usage_metadata"))
}

/// Chat completion usage of a stream's merged usage `object`, or `None` when
/// it does not decode, overflows or contradicts itself.
pub(crate) fn stream_usage(object: &Value) -> Option<OpenAiUsage> {
    chat_usage(&GoogleUsageMetadata::deserialize(object).ok()?)
}

/// The provider's message in a Google error `body`, if it carries one.
pub(crate) fn refusal_message(body: &Value) -> Option<&str> {
    body.pointer("/error/message")?.as_str()
}

/// Renders the Google error envelope `{"error": {code, message, status,
/// details}}` whose single `ErrorInfo` detail names the stable Wyrd `code`.
///
/// `status` maps to the canonical Google RPC status name Google SDKs expose.
#[must_use]
pub fn google_error_body(status: u16, message: &str, code: &str) -> Value {
    let name = match status {
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        409 => "ABORTED",
        422 => "FAILED_PRECONDITION",
        429 => "RESOURCE_EXHAUSTED",
        499 => "CANCELLED",
        501 => "UNIMPLEMENTED",
        502 | 503 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        400..=499 => "INVALID_ARGUMENT",
        _ => "INTERNAL",
    };
    let envelope = GoogleErrorEnvelope {
        error: GoogleError {
            code: status,
            message: message.to_owned(),
            status: name.to_owned(),
            details: vec![GoogleErrorInfo {
                kind: "type.googleapis.com/google.rpc.ErrorInfo".to_owned(),
                reason: code.to_owned(),
                domain: "wyrd".to_owned(),
            }],
        },
    };
    serde_json::to_value(envelope).unwrap_or(Value::Null)
}

#[cfg(test)]
pub(crate) mod tests;
