//! `OpenAI` Responses translation to and from Anthropic Messages.
//!
//! Only a stateless call translates: Anthropic keeps no response, so the caller
//! sends the whole conversation every time. Requests convert directly, never
//! through Chat Completions, which would lose the order of text and calls.

use serde_json::{Map, Value, json};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicMessage, AnthropicMessagesRequest, AnthropicMessagesResponse,
    AnthropicMessagesSettings, AnthropicSystem, AnthropicToolResultContent, AnthropicUsage,
};
use skald_spec::wire::openai_responses::{
    OpenAiEasyMessageContent, OpenAiFunctionCallOutputView, OpenAiResponseContentPart,
    OpenAiResponseContentPartView, OpenAiResponseItem, OpenAiResponseItemView,
    OpenAiResponsesFunctionTool, OpenAiResponsesInputItem, OpenAiResponsesInputView,
    OpenAiResponsesRequest, OpenAiResponsesRequestView, OpenAiResponsesSettings,
    OpenAiResponsesSettingsView, OpenAiResponsesTool, OpenAiResponsesToolChoice,
    OpenAiResponsesToolChoiceMode, OpenAiResponsesToolChoiceView, OpenAiResponsesToolView,
    OpenAiTextResponseFormatView,
};

use super::stream::StreamedCall;
use super::{ADAPTER, MAX_TEMPERATURE, finish, function_tool, input_tokens, say, sequential, text};
use crate::protocols::openai::{ResponseWriter, chat, responses};
use crate::protocols::{Retained, UnsupportedRequest, Untranslated};
use crate::request::RequestJson;

/// An input item as its borrowed projection decodes it.
type ItemView<'a> = OpenAiResponsesInputItem<
    OpenAiResponseItemView<'a>,
    &'a str,
    OpenAiResponseContentPartView<'a>,
>;

/// Checks that a Responses `body` has a faithful Anthropic Messages form,
/// without building it.
///
/// `verified` tells whether stateless Responses were verified on the target
/// model; no other model translates them. [`responses::history`] has already
/// judged whether calls and results pair up.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an unverified model, `store` other than
/// an explicit `false`, a missing `max_output_tokens`, a reference to stored
/// state, structured output, reasoning, a temperature above 1, any request,
/// item, part or tool member without an Anthropic equivalent, and what
/// [`check_input`] and [`check_tools`] return.
pub(crate) fn check(body: &RequestJson, verified: bool) -> Result<(), UnsupportedRequest> {
    if !verified {
        return Err(UnsupportedRequest::new(
            "model",
            "Responses are not verified for this model on the anthropic adapter",
        ));
    }
    let OpenAiResponsesRequestView {
        model: _,
        input,
        instructions: _,
        text,
        tools,
        tool_choice,
        parallel_tool_calls: _,
        previous_response_id,
        stream: _,
        settings,
    } = responses::view(body)?;
    let OpenAiResponsesSettingsView {
        temperature,
        top_p: _,
        max_output_tokens,
        reasoning,
        store,
        include,
        metadata,
        extra,
    } = settings;
    chat::reject_present(
        ADAPTER,
        &[("previous_response_id", previous_response_id.is_some())],
    )?;
    if store != Some(false) {
        return Err(UnsupportedRequest::new(
            "store",
            "must be false: the anthropic adapter stores no response",
        ));
    }
    if max_output_tokens.is_none() {
        return Err(UnsupportedRequest::new(
            "max_output_tokens",
            "is required by the anthropic adapter",
        ));
    }
    let format = text.and_then(|text| text.format);
    chat::reject_present(
        ADAPTER,
        &[
            (
                "text.format",
                !matches!(format, None | Some(OpenAiTextResponseFormatView::Text)),
            ),
            ("reasoning", reasoning.is_some()),
            (
                "include",
                include.is_some_and(|include| !include.is_empty()),
            ),
            (
                "metadata",
                metadata.is_some_and(|metadata| metadata.first_key.is_some()),
            ),
            (
                "temperature",
                temperature.is_some_and(|t| t > MAX_TEMPERATURE),
            ),
        ],
    )?;
    chat::reject_extra(ADAPTER, &extra)?;
    check_input(&input)?;
    check_tools(tools.as_deref().unwrap_or_default(), tool_choice.as_ref())?;
    responses::whole(body)
}

/// Checks that Anthropic can represent the conversation.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming an item that is not a message, a
/// function call or a function result, a role Anthropic has no place for, a
/// system or developer message after the conversation began, a message or part
/// that is not nonempty text, a namespaced call, or call arguments that cannot
/// be replayed.
fn check_input(input: &OpenAiResponsesInputView<'_>) -> Result<(), UnsupportedRequest> {
    let items = match input {
        OpenAiResponsesInputView::Text("") => {
            return Err(UnsupportedRequest::new("input", "must hold text"));
        }
        OpenAiResponsesInputView::Text(_) => return Ok(()),
        OpenAiResponsesInputView::Items(items) => items,
    };
    let mut leading = true;
    for (index, item) in items.iter().enumerate() {
        let system = check_item(item, &format!("input[{index}]"))?;
        if system && !leading {
            return Err(UnsupportedRequest::new(
                format!("input[{index}].role"),
                "system messages must precede the conversation for this adapter",
            ));
        }
        leading = system;
    }
    if leading {
        return Err(UnsupportedRequest::new(
            "input",
            "must hold a conversation, not only system messages",
        ));
    }
    Ok(())
}

/// Checks one input `item` at `field` and returns whether it is a system or
/// developer message.
///
/// # Errors
///
/// Returns what [`check_input`] describes, apart from an item's position.
fn check_item(item: &ItemView<'_>, field: &str) -> Result<bool, UnsupportedRequest> {
    let refuse = |member: &str, reason: &str| {
        Err(UnsupportedRequest::new(format!("{field}{member}"), reason))
    };
    let (role, parts) = match item {
        OpenAiResponsesInputItem::Canonical(item) => match item {
            OpenAiResponseItemView::Message { role, content } => (role, content),
            OpenAiResponseItemView::FunctionCall {
                namespace: Some(_), ..
            } => return refuse(".namespace", "is not supported by the anthropic adapter"),
            OpenAiResponseItemView::FunctionCall { arguments, .. } => {
                return if chat::replayable(arguments) {
                    Ok(false)
                } else {
                    refuse(
                        ".arguments",
                        "must be a JSON object of representable values",
                    )
                };
            }
            OpenAiResponseItemView::FunctionCallOutput { output, .. } => {
                return match output {
                    OpenAiFunctionCallOutputView::Text(_) => Ok(false),
                    OpenAiFunctionCallOutputView::Parts(parts) => {
                        text_parts(parts, &format!("{field}.output"))?;
                        Ok(false)
                    }
                };
            }
            OpenAiResponseItemView::Reasoning { .. }
            | OpenAiResponseItemView::InputFile { .. }
            | OpenAiResponseItemView::InputImage { .. }
            | OpenAiResponseItemView::Compaction { .. } => {
                return refuse(
                    "",
                    "only messages, function calls and their results are supported by the \
                     anthropic adapter",
                );
            }
        },
        OpenAiResponsesInputItem::Easy {
            role,
            content: OpenAiEasyMessageContent::Parts(content),
            ..
        } => (role, content),
        OpenAiResponsesInputItem::Easy {
            role,
            content: OpenAiEasyMessageContent::Text(content),
            ..
        } => {
            if content.is_empty() {
                return refuse(".content", "must hold text");
            }
            return known_role(role, field);
        }
    };
    if let Some(empty) = text_parts(parts, &format!("{field}.content"))? {
        return refuse(&empty, "must hold text");
    }
    known_role(role, field)
}

/// Whether `role`, of the message at `field`, is that of a system or developer
/// message.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for a role that is not one of those, `user`
/// or `assistant`.
fn known_role(role: &str, field: &str) -> Result<bool, UnsupportedRequest> {
    match role {
        "system" | "developer" => Ok(true),
        "user" | "assistant" => Ok(false),
        _ => Err(UnsupportedRequest::new(
            format!("{field}.role"),
            "must be user, assistant, system, or developer",
        )),
    }
}

/// Checks that the parts at `field` are text, and returns the path below their
/// owner of the first empty one, or of the list when it is empty.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first image or file part.
fn text_parts(
    parts: &[OpenAiResponseContentPartView<'_>],
    field: &str,
) -> Result<Option<String>, UnsupportedRequest> {
    let mut empty = parts.is_empty().then(|| ".content".to_owned());
    for (index, part) in parts.iter().enumerate() {
        match part {
            OpenAiResponseContentPartView::InputText { text }
            | OpenAiResponseContentPartView::OutputText { text } => {
                if text.is_empty() {
                    empty.get_or_insert_with(|| format!(".content[{index}]"));
                }
            }
            OpenAiResponseContentPartView::InputImage { .. }
            | OpenAiResponseContentPartView::InputFile { .. } => {
                return Err(UnsupportedRequest::new(
                    format!("{field}[{index}]"),
                    "only text is supported by the anthropic adapter",
                ));
            }
        }
    }
    Ok(empty)
}

/// Checks that every tool is a function the caller runs without strict
/// arguments, and that the choice among them is a mode or one function.
///
/// Without `strict`, `OpenAI` attempts strict mode and may fall back to ordinary
/// arguments. Anthropic has strict tools too, but only functions that turn
/// strict mode off were verified through this translation, so the caller must
/// say so rather than lose a guarantee it may expect.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first other tool, a function whose
/// `strict` is not `false`, or another kind of choice.
fn check_tools(
    tools: &[OpenAiResponsesToolView<'_>],
    choice: Option<&OpenAiResponsesToolChoiceView<'_>>,
) -> Result<(), UnsupportedRequest> {
    for (index, tool) in tools.iter().enumerate() {
        let OpenAiResponsesToolView::Function(function) = tool else {
            return Err(UnsupportedRequest::new(
                format!("tools[{index}]"),
                "only function tools are supported by the anthropic adapter",
            ));
        };
        if function.strict != Some(false) {
            return Err(UnsupportedRequest::new(
                format!("tools[{index}].strict"),
                "must be false: strict functions are not verified on the anthropic adapter",
            ));
        }
    }
    match choice {
        None
        | Some(
            OpenAiResponsesToolChoiceView::Mode(_) | OpenAiResponsesToolChoiceView::Function(_),
        ) => Ok(()),
        Some(_) => Err(UnsupportedRequest::new(
            "tool_choice",
            "must be a mode or one function for the anthropic adapter",
        )),
    }
}

/// Translates a Responses request [`check`] admitted into Anthropic Messages
/// for `model`.
///
/// `instructions` and then leading system and developer messages become
/// `system`. Every other item becomes a block of the same position: text stays
/// text, a call becomes `tool_use` under its `call_id`, and a result
/// `tool_result` under the same one. Consecutive same-role blocks share one
/// message, as Anthropic alternates roles.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an item or arguments [`check`] rejects
/// first.
pub(crate) fn request(
    request: OpenAiResponsesRequest,
    model: &str,
) -> Result<AnthropicMessagesRequest, UnsupportedRequest> {
    let OpenAiResponsesRequest {
        mut input,
        instructions,
        stream,
        tools,
        tool_choice,
        parallel_tool_calls,
        settings:
            OpenAiResponsesSettings {
                temperature,
                top_p,
                max_output_tokens,
                ..
            },
        ..
    } = request;
    let mut system: Vec<String> = instructions
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect();
    let mut messages = Vec::new();
    for item in std::mem::take(input.items_mut()) {
        translate_item(item, &mut system, &mut messages)?;
    }
    let tools = tools.filter(|tools| !tools.is_empty());
    // Without tools there is no call to run in parallel, and Anthropic refuses
    // a choice among none.
    let choice = tools
        .is_some()
        .then(|| sequential(tool_choice.and_then(choice), parallel_tool_calls))
        .flatten();
    Ok(AnthropicMessagesRequest {
        model: model.to_owned(),
        messages,
        system: (!system.is_empty()).then(|| AnthropicSystem::Text(system.join("\n\n"))),
        stream: stream.filter(|stream| *stream),
        tools: tools.map(|tools| {
            tools
                .into_iter()
                .filter_map(|tool| match tool {
                    OpenAiResponsesTool::Function(OpenAiResponsesFunctionTool {
                        name,
                        description,
                        parameters,
                        ..
                    }) => Some(function_tool(name, description, parameters)),
                    _ => None,
                })
                .collect()
        }),
        tool_choice: choice,
        output_config: None,
        settings: AnthropicMessagesSettings {
            max_tokens: max_output_tokens.unwrap_or_default(),
            temperature,
            top_p,
            top_k: None,
            stop_sequences: None,
            metadata: None,
            thinking: None,
            extra: Map::new(),
        },
    })
}

/// Adds one checked `item` to the `system` texts or the `messages`.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] for an item or arguments [`check`] rejects
/// first.
fn translate_item(
    item: OpenAiResponseItem,
    system: &mut Vec<String>,
    messages: &mut Vec<AnthropicMessage>,
) -> Result<(), UnsupportedRequest> {
    let (role, blocks) = match item {
        OpenAiResponseItem::Message { role, content } => {
            let texts = content.into_iter().filter_map(|part| match part {
                OpenAiResponseContentPart::InputText { text }
                | OpenAiResponseContentPart::OutputText { text } => Some(text),
                _ => None,
            });
            match role.as_str() {
                "system" | "developer" => {
                    system.push(texts.collect());
                    return Ok(());
                }
                "assistant" => ("assistant", texts.map(text).collect()),
                _ => ("user", texts.map(text).collect()),
            }
        }
        OpenAiResponseItem::FunctionCall {
            call_id,
            name,
            arguments,
            ..
        } => (
            "assistant",
            vec![AnthropicContentBlock::ToolUse {
                id: call_id,
                name,
                input: chat::object(&arguments).ok_or_else(|| {
                    UnsupportedRequest::new("input", "call arguments must be a JSON object")
                })?,
            }],
        ),
        OpenAiResponseItem::FunctionCallOutput { call_id, output } => (
            "user",
            vec![AnthropicContentBlock::ToolResult {
                tool_use_id: call_id,
                content: AnthropicToolResultContent::Text(output.text().into_owned()),
                is_error: None,
                cache_control: None,
            }],
        ),
        _ => {
            return Err(UnsupportedRequest::new(
                "input",
                "holds an item the anthropic adapter does not support",
            ));
        }
    };
    say(messages, role, blocks);
    Ok(())
}

/// Translates a checked tool choice.
fn choice(choice: OpenAiResponsesToolChoice) -> Option<Value> {
    match choice {
        OpenAiResponsesToolChoice::Mode(mode) => Some(json!({"type": match mode {
            OpenAiResponsesToolChoiceMode::None => "none",
            OpenAiResponsesToolChoiceMode::Auto => "auto",
            OpenAiResponsesToolChoiceMode::Required => "any",
        }})),
        OpenAiResponsesToolChoice::Function(named) => {
            Some(json!({"type": "tool", "name": named.name}))
        }
        _ => None,
    }
}

/// Translates an Anthropic answer into the response `writer` names.
///
/// Each nonempty text block and each `tool_use` block becomes one output item,
/// in order. An answer cut short is `incomplete`, and so is its last item.
///
/// Returns `None` for thinking, citation, or other blocks and for a pause or
/// missing stop reason, none of which a response represents here.
pub(crate) fn response(
    native: AnthropicMessagesResponse,
    writer: &ResponseWriter,
) -> Option<Value> {
    let finish = finish(&native.stop_reason?)?;
    let mut output: Vec<Value> = Vec::new();
    for block in native.content {
        let index = output.len();
        match block {
            AnthropicContentBlock::Text {
                text,
                citations: None,
                ..
            } => {
                if !text.is_empty() {
                    output.push(writer.message(index, Some(&text), "completed"));
                }
            }
            AnthropicContentBlock::ToolUse { id, name, input } => {
                output.push(writer.call(index, &id, &name, &input.to_string(), "completed"));
            }
            _ => return None,
        }
    }
    if let Some(last) = output.last_mut() {
        last["status"] = json!(responses::status(finish));
    }
    Some(writer.response(Some(finish), output, usage(&native.usage)))
}

/// Responses usage of Anthropic token counts: cache tokens count toward input,
/// with reads and writes reported apart. Null when a total overflows.
pub(super) fn usage(usage: &AnthropicUsage) -> Value {
    let totals = input_tokens(usage)
        .and_then(|input| Some((input, input.checked_add(usage.output_tokens)?)));
    totals.map_or(Value::Null, |(input, total)| {
        json!({
            "input_tokens": input,
            "input_tokens_details": {
                "cached_tokens": usage.cache_read_input_tokens,
                "cache_write_tokens": usage.cache_creation_input_tokens,
            },
            "output_tokens": usage.output_tokens,
            "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": total,
        })
    })
}

/// The output items of one streamed answer, written as Responses events.
///
/// [`AnthropicStream`](super::AnthropicStream) owns the order events may come
/// in and each call's arguments. An item closes only once another block opens
/// or the answer stops: a caller may run a call as soon as its item closes, and
/// only then is it known that the provider did not cut it short.
pub(super) struct StreamedItems {
    /// Writer of the caller's events.
    writer: ResponseWriter,
    /// Items in the order they opened; an item's position is its output index.
    // ponytail: found by linear scan, as calls are; track the first unclosed
    // item if one answer ever carries thousands.
    items: Vec<StreamedItem>,
}

/// One output item of a streamed answer.
struct StreamedItem {
    /// The provider's content block carrying the item.
    block: u64,
    /// What the block holds.
    content: Streamed,
    /// Whether the provider ended the block.
    ended: bool,
    /// The status the item closed with, once it did.
    status: Option<&'static str>,
}

/// What a streamed item holds.
enum Streamed {
    /// Message text relayed so far, which the finished answer repeats.
    Text(String),
    /// A function call: its position among the answer's calls, and its name.
    Call(usize, String),
}

impl StreamedItems {
    /// Starts an answer written by `writer`.
    pub(super) const fn new(writer: ResponseWriter) -> Self {
        Self {
            writer,
            items: Vec::new(),
        }
    }

    /// Announces the response.
    ///
    /// # Errors
    ///
    /// Returns what [`ResponseWriter::created`] returns.
    pub(super) fn start(&mut self, kept: &mut Retained) -> Result<Vec<Value>, Untranslated> {
        Ok(vec![self.writer.created(kept)?])
    }

    /// Adds `delta` to the text of `block`, opening its item at the first text,
    /// so an empty block leaves no item.
    ///
    /// # Errors
    ///
    /// Returns what [`Retained::grow`] returns.
    pub(super) fn text(
        &mut self,
        block: u64,
        delta: &str,
        kept: &mut Retained,
    ) -> Result<Vec<Value>, Untranslated> {
        if delta.is_empty() {
            return Ok(Vec::new());
        }
        let mut events = Vec::with_capacity(3);
        let opened = self.items.iter().rposition(|item| item.block == block);
        let index = if let Some(index) = opened {
            index
        } else {
            let index = self.push(block, Streamed::Text(String::new()), kept)?;
            events.extend(self.writer.message_opened(index));
            index
        };
        if let Some(StreamedItem {
            content: Streamed::Text(text),
            ..
        }) = self.items.get_mut(index)
        {
            let held = text.len();
            let room = kept.grow(text.capacity(), held.saturating_add(delta.len()), 1)?;
            text.reserve_exact(room - held);
            text.push_str(delta);
        }
        events.push(self.writer.text(index, delta));
        Ok(events)
    }

    /// Opens the item of the answer's `call`th call, `id` of function `name`.
    ///
    /// # Errors
    ///
    /// Returns what [`Retained::grow`] returns.
    pub(super) fn call(
        &mut self,
        block: u64,
        call: usize,
        id: &str,
        name: String,
        kept: &mut Retained,
    ) -> Result<Value, Untranslated> {
        kept.grow(0, name.capacity(), 1)?;
        let index = self.items.len();
        let opened = self.writer.call_opened(index, id, &name);
        self.push(block, Streamed::Call(call, name), kept)?;
        Ok(opened)
    }

    /// Adds argument text `delta` to the call of `block`.
    pub(super) fn arguments(&mut self, block: u64, delta: &str) -> Option<Value> {
        let index = self.items.iter().rposition(|item| item.block == block)?;
        (!delta.is_empty()).then(|| self.writer.arguments(index, delta))
    }

    /// Notes that the provider ended `block`.
    pub(super) fn end(&mut self, block: u64) {
        if let Some(item) = self.items.iter_mut().rfind(|item| item.block == block) {
            item.ended = true;
        }
    }

    /// Closes every item whose block ended, as another one opens. `calls` are
    /// the answer's calls so far.
    ///
    /// # Errors
    ///
    /// Returns [`Untranslated::Event`] when a call among them is not one the
    /// caller can run and send back.
    pub(super) fn settle(&mut self, calls: &[StreamedCall]) -> Result<Vec<Value>, Untranslated> {
        let mut events = Vec::new();
        for index in 0..self.items.len() {
            let Some(StreamedItem {
                content,
                ended: true,
                status: None,
                ..
            }) = self.items.get(index)
            else {
                continue;
            };
            if let Streamed::Call(call, _) = content
                && !calls.get(*call).is_some_and(StreamedCall::complete)
            {
                return Err(Untranslated::Event);
            }
            events.extend(self.close(index, "completed", calls));
        }
        Ok(events)
    }

    /// The next events owed once the answer ended with the Chat Completions
    /// `finish` reason: those closing one more item, or else the finished
    /// response with its `usage`, and whether that was the last.
    pub(super) fn tail(
        &mut self,
        finish: &str,
        usage: Value,
        calls: &[StreamedCall],
    ) -> (Vec<Value>, bool) {
        let open = self.items.iter().position(|item| item.status.is_none());
        if let Some(index) = open {
            return (self.close(index, responses::status(finish), calls), false);
        }
        let output = (0..self.items.len())
            .filter_map(|index| self.item(index, calls))
            .collect();
        (vec![self.writer.ended(finish, output, usage)], true)
    }

    /// Closes the item at `index` with `status`. A completed call that streamed
    /// no argument text first receives an empty object.
    fn close(&mut self, index: usize, status: &'static str, calls: &[StreamedCall]) -> Vec<Value> {
        let mut events = Vec::new();
        if let Some(item) = self.items.get_mut(index) {
            item.status = Some(status);
            if let Streamed::Call(call, _) = item.content
                && status == "completed"
                && calls
                    .get(call)
                    .is_some_and(|call| call.arguments.is_empty())
            {
                events.push(self.writer.arguments(index, "{}"));
            }
        }
        if let Some(item) = self.item(index, calls) {
            events.extend(self.writer.closed(index, &item));
        }
        events
    }

    /// The closed item at `index` as the caller reads it.
    fn item(&self, index: usize, calls: &[StreamedCall]) -> Option<Value> {
        let StreamedItem {
            content,
            status: Some(status),
            ..
        } = self.items.get(index)?
        else {
            return None;
        };
        Some(match content {
            Streamed::Text(text) => self.writer.message(index, Some(text), status),
            Streamed::Call(call, name) => {
                let call = calls.get(*call)?;
                let arguments = if call.arguments.is_empty() && *status == "completed" {
                    "{}"
                } else {
                    &call.arguments
                };
                self.writer.call(index, &call.id, name, arguments, status)
            }
        })
    }

    /// Keeps a new item of `block` and returns its output index.
    ///
    /// # Errors
    ///
    /// Returns what [`Retained::grow`] returns.
    fn push(
        &mut self,
        block: u64,
        content: Streamed,
        kept: &mut Retained,
    ) -> Result<usize, Untranslated> {
        let index = self.items.len();
        let room = kept.grow(self.items.capacity(), index + 1, size_of::<StreamedItem>())?;
        self.items.reserve_exact(room - index);
        self.items.push(StreamedItem {
            block,
            content,
            ended: false,
            status: None,
        });
        Ok(index)
    }
}

#[cfg(test)]
mod tests;
