use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::authoring::{AuthoredPrompt, invalid};
use crate::error::{SkaldError, SkaldResult};
use crate::media::{MAX_MEDIA_FILE_BYTES, MediaKind, MediaRef, MediaSource};
use crate::request::{ProviderName, ProviderRequest};
use crate::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicDocumentSource, AnthropicImageSource, AnthropicMessagesRequest,
    AnthropicMessagesSettings, AnthropicSystem, AnthropicSystemBlock,
};
use crate::wire::common::SharedSchema;
use crate::wire::google_decisions::{
    GoogleDecisionsContent, GoogleDecisionsInput, GoogleDecisionsRequest,
};
use crate::wire::google_generate::{
    GoogleContent, GoogleFileData, GoogleGenerateContentRequest, GoogleGenerateSettings,
    GoogleInlineData, GooglePart,
};
use crate::wire::openai_chat::{
    OpenAiChatRequest, OpenAiChatSettings, OpenAiContentPart, OpenAiFilePart, OpenAiImageUrl,
    OpenAiMessageContent,
};
use crate::wire::openai_responses::{
    OpenAiResponseContentPart, OpenAiResponseItem, OpenAiResponsesInput, OpenAiResponsesRequest,
    OpenAiResponsesSettings,
};

/// Runtime Prompt: the compiled provider request plus derived render metadata.
///
/// A Prompt serializes as, and deserializes from, its [`AuthoredPrompt`]
/// form; decoding compiles that form. The request, variables, media
/// variables, and response type are derived and never stored.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Native provider-shaped request with `${variable}` or `{{variable}}` placeholders.
    pub request: ProviderRequest,
    /// Provider model identifier.
    pub model: String,
    /// Text placeholder names `render` requires: those the request was
    /// constructed with or a content edit authored, less those bound since.
    pub variables: Vec<String>,
    /// Media placeholder names `bind_media` fills, declared like `variables`.
    pub media_variables: Vec<String>,
    /// Expected response shape, derived from the request's output field.
    pub response_type: ResponseType,
    /// Native dispatch target, such as Vertex for a GenerateContent body.
    ///
    /// When absent, native dispatch uses the request dialect's default
    /// provider. Gateway routes select their own upstream and ignore it.
    pub provider: Option<ProviderName>,
    /// The authored form this Prompt was compiled from and what that compile
    /// produced; absent after construction from a request or a binding, when
    /// the native form is derived from the request instead. Clones share it.
    pub(crate) authored: Option<Arc<Compiled>>,
    /// Media kind each portable `${media:name}` binding requires, derived
    /// from its image or document block at compile time. Native placeholders
    /// carry no kind and are absent; the list survives text and media binds.
    pub(crate) media_kinds: Vec<(String, MediaKind)>,
    /// The host-named response format this Prompt was authored with; it
    /// survives binds so an unresolved name keeps refusing to render.
    pub(crate) named_format: Option<NamedFormat>,
    /// The `variables` the replaceable system slot still declares: Responses
    /// `instructions`, Anthropic `system`, or GenerateContent
    /// `system_instruction`. Replacing that slot replaces these alone.
    pub(crate) system_variables: Vec<String>,
    /// The `variables` the rest of the request still declares, including
    /// `OpenAI` Chat system messages, which a system edit never replaces.
    pub(crate) body_variables: Vec<String>,
}

/// An authored Prompt beside the request, model, and dispatch provider its
/// compile produced. Compiling is deterministic, so while a Prompt's public
/// fields still equal these, the authored form describes it exactly.
#[derive(Debug)]
pub(crate) struct Compiled {
    /// The authored form.
    pub(crate) authored: AuthoredPrompt,
    /// The compiled request.
    pub(crate) request: ProviderRequest,
    /// The compiled model.
    pub(crate) model: String,
    /// The compiled dispatch provider.
    pub(crate) provider: Option<ProviderName>,
}

/// A named authored response format and the schema its host resolved.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NamedFormat {
    /// The authored format name.
    pub(crate) name: String,
    /// Whether its host resolved the schema, which then lives only in the
    /// request; false until compiled through [`AuthoredPrompt::compile_with`].
    pub(crate) resolved: bool,
}

/// Prompts are equal when they serialize to the same authored form; a
/// request with no authored form compares by request, model, and provider.
impl PartialEq for Prompt {
    /// Compares authored forms when both derive one, falling back to the
    /// request, model, and dispatch provider.
    fn eq(&self, other: &Self) -> bool {
        match (self.authored(), other.authored()) {
            (Ok(mine), Ok(theirs)) => mine == theirs,
            _ => {
                self.request == other.request
                    && self.model == other.model
                    && self.provider() == other.provider()
            }
        }
    }
}

impl Serialize for Prompt {
    /// Serializes the authored form from [`Prompt::authored`].
    ///
    /// # Errors
    ///
    /// Returns the serializer's custom error when the request kind has no
    /// Prompt format, or the serializer's own error.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.authored()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Prompt {
    /// Decodes an [`AuthoredPrompt`] and compiles it.
    ///
    /// # Errors
    ///
    /// Returns the deserializer's error for an undecodable authored form and
    /// a custom error carrying the compiler refusal otherwise.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AuthoredPrompt::deserialize(deserializer)?
            .compile()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for Prompt {
    /// Names the schema `Prompt`.
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Prompt".into()
    }

    /// Publishes the authored form's schema, which is the wire form.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        AuthoredPrompt::json_schema(generator)
    }
}

/// Borrowed view of native generation settings for the active provider.
pub enum ProviderSettingsRef<'a> {
    /// OpenAI Chat settings.
    OpenAiChat(&'a OpenAiChatSettings),
    /// OpenAI Responses settings.
    OpenAiResponses(&'a OpenAiResponsesSettings),
    /// Anthropic Messages settings.
    Anthropic(&'a AnthropicMessagesSettings),
    /// Google Gemini or Vertex GenerateContent settings.
    Google(&'a GoogleGenerateSettings),
}

/// Expected response shape for a rendered prompt.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ResponseType {
    /// Plain text response.
    #[default]
    Text,
    /// JSON response validated against a named schema by the runtime.
    JsonSchema {
        /// Schema name used in diagnostics and provider-native structured output fields.
        name: String,
        /// JSON Schema object, shared with the request that sends it.
        schema: SharedSchema,
    },
}

/// A segment produced by splitting text around `${media:name}` tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextSegment {
    /// Plain text between media placeholders.
    Text(String),
    /// A captured media placeholder name.
    Placeholder(String),
}

/// Returns the compiled text placeholder regex.
///
/// Accepts both `${name}` and `{{name}}`. Names must match
/// `[a-zA-Z_][a-zA-Z0-9_]*`. The `${media:name}` form is reserved for the
/// media-bind path and is not matched here.
///
/// # Panics
///
/// Panics if the static text placeholder pattern fails to compile.
pub fn text_placeholder_regex() -> &'static Regex {
    static TEXT_PLACEHOLDER_RE: OnceLock<Regex> = OnceLock::new();
    TEXT_PLACEHOLDER_RE.get_or_init(|| {
        match Regex::new(r"\$\{([a-zA-Z_][a-zA-Z0-9_]*)\}|\{\{([a-zA-Z_][a-zA-Z0-9_]*)\}\}") {
            Ok(regex) => regex,
            Err(error) => panic!("text placeholder regex is static and valid: {error}"),
        }
    })
}

/// Returns the compiled `${media:name}` media placeholder regex.
///
/// # Panics
///
/// Panics if the static media placeholder pattern fails to compile.
pub fn media_placeholder_regex() -> &'static Regex {
    static MEDIA_PLACEHOLDER_RE: OnceLock<Regex> = OnceLock::new();
    MEDIA_PLACEHOLDER_RE.get_or_init(
        || match Regex::new(r"\$\{media:([a-zA-Z_][a-zA-Z0-9_]*)\}") {
            Ok(regex) => regex,
            Err(error) => panic!("media placeholder regex is static and valid: {error}"),
        },
    )
}

/// Refuses a model identifier that is not literal configuration.
///
/// The model names the dispatch target, so it must never be a template:
/// a `${...}` or `{{...}}` opener would make it a render variable that
/// [`Prompt::bind_mut`] rewrites. Every other nonempty, control-free
/// spelling, including slash-qualified ids, is accepted verbatim; no model
/// catalog is consulted.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] for field `model` when the model is
/// blank, holds a control character, or holds placeholder syntax.
pub fn check_model(model: &str) -> SkaldResult<()> {
    let message = if model.trim().is_empty() {
        "must be a nonempty provider model id"
    } else if model.chars().any(char::is_control) {
        "must not contain control characters"
    } else if model.contains("${") || model.contains("{{") {
        "is a literal model id; `${name}` and `{{name}}` placeholders are not allowed"
    } else {
        return Ok(());
    };
    Err(invalid("model", message))
}

/// Refuses an output schema that is not valid JSON Schema or that uses a
/// feature its destination statically cannot carry.
///
/// Validity is standard meta-validation against the bundled meta-schema of
/// the declared `$schema` draft (2020-12 when undeclared). It is offline: a
/// custom or unknown `$schema` is refused rather than fetched, and user `$ref`
/// targets are never resolved. When `object_root` is set (OpenAI strict
/// structured output, which every portable OpenAI schema uses) the root must
/// be an object schema declaring `type: object`. Valid schemas are never
/// rewritten.
///
/// # Errors
///
/// Returns [`SkaldError::PromptInvalid`] whose field is `field` extended with
/// the dotted path to the first offending keyword: the schema itself when it
/// is not a JSON object, `$schema` for an unsupported meta-schema, `type` for
/// a strict OpenAI non-object root, or the meta-validation error location.
pub fn check_output_schema(schema: &Value, field: &str, object_root: bool) -> SkaldResult<()> {
    let Some(object) = schema.as_object() else {
        return Err(invalid(field, "an output schema is a JSON object"));
    };
    if jsonschema::Draft::default().detect(schema) == jsonschema::Draft::Unknown {
        return Err(invalid(
            &format!("{field}.$schema"),
            "only the built-in JSON Schema drafts (4, 6, 7, 2019-09, 2020-12) are supported; custom meta-schemas are never fetched",
        ));
    }
    if let Err(error) = jsonschema::meta::validate(schema) {
        let mut at = field.to_owned();
        for segment in error.instance_path() {
            at.push('.');
            at.push_str(&segment.to_string());
        }
        return Err(invalid(&at, &error.to_string()));
    }
    if object_root && object.get("type").and_then(Value::as_str) != Some("object") {
        return Err(invalid(
            &format!("{field}.type"),
            "strict OpenAI structured output requires a root `type: object` schema",
        ));
    }
    Ok(())
}

/// Most distinct schemas one [`PreparedSchemas`] map keeps, and most edits
/// it keeps of one schema, before it forgets them all.
const PREPARED_SCHEMAS: usize = 256;

/// Immutable preparation of exact JSON Schemas reused across calls: the
/// compiled validator of each schema, which schemas already passed
/// [`check_output_schema`] for an object-root or any-root destination, and
/// what each named edit of a schema produced.
///
/// A host whose lifetime spans many calls owns one and lends it to each call
/// that sends or checks a schema, so repeated calls with an unchanged schema
/// skip meta-validation, compilation, and re-editing. A schema seen before
/// is found by the identity of its [`SharedSchema`]; any other is found by a
/// structural hash and matched by exact equality, so a lookup never
/// serializes or copies the schema: a changed, narrowed, or hook-replaced
/// schema is a different entry and is prepared again, never validated by a
/// stale entry.
/// It holds only schemas, their validators, and edit names, never request
/// contents, media, tools, or caller authority. Each map is bounded at
/// [`PREPARED_SCHEMAS`] schemas; reaching the bound forgets every entry,
/// after which schemas are prepared again.
#[derive(Debug, Default)]
pub struct PreparedSchemas {
    /// Schemas with their compiled validators.
    validators: Mutex<SchemaMap<Arc<jsonschema::Validator>>>,
    /// Schemas that passed [`check_output_schema`] for an any-root (index 0)
    /// or object-root (index 1) destination.
    checked: [Mutex<SchemaMap<()>>; 2],
    /// Schemas with the schema each named edit produced from them.
    edited: Mutex<SchemaMap<Vec<(String, SharedSchema)>>>,
}

/// Where a [`SchemaMap`] keeps one schema: its [`schema_hash`] and its
/// position among the schemas of that hash.
type Slot = (u64, usize);

/// Values kept per schema, found by the identity of a [`SharedSchema`] seen
/// before and by content otherwise.
///
/// Every schema it holds, kept or merely seen, is held by a clone, so no
/// other schema can take its address and a shared schema cannot change
/// while held: [`SharedSchema::make_mut`] copies a held schema first.
#[derive(Debug)]
struct SchemaMap<T> {
    /// Kept schemas with their values, by [`schema_hash`].
    entries: HashMap<u64, Vec<(SharedSchema, T)>>,
    /// Each schema seen, by [`SharedSchema::address`], with where its equal
    /// kept schema is.
    seen: HashMap<usize, (SharedSchema, Slot)>,
}

impl<T> Default for SchemaMap<T> {
    /// An empty map.
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            seen: HashMap::new(),
        }
    }
}

impl<T> SchemaMap<T> {
    /// Where `schema` is kept, found in `map` by identity or else by
    /// content, with the map still locked; `Err` carries its hash when it is
    /// not kept. The hash is computed unlocked.
    fn locate<'a>(
        map: &'a Mutex<Self>,
        schema: &SharedSchema,
    ) -> (MutexGuard<'a, Self>, Result<Slot, u64>) {
        let lock = || map.lock().unwrap_or_else(PoisonError::into_inner);
        let held = lock();
        if let Some((_, slot)) = held.seen.get(&schema.address()) {
            let slot = *slot;
            return (held, Ok(slot));
        }
        drop(held);
        let hash = schema_hash(schema);
        let mut held = lock();
        let index = held
            .entries
            .get(&hash)
            .and_then(|entries| entries.iter().position(|(known, _)| known == schema));
        match index {
            Some(index) => {
                held.see(schema, (hash, index));
                (held, Ok((hash, index)))
            }
            None => (held, Err(hash)),
        }
    }

    /// Records that `schema` is the schema kept at `slot`, forgetting
    /// everything first at the bound.
    fn see(&mut self, schema: &SharedSchema, slot: Slot) {
        if self.seen.len() >= PREPARED_SCHEMAS {
            self.seen.clear();
        }
        self.seen.insert(schema.address(), (schema.clone(), slot));
    }

    /// Keeps `schema`, whose hash is `hash`, with `value`, forgetting every
    /// entry first at the bound, and returns its slot.
    fn keep(&mut self, schema: &SharedSchema, hash: u64, value: T) -> Slot {
        if self.entries.len() >= PREPARED_SCHEMAS {
            self.entries.clear();
            self.seen.clear();
        }
        let entries = self.entries.entry(hash).or_default();
        entries.push((schema.clone(), value));
        let slot = (hash, entries.len() - 1);
        self.see(schema, slot);
        slot
    }

    /// The value kept at `slot`.
    ///
    /// # Panics
    /// Never panics for a slot this map returned under the same lock: slots
    /// are forgotten together with the entries they point to.
    fn value(&mut self, (hash, index): Slot) -> &mut T {
        &mut self
            .entries
            .get_mut(&hash)
            .and_then(|entries| entries.get_mut(index))
            .expect("a located slot is kept")
            .1
    }
}

/// Structural hash of `schema`, computed without serializing it; equal
/// schemas with the same key order hash equally.
fn schema_hash(schema: &Value) -> u64 {
    /// Feeds `value` to `state`, tagging each node so shapes cannot collide.
    fn feed(value: &Value, state: &mut impl Hasher) {
        match value {
            Value::Null => 0u8.hash(state),
            Value::Bool(flag) => (1u8, flag).hash(state),
            Value::Number(number) => (2u8, number).hash(state),
            Value::String(text) => (3u8, text).hash(state),
            Value::Array(values) => {
                (4u8, values.len()).hash(state);
                for value in values {
                    feed(value, state);
                }
            }
            Value::Object(fields) => {
                (5u8, fields.len()).hash(state);
                for (key, value) in fields {
                    key.hash(state);
                    feed(value, state);
                }
            }
        }
    }
    let mut state = DefaultHasher::new();
    feed(schema, &mut state);
    state.finish()
}

impl PreparedSchemas {
    /// The compiled validator of `schema`, compiled now unless an equal
    /// schema was compiled before; `None` when it does not compile, which is
    /// never kept.
    ///
    /// # Panics
    /// Never panics: a poisoned lock is recovered, since every entry is
    /// complete once inserted.
    #[must_use]
    pub fn validator(&self, schema: &SharedSchema) -> Option<Arc<jsonschema::Validator>> {
        let hash = match SchemaMap::locate(&self.validators, schema) {
            (mut held, Ok(slot)) => return Some(Arc::clone(held.value(slot))),
            (_, Err(hash)) => hash,
        };
        // Compiled unlocked: concurrent first calls may each compile once.
        let validator = Arc::new(jsonschema::validator_for(schema).ok()?);
        let mut held = self
            .validators
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.keep(schema, hash, Arc::clone(&validator));
        Some(validator)
    }

    /// [`check_output_schema`] of `schema`, skipped when an equal schema
    /// already passed it with the same `object_root`; only a pass is kept.
    ///
    /// # Errors
    /// Returns [`check_output_schema`]'s refusal at `field`.
    pub fn check(&self, schema: &SharedSchema, field: &str, object_root: bool) -> SkaldResult<()> {
        let checked = &self.checked[usize::from(object_root)];
        let hash = match SchemaMap::locate(checked, schema) {
            (_, Ok(_)) => return Ok(()),
            (_, Err(hash)) => hash,
        };
        check_output_schema(schema, field, object_root)?;
        let mut held = checked.lock().unwrap_or_else(PoisonError::into_inner);
        held.keep(schema, hash, ());
        Ok(())
    }

    /// The schema the edit named `edit` produced from `schema` before.
    #[must_use]
    fn edited(&self, schema: &SharedSchema, edit: &str) -> Option<SharedSchema> {
        let (mut held, slot) = SchemaMap::locate(&self.edited, schema);
        let edits = held.value(slot.ok()?);
        edits
            .iter()
            .find(|(name, _)| name == edit)
            .map(|(_, edited)| edited.clone())
    }

    /// Keeps `edited` as what the edit named `edit` produces from `schema`.
    fn keep_edited(&self, schema: &SharedSchema, edit: &str, edited: SharedSchema) {
        let (mut held, slot) = SchemaMap::locate(&self.edited, schema);
        let slot = match slot {
            Ok(slot) => slot,
            Err(hash) => held.keep(schema, hash, Vec::new()),
        };
        let edits = held.value(slot);
        if edits.len() >= PREPARED_SCHEMAS {
            edits.clear();
        }
        edits.push((edit.to_owned(), edited));
    }
}

/// Native body path of the OpenAI Chat response schema.
const CHAT_SCHEMA_FIELD: &str = "body.response_format.json_schema.schema";
/// Native body path of the OpenAI Responses response schema.
const RESPONSES_SCHEMA_FIELD: &str = "body.text.format.schema";
/// Native body path of the Anthropic output schema.
const ANTHROPIC_SCHEMA_FIELD: &str = "body.output_config.format.schema";
/// Native body path of the GenerateContent JSON Schema.
const GEMINI_JSON_SCHEMA_FIELD: &str = "body.generation_config.response_json_schema";
/// Native body path of the GenerateContent OpenAPI-subset schema.
const GEMINI_SCHEMA_FIELD: &str = "body.generation_config.response_schema";

/// Native body path of a request's output schema, and whether its
/// destination requires an object root (OpenAI with `strict: true`).
///
/// Only the four kinds [`ResponseType::of`] derives schemas from reach here.
fn output_schema_field(request: &ProviderRequest) -> (&'static str, bool) {
    use crate::wire::openai_chat::OpenAiResponseFormat;
    use crate::wire::openai_responses::OpenAiTextResponseFormat;

    match request {
        ProviderRequest::OpenAiChatCompletion(request) => (
            CHAT_SCHEMA_FIELD,
            matches!(&request.response_format, Some(OpenAiResponseFormat::JsonSchema { json_schema }) if json_schema.strict == Some(true)),
        ),
        ProviderRequest::OpenAiResponses(request) => (
            RESPONSES_SCHEMA_FIELD,
            matches!(
                request.text.as_ref().and_then(|text| text.format.as_ref()),
                Some(OpenAiTextResponseFormat::JsonSchema {
                    strict: Some(true),
                    ..
                })
            ),
        ),
        ProviderRequest::AnthropicMessage(_) => (ANTHROPIC_SCHEMA_FIELD, false),
        ProviderRequest::GeminiGenerateContent(request)
            if request
                .settings
                .generation_config
                .as_ref()
                .is_some_and(|config| config.response_json_schema.is_some()) =>
        {
            (GEMINI_JSON_SCHEMA_FIELD, false)
        }
        _ => (GEMINI_SCHEMA_FIELD, false),
    }
}

/// Split a text leaf into plain text and `${media:name}` placeholder segments.
pub fn split_text_on_media(text: &str) -> Vec<TextSegment> {
    let mut out = Vec::new();
    let mut last = 0usize;
    for caps in media_placeholder_regex().captures_iter(text) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        if full.start() > last {
            out.push(TextSegment::Text(text[last..full.start()].to_owned()));
        }
        if let Some(name) = caps.get(1) {
            out.push(TextSegment::Placeholder(name.as_str().to_owned()));
        }
        last = full.end();
    }
    if last < text.len() {
        out.push(TextSegment::Text(text[last..].to_owned()));
    }
    out
}

impl Prompt {
    /// Create a prompt from a request, split media placeholders into
    /// isolated native text parts, and derive `variables`, `media_variables`,
    /// and `response_type` from the request.
    ///
    /// The request carries only the body schema, so the created Prompt has no
    /// destination (`provider` is `None`) and native dispatch uses the
    /// schema's default provider. A caller that targets a different
    /// destination, such as Vertex for a shared GenerateContent body, sets
    /// `provider` after construction.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] for field `model` when the model
    /// is not literal configuration (see [`check_model`]), for field
    /// `body.model` when a Chat, Responses, Anthropic, or Jev body carries a
    /// model other than `model` (so rendering can never retarget the call),
    /// and at the output schema's native body path when that schema is invalid for its
    /// destination (see [`check_output_schema`]),
    /// [`SkaldError::MediaInSystemMessage`] when system content holds a
    /// `${media:name}` placeholder, and a serialization error when the request
    /// cannot be serialized to scan its `${name}` / `{{name}}` variables.
    pub fn new(request: ProviderRequest, model: impl Into<String>) -> SkaldResult<Self> {
        let model = model.into();
        check_model(&model)?;
        let body_model = match &request {
            ProviderRequest::OpenAiChatCompletion(request) => Some(&request.model),
            ProviderRequest::OpenAiResponses(request) => Some(&request.model),
            ProviderRequest::AnthropicMessage(request) => Some(&request.model),
            ProviderRequest::JevSystemOne(request) => Some(&request.model),
            ProviderRequest::GeminiDecisions(request) => Some(&request.model),
            _ => None,
        };
        if body_model.is_some_and(|body_model| *body_model != model) {
            return Err(invalid(
                "body.model",
                "the request body model must equal the Prompt's literal model",
            ));
        }
        let response_type = ResponseType::of(&request);
        if let ResponseType::JsonSchema { schema, .. } = &response_type {
            let (field, object_root) = output_schema_field(&request);
            check_output_schema(schema, field, object_root)?;
        }
        let mut prompt = Self {
            request,
            model,
            variables: Vec::new(),
            media_variables: Vec::new(),
            response_type,
            provider: None,
            authored: None,
            media_kinds: Vec::new(),
            named_format: None,
            system_variables: Vec::new(),
            body_variables: Vec::new(),
        };
        scan_system_for_media(&prompt.request)?;
        prompt.media_variables =
            dedupe_preserve_order(split_request_text_parts(&mut prompt.request));
        prompt.variables = extract_text_variables(&prompt.request)?;
        (prompt.system_variables, prompt.body_variables) =
            slot_variables(&mut prompt.request, &prompt.variables)?;
        Ok(prompt)
    }

    /// This Prompt with conversation turns appended by `append`, declaring
    /// only what those turns author.
    ///
    /// `append` must only add turns after the existing conversation. Text
    /// placeholders anywhere in the new turns, including tool results, become
    /// required `variables`, and their `${media:name}` placeholders are split
    /// out for [`bind_media`](Self::bind_media). Earlier turns are not
    /// rescanned, so placeholder-looking text an earlier bind supplied stays
    /// data. Media kinds, a named format, the destination, bindings, and the
    /// response type are kept; the authored form no longer describes the
    /// request, so serialization falls back to the native form.
    ///
    /// # Errors
    ///
    /// Returns the error of `append`, and [`SkaldError::MediaInSystemMessage`]
    /// when a new `OpenAI` Chat system turn holds a media placeholder.
    pub fn appended<E: From<SkaldError>>(
        mut self,
        append: impl FnOnce(&mut ProviderRequest) -> Result<(), E>,
    ) -> Result<Self, E> {
        let start = turn_count(&self.request);
        append(&mut self.request)?;
        let mut media = Vec::new();
        let names = match &mut self.request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                let turns = request.messages.get_mut(start..).unwrap_or_default();
                for turn in turns.iter().filter(|turn| turn.role == "system") {
                    scan_openai_chat_content(turn.content.as_ref())?;
                }
                split_openai_chat(turns, &mut media);
                extract_text_variables(turns)?
            }
            ProviderRequest::OpenAiResponses(request) => match &mut request.input {
                OpenAiResponsesInput::Items(items) => {
                    let turns = items.get_mut(start..).unwrap_or_default();
                    split_openai_response_items(turns, &mut media);
                    extract_text_variables(turns)?
                }
                OpenAiResponsesInput::Text(_) => Vec::new(),
            },
            ProviderRequest::AnthropicMessage(request) => {
                let turns = request.messages.get_mut(start..).unwrap_or_default();
                split_anthropic(turns, &mut media);
                extract_text_variables(turns)?
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                let turns = request.contents.get_mut(start..).unwrap_or_default();
                split_google(turns, &mut media);
                extract_text_variables(turns)?
            }
            ProviderRequest::OpenAiEmbeddings(_)
            | ProviderRequest::GoogleBatchEmbed(_)
            | ProviderRequest::VertexPredict(_)
            | ProviderRequest::JevSystemOne(_)
            | ProviderRequest::GeminiDecisions(_)
            | ProviderRequest::RawV1 { .. } => Vec::new(),
        };
        self.media_variables.extend(media);
        self.media_variables = dedupe_preserve_order(std::mem::take(&mut self.media_variables));
        self.declare(&names);
        self.body_variables.extend(names);
        self.body_variables = dedupe_preserve_order(std::mem::take(&mut self.body_variables));
        self.authored = None;
        Ok(self)
    }

    /// This Prompt with its system text set to `text`, declaring what `text`
    /// authors.
    ///
    /// Responses, Anthropic, and GenerateContent replace their system slot,
    /// so requirements only the replaced text declared are dropped; `OpenAI`
    /// Chat inserts another system message first and keeps the earlier ones.
    /// Everything else is kept as by [`appended`](Self::appended).
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::ProviderUnsupported`] when the request format
    /// has no system text, [`SkaldError::MediaInSystemMessage`] when `text`
    /// holds a media placeholder, and a serialization error when the request
    /// cannot be scanned.
    pub fn system_replaced(mut self, text: String) -> SkaldResult<Self> {
        scan_text_for_system_media(&text)?;
        let names = extract_text_variables(&text)?;
        match &mut self.request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                request.messages.insert(
                    0,
                    crate::wire::openai_chat::OpenAiChatMessage {
                        role: "system".to_owned(),
                        content: Some(OpenAiMessageContent::Text(text)),
                        ..Default::default()
                    },
                );
                self.declare(&names);
                self.body_variables.extend(names);
                self.body_variables =
                    dedupe_preserve_order(std::mem::take(&mut self.body_variables));
                self.authored = None;
                return Ok(self);
            }
            ProviderRequest::OpenAiResponses(request) => request.instructions = Some(text),
            ProviderRequest::AnthropicMessage(request) => {
                request.system = Some(AnthropicSystem::Blocks(vec![AnthropicSystemBlock::Text {
                    text,
                    cache_control: None,
                }]));
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                request.system_instruction = Some(GoogleContent {
                    role: "user".to_owned(),
                    parts: vec![GooglePart::Text { text }],
                });
            }
            other => return Err(SkaldError::provider_unsupported(other.provider(), "system")),
        }
        let replaced = std::mem::replace(&mut self.system_variables, names.clone());
        let body = &self.body_variables;
        self.variables
            .retain(|name| !replaced.contains(name) || names.contains(name) || body.contains(name));
        self.declare(&names);
        self.authored = None;
        Ok(self)
    }

    /// Adds `names` absent from `variables` after the existing ones.
    fn declare(&mut self, names: &[String]) {
        for name in names {
            if !self.variables.contains(name) {
                self.variables.push(name.clone());
            }
        }
    }

    /// Return the authored form this Prompt serializes as.
    ///
    /// This is the form it was compiled from while that form still compiles
    /// to the current request, model, and provider; otherwise, such as after a
    /// caller mutated the public fields, it is the native form derived from
    /// the request.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] when the request kind is not a
    /// Prompt format, such as embeddings or a raw body.
    pub fn authored(&self) -> SkaldResult<std::borrow::Cow<'_, AuthoredPrompt>> {
        match self.authored.as_deref() {
            Some(compiled)
                if compiled.request == self.request
                    && compiled.model == self.model
                    && compiled.provider == self.provider =>
            {
                Ok(std::borrow::Cow::Borrowed(&compiled.authored))
            }
            _ => AuthoredPrompt::native(self.provider(), &self.model, &self.request)
                .map(std::borrow::Cow::Owned),
        }
    }

    /// The host-named response format this Prompt was authored with, such
    /// as `verdict`; `None` for a raw schema or no response format. It
    /// survives binds and response-schema edits, so a host can tell an
    /// authored named format from an identical raw schema.
    #[must_use]
    pub fn named_format(&self) -> Option<&str> {
        self.named_format
            .as_ref()
            .map(|format| format.name.as_str())
    }

    /// Return the provider native dispatch sends this Prompt to.
    ///
    /// This is [`Prompt::provider`](Self::provider) when set, otherwise the
    /// request dialect's default from [`ProviderRequest::provider`].
    pub fn provider(&self) -> ProviderName {
        self.provider
            .clone()
            .unwrap_or_else(|| self.request.provider())
    }

    /// The media kind a portable `${media:name}` binding requires, from its
    /// image or document block; `None` for an unknown name or a native
    /// placeholder, which carries no kind.
    #[must_use]
    pub fn media_kind(&self, name: &str) -> Option<MediaKind> {
        self.media_kinds
            .iter()
            .find(|(bound, _)| bound == name)
            .map(|(_, kind)| *kind)
    }

    /// Whether every answer to this Prompt is a structured JSON object.
    ///
    /// True when the Prompt declares a JSON-schema response, or when its
    /// request dialect answers with a typed object by protocol
    /// ([`ProviderRequest::answers_structured`]). Callers that require a
    /// structured judgment check this instead of naming a provider.
    pub const fn yields_structured_output(&self) -> bool {
        matches!(self.response_type, ResponseType::JsonSchema { .. })
            || self.request.answers_structured()
    }

    /// Borrow native generation settings for the request's active provider.
    pub fn settings_ref(&self) -> Option<ProviderSettingsRef<'_>> {
        match &self.request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                Some(ProviderSettingsRef::OpenAiChat(&request.settings))
            }
            ProviderRequest::OpenAiResponses(request) => {
                Some(ProviderSettingsRef::OpenAiResponses(&request.settings))
            }
            ProviderRequest::AnthropicMessage(request) => {
                Some(ProviderSettingsRef::Anthropic(&request.settings))
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                Some(ProviderSettingsRef::Google(&request.settings))
            }
            ProviderRequest::OpenAiEmbeddings(_)
            | ProviderRequest::GoogleBatchEmbed(_)
            | ProviderRequest::VertexPredict(_)
            | ProviderRequest::JevSystemOne(_)
            | ProviderRequest::GeminiDecisions(_)
            | ProviderRequest::RawV1 { .. } => None,
        }
    }

    /// Return a copy with the supplied `${name}` or `{{name}}` placeholders bound.
    ///
    /// This is the reusable primitive behind higher-level prompt binding. It performs
    /// replacement inside JSON string leaves after serializing the native
    /// request, then deserializes back into the same provider-tagged variant.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Prompt::bind_mut`].
    pub fn bind(&self, vars: &[(&str, &str)]) -> SkaldResult<Self> {
        let mut prompt = self.clone();
        prompt.bind_mut(vars)?;
        Ok(prompt)
    }

    /// Bind supplied `${name}` or `{{name}}` placeholders into this prompt in place.
    ///
    /// Unlike `render`, this may bind only a subset of declared variables. Any
    /// names still present in `variables` remain required for a later render.
    /// The model is literal (see [`check_model`]), so binding never rewrites
    /// the dispatch target.
    ///
    /// # Errors
    ///
    /// Returns a serialization error when the request cannot be serialized
    /// and a deserialization error when the substituted request no longer
    /// decodes as its provider variant.
    pub fn bind_mut(&mut self, vars: &[(&str, &str)]) -> SkaldResult<()> {
        substitute(&mut self.request, vars)?;
        self.authored = None;
        let unbound = |name: &String| !vars.iter().any(|(key, _)| key == name);
        self.variables.retain(unbound);
        self.system_variables.retain(unbound);
        self.body_variables.retain(unbound);
        Ok(())
    }

    /// Bind a `${media:name}` placeholder to a provider-native media block.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Prompt::bind_media_mut`].
    pub fn bind_media(&self, name: &str, media: &MediaRef) -> SkaldResult<Self> {
        let mut prompt = self.clone();
        prompt.bind_media_mut(name, media)?;
        Ok(prompt)
    }

    /// Bind a `${media:name}` placeholder in place.
    ///
    /// The replacement preserves the request provider shape and inserts native
    /// media blocks such as `OpenAiContentPart::ImageUrl`,
    /// `AnthropicContentBlock::Document`, or `GooglePart::InlineData`. A
    /// portable binding's declared kind is checked first, so a refusal leaves
    /// the request unchanged; native placeholders accept either kind.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::InvalidMediaType`] when `media` is not the kind
    /// the portable block for `name` declares,
    /// [`SkaldError::MediaPlaceholderNotFound`] when the request has no such
    /// placeholder or no media-capable shape, and the source refusals of
    /// [`check_media_source`] (checked before any part is replaced) plus the
    /// remaining per-provider media errors.
    pub fn bind_media_mut(&mut self, name: &str, media: &MediaRef) -> SkaldResult<()> {
        if let Some((_, expected)) = self.media_kinds.iter().find(|(bound, _)| bound == name)
            && *expected != media.kind
        {
            return Err(SkaldError::InvalidMediaType(format!(
                "media `{name}` is declared as {expected:?} but was bound as {:?}",
                media.kind
            )));
        }
        let provider = self.provider();
        check_media_source(&self.request, provider.clone(), name, media)?;
        match &mut self.request {
            ProviderRequest::OpenAiChatCompletion(request) => {
                bind_media_openai_chat(request, name, media)?;
            }
            ProviderRequest::OpenAiResponses(request) => {
                bind_media_openai_responses(request, name, media)?;
            }
            ProviderRequest::AnthropicMessage(request) => {
                bind_media_anthropic(request, name, media)?;
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                bind_media_google(request, name, media, provider)?;
            }
            ProviderRequest::GeminiDecisions(request) => {
                bind_media_decisions(request, name, media)?;
            }
            ProviderRequest::OpenAiEmbeddings(_)
            | ProviderRequest::GoogleBatchEmbed(_)
            | ProviderRequest::VertexPredict(_)
            | ProviderRequest::JevSystemOne(_)
            | ProviderRequest::RawV1 { .. } => {
                return Err(SkaldError::MediaPlaceholderNotFound {
                    name: name.to_owned(),
                });
            }
        }
        self.media_variables.retain(|declared| declared != name);
        self.authored = None;
        Ok(())
    }

    /// Render declared `${name}` or `{{name}}` placeholders into the native request.
    ///
    /// Values are escaped as JSON string content before substitution, so a
    /// variable value cannot inject new fields into the serialized provider
    /// request. The returned request remains in the same provider-native shape.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] at `response_format` for a named
    /// format its host has not resolved, and the missing-variable, media,
    /// and binding errors otherwise.
    pub fn render(&self, vars: &[(&str, &str)]) -> SkaldResult<ProviderRequest> {
        if let Some(format) = self.named_format.as_ref().filter(|format| !format.resolved) {
            return Err(invalid(
                "response_format",
                &format!(
                    "named response format `{}` must be resolved by its host before rendering",
                    format.name
                ),
            ));
        }
        if let Some(name) = self.media_variables.first() {
            return Err(SkaldError::MissingMediaVariable { name: name.clone() });
        }
        for name in &self.variables {
            vars.iter()
                .find(|(key, _)| key == name)
                .ok_or_else(|| SkaldError::missing_variable(name))?;
        }
        let mut request = self.request.clone();
        substitute(&mut request, vars)?;
        Ok(request)
    }

    /// Applies `edit` to the response schema inside the native request and
    /// re-derives [`response_type`](Self::response_type), so the edited
    /// schema is both sent and validated.
    ///
    /// A host uses it on a per-call copy, for example to narrow a schema to
    /// what one invocation may answer; the edit is the host's, and Skald
    /// never interprets it. `name` names the edit: the same name applied to
    /// an equal schema must produce an equal schema, so `schemas` reuses the
    /// schema an earlier edit of that name produced, shared rather than
    /// edited again. A Prompt without a response schema is unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`SkaldError::PromptInvalid`] at the schema's native body path
    /// when the edited schema is invalid for its destination (see
    /// [`check_output_schema`]), leaving the Prompt unchanged; `schemas`
    /// skips that check for an edited schema it already passed.
    pub fn edit_response_schema_mut(
        &mut self,
        schemas: &PreparedSchemas,
        name: &str,
        edit: impl FnOnce(&mut Value),
    ) -> SkaldResult<()> {
        let Some((_, schema)) = ResponseType::schema(&self.request) else {
            return Ok(());
        };
        let schema = schema.clone();
        let (field, object_root) = output_schema_field(&self.request);
        let (edited, kept) = if let Some(edited) = schemas.edited(&schema, name) {
            (edited, true)
        } else {
            let mut edited = schema.clone();
            edit(edited.make_mut());
            (edited, false)
        };
        schemas.check(&edited, field, object_root)?;
        if !kept {
            schemas.keep_edited(&schema, name, edited.clone());
        }
        if let Some((_, field)) = self.request.take_response_schema() {
            self.request.set_response_schema(field, edited);
        }
        self.response_type = ResponseType::of(&self.request);
        Ok(())
    }
}

/// Replaces each `${name}` and `{{name}}` in `vars` inside the JSON string
/// leaves of `request`, in `vars` order: the one substitution behind
/// [`Prompt::bind_mut`] and [`Prompt::render`].
///
/// Each pattern is built once per call rather than once per leaf, and a leaf
/// holding neither `$` nor `{{` is left untouched without a scan per name.
/// The response schema, the largest subtree, is taken out first and
/// substituted in place, copied only when it holds a placeholder, so only
/// the rest of the request makes the JSON round trip; with no `vars`
/// nothing changes and nothing is serialized.
///
/// # Errors
///
/// Returns a serialization error when `request` cannot be serialized and a
/// deserialization error when the substituted request no longer decodes as
/// its provider variant; `request` is then unchanged.
fn substitute(request: &mut ProviderRequest, vars: &[(&str, &str)]) -> SkaldResult<()> {
    if vars.is_empty() {
        return Ok(());
    }
    let patterns: Vec<_> = vars
        .iter()
        .map(|(name, value)| (format!("${{{name}}}"), format!("{{{{{name}}}}}"), *value))
        .collect();
    let schema = request.take_response_schema();
    let substituted = serde_json::to_value(&*request)
        .map_err(SkaldError::serialize)
        .and_then(|mut value| {
            replace_string_leaves(&mut value, &patterns);
            serde_json::from_value::<ProviderRequest>(value).map_err(SkaldError::deserialize)
        });
    let schema = schema.map(|(mut schema, field)| {
        // A schema without placeholders stays shared rather than copied.
        if substituted.is_ok() && has_patterns(&schema, &patterns) {
            replace_string_leaves(schema.make_mut(), &patterns);
        }
        (schema, field)
    });
    let result = substituted.map(|substituted| *request = substituted);
    if let Some((schema, field)) = schema {
        request.set_response_schema(field, schema);
    }
    result
}

impl ProviderRequest {
    /// Moves the structured-output schema out of this request, returning it
    /// with its native body path (see [`output_schema_field`]) and leaving
    /// the field absent; `None` when the request declares no schema.
    ///
    /// Rendering takes it before the rest of the request round-trips and
    /// puts it back with [`set_response_schema`](Self::set_response_schema),
    /// so the schema is never copied.
    fn take_response_schema(&mut self) -> Option<(SharedSchema, &'static str)> {
        use crate::wire::anthropic_messages::AnthropicOutputFormat;
        use crate::wire::openai_chat::OpenAiResponseFormat;
        use crate::wire::openai_responses::OpenAiTextResponseFormat;

        match self {
            ProviderRequest::OpenAiChatCompletion(request) => match &mut request.response_format {
                Some(OpenAiResponseFormat::JsonSchema { json_schema }) => json_schema
                    .schema
                    .take()
                    .map(|schema| (schema.into(), CHAT_SCHEMA_FIELD)),
                _ => None,
            },
            ProviderRequest::OpenAiResponses(request) => {
                match request.text.as_mut().and_then(|text| text.format.as_mut()) {
                    Some(OpenAiTextResponseFormat::JsonSchema { schema, .. }) => schema
                        .take()
                        .map(|schema| (schema.into(), RESPONSES_SCHEMA_FIELD)),
                    _ => None,
                }
            }
            ProviderRequest::AnthropicMessage(request) => {
                request.output_config.as_mut().map(|config| {
                    let AnthropicOutputFormat::JsonSchema { schema } = &mut config.format;
                    let schema = std::mem::replace(schema, SharedSchema::new(Value::Null));
                    (schema, ANTHROPIC_SCHEMA_FIELD)
                })
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                let config = request.settings.generation_config.as_mut()?;
                match config.response_json_schema.take() {
                    Some(schema) => Some((schema, GEMINI_JSON_SCHEMA_FIELD)),
                    None => config
                        .response_schema
                        .take()
                        .map(|schema| (schema, GEMINI_SCHEMA_FIELD)),
                }
            }
            _ => None,
        }
    }

    /// Puts `schema` back at `field`, a native body path
    /// [`take_response_schema`](Self::take_response_schema) returned for a
    /// request of this kind and format; any other path, or a non-object
    /// schema for an object-typed field, leaves the request unchanged.
    fn set_response_schema(&mut self, field: &str, schema: SharedSchema) {
        use crate::wire::anthropic_messages::AnthropicOutputFormat;
        use crate::wire::openai_chat::OpenAiResponseFormat;
        use crate::wire::openai_responses::OpenAiTextResponseFormat;

        match self {
            ProviderRequest::OpenAiChatCompletion(request) if field == CHAT_SCHEMA_FIELD => {
                if let Some(OpenAiResponseFormat::JsonSchema { json_schema }) =
                    &mut request.response_format
                    && let Ok(schema) = schema.try_into()
                {
                    json_schema.schema = Some(schema);
                }
            }
            ProviderRequest::OpenAiResponses(request) if field == RESPONSES_SCHEMA_FIELD => {
                if let Some(OpenAiTextResponseFormat::JsonSchema { schema: slot, .. }) =
                    request.text.as_mut().and_then(|text| text.format.as_mut())
                    && let Ok(schema) = schema.try_into()
                {
                    *slot = Some(schema);
                }
            }
            ProviderRequest::AnthropicMessage(request) if field == ANTHROPIC_SCHEMA_FIELD => {
                if let Some(config) = &mut request.output_config {
                    let AnthropicOutputFormat::JsonSchema { schema: slot } = &mut config.format;
                    *slot = schema;
                }
            }
            ProviderRequest::GeminiGenerateContent(request) => {
                if let Some(config) = &mut request.settings.generation_config {
                    if field == GEMINI_JSON_SCHEMA_FIELD {
                        config.response_json_schema = Some(schema);
                    } else if field == GEMINI_SCHEMA_FIELD {
                        config.response_schema = Some(schema);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Replaces each `(dollar, mustache, value)` pattern pair inside the string
/// leaves of `value`, in order; see [`substitute`].
fn replace_string_leaves(value: &mut Value, patterns: &[(String, String, &str)]) {
    match value {
        Value::String(text) => {
            if !text.contains('$') && !text.contains("{{") {
                return;
            }
            for (dollar, mustache, replacement) in patterns {
                for pattern in [dollar, mustache] {
                    if text.contains(pattern.as_str()) {
                        *text = text.replace(pattern.as_str(), replacement);
                    }
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                replace_string_leaves(value, patterns);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                replace_string_leaves(value, patterns);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Whether any string leaf of `value` holds a pattern [`replace_string_leaves`]
/// would replace.
fn has_patterns(value: &Value, patterns: &[(String, String, &str)]) -> bool {
    match value {
        Value::String(text) => {
            (text.contains('$') || text.contains("{{"))
                && patterns.iter().any(|(dollar, mustache, _)| {
                    text.contains(dollar.as_str()) || text.contains(mustache.as_str())
                })
        }
        Value::Array(values) => values.iter().any(|value| has_patterns(value, patterns)),
        Value::Object(values) => values.values().any(|value| has_patterns(value, patterns)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

impl ResponseType {
    /// The response shape `request` asks for, read from its structured-output
    /// field: the authority for validating that request's answer, since
    /// rendering and request hooks may change the schema a Prompt declared.
    ///
    /// Portable schemas carry the name `response`; Anthropic and
    /// GenerateContent declare no schema name, so they use the same one. The
    /// schema is shared with `request`, not copied.
    pub fn of(request: &ProviderRequest) -> Self {
        Self::schema(request).map_or(Self::Text, |(name, schema)| Self::JsonSchema {
            name: name.to_owned(),
            schema: schema.clone(),
        })
    }

    /// The schema name and response schema `request` sends, borrowed from its
    /// structured-output field as [`Self::of`] reads it, or `None` for a text
    /// response.
    #[must_use]
    pub fn schema(request: &ProviderRequest) -> Option<(&str, &SharedSchema)> {
        use crate::wire::anthropic_messages::AnthropicOutputFormat;
        use crate::wire::openai_chat::OpenAiResponseFormat;
        use crate::wire::openai_responses::OpenAiTextResponseFormat;

        match request {
            ProviderRequest::OpenAiChatCompletion(request) => match &request.response_format {
                Some(OpenAiResponseFormat::JsonSchema { json_schema }) => json_schema
                    .schema
                    .as_ref()
                    .map(|schema| (json_schema.name.as_str(), schema.shared())),
                _ => None,
            },
            ProviderRequest::OpenAiResponses(request) => {
                match request.text.as_ref().and_then(|text| text.format.as_ref()) {
                    Some(OpenAiTextResponseFormat::JsonSchema {
                        name,
                        schema: Some(schema),
                        ..
                    }) => Some((name.as_str(), schema.shared())),
                    _ => None,
                }
            }
            ProviderRequest::AnthropicMessage(request) => {
                request
                    .output_config
                    .as_ref()
                    .map(|config| match &config.format {
                        AnthropicOutputFormat::JsonSchema { schema } => ("response", schema),
                    })
            }
            ProviderRequest::GeminiGenerateContent(request) => request
                .settings
                .generation_config
                .as_ref()
                .and_then(|config| {
                    config
                        .response_json_schema
                        .as_ref()
                        .or(config.response_schema.as_ref())
                })
                .map(|schema| ("response", schema)),
            _ => None,
        }
    }
}

/// `value`'s JSON text, written once into a buffer of its exact length
/// instead of a string grown by reallocation.
///
/// # Errors
/// Returns a serialization error when `value` does not serialize.
fn json_text(value: &(impl Serialize + ?Sized)) -> SkaldResult<String> {
    /// Counts written bytes.
    struct Count(
        /// The number of serialized bytes written so far.
        usize,
    );
    impl std::io::Write for Count {
        /// Adds `bytes`' length to the count and accepts all of them.
        ///
        /// # Errors
        /// Never fails; counting does no IO.
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        /// Does nothing; the count buffers nothing to flush.
        ///
        /// # Errors
        /// Never fails.
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_err(SkaldError::serialize)?;
    let mut json = Vec::with_capacity(count.0);
    serde_json::to_writer(&mut json, value).map_err(SkaldError::serialize)?;
    String::from_utf8(json).map_err(|error| {
        SkaldError::serialize(<serde_json::Error as serde::ser::Error>::custom(error))
    })
}

/// Collects the distinct `${name}` and `{{name}}` placeholders in the
/// serialized `value`, such as a request or appended turns, in
/// first-appearance order; `${media:...}` placeholders are not text variables.
///
/// # Errors
/// Returns a serialization error when `value` does not serialize.
fn extract_text_variables(value: &(impl Serialize + ?Sized)) -> SkaldResult<Vec<String>> {
    let json = json_text(value)?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for capture in text_placeholder_regex().captures_iter(&json) {
        let Some(name_match) = capture.get(1).or_else(|| capture.get(2)) else {
            continue;
        };
        let name = name_match.as_str().to_owned();
        if seen.insert(name.clone()) {
            out.push(name);
        }
    }
    Ok(out)
}

/// The text variables `request`'s replaceable system slot declares and those
/// the rest of it declares, given the whole request's `variables`.
///
/// A format without a slot, such as `OpenAI` Chat, whose system messages are
/// conversation turns, declares every variable in its rest. Otherwise the
/// slot is scanned alone and the body with the slot taken out and restored.
///
/// # Errors
/// Returns a serialization error when the request does not serialize.
fn slot_variables(
    request: &mut ProviderRequest,
    variables: &[String],
) -> SkaldResult<(Vec<String>, Vec<String>)> {
    /// The text variables of `body`'s system slot and of the rest of it.
    ///
    /// The slot is taken out while the rest is scanned and put back before
    /// either result is returned, so `body` is unchanged on every path.
    ///
    /// # Errors
    /// Returns a serialization error when the slot or the rest does not
    /// serialize.
    fn scan<B: Serialize, T: Serialize>(
        body: &mut B,
        slot: fn(&mut B) -> &mut Option<T>,
    ) -> SkaldResult<(Vec<String>, Vec<String>)> {
        let taken = slot(body).take();
        let rest = extract_text_variables(body);
        let system = extract_text_variables(&taken);
        *slot(body) = taken;
        Ok((system?, rest?))
    }
    match request {
        ProviderRequest::OpenAiResponses(body) => scan(body, |body| &mut body.instructions),
        ProviderRequest::AnthropicMessage(body) => scan(body, |body| &mut body.system),
        ProviderRequest::GeminiGenerateContent(body) => {
            scan(body, |body| &mut body.system_instruction)
        }
        _ => Ok((Vec::new(), variables.to_vec())),
    }
}

/// The number of conversation turns in `request`; Responses text shorthand
/// is one turn, and a format without turns has none.
fn turn_count(request: &ProviderRequest) -> usize {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => request.messages.len(),
        ProviderRequest::OpenAiResponses(request) => match &request.input {
            OpenAiResponsesInput::Text(_) => 1,
            OpenAiResponsesInput::Items(items) => items.len(),
        },
        ProviderRequest::AnthropicMessage(request) => request.messages.len(),
        ProviderRequest::GeminiGenerateContent(request) => request.contents.len(),
        ProviderRequest::OpenAiEmbeddings(_)
        | ProviderRequest::GoogleBatchEmbed(_)
        | ProviderRequest::VertexPredict(_)
        | ProviderRequest::JevSystemOne(_)
        | ProviderRequest::GeminiDecisions(_)
        | ProviderRequest::RawV1 { .. } => 0,
    }
}

fn dedupe_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn placeholder_token(name: &str) -> String {
    format!("${{media:{name}}}")
}

fn scan_system_for_media(request: &ProviderRequest) -> SkaldResult<()> {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => {
            for message in &request.messages {
                if message.role == "system" {
                    scan_openai_chat_content(message.content.as_ref())?;
                }
            }
        }
        ProviderRequest::OpenAiResponses(request) => {
            if let Some(instructions) = &request.instructions {
                scan_text_for_system_media(instructions)?;
            }
        }
        ProviderRequest::AnthropicMessage(request) => {
            if let Some(system) = &request.system {
                match system {
                    AnthropicSystem::Text(text) => scan_text_for_system_media(text)?,
                    AnthropicSystem::Blocks(blocks) => {
                        for block in blocks {
                            let AnthropicSystemBlock::Text { text, .. } = block;
                            scan_text_for_system_media(text)?;
                        }
                    }
                }
            }
        }
        ProviderRequest::GeminiGenerateContent(request) => {
            scan_google_system(request.system_instruction.as_ref())?;
        }
        ProviderRequest::OpenAiEmbeddings(_)
        | ProviderRequest::GoogleBatchEmbed(_)
        | ProviderRequest::VertexPredict(_)
        | ProviderRequest::JevSystemOne(_)
        | ProviderRequest::GeminiDecisions(_)
        | ProviderRequest::RawV1 { .. } => {}
    }
    Ok(())
}

fn scan_openai_chat_content(content: Option<&OpenAiMessageContent>) -> SkaldResult<()> {
    match content {
        Some(OpenAiMessageContent::Text(text)) => scan_text_for_system_media(text),
        Some(OpenAiMessageContent::Parts(parts)) => {
            for part in parts {
                if let OpenAiContentPart::Text { text } = part {
                    scan_text_for_system_media(text)?;
                }
            }
            Ok(())
        }
        None => Ok(()),
    }
}

fn scan_google_system(content: Option<&GoogleContent>) -> SkaldResult<()> {
    if let Some(content) = content {
        for part in &content.parts {
            if let GooglePart::Text { text } = part {
                scan_text_for_system_media(text)?;
            }
        }
    }
    Ok(())
}

fn scan_text_for_system_media(text: &str) -> SkaldResult<()> {
    if let Some(captures) = media_placeholder_regex().captures(text) {
        return Err(SkaldError::MediaInSystemMessage {
            name: captures[1].to_owned(),
        });
    }
    Ok(())
}

/// Splits every `${media:name}` token in `request`'s non-system text into
/// its own provider-native text part, in place, and returns the placeholder
/// names in order of appearance, with repeats.
///
/// [`Prompt::new`] refuses system media before calling this and
/// deduplicates the names. Formats without conversation text, such as
/// embeddings or raw bodies, are left unchanged and yield no names.
fn split_request_text_parts(request: &mut ProviderRequest) -> Vec<String> {
    let mut names = Vec::new();
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => {
            split_openai_chat(&mut request.messages, &mut names);
        }
        ProviderRequest::OpenAiResponses(request) => split_openai_responses(request, &mut names),
        ProviderRequest::AnthropicMessage(request) => {
            split_anthropic(&mut request.messages, &mut names);
        }
        ProviderRequest::GeminiGenerateContent(request) => {
            split_google(&mut request.contents, &mut names);
        }
        ProviderRequest::GeminiDecisions(request) => {
            split_decisions(&mut request.input, &mut names);
        }
        ProviderRequest::OpenAiEmbeddings(_)
        | ProviderRequest::GoogleBatchEmbed(_)
        | ProviderRequest::VertexPredict(_)
        | ProviderRequest::JevSystemOne(_)
        | ProviderRequest::RawV1 { .. } => {}
    }
    names
}

/// Splits media placeholders out of the non-system `OpenAI` Chat `messages`.
fn split_openai_chat(
    messages: &mut [crate::wire::openai_chat::OpenAiChatMessage],
    names: &mut Vec<String>,
) {
    for message in messages {
        if message.role == "system" {
            continue;
        }
        message.content = split_openai_chat_content(message.content.take(), names);
    }
}

fn split_openai_chat_content(
    content: Option<OpenAiMessageContent>,
    names: &mut Vec<String>,
) -> Option<OpenAiMessageContent> {
    match content {
        Some(OpenAiMessageContent::Text(text)) if media_placeholder_regex().is_match(&text) => {
            Some(OpenAiMessageContent::Parts(openai_text_segments(
                split_text_on_media(&text),
                names,
            )))
        }
        Some(OpenAiMessageContent::Text(text)) => Some(OpenAiMessageContent::Text(text)),
        Some(OpenAiMessageContent::Parts(parts)) => {
            let mut out = Vec::new();
            for part in parts {
                match part {
                    OpenAiContentPart::Text { text } => {
                        out.extend(openai_text_segments(media_segments(text), names));
                    }
                    other => out.push(other),
                }
            }
            Some(OpenAiMessageContent::Parts(out))
        }
        None => None,
    }
}

fn openai_text_segments(
    segments: Vec<TextSegment>,
    names: &mut Vec<String>,
) -> Vec<OpenAiContentPart> {
    segments
        .into_iter()
        .filter_map(|segment| match segment {
            TextSegment::Text(text) if text.is_empty() => None,
            TextSegment::Text(text) => Some(OpenAiContentPart::Text { text }),
            TextSegment::Placeholder(name) => {
                names.push(name.clone());
                Some(OpenAiContentPart::Text {
                    text: placeholder_token(&name),
                })
            }
        })
        .collect()
}

/// Splits media placeholders out of every Responses text part.
///
/// Text shorthand input is expanded into its user message only when it holds a
/// placeholder, so input without media keeps the form it was authored in.
fn split_openai_responses(request: &mut OpenAiResponsesRequest, names: &mut Vec<String>) {
    if matches!(&request.input, OpenAiResponsesInput::Text(text) if !media_placeholder_regex().is_match(text))
    {
        return;
    }
    split_openai_response_items(request.input.items_mut(), names);
}

/// Splits media placeholders out of the text parts of Responses message
/// `items`.
fn split_openai_response_items(items: &mut [OpenAiResponseItem], names: &mut Vec<String>) {
    for item in items {
        if let OpenAiResponseItem::Message { content, .. } = item {
            let mut out = Vec::new();
            for part in std::mem::take(content) {
                match part {
                    OpenAiResponseContentPart::InputText { text } => {
                        out.extend(openai_response_text_segments(
                            media_segments(text),
                            names,
                            false,
                        ));
                    }
                    OpenAiResponseContentPart::OutputText { text } => {
                        out.extend(openai_response_text_segments(
                            media_segments(text),
                            names,
                            true,
                        ));
                    }
                    other => out.push(other),
                }
            }
            *content = out;
        }
    }
}

fn openai_response_text_segments(
    segments: Vec<TextSegment>,
    names: &mut Vec<String>,
    output: bool,
) -> Vec<OpenAiResponseContentPart> {
    segments
        .into_iter()
        .filter_map(|segment| match segment {
            TextSegment::Text(text) if text.is_empty() => None,
            TextSegment::Text(text) if output => {
                Some(OpenAiResponseContentPart::OutputText { text })
            }
            TextSegment::Text(text) => Some(OpenAiResponseContentPart::InputText { text }),
            TextSegment::Placeholder(name) => {
                names.push(name.clone());
                let text = placeholder_token(&name);
                if output {
                    Some(OpenAiResponseContentPart::OutputText { text })
                } else {
                    Some(OpenAiResponseContentPart::InputText { text })
                }
            }
        })
        .collect()
}

/// Splits media placeholders out of the text blocks of Anthropic `messages`.
fn split_anthropic(
    messages: &mut [crate::wire::anthropic_messages::AnthropicMessage],
    names: &mut Vec<String>,
) {
    for message in messages {
        let mut out = Vec::new();
        for block in std::mem::take(&mut message.content) {
            match block {
                AnthropicContentBlock::Text {
                    text,
                    cache_control,
                    citations,
                } => out.extend(anthropic_text_segments(
                    media_segments(text),
                    names,
                    cache_control,
                    citations,
                )),
                other => out.push(other),
            }
        }
        message.content = out;
    }
}

fn anthropic_text_segments(
    segments: Vec<TextSegment>,
    names: &mut Vec<String>,
    cache_control: Option<crate::wire::anthropic_messages::AnthropicCacheControl>,
    citations: Option<Vec<crate::wire::anthropic_citation::AnthropicCitationV1>>,
) -> Vec<AnthropicContentBlock> {
    segments
        .into_iter()
        .filter_map(|segment| match segment {
            TextSegment::Text(text) if text.is_empty() => None,
            TextSegment::Text(text) => Some(AnthropicContentBlock::Text {
                text,
                cache_control: cache_control.clone(),
                citations: citations.clone(),
            }),
            TextSegment::Placeholder(name) => {
                names.push(name.clone());
                Some(AnthropicContentBlock::Text {
                    text: placeholder_token(&name),
                    cache_control: None,
                    citations: None,
                })
            }
        })
        .collect()
}

/// Splits media placeholders out of the text parts of GenerateContent `contents`.
fn split_google(contents: &mut [GoogleContent], names: &mut Vec<String>) {
    for content in contents {
        let mut out = Vec::new();
        for part in std::mem::take(&mut content.parts) {
            match part {
                GooglePart::Text { text } => {
                    out.extend(google_text_segments(media_segments(text), names));
                }
                other => out.push(other),
            }
        }
        content.parts = out;
    }
}

fn google_text_segments(segments: Vec<TextSegment>, names: &mut Vec<String>) -> Vec<GooglePart> {
    segments
        .into_iter()
        .filter_map(|segment| match segment {
            TextSegment::Text(text) if text.is_empty() => None,
            TextSegment::Text(text) => Some(GooglePart::Text { text }),
            TextSegment::Placeholder(name) => {
                names.push(name.clone());
                Some(GooglePart::Text {
                    text: placeholder_token(&name),
                })
            }
        })
        .collect()
}

/// Splits media placeholders out of a Decisions `input`.
///
/// Input without a placeholder keeps its authored form. Otherwise it becomes
/// content blocks, each placeholder its own text block for
/// [`bind_media_decisions`] to replace; Decisions joins adjacent text blocks
/// without a separator, so the split text reads as authored.
fn split_decisions(input: &mut GoogleDecisionsInput, names: &mut Vec<String>) {
    let has_placeholder = |text: &str| media_placeholder_regex().is_match(text);
    let split = match input {
        GoogleDecisionsInput::Text(text) => has_placeholder(text),
        GoogleDecisionsInput::Content(block) => {
            matches!(block, GoogleDecisionsContent::Text { text } if has_placeholder(text))
        }
        GoogleDecisionsInput::Contents(blocks) => blocks.iter().any(
            |block| matches!(block, GoogleDecisionsContent::Text { text } if has_placeholder(text)),
        ),
    };
    if !split {
        return;
    }
    let blocks = match std::mem::replace(input, GoogleDecisionsInput::Contents(Vec::new())) {
        GoogleDecisionsInput::Text(text) => vec![GoogleDecisionsContent::Text { text }],
        GoogleDecisionsInput::Content(block) => vec![block],
        GoogleDecisionsInput::Contents(blocks) => blocks,
    };
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            GoogleDecisionsContent::Text { text } => {
                out.extend(
                    media_segments(text)
                        .into_iter()
                        .filter_map(|segment| match segment {
                            TextSegment::Text(text) if text.is_empty() => None,
                            TextSegment::Text(text) => Some(GoogleDecisionsContent::Text { text }),
                            TextSegment::Placeholder(name) => {
                                let text = placeholder_token(&name);
                                names.push(name);
                                Some(GoogleDecisionsContent::Text { text })
                            }
                        }),
                );
            }
            other => out.push(other),
        }
    }
    *input = GoogleDecisionsInput::Contents(out);
}

/// [`split_text_on_media`] for owned text, which moves text without a media
/// placeholder into its one segment instead of copying it.
fn media_segments(text: String) -> Vec<TextSegment> {
    if text.is_empty() {
        Vec::new()
    } else if media_placeholder_regex().is_match(&text) {
        split_text_on_media(&text)
    } else {
        vec![TextSegment::Text(text)]
    }
}

fn bind_media_openai_chat(
    request: &mut OpenAiChatRequest,
    name: &str,
    media: &MediaRef,
) -> SkaldResult<()> {
    let sentinel = placeholder_token(name);
    let mut found = false;
    for message in &mut request.messages {
        if message.role == "system" {
            continue;
        }
        let Some(OpenAiMessageContent::Parts(parts)) = &mut message.content else {
            continue;
        };
        for part in parts {
            let is_match =
                matches!(part, OpenAiContentPart::Text { text } if text.trim() == sentinel);
            if !is_match {
                continue;
            }
            if matches!(part, OpenAiContentPart::Text { text } if text != &sentinel) {
                return Err(SkaldError::MediaPlaceholderNotIsolated {
                    name: name.to_owned(),
                });
            }
            *part = build_openai_chat_part(media)?;
            found = true;
        }
    }
    found_or_missing(found, name)
}

/// Replaces the isolated `name` placeholder part in Responses message items
/// with `media`.
///
/// Text shorthand input has no split-out placeholder part, so it binds
/// nothing and reports the placeholder missing.
///
/// # Errors
///
/// Returns [`SkaldError::MediaPlaceholderNotIsolated`] when the placeholder
/// shares its part with other text, a media build error, or the missing
/// placeholder error when no part names `name`.
fn bind_media_openai_responses(
    request: &mut OpenAiResponsesRequest,
    name: &str,
    media: &MediaRef,
) -> SkaldResult<()> {
    let sentinel = placeholder_token(name);
    let mut found = false;
    // Text shorthand holds no split-out placeholder part to bind.
    let OpenAiResponsesInput::Items(items) = &mut request.input else {
        return found_or_missing(found, name);
    };
    for item in items {
        let OpenAiResponseItem::Message { content, .. } = item else {
            continue;
        };
        for part in content {
            let (OpenAiResponseContentPart::InputText { text }
            | OpenAiResponseContentPart::OutputText { text }) = part
            else {
                continue;
            };
            if text.trim() != sentinel {
                continue;
            }
            if text != &sentinel {
                return Err(SkaldError::MediaPlaceholderNotIsolated {
                    name: name.to_owned(),
                });
            }
            *part = build_openai_response_part(media)?;
            found = true;
        }
    }
    found_or_missing(found, name)
}

fn bind_media_anthropic(
    request: &mut AnthropicMessagesRequest,
    name: &str,
    media: &MediaRef,
) -> SkaldResult<()> {
    let sentinel = placeholder_token(name);
    let mut found = false;
    for message in &mut request.messages {
        for block in &mut message.content {
            let is_match = matches!(block, AnthropicContentBlock::Text { text, .. } if text.trim() == sentinel);
            if !is_match {
                continue;
            }
            if matches!(block, AnthropicContentBlock::Text { text, .. } if text != &sentinel) {
                return Err(SkaldError::MediaPlaceholderNotIsolated {
                    name: name.to_owned(),
                });
            }
            *block = build_anthropic_block(media);
            found = true;
        }
    }
    found_or_missing(found, name)
}

fn bind_media_google(
    request: &mut GoogleGenerateContentRequest,
    name: &str,
    media: &MediaRef,
    provider: ProviderName,
) -> SkaldResult<()> {
    let sentinel = placeholder_token(name);
    let mut found = false;
    for content in &mut request.contents {
        for part in &mut content.parts {
            let is_match = matches!(part, GooglePart::Text { text } if text.trim() == sentinel);
            if !is_match {
                continue;
            }
            if matches!(part, GooglePart::Text { text } if text != &sentinel) {
                return Err(SkaldError::MediaPlaceholderNotIsolated {
                    name: name.to_owned(),
                });
            }
            *part = build_google_part(media, provider.clone())?;
            found = true;
        }
    }
    found_or_missing(found, name)
}

/// Replaces each isolated `${media:name}` text block of a Decisions input
/// with the native media block of `media`.
///
/// # Errors
///
/// Returns [`SkaldError::MediaPlaceholderNotIsolated`] when the placeholder
/// shares its block with other text, [`SkaldError::MediaPlaceholderNotFound`]
/// when the input holds none, and the refusals of [`build_decisions_block`].
fn bind_media_decisions(
    request: &mut GoogleDecisionsRequest,
    name: &str,
    media: &MediaRef,
) -> SkaldResult<()> {
    let sentinel = placeholder_token(name);
    let GoogleDecisionsInput::Contents(blocks) = &mut request.input else {
        return found_or_missing(false, name);
    };
    let mut found = false;
    for block in blocks {
        let GoogleDecisionsContent::Text { text } = block else {
            continue;
        };
        if text.trim() != sentinel {
            continue;
        }
        if *text != sentinel {
            return Err(SkaldError::MediaPlaceholderNotIsolated {
                name: name.to_owned(),
            });
        }
        *block = build_decisions_block(media)?;
        found = true;
    }
    found_or_missing(found, name)
}

/// The Decisions content block of `media`: an image block for an image, and
/// for a document the audio, video, or PDF document block its MIME type
/// names. Inline bytes become `data`; a URL or file URI becomes `uri`.
///
/// # Errors
///
/// Returns [`SkaldError::InvalidMediaType`] for a document whose MIME type is
/// not audio, video, or `application/pdf`.
fn build_decisions_block(media: &MediaRef) -> SkaldResult<GoogleDecisionsContent> {
    let (data, uri, mime_type) = match &media.source {
        MediaSource::Base64 { mime_type, data } => {
            (Some(data.clone()), None, Some(mime_type.clone()))
        }
        MediaSource::Url { url, mime_type } => (None, Some(url.clone()), mime_type.clone()),
        MediaSource::File { uri, mime_type } => (None, Some(uri.clone()), mime_type.clone()),
    };
    if media.kind == MediaKind::Image {
        return Ok(GoogleDecisionsContent::Image {
            data,
            uri,
            mime_type,
            resolution: None,
        });
    }
    match DecisionsDocument::of(mime_type.as_deref()) {
        Some(DecisionsDocument::Audio) => Ok(GoogleDecisionsContent::Audio {
            data,
            uri,
            mime_type,
        }),
        Some(DecisionsDocument::Video) => Ok(GoogleDecisionsContent::Video {
            data,
            uri,
            mime_type,
            resolution: None,
        }),
        Some(DecisionsDocument::Pdf) => Ok(GoogleDecisionsContent::Document {
            data,
            uri,
            mime_type,
        }),
        None => Err(SkaldError::InvalidMediaType(format!(
            "Gemini Decisions documents are audio, video, or application/pdf, not `{}`",
            mime_type.unwrap_or_default()
        ))),
    }
}

/// The Decisions block a document binding becomes, chosen by MIME type.
#[derive(Clone, Copy)]
enum DecisionsDocument {
    /// `audio/*`.
    Audio,
    /// `video/*`.
    Video,
    /// `application/pdf`, or no declared type.
    Pdf,
}

impl DecisionsDocument {
    /// The block of a document with `mime_type`, or `None` for a type
    /// Decisions does not accept.
    fn of(mime_type: Option<&str>) -> Option<Self> {
        let Some(mime) = mime_type.map(str::to_ascii_lowercase) else {
            return Some(Self::Pdf);
        };
        if mime.starts_with("audio/") {
            Some(Self::Audio)
        } else if mime.starts_with("video/") {
            Some(Self::Video)
        } else {
            (mime == "application/pdf").then_some(Self::Pdf)
        }
    }
}

fn found_or_missing(found: bool, name: &str) -> SkaldResult<()> {
    if found {
        Ok(())
    } else {
        Err(SkaldError::MediaPlaceholderNotFound {
            name: name.to_owned(),
        })
    }
}

/// The provider-native content each dialect uses for this media, the same
/// content a `${media:name}` placeholder binds, for a caller that places
/// media itself, such as a tool result.
impl MediaRef {
    /// The OpenAI Chat content part.
    ///
    /// # Errors
    /// Returns [`SkaldError`] for media OpenAI Chat cannot carry, such as a
    /// document by URL.
    pub fn openai_chat_part(&self) -> SkaldResult<OpenAiContentPart> {
        build_openai_chat_part(self)
    }

    /// The OpenAI Responses content part.
    ///
    /// # Errors
    /// Returns [`SkaldError`] for media OpenAI Responses cannot carry, such
    /// as an inline document.
    pub fn openai_response_part(&self) -> SkaldResult<OpenAiResponseContentPart> {
        build_openai_response_part(self)
    }

    /// The Anthropic content block.
    #[must_use]
    pub fn anthropic_block(&self) -> AnthropicContentBlock {
        build_anthropic_block(self)
    }

    /// The Gemini or Vertex part, for whichever `provider` names.
    ///
    /// # Errors
    /// Returns [`SkaldError`] for a reference the provider cannot fetch or
    /// one with no MIME type.
    pub fn google_part(&self, provider: ProviderName) -> SkaldResult<GooglePart> {
        build_google_part(self, provider)
    }
}

fn build_openai_chat_part(media: &MediaRef) -> SkaldResult<OpenAiContentPart> {
    Ok(match (media.kind, &media.source) {
        (MediaKind::Image, MediaSource::Url { url, .. }) => OpenAiContentPart::ImageUrl {
            image_url: OpenAiImageUrl {
                url: url.clone(),
                detail: None,
            },
        },
        (MediaKind::Image, MediaSource::Base64 { mime_type, data }) => {
            validate_mime(mime_type)?;
            OpenAiContentPart::ImageUrl {
                image_url: OpenAiImageUrl {
                    url: data_url(mime_type, data),
                    detail: None,
                },
            }
        }
        (MediaKind::Image, MediaSource::File { uri, .. })
        | (MediaKind::Document, MediaSource::File { uri, .. }) => OpenAiContentPart::File {
            file: OpenAiFilePart {
                file_id: Some(uri.clone()),
                file_data: None,
                filename: None,
            },
        },
        (MediaKind::Document, MediaSource::Url { .. }) => {
            return Err(SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::OpenAi,
                kind: MediaKind::Document,
            });
        }
        (MediaKind::Document, MediaSource::Base64 { mime_type, data }) => {
            validate_mime(mime_type)?;
            OpenAiContentPart::File {
                file: OpenAiFilePart {
                    file_id: None,
                    file_data: Some(data_url(mime_type, data)),
                    filename: None,
                },
            }
        }
    })
}

fn build_openai_response_part(media: &MediaRef) -> SkaldResult<OpenAiResponseContentPart> {
    Ok(match (media.kind, &media.source) {
        (MediaKind::Image, MediaSource::Url { url, .. }) => OpenAiResponseContentPart::InputImage {
            image_url: url.clone(),
            detail: None,
        },
        (MediaKind::Image, MediaSource::Base64 { mime_type, data }) => {
            validate_mime(mime_type)?;
            OpenAiResponseContentPart::InputImage {
                image_url: data_url(mime_type, data),
                detail: None,
            }
        }
        (_, MediaSource::File { uri, .. }) => OpenAiResponseContentPart::InputFile {
            file_id: uri.clone(),
        },
        (MediaKind::Document, MediaSource::Url { .. } | MediaSource::Base64 { .. }) => {
            return Err(SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::OpenAi,
                kind: MediaKind::Document,
            });
        }
    })
}

fn build_anthropic_block(media: &MediaRef) -> AnthropicContentBlock {
    match (media.kind, &media.source) {
        (MediaKind::Image, MediaSource::Url { url, .. }) => AnthropicContentBlock::Image {
            source: AnthropicImageSource::Url { url: url.clone() },
            cache_control: None,
        },
        (MediaKind::Image, MediaSource::Base64 { mime_type, data }) => {
            AnthropicContentBlock::Image {
                source: AnthropicImageSource::Base64 {
                    media_type: mime_type.clone(),
                    data: data.clone(),
                },
                cache_control: None,
            }
        }
        (MediaKind::Image, MediaSource::File { uri, .. }) => AnthropicContentBlock::Image {
            source: AnthropicImageSource::FileId {
                file_id: uri.clone(),
            },
            cache_control: None,
        },
        (MediaKind::Document, MediaSource::Url { url, .. }) => AnthropicContentBlock::Document {
            source: AnthropicDocumentSource::Url { url: url.clone() },
            cache_control: None,
            title: None,
            context: None,
            citations: None,
        },
        (MediaKind::Document, MediaSource::Base64 { mime_type, data }) => {
            AnthropicContentBlock::Document {
                source: AnthropicDocumentSource::Base64 {
                    media_type: mime_type.clone(),
                    data: data.clone(),
                },
                cache_control: None,
                title: None,
                context: None,
                citations: None,
            }
        }
        (MediaKind::Document, MediaSource::File { uri, .. }) => AnthropicContentBlock::Document {
            source: AnthropicDocumentSource::FileId {
                file_id: uri.clone(),
            },
            cache_control: None,
            title: None,
            context: None,
            citations: None,
        },
    }
}

fn build_google_part(media: &MediaRef, provider: ProviderName) -> SkaldResult<GooglePart> {
    match &media.source {
        MediaSource::Base64 { mime_type, data } => {
            validate_mime(mime_type)?;
            Ok(GooglePart::InlineData {
                inline_data: GoogleInlineData {
                    mime_type: mime_type.clone(),
                    data: data.clone(),
                },
            })
        }
        MediaSource::Url { url, mime_type } => {
            let mime_type = required_mime(
                mime_type.as_deref(),
                "Gemini URL media requires explicit mime_type",
            )?;
            if url.starts_with("gs://") || is_gemini_file_api_url(url) {
                Ok(GooglePart::FileData {
                    file_data: GoogleFileData {
                        mime_type,
                        file_uri: url.clone(),
                    },
                })
            } else {
                Err(SkaldError::UnsupportedMediaForProvider {
                    provider,
                    kind: media.kind,
                })
            }
        }
        MediaSource::File { uri, mime_type } => {
            let mime_type = required_mime(
                mime_type.as_deref(),
                "Gemini file URI requires explicit mime_type",
            )?;
            Ok(GooglePart::FileData {
                file_data: GoogleFileData {
                    mime_type,
                    file_uri: uri.clone(),
                },
            })
        }
    }
}

/// Image MIME types OpenAI and Anthropic accept as image input.
const PORTABLE_IMAGE_TYPES: [&str; 4] = ["image/gif", "image/jpeg", "image/png", "image/webp"];

/// Refuses a media source its destination cannot carry, before any request
/// part is replaced.
///
/// Inline base64 must decode and stay within [`MAX_MEDIA_FILE_BYTES`]; any
/// declared MIME type must be `type/subtype` and match the kind (`image/*`
/// for images, anything else for documents). OpenAI and Anthropic images
/// must be GIF, JPEG, PNG, or WebP; Anthropic inline documents must be PDF;
/// GenerateContent file URIs must be `gs://` or Gemini File API URIs.
/// Provider file ids are otherwise passed through unexamined. Pure: nothing
/// is fetched or uploaded.
///
/// # Errors
///
/// Returns [`SkaldError::InvalidMediaType`] for undecodable base64 or an
/// invalid, mismatched, or provider-unsupported MIME type,
/// [`SkaldError::MediaTooLarge`] for an over-budget payload, and
/// [`SkaldError::UnsupportedMediaForProvider`] for a refused Google file URI.
fn check_media_source(
    request: &ProviderRequest,
    provider: ProviderName,
    name: &str,
    media: &MediaRef,
) -> SkaldResult<()> {
    use base64::Engine;

    let invalid_type = |message: String| Err(SkaldError::InvalidMediaType(message));
    let mime_type = match &media.source {
        MediaSource::Base64 { mime_type, data } => {
            // Text longer than any in-budget encoding is refused undecoded.
            let encoded = data.len() as u64;
            let size = if encoded > MAX_MEDIA_FILE_BYTES.div_ceil(3) * 4 {
                encoded / 4 * 3
            } else {
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| {
                        SkaldError::InvalidMediaType(format!(
                            "media `{name}` data is not valid base64"
                        ))
                    })?
                    .len() as u64
            };
            if size > MAX_MEDIA_FILE_BYTES {
                return Err(SkaldError::MediaTooLarge {
                    path: placeholder_token(name),
                    size,
                    limit: MAX_MEDIA_FILE_BYTES,
                });
            }
            Some(mime_type.as_str())
        }
        MediaSource::Url { mime_type, .. } | MediaSource::File { mime_type, .. } => {
            mime_type.as_deref()
        }
    };
    if let Some(mime_type) = mime_type {
        let mime = mime_type.to_ascii_lowercase();
        let well_formed = mime.split_once('/').is_some_and(|(top, sub)| {
            !top.is_empty()
                && !sub.is_empty()
                && !mime.contains(|c: char| c.is_whitespace() || c.is_control())
        });
        if !well_formed {
            return invalid_type(format!(
                "media `{name}` mime_type `{mime_type}` is not type/subtype"
            ));
        }
        if mime.starts_with("image/") != (media.kind == MediaKind::Image) {
            return invalid_type(format!(
                "media `{name}` mime_type `{mime_type}` does not match kind {:?}",
                media.kind
            ));
        }
        let anthropic = matches!(request, ProviderRequest::AnthropicMessage(_));
        let openai = matches!(
            request,
            ProviderRequest::OpenAiChatCompletion(_) | ProviderRequest::OpenAiResponses(_)
        );
        if media.kind == MediaKind::Image
            && (anthropic || openai)
            && !PORTABLE_IMAGE_TYPES.contains(&mime.as_str())
        {
            return invalid_type(format!(
                "media `{name}` image type `{mime_type}` is not GIF, JPEG, PNG, or WebP"
            ));
        }
        if anthropic
            && media.kind == MediaKind::Document
            && matches!(media.source, MediaSource::Base64 { .. })
            && mime != "application/pdf"
        {
            return invalid_type(format!(
                "media `{name}` inline Anthropic documents must be application/pdf, not `{mime_type}`"
            ));
        }
    }
    if matches!(request, ProviderRequest::GeminiDecisions(_)) {
        if let MediaSource::Url { url: uri, .. } | MediaSource::File { uri, .. } = &media.source
            && (!uri.starts_with("https://")
                || !crate::wire::google_decisions::decisions_uri_accepted(uri))
        {
            return Err(SkaldError::UnsupportedMediaForProvider {
                provider,
                kind: media.kind,
            });
        }
        if media.kind == MediaKind::Document && DecisionsDocument::of(mime_type).is_none() {
            return invalid_type(format!(
                "media `{name}` Gemini Decisions documents are audio, video, or application/pdf"
            ));
        }
    }
    let google = matches!(request, ProviderRequest::GeminiGenerateContent(_));
    if google && mime_type.is_none() {
        return invalid_type(format!(
            "media `{name}` needs an explicit mime_type for Gemini"
        ));
    }
    if let (true, MediaSource::File { uri, .. }) = (google, &media.source)
        && !(uri.starts_with("gs://") || is_gemini_file_api_url(uri))
    {
        return Err(SkaldError::UnsupportedMediaForProvider {
            provider,
            kind: media.kind,
        });
    }
    Ok(())
}

/// Refuses a blank MIME type on an inline or URI media source before it is
/// bound into a request.
///
/// # Errors
/// Returns [`SkaldError::InvalidMediaType`] when `mime_type` is empty or
/// whitespace.
fn validate_mime(mime_type: &str) -> SkaldResult<()> {
    if mime_type.trim().is_empty() {
        Err(SkaldError::InvalidMediaType(
            "media source requires a non-empty mime_type".to_owned(),
        ))
    } else {
        Ok(())
    }
}

fn required_mime(mime_type: Option<&str>, message: &str) -> SkaldResult<String> {
    let Some(mime_type) = mime_type else {
        return Err(SkaldError::InvalidMediaType(message.to_owned()));
    };
    validate_mime(mime_type)?;
    Ok(mime_type.to_owned())
}

fn data_url(mime_type: &str, data: &str) -> String {
    format!("data:{mime_type};base64,{data}")
}

fn is_gemini_file_api_url(url: &str) -> bool {
    url.starts_with("https://generativelanguage.googleapis.com/v1/")
        || url.starts_with("https://generativelanguage.googleapis.com/v1beta/")
}

#[cfg(test)]
mod placeholder_syntax_tests {
    use super::*;
    use crate::request::ProviderRequest;
    use crate::wire::openai_chat::{OpenAiChatMessage, OpenAiChatRequest, OpenAiMessageContent};

    fn openai_request_with_user(text: &str) -> ProviderRequest {
        ProviderRequest::OpenAiChatCompletion(OpenAiChatRequest {
            model: "gpt-test".into(),
            messages: vec![OpenAiChatMessage {
                role: "user".into(),
                content: Some(OpenAiMessageContent::Text(text.into())),
                ..Default::default()
            }],
            response_format: None,
            stream: None,
            stream_options: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            settings: OpenAiChatSettings::default(),
        })
    }

    #[test]
    fn extract_finds_dollar_brace() {
        let request = openai_request_with_user("hello ${name}");
        let vars = extract_text_variables(&request).expect("extracts");
        assert_eq!(vars, vec!["name".to_string()]);
    }

    #[test]
    fn extract_finds_mustache() {
        let request = openai_request_with_user("hello {{name}}");
        let vars = extract_text_variables(&request).expect("extracts");
        assert_eq!(vars, vec!["name".to_string()]);
    }

    #[test]
    fn extract_finds_mixed() {
        let request = openai_request_with_user("${a} and {{b}} and ${a}");
        let vars = extract_text_variables(&request).expect("extracts");
        assert_eq!(vars, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn extract_does_not_capture_media_prefix() {
        let request = openai_request_with_user("hello ${media:img}");
        let vars = extract_text_variables(&request).expect("extracts");
        assert!(vars.is_empty());
    }

    #[test]
    fn extract_does_not_capture_single_brace() {
        let request = openai_request_with_user("hello {name}");
        let vars = extract_text_variables(&request).expect("extracts");
        assert!(vars.is_empty());
    }

    /// Proves `render` substitutes exactly as `bind_mut` does, including a
    /// bound value that names a later variable and a lone `$` that names none.
    ///
    /// # Panics
    /// Panics when the Prompt does not build, render, or bind, or the two
    /// requests differ.
    #[test]
    fn render_matches_bind_mut() {
        let prompt = Prompt::new(
            openai_request_with_user("${a} costs $5 and {{b}}"),
            "gpt-test",
        )
        .expect("prompt builds");
        let vars = [("a", "${b}"), ("b", "two")];
        let mut bound = prompt.clone();
        bound.bind_mut(&vars).expect("binds");
        assert_eq!(prompt.render(&vars).expect("renders"), bound.request);
    }

    /// Proves `${name}` placeholders render.
    ///
    /// # Panics
    /// Panics when the Prompt does not build, render, or serialize, or the
    /// rendered request lacks the bound text.
    #[test]
    fn render_binds_dollar_brace() {
        let prompt = Prompt::new(openai_request_with_user("hello ${name}"), "gpt-test")
            .expect("prompt builds");
        let rendered = prompt.render(&[("name", "world")]).expect("renders");
        let json = serde_json::to_string(&rendered).expect("serializes");
        assert!(json.contains("hello world"));
    }

    /// Proves `{{name}}` placeholders render.
    ///
    /// # Panics
    /// Panics when the Prompt does not build, render, or serialize, or the
    /// rendered request lacks the bound text.
    #[test]
    fn render_binds_mustache() {
        let prompt = Prompt::new(openai_request_with_user("hello {{name}}"), "gpt-test")
            .expect("prompt builds");
        let rendered = prompt.render(&[("name", "world")]).expect("renders");
        let json = serde_json::to_string(&rendered).expect("serializes");
        assert!(json.contains("hello world"));
    }

    /// Proves both placeholder grammars render together in one pass.
    ///
    /// # Panics
    /// Panics when the Prompt does not build, render, or serialize, or the
    /// rendered request lacks the bound text.
    #[test]
    fn render_binds_mixed_syntax_in_one_pass() {
        let prompt = Prompt::new(openai_request_with_user("${a} or {{a}}"), "gpt-test")
            .expect("prompt builds");
        let rendered = prompt.render(&[("a", "X")]).expect("renders");
        let json = serde_json::to_string(&rendered).expect("serializes");
        assert!(json.contains("X or X"));
    }
}

#[cfg(test)]
mod prompt_media {
    use crate::common;
    use crate::wire::anthropic_messages::{AnthropicContentBlock, AnthropicDocumentSource};
    use crate::wire::google_generate::GooglePart;
    use crate::wire::openai_chat::{OpenAiContentPart, OpenAiMessageContent};
    use crate::{MediaKind, MediaRef, Prompt, ProviderName, ProviderRequest, SkaldError};

    /// Builds a Prompt over `request` whose literal model is the body's own
    /// model, or `model` for a model-less GenerateContent body.
    ///
    /// # Panics
    ///
    /// Panics when the request cannot be serialized or is not a valid Prompt.
    fn prompt(request: ProviderRequest) -> Prompt {
        let body = serde_json::to_value(&request).expect("request json");
        let model = body["body"]["model"].as_str().unwrap_or("model").to_owned();
        Prompt::new(request, model).expect("prompt is valid")
    }

    /// An OpenAI Chat Prompt with a system turn and one user turn carrying
    /// `text`, used to bind media placeholders in the user content.
    ///
    /// # Panics
    /// Panics when the request is not a valid Prompt.
    fn openai_prompt(text: &str) -> Prompt {
        let mut request = common::openai_chat_request();
        request.messages.truncate(2);
        request.messages[0].content = Some(OpenAiMessageContent::Text("system".to_owned()));
        request.messages[1].content = Some(OpenAiMessageContent::Text(text.to_owned()));
        prompt(ProviderRequest::OpenAiChatCompletion(request))
    }

    fn anthropic_prompt(text: &str) -> Prompt {
        let mut request = common::anthropic_request();
        request.system = None;
        request.messages[0].content = vec![AnthropicContentBlock::Text {
            text: text.to_owned(),
            cache_control: None,
            citations: None,
        }];
        prompt(ProviderRequest::AnthropicMessage(request))
    }

    fn google_prompt(text: &str) -> Prompt {
        let mut request = common::google_request();
        request.contents[0].parts = vec![GooglePart::Text {
            text: text.to_owned(),
        }];
        prompt(ProviderRequest::GeminiGenerateContent(request))
    }

    #[test]
    fn media_variables_populated_and_split_at_construction() {
        let prompt = openai_prompt("before ${media:logo} after ${media:logo}");
        assert_eq!(prompt.media_variables, vec!["logo"]);

        let ProviderRequest::OpenAiChatCompletion(request) = prompt.request else {
            panic!("expected OpenAI request");
        };
        let Some(OpenAiMessageContent::Parts(parts)) = &request.messages[1].content else {
            panic!("media placeholder should force native parts");
        };
        assert!(matches!(parts[0], OpenAiContentPart::Text { ref text } if text == "before "));
        assert!(
            matches!(parts[1], OpenAiContentPart::Text { ref text } if text == "${media:logo}")
        );
        assert!(matches!(parts[2], OpenAiContentPart::Text { ref text } if text == " after "));
        assert!(
            matches!(parts[3], OpenAiContentPart::Text { ref text } if text == "${media:logo}")
        );
    }

    /// Proves a media placeholder in system content is refused at construction.
    ///
    /// # Panics
    /// Panics when the Prompt builds or is refused with another error.
    #[test]
    fn media_placeholder_in_system_message_is_rejected() {
        let mut request = common::openai_chat_request();
        request.messages[0].content =
            Some(OpenAiMessageContent::Text("system ${media:x}".to_owned()));
        let err =
            Prompt::new(ProviderRequest::OpenAiChatCompletion(request), "gpt-4o").unwrap_err();
        assert_eq!(
            err,
            SkaldError::MediaInSystemMessage {
                name: "x".to_owned()
            }
        );
        assert_eq!(err.code(), "SKALD_SPEC_400_MEDIA_IN_SYSTEM_MESSAGE");
    }

    #[test]
    fn bind_media_replaces_all_openai_placeholders_and_preserves_text_variables() {
        let bound = openai_prompt("Hello {{name}} ${media:logo} ${media:logo}")
            .bind_media(
                "logo",
                &MediaRef::image_url("https://example.com/logo.png", None),
            )
            .unwrap();
        assert_eq!(bound.variables, vec!["name"]);
        assert!(bound.media_variables.is_empty());
        let ProviderRequest::OpenAiChatCompletion(request) = bound.request else {
            panic!("expected OpenAI request");
        };
        let Some(OpenAiMessageContent::Parts(parts)) = &request.messages[1].content else {
            panic!("expected parts");
        };
        assert!(matches!(parts[1], OpenAiContentPart::ImageUrl { .. }));
        assert!(matches!(parts[3], OpenAiContentPart::ImageUrl { .. }));
    }

    #[test]
    fn render_fails_when_media_variable_is_unbound() {
        let err = openai_prompt("${media:logo}").render(&[]).unwrap_err();
        assert_eq!(
            err,
            SkaldError::MissingMediaVariable {
                name: "logo".to_owned()
            }
        );
        assert_eq!(err.code(), "SKALD_SPEC_422_MISSING_MEDIA_VARIABLE");
    }

    #[test]
    fn missing_media_placeholder_returns_stable_error() {
        let err = openai_prompt("plain")
            .bind_media(
                "logo",
                &MediaRef::image_url("https://example.com/logo.png", None),
            )
            .unwrap_err();
        assert_eq!(
            err,
            SkaldError::MediaPlaceholderNotFound {
                name: "logo".to_owned()
            }
        );
        assert_eq!(err.code(), "SKALD_SPEC_422_MEDIA_PLACEHOLDER_NOT_FOUND");
    }

    #[test]
    fn openai_media_matrix() {
        let image = openai_prompt("${media:image}")
            .bind_media("image", &MediaRef::image_base64("image/png", "AAAA"))
            .unwrap();
        let ProviderRequest::OpenAiChatCompletion(image) = image.request else {
            panic!("expected OpenAI request");
        };
        let Some(OpenAiMessageContent::Parts(parts)) = &image.messages[1].content else {
            panic!("expected parts");
        };
        assert!(matches!(parts[0], OpenAiContentPart::ImageUrl { .. }));

        let document = openai_prompt("${media:doc}")
            .bind_media("doc", &MediaRef::document_base64("application/pdf", "BBBB"))
            .unwrap();
        let ProviderRequest::OpenAiChatCompletion(document) = document.request else {
            panic!("expected OpenAI request");
        };
        let Some(OpenAiMessageContent::Parts(parts)) = &document.messages[1].content else {
            panic!("expected parts");
        };
        assert!(matches!(parts[0], OpenAiContentPart::File { .. }));

        let err = openai_prompt("${media:doc}")
            .bind_media(
                "doc",
                &MediaRef::document_url("https://example.com/doc.pdf", None),
            )
            .unwrap_err();
        assert_eq!(
            err,
            SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::OpenAi,
                kind: MediaKind::Document,
            }
        );
    }

    #[test]
    fn anthropic_accepts_image_and_document_url_and_base64() {
        let image = anthropic_prompt("${media:image}")
            .bind_media(
                "image",
                &MediaRef::image_url("https://example.com/image.png", None),
            )
            .unwrap();
        let ProviderRequest::AnthropicMessage(image) = image.request else {
            panic!("expected Anthropic request");
        };
        assert!(matches!(
            image.messages[0].content[0],
            AnthropicContentBlock::Image { .. }
        ));

        let document = anthropic_prompt("${media:doc}")
            .bind_media("doc", &MediaRef::document_base64("application/pdf", "AAAA"))
            .unwrap();
        let ProviderRequest::AnthropicMessage(document) = document.request else {
            panic!("expected Anthropic request");
        };
        assert!(matches!(
            document.messages[0].content[0],
            AnthropicContentBlock::Document {
                source: AnthropicDocumentSource::Base64 { .. },
                ..
            }
        ));
    }

    #[test]
    fn google_media_matrix_and_rejections() {
        let inline = google_prompt("${media:image}")
            .bind_media("image", &MediaRef::image_base64("image/png", "AAAA"))
            .unwrap();
        let ProviderRequest::GeminiGenerateContent(inline) = inline.request else {
            panic!("expected Google request");
        };
        assert!(matches!(
            inline.contents[0].parts[0],
            GooglePart::InlineData { .. }
        ));

        let file = google_prompt("${media:image}")
            .bind_media(
                "image",
                &MediaRef::image_url("gs://bucket/image.png", Some("image/png".to_owned())),
            )
            .unwrap();
        let ProviderRequest::GeminiGenerateContent(file) = file.request else {
            panic!("expected Google request");
        };
        assert!(matches!(
            file.contents[0].parts[0],
            GooglePart::FileData { .. }
        ));

        let https = google_prompt("${media:image}")
            .bind_media(
                "image",
                &MediaRef::image_url(
                    "https://example.com/image.png",
                    Some("image/png".to_owned()),
                ),
            )
            .unwrap_err();
        assert_eq!(
            https,
            SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::Google,
                kind: MediaKind::Image,
            }
        );

        let mut vertex = google_prompt("${media:image}");
        vertex.provider = Some(ProviderName::Vertex);
        let vertex_https = vertex
            .bind_media(
                "image",
                &MediaRef::image_url(
                    "https://example.com/image.png",
                    Some("image/png".to_owned()),
                ),
            )
            .unwrap_err();
        assert_eq!(
            vertex_https,
            SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::Vertex,
                kind: MediaKind::Image,
            }
        );

        let missing_mime = google_prompt("${media:image}")
            .bind_media("image", &MediaRef::image_file("files/abc", None))
            .unwrap_err();
        assert!(matches!(missing_mime, SkaldError::InvalidMediaType(_)));
    }

    /// A Decisions input keeps its authored form without media; with media
    /// placeholders it splits into content blocks around them, text and
    /// order intact, and binding places native image, audio, video, and PDF
    /// blocks, inline as `data` and by HTTPS URI as `uri`.
    #[test]
    fn decisions_input_binds_native_media_blocks() {
        let decisions = |input: serde_json::Value| {
            prompt(ProviderRequest::GeminiDecisions(
                serde_json::from_value(serde_json::json!({
                    "model": "gemini-decision-1",
                    "input": input,
                    "questions": {"q": {"type": "noul", "instructions": "x"}}
                }))
                .unwrap(),
            ))
        };
        let input = |prompt: &Prompt| {
            let ProviderRequest::GeminiDecisions(request) = &prompt.request else {
                panic!("expected a Decisions request");
            };
            serde_json::to_value(&request.input).unwrap()
        };
        let plain = decisions(serde_json::json!("Review ${context}"));
        assert_eq!(input(&plain), serde_json::json!("Review ${context}"));
        assert!(plain.media_variables.is_empty());

        let media = decisions(serde_json::json!(
            "Photo:\n${media:photo} call ${media:call} clip ${media:clip} form ${media:form} end"
        ));
        assert_eq!(media.media_variables, ["photo", "call", "clip", "form"]);
        let bound = media
            .bind_media("photo", &MediaRef::image_base64("image/png", "AAAA"))
            .unwrap()
            .bind_media(
                "call",
                &MediaRef::document_url("https://example.com/a.wav", Some("audio/wav".to_owned())),
            )
            .unwrap()
            .bind_media("clip", &MediaRef::document_base64("video/mp4", "AAAA"))
            .unwrap()
            .bind_media(
                "form",
                &MediaRef::document_base64("application/pdf", "AAAA"),
            )
            .unwrap();
        assert_eq!(
            input(&bound),
            serde_json::json!([
                {"type": "text", "text": "Photo:\n"},
                {"type": "image", "data": "AAAA", "mime_type": "image/png"},
                {"type": "text", "text": " call "},
                {"type": "audio", "uri": "https://example.com/a.wav", "mime_type": "audio/wav"},
                {"type": "text", "text": " clip "},
                {"type": "video", "data": "AAAA", "mime_type": "video/mp4"},
                {"type": "text", "text": " form "},
                {"type": "document", "data": "AAAA", "mime_type": "application/pdf"},
                {"type": "text", "text": " end"},
            ])
        );
        assert!(bound.render(&[]).is_ok());

        let photo = || decisions(serde_json::json!([{"type": "text", "text": "${media:photo}"}]));
        assert_eq!(
            photo()
                .bind_media(
                    "photo",
                    &MediaRef::image_url("gs://bucket/a.png", Some("image/png".to_owned())),
                )
                .unwrap_err(),
            SkaldError::UnsupportedMediaForProvider {
                provider: ProviderName::Google,
                kind: MediaKind::Image,
            }
        );
        assert!(matches!(
            photo()
                .bind_media("photo", &MediaRef::document_base64("text/plain", "AAAA"))
                .unwrap_err(),
            SkaldError::InvalidMediaType(_)
        ));
    }

    #[test]
    fn text_binding_does_not_touch_media_and_media_binding_does_not_touch_text() {
        let after_text = openai_prompt("Hi {{name}} ${media:logo}")
            .bind(&[("name", "Ada")])
            .unwrap();
        assert!(
            serde_json::to_value(&after_text.request)
                .unwrap()
                .to_string()
                .contains("${media:logo}")
        );

        let after_media = after_text
            .bind_media(
                "logo",
                &MediaRef::image_url("https://example.com/logo.png", None),
            )
            .unwrap();
        assert!(
            serde_json::to_value(&after_media.request)
                .unwrap()
                .to_string()
                .contains("Ada")
        );
    }
}

#[cfg(test)]
mod prompt_render {
    use serde_json::{Value, json};

    use crate::common;
    use crate::wire::anthropic_messages::AnthropicContentBlock;
    use crate::{Prompt, ProviderRequest, ResponseType, SkaldError};

    /// A Prompt assembled field by field over `request` with the given text
    /// `variables`, bypassing construction so render tests can declare exactly
    /// the variables they exercise.
    fn prompt(request: ProviderRequest, variables: Vec<&str>) -> Prompt {
        Prompt {
            request,
            model: "model".to_string(),
            variables: variables.into_iter().map(str::to_string).collect(),
            media_variables: Vec::new(),
            response_type: ResponseType::Text,
            provider: None,
            authored: None,
            media_kinds: Vec::new(),
            named_format: None,
            system_variables: Vec::new(),
            body_variables: Vec::new(),
        }
    }

    #[test]
    fn render_substitutes_anthropic_variables() {
        let request = ProviderRequest::AnthropicMessage(common::anthropic_request());
        let rendered = prompt(request, vec!["topic", "name"])
            .render(&[("topic", "rules"), ("name", "world")])
            .unwrap();

        let ProviderRequest::AnthropicMessage(rendered) = rendered else {
            panic!("render should preserve provider variant");
        };
        let AnthropicContentBlock::Text { text, .. } = &rendered.messages[0].content[0] else {
            panic!("expected text block");
        };
        assert_eq!(text, "Hello world");
    }

    #[test]
    fn render_repeated_reference_substitutes_all_occurrences() {
        let mut request = common::openai_chat_request();
        request.messages[0].content = Some(crate::wire::openai_chat::OpenAiMessageContent::Text(
            "{{name}} {{name}} {{name}}".to_string(),
        ));
        let rendered = prompt(ProviderRequest::OpenAiChatCompletion(request), vec!["name"])
            .render(&[("name", "Ada")])
            .unwrap();
        let json = serde_json::to_string(&rendered).unwrap();
        assert!(json.contains("Ada Ada Ada"));
    }

    #[test]
    fn render_no_variables_returns_request_unchanged() {
        let request = ProviderRequest::GeminiGenerateContent(common::google_request());
        let rendered = prompt(request.clone(), Vec::new()).render(&[]).unwrap();
        assert_eq!(rendered, request);
    }

    #[test]
    fn render_missing_variable_value_returns_skald_error() {
        let err = prompt(
            ProviderRequest::AnthropicMessage(common::anthropic_request()),
            vec!["name"],
        )
        .render(&[])
        .unwrap_err();
        assert_eq!(err, SkaldError::MissingVariable("name".to_string()));
        assert_eq!(err.code(), "SKALD_SPEC_422_MISSING_VARIABLE");
    }

    #[test]
    fn bind_returns_new_prompt_and_tracks_remaining_variables() {
        let request = ProviderRequest::AnthropicMessage(common::anthropic_request());
        let original = prompt(request, vec!["name", "topic"]);
        let bound = original.bind(&[("name", "Ada")]).unwrap();

        assert_eq!(original.variables, vec!["name", "topic"]);
        assert_eq!(bound.variables, vec!["topic"]);
        let ProviderRequest::AnthropicMessage(request) = &bound.request else {
            panic!("bind should preserve provider variant");
        };
        let AnthropicContentBlock::Text { text, .. } = &request.messages[0].content[0] else {
            panic!("expected text block");
        };
        assert_eq!(text, "Hello Ada");
    }

    #[test]
    fn bind_mut_supports_incremental_parameter_injection() {
        let request = ProviderRequest::OpenAiChatCompletion(common::openai_chat_request());
        let mut prompt = prompt(request, vec!["name"]);
        prompt.bind_mut(&[("name", "Grace")]).unwrap();

        assert!(prompt.variables.is_empty());
        let rendered = prompt.render(&[]).unwrap();
        assert!(serde_json::to_string(&rendered).unwrap().contains("Grace"));
    }

    #[test]
    fn render_escapes_json_special_characters_and_blocks_injection() {
        let request = ProviderRequest::OpenAiChatCompletion(common::openai_chat_request());
        let rendered = prompt(request, vec!["name"])
            .render(&[("name", "\"quoted\", \"new_field\": \"x {{still_text}}")])
            .unwrap();
        let value = serde_json::to_value(&rendered).unwrap();
        assert_eq!(value.get("new_field"), None);
        assert!(
            serde_json::to_string(&rendered)
                .unwrap()
                .contains("\\\"quoted\\\", \\\"new_field\\\": \\\"x {{still_text}}")
        );
    }

    /// A Jev Prompt discovers its `${reply}` state variable, and a value with
    /// quotes and newlines renders into the typed `state` text verbatim.
    #[test]
    fn jev_state_renders_quotes_and_newlines_verbatim() {
        let prompt = Prompt::new(
            ProviderRequest::JevSystemOne(common::jev_request()),
            "jev-latest",
        )
        .unwrap();
        assert_eq!(prompt.variables, ["reply"]);
        assert_eq!(prompt.provider(), crate::ProviderName::Jev);

        let reply = "He said \"no\".\n\"questions\": {}";
        let ProviderRequest::JevSystemOne(rendered) = prompt.render(&[("reply", reply)]).unwrap()
        else {
            panic!("a Jev Prompt renders a Jev request");
        };
        assert_eq!(rendered.state, reply);
        assert_eq!(rendered.questions.len(), 3);
    }

    #[test]
    fn dollar_syntax_is_bound() {
        let mut request = common::google_request();
        if let crate::wire::google_generate::GooglePart::Text { text } =
            &mut request.contents[0].parts[0]
        {
            *text = format!("Hello ${{{}}}", "name");
        }
        let rendered = prompt(
            ProviderRequest::GeminiGenerateContent(request),
            vec!["name"],
        )
        .render(&[("name", "Ada")])
        .unwrap();
        let value: Value = serde_json::to_value(rendered).unwrap();
        assert!(value.to_string().contains("Hello Ada"));
    }

    #[test]
    fn render_same_type_in_same_type_out_for_all_live_requests() {
        assert!(matches!(
            prompt(
                ProviderRequest::OpenAiChatCompletion(common::openai_chat_request()),
                vec!["name"]
            )
            .render(&[("name", "Ada")])
            .unwrap(),
            ProviderRequest::OpenAiChatCompletion(_)
        ));
        assert!(matches!(
            prompt(
                ProviderRequest::OpenAiResponses(common::openai_responses_request()),
                vec!["name"]
            )
            .render(&[("name", "Ada")])
            .unwrap(),
            ProviderRequest::OpenAiResponses(_)
        ));
        assert!(matches!(
            prompt(
                ProviderRequest::GeminiGenerateContent(common::google_request()),
                vec!["name"]
            )
            .render(&[("name", "Ada")])
            .unwrap(),
            ProviderRequest::GeminiGenerateContent(_)
        ));
    }

    #[test]
    fn response_type_json_schema_roundtrips() {
        let response_type = ResponseType::JsonSchema {
            name: "answer".to_string(),
            schema: json!({"type": "object"}).into(),
        };
        let json = serde_json::to_string(&response_type).unwrap();
        assert_eq!(
            serde_json::from_str::<ResponseType>(&json).unwrap(),
            response_type
        );
    }
}

#[cfg(test)]
mod response_schema_edit {
    //! Response-schema edits reach every structured request kind and keep
    //! the derived response type in step.

    use serde_json::json;

    use crate::wire::openai_chat::{OpenAiJsonSchema, OpenAiResponseFormat};
    use crate::{Prompt, ProviderRequest, ResponseType, common};

    /// Rendering still substitutes inside every structured kind's response
    /// schema, and the schema detached for decoding returns to its field.
    ///
    /// # Panics
    /// Panics when a rendered request differs from the same request written
    /// with the value in place, such as a lost or unsubstituted schema.
    #[test]
    fn render_substitutes_and_keeps_every_response_schema() {
        let schema = json!({"type": "object", "description": "for {{name}}"});
        for body in [
            json!({"provider": "open_ai_chat_completion", "body": {
                "model": "m", "messages": [{"role": "user", "content": "hi {{name}}"}],
                "response_format": {"type": "json_schema",
                    "json_schema": {"name": "answer", "schema": schema}}}}),
            json!({"provider": "open_ai_responses", "body": {
                "model": "m", "input": "hi {{name}}",
                "text": {"format": {"type": "json_schema", "name": "answer", "schema": schema}}}}),
            json!({"provider": "anthropic_message", "body": {
                "model": "m", "max_tokens": 16,
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi {{name}}"}]}],
                "output_config": {"format": {"type": "json_schema", "schema": schema}}}}),
            json!({"provider": "gemini_generate_content", "body": {
                "contents": [{"role": "user", "parts": [{"text": "hi {{name}}"}]}],
                "generation_config": {"response_json_schema": schema}}}),
            json!({"provider": "gemini_generate_content", "body": {
                "contents": [{"role": "user", "parts": [{"text": "hi {{name}}"}]}],
                "generation_config": {"response_schema": schema}}}),
        ] {
            let expected: ProviderRequest = common::typed(
                serde_json::from_str(&body.to_string().replace("{{name}}", "Ada")).expect("json"),
            );
            let mut rendered: ProviderRequest = common::typed(body);
            super::substitute(&mut rendered, &[("name", "Ada")]).expect("renders");
            assert_eq!(rendered, expected);
        }
    }

    /// A Prompt's response type shares the schema its request sends, a
    /// render that leaves the schema unchanged keeps sharing it, and an edit
    /// of one copy copies the schema instead of changing the other.
    ///
    /// # Panics
    /// Panics when a schema is copied without a change or an edit leaks into
    /// another copy.
    #[test]
    fn response_schema_is_shared_until_changed() {
        let body = json!({"provider": "open_ai_chat_completion", "body": {
            "model": "m", "messages": [{"role": "user", "content": "hi {{name}}"}],
            "response_format": {"type": "json_schema", "json_schema": {"name": "answer",
                "schema": {"type": "object", "properties": {"slot": {"type": "string"}}}}}}});
        let prompt = Prompt::new(common::typed(body), "m").expect("builds");
        let sent = |request: &ProviderRequest| {
            ResponseType::schema(request)
                .expect("structured request")
                .1
                .clone()
        };
        let ResponseType::JsonSchema {
            schema: derived, ..
        } = &prompt.response_type
        else {
            panic!("structured Prompt");
        };
        assert!(derived.ptr_eq(&sent(&prompt.request)));
        let rendered = prompt.render(&[("name", "Ada")]).expect("renders");
        assert!(sent(&rendered).ptr_eq(&sent(&prompt.request)));

        let mut narrowed = prompt.clone();
        narrowed
            .edit_response_schema_mut(
                &crate::prompt::PreparedSchemas::default(),
                "order",
                |schema| {
                    schema["properties"]["slot"]["enum"] = json!(["order"]);
                },
            )
            .expect("narrowed schema is valid");
        assert!(!sent(&narrowed.request).ptr_eq(&sent(&prompt.request)));
        assert_eq!(
            sent(&prompt.request)["properties"]["slot"].get("enum"),
            None
        );
    }

    /// An edit reaches both the sent request and the derived response type,
    /// the same named edit of an equal schema reuses the schema it produced
    /// without editing again, another name edits anew, and an edit the
    /// destination rejects fails construction-time checks and changes
    /// nothing.
    ///
    /// # Panics
    /// Panics when the edit is lost on either side, a named edit runs again,
    /// or an invalid edit passes or changes the Prompt.
    #[test]
    fn edit_response_schema_reaches_request_and_type() {
        let mut request = common::openai_chat_request();
        request.response_format = Some(OpenAiResponseFormat::JsonSchema {
            json_schema: OpenAiJsonSchema {
                name: "answer".to_owned(),
                description: None,
                schema: json!({"type": "object", "properties": {"slot": {"type": "string"}}})
                    .as_object()
                    .cloned()
                    .map(Into::into),
                strict: Some(false),
            },
        });
        let model = request.model.clone();
        let declared =
            Prompt::new(ProviderRequest::OpenAiChatCompletion(request), &model).expect("builds");
        let mut prompt = declared.clone();
        let schemas = crate::prompt::PreparedSchemas::default();
        prompt
            .edit_response_schema_mut(&schemas, "order", |schema| {
                schema["properties"]["slot"]["enum"] = json!(["order"]);
            })
            .expect("narrowed schema is valid");
        let ResponseType::JsonSchema { schema, .. } = &prompt.response_type else {
            panic!("structured Prompt");
        };
        assert_eq!(schema["properties"]["slot"]["enum"], json!(["order"]));
        assert!(
            serde_json::to_string(&prompt.request)
                .expect("serializes")
                .contains("order")
        );

        let sent = |prompt: &Prompt| {
            ResponseType::schema(&prompt.request)
                .expect("structured request")
                .1
                .clone()
        };

        let mut again = declared.clone();
        again
            .edit_response_schema_mut(&schemas, "order", |_| panic!("edited again"))
            .expect("reuses the earlier edit");
        assert!(sent(&again).ptr_eq(&sent(&prompt)));
        let ResponseType::JsonSchema { schema, .. } = &again.response_type else {
            panic!("structured Prompt");
        };
        assert!(schema.ptr_eq(&sent(&prompt)));

        let mut other = declared.clone();
        other
            .edit_response_schema_mut(&schemas, "refund", |schema| {
                schema["properties"]["slot"]["enum"] = json!(["refund"]);
            })
            .expect("narrowed schema is valid");
        assert_eq!(
            sent(&other)["properties"]["slot"]["enum"],
            json!(["refund"])
        );

        let before = sent(&prompt);
        assert!(
            prompt
                .edit_response_schema_mut(&schemas, "invalid", |schema| *schema =
                    json!({"type": 5}))
                .is_err()
        );
        assert!(
            sent(&prompt).ptr_eq(&before),
            "a refused edit changed the Prompt"
        );
    }
}
