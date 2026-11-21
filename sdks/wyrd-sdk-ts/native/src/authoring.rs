//! Thin napi projection of `wyrd_client::verify`'s Card definitions for the
//! `wyrd-ai` `verify` namespace.
//!
//! [`NativeAuthored`] holds one shared Rust authoring value: one of the
//! eleven named Cards, a sub-value, a [`CardRef`], an [`ArtifactFile`], a
//! [`CodeSource`], or an original [`Prompt`] held inline at an Agent. Its fields are edited by their YAML names through
//! `set`, `add`, and `insert`, which dispatch to the shared setters and add
//! methods; the TypeScript wrappers spell those as typed camelCase methods.
//! Arguments arrive as one [`NativeValue`]: canonical JSON plus the
//! authoring values standing at positions inside it, each copied when the
//! value is composed, so later edits to a child change nothing already
//! passed and a receiver is never borrowed while its argument converts.
//! Construction and editing never validate, read files, or touch the
//! network; validation and declaration run the shared Rust owner.

use napi::Either;
use napi::{Error, Result, Status};
use napi_derive::napi;
use serde_json::Value;
use wyrd_client::verify::{
    Action, Agent, AnthropicOptions, Artifact, ArtifactFile, Audit, Binding, CardDefinition,
    CardRef, Check, CodeSource, Component, Data, DecisionQuestion, Experiment, FieldValue,
    GeminiDecisionsOptions, GeminiOptions, GoogleDecisionsInput, GoogleDecisionsQuestion,
    InputSlot, JevPromptOptions, JevQuestion, Mcp, Model, OpenAiChatOptions,
    OpenAiResponsesOptions, Operator, Prompt, PromptBuilderError, Requirement, ResponseFormat,
    Service, Step, Table, Trigger, VerdictTransform, Verifier, anthropic, gemini, gemini_decisions,
    jev, openai_chat, openai_responses, vertex,
};
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;

use crate::{NativeLifecycleResult, NativeWyrdError};

/// The refusal of a host argument that does not fit its position.
fn invalid(message: impl Into<String>) -> Error {
    Error::new(Status::InvalidArg, message.into())
}

/// The refusal of a field name that `owner` does not have.
fn unknown(owner: &str, field: &str) -> Error {
    invalid(format!("{owner} has no field `{field}`"))
}

/// One step of a position inside a composed value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// An object key.
    Key(String),
    /// A list position.
    Index(usize),
}

/// One shared authoring value of any family.
#[derive(Debug, Clone)]
enum Authored {
    /// A Service Card.
    Service(Service),
    /// An Agent Card.
    Agent(Agent),
    /// A Verifier Card.
    Verifier(Verifier),
    /// An Artifact Card.
    Artifact(Artifact),
    /// A Model Card.
    Model(Model),
    /// A Data Card.
    Data(Data),
    /// An Experiment Card.
    Experiment(Experiment),
    /// An Mcp Card.
    Mcp(Mcp),
    /// An Audit Card.
    Audit(Audit),
    /// A Trigger Card.
    Trigger(Trigger),
    /// An Operator Card.
    Operator(Operator),
    /// A Service component.
    Component(Component),
    /// A Service table.
    Table(Table),
    /// A verification binding.
    Binding(Binding),
    /// A Verifier step.
    Step(Step),
    /// A requirement.
    Requirement(Requirement),
    /// A Verifier input slot.
    InputSlot(InputSlot),
    /// A step action.
    Action(Action),
    /// A requirement check.
    Check(Check),
    /// An exact Card reference.
    CardRef(CardRef),
    /// A fixed Artifact file selection.
    ArtifactFile(ArtifactFile),
    /// A code source.
    CodeSource(CodeSource),
    /// An original Prompt, held inline at an Agent's `prompt`.
    Prompt(Box<Prompt>),
}

/// Generate [`Authored`]'s per-family dispatch: the family name, the field
/// edits, the Card it is, and the value it contributes at a position. A
/// `boxed` family is held in a `Box`, keeping a large value from sizing every
/// other variant.
macro_rules! families {
    (cards { $($card:ident),* } values { $($value:ident),* } boxed { $($boxed:ident),* }) => {
        impl Authored {
            /// The family's public name, for argument errors.
            fn name(&self) -> &'static str {
                match self {
                    $(Self::$card(_) => stringify!($card),)*
                    $(Self::$value(_) => stringify!($value),)*
                    $(Self::$boxed(_) => stringify!($boxed),)*
                }
            }

            /// This value with `field` set from `value`, as its setter sets it.
            ///
            /// # Errors
            /// Returns `InvalidArg` for a field the family does not have or a
            /// value that does not convert; nothing is then set.
            fn set(self, field: &str, value: NativeValue) -> Result<Self> {
                Ok(match self {
                    $(Self::$card(inner) => Self::$card(inner.set(field, value)?),)*
                    $(Self::$value(inner) => Self::$value(inner.set(field, value)?),)*
                    $(Self::$boxed(inner) => Self::$boxed(Box::new((*inner).set(field, value)?)),)*
                })
            }

            /// Append one entry to the list `field`, as its add method does.
            ///
            /// # Errors
            /// As [`Self::set`].
            fn add(&mut self, field: &str, value: NativeValue) -> Result<()> {
                match self {
                    $(Self::$card(inner) => inner.add(field, value),)*
                    $(Self::$value(inner) => inner.add(field, value),)*
                    $(Self::$boxed(inner) => inner.add(field, value),)*
                }
            }

            /// Insert the entry `key` into the map `field`, as its add method
            /// does.
            ///
            /// # Errors
            /// As [`Self::set`].
            fn insert(&mut self, field: &str, key: String, value: NativeValue) -> Result<()> {
                match self {
                    $(Self::$card(inner) => inner.insert(field, key, value),)*
                    $(Self::$value(inner) => inner.insert(field, key, value),)*
                    $(Self::$boxed(inner) => inner.insert(field, key, value),)*
                }
            }

            /// A copy of the Card this value is, if it is one.
            fn definition(&self) -> Option<CardDefinition> {
                match self {
                    $(Self::$card(card) => Some(card.into()),)*
                    $(Self::$value(_) => None,)*
                    $(Self::$boxed(_) => None,)*
                }
            }

            /// The value this contributes at a position: a Card becomes a
            /// sibling reference, every other value its canonical JSON.
            fn into_field(self) -> FieldValue {
                match self {
                    $(Self::$card(inner) => inner.into(),)*
                    $(Self::$value(inner) => inner.into(),)*
                    $(Self::$boxed(inner) => (*inner).into(),)*
                }
            }
        }
    };
}

families!(
    cards { Service, Agent, Verifier, Artifact, Model, Data, Experiment, Mcp, Audit, Trigger, Operator }
    values {
        Component, Table, Binding, Step, Requirement, InputSlot, Action, Check, CardRef,
        ArtifactFile, CodeSource
    }
    boxed { Prompt }
);

/// A host argument: canonical JSON plus the authoring values standing at
/// positions inside it, each a copy taken when the argument was composed.
#[napi]
#[derive(Debug, Clone)]
pub struct NativeValue {
    /// The JSON, with `null` at every authoring value's position.
    value: Value,
    /// Each authoring value and its position inside `value`.
    holes: Vec<(Vec<Segment>, Authored)>,
}

#[napi]
impl NativeValue {
    /// Compose an argument from JSON and the authoring values at `paths`.
    ///
    /// # Arguments
    ///
    /// * `value` - The JSON, as the TypeScript wrapper snapshotted it.
    /// * `paths` - One position per authoring value: a list of object keys
    ///   (strings) and list indices (numbers) from the root.
    /// * `holes` - The authoring values, in `paths` order; each is copied now.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when `paths` and `holes` differ in length or a
    /// path segment is neither a string nor a list index.
    #[napi(factory)]
    pub fn compose(value: Value, paths: Vec<Value>, holes: Vec<&NativeAuthored>) -> Result<Self> {
        if paths.len() != holes.len() {
            return Err(invalid("each authoring value needs exactly one path"));
        }
        let holes = paths
            .into_iter()
            .zip(holes)
            .map(|(path, hole)| {
                let Value::Array(segments) = path else {
                    return Err(invalid("an authoring value's path is a list"));
                };
                let path = segments
                    .into_iter()
                    .map(|segment| match segment {
                        Value::String(key) => Ok(Segment::Key(key)),
                        Value::Number(index) => index
                            .as_u64()
                            .and_then(|index| usize::try_from(index).ok())
                            .map(Segment::Index)
                            .ok_or_else(|| invalid("a list index is a non-negative integer")),
                        _ => Err(invalid("a path segment is a key or a list index")),
                    })
                    .collect::<Result<_>>()?;
                Ok((path, hole.inner.clone()))
            })
            .collect::<Result<_>>()?;
        Ok(Self { value, holes })
    }
}

/// One argument split at its root.
enum Parts {
    /// An authoring value standing for the whole argument.
    Hole(Box<Authored>),
    /// Plain JSON with no authoring value inside.
    Json(Value),
    /// A list with authoring values inside, item by item.
    List(Vec<NativeValue>),
    /// An object with authoring values inside, entry by entry.
    Object(Vec<(String, NativeValue)>),
}

impl NativeValue {
    /// Plain JSON with no authoring value inside.
    fn plain(value: Value) -> Self {
        Self {
            value,
            holes: Vec::new(),
        }
    }

    /// The part of this argument at `segment`, taking its authoring values.
    fn child(&mut self, segment: &Segment, value: Value) -> Self {
        let (inside, outside) = std::mem::take(&mut self.holes)
            .into_iter()
            .partition::<Vec<_>, _>(|(path, _)| path.first() == Some(segment));
        self.holes = outside;
        Self {
            value,
            holes: inside
                .into_iter()
                .map(|(mut path, hole)| {
                    path.remove(0);
                    (path, hole)
                })
                .collect(),
        }
    }

    /// Split this argument at its root.
    ///
    /// # Errors
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the JSON.
    fn split(mut self) -> Result<Parts> {
        if let Some(index) = self.holes.iter().position(|(path, _)| path.is_empty()) {
            return Ok(Parts::Hole(Box::new(self.holes.swap_remove(index).1)));
        }
        if self.holes.is_empty() {
            return Ok(Parts::Json(self.value));
        }
        let parts = match std::mem::take(&mut self.value) {
            Value::Array(items) => Parts::List(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| self.child(&Segment::Index(index), item))
                    .collect(),
            ),
            Value::Object(map) => Parts::Object(
                map.into_iter()
                    .map(|(key, value)| {
                        let child = self.child(&Segment::Key(key.clone()), value);
                        (key, child)
                    })
                    .collect(),
            ),
            _ => return Err(invalid("an authoring value's path names no position")),
        };
        if self.holes.is_empty() {
            Ok(parts)
        } else {
            Err(invalid("an authoring value's path names no position"))
        }
    }

    /// The argument at any authoring position: an authoring value as its own
    /// contribution, and JSON with each nested value at its position.
    ///
    /// # Errors
    /// As [`Self::split`].
    fn field(self) -> Result<FieldValue> {
        Ok(match self.split()? {
            Parts::Hole(hole) => hole.into_field(),
            Parts::Json(value) => FieldValue::from(value),
            Parts::List(items) => items
                .into_iter()
                .map(Self::field)
                .collect::<Result<FieldValue>>()?,
            Parts::Object(entries) => entries
                .into_iter()
                .map(|(key, value)| Ok((key, value.field()?)))
                .collect::<Result<FieldValue>>()?,
        })
    }

    /// The argument as plain JSON.
    ///
    /// # Errors
    /// Returns `InvalidArg` naming `field` when an authoring value stands
    /// inside it.
    fn json(self, field: &str) -> Result<Value> {
        match self.holes.first() {
            None => Ok(self.value),
            Some((_, hole)) => Err(invalid(format!(
                "{field} takes JSON, not a {}",
                hole.name()
            ))),
        }
    }

    /// The argument's items when it is a list.
    ///
    /// # Errors
    /// Returns `InvalidArg` naming `field` for any other value.
    fn items(self, field: &str) -> Result<Vec<Self>> {
        match self.split()? {
            Parts::Json(Value::Array(items)) => Ok(items.into_iter().map(Self::plain).collect()),
            Parts::List(items) => Ok(items),
            _ => Err(invalid(format!("{field} takes a list"))),
        }
    }

    /// The argument's entries when it is a map.
    ///
    /// # Errors
    /// Returns `InvalidArg` naming `field` for any other value.
    fn entries(self, field: &str) -> Result<Vec<(String, Self)>> {
        match self.split()? {
            Parts::Json(Value::Object(map)) => Ok(map
                .into_iter()
                .map(|(key, value)| (key, Self::plain(value)))
                .collect()),
            Parts::Object(entries) => Ok(entries),
            _ => Err(invalid(format!("{field} takes a map"))),
        }
    }

    /// A sub-value of type `T`: the matching authoring value, or its
    /// canonical object with each nested value at its position, kept as
    /// authored until validation.
    ///
    /// # Errors
    /// Returns `InvalidArg` naming `field` for an authoring value of another
    /// family or a list holding authoring values.
    fn canonical<T>(self, field: &str, pick: fn(Authored) -> Option<T>) -> Result<T>
    where
        T: From<Value> + FromIterator<(String, FieldValue)>,
    {
        match self.split()? {
            Parts::Hole(hole) => {
                let name = hole.name();
                pick(*hole).ok_or_else(|| invalid(format!("{field} does not take a {name}")))
            }
            Parts::Json(value) => Ok(T::from(value)),
            Parts::Object(entries) => entries
                .into_iter()
                .map(|(key, value)| Ok((key, value.field()?)))
                .collect(),
            Parts::List(_) => Err(invalid(format!("{field} takes an object"))),
        }
    }
}

/// Converts one argument for the field `field` into a native value.
type Convert<T> = fn(&str, NativeValue) -> Result<T>;

/// `value` as plain JSON.
///
/// # Errors
/// As [`NativeValue::json`].
fn json(field: &str, value: NativeValue) -> Result<Value> {
    value.json(field)
}

/// `value` as a string.
///
/// # Errors
/// Returns `InvalidArg` naming `field` for any other value.
fn string(field: &str, value: NativeValue) -> Result<String> {
    match value.json(field)? {
        Value::String(text) => Ok(text),
        _ => Err(invalid(format!("{field} takes a string"))),
    }
}

/// `value` at any authoring position.
///
/// # Errors
/// As [`NativeValue::split`].
fn field(_field: &str, value: NativeValue) -> Result<FieldValue> {
    value.field()
}

/// An input slot: an `InputSlot`, or a source slot's reference string, a
/// canonical slot object, or a bare JSON Schema, as the shared `InputSlot`
/// conversion reads them.
///
/// # Errors
/// Returns `InvalidArg` naming `field` for another authoring value.
fn slot(field: &str, value: NativeValue) -> Result<InputSlot> {
    match value.split()? {
        Parts::Json(value) => Ok(InputSlot::from(value)),
        Parts::Hole(hole) => match *hole {
            Authored::InputSlot(slot) => Ok(slot),
            other => Err(invalid(format!("{field} does not take a {}", other.name()))),
        },
        Parts::List(_) | Parts::Object(_) => Err(invalid(format!("{field} takes JSON"))),
    }
}

/// A verification binding: a `Binding`, its canonical object, or a
/// Verifier, `CardRef` or reference string bound with no trigger or
/// Operators.
///
/// # Errors
/// As [`NativeValue::split`].
fn binding(field: &str, value: NativeValue) -> Result<Binding> {
    if value.value.is_object() {
        return value.canonical(field, |hole| match hole {
            Authored::Binding(binding) => Some(binding),
            other => Some(Binding::new(other.into_field())),
        });
    }
    match value.split()? {
        Parts::Hole(hole) => match *hole {
            Authored::Binding(binding) => Ok(binding),
            other => Ok(Binding::new(other.into_field())),
        },
        Parts::Json(value) => Ok(Binding::new(value)),
        Parts::List(_) | Parts::Object(_) => Err(invalid(format!("{field} takes a binding"))),
    }
}

/// Generate the converter for a sub-value: its family, or its canonical
/// object kept as authored.
macro_rules! canonical {
    ($($name:ident => $native:ident),* $(,)?) => {
        $(
            #[doc = concat!("A `", stringify!($native), "`, or its canonical object kept as authored.")]
            ///
            /// # Errors
            /// As [`NativeValue::canonical`].
            fn $name(field: &str, value: NativeValue) -> Result<$native> {
                value.canonical(field, |hole| match hole {
                    Authored::$native(inner) => Some(inner),
                    _ => None,
                })
            }
        )*
    };
}

canonical!(
    component => Component,
    table => Table,
    step => Step,
    requirement => Requirement,
    action => Action,
    check => Check,
);

/// The items of a list argument, each converted by `convert`.
///
/// # Errors
/// As [`NativeValue::items`] and `convert`.
fn items<T>(field: &str, value: NativeValue, convert: Convert<T>) -> Result<Vec<T>> {
    value
        .items(field)?
        .into_iter()
        .map(|item| convert(field, item))
        .collect()
}

/// The entries of a map argument, each value converted by `convert`.
///
/// # Errors
/// As [`NativeValue::entries`] and `convert`.
fn entries<T>(field: &str, value: NativeValue, convert: Convert<T>) -> Result<Vec<(String, T)>> {
    value
        .entries(field)?
        .into_iter()
        .map(|(key, value)| Ok((key, convert(field, value)?)))
        .collect()
}

/// Field edits by YAML name, dispatched to one family's shared setters and
/// add methods.
trait Fields: Sized {
    /// The family's public name, for argument errors.
    const NAME: &'static str;

    /// This value with `field` set from `value`.
    ///
    /// # Errors
    /// Returns `InvalidArg` for a field the family does not have or a value
    /// that does not convert.
    fn set(self, field: &str, value: NativeValue) -> Result<Self>;

    /// Append `value` to the list `field`.
    ///
    /// # Errors
    /// As [`Fields::set`].
    fn add(&mut self, field: &str, value: NativeValue) -> Result<()>;

    /// Insert the entry `key` into the map `field`.
    ///
    /// # Errors
    /// As [`Fields::set`].
    fn insert(&mut self, field: &str, key: String, value: NativeValue) -> Result<()>;
}

/// Generate [`Fields`] for one family from its one-value, list, and map
/// fields and their converters.
macro_rules! fields {
    ($(
        $ty:ident {
            one { $($one:ident: $one_convert:ident),* $(,)? }
            list { $($list:ident, $list_add:ident: $list_convert:ident),* $(,)? }
            map { $($map:ident, $map_add:ident: $map_convert:ident),* $(,)? }
        }
    )*) => {
        $(
            impl Fields for $ty {
                const NAME: &'static str = stringify!($ty);

                fn set(self, field: &str, value: NativeValue) -> Result<Self> {
                    match field {
                        $(stringify!($one) => Ok(self.$one($one_convert(field, value)?)),)*
                        $(stringify!($list) => Ok(self.$list(items(field, value, $list_convert)?)),)*
                        $(stringify!($map) => Ok(self.$map(entries(field, value, $map_convert)?)),)*
                        _ => {
                            drop(value);
                            Err(unknown(Self::NAME, field))
                        }
                    }
                }

                fn add(&mut self, field: &str, value: NativeValue) -> Result<()> {
                    match field {
                        $(stringify!($list) => {
                            self.$list_add($list_convert(field, value)?);
                            Ok(())
                        })*
                        _ => {
                            drop(value);
                            Err(unknown(Self::NAME, field))
                        }
                    }
                }

                fn insert(&mut self, field: &str, key: String, value: NativeValue) -> Result<()> {
                    match field {
                        $(stringify!($map) => {
                            self.$map_add(key, $map_convert(field, value)?);
                            Ok(())
                        })*
                        _ => {
                            drop((key, value));
                            Err(unknown(Self::NAME, field))
                        }
                    }
                }
            }
        )*
    };
}

fields! {
    Service {
        one {
            description: json, service_type: json, entry_point: json, runtime: json,
            content_hash: json, lock_hash: json,
        }
        list {
            components, add_component: component, verified_by, add_verified_by: binding,
            tables, add_table: table, credential_refs, add_credential_ref: json,
        }
        map {
            deployment, add_deployment: json, service_config, add_service_config: json,
            metadata, add_metadata: json, labels, add_label: string,
            annotations, add_annotation: string,
        }
    }
    Agent {
        one { prompt: field, execution_route: json, run_config: json }
        list {
            tool_names, add_tool_name: string, tool_sources, add_tool_source: json,
            verified_by, add_verified_by: binding
        }
        map { labels, add_label: string, annotations, add_annotation: string }
    }
    Verifier {
        one { description: json, decide: json, context_capture: json, order_by: json }
        list { steps, add_step: step, requirements, add_requirement: requirement }
        map { inputs, add_input: slot, labels, add_label: string, annotations, add_annotation: string }
    }
    Artifact {
        one {
            artifact_kind: json, content_type: json, size_bytes: json, integrity: json,
            schema_ref: field, framework_adapter: json, external_uri: json,
        }
        list { artifact_uris, add_artifact_uri: json }
        map {
            metadata, add_metadata: json, labels, add_label: string,
            annotations, add_annotation: string,
        }
    }
    Model {
        one { interface: json, task_type: json, signature: json, sample_input: json }
        list { card_refs, add_card_ref: field }
        map { labels, add_label: string, annotations, add_annotation: string }
    }
    Data {
        one { interface: json, schema: json, sql: json, stats: json }
        list { card_refs, add_card_ref: field, target_columns, add_target_column: json }
        map { splits, add_split: field, labels, add_label: string, annotations, add_annotation: string }
    }
    Experiment {
        one { experiment_type: json, description: json, best_run_ref: json }
        list {
            target_refs, add_target_ref: field, run_refs, add_run_ref: json,
            summary_metrics, add_summary_metric: json, card_refs, add_card_ref: field,
        }
        map {
            default_parameters, add_default_parameter: json, details, add_detail: json,
            labels, add_label: string, annotations, add_annotation: string,
        }
    }
    Mcp {
        one { description: json, transport: json, url: json }
        list { scopes, add_scope: json }
        map { details, add_detail: json, labels, add_label: string, annotations, add_annotation: string }
    }
    Audit {
        one { description: json }
        list {
            subject_refs, add_subject_ref: field, policy_refs, add_policy_ref: field,
            evidence_refs, add_evidence_ref: field,
        }
        map { details, add_detail: json, labels, add_label: string, annotations, add_annotation: string }
    }
    Trigger {
        one { description: json, kind: json, cron: json, tz: json, after: json }
        list {}
        map { labels, add_label: string, annotations, add_annotation: string }
    }
    Operator {
        one { description: json, action: json, budget: json }
        list {}
        map { labels, add_label: string, annotations, add_annotation: string }
    }
    Component {
        one { source: json }
        list { verified_by, add_verified_by: binding, credential_refs, add_credential_ref: json }
        map { config, add_config: json }
    }
    Table { one {} list {} map {} }
    Binding {
        one { runs_on: field }
        list { on_failure, add_on_failure: field, on_verdict_change, add_on_verdict_change: field }
        map {}
    }
    Step {
        one { when: json, timeout_seconds: json, retries: json }
        list { depends_on, add_depends_on: json, requirements, add_requirement: requirement }
        map {}
    }
    Requirement { one {} list {} map {} }
    InputSlot { one { max_bytes: json } list {} map {} }
    Action {
        one { runtime: json }
        list {}
        map { inputs, bind_input: json, workspace, add_workspace: field }
    }
    Check {
        one { runtime: json, response_format: json, citations_required: json }
        list {}
        map { inputs, bind_input: json, workspace, add_workspace: field }
    }
    CardRef { one {} list {} map {} }
    ArtifactFile { one {} list {} map {} }
    CodeSource { one {} list {} map {} }
    Prompt { one {} list {} map {} }
}

/// The Card kind named `kind`.
///
/// # Errors
/// Returns `InvalidArg` for a name that is no Card kind.
fn kind_arg(kind: &str) -> Result<CardKind> {
    CardKind::from_wire_name(kind).ok_or_else(|| invalid(format!("unknown Card kind {kind:?}")))
}

/// The options every `Prompt` factory takes, by their builder names, as
/// the TypeScript facade's JSON snapshot of them.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct PromptOptions {
    /// System text: the system message, or OpenAI Responses `instructions`.
    system: Option<String>,
    /// User message strings, each one native user message.
    messages: Vec<String>,
    /// The response format emitted into the native request.
    response_format: Option<PromptFormat>,
    /// The structured-output format; wins over `response_format`.
    output: Option<PromptFormat>,
    /// OpenAI Chat prompt cache key.
    prompt_cache_key: Option<String>,
    /// The provider's native generation settings, by their wire names.
    settings: Option<Value>,
}

/// One response format, by its `type`: plain text, a JSON object, a named
/// JSON Schema, the canonical Verdict with an optional custom `data`
/// schema, or the standard code review report.
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum PromptFormat {
    /// Plain text.
    Text,
    /// Any JSON object.
    JsonObject,
    /// A JSON Schema format named `name`.
    JsonSchema {
        /// The format's name.
        name: String,
        /// The format's schema, checked by the builder.
        schema: Value,
    },
    /// The canonical Verdict.
    Verdict {
        /// A custom `data` schema the builder expands.
        #[serde(default)]
        data: Option<serde_json::Map<String, Value>>,
    },
    /// The standard code review report, whose schema is fixed.
    CodeReview,
}

impl PromptFormat {
    /// The shared format this names.
    ///
    /// # Errors
    ///
    /// Returns the builder's refusal of a JSON Schema format whose schema
    /// is not a JSON object.
    fn native(self) -> std::result::Result<ResponseFormat, PromptBuilderError> {
        match self {
            Self::Text => Ok(ResponseFormat::text()),
            Self::JsonObject => Ok(ResponseFormat::json_object()),
            Self::JsonSchema { name, schema } => ResponseFormat::json_schema(name, schema),
            Self::Verdict { data } => Ok(ResponseFormat::verdict(data)),
            Self::CodeReview => Ok(ResponseFormat::code_review()),
        }
    }
}

/// `value` decoded as caller-authored Prompt input `T`, refused as the
/// public `WYRD_PROMPT_400_INVALID` naming `field`.
///
/// # Errors
///
/// Returns [`PromptBuilderError::Validation`] when `value` is not a `T`.
fn authored<T: serde::de::DeserializeOwned>(
    field: &str,
    value: Value,
) -> std::result::Result<T, PromptBuilderError> {
    serde_json::from_value(value)
        .map_err(|error| PromptBuilderError::Validation(format!("{field}: {error}")))
}

/// `provider`'s native Prompt for `model` from the shared builder.
///
/// # Errors
///
/// Returns [`PromptBuilderError::InvalidProvider`] for a provider with no
/// builder, [`PromptBuilderError::Validation`] for malformed options or a
/// cache key outside OpenAI Chat, and the builder's own refusal.
fn build_prompt(
    provider: &str,
    model: String,
    options: Value,
) -> std::result::Result<Prompt, PromptBuilderError> {
    let options: PromptOptions = authored("options", options)?;
    let response_format = options
        .response_format
        .map(PromptFormat::native)
        .transpose()?;
    let output = options.output.map(PromptFormat::native).transpose()?;
    let settings = options
        .settings
        .unwrap_or_else(|| Value::Object(serde_json::Map::default()));
    if options.prompt_cache_key.is_some() && provider != "openai_chat" {
        return Err(PromptBuilderError::Validation(format!(
            "promptCacheKey is an OpenAI Chat option, not a {provider} one"
        )));
    }
    let (system, messages) = (options.system, options.messages);
    match provider {
        "openai_chat" => openai_chat(
            model,
            OpenAiChatOptions {
                system,
                messages,
                response_format,
                output,
                prompt_cache_key: options.prompt_cache_key,
                settings: authored("settings", settings)?,
            },
        ),
        "openai_responses" => openai_responses(
            model,
            OpenAiResponsesOptions {
                instructions: system,
                messages,
                response_format,
                output,
                settings: authored("settings", settings)?,
            },
        ),
        "anthropic" => anthropic(
            model,
            AnthropicOptions {
                system,
                messages,
                response_format,
                output,
                settings: authored("settings", settings)?,
            },
        ),
        "gemini" | "vertex" => {
            let options = GeminiOptions {
                system,
                messages,
                response_format,
                output,
                settings: authored("settings", settings)?,
            };
            if provider == "gemini" {
                gemini(model, options)
            } else {
                vertex(model, options)
            }
        }
        other => Err(PromptBuilderError::InvalidProvider(other.to_owned())),
    }
}

/// Each of `questions` as the provider's native question `Q`: one named in
/// `typed` lowers from its typed form through `Q`'s shared conversion, and
/// every other one decodes as `Q` itself, never as another provider's.
///
/// # Errors
///
/// Returns [`PromptBuilderError::Validation`] naming `questions.<key>` for a
/// question that is not its declared form.
fn native_questions<Q>(
    questions: Value,
    typed: &[String],
) -> std::result::Result<std::collections::BTreeMap<String, Q>, PromptBuilderError>
where
    Q: serde::de::DeserializeOwned + From<DecisionQuestion>,
{
    let questions: std::collections::BTreeMap<String, Value> = authored("questions", questions)?;
    questions
        .into_iter()
        .map(|(name, question)| {
            let field = format!("questions.{name}");
            let native = if typed.contains(&name) {
                authored::<DecisionQuestion>(&field, question)?.into()
            } else {
                authored::<Q>(&field, question)?
            };
            Ok((name, native))
        })
        .collect()
}

/// The native Jev Prompt for `model` from the shared builder; see
/// [`native_questions`].
///
/// # Errors
///
/// Returns [`native_questions`]'s refusal and the builder's own.
fn build_jev(
    model: String,
    state: String,
    questions: Value,
    typed: &[String],
) -> std::result::Result<Prompt, PromptBuilderError> {
    let questions = native_questions::<JevQuestion>(questions, typed)?;
    jev(model, JevPromptOptions { state, questions })
}

/// The native Gemini Decisions Prompt for `model` from the shared builder,
/// asking [`native_questions`] about the native `input`.
///
/// # Errors
///
/// Returns [`PromptBuilderError::Validation`] naming `input` for a value in
/// no native input form, [`native_questions`]'s refusal, and the builder's
/// own.
fn build_gemini_decisions(
    model: String,
    input: Value,
    questions: Value,
    typed: &[String],
) -> std::result::Result<Prompt, PromptBuilderError> {
    let input = authored::<GoogleDecisionsInput>("input", input)?;
    let questions = native_questions::<GoogleDecisionsQuestion>(questions, typed)?;
    gemini_decisions(model, GeminiDecisionsOptions { input, questions })
}

/// The variable bindings `vars` names, in order, as the shared Prompt
/// binds them.
///
/// # Errors
///
/// Returns [`PromptBuilderError::Validation`] when `vars` is not an object
/// of strings.
fn prompt_vars(vars: Value) -> std::result::Result<Vec<(String, String)>, PromptBuilderError> {
    let vars: std::collections::BTreeMap<String, String> = authored("vars", vars)?;
    Ok(vars.into_iter().collect())
}

/// The Node-facing result of a Prompt operation: the new Prompt, or the
/// builder's stable refusal as the error value.
fn prompt_result(
    built: std::result::Result<Prompt, PromptBuilderError>,
) -> Either<NativeAuthored, NativeWyrdError> {
    match built {
        Ok(prompt) => Either::A(NativeAuthored::of(Authored::Prompt(Box::new(prompt)))),
        Err(error) => Either::B(NativeWyrdError::from_wyrd(&WyrdError::from(error))),
    }
}

/// An exact Card reference's identity, as authored.
#[napi(object, object_from_js = false)]
pub struct NativeCardIdentity {
    /// The referenced kind's wire name.
    pub kind: String,
    /// The referenced name.
    pub name: String,
    /// The referenced exact version.
    pub version: String,
}

/// One shared Rust authoring value, edited in place by its YAML field names.
#[napi]
pub struct NativeAuthored {
    /// The shared native value.
    inner: Authored,
}

impl NativeAuthored {
    /// The authored Card this value is, copied as it is now, for
    /// declaration.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Card.
    pub(crate) fn declarable(&self) -> Result<CardDefinition> {
        self.inner
            .definition()
            .ok_or_else(|| invalid(format!("a {} is not a Card", self.inner.name())))
    }

    /// The Node-facing handle owning `inner`; each JS wrapper holds exactly
    /// one, and arguments copy out of it rather than borrow it.
    fn of(inner: Authored) -> Self {
        Self { inner }
    }

    /// The Prompt this value holds.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt.
    fn held_prompt(&self) -> Result<&Prompt> {
        match &self.inner {
            Authored::Prompt(prompt) => Ok(prompt),
            other => Err(invalid(format!("a {} is not a Prompt", other.name()))),
        }
    }
}

#[napi]
impl NativeAuthored {
    /// An empty `kind` Card named `name`, at `version` when given, else at
    /// the version registration assigns; nothing is validated until its
    /// graph is.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for a kind that is not an authorable Card kind.
    #[napi(factory)]
    pub fn card(kind: String, name: String, version: Option<String>) -> Result<Self> {
        let version = version.as_deref();
        Ok(Self::of(match kind_arg(&kind)? {
            CardKind::Service => Authored::Service(Service::new(name, version)),
            CardKind::Agent => Authored::Agent(Agent::new(name, version)),
            CardKind::Verifier => Authored::Verifier(Verifier::new(name, version)),
            CardKind::Artifact => Authored::Artifact(Artifact::new(name, version)),
            CardKind::Model => Authored::Model(Model::new(name, version)),
            CardKind::Data => Authored::Data(Data::new(name, version)),
            CardKind::Experiment => Authored::Experiment(Experiment::new(name, version)),
            CardKind::Mcp => Authored::Mcp(Mcp::new(name, version)),
            CardKind::Audit => Authored::Audit(Audit::new(name, version)),
            CardKind::Trigger => Authored::Trigger(Trigger::new(name, version)),
            CardKind::Operator => Authored::Operator(Operator::new(name, version)),
            other => {
                return Err(invalid(format!(
                    "{} is not an authorable Card kind",
                    other.wire_name()
                )));
            }
        }))
    }

    /// The `file` Artifact named `name`, at `version` when given, published
    /// from the file or directory at `path` before its graph; nothing is
    /// read now.
    #[napi(factory)]
    pub fn artifact_from_path(name: String, version: Option<String>, path: String) -> Self {
        Self::of(Authored::Artifact(Artifact::from_path(
            name,
            version.as_deref(),
            path,
        )))
    }

    /// The original native Prompt for `model` in `provider`'s request
    /// format (`openai_chat`, `openai_responses`, `anthropic`, `gemini`, or
    /// `vertex`), built by the shared Prompt builder from `options`, or the
    /// builder's stable refusal as the error value, such as
    /// `WYRD_PROMPT_400_EMPTY_MODEL` or `WYRD_PROMPT_400_INVALID` for
    /// malformed options or settings.
    #[napi]
    pub fn prompt(
        provider: String,
        model: String,
        options: Value,
    ) -> Either<NativeAuthored, NativeWyrdError> {
        prompt_result(build_prompt(&provider, model, options))
    }

    /// The original native TypeSafe Jev `system_one` Prompt for `model`
    /// asking `questions` about `state`, built by the shared Prompt builder:
    /// each question named in `typed` is a typed decision question lowered
    /// to its native Jev form, every other one a native Jev question kept as
    /// authored. Returns the builder's stable refusal as the error value,
    /// such as `WYRD_PROMPT_400_EMPTY_MODEL` or `WYRD_PROMPT_400_INVALID`
    /// for a malformed question or a broken Jev bound.
    #[napi]
    pub fn prompt_jev(
        model: String,
        state: String,
        questions: Value,
        typed: Vec<String>,
    ) -> Either<NativeAuthored, NativeWyrdError> {
        prompt_result(build_jev(model, state, questions, &typed))
    }

    /// The original native Google Gemini Decisions Prompt for `model` asking
    /// `questions` about the native `input`, built by the shared Prompt
    /// builder: each question named in `typed` is a typed decision question
    /// lowered to its native Decisions form, every other one a native
    /// Decisions question kept as authored. Returns the builder's stable
    /// refusal as the error value, such as `WYRD_PROMPT_400_EMPTY_MODEL` or
    /// `WYRD_PROMPT_400_INVALID` for a malformed input or question or a
    /// broken Decisions bound.
    #[napi]
    pub fn prompt_gemini_decisions(
        model: String,
        input: Value,
        questions: Value,
        typed: Vec<String>,
    ) -> Either<NativeAuthored, NativeWyrdError> {
        prompt_result(build_gemini_decisions(model, input, questions, &typed))
    }

    /// The component `alias` for `reference`: a Card, an exact `CardRef`,
    /// or a reference path.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn component(alias: String, reference: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Component(Component::new(
            alias,
            reference.clone().field()?,
        ))))
    }

    /// The Service table `name` in `bifrost.datasets` with the JSON Schema
    /// object `schema`, whose `properties` order is the column order.
    #[napi(factory)]
    pub fn table(name: String, schema: Value) -> Self {
        Self::of(Authored::Table(Table::new(name, schema)))
    }

    /// Bind `verifier`: a Verifier, an exact `CardRef`, or a reference path.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn binding(verifier: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Binding(Binding::new(
            verifier.clone().field()?,
        ))))
    }

    /// The step `id` running `action`: an `Action` or its canonical object.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for an authoring value that is not an Action.
    #[napi(factory)]
    pub fn step(id: String, action: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Step(Step::new(
            id,
            self::action("action", action.clone())?,
        ))))
    }

    /// The requirement `id` claiming `statement`, judged by `check`: a
    /// `Check` or its canonical object.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for an authoring value that is not a Check.
    #[napi(factory)]
    pub fn requirement(id: String, statement: String, check: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Requirement(Requirement::new(
            id,
            statement,
            self::check("check", check.clone())?,
        ))))
    }

    /// A JSON value constrained by the JSON Schema `schema`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for a schema holding an authoring value.
    #[napi(factory)]
    pub fn slot_json(schema: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::InputSlot(InputSlot::json(
            schema.clone().json("schema")?,
        ))))
    }

    /// A pinned file in one of `formats`, such as `"pdf"`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when `formats` is not a list of JSON values.
    #[napi(factory)]
    pub fn slot_media(formats: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::InputSlot(InputSlot::media(items(
            "formats",
            formats.clone(),
            json,
        )?))))
    }

    /// A trace resolved through tenant-scoped trace reads.
    #[napi(factory)]
    pub fn slot_trace() -> Self {
        Self::of(Authored::InputSlot(InputSlot::trace()))
    }

    /// Recorded measurements of `features` for a scheduled window.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when `features` is not a list of JSON values.
    #[napi(factory)]
    pub fn slot_samples(features: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::InputSlot(InputSlot::samples(items(
            "features",
            features.clone(),
            json,
        )?))))
    }

    /// A group Verifier's input authored as the source reference `text`.
    #[napi(factory)]
    pub fn slot_source(text: String) -> Self {
        Self::of(Authored::InputSlot(InputSlot::source(text)))
    }

    /// Extract text and structure from the media slot `from`.
    #[napi(factory)]
    pub fn action_extract(from: String) -> Self {
        Self::of(Authored::Action(Action::extract(from)))
    }

    /// Invoke `agent`: an Agent, an exact `CardRef`, a reference path, or
    /// inline Agent JSON.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn action_agent(agent: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Action(Action::agent(
            agent.clone().field()?,
        ))))
    }

    /// Run `entrypoint` of `source` as sandboxed code returning JSON data.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn action_code(source: &NativeValue, entrypoint: String) -> Result<Self> {
        Ok(Self::of(Authored::Action(Action::code(
            source.clone().field()?,
            entrypoint,
        ))))
    }

    /// Compare the one value at `path` with `expected` by `operator`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for an operator or expected value holding an
    /// authoring value.
    #[napi(factory)]
    pub fn check_assert(
        path: String,
        operator: &NativeValue,
        expected: &NativeValue,
    ) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::assert(
            path,
            operator.clone().json("operator")?,
            expected.clone().json("expected")?,
        ))))
    }

    /// Compare every value `each` selects through `[*]` with `expected` by
    /// `operator`.
    ///
    /// # Errors
    ///
    /// As [`Self::check_assert`].
    #[napi(factory)]
    pub fn check_each(
        each: String,
        operator: &NativeValue,
        expected: &NativeValue,
    ) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::each(
            each,
            operator.clone().json("operator")?,
            expected.clone().json("expected")?,
        ))))
    }

    /// Compare the spans `span_selector` selects in the trace slot `on` with
    /// `expected` by `operator`.
    ///
    /// # Errors
    ///
    /// As [`Self::check_assert`].
    #[napi(factory)]
    pub fn check_trace(
        on: String,
        span_selector: String,
        operator: &NativeValue,
        expected: &NativeValue,
    ) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::trace(
            on,
            span_selector,
            operator.clone().json("operator")?,
            expected.clone().json("expected")?,
        ))))
    }

    /// Judge with `agent`, which returns the Verdict schema.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn check_agent(agent: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::agent(
            agent.clone().field()?,
        ))))
    }

    /// Judge with `entrypoint` of `source`, which returns the Verdict schema.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn check_code(source: &NativeValue, entrypoint: String) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::code(
            source.clone().field()?,
            entrypoint,
        ))))
    }

    /// Judge statistical drift over the samples slot `on` with the drift
    /// fields `spec`: method, signal, condition, and profile, with a Card or
    /// exact `CardRef` at `signal.baseline_ref`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when an authoring value's path names no
    /// position inside the argument.
    #[napi(factory)]
    pub fn check_drift(on: String, spec: &NativeValue) -> Result<Self> {
        Ok(Self::of(Authored::Check(Check::drift(
            on,
            spec.clone().field()?,
        ))))
    }

    /// The exact reference to the `kind` Card `name` at `version`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for an unknown kind.
    #[napi(factory)]
    pub fn reference(kind: String, name: String, version: String) -> Result<Self> {
        Ok(Self::of(Authored::CardRef(CardRef::new(
            kind_arg(&kind)?,
            name,
            version,
        ))))
    }

    /// Run `text`, embedded in the Card as `{inline: text}`.
    #[napi(factory)]
    pub fn code_inline(text: String) -> Self {
        Self::of(Authored::CodeSource(CodeSource::inline(text)))
    }

    /// Run the UTF-8 file at `path`, read when the graph is validated or
    /// declared; nothing is read now.
    #[napi(factory)]
    pub fn code_file(path: String) -> Self {
        Self::of(Authored::CodeSource(CodeSource::file(path)))
    }

    /// Set the field `field` from `value`, replacing its earlier value and
    /// whatever it referenced.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` for a field this value does not have or a value
    /// that does not convert; nothing is then set.
    #[napi]
    pub fn set(&mut self, field: String, value: &NativeValue) -> Result<()> {
        self.inner = self.inner.clone().set(&field, value.clone())?;
        Ok(())
    }

    /// Set this Check's `verdict_transform` from `value`: a policy, typed
    /// now so a malformed one is refused where it is written and the stored
    /// form is the canonical one, or `null`, the omitted policy.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a Check or `value` is
    /// not JSON. The shared validator's refusal is the result's catalog
    /// error, and nothing is then set.
    #[napi]
    pub fn set_verdict_transform(&mut self, value: &NativeValue) -> Result<NativeLifecycleResult> {
        let field = "verdict_transform";
        let Authored::Check(check) = &self.inner else {
            return Err(unknown(self.inner.name(), field));
        };
        let check = match value.clone().json(field)? {
            Value::Null => check.clone().verdict_transform(Value::Null),
            policy => match VerdictTransform::authored(field, policy) {
                Ok(policy) => check.clone().verdict_transform(policy),
                Err(error) => return NativeLifecycleResult::outcome(Err::<(), _>(error)),
            },
        };
        self.inner = Authored::Check(check);
        NativeLifecycleResult::outcome(Ok::<_, WyrdError>(()))
    }

    /// Append `value` to the list `field`; a repeated ID is refused at
    /// validation.
    ///
    /// # Errors
    ///
    /// As [`Self::set`]; nothing is then appended.
    #[napi]
    pub fn add(&mut self, field: String, value: &NativeValue) -> Result<()> {
        self.inner.add(&field, value.clone())
    }

    /// Insert the entry `key` into the map `field`; a repeated key is
    /// refused at validation.
    ///
    /// # Errors
    ///
    /// As [`Self::set`]; nothing is then inserted.
    #[napi]
    pub fn insert(&mut self, field: String, key: String, value: &NativeValue) -> Result<()> {
        self.inner.insert(&field, key, value.clone())
    }

    /// Set whether supported documents are extracted beside their originals
    /// when this local Artifact is published.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not an Artifact.
    #[napi]
    pub fn extract(&mut self, extract: bool) -> Result<()> {
        match &mut self.inner {
            Authored::Artifact(artifact) => {
                *artifact = artifact.clone().extract(extract);
                Ok(())
            }
            other => Err(invalid(format!("a {} has no extract", other.name()))),
        }
    }

    /// Select the fixed file or directory prefix `path` of this exact
    /// Artifact version; a local Artifact is published first.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is neither an Artifact nor a
    /// `CardRef`.
    #[napi]
    pub fn file(&self, path: String) -> Result<Self> {
        match &self.inner {
            Authored::Artifact(artifact) => {
                Ok(Self::of(Authored::ArtifactFile(artifact.file(path))))
            }
            Authored::CardRef(card_ref) => {
                Ok(Self::of(Authored::ArtifactFile(card_ref.file(path))))
            }
            other => Err(invalid(format!("a {} has no file", other.name()))),
        }
    }

    /// The exact reference this Card registers as, or `None` while it has
    /// no version and registration assigns one.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a Card.
    #[napi]
    pub fn card_ref(&self) -> Result<Option<NativeAuthored>> {
        Ok(self
            .declarable()?
            .card_ref()
            .map(|card_ref| Self::of(Authored::CardRef(card_ref))))
    }

    /// This exact reference's kind, name, and version, as authored.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a `CardRef`.
    #[napi]
    pub fn identity(&self) -> Result<NativeCardIdentity> {
        match &self.inner {
            Authored::CardRef(card_ref) => Ok(NativeCardIdentity {
                kind: card_ref.kind().wire_name().to_owned(),
                name: card_ref.name().to_owned(),
                version: card_ref.version().to_owned(),
            }),
            other => Err(invalid(format!("a {} has no identity", other.name()))),
        }
    }

    /// The spec as authored so far, before validation; a local code file's
    /// position is `null` until validation.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a Card.
    #[napi]
    pub fn spec(&self) -> Result<Value> {
        Ok(self.declarable()?.spec())
    }

    /// Validate the complete graph this Card roots exactly as its
    /// declaration would, reading each local code file, without registering
    /// or uploading anything.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a Card; the shared
    /// validation's refusal is returned in the result.
    #[napi]
    pub fn validate(&self) -> Result<NativeLifecycleResult> {
        NativeLifecycleResult::outcome(self.declarable()?.declaration().map(drop))
    }

    /// The step stages the server would execute, after validating this
    /// Verifier as its YAML file would be, as `{stages, task_count}`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidArg` when this value is not a Verifier; the shared
    /// validation's refusal is returned in the result.
    #[napi]
    pub fn plan(&self) -> Result<NativeLifecycleResult> {
        match &self.inner {
            Authored::Verifier(verifier) => NativeLifecycleResult::outcome(verifier.plan()),
            other => Err(invalid(format!("a {} has no plan", other.name()))),
        }
    }

    /// A copy of this Prompt with one `role` turn appended: `system`,
    /// `user`, or `assistant` text, or for `user` and `assistant` one native
    /// content part or a list of them in the request format's wire shape.
    /// The builder's refusal, such as `WYRD_PROMPT_400_INVALID` for content
    /// the format does not take, is returned as the error value.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt.
    #[napi]
    pub fn prompt_message(
        &self,
        role: String,
        content: Value,
    ) -> Result<Either<NativeAuthored, NativeWyrdError>> {
        let prompt = self.held_prompt()?;
        Ok(prompt_result(match (role.as_str(), content) {
            ("system", Value::String(text)) => prompt.with_system(text),
            ("user", Value::String(text)) => prompt.with_user(text),
            ("assistant", Value::String(text)) => prompt.with_assistant(text),
            ("user" | "assistant", content) => prompt.with_content(&role, content),
            (role, _) => Err(PromptBuilderError::Validation(format!(
                "a {role} turn takes no content here; system takes text, user and assistant take text or native parts"
            ))),
        }))
    }

    /// A copy of this Prompt with the result `content` of tool call
    /// `tool_use_id` appended, marked as a failure when `is_error`; the
    /// builder's refusal is returned as the error value.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt.
    #[napi]
    pub fn prompt_tool_result(
        &self,
        tool_use_id: String,
        content: String,
        is_error: bool,
    ) -> Result<Either<NativeAuthored, NativeWyrdError>> {
        Ok(prompt_result(self.held_prompt()?.with_tool_result(
            tool_use_id,
            content,
            is_error,
        )))
    }

    /// A copy of this Prompt with the text variables `vars` bound; the
    /// refusal of a malformed or undeclared variable is returned as the
    /// error value.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt.
    #[napi]
    pub fn prompt_bind(&self, vars: Value) -> Result<Either<NativeAuthored, NativeWyrdError>> {
        let prompt = self.held_prompt()?;
        Ok(prompt_result(prompt_vars(vars).and_then(|vars| {
            let vars: Vec<(&str, &str)> =
                vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            Ok(Prompt::from_native(prompt.native().bind(&vars)?))
        })))
    }

    /// A copy of this Prompt with the media placeholder `name` bound to
    /// the `media` reference (`{kind, source}`); the refusal of a malformed
    /// reference or an undeclared placeholder is returned as the error value.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt.
    #[napi]
    pub fn prompt_bind_media(
        &self,
        name: String,
        media: Value,
    ) -> Result<Either<NativeAuthored, NativeWyrdError>> {
        let prompt = self.held_prompt()?;
        Ok(prompt_result(authored("media", media).and_then(|media| {
            Ok(Prompt::from_native(
                prompt.native().bind_media(&name, &media)?,
            ))
        })))
    }

    /// The native provider request this Prompt renders with the text
    /// variables `vars`, or the render's stable refusal, such as an unbound
    /// variable, in the result.
    ///
    /// # Errors
    /// Returns `InvalidArg` when this value is not a Prompt, and a napi
    /// error when the rendered request cannot be serialized.
    #[napi]
    pub fn prompt_render(&self, vars: Value) -> Result<NativeLifecycleResult> {
        let prompt = self.held_prompt()?;
        NativeLifecycleResult::outcome(
            prompt_vars(vars)
                .and_then(|vars| {
                    let vars: Vec<(&str, &str)> =
                        vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                    prompt.render_native(&vars)
                })
                .map_err(WyrdError::from),
        )
    }
}
