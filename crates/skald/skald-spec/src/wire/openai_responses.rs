#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::wire::common::{SharedObjectSchema, TokenUsage};

crate::borrowed_as_self!(
    OpenAiReasoningEffort,
    OpenAiReasoningSummary,
    OpenAiResponsesToolChoiceMode,
    OpenAiResponsesAllowedToolsKind,
    OpenAiResponsesAllowedToolsMode,
    OpenAiResponsesHostedToolKind,
    OpenAiResponsesFunctionToolKind,
    OpenAiResponsesMcpToolKind,
    OpenAiResponsesCustomToolKind,
    OpenAiResponsesApplyPatchToolKind,
    OpenAiResponsesShellToolKind,
    OpenAiResponsesGrammarSyntax
);

crate::wire_contract! {
    /// `OpenAI` Responses API request body carried by a prompt or gateway call.
    ///
    /// `input` keeps the form the author or caller sent, either text shorthand or
    /// an item list, so the request serializes back without reshaping.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    pub struct OpenAiResponsesRequest as OpenAiResponsesRequestView {
        pub model: String,
        /// Conversation input, in the text or item form the author or caller sent.
        pub input: OpenAiResponsesInput,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub instructions: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub text: Option<OpenAiResponsesText>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tools: Option<Vec<OpenAiResponsesTool>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tool_choice: Option<OpenAiResponsesToolChoice>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub parallel_tool_calls: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub previous_response_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub stream: Option<bool>,
        #[serde(flatten)]
        pub settings: OpenAiResponsesSettings,
    }
}

crate::wire_contract! {
    /// Native OpenAI Responses generation settings flattened into the request body.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    pub struct OpenAiResponsesSettings as OpenAiResponsesSettingsView {
        /// Sampling temperature.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub temperature: Option<f32>,
        /// Nucleus sampling probability.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub top_p: Option<f32>,
        /// Maximum output-token count.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub max_output_tokens: Option<u32>,
        /// OpenAI Responses reasoning configuration.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub reasoning: Option<OpenAiReasoning>,
        /// Whether the provider may store the response.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub store: Option<bool>,
        /// Additional response fields to include.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub include: Option<Vec<String>>,
        /// Provider metadata object.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub metadata: Option<Map<String, Value>>,
        /// Unmodeled OpenAI Responses fields, flattened to the native request location.
        #[serde(flatten)]
        pub extra: Map<String, Value>,
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesText as OpenAiResponsesTextView {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub format: Option<OpenAiTextResponseFormat>,
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiReasoning as OpenAiReasoningView {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub effort: Option<OpenAiReasoningEffort>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub summary: Option<OpenAiReasoningSummary>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub generate_summary: Option<OpenAiReasoningSummary>,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningSummary {
    Auto,
    Concise,
    Detailed,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum OpenAiTextResponseFormat as OpenAiTextResponseFormatView {
        Text,
        JsonObject,
        JsonSchema {
            name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            description: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            schema: Option<SharedObjectSchema>,
            #[serde(skip_serializing_if = "Option::is_none")]
            strict: Option<bool>,
        },
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(untagged)]
    pub enum OpenAiResponsesToolChoice as OpenAiResponsesToolChoiceView {
        Mode(OpenAiResponsesToolChoiceMode),
        Allowed(OpenAiResponsesAllowedToolsChoice),
        Hosted(OpenAiResponsesHostedToolChoice),
        Function(OpenAiResponsesFunctionToolChoice),
        Mcp(OpenAiResponsesMcpToolChoice),
        Custom(OpenAiResponsesCustomToolChoice),
        ApplyPatch(OpenAiResponsesApplyPatchToolChoice),
        Shell(OpenAiResponsesShellToolChoice),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesToolChoiceMode {
    None,
    Auto,
    Required,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesAllowedToolsChoice as OpenAiResponsesAllowedToolsChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesAllowedToolsKind,
        pub mode: OpenAiResponsesAllowedToolsMode,
        pub tools: Vec<Map<String, Value>>,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesAllowedToolsKind {
    AllowedTools,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesAllowedToolsMode {
    Auto,
    Required,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesHostedToolChoice as OpenAiResponsesHostedToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesHostedToolKind,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesHostedToolKind {
    FileSearch,
    WebSearchPreview,
    Computer,
    ComputerUsePreview,
    ComputerUse,
    #[serde(rename = "web_search_preview_2025_03_11")]
    WebSearchPreview20250311,
    ImageGeneration,
    CodeInterpreter,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesFunctionToolChoice as OpenAiResponsesFunctionToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesFunctionToolKind,
        pub name: String,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesFunctionToolKind {
    Function,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesMcpToolChoice as OpenAiResponsesMcpToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesMcpToolKind,
        pub server_label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub name: Option<String>,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesMcpToolKind {
    Mcp,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesCustomToolChoice as OpenAiResponsesCustomToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesCustomToolKind,
        pub name: String,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesCustomToolKind {
    Custom,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesApplyPatchToolChoice as OpenAiResponsesApplyPatchToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesApplyPatchToolKind,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesApplyPatchToolKind {
    ApplyPatch,
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesShellToolChoice as OpenAiResponsesShellToolChoiceView {
        #[serde(rename = "type")]
        pub kind: OpenAiResponsesShellToolKind,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesShellToolKind {
    #[serde(rename = "shell")]
    Shell,
}

/// OpenAI Responses `input`: the text shorthand for one user message, or an
/// ordered list of input items.
///
/// Both forms decode and re-encode unchanged, so a relayed request keeps the
/// form its caller sent. Editing the conversation first expands the text
/// shorthand into the single user message it stands for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum OpenAiResponsesInput {
    /// Text shorthand for one user message carrying one `input_text` part.
    Text(String),
    /// Ordered input items. Easy input messages (`{"role", "content"}` with
    /// no `type`, or with text `content`) decode as the message item they
    /// stand for.
    Items(
        #[serde(deserialize_with = "easy_items")]
        #[cfg_attr(feature = "schemars", schemars(schema_with = "input_items_schema"))]
        Vec<OpenAiResponseItem>,
    ),
}

/// JSON Schema of the item list [`easy_items`] accepts.
///
/// The derived schema would publish only canonical [`OpenAiResponseItem`]s,
/// rejecting the easy input messages the decoder accepts. Each item is
/// therefore a canonical item or an `OpenAiEasyInputMessage`: a `role` and
/// text or content-part `content`, with `type` omitted or `message`. The easy
/// message is registered as a named definition so generated declarations name
/// it; decoded and re-encoded items stay canonical.
#[cfg(feature = "schemars")]
fn input_items_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    /// Definition name of the easy input message: the key it is registered
    /// under and the target of each item's `$ref`, so both stay identical.
    const EASY: &str = "OpenAiEasyInputMessage";
    let item = generator.subschema_for::<OpenAiResponseItem>();
    let parts = generator.subschema_for::<Vec<OpenAiResponseContentPart>>();
    let easy = serde_json::json!({
        "description": "Easy input message: `type` may be omitted and `content` may be text.",
        "type": "object",
        "required": ["content", "role"],
        "properties": {
            "content": {"anyOf": [{"type": "string"}, parts]},
            "role": {"type": "string"},
            "type": {"type": "string", "enum": ["message"]}
        }
    });
    generator.definitions_mut().insert(EASY.to_owned(), easy);
    let easy_ref = format!("#{}/{EASY}", generator.settings().definitions_path);
    schemars::json_schema!({
        "type": "array",
        "items": {"anyOf": [item, {"$ref": easy_ref}]}
    })
}

/// Decodes the item list of [`OpenAiResponsesInput::Items`].
///
/// `OpenAI` accepts a message item with no `type` and with text `content`,
/// and stock clients such as the Agents SDK send that form. Each item decodes
/// as an [`OpenAiResponsesInputItem`] and normalizes to the typed item it
/// stands for: an easy message becomes a `message` whose text `content` is one
/// `input_text` part (one `output_text` part for an `assistant` message).
/// Canonical items decode unchanged.
///
/// # Errors
///
/// Returns the deserializer's error when the input is not an array or an item
/// is neither a canonical item nor an easy input message.
fn easy_items<'de, D>(deserializer: D) -> Result<Vec<OpenAiResponseItem>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let items = Vec::<
        OpenAiResponsesInputItem<OpenAiResponseItem, String, OpenAiResponseContentPart>,
    >::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .map(OpenAiResponsesInputItem::normalize)
        .collect())
}

/// One `input` list item: a canonical item, else an easy input message.
///
/// Canonical items decode first. An easy message omits `type` or sets it to
/// `message` (an explicit `null` is refused), and requires `role` and
/// `content`, which may be text. Owned decoding instantiates the item, text
/// and part types with the owned contracts and normalizes the result; request
/// validation instantiates them with their borrowed projections, so both
/// accept exactly the same items.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OpenAiResponsesInputItem<Item, Text, Part> {
    /// A canonical input item.
    Canonical(Item),
    /// An easy input message.
    Easy {
        /// The `message` discriminator, defaulted when missing.
        #[serde(rename = "type", default)]
        kind: OpenAiEasyMessageKind,
        /// Message author role.
        role: Text,
        /// Text, or content parts.
        content: OpenAiEasyMessageContent<Text, Part>,
    },
}

/// The discriminator an easy input message may carry.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiEasyMessageKind {
    /// A message item.
    #[default]
    Message,
}

/// An easy input message's `content`: text, or content parts.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum OpenAiEasyMessageContent<Text, Part> {
    /// Text content, normalized to one text part.
    Text(Text),
    /// Content parts.
    Parts(Vec<Part>),
}

impl OpenAiResponsesInputItem<OpenAiResponseItem, String, OpenAiResponseContentPart> {
    /// The typed item this input item stands for, moving its text: an easy
    /// message's text becomes one `output_text` part for an `assistant` and
    /// one `input_text` part otherwise.
    fn normalize(self) -> OpenAiResponseItem {
        match self {
            Self::Canonical(item) => item,
            Self::Easy { role, content, .. } => {
                let content = match content {
                    OpenAiEasyMessageContent::Parts(parts) => parts,
                    OpenAiEasyMessageContent::Text(text) if role == "assistant" => {
                        vec![OpenAiResponseContentPart::OutputText { text }]
                    }
                    OpenAiEasyMessageContent::Text(text) => {
                        vec![OpenAiResponseContentPart::InputText { text }]
                    }
                };
                OpenAiResponseItem::Message { role, content }
            }
        }
    }
}

/// Borrowed validation projection of [`OpenAiResponsesInput`]: the same
/// forms, with items decoded through the shared [`OpenAiResponsesInputItem`].
#[derive(Deserialize)]
#[serde(untagged)]
pub enum OpenAiResponsesInputView<'a> {
    /// Text shorthand.
    Text(&'a str),
    /// Ordered input items.
    Items(
        #[serde(borrow)]
        Vec<
            OpenAiResponsesInputItem<
                OpenAiResponseItemView<'a>,
                &'a str,
                OpenAiResponseContentPartView<'a>,
            >,
        >,
    ),
}

impl<'a> crate::wire::borrowed::Borrowed<'a> for OpenAiResponsesInput {
    type View = OpenAiResponsesInputView<'a>;
}

impl OpenAiResponsesInput {
    /// The input as items: the items themselves, or the one user message the
    /// text shorthand stands for.
    #[must_use]
    pub fn items(&self) -> Cow<'_, [OpenAiResponseItem]> {
        match self {
            Self::Text(text) => Cow::Owned(vec![Self::user_message(text.clone())]),
            Self::Items(items) => Cow::Borrowed(items),
        }
    }

    /// Mutable items, expanding the text shorthand into its one user message
    /// first so edits apply to the equivalent item form.
    ///
    /// # Panics
    ///
    /// Never in practice: the text form is replaced by the item form before
    /// the items are borrowed.
    pub fn items_mut(&mut self) -> &mut Vec<OpenAiResponseItem> {
        if let Self::Text(text) = self {
            *self = Self::Items(vec![Self::user_message(std::mem::take(text))]);
        }
        match self {
            Self::Items(items) => items,
            Self::Text(_) => unreachable!("the text shorthand was expanded above"),
        }
    }

    /// The user message equivalent to the text shorthand `text`.
    fn user_message(text: String) -> OpenAiResponseItem {
        OpenAiResponseItem::Message {
            role: "user".to_owned(),
            content: vec![OpenAiResponseContentPart::InputText { text }],
        }
    }
}

impl From<Vec<OpenAiResponseItem>> for OpenAiResponsesInput {
    /// Wraps `items` as the item form.
    fn from(items: Vec<OpenAiResponseItem>) -> Self {
        Self::Items(items)
    }
}

crate::wire_contract! {
    /// One Responses item: conversation input, model output, or model output
    /// replayed as input.
    ///
    /// Without stored provider state a caller continues by sending earlier items
    /// back, so each variant keeps every field its replay needs.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OpenAiResponseItem as OpenAiResponseItemView {
        /// Text and media from one role.
        Message {
            /// Speaker, such as `user` or `assistant`.
            role: String,
            /// Content parts, in order.
            content: Vec<OpenAiResponseContentPart>,
        },
        /// The model's request that the caller run one function, identified by
        /// `namespace` and `name` together.
        FunctionCall {
            /// Identifier the matching `function_call_output` repeats.
            call_id: String,
            /// Function name, without its namespace.
            name: String,
            /// Namespace declaring the function, absent for an ordinary one. A
            /// replayed call must keep it: `name` alone identifies a different
            /// function.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            namespace: Option<String>,
            /// Arguments as the JSON text the model wrote, which may be
            /// malformed.
            arguments: String,
        },
        /// The caller's result for one function call.
        FunctionCallOutput {
            /// `call_id` of the call this answers.
            call_id: String,
            /// Tool result, as text or as content parts.
            output: OpenAiFunctionCallOutput,
        },
        /// The model's reasoning, replayed to keep it across turns.
        Reasoning {
            /// Provider item identity, required to replay the item statelessly.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            id: Option<String>,
            /// Reasoning summary parts, replayed as returned.
            #[serde(default)]
            summary: Vec<OpenAiReasoningSummaryPart>,
            /// Opaque reasoning state returned when `reasoning.encrypted_content`
            /// is included, required to replay the item without stored state.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            encrypted_content: Option<String>,
        },
        /// A file already uploaded to the provider.
        InputFile {
            /// Provider file identifier.
            file_id: String,
        },
        /// An image for the model to see.
        InputImage {
            /// URL or data URL of the image.
            image_url: String,
            /// Resolution the model sees it at; the provider chooses when absent.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            detail: Option<String>,
        },
        /// Opaque provider-native compaction item returned by `/v1/responses/compact`
        /// and replayed verbatim in subsequent Responses requests.
        Compaction {
            /// Provider item identifier, when supplied.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            id: Option<String>,
            /// Opaque encrypted continuation state preserved and replayed verbatim.
            encrypted_content: String,
        },
    }
}

crate::wire_contract! {
    /// A Responses tool result: text, or content parts such as `input_text`.
    ///
    /// `OpenAI` accepts both forms, and the Agents SDK sends parts. The form the
    /// caller sent is kept so the item re-encodes unchanged.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(untagged)]
    pub enum OpenAiFunctionCallOutput as OpenAiFunctionCallOutputView {
        /// Plain text result.
        Text(String),
        /// Content parts.
        Parts(Vec<OpenAiResponseContentPart>),
    }
}

impl OpenAiFunctionCallOutput {
    /// The result's text: the text form itself, or the concatenated text of
    /// every `input_text` and `output_text` part, skipping non-text parts.
    #[must_use]
    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Self::Text(text) => Cow::Borrowed(text),
            Self::Parts(parts) => Cow::Owned(
                parts
                    .iter()
                    .filter_map(|part| match part {
                        OpenAiResponseContentPart::InputText { text }
                        | OpenAiResponseContentPart::OutputText { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect(),
            ),
        }
    }
}

impl From<String> for OpenAiFunctionCallOutput {
    /// Wraps `text` as the text form.
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

crate::wire_contract! {
    /// One part of a Responses reasoning item summary.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OpenAiReasoningSummaryPart as OpenAiReasoningSummaryPartView {
        /// Summary text.
        SummaryText {
            /// Summary text content.
            text: String,
        },
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OpenAiResponseContentPart as OpenAiResponseContentPartView {
        InputText {
            text: String,
        },
        OutputText {
            text: String,
        },
        InputImage {
            image_url: String,
            #[serde(default)]
            detail: Option<String>,
        },
        InputFile {
            file_id: String,
        },
    }
}

crate::wire_contract! {
    /// A function declaration, the same at the top level and in a namespace.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    pub struct OpenAiResponsesFunctionTool as OpenAiResponsesFunctionToolView {
        /// Function name, unique among its siblings.
        pub name: String,
        /// What the function does, as shown to the model.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub description: Option<String>,
        /// JSON Schema of the arguments.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub parameters: Option<Map<String, Value>>,
        /// Whether the provider enforces the schema strictly.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub strict: Option<bool>,
    }
}

crate::wire_contract! {
    /// One member of a namespace. Only functions decode, so a namespace can
    /// carry neither a provider-hosted tool nor another namespace.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OpenAiResponsesNamespaceTool as OpenAiResponsesNamespaceToolView {
        /// A function the caller runs.
        Function(OpenAiResponsesFunctionTool),
    }
}

crate::wire_contract! {
    /// One tool a Responses request offers the model: functions the caller runs,
    /// alone or in a namespace, or a tool the provider runs.
    ///
    /// A tool of any other `type` does not decode, so an unsupported hosted tool
    /// is refused rather than dropped.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum OpenAiResponsesTool as OpenAiResponsesToolView {
        /// A function the caller runs.
        Function(OpenAiResponsesFunctionTool),
        /// Functions the caller runs, grouped under a shared namespace. A call
        /// to one carries both its own name and the namespace's.
        Namespace {
            /// Name each call to a member function carries as its namespace.
            name: String,
            /// What the namespace offers, as shown to the model.
            description: String,
            /// The member functions, with their own names and schemas.
            tools: Vec<OpenAiResponsesNamespaceTool>,
        },
        /// Provider-hosted web search.
        WebSearchPreview {},
        /// Provider-hosted search over uploaded files.
        FileSearch {
            /// Vector stores to search.
            vector_store_ids: Vec<String>,
        },
        /// Provider-hosted code execution.
        CodeInterpreter {},
        /// Provider-hosted image generation.
        ImageGeneration {},
        /// Tools of a remote MCP server the provider calls.
        Mcp {
            /// Name each call to the server carries.
            server_label: String,
            /// URL the provider reaches the server at.
            server_url: String,
            /// Tools the model may call; every tool when absent.
            allowed_tools: Option<Vec<String>>,
        },
        /// A tool the caller runs that takes free text instead of JSON arguments.
        Custom {
            /// Tool name.
            name: String,
            /// What the tool does, as shown to the model.
            #[serde(skip_serializing_if = "Option::is_none")]
            description: Option<String>,
            /// Form its input must take; any text when absent.
            #[serde(skip_serializing_if = "Option::is_none")]
            format: Option<OpenAiResponsesCustomToolFormat>,
        },
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum OpenAiResponsesCustomToolFormat as OpenAiResponsesCustomToolFormatView {
        Text,
        Grammar { grammar: OpenAiResponsesGrammar },
    }
}

crate::wire_contract! {
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct OpenAiResponsesGrammar as OpenAiResponsesGrammarView {
        pub definition: String,
        pub syntax: OpenAiResponsesGrammarSyntax,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OpenAiResponsesGrammarSyntax {
    Lark,
    Regex,
}

/// `POST /v1/responses/compact` request body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesCompactRequest {
    /// Model identifier used for native compaction.
    pub model: String,
    /// Conversation input items or text to compact.
    pub input: OpenAiResponsesInput,
    /// Authoritative instructions preserved during compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Optional previous response identifier when chaining server-managed state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
}

impl From<&OpenAiResponsesRequest> for OpenAiResponsesCompactRequest {
    /// Builds a native compaction request from a prepared Responses request,
    /// preserving its model, input items, instructions, and response chain id.
    fn from(request: &OpenAiResponsesRequest) -> Self {
        Self {
            model: request.model.clone(),
            input: request.input.clone(),
            instructions: request.instructions.clone(),
            previous_response_id: request.previous_response_id.clone(),
        }
    }
}

/// `POST /v1/responses/compact` response body.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesCompactResponse {
    /// Provider compaction response identifier.
    pub id: String,
    /// Object discriminator (typically `"response.compaction"`).
    #[serde(default)]
    pub object: String,
    /// Unix timestamp when the compaction response was created.
    #[serde(default)]
    pub created_at: u64,
    /// Compacted output items to replay verbatim in subsequent Responses requests.
    pub output: Vec<OpenAiResponseItem>,
    /// Provider-reported token usage for the compaction call.
    #[serde(default)]
    pub usage: Option<OpenAiResponsesUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesResponse {
    pub id: String,
    pub object: String,
    pub model: String,
    pub status: String,
    pub created_at: u64,
    pub output: Vec<OpenAiResponseItem>,
    #[serde(default)]
    pub usage: Option<OpenAiResponsesUsage>,
    #[serde(default)]
    pub previous_response_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default)]
    pub input_tokens_details: Option<OpenAiResponsesInputTokensDetails>,
    #[serde(default)]
    pub output_tokens_details: Option<OpenAiResponsesOutputTokensDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesInputTokensDetails {
    pub cached_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OpenAiResponsesOutputTokensDetails {
    pub reasoning_tokens: u64,
}

impl From<OpenAiResponsesUsage> for TokenUsage {
    fn from(u: OpenAiResponsesUsage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: u
                .input_tokens_details
                .map_or(0, |details| details.cached_tokens),
            reasoning_tokens: u
                .output_tokens_details
                .map_or(0, |details| details.reasoning_tokens),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OpenAiResponsesStreamEvent {
    #[serde(rename = "response.created")]
    ResponseCreated { response: OpenAiResponsesResponse },
    #[serde(rename = "response.in_progress")]
    ResponseInProgress { response: OpenAiResponsesResponse },
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded {
        output_index: u32,
        item: OpenAiResponseItem,
    },
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta {
        item_id: String,
        output_index: u32,
        delta: String,
    },
    #[serde(rename = "response.output_text.done")]
    OutputTextDone {
        item_id: String,
        output_index: u32,
        text: String,
    },
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta { item_id: String, delta: String },
    #[serde(rename = "response.function_call_arguments.done")]
    FunctionCallArgumentsDone { item_id: String, arguments: String },
    #[serde(rename = "response.completed")]
    ResponseCompleted { response: OpenAiResponsesResponse },
    #[serde(rename = "response.failed")]
    ResponseFailed { response: OpenAiResponsesResponse },
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Value, json};

    use super::{
        OpenAiResponseContentPart, OpenAiResponseItem, OpenAiResponsesRequest,
        OpenAiResponsesRequestView,
    };

    /// Both `input` forms re-encode exactly as sent, and editing text
    /// shorthand expands it into the user message it stands for first.
    ///
    /// # Panics
    ///
    /// Panics when a form does not round-trip or the expansion differs.
    #[test]
    fn responses_input_keeps_its_form_until_edited() {
        let items = json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]);
        for input in [json!("hi"), items.clone()] {
            let body = json!({"model": "m", "input": input, "truncation": "auto"});
            let request: OpenAiResponsesRequest =
                serde_json::from_value(body.clone()).expect("both input forms decode");
            assert_eq!(serde_json::to_value(&request).expect("encodes"), body);
            assert_eq!(
                serde_json::to_value(request.input.items()).expect("encodes"),
                items
            );
        }

        let mut request: OpenAiResponsesRequest =
            serde_json::from_value(json!({"model": "m", "input": "hi"})).expect("decodes");
        request.input.items_mut().push(OpenAiResponseItem::Message {
            role: "assistant".to_owned(),
            content: vec![OpenAiResponseContentPart::OutputText {
                text: "hello".to_owned(),
            }],
        });
        assert_eq!(
            serde_json::to_value(&request.input).expect("encodes"),
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]}
            ])
        );
    }

    /// The published input schema names the easy input message beside the
    /// canonical item, so schema consumers accept what the decoder accepts.
    ///
    /// # Panics
    ///
    /// Panics when the input item schema omits either alternative or the easy
    /// message stops requiring `role` and `content`.
    #[cfg(feature = "schemars")]
    #[test]
    fn input_items_schema_admits_easy_messages() {
        let root = schemars::schema_for!(OpenAiResponsesRequest);
        let schema = serde_json::to_value(&root).expect("schema encodes");
        let input = &schema["$defs"]["OpenAiResponsesInput"]["anyOf"];
        assert_eq!(
            input[1]["items"]["anyOf"],
            json!([
                {"$ref": "#/$defs/OpenAiResponseItem"},
                {"$ref": "#/$defs/OpenAiEasyInputMessage"}
            ])
        );
        let easy = &schema["$defs"]["OpenAiEasyInputMessage"];
        assert_eq!(easy["required"], json!(["content", "role"]));
        assert_eq!(easy["properties"]["type"]["enum"], json!(["message"]));
    }

    /// The Agents SDK's request decodes: easy input messages with no `type`
    /// and text `content` become typed messages, an assistant's text becomes
    /// `output_text`, and replayed function items decode alongside them, including a tool
    /// result sent as content parts.
    ///
    /// # Panics
    ///
    /// Panics when the body does not decode or an item has the wrong shape.
    #[test]
    fn easy_input_messages_decode_as_typed_messages() {
        let request: OpenAiResponsesRequest = serde_json::from_value(json!({
            "model": "openai/gpt-6-luna",
            "instructions": "Call echo.",
            "input": [
                {"role": "user", "content": "go"},
                {"type": "message", "role": "assistant", "content": "ok"},
                {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "echo", "arguments": "{}", "status": "completed"},
                {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "hi"}]}
            ],
            "include": [],
            "stream": false,
            "reasoning": {"effort": "medium"}
        }))
        .expect("the Agents SDK body decodes");
        assert_eq!(
            serde_json::to_value(&request.input).expect("encodes"),
            json!([
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]},
                {"type": "function_call", "call_id": "c1", "name": "echo", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "hi"}]}
            ])
        );
    }

    /// A request declaring `tool` and replaying `call`.
    fn namespaced(tool: &Value, call: &Value) -> Value {
        json!({
            "model": "m",
            "input": [call, {"type": "function_call_output", "call_id": "c1", "output": "found"}],
            "tools": [{"type": "function", "name": "lookup", "parameters": {"type": "object"}}, tool]
        })
    }

    /// A namespace keeps its functions' names and schemas, and a call keeps
    /// the namespace that tells it from an ordinary function of the same name.
    #[test]
    fn namespaces_and_call_identity_round_trip() {
        let tool = json!({
            "type": "namespace",
            "name": "crm",
            "description": "Customer records.",
            "tools": [{
                "type": "function",
                "name": "lookup",
                "description": "Find a customer.",
                "parameters": {"type": "object", "properties": {"id": {"type": "string"}}},
                "strict": false
            }]
        });
        let call = json!({"type": "function_call", "call_id": "c1", "name": "lookup", "namespace": "crm", "arguments": "{}"});
        let body = namespaced(&tool, &call);

        let request = OpenAiResponsesRequest::deserialize(&body).expect("namespaces decode");

        assert_eq!(serde_json::to_value(&request).expect("encodes"), body);
        assert!(OpenAiResponsesRequestView::deserialize(&body).is_ok());
    }

    /// Malformed namespaces and call identities are refused by the owned
    /// contract and by its borrowed projection. A namespace cannot smuggle in
    /// a hosted tool or a nested namespace.
    #[test]
    fn malformed_namespaces_are_refused() {
        let call = json!({"type": "function_call", "call_id": "c1", "name": "lookup", "namespace": "crm", "arguments": "{}"});
        let namespace = |tools: Value| json!({"type": "namespace", "name": "crm", "description": "d", "tools": tools});
        let valid = namespace(json!([{"type": "function", "name": "lookup"}]));
        let misnamed = json!({"type": "function_call", "call_id": "c1", "name": "lookup", "namespace": 7, "arguments": "{}"});
        for (tool, call) in [
            (
                json!({"type": "namespace", "name": "crm", "description": "d"}),
                &call,
            ),
            (
                json!({"type": "namespace", "description": "d", "tools": []}),
                &call,
            ),
            (
                json!({"type": "namespace", "name": "crm", "tools": []}),
                &call,
            ),
            (
                namespace(json!({"type": "function", "name": "lookup"})),
                &call,
            ),
            (namespace(json!([{"name": "lookup"}])), &call),
            (namespace(json!([{"type": "function"}])), &call),
            (
                namespace(json!([{"type": "function", "name": "lookup", "parameters": "{}"}])),
                &call,
            ),
            (namespace(json!([{"type": "web_search_preview"}])), &call),
            (namespace(json!([{"type": "web_search"}])), &call),
            (namespace(json!([valid.clone()])), &call),
            (valid.clone(), &misnamed),
        ] {
            let body = namespaced(&tool, call);
            assert!(
                OpenAiResponsesRequest::deserialize(&body).is_err(),
                "{body}"
            );
            assert!(
                OpenAiResponsesRequestView::deserialize(&body).is_err(),
                "{body}"
            );
        }
    }
}
