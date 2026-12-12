//! Per-iteration provider-native request assembly helpers.

use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicMessage, AnthropicToolResultContent,
};
use skald_spec::wire::google_generate::{GoogleContent, GoogleFunctionResponse, GooglePart};
use skald_spec::wire::openai_chat::{OpenAiChatMessage, OpenAiContentPart, OpenAiMessageContent};
use skald_spec::wire::openai_responses::{
    OpenAiFunctionCallOutput, OpenAiResponseContentPart, OpenAiResponseItem,
};
use skald_spec::{MediaRef, MessageNum, ProviderName, ProviderRequest, ProviderResponse};

use crate::conversation::{Conversation, ConversationTurn};
use crate::error::{AgentError, AgentResult};

/// Closed list of request shapes the agent tool loop currently supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptLoopSupport {
    /// `ProviderRequest::OpenAiChatCompletion`.
    OpenAiChat,
    /// `ProviderRequest::OpenAiResponses`, held as native `input` items.
    OpenAiResponses,
    /// `ProviderRequest::AnthropicMessage`.
    Anthropic,
    /// `ProviderRequest::GeminiGenerateContent`, for Gemini or Vertex.
    Gemini,
}

/// Decide whether a rendered provider request can drive the agent tool loop.
///
/// Classifies the request into the closed [`PromptLoopSupport`] set that the
/// loop knows how to seed, extend with conversation history, and replay. The
/// check is pure; `agent` only names the Agent in the error.
///
/// # Errors
///
/// Returns [`AgentError::Prompt`] for embedding, Vertex prediction, raw
/// passthrough, and any other request shape that has no conversation to
/// drive.
pub fn validate_prompt_loop_request(
    agent: &str,
    request: &ProviderRequest,
) -> AgentResult<PromptLoopSupport> {
    match request {
        ProviderRequest::OpenAiChatCompletion(_) => Ok(PromptLoopSupport::OpenAiChat),
        ProviderRequest::AnthropicMessage(_) => Ok(PromptLoopSupport::Anthropic),
        ProviderRequest::GeminiGenerateContent(_) => Ok(PromptLoopSupport::Gemini),
        ProviderRequest::OpenAiResponses(_) => Ok(PromptLoopSupport::OpenAiResponses),
        ProviderRequest::OpenAiEmbeddings(_) | ProviderRequest::GoogleBatchEmbed(_) => {
            Err(AgentError::Prompt {
                agent: agent.to_owned(),
                detail: "embedding-only request shapes cannot drive an agent tool loop".to_owned(),
            })
        }
        ProviderRequest::VertexPredict(_) => Err(AgentError::Prompt {
            agent: agent.to_owned(),
            detail: "vertex prediction requests cannot drive an agent tool loop".to_owned(),
        }),
        ProviderRequest::RawV1 { provider, .. } => Err(AgentError::Prompt {
            agent: agent.to_owned(),
            detail: format!(
                "raw {provider:?} passthrough request shape cannot drive an agent tool loop"
            ),
        }),
        _ => Err(AgentError::Prompt {
            agent: agent.to_owned(),
            detail: "request shape does not support tool-loop dispatch".to_owned(),
        }),
    }
}

/// Extract the messages embedded in a rendered provider request; each
/// OpenAI Responses `input` item becomes one native Responses message.
///
/// # Errors
///
/// Returns [`AgentError::Prompt`] when the request shape cannot drive the loop.
pub fn extract_messages(agent: &str, request: &ProviderRequest) -> AgentResult<Vec<MessageNum>> {
    let kind = validate_prompt_loop_request(agent, request)?;
    match (kind, request) {
        (PromptLoopSupport::OpenAiResponses, ProviderRequest::OpenAiResponses(req)) => Ok(req
            .input
            .items()
            .iter()
            .cloned()
            .map(|item| MessageNum::OpenAiResponses(vec![item]))
            .collect()),
        (PromptLoopSupport::OpenAiChat, ProviderRequest::OpenAiChatCompletion(req)) => Ok(req
            .messages
            .iter()
            .cloned()
            .map(|m| MessageNum::OpenAi(Box::new(m)))
            .collect()),
        (PromptLoopSupport::Anthropic, ProviderRequest::AnthropicMessage(req)) => Ok(req
            .messages
            .iter()
            .cloned()
            .map(MessageNum::Anthropic)
            .collect()),
        (PromptLoopSupport::Gemini, ProviderRequest::GeminiGenerateContent(req)) => Ok(req
            .contents
            .iter()
            .cloned()
            .map(MessageNum::Gemini)
            .collect()),
        _ => unreachable!("validated request classification must match request variant"),
    }
}

/// Build a provider-native request from rendered prompt seed messages and conversation turns.
///
/// Starts from `seed_messages`, appends each conversation turn in the
/// request's own dialect (OpenAI Responses turns as native `input` items,
/// including replayed reasoning and function-call items), and replaces the
/// `template` messages with the result in place. The template's model,
/// settings, tools, and response schema are kept unchanged, so the Agent loop
/// reuses one request for every iteration.
///
/// # Errors
///
/// Returns [`AgentError::Prompt`] when the template cannot drive the loop,
/// and [`AgentError::LoopMessageType`] when a turn or seed message does not
/// match the template's dialect.
pub fn request_from_conversation(
    agent: &str,
    template: &mut ProviderRequest,
    seed_messages: &[MessageNum],
    conversation: &Conversation,
) -> AgentResult<()> {
    let mut messages = seed_messages.to_vec();
    let provider = validate_prompt_loop_request(agent, template)?;
    let name = template.provider();
    // Track provider call `id` -> function `name` for Gemini 3.x turns so
    // `functionResponse` carries both the original function `name` and `id`.
    let mut gemini_call_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    let record_gemini_calls =
        |message: &MessageNum, map: &mut std::collections::HashMap<String, String>| {
            if let MessageNum::Gemini(content) = message {
                for part in &content.parts {
                    if let GooglePart::FunctionCall { function_call, .. } = part
                        && let Some(id) = &function_call.id
                    {
                        map.insert(id.clone(), function_call.name.clone());
                    }
                }
            }
        };
    for message in seed_messages {
        record_gemini_calls(message, &mut gemini_call_names);
    }
    // An OpenAI Chat tool message carries text only, and the tool messages
    // answering one assistant turn must follow it together, so tool media
    // waits here until the last of them is written.
    let mut held = Vec::new();
    for turn in conversation.turns() {
        if let ConversationTurn::ToolResult {
            call_id,
            ok,
            content,
            media,
        } = turn
        {
            let gemini_fn_name = gemini_call_names.get(call_id).map(String::as_str);
            let (message, after) = tool_result_messages(
                provider,
                &name,
                call_id,
                gemini_fn_name,
                *ok,
                content,
                media,
            )?;
            messages.push(message);
            held.extend(after);
        } else {
            messages.append(&mut held);
            if let ConversationTurn::Assistant { message } = turn {
                record_gemini_calls(message, &mut gemini_call_names);
            }
            append_turn_message(agent, provider, &mut messages, turn)?;
        }
    }
    messages.append(&mut held);
    rebuild_request_messages(template, &messages)
}

/// Extract the provider-native assistant message from one model response.
///
/// OpenAI Chat keeps the first choice's message, Anthropic its role and
/// content blocks, Gemini and Vertex the first candidate's content, and
/// OpenAI Responses every output item in provider order, so reasoning
/// identity, summaries, encrypted state, and function calls are replayed on
/// the next stateless request.
///
/// # Errors
///
/// Returns [`AgentError::LoopMessageType`] when an OpenAI Chat response has
/// no choices, a Google response has no candidates, or the response shape
/// has no conversation message.
pub fn assistant_message(agent: &str, response: &ProviderResponse) -> AgentResult<MessageNum> {
    match response {
        ProviderResponse::OpenAiChatCompletion(response) => {
            let choice = response
                .choices
                .first()
                .ok_or_else(|| AgentError::LoopMessageType {
                    provider: skald_spec::ProviderName::OpenAi,
                    detail: format!("agent '{agent}' received OpenAI response with no choices"),
                })?;
            Ok(MessageNum::OpenAi(Box::new(choice.message.clone())))
        }
        ProviderResponse::AnthropicMessage(response) => {
            Ok(MessageNum::Anthropic(AnthropicMessage {
                role: response.role.clone(),
                content: response.content.clone(),
            }))
        }
        ProviderResponse::GeminiGenerateContent(response) => {
            let candidate =
                response
                    .candidates
                    .first()
                    .ok_or_else(|| AgentError::LoopMessageType {
                        provider: skald_spec::ProviderName::Google,
                        detail: format!(
                            "agent '{agent}' received Google response with no candidates"
                        ),
                    })?;
            Ok(MessageNum::Gemini(candidate.content.clone().into()))
        }
        // Every output item, reasoning included, is replayed in provider order
        // so a stateless next request carries native continuation state.
        ProviderResponse::OpenAiResponses(response) => {
            Ok(MessageNum::OpenAiResponses(response.output.clone()))
        }
        ProviderResponse::OpenAiEmbeddings(_)
        | ProviderResponse::GoogleBatchEmbed(_)
        | ProviderResponse::VertexPredict(_)
        | ProviderResponse::RawV1(_)
        | _ => Err(AgentError::LoopMessageType {
            provider: skald_spec::ProviderName::Custom("unsupported".to_owned()),
            detail: "response shape does not support tool-loop conversation".to_owned(),
        }),
    }
}

/// Replace the messages of a provider-native request with accumulated
/// history, in place.
///
/// An OpenAI Responses request's `input` becomes the concatenated items of
/// its native Responses messages.
///
/// # Errors
///
/// Returns [`AgentError::LoopMessageType`] when a history message does not
/// match the request dialect, and [`AgentError::Prompt`] when the request
/// shape cannot drive the loop.
pub fn rebuild_request_messages(
    template: &mut ProviderRequest,
    new_messages: &[MessageNum],
) -> AgentResult<()> {
    let mismatch = |provider: ProviderName| AgentError::LoopMessageType {
        provider,
        detail: "provider-native loop history contains a mismatched message variant".to_owned(),
    };

    match template {
        ProviderRequest::OpenAiChatCompletion(req) => {
            req.messages.clear();
            for msg in new_messages {
                match msg {
                    MessageNum::OpenAi(message) => req.messages.push((**message).clone()),
                    _ => return Err(mismatch(ProviderName::OpenAi)),
                }
            }
        }
        ProviderRequest::AnthropicMessage(req) => {
            req.messages.clear();
            for msg in new_messages {
                match msg {
                    MessageNum::Anthropic(message) if message.role != "system" => {
                        req.messages.push(message.clone());
                    }
                    MessageNum::Anthropic(_) => {}
                    _ => return Err(mismatch(ProviderName::Anthropic)),
                }
            }
        }
        ProviderRequest::GeminiGenerateContent(req) => {
            req.contents.clear();
            for msg in new_messages {
                match msg {
                    MessageNum::Gemini(message) if message.role != "system" => {
                        let is_fn_resp = message
                            .parts
                            .iter()
                            .any(|part| matches!(part, GooglePart::FunctionResponse { .. }));
                        if is_fn_resp
                            && message.role == "user"
                            && let Some(last) = req.contents.last_mut()
                            && last.role == "user"
                            && last
                                .parts
                                .iter()
                                .any(|part| matches!(part, GooglePart::FunctionResponse { .. }))
                        {
                            last.parts.extend(message.parts.iter().cloned());
                        } else {
                            req.contents.push(message.clone());
                        }
                    }
                    MessageNum::Gemini(_) => {}
                    _ => return Err(mismatch(ProviderName::Google)),
                }
            }
        }
        ProviderRequest::OpenAiResponses(req) => {
            let mut items = Vec::new();
            for msg in new_messages {
                match msg {
                    MessageNum::OpenAiResponses(message) => items.extend(message.iter().cloned()),
                    _ => return Err(mismatch(ProviderName::OpenAi)),
                }
            }
            req.input = items.into();
        }
        _ => {
            return Err(AgentError::Prompt {
                agent: "<run_prompt>".to_owned(),
                detail: "request shape does not support tool-loop dispatch".to_owned(),
            });
        }
    }
    Ok(())
}

/// Prepare a cloned conversational [`ProviderRequest`] for a bounded same-model
/// summary call by stripping all tool definitions, tool-choice constraints, and
/// structured response schemas, and bounding the maximum output tokens.
pub(crate) fn prepare_summary_request(
    request: &mut ProviderRequest,
    max_summary_output_tokens: u32,
) {
    let cap = max_summary_output_tokens.max(1);
    match request {
        ProviderRequest::OpenAiChatCompletion(req) => {
            req.tools = None;
            req.tool_choice = None;
            req.response_format = None;
            let bound = req
                .settings
                .max_completion_tokens
                .or(req.settings.max_tokens)
                .map_or(cap, |existing| existing.min(cap));
            req.settings.max_completion_tokens = Some(bound);
            req.settings.max_tokens = None;
        }
        ProviderRequest::OpenAiResponses(req) => {
            req.tools = None;
            req.tool_choice = None;
            req.text = None;
            let bound = req
                .settings
                .max_output_tokens
                .map_or(cap, |existing| existing.min(cap));
            req.settings.max_output_tokens = Some(bound);
        }
        ProviderRequest::AnthropicMessage(req) => {
            req.tools = None;
            req.tool_choice = None;
            req.output_config = None;
            req.settings.max_tokens = req.settings.max_tokens.min(cap).max(1);
        }
        ProviderRequest::GeminiGenerateContent(req) => {
            req.tools = None;
            req.tool_config = None;
            let cfg = req
                .settings
                .generation_config
                .get_or_insert_with(Default::default);
            cfg.response_schema = None;
            cfg.response_json_schema = None;
            cfg.response_mime_type = None;
            let bound = cfg
                .max_output_tokens
                .map_or(cap, |existing| existing.min(cap));
            cfg.max_output_tokens = Some(bound);
        }
        _ => {}
    }
}

fn append_turn_message(
    agent: &str,
    provider: PromptLoopSupport,
    messages: &mut Vec<MessageNum>,
    turn: &ConversationTurn,
) -> AgentResult<()> {
    match turn {
        ConversationTurn::System { content } => {
            messages.push(system_message(provider, content));
            Ok(())
        }
        ConversationTurn::User { content } => {
            messages.push(user_message(provider, content));
            Ok(())
        }
        ConversationTurn::Assistant { message } => {
            validate_message_provider(agent, provider, message)?;
            messages.push(message.clone());
            Ok(())
        }
        // Written by the caller, which also places any media.
        ConversationTurn::ToolResult { .. } => Ok(()),
    }
}

fn validate_message_provider(
    agent: &str,
    provider: PromptLoopSupport,
    message: &MessageNum,
) -> AgentResult<()> {
    let valid = matches!(
        (provider, message),
        (PromptLoopSupport::OpenAiChat, MessageNum::OpenAi(_))
            | (
                PromptLoopSupport::OpenAiResponses,
                MessageNum::OpenAiResponses(_)
            )
            | (PromptLoopSupport::Anthropic, MessageNum::Anthropic(_))
            | (PromptLoopSupport::Gemini, MessageNum::Gemini(_))
    );
    if valid {
        return Ok(());
    }
    Err(AgentError::LoopMessageType {
        provider: match provider {
            PromptLoopSupport::OpenAiChat | PromptLoopSupport::OpenAiResponses => {
                skald_spec::ProviderName::OpenAi
            }
            PromptLoopSupport::Anthropic => skald_spec::ProviderName::Anthropic,
            PromptLoopSupport::Gemini => skald_spec::ProviderName::Google,
        },
        detail: format!("agent '{agent}' conversation contains a mismatched assistant message"),
    })
}

fn system_message(provider: PromptLoopSupport, content: &str) -> MessageNum {
    match provider {
        PromptLoopSupport::OpenAiChat => {
            MessageNum::OpenAi(Box::new(openai_message("system", content)))
        }
        PromptLoopSupport::OpenAiResponses => responses_message("system", content),
        PromptLoopSupport::Anthropic => MessageNum::Anthropic(AnthropicMessage {
            role: "system".to_owned(),
            content: vec![AnthropicContentBlock::Text {
                text: content.to_owned(),
                cache_control: None,
                citations: None,
            }],
        }),
        PromptLoopSupport::Gemini => MessageNum::Gemini(GoogleContent {
            role: "system".to_owned(),
            parts: vec![GooglePart::Text {
                text: content.to_owned(),
            }],
        }),
    }
}

fn user_message(provider: PromptLoopSupport, content: &str) -> MessageNum {
    match provider {
        PromptLoopSupport::OpenAiChat => {
            MessageNum::OpenAi(Box::new(openai_message("user", content)))
        }
        PromptLoopSupport::OpenAiResponses => responses_message("user", content),
        PromptLoopSupport::Anthropic => MessageNum::Anthropic(AnthropicMessage {
            role: "user".to_owned(),
            content: vec![AnthropicContentBlock::Text {
                text: content.to_owned(),
                cache_control: None,
                citations: None,
            }],
        }),
        PromptLoopSupport::Gemini => MessageNum::Gemini(GoogleContent {
            role: "user".to_owned(),
            parts: vec![GooglePart::Text {
                text: content.to_owned(),
            }],
        }),
    }
}

/// The message that returns one tool result in `provider`'s dialect, with
/// its media as that provider's own media content inside the result, and,
/// for OpenAI Chat only, the user message that carries the media after the
/// tool messages, naming the call it belongs to.
///
/// # Errors
/// Returns [`AgentError::LoopMessageType`] when the provider cannot carry
/// one of the media references.
fn tool_result_messages(
    provider: PromptLoopSupport,
    name: &ProviderName,
    call_id: &str,
    gemini_fn_name: Option<&str>,
    ok: bool,
    content: &serde_json::Value,
    media: &[MediaRef],
) -> AgentResult<(MessageNum, Option<MessageNum>)> {
    let refused = |source: skald_spec::SkaldError| AgentError::LoopMessageType {
        provider: name.clone(),
        detail: format!("tool call '{call_id}' returned media the provider cannot carry: {source}"),
    };
    let content_text = content.to_string();
    Ok(match provider {
        PromptLoopSupport::OpenAiResponses => {
            let output = if media.is_empty() {
                content_text.into()
            } else {
                let mut parts = vec![OpenAiResponseContentPart::InputText { text: content_text }];
                for item in media {
                    parts.push(item.openai_response_part().map_err(refused)?);
                }
                OpenAiFunctionCallOutput::Parts(parts)
            };
            (
                MessageNum::OpenAiResponses(vec![OpenAiResponseItem::FunctionCallOutput {
                    call_id: call_id.to_owned(),
                    output,
                }]),
                None,
            )
        }
        PromptLoopSupport::OpenAiChat => {
            let mut message = openai_message("tool", &content_text);
            message.tool_call_id = Some(call_id.to_owned());
            let after = if media.is_empty() {
                None
            } else {
                let mut parts = vec![OpenAiContentPart::Text {
                    text: format!("Media returned by tool call {call_id}:"),
                }];
                for item in media {
                    parts.push(item.openai_chat_part().map_err(refused)?);
                }
                Some(MessageNum::OpenAi(Box::new(OpenAiChatMessage {
                    role: "user".to_owned(),
                    content: Some(OpenAiMessageContent::Parts(parts)),
                    ..Default::default()
                })))
            };
            (MessageNum::OpenAi(Box::new(message)), after)
        }
        PromptLoopSupport::Anthropic => {
            let result = if media.is_empty() {
                AnthropicToolResultContent::Text(content_text)
            } else {
                let mut blocks = vec![AnthropicContentBlock::Text {
                    text: content_text,
                    cache_control: None,
                    citations: None,
                }];
                blocks.extend(media.iter().map(MediaRef::anthropic_block));
                AnthropicToolResultContent::Blocks(blocks)
            };
            (
                MessageNum::Anthropic(AnthropicMessage {
                    role: "user".to_owned(),
                    content: vec![AnthropicContentBlock::ToolResult {
                        tool_use_id: call_id.to_owned(),
                        content: result,
                        is_error: Some(!ok),
                        cache_control: None,
                    }],
                }),
                None,
            )
        }
        PromptLoopSupport::Gemini => {
            let (response_id, response_name) = match gemini_fn_name {
                Some(fn_name) => (Some(call_id.to_owned()), fn_name.to_owned()),
                None => (None, call_id.to_owned()),
            };
            let mut media_parts = Vec::with_capacity(media.len());
            for item in media {
                media_parts.push(item.google_part(name.clone()).map_err(refused)?);
            }
            let parts = vec![GooglePart::FunctionResponse {
                function_response: GoogleFunctionResponse {
                    id: response_id,
                    name: response_name,
                    response: serde_json::json!({ "content": content }),
                    parts: media_parts,
                },
            }];
            (
                MessageNum::Gemini(GoogleContent {
                    role: "user".to_owned(),
                    parts,
                }),
                None,
            )
        }
    })
}

/// Native Responses message item with one `input_text` part.
fn responses_message(role: &str, content: &str) -> MessageNum {
    MessageNum::OpenAiResponses(vec![OpenAiResponseItem::Message {
        role: role.to_owned(),
        content: vec![OpenAiResponseContentPart::InputText {
            text: content.to_owned(),
        }],
    }])
}

fn openai_message(role: &str, content: &str) -> OpenAiChatMessage {
    OpenAiChatMessage {
        role: role.to_owned(),
        content: Some(OpenAiMessageContent::Text(content.to_owned())),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use skald_spec::wire::anthropic_messages::{
        AnthropicContentBlock, AnthropicMessage, AnthropicMessagesRequest,
        AnthropicMessagesSettings,
    };
    use skald_spec::wire::google_generate::{
        GoogleContent, GoogleGenerateContentRequest, GoogleGenerateSettings, GooglePart,
    };
    use skald_spec::wire::openai_chat::{OpenAiChatMessage, OpenAiMessageContent};
    use skald_spec::{MessageNum, ProviderRequest};

    use super::{extract_messages, rebuild_request_messages};

    fn anthropic_request(messages: Vec<AnthropicMessage>) -> ProviderRequest {
        ProviderRequest::AnthropicMessage(AnthropicMessagesRequest {
            model: "claude-3-5-sonnet".to_owned(),
            messages,
            system: None,
            stream: None,
            tools: None,
            tool_choice: None,
            output_config: None,
            settings: AnthropicMessagesSettings::default(),
        })
    }

    fn anthropic_message(role: &str, text: &str) -> AnthropicMessage {
        AnthropicMessage {
            role: role.to_owned(),
            content: vec![AnthropicContentBlock::Text {
                text: text.to_owned(),
                cache_control: None,
                citations: None,
            }],
        }
    }

    fn google_request(contents: Vec<GoogleContent>) -> GoogleGenerateContentRequest {
        GoogleGenerateContentRequest {
            contents,
            system_instruction: None,
            tools: None,
            tool_config: None,
            settings: GoogleGenerateSettings::default(),
        }
    }

    fn gemini_request(contents: Vec<GoogleContent>) -> ProviderRequest {
        ProviderRequest::GeminiGenerateContent(google_request(contents))
    }

    fn google_message(role: &str, text: &str) -> GoogleContent {
        GoogleContent {
            role: role.to_owned(),
            parts: vec![GooglePart::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn openai_message(role: &str, text: &str) -> OpenAiChatMessage {
        OpenAiChatMessage {
            role: role.to_owned(),
            content: Some(OpenAiMessageContent::Text(text.to_owned())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            refusal: None,
            annotations: Vec::new(),
            audio: None,
        }
    }

    #[test]
    fn extract_messages_gemini_returns_gemini_variants() {
        let request = gemini_request(vec![
            google_message("user", "hello"),
            google_message("model", "hi"),
        ]);

        let messages = extract_messages("agent", &request).expect("Gemini messages must extract");

        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .all(|message| matches!(message, MessageNum::Gemini(_)))
        );
    }

    #[test]
    fn rebuild_request_messages_anthropic_filters_out_system_role() {
        let mut result = anthropic_request(vec![]);
        let new_messages = vec![
            MessageNum::Anthropic(anthropic_message("system", "ignored")),
            MessageNum::Anthropic(anthropic_message("user", "kept")),
            MessageNum::Anthropic(anthropic_message("assistant", "kept")),
        ];

        rebuild_request_messages(&mut result, &new_messages)
            .expect("Anthropic rebuild must succeed");
        let ProviderRequest::AnthropicMessage(request) = result else {
            panic!("expected Anthropic request");
        };
        let roles = request
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>();

        assert_eq!(roles, vec!["user", "assistant"]);
    }

    #[test]
    fn rebuild_request_messages_gemini_filters_out_system_role() {
        let mut result = gemini_request(vec![]);
        let new_messages = vec![
            MessageNum::Gemini(google_message("system", "ignored")),
            MessageNum::Gemini(google_message("user", "kept")),
            MessageNum::Gemini(google_message("model", "kept")),
        ];

        rebuild_request_messages(&mut result, &new_messages).expect("Gemini rebuild must succeed");
        let ProviderRequest::GeminiGenerateContent(request) = result else {
            panic!("expected Gemini request");
        };
        let roles = request
            .contents
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>();

        assert_eq!(roles, vec!["user", "model"]);
    }

    /// Preparing a Gemini summary request initializes `generation_config`
    /// when `None`, enforces an explicit `max_output_tokens` cap, and strips
    /// tools, tool config, and structured response schemas.
    #[test]
    fn prepare_summary_request_bounds_gemini_when_generation_config_is_none() {
        let mut request = gemini_request(vec![google_message("user", "summarize")]);
        super::prepare_summary_request(&mut request, 512);
        let ProviderRequest::GeminiGenerateContent(req) = request else {
            panic!("expected Gemini request");
        };
        assert!(req.tools.is_none());
        assert!(req.tool_config.is_none());
        let cfg = req
            .settings
            .generation_config
            .expect("generation_config must be initialized for Gemini summary");
        assert_eq!(cfg.max_output_tokens, Some(512));
        assert!(cfg.response_schema.is_none());
        assert!(cfg.response_json_schema.is_none());
        assert!(cfg.response_mime_type.is_none());
    }

    /// A tool result's image reaches every dialect as that provider's own
    /// image content, linked to the call that returned it, beside the JSON
    /// cells; base64 text inside the JSON value would not satisfy this.
    #[test]
    fn tool_media_reaches_each_provider_natively_linked_to_its_call() {
        let image = skald_spec::MediaRef::image_base64("image/png", "iVBORw0KGgo=");
        let mut conversation = crate::conversation::Conversation::new();
        conversation.push(crate::conversation::ConversationTurn::ToolResult {
            call_id: "c1".to_owned(),
            ok: true,
            content: serde_json::json!({"cells": [[1, 2]]}),
            media: vec![image],
        });
        conversation.append_tool_result("c2", true, serde_json::json!("plain"));
        let built = |mut template: ProviderRequest| {
            super::request_from_conversation("agent", &mut template, &[], &conversation)
                .expect("the request builds");
            match template {
                ProviderRequest::OpenAiChatCompletion(request) => serde_json::to_value(request),
                ProviderRequest::OpenAiResponses(request) => serde_json::to_value(request),
                ProviderRequest::AnthropicMessage(request) => serde_json::to_value(request),
                ProviderRequest::GeminiGenerateContent(request) => serde_json::to_value(request),
                other => panic!("unexpected request {other:?}"),
            }
            .expect("the request serializes")
        };
        let cells = r#"{"cells":[[1,2]]}"#;
        let data_url = "data:image/png;base64,iVBORw0KGgo=";

        let anthropic = built(anthropic_request(vec![]));
        assert_eq!(
            anthropic["messages"][0]["content"][0],
            serde_json::json!({
                "type": "tool_result",
                "tool_use_id": "c1",
                "is_error": false,
                "content": [
                    {"type": "text", "text": cells},
                    {"type": "image", "source": {
                        "type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="
                    }},
                ],
            })
        );

        let responses = built(ProviderRequest::OpenAiResponses(
            serde_json::from_value(serde_json::json!({"model": "gpt-4o", "input": []}))
                .expect("a Responses request"),
        ));
        assert_eq!(
            responses["input"][0],
            serde_json::json!({
                "type": "function_call_output",
                "call_id": "c1",
                "output": [
                    {"type": "input_text", "text": cells},
                    {"type": "input_image", "image_url": data_url, "detail": null},
                ],
            })
        );

        let gemini = built(gemini_request(vec![]));
        let parts = &gemini["contents"][0]["parts"];
        assert_eq!(parts[0]["function_response"]["name"], "c1", "{gemini}");
        assert_eq!(
            parts[0]["function_response"]["parts"][0]["inline_data"],
            serde_json::json!({"mime_type": "image/png", "data": "iVBORw0KGgo="}),
            "{gemini}"
        );

        // Chat tool messages carry text only and must follow their assistant
        // turn together, so the image follows both as a user message that
        // names its call.
        let chat = built(ProviderRequest::OpenAiChatCompletion(
            serde_json::from_value(serde_json::json!({"model": "gpt-4o", "messages": []}))
                .expect("a Chat request"),
        ));
        let messages = chat["messages"].as_array().expect("messages");
        let roles: Vec<_> = messages.iter().map(|message| &message["role"]).collect();
        assert_eq!(roles, ["tool", "tool", "user"], "{chat}");
        assert_eq!(messages[0]["tool_call_id"], "c1");
        assert_eq!(messages[0]["content"], cells);
        assert!(
            messages[2]["content"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("c1")),
            "{chat}"
        );
        assert_eq!(
            messages[2]["content"][1]["image_url"]["url"], data_url,
            "{chat}"
        );
    }

    #[test]
    fn rebuild_request_messages_rejects_mismatched_variant() {
        let mut template = anthropic_request(vec![]);
        let new_messages = vec![MessageNum::OpenAi(Box::new(openai_message(
            "user",
            "wrong provider",
        )))];

        let err = rebuild_request_messages(&mut template, &new_messages)
            .expect_err("variant mismatch must fail");

        assert_eq!(err.code(), "SKALD_AGENT_422_LOOP_MESSAGE_TYPE");
    }
}
