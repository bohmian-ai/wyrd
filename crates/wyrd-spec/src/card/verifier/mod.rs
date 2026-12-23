//! Verifier building blocks: named inputs, optional preparation steps,
//! requirements, and one decision rule.
//!
//! A [`VerifierSpec`] declares the evidence it needs as named input slots,
//! optionally prepares that evidence with `extract`, `agent`, or `code`
//! steps, and judges each declared requirement with one check. Step and
//! requirement IDs share one namespace across the whole Verifier and are
//! used unchanged in references, results, route overrides, and fitted drift
//! state. These values are declarative: resolution, execution, and storage
//! belong to their runtime owners.
//!
//! Subjects attach a Verifier through a [`VerificationBinding`] in their own
//! `verified_by` list; the binding is part of the containing Card version and
//! is never itself a Card.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use skald_spec::MediaFormat;

use crate::card::agent::{AgentSpec, Compiled, PromptForm};
use crate::card::drift::DriftSpec;
use crate::card::operator::OperatorSpec;
use crate::card::prompt::ParameterName;
use crate::card::trigger::TriggerSpec;
use crate::ids::{BindingId, FeatureName, SlotName};
use crate::reference::{CardRef, InlineableRef, Ref};
use crate::verification::ContextCapture;
use crate::verification::VerificationError;
use crate::verification::{ComparisonOperator, JsonPath, TaskId};

pub mod extract;
pub mod pull_request;
pub mod reference;
mod requirements;
mod schema_path;
pub mod transform;
mod validate;

pub use reference::{
    OrderBy, PathSegment, Reference, ReferenceError, ReferenceRoot, SourceField, SourceReference,
    SourceText, VerdictField,
};
pub use requirements::{CompiledRequirements, MAX_REQUIREMENT_CHECKS, RequirementLineage};
pub use transform::{
    AgentCheck, AllTransform, ChoiceTransform, LeafTransform, ProbabilityTransform, ScoreTransform,
    VerdictTransform,
};
pub use validate::ResolvedAgent;

/// Most retries one step may declare after its first attempt.
pub const MAX_STEP_RETRIES: u32 = 5;

/// A subject-less Verifier: inputs, optional steps, requirements, decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifierSpec {
    /// Optional human-readable purpose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Named evidence slots, addressed as `inputs.<slot>`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[schemars(with = "BTreeMap<SlotName, InputSlotSchema>")]
    #[cfg_attr(feature = "server", schema(value_type = BTreeMap<String, InputSlotSchema>))]
    pub inputs: BTreeMap<SlotName, InputSlot>,
    /// Preparation steps; independent steps may run concurrently.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// Whole-Verifier requirements, judged after every step finishes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<Requirement>,
    /// Optional selection and checks for registered rules at this scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_bindings: Option<RequirementBindings>,
    /// How requirement outcomes combine into the verdict.
    #[serde(default, skip_serializing_if = "Decide::is_all")]
    pub decide: Decide,
    /// How permitted `actual` values are stored; absent means full capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", schema(value_type = Option<Object>))]
    pub context_capture: Option<ContextCapture>,
    /// Order of a group Verifier's source lists: `recorded_at`, or an input
    /// key that orders every slot reading the same source binding. Absent
    /// means `recorded_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<OrderBy>,
    /// Ceilings that only lower the server's effective execution limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<VerifierLimits>,
    /// Whether this Verifier runs only as queued work, so a direct `verify`
    /// is refused before any step.
    ///
    /// Server-derived: registration replaces whatever the author sent with
    /// the value the Verifier's steps and their Agents imply, before the
    /// spec is hashed and stored. Omitted when `false`, so a Verifier that
    /// can run directly stores and hashes as if the field did not exist.
    #[serde(default, skip_serializing_if = "is_false")]
    pub queue_only: bool,
}

/// Authored execution ceilings. Each one only lowers the server's effective
/// limit; omitted values use the server's published defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerifierLimits {
    /// Most actions and checks running at once across the whole execution,
    /// fanout items included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    /// Most Agent action and check attempts, retries included, the
    /// execution may start over its whole life; recovery never replenishes
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_agent_invocations: Option<u32>,
    /// Whole-execution deadline in seconds, queue and retry waits included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

impl VerifierSpec {
    /// Returns every Agent call with its authored check or action path, in
    /// step order and then Verifier-requirement order.
    ///
    /// Paths name the call itself, such as `spec.steps[0].action` or
    /// `spec.requirements[1].check`, so callers can append the field they
    /// report on.
    #[must_use]
    pub fn agent_calls(&self) -> Vec<(String, &AgentCall)> {
        /// Push each Agent check under `prefix`.
        fn checks<'a>(
            requirements: &'a [Requirement],
            bindings: Option<&'a RequirementBindings>,
            prefix: &str,
            binding_prefix: &str,
            calls: &mut Vec<(String, &'a AgentCall)>,
        ) {
            for (i, requirement) in requirements.iter().enumerate() {
                if let Check::Agent(check) = &requirement.check {
                    calls.push((format!("{prefix}[{i}].check"), &check.call));
                }
            }
            if let Some(bindings) = bindings {
                for (i, binding) in bindings.checks.iter().enumerate() {
                    if let Check::Agent(check) = &binding.check {
                        calls.push((format!("{binding_prefix}.checks[{i}].check"), &check.call));
                    }
                }
            }
        }
        let mut calls = Vec::new();
        for (i, step) in self.steps.iter().enumerate() {
            if let Action::Agent(call) = &step.action {
                calls.push((format!("spec.steps[{i}].action"), call));
            }
            checks(
                &step.requirements,
                step.requirement_bindings.as_ref(),
                &format!("spec.steps[{i}].requirements"),
                &format!("spec.steps[{i}].requirement_bindings"),
                &mut calls,
            );
        }
        checks(
            &self.requirements,
            self.requirement_bindings.as_ref(),
            "spec.requirements",
            "spec.requirement_bindings",
            &mut calls,
        );
        calls
    }

    /// Returns every requirement, step requirements first in step order,
    /// then the whole-Verifier requirements.
    pub fn all_requirements(&self) -> impl Iterator<Item = &Requirement> {
        self.steps
            .iter()
            .flat_map(|step| &step.requirements)
            .chain(&self.requirements)
    }

    /// Returns every drift check with its requirement ID; the ID keys the
    /// check's fitted baseline.
    pub fn drift_checks(&self) -> impl Iterator<Item = (&TaskId, &DriftCheck)> {
        self.declared_checks()
            .filter_map(|(id, check)| match check {
                Check::Drift(drift) => Some((id, drift)),
                _ => None,
            })
    }

    /// Return checks from both authored forms in execution order.
    pub fn declared_checks(&self) -> impl Iterator<Item = (&TaskId, &Check)> {
        fn scope<'a>(
            requirements: &'a [Requirement],
            bindings: Option<&'a RequirementBindings>,
        ) -> impl Iterator<Item = (&'a TaskId, &'a Check)> {
            requirements.iter().map(|r| (&r.id, &r.check)).chain(
                bindings
                    .into_iter()
                    .flat_map(|b| &b.checks)
                    .map(|b| (&b.id, &b.check)),
            )
        }
        self.steps
            .iter()
            .flat_map(|s| scope(&s.requirements, s.requirement_bindings.as_ref()))
            .chain(scope(
                &self.requirements,
                self.requirement_bindings.as_ref(),
            ))
    }
}

/// The JSON Schema of an authored [`InputSlot`]: one typed slot object or a
/// source reference string, exactly the forms [`InputSlot`] decodes.
///
/// schemars projects a per-variant `#[serde(untagged)]` as one more tagged
/// object, so the derived schema of [`InputSlot`] omits its source variant
/// and this uninhabited type unions it back in for [`VerifierSpec::inputs`].
enum InputSlotSchema {}

impl JsonSchema for InputSlotSchema {
    /// Names the authored slot schema in generated definitions.
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "InputSlot".into()
    }

    /// One of the typed slot objects or the source reference string.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "description": "One named evidence slot. Missing evidence leaves the checks that need it inconclusive.",
            "oneOf": [
                generator.subschema_for::<InputSlot>(),
                generator.subschema_for::<SourceText>(),
            ]
        })
    }
}

#[cfg(feature = "server")]
impl utoipa::PartialSchema for InputSlotSchema {
    /// The derived typed slot objects with the source variant, which utoipa
    /// projects as an unsatisfiable tagged string, replaced by the source
    /// reference string.
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::RefOr;
        use utoipa::openapi::schema::Schema;

        let mut slot = <InputSlot as utoipa::PartialSchema>::schema();
        if let RefOr::T(Schema::OneOf(one_of)) = &mut slot {
            one_of
                .items
                .retain(|item| !matches!(item, RefOr::T(Schema::AllOf(_))));
            one_of
                .items
                .push(<SourceText as utoipa::PartialSchema>::schema());
        }
        slot
    }
}

#[cfg(feature = "server")]
impl utoipa::ToSchema for InputSlotSchema {
    /// Names the authored slot schema as the served contract's `InputSlot`.
    fn name() -> std::borrow::Cow<'static, str> {
        "InputSlot".into()
    }

    /// Registers the schemas the typed slot objects reference.
    fn schemas(
        schemas: &mut Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) {
        <InputSlot as utoipa::ToSchema>::schemas(schemas);
    }
}

/// One named evidence slot.
///
/// No slot is optional: evidence a caller omits stays missing, never `null`,
/// so every check that needs it is inconclusive while independent checks
/// still run. A `json` slot's schema alone decides whether a supplied `null`
/// is admitted.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(rename = "TypedInputSlot")]
pub enum InputSlot {
    /// A JSON value, optionally constrained by JSON Schema.
    Json {
        /// JSON Schema the value must satisfy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        schema: Option<Value>,
        /// Whether the value arrives later as published evidence instead of
        /// with the request. See [`InputSlot::is_deferred`].
        #[serde(default, skip_serializing_if = "is_false")]
        deferred: bool,
    },
    /// A pinned file in one of the accepted formats.
    Media {
        /// Accepted formats.
        #[cfg_attr(feature = "server", schema(value_type = Vec<String>))]
        formats: Vec<MediaFormat>,
        /// Lower size bound than the deployment limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        /// Whether the file arrives later as published evidence instead of
        /// with the request. See [`InputSlot::is_deferred`].
        #[serde(default, skip_serializing_if = "is_false")]
        deferred: bool,
    },
    /// A trace resolved through tenant-scoped trace reads.
    Trace {},
    /// Feature measurements or metric samples recorded for a scheduled window.
    ///
    /// A schedule binding supplies every samples slot of its Verifier from
    /// the subject's recorded measurements.
    Samples {
        /// Measurement names, including metric names.
        features: Vec<FeatureName>,
    },
    /// A group Verifier's input authored as a source reference string,
    /// `verifiers.<name>.inputs.<slot>` or
    /// `verifiers.<name>.requirements.<requirement>.outcome`, resolved at
    /// group execution to one ordered value per source execution.
    #[serde(untagged)]
    #[schemars(skip)]
    Source(SourceText),
}

impl InputSlot {
    /// Whether this slot is supplied later by published evidence rather than
    /// with the request.
    ///
    /// A deferred slot subscribes its active binding to evidence published
    /// under the slot's name for the execution's repository and commit; the
    /// steps that reference it wait for that evidence while independent
    /// steps run, and a Verifier declaring one runs only as queued work.
    /// Only `json` and `media` slots can be deferred. Pure: no IO.
    #[must_use]
    pub fn is_deferred(&self) -> bool {
        matches!(
            self,
            Self::Json { deferred: true, .. } | Self::Media { deferred: true, .. }
        )
    }
}

/// The tagged forms of [`InputSlot`], decoded without its untagged source
/// fallback so a malformed typed slot reports its own error, such as an
/// unknown field, instead of "did not match any variant". The remote derive
/// constructs each [`InputSlot`] variant, so a field added there and missing
/// here fails to compile.
#[derive(Deserialize)]
#[serde(
    remote = "InputSlot",
    tag = "type",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum TypedInputSlot {
    /// [`InputSlot::Json`].
    Json {
        /// JSON Schema the value must satisfy.
        #[serde(default)]
        schema: Option<Value>,
        /// Whether the value arrives later as published evidence.
        #[serde(default)]
        deferred: bool,
    },
    /// [`InputSlot::Media`].
    Media {
        /// Accepted formats.
        formats: Vec<MediaFormat>,
        /// Lower size bound than the deployment limit.
        #[serde(default)]
        max_bytes: Option<u64>,
        /// Whether the file arrives later as published evidence.
        #[serde(default)]
        deferred: bool,
    },
    /// [`InputSlot::Trace`].
    Trace {},
    /// [`InputSlot::Samples`].
    Samples {
        /// Measurement names, including metric names.
        features: Vec<FeatureName>,
    },
}

/// Decode a string as a source declaration and a map as a typed slot, the
/// same two forms the derived `untagged` source variant accepts.
impl<'de> Deserialize<'de> for InputSlot {
    /// Dispatch on the authored value's shape without buffering it.
    ///
    /// # Errors
    /// Returns the typed slot's own decode error for a malformed map, and a
    /// type error for anything that is neither a string nor a map.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Visits one authored slot value.
        struct Slot;
        impl<'de> serde::de::Visitor<'de> for Slot {
            /// The decoded slot: a verbatim source declaration or a typed slot.
            type Value = InputSlot;

            /// Names the two accepted forms in a type error.
            ///
            /// # Errors
            /// Returns the formatter's error when writing the description fails.
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a typed input slot or a source reference string")
            }

            /// A string is a source declaration, kept verbatim; its reference
            /// grammar is validated later, not while decoding.
            ///
            /// # Errors
            /// None in practice: the source text wrapper accepts any string.
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<InputSlot, E> {
                SourceText::deserialize(serde::de::value::StrDeserializer::new(text))
                    .map(InputSlot::Source)
            }

            /// A map is a typed slot, decoded by the tagged typed-slot decoder.
            ///
            /// # Errors
            /// Returns that decoder's error for a missing or unknown `type` tag,
            /// an unknown or missing field, or a malformed field value.
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<InputSlot, A::Error> {
                TypedInputSlot::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        deserializer.deserialize_any(Slot)
    }
}

/// One preparation step: an action plus the requirements judged on it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Verifier-unique block ID.
    pub id: TaskId,
    /// The data-producing action.
    pub action: Action,
    /// Dependencies beyond those implied by references: an ordering-only
    /// list, or `{any_succeeded: [...]}`.
    #[serde(default, skip_serializing_if = "DependsOn::is_empty")]
    pub depends_on: DependsOn,
    /// Gate: the step runs only when the condition holds; otherwise its
    /// requirements are not applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
    /// Runs the action once per frozen item or a fixed number of times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreach: Option<Foreach>,
    /// Runs the action sequentially until a condition holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<Repeat>,
    /// Lets the action start before `when` resolves, withholding its
    /// contribution until the condition admits it. Requires `when`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub speculative: bool,
    /// Requirements judged after the action, before dependents start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<Requirement>,
    /// Optional selection and checks for registered rules on this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_bindings: Option<RequirementBindings>,
    /// Per-attempt timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// Retries after the first failed attempt, at most [`MAX_STEP_RETRIES`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
}

/// Serde skip predicate omitting a false flag.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes the field by reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// A step's dependencies beyond the ones its references imply.
///
/// The list form orders the step after every listed step whatever its
/// status. The object form `{any_succeeded: [...]}` makes the step
/// eligible once any listed step settled `succeeded`; when every listed step
/// settled otherwise, the step does not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum DependsOn {
    /// Ordering-only predecessors.
    After(Vec<TaskId>),
    /// Predecessors of which one must succeed.
    AnySucceeded {
        /// Nonempty, unique, known steps.
        any_succeeded: Vec<TaskId>,
    },
}

impl Default for DependsOn {
    /// No dependencies.
    fn default() -> Self {
        Self::After(Vec::new())
    }
}

impl DependsOn {
    /// Every named predecessor, in authored order.
    #[must_use]
    pub fn steps(&self) -> &[TaskId] {
        match self {
            Self::After(steps)
            | Self::AnySucceeded {
                any_succeeded: steps,
            } => steps,
        }
    }

    /// Serde skip predicate omitting an empty ordering list.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::After(steps) if steps.is_empty())
    }
}

impl<'de> Deserialize<'de> for DependsOn {
    /// Reads a list of step IDs or an `{any_succeeded: [...]}` object,
    /// keeping each form's own diagnostic.
    ///
    /// # Errors
    /// Returns a custom error for an invalid step ID, or an object with a
    /// missing or unknown field.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The object form, refusing unknown fields.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Any {
            /// The predecessors.
            any_succeeded: Vec<TaskId>,
        }
        match Value::deserialize(deserializer)? {
            value @ Value::Array(_) => serde_json::from_value(value)
                .map(Self::After)
                .map_err(D::Error::custom),
            value => serde_json::from_value::<Any>(value)
                .map(|any| Self::AnySucceeded {
                    any_succeeded: any.any_succeeded,
                })
                .map_err(D::Error::custom),
        }
    }
}

/// Bounded fanout of one step's action: exactly one of `count` or `items`.
///
/// Each item is an independent invocation with its own zero-based index,
/// attempts, and private scratch. Validation refuses any other shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Foreach {
    /// A positive number of identical invocations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// A reference to a JSON array frozen whole before any item runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<Reference>,
    /// The most items `items` may hold; required with `items`. A longer
    /// array fails the step without running any item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
    /// Most items running at once; only lowers the execution's limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
}

/// Bounded sequential repetition of one step's action.
///
/// Each iteration and its step requirements settle before `until` is
/// evaluated; true stops successfully, false runs the next iteration, and
/// exhausting `max_iterations` fails the step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    /// The positive iteration bound.
    pub max_iterations: u32,
    /// The stop condition; it may read `iteration.output`.
    pub until: Condition,
}

/// Serde skip predicate omitting zero retries.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if passes the field by reference"
)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// A data-producing step action. Actions read and compute only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Extract one document: text and structure from the media slot
    /// `from`, or the pinned source of a queued pull request with
    /// `extractor: pull_request`. Exactly one of the two is set; validation
    /// refuses neither and both.
    Extract {
        /// The media slot, as `inputs.<slot>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<Reference>,
        /// The extractor to run instead of reading a media slot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extractor: Option<pull_request::Extractor>,
    },
    /// Invoke an Agent; its output follows the Prompt's response schema.
    Agent(AgentCall),
    /// Run sandboxed code returning JSON data.
    Code(CodeCall),
    /// Wait for a person to approve or reject this occurrence. The step's
    /// output is the decision receipt; a rejection is data, not a failure.
    /// Pending approvals share the execution's own expiration. A Verifier
    /// declaring one runs only as queued work.
    Approval {
        /// What the approver is asked, shown with the pending occurrence.
        message: String,
    },
}

/// One Agent invocation in a step or check position.
///
/// `F` is an inline Agent's Prompt form, as in [`AgentSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[cfg_attr(feature = "server", schema(bound = ""))]
#[serde(deny_unknown_fields, bound = "")]
#[schemars(rename = "AgentCall", bound = "F: PromptForm")]
pub struct AgentCall<F: PromptForm = Compiled> {
    /// The Agent, inline, file-authored, or registered.
    #[cfg_attr(feature = "server", schema(value_type = InlineableRef<AgentSpec>))]
    pub agent: InlineableRef<AgentSpec<F>>,
    /// Injected values keyed by the Prompt's text and media placeholders.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<ParameterName, Reference>,
    /// Files under `/inputs/...` for the Agent's tools, keyed by mount
    /// destination, in step and check position alike.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace: BTreeMap<String, WorkspaceSource>,
}

/// What one Agent workspace destination mounts.
///
/// A string is an execution-scope [`Reference`], resolved per call like any
/// other binding. An `artifact` object mounts fixed files of an exact
/// Artifact Card version, pinned by the Verifier version itself: callers
/// cannot replace them through execution input.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged, deny_unknown_fields)]
pub enum WorkspaceSource {
    /// An execution-scope value, such as `inputs.policy`.
    Scope(Reference),
    /// Fixed files of an Artifact Card version.
    Artifact {
        /// The selected files.
        artifact: ArtifactSelection,
    },
}

impl WorkspaceSource {
    /// The execution-scope reference, when this source is one.
    #[must_use]
    pub const fn reference(&self) -> Option<&Reference> {
        match self {
            Self::Scope(reference) => Some(reference),
            Self::Artifact { .. } => None,
        }
    }
}

impl<'de> Deserialize<'de> for WorkspaceSource {
    /// Reads a reference string or an `{artifact: ...}` object, keeping each
    /// form's own diagnostic.
    ///
    /// # Errors
    /// Returns a custom error for an invalid reference or a malformed or
    /// unknown-field `artifact` object.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The object form, refusing unknown fields.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fixed {
            /// The selected files.
            artifact: ArtifactSelection,
        }
        match Value::deserialize(deserializer)? {
            Value::String(text) => Reference::parse(&text)
                .map(Self::Scope)
                .map_err(D::Error::custom),
            value => serde_json::from_value::<Fixed>(value)
                .map(|fixed| Self::Artifact {
                    artifact: fixed.artifact,
                })
                .map_err(D::Error::custom),
        }
    }
}

/// Files of one Artifact Card version mounted into a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct ArtifactSelection {
    /// The Artifact Card; registration pins it to an exact version and UID.
    pub card: Ref,
    /// An inventory file, or a directory prefix matched on `/` boundaries;
    /// omitted, the whole collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// One sandboxed code invocation in a step or check position.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CodeCall {
    /// Execution runtime.
    #[serde(default, skip_serializing_if = "CodeRuntime::is_default")]
    pub runtime: CodeRuntime,
    /// Immutable source.
    pub source: CodeSource,
    /// Function called with the bound inputs as keyword arguments.
    pub entrypoint: String,
    /// Values passed to the entrypoint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<ParameterName, Reference>,
}

/// Sandboxed code in check position: a [`CodeCall`] plus the Verdict
/// format its return value must satisfy.
///
/// The wire form is the code call's fields beside an optional
/// `response_format`; the code call keeps its own unknown-field refusal.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct CodeCheck {
    /// The code to run.
    #[serde(flatten)]
    pub call: CodeCall,
    /// `verdict`, or `{kind: verdict, data: <schema>}` to require custom
    /// data; omitted means the plain Verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "server", schema(value_type = Option<Value>))]
    pub response_format: Option<skald_spec::NamedResponseFormat>,
}

impl CodeCheck {
    /// The schema this check's return value must satisfy: its declared
    /// `verdict` format, or the plain Verdict when none is declared.
    ///
    /// # Errors
    /// Returns [`skald_spec::SkaldError::PromptInvalid`] for a format
    /// [`Verdict::response_format`](crate::verification::execution::Verdict::response_format)
    /// refuses; declaration validation refuses those first.
    pub fn response_schema(&self) -> Result<Map<String, Value>, skald_spec::SkaldError> {
        use crate::verification::execution::{VERDICT_FORMAT, Verdict};
        match &self.response_format {
            Some(format) => Verdict::response_format(format),
            None => Verdict::response_format(&skald_spec::NamedResponseFormat::Name(
                VERDICT_FORMAT.to_owned(),
            )),
        }
    }
}

impl<'de> Deserialize<'de> for CodeCheck {
    /// Takes `response_format` out, then decodes the rest as a [`CodeCall`].
    ///
    /// # Errors
    /// Returns the deserializer's error for a non-object, a malformed
    /// `response_format`, or anything the code call refuses.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut object = Map::<String, Value>::deserialize(deserializer)?;
        let response_format = object
            .remove("response_format")
            .map(serde_json::from_value)
            .transpose()
            .map_err(serde::de::Error::custom)?;
        let call =
            CodeCall::deserialize(Value::Object(object)).map_err(serde::de::Error::custom)?;
        Ok(Self {
            call,
            response_format,
        })
    }
}

/// A code execution runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CodeRuntime {
    /// Sandboxed Python; the only supported runtime.
    #[default]
    Python,
}

impl CodeRuntime {
    /// Serde skip predicate omitting the default runtime.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Immutable code source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CodeSource {
    /// Source text embedded in the Verifier version.
    Inline(String),
    /// A file inside an exact Artifact Card version.
    Artifact {
        /// The Artifact Card.
        card: Ref,
        /// File path inside the Artifact, when it holds more than one file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

/// One declared requirement, producing exactly one verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct Requirement {
    /// Verifier-unique block ID.
    pub id: TaskId,
    /// The claim the check judges, readable as `requirement.statement`.
    pub statement: String,
    /// An exact rule reference in place of an inline statement.
    pub requirement: Option<Ref>,
    /// The verdict-producing check.
    pub check: Check,
}

/// The mutually exclusive wire forms of a requirement occurrence.
#[allow(dead_code, reason = "Used by schema generators")]
#[derive(JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(untagged, deny_unknown_fields)]
enum RequirementWire {
    /// An inline statement.
    Inline {
        /// Verifier-unique block ID.
        id: TaskId,
        /// The claim to judge.
        statement: String,
        /// The evaluator.
        check: Check,
    },
    /// A registered rule.
    Referenced {
        /// Verifier-unique block ID.
        id: TaskId,
        /// The pinned rule.
        requirement: Ref,
        /// The evaluator.
        check: Check,
    },
}

impl JsonSchema for Requirement {
    /// Name the public occurrence schema.
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Requirement".into()
    }

    /// Describe the same exclusive forms accepted by the decoder.
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RequirementWire::json_schema(generator)
    }
}

#[cfg(feature = "server")]
impl utoipa::PartialSchema for Requirement {
    /// Describe the exclusive occurrence forms.
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        <RequirementWire as utoipa::PartialSchema>::schema()
    }
}

#[cfg(feature = "server")]
impl utoipa::ToSchema for Requirement {
    /// Include the schemas referenced by both forms.
    fn schemas(
        schemas: &mut Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) {
        <RequirementWire as utoipa::ToSchema>::schemas(schemas);
    }
}

impl Serialize for Requirement {
    /// Preserve the inline wire form while omitting statements for references.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut value = serializer.serialize_struct("Requirement", 3)?;
        value.serialize_field("id", &self.id)?;
        if let Some(reference) = &self.requirement {
            value.serialize_field("requirement", reference)?;
        } else {
            value.serialize_field("statement", &self.statement)?;
        }
        value.serialize_field("check", &self.check)?;
        value.end()
    }
}

impl<'de> Deserialize<'de> for Requirement {
    /// Decode exactly one of an inline statement and a rule reference.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            id: TaskId,
            #[serde(default, deserialize_with = "present")]
            statement: Option<String>,
            #[serde(default, deserialize_with = "present")]
            requirement: Option<Ref>,
            check: Check,
        }
        // A present null must fail just like any other value of the wrong type.
        fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
            deserializer: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(deserializer).map(Some)
        }
        let Fields {
            id,
            statement,
            requirement,
            check,
        } = Fields::deserialize(deserializer)?;
        let statement = match (statement, requirement.as_ref()) {
            (Some(statement), None) => statement,
            (None, Some(_)) => String::new(),
            _ => {
                return Err(D::Error::custom(
                    "expected exactly one of statement or requirement",
                ));
            }
        };
        if let Some(reference) = &requirement
            && reference
                .target()
                .is_some_and(|r| r.kind != crate::envelope::CardKind::Requirement)
        {
            return Err(D::Error::custom(
                "requirement must reference a Requirement Card",
            ));
        }
        Ok(Self {
            id,
            statement,
            requirement,
            check,
        })
    }
}

/// Rules selected at one Verifier or step scope and their explicit checks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementBindings {
    /// Sets expanded in order before direct selections.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirement_sets: Vec<Ref>,
    /// Additional directly selected rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<Ref>,
    /// Checks appended after ordinary requirements in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<RequirementBinding>,
}

/// One check applied to a selected rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RequirementBinding {
    /// Verifier-unique block ID.
    pub id: TaskId,
    /// The selected rule this check judges.
    pub requirement: Ref,
    /// The ordinary check for this occurrence.
    pub check: Check,
}

/// A verdict-producing requirement check.
///
/// `F` is an inline Agent's Prompt form, as in [`AgentSpec`]: compiled to
/// execute, authored to describe retained evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    deny_unknown_fields,
    bound = ""
)]
#[schemars(rename = "Check", bound = "F: PromptForm")]
pub enum Check<F: PromptForm = Compiled> {
    /// Typed comparison over one value (`path`) or every wildcard match
    /// (`each`); exactly one is set.
    Assert {
        /// One value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<Reference>,
        /// Every value selected through `[*]`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        each: Option<Reference>,
        /// Comparison operator.
        operator: ComparisonOperator,
        /// Right-hand side of the comparison.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        expected: Value,
    },
    /// Trace assertion over a trace slot.
    Trace(TraceCheck),
    /// An Agent, with any tools it declares, returning the Verdict schema
    /// or a fixed decision answer its `verdict_transform` converts.
    #[cfg_attr(feature = "server", schema(value_type = AgentCheck))]
    Agent(AgentCheck<F>),
    /// Sandboxed code returning the Verdict schema.
    Code(CodeCheck),
    /// Statistical drift over a samples slot.
    Drift(DriftCheck),
}

/// The evidence mode a check needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckEvidence {
    /// Evidence supplied with one execution request.
    Run,
    /// Samples recorded for a scheduled window.
    Window,
}

impl<F: PromptForm> Check<F> {
    /// Returns the evidence mode this check kind needs.
    #[must_use]
    pub fn evidence(&self) -> CheckEvidence {
        match self {
            Self::Drift(_) => CheckEvidence::Window,
            Self::Assert { .. } | Self::Trace(_) | Self::Agent(_) | Self::Code(_) => {
                CheckEvidence::Run
            }
        }
    }
}

/// Trace assertion over a declared trace slot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct TraceCheck {
    /// The trace slot, as `inputs.<slot>`.
    pub on: Reference,
    /// JSONPath into the assembled trace document.
    pub span_selector: JsonPath,
    /// Comparison operator.
    pub operator: ComparisonOperator,
    /// Right-hand side of the comparison.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub expected: Value,
}

/// Drift check: an existing [`DriftSpec`] over one samples slot.
///
/// The wire form flattens the drift fields beside `on`; the drift fields
/// keep their own unknown-field refusal.
#[derive(Debug, Clone, PartialEq, JsonSchema)]
pub struct DriftCheck {
    /// The samples slot, as `inputs.<slot>`.
    pub on: Reference,
    /// Method, signal, condition, and profile.
    #[schemars(flatten)]
    pub spec: DriftSpec,
}

#[cfg(feature = "server")]
impl utoipa::PartialSchema for DriftCheck {
    /// Describes the flattened wire form: every [`DriftSpec`] field plus the
    /// required `on` reference.
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{AllOfBuilder, ObjectBuilder};
        AllOfBuilder::new()
            .item(utoipa::openapi::Ref::from_schema_name("DriftSpec"))
            .item(
                ObjectBuilder::new()
                    .property("on", <Reference as utoipa::PartialSchema>::schema())
                    .required("on"),
            )
            .into()
    }
}

#[cfg(feature = "server")]
impl utoipa::ToSchema for DriftCheck {
    /// Registers the referenced [`DriftSpec`] component and its closure.
    fn schemas(
        schemas: &mut Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) {
        schemas.push((
            <DriftSpec as utoipa::ToSchema>::name().into(),
            <DriftSpec as utoipa::PartialSchema>::schema(),
        ));
        <DriftSpec as utoipa::ToSchema>::schemas(schemas);
    }
}

impl Serialize for DriftCheck {
    /// Writes the drift spec's fields with `on` beside them as its reference
    /// text, the flattened wire form authors write.
    ///
    /// # Errors
    /// Returns the serializer's error, or a custom error when the drift spec
    /// does not serialize to JSON.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut value = serde_json::to_value(&self.spec).map_err(serde::ser::Error::custom)?;
        if let Value::Object(fields) = &mut value {
            fields.insert("on".to_owned(), Value::String(self.on.to_string()));
        }
        value.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for DriftCheck {
    /// Splits the required `on` reference out of the flattened object and
    /// decodes the remaining fields as a [`DriftSpec`], which keeps its own
    /// unknown-field refusal.
    ///
    /// # Errors
    /// Returns a missing-field error when `on` is absent, and a custom error
    /// when `on` is not a valid reference or the remaining fields are not a
    /// valid drift spec.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let on = value
            .as_object_mut()
            .and_then(|fields| fields.remove("on"))
            .ok_or_else(|| D::Error::missing_field("on"))?;
        Ok(Self {
            on: Reference::deserialize(on).map_err(D::Error::custom)?,
            spec: DriftSpec::deserialize(value).map_err(D::Error::custom)?,
        })
    }
}

/// Step gate comparing one referenced value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// The compared value.
    pub path: Reference,
    /// Comparison operator.
    pub operator: ComparisonOperator,
    /// Right-hand side of the comparison.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub expected: Value,
}

/// How requirement outcomes combine. Not-applicable requirements are
/// excluded; no applicable requirement is inconclusive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Decide {
    /// Any failure fails; otherwise any inconclusive is inconclusive.
    #[default]
    All,
    /// Passed share of applicable requirements, counting inconclusive ones,
    /// must reach `threshold` in `(0, 1]`.
    PassRate {
        /// Minimum passed share.
        threshold: f64,
    },
}

impl Decide {
    /// Serde skip predicate omitting the default rule.
    #[must_use]
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }
}

/// Reserved subject-occurrence key of a Service-level or standalone-Agent
/// verification binding.
///
/// A binding's natural key names its subject occurrence: a Service component
/// binding uses the component alias, and a binding on the owner itself uses
/// this value. Composition validation refuses it as a component alias, so the
/// owner and component domains of the key never collide and the key is never
/// null.
pub const OWNER_OCCURRENCE_KEY: &str = "$owner";

/// Server-derived verification state projected onto `card.status`.
///
/// A Service or standalone Agent owning `verified_by` bindings exposes the
/// stable identity of each projected binding here, so a caller can address a
/// binding without a separate listing resource. The field is read-only: it is
/// derived from the tenant's binding projection on every Card read and is
/// never persisted as Card status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct VerificationStatus {
    /// Stable identities of this owner Card version's projected bindings,
    /// ordered by identity so reordering authored bindings changes nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binding_ids: Vec<BindingId>,
    /// Fitted-baseline readiness of a PSI or SPC Drift Verifier Card version.
    ///
    /// Absent on every other Card, including a Custom Drift Verifier, which
    /// scores its authored scalar baseline and is ready without fitting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<DriftBaselineStatus>,
}

impl VerificationStatus {
    /// Build the status a Card read serves, or `None` when it has nothing to report.
    #[must_use]
    pub fn derived(
        binding_ids: Vec<BindingId>,
        baseline: Option<DriftBaselineStatus>,
    ) -> Option<Self> {
        (!binding_ids.is_empty() || baseline.is_some()).then_some(Self {
            binding_ids,
            baseline,
        })
    }
}

/// Lifecycle of one PSI or SPC Verifier's server-fitted baseline.
///
/// Registration creates it `pending`; the fitter claims it `building` and
/// settles it `ready` with the persisted fitted profile or `failed` with a
/// structured error. A failed fit is retried through the same record while
/// attempts remain, so `failed` is visible without being necessarily final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum DriftBaselineState {
    /// Registered and waiting for the fitter.
    Pending,
    /// Claimed by a fitter that is reading and fitting the baseline Data.
    Building,
    /// Fitted and persisted; runs may start.
    Ready,
    /// The last fit attempt failed; see the structured error.
    Failed,
}

impl DriftBaselineState {
    /// Stored and wire value of this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Building => "building",
            Self::Ready => "ready",
            Self::Failed => "failed",
        }
    }

    /// Decode a stored state value, or `None` outside the closed set.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "building" => Some(Self::Building),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// Server-derived fitted-baseline status of a PSI or SPC Drift Verifier.
///
/// Served on `card.status.verification.baseline`; it never mutates the
/// authored spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
pub struct DriftBaselineStatus {
    /// Current fit lifecycle state.
    pub state: DriftBaselineState,
    /// Exact baseline Data Card the profile is fitted from, UID-pinned.
    pub data: CardRef,
    /// Structured error of the last failed fit attempt, when one failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VerificationError>,
}

/// One inline declaration attaching a Verifier to its containing subject.
///
/// Authored on a Service, a Service component occurrence, or a standalone
/// Agent. Registration resolves and UID-pins the Verifier, the effective
/// Trigger, and every effective Operator before the owning Card persists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "server", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct VerificationBinding {
    /// The exact Verifier Card this subject is verified by.
    pub verifier: Ref,
    /// When the bound Verifier runs, inline or as a referenced Trigger Card.
    ///
    /// Absent means explicit-only: the binding attaches the Verifier to its
    /// subject for direct invocation and nothing activates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runs_on: Option<InlineableRef<TriggerSpec>>,
    /// Operators dispatched independently after a `failed` verdict.
    ///
    /// Empty means a failed result stays durable with no reaction. A
    /// `group_end` binding refuses this list; it reacts through
    /// [`Self::on_verdict_change`] instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_failure: Vec<InlineableRef<OperatorSpec>>,
    /// Operators dispatched independently when a settled group judgment's
    /// verdict differs from the preceding settled judgment of the same
    /// binding and group.
    ///
    /// Valid only on a `group_end` binding. The first judgment of a group is
    /// the baseline and dispatches nothing; an unchanged verdict dispatches
    /// nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_verdict_change: Vec<InlineableRef<OperatorSpec>>,
}

impl VerificationBinding {
    /// Each authored Operator list beside its field name, in declaration
    /// order, so every validator and reference walker covers both reactions.
    #[must_use]
    pub fn operator_lists(&self) -> [(&'static str, &[InlineableRef<OperatorSpec>]); 2] {
        [
            ("on_failure", &self.on_failure),
            ("on_verdict_change", &self.on_verdict_change),
        ]
    }

    /// Each authored Operator list beside its field name, mutably, for
    /// reference pinning.
    pub fn operator_lists_mut(
        &mut self,
    ) -> [(&'static str, &mut Vec<InlineableRef<OperatorSpec>>); 2] {
        [
            ("on_failure", &mut self.on_failure),
            ("on_verdict_change", &mut self.on_verdict_change),
        ]
    }
}

/// Schema projection parity of authored Verifier input slots.
#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{InputSlot, VerifierSpec};

    /// The wire declaration preserves the authored policy and binds one typed slot.
    ///
    /// # Panics
    /// Panics if a valid policy is lost or an invalid binding is accepted.
    #[test]
    fn policy_binds_a_whole_typed_slot() {
        let mut card = json!({
            "inputs": {"transaction": {"type": "json", "schema": {
                "type": "object", "required": ["amount"],
                "properties": {"amount": {"type": "integer"}}
            }}},
            "requirements": [{"id": "limit", "statement": "Positive amount", "check": {
                "kind": "policy", "language": "cel", "on": "inputs.transaction",
                "source": "  transaction.amount > 0  \n"
            }}]
        });
        let spec: VerifierSpec =
            serde_json::from_value(card.clone()).expect("valid CEL declaration");
        spec.validate().expect("whole declared JSON input");
        let saved = serde_json::to_value(spec).expect("serializable Verifier");
        assert_eq!(
            saved["requirements"][0]["check"],
            card["requirements"][0]["check"]
        );
        for (binding, rule) in [
            ("inputs.transaction.amount", "policy_on"),
            ("inputs.unknown", "unknown_reference"),
            ("steps.read.output", "policy_on"),
        ] {
            if binding == "steps.read.output" {
                card["steps"] = json!([{"id": "read", "action": {
                    "kind": "code", "source": {"inline": "def read(x): return x"},
                    "entrypoint": "read", "inputs": {"x": "inputs.transaction"}
                }}]);
            }
            card["requirements"][0]["check"]["on"] = json!(binding);
            let spec: VerifierSpec =
                serde_json::from_value(card.clone()).expect("well-formed reference");
            let error = spec
                .validate()
                .expect_err("policy requires one declared whole input");
            let crate::error::WyrdError::Validation { details, .. } = error else {
                panic!("expected validation failure: {error:?}");
            };
            assert_eq!(details["path"], "requirements[0].check", "{binding}");
            assert_eq!(details["rule"], rule, "{binding}");
        }
    }

    /// Place the same Agent check at either supported requirement boundary.
    fn citation_card(step: bool, options: Value) -> Value {
        let mut check = json!({"kind": "agent",
            "agent": {"kind": "Agent", "name": "judge", "version": "1.0.0"}});
        for (key, value) in options.as_object().expect("check options") {
            check[key] = value.clone();
        }
        let rule = json!({"id": "rule", "statement": "Apply the rule", "check": check});
        if step {
            json!({"inputs": {"policy": {"type": "media", "formats": ["pdf"]}},
                "steps": [{"id": "read", "action": {"kind": "extract", "from": "inputs.policy"},
                           "requirements": [rule]}]})
        } else {
            json!({"requirements": [rule]})
        }
    }

    /// Check the field reported to a caller for a known but conflicting setting.
    ///
    /// # Panics
    /// Panics if the wrong declaration or path is refused.
    fn refused_citation_field(step: bool, options: Value, field: &str) {
        let spec: VerifierSpec = serde_json::from_value(citation_card(step, options))
            .expect("known settings must decode before validation");
        let error = spec.validate().expect_err("conflicting settings");
        let crate::error::WyrdError::Validation { details, .. } = error else {
            panic!("expected validation failure: {error:?}");
        };
        let prefix = if step { "steps[0]." } else { "" };
        assert_eq!(
            details["path"],
            format!("{prefix}requirements[0].check.{field}")
        );
    }

    /// An ordinary optional Agent and a transform keep their original wire shape.
    ///
    /// # Panics
    /// Panics if a default is emitted or required evidence is allowed on a transform.
    #[test]
    fn agent_defaults_and_transforms_preserve_source_semantics() {
        let transform = json!({"kind": "probability", "question": "decision",
            "expected": false, "pass_at": 0.9, "fail_at": 0.1});
        for step in [false, true] {
            for options in [json!({}), json!({"verdict_transform": transform})] {
                let input = citation_card(step, options);
                let spec: VerifierSpec =
                    serde_json::from_value(input.clone()).expect("existing check");
                spec.validate().expect("existing check stays valid");
                assert_eq!(serde_json::to_value(spec).expect("round trip"), input);
            }
            refused_citation_field(
                step,
                json!({"verdict_transform": transform,
                "citations_required": true}),
                "citations_required",
            );
        }
    }

    /// An unrecognized level must identify the offending setting, even in a step.
    ///
    /// # Panics
    /// Panics if an unknown level is accepted or a sibling field is blamed.
    #[test]
    fn agent_precision_refuses_unknown_levels_at_the_check() {
        for step in [false, true] {
            let input = citation_card(
                step,
                json!({"citations_required": true,
                "citation_precision": "sentence"}),
            );
            let prefix = if step { "steps[0]." } else { "" };
            let path = format!("{prefix}requirements[0].check");
            match serde_path_to_error::deserialize::<_, VerifierSpec>(input) {
                Ok(spec) => {
                    let error = spec.validate().expect_err("unknown precision");
                    let crate::error::WyrdError::Validation { details, .. } = error else {
                        panic!("expected validation failure: {error:?}");
                    };
                    assert_eq!(details["path"], format!("{path}.citation_precision"));
                }
                Err(error) => {
                    let diagnostic = error.to_string();
                    assert!(diagnostic.contains(&path), "{diagnostic}");
                    assert!(diagnostic.contains("citation_precision"), "{diagnostic}");
                    assert!(diagnostic.contains("sentence"), "{diagnostic}");
                }
            }
        }
    }

    /// Required precision and abstention survive a round trip at both boundaries.
    ///
    /// # Panics
    /// Panics on ignored settings, noncanonical defaults or an incorrect refusal.
    #[test]
    fn agent_precision_needs_required_citations() {
        for step in [false, true] {
            for required in [false, true] {
                for level in ["source", "location", "passage"] {
                    for waiver in [false, true] {
                        let options = json!({"citations_required": required,
                            "citation_precision": level, "allow_uncited_inconclusive": waiver});
                        if !required && level != "source" && waiver {
                            continue;
                        }
                        if !required && (level != "source" || waiver) {
                            let field = if waiver {
                                "allow_uncited_inconclusive"
                            } else {
                                "citation_precision"
                            };
                            refused_citation_field(step, options, field);
                            continue;
                        }
                        let spec: VerifierSpec =
                            serde_json::from_value(citation_card(step, options))
                                .expect("known levels and waiver");
                        spec.validate().expect("compatible settings");
                        let mut expected = json!({});
                        if required {
                            expected["citations_required"] = json!(true);
                        }
                        if level != "source" {
                            expected["citation_precision"] = json!(level);
                        }
                        if waiver {
                            expected["allow_uncited_inconclusive"] = json!(true);
                        }
                        assert_eq!(
                            serde_json::to_value(spec).expect("round trip"),
                            citation_card(step, expected)
                        );
                    }
                }
            }
        }
    }

    /// Only `json` and `media` slots decode `deferred`; `false` and an
    /// omitted flag are not deferred, and a `trace` or `samples` slot
    /// refuses the field.
    ///
    /// # Panics
    /// Panics when a slot decodes otherwise.
    #[test]
    fn only_json_and_media_slots_can_be_deferred() {
        let decode = |slot: Value| serde_json::from_value::<InputSlot>(slot);
        for slot in [
            json!({"type": "json", "deferred": true}),
            json!({"type": "media", "formats": ["csv"], "deferred": true}),
        ] {
            assert!(
                decode(slot.clone()).expect("decodes").is_deferred(),
                "{slot}"
            );
        }
        for slot in [
            json!({"type": "json", "deferred": false}),
            json!({"type": "json"}),
            json!({"type": "media", "formats": ["csv"]}),
        ] {
            assert!(
                !decode(slot.clone()).expect("decodes").is_deferred(),
                "{slot}"
            );
        }
        for slot in [
            json!({"type": "trace", "deferred": true}),
            json!({"type": "samples", "features": ["latency"], "deferred": true}),
        ] {
            assert!(decode(slot.clone()).is_err(), "{slot} refuses deferred");
        }
    }

    /// The generated schema offers exactly the four typed slot objects and
    /// the source string, the forms decoding accepts; a `{type: "source"}`
    /// object is neither generated nor decoded.
    ///
    /// # Panics
    /// Panics when the schema or decoding admits another form.
    #[test]
    fn input_slot_schema_matches_decoding() {
        let schema = serde_json::to_value(schemars::schema_for!(VerifierSpec))
            .expect("invariant: a schema serializes");
        let definitions = &schema["$defs"];
        assert_eq!(
            definitions["InputSlot"]["oneOf"],
            json!([
                {"$ref": "#/$defs/TypedInputSlot"},
                {"$ref": "#/$defs/SourceText"}
            ])
        );
        let tags: Vec<&Value> = definitions["TypedInputSlot"]["anyOf"]
            .as_array()
            .expect("invariant: typed slots are an anyOf beside the untagged source")
            .iter()
            .map(|variant| &variant["properties"]["type"]["const"])
            .collect();
        assert_eq!(
            tags,
            [
                &json!("json"),
                &json!("media"),
                &json!("trace"),
                &json!("samples")
            ]
        );
        assert_eq!(definitions["SourceText"]["type"], json!("string"));

        let decode = |value| serde_json::from_value::<InputSlot>(value);
        assert!(matches!(
            decode(json!("verifiers.turn.inputs.message")),
            Ok(InputSlot::Source(_))
        ));
        assert!(decode(json!({"type": "trace"})).is_ok());
        assert!(decode(json!({"type": "source"})).is_err());
    }

    /// The served projection offers the same forms: the four typed slot
    /// objects and the source string, never a tagged source object.
    ///
    /// # Panics
    /// Panics when the served schema admits another form.
    #[cfg(feature = "server")]
    #[test]
    fn served_input_slot_schema_matches_decoding() {
        let schema =
            serde_json::to_value(<super::InputSlotSchema as utoipa::PartialSchema>::schema())
                .expect("invariant: a schema serializes");
        let forms: Vec<Value> = schema["oneOf"]
            .as_array()
            .expect("invariant: slots are a oneOf")
            .iter()
            .map(|form| form["properties"]["type"]["enum"][0].clone())
            .collect();
        assert_eq!(
            forms,
            [
                json!("json"),
                json!("media"),
                json!("trace"),
                json!("samples"),
                Value::Null
            ]
        );
        assert_eq!(schema["oneOf"][4]["type"], json!("string"));
    }
}
