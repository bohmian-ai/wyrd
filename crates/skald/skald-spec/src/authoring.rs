//! The authored Prompt contract and its one compilation path.
//!
//! A Prompt is authored once, with `provider` and `model`, in one of two
//! forms: **portable** (`system`, `messages`, `settings`, `response_format`)
//! or **native** (`format` plus a protocol `body`). [`AuthoredPrompt`] is the
//! durable form Cards store and hash; [`AuthoredPrompt::compile`] validates it
//! and builds the runtime [`Prompt`], whose serialized form is again the
//! authored form it came from.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{SkaldError, SkaldResult};
use crate::media::{MediaKind, MediaRef, MediaSource};
use crate::prompt::{
    Compiled, NamedFormat, Prompt, check_model, check_output_schema, media_placeholder_regex,
};
use crate::request::{ProviderName, ProviderRequest};
use crate::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicMessage, AnthropicMessagesRequest, AnthropicMessagesSettings,
    AnthropicOutputConfig, AnthropicOutputFormat, AnthropicSystem,
};
use crate::wire::google_generate::{
    GoogleContent, GoogleGenerateContentRequest, GoogleGenerateSettings, GoogleGenerationConfig,
    GooglePart,
};
use crate::wire::openai_chat::{
    OpenAiChatMessage, OpenAiChatRequest, OpenAiChatSettings, OpenAiContentPart, OpenAiJsonSchema,
    OpenAiMessageContent, OpenAiReasoningEffort, OpenAiResponseFormat, OpenAiStop,
};
use crate::wire::openai_responses::{OpenAiResponsesText, OpenAiTextResponseFormat};

/// Schema name every portable structured-output request carries.
///
/// Deterministic so inline and standalone Prompts compile identically; the
/// authored schema needs no separate name.
const RESPONSE_SCHEMA_NAME: &str = "response";

/// The authored Prompt: provider and model once, plus portable content or
/// one native protocol body.
///
/// Decoding refuses unknown fields; [`AuthoredPrompt::compile`] refuses a
/// mixed form, an invalid provider/format pair, and invalid settings, media,
/// or schemas. Neither performs IO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AuthoredPrompt {
    /// Inference family or configured native provider; never a deployment.
    pub provider: ProviderName,
    /// Provider model identifier, preserved verbatim including any slash.
    pub model: String,
    /// Native protocol format; present exactly when `body` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<PromptFormat>,
    /// Native protocol content and options, excluding `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Map<String, Value>>,
    /// Portable system text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Portable ordered user and assistant turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<PortableMessage>>,
    /// Portable generation settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<PortableSettings>,
    /// Structured output: one portable JSON Schema object, or a format its
    /// host names, which may also accompany a native `body`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_format: Option<ResponseFormat>,
}

/// An authored `response_format`.
///
/// A string or an object with `kind` is a [`NamedResponseFormat`]; any other
/// object is a JSON Schema. Both serialize exactly as authored.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum ResponseFormat {
    /// A format named by the embedding host, such as Wyrd's `verdict`.
    Named(NamedResponseFormat),
    /// One JSON Schema object; portable Prompts only.
    Schema(Map<String, Value>),
}

/// A named response format, such as Wyrd's `verdict`: the name alone, or
/// `{kind, data}` with a schema for the format's custom data.
///
/// Skald owns no names; the embedding host resolves them through
/// [`AuthoredPrompt::compile_with`], and an unresolved Prompt cannot render.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum NamedResponseFormat {
    /// The scalar form, such as `verdict`.
    Name(String),
    /// The expanded form, with an optional host-defined `data` schema.
    Expanded {
        /// The format name.
        kind: String,
        /// Host-defined schema of the format's custom data.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<Map<String, Value>>,
    },
}

impl NamedResponseFormat {
    /// The format name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) | Self::Expanded { kind: name, .. } => name,
        }
    }

    /// The declared custom-data schema, when the expanded form has one.
    #[must_use]
    pub fn data(&self) -> Option<&Map<String, Value>> {
        match self {
            Self::Name(_) => None,
            Self::Expanded { data, .. } => data.as_ref(),
        }
    }
}

impl<'de> Deserialize<'de> for NamedResponseFormat {
    /// Decodes a string as the scalar form and an object as the expanded
    /// form.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error for another JSON type, a missing
    /// `kind`, or a member other than `kind` and `data`.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The strict wire shape of the expanded form.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Expanded {
            /// The format name.
            kind: String,
            /// The custom-data schema.
            #[serde(default)]
            data: Option<Map<String, Value>>,
        }
        match Value::deserialize(deserializer)? {
            Value::String(name) => Ok(Self::Name(name)),
            object @ Value::Object(_) => {
                let Expanded { kind, data } =
                    serde_json::from_value(object).map_err(serde::de::Error::custom)?;
                Ok(Self::Expanded { kind, data })
            }
            _ => Err(serde::de::Error::custom(
                "a named response format is a name or an object with `kind`",
            )),
        }
    }
}

impl<'de> Deserialize<'de> for ResponseFormat {
    /// Decodes a string or an object holding `kind` as a named format, and
    /// any other object as a JSON Schema.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error for another JSON type and for a
    /// named format [`NamedResponseFormat`] refuses.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::Object(schema) if !schema.contains_key("kind") => Ok(Self::Schema(schema)),
            named @ (Value::String(_) | Value::Object(_)) => {
                NamedResponseFormat::deserialize(named)
                    .map(Self::Named)
                    .map_err(serde::de::Error::custom)
            }
            _ => Err(serde::de::Error::custom(
                "response_format is a JSON Schema object or a named format",
            )),
        }
    }
}

/// Native protocol formats a Prompt `body` may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PromptFormat {
    /// OpenAI Chat Completions.
    ChatCompletion,
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Messages,
    /// Google and Vertex GenerateContent.
    GenerateContent,
    /// Jev `systemone`.
    SystemOne,
    /// Google Gemini Decisions.
    Decisions,
}

/// One portable conversation turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PortableMessage {
    /// Turn author; system text lives only in `system`.
    pub role: PortableRole,
    /// Text, or ordered typed content blocks.
    pub content: PortableContent,
}

/// Author of a portable turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PortableRole {
    /// End-user turn.
    User,
    /// Prior model turn.
    Assistant,
}

/// Portable turn content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum PortableContent {
    /// Convenience form of one text block.
    Text(String),
    /// Ordered typed content blocks.
    Blocks(Vec<ContentBlock>),
}

/// One typed portable content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentBlock {
    /// Text, which may hold `{{name}}` placeholders.
    Text {
        /// Block text.
        text: String,
    },
    /// An image.
    Image {
        /// Literal media or one `${media:name}` binding.
        source: BlockSource,
    },
    /// A document.
    Document {
        /// Literal media or one `${media:name}` binding.
        source: BlockSource,
    },
}

/// Where an image or document block's media comes from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum BlockSource {
    /// One isolated `${media:name}` placeholder bound at run time.
    Binding(String),
    /// Literal media, mapped through the shared media helpers.
    Media(MediaSource),
}

/// The nine portable generation settings.
///
/// A setting the destination protocol cannot carry is refused, never dropped.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PortableSettings {
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Nucleus sampling mass in `[0, 1]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Positive output-token limit; required for Anthropic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Positive top-k sampling limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Nonempty stop strings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    /// Best-effort reproducibility seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    /// Presence penalty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    /// Frequency penalty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    /// Reasoning effort for reasoning models; Chat Completions only.
    ///
    /// `none` also lets a model that refuses function tools while reasoning
    /// accept them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// How much a reasoning model reasons before it answers.
///
/// The levels are the Chat Completions `reasoning_effort` values; a
/// destination without an effort control refuses the setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// No reasoning.
    None,
    /// The least reasoning a reasoning model allows.
    Minimal,
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// The most effort the model offers.
    Xhigh,
}

impl ReasoningEffort {
    /// The Chat Completions `reasoning_effort` value carrying this level.
    const fn openai(self) -> OpenAiReasoningEffort {
        match self {
            Self::None => OpenAiReasoningEffort::None,
            Self::Minimal => OpenAiReasoningEffort::Minimal,
            Self::Low => OpenAiReasoningEffort::Low,
            Self::Medium => OpenAiReasoningEffort::Medium,
            Self::High => OpenAiReasoningEffort::High,
            Self::Xhigh => OpenAiReasoningEffort::Xhigh,
        }
    }
}

/// One portable turn lowered to ordered text parts, media as isolated
/// `${media:name}` placeholders the shared binder later replaces.
struct Turn {
    /// Turn author.
    role: PortableRole,
    /// Ordered text parts.
    parts: Vec<String>,
    /// Whether the author wrote the content as one plain string.
    plain: bool,
}

impl AuthoredPrompt {
    /// Validates this authored Prompt and builds its runtime [`Prompt`].
    ///
    /// Native bodies get `model` inserted (except GenerateContent, whose model
    /// lives in the URL) and decode through the typed wire owner. Portable
    /// content lowers to the destination's typed request; literal media is
    /// then bound through the shared media binder, so per-provider source and
    /// MIME rules apply identically to both forms. The compiled Prompt keeps
    /// this authored form for serialization.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] naming the offending field for a
    /// model that is not literal configuration (blank, control characters, or
    /// placeholder syntax), a mixed or incomplete form, an invalid provider/format
    /// pair, `body.model`, an undecodable body, empty or misplaced content, a
    /// malformed binding, an out-of-range or unsupported setting, or native
    /// response settings beside a named `response_format`; and the media
    /// binder's error for a literal source its provider refuses.
    ///
    /// A named `response_format` compiles without structured output, and the
    /// Prompt refuses to render until compiled through
    /// [`compile_with`](Self::compile_with).
    pub fn compile(&self) -> SkaldResult<Prompt> {
        self.compile_resolved(None)
    }

    /// Compiles like [`compile`](Self::compile), resolving a named
    /// `response_format` to its JSON Schema through the host's `resolve`.
    ///
    /// The resolved schema becomes the request's structured output exactly as
    /// an authored schema would; the Prompt still serializes the authored
    /// name. `resolve` is not called for a schema or absent format.
    ///
    /// # Errors
    ///
    /// Returns `resolve`'s refusal, [`SkaldError::PromptInvalid`] at
    /// `response_format` for a resolved schema that is invalid for its
    /// destination, and every [`compile`](Self::compile) refusal.
    pub fn compile_with(
        &self,
        resolve: impl FnOnce(&NamedResponseFormat) -> SkaldResult<Map<String, Value>>,
    ) -> SkaldResult<Prompt> {
        let resolved = match &self.response_format {
            Some(ResponseFormat::Named(named)) => Some(resolve(named)?),
            _ => None,
        };
        self.compile_resolved(resolved)
    }

    /// Compiles with `resolved` as a named format's schema; a named format
    /// without one compiles without structured output and cannot render.
    ///
    /// # Errors
    ///
    /// Returns every [`compile`](Self::compile) refusal.
    pub(crate) fn compile_resolved(
        &self,
        mut resolved: Option<Map<String, Value>>,
    ) -> SkaldResult<Prompt> {
        check_model(&self.model)?;
        let named_resolved = resolved.is_some();
        let (named, schema) = match &self.response_format {
            Some(ResponseFormat::Named(named)) => (Some(named), resolved.take()),
            Some(ResponseFormat::Schema(schema)) => (None, Some(schema.clone())),
            None => (None, None),
        };
        let mut literals = Vec::new();
        let mut media_kinds = Vec::new();
        let request = match (self.format, &self.body) {
            (Some(format), Some(body)) => {
                let mut request = self.native_request(format, body)?;
                if named.is_some() {
                    named_output(&mut request, schema)?;
                }
                request
            }
            (None, None) => {
                self.portable_request(schema, named.is_none(), &mut literals, &mut media_kinds)?
            }
            (Some(_), None) => return Err(invalid("body", "native `format` requires a `body`")),
            (None, Some(_)) => return Err(invalid("format", "native `body` requires a `format`")),
        };
        let mut prompt = Prompt::new(request, self.model.clone())?;
        prompt.provider = Some(self.provider.clone());
        for (name, media) in &literals {
            prompt.bind_media_mut(name, media)?;
        }
        prompt.media_kinds = media_kinds;
        prompt.named_format = named.map(|named| NamedFormat {
            name: named.name().to_owned(),
            resolved: named_resolved,
        });
        prompt.authored = Some(std::sync::Arc::new(Compiled {
            authored: self.clone(),
            request: prompt.request.clone(),
            model: prompt.model.clone(),
            provider: prompt.provider.clone(),
        }));
        Ok(prompt)
    }

    /// Derives the native authored form of a runtime-built request.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] for a request kind no Prompt
    /// format carries, such as embeddings or a raw body.
    pub(crate) fn native(
        provider: ProviderName,
        model: &str,
        request: &ProviderRequest,
    ) -> SkaldResult<Self> {
        let (format, body) = match request {
            ProviderRequest::OpenAiChatCompletion(r) => (PromptFormat::ChatCompletion, to_body(r)?),
            ProviderRequest::OpenAiResponses(r) => (PromptFormat::Responses, to_body(r)?),
            ProviderRequest::AnthropicMessage(r) => (PromptFormat::Messages, to_body(r)?),
            ProviderRequest::GeminiGenerateContent(r) => {
                (PromptFormat::GenerateContent, to_body(r)?)
            }
            ProviderRequest::JevSystemOne(r) => (PromptFormat::SystemOne, to_body(r)?),
            ProviderRequest::GeminiDecisions(r) => (PromptFormat::Decisions, to_body(r)?),
            _ => {
                return Err(invalid(
                    "format",
                    "this request kind is not a Prompt format",
                ));
            }
        };
        Ok(Self {
            provider,
            model: model.to_owned(),
            format: Some(format),
            body: Some(body),
            system: None,
            messages: None,
            settings: None,
            response_format: None,
        })
    }

    /// Decodes the native body through the typed owner for `format`.
    ///
    /// The authored `model` is inserted into the body (GenerateContent keeps
    /// it in the URL instead) and the result decodes into the matching
    /// [`ProviderRequest`] variant; unknown native options survive decoding.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] for a portable field (a named
    /// `response_format` is not one) beside the body, a provider/format pair [`check_format`] refuses, `body.model`,
    /// or a body that does not decode as `format`.
    fn native_request(
        &self,
        format: PromptFormat,
        body: &Map<String, Value>,
    ) -> SkaldResult<ProviderRequest> {
        if let Some(field) = [
            ("system", self.system.is_some()),
            ("messages", self.messages.is_some()),
            ("settings", self.settings.is_some()),
            (
                "response_format",
                matches!(self.response_format, Some(ResponseFormat::Schema(_))),
            ),
        ]
        .into_iter()
        .find_map(|(field, set)| set.then_some(field))
        {
            return Err(invalid(
                field,
                "portable fields cannot accompany a native `body`",
            ));
        }
        check_format(&self.provider, format)?;
        if body.contains_key("model") {
            return Err(invalid(
                "body.model",
                "the model is `model`; remove it from the native body",
            ));
        }
        let mut body = body.clone();
        if format != PromptFormat::GenerateContent {
            body.insert("model".to_owned(), Value::String(self.model.clone()));
        }
        let body = Value::Object(body);
        let decoded = match format {
            PromptFormat::ChatCompletion => {
                serde_json::from_value(body).map(ProviderRequest::OpenAiChatCompletion)
            }
            PromptFormat::Responses => {
                serde_json::from_value(body).map(ProviderRequest::OpenAiResponses)
            }
            PromptFormat::Messages => {
                serde_json::from_value(body).map(ProviderRequest::AnthropicMessage)
            }
            PromptFormat::GenerateContent => {
                serde_json::from_value(body).map(ProviderRequest::GeminiGenerateContent)
            }
            PromptFormat::SystemOne => {
                serde_json::from_value(body).map(ProviderRequest::JevSystemOne)
            }
            PromptFormat::Decisions => {
                serde_json::from_value(body).map(ProviderRequest::GeminiDecisions)
            }
        };
        decoded.map_err(|error| invalid("body", &error.to_string()))
    }

    /// Lowers portable content to the provider's default format.
    ///
    /// Literal media sources are recorded in `literals` under generated
    /// placeholder names for [`compile`](Self::compile) to bind, and each
    /// binding's block kind in `media_kinds`. Every `${media:name}` token the
    /// author wrote, in any turn, is reserved before lowering so a generated
    /// literal name can never take an authored input's place. `strict` sets
    /// OpenAI's strict `json_schema` mode for `schema`.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] for a jev provider, an invalid
    /// output schema, a turn [`PortableMessage::lower`] refuses, no nonempty
    /// content, or a setting the destination refuses.
    fn portable_request(
        &self,
        schema: Option<Map<String, Value>>,
        strict: bool,
        literals: &mut Vec<(String, MediaRef)>,
        media_kinds: &mut Vec<(String, MediaKind)>,
    ) -> SkaldResult<ProviderRequest> {
        let format = match &self.provider {
            ProviderName::OpenAi | ProviderName::Custom(_) => PromptFormat::ChatCompletion,
            ProviderName::Anthropic => PromptFormat::Messages,
            ProviderName::Google | ProviderName::Vertex => PromptFormat::GenerateContent,
            ProviderName::Jev => {
                return Err(invalid(
                    "format",
                    "jev Prompts are native only; declare `format: system_one` and a `body`",
                ));
            }
        };
        if let Some(schema) = &schema {
            check_output_schema(
                &Value::Object(schema.clone()),
                "response_format",
                format == PromptFormat::ChatCompletion,
            )?;
        }
        let mut reserved = HashSet::new();
        for message in self.messages.iter().flatten() {
            message.reserve_media_names(&mut reserved);
        }
        let turns = self
            .messages
            .iter()
            .flatten()
            .map(|message| message.lower(literals, media_kinds, &mut reserved))
            .collect::<SkaldResult<Vec<_>>>()?;
        let has_content = self.system.as_deref().is_some_and(|text| !text.is_empty())
            || turns
                .iter()
                .any(|turn| turn.parts.iter().any(|part| !part.is_empty()));
        if !has_content {
            return Err(invalid(
                "messages",
                "a portable Prompt needs nonempty system or message content",
            ));
        }
        let settings = self.settings.clone().unwrap_or_default();
        let system = self.system.clone();
        Ok(match format {
            PromptFormat::Messages => ProviderRequest::AnthropicMessage(anthropic(
                &self.model,
                system,
                turns,
                &settings,
                schema,
            )?),
            PromptFormat::GenerateContent => {
                ProviderRequest::GeminiGenerateContent(google(system, turns, &settings, schema)?)
            }
            _ => ProviderRequest::OpenAiChatCompletion(openai_chat(
                &self.model,
                system,
                turns,
                &settings,
                schema,
                strict,
            )?),
        })
    }
}

impl PortableMessage {
    /// Adds every `${media:name}` token this turn's text and bindings carry
    /// to `reserved`, so literal media is never named after authored input.
    fn reserve_media_names(&self, reserved: &mut HashSet<String>) {
        let texts: Vec<&str> = match &self.content {
            PortableContent::Text(text) => vec![text],
            PortableContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text }
                    | ContentBlock::Image {
                        source: BlockSource::Binding(text),
                    }
                    | ContentBlock::Document {
                        source: BlockSource::Binding(text),
                    } => Some(text.as_str()),
                    ContentBlock::Image { .. } | ContentBlock::Document { .. } => None,
                })
                .collect(),
        };
        for text in texts {
            reserved.extend(
                media_placeholder_regex()
                    .captures_iter(text)
                    .map(|found| found[1].to_owned()),
            );
        }
    }

    /// Lowers this turn to ordered text parts, recording literal media and
    /// each binding's block kind.
    ///
    /// Each literal takes the first `__wyrd_media_<n>` name absent from
    /// `reserved` and reserves it, so literals never share a name with each
    /// other or with any authored media token.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] for media in an assistant turn,
    /// a binding that is not exactly one `${media:name}` placeholder, or one
    /// binding name declared as both image and document.
    fn lower(
        &self,
        literals: &mut Vec<(String, MediaRef)>,
        media_kinds: &mut Vec<(String, MediaKind)>,
        reserved: &mut HashSet<String>,
    ) -> SkaldResult<Turn> {
        let blocks = match &self.content {
            PortableContent::Text(text) => {
                return Ok(Turn {
                    role: self.role,
                    parts: vec![text.clone()],
                    plain: true,
                });
            }
            PortableContent::Blocks(blocks) => blocks,
        };
        let mut parts = Vec::with_capacity(blocks.len());
        for block in blocks {
            let (kind, source) = match block {
                ContentBlock::Text { text } => {
                    parts.push(text.clone());
                    continue;
                }
                ContentBlock::Image { source } => (MediaKind::Image, source),
                ContentBlock::Document { source } => (MediaKind::Document, source),
            };
            if self.role == PortableRole::Assistant {
                return Err(invalid(
                    "messages.content",
                    "image and document blocks belong in user turns",
                ));
            }
            parts.push(match source {
                BlockSource::Binding(binding) => {
                    let Some(name) = media_placeholder_regex()
                        .captures(binding)
                        .filter(|found| &found[0] == binding)
                        .map(|found| found[1].to_owned())
                    else {
                        return Err(invalid(
                            "messages.content.source",
                            "a media binding is exactly one `${media:name}` placeholder",
                        ));
                    };
                    match media_kinds.iter().find(|(declared, _)| *declared == name) {
                        Some((_, declared)) if *declared != kind => {
                            return Err(invalid(
                                "messages.content.source",
                                &format!(
                                    "media binding `{name}` is declared as both image and document"
                                ),
                            ));
                        }
                        Some(_) => {}
                        None => media_kinds.push((name, kind)),
                    }
                    binding.clone()
                }
                BlockSource::Media(source) => {
                    let mut index = literals.len();
                    while reserved.contains(&format!("__wyrd_media_{index}")) {
                        index += 1;
                    }
                    let name = format!("__wyrd_media_{index}");
                    reserved.insert(name.clone());
                    let placeholder = format!("${{media:{name}}}");
                    literals.push((
                        name,
                        MediaRef {
                            kind,
                            source: source.clone(),
                        },
                    ));
                    placeholder
                }
            });
        }
        Ok(Turn {
            role: self.role,
            parts,
            plain: false,
        })
    }
}

/// Sets a native request's structured output to a named format's resolved
/// `schema`, the way the portable lowering would; `None` leaves it unset
/// until the host resolves the name.
///
/// OpenAI output is non-strict: a named format's schema, such as the Verdict
/// schema with its `oneOf` locator and optional members, is outside OpenAI's
/// strict subset, and the host validates the whole response against it.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for a body that already declares
/// response settings, which a named format replaces, and for `system_one`,
/// which has no structured output.
fn named_output(
    request: &mut ProviderRequest,
    schema: Option<Map<String, Value>>,
) -> SkaldResult<()> {
    let conflict = |field: &str| {
        Err(invalid(
            field,
            "remove the body's response settings; the named `response_format` supplies them",
        ))
    };
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => {
            if request.response_format.is_some() {
                return conflict("body.response_format");
            }
            request.response_format = schema.map(|schema| OpenAiResponseFormat::JsonSchema {
                json_schema: OpenAiJsonSchema {
                    name: RESPONSE_SCHEMA_NAME.to_owned(),
                    description: None,
                    schema: Some(schema.into()),
                    strict: Some(false),
                },
            });
        }
        ProviderRequest::OpenAiResponses(request) => {
            if request
                .text
                .as_ref()
                .is_some_and(|text| text.format.is_some())
            {
                return conflict("body.text.format");
            }
            if let Some(schema) = schema {
                request
                    .text
                    .get_or_insert(OpenAiResponsesText { format: None })
                    .format = Some(OpenAiTextResponseFormat::JsonSchema {
                    name: RESPONSE_SCHEMA_NAME.to_owned(),
                    description: None,
                    schema: Some(schema.into()),
                    strict: Some(false),
                });
            }
        }
        ProviderRequest::AnthropicMessage(request) => {
            if request.output_config.is_some() {
                return conflict("body.output_config");
            }
            request.output_config = schema.map(|schema| AnthropicOutputConfig {
                format: AnthropicOutputFormat::JsonSchema {
                    schema: Value::Object(schema).into(),
                },
            });
        }
        ProviderRequest::GeminiGenerateContent(request) => {
            if let Some(config) = &request.settings.generation_config
                && let Some(field) = [
                    ("response_mime_type", config.response_mime_type.is_some()),
                    ("response_schema", config.response_schema.is_some()),
                    (
                        "response_json_schema",
                        config.response_json_schema.is_some(),
                    ),
                ]
                .into_iter()
                .find_map(|(field, set)| set.then_some(field))
            {
                return conflict(&format!("body.generation_config.{field}"));
            }
            if let Some(schema) = schema {
                let config = request.settings.generation_config.get_or_insert_default();
                config.response_mime_type = Some("application/json".to_owned());
                config.response_json_schema = Some(Value::Object(schema).into());
            }
        }
        _ => {
            return Err(invalid(
                "response_format",
                "this native format has no structured output",
            ));
        }
    }
    Ok(())
}

/// Refuses a provider/format pair the provider does not speak.
///
/// Custom providers pass; their capabilities are validated at use.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for field `format` when a built-in
/// provider does not accept `format`.
fn check_format(provider: &ProviderName, format: PromptFormat) -> SkaldResult<()> {
    let admitted = match provider {
        ProviderName::OpenAi => {
            matches!(
                format,
                PromptFormat::ChatCompletion | PromptFormat::Responses
            )
        }
        ProviderName::Anthropic => format == PromptFormat::Messages,
        ProviderName::Google => matches!(
            format,
            PromptFormat::GenerateContent | PromptFormat::Decisions
        ),
        ProviderName::Vertex => format == PromptFormat::GenerateContent,
        ProviderName::Jev => format == PromptFormat::SystemOne,
        // Custom capabilities are validated at use by the registered provider.
        ProviderName::Custom(_) => true,
    };
    if admitted {
        Ok(())
    } else {
        Err(invalid(
            "format",
            &format!(
                "provider {} does not accept format {}",
                provider,
                format_label(format)
            ),
        ))
    }
}

/// Builds the portable OpenAI Chat Completions request.
///
/// System text becomes the first message, plain turns stay text, block turns
/// become ordered text parts, and a schema becomes `json_schema` output
/// named [`RESPONSE_SCHEMA_NAME`], strict when `strict` is set. An authored
/// schema is strict; a named format's is not (see [`named_output`]).
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `top_k`, more than four stop
/// sequences, or an out-of-range sampling setting.
fn openai_chat(
    model: &str,
    system: Option<String>,
    turns: Vec<Turn>,
    settings: &PortableSettings,
    schema: Option<Map<String, Value>>,
    strict: bool,
) -> SkaldResult<OpenAiChatRequest> {
    let destination = "chat_completion";
    refuse(destination, "top_k", settings.top_k.is_some())?;
    let stop = stops(destination, settings.stop_sequences.as_ref(), 4)?;
    let mut messages = Vec::with_capacity(turns.len() + 1);
    if let Some(text) = system {
        messages.push(OpenAiChatMessage {
            role: "system".to_owned(),
            content: Some(OpenAiMessageContent::Text(text)),
            ..Default::default()
        });
    }
    messages.extend(turns.into_iter().map(|turn| {
        let content = if turn.plain {
            // A plain turn lowers to one part, which moves rather than copies.
            OpenAiMessageContent::Text(match <[String; 1]>::try_from(turn.parts) {
                Ok([text]) => text,
                Err(parts) => parts.concat(),
            })
        } else {
            OpenAiMessageContent::Parts(
                turn.parts
                    .into_iter()
                    .map(|text| OpenAiContentPart::Text { text })
                    .collect(),
            )
        };
        OpenAiChatMessage {
            role: role_name(turn.role, "assistant").to_owned(),
            content: Some(content),
            ..Default::default()
        }
    }));
    Ok(OpenAiChatRequest {
        model: model.to_owned(),
        messages,
        response_format: schema.map(|schema| OpenAiResponseFormat::JsonSchema {
            json_schema: OpenAiJsonSchema {
                name: RESPONSE_SCHEMA_NAME.to_owned(),
                description: None,
                schema: Some(schema.into()),
                strict: Some(strict),
            },
        }),
        stream: None,
        stream_options: None,
        tools: None,
        tool_choice: None,
        parallel_tool_calls: None,
        settings: OpenAiChatSettings {
            temperature: within(destination, "temperature", settings.temperature, 0.0, 2.0)?,
            top_p: within(destination, "top_p", settings.top_p, 0.0, 1.0)?,
            max_completion_tokens: positive(
                destination,
                "max_output_tokens",
                settings.max_output_tokens,
            )?,
            stop: stop.map(OpenAiStop::Many),
            seed: settings.seed,
            presence_penalty: within(
                destination,
                "presence_penalty",
                settings.presence_penalty,
                -2.0,
                2.0,
            )?,
            frequency_penalty: within(
                destination,
                "frequency_penalty",
                settings.frequency_penalty,
                -2.0,
                2.0,
            )?,
            reasoning_effort: settings.reasoning_effort.map(ReasoningEffort::openai),
            ..Default::default()
        },
    })
}

/// Builds the portable Anthropic Messages request.
///
/// Every turn becomes ordered text blocks and a schema becomes
/// `output_config` JSON-schema output.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `seed`, `reasoning_effort`, a
/// presence or frequency penalty, a missing or zero `max_output_tokens`, or an out-of-range
/// sampling setting.
fn anthropic(
    model: &str,
    system: Option<String>,
    turns: Vec<Turn>,
    settings: &PortableSettings,
    schema: Option<Map<String, Value>>,
) -> SkaldResult<AnthropicMessagesRequest> {
    let destination = "messages";
    refuse(destination, "seed", settings.seed.is_some())?;
    refuse(
        destination,
        "reasoning_effort",
        settings.reasoning_effort.is_some(),
    )?;
    refuse(
        destination,
        "presence_penalty",
        settings.presence_penalty.is_some(),
    )?;
    refuse(
        destination,
        "frequency_penalty",
        settings.frequency_penalty.is_some(),
    )?;
    let max_tokens = positive(destination, "max_output_tokens", settings.max_output_tokens)?
        .ok_or_else(|| {
            invalid(
                "settings.max_output_tokens",
                "anthropic requires an explicit max_output_tokens",
            )
        })?;
    Ok(AnthropicMessagesRequest {
        model: model.to_owned(),
        messages: turns
            .into_iter()
            .map(|turn| AnthropicMessage {
                role: role_name(turn.role, "assistant").to_owned(),
                content: turn
                    .parts
                    .into_iter()
                    .map(|text| AnthropicContentBlock::Text {
                        text,
                        cache_control: None,
                        citations: None,
                    })
                    .collect(),
            })
            .collect(),
        system: system.map(AnthropicSystem::Text),
        stream: None,
        tools: None,
        tool_choice: None,
        output_config: schema.map(|schema| AnthropicOutputConfig {
            format: AnthropicOutputFormat::JsonSchema {
                schema: Value::Object(schema).into(),
            },
        }),
        settings: AnthropicMessagesSettings {
            max_tokens,
            temperature: within(destination, "temperature", settings.temperature, 0.0, 1.0)?,
            top_p: within(destination, "top_p", settings.top_p, 0.0, 1.0)?,
            top_k: positive(destination, "top_k", settings.top_k)?,
            stop_sequences: stops(destination, settings.stop_sequences.as_ref(), usize::MAX)?,
            ..Default::default()
        },
    })
}

/// Builds the portable Google/Vertex GenerateContent request.
///
/// Assistant turns take the `model` role, system text becomes
/// `system_instruction`, and a schema becomes `response_json_schema` with a
/// JSON response MIME type, so it reaches Gemini as authored JSON Schema. An all-default generation config is omitted.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `reasoning_effort`, a seed
/// outside 32 bits, more
/// than five stop sequences, or an out-of-range sampling setting.
fn google(
    system: Option<String>,
    turns: Vec<Turn>,
    settings: &PortableSettings,
    schema: Option<Map<String, Value>>,
) -> SkaldResult<GoogleGenerateContentRequest> {
    let destination = "generate_content";
    refuse(
        destination,
        "reasoning_effort",
        settings.reasoning_effort.is_some(),
    )?;
    if let Some(seed) = settings.seed
        && i32::try_from(seed).is_err()
    {
        return Err(invalid(
            "settings.seed",
            "generate_content seeds are 32-bit integers",
        ));
    }
    let text_parts = |parts: Vec<String>| {
        parts
            .into_iter()
            .map(|text| GooglePart::Text { text })
            .collect()
    };
    let config = GoogleGenerationConfig {
        temperature: within(destination, "temperature", settings.temperature, 0.0, 2.0)?,
        top_p: within(destination, "top_p", settings.top_p, 0.0, 1.0)?,
        top_k: positive(destination, "top_k", settings.top_k)?,
        max_output_tokens: positive(destination, "max_output_tokens", settings.max_output_tokens)?,
        stop_sequences: stops(destination, settings.stop_sequences.as_ref(), 5)?,
        seed: settings.seed,
        presence_penalty: within(
            destination,
            "presence_penalty",
            settings.presence_penalty,
            -2.0,
            2.0,
        )?,
        frequency_penalty: within(
            destination,
            "frequency_penalty",
            settings.frequency_penalty,
            -2.0,
            2.0,
        )?,
        response_mime_type: schema.as_ref().map(|_| "application/json".to_owned()),
        response_json_schema: schema.map(|schema| Value::Object(schema).into()),
        ..Default::default()
    };
    Ok(GoogleGenerateContentRequest {
        contents: turns
            .into_iter()
            .map(|turn| GoogleContent {
                role: role_name(turn.role, "model").to_owned(),
                parts: text_parts(turn.parts),
            })
            .collect(),
        system_instruction: system.map(|text| GoogleContent {
            role: "user".to_owned(),
            parts: vec![GooglePart::Text { text }],
        }),
        tools: None,
        tool_config: None,
        settings: GoogleGenerateSettings {
            generation_config: (config != GoogleGenerationConfig::default()).then_some(config),
            ..Default::default()
        },
    })
}

/// Wire role for a portable turn, given the protocol's assistant role name.
const fn role_name(role: PortableRole, assistant: &'static str) -> &'static str {
    match role {
        PortableRole::User => "user",
        PortableRole::Assistant => assistant,
    }
}

/// Refuses a setting the destination protocol cannot carry.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `settings.<setting>` when
/// `present` is true.
fn refuse(destination: &str, setting: &str, present: bool) -> SkaldResult<()> {
    if present {
        Err(invalid(
            &format!("settings.{setting}"),
            &format!("{destination} does not support {setting}"),
        ))
    } else {
        Ok(())
    }
}

/// Passes a finite setting within `[low, high]`, narrowed to the wire's `f32`.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `settings.<setting>` when the
/// value is not finite or lies outside the range.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the value is range-checked to small protocol bounds before narrowing"
)]
fn within(
    destination: &str,
    setting: &str,
    value: Option<f64>,
    low: f64,
    high: f64,
) -> SkaldResult<Option<f32>> {
    match value {
        Some(value) if !value.is_finite() || value < low || value > high => Err(invalid(
            &format!("settings.{setting}"),
            &format!("{destination} accepts {setting} in [{low}, {high}]"),
        )),
        value => Ok(value.map(|value| value as f32)),
    }
}

/// Passes a positive integer setting.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `settings.<setting>` when the
/// value is zero.
fn positive(destination: &str, setting: &str, value: Option<u32>) -> SkaldResult<Option<u32>> {
    if value == Some(0) {
        return Err(invalid(
            &format!("settings.{setting}"),
            &format!("{destination} requires a positive {setting}"),
        ));
    }
    Ok(value)
}

/// Passes a nonempty list of at most `limit` nonempty stop strings.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for `settings.stop_sequences` when
/// the list is empty, longer than `limit`, or holds an empty string.
fn stops(
    destination: &str,
    value: Option<&Vec<String>>,
    limit: usize,
) -> SkaldResult<Option<Vec<String>>> {
    match value {
        Some(list)
            if list.is_empty() || list.len() > limit || list.iter().any(String::is_empty) =>
        {
            Err(invalid(
                "settings.stop_sequences",
                &format!("{destination} accepts 1 to {limit} nonempty stop sequences"),
            ))
        }
        value => Ok(value.cloned()),
    }
}

/// Serializes a typed request as a native body without its model.
///
/// # Errors
///
/// Returns a serialization error when the request cannot be serialized and
/// [`SkaldError::PromptInvalid`] for field `body` when it is not a JSON
/// object.
fn to_body(request: &impl Serialize) -> SkaldResult<Map<String, Value>> {
    let Value::Object(mut body) = serde_json::to_value(request).map_err(SkaldError::serialize)?
    else {
        return Err(invalid("body", "a native body is a JSON object"));
    };
    body.remove("model");
    Ok(body)
}

/// Authored spelling of a format for messages.
fn format_label(format: PromptFormat) -> String {
    match serde_json::to_value(format) {
        Ok(Value::String(name)) => name,
        _ => format!("{format:?}"),
    }
}

/// Builds the field-specific authoring refusal shared by the compiler and the
/// Prompt construction checks.
pub(crate) fn invalid(field: &str, message: &str) -> SkaldError {
    SkaldError::PromptInvalid {
        field: field.to_owned(),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests;
