//! Private binding: the evidence, values and workspace files one block reads.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;
use wyrd_spec::card::verifier::pull_request::{Extractor, PULL_REQUEST_SOURCE};
use wyrd_spec::card::verifier::{
    Action, AgentCall, AgentCheck, ArtifactSelection, Check, Condition, InputSlot, Requirement,
    Step, VerifierSpec, WorkspaceSource,
};
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::execution::InputDeclaration;

use super::VerificationGraph;
use super::scope::{Missing, Scope, Settled};
use crate::block::{CallInput, CallValue, CheckOutput, Retained};
use crate::checkpoints::Checkpoints;
use crate::error::{BlockError, EngineError};
use crate::operators::evaluate_condition;

/// Each fixed Artifact selection of a run with its selected files: the path
/// relative to the selection, the synthetic evidence slot, and its pinned
/// declaration.
pub(super) type Attached = Vec<(ArtifactSelection, Vec<(String, SlotName, InputDeclaration)>)>;

/// A step's resolved action bindings.
pub(super) struct Bindings {
    /// Values by authored input name; an extract source is `from`.
    pub(super) inputs: BTreeMap<String, CallInput>,
    /// Workspace files by authored path.
    pub(super) workspace: BTreeMap<String, CallInput>,
    /// A check's retained `pull_request` extraction, which citations of the
    /// [`PULL_REQUEST_SOURCE`] slot resolve against; `None` for an action.
    pub(super) pull_request: Option<Arc<Retained<Value>>>,
    /// A drift check's judgment, owning its scored report; `None` otherwise.
    pub(super) scored: Option<CheckOutput>,
}

impl Bindings {
    /// The original slots every binding derives from.
    pub(super) fn sources(&self) -> BTreeSet<SlotName> {
        self.inputs
            .values()
            .chain(self.workspace.values())
            .flat_map(|input| input.sources.iter().cloned())
            .collect()
    }
}

/// Resolve a step's action bindings for one invocation.
///
/// # Errors
/// Returns the strongest gap among the action bindings, or a failure for an
/// extract source without evidence.
pub(super) fn bindings(
    scope: &Scope<'_>,
    attached: &Attached,
    step: &Step,
) -> Result<Bindings, Missing> {
    let empty = || Ok(BTreeMap::new());
    let (inputs, workspace) = match &step.action {
        Action::Extract { from, .. } => (
            scope.resolve_all(from.iter().map(|from| ("from", from)), None),
            empty(),
        ),
        Action::Agent(call) => (
            scope.resolve_all(&call.inputs, None),
            mount(scope, attached, &call.workspace, None),
        ),
        Action::Code(call) => (scope.resolve_all(&call.inputs, None), empty()),
        Action::Approval { .. } => (empty(), empty()),
    };
    let (inputs, workspace) = match (inputs, workspace) {
        (Ok(inputs), Ok(workspace)) => (inputs, workspace),
        (inputs, workspace) => {
            return Err(
                Missing::strongest([inputs.err(), workspace.err()].into_iter().flatten())
                    .unwrap_or_else(|| Missing::failed("a binding did not resolve")),
            );
        }
    };
    if let Action::Extract {
        from: Some(from), ..
    } = &step.action
        && !matches!(
            inputs.get("from").map(|input| &input.value),
            Some(CallValue::Evidence(_))
        )
    {
        return Err(Missing::failed(format!("`{from}` supplied no evidence")));
    }
    Ok(Bindings {
        inputs,
        workspace,
        pull_request: None,
        scored: None,
    })
}

/// Evaluate a step's `when` or `until` (`clause`) against `scope`. An
/// equality against a value of another JSON type, such as a `null`
/// decision against `true`, cannot be evaluated rather than being false.
///
/// # Errors
/// Returns the reference's gap, or a failure when the comparison cannot be
/// evaluated: a false condition is `Ok(false)`, never an error.
pub(super) fn condition(
    scope: &Scope<'_>,
    condition: &Condition,
    clause: &str,
) -> Result<bool, Missing> {
    let path = &condition.path;
    let resolved = scope.resolve(path, None)?;
    let observed = json(&resolved);
    evaluate_condition(&observed, &condition.operator, &condition.expected)
        .map_err(|error| Missing::failed(format!("{clause} `{path}` cannot be evaluated: {error}")))
}

/// Resolve a requirement's bindings, with its owning invocation's missing
/// output as one more gap.
///
/// # Errors
/// Returns the strongest gap among the owner and the bindings.
pub(super) fn requirement_bindings(
    spec: &VerifierSpec,
    scope: &Scope<'_>,
    attached: &Attached,
    key: Key,
) -> Result<Bindings, Missing> {
    let owner = key
        .0
        .and_then(|index| match scope.step(&spec.steps[index].id) {
            Some(Settled::NoOutput { gap, .. }) => Some(gap.clone()),
            _ => None,
        });
    match check_bindings(scope, attached, requirement_at(spec, key)) {
        Ok(inputs) if owner.is_none() => Ok(inputs),
        Ok(_) => Err(owner.unwrap_or_else(|| Missing::failed("a binding did not resolve"))),
        Err(gap) => Err(Missing::strongest(owner.into_iter().chain([gap]))
            .unwrap_or_else(|| Missing::failed("a binding did not resolve"))),
    }
}

/// Resolve the bindings a check reads, with an Agent check's workspace;
/// drift reads its executor's window.
///
/// # Errors
/// Returns the strongest gap among the bindings.
fn check_bindings(
    scope: &Scope<'_>,
    attached: &Attached,
    requirement: &Requirement,
) -> Result<Bindings, Missing> {
    let current = Some(requirement);
    let inputs = match &requirement.check {
        Check::Assert { path, each, .. } => {
            scope.resolve_all(path.iter().chain(each).map(|path| ("value", path)), current)
        }
        Check::Trace(trace) => scope.resolve_all([("on", &trace.on)], current),
        Check::Agent(AgentCheck { call, .. }) => {
            let (inputs, workspace) = (
                scope.resolve_all(&call.inputs, current),
                mount(scope, attached, &call.workspace, current),
            );
            return match (inputs, workspace) {
                (Ok(inputs), Ok(workspace)) => Ok(Bindings {
                    inputs,
                    workspace,
                    pull_request: None,
                    scored: None,
                }),
                (inputs, workspace) => Err(Missing::strongest(
                    [inputs.err(), workspace.err()].into_iter().flatten(),
                )
                .unwrap_or_else(|| Missing::failed("a binding did not resolve"))),
            };
        }
        Check::Code(check) => scope.resolve_all(&check.call.inputs, current),
        Check::Drift(_) => Ok(BTreeMap::new()),
    }?;
    Ok(Bindings {
        inputs,
        workspace: BTreeMap::new(),
        pull_request: None,
        scored: None,
    })
}

/// Resolve an Agent workspace: scope references per call, and each fixed
/// Artifact selection's files at their selected-relative paths beneath the
/// destination, each sourced from its attachment slot.
///
/// # Errors
/// Returns the strongest gap among the scope references, or a failure for
/// a selection the run did not attach.
fn mount(
    scope: &Scope<'_>,
    attached: &Attached,
    workspace: &BTreeMap<String, WorkspaceSource>,
    requirement: Option<&Requirement>,
) -> Result<BTreeMap<String, CallInput>, Missing> {
    let mut files = scope.resolve_all(
        workspace
            .iter()
            .filter_map(|(destination, source)| Some((destination, source.reference()?))),
        requirement,
    )?;
    for (destination, source) in workspace {
        let WorkspaceSource::Artifact { artifact } = source else {
            continue;
        };
        let (_, mounted) = attached
            .iter()
            .find(|(selection, _)| selection == artifact)
            .ok_or_else(|| Missing::failed(format!("{destination} was not attached")))?;
        for (relative, slot, declaration) in mounted {
            let path = if relative.is_empty() {
                destination.clone()
            } else {
                format!("{destination}/{relative}")
            };
            files.insert(
                path,
                CallInput {
                    value: CallValue::Evidence(declaration.clone()),
                    sources: BTreeSet::from([slot.clone()]),
                },
            );
        }
    }
    Ok(files)
}

/// Every fixed Artifact selection of `spec`'s Agent steps and checks, in
/// declaration order.
fn fixed_selections(spec: &VerifierSpec) -> impl Iterator<Item = &ArtifactSelection> {
    let mut calls: Vec<&AgentCall> = Vec::new();
    let requirements = spec
        .steps
        .iter()
        .flat_map(|step| &step.requirements)
        .chain(&spec.requirements);
    for step in &spec.steps {
        if let Action::Agent(call) = &step.action {
            calls.push(call);
        }
    }
    for requirement in requirements {
        if let Check::Agent(AgentCheck { call, .. }) = &requirement.check {
            calls.push(call);
        }
    }
    calls.into_iter().flat_map(|call| {
        call.workspace.values().filter_map(|source| match source {
            WorkspaceSource::Artifact { artifact } => Some(artifact),
            WorkspaceSource::Scope(_) => None,
        })
    })
}

/// A requirement's declaration: the index of its containing step, or `None`
/// for a whole-Verifier requirement, and its index in that list.
pub(super) type Key = (Option<usize>, usize);

/// The requirement at `key`: a step's requirement, or a whole-Verifier one.
///
/// # Panics
/// Panics when `key` does not index a declared requirement; keys come only
/// from `spec`'s own declarations.
pub(super) fn requirement_at(spec: &VerifierSpec, (step, at): Key) -> &Requirement {
    match step {
        Some(index) => &spec.steps[index].requirements[at],
        None => &spec.requirements[at],
    }
}

/// The JSON a comparison reads: a selected JSON value itself, borrowed, and
/// evidence as its declaration's JSON form. Publications never reach a
/// comparison, since validation admits them only as workspace sources.
pub(super) fn json(input: &CallInput) -> Cow<'_, Value> {
    match &input.value {
        CallValue::Json(value) => Cow::Borrowed(&**value),
        CallValue::Evidence(declaration) => {
            Cow::Owned(serde_json::to_value(declaration).unwrap_or(Value::Null))
        }
        CallValue::Publication { .. } | CallValue::Publications { .. } => Cow::Owned(Value::Null),
    }
}

/// The engine-owned original-source slot of a successful `pull_request`
/// extraction.
///
/// # Panics
/// Panics when [`PULL_REQUEST_SOURCE`] is not a valid slot name, which its
/// constant value rules out.
pub(super) fn pull_request_source() -> SlotName {
    SlotName::new(PULL_REQUEST_SOURCE).expect("the pull request source is a valid slot name")
}

/// Whether `step` extracts the pinned pull request.
pub(super) const fn extracts_pull_request(step: &Step) -> bool {
    matches!(
        step.action,
        Action::Extract {
            extractor: Some(Extractor::PullRequest),
            ..
        }
    )
}

/// The retained output of the run's settled `pull_request` extraction, which
/// `spec`'s checks may cite through [`PULL_REQUEST_SOURCE`]; every extraction
/// of one execution reads the same pinned source.
pub(super) fn pull_request_extraction(
    spec: &VerifierSpec,
    scope: &Scope<'_>,
) -> Option<Arc<Retained<Value>>> {
    spec.steps
        .iter()
        .filter(|step| extracts_pull_request(step))
        .find_map(|step| match scope.step(&step.id) {
            Some(Settled::Succeeded { output, .. }) => Some(Arc::clone(output)),
            _ => None,
        })
}

/// Refuse supplied `evidence` that does not conform to `spec`'s declared
/// input slots.
///
/// Every supplied slot must be declared, and its declaration must be the
/// slot's kind: inline JSON for a `json` slot, a file or Artifact for a
/// `media` slot, a trace for a `trace` slot, and an inline JSON list for a
/// group `source` slot; `samples` slots are filled only by a schedule. A JSON value must satisfy its slot schema, and a file
/// must be in one of its media slot's formats and within its `max_bytes`.
/// An Artifact's format and size are known only to the host, which checks
/// them when it admits the evidence. Missing slots are not refused here.
///
/// # Errors
/// Returns [`EngineError::InputTooLarge`] for a file above its slot's
/// `max_bytes` and [`EngineError::InputInvalid`] for every other
/// nonconformity, naming the slot.
pub fn conform(
    spec: &VerifierSpec,
    evidence: &BTreeMap<SlotName, InputDeclaration>,
) -> Result<(), EngineError> {
    for (name, declaration) in evidence {
        let invalid = |reason: &str| EngineError::InputInvalid(format!("input {name}: {reason}"));
        let slot = spec
            .inputs
            .get(name)
            .ok_or_else(|| invalid("the Verifier declares no such input"))?;
        match (slot, declaration) {
            (InputSlot::Json { schema, .. }, InputDeclaration::Json { value }) => {
                if let Some(schema) = schema {
                    let validator = jsonschema::validator_for(schema).map_err(|error| {
                        invalid(&format!("the slot schema is invalid: {error}"))
                    })?;
                    if let Some(error) = validator.iter_errors(value).next() {
                        return Err(invalid(&format!(
                            "the value violates the slot schema at {}: {error}",
                            error.instance_path()
                        )));
                    }
                }
            }
            (
                InputSlot::Media {
                    formats, max_bytes, ..
                },
                InputDeclaration::File {
                    format, size_bytes, ..
                },
            ) => {
                if !formats.contains(format) {
                    return Err(invalid(&format!("the slot does not accept {format}")));
                }
                if let Some(max) = max_bytes.filter(|max| size_bytes > max) {
                    return Err(EngineError::InputTooLarge(format!(
                        "input {name}: the file exceeds the slot's {max}-byte limit"
                    )));
                }
            }
            (InputSlot::Media { .. }, InputDeclaration::Artifact { .. })
            | (InputSlot::Trace { .. }, InputDeclaration::Trace { .. }) => {}
            (InputSlot::Source(_), InputDeclaration::Json { value }) => {
                if !value.is_array() {
                    return Err(invalid("a source slot holds one list of source values"));
                }
            }
            _ => return Err(invalid("the declaration is not the slot's kind")),
        }
    }
    Ok(())
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// Select every fixed Artifact attachment's files through the evidence
    /// reader and pin each file as one undeclared evidence slot, so it is
    /// admitted, counted, and citable like any original input.
    ///
    /// A file selected twice, by repeated or overlapping selections, keeps
    /// one slot. Synthetic slot names never reuse a declared name.
    ///
    /// # Errors
    /// Returns [`EngineError::InputInvalid`] for an unpinned Artifact
    /// reference, a host without an evidence reader, or a selection the host
    /// refuses, and [`EngineError::EvidenceUnavailable`] when the host cannot
    /// select now.
    pub(super) async fn attach(
        &self,
        spec: &VerifierSpec,
        mut evidence: BTreeMap<SlotName, InputDeclaration>,
    ) -> Result<(BTreeMap<SlotName, InputDeclaration>, Attached), EngineError> {
        let mut attached: Attached = Vec::new();
        let mut next = 0_usize;
        for selection in fixed_selections(spec) {
            if attached.iter().any(|(seen, _)| seen == selection) {
                continue;
            }
            let card = selection.card.as_card_ref().ok_or_else(|| {
                EngineError::InputInvalid(
                    "a workspace Artifact is not pinned to an exact Card".to_owned(),
                )
            })?;
            let reader = self.evidence.as_ref().ok_or_else(|| {
                EngineError::InputInvalid("this host mounts no Artifact files".to_owned())
            })?;
            let files = reader
                .select(card, selection.path.as_deref())
                .await
                .map_err(|error| {
                    let reason = format!("workspace Artifact {}: {error}", card.name);
                    match error {
                        BlockError::Terminal { .. } => EngineError::InputInvalid(reason),
                        _ => EngineError::EvidenceUnavailable(reason),
                    }
                })?;
            let mut mounted = Vec::with_capacity(files.len());
            for file in files {
                let relative = match selection.path.as_deref() {
                    None => file.clone(),
                    Some(path) if path == file => String::new(),
                    Some(path) => file
                        .strip_prefix(path)
                        .and_then(|rest| rest.strip_prefix('/'))
                        .ok_or_else(|| {
                            EngineError::InputInvalid(format!(
                                "workspace Artifact {}: {file} is outside the selected {path}",
                                card.name
                            ))
                        })?
                        .to_owned(),
                };
                let declaration = InputDeclaration::Artifact {
                    artifact: card.clone(),
                    path: Some(file),
                };
                let existing = evidence
                    .iter()
                    .find(|(name, pinned)| {
                        !spec.inputs.contains_key(*name) && **pinned == declaration
                    })
                    .map(|(name, _)| name.clone());
                let slot = if let Some(slot) = existing {
                    slot
                } else {
                    let slot = loop {
                        let candidate = SlotName::new(format!("attachment_{next}"))
                            .map_err(|error| EngineError::InputInvalid(error.to_string()))?;
                        next += 1;
                        if !evidence.contains_key(&candidate)
                            && !spec.inputs.contains_key(&candidate)
                        {
                            break candidate;
                        }
                    };
                    evidence.insert(slot.clone(), declaration.clone());
                    slot
                };
                mounted.push((relative, slot, declaration));
            }
            attached.push((selection.clone(), mounted));
        }
        Ok((evidence, attached))
    }
}
