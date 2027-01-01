//! `OpenAI` Responses as a caller submits it, read for translation, and the
//! response objects and events a translated answer is written back as.
//!
//! Decoding stays with the Skald wire contract. This module adds only what a
//! translation needs beyond it: the rule on a replayed history, the members the
//! contract reads past, and the writer. What a target makes of a request stays
//! in the target's own protocol module.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use skald_spec::wire::openai_responses::{
    OpenAiResponseItemView, OpenAiResponsesInputItem, OpenAiResponsesInputView,
    OpenAiResponsesRequest, OpenAiResponsesRequestView, OpenAiResponsesToolView,
};

use super::chat::{Pairing, Unpaired, now};
use crate::protocols::{Retained, UnsupportedRequest, Untranslated};
use crate::request::RequestJson;

/// Members that make a call continue a conversation, or use a prompt, one
/// provider account holds.
const PROVIDER_STATE: [&str; 3] = ["previous_response_id", "conversation", "prompt"];

/// Request members a response object repeats, each with the value it reports
/// when the caller gave none.
const REPEATED: [(&str, &str); 6] = [
    ("max_output_tokens", "null"),
    ("parallel_tool_calls", "true"),
    ("temperature", "null"),
    ("tool_choice", "\"auto\""),
    ("tools", "[]"),
    ("top_p", "null"),
];

/// Decodes a Responses body through its borrowed projection, for checks that
/// copy no request text.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the decode failure.
pub(crate) fn view(
    body: &RequestJson,
) -> Result<OpenAiResponsesRequestView<'_>, UnsupportedRequest> {
    body.view().map_err(not_responses)
}

/// Decodes a checked Responses body into its typed Skald form, for the target
/// being built.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the decode failure.
pub(crate) fn request(body: &RequestJson) -> Result<OpenAiResponsesRequest, UnsupportedRequest> {
    body.view().map_err(not_responses)
}

/// The rejection of a body that is not a Responses request.
fn not_responses(error: serde_json::Error) -> UnsupportedRequest {
    UnsupportedRequest::new("body", format!("is not a valid Responses request: {error}"))
}

/// Whether a Responses `body` is tied to its requested provider account, so that
/// no other deployment can serve it: it [continues](continues) a conversation,
/// compares prompt caching with a stored response, replays an
/// [item](item_refers) only that account can read, or offers a
/// [tool](tool_refers) naming something it holds.
///
/// A body may hold its whole conversation and still be tied: replayed reasoning
/// is complete, yet opaque to any other account.
///
/// A body whose lists cannot be read counts as referring to such state, so the
/// requested deployment alone judges it.
pub(crate) fn holds_state(body: &RequestJson) -> bool {
    refers(body, |item| item_opaque(item) || item_refers(item))
}

/// Whether a Responses `body` needs something its provider stored: what
/// [`holds_state`] finds, except an item whose whole content the body carries.
///
/// Reasoning replayed with its encrypted content is opaque elsewhere, yet reads
/// nothing stored.
pub(crate) fn needs_stored(body: &RequestJson) -> bool {
    refers(body, item_refers)
}

/// [`needs_stored`] for a supplier that reads replayed reasoning only as plain
/// text: reasoning needs its stored original unless it carries its
/// [text](reasoning_readable). Encrypted content does not replace it, because
/// such a supplier ignores that content.
pub(crate) fn needs_stored_beyond_text(body: &RequestJson) -> bool {
    refers(body, |item| {
        item_names(item) || (kind(item) == "reasoning" && !reasoning_readable(item))
    })
}

/// Whether a Responses `body` is tied to a provider account by what it
/// continues, compares with or offers, or by an input item `tied` accepts.
///
/// A body whose lists cannot be read counts as tied.
fn refers(body: &RequestJson, tied: fn(&Object<'_>) -> bool) -> bool {
    continues(body)
        || body
            .member("prompt_cache_options")
            .is_some_and(|options| !options["comparison_response_id"].is_null())
        || body
            .view::<Members<'_>>()
            .map_or(true, |members| members.refer(tied))
}

/// Whether a Responses `body` continues a conversation, or uses a prompt, its
/// requested provider holds, so that earlier turns are not in the body.
fn continues(body: &RequestJson) -> bool {
    PROVIDER_STATE
        .iter()
        .any(|name| body.member(name).is_some_and(|member| !member.is_null()))
}

/// Checks that a Responses `body` carries its whole conversation and offers only
/// functions the caller runs, for a `supplier` that is given no stored state and
/// runs no tool, and returns its projection.
///
/// A file or item such a body may still name inside its content is not judged
/// here; [`needs_stored`] and [`needs_stored_beyond_text`] find those.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming a member that continues stored state,
/// `background`, the first tool that is not a plain function, the first input
/// item that is not a message, plain call, result or reasoning, or `body` when
/// it is not a Responses request.
pub(crate) fn stateless<'a>(
    body: &'a RequestJson,
    supplier: &str,
) -> Result<OpenAiResponsesRequestView<'a>, UnsupportedRequest> {
    for stored in PROVIDER_STATE {
        if body.member(stored).is_some_and(|member| !member.is_null()) {
            return Err(UnsupportedRequest::new(
                stored,
                format!("refers to stored state, not available on {supplier}; send the full input"),
            ));
        }
    }
    if body
        .member("background")
        .is_some_and(|member| !member.is_null() && member.as_bool() != Some(false))
    {
        return Err(UnsupportedRequest::new(
            "background",
            format!("must be false or absent: no response is stored on {supplier}"),
        ));
    }
    let request = view(body)?;
    let hosted = request
        .tools
        .iter()
        .flatten()
        .position(|tool| !matches!(tool, OpenAiResponsesToolView::Function(_)));
    if let Some(index) = hosted {
        return Err(UnsupportedRequest::new(
            format!("tools[{index}]"),
            format!("must be a function, the only tool available on {supplier}"),
        ));
    }
    let items = match &request.input {
        OpenAiResponsesInputView::Items(items) => &items[..],
        OpenAiResponsesInputView::Text(_) => &[],
    };
    let other = items.iter().position(|item| {
        !matches!(
            item,
            OpenAiResponsesInputItem::Easy { .. }
                | OpenAiResponsesInputItem::Canonical(
                    OpenAiResponseItemView::Message { .. }
                        | OpenAiResponseItemView::FunctionCall {
                            namespace: None,
                            ..
                        }
                        | OpenAiResponseItemView::FunctionCallOutput { .. }
                        | OpenAiResponseItemView::Reasoning { .. }
                )
        )
    });
    if let Some(index) = other {
        return Err(UnsupportedRequest::new(
            format!("input[{index}]"),
            "must be a message, function call, function result or reasoning item",
        ));
    }
    Ok(request)
}

/// Checks that the function calls and results a Responses `body` replays pair
/// up, as [`Pairing`] requires.
///
/// A body that [`continues`] a conversation the provider holds is left alone:
/// its earlier calls are not in it.
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the call or result item at fault, and
/// what [`view`] returns.
pub(crate) fn history(body: &RequestJson) -> Result<(), UnsupportedRequest> {
    if continues(body) {
        return Ok(());
    }
    let OpenAiResponsesInputView::Items(items) = view(body)?.input else {
        return Ok(());
    };
    let refuse = |error: Unpaired| {
        let member = match error {
            Unpaired::Result(_) => ".call_id",
            Unpaired::Call(..) => "",
        };
        let (index, reason) = error.place();
        UnsupportedRequest::new(format!("input[{index}]{member}"), reason)
    };
    let mut pairing = Pairing::default();
    for (index, item) in items.iter().enumerate() {
        match item {
            OpenAiResponsesInputItem::Canonical(OpenAiResponseItemView::FunctionCall {
                call_id,
                name,
                ..
            }) => {
                pairing.speak(true).map_err(refuse)?;
                pairing.call(index, call_id, name).map_err(refuse)?;
            }
            OpenAiResponsesInputItem::Canonical(OpenAiResponseItemView::FunctionCallOutput {
                call_id,
                ..
            }) => pairing.result(index, Some(call_id)).map_err(refuse)?,
            OpenAiResponsesInputItem::Canonical(OpenAiResponseItemView::Message {
                role, ..
            })
            | OpenAiResponsesInputItem::Easy { role, .. } => {
                pairing.speak(*role == "assistant").map_err(refuse)?;
            }
            // Reasoning and compaction items are the model's own output.
            OpenAiResponsesInputItem::Canonical(_) => pairing.speak(true).map_err(refuse)?,
        }
    }
    pairing.finish().map_err(refuse)
}

/// Members of an input item a translation accounts for. An item's `id` and
/// `status` label the provider's record of it; it means the same without them.
const ITEM_MEMBERS: [&str; 10] = [
    "type",
    "id",
    "status",
    "role",
    "content",
    "call_id",
    "name",
    "namespace",
    "arguments",
    "output",
];

/// Members of a text part a translation accounts for.
const PART_MEMBERS: [&str; 2] = ["type", "text"];

/// Members of a function tool a translation accounts for.
const TOOL_MEMBERS: [&str; 5] = ["type", "name", "description", "parameters", "strict"];

/// The members of a Responses body that hold objects, read by name only.
#[derive(Deserialize)]
struct Members<'a> {
    /// The conversation.
    #[serde(borrow)]
    input: Member<'a>,
    /// The offered tools.
    #[serde(borrow, default)]
    tools: Option<Member<'a>>,
    /// Which tools the model may call, which can define them again.
    #[serde(borrow, default)]
    tool_choice: Option<Member<'a>>,
}

/// The members of one JSON object by name.
type Object<'a> = BTreeMap<Cow<'a, str>, Member<'a>>;

/// What one member holds, as far as finding a dropped member or a reference to
/// provider state needs.
#[derive(Deserialize)]
#[serde(untagged)]
enum Member<'a> {
    /// Null, which says nothing.
    Null(()),
    /// Text, borrowed unless it was written with escapes.
    Text(#[serde(borrow)] Cow<'a, str>),
    /// A list of objects. An empty one, such as an answer's `annotations`,
    /// says nothing.
    Objects(#[serde(borrow)] Vec<Object<'a>>),
    /// One object.
    Object(#[serde(borrow)] Object<'a>),
    /// Anything else.
    Other(IgnoredAny),
}

/// Whether `object` has a member `name` that says something.
fn says(object: &Object<'_>, name: &str) -> bool {
    object.get(name).is_some_and(|member| !member.silent())
}

/// Whether `object` has a member `name` holding text that is not blank.
fn says_text(object: &Object<'_>, name: &str) -> bool {
    matches!(object.get(name), Some(Member::Text(text)) if !text.trim().is_empty())
}

/// The `type` of an item, a part, a tool or a caller, empty when it gives none,
/// as an easy input message may.
fn kind<'o>(object: &'o Object<'_>) -> &'o str {
    match object.get("type") {
        Some(Member::Text(kind)) => kind,
        _ => "",
    }
}

impl Members<'_> {
    /// Whether an input item `tied` accepts, an offered tool, or a tool
    /// `tool_choice` allows is tied to the provider account.
    fn refer(&self, tied: fn(&Object<'_>) -> bool) -> bool {
        let allowed = self
            .tool_choice
            .as_ref()
            .and_then(Member::object)
            .and_then(|choice| choice.get("tools"));
        self.input.objects().iter().any(tied)
            || self
                .tools
                .iter()
                .chain(allowed)
                .flat_map(Member::objects)
                .any(tool_refers)
    }
}

/// Whether an input `item` can be read only by the account that issued it:
/// reasoning and compaction content is opaque, so having all of it does not let
/// another account read it.
fn item_opaque(item: &Object<'_>) -> bool {
    matches!(kind(item), "reasoning" | "compaction")
}

/// Whether an input `item` needs something the provider account holds: what it
/// [names](item_names), or the original of [unsealed](reasoning_unsealed)
/// reasoning.
fn item_refers(item: &Object<'_>) -> bool {
    item_names(item) || reasoning_unsealed(item)
}

/// Whether an input `item` is reasoning without the encrypted content that
/// replaces the stored original. A summary or a blank `encrypted_content`
/// replaces nothing.
fn reasoning_unsealed(item: &Object<'_>) -> bool {
    kind(item) == "reasoning" && !says_text(item, "encrypted_content")
}

/// Whether a reasoning `item` carries its own text, in a `reasoning_text` part
/// that is not blank. A summary is not that text.
fn reasoning_readable(item: &Object<'_>) -> bool {
    item.get("content")
        .into_iter()
        .flat_map(Member::objects)
        .any(|part| kind(part) == "reasoning_text" && says_text(part, "text"))
}

/// Whether an input `item` names something the provider account holds: the
/// program that made its call, an uploaded file, itself or in a
/// [part](part_refers), or another item.
///
/// An item reference may leave out its `type`, which an easy message may too,
/// but only the message has a `role`. Identifiers that only label an item or
/// pair a call with its result name nothing stored.
fn item_names(item: &Object<'_>) -> bool {
    let program = item
        .get("caller")
        .and_then(Member::object)
        .is_some_and(|caller| kind(caller) == "program" && says(caller, "caller_id"));
    let stored = match kind(item) {
        "item_reference" => true,
        "" => says(item, "id") && !says(item, "role"),
        _ => false,
    };
    stored
        || program
        || says(item, "file_id")
        || ["content", "output"]
            .iter()
            .filter_map(|name| item.get(*name))
            .flat_map(Member::objects)
            .any(part_refers)
}

/// Whether a content `part` names an uploaded file, or an answer's annotation
/// in it cites a file the provider holds.
fn part_refers(part: &Object<'_>) -> bool {
    says(part, "file_id")
        || part
            .get("annotations")
            .into_iter()
            .flat_map(Member::objects)
            .any(|citation| says(citation, "file_id"))
}

/// Whether a `tool` names something the provider account holds: vector stores,
/// a [container](container_refers), an uploaded image mask, or an MCP tunnel.
///
/// Only the members each hosted tool defines for this are read. What the caller
/// writes freely, such as a function's schemas or an MCP server's `headers`,
/// refers to nothing, whatever its names are. An MCP `connector_id` names a
/// public service.
fn tool_refers(tool: &Object<'_>) -> bool {
    match kind(tool) {
        "file_search" => says(tool, "vector_store_ids"),
        "code_interpreter" => tool.get("container").is_some_and(container_refers),
        "shell" => tool.get("environment").is_some_and(container_refers),
        "image_generation" => tool
            .get("input_image_mask")
            .and_then(Member::object)
            .is_some_and(|mask| says(mask, "file_id")),
        "mcp" => says(tool, "tunnel_id"),
        _ => false,
    }
}

/// Whether a tool's `container` is one the provider holds, given by its
/// identifier, or a new one to be given uploaded files or stored skills.
fn container_refers(container: &Member<'_>) -> bool {
    match container {
        Member::Text(_) => true,
        Member::Object(container) => {
            says(container, "container_id")
                || says(container, "file_ids")
                || container
                    .get("skills")
                    .into_iter()
                    .flat_map(Member::objects)
                    .any(|skill| says(skill, "skill_id"))
        }
        _ => false,
    }
}

impl<'a> Member<'a> {
    /// Whether this member says nothing: null or an empty list.
    fn silent(&self) -> bool {
        match self {
            Self::Null(()) => true,
            Self::Objects(objects) => objects.is_empty(),
            Self::Text(_) | Self::Object(_) | Self::Other(_) => false,
        }
    }

    /// The listed objects, or none.
    fn objects(&self) -> &[Object<'a>] {
        match self {
            Self::Objects(objects) => objects,
            _ => &[],
        }
    }

    /// The one object held, or none.
    fn object(&self) -> Option<&Object<'a>> {
        match self {
            Self::Object(object) => Some(object),
            _ => None,
        }
    }

    /// Path below `list` of the first listed member that says something and is
    /// not `known`.
    fn unknown(&self, list: &str, known: &[&str]) -> Option<String> {
        self.objects()
            .iter()
            .enumerate()
            .find_map(|(index, object)| {
                let (name, _) = object
                    .iter()
                    .find(|(name, member)| !member.silent() && !known.contains(&name.as_ref()))?;
                Some(format!("{list}[{index}].{name}"))
            })
    }
}

/// Refuses an input item, text part, or tool of `body` holding a member the
/// wire contract reads past, so a translation never drops one silently.
///
/// The members the contract does read are its own to judge, through [`view`].
///
/// # Errors
///
/// Returns [`UnsupportedRequest`] naming the first such member, or `body` when
/// it has no such lists to read.
pub(crate) fn whole(body: &RequestJson) -> Result<(), UnsupportedRequest> {
    let Members { input, tools, .. } = body.view().map_err(not_responses)?;
    let dropped = input
        .unknown("input", &ITEM_MEMBERS)
        .or_else(|| {
            input
                .objects()
                .iter()
                .enumerate()
                .find_map(|(index, item)| {
                    ["content", "output"].into_iter().find_map(|name| {
                        item.get(name)?
                            .unknown(&format!("input[{index}].{name}"), &PART_MEMBERS)
                    })
                })
        })
        .or_else(|| tools?.unknown("tools", &TOOL_MEMBERS));
    match dropped {
        Some(field) => Err(UnsupportedRequest::new(
            field,
            "is not supported by a translated adapter",
        )),
        None => Ok(()),
    }
}

/// Writer of one translated answer in Responses form, whole or as events. It
/// judges no provider event.
///
/// Items are addressed by their output index. An item's own identifier is
/// derived from it and never equals the call identifier a result answers.
pub(crate) struct ResponseWriter {
    /// Response identifier. Nothing is stored under it.
    id: String,
    /// Model named in the response.
    model: String,
    /// Creation time.
    created: u64,
    /// The [`REPEATED`] request members, as one JSON object.
    request: Vec<u8>,
    /// Number of the next event.
    sequence: u64,
}

impl ResponseWriter {
    /// Starts the answer named `id` of `model` to the Responses `body`.
    pub(crate) fn for_body(body: &RequestJson, id: String, model: &str) -> Self {
        let mut request = b"{".to_vec();
        for (index, (name, absent)) in REPEATED.iter().enumerate() {
            let given = body.member(name).filter(|member| !member.is_null());
            let value = given.map_or_else(|| (*absent).to_owned(), |member| member.to_string());
            let comma = if index == 0 { "" } else { "," };
            request.extend_from_slice(format!("{comma}\"{name}\":{value}").as_bytes());
        }
        request.push(b'}');
        request.shrink_to_fit();
        Self {
            id,
            model: model.to_owned(),
            created: now(),
            request,
            sequence: 0,
        }
    }

    /// Identifier of the item at output `index`, starting with `kind`.
    fn item_id(&self, kind: &str, index: usize) -> String {
        let answer = self.id.strip_prefix("resp_").unwrap_or(&self.id);
        format!("{kind}_{answer}_{index}")
    }

    /// The message item at output `index` holding one `text` part, or none yet.
    pub(crate) fn message(&self, index: usize, text: Option<&str>, status: &str) -> Value {
        let content: Vec<Value> = text.map(text_part).into_iter().collect();
        json!({
            "id": self.item_id("msg", index), "type": "message", "status": status,
            "role": "assistant", "content": content,
        })
    }

    /// The function call item at output `index`.
    pub(crate) fn call(
        &self,
        index: usize,
        call_id: &str,
        name: &str,
        arguments: &str,
        status: &str,
    ) -> Value {
        json!({
            "id": self.item_id("fc", index), "type": "function_call", "status": status,
            "call_id": call_id, "name": name, "arguments": arguments,
        })
    }

    /// The response object holding `output`: still in progress without a
    /// `finish`, a Chat Completions finish reason, and otherwise completed, or
    /// incomplete at the output limit or a refusal.
    pub(crate) fn response(&self, finish: Option<&str>, output: Vec<Value>, usage: Value) -> Value {
        let incomplete = match finish {
            Some("length") => json!({"reason": "max_output_tokens"}),
            Some("content_filter") => json!({"reason": "content_filter"}),
            _ => Value::Null,
        };
        let mut response = json!({
            "id": self.id, "object": "response", "created_at": self.created,
            "status": finish.map_or("in_progress", status), "error": null,
            "incomplete_details": incomplete, "model": self.model, "output": output,
            "previous_response_id": null, "store": false, "usage": usage,
        });
        // The writer wrote this object, so it decodes; were it not to, the
        // response would only repeat less of its request.
        if let (Value::Object(response), Ok(request)) = (
            &mut response,
            serde_json::from_slice::<Map<String, Value>>(&self.request),
        ) {
            response.extend(request);
        }
        response
    }

    /// Announces the response, charging what it repeats of the request.
    ///
    /// # Errors
    ///
    /// Returns what [`Retained::grow`] returns.
    pub(crate) fn created(&mut self, kept: &mut Retained) -> Result<Value, Untranslated> {
        kept.grow(0, self.request.capacity(), 1)?;
        let response = self.response(None, Vec::new(), Value::Null);
        Ok(self.event("response.created", json!({"response": response})))
    }

    /// Opens the message at output `index`.
    pub(crate) fn message_opened(&mut self, index: usize) -> [Value; 2] {
        let item = self.message(index, None, "in_progress");
        [
            self.event(
                "response.output_item.added",
                json!({"output_index": index, "item": item}),
            ),
            self.event(
                "response.content_part.added",
                json!({"item_id": item["id"], "output_index": index, "content_index": 0, "part": text_part("")}),
            ),
        ]
    }

    /// Adds `delta` to the message at output `index`.
    pub(crate) fn text(&mut self, index: usize, delta: &str) -> Value {
        let id = self.item_id("msg", index);
        self.event(
            "response.output_text.delta",
            json!({"item_id": id, "output_index": index, "content_index": 0, "delta": delta, "logprobs": []}),
        )
    }

    /// Opens the call at output `index`.
    pub(crate) fn call_opened(&mut self, index: usize, call_id: &str, name: &str) -> Value {
        let item = self.call(index, call_id, name, "", "in_progress");
        self.event(
            "response.output_item.added",
            json!({"output_index": index, "item": item}),
        )
    }

    /// Adds argument text `delta` to the call at output `index`.
    pub(crate) fn arguments(&mut self, index: usize, delta: &str) -> Value {
        let id = self.item_id("fc", index);
        self.event(
            "response.function_call_arguments.delta",
            json!({"item_id": id, "output_index": index, "delta": delta}),
        )
    }

    /// Closes the finished `item`, which [`Self::message`] or [`Self::call`]
    /// wrote for output `index`.
    pub(crate) fn closed(&mut self, index: usize, item: &Value) -> Vec<Value> {
        let mut events = Vec::with_capacity(3);
        if let Some(part) = item.pointer("/content/0") {
            let at = json!({"item_id": item["id"], "output_index": index, "content_index": 0});
            let with = |name: &str, value: &Value| {
                let mut data = at.clone();
                data[name] = value.clone();
                data
            };
            let mut text = with("text", &part["text"]);
            text["logprobs"] = json!([]);
            events.push(self.event("response.output_text.done", text));
            events.push(self.event("response.content_part.done", with("part", part)));
        } else {
            events.push(self.event(
                "response.function_call_arguments.done",
                json!({
                    "item_id": item["id"], "output_index": index,
                    "name": item["name"], "arguments": item["arguments"],
                }),
            ));
        }
        events.push(self.event(
            "response.output_item.done",
            json!({"output_index": index, "item": item}),
        ));
        events
    }

    /// Ends the answer with its whole `output`, as [`Self::response`] writes it.
    pub(crate) fn ended(&mut self, finish: &str, output: Vec<Value>, usage: Value) -> Value {
        let response = self.response(Some(finish), output, usage);
        let kind = if status(finish) == "completed" {
            "response.completed"
        } else {
            "response.incomplete"
        };
        self.event(kind, json!({"response": response}))
    }

    /// Numbers the event `kind` carrying the members of the object `data`.
    fn event(&mut self, kind: &str, data: Value) -> Value {
        let mut event = json!({"type": kind, "sequence_number": self.sequence});
        self.sequence += 1;
        if let (Value::Object(event), Value::Object(data)) = (&mut event, data) {
            event.extend(data);
        }
        event
    }
}

/// Status of an answer, and of the item it ended in, for a Chat Completions
/// `finish` reason.
pub(crate) fn status(finish: &str) -> &'static str {
    if matches!(finish, "stop" | "tool_calls") {
        "completed"
    } else {
        "incomplete"
    }
}

/// The output text part holding `text`.
fn text_part(text: &str) -> Value {
    json!({"type": "output_text", "text": text, "annotations": [], "logprobs": []})
}
