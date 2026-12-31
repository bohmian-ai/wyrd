//! Local input-token estimation for prepared provider requests.
//!
//! This is the one estimator behind provider defaults, the Skald runtime, and
//! mocks. It owns the model-specific image tables and the conservative text
//! bounds. The normalized usage values, accounting errors, and reserved-output
//! access stay in [`skald_spec`]; budget and compaction policy stays in
//! `skald-agent`.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde_json::{Map, Value};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicDocumentSource, AnthropicImageSource, AnthropicMessagesRequest,
    AnthropicOutputFormat, AnthropicSystem, AnthropicSystemBlock, AnthropicToolResultContent,
};
use skald_spec::wire::google_generate::{
    GoogleContent, GoogleGenerateContentRequest, GooglePart, GoogleTool,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatMessage, OpenAiChatRequest, OpenAiChatToolChoice, OpenAiContentPart,
    OpenAiCustomToolFormat, OpenAiMessageContent, OpenAiResponseFormat, OpenAiTool,
};
use skald_spec::wire::openai_responses::{
    OpenAiFunctionCallOutput, OpenAiReasoningSummaryPart, OpenAiResponseContentPart,
    OpenAiResponseItem, OpenAiResponsesCustomToolFormat, OpenAiResponsesFunctionTool,
    OpenAiResponsesNamespaceTool, OpenAiResponsesRequest, OpenAiResponsesTool,
    OpenAiResponsesToolChoice, OpenAiTextResponseFormat,
};
use skald_spec::{
    AccountingMethod, ContextAccountingError, ContextUsage, InputTokenCount, ProviderRequest,
    extract_reserved_output_tokens, request_dialect_label,
};

/// OpenAI low-detail image token cost (`detail: "low"`) for standard tile models
/// (`gpt-4o`, `gpt-4.1`, `gpt-5`, `o1`, `o3`).
pub const OPENAI_IMAGE_LOW_DETAIL_TOKENS: u64 = 85;

/// Conservative high-detail image token ceiling for standard OpenAI tile models
/// (85 base + up to 16 × 170 tile tokens), used whenever `detail` is not `"low"`.
pub const OPENAI_IMAGE_CONSERVATIVE_TOKENS: u64 = 2805;

/// OpenAI low-detail image token cost (`detail: "low"`) for `gpt-4o-mini`
/// (~33.33× multiplier over the 85-token base).
pub const OPENAI_GPT4O_MINI_IMAGE_LOW_DETAIL_TOKENS: u64 = 2_833;

/// Conservative high-detail image token ceiling for `gpt-4o-mini`
/// (2833 base + 8 × 5667 tile tokens for the maximum 2048×768 tile grid).
pub const OPENAI_GPT4O_MINI_IMAGE_CONSERVATIVE_TOKENS: u64 = 48_169;

/// Conservative patch-based image token ceiling for `gpt-4.1-mini` and `gpt-5-mini`
/// (max 1536 patches × 1.62 multiplier, rounded up).
pub const OPENAI_GPT41_MINI_IMAGE_CONSERVATIVE_TOKENS: u64 = 2_489;

/// Conservative patch-based image token ceiling for `gpt-4.1-nano` and `gpt-5-nano`
/// (max 1536 patches × 2.46 multiplier, rounded up).
pub const OPENAI_GPT41_NANO_IMAGE_CONSERVATIVE_TOKENS: u64 = 3_779;

/// Conservative patch-based image token ceiling for `o4-mini`
/// (max 1536 patches × 1.72 multiplier, rounded up).
pub const OPENAI_O4_MINI_IMAGE_CONSERVATIVE_TOKENS: u64 = 2_642;

/// Conservative image token ceiling for legacy Anthropic Messages models
/// (`<= 4.6`, 1.15 MP / 750 rounded up).
pub const ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS: u64 = 1600;

/// Conservative high-resolution image token ceiling for Anthropic Claude 4.7+
/// (and any newer or unversioned `claude-*` models), where images up to
/// 2,576 px can cost up to 4,784 tokens.
pub const ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS: u64 = 4_784;

/// Conservative tiled image token ceiling for Gemini and Vertex GenerateContent
/// (max 3072×3072 tiled image: 16 × 258 tokens).
pub const GEMINI_IMAGE_CONSERVATIVE_TOKENS: u64 = 4128;

/// Calculates the conservative input-token bound of a final prepared
/// [`ProviderRequest`] across the four supported conversational Agent loop
/// dialects (`OpenAiChatCompletion`, `OpenAiResponses`, `AnthropicMessage`, and
/// `GeminiGenerateContent`).
///
/// Accounts for rendered instructions/system prompts, full message/item history
/// (including tool calls, tool results, inspected-schema results, reasoning, and
/// compaction items), exposed tool definitions and JSON schemas, explicit
/// provider-specific multimodal image bounds, and response schemas.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for non-conversational or raw
/// dialects (`RawV1`, `OpenAiEmbeddings`, `GoogleBatchEmbed`, `VertexPredict`,
/// `JevSystemOne`, `GeminiDecisions`) and for media/content shapes whose token
/// cost cannot be bounded locally (such as audio, opaque files, remote `file_id`
/// references, or binary documents).
pub fn calculate_request_input_tokens(
    request: &ProviderRequest,
) -> Result<InputTokenCount, ContextAccountingError> {
    let input_tokens = match request {
        ProviderRequest::OpenAiChatCompletion(req) => count_openai_chat_input(req)?,
        ProviderRequest::OpenAiResponses(req) => count_openai_responses_input(req)?,
        ProviderRequest::AnthropicMessage(req) => count_anthropic_input(req)?,
        ProviderRequest::GeminiGenerateContent(req) => count_google_input(req)?,
        other => {
            return Err(ContextAccountingError::unsupported(
                request_dialect_label(other),
                "context accounting is only supported for conversational Agent loop dialects",
            ));
        }
    };
    Ok(InputTokenCount {
        input_tokens,
        accounting_method: AccountingMethod::Conservative,
    })
}

/// Computes the normalized [`ContextUsage`] for a prepared [`ProviderRequest`]
/// by combining [`calculate_request_input_tokens`] and
/// [`extract_reserved_output_tokens`].
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] when the request dialect or
/// any of its media/content parts cannot be bounded locally.
pub fn calculate_request_context_usage(
    request: &ProviderRequest,
) -> Result<ContextUsage, ContextAccountingError> {
    let input = calculate_request_input_tokens(request)?;
    let reserved_output_tokens = extract_reserved_output_tokens(request)?;
    Ok(ContextUsage::new(input, reserved_output_tokens))
}

/// Explicit conservative token bound for UTF-8 text across BPE and
/// SentencePiece tokenizers: `ceil(ascii_bytes / 3) + ceil(non_ascii_bytes / 2)`.
///
/// Never used for raw image bytes, base64 image data, or image URLs.
fn conservative_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let ascii_bytes = text.bytes().filter(u8::is_ascii).count() as u64;
    let non_ascii_bytes = (text.len() as u64).saturating_sub(ascii_bytes);
    ascii_bytes
        .div_ceil(3)
        .saturating_add(non_ascii_bytes.div_ceil(2))
}

/// Conservative token bound for opaque encrypted continuation blobs (such as
/// OpenAI Responses `compaction` or `reasoning` `encrypted_content`).
fn conservative_opaque_blob_tokens(blob: &str) -> u64 {
    if blob.is_empty() {
        return 0;
    }
    (blob.len() as u64).div_ceil(4)
}

/// Conservative token bound for a JSON value, walked directly without
/// serializing into a temporary string.
fn conservative_json_tokens(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(_) => 1,
        Value::Number(num) => {
            if num.is_u64() || num.is_i64() {
                2
            } else {
                4
            }
        }
        Value::String(text) => conservative_text_tokens(text).saturating_add(1),
        Value::Array(items) => items.iter().fold(2u64, |acc, item| {
            acc.saturating_add(conservative_json_tokens(item))
                .saturating_add(1)
        }),
        Value::Object(map) => conservative_json_map_tokens(map),
    }
}

/// Conservative token bound for a JSON object map.
fn conservative_json_map_tokens(map: &Map<String, Value>) -> u64 {
    map.iter().fold(2u64, |acc, (key, value)| {
        acc.saturating_add(conservative_text_tokens(key))
            .saturating_add(conservative_json_tokens(value))
            .saturating_add(2)
    })
}

/// Normalizes a provider model identifier without allocating by stripping any
/// `<deployment>/` gateway prefix and trimming surrounding whitespace.
fn normalize_model_name(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model).trim()
}

/// Returns whether `model` matches `prefix` (ASCII case-insensitively) either
/// exactly or followed by a `-` version suffix.
fn model_matches_family(model: &str, prefix: &str) -> bool {
    let Some(head) = model.get(..prefix.len()) else {
        return false;
    };
    if !head.eq_ignore_ascii_case(prefix) {
        return false;
    }
    let rest = &model[prefix.len()..];
    rest.is_empty() || rest.starts_with('-')
}

/// Model-aware conservative image token bound for OpenAI Chat and Responses.
///
/// Accounts for OpenAI's documented vision multipliers (`gpt-4o-mini` ~33.33×,
/// patch-based `gpt-4.1-mini` / `gpt-4.1-nano` / `o4-mini`, and standard tile
/// models).
///
/// # Errors
/// Returns [`ContextAccountingError::Unsupported`] for unrecognized model names
/// so unknown multipliers are never silently undercounted.
fn openai_image_tokens(
    dialect: &str,
    model: &str,
    detail: Option<&str>,
) -> Result<u64, ContextAccountingError> {
    let normalized = normalize_model_name(model);
    let is_low = detail.is_some_and(|d| d.eq_ignore_ascii_case("low"));

    if model_matches_family(normalized, "gpt-4o-mini") {
        return Ok(if is_low {
            OPENAI_GPT4O_MINI_IMAGE_LOW_DETAIL_TOKENS
        } else {
            OPENAI_GPT4O_MINI_IMAGE_CONSERVATIVE_TOKENS
        });
    }
    if model_matches_family(normalized, "gpt-4.1-mini")
        || model_matches_family(normalized, "gpt-5-mini")
        || model_matches_family(normalized, "gpt-6-mini")
    {
        return Ok(OPENAI_GPT41_MINI_IMAGE_CONSERVATIVE_TOKENS);
    }
    if model_matches_family(normalized, "gpt-4.1-nano")
        || model_matches_family(normalized, "gpt-5-nano")
        || model_matches_family(normalized, "gpt-6-nano")
    {
        return Ok(OPENAI_GPT41_NANO_IMAGE_CONSERVATIVE_TOKENS);
    }
    if model_matches_family(normalized, "o4-mini") {
        return Ok(OPENAI_O4_MINI_IMAGE_CONSERVATIVE_TOKENS);
    }
    if model_matches_family(normalized, "gpt-4o")
        || model_matches_family(normalized, "chatgpt-4o")
        || model_matches_family(normalized, "gpt-4.1")
        || model_matches_family(normalized, "gpt-5")
        || model_matches_family(normalized, "gpt-6")
        || model_matches_family(normalized, "o1")
        || model_matches_family(normalized, "o3")
        || model_matches_family(normalized, "gpt-4-turbo")
        || model_matches_family(normalized, "gpt-4-vision")
    {
        return Ok(if is_low {
            OPENAI_IMAGE_LOW_DETAIL_TOKENS
        } else {
            OPENAI_IMAGE_CONSERVATIVE_TOKENS
        });
    }

    Err(ContextAccountingError::unsupported(
        dialect,
        format!("image token bound is unknown for unrecognized OpenAI model '{model}'"),
    ))
}

/// Returns whether `normalized` names an explicitly known legacy Anthropic
/// Claude model family (`<= 4.6`) whose documented vision token ceiling is
/// [`ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS`] (1,600 tokens).
///
/// Claude 4.7+, Claude 5+, and any unversioned or unrecognized `claude-*`
/// identifiers return `false` so they conservatively receive
/// [`ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS`] (4,784 tokens).
fn is_legacy_anthropic_image_model(normalized: &str) -> bool {
    const LEGACY_PREFIXES: &[&str] = &[
        "claude-3",
        "claude-opus-4-0",
        "claude-opus-4-1",
        "claude-opus-4-5",
        "claude-opus-4-6",
        "claude-opus-4-20250514",
        "claude-sonnet-4-0",
        "claude-sonnet-4-5",
        "claude-sonnet-4-6",
        "claude-sonnet-4-20250514",
        "claude-haiku-4-5",
        "claude-haiku-4-6",
    ];
    LEGACY_PREFIXES
        .iter()
        .any(|prefix| model_matches_family(normalized, prefix))
}

/// Model-aware conservative image token bound for Anthropic Messages.
///
/// Uses [`ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS`] (1,600) only for explicitly
/// known legacy Claude `<= 4.6` families and
/// [`ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS`] (4,784) for Claude 4.7+,
/// newer, or unversioned `claude-*` models.
///
/// # Errors
/// Returns [`ContextAccountingError::Unsupported`] for non-image MIME types or
/// unrecognized non-Claude model names rather than guessing a token bound.
fn anthropic_image_tokens(
    dialect: &str,
    model: &str,
    media_type: Option<&str>,
) -> Result<u64, ContextAccountingError> {
    if let Some(mime) = media_type
        && !is_image_mime_type(mime)
    {
        return Err(ContextAccountingError::unsupported(
            dialect,
            format!("image block with non-image media_type '{mime}' cannot be bounded locally"),
        ));
    }
    let normalized = normalize_model_name(model);
    if normalized
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("claude-"))
    {
        if is_legacy_anthropic_image_model(normalized) {
            Ok(ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS)
        } else {
            Ok(ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS)
        }
    } else {
        Err(ContextAccountingError::unsupported(
            dialect,
            format!("image token bound is unknown for unrecognized Anthropic model '{model}'"),
        ))
    }
}

/// Whether `mime_type` names an image media type (`image/*`).
fn is_image_mime_type(mime_type: &str) -> bool {
    mime_type
        .trim()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
}

/// Computes a conservative input-token bound for an OpenAI Chat Completions
/// request, including messages, tools, tool choice, and response format.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for audio/file payloads or
/// images on unrecognized models.
fn count_openai_chat_input(request: &OpenAiChatRequest) -> Result<u64, ContextAccountingError> {
    let mut total: u64 = 3; // assistant reply priming

    for message in &request.messages {
        total = total.saturating_add(count_openai_chat_message(message, &request.model)?);
    }
    if let Some(tools) = &request.tools
        && !tools.is_empty()
    {
        total = tools.iter().fold(total.saturating_add(8), |acc, tool| {
            acc.saturating_add(openai_chat_tool_tokens(tool))
        });
    }
    if let Some(choice) = &request.tool_choice {
        total = total
            .saturating_add(4)
            .saturating_add(openai_chat_tool_choice_tokens(choice));
    }
    match &request.response_format {
        None | Some(OpenAiResponseFormat::Text) => {}
        Some(OpenAiResponseFormat::JsonObject) => total = total.saturating_add(4),
        Some(OpenAiResponseFormat::JsonSchema { json_schema }) => {
            total = total.saturating_add(openai_declaration_tokens(
                &json_schema.name,
                json_schema.description.as_deref(),
                json_schema.schema.as_deref(),
            ));
        }
    }

    Ok(total)
}

/// Computes a conservative input-token bound for one Chat Completions message,
/// including its content parts, tool calls, and annotations.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for audio/file payloads or
/// images on unrecognized models.
fn count_openai_chat_message(
    message: &OpenAiChatMessage,
    model: &str,
) -> Result<u64, ContextAccountingError> {
    const DIALECT: &str = "open_ai_chat_completion";
    let mut total = 4u64.saturating_add(conservative_text_tokens(&message.role));
    if let Some(name) = &message.name {
        total = total
            .saturating_add(1)
            .saturating_add(conservative_text_tokens(name));
    }
    if let Some(tool_call_id) = &message.tool_call_id {
        total = total
            .saturating_add(1)
            .saturating_add(conservative_text_tokens(tool_call_id));
    }
    if let Some(refusal) = &message.refusal {
        total = total.saturating_add(conservative_text_tokens(refusal));
    }
    if message.audio.is_some() {
        return Err(ContextAccountingError::unsupported(
            DIALECT,
            "message audio payloads cannot be bounded locally without duration metadata",
        ));
    }
    if let Some(content) = &message.content {
        match content {
            OpenAiMessageContent::Text(text) => {
                total = total.saturating_add(conservative_text_tokens(text));
            }
            OpenAiMessageContent::Parts(parts) => {
                for part in parts {
                    match part {
                        OpenAiContentPart::Text { text } => {
                            total = total.saturating_add(conservative_text_tokens(text));
                        }
                        OpenAiContentPart::ImageUrl { image_url } => {
                            total = total.saturating_add(openai_image_tokens(
                                DIALECT,
                                model,
                                image_url.detail.as_deref(),
                            )?);
                        }
                        OpenAiContentPart::InputAudio { .. } => {
                            return Err(ContextAccountingError::unsupported(
                                DIALECT,
                                "input_audio parts cannot be bounded locally without duration metadata",
                            ));
                        }
                        OpenAiContentPart::File { .. } => {
                            return Err(ContextAccountingError::unsupported(
                                DIALECT,
                                "file parts cannot be bounded locally without provider token counting",
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some(tool_calls) = &message.tool_calls {
        for call in tool_calls {
            total = total
                .saturating_add(6)
                .saturating_add(conservative_text_tokens(&call.id))
                .saturating_add(conservative_text_tokens(&call.kind))
                .saturating_add(conservative_text_tokens(&call.function.name))
                .saturating_add(conservative_text_tokens(&call.function.arguments));
        }
    }
    for annotation in &message.annotations {
        total = total
            .saturating_add(2)
            .saturating_add(conservative_text_tokens(&annotation.url_citation.url))
            .saturating_add(conservative_text_tokens(&annotation.url_citation.title));
    }

    Ok(total)
}

/// Conservative token bound for one Chat Completions tool declaration.
fn openai_chat_tool_tokens(tool: &OpenAiTool) -> u64 {
    match tool {
        OpenAiTool::Function { function } => openai_declaration_tokens(
            &function.name,
            function.description.as_deref(),
            function.parameters.as_ref(),
        ),
        OpenAiTool::Custom { custom } => {
            let declared =
                openai_declaration_tokens(&custom.name, custom.description.as_deref(), None);
            match &custom.format {
                Some(OpenAiCustomToolFormat::Grammar { grammar }) => {
                    declared.saturating_add(grammar_tokens(&grammar.definition))
                }
                _ => declared,
            }
        }
    }
}

/// Conservative token bound for the member a Chat Completions tool choice names.
fn openai_chat_tool_choice_tokens(choice: &OpenAiChatToolChoice) -> u64 {
    match choice {
        OpenAiChatToolChoice::Mode(_) => 1,
        OpenAiChatToolChoice::Function(named) => conservative_text_tokens(&named.function.name),
        OpenAiChatToolChoice::Custom(named) => conservative_text_tokens(&named.custom.name),
        OpenAiChatToolChoice::Allowed(allowed) => {
            allowed.allowed_tools.tools.iter().fold(0, |acc, tool| {
                acc.saturating_add(conservative_json_map_tokens(tool))
            })
        }
    }
}

/// Conservative token bound for a named `OpenAI` declaration with an optional
/// JSON Schema: a tool of either dialect, or a structured-output format.
fn openai_declaration_tokens(
    name: &str,
    description: Option<&str>,
    schema: Option<&Map<String, Value>>,
) -> u64 {
    8u64.saturating_add(conservative_text_tokens(name))
        .saturating_add(description.map_or(0, conservative_text_tokens))
        .saturating_add(schema.map_or(0, conservative_json_map_tokens))
}

/// Conservative token bound for a custom tool's grammar `definition`.
fn grammar_tokens(definition: &str) -> u64 {
    4u64.saturating_add(conservative_text_tokens(definition))
}

/// Computes a conservative input-token bound for OpenAI Responses content parts.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for `input_file` parts or
/// images on unrecognized models.
fn count_openai_responses_parts(
    parts: &[OpenAiResponseContentPart],
    model: &str,
) -> Result<u64, ContextAccountingError> {
    const DIALECT: &str = "open_ai_responses";
    let mut total: u64 = 0;
    for part in parts {
        match part {
            OpenAiResponseContentPart::InputText { text }
            | OpenAiResponseContentPart::OutputText { text } => {
                total = total.saturating_add(conservative_text_tokens(text));
            }
            OpenAiResponseContentPart::InputImage { detail, .. } => {
                total =
                    total.saturating_add(openai_image_tokens(DIALECT, model, detail.as_deref())?);
            }
            OpenAiResponseContentPart::InputFile { .. } => {
                return Err(ContextAccountingError::unsupported(
                    DIALECT,
                    "input_file content parts cannot be bounded locally without provider token counting",
                ));
            }
        }
    }
    Ok(total)
}

/// Computes a conservative input-token bound for an OpenAI Responses request,
/// including instructions, input items, tools, tool choice, and response schema.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for `input_file` items or
/// images on unrecognized models.
fn count_openai_responses_input(
    request: &OpenAiResponsesRequest,
) -> Result<u64, ContextAccountingError> {
    let mut total: u64 = 3; // assistant reply priming

    if let Some(instructions) = &request.instructions {
        total = total
            .saturating_add(4)
            .saturating_add(conservative_text_tokens(instructions));
    }

    for item in request.input.items().iter() {
        total = total.saturating_add(count_openai_responses_item(item, &request.model)?);
    }
    if let Some(tools) = &request.tools
        && !tools.is_empty()
    {
        total = tools.iter().fold(total.saturating_add(8), |acc, tool| {
            acc.saturating_add(openai_responses_tool_tokens(tool))
        });
    }
    if let Some(choice) = &request.tool_choice {
        total = total
            .saturating_add(4)
            .saturating_add(openai_responses_tool_choice_tokens(choice));
    }
    match request.text.as_ref().and_then(|text| text.format.as_ref()) {
        None | Some(OpenAiTextResponseFormat::Text) => {}
        Some(OpenAiTextResponseFormat::JsonObject) => total = total.saturating_add(4),
        Some(OpenAiTextResponseFormat::JsonSchema {
            name,
            description,
            schema,
            ..
        }) => {
            total = total.saturating_add(openai_declaration_tokens(
                name,
                description.as_deref(),
                schema.as_deref(),
            ));
        }
    }

    Ok(total)
}

/// Computes a conservative input-token bound for one OpenAI Responses input
/// item.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for `input_file` items or
/// images on unrecognized models.
fn count_openai_responses_item(
    item: &OpenAiResponseItem,
    model: &str,
) -> Result<u64, ContextAccountingError> {
    const DIALECT: &str = "open_ai_responses";
    let mut total: u64 = 0;
    match item {
        OpenAiResponseItem::Message { role, content } => {
            total = total
                .saturating_add(4)
                .saturating_add(conservative_text_tokens(role))
                .saturating_add(count_openai_responses_parts(content, model)?);
        }
        OpenAiResponseItem::FunctionCall {
            call_id,
            name,
            namespace,
            arguments,
        } => {
            total = total
                .saturating_add(6)
                .saturating_add(conservative_text_tokens(call_id))
                .saturating_add(conservative_text_tokens(name))
                .saturating_add(namespace.as_deref().map_or(0, conservative_text_tokens))
                .saturating_add(conservative_text_tokens(arguments));
        }
        OpenAiResponseItem::FunctionCallOutput { call_id, output } => {
            total = total
                .saturating_add(6)
                .saturating_add(conservative_text_tokens(call_id));
            match output {
                OpenAiFunctionCallOutput::Text(text) => {
                    total = total.saturating_add(conservative_text_tokens(text));
                }
                OpenAiFunctionCallOutput::Parts(parts) => {
                    total = total.saturating_add(count_openai_responses_parts(parts, model)?);
                }
            }
        }
        OpenAiResponseItem::Reasoning {
            id,
            summary,
            encrypted_content,
        } => {
            total = total.saturating_add(4);
            if let Some(id) = id {
                total = total.saturating_add(conservative_text_tokens(id));
            }
            for part in summary {
                match part {
                    OpenAiReasoningSummaryPart::SummaryText { text } => {
                        total = total.saturating_add(conservative_text_tokens(text));
                    }
                }
            }
            if let Some(enc) = encrypted_content {
                total = total.saturating_add(conservative_opaque_blob_tokens(enc));
            }
        }
        OpenAiResponseItem::Compaction {
            id,
            encrypted_content,
        } => {
            total = total
                .saturating_add(4)
                .saturating_add(conservative_opaque_blob_tokens(encrypted_content));
            if let Some(id) = id {
                total = total.saturating_add(conservative_text_tokens(id));
            }
        }
        OpenAiResponseItem::InputImage { detail, .. } => {
            total = total.saturating_add(openai_image_tokens(DIALECT, model, detail.as_deref())?);
        }
        OpenAiResponseItem::InputFile { .. } => {
            return Err(ContextAccountingError::unsupported(
                DIALECT,
                "input_file items cannot be bounded locally without provider token counting",
            ));
        }
    }

    Ok(total)
}

/// Conservative token bound for one Responses tool declaration, read in place.
/// A namespace costs its own declaration plus each member function's.
fn openai_responses_tool_tokens(tool: &OpenAiResponsesTool) -> u64 {
    match tool {
        OpenAiResponsesTool::Function(function) => openai_responses_function_tokens(function),
        OpenAiResponsesTool::Namespace {
            name,
            description,
            tools,
        } => tools.iter().fold(
            openai_declaration_tokens(name, Some(description), None),
            |acc, OpenAiResponsesNamespaceTool::Function(function)| {
                acc.saturating_add(openai_responses_function_tokens(function))
            },
        ),
        OpenAiResponsesTool::Custom {
            name,
            description,
            format,
        } => {
            let declared = openai_declaration_tokens(name, description.as_deref(), None);
            match format {
                Some(OpenAiResponsesCustomToolFormat::Grammar { grammar }) => {
                    declared.saturating_add(grammar_tokens(&grammar.definition))
                }
                _ => declared,
            }
        }
        OpenAiResponsesTool::WebSearchPreview {}
        | OpenAiResponsesTool::CodeInterpreter {}
        | OpenAiResponsesTool::ImageGeneration {} => 32,
        OpenAiResponsesTool::FileSearch { vector_store_ids } => {
            vector_store_ids.iter().fold(32, |acc, id| {
                acc.saturating_add(conservative_text_tokens(id))
            })
        }
        OpenAiResponsesTool::Mcp {
            server_label,
            server_url,
            allowed_tools,
        } => allowed_tools.iter().flatten().fold(
            32u64
                .saturating_add(conservative_text_tokens(server_label))
                .saturating_add(conservative_text_tokens(server_url)),
            |acc, name| acc.saturating_add(conservative_text_tokens(name)),
        ),
    }
}

/// Conservative token bound for one Responses function declaration.
fn openai_responses_function_tokens(function: &OpenAiResponsesFunctionTool) -> u64 {
    openai_declaration_tokens(
        &function.name,
        function.description.as_deref(),
        function.parameters.as_ref(),
    )
}

/// Conservative token bound for the member a Responses tool choice names.
fn openai_responses_tool_choice_tokens(choice: &OpenAiResponsesToolChoice) -> u64 {
    match choice {
        OpenAiResponsesToolChoice::Mode(_)
        | OpenAiResponsesToolChoice::Hosted(_)
        | OpenAiResponsesToolChoice::ApplyPatch(_)
        | OpenAiResponsesToolChoice::Shell(_) => 2,
        OpenAiResponsesToolChoice::Function(func) => conservative_text_tokens(&func.name),
        OpenAiResponsesToolChoice::Custom(custom) => conservative_text_tokens(&custom.name),
        OpenAiResponsesToolChoice::Mcp(mcp) => conservative_text_tokens(&mcp.server_label)
            .saturating_add(mcp.name.as_deref().map_or(0, conservative_text_tokens)),
        OpenAiResponsesToolChoice::Allowed(allowed) => allowed.tools.iter().fold(0, |acc, tool| {
            acc.saturating_add(conservative_json_map_tokens(tool))
        }),
    }
}

/// Computes a conservative input-token bound for Anthropic content blocks.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for remote/binary documents,
/// `file_id` images, non-image MIME types, or images on unrecognized models.
fn count_anthropic_blocks(
    blocks: &[AnthropicContentBlock],
    model: &str,
) -> Result<u64, ContextAccountingError> {
    const DIALECT: &str = "anthropic_message";
    let mut total: u64 = 0;

    for block in blocks {
        match block {
            AnthropicContentBlock::Text { text, .. } => {
                total = total.saturating_add(conservative_text_tokens(text));
            }
            AnthropicContentBlock::Image { source, .. } => match source {
                AnthropicImageSource::Base64 { media_type, .. } => {
                    total = total.saturating_add(anthropic_image_tokens(
                        DIALECT,
                        model,
                        Some(media_type.as_str()),
                    )?);
                }
                AnthropicImageSource::Url { .. } => {
                    total = total.saturating_add(anthropic_image_tokens(DIALECT, model, None)?);
                }
                AnthropicImageSource::FileId { .. } => {
                    return Err(ContextAccountingError::unsupported(
                        DIALECT,
                        "file_id image blocks cannot be bounded locally without provider token counting",
                    ));
                }
            },
            AnthropicContentBlock::Document {
                source,
                title,
                context,
                ..
            } => {
                total = total.saturating_add(4);
                if let Some(title) = title {
                    total = total.saturating_add(conservative_text_tokens(title));
                }
                if let Some(context) = context {
                    total = total.saturating_add(conservative_text_tokens(context));
                }
                total = total.saturating_add(count_anthropic_document(source, model)?);
            }
            AnthropicContentBlock::Thinking { thinking, .. } => {
                total = total
                    .saturating_add(4)
                    .saturating_add(conservative_text_tokens(thinking));
            }
            AnthropicContentBlock::RedactedThinking { data } => {
                total = total
                    .saturating_add(4)
                    .saturating_add(conservative_opaque_blob_tokens(data));
            }
            AnthropicContentBlock::ToolUse { id, name, input } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(id))
                    .saturating_add(conservative_text_tokens(name))
                    .saturating_add(conservative_json_tokens(input));
            }
            AnthropicContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(tool_use_id));
                match content {
                    AnthropicToolResultContent::Text(text) => {
                        total = total.saturating_add(conservative_text_tokens(text));
                    }
                    AnthropicToolResultContent::Blocks(nested) => {
                        total = total.saturating_add(count_anthropic_blocks(nested, model)?);
                    }
                }
            }
            AnthropicContentBlock::Compaction {
                content,
                encrypted_content,
            } => {
                total = total.saturating_add(4);
                if let Some(content) = content {
                    total = total.saturating_add(conservative_text_tokens(content));
                }
                if let Some(enc) = encrypted_content {
                    total = total.saturating_add(conservative_opaque_blob_tokens(enc));
                }
            }
        }
    }

    Ok(total)
}

/// Computes a conservative input-token bound for an Anthropic document's source.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for remote or binary
/// documents, and as [`count_anthropic_blocks`] does for nested content.
fn count_anthropic_document(
    source: &AnthropicDocumentSource,
    model: &str,
) -> Result<u64, ContextAccountingError> {
    match source {
        AnthropicDocumentSource::Text { data, .. } => Ok(conservative_text_tokens(data)),
        AnthropicDocumentSource::Content { content } => count_anthropic_blocks(content, model),
        AnthropicDocumentSource::Base64 { .. }
        | AnthropicDocumentSource::Url { .. }
        | AnthropicDocumentSource::FileId { .. } => Err(ContextAccountingError::unsupported(
            "anthropic_message",
            "binary or remote document blocks cannot be bounded locally without provider token counting",
        )),
    }
}

/// Computes a conservative input-token bound for an Anthropic Messages request.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] when any content block
/// cannot be bounded locally.
fn count_anthropic_input(
    request: &AnthropicMessagesRequest,
) -> Result<u64, ContextAccountingError> {
    let mut total: u64 = 4;

    if let Some(system) = &request.system {
        total = total.saturating_add(4);
        match system {
            AnthropicSystem::Text(text) => {
                total = total.saturating_add(conservative_text_tokens(text));
            }
            AnthropicSystem::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        AnthropicSystemBlock::Text { text, .. } => {
                            total = total.saturating_add(conservative_text_tokens(text));
                        }
                    }
                }
            }
        }
    }

    for message in &request.messages {
        total = total
            .saturating_add(4)
            .saturating_add(conservative_text_tokens(&message.role))
            .saturating_add(count_anthropic_blocks(&message.content, &request.model)?);
    }

    if let Some(tools) = &request.tools
        && !tools.is_empty()
    {
        total = total.saturating_add(8);
        for tool in tools {
            total = total
                .saturating_add(8)
                .saturating_add(conservative_text_tokens(&tool.name))
                .saturating_add(conservative_json_tokens(&tool.input_schema));
            if let Some(desc) = &tool.description {
                total = total.saturating_add(conservative_text_tokens(desc));
            }
        }
    }

    if let Some(tool_choice) = &request.tool_choice {
        total = total
            .saturating_add(4)
            .saturating_add(conservative_json_tokens(tool_choice));
    }

    if let Some(output_config) = &request.output_config {
        match &output_config.format {
            AnthropicOutputFormat::JsonSchema { schema } => {
                total = total
                    .saturating_add(8)
                    .saturating_add(conservative_json_tokens(schema));
            }
        }
    }

    Ok(total)
}

/// Computes a conservative input-token bound for one Gemini `GoogleContent` item.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] for non-image inline or
/// file media payloads.
fn count_google_content(content: &GoogleContent) -> Result<u64, ContextAccountingError> {
    const DIALECT: &str = "gemini_generate_content";
    let mut total = 4u64.saturating_add(conservative_text_tokens(&content.role));

    for part in &content.parts {
        match part {
            GooglePart::Text { text } | GooglePart::Thought { text, .. } => {
                total = total.saturating_add(conservative_text_tokens(text));
            }
            GooglePart::InlineData { inline_data } => {
                if is_image_mime_type(&inline_data.mime_type) {
                    total = total.saturating_add(GEMINI_IMAGE_CONSERVATIVE_TOKENS);
                } else {
                    return Err(ContextAccountingError::unsupported(
                        DIALECT,
                        format!(
                            "inline_data with mime_type '{}' cannot be bounded locally",
                            inline_data.mime_type
                        ),
                    ));
                }
            }
            GooglePart::FileData { file_data } => {
                if is_image_mime_type(&file_data.mime_type) {
                    total = total.saturating_add(GEMINI_IMAGE_CONSERVATIVE_TOKENS);
                } else {
                    return Err(ContextAccountingError::unsupported(
                        DIALECT,
                        format!(
                            "file_data with mime_type '{}' cannot be bounded locally",
                            file_data.mime_type
                        ),
                    ));
                }
            }
            GooglePart::FunctionCall { function_call, .. } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(&function_call.name))
                    .saturating_add(conservative_json_tokens(&function_call.args));
            }
            GooglePart::FunctionResponse { function_response } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(&function_response.name))
                    .saturating_add(conservative_json_tokens(&function_response.response));
            }
            GooglePart::ExecutableCode { executable_code } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(&executable_code.language))
                    .saturating_add(conservative_text_tokens(&executable_code.code));
            }
            GooglePart::CodeExecutionResult {
                code_execution_result,
            } => {
                total = total
                    .saturating_add(6)
                    .saturating_add(conservative_text_tokens(&code_execution_result.outcome))
                    .saturating_add(conservative_text_tokens(&code_execution_result.output));
            }
        }
    }

    Ok(total)
}

/// Computes a conservative input-token bound for one Gemini tool declaration.
fn count_google_tool(tool: &GoogleTool) -> u64 {
    let mut total: u64 = 0;
    if let Some(declarations) = &tool.function_declarations {
        for decl in declarations {
            total = total
                .saturating_add(8)
                .saturating_add(conservative_text_tokens(&decl.name));
            if let Some(desc) = &decl.description {
                total = total.saturating_add(conservative_text_tokens(desc));
            }
            if let Some(schema) = decl.parameter_schema() {
                total = total.saturating_add(conservative_json_tokens(schema));
            }
        }
    }
    for extra in [
        &tool.google_search,
        &tool.google_search_retrieval,
        &tool.code_execution,
        &tool.url_context,
    ]
    .into_iter()
    .flatten()
    {
        total = total
            .saturating_add(8)
            .saturating_add(conservative_json_tokens(extra));
    }
    total
}

/// Computes a conservative input-token bound for a Gemini or Vertex
/// GenerateContent request.
///
/// # Errors
///
/// Returns [`ContextAccountingError::Unsupported`] when any content part
/// carries media that cannot be bounded locally.
fn count_google_input(
    request: &GoogleGenerateContentRequest,
) -> Result<u64, ContextAccountingError> {
    let mut total: u64 = 4;

    if let Some(system_instruction) = &request.system_instruction {
        total = total.saturating_add(count_google_content(system_instruction)?);
    }

    for content in &request.contents {
        total = total.saturating_add(count_google_content(content)?);
    }

    if let Some(tools) = &request.tools
        && !tools.is_empty()
    {
        total = total.saturating_add(8);
        for tool in tools {
            total = total.saturating_add(count_google_tool(tool));
        }
    }

    if let Some(tool_config) = &request.tool_config {
        total = total
            .saturating_add(4)
            .saturating_add(conservative_text_tokens(
                &tool_config.function_calling_config.mode,
            ));
        if let Some(allowed) = &tool_config.function_calling_config.allowed_function_names {
            for name in allowed {
                total = total.saturating_add(conservative_text_tokens(name));
            }
        }
    }

    if let Some(gen_cfg) = &request.settings.generation_config {
        if let Some(mime) = &gen_cfg.response_mime_type {
            total = total.saturating_add(conservative_text_tokens(mime));
        }
        if let Some(schema) = &gen_cfg.response_schema {
            total = total
                .saturating_add(8)
                .saturating_add(conservative_json_tokens(schema));
        }
        if let Some(schema) = &gen_cfg.response_json_schema {
            total = total
                .saturating_add(8)
                .saturating_add(conservative_json_tokens(schema));
        }
    }

    Ok(total)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use skald_spec::wire::anthropic_messages::AnthropicMessagesRequest;
    use skald_spec::wire::google_embeddings::GoogleBatchEmbedRequest;
    use skald_spec::wire::google_generate::GoogleGenerateContentRequest;
    use skald_spec::wire::openai_chat::OpenAiChatRequest;
    use skald_spec::wire::openai_embeddings::OpenAiEmbeddingsRequest;
    use skald_spec::wire::openai_responses::OpenAiResponsesRequest;
    use skald_spec::{
        AccountingMethod, ContextAccountingError, DEFAULT_RESERVED_OUTPUT_TOKENS, ProviderName,
        ProviderRequest, extract_reserved_output_tokens,
    };

    use super::{
        ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS, ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS,
        GEMINI_IMAGE_CONSERVATIVE_TOKENS, OPENAI_GPT4O_MINI_IMAGE_CONSERVATIVE_TOKENS,
        OPENAI_GPT4O_MINI_IMAGE_LOW_DETAIL_TOKENS, OPENAI_GPT41_MINI_IMAGE_CONSERVATIVE_TOKENS,
        OPENAI_GPT41_NANO_IMAGE_CONSERVATIVE_TOKENS, OPENAI_IMAGE_CONSERVATIVE_TOKENS,
        OPENAI_IMAGE_LOW_DETAIL_TOKENS, OPENAI_O4_MINI_IMAGE_CONSERVATIVE_TOKENS,
        calculate_request_context_usage, calculate_request_input_tokens,
    };

    /// OpenAI Chat Completions accounts for system instructions, history, tool
    /// calls/results, exposed tool schemas, image media bounds (not base64/URL
    /// character counts), response schema, and `max_completion_tokens` / `max_tokens`.
    #[test]
    fn openai_chat_accounts_for_full_prepared_request_and_image_bounds() {
        let base_req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [
                {"role": "system", "content": "Verify evidence carefully."},
                {"role": "user", "content": "Inspect run A"}
            ]
        }))
        .expect("base chat request decodes");
        let base_usage = calculate_request_context_usage(&ProviderRequest::OpenAiChatCompletion(
            base_req.clone(),
        ))
        .expect("base chat request accounts");
        assert_eq!(base_usage.accounting_method, AccountingMethod::Conservative);
        assert_eq!(
            base_usage.reserved_output_tokens,
            DEFAULT_RESERVED_OUTPUT_TOKENS
        );

        let full_req: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "max_completion_tokens": 1024,
            "messages": [
                {"role": "system", "content": "Verify evidence carefully."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Inspect run A"},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "high"}}
                ]},
                {"role": "assistant", "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "describe_tool", "arguments": "{\"tool\":\"read_artifact\"}"}
                }]},
                {"role": "tool", "tool_call_id": "call_1", "content": "{\"schema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"}}}}"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "describe_tool",
                    "description": "Inspect one tool schema",
                    "parameters": {"type": "object", "properties": {"tool": {"type": "string"}}}
                }
            }],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "verdict",
                    "schema": {"type": "object", "properties": {"passed": {"type": "boolean"}}}
                }
            }
        }))
        .expect("full chat request decodes");

        let full_usage = calculate_request_context_usage(&ProviderRequest::OpenAiChatCompletion(
            full_req.clone(),
        ))
        .expect("full chat request accounts");
        assert_eq!(full_usage.reserved_output_tokens, 1024);
        assert!(
            full_usage.input_tokens >= base_usage.input_tokens + OPENAI_IMAGE_CONSERVATIVE_TOKENS,
            "high-detail image + tools + history + response schema must exceed base + image ceiling"
        );

        // Replacing a short URL with a huge base64 data URI must produce the exact
        // same multimodal image bound (proving no character-based image guessing).
        let mut base64_req = full_req.clone();
        let huge_data_uri = format!("data:image/png;base64,{}", "A".repeat(40_000));
        base64_req.messages[1].content = Some(
            serde_json::from_value(json!([
                {"type": "text", "text": "Inspect run A"},
                {"type": "image_url", "image_url": {"url": huge_data_uri, "detail": "high"}}
            ]))
            .expect("parts decode"),
        );
        let base64_usage =
            calculate_request_context_usage(&ProviderRequest::OpenAiChatCompletion(base64_req))
                .expect("base64 image request accounts");
        assert_eq!(base64_usage.input_tokens, full_usage.input_tokens);

        // Switching image detail to "low" reduces the image bound by (high - low).
        let mut low_req = full_req;
        low_req.messages[1].content = Some(
            serde_json::from_value(json!([
                {"type": "text", "text": "Inspect run A"},
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "low"}}
            ]))
            .expect("parts decode"),
        );
        let low_usage =
            calculate_request_context_usage(&ProviderRequest::OpenAiChatCompletion(low_req))
                .expect("low detail image request accounts");
        assert_eq!(
            full_usage.input_tokens - low_usage.input_tokens,
            OPENAI_IMAGE_CONSERVATIVE_TOKENS - OPENAI_IMAGE_LOW_DETAIL_TOKENS
        );
    }

    /// OpenAI Responses accounts for instructions, messages, function calls and
    /// outputs, reasoning and compaction items, images, tools, response schema,
    /// and `max_output_tokens`.
    #[test]
    fn openai_responses_accounts_for_full_request_including_compaction_items() {
        let req: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "max_output_tokens": 2048,
            "instructions": "Answer strictly from inspected evidence.",
            "input": [
                {"type": "compaction", "id": "cmp_1", "encrypted_content": "opaque-state-blob"},
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "Check chart"},
                    {"type": "input_image", "image_url": "https://example.com/chart.png", "detail": "low"}
                ]},
                {"type": "reasoning", "id": "rs_1", "summary": [{"type": "summary_text", "text": "Examined chart."}], "encrypted_content": "enc-reason"},
                {"type": "function_call", "call_id": "call_1", "name": "invoke_tool", "arguments": "{\"tool\":\"read_table\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": [{"type": "input_text", "text": "{\"rows\":[[1,2]]}"}]}
            ],
            "tools": [{"type": "function", "name": "invoke_tool", "description": "Invoke tool", "parameters": {"type": "object"}}],
            "text": {"format": {"type": "json_schema", "name": "verdict", "schema": {"type": "object"}}}
        }))
        .expect("responses request decodes");

        let usage = calculate_request_context_usage(&ProviderRequest::OpenAiResponses(req.clone()))
            .expect("responses request accounts");
        assert_eq!(usage.reserved_output_tokens, 2048);
        assert_eq!(usage.accounting_method, AccountingMethod::Conservative);
        assert!(usage.input_tokens > OPENAI_IMAGE_LOW_DETAIL_TOKENS);

        // Removing tools and response schema must strictly reduce the input count.
        let mut stripped = req;
        stripped.tools = None;
        stripped.text = None;
        let stripped_usage =
            calculate_request_context_usage(&ProviderRequest::OpenAiResponses(stripped))
                .expect("stripped responses request accounts");
        assert!(stripped_usage.input_tokens < usage.input_tokens);
    }

    /// A namespace is never free: it costs what its functions cost when declared
    /// alone, plus itself, and a call costs its namespace too.
    #[test]
    fn openai_responses_accounts_for_namespace_contents() {
        let count = |tools: serde_json::Value, call: serde_json::Value| {
            let request: OpenAiResponsesRequest = serde_json::from_value(json!({
                "model": "openai/gpt-5.4",
                "input": [call],
                "tools": tools
            }))
            .expect("responses request decodes");
            calculate_request_input_tokens(&ProviderRequest::OpenAiResponses(request))
                .expect("responses request accounts")
                .input_tokens
        };
        let functions = json!([
            {"type": "function", "name": "lookup", "description": "Find.", "parameters": {"type": "object", "properties": {"id": {"type": "string"}}}},
            {"type": "function", "name": "update", "parameters": {"type": "object"}}
        ]);
        let namespace = json!([{"type": "namespace", "name": "crm", "description": "Customer records.", "tools": functions}]);
        let ordinary =
            json!({"type": "function_call", "call_id": "c1", "name": "lookup", "arguments": "{}"});
        let mut namespaced = ordinary.clone();
        namespaced["namespace"] = json!("crm");

        let alone = count(functions, ordinary.clone());
        let grouped = count(namespace.clone(), ordinary);

        assert!(grouped > alone, "{grouped} <= {alone}");
        assert!(count(namespace, namespaced) > grouped);
    }

    /// Anthropic Messages accounts for system blocks, tool_use/tool_result,
    /// compaction blocks, image bounds (independent of base64 size), tools,
    /// output_config JSON schema, and required `max_tokens`.
    #[test]
    fn anthropic_messages_accounts_for_full_request_and_image_bounds() {
        let req: AnthropicMessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 768,
            "system": [{"type": "text", "text": "Verify evidence strictly."}],
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "compaction", "content": "Prior findings for run A"},
                    {"type": "tool_use", "id": "tu_1", "name": "read_artifact", "input": {"path": "plot.png"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": [
                        {"type": "text", "text": "Artifact plot.png loaded"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                    ]}
                ]}
            ],
            "tools": [{"name": "read_artifact", "description": "Read artifact", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}],
            "output_config": {"format": {"type": "json_schema", "schema": {"type": "object", "properties": {"score": {"type": "number"}}}}}
        }))
        .expect("anthropic request decodes");

        let usage =
            calculate_request_context_usage(&ProviderRequest::AnthropicMessage(req.clone()))
                .expect("anthropic request accounts");
        assert_eq!(usage.reserved_output_tokens, 768);
        assert!(usage.input_tokens > ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS);

        // Enlarging the base64 payload must not alter the conservative image bound.
        let mut larger_image = req;
        larger_image.messages[1].content = vec![
            serde_json::from_value(json!({
                "type": "tool_result",
                "tool_use_id": "tu_1",
                "content": [
                    {"type": "text", "text": "Artifact plot.png loaded"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "B".repeat(50_000)}}
                ]
            }))
            .expect("tool_result decodes"),
        ];
        let larger_usage =
            calculate_request_context_usage(&ProviderRequest::AnthropicMessage(larger_image))
                .expect("larger base64 anthropic request accounts");
        assert_eq!(larger_usage.input_tokens, usage.input_tokens);
    }

    /// Gemini / Vertex GenerateContent accounts for system_instruction,
    /// contents, function_call/function_response, inline/file image bounds,
    /// function declarations, response_json_schema, and `max_output_tokens`.
    #[test]
    fn gemini_generate_content_accounts_for_full_request_and_image_bounds() {
        let req: GoogleGenerateContentRequest = serde_json::from_value(json!({
            "system_instruction": {"parts": [{"text": "Verify evidence strictly."}]},
            "contents": [
                {"role": "user", "parts": [
                    {"text": "Inspect run A"},
                    {"inline_data": {"mime_type": "image/png", "data": "abcd"}}
                ]},
                {"role": "model", "parts": [
                    {"function_call": {"name": "read_table", "args": {"page": 1}}}
                ]},
                {"role": "user", "parts": [
                    {"function_response": {"name": "read_table", "response": {"rows": [[1, 2]]}}}
                ]}
            ],
            "tools": [{"function_declarations": [{
                "name": "read_table",
                "description": "Read one page of table rows",
                "parameters_json_schema": {"type": "object", "properties": {"page": {"type": "integer"}}}
            }]}],
            "generation_config": {
                "max_output_tokens": 512,
                "response_mime_type": "application/json",
                "response_json_schema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}
            }
        }))
        .expect("google request decodes");

        let usage =
            calculate_request_context_usage(&ProviderRequest::GeminiGenerateContent(req.clone()))
                .expect("google request accounts");
        assert_eq!(usage.reserved_output_tokens, 512);
        assert!(usage.input_tokens > GEMINI_IMAGE_CONSERVATIVE_TOKENS);

        // Replacing inline image base64 with a much larger base64 string keeps
        // the exact same multimodal image bound.
        let mut larger = req;
        larger.contents[0].parts[1] = serde_json::from_value(json!({
            "inline_data": {"mime_type": "image/png", "data": "Z".repeat(60_000)}
        }))
        .expect("inline_data decodes");
        let larger_usage =
            calculate_request_context_usage(&ProviderRequest::GeminiGenerateContent(larger))
                .expect("larger google image request accounts");
        assert_eq!(larger_usage.input_tokens, usage.input_tokens);
    }

    /// Unsupported dialects fail explicitly with `ContextAccountingError::Unsupported`.
    #[test]
    fn unsupported_dialects_fail_explicitly() {
        let embeddings: OpenAiEmbeddingsRequest =
            serde_json::from_value(json!({"model": "text-embedding-3-small", "input": "hello"}))
                .expect("embeddings decodes");
        let google_embed: GoogleBatchEmbedRequest = serde_json::from_value(json!({
            "requests": [{"model": "models/text-embedding-004", "content": {"parts": [{"text": "hi"}]}}]
        }))
        .expect("google batch embed decodes");

        let unsupported = [
            (
                ProviderRequest::RawV1 {
                    provider: ProviderName::OpenAi,
                    body: json!({"prompt": "hi"}),
                },
                "raw_v1",
            ),
            (
                ProviderRequest::OpenAiEmbeddings(embeddings),
                "open_ai_embeddings",
            ),
            (
                ProviderRequest::GoogleBatchEmbed(google_embed),
                "google_batch_embed",
            ),
            (
                ProviderRequest::VertexPredict(
                    serde_json::from_value(json!({"instances": [{"content": "embed this"}]}))
                        .expect("vertex predict decodes"),
                ),
                "vertex_predict",
            ),
            (
                ProviderRequest::JevSystemOne(
                    serde_json::from_value(json!({
                        "model": "jev-latest",
                        "state": "reply",
                        "questions": {"helpful": {"type": "noul", "instructions": "Does it help?"}}
                    }))
                    .expect("jev request decodes"),
                ),
                "jev_system_one",
            ),
            (
                ProviderRequest::GeminiDecisions(
                    serde_json::from_value(json!({
                        "model": "gemini-decision-1",
                        "input": "reply",
                        "questions": {"helpful": {
                            "type": "noul",
                            "instructions": "Does it help?",
                            "criteria": {"true_description": "helps", "false_description": "does not help"}
                        }}
                    }))
                    .expect("gemini decisions decodes"),
                ),
                "gemini_decisions",
            ),
        ];

        for (request, expected_dialect) in unsupported {
            let err = calculate_request_input_tokens(&request)
                .expect_err("unsupported dialect must fail accounting");
            assert!(
                matches!(&err, ContextAccountingError::Unsupported { dialect, .. } if dialect == expected_dialect),
                "unexpected error for {expected_dialect}: {err:?}"
            );
            assert!(extract_reserved_output_tokens(&request).is_err());
        }
    }

    /// Media/content shapes that cannot establish a hard local bound fail
    /// explicitly rather than falling back to character estimates.
    #[test]
    fn unsupported_media_shapes_fail_explicitly() {
        let chat_audio: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o-audio-preview",
            "messages": [{"role": "user", "content": [
                {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}}
            ]}]
        }))
        .expect("chat audio decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::OpenAiChatCompletion(chat_audio)),
            Err(ContextAccountingError::Unsupported { dialect, .. }) if dialect == "open_ai_chat_completion"
        ));

        let responses_file: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "input": [{"type": "input_file", "file_id": "file_123"}]
        }))
        .expect("responses file decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::OpenAiResponses(responses_file)),
            Err(ContextAccountingError::Unsupported { dialect, .. }) if dialect == "open_ai_responses"
        ));

        let anthropic_pdf: AnthropicMessagesRequest = serde_json::from_value(json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 512,
            "messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQ="}}
            ]}]
        }))
        .expect("anthropic pdf decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::AnthropicMessage(anthropic_pdf)),
            Err(ContextAccountingError::Unsupported { dialect, .. }) if dialect == "anthropic_message"
        ));

        let gemini_video: GoogleGenerateContentRequest = serde_json::from_value(json!({
            "contents": [{"role": "user", "parts": [
                {"file_data": {"mime_type": "video/mp4", "file_uri": "gs://bucket/clip.mp4"}}
            ]}]
        }))
        .expect("gemini video decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::GeminiGenerateContent(gemini_video)),
            Err(ContextAccountingError::Unsupported { dialect, .. }) if dialect == "gemini_generate_content"
        ));
    }

    /// Model-aware image accounting applies OpenAI's vision multipliers
    /// (including `gpt-4o-mini` ~33.33× and patch-based mini/nano models) and
    /// strips `<deployment>/` gateway prefixes.
    #[test]
    fn openai_image_accounting_is_model_aware_and_strips_gateway_prefix() {
        let low_mini: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o-mini",
            "max_completion_tokens": 100,
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "low"}}
            ]}]
        }))
        .expect("gpt-4o-mini chat request decodes");
        let low_mini_usage =
            calculate_request_context_usage(&ProviderRequest::OpenAiChatCompletion(low_mini))
                .expect("gpt-4o-mini low detail accounts");
        assert!(
            low_mini_usage.input_tokens >= OPENAI_GPT4O_MINI_IMAGE_LOW_DETAIL_TOKENS,
            "gpt-4o-mini low-detail image must cost at least 2833 tokens, got {}",
            low_mini_usage.input_tokens
        );
        assert!(
            low_mini_usage.total_tokens() > 1_000,
            "gpt-4o-mini low-detail image must exceed a 1000-token budget"
        );

        let prefixed_high_mini: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "prod-gateway/gpt-4o-mini-2024-07-18",
            "max_output_tokens": 256,
            "input": [{"type": "message", "role": "user", "content": [
                {"type": "input_image", "image_url": "https://example.com/a.png", "detail": "high"}
            ]}]
        }))
        .expect("prefixed gpt-4o-mini responses request decodes");
        let high_mini_usage =
            calculate_request_context_usage(&ProviderRequest::OpenAiResponses(prefixed_high_mini))
                .expect("prefixed gpt-4o-mini high detail accounts");
        assert!(
            high_mini_usage.input_tokens >= OPENAI_GPT4O_MINI_IMAGE_CONSERVATIVE_TOKENS,
            "gpt-4o-mini high-detail image must use conservative ceiling >= 48169, got {}",
            high_mini_usage.input_tokens
        );

        for (model, expected_min) in [
            ("gpt-4.1-mini", OPENAI_GPT41_MINI_IMAGE_CONSERVATIVE_TOKENS),
            ("gpt-4.1-nano", OPENAI_GPT41_NANO_IMAGE_CONSERVATIVE_TOKENS),
            ("gpt-6-mini", OPENAI_GPT41_MINI_IMAGE_CONSERVATIVE_TOKENS),
            ("gpt-6-nano", OPENAI_GPT41_NANO_IMAGE_CONSERVATIVE_TOKENS),
            ("gpt-6-luna", OPENAI_IMAGE_LOW_DETAIL_TOKENS),
            (
                "o4-mini-2025-04-16",
                OPENAI_O4_MINI_IMAGE_CONSERVATIVE_TOKENS,
            ),
        ] {
            let req: OpenAiChatRequest = serde_json::from_value(json!({
                "model": model,
                "messages": [{"role": "user", "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "low"}}
                ]}]
            }))
            .expect("patch model request decodes");
            let count = calculate_request_input_tokens(&ProviderRequest::OpenAiChatCompletion(req))
                .expect("patch model accounts");
            assert!(
                count.input_tokens >= expected_min,
                "model {model} must bound image tokens >= {expected_min}, got {}",
                count.input_tokens
            );
        }
    }

    /// Unrecognized models carrying images fail explicitly with
    /// `ContextAccountingError::Unsupported` rather than silently undercounting,
    /// while text-only requests for unknown model names still account.
    #[test]
    fn unrecognized_models_with_images_fail_explicitly() {
        let unknown_chat_image: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "custom-vision-v9",
            "messages": [{"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/a.png", "detail": "low"}}
            ]}]
        }))
        .expect("unknown chat image decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::OpenAiChatCompletion(
                unknown_chat_image
            )),
            Err(ContextAccountingError::Unsupported { dialect, .. })
                if dialect == "open_ai_chat_completion"
        ));

        let unknown_chat_text: OpenAiChatRequest = serde_json::from_value(json!({
            "model": "custom-text-v9",
            "messages": [{"role": "user", "content": "plain text still accounts"}]
        }))
        .expect("unknown chat text decodes");
        assert!(
            calculate_request_input_tokens(&ProviderRequest::OpenAiChatCompletion(
                unknown_chat_text
            ))
            .is_ok()
        );

        let unknown_responses_image: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "gateway/unknown-vision-model",
            "input": [{"type": "input_image", "image_url": "https://example.com/a.png"}]
        }))
        .expect("unknown responses image decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::OpenAiResponses(
                unknown_responses_image
            )),
            Err(ContextAccountingError::Unsupported { dialect, .. })
                if dialect == "open_ai_responses"
        ));

        let unknown_anthropic_image: AnthropicMessagesRequest = serde_json::from_value(json!({
            "model": "custom-non-claude-vision",
            "max_tokens": 512,
            "messages": [{"role": "user", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
            ]}]
        }))
        .expect("unknown anthropic image decodes");
        assert!(matches!(
            calculate_request_input_tokens(&ProviderRequest::AnthropicMessage(
                unknown_anthropic_image
            )),
            Err(ContextAccountingError::Unsupported { dialect, .. })
                if dialect == "anthropic_message"
        ));
    }

    /// Anthropic Claude 4.7+, newer, and unversioned `claude-*` models use the
    /// high-resolution conservative image bound (`>= 4_784`), while explicitly
    /// known legacy `<= 4.6` families retain the 1,600-token bound.
    #[test]
    fn anthropic_image_bounds_account_for_claude_4_7_high_res() {
        for model in [
            "claude-opus-4-7",
            "claude-sonnet-4-7",
            "claude-4-7",
            "anthropic/claude-opus-4-7-20260401",
            "claude-opus-5-0",
            "claude-next",
        ] {
            let req: AnthropicMessagesRequest = serde_json::from_value(json!({
                "model": model,
                "max_tokens": 256,
                "messages": [{"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]}]
            }))
            .expect("claude 4.7+ request decodes");
            let count = calculate_request_input_tokens(&ProviderRequest::AnthropicMessage(req))
                .expect("claude 4.7+ request accounts");
            assert!(
                count.input_tokens >= ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS,
                "model {model} must bound image tokens >= {ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS}, got {}",
                count.input_tokens
            );
        }

        for legacy_model in [
            "claude-3-5-sonnet-20241022",
            "claude-sonnet-4-5",
            "claude-opus-4-6",
            "claude-haiku-4-5-20251001",
        ] {
            let req: AnthropicMessagesRequest = serde_json::from_value(json!({
                "model": legacy_model,
                "max_tokens": 256,
                "messages": [{"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]}]
            }))
            .expect("legacy claude request decodes");
            let count = calculate_request_input_tokens(&ProviderRequest::AnthropicMessage(req))
                .expect("legacy claude request accounts");
            assert!(
                count.input_tokens >= ANTHROPIC_IMAGE_CONSERVATIVE_TOKENS
                    && count.input_tokens < ANTHROPIC_IMAGE_HIGH_RES_CONSERVATIVE_TOKENS,
                "legacy model {legacy_model} should use 1,600-token bound, got {}",
                count.input_tokens
            );
        }
    }
}
