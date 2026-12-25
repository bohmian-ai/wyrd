//! Reference slot visitor for traversing and mutating Card references within specs.
//!
//! This module provides the canonical visitor pattern for iterating over all reference
//! slots in a Card's spec. The visitor yields mutable handles to each reference position,
//! enabling reference resolution, validation, and transformation during the loader pipeline.

use crate::card::agent::AgentSpec;
use crate::card::artifact::ArtifactSpec;
use crate::card::data::{DataInterface, DataSpec, SplitStrategy};
use crate::card::drift::{DriftSignal, DriftSpec};
use crate::card::experiment::ExperimentSpec;
use crate::card::model::ModelSpec;
use crate::card::service::ServiceSpec;
use crate::card::verifier::{
    Action, AgentCall, Check, CodeCall, CodeSource, Requirement, VerificationBinding, VerifierSpec,
    WorkspaceSource,
};
use crate::envelope::Spec;
use crate::reference::{CardRef, InlineableRef, Ref, SiblingRef};
use skald_spec::Prompt;

/// A yielded reference slot with metadata about its kind and a mutable handle.
pub struct SlotEntry<'a> {
    /// The path to this slot in dot notation (e.g. `spec.verified_by[0].verifier`).
    pub path: String,
    /// The slot value yielded for inspection or mutation.
    pub value: SlotValue<'a>,
}

/// The slot value identifies the concrete reference shape at the slot.
pub enum SlotValue<'a> {
    /// A durable-only reference slot.
    Durable(&'a mut Ref),
    /// An inlineable Skald prompt slot.
    InlineablePrompt(&'a mut InlineableRef<Prompt>),
    /// An inlineable Agent spec slot.
    InlineableAgent(&'a mut InlineableRef<AgentSpec>),
}

impl SlotValue<'_> {
    /// Return the durable [`CardRef`] this slot carries.
    ///
    /// Returns `None` for a declaration-only sibling, an unresolved `Path`,
    /// and an inline body, which has no separate Card identity.
    #[must_use]
    pub fn as_card_ref(&self) -> Option<&CardRef> {
        match self {
            Self::Durable(reference) => reference.as_card_ref(),
            Self::InlineablePrompt(reference) => reference.as_card_ref(),
            Self::InlineableAgent(reference) => reference.as_card_ref(),
        }
    }

    /// Return the sibling identity when this slot holds a declaration-only sibling.
    #[must_use]
    pub fn as_sibling(&self) -> Option<&SiblingRef> {
        match self {
            Self::Durable(reference) => reference.as_sibling(),
            Self::InlineablePrompt(reference) => reference.as_sibling(),
            Self::InlineableAgent(reference) => reference.as_sibling(),
        }
    }

    /// The kind, name, and version (when known) of the Card this slot names,
    /// for a durable reference or a sibling.
    #[must_use]
    pub fn target(&self) -> Option<SiblingRef> {
        match self {
            Self::Durable(reference) => reference.target(),
            Self::InlineablePrompt(reference) => reference.target(),
            Self::InlineableAgent(reference) => reference.target(),
        }
    }

    /// Replace this slot's sibling with the exact registered reference it
    /// resolved to. Slots that are not a sibling are left untouched.
    pub fn bind_sibling(&mut self, card_ref: CardRef) {
        match self {
            Self::Durable(reference) => {
                if matches!(reference, Ref::Sibling { .. }) {
                    **reference = Ref::Ref(card_ref);
                }
            }
            Self::InlineablePrompt(reference) => bind_inlineable_sibling(reference, card_ref),
            Self::InlineableAgent(reference) => bind_inlineable_sibling(reference, card_ref),
        }
    }

    /// Replace this slot's sibling identity in place, keeping it a sibling.
    /// Slots that are not a sibling are left untouched.
    pub fn set_sibling(&mut self, sibling: SiblingRef) {
        match self {
            Self::Durable(Ref::Sibling { sibling: current })
            | Self::InlineablePrompt(InlineableRef::Sibling { sibling: current })
            | Self::InlineableAgent(InlineableRef::Sibling { sibling: current }) => {
                *current = sibling;
            }
            _ => {}
        }
    }

    /// Mutable variant of [`SlotValue::as_card_ref`].
    #[must_use]
    pub fn as_card_ref_mut(&mut self) -> Option<&mut CardRef> {
        match self {
            Self::Durable(reference) => reference.as_card_ref_mut(),
            Self::InlineablePrompt(reference) => reference.as_card_ref_mut(),
            Self::InlineableAgent(reference) => reference.as_card_ref_mut(),
        }
    }

    /// Rewrite this slot from an authored path to a loader-projected sibling.
    ///
    /// Each slot shape keeps its own sibling form, so the loader does not need
    /// to know which concrete reference type it is holding. Slots that are not
    /// currently a `Path` are left untouched.
    pub fn resolve_path_to_sibling(&mut self, sibling: SiblingRef) {
        match self {
            Self::Durable(reference) => {
                if matches!(reference, Ref::Path(_)) {
                    **reference = Ref::Sibling { sibling };
                }
            }
            Self::InlineablePrompt(reference) => set_inlineable_sibling(reference, sibling),
            Self::InlineableAgent(reference) => set_inlineable_sibling(reference, sibling),
        }
    }

    /// Return the authored local path when this slot is still unresolved.
    #[must_use]
    pub fn as_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Durable(Ref::Path(path))
            | Self::InlineablePrompt(InlineableRef::Path(path))
            | Self::InlineableAgent(InlineableRef::Path(path)) => Some(path),
            _ => None,
        }
    }
}

/// Replace one inlineable slot's authored path with its sibling projection.
fn set_inlineable_sibling<T>(reference: &mut InlineableRef<T>, sibling: SiblingRef) {
    if matches!(reference, InlineableRef::Path(_)) {
        *reference = InlineableRef::Sibling { sibling };
    }
}

/// Replace one inlineable slot's sibling with its exact registered reference.
fn bind_inlineable_sibling<T>(reference: &mut InlineableRef<T>, card_ref: CardRef) {
    if matches!(reference, InlineableRef::Sibling { .. }) {
        *reference = InlineableRef::Ref(card_ref);
    }
}

/// Canonical visitor that yields every reference slot on a `Spec`.
pub struct ReferenceSlotVisitor;

impl ReferenceSlotVisitor {
    /// Visit every reference slot on the given spec.
    ///
    /// Calls `f` once per slot with the slot's path, kind, and a mutable handle.
    /// The visitor yields slots in declaration order.
    pub fn visit<F>(spec: &mut Spec, mut f: F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        match spec {
            Spec::Data(data) => data.visit(&mut f),
            Spec::Model(model) => model.visit(&mut f),
            Spec::Experiment(experiment) => experiment.visit(&mut f),
            Spec::Prompt(_) | Spec::Mcp(_) => {}
            Spec::Agent(agent) => agent.visit(&mut f),
            Spec::Verifier(verifier) => verifier.visit(&mut f),
            Spec::Service(service) => service.visit(&mut f),
            Spec::Repository(repository) => {
                visit_verified_by(&mut repository.verified_by, "spec.verified_by", &mut f);
            }
            Spec::Artifact(artifact) => artifact.visit(&mut f),
        }
    }
}

/// Trait for specs that carry reference slots.
pub trait Visit {
    /// Visit every reference slot on this spec, invoking `f` for each.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>);
}

impl Visit for DataSpec {
    /// Visit intrinsic Data lineage and materialization references.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        for (i, card_ref) in self.card_refs.iter_mut().enumerate() {
            f(SlotEntry {
                path: format!("spec.card_refs[{i}]"),
                value: SlotValue::Durable(card_ref),
            });
        }
        for (label, split) in &mut self.splits {
            if let SplitStrategy::Materialized(card_ref) = &mut split.strategy {
                f(SlotEntry {
                    path: format!("spec.splits[{label}].strategy.Materialized"),
                    value: SlotValue::Durable(card_ref),
                });
            }
        }
        match &mut self.interface {
            DataInterface::Image(meta) => {
                if let Some(card_ref) = &mut meta.manifest_ref {
                    f(SlotEntry {
                        path: "spec.interface.Image.manifest_ref".to_owned(),
                        value: SlotValue::Durable(card_ref),
                    });
                }
            }
            DataInterface::Text(meta) => {
                if let Some(card_ref) = &mut meta.manifest_ref {
                    f(SlotEntry {
                        path: "spec.interface.Text.manifest_ref".to_owned(),
                        value: SlotValue::Durable(card_ref),
                    });
                }
            }
            _ => {}
        }
    }
}

impl Visit for ModelSpec {
    /// Visit intrinsic Model artifact and lineage references.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        for (i, card_ref) in self.card_refs.iter_mut().enumerate() {
            f(SlotEntry {
                path: format!("spec.card_refs[{i}]"),
                value: SlotValue::Durable(card_ref),
            });
        }
    }
}

impl Visit for ExperimentSpec {
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        for (i, card_ref) in self.target_refs.iter_mut().enumerate() {
            f(SlotEntry {
                path: format!("spec.target_refs[{i}]"),
                value: SlotValue::Durable(card_ref),
            });
        }
        for (i, card_ref) in self.card_refs.iter_mut().enumerate() {
            f(SlotEntry {
                path: format!("spec.card_refs[{i}]"),
                value: SlotValue::Durable(card_ref),
            });
        }
    }
}

impl Visit for AgentSpec {
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        visit_agent(self, "spec", f);
    }
}

impl Visit for DriftSpec {
    /// Visit the baseline Data reference carried by a `Distribution` signal.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        self.visit_at("spec.implementation.spec", f);
    }
}

impl DriftSpec {
    /// Visit this Drift payload's reference slots under an explicit path prefix.
    ///
    /// The payload is only reachable inside a Verifier implementation, so the
    /// prefix names that enclosing slot rather than a bare `spec`.
    fn visit_at<F>(&mut self, prefix: &str, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        match &mut self.signal {
            DriftSignal::Distribution { baseline_ref, .. } => {
                f(SlotEntry {
                    path: format!("{prefix}.signal.Distribution.baseline_ref"),
                    value: SlotValue::Durable(baseline_ref),
                });
            }
            DriftSignal::Metric { .. } => {}
        }
    }
}

impl Visit for VerifierSpec {
    /// Visit every Agent, code Artifact, and drift baseline reference in the
    /// Verifier's steps and requirements.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        for (i, step) in self.steps.iter_mut().enumerate() {
            let prefix = format!("spec.steps[{i}].action");
            match &mut step.action {
                Action::Extract { .. } | Action::Approval { .. } => {}
                Action::Agent(call) => visit_agent_call(call, &prefix, f),
                Action::Code(call) => visit_code_call(call, &prefix, f),
            }
            visit_requirements(
                &mut step.requirements,
                &format!("spec.steps[{i}].requirements"),
                f,
            );
        }
        visit_requirements(&mut self.requirements, "spec.requirements", f);
    }
}

/// Visit the reference slots of each requirement check under `prefix`.
fn visit_requirements<F>(requirements: &mut [Requirement], prefix: &str, f: &mut F)
where
    F: FnMut(SlotEntry<'_>),
{
    for (i, requirement) in requirements.iter_mut().enumerate() {
        let prefix = format!("{prefix}[{i}].check");
        match &mut requirement.check {
            Check::Agent(check) => visit_agent_call(&mut check.call, &prefix, f),
            Check::Code(check) => visit_code_call(&mut check.call, &prefix, f),
            Check::Drift(drift) => drift.spec.visit_at(&prefix, f),
            Check::Assert { .. } | Check::Trace(_) => {}
        }
    }
}

/// Visit one Agent call's Agent slot and, when inline, the Agent's own slots.
fn visit_agent_call<F>(call: &mut AgentCall, prefix: &str, f: &mut F)
where
    F: FnMut(SlotEntry<'_>),
{
    let path = format!("{prefix}.agent");
    f(SlotEntry {
        path: path.clone(),
        value: SlotValue::InlineableAgent(&mut call.agent),
    });
    if let InlineableRef::Inline(agent) = &mut call.agent {
        visit_agent(agent, &path, f);
    }
    for (destination, source) in &mut call.workspace {
        if let WorkspaceSource::Artifact { artifact } = source {
            f(SlotEntry {
                path: format!("{prefix}.workspace[{destination}].artifact.card"),
                value: SlotValue::Durable(&mut artifact.card),
            });
        }
    }
}

/// Visit one code call's Artifact source slot.
fn visit_code_call<F>(call: &mut CodeCall, prefix: &str, f: &mut F)
where
    F: FnMut(SlotEntry<'_>),
{
    if let CodeSource::Artifact { card, .. } = &mut call.source {
        f(SlotEntry {
            path: format!("{prefix}.source.artifact.card"),
            value: SlotValue::Durable(card),
        });
    }
}

impl Visit for ServiceSpec {
    /// Visit component identities, component verification bindings, and Service bindings.
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        for (i, component) in self.components.iter_mut().enumerate() {
            f(SlotEntry {
                path: format!("spec.components[{i}].ref"),
                value: SlotValue::Durable(&mut component.card_ref),
            });
            visit_verified_by(
                &mut component.verified_by,
                &format!("spec.components[{i}].verified_by"),
                f,
            );
        }
        visit_verified_by(&mut self.verified_by, "spec.verified_by", f);
    }
}

impl Visit for ArtifactSpec {
    fn visit<F>(&mut self, f: &mut F)
    where
        F: FnMut(SlotEntry<'_>),
    {
        if let Some(schema_ref) = &mut self.schema_ref {
            f(SlotEntry {
                path: "spec.schema_ref".to_owned(),
                value: SlotValue::Durable(schema_ref),
            });
        }
    }
}

/// Visit one verification-binding list using the exact owning field path.
///
/// A binding yields only its Verifier reference; its activation is inline and
/// its reactions name workspace destinations, not Cards.
fn visit_verified_by<F>(bindings: &mut [VerificationBinding], path: &str, f: &mut F)
where
    F: FnMut(SlotEntry<'_>),
{
    for (index, binding) in bindings.iter_mut().enumerate() {
        f(SlotEntry {
            path: format!("{path}[{index}].verifier"),
            value: SlotValue::Durable(&mut binding.verifier),
        });
    }
}

fn visit_agent<F>(agent: &mut AgentSpec, prefix: &str, f: &mut F)
where
    F: FnMut(SlotEntry<'_>),
{
    f(SlotEntry {
        path: format!("{prefix}.prompt"),
        value: SlotValue::InlineablePrompt(&mut agent.prompt),
    });
    visit_verified_by(&mut agent.verified_by, &format!("{prefix}.verified_by"), f);
}

#[cfg(test)]
mod blocks_tests {
    //! Reference visiting over staged Verifier building blocks.

    use serde_json::json;

    use super::{SlotValue, Visit};
    use crate::card::verifier::VerifierSpec;

    /// The staged Verifier yields every Agent, Artifact, Prompt, and
    /// baseline slot at its authored path.
    ///
    /// # Panics
    /// Panics when a slot is missing or yielded at the wrong path.
    #[test]
    fn blocks_verifier_yields_every_reference_slot() {
        let agent = json!({"kind": "Agent", "name": "judge", "version": "1.0.0"});
        let inline = json!({
            "prompt": {"kind": "Prompt", "name": "judge-prompt", "version": "1.0.0"},
            "execution_route": {"kind": "wyrd_gateway", "deployment": "openai-primary"}
        });
        let mut spec: VerifierSpec = serde_json::from_value(json!({
            "steps": [{"id": "a", "action": {"kind": "agent", "agent": inline},
                "requirements": [{"id": "b", "statement": "s", "check": {"kind": "code", "entrypoint": "f",
                    "source": {"artifact": {"card": {"kind": "Artifact", "name": "checks", "version": "1.0.0"}}}}}]}],
            "requirements": [
                {"id": "c", "statement": "s", "check": {"kind": "agent", "agent": agent}},
                {"id": "d", "statement": "s", "check": {"kind": "drift", "on": "inputs.x", "method": "Spc",
                    "signal": {"kind": "Distribution", "baseline_ref": {"kind": "Data", "name": "train", "version": "1.0.0"}, "features": ["x"]},
                    "condition": {"kind": "Statistical"}}}
            ]
        }))
        .expect("staged Verifier");
        let mut paths = Vec::new();
        spec.visit(&mut |entry| {
            let kind = match entry.value {
                SlotValue::Durable(_) => "durable",
                SlotValue::InlineablePrompt(_) => "prompt",
                SlotValue::InlineableAgent(_) => "agent",
            };
            paths.push(format!("{kind} {}", entry.path));
        });
        assert_eq!(
            paths,
            [
                "agent spec.steps[0].action.agent",
                "prompt spec.steps[0].action.agent.prompt",
                "durable spec.steps[0].requirements[0].check.source.artifact.card",
                "agent spec.requirements[0].check.agent",
                "durable spec.requirements[1].check.signal.Distribution.baseline_ref",
            ]
        );
    }
}

#[cfg(test)]
mod completeness_tests {
    use std::collections::{BTreeMap, HashMap};

    use serde_json::json;
    use skald_spec::Prompt;

    use super::{ReferenceSlotVisitor, SlotValue};
    use crate::card::agent::{AgentRunConfigSpec, AgentSpec};
    use crate::card::artifact::ArtifactSpec;
    use crate::card::data::{
        ColorMode, DataInterface, DataSchema, DataSpec, DataSplit, DataStats, ImageFormat,
        ImageMeta, PandasMeta, ParquetCompression, SplitStrategy, TextMeta,
    };
    use crate::card::drift::{
        DriftCondition, DriftMethod, DriftProfile, DriftSignal, DriftSpec, PsiBinningStrategy,
        PsiProfile, PsiThreshold,
    };
    use crate::card::experiment::ExperimentSpec;
    use crate::card::field::FieldSpec;
    use crate::card::mcp::{McpSpec, McpTransport, McpUrl};
    use crate::card::model::{ModelInterface, ModelSignature, ModelSpec, SklearnMeta, TaskType};
    use crate::card::service::{ServiceComponent, ServiceSpec};
    use crate::card::verifier::{
        AgentCall, Check, Decide, DriftCheck, Reference, Requirement, VerificationBinding,
        VerifierSpec,
    };
    use crate::envelope::{CardKind, Spec};
    use crate::ids::{CardName, ColumnName};
    use crate::reference::{CardRef, InlineableRef, Ref};
    use crate::verification::TaskId;
    use wyrd_semver::VersionBlock;

    fn card_ref(kind: CardKind, name: &str) -> CardRef {
        CardRef {
            kind,
            name: CardName::new(name).expect("fixture card name is valid"),
            version: VersionBlock::parse("1.0.0").expect("fixture version is valid"),
            uid: None,
        }
    }

    fn prompt() -> Prompt {
        Prompt::new(
            skald_spec::ProviderRequest::OpenAiChatCompletion(skald_spec::OpenAiChatRequest {
                model: "gpt-test".to_owned(),
                messages: vec![skald_spec::OpenAiChatMessage {
                    role: "user".to_owned(),
                    content: Some(skald_spec::wire::openai_chat::OpenAiMessageContent::Text(
                        "judge ${context}".to_owned(),
                    )),
                    ..Default::default()
                }],
                response_format: None,
                stream: None,
                stream_options: None,
                tools: None,
                tool_choice: None,
                parallel_tool_calls: None,
                settings: skald_spec::OpenAiChatSettings::default(),
            }),
            "gpt-test",
        )
        .expect("fixture prompt is valid")
    }

    /// A native-route Agent spec with an inline Prompt and a one-iteration run
    /// config, used as a nested reference slot.
    ///
    /// # Panics
    /// Panics when the fixture Prompt is invalid.
    fn agent() -> AgentSpec {
        AgentSpec {
            prompt: InlineableRef::Inline(Box::new(prompt())),
            execution_route: crate::card::agent::ExecutionRoute::Native {},
            tool_names: Vec::new(),
            tool_sources: Vec::new(),
            run_config: AgentRunConfigSpec {
                max_iterations: Some(1),
                ..AgentRunConfigSpec::default()
            },
            verified_by: Vec::new(),
        }
    }

    fn data(interface: DataInterface) -> DataSpec {
        DataSpec {
            interface,
            schema: DataSchema::new(vec![FieldSpec::new(
                ColumnName::new("value").expect("fixture column is valid"),
                "int64",
            )]),
            card_refs: vec![Ref::Ref(card_ref(CardKind::Artifact, "data-artifact"))],
            splits: HashMap::from([(
                crate::ids::SplitName::new("train").expect("fixture split is valid"),
                DataSplit {
                    label: crate::ids::SplitName::new("train").expect("fixture split is valid"),
                    strategy: SplitStrategy::Materialized(Ref::Ref(card_ref(
                        CardKind::Artifact,
                        "split-artifact",
                    ))),
                },
            )]),
            target_columns: Vec::new(),
            sql: None,
            stats: DataStats {
                row_count: Some(1),
                col_count: Some(1),
                byte_count: 1,
                sha256: "a".repeat(64),
            },
        }
    }

    fn model() -> ModelSpec {
        ModelSpec {
            interface: ModelInterface::Sklearn(SklearnMeta {
                framework_version: "1.0".to_owned(),
                model_subtype: None,
            }),
            task_type: TaskType::Regression,
            signature: ModelSignature::new(
                vec![FieldSpec::new(
                    ColumnName::new("input").expect("fixture column is valid"),
                    "float32",
                )],
                vec![FieldSpec::new(
                    ColumnName::new("output").expect("fixture column is valid"),
                    "float32",
                )],
            ),
            sample_input: None,
            card_refs: vec![Ref::Ref(card_ref(CardKind::Artifact, "model-artifact"))],
        }
    }

    /// A Verifier whose one requirement is an Agent check of [`agent`].
    ///
    /// # Panics
    /// Panics when the fixed requirement id stops validating.
    fn agent_verifier() -> VerifierSpec {
        VerifierSpec {
            description: None,
            limits: None,
            queue_only: false,
            inputs: BTreeMap::new(),
            steps: Vec::new(),
            requirements: vec![Requirement {
                id: TaskId::new("judge").expect("fixture requirement id is valid"),
                statement: "The answer is grounded.".to_owned(),
                check: Check::Agent(
                    AgentCall {
                        agent: InlineableRef::Inline(Box::new(agent())),
                        inputs: BTreeMap::new(),
                        workspace: BTreeMap::new(),
                    }
                    .into(),
                ),
            }],
            decide: Decide::All,
            context_capture: None,
            order_by: None,
        }
    }

    /// A Verifier whose one requirement is a drift check of [`drift`].
    ///
    /// # Panics
    /// Panics when the fixed requirement id or reference stops validating.
    fn drift_verifier() -> VerifierSpec {
        VerifierSpec {
            requirements: vec![Requirement {
                id: TaskId::new("stable").expect("fixture requirement id is valid"),
                statement: "Inputs are stable.".to_owned(),
                check: Check::Drift(DriftCheck {
                    on: Reference::parse("inputs.current").expect("fixture reference is valid"),
                    spec: drift(),
                }),
            }],
            ..agent_verifier()
        }
    }

    /// Build a PSI Drift payload whose baseline is the only reference slot.
    fn drift() -> DriftSpec {
        DriftSpec {
            description: None,
            method: DriftMethod::Psi,
            signal: DriftSignal::Distribution {
                baseline_ref: Ref::Ref(card_ref(CardKind::Data, "baseline")),
                features: vec!["value".parse().expect("fixture feature is valid")],
            },
            condition: DriftCondition::Statistical,
            profile: Some(DriftProfile::Psi(PsiProfile {
                binning_strategy: PsiBinningStrategy::Quantile { n_bins: 10 },
                categorical_features: Vec::new(),
                threshold: PsiThreshold::Fixed { value: 0.25 },
            })),
        }
    }

    /// Build one binding with an activation and reactions, none of which is a
    /// reference slot.
    ///
    /// # Panics
    /// Panics when the binding fixture fails to decode.
    fn binding(verifier: &str) -> VerificationBinding {
        serde_json::from_value(json!({
            "verifier": card_ref(CardKind::Verifier, verifier),
            "runs_on": {"kind": "schedule", "cron": "0 * * * *"},
            "on_failure": [{"kind": "destination", "destination": "oncall"}],
        }))
        .expect("fixture binding decodes")
    }

    /// Project a visited spec into `(path, slot shape)` pairs in visit order.
    fn visit_paths(mut spec: Spec) -> Vec<(String, &'static str)> {
        let mut paths = Vec::new();
        ReferenceSlotVisitor::visit(&mut spec, |entry| {
            let kind = match entry.value {
                SlotValue::Durable(_) => "durable",
                SlotValue::InlineablePrompt(_) => "inlineable_prompt",
                SlotValue::InlineableAgent(_) => "inlineable_agent",
            };
            paths.push((entry.path, kind));
        });
        paths
    }

    /// Confirm the canonical visitor exposes every supported reference slot exactly once.
    ///
    /// # Panics
    /// Panics when a fixture is invalid or the visitor reports another set of
    /// slots.
    #[test]
    fn every_spec_ref_field_is_ref_or_inlineable_ref() {
        let image = data(DataInterface::Image(ImageMeta {
            format: ImageFormat::Png,
            manifest_ref: Some(Ref::Ref(card_ref(CardKind::Artifact, "manifest"))),
            color_mode: ColorMode::Rgb,
        }));
        let text = data(DataInterface::Text(TextMeta {
            encoding: "utf-8".to_owned(),
            manifest_ref: Some(Ref::Ref(card_ref(CardKind::Artifact, "text-manifest"))),
        }));
        let mut experiment = ExperimentSpec {
            target_refs: vec![Ref::Ref(card_ref(CardKind::Model, "target"))],
            card_refs: vec![Ref::Ref(card_ref(CardKind::Artifact, "artifact"))],
            ..ExperimentSpec::default()
        };
        let mut artifact = ArtifactSpec {
            artifact_kind: "file".to_owned(),
            schema_ref: Some(Ref::Ref(card_ref(CardKind::Data, "schema"))),
            ..ArtifactSpec::default()
        };
        let mut mcp = McpSpec {
            description: None,
            transport: McpTransport::Http,
            url: McpUrl::parse("https://mcp.example/mcp").expect("static url is valid"),
            scopes: Vec::new(),
            details: BTreeMap::new(),
        };
        let mut service = ServiceSpec {
            components: vec![ServiceComponent {
                alias: "model".to_owned(),
                card_ref: Ref::Ref(card_ref(CardKind::Model, "component")),
                verified_by: vec![binding("component-quality")],
                source: None,
                config: BTreeMap::new(),
                credential_refs: Vec::new(),
            }],
            ..ServiceSpec::default()
        };
        let mut drift = drift_verifier();
        let mut check = agent_verifier();
        let mut image = image;
        let mut text = text;
        let mut model = model();
        let mut agent = agent();

        let mut count = 0;
        for spec in [
            Spec::Data(image.clone()),
            Spec::Data(text.clone()),
            Spec::Model(model.clone()),
            Spec::Experiment(experiment.clone()),
            Spec::Agent(agent.clone()),
            Spec::Verifier(check.clone()),
            Spec::Verifier(drift.clone()),
            Spec::Service(service.clone()),
            Spec::Mcp(mcp.clone()),
            Spec::Artifact(artifact.clone()),
        ] {
            count += visit_paths(spec).len();
        }
        assert_eq!(count, 16);
        assert!(visit_paths(Spec::Service(service.clone())).contains(&(
            "spec.components[0].verified_by[0].verifier".to_owned(),
            "durable"
        )));
        assert!(
            visit_paths(Spec::Service(service.clone()))
                .contains(&("spec.components[0].ref".to_owned(), "durable"))
        );

        let _ = (
            &mut image,
            &mut text,
            &mut model,
            &mut experiment,
            &mut agent,
        );
        let _ = (&mut check, &mut drift, &mut service, &mut mcp);
        let _ = &mut artifact;
    }

    /// Pin the exact path and slot shape of every reference the visitor yields,
    /// including Verifier implementation payloads and each `verified_by`
    /// binding's `verifier` slot.
    #[test]
    fn visitor_covers_every_slot_in_the_migration_table() {
        let expected = vec![
            ("spec.card_refs[0]".to_owned(), "durable"),
            (
                "spec.splits[train].strategy.Materialized".to_owned(),
                "durable",
            ),
        ];
        let actual = visit_paths(Spec::Data(data(DataInterface::Pandas(PandasMeta {
            framework_version: "2".to_owned(),
            compression: ParquetCompression::Snappy,
        }))));
        assert_eq!(actual, expected);

        assert_eq!(
            visit_paths(Spec::Verifier(agent_verifier())),
            vec![
                (
                    "spec.requirements[0].check.agent".to_owned(),
                    "inlineable_agent"
                ),
                (
                    "spec.requirements[0].check.agent.prompt".to_owned(),
                    "inlineable_prompt"
                ),
            ]
        );
        assert_eq!(
            visit_paths(Spec::Verifier(drift_verifier())),
            vec![(
                "spec.requirements[0].check.signal.Distribution.baseline_ref".to_owned(),
                "durable"
            )]
        );

        let binding_slot = |prefix: &str| (format!("{prefix}[0].verifier"), "durable");
        let service = ServiceSpec {
            components: vec![ServiceComponent {
                alias: "model".to_owned(),
                card_ref: Ref::Ref(card_ref(CardKind::Model, "component")),
                verified_by: vec![binding("component-quality")],
                source: None,
                config: BTreeMap::new(),
                credential_refs: Vec::new(),
            }],
            verified_by: vec![binding("service-quality")],
            ..ServiceSpec::default()
        };
        let mut expected = vec![("spec.components[0].ref".to_owned(), "durable")];
        expected.push(binding_slot("spec.components[0].verified_by"));
        expected.push(binding_slot("spec.verified_by"));
        assert_eq!(visit_paths(Spec::Service(service)), expected);

        let agent = AgentSpec {
            verified_by: vec![binding("agent-quality")],
            ..agent()
        };
        let mut expected = vec![("spec.prompt".to_owned(), "inlineable_prompt")];
        expected.push(binding_slot("spec.verified_by"));
        assert_eq!(visit_paths(Spec::Agent(agent)), expected);
    }
}
